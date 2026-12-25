//! Contextual completion without a language model.
//!
//! The statement under the cursor is read into a tree of query blocks
//! (the statement, CTE bodies, subqueries, derived tables). Every block
//! knows its sources and its output columns, so CTE and derived-table
//! columns come with their types and `SELECT *` expands, with no external
//! parser. The block that contains the cursor gives the clause and the
//! names in scope, outer blocks included for correlated subqueries.

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use omni_core::{ColumnMeta, Dialect, FunctionMeta, RelationKind, RelationMeta, SchemaMeta};

use crate::dialect::SqlDialect;
use crate::lexer::{tokenize, Token, TokenKind};
use crate::scope;
use crate::split::span_at;

// ───────────────────────── catalog

/// Metadata the engine completes from, indexed for lookups by name.
#[derive(Debug, Default, Clone)]
pub struct Catalog {
    pub schemas: Vec<SchemaMeta>,
    /// Schemas searched for unqualified names, in order (search path,
    /// default schema, current database).
    pub default_schemas: Vec<String>,
    by_name: HashMap<String, Vec<(usize, usize)>>,
}

fn system_schema(dialect: Dialect, name: &str) -> bool {
    let name = name.to_lowercase();
    let own: &[&str] = match dialect {
        Dialect::ClickHouse | Dialect::Cassandra => &["system", "system_schema"],
        Dialect::Db2 => &["syscat", "sysibm"],
        Dialect::Postgres => &["crdb_internal"],
        _ => &[],
    };
    ["information_schema", "pg_catalog", "sys", "mysql", "performance_schema"].contains(&name.as_str()) || own.contains(&name.as_str())
}

impl Catalog {
    pub fn new(schemas: Vec<SchemaMeta>, default_schemas: Vec<String>) -> Self {
        let mut by_name: HashMap<String, Vec<(usize, usize)>> = HashMap::new();
        for (si, s) in schemas.iter().enumerate() {
            for (ri, r) in s.relations.iter().enumerate() {
                by_name.entry(r.name.to_lowercase()).or_default().push((si, ri));
            }
        }
        Self { schemas, default_schemas, by_name }
    }

    /// Whether `path` (the names written before a relation) reads this
    /// schema: all of it spells the schema's name (`"Sales"."Gold layer"` for
    /// the Dremio folder `Sales.Gold layer`), or its last part does when no
    /// schema is spelled by the whole path (`db.schema`).
    fn schema_matcher<'a>(&self, d: &'a SqlDialect, path: &'a [Name]) -> impl Fn(&str) -> bool + 'a {
        let whole = path.len() > 1 && self.schemas.iter().any(|s| spells(d, path, &s.name));
        move |schema| match path {
            [] => true,
            _ if whole => spells(d, path, schema),
            [.., last] => d.same(&last.text, last.quoted, schema),
        }
    }

    fn find(&self, d: &SqlDialect, path: &[Name], name: &Name) -> Option<(&str, &RelationMeta)> {
        let in_path = self.schema_matcher(d, path);
        let hits = self.by_name.get(&name.text.to_lowercase())?;
        let candidates: Vec<(&SchemaMeta, &RelationMeta)> = hits
            .iter()
            .map(|(si, ri)| (&self.schemas[*si], &self.schemas[*si].relations[*ri]))
            .filter(|(s, r)| {
                d.same(&name.text, name.quoted, &r.name) && in_path(&s.name)
            })
            .collect();
        let pick = if !path.is_empty() || candidates.len() <= 1 {
            candidates.first().copied()
        } else {
            self.default_schemas
                .iter()
                .find_map(|ds| candidates.iter().find(|(s, _)| s.name.eq_ignore_ascii_case(ds)).copied())
                .or_else(|| candidates.first().copied())
        };
        pick.map(|(s, r)| (s.name.as_str(), r))
    }

    /// A relation by (optional) schema and name, compared case-insensitively;
    /// unqualified names follow the default schemas. Returns its schema name.
    pub fn relation(&self, dialect: Dialect, schema: Option<&str>, name: &str) -> Option<(&str, &RelationMeta)> {
        let d = SqlDialect::get(dialect);
        let schema = schema.map(|s| Name { text: s.to_string(), quoted: false });
        self.find(d, schema.as_slice(), &Name { text: name.to_string(), quoted: false })
    }

    /// [`Self::relation`] with the names as the server reads them: with
    /// `exact`, names that differ only in case are different tables.
    pub fn relation_in(&self, dialect: Dialect, schema: &str, name: &str, exact: bool) -> Option<(&str, &RelationMeta)> {
        let name_of = |text: &str| Name { text: text.to_string(), quoted: exact };
        self.find(SqlDialect::get(dialect), &[name_of(schema)], &name_of(name))
    }

    fn functions(&self) -> impl Iterator<Item = (&SchemaMeta, &FunctionMeta)> {
        self.schemas.iter().flat_map(|s| s.functions.iter().map(move |f| (s, f)))
    }
}

/// Whether the names of `path`, joined by dots, are `schema`.
fn spells(d: &SqlDialect, path: &[Name], schema: &str) -> bool {
    let mut rest = schema;
    for (i, n) in path.iter().enumerate() {
        if i > 0 {
            let Some(after) = rest.strip_prefix('.') else { return false };
            rest = after;
        }
        match rest.split_at_checked(n.text.len()) {
            Some((head, tail)) if d.same(&n.text, n.quoted, head) => rest = tail,
            _ => return false,
        }
    }
    rest.is_empty()
}

