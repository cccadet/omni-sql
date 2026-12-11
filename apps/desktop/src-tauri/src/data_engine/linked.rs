//! Linked source tables (experimental). "Add table to join" can register a
//! source table without copying it. When an S3 catalog query references it,
//! only the rows that query can use are fetched from the source database:
//!
//! - phase 1: DuckDB plans the query over an empty stand-in; the scan of the
//!   stand-in names the columns the query needs and the filters pushed into
//!   it. Filters that translate safely to the source dialect go with the fetch.
//! - phase 2 (bind join): for an equi-join against the linked table, the join
//!   keys are computed from the other side of the join and sent as IN lists.
//!   With several linked tables, they are fetched one at a time so the keys of
//!   one come from the rows already fetched for the others.
//! - semi-join: when the other side is a linked table of the same source
//!   connection, the join is sent to the source as `key IN (SELECT ...)`.
//!
//! Every predicate sent to the source keeps a superset of the rows DuckDB
//! keeps; DuckDB still evaluates the whole query over the fetched rows. When
//! in doubt (unknown syntax, types or plan shape) nothing is pushed for that
//! part. Fetches are cached as Parquet for `LINKED_CACHE_TTL_MS`.

use super::*;
use sha2::{Digest, Sha256};

pub(super) const LINKED_CACHE_TTL_MS: u64 = 10 * 60 * 1000;
const LINKED_CACHE_MAX_ENTRIES: usize = 32;
const MAX_BIND_KEYS: usize = 100_000;
const KEYS_PER_IN_LIST: usize = 1_000;
const IN_LISTS_PER_QUERY: usize = 10;
const LINKED_BATCH_SIZE: usize = 5_000;

pub(super) struct LinkedCacheEntry {
    path: PathBuf,
    created_at_ms: u64,
    rows: usize,
}

pub(super) type LinkedCache = Mutex<HashMap<String, LinkedCacheEntry>>;

/// What one linked table contributed to a query, for the status bar.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkedFetch {
    pub relation_name: String,
    pub rows: usize,
    /// `keys` (bind join), `join` (semi-join in the source), `limited` (first
    /// rows), `filtered` (pushed filters) or `full`.
    pub strategy: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keys: Option<usize>,
    pub fetched_columns: usize,
    pub total_columns: usize,
    /// Age of the cached copy that was reused, when one was.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_age_ms: Option<u64>,
}

pub(super) struct Backend<'a> {
    pub token: &'a str,
    pub port: u16,
}

// ---------------------------------------------------------------------------
// Source column kinds and dialect rendering

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Numeric,
    Text,
    Other,
}

fn source_kind(column: &DatasetColumn) -> Kind {
    let source = column.source_data_type.to_ascii_lowercase();
    // Floating point is left out: literal formatting differs across engines.
    if ["float", "double", "real", "binary_"].iter().any(|word| source.contains(word)) {
        return Kind::Other;
    }
    if ["number", "numeric", "decimal", "int", "serial", "money"].iter().any(|word| source.contains(word)) {
        return Kind::Numeric;
    }
    // CLOB/TEXT-like large objects cannot be compared with = in every engine.
    if source.contains("clob") || source == "text" || source == "ntext" {
        return Kind::Other;
    }
    if ["char", "string", "varchar"].iter().any(|word| source.contains(word)) {
        return Kind::Text;
    }
    Kind::Other
}

fn quote_source(dialect: &str, name: &str) -> String {
    match dialect {
        "mysql" | "mariadb" => format!("`{}`", name.replace('`', "``")),
        "sqlserver" => format!("[{}]", name.replace(']', "]]")),
        _ => format!("\"{}\"", name.replace('"', "\"\"")),
    }
}

fn quote_text(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn is_plain_number(value: &str) -> bool {
    let digits = value.strip_prefix('-').unwrap_or(value);
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    !whole.is_empty() && whole.bytes().all(|b| b.is_ascii_digit())
        && fraction.bytes().all(|b| b.is_ascii_digit())
        && (fraction.is_empty() || digits.contains('.'))
        && !digits.ends_with('.')
}

/// Text that the source renders identically for the number (no leading zeros,
/// no trailing fractional zeros), so a text match in DuckDB implies a numeric
/// match in the source.
fn is_canonical_number(value: &str) -> bool {
    if !is_plain_number(value) { return false; }
    let digits = value.strip_prefix('-').unwrap_or(value);
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    (whole == "0" || !whole.starts_with('0')) && !fraction.ends_with('0') && value != "-0"
}

fn column_named<'a>(columns: &'a [DatasetColumn], name: &str) -> Option<&'a DatasetColumn> {
    columns.iter().find(|column| column.name.eq_ignore_ascii_case(name))
}

