//! Runs every native driver against the docker/test-dbs fixtures.
//! Opt-in: `OMNI_SQL_LIVE=1 cargo test -p omni-drivers --test live`.
//! With the variable set, a missing database is a failure, not a skip.

use omni_core::{CancellationToken, ConnectParams, ConnectionConfig, Dialect, OptionValue, ResultSet};

#[path = "live/bigquery.rs"]
mod bigquery;
#[path = "live/cassandra.rs"]
mod cassandra;
#[path = "live/clickhouse.rs"]
mod clickhouse;
#[path = "live/compatible.rs"]
mod compatible;
#[path = "live/db2.rs"]
mod db2;
#[path = "live/firestore.rs"]
mod firestore;
#[path = "live/hana.rs"]
mod hana;
#[path = "live/snowflake.rs"]
mod snowflake;
#[path = "live/trino.rs"]
mod trino;

/// The databases of docker-compose.engines.yml start one at a time (memory):
/// `OMNI_SQL_LIVE_ENGINES=clickhouse,trino` names the running ones. A named
/// database that does not answer is a failure.
fn live_engine(name: &str) -> bool {
    live() && std::env::var("OMNI_SQL_LIVE_ENGINES").is_ok_and(|v| v.split(',').any(|e| e.trim() == name))
}

fn live() -> bool {
    std::env::var("OMNI_SQL_LIVE").is_ok_and(|v| v == "1")
}

fn config(dialect: Dialect, endpoint: &str, user: &str) -> ConnectionConfig {
    let mut c = ConnectionConfig::new(dialect);
    c.endpoint = endpoint.into();
    c.user = user.into();
    c
}

async fn exercise(config: ConnectionConfig, password: &str, select: &str, expect_schema: &str) {
    let driver = omni_drivers::driver_for(config.dialect).expect("driver");
    let label = config.dialect.label();
    let mut c = driver
        .connect(&ConnectParams { config, password: Some(password.into()) })
        .await
        .unwrap_or_else(|e| panic!("{label}: connect: {e:#}"));
    c.ping().await.unwrap();

    let rs = ResultSet::new(select);
    c.execute(select, &rs, &CancellationToken::new()).await.unwrap_or_else(|e| panic!("{label}: {e:#}"));
    assert_eq!(rs.row_count(), 3, "{label}");
    let cols = rs.columns();
    assert_eq!(cols.iter().map(|c| c.name.to_lowercase()).collect::<Vec<_>>(), ["n", "label", "amount", "nothing"], "{label}");
    assert_eq!(rs.cell_text(0, 0).as_deref(), Some("1"), "{label}");
    assert_eq!(rs.cell_text(2, 1).as_deref(), Some("três"), "{label}");
    assert_eq!(rs.cell_text(1, 2).as_deref(), Some("12345678901234.56"), "{label}: exact decimals");
    assert!(rs.is_null(0, 3), "{label}");

    let bad = ResultSet::new("select * from no_such_table_xyz");
    let err = c.execute("select * from no_such_table_xyz", &bad, &CancellationToken::new()).await.unwrap_err();
    assert!(format!("{err:#}").to_lowercase().contains("no_such_table_xyz"), "{label}: {err:#}");
    c.ping().await.expect("connection still usable after an error");

    let schemas = c.list_schemas().await.unwrap();
    assert!(schemas.iter().any(|s| s.eq_ignore_ascii_case(expect_schema)), "{label}: {schemas:?}");
    let meta = c.introspect(&[expect_schema.to_string()]).await.unwrap();
    assert!(!meta.is_empty(), "{label}");
    let plan = c.explain("select 1").await;
    assert!(plan.is_ok(), "{label}: explain: {:?}", plan.err());

    // A plan never runs anything: what follows the explained statement would.
    let table = format!("omni_plan_{}", std::process::id());
    let run = async |c: &mut Box<dyn omni_core::Connection>, sql: String| {
        let rs = ResultSet::new(sql.as_str());
        c.execute(&sql, &rs, &CancellationToken::new()).await.unwrap_or_else(|e| panic!("{label}: {sql}: {e:#}"));
        rs
    };
    run(&mut c, format!("create table {table} (id integer not null primary key, other integer)")).await;
    run(&mut c, format!("insert into {table} (id) values (1)")).await;
    run(&mut c, format!("create index {table}_i on {table} (other, id)")).await;
    let dual = if label == "Oracle" { " from dual" } else { "" };
    let _ = c.explain(&format!("select 1{dual}; delete from {table}")).await;
    let left = run(&mut c, format!("select count(*) from {table}")).await;
    let schema = meta[0].name.clone();
    let name = if label == "Oracle" { table.to_uppercase() } else { table.clone() };
    let indexes = c.indexes(&schema, &name).await;
    run(&mut c, format!("drop table {table}")).await;
    assert_eq!(left.cell_text(0, 0).as_deref(), Some("1"), "{label}: explain ran a second statement");
    let columns: Vec<Vec<String>> = indexes.unwrap().into_iter().filter(|i| !i.primary).map(|i| i.columns.iter().map(|c| c.to_lowercase()).collect()).collect();
    assert_eq!(columns, [["other", "id"]], "{label}");
}

