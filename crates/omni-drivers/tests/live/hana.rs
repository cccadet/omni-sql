use super::*;

const ENDPOINT: &str = "127.0.0.1:39041";
const PASSWORD: &str = "Omni2024Test";

async fn connect(read_only: bool) -> Box<dyn omni_core::Connection> {
    let mut config = config(Dialect::Hana, ENDPOINT, "SYSTEM");
    config.options.insert("readOnly".into(), OptionValue::Bool(read_only));
    omni_drivers::driver_for(Dialect::Hana).unwrap().connect(&ConnectParams { config, password: Some(PASSWORD.into()) }).await.expect("connect")
}

async fn run(c: &mut Box<dyn omni_core::Connection>, sql: &str) -> ResultSet {
    let rs = ResultSet::new(sql);
    c.execute(sql, &rs, &CancellationToken::new()).await.unwrap_or_else(|e| panic!("{sql}: {e:#}"));
    rs
}

async fn fails(c: &mut Box<dyn omni_core::Connection>, sql: &str) -> String {
    format!("{:#}", c.execute(sql, &ResultSet::new(sql), &CancellationToken::new()).await.expect_err(sql))
}

#[tokio::test]
async fn hana_queries() {
    if !live_engine("hana") {
        return;
    }
    let mut c = connect(false).await;
    c.ping().await.unwrap();
    let rs = run(
        &mut c,
        "SELECT CAST(7 AS INTEGER) N, CAST(12345678901234.50 AS DECIMAL(20,2)) D, N'três 日本' S, CAST(NULL AS NVARCHAR(5)) NOTHING, \
         TO_TIMESTAMP('2024-02-29 13:14:15.1230000') TS, TO_DATE('2024-02-29') DT, TO_TIME('13:14:15') TM, TRUE B, X'00FF' X, \
         TO_NCLOB(N'texto longo ção') L, CAST(0.5 AS DOUBLE) F FROM DUMMY",
    )
    .await;
    let row: Vec<Option<String>> = (0..8).map(|i| rs.cell_text(0, i)).collect();
    let expected = [Some("7"), Some("12345678901234.50"), Some("três 日本"), None, Some("2024-02-29 13:14:15.123"), Some("2024-02-29"), Some("13:14:15"), Some("true")];
    assert_eq!(row.iter().map(Option::as_deref).collect::<Vec<_>>(), expected);
    assert_eq!(rs.cell_text(0, 9).as_deref(), Some("texto longo ção"));
    assert_eq!(rs.cell_text(0, 10).as_deref(), Some("0.5"));
    let types: Vec<String> = rs.columns().into_iter().map(|c| c.data_type).collect();
    assert_eq!((types[0].as_str(), types[1].as_str(), types[4].as_str(), types[5].as_str()), ("INTEGER", "DECIMAL(20,2)", "TIMESTAMP", "DATE"));

    let e = fails(&mut c, "SELECT * FROM NO_SUCH_TABLE_XYZ").await;
    assert!(e.contains("NO_SUCH_TABLE_XYZ"), "{e}");
    c.ping().await.expect("usable after an error");

    // Several fetches, then a result that stops at its limit.
    let many = run(&mut c, "SELECT GENERATED_PERIOD_START FROM SERIES_GENERATE_INTEGER(1, 0, 10000)").await;
    assert_eq!(many.row_count(), 10000);
    let limited = ResultSet::with_budget("", usize::MAX, 10);
    c.execute("SELECT GENERATED_PERIOD_START FROM SERIES_GENERATE_INTEGER(1, 0, 1000000)", &limited, &CancellationToken::new()).await.unwrap();
    assert_eq!((limited.row_count(), limited.state()), (10, omni_core::ResultState::Truncated));
    c.ping().await.expect("usable after a limit");
}

