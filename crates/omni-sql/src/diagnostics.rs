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
    out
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
    fn converts_limit_for_oracle_only_after_a_syntax_error() {
        let sql = "SELECT a.id FROM clientes a WHERE a.ativo = 1 ORDER BY a.id LIMIT 100";
        for msg in ["ORA-00933: SQL command not properly ended", "ORA-03048: SQL reserved word 'LIMIT' is not syntactically valid"] {
            let d = syntax_error_diagnostic(sql, Dialect::Oracle, msg).expect(msg);
            assert_eq!(d.converted.as_deref(), Some("SELECT a.id FROM clientes a WHERE a.ativo = 1 ORDER BY a.id FETCH FIRST 100 ROWS ONLY"));
        }
        assert!(syntax_error_diagnostic(sql, Dialect::Oracle, "ORA-00942: table or view does not exist").is_none());
    }
}
