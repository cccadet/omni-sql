//! Products that speak PostgreSQL's or MySQL's protocol.

use super::*;
use omni_core::{ConnectionConfig as Config, ConstraintKind, DefinitionKind, FunctionKind, RelationKind, ResultState};
use std::time::{Duration, Instant};

type Conn = Box<dyn omni_core::Connection>;

fn product(dialect: Dialect, id: &str, endpoint: &str, user: &str) -> Config {
    let mut c = config(dialect, endpoint, user);
    c.options.insert("product".into(), OptionValue::Text(id.into()));
    c
}

async fn try_open(config: &Config, password: &str) -> Result<Conn, String> {
    let driver = omni_drivers::driver_for(config.dialect).unwrap();
    driver.connect(&ConnectParams { config: config.clone(), password: Some(password.into()) }).await.map_err(|e| format!("{e:#}"))
}

async fn open(config: &Config, password: &str) -> Conn {
    try_open(config, password).await.unwrap_or_else(|e| panic!("connect: {e}"))
}

async fn attempt(c: &mut Conn, sql: &str) -> Result<ResultSet, String> {
    let rs = ResultSet::new(sql);
    c.execute(sql, &rs, &CancellationToken::new()).await.map(|()| rs).map_err(|e| format!("{e:#}"))
}

async fn run(c: &mut Conn, sql: &str) -> ResultSet {
    attempt(c, sql).await.unwrap_or_else(|e| panic!("{sql}: {e}"))
}

fn row(rs: &ResultSet) -> Vec<String> {
    (0..rs.columns().len()).map(|i| rs.cell_text(0, i).unwrap_or_else(|| "NULL".into())).collect()
}

async fn refuses_wrong_password(config: &Config) {
    let e = try_open(config, "wrong-pass").await.err().expect("a wrong password must not connect");
    assert!(e.contains("authentication failed") && !e.contains("wrong-pass"), "{e}");
}

/// The server stops `sql` soon after the cancel and the session goes on.
async fn cancels(c: &mut Conn, sql: &str) {
    let cancel = CancellationToken::new();
    let t = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(500)).await;
        t.cancel();
    });
    let started = Instant::now();
    let r = c.execute(sql, &ResultSet::new(sql), &cancel).await;
    assert!(started.elapsed() < Duration::from_millis(3500), "{r:?} after {:?}", started.elapsed());
    assert_eq!(run(c, "select 42").await.cell_text(0, 0).as_deref(), Some("42"));
    assert!(started.elapsed() < Duration::from_secs(5), "session busy after a cancel: {:?}", started.elapsed());
}

/// A result cut at the row limit ends soon and leaves the session usable.
async fn stops_at_the_limit(c: &mut Conn, sql: &str) {
    let started = Instant::now();
    let rs = ResultSet::with_budget(sql, usize::MAX, 5);
    c.execute(sql, &rs, &CancellationToken::new()).await.unwrap_or_else(|e| panic!("{sql}: {e:#}"));
    assert_eq!((rs.row_count(), rs.state()), (5, ResultState::Truncated));
    for n in 0..3 {
        assert_eq!(run(c, &format!("select {n}")).await.cell_text(0, 0), Some(n.to_string()));
    }
    assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
}

/// The request that stops a result at the limit never reaches the statement
/// after it, even when the first one ends by itself meanwhile.
async fn limit_spares_the_next_statement(c: &mut Conn) {
    for n in 0..150 {
        let sql = "select g, repeat('x', 200) from generate_series(1, 3000) g";
        c.execute(sql, &ResultSet::with_budget(sql, usize::MAX, 500), &CancellationToken::new()).await.unwrap();
        attempt(c, "select count(*) from generate_series(1, 20000)").await.unwrap_or_else(|e| panic!("after {n}: {e}"));
    }
}

/// `config` opened read-only reads `table` and refuses every one of `writes`.
async fn read_only(config: &Config, password: &str, table: &str, writes: &[String]) {
    let mut c = open(config, password).await;
    let count = format!("select count(*) from {table}");
    let before = run(&mut c, &count).await.cell_text(0, 0);
    let mut config = config.clone();
    config.options.insert("readOnly".into(), OptionValue::Bool(true));
    let mut reader = open(&config, password).await;
    for sql in writes {
        assert!(attempt(&mut reader, sql).await.is_err(), "accepted {sql}");
        assert_eq!(run(&mut reader, &count).await.cell_text(0, 0), before, "after {sql}");
    }
    assert_eq!(run(&mut c, &count).await.cell_text(0, 0), before);
    cancels(&mut reader, if config.dialect == Dialect::Postgres { "select pg_sleep(30)" } else { "select sleep(30)" }).await;
}

