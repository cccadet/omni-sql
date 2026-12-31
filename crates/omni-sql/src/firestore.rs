//! Reads one SELECT as a Firestore query, without running anything. The
//! driver turns the result into the API's `StructuredQuery`.
//!
//! Supported: one collection, fields and aliases, comparisons, AND/OR/NOT,
//! IN, BETWEEN, LIKE 'prefix%', IS NULL, `ARRAY_CONTAINS`, ORDER BY, LIMIT,
//! OFFSET, and COUNT(*), SUM and AVG over the whole result. Anything else
//! fails with a reason instead of being dropped.
//!
//! `FROM "users/alice/orders"` reads the subcollection of one document and
//! `FROM "*/orders"` every collection with that name.

use std::collections::BTreeSet;

use polyglot_sql::DialectType;
use serde_json::Value;

use crate::mongo_sql::{at, is, items, present, s};

type R<T> = Result<T, String>;

fn fail<T>(reason: impl std::fmt::Display) -> R<T> {
    Err(format!("Firestore: {reason}"))
}

/// The field with a document's id.
pub const NAME: &str = "__name__";
/// Aggregates the API takes in one query.
const MAX_AGGREGATES: usize = 5;

/// A field, by the names from the document down to it.
pub type Path = Vec<String>;

#[derive(Debug, Clone, PartialEq)]
pub enum Literal {
    Null,
    Bool(bool),
    Int(i64),
    Double(f64),
    Text(String),
    /// The text of a `TIMESTAMP '…'` or `DATE '…'`.
    Time(String),
    List(Vec<Literal>),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Filter {
    And(Vec<Filter>),
    Or(Vec<Filter>),
    /// `op` as the API names it.
    Field { path: Path, op: &'static str, value: Literal },
    Unary { path: Path, op: &'static str },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Output {
    pub path: Path,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Aggregate {
    /// `count`, `sum` or `avg`.
    pub kind: &'static str,
    pub path: Option<Path>,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FirestoreQuery {
    pub database: Option<String>,
    /// The document a subcollection belongs to; empty for a root collection.
    pub parent: Vec<String>,
    pub collection: String,
    /// Every collection of this name, at any depth.
    pub group: bool,
    /// `None`: every field.
    pub columns: Option<Vec<Output>>,
    pub aggregates: Vec<Aggregate>,
    pub filter: Option<Filter>,
    /// Field and whether it is descending.
    pub order: Vec<(Path, bool)>,
    pub limit: Option<u64>,
    pub offset: u64,
}

/// A path as the API writes it: names other than plain identifiers in backticks.
pub fn field_path(path: &[String]) -> String {
    let plain = |n: &str| !n.is_empty() && !n.starts_with(|c: char| c.is_ascii_digit()) && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    path.iter()
        .map(|n| if plain(n) { n.clone() } else { format!("`{}`", n.replace('\\', "\\\\").replace('`', "\\`")) })
        .collect::<Vec<_>>()
        .join(".")
}

impl Filter {
    fn each<'a>(&'a self, visit: &mut impl FnMut(&'a Path, &'static str, Option<&'a Literal>)) {
        match self {
            Filter::And(all) | Filter::Or(all) => all.iter().for_each(|f| f.each(visit)),
            Filter::Field { path, op, value } => visit(path, op, Some(value)),
            Filter::Unary { path, op } => visit(path, op, None),
        }
    }

    fn shape(&self) -> String {
        match self {
            Filter::And(all) => format!("({})", all.iter().map(Self::shape).collect::<Vec<_>>().join("&")),
            Filter::Or(all) => format!("({})", all.iter().map(Self::shape).collect::<Vec<_>>().join("|")),
            Filter::Field { path, op, .. } | Filter::Unary { path, op } => format!("{} {op}", field_path(path)),
        }
    }

    /// Whether some text it compares with looks like a date: text never
    /// equals a timestamp.
    pub fn compares_date_text(&self) -> bool {
        let date = |v: &Literal| matches!(v, Literal::Text(t) if t.len() >= 10 && t.bytes().take(10).enumerate().all(|(i, b)| if matches!(i, 4 | 7) { b == b'-' } else { b.is_ascii_digit() }));
        let mut found = false;
        self.each(&mut |_, _, value| found |= value.is_some_and(|v| date(v) || matches!(v, Literal::List(l) if l.iter().any(date))));
        found
    }
}

fn is_inequality(op: &str) -> bool {
    !matches!(op, "EQUAL" | "IN" | "ARRAY_CONTAINS" | "ARRAY_CONTAINS_ANY" | "IS_NULL")
}

impl FirestoreQuery {
    /// The order the server applies: the query's own, then the fields of
    /// inequalities, then the document's name, in the last direction given.
    pub fn full_order(&self) -> Vec<(Path, bool)> {
        let mut order = self.order.clone();
        let last = order.last().is_some_and(|(_, desc)| *desc);
        let mut more = BTreeSet::new();
        if let Some(f) = &self.filter {
            f.each(&mut |path, op, _| {
                if is_inequality(op) && path[0] != NAME {
                    more.insert((field_path(path), path.clone()));
                }
            });
        }
        for (_, path) in more {
            if !order.iter().any(|(p, _)| *p == path) {
                order.push((path, last));
            }
        }
        if !order.iter().any(|(p, _)| p[0] == NAME) {
            order.push((vec![NAME.into()], last));
        }
        order
    }

    /// Whether it may need an index that Firestore does not keep by itself:
    /// it keeps one per field, and joins those of equalities.
    pub fn may_need_index(&self) -> bool {
        let mut fields = BTreeSet::new();
        let (mut ranges, mut arrays) = (!self.order.is_empty(), false);
        if let Some(f) = &self.filter {
            f.each(&mut |path, op, _| {
                fields.insert(field_path(path));
                ranges |= is_inequality(op);
                arrays |= op.starts_with("ARRAY");
            });
        }
        fields.extend(self.order.iter().map(|(p, _)| field_path(p)));
        fields.extend(self.aggregates.iter().filter_map(|a| a.path.as_deref().map(field_path)));
        let summed = self.aggregates.iter().any(|a| a.path.is_some());
        if self.group {
            return !fields.is_empty();
        }
        (fields.len() > 1 && (ranges || summed)) || (arrays && ranges)
    }

    /// The query without its values: queries of one shape use the same indexes.
    pub fn shape(&self) -> String {
        let order: Vec<String> = self.order.iter().map(|(p, desc)| format!("{}{}", field_path(p), if *desc { " desc" } else { "" })).collect();
        let sums: Vec<String> = self.aggregates.iter().map(|a| format!("{} {}", a.kind, a.path.as_deref().map(field_path).unwrap_or_default())).collect();
        format!("{}{} {} [{}] {{{}}}", if self.group { "*/" } else { "" }, self.collection, self.filter.as_ref().map(Filter::shape).unwrap_or_default(), order.join(","), sums.join(","))
    }

    /// Whether it shows every field of a whole root collection's documents.
    pub fn shows_all_fields(&self) -> bool {
        self.columns.is_none() && self.aggregates.is_empty() && self.parent.is_empty() && !self.group
    }
}

/// `sql` with a LIMIT, when it is a query without one.
pub fn with_limit(sql: &str, limit: u64) -> Option<String> {
    let q = firestore_query(sql).ok()?;
    if q.limit.is_some() || q.offset > 0 || !q.aggregates.is_empty() {
        return None;
    }
    // On its own line: the last one may end in a comment.
    let text = sql.trim_end();
    let limited = format!("{}\nLIMIT {limit}", text.strip_suffix(';').unwrap_or(text).trim_end());
    firestore_query(&limited).is_ok_and(|q| q.limit == Some(limit)).then_some(limited)
}

/// Reads one SELECT.
pub fn firestore_query(sql: &str) -> R<FirestoreQuery> {
    if sql.trim().is_empty() || sql.len() > 100_000 {
        return fail("write one SELECT of at most 100 KB");
    }
    let parsed = polyglot_sql::parse(sql, DialectType::Generic).map_err(|e| format!("Firestore: write one valid SELECT. {e}"))?;
    if parsed.len() != 1 {
        return fail("write one SELECT at a time");
    }
    let ast = serde_json::to_value(&parsed[0]).map_err(|e| format!("Firestore: {e}"))?;
    let Some(select) = ast.get("select") else {
        return fail("this connection only reads: write one SELECT");
    };
    for (key, value) in select.as_object().into_iter().flatten() {
        let known = ["expressions", "from", "where_clause", "order_by", "limit", "offset", "leading_comments", "post_select_comments"].contains(&key.as_str());
        if !known && present(value) {
            return match key.as_str() {
                "joins" | "lateral_views" => fail("it has no JOIN; query one collection at a time"),
                "group_by" | "having" => fail("it has no GROUP BY; COUNT(*), SUM and AVG work over the whole result. Use Analyze locally to group"),
                "with" => fail("CTEs are not supported"),
                "distinct" | "distinct_on" => fail("DISTINCT is not supported"),
                _ => fail(format!("clause {key} is not supported")),
            };
        }
    }
    let sources = items(at(select, &["from", "expressions"]));
    if sources.len() != 1 || !is(&sources[0], "table") {
        return fail("FROM must name one collection, without subqueries");
    }
    let table = &sources[0]["table"];
    if ["catalog", "when", "only", "final_", "column_aliases", "hints", "table_sample"].iter().any(|k| present(&table[*k])) {
        return fail("unsupported data source");
    }
    let name = s(table, &["name", "name"]).unwrap_or_default();
    let (parent, collection, group) = source(name)?;
    let reader = Reader { qualifier: s(table, &["alias", "name"]).unwrap_or(name).to_string() };

    let (mut columns, mut aggregates, mut star) = (vec![], vec![], false);
    for e in items(&select["expressions"]) {
        let aliased = is(e, "alias");
        let value = if aliased { &e["alias"]["this"] } else { e };
        let alias = aliased.then(|| s(e, &["alias", "alias", "name"]).unwrap_or_default().to_string());
        if is(value, "star") {
            let opts = &value["star"];
            if aliased || ["except", "replace", "rename"].iter().any(|k| present(&opts[*k])) {
                return fail("SELECT * takes no alias or modifiers");
            }
            star = true;
        } else if let Some((kind, path)) = reader.aggregate(value)? {
            let name = alias.unwrap_or_else(|| format!("{}({})", kind.to_uppercase(), path.as_ref().map_or("*".into(), |p| p.join("."))));
            aggregates.push(Aggregate { kind, path, name });
        } else {
            let path = reader.path(value).or_else(|_| fail("select fields, or COUNT(*), SUM and AVG"))?;
            columns.push(Output { name: alias.unwrap_or_else(|| path.join(".")), path });
        }
    }
    if star as usize + (!columns.is_empty()) as usize + (!aggregates.is_empty()) as usize != 1 {
        return fail("select either *, or fields, or aggregates");
    }
    if aggregates.len() > MAX_AGGREGATES {
        return fail(format!("at most {MAX_AGGREGATES} aggregates in one query"));
    }
    let filter = match select["where_clause"].get("this") {
        Some(w) => Some(reader.predicate(w, false)?),
        None => None,
    };
    let mut order: Vec<(Path, bool)> = vec![];
    for o in items(at(select, &["order_by", "expressions"])) {
        if !o["nulls_first"].is_null() {
            return fail("explicit NULLS FIRST/LAST is not supported");
        }
        let mut path = reader.path(&o["this"]).or_else(|_| fail("ORDER BY takes fields"))?;
        if let [name] = path.as_slice()
            && let Some(c) = columns.iter().find(|c| c.name == *name)
        {
            path = c.path.clone();
        }
        if !order.iter().any(|(p, _)| *p == path) {
            order.push((path, o["desc"].as_bool() == Some(true)));
        }
    }
    let count = |clause: &str| -> R<Option<u64>> {
        let v = &select[clause]["this"];
        if v.is_null() {
            return Ok(None);
        }
        match literal(v) {
            Ok(Literal::Int(n)) if n >= 0 && !present(&select[clause]["percent"]) => Ok(Some(n as u64)),
            _ => fail(format!("{} must be a non-negative integer", clause.to_uppercase())),
        }
    };
    let (limit, offset) = (count("limit")?, count("offset")?.unwrap_or(0));
    if !aggregates.is_empty() && (!order.is_empty() || limit.is_some() || offset > 0) {
        return fail("aggregates give one row: remove ORDER BY, LIMIT and OFFSET");
    }
    Ok(FirestoreQuery {
        database: s(table, &["schema", "name"]).map(str::to_string),
        parent,
        collection,
        group,
        columns: (!star && aggregates.is_empty()).then_some(columns),
        aggregates,
        filter,
        order,
        limit,
        offset,
    })
}

/// Parent document, collection and whether it is a collection group.
fn source(name: &str) -> R<(Vec<String>, String, bool)> {
    let mut parts: Vec<String> = name.split('/').map(str::to_string).collect();
    if parts.iter().any(|p| p.is_empty() || p == "." || p == "..") {
        return fail("invalid collection name");
    }
    let collection = parts.pop().unwrap_or_default();
    if parts == ["*"] {
        return Ok((vec![], collection, true));
    }
    if !parts.len().is_multiple_of(2) {
        return fail("a subcollection is \"collection/document/subcollection\"; \"*/name\" reads every collection of that name");
    }
    Ok((parts, collection, false))
}

fn literal(e: &Value) -> R<Literal> {
    if is(e, "null") {
        return Ok(Literal::Null);
    }
    if let Some(b) = at(e, &["boolean", "value"]).as_bool() {
        return Ok(Literal::Bool(b));
    }
    if is(e, "paren") {
        return literal(at(e, &["paren", "this"]));
    }
    if is(e, "neg") {
        return match literal(at(e, &["neg", "this"]))? {
            Literal::Int(n) => Ok(Literal::Int(-n)),
            Literal::Double(n) => Ok(Literal::Double(-n)),
            _ => fail("a negative literal must be numeric"),
        };
    }
    if is(e, "cast")
        && let Ok(Literal::Text(t)) = literal(at(e, &["cast", "this"]))
        && at(e, &["cast", "to"]).to_string().to_ascii_lowercase().contains("timestamp")
    {
        return Ok(Literal::Time(t));
    }
    let value = s(e, &["literal", "value"]).unwrap_or_default();
    match s(e, &["literal", "literal_type"]) {
        Some("string") => Ok(Literal::Text(value.to_string())),
        Some("timestamp" | "date" | "datetime") => Ok(Literal::Time(value.to_string())),
        Some("number") => match (value.parse::<i64>(), value.parse::<f64>()) {
            (Ok(n), _) => Ok(Literal::Int(n)),
            (_, Ok(n)) if n.is_finite() && value.contains(['.', 'e', 'E']) => Ok(Literal::Double(n)),
            _ => fail(format!("the number {value} is out of range")),
        },
        _ => fail("compare fields with text, numbers, booleans or TIMESTAMP '…'"),
    }
}

/// The first text after every text that starts with `prefix`.
fn after_prefix(prefix: &str) -> Option<String> {
    let mut chars: Vec<char> = prefix.chars().collect();
    while let Some(last) = chars.pop() {
        // Surrogates are not characters.
        let next = if last == '\u{d7ff}' { Some('\u{e000}') } else { char::from_u32(last as u32 + 1) };
        if let Some(next) = next {
            chars.push(next);
            return Some(chars.into_iter().collect());
        }
    }
    None
}

struct Reader {
    /// The collection's alias or name, which may come before a field.
    qualifier: String,
}

impl Reader {
    fn path(&self, e: &Value) -> R<Path> {
        fn names(e: &Value) -> Option<Path> {
            if let Some(c) = e.get("column") {
                let mut out: Path = s(c, &["table", "name"]).map(str::to_string).into_iter().collect();
                out.push(s(c, &["name", "name"])?.to_string());
                return Some(out);
            }
            let dot = e.get("dot")?;
            let mut out = names(&dot["this"])?;
            out.push(s(dot, &["field", "name"])?.to_string());
            Some(out)
        }
        let Some(mut path) = names(e).filter(|p| p.iter().all(|n| !n.is_empty() && n != "*")) else {
            return fail("only fields are supported here, not expressions");
        };
        if path.len() > 1 && path[0] == self.qualifier {
            path.remove(0);
        }
        Ok(path)
    }

    fn aggregate(&self, e: &Value) -> R<Option<(&'static str, Option<Path>)>> {
        for kind in ["count", "sum", "avg", "min", "max"] {
            let Some(v) = e.get(kind) else { continue };
            if present(&v["distinct"]) || !v["filter"].is_null() || !items(&v["order_by"]).is_empty() {
                return fail("DISTINCT, FILTER and ORDER BY inside aggregates are not supported");
            }
            return match kind {
                "count" if v["star"].as_bool() == Some(true) => Ok(Some((kind, None))),
                "count" => fail("it counts documents, not values: use COUNT(*), with a filter if needed"),
                "min" | "max" => fail("it has no MIN or MAX: use ORDER BY the field with LIMIT 1"),
                _ => Ok(Some((kind, Some(self.path(&v["this"])?)))),
            };
        }
        Ok(None)
    }

    fn compare(&self, path: Path, op: &'static str, value: Literal) -> R<Filter> {
        if value == Literal::Null {
            return fail("use IS NULL or IS NOT NULL");
        }
        Ok(Filter::Field { path, op, value })
    }

    fn predicate(&self, e: &Value, negated: bool) -> R<Filter> {
        if is(e, "paren") {
            return self.predicate(at(e, &["paren", "this"]), negated);
        }
        if is(e, "not") {
            return self.predicate(at(e, &["not", "this"]), !negated);
        }
        for kind in ["and", "or"] {
            let Some(node) = e.get(kind) else { continue };
            let and = (kind == "and") != negated;
            let mut all = vec![];
            for side in ["left", "right"] {
                // One list for a AND b AND c.
                match self.predicate(&node[side], negated)? {
                    Filter::And(more) if and => all.extend(more),
                    Filter::Or(more) if !and => all.extend(more),
                    one => all.push(one),
                }
            }
            return Ok(if and { Filter::And(all) } else { Filter::Or(all) });
        }
        if let Some(node) = e.get("is_null") {
            let not = node["not"].as_bool().unwrap_or(false) != negated;
            return Ok(Filter::Unary { path: self.path(&node["this"])?, op: if not { "IS_NOT_NULL" } else { "IS_NULL" } });
        }
        if let Some(node) = e.get("in") {
            if present(&node["query"]) || present(&node["unnest"]) || items(&node["expressions"]).is_empty() {
                return fail("IN needs a list of values");
            }
            let mut list = items(&node["expressions"]).iter().map(literal).collect::<R<Vec<_>>>()?;
            let not = node["not"].as_bool().unwrap_or(false) != negated;
            if not && list.contains(&Literal::Null) {
                return fail("NOT IN with NULL matches nothing");
            }
            list.retain(|v| *v != Literal::Null);
            if list.is_empty() {
                return fail("use IS NULL or IS NOT NULL");
            }
            return self.compare(self.path(&node["this"])?, if not { "NOT_IN" } else { "IN" }, Literal::List(list));
        }
        if let Some(node) = e.get("between") {
            if present(&node["symmetric"]) {
                return fail("BETWEEN SYMMETRIC is not supported");
            }
            let path = self.path(&node["this"])?;
            let (low, high) = (literal(&node["low"])?, literal(&node["high"])?);
            return Ok(if node["not"].as_bool().unwrap_or(false) != negated {
                Filter::Or(vec![self.compare(path.clone(), "LESS_THAN", low)?, self.compare(path, "GREATER_THAN", high)?])
            } else {
                Filter::And(vec![self.compare(path.clone(), "GREATER_THAN_OR_EQUAL", low)?, self.compare(path, "LESS_THAN_OR_EQUAL", high)?])
            });
        }
        if let Some(node) = e.get("like") {
            const REASON: &str = "LIKE only finds a prefix, as in name LIKE 'Mar%'";
            let Ok(Literal::Text(pattern)) = literal(&node["right"]) else { return fail(REASON) };
            let prefix = pattern.strip_suffix('%').unwrap_or_default();
            let escapes = present(&node["escape"]) || present(&node["quantifier"]);
            if negated || node["not"].as_bool() == Some(true) || escapes || prefix.is_empty() || prefix.contains(['%', '_', '\\']) {
                return fail(REASON);
            }
            let path = self.path(&node["left"])?;
            let from = Filter::Field { path: path.clone(), op: "GREATER_THAN_OR_EQUAL", value: Literal::Text(prefix.into()) };
            let Some(end) = after_prefix(prefix) else { return Ok(from) };
            return Ok(Filter::And(vec![from, Filter::Field { path, op: "LESS_THAN", value: Literal::Text(end) }]));
        }
        if let Some((field, values)) = array_contains(e) {
            if negated {
                return fail("NOT ARRAY_CONTAINS is not supported");
            }
            let path = self.path(field)?;
            let mut list = values.iter().map(|v| literal(v)).collect::<R<Vec<_>>>()?;
            return match list.len() {
                0 => fail("ARRAY_CONTAINS takes a field and at least one value"),
                1 => self.compare(path, "ARRAY_CONTAINS", list.remove(0)),
                _ => self.compare(path, "ARRAY_CONTAINS_ANY", Literal::List(list)),
            };
        }
        if is(e, "column") || is(e, "dot") {
            return self.compare(self.path(e)?, "EQUAL", Literal::Bool(!negated));
        }
        const OPS: [(&str, &str, &str, &str); 6] = [
            // Operator, its negation, and with the sides swapped.
            ("eq", "EQUAL", "NOT_EQUAL", "eq"),
            ("neq", "NOT_EQUAL", "EQUAL", "neq"),
            ("lt", "LESS_THAN", "GREATER_THAN_OR_EQUAL", "gt"),
            ("lte", "LESS_THAN_OR_EQUAL", "GREATER_THAN", "gte"),
            ("gt", "GREATER_THAN", "LESS_THAN_OR_EQUAL", "lt"),
            ("gte", "GREATER_THAN_OR_EQUAL", "LESS_THAN", "lte"),
        ];
        for (kind, _, _, swapped) in OPS {
            let Some(node) = e.get(kind) else { continue };
            let (field, value, kind) = match self.path(&node["left"]) {
                Ok(path) => (path, &node["right"], kind),
                Err(_) => (self.path(&node["right"])?, &node["left"], swapped),
            };
            let Some((_, op, inverse, _)) = OPS.iter().find(|o| o.0 == kind) else { continue };
            return self.compare(field, if negated { inverse } else { op }, literal(value)?);
        }
        fail("unsupported condition; use comparisons, AND/OR/NOT, IN, BETWEEN, LIKE 'prefix%', IS NULL or ARRAY_CONTAINS")
    }
}

/// The field and values of `ARRAY_CONTAINS(field, value, …)` or `list_contains`.
fn array_contains(e: &Value) -> Option<(&Value, Vec<&Value>)> {
    if let Some(node) = e.get("array_contains") {
        return Some((&node["this"], vec![&node["expression"]]));
    }
    let node = e.get("function")?;
    let name = s(node, &["name"])?.to_ascii_lowercase();
    if !matches!(name.as_str(), "array_contains" | "array_contains_any" | "list_contains") || present(&node["distinct"]) {
        return None;
    }
    let (field, values) = items(&node["args"]).split_first()?;
    Some((field, values.iter().collect()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(sql: &str) -> FirestoreQuery {
        firestore_query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"))
    }

    fn p(path: &str) -> Path {
        path.split('.').map(str::to_string).collect()
    }

    #[test]
    fn reads_fields_sources_and_bounds() {
        let query = q("SELECT u.name, address.city.zip AS zip, \"a.b\" FROM users u ORDER BY zip DESC LIMIT 5 OFFSET 2");
        let names: Vec<_> = query.columns.as_ref().unwrap().iter().map(|c| (field_path(&c.path), c.name.as_str())).collect();
        assert_eq!(names, [("name".into(), "name"), ("address.city.zip".into(), "zip"), ("`a.b`".into(), "a.b")]);
        assert_eq!((query.order, query.limit, query.offset), (vec![(p("address.city.zip"), true)], Some(5), 2));

        let default = q("SELECT * FROM \"(default)\".users");
        assert_eq!((default.database.as_deref(), default.collection.as_str(), default.shows_all_fields()), (Some("(default)"), "users", true));
        let sub = q("SELECT * FROM \"users/alice/orders\"");
        assert_eq!((sub.parent, sub.collection.as_str(), sub.group), (vec!["users".to_string(), "alice".into()], "orders", false));
        assert!(q("SELECT * FROM \"*/orders\"").group);
        assert!(firestore_query("SELECT * FROM \"users/alice\"").is_err());
    }

    #[test]
    fn conditions_become_the_api_s_filters() {
        let f = |w: &str| q(&format!("SELECT * FROM t WHERE {w}")).filter.unwrap();
        let field = |path: &str, op, value| Filter::Field { path: p(path), op, value };
        assert_eq!(f("5 < a.b"), field("a.b", "GREATER_THAN", Literal::Int(5)));
        assert_eq!(f("NOT (a = 1 OR b IS NULL)"), Filter::And(vec![field("a", "NOT_EQUAL", Literal::Int(1)), Filter::Unary { path: p("b"), op: "IS_NOT_NULL" }]));
        assert_eq!(f("t.a >= TIMESTAMP '2024-01-01 10:00:00'"), field("a", "GREATER_THAN_OR_EQUAL", Literal::Time("2024-01-01 10:00:00".into())));
        assert_eq!(f("a BETWEEN -1 AND 2.5"), Filter::And(vec![field("a", "GREATER_THAN_OR_EQUAL", Literal::Int(-1)), field("a", "LESS_THAN_OR_EQUAL", Literal::Double(2.5))]));
        assert_eq!(f("a LIKE 'Mar%'"), Filter::And(vec![field("a", "GREATER_THAN_OR_EQUAL", Literal::Text("Mar".into())), field("a", "LESS_THAN", Literal::Text("Mas".into()))]));
        assert_eq!(f("a IN ('x', NULL)"), field("a", "IN", Literal::List(vec![Literal::Text("x".into())])));
        assert_eq!(f("ARRAY_CONTAINS(tags, 'x')"), field("tags", "ARRAY_CONTAINS", Literal::Text("x".into())));
        assert_eq!(f("list_contains(tags, 'x') AND ok AND NOT gone"), Filter::And(vec![
            field("tags", "ARRAY_CONTAINS", Literal::Text("x".into())), field("ok", "EQUAL", Literal::Bool(true)), field("gone", "EQUAL", Literal::Bool(false)),
        ]));
        assert!(f("a = '2024-01-01'").compares_date_text() && !f("a = '2024'").compares_date_text());
    }

    #[test]
    fn what_firestore_cannot_do_fails_with_a_reason() {
        for (sql, reason) in [
            ("DELETE FROM t", "only reads"),
            ("SELECT * FROM a JOIN b ON a.x = b.x", "JOIN"),
            ("SELECT a, COUNT(*) FROM t GROUP BY a", "GROUP BY"),
            ("SELECT DISTINCT a FROM t", "DISTINCT"),
            ("WITH x AS (SELECT * FROM t) SELECT * FROM x", "CTE"),
            ("SELECT * FROM (SELECT * FROM t) x", "subqueries"),
            ("SELECT upper(a) FROM t", "select fields"),
            ("SELECT MAX(a) FROM t", "LIMIT 1"),
            ("SELECT COUNT(a) FROM t", "COUNT(*)"),
            ("SELECT * FROM t WHERE a = b", "compare fields"),
            ("SELECT * FROM t WHERE a = NULL", "IS NULL"),
            ("SELECT * FROM t WHERE a LIKE '%x'", "prefix"),
            ("SELECT * FROM t WHERE a = 99999999999999999999", "out of range"),
            ("SELECT * FROM t; SELECT * FROM u", "one SELECT"),
            ("SELECT * FROM t LIMIT -1", "LIMIT"),
        ] {
            let e = firestore_query(sql).expect_err(sql);
            assert!(e.contains(reason), "{sql}: {e}");
        }
    }

    #[test]
    fn order_is_completed_as_the_server_does() {
        let order = |sql: &str| q(sql).full_order().iter().map(|(p, d)| format!("{}{}", field_path(p), if *d { "-" } else { "" })).collect::<Vec<_>>();
        assert_eq!(order("SELECT * FROM t WHERE x = 1"), ["__name__"]);
        assert_eq!(order("SELECT * FROM t WHERE b > 1 AND a <> 2"), ["a", "b", "__name__"]);
        assert_eq!(order("SELECT * FROM t WHERE b > 1 ORDER BY c DESC"), ["c-", "b-", "__name__-"]);
        assert_eq!(order("SELECT * FROM t ORDER BY __name__ DESC"), ["__name__-"]);
    }

    #[test]
    fn only_combined_fields_may_need_an_index() {
        let needs = |rest: &str| q(&format!("SELECT * FROM {rest}")).may_need_index();
        for no in ["t", "t WHERE a > 1 AND a < 5 ORDER BY a", "t WHERE a = 1 AND b = 2", "t ORDER BY a", "\"*/t\""] {
            assert!(!needs(no), "{no}");
        }
        for yes in ["t WHERE a = 1 ORDER BY b", "t WHERE a > 1 AND b = 2", "t ORDER BY a, b", "\"*/t\" WHERE a = 1"] {
            assert!(needs(yes), "{yes}");
        }
        assert!(firestore_query("SELECT SUM(a) FROM t WHERE b = 1").unwrap().may_need_index());
        assert_eq!(q("SELECT * FROM t WHERE a = 1 ORDER BY b").shape(), q("SELECT * FROM t WHERE a = 2 ORDER BY b LIMIT 3").shape());
    }

    #[test]
    fn a_limit_is_added_only_where_there_is_none() {
        assert_eq!(with_limit("SELECT * FROM t -- all;\n;", 10).as_deref(), Some("SELECT * FROM t -- all;\nLIMIT 10"));
        assert_eq!(with_limit("SELECT * FROM t -- all", 10).as_deref(), Some("SELECT * FROM t -- all\nLIMIT 10"));
        assert_eq!(with_limit("SELECT * FROM t LIMIT 50000", 10), None);
        assert_eq!(with_limit("SELECT COUNT(*) FROM t", 10), None);
    }
}
