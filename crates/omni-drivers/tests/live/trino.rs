use super::*;
use omni_core::{DefinitionKind, RelationKind, ResultState};
use std::time::{Duration, Instant};

fn fixture() -> ConnectionConfig {
    config(Dialect::Trino, "127.0.0.1:8085/memory", "omni")
}

async fn open(config: ConnectionConfig, password: Option<&str>) -> anyhow::Result<Box<dyn omni_core::Connection>> {
    omni_drivers::driver_for(config.dialect).unwrap().connect(&ConnectParams { config, password: password.map(Into::into) }).await
}

async fn run(c: &mut dyn omni_core::Connection, sql: &str) -> ResultSet {
    let rs = ResultSet::new(sql);
    c.execute(sql, &rs, &CancellationToken::new()).await.unwrap_or_else(|e| panic!("{sql}: {e:#}"));
    rs
}

fn row(rs: &ResultSet, r: usize) -> Vec<String> {
    (0..rs.columns().len()).map(|c| rs.cell_text(r, c).unwrap_or_else(|| "NULL".into())).collect()
}

#[tokio::test]
async fn trino_types_errors_and_session() {
    if !live_engine("trino") {
        return;
    }
    let mut c = open(fixture(), None).await.unwrap();
    let c = c.as_mut();
    let rs = run(
        c,
        "SELECT -9007199254740993 AS i, DECIMAL '12345678901234567890.12' AS d, CAST(NULL AS varchar) AS nothing, 'três ''x''' AS s, DATE '2026-01-02' AS day, \
         TIMESTAMP '2026-01-02 03:04:05.123456789' AS at, TIMESTAMP '2026-01-02 03:04:05.5 Europe/London' AS atz, TIME '01:02:03' AS tm, X'00ff' AS b, \
         1.5e0 AS f, nan() AS nn, true AS yes, ARRAY[1, NULL] AS a, MAP(ARRAY['k'], ARRAY[2]) AS m, CAST(ROW(1, 'x') AS ROW(n integer, s varchar)) AS r, \
         UUID '61f0c404-5cb3-11e7-907b-a6006ad3dba0' AS id;",
    )
    .await;
    let cells = row(&rs, 0);
    assert_eq!(cells[..8], [
        "-9007199254740993", "12345678901234567890.12", "NULL", "três 'x'", "2026-01-02", "2026-01-02 03:04:05.123456789", "2026-01-02 03:04:05.5 Europe/London", "01:02:03"
    ]);
    assert_eq!(rs.cell_value(0, 8), omni_core::result::CellValue::Bytes(vec![0, 255]));
    assert_eq!(cells[9..], ["1.5", "NaN", "true", "[1,null]", r#"{"k":2}"#, r#"{"n":1,"s":"x"}"#, "61f0c404-5cb3-11e7-907b-a6006ad3dba0"]);
    assert_eq!(rs.columns()[1].data_type, "decimal(22, 2)");
    let empty = run(c, "SELECT 1 AS n WHERE false").await;
    assert_eq!((empty.columns().len(), empty.row_count()), (1, 0));

    for bad in ["SELECT * FROM tpch.tiny.no_such_table_xyz", "SELECT 1; SELECT 2 AS no_such_table_xyz"] {
        let e = format!("{:#}", c.execute(bad, &ResultSet::new(bad), &CancellationToken::new()).await.unwrap_err());
        assert!(e.contains("no_such_table_xyz") || e.contains("mismatched input ';'"), "{e}");
    }
    c.ping().await.unwrap();

    run(c, "USE tpch.tiny").await;
    assert_eq!(row(&run(c, "SELECT count(*) FROM nation").await, 0), ["25"]);
    run(c, "SET SESSION query_max_run_time = '10m'").await;
    let session = run(c, "SHOW SESSION LIKE 'query_max_run_time'").await;
    assert!(session.cell_text(0, 1).is_some_and(|v| v.starts_with("10")), "{:?}", row(&session, 0));
    run(c, "PREPARE q FROM SELECT name FROM nation WHERE nationkey = ?").await;
    assert_eq!(row(&run(c, "EXECUTE q USING 2").await, 0), ["BRAZIL"]);
    run(c, "START TRANSACTION").await;
    run(c, "SELECT 1").await;
    run(c, "COMMIT").await;
    run(c, "SELECT 1").await;

    // The password never leaves in clear text.
    let e = format!("{:#}", open(fixture(), Some("secret")).await.err().unwrap());
    assert!(e.contains("TLS") && !e.contains("secret"), "{e}");
    let mut other = fixture();
    other.endpoint = "127.0.0.1:8085/no_such".into();
    let e = format!("{:#}", open(other, None).await.err().unwrap());
    assert!(e.contains("no_such") && e.contains("tpch"), "{e}");
    // Without a catalog: qualified names work, and the explorer says what to choose.
    let mut none = fixture();
    none.endpoint = "127.0.0.1:8085".into();
    let mut none = open(none, None).await.unwrap();
    assert_eq!(row(&run(none.as_mut(), "SELECT count(*) FROM tpch.tiny.region").await, 0), ["5"]);
    let e = format!("{:#}", none.list_schemas().await.unwrap_err());
    assert!(e.contains("memory") && e.contains("tpch"), "{e}");
}

#[tokio::test]
async fn trino_catalog() {
    if !live_engine("trino") {
        return;
    }
    let mut c = open(fixture(), None).await.unwrap();
    let c = c.as_mut();
    let s = format!("omni_{}", std::process::id());
    run(c, &format!("CREATE SCHEMA {s}")).await;
    run(c, &format!("CREATE TABLE {s}.t (id bigint COMMENT 'the id', name varchar) COMMENT 'a table'")).await;
    assert_eq!(run(c, &format!("INSERT INTO {s}.t VALUES (1, 'um'), (2, NULL)")).await.rows_affected(), Some(2));
    run(c, &format!("CREATE VIEW {s}.v AS SELECT id FROM {s}.t")).await;

    let schemas = c.list_schemas().await.unwrap();
    let meta = c.introspect(std::slice::from_ref(&s)).await.unwrap();
    let indexes = c.indexes(&s, "t").await.unwrap();
    let table = c.definition(DefinitionKind::Table, &s, "t").await.unwrap();
    let view = c.definition(DefinitionKind::View, &s, "v").await.unwrap();
    let plan = c.explain(&format!("DELETE FROM {s}.t;")).await;
    let read_plan = c.explain(&format!("SELECT * FROM {s}.t")).await.unwrap();
    let two = c.explain(&format!("SELECT 1; DROP TABLE {s}.t")).await;

    let mut safe = fixture();
    safe.options.insert("readOnly".into(), OptionValue::Bool(true));
    let mut safe = open(safe, None).await.unwrap();
    let e = safe.execute(&format!("INSERT INTO {s}.t VALUES (3, 'x')"), &ResultSet::new(""), &CancellationToken::new()).await;
    let left = run(safe.as_mut(), &format!("SELECT count(*) FROM {s}.t")).await;

    run(c, &format!("DROP VIEW {s}.v")).await;
    run(c, &format!("DROP TABLE {s}.t")).await;
    run(c, &format!("DROP SCHEMA {s}")).await;

    assert!(schemas.contains(&s) && !schemas.contains(&"information_schema".to_string()), "{schemas:?}");
    assert_eq!(meta[0].relations.iter().map(|r| (r.name.as_str(), r.kind)).collect::<Vec<_>>(), [("t", RelationKind::Table), ("v", RelationKind::View)]);
    let t = &meta[0].relations[0];
    assert_eq!(t.description.as_deref(), Some("a table"));
    assert_eq!(t.columns.iter().map(|c| (c.name.as_str(), c.data_type.as_str(), c.nullable)).collect::<Vec<_>>(), [("id", "bigint", true), ("name", "varchar", true)]);
    assert_eq!(t.columns[0].description.as_deref(), Some("the id"));
    assert!(indexes.is_empty());
    assert!(table.contains("CREATE TABLE") && view.contains("CREATE VIEW"), "{table}\n{view}");
    assert!(read_plan.text.contains("Fragment"), "{}", read_plan.text);
    assert!(two.is_err());
    drop(plan);
    assert!(e.unwrap_err().to_string().contains("read-only"));
    assert_eq!(row(&left, 0), ["2"], "explain or read-only changed the table");
}

#[tokio::test]
async fn trino_limits_and_cancel() {
    if !live_engine("trino") {
        return;
    }
    let mut c = open(fixture(), None).await.unwrap();
    let c = c.as_mut();
    let limited = ResultSet::with_budget("", usize::MAX, 1500);
    c.execute("SELECT * FROM tpch.sf100.lineitem", &limited, &CancellationToken::new()).await.unwrap();
    assert_eq!((limited.row_count(), limited.state()), (1500, ResultState::Truncated));

    let long = "SELECT count(*) FROM tpch.sf1000.lineitem a WHERE a.comment LIKE '%nothing like this%'";
    let cancel = CancellationToken::new();
    let t = cancel.clone();
    let cancelled_at = std::sync::Arc::new(std::sync::Mutex::new(None));
    let at = cancelled_at.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(2)).await;
        *at.lock().unwrap() = Some(Instant::now());
        t.cancel();
    });
    let r = c.execute(long, &ResultSet::new(long), &cancel).await;
    let took = cancelled_at.lock().unwrap().expect("the query ended by itself").elapsed();
    assert!(r.is_err() && took < Duration::from_secs(3), "{r:?} after {took:?}");
    assert_eq!(row(&run(c, "SELECT 42").await, 0), ["42"]);
    // The server lets go of both queries.
    let mut running = String::new();
    for _ in 0..20 {
        running = row(&run(c, "SELECT count(*) FROM system.runtime.queries WHERE query LIKE '%lineitem%' AND query NOT LIKE '%runtime%' AND state NOT IN ('FINISHED', 'FAILED')").await, 0).remove(0);
        if running == "0" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert_eq!(running, "0");
}