const VALUES: &str = "(1, 'um', 1.5, NULL), (2, 'dois', 12345678901234.56, NULL), (3, 'três', 0, NULL)";

#[tokio::test]
async fn postgres() {
    if !live() {
        return;
    }
    let sql = format!("select n, label, amount::numeric(20,2) as amount, nothing::text as nothing from (values {VALUES}) v(n, label, amount, nothing) order by n");
    exercise(config(Dialect::Postgres, "127.0.0.1:5432/omni_test", "omni"), "omni", &sql, "public").await;
}

async fn error_of(config: ConnectionConfig, password: &str, sql: &str) -> String {
    let driver = omni_drivers::driver_for(config.dialect).unwrap();
    let mut c = driver.connect(&ConnectParams { config, password: Some(password.into()) }).await.unwrap();
    format!("{:#}", c.execute(sql, &ResultSet::new(sql), &CancellationToken::new()).await.unwrap_err())
}

#[tokio::test]
async fn mysql() {
    if !live() {
        return;
    }
    let sql = "select 1 as n, 'um' as label, cast(1.5 as decimal(20,2)) as amount, null as nothing union all \
               select 2, 'dois', cast(12345678901234.56 as decimal(20,2)), null union all \
               select 3, 'três', cast(0 as decimal(20,2)), null order by n";
    exercise(config(Dialect::MySql, "127.0.0.1:3306/omni_test", "omni"), "omni", sql, "omni_test").await;
    // The server's message, once.
    let e = error_of(config(Dialect::MySql, "127.0.0.1:3306/omni_test", "omni"), "omni", "selec 1").await;
    assert_eq!(e.matches("You have an error").count(), 1, "{e}");
}

/// The same mysql_async driver against the MariaDB fixture (port 3307).
#[tokio::test]
async fn mariadb() {
    if !live() {
        return;
    }
    let sql = "select 1 as n, 'um' as label, cast(1.5 as decimal(20,2)) as amount, null as nothing union all \
               select 2, 'dois', cast(12345678901234.56 as decimal(20,2)), null union all \
               select 3, 'três', cast(0 as decimal(20,2)), null order by n";
    exercise(config(Dialect::MariaDb, "127.0.0.1:3307/omni_test", "omni"), "omni", sql, "omni_test").await;
}