fn postgres_select() -> String {
    // CockroachDB does not mix integers and decimals in a column of VALUES.
    let values = VALUES.replace(", 0, NULL", ", 0.0, NULL");
    format!("select n::int4 as n, label, amount::numeric(20,2) as amount, nothing::text as nothing from (values {values}) v(n, label, amount, nothing) order by n")
}

/// What every PostgreSQL-compatible product must do.
async fn postgres_family(config: &Config, password: &str) {
    exercise(config.clone(), password, &postgres_select(), "public").await;
    // Found from the server too, without the product chosen.
    let mut bare = config.clone();
    bare.options.remove("product");
    exercise(bare, password, &postgres_select(), "public").await;

    let mut c = open(config, password).await;
    let rs = run(
        &mut c,
        "select '2024-02-29 13:14:15.5'::timestamp, '2024-02-29'::date, '13:14:15'::time, '1 day 02:00:00'::interval,
                '6f1c3f5e-9a7b-4c1d-8e2f-000000000001'::uuid, '10.0.0.1'::inet, array[1,2,null]::int4[], 'olá'::text, true, null::numeric, 'x'::bytea, '101'::varbit",
    )
    .await;
    assert_eq!(
        row(&rs)[..10],
        ["2024-02-29 13:14:15.500", "2024-02-29", "13:14:15", "1 day 02:00:00", "6f1c3f5e-9a7b-4c1d-8e2f-000000000001", "10.0.0.1", "{1,2,NULL}", "olá", "true", "NULL"]
    );
    assert_eq!(rs.cell_text(0, 11).as_deref(), Some("101"));
    assert!(rs.is_null(0, 9));
    assert_eq!(rs.columns()[0].data_type, "timestamp");

    let id = std::process::id();
    let (parent, child, view, function) = (format!("omni_p_{id}"), format!("omni_c_{id}"), format!("omni_v_{id}"), format!("omni_f_{id}"));
    for sql in [format!("drop view if exists {view}"), format!("drop table if exists {child}"), format!("drop table if exists {parent}")] {
        run(&mut c, &sql).await;
    }
    run(&mut c, &format!("create table {parent} (id int4 not null primary key, name text default 'n', unique (name))")).await;
    run(&mut c, &format!("create table {child} (a int4 not null, b int4 not null, parent int4 references {parent} (id), primary key (a, b))")).await;
    run(&mut c, &format!("comment on column {parent}.name is 'o nome'")).await;
    run(&mut c, &format!("create view {view} as select id, name from {parent}")).await;
    run(&mut c, &format!("create function {function}() returns int4 language sql as $$ insert into {parent} values (99, 'f') returning id $$")).await;
    assert_eq!(run(&mut c, &format!("insert into {parent} values (1, 'um'), (2, null)")).await.rows_affected(), Some(2));

    let meta = c.introspect(&["public".to_string()]).await.unwrap();
    let relation = |name: &str| meta[0].relations.iter().find(|r| r.name == name).unwrap_or_else(|| panic!("{name} not listed"));
    let (p, k) = (relation(&parent), relation(&child));
    assert_eq!(p.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["id", "name"]);
    assert_eq!((p.primary_key(), p.columns[0].nullable, p.columns[1].nullable), (vec!["id"], false, true));
    assert!(p.columns[1].default_value.as_deref().is_some_and(|d| d.contains("'n'")), "{:?}", p.columns[1]);
    assert_eq!(p.columns[1].description.as_deref(), Some("o nome"));
    assert!(p.constraints.iter().any(|c| c.kind == ConstraintKind::Unique && c.columns == ["name"]), "{:?}", p.constraints);
    assert_eq!(k.primary_key(), ["a", "b"]);
    let target = k.columns[2].foreign_key_to.as_ref().expect("foreign key");
    assert_eq!((target.schema.as_str(), target.table.as_str(), target.column.as_str()), ("public", parent.as_str(), "id"));
    assert_eq!(relation(&view).kind, RelationKind::View);
    assert!(meta[0].functions.iter().any(|f| f.name == function && f.kind == FunctionKind::Function));

    let indexes = c.indexes("public", &child).await.unwrap();
    assert!(indexes.iter().any(|i| i.primary && i.unique && i.columns == ["a", "b"]), "{indexes:?}");
    let text = c.definition(DefinitionKind::Table, "public", &child).await.unwrap();
    assert!(text.contains("CREATE TABLE") && text.contains("PRIMARY KEY") && text.contains("FOREIGN KEY"), "{text}");
    let text = c.definition(DefinitionKind::View, "public", &view).await.unwrap();
    assert!(text.contains("VIEW") && text.contains(&parent), "{text}");
    let text = c.definition(DefinitionKind::Function, "public", &function).await.unwrap();
    assert!(text.contains("FUNCTION") && text.to_lowercase().contains("insert into"), "{text}");
    let plan = c.explain(&format!("select * from {parent} where id = 1")).await.unwrap();
    assert!(plan.text.contains(&parent), "{}", plan.text);

    // The dump leaves the foreign keys for the end.
    let dump = c.dump_table("public", k).await.unwrap();
    assert!(!dump.create.contains("FOREIGN KEY") && dump.foreign_keys.len() == 1 && dump.foreign_keys[0].1.contains("FOREIGN KEY"), "{dump:?}");

    stops_at_the_limit(&mut c, "select generate_series(1, 5000000)").await;
    limit_spares_the_next_statement(&mut c).await;
    cancels(&mut c, "select pg_sleep(30)").await;
    let writes = [
        format!("insert into {parent} values (3, 'x')"),
        format!("with d as (delete from {parent} returning id) select * from d"),
        format!("select {function}()"),
        format!("select 1; delete from {parent}"),
        format!("explain analyze delete from {parent}"),
        "commit".to_string(),
        "set default_transaction_read_only = off".to_string(),
    ];
    read_only(config, password, &parent, &writes).await;
    for sql in [format!("drop function {function}"), format!("drop view {view}"), format!("drop table {child}"), format!("drop table {parent}")] {
        run(&mut c, &sql).await;
    }
}

