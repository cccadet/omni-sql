//! Local analysis through the engine against the docker/test-dbs fixtures:
//! a PostgreSQL result copied into DuckDB, the DuckDB connection, an S3
//! connection over the fixture buckets joined with PostgreSQL rows (copied
//! and linked), and MongoDB's SQL mode.
//! Opt-in: `OMNI_SQL_LIVE=1 cargo test -p omni-engine --test live_analysis`
//! (S3 needs the MinIO or Moto fixture and its loader; MongoDB SQL mode
//! downloads DuckDB's community mongo extension).

use std::sync::Arc;
use std::time::{Duration, Instant};

use omni_core::{ConnectionConfig, Dialect, OptionValue, ResultSet, ResultState};
use omni_engine::omni_store::Store;
use omni_engine::{Engine, Run};

fn live() -> bool {
    std::env::var("OMNI_SQL_LIVE").is_ok_and(|v| v == "1")
}

fn wait(run: Run, what: &str) -> ResultSet {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let results = run.results.lock().clone();
        if let Some(rs) = results.last().filter(|r| r.state().is_finished()) {
            if let ResultState::Failed(m) = rs.state() {
                panic!("{what}: {m}");
            }
            return rs.clone();
        }
        assert!(Instant::now() < deadline, "{what} did not finish");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn query(engine: &Engine, conn: &str, sql: &str) -> ResultSet {
    wait(engine.run(conn, "live-analysis", sql, Arc::new(|| {})), sql)
}

fn texts(rs: &ResultSet) -> Vec<Vec<String>> {
    (0..rs.row_count()).map(|r| (0..rs.columns().len()).map(|c| rs.cell_text(r, c).unwrap_or_default()).collect()).collect()
}

fn block<T>(rx: futures::channel::oneshot::Receiver<anyhow::Result<T>>) -> T {
    futures::executor::block_on(rx).unwrap().unwrap_or_else(|e| panic!("{e:#}"))
}

fn save(engine: &Engine, dialect: Dialect, endpoint: &str, user: &str, password: &str) -> String {
    let mut c = ConnectionConfig::new(dialect);
    c.endpoint = endpoint.into();
    c.user = user.into();
    c.label = format!("live {}", dialect.label());
    if dialect == Dialect::S3 {
        c.options.insert("buckets".into(), OptionValue::Text(r#"["s3://omni-test","s3://omni-extra"]"#.into()));
        c.options.insert("region".into(), OptionValue::Text("us-east-1".into()));
        c.options.insert("endpoint".into(), OptionValue::Text("http://127.0.0.1:9000".into()));
    }
    let id = c.id.clone();
    engine.save_connection(c, (!password.is_empty()).then(|| password.to_string())).unwrap();
    id
}

#[test]
fn analysis_through_the_engine() {
    if !live() {
        return;
    }
    let scratch = std::env::temp_dir().join(format!("omni-live-analysis-{}", std::process::id()));
    std::fs::create_dir_all(&scratch).unwrap();
    // Tests only: a throwaway keyring file and local.duckdb, nothing of the user's.
    unsafe {
        std::env::set_var("OMNI_SQL_DEV_KEYRING_FILE", scratch.join("keyring.json"));
        std::env::set_var("OMNI_SQL_ANALYSIS_DB", scratch.join("local.duckdb"));
        std::env::set_var("OMNI_SQL_LEGACY_ANALYSIS_DB", scratch.join("no-legacy.duckdb"));
    }
    let engine = Engine::with_store(Store::open_in_memory().unwrap()).unwrap();
    let pg = save(&engine, Dialect::Postgres, "127.0.0.1:5432/omni_test", "omni", "omni");
    let local = save(&engine, Dialect::DuckDb, "local.duckdb", "", "");

    // A PostgreSQL result becomes a DuckDB table. Postgres reports `numeric` without
    // precision, so the exact text is kept (as the previous app did) and cast here.
    let rs = query(&engine, &pg, "select n, 'nome ' || n as label, (n * 1.25)::numeric(12,2) as amount from generate_series(1, 2500) n");
    let dataset = block(engine.import_result(&pg, &rs, "pg numbers"));
    assert_eq!(dataset.row_count, 2500);
    let rs = query(&engine, &local, &format!("SELECT count(*), sum(amount::DECIMAL(12,2))::VARCHAR, max(label) FROM \"{}\"", dataset.relation_name));
    assert_eq!(texts(&rs), [["2500", "3907812.50", "nome 999"]]);
    block(engine.refresh_metadata(&local));
    let tables: Vec<String> = engine.catalog(&local).schemas.iter().flat_map(|s| s.relations.iter().map(|r| r.name.clone())).collect();
    assert!(tables.contains(&dataset.relation_name), "{tables:?}");
    // Writes are refused: the DuckDB connection reads datasets only.
    let failed = engine.run(&local, "live-analysis", &format!("DELETE FROM \"{}\"", dataset.relation_name), Arc::new(|| {}));
    let deadline = Instant::now() + Duration::from_secs(30);
    while !failed.results.lock().last().is_some_and(|r| r.state().is_finished()) {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(matches!(failed.results.lock().last().unwrap().state(), ResultState::Failed(_)));
    assert!(block(engine.drop_dataset(&dataset.relation_name)));

    // An MCP import streams every row, and the server refuses a write hidden in a SELECT.
    let run = |sql: &str| block(engine.run_bounded(&pg, sql, 10, false, Default::default()));
    run("drop sequence if exists omni_import_seq");
    run("create sequence omni_import_seq");
    let imported = block(engine.import_query(&pg, "select n from generate_series(1, 12000) n", "pg import", Default::default()));
    assert_eq!(imported.row_count, 12_000);
    assert_eq!(block(engine.dataset_sample(&imported.relation_name, 5)).rows.len(), 5);
    let refused = futures::executor::block_on(engine.import_query(&pg, "select nextval('omni_import_seq')", "write", Default::default())).unwrap();
    assert!(refused.unwrap_err().to_string().contains("read-only"));
    run("drop sequence omni_import_seq");
    assert!(block(engine.drop_dataset(&imported.relation_name)));

    // JSON with lists and nested documents.
    let json = scratch.join("nested.json");
    std::fs::write(&json, "{\"a\":1,\"l\":[1,2],\"d\":[{\"x\":[\"é\"]}]}\n{\"a\":2,\"l\":[],\"d\":null}\n").unwrap();
    let dataset = block(engine.import_file(json, "nested", Default::default(), Default::default()));
    let rs = query(&engine, &local, &format!("SELECT a, len(l), l[2]::VARCHAR, d[1].x[1] FROM \"{}\" ORDER BY a", dataset.relation_name));
    assert_eq!(texts(&rs), [["1", "2", "2", "é"], ["2", "0", "", ""]]);
    assert!(block(engine.drop_dataset(&dataset.relation_name)));

    // S3: the fixture's tables, a query on one, and joins with PostgreSQL rows.
    let s3 = save(&engine, Dialect::S3, "s3://omni-test", "omni_test", "omni_test_secret");
    block(engine.refresh_metadata(&s3));
    let catalog = engine.catalog(&s3);
    let names: Vec<String> = catalog.schemas.iter().flat_map(|s| s.relations.iter().map(|r| format!("{}.{}", s.name, r.name))).collect();
    for expected in ["omni-test.orders.csv", "omni-test.orders.parquet", "omni-extra.customers.csv"] {
        assert!(names.iter().any(|n| n == expected), "{expected} missing from {names:?}");
    }
    let rs = query(&engine, &s3, "SELECT id, amount FROM \"omni-test\".\"orders.parquet\" ORDER BY id");
    assert_eq!(texts(&rs), [["1", "10"], ["2", "20"], ["3", "30"]]);
    let names_sql = "select n as id, 'cliente ' || n as name from generate_series(1, 2) n";
    block(engine.add_join_table(&pg, names_sql, "pg_names", false));
    let rs = query(&engine, &s3, "SELECT o.id, n.name FROM \"orders.csv\" o JOIN local.pg_names n ON n.id = o.id ORDER BY o.id");
    assert_eq!(texts(&rs), [["1", "cliente 1"], ["2", "cliente 2"]]);
    let linked = block(engine.add_join_table(&pg, names_sql, "pg_linked", true));
    assert!(linked.linked);
    let rs = query(&engine, &s3, "SELECT o.amount, l.name FROM \"orders.csv\" o JOIN local.pg_linked l ON l.id = o.id WHERE o.id = 2");
    assert_eq!(texts(&rs), [["20", "cliente 2"]]);
    assert!(rs.messages().iter().any(|m| m.contains("pg_linked") && m.contains("read from its connection")), "{:?}", rs.messages());

    // MongoDB SQL mode: DuckDB reads the collection, read-only.
    let mongo = save(&engine, Dialect::MongoDb, "mongodb://127.0.0.1:27017/?authSource=admin", "omni_root", "omni_root");
    query(&engine, &mongo, r#"{"database": "omni_test", "collection": "analysis_items", "operation": "deleteMany", "filter": {}}"#);
    for (name, tags) in [("first", r#"["123", "456"]"#), ("second", r#"["789"]"#)] {
        query(
            &engine,
            &mongo,
            &format!(r#"{{"database": "omni_test", "collection": "analysis_items", "operation": "insertOne", "document": {{"name": "{name}", "tags": {tags}}}}}"#),
        );
    }
    let rs = wait(
        engine.run_mongo_sql(&mongo, "SELECT name FROM omni_test.analysis_items WHERE list_contains(tags, '456') ORDER BY name", Arc::new(|| {})),
        "mongo sql",
    );
    assert_eq!(texts(&rs), [["first"]]);
    // Decimal128 inside lists, optional fields and nested documents.
    query(&engine, &mongo, r#"{"database": "omni_test", "collection": "analysis_decimals", "operation": "deleteMany", "filter": {}}"#);
    for document in [
        r#"{"_id": 1, "buyer": {"home": {"city": "Recife"}}, "buyer_id": 7, "items": [{"price": {"$numberDecimal": "29.99"}, "note": "x"}, {"price": {"$numberDecimal": "0.01"}}], "rates": [{"$numberDecimal": "1.5"}]}"#,
        r#"{"_id": 2, "buyer_id": 8, "items": [], "rates": null}"#,
    ] {
        query(&engine, &mongo, &format!(r#"{{"database": "omni_test", "collection": "analysis_decimals", "operation": "insertOne", "document": {document}}}"#));
    }
    let sql = "WITH d AS (SELECT * FROM omni_test.analysis_decimals WHERE _id = 1) SELECT buyer_id, buyer_home_city, list_sum([i.price FOR i IN items])::DECIMAL(9, 2)::VARCHAR, items[2].note, rates[1]::VARCHAR FROM d";
    let rs = wait(engine.run_mongo_sql(&mongo, sql, Arc::new(|| {})), "mongo decimals");
    assert_eq!(texts(&rs), [["7", "Recife", "30.00", "", "1.5"]]);
    let rs = wait(engine.run_mongo_sql(&mongo, "SELECT count(*) FROM omni_test.analysis_decimals", Arc::new(|| {})), "mongo count");
    assert_eq!(texts(&rs), [["2"]]);
    let plan = block(engine.explain_mongo_sql(&mongo, "SELECT name FROM omni_test.analysis_items ORDER BY name"));
    assert!(!plan.text.trim().is_empty());
    let refused = engine.run_mongo_sql(&mongo, "DELETE FROM omni_test.analysis_items", Arc::new(|| {}));
    let deadline = Instant::now() + Duration::from_secs(30);
    while !refused.results.lock().last().is_some_and(|r| r.state().is_finished()) {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(matches!(refused.results.lock().last().unwrap().state(), ResultState::Failed(_)));
    drop(engine);
    let _ = std::fs::remove_dir_all(scratch);
}
