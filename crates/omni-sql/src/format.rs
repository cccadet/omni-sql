//! SQL formatting. Keeps dialect-specific quoting and strings intact.

use omni_core::Dialect;
use sqlformat::{FormatOptions, Indent, QueryParams};

pub fn format_sql(sql: &str, _dialect: Dialect) -> String {
    let options = FormatOptions {
        indent: Indent::Spaces(2),
        uppercase: Some(true),
        lines_between_queries: 2,
        ..Default::default()
    };
    let out = sqlformat::format(sql, &QueryParams::None, &options);
    if sql.ends_with('\n') && !out.ends_with('\n') { format!("{out}\n") } else { out }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_and_keeps_literals() {
        let out = format_sql("select a, \"B c\" from t where x = 'it''s' and y = 1", Dialect::Postgres);
        assert!(out.starts_with("SELECT"));
        assert!(out.contains("\"B c\"") && out.contains("'it''s'"));
        assert!(out.contains("\nFROM"));
    }
}