#[tokio::test]
async fn cockroachdb() {
    if !live_engine("cockroachdb") {
        return;
    }
    let config = product(Dialect::Postgres, "cockroachdb", "127.0.0.1:26257/defaultdb", "root");
    postgres_family(&config, "").await;
    // The product fills in the port and the database.
    let config = product(Dialect::Postgres, "cockroachdb", "127.0.0.1", "root");
    let mut c = open(&config, "").await;
    let schemas = c.list_schemas().await.unwrap();
    assert!(!schemas.iter().any(|s| s == "crdb_internal" || s == "pg_extension"), "{schemas:?}");
    let table = format!("omni_nokey_{}", std::process::id());
    run(&mut c, &format!("create table {table} (x int, unique index u (x))")).await;
    let meta = c.introspect(&["public".to_string()]).await.unwrap();
    let relation = meta[0].relations.iter().find(|r| r.name == table).unwrap();
    // Without a key the server adds a hidden rowid.
    assert_eq!(relation.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["x"]);
    let indexes = c.indexes("public", &table).await.unwrap();
    assert!(indexes.iter().any(|i| i.name == "u" && i.unique && !i.primary && i.columns == ["x"]), "{indexes:?}");
    assert_eq!(run(&mut c, "select '[1,2.5]'::vector").await.cell_text(0, 0).as_deref(), Some("[1,2.5]"));
    run(&mut c, &format!("drop table {table}")).await;
}