#[tokio::test]
async fn sqlserver() {
    if !live() {
        return;
    }
    let mut c = config(Dialect::SqlServer, "127.0.0.1:1433/master", "sa");
    c.options.insert("trustServerCertificate".into(), OptionValue::Bool(true));
    let sql = "select n, label, cast(amount as decimal(20,2)) as amount, cast(nothing as nvarchar(10)) as nothing from (values (1, N'um', 1.5, NULL), (2, N'dois', 12345678901234.56, NULL), (3, N'três', 0, NULL)) v(n, label, amount, nothing) order by n".to_string();
    exercise(c.clone(), "Omni!2024", &sql, "dbo").await;
    // The editor drops the final `;`, which MERGE requires.
    let mut c = omni_drivers::driver_for(Dialect::SqlServer).unwrap().connect(&ConnectParams { config: c, password: Some("Omni!2024".into()) }).await.unwrap();
    let merge = "merge into #m as t using (values (1)) as s (id) on t.id = s.id when not matched then insert (id) values (s.id)";
    for (sql, rows) in [("create table #m (id int)", None), (merge, Some(1))] {
        let rs = ResultSet::new(sql);
        c.execute(sql, &rs, &CancellationToken::new()).await.unwrap_or_else(|e| panic!("{sql}: {e:#}"));
        assert!(rows.is_none() || rs.rows_affected() == rows, "{sql}: {:?}", rs.rows_affected());
    }
}

#[tokio::test]
async fn oracle() {
    if !live() {
        return;
    }
    let sql = "select * from (select 1 as n, 'um' as label, cast(1.5 as number(20,2)) as amount, cast(null as varchar2(10)) as nothing from dual union all \
               select 2, 'dois', 12345678901234.56, null from dual union all \
               select 3, 'três', 0, null from dual) order by n";
    let config = config(Dialect::Oracle, "127.0.0.1:1521/XEPDB1", "omni");
    exercise(config.clone(), "omni", sql, "OMNI").await;
    let e = error_of(config.clone(), "omni", "select dummy\nfrom dual where dummy = 'X' and").await;
    assert!(e.contains("ORA-00936") && e.contains("line 2"), "{e}");

    // Cancel interrupts the call on the same session (break marker, as
    // node-oracledb's break()): the fixture user lacks ALTER SYSTEM, so a
    // fast answer from the same SID proves the server stopped the query.
    let mut c = omni_drivers::driver_for(Dialect::Oracle)
        .unwrap()
        .connect(&ConnectParams { config, password: Some("omni".into()) })
        .await
        .unwrap();
    let before = oracle_sid(c.as_mut()).await;

    let cancel = CancellationToken::new();
    let t = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        t.cancel();
    });
    let started = std::time::Instant::now();
    let rs = ResultSet::new("long");
    let r = c.execute("select count(*) from all_objects a cross join all_objects b cross join all_objects c", &rs, &cancel).await;
    assert!(r.is_err() && started.elapsed().as_secs() < 5, "{r:?} after {:?}", started.elapsed());
    let rs = ResultSet::new("after");
    c.execute("select 42 as x from dual", &rs, &CancellationToken::new()).await.unwrap();
    assert_eq!(rs.cell_text(0, 0).as_deref(), Some("42"));
    assert!(started.elapsed().as_secs() < 5, "session still busy after cancel: {:?}", started.elapsed());
    assert_eq!(oracle_sid(c.as_mut()).await, before, "cancel should keep the session");
}

async fn oracle_sid(c: &mut dyn omni_core::Connection) -> Option<String> {
    let rs = ResultSet::new("sid");
    c.execute("select sys_context('USERENV', 'SID') from dual", &rs, &CancellationToken::new()).await.unwrap();
    rs.cell_text(0, 0)
}

