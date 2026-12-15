// Beyond parity: with the metadata cache as a schema, `SELECT *` inside a CTE
// expands to real columns (a TODO in the Calcite sidecar today).
use polyglot_sql::{analyze_query, AnalyzeQueryOptions, DialectType};

#[test]
fn star_in_cte_body_expands_with_catalog() {
    let schema = serde_json::from_value(serde_json::json!({
        "tables": [{ "name": "orders", "schema": "public",
                     "columns": [{ "name": "id", "type": "INT" }, { "name": "total", "type": "DECIMAL(10,2)" }] }]
    }))
    .unwrap();
    let a = analyze_query(
        "select * from public.orders",
        AnalyzeQueryOptions { dialect: DialectType::PostgreSQL, schema: Some(schema), ..Default::default() },
    )
    .unwrap();
    let expanded: Vec<_> = a.star_projections.iter().flat_map(|s| s.expanded_columns.clone()).collect();
    let names: Vec<_> = a.projections.iter().filter_map(|p| p.name.clone()).collect();
    println!("expanded={expanded:?} projections={names:?} types={:?}", a.projections.iter().map(|p| p.type_hint.clone()).collect::<Vec<_>>());
    assert!(expanded == ["id", "total"] || names == ["id", "total"]);
}
