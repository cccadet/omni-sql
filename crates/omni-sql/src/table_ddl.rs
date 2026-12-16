//! SQL for the create-table and table-structure dialogs (the old app's
//! `TableDialogs.tsx`): CREATE TABLE, ALTER TABLE for column changes and
//! the index statements, per dialect. The SQL is shown and opened in a tab;
//! nothing here runs it.

use omni_core::{ColumnMeta, Dialect, IndexMeta};

use crate::dialect::SqlDialect;

/// A column as edited in the dialog. `original` names the table column it
/// was (None: a new column).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DraftColumn {
    pub original: Option<String>,
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    pub primary_key: bool,
    pub default_value: String,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct DraftIndex {
    pub original: Option<String>,
    pub name: String,
    pub columns: Vec<String>,
    pub unique: bool,
    pub primary: bool,
}

pub fn type_options(d: Dialect) -> &'static [&'static str] {
    match d {
        Dialect::Postgres => &["integer", "smallint", "bigint", "numeric(18,2)", "real", "double precision", "varchar(255)", "text", "boolean", "date", "time", "timestamp", "timestamptz", "uuid", "json", "jsonb", "bytea"],
        Dialect::MySql | Dialect::MariaDb => &["int", "tinyint", "smallint", "bigint", "decimal(18,2)", "float", "double", "varchar(255)", "text", "tinyint(1)", "date", "time", "datetime", "timestamp", "json", "binary(16)"],
        Dialect::SqlServer => &["int", "tinyint", "smallint", "bigint", "decimal(18,2)", "real", "float", "nvarchar(255)", "nvarchar(max)", "varchar(255)", "bit", "date", "time", "datetime2", "datetimeoffset", "uniqueidentifier", "varbinary(max)"],
        Dialect::Oracle => &["NUMBER(10)", "NUMBER(5)", "NUMBER(19)", "NUMBER(18,2)", "BINARY_FLOAT", "BINARY_DOUBLE", "VARCHAR2(255)", "NVARCHAR2(255)", "CLOB", "NUMBER(1)", "DATE", "TIMESTAMP", "TIMESTAMP WITH TIME ZONE", "RAW(16)", "BLOB"],
        Dialect::Sqlite => &["INTEGER", "REAL", "TEXT", "BLOB", "NUMERIC", "BOOLEAN", "DATE", "DATETIME"],
        Dialect::DuckDb => &["INTEGER", "BIGINT", "DOUBLE", "VARCHAR", "BOOLEAN", "DATE", "TIMESTAMP"],
        _ => &["INTEGER", "SMALLINT", "BIGINT", "DECIMAL(18,2)", "REAL", "DOUBLE", "VARCHAR(255)", "TEXT", "BOOLEAN", "DATE", "TIME", "TIMESTAMP", "BINARY"],
    }
}

pub fn default_options(d: Dialect) -> &'static [&'static str] {
    match d {
        Dialect::Postgres => &["NULL", "0", "1", "true", "false", "''", "CURRENT_DATE", "CURRENT_TIMESTAMP", "gen_random_uuid()", "nextval('sequence_name')"],
        Dialect::MySql | Dialect::MariaDb => &["NULL", "0", "1", "true", "false", "''", "CURRENT_DATE", "CURRENT_TIMESTAMP", "UUID()"],
        Dialect::SqlServer => &["NULL", "0", "1", "''", "GETDATE()", "SYSDATETIME()", "NEWID()", "NEWSEQUENTIALID()"],
        Dialect::Oracle => &["NULL", "0", "1", "''", "SYSDATE", "SYSTIMESTAMP", "SYS_GUID()", "sequence_name.NEXTVAL"],
        Dialect::Sqlite => &["NULL", "0", "1", "''", "CURRENT_DATE", "CURRENT_TIME", "CURRENT_TIMESTAMP"],
        Dialect::Jdbc | Dialect::Odbc => &["NULL", "0", "1", "true", "false", "''", "CURRENT_DATE", "CURRENT_TIMESTAMP"],
        _ => &[],
    }
}

