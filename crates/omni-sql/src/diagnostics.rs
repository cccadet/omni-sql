//! Dialect diagnostics with a conversion offer (the old app's
//! `sql-diagnostics.ts`): functions from another dialect are flagged as the
//! user types, and a statement the database rejected for syntax gets a
//! polyglot-sql conversion when exactly one source dialect explains it.

use std::ops::Range;

use omni_core::Dialect;
use polyglot_sql::{Dialect as Polyglot, TranspileOptions, UnsupportedLevel};

use crate::dialect::SqlDialect;
use crate::lexer::{tokenize, TokenKind};
use crate::scope::polyglot_dialect;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Error,
    Info,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SqlDiagnostic {
    /// Byte range in the text that was checked.
    pub range: Range<usize>,
    pub message: String,
    /// The function to use instead, when a function is missing.
    pub portable: Option<&'static str>,
    pub severity: Severity,
    pub source_dialect: Dialect,
    /// The checked text converted to the connection's dialect.
    pub converted: Option<String>,
}

/// Functions that exist only in some dialects, with the portable name.
const FUNCTIONS: &[(&str, &str, &[Dialect])] = &[
    ("SYSDATE", "CURRENT_TIMESTAMP", &[Dialect::Oracle]),
    ("SYSTIMESTAMP", "CURRENT_TIMESTAMP", &[Dialect::Oracle]),
    ("GETDATE", "CURRENT_TIMESTAMP", &[Dialect::SqlServer]),
    ("NOW", "CURRENT_TIMESTAMP", &[Dialect::MySql, Dialect::MariaDb, Dialect::Postgres]),
    ("NVL", "COALESCE", &[Dialect::Oracle]),
    ("IFNULL", "COALESCE", &[Dialect::MySql, Dialect::MariaDb]),
];

/// Source dialects tried for a syntax error (MariaDB reads as MySQL).
const SOURCES: &[Dialect] = &[Dialect::Postgres, Dialect::MySql, Dialect::Oracle, Dialect::SqlServer];

fn checked(target: Dialect) -> bool {
    matches!(target, Dialect::Postgres | Dialect::MySql | Dialect::MariaDb | Dialect::SqlServer | Dialect::Oracle | Dialect::Sqlite)
}

/// `sql` read as `from` and written as `to`; `None` when polyglot cannot
/// convert all of it.
pub fn transpile(sql: &str, from: Dialect, to: Dialect) -> Option<String> {
    let mut opts = TranspileOptions::default();
    opts.unsupported_level = UnsupportedLevel::Raise;
    let out = Polyglot::get(polyglot_dialect(from)).transpile_with(sql, polyglot_dialect(to), opts).ok()?;
    let [one] = out.as_slice() else { return None };
    (!one.trim().is_empty()).then(|| temporal_arithmetic(one, from, to))
}

/// Oracle's `date ± n` counts days; PostgreSQL needs an interval for it.
fn temporal_arithmetic(sql: &str, from: Dialect, to: Dialect) -> String {
    if from != Dialect::Oracle || to != Dialect::Postgres {
        return sql.to_string();
    }
    let mut out = String::new();
    let mut rest = sql;
    while let Some(i) = rest.find("CURRENT_TIMESTAMP") {
        let after = &rest[i + "CURRENT_TIMESTAMP".len()..];
        out.push_str(&rest[..i + "CURRENT_TIMESTAMP".len()]);
        let t = after.trim_start();
        let op = t.chars().next().filter(|c| *c == '+' || *c == '-');
        let num_start = op.map(|_| t[1..].trim_start());
        let num_len = num_start.map_or(0, |n| n.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(n.len()));
        match (op, num_start) {
            (Some(op), Some(n)) if num_len > 0 && n.starts_with(|c: char| c.is_ascii_digit()) => {
                out.push_str(&format!(" {op} INTERVAL '{} days'", &n[..num_len]));
                rest = &n[num_len..];
            }
            _ => rest = after,
        }
    }
    out.push_str(rest);
    out
}