// ───────────────────────── output

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemKind {
    Keyword,
    Snippet,
    Schema,
    Table,
    View,
    Cte,
    Column,
    Function,
    Star,
    AllColumns,
    JoinCondition,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CompletionItem {
    pub kind: ItemKind,
    pub label: String,
    pub insert: String,
    pub detail: Option<String>,
    /// Short badge: PK, FK, CTE name, "foreign key".
    pub tag: Option<String>,
    pub documentation: Option<String>,
    pub relevance: i32,
}

impl CompletionItem {
    fn new(kind: ItemKind, label: impl Into<String>, insert: impl Into<String>, relevance: i32) -> Self {
        Self { kind, label: label.into(), insert: insert.into(), detail: None, tag: None, documentation: None, relevance }
    }
    fn detail(mut self, d: impl Into<String>) -> Self {
        self.detail = Some(d.into());
        self
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Completion {
    pub items: Vec<CompletionItem>,
    /// Byte range of the input the chosen item replaces (the word being typed).
    pub replace: Range<usize>,
}

// ───────────────────────── query blocks

#[derive(Debug, Clone, PartialEq)]
struct Name {
    text: String,
    quoted: bool,
}

impl Name {
    fn of(t: &Token) -> Self {
        Name { text: t.text.clone(), quoted: t.quoted() }
    }
}

#[derive(Debug, Clone)]
struct Source {
    /// The names written before the relation's: `schema`, `db.schema`, or
    /// nested folders.
    path: Vec<Name>,
    name: Name,
    alias: Name,
    /// A derived table `(SELECT …) AS alias`: the block index.
    derived: Option<usize>,
    columns_override: Vec<String>,
    /// Byte offset where the source starts.
    at: usize,
}

#[derive(Debug, Clone)]
struct Cte {
    name: Name,
    columns: Vec<String>,
    body: Option<usize>,
}

#[derive(Debug, Clone, Default)]
struct Part {
    /// Token index range of this SELECT within the block.
    range: Range<usize>,
    select_items: Vec<Range<usize>>,
    sources: Vec<Source>,
}

#[derive(Debug, Clone)]
struct Block {
    /// Token index range of the block's content (inside its parentheses).
    range: Range<usize>,
    parent: Option<usize>,
    ctes: Vec<Cte>,
    parts: Vec<Part>,
}

#[derive(Debug, Clone)]
struct OutCol {
    name: String,
    data_type: Option<String>,
    meta: Option<ColumnMeta>,
}

const SET_OPS: &[&str] = &["UNION", "EXCEPT", "INTERSECT", "MINUS"];
const JOIN_WORDS: &[&str] = &["JOIN", "INNER", "LEFT", "RIGHT", "FULL", "OUTER", "CROSS", "STRAIGHT_JOIN", "NATURAL", "APPLY"];
const CLAUSE_ENDS: &[&str] = &[
    "WHERE", "GROUP", "HAVING", "ORDER", "LIMIT", "OFFSET", "FETCH", "WINDOW", "QUALIFY", "UNION", "EXCEPT", "INTERSECT",
    "MINUS", "FOR", "RETURNING", "INTO", "CONNECT", "START",
];

struct Tree<'a> {
    t: &'a [Token],
    d: &'a SqlDialect,
    close: Vec<Option<usize>>,
    blocks: Vec<Block>,
}

impl<'a> Tree<'a> {
    fn build(t: &'a [Token], d: &'a SqlDialect) -> Self {
        let mut close = vec![None; t.len()];
        let mut stack = Vec::new();
        for (i, tok) in t.iter().enumerate() {
            if tok.is_punct("(") {
                stack.push(i);
            } else if tok.is_punct(")")
                && let Some(o) = stack.pop() {
                    close[o] = Some(i);
                }
        }
        let mut tree = Tree { t, d, close, blocks: Vec::new() };
        tree.blocks.push(Block { range: 0..t.len(), parent: None, ctes: vec![], parts: vec![] });
        // Blocks are created in order of their opening parenthesis, so a
        // parent always precedes its children.
        let mut opens: Vec<(usize, usize)> = Vec::new(); // (open idx, block idx)
        for i in 0..t.len() {
            while opens.last().is_some_and(|(o, _)| tree.close[*o].is_some_and(|c| c < i)) {
                opens.pop();
            }
            if t[i].is_punct("(") && t.get(i + 1).is_some_and(|n| n.is_kw("SELECT") || n.is_kw("WITH") || n.is_kw("VALUES")) {
                let end = tree.close[i].unwrap_or(t.len());
                let parent = opens.last().map_or(0, |(_, b)| *b);
                tree.blocks.push(Block { range: i + 1..end, parent: Some(parent), ctes: vec![], parts: vec![] });
                opens.push((i, tree.blocks.len() - 1));
            }
        }
        for b in 0..tree.blocks.len() {
            tree.parse_block(b);
        }
        tree
    }

    fn block_at_open(&self, open: usize) -> Option<usize> {
        self.blocks.iter().position(|b| b.range.start == open + 1 && b.parent.is_some())
    }

    /// The names of a column list, as the server stores them.
    fn output_names(&self, list: &[Token]) -> Vec<String> {
        list.iter().filter(|x| x.is_name()).map(|x| self.d.output_name(&x.text, x.quoted())).collect()
    }

    /// Index after the group starting at `i` (a parenthesis jumps to its close).
    fn skip(&self, i: usize, end: usize) -> usize {
        if self.t[i].is_punct("(") { self.close[i].map_or(end, |c| c + 1).min(end) } else { i + 1 }
    }

    fn parse_block(&mut self, b: usize) {
        let Range { start, end } = self.blocks[b].range.clone();
        let t = self.t;
        let mut i = start;
        let mut ctes = Vec::new();
        if t.get(i).is_some_and(|x| x.is_kw("WITH")) {
            i += 1;
            if t.get(i).is_some_and(|x| x.is_kw("RECURSIVE")) {
                i += 1;
            }
            while i < end && t[i].is_name() {
                let name = Name::of(&t[i]);
                i += 1;
                let mut columns = Vec::new();
                if i < end && t[i].is_punct("(") {
                    let c = self.close[i].unwrap_or(end);
                    columns = self.output_names(&t[i + 1..c.min(end)]);
                    i = c + 1;
                }
                if i < end && t[i].is_kw("AS") {
                    i += 1;
                }
                while i < end && (t[i].is_kw("NOT") || t[i].text.eq_ignore_ascii_case("MATERIALIZED")) {
                    i += 1;
                }
                let mut body = None;
                if i < end && t[i].is_punct("(") {
                    body = self.block_at_open(i);
                    i = self.skip(i, end);
                }
                ctes.push(Cte { name, columns, body });
                if i < end && t[i].is_punct(",") {
                    i += 1;
                } else {
                    break;
                }
            }
        }
        // Split the remaining query into SELECTs at top-level set operators.
        let mut parts = Vec::new();
        let mut part_start = i;
        while i < end {
            if t[i].kind == TokenKind::Keyword && SET_OPS.contains(&t[i].text.as_str()) {
                parts.push(part_start..i);
                part_start = i + 1;
            }
            i = self.skip(i, end);
        }
        parts.push(part_start..end);
        let parts = parts.into_iter().map(|r| self.parse_part(r)).collect();
        let block = &mut self.blocks[b];
        block.ctes = ctes;
        block.parts = parts;
    }

    fn parse_part(&self, range: Range<usize>) -> Part {
        let t = self.t;
        let end = range.end;
        let mut part = Part { range: range.clone(), ..Default::default() };
        let mut i = range.start;
        let mut in_from = false;
        let mut expect_source = false;
        while i < end {
            let tok = &t[i];
            if tok.is_kw("SELECT") {
                i += 1;
                while i < end && (t[i].is_kw("DISTINCT") || t[i].is_kw("ALL") || t[i].is_kw("TOP")) {
                    let top = t[i].is_kw("TOP");
                    i += 1;
                    if top && i < end {
                        i = self.skip(i, end);
                    }
                    if i < end && t[i].is_kw("ON") {
                        i += 1;
                        if i < end {
                            i = self.skip(i, end);
                        }
                    }
                }
                let mut item_start = i;
                while i < end && !(t[i].is_kw("FROM") || t[i].is_kw("INTO") || (t[i].kind == TokenKind::Keyword && CLAUSE_ENDS.contains(&t[i].text.as_str()))) {
                    if t[i].is_punct(",") {
                        part.select_items.push(item_start..i);
                        item_start = i + 1;
                    }
                    i = self.skip(i, end);
                }
                part.select_items.push(item_start..i);
                continue;
            }
            if tok.kind == TokenKind::Keyword {
                let k = tok.text.as_str();
                if k == "FROM" || k == "JOIN" || k == "STRAIGHT_JOIN" || k == "UPDATE" || (k == "INTO" && !in_from) {
                    in_from = true;
                    expect_source = true;
                    i += 1;
                    continue;
                }
                if k == "APPLY" {
                    in_from = true;
                    expect_source = true;
                    i += 1;
                    continue;
                }
                if JOIN_WORDS.contains(&k) || k == "LATERAL" || k == "ONLY" {
                    i += 1;
                    continue;
                }
                if k == "ON" || k == "USING" {
                    expect_source = false;
                    i = self.skip(i, end);
                    continue;
                }
                if CLAUSE_ENDS.contains(&k) || k == "SET" || k == "VALUES" {
                    in_from = false;
                    expect_source = false;
                    i += 1;
                    continue;
                }
            }
            if in_from && tok.is_punct(",") {
                expect_source = true;
                i += 1;
                continue;
            }
            if in_from && expect_source {
                expect_source = false;
                if let Some((source, next)) = self.parse_source(i, end) {
                    part.sources.push(source);
                    i = next;
                    continue;
                }
            }
            i = self.skip(i, end);
        }
        part
    }

    /// `name[.name[.name]] [AS] alias [(cols)]` or `(subquery) [AS] alias [(cols)]`.
    fn parse_source(&self, i: usize, end: usize) -> Option<(Source, usize)> {
        let t = self.t;
        let (mut source, mut j) = if t[i].is_punct("(") {
            let derived = self.block_at_open(i)?;
            let next = self.skip(i, end);
            (Source { path: vec![], name: Name { text: String::new(), quoted: false }, alias: Name { text: String::new(), quoted: false }, derived: Some(derived), columns_override: vec![], at: t[i].start }, next)
        } else if t[i].is_name() && !STRUCTURAL.contains(&t[i].text.as_str()) {
            // A word the dialect knows can name a table too (`FROM role r`).
            let mut names = vec![Name::of(&t[i])];
            let mut j = i + 1;
            while j + 1 < end && t[j].is_punct(".") && t[j + 1].is_name() {
                names.push(Name::of(&t[j + 1]));
                j += 2;
            }
            // Table functions are not relations.
            if j < end && t[j].is_punct("(") {
                return None;
            }
            let name = names.pop()?;
            (Source { path: names, alias: name.clone(), name, derived: None, columns_override: vec![], at: t[i].start }, j)
        } else {
            return None;
        };
        if j < end && t[j].is_kw("AS") {
            j += 1;
        }
        if j < end && (t[j].kind == TokenKind::Ident || t[j].kind == TokenKind::QuotedIdent) {
            source.alias = Name::of(&t[j]);
            j += 1;
            if j < end && t[j].is_punct("(") {
                let c = self.close[j].unwrap_or(end);
                source.columns_override = self.output_names(&t[j + 1..c.min(end)]);
                j = self.skip(j, end);
            }
        }
        Some((source, j))
    }
}

// ───────────────────────── resolution

struct Resolver<'a> {
    tree: &'a Tree<'a>,
    /// Text the tokens were read from.
    input: &'a str,
    dialect: Dialect,
    cat: &'a Catalog,
    d: &'a SqlDialect,
}

impl Resolver<'_> {
    /// CTEs visible from block `b`: its own, then its ancestors'.
    fn visible_ctes(&self, mut b: usize) -> Vec<&Cte> {
        let mut out = Vec::new();
        loop {
            out.extend(self.tree.blocks[b].ctes.iter());
            match self.tree.blocks[b].parent {
                Some(p) => b = p,
                None => return out,
            }
        }
    }

    fn cte_named(&self, b: usize, name: &Name) -> Option<&Cte> {
        self.visible_ctes(b).into_iter().find(|c| self.d.same(&name.text, name.quoted, &c.name.text) || self.d.same(&c.name.text, c.name.quoted, &name.text))
    }

    /// Columns of a source as seen from block `b`.
    fn source_columns(&self, b: usize, s: &Source, depth: usize) -> Option<(Vec<OutCol>, SourceOrigin)> {
        if depth > 8 {
            return None;
        }
        let (mut cols, origin) = if let Some(derived) = s.derived {
            (self.block_columns(derived, depth + 1), SourceOrigin::Derived)
        } else if let Some(cte) = s.path.is_empty().then(|| self.cte_named(b, &s.name)).flatten() {
            let mut cols = cte.body.map(|body| self.block_columns(body, depth + 1)).unwrap_or_default();
            for (i, name) in cte.columns.iter().enumerate() {
                match cols.get_mut(i) {
                    Some(c) => c.name = name.clone(),
                    None => cols.push(OutCol { name: name.clone(), data_type: None, meta: None }),
                }
            }
            (cols, SourceOrigin::Cte(cte.name.text.clone()))
        } else {
            let (schema, rel) = self.cat.find(self.d, &s.path, &s.name)?;
            (
                rel.columns.iter().map(|c| OutCol { name: c.name.clone(), data_type: Some(c.data_type.clone()), meta: Some(c.clone()) }).collect(),
                SourceOrigin::Catalog(schema.to_string(), rel.name.clone()),
            )
        };
        for (i, name) in s.columns_override.iter().enumerate() {
            if let Some(c) = cols.get_mut(i) {
                c.name = name.clone();
            }
        }
        Some((cols, origin))
    }

    /// Output columns of a block (CTE body or derived table), resolved by
    /// polyglot-sql with the relations it reads as schema.
    fn block_columns(&self, b: usize, depth: usize) -> Vec<OutCol> {
        let t = self.tree.t;
        let range = self.tree.blocks[b].range.clone();
        let (Some(first), Some(last)) = (t.get(range.start), range.end.checked_sub(1).and_then(|e| t.get(e))) else {
            return vec![];
        };
        let body = &self.input[first.start..last.end];

        // Relations read anywhere inside the block (nested blocks included).
        let inside = |mut x: usize| loop {
            if x == b {
                return true;
            }
            match self.tree.blocks[x].parent {
                Some(p) => x = p,
                None => return false,
            }
        };
        let mut tables: Vec<scope::ScopeTable> = Vec::new();
        let mut cols_by_source: Vec<(Source, Vec<OutCol>)> = Vec::new();
        for (bi, block) in self.tree.blocks.iter().enumerate().filter(|(bi, _)| inside(*bi)) {
            for s in block.parts.iter().flat_map(|p| p.sources.iter()).filter(|s| s.derived.is_none()) {
                let Some((cols, origin)) = self.source_columns(bi, s, depth + 1) else { continue };
                let (schema, name) = match &origin {
                    SourceOrigin::Catalog(schema, rel) => (Some(schema.clone()), rel.clone()),
                    _ => (None, s.name.text.clone()),
                };
                if !tables.iter().any(|x| x.schema == schema && x.name == name) {
                    tables.push(scope::ScopeTable {
                        schema,
                        name,
                        columns: cols.iter().map(|c| (c.name.clone(), c.data_type.clone())).collect(),
                    });
                }
                cols_by_source.push((s.clone(), cols));
            }
        }
        let Some(projected) = scope::projections(body, self.dialect, &tables) else { return vec![] };
        // A name written in the body without quotes is folded by the server;
        // one from `SELECT *` is its source's, whose case polyglot loses.
        let written = &t[range];
        let output_name = |name: &str| {
            let mut same = written.iter().filter(|x| x.is_name() && x.text == name).peekable();
            if same.peek().is_some() {
                return self.d.output_name(name, same.any(|x| x.quoted()));
            }
            let mut known = cols_by_source.iter().flat_map(|(_, cols)| cols.iter());
            known.find(|c| c.name.eq_ignore_ascii_case(name)).map_or_else(|| name.to_string(), |c| c.name.clone())
        };
        projected
            .into_iter()
            .map(|p| {
                // Keep catalog details (PK, FK, comments) of pass-through columns.
                let meta = p.upstream.as_ref().and_then(|(table, column)| {
                    cols_by_source
                        .iter()
                        .filter(|(s, _)| {
                            table.as_deref().is_none_or(|q| {
                                let q = q.rsplit('.').next().unwrap_or(q);
                                s.name.text.eq_ignore_ascii_case(q) || s.alias.text.eq_ignore_ascii_case(q)
                            })
                        })
                        .flat_map(|(_, cols)| cols.iter())
                        .find(|c| c.name.eq_ignore_ascii_case(column))
                        .and_then(|c| c.meta.clone())
                });
                OutCol { name: output_name(&p.name), data_type: p.data_type, meta }
            })
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq)]
enum SourceOrigin {
    Catalog(String, String),
    Cte(String),
    Derived,
}

