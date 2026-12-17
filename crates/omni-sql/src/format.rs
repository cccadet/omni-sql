//! SQL formatting with polyglot-sql (docs/NATIVE_ARCHITECTURE.md: one parser
//! for scope, editability and formatting). Each statement is formatted on its
//! own; one that does not parse is kept exactly as written, so formatting
//! never damages a script.

use omni_core::Dialect;
use serde::{Deserialize, Serialize};

use crate::dialect::SqlDialect;
use crate::lexer::TokenKind;
use crate::scope::polyglot_dialect;
use crate::split::split;

/// Letter case for one kind of word. `Preserve` keeps what the formatter
/// writes (keywords and function names come out in upper case).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Case {
    #[default]
    Preserve,
    Upper,
    Lower,
}

impl Case {
    fn apply(self, s: &str) -> String {
        match self {
            Case::Preserve => s.to_string(),
            Case::Upper => s.to_uppercase(),
            Case::Lower => s.to_lowercase(),
        }
    }
}

/// Formatter settings (the old app's `formatterSettings`; field names match
/// it so its saved JSON reads as is).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FormatOptions {
    pub keyword_case: Case,
    pub data_type_case: Case,
    pub function_case: Case,
    /// Unquoted identifiers only; quoted names are never changed.
    pub identifier_case: Case,
    pub tab_width: u8,
    pub use_tabs: bool,
}

impl Default for FormatOptions {
    fn default() -> Self {
        Self { keyword_case: Case::Upper, data_type_case: Case::Upper, function_case: Case::Preserve, identifier_case: Case::Preserve, tab_width: 2, use_tabs: false }
    }
}

const DATA_TYPES: &[&str] = &[
    "INT", "INTEGER", "SMALLINT", "BIGINT", "TINYINT", "MEDIUMINT", "DECIMAL", "NUMERIC", "NUMBER", "REAL", "FLOAT", "DOUBLE", "PRECISION", "VARCHAR",
    "VARCHAR2", "NVARCHAR", "NVARCHAR2", "CHAR", "NCHAR", "CHARACTER", "VARYING", "TEXT", "CLOB", "NCLOB", "BLOB", "BOOLEAN", "BOOL", "BIT", "DATE", "TIME",
    "TIMESTAMP", "TIMESTAMPTZ", "DATETIME", "DATETIME2", "DATETIMEOFFSET", "INTERVAL", "UUID", "JSON", "JSONB", "BYTEA", "BINARY", "VARBINARY", "RAW",
    "UNIQUEIDENTIFIER", "SERIAL", "BIGSERIAL", "MONEY", "XML",
];

/// Keywords that take a parenthesis without being a function call.
const NOT_FUNCTIONS: &[&str] = &[
    "IN", "VALUES", "EXISTS", "AS", "OVER", "USING", "ON", "AND", "OR", "NOT", "ALL", "ANY", "SOME", "FILTER", "WITHIN", "KEY", "UNIQUE", "CHECK", "PRIMARY",
    "FOREIGN", "REFERENCES", "INTO", "TABLE", "FROM", "JOIN", "WHERE", "SELECT", "BY", "LATERAL", "ROW", "WITH", "RECURSIVE", "INDEX", "VIEW", "UPDATE",
    "SET", "THEN", "ELSE", "WHEN", "RETURNS", "IF", "UNION", "EXCEPT", "INTERSECT", "PARTITION", "TABLESAMPLE", "UNNEST",
];

