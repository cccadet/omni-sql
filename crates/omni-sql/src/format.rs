//! SQL formatting with polyglot-sql (docs/NATIVE_ARCHITECTURE.md: one parser
//! for scope, editability and formatting). Each statement is formatted on its
//! own; one that does not parse is kept exactly as written, so formatting
//! never damages a script.

use omni_core::Dialect;

use crate::dialect::SqlDialect;
use crate::scope::polyglot_dialect;
use crate::split::split;

pub fn format_sql(sql: &str, dialect: Dialect) -> String {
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
        match polyglot_sql::format(body, target) {
            Ok(parts) if parts.len() == 1 => {
                out.push_str(&parts[0]);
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn keeps_comments() {
        let out = format_sql("select a -- nota\nfrom t", Dialect::Postgres);
        assert!(out.contains("nota"), "{out}");
    }
}