/// Calls of functions the target dialect does not have, found outside
/// strings and comments. Cheap: runs on every edit.
pub fn function_diagnostics(sql: &str, target: Dialect) -> Vec<SqlDiagnostic> {
    if !checked(target) {
        return vec![];
    }
    let tokens = tokenize(sql, SqlDialect::get(target));
    let mut out = Vec::new();
    for t in tokens.iter().filter(|t| matches!(t.kind, TokenKind::Ident | TokenKind::Keyword)) {
        let name = sql[t.start..t.end].to_ascii_uppercase();
        let Some((_, portable, dialects)) = FUNCTIONS.iter().find(|(n, _, d)| *n == name && !d.contains(&target)) else { continue };
        let source = dialects[0];
        let whole = transpile(sql, source, target);
        let converted = whole.or_else(|| Some(format!("{}{portable}{}", &sql[..t.start], &sql[t.end..])));
        out.push(SqlDiagnostic {
            range: t.start..t.end,
            message: format!("{} does not exist in {}. Possible conversion {} → {}: {portable}.", &sql[t.start..t.end], target.label(), source.label(), target.label()),
            portable: Some(portable),
            severity: Severity::Error,
            source_dialect: source,
            converted,
        });
    }
    // `value::type` is PostgreSQL's cast (DuckDB is not checked).
    if target != Dialect::Postgres {
        let converted = tokens.iter().any(|t| &sql[t.start..t.end] == "::").then(|| transpile(sql, Dialect::Postgres, target)).flatten();
        for (i, t) in tokens.iter().enumerate().filter(|(_, t)| &sql[t.start..t.end] == "::") {
            let end = tokens.get(i + 1).map_or(t.end, |next| next.end);
            out.push(SqlDiagnostic {
                range: t.start..end,
                message: format!("{} does not exist in {}. Possible conversion {} → {}: CAST.", &sql[t.start..end], target.label(), Dialect::Postgres.label(), target.label()),
                portable: Some("CAST"),
                severity: Severity::Error,
                source_dialect: Dialect::Postgres,
                converted: converted.clone(),
            });
        }
    }
    out
}

/// Where in `sql` the database says the error is: PostgreSQL's position, the
/// text MySQL quotes, CockroachDB's caret, ClickHouse's position, or the line
/// (and column) others give.
pub fn error_location(sql: &str, error: &str) -> Option<Range<usize>> {
    let number = |after: &str| -> Option<usize> {
        let at = error.rfind(after)? + after.len();
        error[at..].chars().take_while(char::is_ascii_digit).collect::<String>().parse().ok()
    };
    let word = |start: usize| {
        let rest = &sql[start..];
        let len: usize = rest.chars().take_while(|c| c.is_alphanumeric() || *c == '_').map(char::len_utf8).sum();
        start..start + len.max(rest.chars().next().map_or(0, char::len_utf8))
    };
    let char_at = |from: usize, n: usize| sql[from..].char_indices().nth(n).map(|(i, _)| from + i);
    if let Some(n) = number("POSITION: ") {
        return char_at(0, n.checked_sub(1)?).map(word).filter(|r| !r.is_empty());
    }
    // A byte of the statement.
    if let Some(n) = number("failed at position ") {
        return n.checked_sub(1).filter(|i| *i < sql.len() && sql.is_char_boundary(*i)).map(word);
    }
    // The statement up to the line of the error, then a caret under it.
    if let Some((_, source)) = error.split_once("source SQL:\n") {
        let (line, caret) = source.lines().enumerate().skip(1).find(|(_, l)| l.trim_start().starts_with('^'))?;
        let start = if line == 1 { 0 } else { sql.match_indices('\n').nth(line - 2)?.0 + 1 };
        // Padded with one space per byte.
        return Some(start + caret.find('^')?).filter(|i| *i < sql.len() && sql.is_char_boundary(*i)).map(word);
    }
    // TiDB quotes the rest of the statement.
    if let Some(near) = error.split_once("syntax to use line ").and_then(|(_, e)| e.split_once(" near \"")).map(|(_, e)| e.trim_end().trim_end_matches('"')) {
        return Some(near).filter(|n| !n.is_empty()).and_then(|n| sql.rfind(n)).map(word);
    }
    let line_start = |n: usize| if n <= 1 { Some(0) } else { sql.match_indices('\n').nth(n - 2).map(|(i, _)| i + 1) };
    // Trino starts with `line 1:8: `, Cassandra with `line 1:7 ` (from zero).
    if let Some((line, column)) = error.strip_prefix("line ").and_then(|e| e.split_once(' ')).and_then(|(at, _)| at.split_once(':')) {
        let column = column.strip_suffix(':').map_or_else(|| column.parse().ok(), |c| c.parse::<usize>().ok()?.checked_sub(1))?;
        return char_at(line_start(line.parse().ok()?)?, column).map(word).filter(|r| !r.is_empty());
    }
    // Db2 quotes the token and what comes before it.
    if let Some((token, rest)) = error.split_once("unexpected token \"").and_then(|(_, e)| e.split_once("\" was found following \"")) {
        let before = rest.split_once("\".").map_or(rest, |(b, _)| b);
        let start = if before == "BEGIN-OF-STATEMENT" { 0 } else {
            let ends = || sql.match_indices(before).map(|(i, _)| i + before.len());
            ends().find(|e| sql[*e..].trim_start().starts_with(token)).or_else(|| ends().next())?
        };
        return sql[start..].find(token).filter(|_| !token.is_empty()).map(|i| word(start + i));
    }
    // BigQuery ends with `at [1:8]`.
    if let Some((line, column)) = error.rsplit_once("at [").or_else(|| error.rsplit_once("[at ")).and_then(|(_, at)| at.split_once(']')).and_then(|(at, _)| at.split_once(':')) {
        return char_at(line_start(line.parse().ok()?)?, column.parse::<usize>().ok()?.checked_sub(1)?).map(word).filter(|r| !r.is_empty());
    }
    // Snowflake: `error line 1 at position 7` (from zero).
    if let (Some(line), Some(column)) = (number("error line "), number(" at position ")) {
        return char_at(line_start(line)?, column).map(word).filter(|r| !r.is_empty());
    }
    // SAP HANA: `line 1 col 8 (at pos 7)`.
    if let (Some(line), Some(column)) = (number(": line "), number(" col ")) {
        return char_at(line_start(line)?, column.checked_sub(1)?).map(word).filter(|r| !r.is_empty());
    }
    let n = number("(line ").or_else(|| number(" at line "))?;
    let start = line_start(n)?;
    if let Some(column) = number(", column ") {
        return char_at(start, column.checked_sub(1)?).map(word).filter(|r| !r.is_empty());
    }
    // MySQL quotes what follows the error, from the line it names.
    if let Some((_, near)) = error.split_once("syntax to use near '") {
        let near = near.lines().next().unwrap_or_default();
        let near = near.rsplit_once("' at line ").map_or(near, |(text, _)| text);
        if let Some(i) = Some(near).filter(|n| !n.is_empty()).and_then(|n| sql[start..].find(n)) {
            return Some(word(start + i));
        }
    }
    let line = sql[start..].lines().next().unwrap_or_default();
    let text = line.trim();
    let from = start + (line.len() - line.trim_start().len());
    (!text.is_empty()).then(|| from..from + text.len())
}