/// Applies `opts`' letter case and indentation to formatter output.
fn restyle(sql: &str, d: &SqlDialect, opts: &FormatOptions) -> String {
    let tokens = crate::lexer::tokenize(sql, d);
    let significant: Vec<usize> = tokens.iter().enumerate().filter(|(_, t)| !t.is_trivia()).map(|(i, _)| i).collect();
    let mut next_sig = vec![None; tokens.len()];
    let mut prev_sig = vec![None; tokens.len()];
    for w in significant.windows(2) {
        next_sig[w[0]] = Some(w[1]);
        prev_sig[w[1]] = Some(w[0]);
    }
    let indent = if opts.use_tabs { "\t".to_string() } else { " ".repeat(opts.tab_width.clamp(1, 8) as usize) };
    let mut out = String::with_capacity(sql.len());
    for (i, t) in tokens.iter().enumerate() {
        let src = &sql[t.start..t.end];
        let call = next_sig[i].is_some_and(|n| tokens[n].is_punct("("));
        let after_dot = prev_sig[i].is_some_and(|p| tokens[p].is_punct("."));
        let prev_kw = prev_sig[i].map(|p| tokens[p].text.as_str()).unwrap_or("");
        match t.kind {
            TokenKind::Whitespace if src.contains('\n') && (opts.use_tabs || opts.tab_width != 2) => {
                // The formatter indents with two spaces per level.
                let mut lines = src.split('\n');
                out.push_str(lines.next().unwrap_or(""));
                for line in lines {
                    let spaces = line.len() - line.trim_start_matches(' ').len();
                    out.push('\n');
                    out.push_str(&indent.repeat(spaces / 2));
                    out.push_str(&" ".repeat(spaces % 2));
                    out.push_str(&line[spaces..]);
                }
            }
            TokenKind::Keyword | TokenKind::Ident if DATA_TYPES.contains(&t.text.to_uppercase().as_str()) && !after_dot && !(call && t.kind == TokenKind::Ident) => {
                out.push_str(&opts.data_type_case.apply(src))
            }
            TokenKind::Keyword if call && !NOT_FUNCTIONS.contains(&t.text.as_str()) => out.push_str(&opts.function_case.apply(src)),
            TokenKind::Keyword => out.push_str(&opts.keyword_case.apply(src)),
            TokenKind::Ident if call && !matches!(prev_kw, "INTO" | "TABLE" | "REFERENCES" | "ON" | "INDEX" | "VIEW" | "EXISTS" | "WITH" | "RECURSIVE" | "UPDATE" | "JOIN" | "FROM") => {
                out.push_str(&opts.function_case.apply(src))
            }
            TokenKind::Ident => out.push_str(&opts.identifier_case.apply(src)),
            _ => out.push_str(src),
        }
    }
    out
}

pub fn format_sql(sql: &str, dialect: Dialect) -> String {
    format_sql_with(sql, dialect, &FormatOptions::default())
}

