use super::*;
use omni_core::{ConstraintKind, DefinitionKind, RelationKind, ResultState};
use std::time::{Duration, Instant};

fn fixture() -> ConnectionConfig {
    config(Dialect::ClickHouse, "127.0.0.1:8123/omni_test", "omni")
}

async fn open(config: ConnectionConfig, password: &str) -> anyhow::Result<Box<dyn omni_core::Connection>> {
    omni_drivers::driver_for(config.dialect).unwrap().connect(&ConnectParams { config, password: Some(password.into()) }).await
}

async fn run(c: &mut dyn omni_core::Connection, sql: &str) -> ResultSet {
    let rs = ResultSet::new(sql);
    c.execute(sql, &rs, &CancellationToken::new()).await.unwrap_or_else(|e| panic!("{sql}: {e:#}"));
    rs
}

async fn refused(c: &mut dyn omni_core::Connection, sql: &str) -> String {
    format!("{:#}", c.execute(sql, &ResultSet::new(sql), &CancellationToken::new()).await.unwrap_err())
}

fn row(rs: &ResultSet, r: usize) -> Vec<String> {
    (0..rs.columns().len()).map(|c| rs.cell_text(r, c).unwrap_or_else(|| "NULL".into())).collect()
}

#[tokio::test]
async fn clickhouse_types_errors_and_session() {
    if !live_engine("clickhouse") {
        return;
    }
    let mut c = open(fixture(), "omni").await.unwrap();
    let c = c.as_mut();
    let rs = run(
        c,
        "SELECT toInt64(-9007199254740993) AS i, toUInt64(18446744073709551615) AS u, toDecimal128('12345678901234567890.12', 2) AS d, \
         CAST(NULL AS Nullable(String)) AS nothing, 'três \"x\" \\n/' AS s, toDate('2026-01-02') AS day, \
         toDateTime64('2026-01-02 03:04:05.123456', 6, 'UTC') AS at, CAST('b' AS Enum8('a' = 1, 'b' = 2)) AS e, \
         toUUID('61f0c404-5cb3-11e7-907b-a6006ad3dba0') AS id, [1, 2] AS a, CAST((1, 'x') AS Tuple(n UInt8, s String)) AS t, map('k', 1) AS m, \
         toFixedString('ab', 4) AS f, unhex('ff00') AS raw, true AS b, 1.5 AS x, nan AS nn, toIPv4('10.0.0.1') AS ip",
    )
    .await;
    assert_eq!(row(&rs, 0), [
        "-9007199254740993", "18446744073709551615", "12345678901234567890.12", "NULL", "três \"x\" \n/", "2026-01-02", "2026-01-02 03:04:05.123456", "b",
        "61f0c404-5cb3-11e7-907b-a6006ad3dba0", "[1,2]", r#"{"n":1,"s":"x"}"#, r#"{"k":1}"#, "ab", "0xff00", "true", "1.5", "NaN", "10.0.0.1"
    ]);
    assert_eq!(rs.columns()[2].data_type, "Decimal(38, 2)");
    let empty = run(c, "SELECT 1 AS n WHERE 0").await;
    assert_eq!((empty.columns().len(), empty.row_count()), (1, 0));
    assert_eq!(row(&run(c, "SELECT 1 AS a, 2 AS b FORMAT CSV").await, 0), ["1,2"], "the user's own FORMAT");

    // Before the first row, and after the answer started.
    let e = refused(c, "SELECT * FROM no_such_table_xyz").await;
    assert!(e.contains("no_such_table_xyz"), "{e}");
    let e = refused(c, "SELECT throwIf(number = 3000000, 'late failure') FROM numbers(10000000)").await;
    assert!(e.contains("late failure") && !e.contains("__exception__"), "{e}");
    let e = refused(c, "SELECT 1; SELECT 2").await;
    assert!(e.contains("Multi-statements"), "{e}");
    c.ping().await.unwrap();

    // One session: settings, temporary tables and USE stay.
    run(c, "CREATE TEMPORARY TABLE kept (n Int32)").await;
    assert_eq!(run(c, "INSERT INTO kept VALUES (1), (2), (3)").await.rows_affected(), Some(3));
    assert_eq!(row(&run(c, "SELECT count() FROM kept").await, 0), ["3"]);
    run(c, "USE system").await;
    assert_eq!(row(&run(c, "SELECT currentDatabase(), count() > 0 FROM databases").await, 0), ["system", "1"]);

    let e = format!("{:#}", open(fixture(), "wrong").await.err().unwrap());
    assert!(e.contains("authentication failed") && !e.contains("wrong"), "{e}");
}

