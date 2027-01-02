//! SQL for editing rows from the results grid: one UPDATE, INSERT or DELETE
//! per edit, keyed by the full primary key, with values rendered as literals
//! of the connection's dialect.

use anyhow::{bail, Result};
use omni_core::{CellValue, ColumnMeta, Dialect};

#[derive(Debug, Clone, PartialEq)]
pub enum RowEdit {
    /// Changes `set` in the row identified by `key` (every primary-key column).
    Update { key: Vec<(String, CellValue)>, set: Vec<(String, CellValue)> },
    Insert { values: Vec<(String, CellValue)> },
    Delete { key: Vec<(String, CellValue)> },
}

impl RowEdit {
    /// Rows the statement must affect for the edit to be kept.
    pub fn expected_rows(&self) -> u64 {
        1
    }
}

/// The table an edit writes to, as the catalog describes it.
pub struct EditTarget<'a> {
    pub dialect: Dialect,
    pub schema: &'a str,
    pub table: &'a str,
    pub columns: &'a [ColumnMeta],
}

impl EditTarget<'_> {
    fn column(&self, name: &str) -> Result<&ColumnMeta> {
        match self.columns.iter().find(|c| c.name == name) {
            Some(c) => Ok(c),
            None => bail!("column {name} is not in {}.{}", self.schema, self.table),
        }
    }

    fn qualified(&self) -> String {
        let d = self.dialect;
        if self.schema.is_empty() {
            d.quote_ident(self.table)
        } else {
            format!("{}.{}", d.quote_ident(self.schema), d.quote_ident(self.table))
        }
    }

    fn pairs(&self, pairs: &[(String, CellValue)], sep: &str, for_key: bool) -> Result<String> {
        let mut parts = Vec::with_capacity(pairs.len());
        for (name, value) in pairs {
            let col = self.column(name)?;
            let ident = self.dialect.quote_ident(name);
            if for_key && *value == CellValue::Null {
                parts.push(format!("{ident} IS NULL"));
            } else {
                parts.push(format!("{ident} = {}", literal(self.dialect, value, &col.data_type)?));
            }
        }
        Ok(parts.join(sep))
    }
}

/// The statement for one edit.
pub fn edit_sql(t: &EditTarget<'_>, edit: &RowEdit) -> Result<String> {
    match edit {
        RowEdit::Update { key, set } => {
            if key.is_empty() {
                bail!("an update needs the row's primary key");
            }
            if set.is_empty() {
                bail!("nothing to update");
            }
            Ok(format!("UPDATE {} SET {} WHERE {}", t.qualified(), t.pairs(set, ", ", false)?, t.pairs(key, " AND ", true)?))
        }
        RowEdit::Delete { key } => {
            if key.is_empty() {
                bail!("a delete needs the row's primary key");
            }
            Ok(format!("DELETE FROM {} WHERE {}", t.qualified(), t.pairs(key, " AND ", true)?))
        }
        RowEdit::Insert { values } => {
            if values.is_empty() {
                bail!("give at least one value to insert");
            }
            let mut names = Vec::new();
            let mut lits = Vec::new();
            for (name, value) in values {
                let col = t.column(name)?;
                names.push(t.dialect.quote_ident(name));
                lits.push(literal(t.dialect, value, &col.data_type)?);
            }
            Ok(format!("INSERT INTO {} ({}) VALUES ({})", t.qualified(), names.join(", "), lits.join(", ")))
        }
    }
}

/// Oracle commits every statement, so an edit runs as one PL/SQL block that
/// raises (and so undoes itself) unless exactly the expected rows changed.
pub fn oracle_guarded(statement: &str, expected: u64) -> String {
    oracle_guarded_all(&[(statement.to_string(), expected)])
}

/// Several edits in one block: the first that changes another number of
/// rows raises, and the whole block is undone.
pub fn oracle_guarded_all(statements: &[(String, u64)]) -> String {
    let body: String = statements
        .iter()
        .map(|(statement, expected)| {
            format!("  {statement};\n  IF SQL%ROWCOUNT <> {expected} THEN\n    RAISE_APPLICATION_ERROR(-20001, 'omni-sql: the edit would change ' || SQL%ROWCOUNT || ' rows; nothing was changed');\n  END IF;\n")
        })
        .collect();
    format!("BEGIN\n{body}END;")
}

fn is_temporal(data_type: &str) -> bool {
    let t = data_type.to_ascii_lowercase();
    t.contains("date") || t.contains("timestamp")
}

fn quote_text(dialect: Dialect, s: &str) -> String {
    let escaped = s.replace('\'', "''");
    match dialect {
        // Backslash is an escape in MySQL's default sql_mode.
        Dialect::MySql | Dialect::MariaDb => format!("'{}'", escaped.replace('\\', "\\\\")),
        Dialect::SqlServer => format!("N'{escaped}'"),
        _ => format!("'{escaped}'"),
    }
}