/// Renders a literal for an equality against `column`, or None when the
/// source might compare it differently from DuckDB.
fn equality_literal(column: &DatasetColumn, literal: &Literal) -> Option<String> {
    match (source_kind(column), literal) {
        (Kind::Numeric, Literal::Number(value)) if is_plain_number(value) => Some(value.clone()),
        // Exact numbers kept as text in DuckDB (Oracle NUMBER) compare as text there.
        (Kind::Numeric, Literal::Text(value)) if column.data_type == "VARCHAR" && is_canonical_number(value) => Some(value.clone()),
        (Kind::Text, Literal::Text(value)) if !value.is_empty() => Some(quote_text(value)),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Phase 1: the plan of the query over an empty stand-in

#[derive(Debug, Default)]
struct ScanUse {
    projections: Vec<String>,
    filters: Vec<String>,
    optional_filters: Vec<String>,
}

fn text_list(value: Option<&JsonValue>) -> Vec<String> {
    let mut out = Vec::new();
    match value {
        Some(JsonValue::String(text)) => out.extend(text.lines().map(str::trim).filter(|line| !line.is_empty()).map(str::to_owned)),
        Some(JsonValue::Array(items)) => {
            for item in items {
                if let JsonValue::String(text) = item {
                    out.extend(text.lines().map(str::trim).filter(|line| !line.is_empty()).map(str::to_owned));
                }
            }
        }
        _ => {}
    }
    out
}

fn scans_linked_table(table: &str, relation_name: &str) -> bool {
    let parts = table.split('.').map(|part| part.trim().trim_matches('"').to_ascii_lowercase()).collect::<Vec<_>>();
    parts.len() >= 2
        && parts[parts.len() - 2] == "local"
        && parts[parts.len() - 1] == relation_name.to_ascii_lowercase()
}

fn collect_scans(node: &JsonValue, relation_name: &str, out: &mut Vec<ScanUse>) {
    match node {
        JsonValue::Array(items) => items.iter().for_each(|item| collect_scans(item, relation_name, out)),
        JsonValue::Object(object) => {
            if let Some(extra) = object.get("extra_info").and_then(JsonValue::as_object) {
                if extra.get("Table").and_then(JsonValue::as_str).is_some_and(|table| scans_linked_table(table, relation_name)) {
                    let mut scan = ScanUse { projections: text_list(extra.get("Projections")), ..ScanUse::default() };
                    for filter in text_list(extra.get("Filters")) {
                        match filter.strip_prefix("optional:") {
                            Some(optional) => scan.optional_filters.push(optional.trim().to_string()),
                            None => scan.filters.push(filter),
                        }
                    }
                    out.push(scan);
                }
            }
            if let Some(children) = object.get("children") { collect_scans(children, relation_name, out); }
        }
        _ => {}
    }
}

fn plan_scans(reader: &Connection, sql: &str, relation_name: &str) -> Result<(JsonValue, Vec<ScanUse>), String> {
    // Statistics of an empty table would let DuckDB fold filters (x = 1 OR x IS NULL
    // becomes x = 1) or drop the scan entirely, which describes the wrong rows.
    // Late materialization turns LIMIT into a rowid self-join that hides a plain limited scan.
    reader.execute_batch("SET disabled_optimizers = 'statistics_propagation,late_materialization'")
        .map_err(|error| format!("failed to plan linked table: {error}"))?;
    let explained = (|| {
        let mut statement = reader.prepare(&format!("EXPLAIN (FORMAT JSON) {sql}"))
            .map_err(|error| format!("invalid query: {error}"))?;
        let mut rows = statement.query([]).map_err(|error| format!("invalid query: {error}"))?;
        let mut text = String::new();
        while let Some(row) = rows.next().map_err(|error| format!("invalid query: {error}"))? {
            text.push_str(&row.get::<_, String>(1).map_err(|error| format!("invalid query plan: {error}"))?);
        }
        Ok::<_, String>(text)
    })();
    let _ = reader.execute_batch("RESET disabled_optimizers");
    let plan: JsonValue = serde_json::from_str(&explained?)
        .map_err(|error| format!("invalid query plan: {error}"))?;
    let mut scans = Vec::new();
    collect_scans(&plan, relation_name, &mut scans);
    Ok((plan, scans))
}

/// True when the plan is only LIMIT and PROJECTION operators over a scan of
/// the linked table: the first rows of the source are then the whole answer.
fn plan_is_limited_scan(plan: &JsonValue, relation_name: &str) -> bool {
    let mut node = plan;
    let mut limited = false;
    loop {
        if let Some(items) = node.as_array() {
            let [only] = items.as_slice() else { return false };
            node = only;
            continue;
        }
        let Some(object) = node.as_object() else { return false };
        let name = object.get("name").and_then(JsonValue::as_str).unwrap_or_default().trim().to_ascii_uppercase();
        let children = object.get("children").and_then(JsonValue::as_array).map(Vec::as_slice).unwrap_or_default();
        match name.as_str() {
            "LIMIT" | "STREAMING_LIMIT" => limited = true,
            "PROJECTION" => {}
            _ => {
                let scans_linked = object.get("extra_info").and_then(|extra| extra.get("Table")).and_then(JsonValue::as_str)
                    .is_some_and(|table| scans_linked_table(table, relation_name));
                return limited && scans_linked && children.is_empty();
            }
        }
        let [child] = children else { return false };
        node = child;
    }
}

/// LIMIT (plus OFFSET) of a plain SELECT, when both are constants.
fn constant_row_limit(reader: &Connection, sql: &str) -> Option<usize> {
    let serialized: String = reader.query_row("SELECT json_serialize_sql(?::VARCHAR)::VARCHAR", [sql], |row| row.get(0)).ok()?;
    let tree: JsonValue = serde_json::from_str(&serialized).ok()?;
    if tree.get("error").and_then(JsonValue::as_bool) != Some(false) { return None; }
    let [statement] = tree.get("statements")?.as_array()?.as_slice() else { return None };
    let root = statement.get("node")?;
    if root.get("type").and_then(JsonValue::as_str) != Some("SELECT_NODE") { return None; }
    let [modifier] = root.get("modifiers")?.as_array()?.as_slice() else { return None };
    if modifier.get("type").and_then(JsonValue::as_str) != Some("LIMIT_MODIFIER") { return None; }
    let constant = |value: Option<&JsonValue>| -> Option<Option<u64>> {
        match value {
            None | Some(JsonValue::Null) => Some(None),
            Some(expression) => {
                if expression.get("class").and_then(JsonValue::as_str) != Some("CONSTANT") { return None; }
                let value = expression.get("value")?;
                if value.get("is_null").and_then(JsonValue::as_bool) == Some(true) { return None; }
                value.get("value").and_then(|number| number.as_u64().or_else(|| number.as_str()?.parse().ok())).map(Some)
            }
        }
    };
    let limit = constant(modifier.get("limit"))??;
    let offset = constant(modifier.get("offset"))?.unwrap_or(0);
    usize::try_from(limit.checked_add(offset)?).ok()
}

// ---------------------------------------------------------------------------
// Filter text from DuckDB plans: a small, closed grammar. Anything else is
// rejected, so it is simply not pushed.

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Ident(String),
    Text(String),
    Number(String),
    Op(&'static str),
    Open,
    Close,
    Comma,
    Keyword(&'static str),
}

#[derive(Debug, Clone, PartialEq)]
enum Literal {
    Number(String),
    Text(String),
}

#[derive(Debug, Clone, PartialEq)]
enum Filter {
    And(Vec<Filter>),
    Or(Vec<Filter>),
    Compare(String, &'static str, Literal),
    IsNull(String, bool),
    In(String, Vec<Literal>),
}

fn tokenize(text: &str) -> Option<Vec<Token>> {
    let chars = text.chars().collect::<Vec<_>>();
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        let c = chars[index];
        if c.is_whitespace() { index += 1; continue; }
        match c {
            '(' => { tokens.push(Token::Open); index += 1; }
            ')' => { tokens.push(Token::Close); index += 1; }
            ',' => { tokens.push(Token::Comma); index += 1; }
            '\'' | '"' => {
                let mut value = String::new();
                index += 1;
                loop {
                    let next = *chars.get(index)?;
                    index += 1;
                    if next == c {
                        if chars.get(index) == Some(&c) { value.push(c); index += 1; } else { break; }
                    } else {
                        value.push(next);
                    }
                }
                tokens.push(if c == '\'' { Token::Text(value) } else { Token::Ident(value) });
            }
            '>' | '<' | '=' | '!' => {
                let pair = chars.get(index + 1).map(|next| format!("{c}{next}"));
                let (op, width) = match pair.as_deref() {
                    Some(">=") => (">=", 2), Some("<=") => ("<=", 2), Some("<>") => ("<>", 2), Some("!=") => ("<>", 2),
                    Some("==") => ("=", 2),
                    _ => match c { '>' => (">", 1), '<' => ("<", 1), '=' => ("=", 1), _ => return None },
                };
                index += width;
                tokens.push(Token::Op(op));
            }
            '-' | '0'..='9' => {
                let negative_allowed = matches!(tokens.last(), None | Some(Token::Op(_)) | Some(Token::Open) | Some(Token::Comma));
                if c == '-' && !(negative_allowed && chars.get(index + 1).is_some_and(char::is_ascii_digit)) { return None; }
                let start = index;
                index += 1;
                while chars.get(index).is_some_and(|next| next.is_ascii_digit() || *next == '.') { index += 1; }
                tokens.push(Token::Number(chars[start..index].iter().collect()));
            }
            c if c.is_ascii_alphabetic() || c == '_' => {
                let start = index;
                while chars.get(index).is_some_and(|next| next.is_ascii_alphanumeric() || *next == '_' || *next == '$') { index += 1; }
                let word: String = chars[start..index].iter().collect();
                let keyword = match word.to_ascii_uppercase().as_str() {
                    "AND" => Some("AND"), "OR" => Some("OR"), "IS" => Some("IS"), "NOT" => Some("NOT"),
                    "NULL" => Some("NULL"), "IN" => Some("IN"), _ => None,
                };
                tokens.push(keyword.map_or(Token::Ident(word), Token::Keyword));
            }
            // Casts (::), arithmetic, function calls' dots and anything else.
            _ => return None,
        }
    }
    Some(tokens)
}

struct Parser {
    tokens: Vec<Token>,
    position: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Token> { self.tokens.get(self.position) }
    fn next(&mut self) -> Option<Token> { let token = self.tokens.get(self.position).cloned(); self.position += 1; token }
    fn eat(&mut self, token: &Token) -> bool { if self.peek() == Some(token) { self.position += 1; true } else { false } }

    fn or(&mut self) -> Option<Filter> {
        let mut parts = vec![self.and()?];
        while self.eat(&Token::Keyword("OR")) { parts.push(self.and()?); }
        Some(if parts.len() == 1 { parts.remove(0) } else { Filter::Or(parts) })
    }

    fn and(&mut self) -> Option<Filter> {
        let mut parts = vec![self.primary()?];
        while self.eat(&Token::Keyword("AND")) { parts.push(self.primary()?); }
        Some(if parts.len() == 1 { parts.remove(0) } else { Filter::And(parts) })
    }

    fn literal(&mut self) -> Option<Literal> {
        match self.next()? {
            Token::Number(value) => Some(Literal::Number(value)),
            Token::Text(value) => Some(Literal::Text(value)),
            _ => None,
        }
    }

    fn primary(&mut self) -> Option<Filter> {
        if self.eat(&Token::Open) {
            let inner = self.or()?;
            return self.eat(&Token::Close).then_some(inner);
        }
        match self.next()? {
            Token::Ident(column) => match self.next()? {
                Token::Op(op) => Some(Filter::Compare(column, op, self.literal()?)),
                Token::Keyword("IS") => {
                    let negated = self.eat(&Token::Keyword("NOT"));
                    self.eat(&Token::Keyword("NULL")).then_some(Filter::IsNull(column, negated))
                }
                Token::Keyword("IN") => {
                    if !self.eat(&Token::Open) { return None; }
                    let mut values = vec![self.literal()?];
                    while self.eat(&Token::Comma) { values.push(self.literal()?); }
                    self.eat(&Token::Close).then_some(Filter::In(column, values))
                }
                _ => None,
            },
            literal @ (Token::Number(_) | Token::Text(_)) => {
                // `5 < x` is `x > 5`.
                let Token::Op(op) = self.next()? else { return None };
                let Token::Ident(column) = self.next()? else { return None };
                let flipped = match op { ">" => "<", "<" => ">", ">=" => "<=", "<=" => ">=", other => other };
                let literal = match literal { Token::Number(value) => Literal::Number(value), Token::Text(value) => Literal::Text(value), _ => return None };
                Some(Filter::Compare(column, flipped, literal))
            }
            _ => None,
        }
    }
}

fn parse_filter(text: &str) -> Option<Filter> {
    let mut parser = Parser { tokens: tokenize(text)?, position: 0 };
    let filter = parser.or()?;
    (parser.position == parser.tokens.len()).then_some(filter)
}

/// Translates a filter so that the source keeps a superset of the rows the
/// filter keeps. A conjunction may drop parts it cannot translate; any other
/// untranslatable part rejects the whole filter.
fn translate(filter: &Filter, columns: &[DatasetColumn], dialect: &str) -> Option<String> {
    match filter {
        Filter::And(parts) => {
            let translated = parts.iter().filter_map(|part| translate(part, columns, dialect)).collect::<Vec<_>>();
            (!translated.is_empty()).then(|| format!("({})", translated.join(" AND ")))
        }
        Filter::Or(parts) => {
            let translated = parts.iter().map(|part| translate(part, columns, dialect)).collect::<Option<Vec<_>>>()?;
            Some(format!("({})", translated.join(" OR ")))
        }
        Filter::IsNull(name, negated) => {
            let column = column_named(columns, name)?;
            Some(format!("{} IS {}NULL", quote_source(dialect, &column.original_name), if *negated { "NOT " } else { "" }))
        }
        Filter::Compare(name, op, literal) => {
            let column = column_named(columns, name)?;
            let target = quote_source(dialect, &column.original_name);
            if *op == "=" {
                return Some(format!("{target} = {}", equality_literal(column, literal)?));
            }
            // Ordering and inequality only for numbers: text collations differ (case, accents, padding).
            match (source_kind(column), literal) {
                (Kind::Numeric, Literal::Number(value)) if is_plain_number(value) && column.data_type != "VARCHAR" =>
                    Some(format!("{target} {op} {value}")),
                _ => None,
            }
        }
        Filter::In(name, values) => {
            let column = column_named(columns, name)?;
            if values.len() > KEYS_PER_IN_LIST { return None; }
            let rendered = values.iter().map(|value| equality_literal(column, value)).collect::<Option<Vec<_>>>()?;
            Some(format!("{} IN ({})", quote_source(dialect, &column.original_name), rendered.join(", ")))
        }
    }
}

/// Column names a filter mentions, so their values are fetched even when the
/// filter itself is not pushed.
fn mentioned_columns(text: &str, columns: &[DatasetColumn]) -> Option<Vec<String>> {
    let tokens = tokenize(text)?;
    Some(tokens.into_iter().filter_map(|token| match token {
        Token::Ident(name) => column_named(columns, &name).map(|column| column.name.clone()),
        _ => None,
    }).collect())
}

// ---------------------------------------------------------------------------
// Phase 2: bind join keys from DuckDB's parse tree

#[derive(Debug)]
struct TableRef {
    pointer: String,
    name: String,
    alias: String,
    /// CTE name it refers to, or the linked relation it reads.
    target: RefTarget,
}

#[derive(Debug, PartialEq)]
enum RefTarget {
    Cte(String),
    Linked(String),
    Other,
}

struct TreeWalk<'a> {
    linked: &'a [String],
    refs: Vec<TableRef>,
    nested_cte: bool,
}

impl TreeWalk<'_> {
    fn walk(&mut self, value: &JsonValue, pointer: &str, visible_ctes: &[String], root: bool) {
        match value {
            JsonValue::Array(items) => {
                for (index, item) in items.iter().enumerate() {
                    self.walk(item, &format!("{pointer}/{index}"), visible_ctes, false);
                }
            }
            JsonValue::Object(object) => {
                if !root && object.get("cte_map").and_then(|map| map.get("map")).and_then(JsonValue::as_array).is_some_and(|map| !map.is_empty()) {
                    self.nested_cte = true;
                }
                if object.get("type").and_then(JsonValue::as_str) == Some("BASE_TABLE") {
                    let schema = object.get("schema_name").and_then(JsonValue::as_str).unwrap_or("").to_ascii_lowercase();
                    let catalog = object.get("catalog_name").and_then(JsonValue::as_str).unwrap_or("");
                    let name = object.get("table_name").and_then(JsonValue::as_str).unwrap_or("").to_string();
                    let lower = name.to_ascii_lowercase();
                    let target = if schema.is_empty() && catalog.is_empty() && visible_ctes.iter().any(|cte| cte.eq_ignore_ascii_case(&name)) {
                        RefTarget::Cte(lower)
                    } else if catalog.is_empty() && (schema.is_empty() || schema == "main" || schema == "local") && self.linked.iter().any(|linked| linked.eq_ignore_ascii_case(&name)) {
                        RefTarget::Linked(lower)
                    } else {
                        RefTarget::Other
                    };
                    let alias = object.get("alias").and_then(JsonValue::as_str).unwrap_or("").to_string();
                    self.refs.push(TableRef { pointer: pointer.to_string(), name, alias, target });
                }
                for (key, child) in object {
                    if root && key == "cte_map" { continue; }
                    self.walk(child, &format!("{pointer}/{}", key.replace('~', "~0").replace('/', "~1")), visible_ctes, false);
                }
            }
            _ => {}
        }
    }
}

fn is_passthrough_cte(body: &JsonValue, from_pointer_suffix: &str) -> bool {
    let empty = |key: &str| body.get(key).is_none_or(|value| value.is_null() || value.as_array().is_some_and(Vec::is_empty));
    let star_only = body.get("select_list").and_then(JsonValue::as_array).is_some_and(|items| items.len() == 1 && {
        let item = &items[0];
        item.get("class").and_then(JsonValue::as_str) == Some("STAR")
            && item.get("relation_name").and_then(JsonValue::as_str).unwrap_or("").is_empty()
            && ["exclude_list", "replace_list", "rename_list", "qualified_exclude_list"].iter()
                .all(|key| item.get(*key).is_none_or(|value| value.as_array().is_some_and(Vec::is_empty)))
            && item.get("expr").is_none_or(JsonValue::is_null)
            && item.get("columns").and_then(JsonValue::as_bool) != Some(true)
    });
    body.get("type").and_then(JsonValue::as_str) == Some("SELECT_NODE")
        && star_only
        && empty("modifiers") && empty("group_expressions") && empty("group_sets") && empty("having") && empty("qualify") && empty("sample")
        && from_pointer_suffix == "/from_table"
}

fn qualified_column(value: &JsonValue) -> Option<(String, String)> {
    if value.get("class").and_then(JsonValue::as_str) != Some("COLUMN_REF") { return None; }
    let names = value.get("column_names")?.as_array()?;
    match names.as_slice() {
        [qualifier, column] => Some((qualifier.as_str()?.to_string(), column.as_str()?.to_string())),
        _ => None,
    }
}

fn equalities(condition: &JsonValue) -> Vec<&JsonValue> {
    match condition.get("type").and_then(JsonValue::as_str) {
        Some("COMPARE_EQUAL") => vec![condition],
        Some("CONJUNCTION_AND") => condition.get("children").and_then(JsonValue::as_array)
            .map(|children| children.iter().filter(|child| child.get("type").and_then(JsonValue::as_str) == Some("COMPARE_EQUAL")).collect())
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// How the linked table joins the rest of the query, when the shape is one
/// this can prove (otherwise phase 1 alone applies).
#[derive(Debug)]
struct JoinPartner {
    /// The linked table's join column.
    linked_column: String,
    /// DuckDB query of the distinct keys that can reach the linked table, when
    /// every linked table it reads holds its rows already.
    key_sql: Option<String>,
    /// The other side when it is another linked table read directly: its
    /// relation name and join column.
    partner: Option<(String, String)>,
}

fn join_partner(reader: &Connection, sql: &str, relation_name: &str, linked: &[String], pending: &[String], columns: &[DatasetColumn]) -> Option<JoinPartner> {
    let serialized: String = reader.query_row("SELECT json_serialize_sql(?::VARCHAR)::VARCHAR", [sql], |row| row.get(0)).ok()?;
    let tree: JsonValue = serde_json::from_str(&serialized).ok()?;
    if tree.get("error").and_then(JsonValue::as_bool) != Some(false) { return None; }
    let statements = tree.get("statements")?.as_array()?;
    if statements.len() != 1 { return None; }
    let root = statements[0].get("node")?;
    if root.get("type").and_then(JsonValue::as_str) != Some("SELECT_NODE") { return None; }
    let ctes = root.get("cte_map").and_then(|map| map.get("map")).and_then(JsonValue::as_array).cloned().unwrap_or_default();
    let cte_names = ctes.iter().map(|cte| cte.get("key").and_then(JsonValue::as_str).map(str::to_owned)).collect::<Option<Vec<_>>>()?;

    let mut walk = TreeWalk { linked, refs: Vec::new(), nested_cte: false };
    walk.walk(root, "/root", &cte_names, true);
    for (index, cte) in ctes.iter().enumerate() {
        walk.walk(cte.get("value")?.get("query")?.get("node")?, &format!("/cte/{index}"), &cte_names[..index], false);
    }
    if walk.nested_cte { return None; }
    let relation = relation_name.to_ascii_lowercase();
    // Keys computed while another linked table is still empty would be wrong.
    let keys_blocked = walk.refs.iter().any(|item| matches!(&item.target, RefTarget::Linked(name)
        if *name != relation && pending.iter().any(|other| other.eq_ignore_ascii_case(name))));
    let direct = walk.refs.iter().filter(|item| item.target == RefTarget::Linked(relation.clone())).collect::<Vec<_>>();
    let [direct] = direct.as_slice() else { return None };

    // The join side is either the linked table itself or a `SELECT * FROM linked` CTE.
    let side = if let Some(rest) = direct.pointer.strip_prefix("/cte/") {
        let (index, suffix) = rest.split_once('/').map_or((rest, ""), |(index, suffix)| (index, suffix));
        let index = index.parse::<usize>().ok()?;
        let body = ctes.get(index)?.get("value")?.get("query")?.get("node")?;
        if !is_passthrough_cte(body, &format!("/{suffix}")) { return None; }
        let cte = cte_names.get(index)?.to_ascii_lowercase();
        let uses = walk.refs.iter().filter(|item| item.target == RefTarget::Cte(cte.clone())).collect::<Vec<_>>();
        let [single] = uses.as_slice() else { return None };
        *single
    } else {
        *direct
    };
    if !side.pointer.starts_with("/root/") { return None; }
    let (parent_pointer, position) = side.pointer.rsplit_once('/')?;
    let join = root.pointer(parent_pointer.strip_prefix("/root")?)?;
    if join.get("type").and_then(JsonValue::as_str) != Some("JOIN") || join.get("ref_type").and_then(JsonValue::as_str) != Some("REGULAR") {
        return None;
    }
    let join_type = join.get("join_type").and_then(JsonValue::as_str)?;
    let allowed = match position {
        "right" => matches!(join_type, "INNER" | "LEFT" | "SEMI" | "ANTI"),
        "left" => matches!(join_type, "INNER" | "RIGHT"),
        _ => false,
    };
    if !allowed { return None; }
    let other_position = if position == "right" { "left" } else { "right" };
    let other = join.get(other_position)?;
    let qualifier = if side.alias.is_empty() { side.name.clone() } else { side.alias.clone() };
    let (other_column, linked_column, other_qualified) = equalities(join.get("condition")?).into_iter().find_map(|equality| {
        let left = qualified_column(equality.get("left")?)?;
        let right = qualified_column(equality.get("right")?)?;
        let (mine, theirs_value) = if left.0.eq_ignore_ascii_case(&qualifier) && !right.0.eq_ignore_ascii_case(&qualifier) {
            (left, equality.get("right")?)
        } else if right.0.eq_ignore_ascii_case(&qualifier) && !left.0.eq_ignore_ascii_case(&qualifier) {
            (right, equality.get("left")?)
        } else {
            return None;
        };
        let column = column_named(columns, &mine.1)?;
        Some((theirs_value.clone(), column.name.clone(), qualified_column(theirs_value)))
    })?;

    let other_pointer = format!("{parent_pointer}/{other_position}");
    let partner = walk.refs.iter().find(|item| item.pointer == other_pointer).and_then(|item| match &item.target {
        RefTarget::Linked(name) if *name != relation => {
            let (other_qualifier, other_name) = other_qualified.as_ref()?;
            let item_qualifier = if item.alias.is_empty() { &item.name } else { &item.alias };
            other_qualifier.eq_ignore_ascii_case(item_qualifier).then(|| (name.clone(), other_name.clone()))
        }
        _ => None,
    });
    let key_sql = if keys_blocked { None } else { key_query(reader, root, other, other_column) };
    if key_sql.is_none() && partner.is_none() { return None; }
    Some(JoinPartner { linked_column, key_sql, partner })
}

fn key_query(reader: &Connection, root: &JsonValue, other: &JsonValue, other_column: JsonValue) -> Option<String> {

    let template: String = reader.query_row(
        "SELECT json_serialize_sql('SELECT DISTINCT omni_key_placeholder FROM omni_from_placeholder')::VARCHAR", [], |row| row.get(0)).ok()?;
    let mut template: JsonValue = serde_json::from_str(&template).ok()?;
    let node = template.pointer_mut("/statements/0/node")?;
    let mut key = other_column;
    key.as_object_mut()?.insert("alias".into(), JsonValue::String("omni_key".into()));
    node.as_object_mut()?.insert("select_list".into(), JsonValue::Array(vec![key]));
    node.as_object_mut()?.insert("from_table".into(), other.clone());
    node.as_object_mut()?.insert("cte_map".into(), root.get("cte_map")?.clone());
    reader.query_row("SELECT json_deserialize_sql(?::JSON)", [template.to_string()], |row| row.get(0)).ok()
}

const NUMERIC_KEY_TYPES: [&str; 12] = [
    "TINYINT", "SMALLINT", "INTEGER", "BIGINT", "HUGEINT", "UTINYINT", "USMALLINT", "UINTEGER", "UBIGINT", "UHUGEINT", "VARINT", "BIGNUM",
];

/// Source literals for the distinct keys, or None when there are too many or
/// their type does not compare the same way in the source.
fn bind_keys(reader: &Connection, key_sql: &str, column: &DatasetColumn) -> Result<Option<Vec<String>>, String> {
    let sql = format!(
        "SELECT CAST(omni_key AS VARCHAR), typeof(omni_key) FROM ({key_sql}) AS omni_keys WHERE omni_key IS NOT NULL LIMIT {}",
        MAX_BIND_KEYS + 1
    );
    let Ok(mut statement) = reader.prepare(&sql) else { return Ok(None) };
    let rows = statement.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))
        .map_err(|error| format!("failed to compute linked join keys: {error}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("failed to compute linked join keys: {error}"))?;
    if rows.len() > MAX_BIND_KEYS { return Ok(None); }
    let kind = source_kind(column);
    let mut keys = Vec::with_capacity(rows.len());
    for (value, key_type) in rows {
        let numeric_type = NUMERIC_KEY_TYPES.contains(&key_type.as_str()) || key_type.starts_with("DECIMAL");
        let literal = match kind {
            Kind::Numeric if numeric_type && is_plain_number(&value) => value,
            Kind::Numeric if key_type == "VARCHAR" && column.data_type == "VARCHAR" && is_canonical_number(&value) => value,
            Kind::Text if key_type == "VARCHAR" => quote_text(&value),
            _ => return Ok(None),
        };
        keys.push(literal);
    }
    // DISTINCT has no order; a stable order keeps the source SQL, and so the cache key, stable.
    keys.sort_unstable();
    Ok(Some(keys))
}

// ---------------------------------------------------------------------------
// Fetch plan and source SQL

struct FetchPlan {
    columns: Vec<DatasetColumn>,
    predicates: Vec<String>,
    /// Rows the query can use at most; the source is read no further.
    row_limit: Option<usize>,
    keys: Option<(DatasetColumn, Vec<String>)>,
    /// Join column and the source subquery of the other linked table's keys.
    semi: Option<(DatasetColumn, String)>,
}

/// The other linked tables of the query and which of them still hold no rows.
#[derive(Clone, Copy, Default)]
struct Linking<'a> {
    datasets: &'a [DatasetRef],
    pending: &'a [String],
}

#[cfg(test)]
fn plan_fetch(reader: &Connection, sql: &str, dataset: &DatasetRef, dialect: &str, linked: &[String], bind_join: bool) -> Result<FetchPlan, String> {
    plan_fetch_in(reader, sql, dataset, dialect, linked, Linking::default(), bind_join)
}

fn scan_predicates(scans: &[ScanUse], columns: &[DatasetColumn], dialect: &str) -> Vec<String> {
    match scans {
        [scan] => scan.filters.iter().filter_map(|filter| translate(&parse_filter(filter)?, columns, dialect)).collect(),
        _ => Vec::new(),
    }
}

/// `SELECT key FROM (partner source) WHERE <its pushed filters>`, when the
/// partner reads the same source connection and its key compares the same way.
fn semi_join_subquery(reader: &Connection, sql: &str, dataset: &DatasetRef, column: &DatasetColumn, dialect: &str, linking: Linking<'_>, partner: &(String, String)) -> Result<Option<String>, String> {
    let Some(other) = linking.datasets.iter().find(|other| other.relation_name.eq_ignore_ascii_case(&partner.0)) else { return Ok(None) };
    let same_source = other.linked && other.source_connection_id.is_some() && other.source_connection_id == dataset.source_connection_id
        && other.source_dialect == dataset.source_dialect;
    let (Some(other_sql), Some(other_column)) = (other.source_sql.as_deref(), column_named(&other.columns, &partner.1)) else { return Ok(None) };
    let kind = source_kind(column);
    if !same_source || kind == Kind::Other || source_kind(other_column) != kind { return Ok(None); }
    let (_, scans) = plan_scans(reader, sql, &other.relation_name)?;
    let predicates = scan_predicates(&scans, &other.columns, dialect);
    let other_sql = other_sql.trim().trim_end_matches(';').trim_end();
    let mut subquery = format!("SELECT {} FROM ({other_sql}) omni_semi", quote_source(dialect, &other_column.original_name));
    if !predicates.is_empty() { subquery.push_str(&format!(" WHERE {}", predicates.join(" AND "))); }
    Ok(Some(subquery))
}

fn plan_fetch_in(reader: &Connection, sql: &str, dataset: &DatasetRef, dialect: &str, linked: &[String], linking: Linking<'_>, bind_join: bool) -> Result<FetchPlan, String> {
    let (query_plan, scans) = plan_scans(reader, sql, &dataset.relation_name)?;
    let duplicates = dataset.columns.iter().enumerate()
        .any(|(index, column)| dataset.columns[..index].iter().any(|other| other.original_name.eq_ignore_ascii_case(&column.original_name)));
    let mut needed = Vec::<String>::new();
    let mut fetch_all = scans.is_empty() || duplicates;
    for scan in &scans {
        for name in &scan.projections {
            match column_named(&dataset.columns, name) {
                Some(column) => needed.push(column.name.clone()),
                None => fetch_all = true,
            }
        }
        for filter in scan.filters.iter().chain(&scan.optional_filters) {
            match mentioned_columns(filter, &dataset.columns) {
                Some(names) => needed.extend(names),
                // Columns of a filter that cannot be read must all be fetched.
                None => fetch_all = true,
            }
        }
    }
    let predicates = scan_predicates(&scans, &dataset.columns, dialect);
    let mut keys = None;
    let mut semi = None;
    if let Some(join) = bind_join.then(|| join_partner(reader, sql, &dataset.relation_name, linked, linking.pending, &dataset.columns)).flatten() {
        let column = column_named(&dataset.columns, &join.linked_column).cloned()
            .ok_or_else(|| "linked join column is unavailable".to_string())?;
        if let Some(key_sql) = &join.key_sql {
            keys = bind_keys(reader, key_sql, &column)?.map(|keys| (column.clone(), keys));
        }
        // Without usable keys (too many, or the partner holds no rows yet), the
        // source joins its own tables.
        if keys.is_none() {
            if let Some(partner) = &join.partner {
                semi = semi_join_subquery(reader, sql, dataset, &column, dialect, linking, partner)?.map(|subquery| (column.clone(), subquery));
            }
        }
        if keys.is_some() || semi.is_some() { needed.push(column.name.clone()); }
    }
    let mut columns = if fetch_all {
        dataset.columns.clone()
    } else {
        dataset.columns.iter().filter(|column| needed.iter().any(|name| name.eq_ignore_ascii_case(&column.name))).cloned().collect::<Vec<_>>()
    };
    if columns.is_empty() {
        // COUNT(*)-like uses still need one column to count rows.
        columns.push(dataset.columns.first().cloned().ok_or("linked table has no columns")?);
    }
    // Only when every filter reaches the source can its first rows stand for the answer.
    let row_limit = match scans.as_slice() {
        [scan] if keys.is_none() && semi.is_none() && predicates.len() == scan.filters.len() && plan_is_limited_scan(&query_plan, &dataset.relation_name) =>
            constant_row_limit(reader, sql),
        _ => None,
    };
    Ok(FetchPlan { columns, predicates, row_limit, keys, semi })
}

fn source_queries(dialect: &str, source_sql: &str, plan: &FetchPlan) -> Vec<String> {
    let source_sql = source_sql.trim().trim_end_matches(';').trim_end();
    let projection = plan.columns.iter().map(|column| quote_source(dialect, &column.original_name)).collect::<Vec<_>>().join(", ");
    let top = match (plan.row_limit, dialect) { (Some(limit), "sqlserver") => format!("TOP ({limit}) "), _ => String::new() };
    let base = format!("SELECT {top}{projection} FROM ({source_sql}) omni_src");
    let with_where = |extra: Option<String>| {
        let semi = plan.semi.as_ref().map(|(column, subquery)| format!("{} IN ({subquery})", quote_source(dialect, &column.original_name)));
        let conditions = plan.predicates.iter().cloned().chain(semi).chain(extra).collect::<Vec<_>>();
        let query = if conditions.is_empty() { base.clone() } else { format!("{base} WHERE {}", conditions.join(" AND ")) };
        // Dialects without a known row-limit clause are cut off while streaming instead.
        match (plan.row_limit, dialect) {
            (Some(limit), "oracle") => format!("{query} FETCH FIRST {limit} ROWS ONLY"),
            (Some(limit), "postgres" | "mysql" | "mariadb" | "sqlite" | "duckdb") => format!("{query} LIMIT {limit}"),
            _ => query,
        }
    };
    match &plan.keys {
        None => vec![with_where(None)],
        Some((column, keys)) => {
            let target = quote_source(dialect, &column.original_name);
            keys.chunks(KEYS_PER_IN_LIST * IN_LISTS_PER_QUERY).map(|chunk| {
                let lists = chunk.chunks(KEYS_PER_IN_LIST).map(|list| format!("{target} IN ({})", list.join(", "))).collect::<Vec<_>>();
                with_where(Some(format!("({})", lists.join(" OR "))))
            }).collect()
        }
    }
}

fn cache_key(connection_id: &str, queries: &[String], columns: &[DatasetColumn], row_limit: Option<usize>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(connection_id.as_bytes());
    if let Some(limit) = row_limit { hasher.update([2]); hasher.update(limit.to_le_bytes()); }
    for query in queries { hasher.update([0]); hasher.update(query.as_bytes()); }
    for column in columns { hasher.update([1]); hasher.update(column.name.as_bytes()); hasher.update(column.data_type.as_bytes()); }
    hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect()
}

// ---------------------------------------------------------------------------
// Execution

impl DataEngine {
    /// Fetches what `sql` needs from each linked table into `local.<name>` of
    /// `reader`, whose empty stand-ins (and every other relation) exist already.
    pub(super) fn materialize_linked(
        &self,
        reader: &Connection,
        sql: &str,
        datasets: &[DatasetRef],
        operation_id: &str,
        backend: Option<&Backend<'_>>,
        refresh: bool,
    ) -> Result<Vec<LinkedFetch>, String> {
        if datasets.is_empty() { return Ok(Vec::new()); }
        let backend = backend.ok_or("linked tables need the local backend")?;
        let names = datasets.iter().map(|dataset| dataset.relation_name.clone()).collect::<Vec<_>>();
        // The parse tree needs DuckDB's JSON extension; without it only phase 1 runs.
        let bind_join = reader.execute_batch("INSTALL json; LOAD json;").is_ok();
        let mut fetches = Vec::new();
        let mut pending = datasets.iter().collect::<Vec<_>>();
        while !pending.is_empty() {
            // One table at a time: a join with a table fetched already takes its
            // keys; otherwise the most filtered one goes first, to feed the rest.
            let pending_names = pending.iter().map(|dataset| dataset.relation_name.clone()).collect::<Vec<_>>();
            let linking = Linking { datasets, pending: &pending_names };
            let rank = |plan: &FetchPlan| (u8::from(plan.keys.is_some()), u8::from(plan.semi.is_some()), plan.predicates.len());
            let mut chosen: Option<(usize, FetchPlan)> = None;
            for (index, dataset) in pending.iter().enumerate() {
                let dialect = dataset.source_dialect.as_deref().unwrap_or("generic");
                let plan = plan_fetch_in(reader, sql, dataset, dialect, &names, linking, bind_join)?;
                let has_keys = plan.keys.is_some();
                if chosen.as_ref().is_none_or(|(_, best)| rank(&plan) > rank(best)) { chosen = Some((index, plan)); }
                if has_keys || pending.len() == 1 { break; }
            }
            let (index, plan) = chosen.ok_or("linked table plan is unavailable")?;
            let dataset = pending.remove(index);
            let connection_id = dataset.source_connection_id.as_deref().ok_or("linked table has no source connection")?;
            let source_sql = dataset.source_sql.as_deref().ok_or("linked table has no source query")?;
            let dialect = dataset.source_dialect.as_deref().unwrap_or("generic");
            let queries = source_queries(dialect, source_sql, &plan);
            let strategy = if plan.keys.is_some() { "keys" } else if plan.semi.is_some() { "join" } else if plan.row_limit.is_some() { "limited" } else if plan.predicates.is_empty() { "full" } else { "filtered" };
            let target = format!("local.{}", quote_identifier(&dataset.relation_name));
            let key = cache_key(connection_id, &queries, &plan.columns, plan.row_limit);
            let now = now_ms()?;
            let cached = if refresh { None } else {
                let cache = self.linked_cache.lock().map_err(|_| "linked cache lock is poisoned")?;
                cache.get(&key).filter(|entry| now.saturating_sub(entry.created_at_ms) < LINKED_CACHE_TTL_MS && entry.path.is_file())
                    .map(|entry| (entry.path.clone(), now.saturating_sub(entry.created_at_ms), entry.rows))
            };
            let column_list = plan.columns.iter().map(|column| quote_identifier(&column.name)).collect::<Vec<_>>().join(", ");
            let (rows, cached_age_ms) = if let Some((path, age, rows)) = cached {
                reader.execute_batch(&format!(
                    "INSERT INTO {target} ({column_list}) SELECT {column_list} FROM read_parquet('{}')",
                    path.to_string_lossy().replace('\'', "''")
                )).map_err(|error| format!("failed to read cached linked rows: {error}"))?;
                (rows, Some(age))
            } else {
                let staging = format!("omni_linked_fetch_{}", random_id()?.replace('-', ""));
                reader.execute_batch(&format!(
                    // A main-schema table: the appender does not see TEMP tables.
                    "CREATE TABLE main.{} ({})",
                    quote_identifier(&staging),
                    plan.columns.iter().map(|column| format!("{} {}", quote_identifier(&column.name), column.data_type)).collect::<Vec<_>>().join(", ")
                )).map_err(|error| format!("failed to stage linked rows: {error}"))?;
                let rows = self.stream_linked(reader, &staging, &plan.columns, connection_id, &queries, operation_id, backend, plan.row_limit)?;
                reader.execute_batch(&format!(
                    "INSERT INTO {target} ({column_list}) SELECT {column_list} FROM {}", quote_identifier(&staging)
                )).map_err(|error| format!("failed to stage linked rows: {error}"))?;
                self.cache_linked(reader, &staging, key, rows)?;
                let _ = reader.execute_batch(&format!("DROP TABLE {}", quote_identifier(&staging)));
                (rows, None)
            };
            fetches.push(LinkedFetch {
                relation_name: dataset.relation_name.clone(),
                rows,
                strategy,
                keys: plan.keys.as_ref().map(|(_, keys)| keys.len()),
                fetched_columns: plan.columns.len(),
                total_columns: dataset.columns.len(),
                cached_age_ms,
            });
        }
        Ok(fetches)
    }

    fn cache_linked(&self, reader: &Connection, staging: &str, key: String, rows: usize) -> Result<(), String> {
        let path = self._temp_directory.0.join(format!("linked-{}.parquet", random_id()?));
        if reader.execute_batch(&format!(
            "COPY {} TO '{}' (FORMAT PARQUET)", quote_identifier(staging), path.to_string_lossy().replace('\'', "''")
        )).is_err() {
            let _ = std::fs::remove_file(&path);
            return Ok(());
        }
        let mut cache = self.linked_cache.lock().map_err(|_| "linked cache lock is poisoned")?;
        if let Some(previous) = cache.insert(key, LinkedCacheEntry { path, created_at_ms: now_ms()?, rows }) {
            let _ = std::fs::remove_file(previous.path);
        }
        while cache.len() > LINKED_CACHE_MAX_ENTRIES {
            let Some(oldest) = cache.iter().min_by_key(|(_, entry)| entry.created_at_ms).map(|(key, _)| key.clone()) else { break };
            if let Some(entry) = cache.remove(&oldest) { let _ = std::fs::remove_file(entry.path); }
        }
        Ok(())
    }

    pub fn clear_linked_cache(&self) -> Result<usize, String> {
        let mut cache = self.linked_cache.lock().map_err(|_| "linked cache lock is poisoned")?;
        let count = cache.len();
        for (_, entry) in cache.drain() { let _ = std::fs::remove_file(entry.path); }
        Ok(count)
    }

    #[allow(clippy::too_many_arguments)]
    fn stream_linked(
        &self,
        reader: &Connection,
        staging: &str,
        columns: &[DatasetColumn],
        connection_id: &str,
        queries: &[String],
        operation_id: &str,
        backend: &Backend<'_>,
        row_limit: Option<usize>,
    ) -> Result<usize, String> {
        *self.source_cancellation.lock().map_err(|_| "source cancellation lock is poisoned")? = Some(SourceCancellation {
            operation_id: operation_id.to_string(), connection_id: connection_id.to_string(),
            backend_token: backend.token.to_string(), backend_port: backend.port,
        });
        let _source_guard = SourceCancellationGuard { slot: &self.source_cancellation };
        let client = reqwest::blocking::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(5))
            .timeout(std::time::Duration::from_secs(60 * 60))
            .build()
            .map_err(|error| format!("failed to create linked source client: {error}"))?;
        let mut appender = reader.appender(staging)
            .map_err(|error| format!("failed to open linked staging: {error}"))?;
        let mut rows = 0_usize;
        let mut bytes = 0_usize;
        'queries: for query in queries {
            let response = client.post(format!("http://127.0.0.1:{}/analysis/stream", backend.port))
                .bearer_auth(backend.token)
                .json(&serde_json::json!({ "connectionId": connection_id, "sql": query, "batchSize": LINKED_BATCH_SIZE }))
                .send()
                .map_err(|error| format!("failed to read linked table: {error}"))?;
            if !response.status().is_success() {
                let status = response.status();
                let detail = response.json::<JsonValue>().ok()
                    .and_then(|body| body.get("error").and_then(JsonValue::as_str).map(str::to_owned));
                return Err(format!("linked table query failed: {}", detail.unwrap_or_else(|| format!("HTTP {status}"))));
            }
            let mut reader_stream = BufReader::new(response);
            let mut complete = false;
            while let Some(message) = read_stream_message(&mut reader_stream)? {
                if self.cancel_requested.load(Ordering::Acquire) { return Err("analytical operation cancelled".to_string()); }
                match message {
                    StreamMessage::Batch { columns: source_columns, rows: batch } => {
                        if source_columns.len() != columns.len() {
                            return Err("linked table returned unexpected columns".to_string());
                        }
                        for row in batch {
                            // Dropping the response closes the stream, which stops the source query.
                            if row_limit.is_some_and(|limit| rows >= limit) { break 'queries; }
                            rows += 1;
                            validate_stream_row(&row, columns.len(), rows)?;
                            bytes = bytes.saturating_add(measure_row(&row)?);
                            if bytes > MAX_DATASET_BYTES {
                                return Err(format!("linked table rows exceed the {MAX_DATASET_BYTES} byte budget; add filters on it"));
                            }
                            append_row(&mut appender, &row, columns, rows)?;
                        }
                        self.update_progress(rows, rows, bytes);
                    }
                    StreamMessage::Complete => { complete = true; break; }
                    StreamMessage::Error { error } => return Err(format!("linked table query failed: {error}")),
                }
            }
            if !complete { return Err("linked table stream ended before completion".to_string()); }
        }
        appender.flush().map_err(|error| format!("failed to stage linked rows: {error}"))?;
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(name: &str, data_type: &str, source: &str) -> DatasetColumn {
        DatasetColumn { name: name.into(), original_name: name.into(), data_type: data_type.into(), source_data_type: source.into(), nullable: true }
    }

    fn columns() -> Vec<DatasetColumn> {
        vec![
            column("SK_DOCUMENTO", "VARCHAR", "number"),
            column("QTD", "BIGINT", "integer"),
            column("NM", "VARCHAR", "varchar2"),
            column("DT", "VARCHAR", "date"),
        ]
    }

    fn pushed(filter: &str) -> Option<String> {
        translate(&parse_filter(filter)?, &columns(), "oracle")
    }

    #[test]
    fn pushes_only_filters_the_source_evaluates_the_same_way() {
        assert_eq!(pushed("(NM = 'z')").as_deref(), Some("\"NM\" = 'z'"));
        assert_eq!(pushed("QTD>=10").as_deref(), Some("\"QTD\" >= 10"));
        assert_eq!(pushed("5 < QTD").as_deref(), Some("\"QTD\" > 5"));
        assert_eq!(pushed("((NM = 'z') OR (NM IS NULL))").as_deref(), Some("(\"NM\" = 'z' OR \"NM\" IS NULL)"));
        assert_eq!(pushed("SK_DOCUMENTO='42'").as_deref(), Some("\"SK_DOCUMENTO\" = 42"));
        assert_eq!(pushed("NM IN ('a', 'b')").as_deref(), Some("\"NM\" IN ('a', 'b')"));
        // Text ordering depends on collation; casts, functions and leading zeros are left to DuckDB.
        assert_eq!(pushed("NM >= 'a'"), None);
        assert_eq!(pushed("DT>='2024-01-01'::DATE"), None);
        assert_eq!(pushed("SK_DOCUMENTO='0042'"), None);
        assert_eq!(pushed("lower(NM) = 'a'"), None);
        assert_eq!(pushed("NM = ''"), None);
        // A disjunction is pushed whole or not at all; a conjunction may keep a part.
        assert_eq!(pushed("(NM = 'a') OR (NM >= 'b')"), None);
        assert_eq!(pushed("(NM = 'a') AND (NM >= 'b')").as_deref(), Some("(\"NM\" = 'a')"));
    }

    #[test]
    fn quotes_identifiers_for_each_dialect() {
        assert_eq!(quote_source("mysql", "a`b"), "`a``b`");
        assert_eq!(quote_source("sqlserver", "a]b"), "[a]]b]");
        assert_eq!(quote_source("oracle", "a\"b"), "\"a\"\"b\"");
    }

    #[test]
    fn splits_bind_join_keys_into_oracle_sized_in_lists() {
        let key = column("SK_DOCUMENTO", "VARCHAR", "number");
        let keys = (0..25_001).map(|value| value.to_string()).collect::<Vec<_>>();
        let plan = FetchPlan { columns: vec![key.clone()], predicates: vec!["\"NM\" = 'z'".into()], row_limit: None, keys: Some((key, keys)), semi: None };
        let queries = source_queries("oracle", "SELECT * FROM \"DW\".\"DIM\";", &plan);
        assert_eq!(queries.len(), 3);
        assert!(queries[0].starts_with("SELECT \"SK_DOCUMENTO\" FROM (SELECT * FROM \"DW\".\"DIM\") omni_src WHERE \"NM\" = 'z' AND (\"SK_DOCUMENTO\" IN (0, 1,"));
        assert_eq!(queries[0].matches(" IN (").count(), IN_LISTS_PER_QUERY);
        // 5,001 keys left: five full lists and one with a single key.
        assert_eq!(queries[2].matches(" IN (").count(), 6);
        let empty = FetchPlan { columns: vec![column("NM", "VARCHAR", "varchar2")], predicates: Vec::new(), row_limit: None, keys: Some((column("NM", "VARCHAR", "varchar2"), Vec::new())), semi: None };
        assert!(source_queries("oracle", "SELECT 1", &empty).is_empty());
    }

    fn reader_with(dim_columns: &str) -> Connection {
        let reader = Connection::open_in_memory().unwrap();
        reader.execute_batch(&format!("
            CREATE SCHEMA local;
            CREATE TABLE local.dim_documento ({dim_columns});
            CREATE VIEW main.dim_documento AS SELECT * FROM local.dim_documento;
            CREATE TABLE fact AS SELECT range AS SK_DOCUMENTO, range % 3 AS GRUPO FROM range(10);
        ")).unwrap();
        reader
    }

    fn dim_dataset() -> DatasetRef {
        DatasetRef {
            id: "d".into(), workspace_id: "federated".into(), name: "dim".into(), relation_name: "dim_documento".into(),
            columns: vec![column("SK_DOCUMENTO", "BIGINT", "number(10)"), column("NM", "VARCHAR", "varchar2"), column("OBS", "VARCHAR", "varchar2")],
            row_count: 0, approximate_bytes: 0, created_at_ms: 0, coverage: DatasetCoverage::Complete, selection: ImportSelection::Full,
            retained_target: None, scanned_rows: 0, source_total: None, source_connection_id: Some("oracle".into()),
            source_sql: Some("SELECT * FROM \"DW\".\"DIM_DOCUMENTO\"".into()), source_uri: None, source_started_at_ms: None,
            source_finished_at_ms: None, linked: true, source_dialect: Some("oracle".into()),
        }
    }

    #[test]
    fn plan_keeps_or_null_filters_and_fetches_filter_only_columns() {
        let reader = reader_with("SK_DOCUMENTO BIGINT, NM VARCHAR, OBS VARCHAR");
        let plan = plan_fetch(&reader,
            "SELECT d.SK_DOCUMENTO FROM dim_documento d WHERE d.NM = 'z' OR d.NM IS NULL",
            &dim_dataset(), "oracle", &["dim_documento".into()], false).unwrap();
        // Statistics of the empty stand-in must not reduce this to NM = 'z'.
        assert_eq!(plan.predicates, vec!["(\"NM\" = 'z' OR \"NM\" IS NULL)".to_string()]);
        assert_eq!(plan.columns.iter().map(|column| column.name.as_str()).collect::<Vec<_>>(), ["SK_DOCUMENTO", "NM"]);
    }

    /// A stand-in for the backend's /analysis/stream over a DuckDB "source"
    /// that holds DW.DIM_DOCUMENTO; numbers come back as text, like Oracle NUMBER.
    fn serve_source() -> (u16, std::sync::Arc<Mutex<Vec<String>>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let received = std::sync::Arc::new(Mutex::new(Vec::<String>::new()));
        let log = received.clone();
        std::thread::spawn(move || {
            let source = Connection::open_in_memory().unwrap();
            source.execute_batch("CREATE SCHEMA DW; CREATE TABLE DW.DIM_DOCUMENTO AS
                SELECT range AS SK_DOCUMENTO, 'doc ' || range AS NM, 'x' AS OBS FROM range(1, 1001);
                CREATE TABLE DW.DOC_ITEM AS SELECT range % 1000 + 1 AS SK_DOCUMENTO, 'item ' || range AS VL FROM range(3000)").unwrap();
            let types = |name: &str| if name == "SK_DOCUMENTO" { "number" } else { "varchar2" };
            for socket in listener.incoming() {
                let mut socket = socket.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0_u8; 65536];
                let body = loop {
                    let read = socket.read(&mut buffer).unwrap();
                    request.extend_from_slice(&buffer[..read]);
                    let text = String::from_utf8_lossy(&request).to_string();
                    if let Some((head, body)) = text.split_once("\r\n\r\n") {
                        let length = head.lines().find_map(|line| line.to_ascii_lowercase().strip_prefix("content-length:").map(|value| value.trim().parse::<usize>().unwrap())).unwrap();
                        if body.len() >= length { break body.to_string(); }
                    }
                };
                let input: JsonValue = serde_json::from_str(&body).unwrap();
                let sql = input["sql"].as_str().unwrap().to_string();
                log.lock().unwrap().push(sql.clone());
                let names = source.prepare(&format!("DESCRIBE {sql}")).unwrap()
                    .query_map([], |row| row.get::<_, String>(0)).unwrap().map(Result::unwrap).collect::<Vec<_>>();
                let casts = names.iter().map(|name| format!("CAST(\"{name}\" AS VARCHAR)")).collect::<Vec<_>>().join(", ");
                let rows = source.prepare(&format!("SELECT {casts} FROM ({sql}) omni_check")).unwrap()
                    .query_map([], |row| (0..names.len()).map(|index| row.get::<_, Option<String>>(index)).collect::<Result<Vec<_>, _>>()).unwrap()
                    .map(Result::unwrap).collect::<Vec<_>>();
                let columns = names.iter().map(|name| serde_json::json!({ "name": name, "dataType": types(name), "nullable": true })).collect::<Vec<_>>();
                write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nConnection: close\r\n\r\n").unwrap();
                writeln!(socket, "{}", serde_json::json!({ "type": "batch", "columns": columns, "rows": rows })).unwrap();
                writeln!(socket, "{{\"type\":\"complete\"}}").unwrap();
            }
        });
        (port, received)
    }

    #[test]
    fn s3_catalog_query_fetches_only_the_join_keys_of_a_linked_table_and_reuses_them() {
        let (port, received) = serve_source();
        let engine = DataEngine::open_in_memory().unwrap();
        let linked = engine.link_source(SourceLinkRequest {
            operation_id: "link-dim".into(), name: "dim_documento".into(), connection_id: "oracle".into(),
            sql: "SELECT * FROM \"DW\".\"DIM_DOCUMENTO\";".into(), dialect: "oracle".into(),
        }, "token", port).unwrap();
        assert!(linked.linked);
        assert_eq!(linked.columns.iter().map(|column| column.data_type.as_str()).collect::<Vec<_>>(), ["VARCHAR", "VARCHAR", "VARCHAR"]);
        engine.import_result(ImportResultRequest {
            operation_id: "fact".into(), workspace_id: "federated".into(), name: "fato".into(),
            columns: vec![ImportColumn { name: "id".into(), data_type: "INTEGER".into(), nullable: false }],
            rows: (1..=10).map(|id| vec![JsonValue::from(id)]).collect(), rows_more_available: false,
            source_connection_id: None, source_sql: None, selection: ImportSelection::Full,
        }).unwrap();
        let request = || S3CatalogQueryRequest {
            operation_id: "linked-query".into(), workspace_id: "s3".into(), sources: vec![],
            region: String::new(), endpoint: None, access_key_id: None, secret_access_key: None,
            sql: "WITH base AS (SELECT * FROM fato WHERE id % 3 = 1), dim_Documento AS (select * from \"dim_documento\") \
                  SELECT m.id, d.NM FROM base m LEFT JOIN dim_Documento d ON d.SK_DOCUMENTO = m.id ORDER BY m.id".into(),
            limit: 100, refresh_linked: false,
        };
        let expected = [1, 4, 7, 10].map(|id| vec![JsonValue::from(id), JsonValue::from(format!("doc {id}"))]).to_vec();

        let first = engine.query_s3_catalog(request(), Some(("token", port))).unwrap();
        assert_eq!(first.rows, expected);
        let fetch = &first.linked_fetches[0];
        assert_eq!((fetch.rows, fetch.fetched_columns, fetch.total_columns, fetch.cached_age_ms), (4, 2, 3, None));
        let json_available = Connection::open_in_memory().unwrap().execute_batch("INSTALL json; LOAD json;").is_ok();
        let sent = received.lock().unwrap().last().cloned().unwrap();
        if json_available {
            assert_eq!(fetch.strategy, "keys");
            assert!(sent.contains("\"SK_DOCUMENTO\" IN (") && !sent.contains("OBS"), "{sent}");
        }

        // The same query within the TTL reuses the fetched rows; refresh reads the source again.
        let requests = received.lock().unwrap().len();
        let second = engine.query_s3_catalog(request(), Some(("token", port))).unwrap();
        assert_eq!(second.rows, expected);
        assert!(second.linked_fetches[0].cached_age_ms.is_some());
        assert_eq!(received.lock().unwrap().len(), requests);
        let refreshed = engine.query_s3_catalog(S3CatalogQueryRequest { refresh_linked: true, ..request() }, Some(("token", port))).unwrap();
        assert_eq!(refreshed.rows, expected);
        assert_eq!(received.lock().unwrap().len(), requests + 1);

        // The local DuckDB tab has no rows for it and says so instead of returning nothing.
        let error = engine.query(QueryRequest {
            operation_id: "local-linked".into(), workspace_id: "local-duckdb".into(), sql: "SELECT * FROM dim_documento".into(), limit: 10,
        }).unwrap_err();
        assert!(error.contains("linked table"), "{error}");
    }

    #[test]
    fn a_plain_limit_reaches_the_source_and_anything_else_reads_all_rows() {
        let reader = reader_with("SK_DOCUMENTO BIGINT, NM VARCHAR, OBS VARCHAR");
        if reader.execute_batch("INSTALL json; LOAD json;").is_err() { return; }
        let limit = |sql: &str| plan_fetch(&reader, sql, &dim_dataset(), "oracle", &["dim_documento".into()], false).unwrap();
        let plan = limit("SELECT NM FROM dim_documento FETCH FIRST 5 ROWS ONLY");
        assert_eq!(plan.row_limit, Some(5));
        assert_eq!(source_queries("oracle", "SELECT * FROM DW.DIM", &plan), ["SELECT \"NM\" FROM (SELECT * FROM DW.DIM) omni_src FETCH FIRST 5 ROWS ONLY"]);
        assert_eq!(source_queries("sqlserver", "SELECT * FROM DIM", &plan), ["SELECT TOP (5) [NM] FROM (SELECT * FROM DIM) omni_src"]);
        let filtered = limit("SELECT * FROM dim_documento WHERE NM = 'a' LIMIT 3 OFFSET 2");
        assert_eq!((filtered.row_limit, filtered.predicates.len()), (Some(5), 1));
        for sql in [
            "SELECT * FROM dim_documento ORDER BY NM LIMIT 3",
            "SELECT count(*) FROM dim_documento LIMIT 3",
            "SELECT * FROM dim_documento WHERE lower(NM) = 'a' LIMIT 3",
            "SELECT * FROM dim_documento d JOIN fact f ON f.SK_DOCUMENTO = d.SK_DOCUMENTO LIMIT 3",
            "SELECT DISTINCT NM FROM dim_documento LIMIT 3",
            "SELECT * FROM dim_documento",
        ] {
            assert_eq!(limit(sql).row_limit, None, "{sql}");
        }
    }

    #[test]
    fn bind_join_reads_keys_through_a_passthrough_cte() {
        let reader = reader_with("SK_DOCUMENTO BIGINT, NM VARCHAR, OBS VARCHAR");
        if reader.execute_batch("INSTALL json; LOAD json;").is_err() { return; }
        let sql = "WITH base AS (SELECT * FROM fact WHERE GRUPO = 1), \
                   dim_Documento AS (select * from \"dim_documento\") \
                   SELECT m.*, d.NM FROM base m LEFT JOIN dim_Documento d ON d.SK_DOCUMENTO = m.SK_DOCUMENTO";
        let plan = plan_fetch(&reader, sql, &dim_dataset(), "oracle", &["dim_documento".into()], true).unwrap();
        let (key, mut keys) = plan.keys.expect("bind join keys");
        keys.sort();
        assert_eq!(key.name, "SK_DOCUMENTO");
        assert_eq!(keys, ["1", "4", "7"]);

        // The linked table on the preserved side of an outer join needs every row.
        let preserved = "SELECT * FROM dim_documento d LEFT JOIN fact f ON d.SK_DOCUMENTO = f.SK_DOCUMENTO";
        assert!(plan_fetch(&reader, preserved, &dim_dataset(), "oracle", &["dim_documento".into()], true).unwrap().keys.is_none());
        // Two references to the linked table could need different rows.
        let twice = "SELECT * FROM fact f JOIN dim_documento a ON a.SK_DOCUMENTO = f.SK_DOCUMENTO JOIN dim_documento b ON b.SK_DOCUMENTO = f.GRUPO";
        assert!(plan_fetch(&reader, twice, &dim_dataset(), "oracle", &["dim_documento".into()], true).unwrap().keys.is_none());
    }

    fn item_dataset(connection: &str) -> DatasetRef {
        DatasetRef {
            id: "i".into(), relation_name: "doc_item".into(), name: "item".into(),
            columns: vec![column("SK_DOCUMENTO", "VARCHAR", "number"), column("VL", "VARCHAR", "varchar2")],
            source_connection_id: Some(connection.into()), source_sql: Some("SELECT * FROM \"DW\".\"DOC_ITEM\"".into()),
            ..dim_dataset()
        }
    }

    #[test]
    fn a_join_of_two_linked_tables_of_one_source_runs_in_the_source() {
        let reader = reader_with("SK_DOCUMENTO BIGINT, NM VARCHAR, OBS VARCHAR");
        if reader.execute_batch("INSTALL json; LOAD json;").is_err() { return; }
        reader.execute_batch("CREATE TABLE local.doc_item (SK_DOCUMENTO VARCHAR, VL VARCHAR); CREATE VIEW main.doc_item AS SELECT * FROM local.doc_item;").unwrap();
        let names = ["dim_documento".to_string(), "doc_item".to_string()];
        let sql = "SELECT d.NM, i.VL FROM dim_documento d JOIN doc_item i ON i.SK_DOCUMENTO = d.SK_DOCUMENTO WHERE d.NM = 'z'";
        let plan_item = |datasets: &[DatasetRef], pending: &[String]| {
            plan_fetch_in(&reader, sql, &datasets[1], "oracle", &names, Linking { datasets, pending }, true).unwrap()
        };

        // Both still empty: the item rows are joined to the filtered documents in the source.
        let same = [dim_dataset(), item_dataset("oracle")];
        let plan = plan_item(&same, &names);
        assert!(plan.keys.is_none());
        assert_eq!(source_queries("oracle", "SELECT * FROM \"DW\".\"DOC_ITEM\"", &plan), [
            "SELECT \"SK_DOCUMENTO\", \"VL\" FROM (SELECT * FROM \"DW\".\"DOC_ITEM\") omni_src WHERE \"SK_DOCUMENTO\" IN \
             (SELECT \"SK_DOCUMENTO\" FROM (SELECT * FROM \"DW\".\"DIM_DOCUMENTO\") omni_semi WHERE \"NM\" = 'z')"
        ]);
        // Another connection cannot join in the source.
        assert!(plan_item(&[dim_dataset(), item_dataset("postgres")], &names).semi.is_none());

        // Once the documents are fetched, their keys go instead.
        reader.execute_batch("INSERT INTO local.dim_documento VALUES (7, 'z', 'x'), (9, 'z', 'x')").unwrap();
        let (_, mut keys) = plan_item(&same, &names[1..]).keys.expect("keys from the fetched documents");
        keys.sort();
        assert_eq!(keys, ["7", "9"]);
    }

    #[test]
    fn s3_catalog_query_over_two_linked_tables_fetches_only_joined_rows() {
        let (port, received) = serve_source();
        let engine = DataEngine::open_in_memory().unwrap();
        for (name, table) in [("dim_documento", "DIM_DOCUMENTO"), ("doc_item", "DOC_ITEM")] {
            engine.link_source(SourceLinkRequest {
                operation_id: format!("link-{name}"), name: name.into(), connection_id: "oracle".into(),
                sql: format!("SELECT * FROM \"DW\".\"{table}\""), dialect: "oracle".into(),
            }, "token", port).unwrap();
        }
        let requests = received.lock().unwrap().len();
        let result = engine.query_s3_catalog(S3CatalogQueryRequest {
            operation_id: "two-linked".into(), workspace_id: "s3".into(), sources: vec![],
            region: String::new(), endpoint: None, access_key_id: None, secret_access_key: None,
            sql: "SELECT d.NM, i.VL FROM dim_documento d JOIN doc_item i ON i.SK_DOCUMENTO = d.SK_DOCUMENTO \
                  WHERE d.NM = 'doc 7' ORDER BY i.VL".into(),
            limit: 100, refresh_linked: false,
        }, Some(("token", port))).unwrap();
        assert_eq!(result.rows, ["item 1006", "item 2006", "item 6"].map(|item| vec![JsonValue::from("doc 7"), JsonValue::from(item)]).to_vec());
        let rows = result.linked_fetches.iter().map(|fetch| (fetch.relation_name.as_str(), fetch.rows)).collect::<Vec<_>>();
        assert!(rows.contains(&("dim_documento", 1)) && rows.contains(&("doc_item", 3)), "{rows:?}");
        if Connection::open_in_memory().unwrap().execute_batch("INSTALL json; LOAD json;").is_ok() {
            let sent = received.lock().unwrap()[requests..].join("\n");
            // The filtered documents go first, joined to the items in the source; the items then take their keys.
            assert!(sent.contains("omni_semi") && sent.contains("\"SK_DOCUMENTO\" IN (7)"), "{sent}");
        }
    }
}