/// A source in scope at the cursor, with its resolved columns.
struct InScope {
    source: Source,
    columns: Vec<OutCol>,
    origin: Option<SourceOrigin>,
}

// ───────────────────────── context

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Clause {
    Unknown,
    SelectList,
    From,
    Join,
    On,
    Using,
    Where,
    GroupBy,
    Having,
    OrderBy,
    Set,
}

struct Ctx<'a> {
    /// Significant tokens of the current SELECT before the word being typed.
    before: Vec<&'a Token>,
    partial: Option<&'a Token>,
    /// A keyword the cursor sits right after (`SELECT|`).
    keyword_at_cursor: Option<&'a Token>,
    clause: Clause,
}

fn depth_walk<'t>(tokens: &[&'t Token]) -> Vec<(usize, &'t Token)> {
    let mut depth = 0usize;
    tokens
        .iter()
        .map(|t| {
            if t.is_punct(")") {
                depth = depth.saturating_sub(1);
            }
            let d = depth;
            if t.is_punct("(") {
                depth += 1;
            }
            (d, *t)
        })
        .collect()
}

fn detect_clause(before: &[&Token]) -> Clause {
    let mut clause = Clause::Unknown;
    for (depth, t) in depth_walk(before) {
        if depth != 0 || t.kind != TokenKind::Keyword {
            continue;
        }
        clause = match t.text.as_str() {
            "SELECT" => Clause::SelectList,
            "FROM" | "UPDATE" => Clause::From,
            "WHERE" => Clause::Where,
            "GROUP" => Clause::GroupBy,
            "HAVING" => Clause::Having,
            "ORDER" => Clause::OrderBy,
            "ON" => Clause::On,
            "USING" => Clause::Using,
            "SET" if clause == Clause::From => Clause::Set,
            k if JOIN_WORDS.contains(&k) => Clause::Join,
            "WITH" => Clause::Unknown,
            k if SET_OPS.contains(&k) => Clause::Unknown,
            _ => clause,
        };
    }
    clause
}

const STRUCTURAL: &[&str] = &["SELECT", "FROM", "WHERE", "GROUP", "HAVING", "ORDER", "WITH", "UNION", "EXCEPT", "MINUS", "INTERSECT", "ON", "USING", "AS", "BY"];

/// Tokens of the current FROM/JOIN item before the cursor.
fn source_segment<'t>(before: &[&'t Token]) -> Vec<&'t Token> {
    let walk = depth_walk(before);
    let mut start = 0;
    for (i, (depth, t)) in walk.iter().enumerate() {
        if *depth == 0 && t.kind == TokenKind::Keyword && (STRUCTURAL.contains(&t.text.as_str()) || t.text == "JOIN" || t.text == "STRAIGHT_JOIN" || t.text == "APPLY") {
            start = i + 1;
        }
        if *depth == 0 && t.is_punct(",") {
            start = i + 1;
        }
    }
    before[start..].to_vec()
}

fn is_relation_slot(seg: &[&Token], partial: Option<&Token>, d: &SqlDialect) -> bool {
    match seg {
        [] => true,
        [.., last] if last.is_punct(".") => {
            // `schema.` or `db.schema.`; Flight SQL servers nest folders.
            d.dialect == Dialect::FlightSql || seg.iter().filter(|t| t.is_name()).count() <= 2
        }
        mods if mods.iter().all(|t| t.kind == TokenKind::Keyword && (JOIN_WORDS.contains(&t.text.as_str()) || t.text == "LATERAL" || t.text == "ONLY")) => {
            partial.is_some() || mods.iter().any(|t| t.is_kw("JOIN"))
        }
        _ => false,
    }
}

fn pending_join_modifier(seg: &[&Token]) -> bool {
    seg.last().is_some_and(|t| t.kind == TokenKind::Keyword && ["LEFT", "RIGHT", "FULL", "INNER", "OUTER", "CROSS", "NATURAL"].contains(&t.text.as_str()))
}

/// The last JOIN of the current FROM is CROSS/NATURAL (no ON/USING).
fn join_without_condition(before: &[&Token]) -> bool {
    let walk = depth_walk(before);
    let Some(j) = walk.iter().rposition(|(d, t)| *d == 0 && (t.is_kw("JOIN") || t.is_kw("APPLY"))) else { return false };
    if before[j].is_kw("APPLY") {
        return true;
    }
    for (_, t) in walk[..j].iter().rev() {
        if t.is_kw("CROSS") || t.is_kw("NATURAL") {
            return true;
        }
        if t.kind == TokenKind::Keyword && !JOIN_WORDS.contains(&t.text.as_str()) {
            break;
        }
        if t.kind != TokenKind::Keyword {
            break;
        }
    }
    false
}

