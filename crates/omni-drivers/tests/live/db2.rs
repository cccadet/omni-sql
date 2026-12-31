use super::*;

const PASSWORD: &str = "omni2024";

fn db2_config(read_only: bool) -> ConnectionConfig {
    let jar = std::env::var("OMNI_SQL_TEST_DB2_JAR").expect("set OMNI_SQL_TEST_DB2_JAR to the path of IBM's jcc .jar (com.ibm.db2:jcc)");
    let mut config = config(Dialect::Db2, "127.0.0.1:50000/OMNI", "db2inst1");
    config.options.insert("driverJar".into(), OptionValue::Text(jar));
    config.options.insert("readOnly".into(), OptionValue::Bool(read_only));
    config
}

async fn connect(read_only: bool) -> Box<dyn omni_core::Connection> {
    let params = ConnectParams { config: db2_config(read_only), password: Some(PASSWORD.into()) };
    omni_drivers::driver_for(Dialect::Db2).unwrap().connect(&params).await.expect("connect")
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
async fn db2_queries() {
    if !live_engine("db2") {
        return;
    }
    let mut c = connect(false).await;
    c.ping().await.unwrap();
    let rs = run(
        &mut c,
        "SELECT 7 N, CAST(12345678901234.50 AS DECIMAL(20,2)) D, 'três 日本' S, CAST(NULL AS VARCHAR(5)) NOTHING, \
         TIMESTAMP('2024-02-29-13.14.15.123000') TS, DATE('2024-02-29') DT, TIME('13.14.15') TM, TRUE B, \
         CAST(X'00FF' AS VARBINARY(4)) X, XMLPARSE(DOCUMENT '<a>1</a>') DOC, CAST(1.10 AS DECFLOAT(34)) F, CAST('ção' AS CLOB(100)) L \
         FROM SYSIBM.SYSDUMMY1",
    )
    .await;
    let row: Vec<Option<String>> = (0..8).map(|i| rs.cell_text(0, i)).collect();
    let expected = [Some("7"), Some("12345678901234.50"), Some("três 日本"), None, Some("2024-02-29 13:14:15.123"), Some("2024-02-29"), Some("13:14:15"), Some("true")];
    assert_eq!(row.iter().map(Option::as_deref).collect::<Vec<_>>(), expected);
    assert!(rs.cell_text(0, 9).unwrap().contains("<a>1</a>"));
    assert_eq!(rs.cell_text(0, 10).as_deref(), Some("1.10"));
    assert_eq!(rs.cell_text(0, 11).as_deref(), Some("ção"));
    assert_eq!(rs.columns()[1].data_type, "DECIMAL(20,2)");

    let e = fails(&mut c, "SELECT * FROM NO_SUCH_TABLE_XYZ").await;
    assert!(e.contains("NO_SUCH_TABLE_XYZ") && e.contains("undefined name"), "the server's own message: {e}");
    c.ping().await.expect("usable after an error");

    let series = "WITH N (I) AS (VALUES 1 UNION ALL SELECT I + 1 FROM N WHERE I < 5000) SELECT I FROM N";
    assert_eq!(run(&mut c, series).await.row_count(), 5000);
    let limited = ResultSet::with_budget("", usize::MAX, 10);
    c.execute("SELECT A.COLNAME FROM SYSCAT.COLUMNS A, SYSCAT.COLUMNS B", &limited, &CancellationToken::new()).await.unwrap();
    assert_eq!((limited.row_count(), limited.state()), (10, omni_core::ResultState::Truncated));
    c.ping().await.expect("usable after a limit");
}

#[tokio::test]
async fn db2_catalog_and_transactions() {
    if !live_engine("db2") {
        return;
    }
    let mut c = connect(false).await;
    let schema = format!("OMNI{}", std::process::id());
    run(&mut c, &format!("CREATE SCHEMA {schema}")).await;
    run(&mut c, &format!("CREATE TABLE {schema}.PARENT (ID INTEGER NOT NULL PRIMARY KEY, NAME VARCHAR(40) NOT NULL DEFAULT 'x')")).await;
    run(&mut c, &format!("COMMENT ON COLUMN {schema}.PARENT.NAME IS 'the name'")).await;
    run(
        &mut c,
        &format!(
            "CREATE TABLE {schema}.CHILD (A INTEGER NOT NULL, B INTEGER NOT NULL GENERATED ALWAYS AS IDENTITY, PARENT_ID INTEGER, AMOUNT DECIMAL(12,3), \
             CONSTRAINT CHILD_PK PRIMARY KEY (A, B), CONSTRAINT CHILD_FK FOREIGN KEY (PARENT_ID) REFERENCES {schema}.PARENT (ID) ON DELETE CASCADE, \
             CONSTRAINT CHILD_CK CHECK (AMOUNT > 0))"
        ),
    )
    .await;
    run(&mut c, &format!("CREATE INDEX {schema}.CHILD_I ON {schema}.CHILD (AMOUNT, B)")).await;
    run(&mut c, &format!("CREATE VIEW {schema}.V AS SELECT ID, NAME FROM {schema}.PARENT")).await;
    run(&mut c, &format!("CREATE ALIAS {schema}.ALSO FOR {schema}.PARENT")).await;
    run(&mut c, &format!("CREATE FUNCTION {schema}.TWICE (N INTEGER) RETURNS INTEGER LANGUAGE SQL RETURN N * 2")).await;
    assert_eq!(run(&mut c, &format!("INSERT INTO {schema}.PARENT VALUES (1, 'um')")).await.rows_affected(), Some(1));

    assert!(c.list_schemas().await.unwrap().contains(&schema));
    let meta = c.introspect(std::slice::from_ref(&schema)).await.unwrap();
    assert_eq!(meta.len(), 1);
    let relation = |name: &str| meta[0].relations.iter().find(|r| r.name == name).unwrap_or_else(|| panic!("{name}"));
    assert_eq!(relation("CHILD").primary_key(), ["A", "B"]);
    let parent = relation("CHILD").columns.iter().find(|c| c.name == "PARENT_ID").and_then(|c| c.foreign_key_to.clone()).expect("foreign key");
    assert_eq!((parent.table.as_str(), parent.column.as_str()), ("PARENT", "ID"));
    let name = &relation("PARENT").columns[1];
    let name = (name.data_type.as_str(), name.nullable, name.description.as_deref(), name.default_value.as_deref());
    assert_eq!(name, ("VARCHAR(40)", false, Some("the name"), Some("'x'")));
    assert_eq!((relation("V").kind, relation("V").columns.len()), (omni_core::RelationKind::View, 2));
    assert_eq!(relation("ALSO").columns.len(), 2, "an alias shows the columns of its table");
    let twice = meta[0].functions.iter().find(|f| f.name == "TWICE").expect("function");
    assert_eq!((twice.signature.as_str(), twice.return_type.as_deref()), ("(N INTEGER)", Some("INTEGER")));

    let indexes = c.indexes(&schema, "CHILD").await.unwrap();
    assert!(indexes.iter().any(|i| i.primary && i.unique && i.columns == ["A", "B"]), "{indexes:?}");
    assert!(indexes.iter().any(|i| i.name == "CHILD_I" && !i.unique && i.columns == ["AMOUNT", "B"]), "{indexes:?}");

    use omni_core::DefinitionKind::{Function, Table, View};
    for (kind, object) in [(View, "V"), (Function, "TWICE")] {
        let text = c.definition(kind, &schema, object).await.unwrap();
        assert!(text.starts_with("CREATE") && text.contains(object), "{text}");
    }
    // The table's text is ours: it has to run.
    let ddl = c.definition(Table, &schema, "CHILD").await.unwrap();
    for expected in ["AS IDENTITY", "ON DELETE CASCADE", "CHILD_CK", "CHILD_I"] {
        assert!(ddl.contains(expected), "{expected}: {ddl}");
    }
    run(&mut c, &format!("DROP TABLE {schema}.CHILD")).await;
    for statement in ddl.split(";\n\n") {
        run(&mut c, statement).await;
    }

    let count = format!("SELECT COUNT(*) FROM {schema}.PARENT");
    // The explain tables are created once per database, by the user.
    if let Err(e) = c.explain(&count).await {
        let e = format!("{e:#}");
        assert!(e.contains("SYSINSTALLOBJECTS"), "{e}");
        run(&mut c, &e[e.find("CALL ").unwrap()..]).await;
    }
    let plan = c.explain(&format!("DELETE FROM {schema}.PARENT")).await.unwrap();
    assert!(plan.text.starts_with("RETURN") && plan.text.contains("PARENT"), "{}", plan.text);
    assert!(c.explain(&format!("{count}; DELETE FROM {schema}.PARENT")).await.is_err());
    assert_eq!(run(&mut c, &count).await.cell_text(0, 0).as_deref(), Some("1"), "explain ran the statement");

    run(&mut c, "BEGIN").await;
    run(&mut c, &format!("INSERT INTO {schema}.PARENT VALUES (2, 'dois')")).await;
    assert_eq!(run(&mut c, &count).await.cell_text(0, 0).as_deref(), Some("2"));
    run(&mut c, "ROLLBACK").await;
    assert_eq!(run(&mut c, &count).await.cell_text(0, 0).as_deref(), Some("1"));
    run(&mut c, "BEGIN").await;
    run(&mut c, &format!("INSERT INTO {schema}.PARENT VALUES (3, 'três')")).await;
    run(&mut c, "COMMIT").await;
    assert_eq!(run(&mut c, &count).await.cell_text(0, 0).as_deref(), Some("2"));

    let mut reader = connect(true).await;
    for sql in [
        format!("INSERT INTO {schema}.PARENT VALUES (9, 'x')"),
        format!("SELECT * FROM FINAL TABLE (INSERT INTO {schema}.PARENT VALUES (9, 'x'))"),
        format!("{count}; DROP TABLE {schema}.CHILD"),
    ] {
        assert!(fails(&mut reader, &sql).await.contains("read-only"));
    }
    assert_eq!(run(&mut reader, &count).await.cell_text(0, 0).as_deref(), Some("2"));
    reader.explain(&count).await.expect("plan of a read-only connection");

    drop(reader);
    for object in ["VIEW V", "ALIAS ALSO", "FUNCTION TWICE", "TABLE CHILD", "TABLE PARENT"] {
        let (kind, name) = object.split_once(' ').unwrap();
        run(&mut c, &format!("DROP {kind} {schema}.{name}")).await;
    }
    run(&mut c, &format!("DROP SCHEMA {schema} RESTRICT")).await;
}

#[tokio::test]
async fn db2_cancel() {
    if !live_engine("db2") {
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
    let long = "SELECT SUM(SQRT(A.COLNO + B.COLNO + C.COLNO)) FROM SYSCAT.COLUMNS A, SYSCAT.COLUMNS B, SYSCAT.COLUMNS C";
    let e = c.execute(long, &ResultSet::new(long), &cancel).await.expect_err("cancelled");
    let waited = fired.await.unwrap().elapsed();
    assert!(format!("{e:#}").contains("cancelled"), "{e:#}");
    assert!(waited < std::time::Duration::from_secs(3), "{waited:?}");
    assert_eq!(run(&mut c, "VALUES 42").await.cell_text(0, 0).as_deref(), Some("42"));
}

#[tokio::test]
async fn db2_wrong_password() {
    if !live_engine("db2") {
        return;
    }
    let driver = omni_drivers::driver_for(Dialect::Db2).unwrap();
    let params = ConnectParams { config: db2_config(false), password: Some("wrong-pass".into()) };
    let e = format!("{:#}", driver.connect(&params).await.err().expect("login fails"));
    assert!(e.contains("authentication failed") && !e.contains("wrong-pass"), "{e}");
}