/// A name read from the catalog: written exactly as stored.
fn q(d: Dialect, name: &str) -> String {
    SqlDialect::get(d).ident(name, true)
}

/// A name the user typed: written as SQL would read it (unquoted names fold).
fn qt(d: Dialect, name: &str) -> String {
    SqlDialect::get(d).ident(name, false)
}

impl DraftColumn {
    fn quoted(&self, d: Dialect) -> String {
        let name = self.name.trim();
        if self.original.as_deref() == Some(name) { q(d, name) } else { qt(d, name) }
    }
}

impl DraftIndex {
    fn quoted(&self, d: Dialect) -> String {
        let name = self.name.trim();
        if self.original.as_deref() == Some(name) { q(d, name) } else { qt(d, name) }
    }
}

fn target(d: Dialect, schema: &str, table: &str) -> String {
    if schema.trim().is_empty() { q(d, table.trim()) } else { format!("{}.{}", q(d, schema.trim()), q(d, table.trim())) }
}

pub fn create_table_sql(d: Dialect, schema: &str, table: &str, columns: &[DraftColumn]) -> String {
    let schema_part = if schema.trim().is_empty() { String::new() } else { format!("{}.", q(d, schema.trim())) };
    let mut defs: Vec<String> = columns
        .iter()
        .map(|c| {
            let mut s = format!("  {} {}", c.quoted(d), c.data_type.trim());
            if !c.nullable {
                s.push_str(" NOT NULL");
            }
            if !c.default_value.trim().is_empty() {
                s.push_str(&format!(" DEFAULT {}", c.default_value.trim()));
            }
            s
        })
        .collect();
    let pk: Vec<String> = columns.iter().filter(|c| c.primary_key).map(|c| c.quoted(d)).collect();
    if !pk.is_empty() {
        defs.push(format!("  PRIMARY KEY ({})", pk.join(", ")));
    }
    format!("CREATE TABLE {schema_part}{} (\n{}\n);", qt(d, table.trim()), defs.join(",\n"))
}

fn column_definition(d: Dialect, c: &DraftColumn, with_default: bool) -> String {
    let mut s = format!("{} {} {}", c.quoted(d), c.data_type.trim(), if c.nullable { "NULL" } else { "NOT NULL" });
    if with_default && !c.default_value.trim().is_empty() {
        s.push_str(&format!(" DEFAULT {}", c.default_value.trim()));
    }
    s
}