fn last_source_kind(before: &[&Token]) -> Option<&'static str> {
    let mut kind = None;
    for (depth, t) in depth_walk(before) {
        if depth != 0 || t.kind != TokenKind::Keyword {
            continue;
        }
        match t.text.as_str() {
            "FROM" | "UPDATE" => kind = Some("from"),
            "JOIN" | "STRAIGHT_JOIN" | "APPLY" => kind = Some("join"),
            k if CLAUSE_ENDS.contains(&k) || k == "ON" || k == "USING" || k == "SET" => kind = None,
            _ => {}
        }
    }
    kind
}

fn match_rank(name: &str, partial: &str) -> Option<i32> {
    if partial.is_empty() {
        return Some(0);
    }
    let n = name.to_lowercase();
    let p = partial.to_lowercase();
    if n == p {
        Some(3)
    } else if n.starts_with(&p) {
        Some(2)
    } else if n.contains(&p) {
        Some(1)
    } else {
        None
    }
}

fn starts_with_ci(s: &str, prefix: &str) -> bool {
    s.to_lowercase().starts_with(&prefix.to_lowercase())
}

// ───────────────────────── entry point

const BUILTIN_FUNCTIONS: &[&str] = &[
    "ABS", "AVG", "CAST", "CEIL", "COALESCE", "CONCAT", "COUNT", "CURRENT_DATE", "CURRENT_TIMESTAMP", "DENSE_RANK", "EXTRACT",
    "FLOOR", "LAG", "LEAD", "LENGTH", "LOWER", "LTRIM", "MAX", "MIN", "NULLIF", "RANK", "REPLACE", "ROUND", "ROW_NUMBER",
    "RTRIM", "SUBSTRING", "SUM", "TRIM", "UPPER",
];

/// Functions of one database (or a few) that people write often.
fn dialect_functions(d: Dialect) -> &'static [&'static str] {
    match d {
        Dialect::Postgres => &[
            "AGE", "ARRAY_AGG", "ARRAY_LENGTH", "CEILING", "DATE_BIN", "DATE_PART", "DATE_TRUNC", "FIRST_VALUE", "FORMAT", "GENERATE_SERIES",
            "GEN_RANDOM_UUID", "GREATEST", "INITCAP", "JSONB_AGG", "JSONB_BUILD_OBJECT", "JSONB_ARRAY_ELEMENTS", "JSON_AGG", "JSON_BUILD_OBJECT",
            "LAST_VALUE", "LEAST", "LPAD", "MAKE_DATE", "MD5", "MOD", "NOW", "NTILE", "PERCENTILE_CONT", "POSITION", "POWER", "RANDOM",
            "REGEXP_MATCHES", "REGEXP_REPLACE", "RPAD", "SPLIT_PART", "SQRT", "STRING_AGG", "STRPOS", "TO_CHAR", "TO_DATE", "TO_NUMBER",
            "TO_TIMESTAMP", "TRUNC", "UNNEST",
        ],
        Dialect::MySql | Dialect::MariaDb => &[
            "CHAR_LENGTH", "CONCAT_WS", "CONVERT", "CURDATE", "CURTIME", "DATE", "DATEDIFF", "DATE_ADD", "DATE_FORMAT", "DATE_SUB", "DAY",
            "DAYOFWEEK", "FIELD", "FIND_IN_SET", "FIRST_VALUE", "FORMAT", "FROM_UNIXTIME", "GREATEST", "GROUP_CONCAT", "HOUR", "IF", "IFNULL",
            "INSTR", "JSON_ARRAY", "JSON_ARRAYAGG", "JSON_EXTRACT", "JSON_OBJECT", "JSON_UNQUOTE", "LAST_DAY", "LAST_INSERT_ID", "LAST_VALUE",
            "LEAST", "LEFT", "LOCATE", "LPAD", "MD5", "MINUTE", "MOD", "MONTH", "NOW", "NTILE", "POWER", "QUARTER", "RAND", "REGEXP_REPLACE",
            "RIGHT", "RPAD", "SQRT", "STR_TO_DATE", "SUBSTRING_INDEX", "TIMESTAMPDIFF", "TRUNCATE", "UNIX_TIMESTAMP", "UUID", "WEEK", "YEAR",
        ],
        Dialect::SqlServer => &[
            "CEILING", "CHARINDEX", "CHOOSE", "CONCAT_WS", "CONVERT", "COUNT_BIG", "DATALENGTH", "DATEADD", "DATEDIFF", "DATEFROMPARTS", "DATENAME",
            "DATEPART", "DATETRUNC", "DAY", "DB_NAME", "EOMONTH", "FIRST_VALUE", "FORMAT", "GETDATE", "GETUTCDATE", "IIF", "ISDATE", "ISNULL",
            "ISNUMERIC", "JSON_QUERY", "JSON_VALUE", "LAST_VALUE", "LEFT", "LEN", "MONTH", "NEWID", "NTILE", "OBJECT_ID", "OPENJSON", "PARSENAME",
            "PATINDEX", "POWER", "RAND", "REPLICATE", "REVERSE", "RIGHT", "SCOPE_IDENTITY", "SQRT", "STRING_AGG", "STRING_SPLIT", "STUFF",
            "SYSDATETIME", "TRY_CAST", "TRY_CONVERT", "YEAR",
        ],
        Dialect::Oracle => &[
            "ADD_MONTHS", "DECODE", "FIRST_VALUE", "GREATEST", "INITCAP", "INSTR", "JSON_OBJECT", "JSON_VALUE", "LAST_DAY", "LAST_VALUE", "LEAST",
            "LISTAGG", "LPAD", "MOD", "MONTHS_BETWEEN", "NEXT_DAY", "NTILE", "NVL", "NVL2", "POWER", "RATIO_TO_REPORT", "REGEXP_LIKE",
            "REGEXP_REPLACE", "REGEXP_SUBSTR", "RPAD", "SQRT", "SUBSTR", "SYSTIMESTAMP", "SYS_CONTEXT", "SYS_GUID", "TO_CHAR", "TO_CLOB",
            "TO_DATE", "TO_NUMBER", "TO_TIMESTAMP", "TRUNC",
        ],
        Dialect::Sqlite => &[
            "CHANGES", "DATE", "DATETIME", "FIRST_VALUE", "GROUP_CONCAT", "HEX", "IFNULL", "IIF", "INSTR", "JSON_ARRAY", "JSON_EACH",
            "JSON_EXTRACT", "JSON_OBJECT", "JULIANDAY", "LAST_INSERT_ROWID", "LAST_VALUE", "NTILE", "PRINTF", "RANDOM", "STRFTIME", "SUBSTR",
            "TIME", "TOTAL", "TYPEOF", "UNIXEPOCH",
        ],
        Dialect::DuckDb | Dialect::S3 | Dialect::MongoDb => &[
            "APPROX_COUNT_DISTINCT", "ARG_MAX", "ARG_MIN", "ARRAY_AGG", "DATE_DIFF", "DATE_PART", "DATE_TRUNC", "EPOCH", "FIRST", "GREATEST",
            "HASH", "JSON_EXTRACT", "LAST", "LEAST", "LEN", "LIST", "LIST_CONTAINS", "LIST_FILTER", "LIST_SUM", "LIST_TRANSFORM", "MEDIAN",
            "MOD", "NOW", "QUANTILE_CONT", "RANGE", "REGEXP_EXTRACT", "REGEXP_MATCHES", "REGEXP_REPLACE", "SPLIT_PART", "STRFTIME",
            "STRING_AGG", "STRPTIME", "STRUCT_PACK", "TODAY", "TRY_CAST", "TYPEOF", "UNNEST",
        ],
        Dialect::BigQuery => &[
            "ANY_VALUE", "APPROX_COUNT_DISTINCT", "APPROX_QUANTILES", "ARRAY_AGG", "ARRAY_LENGTH", "ARRAY_TO_STRING", "COUNTIF", "CURRENT_DATETIME",
            "DATE_ADD", "DATE_DIFF", "DATE_SUB", "DATE_TRUNC", "FARM_FINGERPRINT", "FORMAT", "FORMAT_DATE", "FORMAT_TIMESTAMP", "GENERATE_ARRAY",
            "GENERATE_DATE_ARRAY", "GENERATE_UUID", "IF", "IFNULL", "JSON_QUERY", "JSON_VALUE", "LAST_DAY", "LOGICAL_AND", "LOGICAL_OR", "PARSE_DATE",
            "PARSE_JSON", "PARSE_TIMESTAMP", "PERCENTILE_CONT", "REGEXP_CONTAINS", "REGEXP_EXTRACT", "REGEXP_REPLACE", "SAFE_CAST", "SAFE_DIVIDE",
            "SPLIT", "STARTS_WITH", "STRING_AGG", "STRUCT", "TIMESTAMP_ADD", "TIMESTAMP_DIFF", "TIMESTAMP_MILLIS", "TIMESTAMP_SUB", "TIMESTAMP_TRUNC",
            "TO_JSON_STRING", "UNNEST",
        ],
        Dialect::Snowflake => &[
            "ANY_VALUE", "APPROX_COUNT_DISTINCT", "ARRAY_AGG", "ARRAY_SIZE", "CONVERT_TIMEZONE", "CURRENT_ROLE", "CURRENT_USER", "CURRENT_WAREHOUSE",
            "DATEADD", "DATEDIFF", "DATE_PART", "DATE_TRUNC", "DECODE", "FLATTEN", "GET_DDL", "GREATEST", "IFF", "IFNULL", "LAST_DAY", "LEAST", "LISTAGG",
            "MEDIAN", "NVL", "NVL2", "OBJECT_AGG", "OBJECT_CONSTRUCT", "PARSE_JSON", "RATIO_TO_REPORT", "REGEXP_REPLACE", "REGEXP_SUBSTR", "RESULT_SCAN",
            "SPLIT", "SPLIT_PART", "SYSDATE", "TO_CHAR", "TO_DATE", "TO_NUMBER", "TO_TIMESTAMP", "TO_VARIANT", "TRY_CAST", "TRY_PARSE_JSON",
            "TRY_TO_NUMBER", "UUID_STRING", "ZEROIFNULL",
        ],
        // Function names are case-sensitive here.
        Dialect::ClickHouse => &[
            "any", "argMax", "argMin", "arrayFilter", "arrayJoin", "arrayMap", "arraySum", "avgIf", "countIf", "dateDiff", "dictGet", "formatDateTime",
            "formatReadableSize", "groupArray", "groupUniqArray", "has", "if", "ifNull", "JSONExtractInt", "JSONExtractString", "length", "multiIf",
            "now", "now64", "parseDateTimeBestEffort", "position", "quantile", "quantiles", "splitByChar", "sumIf", "toDate", "toDateTime",
            "toDateTime64", "toDecimal64", "toFloat64", "toInt64", "toStartOfDay", "toStartOfHour", "toStartOfInterval", "toStartOfMonth", "toString",
            "toUInt64", "toUnixTimestamp", "toYYYYMM", "topK", "tupleElement", "uniq", "uniqExact",
        ],
        Dialect::Trino => &[
            "APPROX_DISTINCT", "APPROX_PERCENTILE", "ARBITRARY", "ARRAY_AGG", "ARRAY_JOIN", "AT_TIMEZONE", "CARDINALITY", "COUNT_IF", "DATE_ADD",
            "DATE_DIFF", "DATE_FORMAT", "DATE_PARSE", "DATE_TRUNC", "ELEMENT_AT", "FORMAT", "FROM_ISO8601_TIMESTAMP", "FROM_UNIXTIME", "GREATEST", "IF",
            "JSON_EXTRACT", "JSON_EXTRACT_SCALAR", "JSON_PARSE", "LEAST", "LISTAGG", "MAP_AGG", "MAX_BY", "MIN_BY", "NOW", "REGEXP_EXTRACT",
            "REGEXP_LIKE", "REGEXP_REPLACE", "SEQUENCE", "SPLIT", "SPLIT_PART", "STRPOS", "SUBSTR", "TO_UNIXTIME", "TRANSFORM", "TRY", "TRY_CAST",
            "UUID",
        ],
        Dialect::Cassandra => &[
            "BLOBASTEXT", "CURRENTDATE", "CURRENTTIME", "CURRENTTIMESTAMP", "CURRENTTIMEUUID", "MAXTIMEUUID", "MINTIMEUUID", "NOW", "TEXTASBLOB",
            "TODATE", "TOJSON", "TOKEN", "TOTIMESTAMP", "TOUNIXTIMESTAMP", "TTL", "UUID", "WRITETIME",
        ],
        Dialect::Hana => &[
            "ADD_DAYS", "ADD_MONTHS", "ADD_SECONDS", "CURRENT_SCHEMA", "DAYNAME", "DAYS_BETWEEN", "FIRST_VALUE", "GREATEST", "HASH_SHA256", "IFNULL",
            "INITCAP", "JSON_QUERY", "JSON_VALUE", "LAST_DAY", "LAST_VALUE", "LEAST", "LOCATE", "LPAD", "MAP", "MEDIAN", "MOD", "MONTHNAME",
            "MONTHS_BETWEEN", "NEWUID", "NVL", "POWER", "REPLACE_REGEXPR", "RPAD", "SECONDS_BETWEEN", "SQRT", "STRING_AGG", "SUBSTR",
            "SUBSTRING_REGEXPR", "SYSUUID", "TO_CHAR", "TO_DATE", "TO_DECIMAL", "TO_NVARCHAR", "TO_SECONDDATE", "TO_TIMESTAMP", "TO_VARCHAR", "WEEK",
            "YEAR",
        ],
        Dialect::Db2 => &[
            "ADD_MONTHS", "CHAR", "DATE", "DAY", "DAYOFWEEK", "DAYS", "DECIMAL", "DECODE", "DIGITS", "FIRST_VALUE", "GREATEST", "HEX", "HOUR", "INTEGER",
            "JSON_OBJECT", "JSON_VALUE", "LAST_DAY", "LAST_VALUE", "LEAST", "LISTAGG", "LOCATE", "LPAD", "MEDIAN", "MOD", "MONTH", "MONTHS_BETWEEN",
            "NVL", "POWER", "QUARTER", "REGEXP_LIKE", "REGEXP_REPLACE", "REGEXP_SUBSTR", "RPAD", "SQRT", "SUBSTR", "TIMESTAMP", "TIMESTAMPDIFF",
            "TO_CHAR", "TO_DATE", "TRUNC", "VALUE", "VARCHAR", "VARCHAR_FORMAT", "YEAR",
        ],
        _ => &[],
    }
}

