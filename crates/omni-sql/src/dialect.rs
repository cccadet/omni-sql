//! What the lexer and the completion engine need to know about a dialect.

use std::collections::HashSet;
use std::sync::OnceLock;

use omni_core::Dialect;

const ANSI: &[&str] = &[
    "SELECT", "FROM", "WHERE", "JOIN", "INNER", "LEFT", "RIGHT", "FULL", "OUTER", "ON", "AS", "GROUP", "BY", "ORDER",
    "HAVING", "LIMIT", "OFFSET", "FETCH", "FIRST", "ROWS", "ONLY", "UNION", "INSERT", "UPDATE", "DELETE", "WITH",
    "RECURSIVE", "AND", "OR", "NOT", "NULL", "IS", "IN", "BETWEEN", "LIKE", "CASE", "WHEN", "THEN", "ELSE", "END",
    "DISTINCT", "ALL", "ANY", "EXISTS", "TRUE", "FALSE", "ASC", "DESC", "CROSS", "NATURAL", "USING", "VALUES", "INTO",
    "DEFAULT", "PRIMARY", "KEY", "FOREIGN", "REFERENCES", "CONSTRAINT", "UNIQUE", "CHECK", "CREATE", "TABLE", "VIEW",
    "ALTER", "DROP", "INDEX", "SET", "BEGIN", "COMMIT", "ROLLBACK", "TRANSACTION", "FUNCTION", "PROCEDURE", "RETURN",
    "RETURNS", "DECLARE", "CAST", "EXPLAIN", "EXCEPT", "INTERSECT", "TRUNCATE", "MERGE", "GRANT", "REVOKE", "OVER",
    "PARTITION", "WINDOW", "LATERAL",
];
const POSTGRES: &[&str] = &[
    "RETURNING", "ILIKE", "SIMILAR", "OVERLAY", "ARRAY", "ROW", "GENERATED", "LANGUAGE", "STRICT", "VOLATILE", "STABLE",
    "IMMUTABLE", "SERIAL", "BIGSERIAL", "SMALLSERIAL", "UUID", "JSONB", "JSON", "COPY", "VACUUM", "ANALYZE", "LISTEN",
    "NOTIFY",
];
const SQLSERVER: &[&str] =
    &["TOP", "GO", "OUTPUT", "PIVOT", "UNPIVOT", "APPLY", "TRY", "CATCH", "THROW", "XML", "ROW", "TABLESAMPLE", "AT", "TIME", "ZONE", "EXEC", "EXECUTE"];
const ORACLE: &[&str] = &[
    "ROWNUM", "SYSDATE", "DUAL", "LEVEL", "CONNECT", "PRIOR", "START", "MINUS", "PACKAGE", "BODY", "PROC", "CURSOR",
    "LOOP", "EXCEPTION", "RAISE", "ROWTYPE", "BULK", "RETURNING", "AT", "TIMESTAMP", "PRIVILEGES", "ROLE", "ADMIN",
    "OPTION",
];
const MYSQL: &[&str] = &[
    "SHOW", "DESCRIBE", "STRAIGHT_JOIN", "USE", "FORCE", "IGNORE", "SQL_CALC_FOUND_ROWS", "SEPARATOR", "AUTO_INCREMENT",
    "REPLACE", "LOCK", "UNLOCK",
];
const SQLITE: &[&str] = &[
    "PRAGMA", "ATTACH", "DETACH", "VACUUM", "AUTOINCREMENT", "GLOB", "REGEXP", "WITHOUT", "CONFLICT", "REPLACE",
    "ABORT", "IGNORE", "RETURNING", "INDEXED", "TEMP", "TEMPORARY", "IF", "REINDEX", "ANALYZE", "TRIGGER",
];

/// How unquoted identifiers are stored by the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Folding {
    Lower,
    Upper,
    /// Case-insensitive, stored as written.
    None,
}

#[derive(Debug)]
pub struct SqlDialect {
    pub dialect: Dialect,
    pub keywords: HashSet<&'static str>,
    /// Accepted identifier quotes, as (open, close).
    pub quotes: &'static [(char, char)],
    /// `/` alone on a line ends an Oracle statement.
    pub slash_separator: bool,
    /// `GO` alone on a line ends a T-SQL batch.
    pub batch_go: bool,
    pub folding: Folding,
    pub nested_comments: bool,
    pub dollar_strings: bool,
    pub backslash_strings: bool,
}

