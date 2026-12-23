use super::*;
use std::time::{Duration, Instant};

/// The emulator of the fixture, seeded by init/08-bigquery.yaml. It has no
/// sign-in, keys, statement types nor affected rows; the driver's unit tests
/// cover those against the documented answers.
fn emulator() -> ConnectionConfig {
    let mut c = config(Dialect::BigQuery, "test", "");
    c.options.insert("apiEndpoint".into(), OptionValue::Text("http://127.0.0.1:9050".into()));
    c.options.insert("dataset".into(), OptionValue::Text("dataset1".into()));
    c
}

async fn open(config: ConnectionConfig) -> Box<dyn omni_core::Connection> {
    omni_drivers::driver_for(Dialect::BigQuery).unwrap().connect(&ConnectParams { config, password: None }).await.expect("connect")
}

async fn run(c: &mut Box<dyn omni_core::Connection>, sql: &str) -> anyhow::Result<ResultSet> {
    let rs = ResultSet::new(sql);
    c.execute(sql, &rs, &CancellationToken::new()).await.map(|()| rs)
}

#[tokio::test]
async fn bigquery_types_and_errors() {
    if !live_engine("bigquery") {
        return;
    }
    let mut c = open(emulator()).await;
    c.ping().await.unwrap();
    let rs = run(
        &mut c,
        "SELECT 9223372036854775807 AS i, 1.5 AS f, TRUE AS b, NUMERIC '12345678901234567890.123456789' AS n, 'três ✓' AS s, b'\\x00\\xff' AS y, \
         DATE '2024-02-29' AS d, DATETIME '2024-02-29 10:11:12' AS dt, TIMESTAMP '2024-02-29 10:11:12+00' AS ts, [1, 2] AS a, STRUCT(1 AS p, 'x' AS q) AS st, \
         CAST(NULL AS STRING) AS z",
    )
    .await
    .unwrap();
    let cells: Vec<Option<String>> = (0..12).map(|i| rs.cell_text(0, i)).collect();
    let text = |i: usize| cells[i].as_deref().unwrap_or("NULL");
    assert_eq!((text(0), text(1), text(2)), ("9223372036854775807", "1.5", "true"), "{cells:?}");
    assert_eq!((text(3), text(4)), ("12345678901234567890.123456789", "três ✓"));
    assert_eq!(rs.cell_value(0, 5), omni_core::result::CellValue::Bytes(vec![0, 255]));
    assert_eq!((text(6), text(7), text(8)), ("2024-02-29", "2024-02-29T10:11:12", "2024-02-29 10:11:12+00:00"));
    assert_eq!((text(9), text(10)), ("[1,2]", r#"{"p":1,"q":"x"}"#));
    assert!(rs.is_null(0, 11));
    let types: Vec<String> = rs.columns().into_iter().map(|c| c.data_type).collect();
    assert_eq!((types[0].as_str(), types[3].as_str(), types[9].as_str()), ("INT64", "NUMERIC", "ARRAY<INT64>"), "{types:?}");

    let e = run(&mut c, "SELECT * FROM no_such_table_xyz").await.unwrap_err();
    assert!(format!("{e:#}").contains("no_such_table_xyz"), "{e:#}");
    // The default dataset resolves the name.
    let rs = run(&mut c, "SELECT name FROM customers ORDER BY id").await.unwrap();
    assert_eq!((rs.row_count(), rs.cell_text(1, 0).as_deref()), (3, Some("João")));
}

#[tokio::test]
async fn bigquery_catalog_and_statements() {
    if !live_engine("bigquery") {
        return;
    }
    let mut c = open(emulator()).await;
    let table = format!("omni_{}", std::process::id());
    let created = run(&mut c, &format!("CREATE TABLE dataset1.{table} (id INT64 NOT NULL, note STRING)")).await.unwrap();
    assert!(!created.has_columns());
    run(&mut c, &format!("INSERT INTO dataset1.{table} (id, note) VALUES (1, 'a'), (2, NULL)")).await.unwrap();

    assert!(c.list_schemas().await.unwrap().contains(&"dataset1".to_string()));
    let meta = c.introspect(&["dataset1".to_string()]).await.unwrap();
    let relation = meta[0].relations.iter().find(|r| r.name == table).expect("table in metadata");
    assert_eq!(relation.columns.iter().map(|c| (c.name.as_str(), c.data_type.as_str())).collect::<Vec<_>>(), [("id", "INT64"), ("note", "STRING")]);
    assert!(c.indexes("dataset1", &table).await.unwrap().is_empty());
    let ddl = c.definition(omni_core::DefinitionKind::Table, "dataset1", &table).await.unwrap();
    assert!(ddl.contains("CREATE TABLE") && ddl.contains(&table) && ddl.contains("`note` STRING"), "{ddl}");

    let plan = c.explain(&format!("SELECT id FROM dataset1.{table}")).await.unwrap();
    assert!(plan.text.contains("not executed") && plan.text.contains("id INT64"), "{}", plan.text);
    assert!(c.explain(&format!("SELECT 1; DELETE FROM dataset1.{table} WHERE TRUE")).await.is_err());
    assert!(c.explain(&format!("DELETE FROM dataset1.{table} WHERE TRUE")).await.is_err());

    let mut guarded = emulator();
    guarded.options.insert("readOnly".into(), OptionValue::Bool(true));
    let mut reader = open(guarded).await;
    for sql in [format!("DELETE FROM dataset1.{table} WHERE TRUE"), format!("SELECT 1; DROP TABLE dataset1.{table}")] {
        let e = run(&mut reader, &sql).await.unwrap_err();
        assert!(format!("{e:#}").contains("read-only"), "{e:#}");
    }
    let left = run(&mut reader, &format!("SELECT COUNT(*) FROM dataset1.{table}")).await.unwrap();
    run(&mut c, &format!("DROP TABLE dataset1.{table}")).await.unwrap();
    assert_eq!(left.cell_text(0, 0).as_deref(), Some("2"));
}

#[tokio::test]
async fn bigquery_limit_and_cancel() {
    if !live_engine("bigquery") {
        return;
    }
    let mut c = open(emulator()).await;
    let limited = ResultSet::with_budget("", usize::MAX, 10);
    c.execute("SELECT x FROM UNNEST(GENERATE_ARRAY(1, 5000)) AS x", &limited, &CancellationToken::new()).await.unwrap();
    assert_eq!((limited.row_count(), limited.state()), (10, omni_core::ResultState::Truncated));

    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(500)).await;
        trigger.cancel();
    });
    let started = Instant::now();
    let slow = "SELECT COUNT(*) FROM UNNEST(GENERATE_ARRAY(1, 20000)) a CROSS JOIN UNNEST(GENERATE_ARRAY(1, 20000)) b WHERE MOD(a * b, 7) = 3";
    let r = c.execute(slow, &ResultSet::new(""), &cancel).await;
    assert!(r.is_err() && started.elapsed() < Duration::from_secs(3), "{r:?} after {:?}", started.elapsed());
    // The emulator answers one request at a time: an answer means it stopped.
    let after = tokio::time::timeout(Duration::from_secs(20), run(&mut c, "SELECT 42")).await.expect("still busy after the cancel").unwrap();
    assert_eq!(after.cell_text(0, 0).as_deref(), Some("42"));
}