fn is_syntax_error(message: &str) -> bool {
    let m = message.to_lowercase();
    ["ora-00933", "ora-00923", "ora-03048", "ora-03049", "ora-03050", "sql command not properly ended", "not syntactically valid", "syntax error", "error in your sql syntax", "incorrect syntax", "unclosed quotation mark"]
        .iter()
        .any(|p| m.contains(p))
}

/// After the database rejected `sql` with `error`: a conversion when it is a
/// syntax error and every source dialect that converts it agrees.
pub fn syntax_error_diagnostic(sql: &str, target: Dialect, error: &str) -> Option<SqlDiagnostic> {
    if sql.trim().is_empty() || !checked(target) || !is_syntax_error(error) {
        return None;
    }
    let body = sql.trim().trim_end_matches(';').trim_end();
    let same_family = |s: Dialect| s == target || (s == Dialect::MySql && target == Dialect::MariaDb);
    let found: Vec<(Dialect, String)> = SOURCES
        .iter()
        .filter(|s| !same_family(**s))
        .filter_map(|s| transpile(body, *s, target).map(|out| (*s, out)))
        .filter(|(_, out)| out.trim() != body)
        .collect();
    // Sources may differ only in the NULLS FIRST/LAST they add to keep their
    // own null ordering: that is not ambiguity.
    let plain = |s: &str| s.replace(" NULLS FIRST", "").replace(" NULLS LAST", "").trim().to_string();
    let first = found.first()?;
    if found.iter().any(|(_, o)| plain(o) != plain(&first.1)) {
        return None;
    }
    let (source, converted) = found.iter().find(|(_, o)| plain(o) == o.trim()).unwrap_or(first).clone();
    Some(SqlDiagnostic {
        range: 0..sql.len(),
        message: format!("The database rejected the syntax; possible conversion {} → {}.", source.label(), target.label()),
        portable: None,
        severity: Severity::Info,
        source_dialect: source,
        converted: Some(converted),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_oracle_functions_for_postgres_with_a_conversion() {
        let sql = "SELECT * FROM customers WHERE created_at > sysdate - 10";
        let d = function_diagnostics(sql, Dialect::Postgres);
        assert_eq!(d.len(), 1);
        assert_eq!(&sql[d[0].range.clone()], "sysdate");
        assert_eq!(d[0].source_dialect, Dialect::Oracle);
        assert_eq!(d[0].converted.as_deref(), Some("SELECT * FROM customers WHERE created_at > CURRENT_TIMESTAMP - INTERVAL '10 days'"));
        assert!(function_diagnostics("select now()", Dialect::Postgres).is_empty());
        assert!(function_diagnostics("select sysdate from dual", Dialect::Oracle).is_empty());
        assert!(function_diagnostics("select 'sysdate' -- nvl", Dialect::Postgres).is_empty());
    }

    #[test]
    fn flags_postgres_casts_elsewhere() {
        let sql = "SELECT seller_id::text, ':: x' FROM sellers";
        for target in [Dialect::MySql, Dialect::MariaDb, Dialect::SqlServer, Dialect::Oracle] {
            let d = function_diagnostics(sql, target);
            assert_eq!(d.len(), 1, "{target:?}");
            assert_eq!(&sql[d[0].range.clone()], "::text");
            let converted = d[0].converted.as_deref().unwrap_or_default();
            assert!(converted.contains("CAST(seller_id AS") && converted.contains("':: x'"), "{target:?}: {converted}");
        }
        assert!(function_diagnostics(sql, Dialect::Postgres).is_empty());
    }

    #[test]
    fn finds_where_the_database_says_the_error_is() {
        let sql = "SELECT 'ção', a\nFROM  missing_table\nWHERE x = 1";
        let at = |error: &str| error_location(sql, error).map(|r| &sql[r]);
        assert_eq!(at("ERROR: relation does not exist\nPOSITION: 23 (SQLSTATE 42P01)"), Some("missing_table"));
        assert_eq!(at("Sql Error: 208; Invalid object name. on srv in  at line 2"), Some("FROM  missing_table"));
        assert_eq!(at("ORA-00942: table or view does not exist (line 2, column 7)"), Some("missing_table"));
        assert_eq!(at("ERROR 1064 (42000): You have an error in your SQL syntax; check the manual for the right syntax to use near 'x = 1' at line 3"), Some("x"));
        assert_eq!(at("ERROR 1146 (42S02): Table 'missing' doesn't exist"), None);
        assert_eq!(at("POSITION: 999"), None);
        assert_eq!(at("line 2:6 no viable alternative at input 'missing_table'"), Some("missing_table"));
        assert_eq!(at("Table not found: missing_table at [2:7]"), Some("missing_table"));
        assert_eq!(at("SQL compilation error: error line 2 at position 6\ninvalid identifier 'MISSING_TABLE'"), Some("missing_table"));
        assert_eq!(at("An unexpected token \"missing_table\" was found following \"a\nFROM  \".  Expected tokens may include:  \"x\".. SQLCODE=-104"), Some("missing_table"));
        assert_eq!(at("invalid table name:  Could not find table/view MISSING_TABLE in schema S: line 2 col 7 (at pos 15) (error 259)"), Some("missing_table"));
        assert_eq!(error_location("SELECT a FROM t WHERE b = 1 UNION SELECT a FROM u WHERE b = 1 1", "An unexpected token \"1\" was found following \" WHERE b = 1 \".  Expected"), Some(62..63));
        assert_eq!(error_location("SELECT 'ção' FROM FROM t", "at or near \"from\": syntax error\nsource SQL:\nSELECT 'ção' FROM FROM t\n                    ^"), Some(20..24));
        assert_eq!(error_location("SELECT * FROM OPENJSON('abc')", "Unexpected character 'a' is found at position 0. at line 1"), Some(0..29));
        assert_eq!(at("An unexpected token \"SELECT\" was found following \"BEGIN-OF-STATEMENT\".  Expected"), Some("SELECT"));
        assert_eq!(at("line 2:7: Table 'memory.olist.missing_table' does not exist"), Some("missing_table"));
        assert_eq!(at("ERROR 1064 (42000): You have an error in your SQL syntax; check the manual that corresponds to your TiDB version for the right syntax to use line 3 column 10 near \"x = 1\" "), Some("x"));
        assert_eq!(at("ERROR: at or near \"x\": syntax error\nDETAIL: source SQL:\nSELECT 'ção', a\nFROM  missing_table\n      ^ (SQLSTATE 42601)"), Some("missing_table"));
        assert_eq!(at("Code: 62. DB::Exception: Syntax error: failed at position 25 (missing_table) (line 2, col 7): missing_table"), Some("missing_table"));
        assert_eq!(at("Syntax error: failed at position 53 (end of query): . Expected one of: token"), None);
    }

    #[test]
    fn converts_limit_for_oracle_only_after_a_syntax_error() {
        let sql = "SELECT a.id FROM clientes a WHERE a.ativo = 1 ORDER BY a.id LIMIT 100";
        for msg in ["ORA-00933: SQL command not properly ended", "ORA-03048: SQL reserved word 'LIMIT' is not syntactically valid"] {
            let d = syntax_error_diagnostic(sql, Dialect::Oracle, msg).expect(msg);
            assert_eq!(d.converted.as_deref(), Some("SELECT a.id FROM clientes a WHERE a.ativo = 1 ORDER BY a.id FETCH FIRST 100 ROWS ONLY"));
        }
        assert!(syntax_error_diagnostic(sql, Dialect::Oracle, "ORA-00942: table or view does not exist").is_none());
    }
}