/// CQL only has these of the usual functions; the rest are not offered.
const CQL_FUNCTIONS: &[&str] = &["ABS", "AVG", "CAST", "COUNT", "MAX", "MIN", "ROUND", "SUM"];

fn common_functions(d: Dialect) -> &'static [&'static str] {
    match d {
        Dialect::Cassandra => CQL_FUNCTIONS,
        // All that `firestore.rs` reads.
        Dialect::Firestore => &["ARRAY_CONTAINS", "AVG", "COUNT", "SUM"],
        _ => BUILTIN_FUNCTIONS,
    }
}

/// Whether the cursor is inside a comment or a string, where names mean
/// nothing. Dollar-quoted strings hold code, so they do not count.
fn inside_text(t: &Token, cursor: usize) -> bool {
    let closed = match t.kind {
        TokenKind::Comment => t.text.starts_with("/*") && t.text.len() > 3 && t.text.ends_with("*/"),
        TokenKind::String if t.text.starts_with("'''") || t.text.starts_with("\"\"\"") => t.text.len() >= 6 && t.text.ends_with(&t.text[..3]),
        TokenKind::String if !t.text.starts_with('$') => {
            // An odd number of quotes means the closing one is still missing.
            let Some(quote) = t.text.chars().find(|c| matches!(c, '\'' | '"')) else { return false };
            t.text.ends_with(quote) && t.text.matches(quote).count() % 2 == 0
        }
        _ => return false,
    };
    t.start < cursor && (cursor < t.end || cursor == t.end && !closed)
}

/// Inside the column list of `INSERT INTO table (…)`: the table's columns
/// not listed yet.
fn insert_columns(tree: &Tree, at: usize, partial: &str, cat: &Catalog) -> Option<Vec<CompletionItem>> {
    let (t, d) = (tree.t, tree.d);
    let open = (0..at).rev().find(|i| t[*i].is_punct("(") && tree.close[*i].is_none_or(|c| c >= at))?;
    let mut start = open;
    while start > 0 && (t[start - 1].is_name() && !t[start - 1].is_kw("INTO") || t[start - 1].is_punct(".")) {
        start -= 1;
    }
    if start < 2 || !t[start - 1].is_kw("INTO") || !t[..start - 1].iter().rev().take(2).any(|x| x.is_kw("INSERT") || x.is_kw("REPLACE")) {
        return None;
    }
    let names: Vec<Name> = t[start..open].iter().filter(|x| x.is_name()).map(Name::of).collect();
    let (name, path) = names.split_last()?;
    let (_, relation) = cat.find(d, path, name)?;
    let end = tree.close[open].unwrap_or(t.len());
    let listed = |c: &ColumnMeta| t[open + 1..end].iter().enumerate().any(|(i, x)| open + 1 + i != at && x.is_name() && d.same(&x.text, x.quoted(), &c.name));
    let mut items: Vec<CompletionItem> = relation
        .columns
        .iter()
        .filter(|c| !listed(c))
        .filter_map(|c| {
            let rank = match_rank(&c.name, partial)?;
            let column = OutCol { name: c.name.clone(), data_type: Some(c.data_type.clone()), meta: Some(c.clone()) };
            let mut item = column_item(d, &column, &None);
            item.relevance = 100 + rank * 100;
            Some(item)
        })
        .collect();
    // In the table's own order, which is how the values are written.
    items.sort_by_key(|i| std::cmp::Reverse(i.relevance));
    Some(items)
}

