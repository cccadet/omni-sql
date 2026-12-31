//! Output columns of a query block (CTE body or derived table), resolved by
//! `polyglot-sql` with the relevant catalog tables as schema. This replaces
//! the Calcite sidecar (docs/RUST_MIGRATION.md, spike 4): `SELECT *` expands
//! to real columns and types flow from the catalog. Failure never breaks
//! completion: the block simply has no known columns.

use omni_core::Dialect;
use polyglot_sql::{analyze_query, AnalyzeQueryOptions, DialectType, SchemaColumn, SchemaTable, ValidationSchema};

pub(crate) fn polyglot_dialect(d: Dialect) -> DialectType {
    match d {
        Dialect::Postgres => DialectType::PostgreSQL,
        Dialect::MySql | Dialect::MariaDb => DialectType::MySQL,
        Dialect::SqlServer => DialectType::TSQL,
        Dialect::Oracle => DialectType::Oracle,
        Dialect::Sqlite => DialectType::SQLite,
        Dialect::DuckDb | Dialect::S3 => DialectType::DuckDB,
        Dialect::BigQuery => DialectType::BigQuery,
        Dialect::Snowflake => DialectType::Snowflake,
        Dialect::ClickHouse => DialectType::ClickHouse,
        Dialect::Trino => DialectType::Trino,
        _ => DialectType::Generic,
    }
}

/// A relation visible inside the block, as polyglot's schema sees it.
pub(crate) struct ScopeTable {
    pub schema: Option<String>,
    pub name: String,
    pub columns: Vec<(String, Option<String>)>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Projected {
    pub name: String,
    pub data_type: Option<String>,
    /// Source column this output comes from unchanged, when it does.
    pub upstream: Option<(Option<String>, String)>,
}

pub(crate) fn projections(body: &str, dialect: Dialect, tables: &[ScopeTable]) -> Option<Vec<Projected>> {
    let schema = ValidationSchema {
        tables: tables
            .iter()
            .map(|t| SchemaTable {
                name: t.name.clone(),
                schema: t.schema.clone(),
                columns: t
                    .columns
                    .iter()
                    .map(|(name, ty)| SchemaColumn {
                        name: name.clone(),
                        data_type: ty.clone().unwrap_or_default(),
                        nullable: None,
                        primary_key: false,
                        unique: false,
                        references: None,
                    })
                    .collect(),
                aliases: vec![],
                primary_key: vec![],
                unique_keys: vec![],
                foreign_keys: vec![],
            })
            .collect(),
        strict: Some(false),
    };
    let a = analyze_query(body, AnalyzeQueryOptions { dialect: polyglot_dialect(dialect), schema: Some(schema), ..Default::default() }).ok()?;
    let type_of = |table: Option<&str>, column: &str| -> Option<String> {
        tables
            .iter()
            .filter(|t| {
                table.is_none_or(|q| {
                    // polyglot names tables `schema.name` once qualified.
                    let qualified = t.schema.as_ref().map(|s| format!("{s}.{}", t.name));
                    t.name.eq_ignore_ascii_case(q) || qualified.is_some_and(|x| x.eq_ignore_ascii_case(q))
                })
            })
            .flat_map(|t| t.columns.iter())
            .find(|(c, _)| c.eq_ignore_ascii_case(column))
            .and_then(|(_, ty)| ty.clone())
    };
    let mut out = Vec::new();
    for p in &a.projections {
        if p.is_star {
            let star = a.star_projections.iter().find(|s| s.index == p.index)?;
            if star.expanded_columns.is_empty() {
                // Unknown source: the block's shape is unknown, not empty.
                return None;
            }
            // With a schema, polyglot also lists the expanded columns as
            // projections of their own: do not add them twice.
            let listed = a.projections.iter().filter(|x| !x.is_star).filter_map(|x| x.name.as_deref()).collect::<Vec<_>>();
            if star.expanded_columns.iter().all(|c| listed.iter().any(|l| l.eq_ignore_ascii_case(c))) {
                continue;
            }
            for c in &star.expanded_columns {
                out.push(Projected {
                    name: c.clone(),
                    data_type: type_of(star.table.as_deref(), c),
                    upstream: Some((star.table.clone(), c.clone())),
                });
            }
            continue;
        }
        let Some(name) = p.name.clone() else { continue };
        let direct = match p.upstream.as_slice() {
            [r] if matches!(p.transform_kind, polyglot_sql::TransformKind::Direct) => Some((r.table.clone(), r.column.clone())),
            _ => None,
        };
        // The catalog's own type name for pass-through columns; polyglot's
        // normalized type only for expressions.
        let data_type = direct
            .as_ref()
            .and_then(|(t, c)| type_of(t.as_deref(), c))
            .or_else(|| p.cast_type.clone())
            .or_else(|| p.type_hint.clone());
        out.push(Projected { name, data_type, upstream: direct });
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn orders() -> ScopeTable {
        ScopeTable {
            schema: Some("public".into()),
            name: "orders".into(),
            columns: vec![("id".into(), Some("integer".into())), ("total".into(), Some("numeric(12,2)".into()))],
        }
    }

    #[test]
    fn names_and_types_flow_from_the_catalog() {
        let p = projections("select id, total * 2 as doubled, cast(id as text) as label from public.orders", Dialect::Postgres, &[orders()]).unwrap();
        let names: Vec<_> = p.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["id", "doubled", "label"]);
        assert_eq!(p[0].data_type.as_deref(), Some("integer"));
        assert_eq!(p[0].upstream, Some((Some("public.orders".into()), "id".into())));
        assert!(p[2].data_type.as_deref().is_some_and(|t| t.eq_ignore_ascii_case("text")));
    }

    #[test]
    fn star_expands_with_types() {
        let p = projections("select * from public.orders", Dialect::Postgres, &[orders()]).unwrap();
        assert_eq!(p.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["id", "total"]);
        assert_eq!(p[1].data_type.as_deref(), Some("numeric(12,2)"));
    }

    #[test]
    fn unknown_shapes_are_none() {
        assert_eq!(projections("select * from nowhere", Dialect::Postgres, &[]), None);
        assert_eq!(projections("select from where (", Dialect::Postgres, &[]), None);
    }
}
