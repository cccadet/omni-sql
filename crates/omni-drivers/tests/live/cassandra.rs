use super::*;
use omni_core::{ConstraintKind, DefinitionKind, RelationKind, ResultState};
use std::time::{Duration, Instant};

async fn open(config: ConnectionConfig) -> Box<dyn omni_core::Connection> {
    let label = config.type_label();
    omni_drivers::driver_for(config.dialect).unwrap().connect(&ConnectParams { config, password: None }).await.unwrap_or_else(|e| panic!("{label}: connect: {e:#}"))
}

async fn run(c: &mut dyn omni_core::Connection, cql: &str) -> ResultSet {
    let rs = ResultSet::new(cql);
    c.execute(cql, &rs, &CancellationToken::new()).await.unwrap_or_else(|e| panic!("{cql}: {e:#}"));
    rs
}

fn row(rs: &ResultSet, r: usize) -> Vec<String> {
    (0..rs.columns().len()).map(|c| rs.cell_text(r, c).unwrap_or_else(|| "NULL".into())).collect()
}

#[tokio::test]
async fn cassandra() {
    if !live_engine("cassandra") {
        return;
    }
    let config = config(Dialect::Cassandra, "127.0.0.1:9042", "");
    exercise_cql(config, "{'class': 'SimpleStrategy', 'replication_factor': 1}", false).await;
}

/// Behind a port mapping: the node announces its address in the container.
#[tokio::test]
async fn scylladb() {
    if !live_engine("scylladb") {
        return;
    }
    let mut config = config(Dialect::Cassandra, "127.0.0.1:9043", "");
    config.options.insert("product".into(), OptionValue::Text("scylladb".into()));
    exercise_cql(config, "{'class': 'NetworkTopologyStrategy', 'replication_factor': 1} AND tablets = {'enabled': false}", true).await;
}