/// A value as a SQL literal for a column of `data_type`.
pub fn literal(dialect: Dialect, value: &CellValue, data_type: &str) -> Result<String> {
    Ok(match value {
        CellValue::Null => "NULL".into(),
        CellValue::Bool(b) => match dialect {
            Dialect::Postgres | Dialect::DuckDb => if *b { "TRUE" } else { "FALSE" }.into(),
            _ => if *b { "1" } else { "0" }.into(),
        },
        CellValue::Int(i) => i.to_string(),
        CellValue::Float(f) => {
            if !f.is_finite() {
                bail!("{f} cannot be written as a SQL number");
            }
            format!("{f:?}")
        }
        CellValue::Bytes(b) => {
            let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
            match dialect {
                Dialect::Postgres => format!("'\\x{hex}'"),
                Dialect::SqlServer => format!("0x{hex}"),
                Dialect::Oracle => format!("HEXTORAW('{hex}')"),
                _ => format!("X'{hex}'"),
            }
        }
        CellValue::Text(s) => {
            if dialect == Dialect::Oracle && is_temporal(data_type) {
                // Oracle does not read ISO text into DATE/TIMESTAMP without
                // a format; use ANSI literals for the shapes the grid shows.
                let v = s.trim().replacen('T', " ", 1);
                let ok = |c: char| c.is_ascii_digit() || " -:.".contains(c);
                if v.chars().all(ok) && v.len() >= 10 {
                    return Ok(if v.len() == 10 { format!("DATE '{v}'") } else { format!("TIMESTAMP '{v}'") });
                }
            }
            quote_text(dialect, s)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn col(name: &str, ty: &str) -> ColumnMeta {
        ColumnMeta {
            name: name.into(),
            data_type: ty.into(),
            nullable: true,
            is_primary_key: name == "id",
            default_value: None,
            description: None,
            foreign_key_to: None,
            fields: vec![],
        }
    }

    fn target(dialect: Dialect, cols: &[ColumnMeta]) -> EditTarget<'_> {
        EditTarget { dialect, schema: "app", table: "Items", columns: cols }
    }

    #[test]
    fn builds_keyed_statements_per_dialect() {
        let cols = [col("id", "integer"), col("name", "text"), col("born", "DATE")];
        let up = RowEdit::Update { key: vec![("id".into(), CellValue::Int(7))], set: vec![("name".into(), CellValue::Text("O'Brien \\ x".into()))] };
        assert_eq!(edit_sql(&target(Dialect::Postgres, &cols), &up).unwrap(), r#"UPDATE "app"."Items" SET "name" = 'O''Brien \ x' WHERE "id" = 7"#);
        assert_eq!(edit_sql(&target(Dialect::MySql, &cols), &up).unwrap(), r"UPDATE `app`.`Items` SET `name` = 'O''Brien \\ x' WHERE `id` = 7");
        assert_eq!(edit_sql(&target(Dialect::SqlServer, &cols), &up).unwrap(), "UPDATE [app].[Items] SET [name] = N'O''Brien \\ x' WHERE [id] = 7");

        let del = RowEdit::Delete { key: vec![("id".into(), CellValue::Null)] };
        assert_eq!(edit_sql(&target(Dialect::Sqlite, &cols), &del).unwrap(), r#"DELETE FROM "app"."Items" WHERE "id" IS NULL"#);

        let ins = RowEdit::Insert { values: vec![("id".into(), CellValue::Int(1)), ("born".into(), CellValue::Text("2024-02-03T10:11:12".into()))] };
        assert_eq!(
            edit_sql(&target(Dialect::Oracle, &cols), &ins).unwrap(),
            r#"INSERT INTO "app"."Items" ("id", "born") VALUES (1, TIMESTAMP '2024-02-03 10:11:12')"#
        );
    }

    #[test]
    fn rejects_unsafe_or_unknown_edits() {
        let cols = [col("id", "integer")];
        let t = target(Dialect::Postgres, &cols);
        assert!(edit_sql(&t, &RowEdit::Update { key: vec![], set: vec![("id".into(), CellValue::Int(1))] }).is_err());
        assert!(edit_sql(&t, &RowEdit::Delete { key: vec![] }).is_err());
        assert!(edit_sql(&t, &RowEdit::Insert { values: vec![("nope".into(), CellValue::Int(1))] }).is_err());
        assert!(literal(Dialect::Postgres, &CellValue::Float(f64::NAN), "float8").is_err());
    }

    #[test]
    fn literals() {
        assert_eq!(literal(Dialect::Postgres, &CellValue::Bytes(vec![0xde, 0xad]), "bytea").unwrap(), r"'\xdead'");
        assert_eq!(literal(Dialect::Oracle, &CellValue::Bytes(vec![1]), "RAW").unwrap(), "HEXTORAW('01')");
        assert_eq!(literal(Dialect::SqlServer, &CellValue::Bool(true), "bit").unwrap(), "1");
        assert_eq!(literal(Dialect::Postgres, &CellValue::Float(1.5), "float8").unwrap(), "1.5");
        assert_eq!(literal(Dialect::Oracle, &CellValue::Text("2024-01-02".into()), "DATE").unwrap(), "DATE '2024-01-02'");
        assert!(oracle_guarded("DELETE FROM t WHERE id = 1", 1).contains("SQL%ROWCOUNT <> 1"));
    }
}
