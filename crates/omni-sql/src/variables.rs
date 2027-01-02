//! `:name` variables, as in the old app (and DataGrip): found outside
//! strings, comments and `::` casts, and replaced by a quoted SQL text
//! literal before the statement is sent. The database coerces the literal.

use std::collections::HashMap;

use omni_core::Dialect;

use crate::dialect::SqlDialect;
use crate::lexer::{tokenize, TokenKind};

/// Byte range of the name (after the `:`) of each variable occurrence.
fn occurrences(sql: &str, dialect: Dialect) -> Vec<(usize, usize)> {
    if dialect == Dialect::MongoDb {
        return vec![];
    }
    tokenize(sql, SqlDialect::get(dialect))
        .into_iter()
        .filter(|t| t.kind == TokenKind::Param && t.text.starts_with(':'))
        .filter_map(|t| {
            let name = &sql[t.start + 1..t.end];
            if !name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
                return None;
            }
            let len = name.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(name.len());
            Some((t.start + 1, t.start + 1 + len))
        })
        .collect()
}

/// Names in order of first use, without repeats.
pub fn variables(sql: &str, dialect: Dialect) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (s, e) in occurrences(sql, dialect) {
        if !out.iter().any(|n| n == &sql[s..e]) {
            out.push(sql[s..e].to_string());
        }
    }
    out
}

/// Replaces each `:name` with `'value'` (quotes doubled); a missing value
/// becomes `''`.
pub fn substitute_variables(sql: &str, dialect: Dialect, values: &HashMap<String, String>) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut last = 0;
    for (s, e) in occurrences(sql, dialect) {
        out.push_str(&sql[last..s - 1]);
        let value = values.get(&sql[s..e]).map(String::as_str).unwrap_or("");
        out.push('\'');
        out.push_str(&value.replace('\'', "''"));
        out.push('\'');
        last = e;
    }
    out.push_str(&sql[last..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_and_replaces_variables_outside_strings_and_casts() {
        let sql = "select :a, ':b', x::int, :a -- :c\nfrom t where n = :d_1 /* :e */";
        assert_eq!(variables(sql, Dialect::Postgres), vec!["a", "d_1"]);
        let values = HashMap::from([("a".to_string(), "it's".to_string()), ("d_1".to_string(), "7".to_string())]);
        assert_eq!(
            substitute_variables(sql, Dialect::Postgres, &values),
            "select 'it''s', ':b', x::int, 'it''s' -- :c\nfrom t where n = '7' /* :e */"
        );
        assert!(variables("db.c.find({a:b})", Dialect::MongoDb).is_empty());
        assert!(variables("select $$ :x $$", Dialect::Postgres).is_empty());
    }
}