/// BigQuery quotes a whole path at once (`` `project.dataset.table` ``):
/// read as the names it holds, each at its own place in the text.
fn split_paths(tokens: impl Iterator<Item = Token>, dialect: Dialect) -> Vec<Token> {
    let mut out = Vec::new();
    for t in tokens {
        // Names with escapes do not line up with the text; left whole.
        let closed = t.end - t.start == t.text.len() + 2;
        if dialect != Dialect::BigQuery || t.kind != TokenKind::QuotedIdent || !t.text.contains('.') || !(closed || t.end - t.start == t.text.len() + 1) {
            out.push(t);
            continue;
        }
        let mut at = t.start + 1;
        for (i, part) in t.text.split('.').enumerate() {
            if i > 0 {
                out.push(Token { kind: TokenKind::Punct, start: at - 1, end: at, text: ".".into() });
            }
            if !part.is_empty() {
                out.push(Token { kind: TokenKind::QuotedIdent, start: at, end: at + part.len(), text: part.into() });
            }
            at += part.len() + 1;
        }
    }
    out
}

pub fn complete(input: &str, cursor: usize, dialect: Dialect, cat: &Catalog) -> Completion {
    let d = SqlDialect::get(dialect);
    let cursor = cursor.min(input.len());
    let span = span_at(input, cursor, d);
    let local = &input[span.clone()];
    let lc = cursor - span.start;
    // A native MongoDB envelope completes as JSON; `/mongo` SQL falls through.
    if dialect == Dialect::MongoDb && local.trim_start().starts_with('{') {
        let mut c = crate::mongo_complete::complete_mongo(local, lc, cat).unwrap_or_default();
        c.replace = c.replace.start + span.start..c.replace.end + span.start;
        if c.items.is_empty() {
            c.replace = cursor..cursor;
        }
        return c;
    }
    let all = tokenize(local, d);
    if all.iter().any(|t| inside_text(t, lc)) {
        return Completion { items: vec![], replace: cursor..cursor };
    }
    let tokens: Vec<Token> = split_paths(all.into_iter().filter(|t| !t.is_trivia()), dialect);
    let tree = Tree::build(&tokens, d);
    let r = Resolver { tree: &tree, input: local, dialect, cat, d };

    // The word being typed.
    let at_cursor = tokens.iter().find(|t| t.start < lc && lc <= t.end && t.is_name());
    let partial = at_cursor.filter(|t| !(t.kind == TokenKind::Keyword && STRUCTURAL.contains(&t.text.as_str())));
    let keyword_at_cursor = at_cursor.filter(|t| t.kind == TokenKind::Keyword && t.end == lc);
    let replace = match partial.or(keyword_at_cursor) {
        Some(t) => span.start + t.start..span.start + t.end,
        None => cursor..cursor,
    };
    let word_start = partial.or(keyword_at_cursor).map_or(lc, |t| t.start);

    // Innermost block and SELECT containing the cursor.
    let first_after = tokens.iter().position(|t| t.start >= word_start).unwrap_or(tokens.len());
    if let Some(items) = insert_columns(&tree, first_after, partial.map_or("", |t| t.text.as_str()), cat) {
        return Completion { items, replace };
    }
    let mut block = 0;
    for (i, b) in tree.blocks.iter().enumerate().skip(1) {
        let opened = b.range.start <= first_after;
        let closed = b.range.end < first_after;
        if opened && !closed && b.range.start > tree.blocks[block].range.start {
            block = i;
        }
    }
    let parts = &tree.blocks[block].parts;
    let part_idx = parts.iter().rposition(|p| p.range.start <= first_after).unwrap_or(0);
    let part = parts.get(part_idx).cloned().unwrap_or_default();
    let before_owned: Vec<&Token> = tokens[part.range.start.min(first_after)..first_after].iter().collect();
    let before: Vec<&Token> = if part_idx == 0 {
        // Include the WITH clause's trailing context (e.g. `WITH x AS (…) SELECT`).
        let b = &tree.blocks[block];
        tokens[b.range.start.min(first_after)..first_after].iter().collect()
    } else {
        before_owned
    };
    let ctx = Ctx { clause: detect_clause(&before), before, partial, keyword_at_cursor };

    let mut items = suggest(&ctx, &r, block, &part, d, cat);
    items.sort_by(|a, b| b.relevance.cmp(&a.relevance).then_with(|| a.label.to_lowercase().cmp(&b.label.to_lowercase())));
    let mut seen = HashSet::new();
    items.retain(|i| seen.insert((i.kind as u8, i.label.clone(), i.insert.clone())));
    Completion { items, replace }
}

/// The catalog column the name under the cursor refers to (`col`,
/// `alias.col`), resolved through the statement's scope like completion.
/// For the status bar's column comment.
pub fn column_at(input: &str, cursor: usize, dialect: Dialect, cat: &Catalog) -> Option<ColumnMeta> {
    let d = SqlDialect::get(dialect);
    let cursor = cursor.min(input.len());
    let span = span_at(input, cursor, d);
    let local = &input[span.clone()];
    let lc = cursor - span.start;
    let tokens: Vec<Token> = split_paths(tokenize(local, d).into_iter().filter(|t| !t.is_trivia()), dialect);
    let at = tokens.iter().position(|t| t.start <= lc && lc <= t.end && t.is_name())?;
    if tokens.get(at + 1).is_some_and(|t| t.is_punct(".") || t.is_punct("(")) {
        return None;
    }
    let tree = Tree::build(&tokens, d);
    let r = Resolver { tree: &tree, input: local, dialect, cat, d };
    let mut block = 0;
    for (i, b) in tree.blocks.iter().enumerate().skip(1) {
        if b.range.start <= at && at < b.range.end && b.range.start > tree.blocks[block].range.start {
            block = i;
        }
    }
    let parts = &tree.blocks[block].parts;
    let part = parts.iter().rposition(|p| p.range.start <= at).and_then(|i| parts.get(i)).cloned().unwrap_or_default();
    let in_scope = scope(&r, block, &part);
    let before: Vec<&Token> = tokens[..at].iter().collect();
    let path = qualifier_path(&before);
    let word = Name::of(&tokens[at]);
    let matches = |s: &InScope| s.columns.iter().find(|c| d.same(&word.text, word.quoted, &c.name)).and_then(|c| c.meta.clone());
    match path.as_slice() {
        [] => in_scope.iter().find_map(matches),
        [q] => in_scope.iter().filter(|s| d.same(&q.text, q.quoted, &s.source.alias.text) || d.same(&s.source.alias.text, s.source.alias.quoted, &q.text)).find_map(matches),
        _ => None,
    }
}

/// Sources in scope at the cursor: the current SELECT's, then outer blocks'
/// (correlated references), skipping aliases already bound.
fn scope(r: &Resolver, block: usize, part: &Part) -> Vec<InScope> {
    let mut out: Vec<InScope> = Vec::new();
    let add = |b: usize, s: &Source, out: &mut Vec<InScope>| {
        if out.iter().any(|x| r.d.same(&s.alias.text, s.alias.quoted, &x.source.alias.text) && !s.alias.text.is_empty()) {
            return;
        }
        let resolved = r.source_columns(b, s, 0);
        out.push(InScope {
            source: s.clone(),
            columns: resolved.as_ref().map(|x| x.0.clone()).unwrap_or_default(),
            origin: resolved.map(|x| x.1),
        });
    };
    for s in &part.sources {
        add(block, s, &mut out);
    }
    let mut b = r.tree.blocks[block].parent;
    let mut child_start = r.tree.blocks[block].range.start;
    while let Some(pb) = b {
        // The outer SELECT that contains this subquery.
        if let Some(p) = r.tree.blocks[pb].parts.iter().find(|p| p.range.start < child_start && child_start <= p.range.end) {
            for s in &p.sources {
                add(pb, s, &mut out);
            }
        }
        child_start = r.tree.blocks[pb].range.start;
        b = r.tree.blocks[pb].parent;
    }
    out
}

fn column_item(d: &SqlDialect, col: &OutCol, origin: &Option<SourceOrigin>) -> CompletionItem {
    let mut item = CompletionItem::new(ItemKind::Column, &col.name, d.ident(&col.name, true), 0);
    if let Some(t) = &col.data_type {
        item.detail = Some(t.clone());
    }
    match origin {
        Some(SourceOrigin::Cte(name)) => {
            item.tag = Some(format!("CTE {name}"));
            item.documentation = Some(format!("Defined in CTE {name}"));
        }
        _ => {
            if let Some(m) = &col.meta {
                let mut lines = vec![format!("{}{}", m.data_type, if m.nullable { "" } else { " · NOT NULL" })];
                if m.is_primary_key {
                    lines.push("Primary key".into());
                }
                if let Some(fk) = &m.foreign_key_to {
                    lines.push(format!("References {}.{}.{}", fk.schema, fk.table, fk.column));
                }
                if let Some(desc) = &m.description {
                    lines.push(desc.clone());
                }
                item.tag = if m.is_primary_key { Some("PK".into()) } else if m.foreign_key_to.is_some() { Some("FK".into()) } else { None };
                item.documentation = Some(lines.join("\n"));
            }
        }
    }
    item
}

fn keyword(label: &str, insert: &str, relevance: i32) -> CompletionItem {
    CompletionItem::new(ItemKind::Keyword, label, insert, relevance)
}