#[tokio::test]
async fn hana_catalog_and_transactions() {
    if !live_engine("hana") {
        return;
    }
    let mut c = connect(false).await;
    let schema = format!("OMNI_{}", std::process::id());
    run(&mut c, &format!("CREATE SCHEMA {schema}")).await;
    run(&mut c, &format!("CREATE COLUMN TABLE {schema}.PARENT (ID INTEGER PRIMARY KEY, NAME NVARCHAR(40) DEFAULT 'x' NOT NULL COMMENT 'the name')")).await;
    run(
        &mut c,
        &format!(
            "CREATE COLUMN TABLE {schema}.CHILD (A INTEGER, B INTEGER, PARENT_ID INTEGER, AMOUNT DECIMAL(12,3), PRIMARY KEY (A, B), \
             CONSTRAINT CHILD_FK FOREIGN KEY (PARENT_ID) REFERENCES {schema}.PARENT (ID))"
        ),
    )
    .await;
    run(&mut c, &format!("CREATE INDEX {schema}.CHILD_I ON {schema}.CHILD (AMOUNT, B)")).await;
    run(&mut c, &format!("CREATE TABLE {schema}.COPIED AS (SELECT 1 AS N FROM DUMMY)")).await;
    run(&mut c, &format!("DROP TABLE {schema}.COPIED")).await;
    run(&mut c, &format!("CREATE VIEW {schema}.V AS SELECT ID, NAME FROM {schema}.PARENT")).await;
    run(&mut c, &format!("CREATE FUNCTION {schema}.TWICE (N INTEGER) RETURNS R INTEGER LANGUAGE SQLSCRIPT AS BEGIN R := :N * 2; END")).await;
    assert_eq!(run(&mut c, &format!("INSERT INTO {schema}.PARENT VALUES (1, 'um')")).await.rows_affected(), Some(1));

    assert!(c.list_schemas().await.unwrap().contains(&schema));
    let meta = c.introspect(std::slice::from_ref(&schema)).await.unwrap();
    assert_eq!(meta.len(), 1);
    let relation = |name: &str| meta[0].relations.iter().find(|r| r.name == name).unwrap_or_else(|| panic!("{name}"));
    assert_eq!(relation("CHILD").primary_key(), ["A", "B"]);
    let parent = relation("CHILD").columns.iter().find(|c| c.name == "PARENT_ID").and_then(|c| c.foreign_key_to.clone()).expect("foreign key");
    assert_eq!((parent.table.as_str(), parent.column.as_str()), ("PARENT", "ID"));
    let name = &relation("PARENT").columns[1];
    assert_eq!((name.data_type.as_str(), name.nullable, name.description.as_deref()), ("NVARCHAR(40)", false, Some("the name")));
    assert!(name.default_value.as_deref().is_some_and(|d| d.contains('x')));
    assert_eq!(relation("CHILD").columns[3].data_type, "DECIMAL(12,3)");
    assert_eq!((relation("V").kind, relation("V").columns.len()), (omni_core::RelationKind::View, 2));
    let twice = meta[0].functions.iter().find(|f| f.name == "TWICE").expect("function");
    assert_eq!((twice.signature.as_str(), twice.return_type.as_deref()), ("(N INTEGER)", Some("INTEGER")));

    let indexes = c.indexes(&schema, "CHILD").await.unwrap();
    assert!(indexes.iter().any(|i| i.primary && i.unique && i.columns == ["A", "B"]), "{indexes:?}");
    assert!(indexes.iter().any(|i| i.name == "CHILD_I" && !i.unique && i.columns == ["AMOUNT", "B"]), "{indexes:?}");

    use omni_core::DefinitionKind::{Function, Table, View};
    for (kind, object) in [(Table, "PARENT"), (View, "V"), (Function, "TWICE")] {
        let text = c.definition(kind, &schema, object).await.unwrap().to_uppercase();
        assert!(text.contains("CREATE") && text.contains(object), "{text}");
    }

    let count = format!("SELECT COUNT(*) FROM {schema}.PARENT");
    let plan = c.explain(&format!("DELETE FROM {schema}.PARENT")).await.unwrap();
    assert!(!plan.text.is_empty());
    assert!(c.explain(&format!("{count}; DELETE FROM {schema}.PARENT")).await.is_err());
    assert_eq!(run(&mut c, &count).await.cell_text(0, 0).as_deref(), Some("1"), "explain ran the statement");

    run(&mut c, "BEGIN").await;
    run(&mut c, &format!("INSERT INTO {schema}.PARENT VALUES (2, 'dois')")).await;
    // A plan has its own session, so the transaction is still there.
    c.explain(&count).await.unwrap();
    assert_eq!(run(&mut c, &count).await.cell_text(0, 0).as_deref(), Some("2"));
    run(&mut c, "ROLLBACK").await;
    assert_eq!(run(&mut c, &count).await.cell_text(0, 0).as_deref(), Some("1"));
    run(&mut c, "BEGIN").await;
    run(&mut c, &format!("INSERT INTO {schema}.PARENT VALUES (3, 'três')")).await;
    run(&mut c, "COMMIT").await;
    assert_eq!(run(&mut c, &count).await.cell_text(0, 0).as_deref(), Some("2"));

    // Read-only: refused by the driver, and by the server for what a check would miss.
    let mut reader = connect(true).await;
    for sql in [format!("INSERT INTO {schema}.PARENT VALUES (9, 'x')"), "SET TRANSACTION READ WRITE".into(), format!("{count}; DROP TABLE {schema}.CHILD")] {
        assert!(fails(&mut reader, &sql).await.contains("read-only"));
    }
    assert_eq!(run(&mut reader, &count).await.cell_text(0, 0).as_deref(), Some("2"));
    reader.explain(&count).await.expect("plan of a read-only connection");
    assert!(fails(&mut reader, &format!("DELETE FROM {schema}.PARENT")).await.contains("read-only"));

    run(&mut c, &format!("DROP SCHEMA {schema} CASCADE")).await;
}

#[tokio::test]
async fn hana_cancel() {
    if !live_engine("hana") {
        return;
    }
    let mut c = connect(false).await;
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    let fired = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        trigger.cancel();
        std::time::Instant::now()
    });
    let long = "SELECT SUM(SQRT(A.GENERATED_PERIOD_START + B.GENERATED_PERIOD_START)) FROM SERIES_GENERATE_INTEGER(1, 0, 1000000) A, \
                SERIES_GENERATE_INTEGER(1, 0, 1000000) B";
    let e = c.execute(long, &ResultSet::new(long), &cancel).await.expect_err("cancelled");
    let waited = fired.await.unwrap().elapsed();
    assert!(format!("{e:#}").contains("cancelled"), "{e:#}");
    assert!(waited < std::time::Duration::from_secs(3), "{waited:?}");
    assert_eq!(run(&mut c, "SELECT 42 FROM DUMMY").await.cell_text(0, 0).as_deref(), Some("42"), "the session answers its own statement");
}

#[tokio::test]
async fn hana_wrong_password() {
    if !live_engine("hana") {
        return;
    }
    let driver = omni_drivers::driver_for(Dialect::Hana).unwrap();
    // A user that does not exist: failed logins of SYSTEM would lock it.
    let params = ConnectParams { config: config(Dialect::Hana, ENDPOINT, "OMNI_NOBODY"), password: Some("Wrong-pass1".into()) };
    let e = format!("{:#}", driver.connect(&params).await.err().expect("login fails"));
    assert!(e.contains("authentication failed") && !e.contains("Wrong-pass1"), "{e}");
}