pub fn format_sql_with(sql: &str, dialect: Dialect, opts: &FormatOptions) -> String {
    let d = SqlDialect::get(dialect);
    let statements = split(sql, d);
    if statements.is_empty() {
        return sql.to_string();
    }
    let target = polyglot_dialect(dialect);
    let mut out = String::new();
    for (i, s) in statements.iter().enumerate() {
        let text = sql[s.range.clone()].trim();
        let terminated = text.ends_with(';') || sql[s.range.end..].trim_start().starts_with(';');
        let body = text.trim_end_matches(';').trim_end();
        if i > 0 {
            out.push_str("\n\n");
        }
        let json = if dialect == Dialect::MongoDb { format_json(body) } else { None };
        if let Some(json) = json {
            out.push_str(&json);
            if terminated || i + 1 < statements.len() {
                out.push(';');
            }
            continue;
        }
        match polyglot_sql::format(body, target) {
            Ok(parts) if parts.len() == 1 => {
                out.push_str(&restyle(&parts[0], d, opts));
                // Keep terminators where the user had them, and between statements.
                if terminated || i + 1 < statements.len() {
                    out.push(';');
                }
            }
            // Not understood: exactly as written.
            _ => {
                out.push_str(text);
                if !text.ends_with(';') && (terminated || i + 1 < statements.len()) {
                    out.push(';');
                }
            }
        }
    }
    if sql.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// A MongoDB JSON command, indented by two spaces. Only whitespace outside
/// strings changes, so numbers and Extended JSON keep their exact text.
/// `None` when the text is not valid JSON (it is then kept as written).
fn format_json(text: &str) -> Option<String> {
    if !text.starts_with(['{', '[']) || serde_json::from_str::<serde::de::IgnoredAny>(text).is_err() {
        return None;
    }
    let mut out = String::with_capacity(text.len() * 2);
    let mut depth = 0usize;
    let mut chars = text.chars().peekable();
    let newline = |out: &mut String, depth: usize| {
        out.push('\n');
        out.push_str(&"  ".repeat(depth));
    };
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                out.push('"');
                while let Some(s) = chars.next() {
                    out.push(s);
                    match s {
                        '\\' => out.extend(chars.next()),
                        '"' => break,
                        _ => {}
                    }
                }
            }
            '{' | '[' => {
                out.push(c);
                while chars.peek().is_some_and(|n| n.is_whitespace()) {
                    chars.next();
                }
                // `{}` and `[]` stay on one line.
                if chars.peek().is_some_and(|&n| n == '}' || n == ']') {
                    out.extend(chars.next());
                } else {
                    depth += 1;
                    newline(&mut out, depth);
                }
            }
            '}' | ']' => {
                depth = depth.saturating_sub(1);
                newline(&mut out, depth);
                out.push(c);
            }
            ',' => {
                out.push(',');
                newline(&mut out, depth);
            }
            ':' => out.push_str(": "),
            c if c.is_whitespace() => {}
            c => out.push(c),
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_mongodb_json_commands() {
        let text = r#"{"collection":"orders","operation":"find","filter":{"n":12345678901234567890123,"a":[],"s":"x, {y}: \"z\""}};{ "collection" : "c", "operation":"aggregate","pipeline":[{"$match":{}}]}"#;
        let out = format_sql_with(text, Dialect::MongoDb, &FormatOptions::default());
        assert_eq!(
            out,
            "{\n  \"collection\": \"orders\",\n  \"operation\": \"find\",\n  \"filter\": {\n    \"n\": 12345678901234567890123,\n    \"a\": [],\n    \"s\": \"x, {y}: \\\"z\\\"\"\n  }\n};\n\n{\n  \"collection\": \"c\",\n  \"operation\": \"aggregate\",\n  \"pipeline\": [\n    {\n      \"$match\": {}\n    }\n  ]\n}"
        );
        // Not JSON: kept as written.
        assert_eq!(format_sql_with("{collection: x}", Dialect::MongoDb, &FormatOptions::default()), "{collection: x}");
    }

    #[test]
    fn formats_each_statement_and_keeps_literals() {
        let out = format_sql("select a, \"B c\" from t where x = 'it''s';update t set a=1 where id=2", Dialect::Postgres);
        assert!(out.starts_with("SELECT"), "{out}");
        assert!(out.contains("\"B c\"") && out.contains("'it''s'"), "{out}");
        assert!(out.contains(";\n\nUPDATE"), "{out}");
        assert!(!out.ends_with(';'), "no terminator was added at the end: {out}");
    }

    #[test]
    fn keeps_unparseable_statements_untouched() {
        let sql = "select a from t;\nselect from where (;";
        let out = format_sql(sql, Dialect::Postgres);
        assert!(out.ends_with("select from where (;"), "{out}");
    }

    #[test]
    fn applies_case_and_indent_options() {
        let opts = FormatOptions { keyword_case: Case::Lower, function_case: Case::Lower, data_type_case: Case::Lower, identifier_case: Case::Upper, tab_width: 4, use_tabs: false };
        let out = format_sql_with("select count(id), cast(a as varchar(10)), \"Keep\" from orders where id in (select user_id from t)", Dialect::Postgres, &opts);
        assert!(out.starts_with("select\n    count(ID)"), "{out}");
        assert!(out.contains("cast(A as varchar(10))") && out.contains("\"Keep\"") && out.contains(" in ("), "{out}");
        assert!(out.contains("from ORDERS"), "{out}");
        let tabs = format_sql_with("select a, b from t", Dialect::Postgres, &FormatOptions { use_tabs: true, ..Default::default() });
        assert!(tabs.contains("\n\ta,"), "{tabs}");
        let legacy: FormatOptions = serde_json::from_str(r#"{"keywordCase":"lower","indentStyle":"standard","tabWidth":4,"keybinding":"Ctrl+Alt+L"}"#).unwrap();
        assert_eq!((legacy.keyword_case, legacy.tab_width, legacy.data_type_case), (Case::Lower, 4, Case::Upper));
    }

    #[test]
    fn keeps_comments() {
        let out = format_sql("select a -- nota\nfrom t", Dialect::Postgres);
        assert!(out.contains("nota"), "{out}");
    }
}