fn suggest(ctx: &Ctx, r: &Resolver, block: usize, part: &Part, d: &SqlDialect, cat: &Catalog) -> Vec<CompletionItem> {
    let partial = ctx.partial.map_or("", |t| t.text.as_str());
    let prefix = ctx.partial.or(ctx.keyword_at_cursor).map(|t| t.text.as_str());

    if ctx.before.is_empty() && prefix.is_none() {
        return vec![CompletionItem::new(ItemKind::Snippet, "SELECT * FROM", "SELECT * FROM ", 100)];
    }

    // `ORDER |` / `GROUP |`
    if let Some(last) = ctx.before.last()
        && (last.is_kw("ORDER") || last.is_kw("GROUP")) && prefix.is_none_or(|p| starts_with_ci("BY", p)) && ctx.keyword_at_cursor.is_none() {
            return vec![keyword("BY", "BY ", 1000)];
        }

    let seg = source_segment(&ctx.before);
    let in_sources = matches!(ctx.clause, Clause::From | Clause::Join);
    let relation_slot = in_sources && is_relation_slot(&seg, ctx.partial, d);
    let after_relation = in_sources && !relation_slot;

    let joins = d.dialect != Dialect::Cassandra;

    // Keyword snippets while typing a word.
    if let Some(p) = prefix {
        let mut out = Vec::new();
        let mut offer = |trigger: &str, label: &str, insert: &str, rel: i32, ok: bool| {
            if ok && starts_with_ci(trigger, p) {
                out.push(CompletionItem::new(ItemKind::Snippet, label, insert, rel));
            }
        };
        let scope_empty = part.sources.is_empty();
        offer("SELECT", "SELECT * FROM", "SELECT * FROM ", 100, ctx.clause == Clause::Unknown || (ctx.clause == Clause::SelectList && scope_empty && ctx.before.len() <= 1));
        offer("ORDER", "ORDER BY", "ORDER BY ", 80, ctx.clause == Clause::Unknown || ctx.clause == Clause::OrderBy || after_relation);
        offer("GROUP", "GROUP BY", "GROUP BY ", 80, ctx.clause == Clause::Unknown || ctx.clause == Clause::GroupBy || after_relation);
        offer("LEFT", "LEFT JOIN", "LEFT JOIN ", 75, joins && (ctx.clause == Clause::Unknown || after_relation));
        offer("INNER", "INNER JOIN", "INNER JOIN ", 75, joins && (ctx.clause == Clause::Unknown || after_relation));
        if !out.is_empty() {
            return out;
        }
    }

    if in_sources && last_source_kind(&ctx.before) == Some("join") && after_relation && !seg.is_empty() && !join_without_condition(&ctx.before) && !pending_join_modifier(&seg) {
        let mut out = vec![keyword("ON", "ON ", 1000)];
        if d.dialect != Dialect::SqlServer {
            out.push(keyword("USING", "USING (", 990));
        }
        return out.into_iter().filter(|i| prefix.is_none_or(|p| starts_with_ci(&i.label, p))).collect();
    }

    if in_sources && pending_join_modifier(&seg) {
        return if prefix.is_none_or(|p| starts_with_ci("JOIN", p)) { vec![keyword("JOIN", "JOIN ", 90)] } else { vec![] };
    }

    if relation_slot {
        return relation_items(ctx, r, block, d, cat, &seg, partial);
    }

    let in_scope = scope(r, block, part);

    if ctx.clause == Clause::Using {
        return using_items(&in_scope, d, partial);
    }

    // Qualified: `alias.` or `alias.par`
    let qualifier = qualifier_path(&ctx.before);
    if !qualifier.is_empty() {
        let items = qualified_items(&qualifier, &in_scope, d, partial);
        // Not an alias: `schema.` before a function call.
        if items.is_empty() && let [schema] = qualifier.as_slice() {
            return cat
                .functions()
                .filter(|(s, f)| d.same(&schema.text, schema.quoted, &s.name) && starts_with_ci(&f.name, partial))
                .map(|(_, f)| function_item(f, d.ident(&f.name, true), 100))
                .collect();
        }
        return items;
    }

    if after_relation {
        let transitions: &[(&str, &str, i32)] = if joins {
            &[("WHERE", "WHERE ", 90), ("JOIN", "JOIN ", 85), ("GROUP BY", "GROUP BY ", 80), ("HAVING", "HAVING ", 70), ("ORDER BY", "ORDER BY ", 80)]
        } else {
            &[("WHERE", "WHERE ", 90), ("ORDER BY", "ORDER BY ", 80), ("GROUP BY", "GROUP BY ", 75), ("LIMIT", "LIMIT ", 70), ("ALLOW FILTERING", "ALLOW FILTERING", 60)]
        };
        return transitions
            .iter()
            .filter(|(l, _, _)| prefix.is_none_or(|p| starts_with_ci(l, p)))
            .map(|(l, i, rel)| keyword(l, i, *rel))
            .collect();
    }

    if ctx.clause == Clause::SelectList && in_scope.is_empty() {
        // Only before anything is typed: accepting it would replace the word.
        let mut out: Vec<CompletionItem> = partial.is_empty().then(|| CompletionItem::new(ItemKind::Star, "*", "*", 90)).into_iter().collect();
        out.extend(function_items(cat, d, partial, 70));
        return out;
    }

    if !matches!(ctx.clause, Clause::SelectList | Clause::Where | Clause::GroupBy | Clause::Having | Clause::OrderBy | Clause::On | Clause::Set) {
        return vec![];
    }

    let mut out = Vec::new();
    if ctx.clause == Clause::On {
        out.extend(join_predicates(ctx, r, block, part, d, partial));
    }
    let is_select = ctx.clause == Clause::SelectList;
    let selected = if is_select { selected_columns(&ctx.before) } else { HashSet::new() };
    let mut counts: HashMap<String, usize> = HashMap::new();
    for s in &in_scope {
        for c in &s.columns {
            *counts.entry(c.name.to_lowercase()).or_default() += 1;
        }
    }
    let mut all = Vec::new();
    for s in &in_scope {
        let alias_text = if s.source.alias.text.is_empty() { None } else { Some(d.ident(&s.source.alias.text, s.source.alias.quoted)) };
        for c in &s.columns {
            let Some(rank) = match_rank(&c.name, partial) else { continue };
            let key = c.name.to_lowercase();
            let ambiguous = counts.get(&key).copied().unwrap_or(0) > 1;
            let qualified_key = format!("{}.{}", s.source.alias.text.to_lowercase(), key);
            if is_select && (selected.contains(&qualified_key) || (!ambiguous && selected.contains(&key))) {
                continue;
            }
            let mut item = column_item(d, c, &s.origin);
            if ambiguous
                && let Some(a) = &alias_text {
                    item.insert = format!("{a}.{}", item.insert);
                }
            let alias_label = &s.source.alias.text;
            item.detail = Some(match &c.data_type {
                Some(t) => format!("{alias_label}.{} ({t})", c.name),
                None => format!("{alias_label}.{}", c.name),
            });
            let aliased = s.source.alias.text != s.source.name.text;
            item.relevance = if aliased { 85 } else { 80 } + rank * 100;
            if is_select {
                all.push(item.insert.clone());
            }
            out.push(item);
        }
    }
    out.extend(function_items(cat, d, partial, 50));
    if is_select && !all.is_empty() {
        let joined = all.join(", ");
        out.push(CompletionItem::new(ItemKind::AllColumns, "All columns", joined.clone(), 40).detail(joined));
    }
    out
}

fn relation_items(ctx: &Ctx, r: &Resolver, block: usize, d: &SqlDialect, cat: &Catalog, seg: &[&Token], partial: &str) -> Vec<CompletionItem> {
    // `schema.` qualifier
    let path = qualifier_path(seg);
    let in_path = cat.schema_matcher(d, &path);
    let _ = ctx;
    let mut out = Vec::new();
    if path.is_empty() {
        for s in &cat.schemas {
            if partial.is_empty() || starts_with_ci(&s.name, partial) {
                out.push(CompletionItem::new(ItemKind::Schema, &s.name, d.ident(&s.name, true), 95).detail("schema"));
            }
        }
        for cte in r.visible_ctes(block) {
            if partial.is_empty() || starts_with_ci(&cte.name.text, partial) {
                out.push(CompletionItem::new(ItemKind::Cte, &cte.name.text, d.ident(&cte.name.text, cte.name.quoted), 100).detail("CTE"));
            }
        }
    }
    // A table outside the default schemas needs its schema to be found. Where
    // the default is not known, only a repeated name gets it.
    let default_unknown = matches!(d.dialect, Dialect::Jdbc | Dialect::Odbc | Dialect::MongoDb | Dialect::S3);
    let mut name_counts: HashMap<String, usize> = HashMap::new();
    for s in &cat.schemas {
        for rel in &s.relations {
            *name_counts.entry(rel.name.to_lowercase()).or_default() += 1;
        }
    }
    for s in &cat.schemas {
        if !in_path(&s.name) {
            continue;
        }
        let system = system_schema(d.dialect, &s.name);
        for rel in &s.relations {
            if !(partial.is_empty() || starts_with_ci(&rel.name, partial)) {
                continue;
            }
            let table = d.ident(&rel.name, true);
            let duplicated = name_counts.get(&rel.name.to_lowercase()).copied().unwrap_or(0) > 1;
            let in_default = cat.default_schemas.iter().any(|x| x.eq_ignore_ascii_case(&s.name));
            let insert = if path.is_empty() && (duplicated || !default_unknown) && !in_default && !s.name.is_empty() {
                format!("{}.{table}", d.ident(&s.name, true))
            } else {
                table
            };
            let kind = if rel.kind == RelationKind::View { ItemKind::View } else { ItemKind::Table };
            let mut item = CompletionItem::new(kind, &rel.name, insert, if system { 70 } else { 90 }).detail(&s.name);
            item.documentation = rel.description.clone();
            out.push(item);
        }
    }
    out
}