fn build(dialect: Dialect) -> SqlDialect {
    let extra: &[&str] = match dialect {
        Dialect::Postgres | Dialect::DuckDb => POSTGRES,
        Dialect::SqlServer => SQLSERVER,
        Dialect::Oracle => ORACLE,
        Dialect::MySql | Dialect::MariaDb => MYSQL,
        Dialect::Sqlite => SQLITE,
        _ => &[],
    };
    let keywords = if dialect == Dialect::MongoDb {
        HashSet::new()
    } else {
        ANSI.iter().chain(extra).copied().collect()
    };
    SqlDialect {
        dialect,
        keywords,
        quotes: match dialect {
            Dialect::SqlServer => &[('[', ']'), ('"', '"')],
            Dialect::MySql | Dialect::MariaDb => &[('`', '`'), ('"', '"')],
            Dialect::Sqlite => &[('"', '"'), ('`', '`'), ('[', ']')],
            _ => &[('"', '"')],
        },
        slash_separator: dialect == Dialect::Oracle,
        batch_go: dialect == Dialect::SqlServer,
        folding: match dialect {
            Dialect::Postgres => Folding::Lower,
            Dialect::Oracle => Folding::Upper,
            _ => Folding::None,
        },
        nested_comments: matches!(dialect, Dialect::Postgres | Dialect::DuckDb),
        dollar_strings: matches!(dialect, Dialect::Postgres | Dialect::DuckDb),
        backslash_strings: matches!(dialect, Dialect::MySql | Dialect::MariaDb),
    }
}

impl SqlDialect {
    pub fn get(dialect: Dialect) -> &'static SqlDialect {
        static ALL: OnceLock<Vec<SqlDialect>> = OnceLock::new();
        let all = ALL.get_or_init(|| Dialect::ALL.iter().map(|d| build(*d)).collect());
        all.iter().find(|d| d.dialect == dialect).expect("every dialect is built")
    }

    pub fn is_keyword(&self, upper: &str) -> bool {
        self.keywords.contains(upper)
    }

    /// Canonical quoting, escaping the closing quote by doubling it.
    pub fn quote(&self, name: &str) -> String {
        self.dialect.quote_ident(name)
    }

    /// Whether `name` must be quoted. Metadata names also keep the case the
    /// server would otherwise fold (PostgreSQL lower, Oracle upper).
    pub fn needs_quote(&self, name: &str, from_metadata: bool) -> bool {
        let mut chars = name.chars();
        let plain = matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_' || c == '$')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$');
        if !plain || self.is_keyword(&name.to_ascii_uppercase()) {
            return true;
        }
        if !from_metadata {
            return false;
        }
        match self.folding {
            Folding::Lower => name != name.to_lowercase(),
            Folding::Upper => name != name.to_uppercase(),
            Folding::None => false,
        }
    }

    pub fn ident(&self, name: &str, from_metadata: bool) -> String {
        if self.needs_quote(name, from_metadata) { self.quote(name) } else { name.to_string() }
    }

    /// The name the server resolves an identifier to.
    pub fn effective(&self, name: &str, quoted: bool) -> String {
        if quoted {
            return name.to_string();
        }
        match self.folding {
            Folding::Lower => name.to_lowercase(),
            Folding::Upper => name.to_uppercase(),
            Folding::None => name.to_lowercase(),
        }
    }

    /// The name a column or table written as `name` gets in the server:
    /// folded where the server folds unquoted names, as written elsewhere.
    pub fn output_name(&self, name: &str, quoted: bool) -> String {
        if self.folding == Folding::None { name.to_string() } else { self.effective(name, quoted) }
    }

    /// Compares a written identifier with a catalog name.
    pub fn same(&self, written: &str, quoted: bool, catalog: &str) -> bool {
        if quoted { written == catalog } else { written.eq_ignore_ascii_case(catalog) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting_rules() {
        let pg = SqlDialect::get(Dialect::Postgres);
        assert!(!pg.needs_quote("users", true));
        assert!(pg.needs_quote("Users", true));
        assert!(!pg.needs_quote("Users", false));
        assert!(pg.needs_quote("order", true));
        assert_eq!(SqlDialect::get(Dialect::SqlServer).ident("my col", true), "[my col]");
        assert_eq!(SqlDialect::get(Dialect::MySql).ident("a`b", true), "`a``b`");
        assert!(SqlDialect::get(Dialect::Oracle).needs_quote("lower", true));
    }
}
