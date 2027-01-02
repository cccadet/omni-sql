use super::*;
use std::time::{Duration, Instant};

/// The emulator of the fixture (DuckDB behind Snowflake's API). It has no
/// sign-in, warehouses, asynchronous statements nor partitions; the driver's
/// unit tests cover those against the documented answers.
fn emulator() -> ConnectionConfig {
    let mut c = config(Dialect::Snowflake, "http://127.0.0.1:8086", "omni");
    c.options.insert("database".into(), OptionValue::Text("TEST_DB".into()));
    c
}

async fn open(config: ConnectionConfig) -> Box<dyn omni_core::Connection> {
    omni_drivers::driver_for(Dialect::Snowflake).unwrap().connect(&ConnectParams { config, password: None }).await.expect("connect")
}

async fn run(c: &mut Box<dyn omni_core::Connection>, sql: &str) -> anyhow::Result<ResultSet> {
    let rs = ResultSet::new(sql);
    c.execute(sql, &rs, &CancellationToken::new()).await.map(|()| rs)
}

#[tokio::test]
async fn snowflake_types_and_errors() {
    if !live_engine("snowflake") {
        return;
    }
    let mut c = open(emulator()).await;
    c.ping().await.unwrap();
    // The :: casts keep the emulator from rewriting the statement. It sends a
    // bare decimal as an object of its own, not as Snowflake's text.
    let rs = run(
        &mut c,
        "SELECT 42::INTEGER AS i, 1.5::DOUBLE AS f, true::BOOLEAN AS b, '12345678901234567890.12'::DECIMAL(22,2)::VARCHAR AS n, 'três ✓'::VARCHAR AS s, \
         '2024-02-29'::DATE AS d, '10:11:12'::TIME AS t, '2024-02-29 10:11:12'::TIMESTAMP AS ts, NULL::VARCHAR AS z",
    )
    .await
    .unwrap();
    let cells: Vec<Option<String>> = (0..9).map(|i| rs.cell_text(0, i)).collect();
    let text = |i: usize| cells[i].as_deref().unwrap_or("NULL");
    assert_eq!((text(0), text(1), text(2)), ("42", "1.5", "true"), "{cells:?}");
    assert_eq!((text(3), text(4)), ("12345678901234567890.12", "três ✓"));
    assert_eq!((text(5), text(6), text(7)), ("2024-02-29", "10:11:12", "2024-02-29 10:11:12"));
    assert!(rs.is_null(0, 8));

    let e = run(&mut c, "SELECT * FROM no_such_table_xyz").await.unwrap_err();
    assert!(format!("{e:#}").contains("no_such_table_xyz"), "{e:#}");
    assert_eq!(run(&mut c, "SELECT 1").await.unwrap().cell_text(0, 0).as_deref(), Some("1"));
    assert!(format!("{:#}", run(&mut c, "BEGIN").await.unwrap_err()).contains("no session"));
}