/// Names before the cursor joined by dots: `a.b.` → [a, b].
fn qualifier_path(before: &[&Token]) -> Vec<Name> {
    let mut path = Vec::new();
    let mut i = before.len();
    while i >= 2 && before[i - 1].is_punct(".") && before[i - 2].is_name() {
        path.insert(0, Name::of(before[i - 2]));
        i -= 2;
    }
    path
}

fn qualified_items(path: &[Name], in_scope: &[InScope], d: &SqlDialect, partial: &str) -> Vec<CompletionItem> {
    let first = &path[0];
    let (mut columns, origin): (Vec<ColumnMeta>, Option<SourceOrigin>) =
        match in_scope.iter().find(|s| d.same(&first.text, first.quoted, &s.source.alias.text) || d.same(&s.source.alias.text, s.source.alias.quoted, &first.text)) {
            Some(s) => {
                if path.len() == 1 {
                    let mut items: Vec<CompletionItem> = s
                        .columns
                        .iter()
                        .filter_map(|c| match_rank(&c.name, partial).map(|rank| (c, rank)))
                        .map(|(c, rank)| {
                            let mut item = column_item(d, c, &s.origin);
                            item.relevance = 100 + rank * 100;
                            item
                        })
                        .collect();
                    items.sort_by(|a, b| b.relevance.cmp(&a.relevance).then(a.label.cmp(&b.label)));
                    return items;
                }
                (s.columns.iter().filter_map(|c| c.meta.clone()).collect(), s.origin.clone())
            }
            // A nested field path on an unqualified column (`col.field.`).
            None => (in_scope.iter().flat_map(|s| s.columns.iter().filter_map(|c| c.meta.clone())).collect(), None),
        };
    let rest = if in_scope.iter().any(|s| d.same(&first.text, first.quoted, &s.source.alias.text)) { &path[1..] } else { path };
    for seg in rest {
        let found: Vec<&ColumnMeta> = columns.iter().filter(|c| d.same(&seg.text, seg.quoted, &c.name)).collect();
        match found.as_slice() {
            [one] if !one.fields.is_empty() && !one.data_type.ends_with("[]") => columns = one.fields.clone(),
            _ => return vec![],
        }
    }
    let _ = origin;
    columns
        .iter()
        .filter_map(|c| match_rank(&c.name, partial).map(|rank| (c, rank)))
        .map(|(c, rank)| CompletionItem::new(ItemKind::Column, &c.name, d.ident(&c.name, true), 100 + rank * 100).detail(&c.data_type))
        .collect()
}

fn using_items(in_scope: &[InScope], d: &SqlDialect, partial: &str) -> Vec<CompletionItem> {
    let local: Vec<&InScope> = in_scope.iter().filter(|s| !s.columns.is_empty()).collect();
    if local.len() < 2 {
        return vec![];
    }
    let right = local.last().unwrap();
    let left: HashSet<String> = local[..local.len() - 1].iter().flat_map(|s| s.columns.iter().map(|c| c.name.to_lowercase())).collect();
    let mut seen = HashSet::new();
    right
        .columns
        .iter()
        .filter(|c| left.contains(&c.name.to_lowercase()) && seen.insert(c.name.to_lowercase()))
        .filter_map(|c| match_rank(&c.name, partial).map(|rank| (c, rank)))
        .map(|(c, rank)| {
            let mut item = CompletionItem::new(ItemKind::Column, &c.name, d.ident(&c.name, true), 100 + rank * 100);
            item.detail = c.data_type.clone();
            item
        })
        .collect()
}

/// Full `a.x = b.y` predicates from foreign keys, at the start of an ON.
fn join_predicates(ctx: &Ctx, r: &Resolver, block: usize, part: &Part, d: &SqlDialect, partial: &str) -> Vec<CompletionItem> {
    let walk = depth_walk(&ctx.before);
    let Some(on) = walk.iter().rposition(|(dp, t)| *dp == 0 && t.is_kw("ON")) else { return vec![] };
    if on + 1 != ctx.before.len() {
        return vec![];
    }
    // Sources declared before this ON; the last one is the relation just joined.
    let on_pos = ctx.before[on].start;
    let sources: Vec<&Source> = part.sources.iter().filter(|s| s.at < on_pos).collect();
    if sources.len() < 2 {
        return vec![];
    }
    let resolve = |s: &Source| -> Option<(String, String, Vec<ColumnMeta>)> {
        match r.source_columns(block, s, 0)? {
            (cols, SourceOrigin::Catalog(schema, table)) => Some((schema, table, cols.into_iter().filter_map(|c| c.meta).collect())),
            _ => None,
        }
    };
    let right = sources[sources.len() - 1];
    let Some((rs, rt, rcols)) = resolve(right) else { return vec![] };
    let name = |s: &Source, col: &str| format!("{}.{}", d.ident(&s.alias.text, s.alias.quoted), d.ident(col, true));
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for left in sources[..sources.len() - 1].iter().rev() {
        let Some((ls, lt, lcols)) = resolve(left) else { continue };
        let mut add = |src: &Source, cols: &[ColumnMeta], dst: &Source, ds: &str, dt: &str| {
            for c in cols {
                let Some(fk) = &c.foreign_key_to else { continue };
                if !(fk.schema.eq_ignore_ascii_case(ds) && fk.table.eq_ignore_ascii_case(dt)) {
                    continue;
                }
                let predicate = format!("{} = {}", name(src, &c.name), name(dst, &fk.column));
                if (!partial.is_empty() && !predicate.to_lowercase().contains(&partial.to_lowercase())) || !seen.insert(predicate.clone()) {
                    continue;
                }
                let mut item = CompletionItem::new(ItemKind::JoinCondition, &predicate, &predicate, 1000);
                item.tag = Some("foreign key".into());
                out.push(item);
            }
        };
        add(right, &rcols, left, &ls, &lt);
        add(left, &lcols, right, &rs, &rt);
    }
    out
}

fn selected_columns(before: &[&Token]) -> HashSet<String> {
    let walk = depth_walk(before);
    let Some(sel) = walk.iter().rposition(|(dp, t)| *dp == 0 && t.is_kw("SELECT")) else { return HashSet::new() };
    let mut segments: Vec<Vec<&Token>> = vec![vec![]];
    for (dp, t) in &walk[sel + 1..] {
        if *dp == 0 && t.is_punct(",") {
            segments.push(vec![]);
        } else {
            segments.last_mut().unwrap().push(t);
        }
    }
    segments.pop();
    let mut used = HashSet::new();
    for seg in segments {
        if seg.iter().any(|t| t.is_punct("(") || t.is_punct(")")) || !seg.first().is_some_and(|t| matches!(t.kind, TokenKind::Ident | TokenKind::QuotedIdent)) {
            continue;
        }
        let (source, rest) = if seg.len() >= 3 && seg[1].is_punct(".") && seg[2].is_name() {
            (format!("{}.{}", seg[0].text.to_lowercase(), seg[2].text.to_lowercase()), &seg[3..])
        } else {
            (seg[0].text.to_lowercase(), &seg[1..])
        };
        let valid = match rest {
            [] => true,
            [a] => matches!(a.kind, TokenKind::Ident | TokenKind::QuotedIdent),
            [kw, a] => kw.is_kw("AS") && a.is_name(),
            _ => false,
        };
        if valid {
            used.insert(source);
        }
    }
    used
}

fn function_item(f: &FunctionMeta, insert: String, relevance: i32) -> CompletionItem {
    let mut item = CompletionItem::new(ItemKind::Function, &f.name, insert, relevance);
    item.detail = f.return_type.clone();
    item
}

fn function_items(cat: &Catalog, d: &SqlDialect, partial: &str, relevance: i32) -> Vec<CompletionItem> {
    if partial.is_empty() {
        return vec![];
    }
    let mut out: Vec<CompletionItem> = cat
        .functions()
        .filter(|(_, f)| starts_with_ci(&f.name, partial))
        .map(|(s, f)| {
            let name = d.ident(&f.name, true);
            // SQL Server only calls its functions with the schema; elsewhere it
            // is needed outside the default one.
            let in_default = cat.default_schemas.iter().any(|x| x.eq_ignore_ascii_case(&s.name));
            let qualify = !s.name.is_empty() && (d.dialect == Dialect::SqlServer || !in_default && !system_schema(d.dialect, &s.name));
            let insert = if qualify { format!("{}.{name}", d.ident(&s.name, true)) } else { name };
            function_item(f, insert, relevance)
        })
        .collect();
    for f in common_functions(d.dialect).iter().chain(dialect_functions(d.dialect)).filter(|f| starts_with_ci(f, partial)) {
        out.push(CompletionItem::new(ItemKind::Function, *f, *f, relevance - 5));
    }
    out
}