/// ALTER statements turning `original` into `draft`. `pk_constraint` is the
/// primary key's constraint name when the metadata has it.
pub fn alter_table_sql(d: Dialect, schema: &str, table: &str, original: &[ColumnMeta], draft: &[DraftColumn], pk_constraint: Option<&str>) -> String {
    let t = target(d, schema, table);
    let mut out: Vec<String> = Vec::new();
    let renamed = |name: &str| draft.iter().find(|c| c.original.as_deref() == Some(name));
    let old_pk: Vec<String> = original.iter().filter(|c| c.is_primary_key).map(|c| renamed(&c.name).map_or(c.name.clone(), |n| n.name.clone())).collect();
    let new_pk: Vec<String> = draft.iter().filter(|c| c.primary_key).map(|c| c.name.clone()).collect();
    let pk_changed = old_pk != new_pk;
    let mysql_like = matches!(d, Dialect::MySql | Dialect::MariaDb);
    if pk_changed && d == Dialect::Sqlite {
        out.push("-- SQLite cannot change the primary key with ALTER TABLE; recreate the table with the new key.".into());
    } else if pk_changed && !old_pk.is_empty() {
        if mysql_like || d == Dialect::Oracle {
            out.push(format!("ALTER TABLE {t} DROP PRIMARY KEY;"));
        } else if let Some(name) = pk_constraint {
            out.push(format!("ALTER TABLE {t} DROP CONSTRAINT {};", q(d, name)));
        } else {
            out.push("-- The primary key's constraint name is unknown; drop it by hand.".into());
        }
    }
    for prev in original {
        let Some(cur) = renamed(&prev.name) else {
            out.push(format!("ALTER TABLE {t} DROP COLUMN {};", q(d, &prev.name)));
            continue;
        };
        if cur.name != prev.name {
            if d == Dialect::SqlServer {
                let path = [schema, table, &prev.name].iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join(".").replace('\'', "''");
                out.push(format!("EXEC sp_rename N'{path}', N'{}', 'COLUMN';", cur.name.replace('\'', "''")));
            } else {
                out.push(format!("ALTER TABLE {t} RENAME COLUMN {} TO {};", q(d, &prev.name), cur.quoted(d)));
            }
        }
        let prev_default = prev.default_value.clone().unwrap_or_default();
        let type_changed = cur.data_type.trim() != prev.data_type;
        let null_changed = cur.nullable != prev.nullable;
        let default_changed = cur.default_value.trim() != prev_default.trim();
        if !(type_changed || null_changed || default_changed) {
            continue;
        }
        let name = cur.quoted(d);
        match d {
            Dialect::Sqlite => out.push(format!("-- SQLite cannot change the type, NULL or default of {name} with ALTER TABLE; recreate the table.")),
            Dialect::Postgres => {
                if type_changed {
                    out.push(format!("ALTER TABLE {t} ALTER COLUMN {name} TYPE {};", cur.data_type.trim()));
                }
                if null_changed {
                    out.push(format!("ALTER TABLE {t} ALTER COLUMN {name} {} NOT NULL;", if cur.nullable { "DROP" } else { "SET" }));
                }
                if default_changed {
                    let v = cur.default_value.trim();
                    out.push(format!("ALTER TABLE {t} ALTER COLUMN {name} {};", if v.is_empty() { "DROP DEFAULT".into() } else { format!("SET DEFAULT {v}") }));
                }
            }
            Dialect::MySql | Dialect::MariaDb => out.push(format!("ALTER TABLE {t} MODIFY COLUMN {};", column_definition(d, cur, true))),
            Dialect::Oracle => out.push(format!("ALTER TABLE {t} MODIFY ({});", column_definition(d, cur, true))),
            _ => {
                out.push(format!("ALTER TABLE {t} ALTER COLUMN {};", column_definition(d, cur, false)));
                if default_changed {
                    out.push(format!("-- Review the default of {name} by hand in this dialect."));
                }
            }
        }
    }
    for c in draft.iter().filter(|c| c.original.is_none() && !c.name.trim().is_empty() && !c.data_type.trim().is_empty()) {
        out.push(if d == Dialect::Oracle {
            format!("ALTER TABLE {t} ADD ({});", column_definition(d, c, true))
        } else {
            format!("ALTER TABLE {t} ADD COLUMN {};", column_definition(d, c, true))
        });
    }
    if pk_changed && !new_pk.is_empty() && d != Dialect::Sqlite {
        let cols = draft.iter().filter(|c| c.primary_key).map(|c| c.quoted(d)).collect::<Vec<_>>().join(", ");
        let named = match pk_constraint {
            Some(n) if !mysql_like && d != Dialect::Oracle => format!("CONSTRAINT {} ", q(d, n)),
            _ => String::new(),
        };
        out.push(format!("ALTER TABLE {t} ADD {named}PRIMARY KEY ({cols});"));
    }
    out.join("\n")
}