#[tokio::test]
async fn snowflake_catalog_and_statements() {
    if !live_engine("snowflake") {
        return;
    }
    let mut c = open(emulator()).await;
    let schema = format!("OMNI_{}", std::process::id());
    for sql in [
        format!("CREATE SCHEMA {schema}"),
        format!("CREATE TABLE {schema}.CUSTOMERS (ID INTEGER PRIMARY KEY, NAME VARCHAR NOT NULL, BALANCE DECIMAL(10,2))"),
        format!("CREATE TABLE {schema}.ORDERS (ID INTEGER PRIMARY KEY, CUSTOMER_ID INTEGER REFERENCES {schema}.CUSTOMERS(ID))"),
        format!("CREATE VIEW {schema}.V_CUSTOMERS AS SELECT ID, NAME FROM {schema}.CUSTOMERS"),
    ] {
        run(&mut c, &sql).await.unwrap_or_else(|e| panic!("{sql}: {e:#}"));
    }
    let inserted = run(&mut c, &format!("INSERT INTO {schema}.CUSTOMERS VALUES (1, 'Alice', 10.50), (2, 'João', NULL)")).await.unwrap();
    assert_eq!((inserted.rows_affected(), inserted.has_columns()), (Some(2), false));

    assert!(c.list_schemas().await.unwrap().contains(&schema));
    // As the dialog may have it: in lower case.
    let meta = c.introspect(&[schema.to_lowercase()]).await.unwrap();
    assert_eq!((meta.len(), meta[0].name.as_str()), (1, schema.as_str()));
    let find = |name: &str| meta[0].relations.iter().find(|r| r.name == name).unwrap_or_else(|| panic!("{name}: {meta:?}"));
    let customers = find("CUSTOMERS");
    assert_eq!(customers.primary_key(), ["ID"]);
    assert_eq!(customers.columns.iter().map(|c| c.nullable).collect::<Vec<_>>(), [false, false, true]);
    let reference = find("ORDERS").columns[1].foreign_key_to.clone().expect("foreign key");
    assert_eq!((reference.schema.as_str(), reference.table.as_str(), reference.column.as_str()), (schema.as_str(), "CUSTOMERS", "ID"));
    assert_eq!(find("V_CUSTOMERS").kind, omni_core::RelationKind::View);
    assert!(c.indexes(&schema, "CUSTOMERS").await.unwrap().is_empty());
    let table = c.definition(omni_core::DefinitionKind::Table, &schema, "CUSTOMERS").await.unwrap();
    assert!(table.contains("CREATE TABLE") && table.contains("\"NAME\"") && table.contains("PRIMARY KEY"), "{table}");
    let view = c.definition(omni_core::DefinitionKind::View, &schema, "V_CUSTOMERS").await.unwrap();
    assert!(view.contains("CREATE VIEW"), "{view}");

    assert!(!c.explain(&format!("SELECT * FROM {schema}.CUSTOMERS")).await.unwrap().text.is_empty());
    assert!(c.explain(&format!("SELECT 1; DELETE FROM {schema}.ORDERS")).await.is_err());
    assert!(c.explain("ANALYZE SELECT 1").await.is_err());

    let mut guarded = emulator();
    guarded.options.insert("readOnly".into(), OptionValue::Bool(true));
    let mut reader = open(guarded).await;
    for sql in [format!("DELETE FROM {schema}.CUSTOMERS"), format!("SELECT 1; DROP TABLE {schema}.ORDERS")] {
        let e = run(&mut reader, &sql).await.unwrap_err();
        assert!(format!("{e:#}").contains("read-only"), "{e:#}");
    }
    let left = run(&mut reader, &format!("SELECT COUNT(*) FROM {schema}.CUSTOMERS")).await.unwrap();
    run(&mut c, &format!("DROP SCHEMA {schema} CASCADE")).await.unwrap();
    assert_eq!(left.cell_text(0, 0).as_deref(), Some("2"));
}

#[tokio::test]
async fn snowflake_limit_and_cancel() {
    if !live_engine("snowflake") {
        return;
    }
    let mut c = open(emulator()).await;
    let limited = ResultSet::with_budget("", usize::MAX, 10);
    c.execute("SELECT i::INTEGER AS i FROM range(5000) t(i)", &limited, &CancellationToken::new()).await.unwrap();
    assert_eq!((limited.row_count(), limited.state()), (10, omni_core::ResultState::Truncated));

    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(500)).await;
        trigger.cancel();
    });
    let started = Instant::now();
    let slow = "SELECT sum((a.i * b.i) % 7)::VARCHAR AS n FROM range(2000000) a(i), range(2000000) b(i)";
    let r = c.execute(slow, &ResultSet::new(""), &cancel).await;
    assert!(r.is_err() && started.elapsed() < Duration::from_secs(3), "{r:?} after {:?}", started.elapsed());
    let after = tokio::time::timeout(Duration::from_secs(20), run(&mut c, "SELECT 42")).await.expect("still busy after the cancel").unwrap();
    assert_eq!(after.cell_text(0, 0).as_deref(), Some("42"));
}