/// MongoDB: write operations, typed documents, metadata, explain and the
/// error path, in a throwaway database of the fixture.
#[tokio::test]
async fn mongodb() {
    if !live() {
        return;
    }
    let driver = omni_drivers::driver_for(Dialect::MongoDb).expect("driver");
    let cfg = config(Dialect::MongoDb, "mongodb://127.0.0.1:27017/?authSource=admin", "omni_root");
    let mut c = driver.connect(&ConnectParams { config: cfg, password: Some("omni_root".into()) }).await.expect("connect");
    let db = "omni_live";
    let mut exec = async |q: String| {
        let rs = ResultSet::new(q.as_str());
        c.execute(&q, &rs, &CancellationToken::new()).await.map(|_| rs)
    };
    let q = |op: &str, rest: &str| format!(r#"{{"database":"{db}","collection":"items","operation":"{op}"{rest}}}"#);
    exec(q("deleteMany", r#","filter":{}"#)).await.unwrap();
    for (id, name, n) in [(1, "um", "1"), (2, "dois", r#"{"$numberLong":"9007199254740993"}"#), (3, "três", "2.5")] {
        let ins = exec(q("insertOne", &format!(r#","document":{{"_id":{id},"name":"{name}","n":{n},"tags":["a"],"at":{{"$date":"2026-01-02T03:04:05Z"}}}}"#))).await.unwrap();
        assert_eq!(ins.rows_affected(), Some(1));
    }
    let rs = exec(q("find", r#","sort":{"_id":1}"#)).await.unwrap();
    assert_eq!(rs.row_count(), 3);
    let cols: Vec<(String, String)> = rs.columns().into_iter().map(|c| (c.name, c.data_type)).collect();
    assert_eq!(cols[2], ("n".to_string(), "NUMERIC".to_string()), "{cols:?}");
    assert_eq!(rs.cell_text(1, 2).as_deref(), Some("9007199254740993"), "Int64 keeps every digit");
    assert_eq!(rs.cell_text(2, 1).as_deref(), Some("três"));
    assert_eq!(rs.cell_text(0, 4).as_deref(), Some("2026-01-02T03:04:05Z"));
    let up = exec(q("updateMany", r#","filter":{"_id":{"$gte":2}},"update":{"$set":{"flag":true}}"#)).await.unwrap();
    assert_eq!(up.rows_affected(), Some(2));
    let agg = exec(q("aggregate", r#","pipeline":[{"$group":{"_id":"$flag","total":{"$sum":1}}},{"$sort":{"total":-1}}]"#)).await.unwrap();
    assert_eq!(agg.cell_text(0, 1).as_deref(), Some("2"));
    let sql = omni_sql::mongo_sql_to_native(&format!("SELECT name FROM {db}.items WHERE _id IN (1, 3) ORDER BY name DESC"), None, false).unwrap();
    let conv = exec(sql).await.unwrap();
    assert_eq!((conv.cell_text(0, 0).as_deref(), conv.row_count()), (Some("um"), 2));
    let err = exec(q("insertOne", r#","document":{"_id":1}"#)).await.unwrap_err();
    assert!(format!("{err:#}").contains("duplicate key"), "{err:#}");
    let del = exec(q("deleteMany", r#","filter":{}"#)).await.unwrap();
    assert_eq!(del.rows_affected(), Some(3));
    drop(exec);
    // The Row limit stops the reading; the documents match the rows kept.
    for id in 1..=3 {
        let insert = q("insertOne", &format!(r#","document":{{"_id":{id}}}"#));
        c.execute(&insert, &ResultSet::new(""), &CancellationToken::new()).await.unwrap();
    }
    for read in [q("find", r#","sort":{"_id":1}"#), q("aggregate", r#","pipeline":[{"$sort":{"_id":1}}]"#)] {
        let limited = ResultSet::with_budget(read.as_str(), usize::MAX, 2);
        c.execute(&read, &limited, &CancellationToken::new()).await.unwrap();
        assert_eq!((limited.row_count(), limited.documents().unwrap().len()), (2, 2));
        assert_eq!(limited.state(), omni_core::ResultState::Truncated);
        assert!(limited.messages().is_empty(), "{:?}", limited.messages());
    }
    c.ping().await.unwrap();
    assert!(c.list_schemas().await.unwrap().iter().any(|s| s == "admin"));
    let plan = c.explain(&q("find", r#","filter":{"_id":1}"#)).await.unwrap();
    assert!(plan.text.contains("queryPlanner"), "{}", plan.text);
    let meta = c.introspect(&[db.to_string()]).await.unwrap();
    assert_eq!(meta[0].relations[0].name, "items");
    let _ = c.execute(&format!(r#"{{"database":"{db}","collection":"items","operation":"deleteMany","filter":{{}}}}"#), &ResultSet::new(""), &CancellationToken::new()).await;
}

/// ODBC through an installed driver. Windows ships "SQL Server", used
/// against the fixture's SQL Server; elsewhere set OMNI_SQL_ODBC_CONNECTION
/// (a connection string reaching the same fixture) or the test is skipped
/// with a message.
#[tokio::test]
async fn odbc() {
    if !live() {
        return;
    }
    let endpoint = match std::env::var("OMNI_SQL_ODBC_CONNECTION") {
        Ok(cs) => cs,
        Err(_) if cfg!(windows) => "DRIVER={SQL Server};SERVER=127.0.0.1,1433;DATABASE=master".to_string(),
        Err(_) => {
            eprintln!("SKIPPED odbc: set OMNI_SQL_ODBC_CONNECTION to an ODBC connection string for the SQL Server fixture");
            return;
        }
    };
    let driver = omni_drivers::driver_for(Dialect::Odbc).expect("driver");
    let cfg = config(Dialect::Odbc, &endpoint, "sa");
    let mut c = driver.connect(&ConnectParams { config: cfg.clone(), password: Some("Omni!2024".into()) }).await.expect("connect");
    c.ping().await.unwrap();
    let sql = format!("select n, label, cast(amount as decimal(20,2)) as amount, cast(nothing as nvarchar(10)) as nothing from (values {}) v(n, label, amount, nothing) order by n", VALUES.replace("'t", "N't").replace("'u", "N'u").replace("'d", "N'd"));
    let rs = ResultSet::new(sql.as_str());
    c.execute(&sql, &rs, &CancellationToken::new()).await.unwrap();
    assert_eq!(rs.row_count(), 3);
    assert_eq!(rs.cell_text(2, 1).as_deref(), Some("três"));
    assert_eq!(rs.cell_text(1, 2).as_deref(), Some("12345678901234.56"), "exact decimals");
    assert!(rs.is_null(0, 3));
    assert_eq!(rs.columns()[0].data_type, "INTEGER");

    let table = format!("omni_odbc_{}", std::process::id());
    let ddl = ResultSet::new("");
    c.execute(&format!("create table {table} (id int primary key, name nvarchar(20))"), &ddl, &CancellationToken::new()).await.unwrap();
    let ins = ResultSet::new("");
    c.execute(&format!("insert into {table} values (1, N'ação'), (2, N'b')"), &ins, &CancellationToken::new()).await.unwrap();
    assert_eq!(ins.rows_affected(), Some(2));
    let meta = c.introspect(&["dbo".to_string()]).await.unwrap();
    let rel = meta.iter().flat_map(|s| &s.relations).find(|r| r.name == table).expect("table in metadata");
    assert_eq!(rel.columns.iter().map(|c| (c.name.as_str(), c.is_primary_key)).collect::<Vec<_>>(), [("id", true), ("name", false)]);
    c.execute(&format!("drop table {table}"), &ResultSet::new(""), &CancellationToken::new()).await.unwrap();

    let bad = ResultSet::new("");
    let err = c.execute("select * from no_such_table_xyz", &bad, &CancellationToken::new()).await.unwrap_err();
    assert!(format!("{err:#}").contains("no_such_table_xyz"), "{err:#}");
    c.ping().await.expect("usable after an error");
    let wrong = driver.connect(&ConnectParams { config: cfg, password: Some("wrong-pass".into()) }).await.err().expect("login fails");
    assert!(!format!("{wrong:#}").contains("wrong-pass"), "{wrong:#}");
}

/// Generic JDBC through the JVM, against the fixture's H2 server with the
/// jar the fixture copies to docker/test-dbs/drivers. Needs Java 21 and the
/// sidecar jar (`gradlew jar` in services/jvm-sidecar).
#[tokio::test]
async fn jdbc() {
    if !live() {
        return;
    }
    let jar = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docker/test-dbs/drivers/h2.jar");
    assert!(jar.is_file(), "start the h2 fixture: it copies {}", jar.display());
    let mut cfg = config(Dialect::Jdbc, "jdbc:h2:tcp://127.0.0.1:9092/./omni_test", "omni");
    cfg.options.insert("jarPath".into(), OptionValue::Text(jar.canonicalize().unwrap().display().to_string()));
    cfg.options.insert("driverClassName".into(), OptionValue::Text("org.h2.Driver".into()));
    let driver = omni_drivers::driver_for(Dialect::Jdbc).expect("driver");
    let mut c = driver.connect(&ConnectParams { config: cfg.clone(), password: Some("omni".into()) }).await.expect("connect");
    c.ping().await.unwrap();

    let sql = "select n, label, cast(amount as decimal(20,2)) as amount, cast(nothing as varchar(10)) as nothing \
               from (values (1, 'um', 1.5, null), (2, 'dois', 12345678901234.56, null), (3, 'três', 0, null)) v(n, label, amount, nothing) order by n";
    let rs = ResultSet::new(sql);
    c.execute(sql, &rs, &CancellationToken::new()).await.unwrap();
    assert_eq!(rs.row_count(), 3);
    assert_eq!(rs.cell_text(2, 1).as_deref(), Some("três"));
    assert_eq!(rs.cell_text(1, 2).as_deref(), Some("12345678901234.56"), "exact decimals");
    assert_eq!(rs.columns()[2].data_type, "DECIMAL(20,2)");
    assert!(rs.is_null(0, 3));

    // More rows than one page: read page by page to the end.
    let many = ResultSet::new("");
    c.execute("select x from system_range(1, 2500)", &many, &CancellationToken::new()).await.unwrap();
    assert_eq!(many.row_count(), 2500);
    assert_eq!(many.cell_text(2499, 0).as_deref(), Some("2500"));

    // A cancelled run stops, and the connection stays usable.
    let cancel = CancellationToken::new();
    cancel.cancel();
    let stopped = c.execute("select x from system_range(1, 100000)", &ResultSet::new(""), &cancel).await;
    assert!(stopped.is_err());
    c.ping().await.expect("usable after a cancel");

    let table = format!("omni_jdbc_{}", std::process::id());
    c.execute(&format!("create table {table} (id int primary key, name varchar(20))"), &ResultSet::new(""), &CancellationToken::new()).await.unwrap();
    let ins = ResultSet::new("");
    c.execute(&format!("insert into {table} values (1, 'ação'), (2, 'b')"), &ins, &CancellationToken::new()).await.unwrap();
    assert_eq!(ins.rows_affected(), Some(2));
    assert!(c.list_schemas().await.unwrap().iter().any(|s| s == "PUBLIC"));
    let meta = c.introspect(&["PUBLIC".to_string()]).await.unwrap();
    let name = table.to_uppercase();
    let rel = meta.iter().flat_map(|s| &s.relations).find(|r| r.name == name).expect("table in metadata");
    assert_eq!(rel.columns.iter().map(|c| (c.name.as_str(), c.is_primary_key)).collect::<Vec<_>>(), [("ID", true), ("NAME", false)]);
    assert!(meta.iter().flat_map(|s| &s.relations).any(|r| r.name == "CUSTOMERS"));
    c.execute(&format!("drop table {table}"), &ResultSet::new(""), &CancellationToken::new()).await.unwrap();

    let err = c.execute("select * from no_such_table_xyz", &ResultSet::new(""), &CancellationToken::new()).await.unwrap_err();
    assert!(format!("{err:#}").to_lowercase().contains("no_such_table_xyz"), "{err:#}");
    c.ping().await.expect("usable after an error");

    // A second connection shares the same JVM.
    let mut other = driver.connect(&ConnectParams { config: cfg.clone(), password: Some("omni".into()) }).await.expect("second connect");
    other.ping().await.unwrap();
    let wrong = driver.connect(&ConnectParams { config: cfg, password: Some("wrong-pass".into()) }).await.err().expect("login fails");
    assert!(!format!("{wrong:#}").contains("wrong-pass"), "{wrong:#}");
}
const FLIGHT: &str = "grpc://127.0.0.1:31337";

async fn flight_connection() -> Box<dyn omni_core::Connection> {
    let driver = omni_drivers::driver_for(Dialect::FlightSql).expect("driver");
    driver.connect(&ConnectParams { config: config(Dialect::FlightSql, FLIGHT, "omni"), password: Some("omni".into()) }).await.expect("connect")
}

/// Arrow Flight SQL against the GizmoSQL (DuckDB) fixture.
#[tokio::test]
async fn flight_sql() {
    if !live() {
        return;
    }
    let mut c = flight_connection().await;
    c.ping().await.unwrap();
    let go = CancellationToken::new();

    let sql = "select id, name, big, amount, created, null as nothing from sales.customers order by id";
    let rs = ResultSet::new(sql);
    c.execute(sql, &rs, &go).await.unwrap();
    assert_eq!(rs.row_count(), 3);
    assert_eq!(rs.columns().iter().map(|c| c.data_type.clone()).collect::<Vec<_>>()[..5], ["INTEGER", "VARCHAR", "BIGINT", "DECIMAL(10,2)", "TIMESTAMP"]);
    assert_eq!(rs.cell_text(0, 2).as_deref(), Some("9007199254740993"));
    assert_eq!(rs.cell_text(0, 3).as_deref(), Some("10.50"), "exact decimals");
    assert_eq!(rs.cell_text(0, 4).as_deref(), Some("2026-01-02T03:04:05"));
    assert!(rs.is_null(1, 3) && rs.is_null(0, 5));

    // No rows still has columns.
    let empty = ResultSet::new("");
    c.execute("select id from sales.customers where id < 0", &empty, &go).await.unwrap();
    assert_eq!((empty.row_count(), empty.columns().len()), (0, 1));

    // Many batches, a row limit, and a message over gRPC's default 4 MB.
    let many = ResultSet::new("");
    c.execute("select range as n from range(300000) order by n", &many, &go).await.unwrap();
    assert_eq!(many.cell_text(299_999, 0).as_deref(), Some("299999"));
    let few = ResultSet::with_budget("", usize::MAX, 10);
    c.execute("select range as n from range(300000)", &few, &go).await.unwrap();
    assert_eq!(few.row_count(), 10);
    let wide = ResultSet::new("");
    c.execute("select repeat('x', 6000000) as x", &wide, &go).await.unwrap();
    assert_eq!(wide.cell_text(0, 0).map(|s| s.len()), Some(6_000_000));

    let table = format!("omni_flight_{}", std::process::id());
    c.execute(&format!("create table sales.{table} (id integer, label varchar)"), &ResultSet::new(""), &go).await.unwrap();
    let ins = ResultSet::new("");
    c.execute(&format!("insert into sales.{table} values (1, 'ação'), (2, 'b')"), &ins, &go).await.unwrap();
    assert_eq!(ins.rows_affected(), Some(2));

    // Only the connection's own catalog: DuckDB also lists system and temp.
    let schemas = c.list_schemas().await.unwrap();
    assert!(schemas.contains(&"sales".to_string()), "{schemas:?}");
    let all = c.introspect(&[]).await.unwrap();
    assert!(all.iter().any(|s| s.name == "sales"), "{:?}", all.iter().map(|s| &s.name).collect::<Vec<_>>());
    let meta = c.introspect(&["sales".to_string()]).await.unwrap();
    assert_eq!(meta.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["sales"]);
    let relation = |name: &str| meta[0].relations.iter().find(|r| r.name == name).unwrap_or_else(|| panic!("{name} in metadata"));
    assert_eq!(relation("customer_names").kind, omni_core::RelationKind::View);
    let columns: Vec<_> = relation("customers").columns.iter().map(|c| (c.name.as_str(), c.data_type.as_str(), c.nullable)).collect();
    assert_eq!(columns, [("id", "INTEGER", false), ("name", "VARCHAR", false), ("big", "BIGINT", true), ("amount", "DECIMAL(10,2)", true), ("created", "TIMESTAMP", true)]);
    assert_eq!(relation(&table).columns.len(), 2);
    c.execute(&format!("drop table sales.{table}"), &ResultSet::new(""), &go).await.unwrap();

    let err = c.execute("select * from no_such_table_xyz", &ResultSet::new(""), &go).await.unwrap_err();
    assert!(format!("{err:#}").contains("no_such_table_xyz"), "{err:#}");
    c.ping().await.expect("usable after an error");

    // A cancel stops the wait at once and leaves the server answering.
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        stop.cancel();
    });
    let started = std::time::Instant::now();
    let slow = "select count(*) from range(4000000) a, range(100000) b where hash(a.range + b.range) % 7 = 0";
    assert!(c.execute(slow, &ResultSet::new(""), &cancel).await.is_err());
    assert!(started.elapsed() < std::time::Duration::from_secs(4), "{:?}", started.elapsed());
    c.ping().await.expect("usable after a cancel");

    let driver = omni_drivers::driver_for(Dialect::FlightSql).unwrap();
    let wrong = driver.connect(&ConnectParams { config: config(Dialect::FlightSql, FLIGHT, "omni"), password: Some("wrong-pass".into()) }).await.err().expect("login fails");
    let wrong = format!("{wrong:#}");
    assert!(wrong.contains("authentication failed") && !wrong.contains("wrong-pass"), "{wrong}");
    let offline = driver.connect(&ConnectParams { config: config(Dialect::FlightSql, "grpc://127.0.0.1:1", ""), password: None }).await.err().expect("nothing listens");
    assert!(format!("{offline:#}").contains("cannot connect"), "{offline:#}");
}

/// gRPC servers close the connection of a client that pings more than once
/// every 5 minutes (`too_many_pings`), which killed Dremio queries after 90 s.
/// The GizmoSQL fixture tolerates pings, so this counts them: a server that
/// never answers, and a query waiting on it for over a minute.
#[tokio::test]
async fn flight_sql_sends_no_pings() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    if !live() {
        return;
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let frames = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
    let seen = frames.clone();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        socket.read_exact(&mut [0; 24]).await.unwrap(); // the HTTP/2 preface
        socket.write_all(&[0, 0, 0, 4, 0, 0, 0, 0, 0]).await.unwrap(); // empty SETTINGS
        let mut header = [0; 9];
        while socket.read_exact(&mut header).await.is_ok() {
            let length = u32::from_be_bytes([0, header[0], header[1], header[2]]) as usize;
            socket.read_exact(&mut vec![0; length]).await.unwrap();
            seen.lock().unwrap().push(header[3]);
        }
    });
    let driver = omni_drivers::driver_for(Dialect::FlightSql).unwrap();
    let mut c = driver.connect(&ConnectParams { config: config(Dialect::FlightSql, &format!("grpc://{address}"), ""), password: None }).await.unwrap();
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(65)).await;
        stop.cancel();
    });
    assert!(c.execute("select 1", &ResultSet::new(""), &cancel).await.is_err());
    let frames = frames.lock().unwrap().clone();
    assert!(frames.contains(&1), "the query reached the server: {frames:?}");
    assert!(!frames.contains(&6), "PING frames sent: {frames:?}");
}