#[tokio::test]
async fn clickhouse_catalog() {
    if !live_engine("clickhouse") {
        return;
    }
    let mut c = open(fixture(), "omni").await.unwrap();
    let c = c.as_mut();
    let t = format!("omni_t_{}", std::process::id());
    run(
        c,
        &format!(
            "CREATE TABLE {t} (id Int32 COMMENT 'the id', at DateTime, name Nullable(String) DEFAULT 'x', INDEX by_name name TYPE bloom_filter GRANULARITY 1) \
             ENGINE = MergeTree PRIMARY KEY (id, toDate(at)) ORDER BY (id, toDate(at)) COMMENT 'a table'"
        ),
    )
    .await;
    run(c, &format!("CREATE VIEW {t}_v AS SELECT id FROM {t}")).await;
    run(c, &format!("CREATE FUNCTION {t}_f AS (a, b) -> a + b")).await;
    run(c, &format!("INSERT INTO {t} (id, at) VALUES (1, now())")).await;

    assert!(c.list_schemas().await.unwrap().contains(&"omni_test".to_string()));
    let meta = c.introspect(&["omni_test".into()]).await.unwrap();
    let indexes = c.indexes("omni_test", &t).await.unwrap();
    let table = c.definition(DefinitionKind::Table, "omni_test", &t).await.unwrap();
    let view = c.definition(DefinitionKind::View, "omni_test", &format!("{t}_v")).await.unwrap();
    let function = c.definition(DefinitionKind::Function, "omni_test", &format!("{t}_f")).await.unwrap();
    let plan = c.explain(&format!("SELECT * FROM {t} WHERE id = 1")).await.unwrap();
    let two = c.explain(&format!("SELECT 1; TRUNCATE TABLE {t}")).await;
    let left = run(c, &format!("SELECT count() FROM {t}")).await;

    let mut safe = fixture();
    safe.options.insert("readOnly".into(), OptionValue::Bool(true));
    let mut safe = open(safe, "omni").await.unwrap();
    let mut writes = vec![];
    for sql in [
        format!("INSERT INTO {t} (id) VALUES (2)"),
        format!("DROP TABLE {t}"),
        format!("ALTER TABLE {t} DELETE WHERE 1"),
        "SET readonly = 0".into(),
        "INSERT INTO FUNCTION null('x Int32') SELECT 1".into(),
        "WITH 1 AS a INSERT INTO FUNCTION null('x Int32') SELECT a".into(),
        format!("SELECT 1 SETTINGS readonly = 0; DROP TABLE {t}"),
        "SYSTEM FLUSH LOGS".into(),
    ] {
        writes.push((safe.execute(&sql, &ResultSet::new(""), &CancellationToken::new()).await.is_err(), sql));
    }
    let read = run(safe.as_mut(), &format!("SELECT count() FROM {t}")).await;

    run(c, &format!("DROP FUNCTION {t}_f")).await;
    run(c, &format!("DROP VIEW {t}_v")).await;
    run(c, &format!("DROP TABLE {t}")).await;

    let of = |name: &str| meta[0].relations.iter().find(|r| r.name == name).unwrap();
    let rel = of(&t);
    assert_eq!((rel.kind, rel.description.as_deref()), (RelationKind::Table, Some("a table")));
    assert_eq!(rel.columns.iter().map(|c| (c.name.as_str(), c.data_type.as_str(), c.nullable)).collect::<Vec<_>>(), [
        ("id", "Int32", false), ("at", "DateTime", false), ("name", "Nullable(String)", true)
    ]);
    assert_eq!((rel.columns[0].description.as_deref(), rel.columns[2].default_value.as_deref()), (Some("the id"), Some("'x'")));
    assert!(rel.constraints.iter().any(|k| k.kind == ConstraintKind::Primary && k.columns == ["id"]), "{:?}", rel.constraints);
    assert_eq!(of(&format!("{t}_v")).kind, RelationKind::View);
    assert!(meta[0].functions.iter().any(|f| f.name == format!("{t}_f") && f.signature == "a, b"), "{:?}", meta[0].functions);
    assert!(indexes[0].primary && indexes[0].columns == ["id", "toDate(at)"], "{indexes:?}");
    assert!(indexes.iter().any(|i| i.name == "by_name" && i.columns == ["name"]), "{indexes:?}");
    assert!(table.contains("MergeTree") && view.contains("CREATE VIEW") && function.contains("a + b"), "{table}\n{view}\n{function}");
    assert!(plan.text.contains("ReadFromMergeTree"), "{}", plan.text);
    assert!(two.is_err());
    assert_eq!((row(&left, 0), row(&read, 0)), (vec!["1".to_string()], vec!["1".to_string()]));
    for (refused, sql) in writes {
        assert!(refused, "read-only ran {sql}");
    }
}

#[tokio::test]
async fn clickhouse_limits_and_cancel() {
    if !live_engine("clickhouse") {
        return;
    }
    let mut c = open(fixture(), "omni").await.unwrap();
    let c = c.as_mut();
    let limited = ResultSet::with_budget("", usize::MAX, 2500);
    let started = Instant::now();
    c.execute("SELECT number FROM numbers(100000000000)", &limited, &CancellationToken::new()).await.unwrap();
    assert_eq!((limited.row_count(), limited.state()), (2500, ResultState::Truncated));
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());

    let long = "SELECT count() FROM numbers(1000000000000) WHERE sipHash64(number) = 0";
    let cancel = CancellationToken::new();
    let t = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(700)).await;
        t.cancel();
    });
    let started = Instant::now();
    let r = c.execute(long, &ResultSet::new(long), &cancel).await;
    assert!(r.is_err() && started.elapsed() < Duration::from_millis(3700), "{r:?} after {:?}", started.elapsed());
    assert_eq!(row(&run(c, "SELECT 42").await, 0), ["42"]);
    assert!(started.elapsed() < Duration::from_secs(8), "the session is still busy: {:?}", started.elapsed());
    let running = run(c, "SELECT count() FROM system.processes WHERE query LIKE 'SELECT count() FROM numbers(1000000000000)%'").await;
    assert_eq!(row(&running, 0), ["0"], "the server still runs the cancelled query");
}