/// Index statements turning `original` into `draft`.
pub fn alter_indexes_sql(d: Dialect, schema: &str, table: &str, original: &[IndexMeta], draft: &[DraftIndex]) -> String {
    let t = target(d, schema, table);
    let mysql_like = matches!(d, Dialect::MySql | Dialect::MariaDb);
    // `name` comes quoted.
    let index_target = |name: String| {
        if !schema.trim().is_empty() && matches!(d, Dialect::Postgres | Dialect::Oracle | Dialect::Sqlite) {
            format!("{}.{name}", q(d, schema.trim()))
        } else {
            name
        }
    };
    let drop_index = |name: &str| match d {
        Dialect::MySql | Dialect::MariaDb => format!("ALTER TABLE {t} DROP INDEX {};", q(d, name)),
        Dialect::SqlServer => format!("DROP INDEX {} ON {t};", q(d, name)),
        _ => format!("DROP INDEX {};", index_target(q(d, name))),
    };
    // A column the index already had is a catalog name; others were typed.
    let cols = |i: &DraftIndex| {
        let had = original.iter().find(|o| i.original.as_deref() == Some(o.name.as_str())).map(|o| o.columns.as_slice()).unwrap_or(&[]);
        i.columns.iter().map(|c| if had.iter().any(|h| h == c.trim()) { q(d, c.trim()) } else { qt(d, c.trim()) }).collect::<Vec<_>>().join(", ")
    };
    let unique = |i: &DraftIndex| if i.unique { "UNIQUE " } else { "" };
    // SQLite qualifies the index with the schema and forbids qualifying the table.
    let create_index = |i: &DraftIndex| match d {
        Dialect::Sqlite => format!("CREATE {}INDEX {} ON {} ({});", unique(i), index_target(i.quoted(d)), q(d, table), cols(i)),
        _ => format!("CREATE {}INDEX {} ON {t} ({});", unique(i), i.quoted(d), cols(i)),
    };
    let current = |name: &str| draft.iter().find(|i| i.original.as_deref() == Some(name));
    let mut out = Vec::new();
    for prev in original.iter().filter(|i| i.primary) {
        let Some(cur) = current(&prev.name) else { continue };
        if cur.name.trim() == prev.name && cur.columns == prev.columns {
            continue;
        }
        if d == Dialect::Sqlite {
            out.push("-- SQLite cannot change the primary key with ALTER TABLE; recreate the table with the new key.".into());
        } else {
            out.push(if mysql_like { format!("ALTER TABLE {t} DROP PRIMARY KEY;") } else { format!("ALTER TABLE {t} DROP CONSTRAINT {};", q(d, &prev.name)) });
            let named = if mysql_like { String::new() } else { format!("CONSTRAINT {} ", cur.quoted(d)) };
            out.push(format!("ALTER TABLE {t} ADD {named}PRIMARY KEY ({});", cols(cur)));
        }
    }
    for prev in original.iter().filter(|i| !i.primary) {
        match current(&prev.name) {
            None => out.push(drop_index(&prev.name)),
            Some(cur) if cur.name.trim() != prev.name || cur.unique != prev.unique || cur.columns != prev.columns => {
                out.push(drop_index(&prev.name));
                out.push(create_index(cur));
            }
            _ => {}
        }
    }
    for i in draft.iter().filter(|i| i.original.is_none() && !i.name.trim().is_empty() && !i.columns.is_empty()) {
        out.push(create_index(i));
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(name: &str, ty: &str, nullable: bool, pk: bool) -> ColumnMeta {
        ColumnMeta { name: name.into(), data_type: ty.into(), nullable, is_primary_key: pk, default_value: None, description: None, foreign_key_to: None, fields: vec![] }
    }

    fn draft(original: Option<&str>, name: &str, ty: &str, nullable: bool, pk: bool) -> DraftColumn {
        DraftColumn { original: original.map(Into::into), name: name.into(), data_type: ty.into(), nullable, primary_key: pk, default_value: String::new() }
    }

    #[test]
    fn creates_tables_with_key_and_defaults() {
        let mut cols = vec![draft(None, "id", "integer", false, true), draft(None, "Name", "text", true, false)];
        cols[1].default_value = "'x'".into();
        assert_eq!(
            create_table_sql(Dialect::Postgres, "public", "t", &cols),
            "CREATE TABLE public.t (\n  id integer NOT NULL,\n  Name text DEFAULT 'x',\n  PRIMARY KEY (id)\n);"
        );
    }

    #[test]
    fn alters_columns_per_dialect() {
        let original = [meta("id", "integer", false, true), meta("a", "text", true, false), meta("gone", "text", true, false)];
        let changes = [draft(Some("id"), "id", "integer", false, true), draft(Some("a"), "b", "varchar(10)", false, false), draft(None, "c", "int", true, false)];
        assert_eq!(
            alter_table_sql(Dialect::Postgres, "public", "t", &original, &changes, Some("t_pkey")),
            "ALTER TABLE public.t RENAME COLUMN a TO b;\nALTER TABLE public.t ALTER COLUMN b TYPE varchar(10);\nALTER TABLE public.t ALTER COLUMN b SET NOT NULL;\nALTER TABLE public.t DROP COLUMN gone;\nALTER TABLE public.t ADD COLUMN c int NULL;"
        );
        let sql = alter_table_sql(Dialect::SqlServer, "dbo", "t", &original[..2], &changes[..2], None);
        assert!(sql.starts_with("EXEC sp_rename N'dbo.t.a', N'b', 'COLUMN';\nALTER TABLE dbo.t ALTER COLUMN b varchar(10) NOT NULL;"), "{sql}");
        assert!(alter_table_sql(Dialect::Sqlite, "main", "t", &original[..2], &changes[..2], None).contains("-- SQLite cannot change"));
        assert_eq!(alter_table_sql(Dialect::Oracle, "S", "T", &original[..1], &changes[..1], None), "");
    }

    #[test]
    fn typed_names_follow_sql_rules_and_catalog_names_stay_exact() {
        let cols = [draft(None, "id", "NUMBER(10)", false, true)];
        assert_eq!(create_table_sql(Dialect::Oracle, "OMNI", "notes", &cols), "CREATE TABLE OMNI.notes (\n  id NUMBER(10) NOT NULL,\n  PRIMARY KEY (id)\n);");
        let original = [meta("Mixed", "text", true, false)];
        let keep = [draft(Some("Mixed"), "Mixed", "varchar(5)", true, false)];
        assert_eq!(alter_table_sql(Dialect::Postgres, "public", "t", &original, &keep, None), "ALTER TABLE public.t ALTER COLUMN \"Mixed\" TYPE varchar(5);");
        let idx = [IndexMeta { name: "IX".into(), unique: false, primary: false, columns: vec!["CUSTOMER_ID".into()] }];
        let changed = [DraftIndex { original: Some("IX".into()), name: "IX".into(), columns: vec!["CUSTOMER_ID".into(), "total".into()], unique: false, primary: false }];
        assert_eq!(alter_indexes_sql(Dialect::Oracle, "OMNI", "ORDERS", &idx, &changed), "DROP INDEX OMNI.IX;\nCREATE INDEX IX ON OMNI.ORDERS (CUSTOMER_ID, total);");
    }

    #[test]
    fn rebuilds_changed_indexes() {
        let original = [IndexMeta { name: "ix_a".into(), unique: false, primary: false, columns: vec!["a".into()] }, IndexMeta { name: "ix_gone".into(), unique: false, primary: false, columns: vec!["b".into()] }];
        let changes = [
            DraftIndex { original: Some("ix_a".into()), name: "ix_a".into(), columns: vec!["a".into(), "b".into()], unique: true, primary: false },
            DraftIndex { original: None, name: "ix_new".into(), columns: vec!["c".into()], unique: false, primary: false },
        ];
        assert_eq!(
            alter_indexes_sql(Dialect::MySql, "app", "t", &original, &changes),
            "ALTER TABLE app.t DROP INDEX ix_a;\nCREATE UNIQUE INDEX ix_a ON app.t (a, b);\nALTER TABLE app.t DROP INDEX ix_gone;\nCREATE INDEX ix_new ON app.t (c);"
        );
        assert!(alter_indexes_sql(Dialect::Sqlite, "main", "t", &[], &changes[1..]).starts_with("CREATE INDEX main.ix_new ON t (c);"));
    }
}