async fn exercise_cql(config: ConnectionConfig, replication: &str, scylla: bool) {
    let mut c = open(config.clone()).await;
    let c = c.as_mut();
    c.ping().await.unwrap();
    let ks = format!("omni_{}", std::process::id());
    run(c, &format!("CREATE KEYSPACE {ks} WITH replication = {replication};")).await;
    run(c, &format!("USE {ks}")).await;
    run(c, "CREATE TYPE address (street text, number int)").await;
    run(
        c,
        "CREATE TABLE t (org int, id bigint, label text static, amount decimal, big varint, nothing text, day date, at timestamp, tm time, span duration, u uuid, \
         raw blob, ip inet, f float, yes boolean, tags set<text>, scores map<text, int>, home frozen<address>, pair tuple<int, text>, \
         PRIMARY KEY ((org), id)) WITH CLUSTERING ORDER BY (id DESC) AND comment = 'a table'",
    )
    .await;
    run(c, "CREATE INDEX by_day ON t (day)").await;
    let insert = run(
        c,
        "INSERT INTO t (org, id, label, amount, big, day, at, tm, span, u, raw, ip, f, yes, tags, scores, home, pair) VALUES (1, 9007199254740993, 'três ''x''', \
         12345678901234567890.12, -170141183460469231731687303715884105729, '2026-01-02', '2026-01-02 03:04:05.123+0000', '01:02:03.5', 1mo2d3h, \
         61f0c404-5cb3-11e7-907b-a6006ad3dba0, 0x00ff, '10.0.0.1', 0.1, true, {'b', 'a'}, {'k': 1}, {street: 'Rua', number: null}, (1, 'x')); -- end",
    )
    .await;
    assert_eq!(insert.rows_affected(), None, "CQL reports no count");

    let rs = run(
        c,
        "SELECT org, id, label, amount, big, nothing, day, at, tm, span, u, ip, f, yes, tags, scores, home, pair, raw FROM t",
    )
    .await;
    assert_eq!(row(&rs, 0)[..18], [
        "1", "9007199254740993", "três 'x'", "12345678901234567890.12", "-170141183460469231731687303715884105729", "NULL", "2026-01-02", "2026-01-02 03:04:05.123+0000",
        "01:02:03.5", "1mo2d3h", "61f0c404-5cb3-11e7-907b-a6006ad3dba0", "10.0.0.1", "0.1", "true", r#"["a","b"]"#, r#"{"k":1}"#,
        r#"{"street":"Rua","number":null}"#, r#"[1,"x"]"#
    ]);
    assert_eq!(rs.cell_value(0, 18), omni_core::result::CellValue::Bytes(vec![0, 255]));
    assert_eq!(rs.columns()[15].data_type, "map<text, int>");
    let empty = run(c, "SELECT id FROM t WHERE org = 7").await;
    assert_eq!((empty.columns().len(), empty.row_count()), (1, 0));

    let e = c.execute("SELECT * FROM no_such_table_xyz", &ResultSet::new(""), &CancellationToken::new()).await.unwrap_err();
    assert!(e.to_string().to_lowercase().contains("no_such_table_xyz") || e.to_string().contains("unconfigured table"), "{e:#}");
    assert!(!e.to_string().contains("Error message:"), "{e:#}");
    c.ping().await.unwrap();

    // Several pages, and the row limit.
    for from in (0..5000).step_by(250) {
        let rows: String = (from..from + 250).map(|i| format!("INSERT INTO t (org, id) VALUES (2, {i}); ")).collect();
        run(c, &format!("BEGIN UNLOGGED BATCH {rows} APPLY BATCH")).await;
    }
    let all = run(c, "SELECT id FROM t WHERE org = 2").await;
    assert_eq!((all.row_count(), all.cell_text(0, 0).as_deref(), all.cell_text(4999, 0).as_deref()), (5000, Some("4999"), Some("0")));
    let limited = ResultSet::with_budget("", usize::MAX, 1500);
    c.execute("SELECT id FROM t WHERE org = 2", &limited, &CancellationToken::new()).await.unwrap();
    assert_eq!((limited.row_count(), limited.state()), (1500, ResultState::Truncated));

    // A page of every row, over and over, until the token fires.
    let cancel = CancellationToken::new();
    let t = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(500)).await;
        t.cancel();
    });
    let started = Instant::now();
    let r = loop {
        let r = c.execute("SELECT * FROM t WHERE yes = false ALLOW FILTERING", &ResultSet::new(""), &cancel).await;
        if r.is_err() || started.elapsed() > Duration::from_secs(10) {
            break r;
        }
    };
    assert!(r.unwrap_err().to_string().contains("cancelled") && started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());
    c.ping().await.unwrap();

    let schemas = c.list_schemas().await.unwrap();
    let meta = c.introspect(std::slice::from_ref(&ks)).await.unwrap();
    let indexes = c.indexes(&ks, "t").await.unwrap();
    let table = c.definition(DefinitionKind::Table, &ks, "t").await.unwrap();
    let plan = c.explain("SELECT * FROM t").await;

    // The keyspace of the address, and a connection that only reads.
    let mut safe = config;
    safe.endpoint = format!("{}/{ks}", safe.endpoint);
    safe.options.insert("readOnly".into(), OptionValue::Bool(true));
    let mut safe = open(safe).await;
    let mut writes = vec![];
    for cql in ["INSERT INTO t (org, id) VALUES (3, 3)", "TRUNCATE t", "SELECT id FROM t; TRUNCATE t", "-- SELECT\nTRUNCATE t"] {
        writes.push((cql, safe.execute(cql, &ResultSet::new(""), &CancellationToken::new()).await));
    }
    let left = run(safe.as_mut(), "SELECT count(*) FROM t").await;
    drop(safe);

    run(c, &format!("DROP KEYSPACE {ks}")).await;

    assert!(schemas.contains(&ks) && !schemas.iter().any(|s| s.starts_with("system")), "{schemas:?}");
    assert_eq!(meta[0].relations.iter().map(|r| (r.name.as_str(), r.kind)).collect::<Vec<_>>(), [("t", RelationKind::Table)], "scylla={scylla}: index views are hidden");
    let t = &meta[0].relations[0];
    assert_eq!(t.description.as_deref(), Some("a table"));
    assert_eq!(t.columns[..3].iter().map(|c| (c.name.as_str(), c.data_type.as_str(), c.nullable, c.is_primary_key)).collect::<Vec<_>>(), [
        ("org", "int", false, true), ("id", "bigint", false, true), ("label", "text", true, false)
    ]);
    let home = t.columns.iter().find(|c| c.name == "home").unwrap();
    assert_eq!(home.fields.iter().map(|f| (f.name.as_str(), f.data_type.as_str())).collect::<Vec<_>>(), [("street", "text"), ("number", "int")]);
    assert!(t.constraints.iter().any(|k| k.kind == ConstraintKind::Primary && k.columns == ["org", "id"]));
    assert!(indexes[0].primary && indexes[0].columns == ["org", "id"], "{indexes:?}");
    assert!(indexes.iter().any(|i| i.name == "by_day" && i.columns == ["day"]), "{indexes:?}");
    assert!(table.contains("CREATE TABLE") && table.contains("CLUSTERING ORDER BY"), "{table}");
    assert!(plan.unwrap_err().to_string().contains("EXPLAIN"));
    for (cql, r) in writes {
        assert!(r.unwrap_err().to_string().contains("read-only"), "{cql}");
    }
    assert_eq!(row(&left, 0), ["5001"]);
}