#[tokio::test]
async fn yugabytedb() {
    if !live_engine("yugabytedb") {
        return;
    }
    let config = product(Dialect::Postgres, "yugabytedb", "127.0.0.1:5434/yugabyte", "yugabyte");
    postgres_family(&config, "").await;
    let mut c = open(&config, "").await;
    let table = format!("omni_shard_{}", std::process::id());
    run(&mut c, &format!("create table {table} (id serial, d int, primary key (id hash, d desc))")).await;
    run(&mut c, &format!("insert into {table} (d) values (1), (2)")).await;
    let text = c.definition(DefinitionKind::Table, "public", &table).await.unwrap();
    assert!(text.contains(r#"PRIMARY KEY ("id" HASH, "d" DESC)"#), "{text}");
    let meta = c.introspect(&["public".to_string()]).await.unwrap();
    let dump = c.dump_table("public", meta[0].relations.iter().find(|r| r.name == table).unwrap()).await.unwrap();
    assert!(dump.after_rows.iter().any(|s| s.contains("setval")), "{dump:?}");
    run(&mut c, &format!("drop table {table}")).await;
}

#[tokio::test]
async fn timescaledb() {
    if !live_engine("timescaledb") {
        return;
    }
    let config = product(Dialect::Postgres, "timescaledb", "127.0.0.1:5435/postgres", "postgres");
    refuses_wrong_password(&config).await;
    // This server has no TLS: asking for it must not fall back to plain text.
    let mut encrypted = config.clone();
    encrypted.options.insert("tls".into(), OptionValue::Bool(true));
    assert!(try_open(&encrypted, "omni").await.err().expect("no plain text").contains("TLS"));
    postgres_family(&config, "omni").await;

    let mut c = open(&config, "omni").await;
    let id = std::process::id();
    let (table, daily) = (format!("omni_hyper_{id}"), format!("omni_daily_{id}"));
    run(&mut c, &format!("create table {table} (at timestamptz not null, v float8, doubled float8 generated always as (v * 2) stored)")).await;
    // Chunks in a schema of the user's.
    run(&mut c, &format!("select create_hypertable('{table}', 'at', chunk_time_interval => interval '7 days', associated_schema_name => 'public')")).await;
    run(&mut c, &format!("insert into {table} (at, v) select t, 1 from generate_series('2024-01-01'::timestamptz, '2024-01-28', '1 day') t")).await;
    run(&mut c, &format!("create materialized view {daily} with (timescaledb.continuous) as select time_bucket('1 day', at) as day, avg(v) from {table} group by 1 with no data")).await;

    let schemas = c.list_schemas().await.unwrap();
    assert!(schemas.iter().any(|s| s == "public") && !schemas.iter().any(|s| s.contains("timescaledb")), "{schemas:?}");
    let meta = c.introspect(&["public".to_string()]).await.unwrap();
    let mut names: Vec<&str> = meta[0].relations.iter().map(|r| r.name.as_str()).filter(|n| n.contains(&id.to_string()) || n.contains("chunk")).collect();
    names.sort_unstable();
    assert_eq!(names, [daily.as_str(), table.as_str()]);
    assert!(!meta[0].functions.iter().any(|f| f.name == "time_bucket"), "the extension's functions are hidden");
    let text = c.definition(DefinitionKind::Table, "public", &table).await.unwrap();
    assert!(text.contains("create_hypertable") && text.contains("7 days") && text.contains("GENERATED ALWAYS AS"), "{text}");
    let view = c.definition(DefinitionKind::View, "public", &daily).await.unwrap();
    assert!(view.contains("timescaledb.continuous") && view.contains("time_bucket"), "{view}");

    // The definition builds the same table again.
    run(&mut c, &format!("drop materialized view {daily}")).await;
    run(&mut c, &format!("drop table {table}")).await;
    run(&mut c, &text).await;
    assert_eq!(c.definition(DefinitionKind::Table, "public", &table).await.unwrap(), text);
    run(&mut c, &format!("drop table {table}")).await;
}

#[tokio::test]
async fn supabase() {
    if !live_engine("supabase") {
        return;
    }
    // Without the product, which would ask this local server for TLS.
    let config = config(Dialect::Postgres, "127.0.0.1:5436/postgres", "postgres");
    refuses_wrong_password(&config).await;
    postgres_family(&config, "omni").await;
    let mut c = open(&config, "omni").await;
    let schemas = c.list_schemas().await.unwrap();
    assert!(schemas.iter().any(|s| s == "auth"), "{schemas:?}");
    c.introspect(&[]).await.expect("every schema, as a user that is not a superuser");
    run(&mut c, "create extension if not exists vector with schema extensions").await;
    let rs = run(&mut c, "select '[1,2.5]'::extensions.vector as v, '{}'::jsonb, 'a & b'::tsquery, 'x y'::tsvector, int4range(1, 5)").await;
    assert_eq!(row(&rs), ["[1,2.5]", "{}", "'a' & 'b'", "'x' 'y'", "[1,5)"]);
    assert_eq!(rs.columns()[0].data_type, "vector");
}

/// The same path a transaction pooler takes, on a server that accepts both.
#[tokio::test]
async fn supabase_through_a_transaction_pooler() {
    if !live_engine("supabase") {
        return;
    }
    let config = config(Dialect::Postgres, "postgresql://127.0.0.1:5436/postgres?pgbouncer=true", "postgres");
    let mut c = open(&config, "omni").await;
    let rs = run(&mut c, "select 1 as n, 'três' as label, null as nothing").await;
    assert_eq!(row(&rs), ["1", "três", "NULL"]);
    assert_eq!(run(&mut c, "select name from pg_prepared_statements").await.row_count(), 0, "a named statement breaks a pooler");
    c.introspect(&["public".to_string()]).await.unwrap();
    c.explain("select 1").await.unwrap();
    assert_eq!(run(&mut c, "select name from pg_prepared_statements").await.row_count(), 0);
    stops_at_the_limit(&mut c, "select generate_series(1, 5000000)").await;
    cancels(&mut c, "select pg_sleep(30)").await;
    read_only(&config, "omni", "pg_namespace", &["create table omni_never (id int)".to_string(), "select 1; create table omni_never (id int)".to_string()]).await;
}

const MYSQL_SELECT: &str = "select * from (select 1 as n, 'um' as label, cast(1.5 as decimal(20,2)) as amount, null as nothing union all \
    select 2, 'dois', cast(12345678901234.56 as decimal(20,2)), null union all \
    select 3, 'três', cast(0 as decimal(20,2)), null) t order by n";

/// What every MySQL-compatible product must do. `keys`: has foreign keys.
async fn mysql_family(config: &Config, password: &str, schema: &str, keys: bool) {
    exercise(config.clone(), password, MYSQL_SELECT, schema).await;
    let mut bare = config.clone();
    bare.options.remove("product");
    exercise(bare, password, MYSQL_SELECT, schema).await;
    refuses_wrong_password(config).await;

    let mut c = open(config, password).await;
    let schemas = c.list_schemas().await.unwrap();
    let own = ["information_schema", "performance_schema", "metrics_schema", "mysql", "sys", "memsql", "cluster"];
    assert!(!schemas.iter().any(|s| own.contains(&s.to_lowercase().as_str())), "{schemas:?}");

    let id = std::process::id();
    let (parent, child, view) = (format!("omni_p_{id}"), format!("omni_c_{id}"), format!("omni_v_{id}"));
    for sql in [format!("drop view if exists {view}"), format!("drop table if exists {child}"), format!("drop table if exists {parent}")] {
        run(&mut c, &sql).await;
    }
    run(
        &mut c,
        &format!("create table {parent} (id int not null primary key, name varchar(40) default 'n' comment 'o nome', at datetime(6), d date, t time, j json, b varbinary(4), u bigint unsigned) comment = 'pais'"),
    )
    .await;
    let reference = if keys { format!(", foreign key (parent) references {parent} (id)") } else { String::new() };
    run(&mut c, &format!("create table {child} (a int not null, b int not null, parent int, primary key (a, b){reference})")).await;
    run(&mut c, &format!("create view {view} as select id, name from {parent}")).await;
    let values = "(1, 'olá', '2024-02-29 13:14:15.5', '2024-02-29', '13:14:15', '{\"a\": 1}', x'00ff', 18446744073709551615), (2, null, null, null, null, null, null, null)";
    assert_eq!(run(&mut c, &format!("insert into {parent} values {values}")).await.rows_affected(), Some(2));
    let rs = run(&mut c, &format!("select name, at, d, t, u, b from {parent} order by id")).await;
    assert_eq!(row(&rs)[..5], ["olá", "2024-02-29 13:14:15.500000", "2024-02-29", "13:14:15", "18446744073709551615"]);
    assert!((0..6).all(|i| rs.is_null(1, i)));
    // Grid edits count the rows a key matches, not the ones that change.
    assert_eq!(run(&mut c, &format!("update {parent} set name = 'olá' where id = 1")).await.rows_affected(), Some(1));

    let meta = c.introspect(&[schema.to_string()]).await.unwrap();
    let relation = |name: &str| meta[0].relations.iter().find(|r| r.name == name).unwrap_or_else(|| panic!("{name} not listed"));
    let (p, k) = (relation(&parent), relation(&child));
    assert_eq!((p.primary_key(), p.columns[0].nullable, p.columns[1].nullable), (vec!["id"], false, true));
    assert_eq!((p.columns[1].default_value.as_deref(), p.columns[1].description.as_deref()), (Some("n"), Some("o nome")));
    assert_eq!(k.primary_key(), ["a", "b"]);
    if keys {
        let target = k.columns[2].foreign_key_to.as_ref().expect("foreign key");
        assert_eq!((target.schema.as_str(), target.table.as_str(), target.column.as_str()), (schema, parent.as_str(), "id"));
    }
    assert_eq!(relation(&view).kind, RelationKind::View);
    let indexes = c.indexes(schema, &child).await.unwrap();
    assert!(indexes.iter().any(|i| i.primary && i.unique && i.columns == ["a", "b"]), "{indexes:?}");
    let text = c.definition(DefinitionKind::Table, schema, &parent).await.unwrap();
    assert!(text.contains("CREATE TABLE") && text.contains("PRIMARY KEY"), "{text}");
    let text = c.definition(DefinitionKind::View, schema, &view).await.unwrap();
    assert!(text.contains("VIEW") && text.contains(&parent), "{text}");
    let plan = c.explain(&format!("select * from {parent} where name = 'x'")).await.unwrap();
    assert!(plan.text.contains(&parent) && plan.text.trim_start().starts_with(['[', '{']), "{}", plan.text);

    stops_at_the_limit(&mut c, "select a.column_name from information_schema.columns a cross join information_schema.columns b").await;
    cancels(&mut c, "select sleep(30)").await;
    let writes = [
        format!("insert into {parent} (id) values (3)"),
        format!("with x as (select 1) delete from {parent}"),
        format!("select 1; delete from {parent}"),
        format!("explain analyze delete from {parent}"),
        format!("select * from {parent} into outfile '/tmp/omni'"),
        "commit".to_string(),
    ];
    read_only(config, password, &parent, &writes).await;
    for sql in [format!("drop view {view}"), format!("drop table {child}"), format!("drop table {parent}")] {
        run(&mut c, &sql).await;
    }
}

#[tokio::test]
async fn tidb() {
    if !live_engine("tidb") {
        return;
    }
    mysql_family(&product(Dialect::MySql, "tidb", "127.0.0.1:4000/test", "root"), "", "test", true).await;
    // The product fills in the port.
    let mut config = product(Dialect::MySql, "tidb", "127.0.0.1/test", "root");
    let mut c = open(&config, "").await;
    let id = std::process::id();
    let (table, sequence) = (format!("omni_e_{id}"), format!("omni_s_{id}"));
    run(&mut c, &format!("create table {table} (name varchar(20), e vector(2), key low ((lower(name))))")).await;
    run(&mut c, &format!("create sequence {sequence}")).await;
    run(&mut c, &format!("insert into {table} values ('a', '[1,2.5]')")).await;
    assert_eq!(run(&mut c, &format!("select e from {table}")).await.cell_text(0, 0).as_deref(), Some("[1,2.5]"));
    let indexes = c.indexes("test", &table).await.unwrap();
    assert!(indexes.len() == 1 && indexes[0].columns[0].contains("lower"), "{indexes:?}");
    let meta = c.introspect(&["test".to_string()]).await.unwrap();
    assert!(!meta[0].relations.iter().any(|r| r.name == sequence), "a sequence is not a table");
    config.options.insert("readOnly".into(), OptionValue::Bool(true));
    let mut reader = open(&config, "").await;
    assert!(attempt(&mut reader, &format!("select nextval({sequence})")).await.is_err());
    run(&mut c, &format!("drop sequence {sequence}")).await;
    run(&mut c, &format!("drop table {table}")).await;
}

#[tokio::test]
async fn singlestore() {
    if !live_engine("singlestore") {
        return;
    }
    // The image starts without a user database.
    let mut c = open(&product(Dialect::MySql, "singlestore", "127.0.0.1:3317", "root"), "omni").await;
    run(&mut c, "create database if not exists omni_test").await;
    let config = product(Dialect::MySql, "singlestore", "127.0.0.1:3317/omni_test", "root");
    mysql_family(&config, "omni", "omni_test", false).await;
    let mut c = open(&config, "omni").await;
    let function = format!("omni_f_{}", std::process::id());
    run(&mut c, &format!("create or replace function {function}(x int) returns int as begin return x + 1; end")).await;
    let meta = c.introspect(&["omni_test".to_string()]).await.unwrap();
    assert!(meta[0].functions.iter().any(|f| f.name == function), "{:?}", meta[0].functions);
    let text = c.definition(DefinitionKind::Function, "omni_test", &function).await.unwrap();
    assert!(text.to_lowercase().contains("return"), "{text}");
    run(&mut c, &format!("drop function {function}")).await;
}
