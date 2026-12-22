//! Grid edits through the engine against the docker/test-dbs fixtures:
//! editability from the real catalog, then update, insert and delete, and
//! the guard that keeps an edit only when exactly one row matched.
//! Opt-in: `OMNI_SQL_LIVE=1 cargo test -p omni-engine --test live_edit`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use omni_core::{CellValue, ConnectionConfig, Dialect, OptionValue, ResultSet, ResultState};
use omni_engine::Engine;
use omni_engine::omni_store::Store;
use omni_sql::RowEdit;

fn live() -> bool {
    std::env::var("OMNI_SQL_LIVE").is_ok_and(|v| v == "1")
}

fn engine() -> Engine {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let file = std::env::temp_dir().join(format!("omni-live-edit-keyring-{}.json", std::process::id()));
        // Tests only: secrets go to a throwaway file, never the OS keyring.
        unsafe { std::env::set_var("OMNI_SQL_DEV_KEYRING_FILE", file) };
    });
    Engine::with_store(Store::open_in_memory().unwrap()).unwrap()
}

fn run(engine: &Engine, conn: &str, sql: &str) -> Vec<ResultSet> {
    let run = engine.run(conn, "live-tab", sql, Arc::new(|| {}));
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let results = run.results.lock().clone();
        let n = sql.matches(';').count().max(1);
        let done = results.iter().all(|r| r.state().is_finished());
        let failed = results.iter().any(|r| matches!(r.state(), ResultState::Failed(_)));
        if done && (results.len() >= n || failed) {
            return results;
        }
        assert!(Instant::now() < deadline, "{sql} did not finish");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn ok(engine: &Engine, conn: &str, sql: &str) -> ResultSet {
    let rs = run(engine, conn, sql).pop().unwrap();
    if let ResultState::Failed(m) = rs.state() {
        panic!("{sql}: {m}");
    }
    rs
}

fn names(rs: &ResultSet) -> Vec<String> {
    (0..rs.row_count()).map(|r| rs.cell_text(r, 1).unwrap_or_else(|| "NULL".into())).collect()
}

fn exercise(mut cfg: ConnectionConfig, password: &str, schema: &str, text_type: &str) {
    let engine = engine();
    let table = format!("omni_edit_{}", omni_engine::omni_store::now_ms() % 1_000_000_000);
    cfg.label = format!("live {}", cfg.dialect.label());
    cfg.schemas = vec![schema.to_string()];
    let conn = cfg.id.clone();
    engine.save_connection(cfg.clone(), Some(password.to_string())).unwrap();

    ok(&engine, &conn, &format!("create table {table} (id int primary key, name {text_type}(40) not null, note {text_type}(40))"));
    // Drops the table even when an assertion fails.
    struct Cleanup<'a>(&'a Engine, &'a str, &'a str);
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            let _ = run(self.0, self.1, &format!("drop table {}", self.2));
            self.0.delete_connection(self.1).ok();
        }
    }
    let _cleanup = Cleanup(&engine, &conn, &table);
    {
        ok(&engine, &conn, &format!("insert into {table} (id, name, note) values (1, 'um', null)"));
        ok(&engine, &conn, &format!("insert into {table} (id, name, note) values (2, 'dois', 'x')"));
        futures::executor::block_on(engine.refresh_metadata(&conn)).unwrap().unwrap();

        // MCP's read-only path: reads are bounded, writes are refused by the
        // database (a read-only transaction), and the session stays usable.
        let bounded = |sql: &str, read_only: bool| {
            futures::executor::block_on(engine.run_bounded(&conn, sql, 1, read_only, omni_core::CancellationToken::new())).unwrap()
        };
        let rs = bounded(&format!("select id from {table} order by id"), true).unwrap();
        assert_eq!(rs.row_count(), 2, "limit + 1 rows say more exist");
        // SQL Server has no read-only transaction and the Oracle driver commits
        // each statement: there only MCP's text check guards, as before.
        if !matches!(cfg.dialect, Dialect::SqlServer | Dialect::Oracle) {
            let refused = bounded(&format!("insert into {table} (id, name) values (3, 'tres')"), true);
            assert!(refused.is_err(), "{}: a read-only run wrote", cfg.dialect.label());
            assert_eq!(bounded(&format!("select id from {table} where id = 3"), true).unwrap().row_count(), 0);
        }
        assert!(bounded(&format!("update {table} set note = note where id = 1"), false).unwrap().rows_affected().is_some());

        let select = format!("select * from {table} order by id");
        let rs = ok(&engine, &conn, &select);
        let target = engine.editability(&conn, &rs).unwrap_or_else(|r| panic!("{}: {r}", cfg.dialect.label()));
        assert_eq!(target.key.len(), 1);

        // Update: name with a quote and an accent; note to NULL.
        let key = target.row_key(&rs, 0);
        let edit = RowEdit::Update {
            key,
            set: vec![(target.columns[1].clone().unwrap(), CellValue::Text("O'Hara ç".into())), (target.columns[2].clone().unwrap(), CellValue::Null)],
        };
        assert_eq!(futures::executor::block_on(engine.apply_edit(&conn, &target, edit)).unwrap().unwrap(), 1);

        // A key that matches nothing changes nothing and says so.
        let missing = RowEdit::Update { key: vec![(target.key[0].1.clone(), CellValue::Int(99))], set: vec![(target.columns[1].clone().unwrap(), CellValue::Text("never".into()))] };
        let err = futures::executor::block_on(engine.apply_edit(&conn, &target, missing)).unwrap().unwrap_err();
        assert!(format!("{err:#}").contains("0 rows"), "{err:#}");

        let insert = RowEdit::Insert { values: vec![(target.key[0].1.clone(), CellValue::Text("3".into())), (target.columns[1].clone().unwrap(), CellValue::Text("três".into()))] };
        futures::executor::block_on(engine.apply_edit(&conn, &target, insert)).unwrap().unwrap();

        let delete = RowEdit::Delete { key: target.row_key(&rs, 1) };
        futures::executor::block_on(engine.apply_edit(&conn, &target, delete)).unwrap().unwrap();

        let after = ok(&engine, &conn, &select);
        assert_eq!(names(&after), ["O'Hara ç", "três"], "{}", cfg.dialect.label());
        assert!(after.is_null(0, 2));

        // Pending changes go together: one that matches nothing undoes the
        // one before it; two good ones are both kept.
        let name = |row: usize, text: &str| RowEdit::Update { key: target.row_key(&after, row), set: vec![(target.columns[1].clone().unwrap(), CellValue::Text(text.into()))] };
        let missing = RowEdit::Update { key: vec![(target.key[0].1.clone(), CellValue::Int(99))], set: vec![(target.columns[1].clone().unwrap(), CellValue::Text("never".into()))] };
        let err = futures::executor::block_on(engine.apply_edits(&conn, &target, vec![name(0, "lost"), missing])).unwrap().unwrap_err();
        assert!(format!("{err:#}").contains("0 rows"), "{err:#}");
        assert_eq!(names(&ok(&engine, &conn, &select)), ["O'Hara ç", "três"], "{}: a failed batch kept a change", cfg.dialect.label());
        assert_eq!(futures::executor::block_on(engine.apply_edits(&conn, &target, vec![name(0, "a"), name(1, "b")])).unwrap().unwrap(), 2);
        assert_eq!(names(&ok(&engine, &conn, &select)), ["a", "b"], "{}", cfg.dialect.label());

        // Results that cannot map back to one row stay read-only.
        let joined = ok(&engine, &conn, &format!("select a.id from {table} a join {table} b on a.id = b.id"));
        assert!(engine.editability(&conn, &joined).is_err());
    }
}

fn config(dialect: Dialect, endpoint: &str, user: &str) -> ConnectionConfig {
    let mut c = ConnectionConfig::new(dialect);
    c.endpoint = endpoint.into();
    c.user = user.into();
    c
}

/// The same table name in two places: after the session moves to the other
/// one, an edit must reach the table that was read, or be refused.
fn follows_the_session(mut cfg: ConnectionConfig, password: &str, schemas: &[&str], setup: &[&str], moved: &str, expected: Option<&str>, cleanup: &[&str]) {
    let engine = engine();
    cfg.schemas = schemas.iter().map(|s| s.to_string()).collect();
    let conn = cfg.id.clone();
    let label = cfg.dialect.label();
    engine.save_connection(cfg, Some(password.to_string())).unwrap();
    struct Cleanup<'a>(&'a Engine, &'a str, &'a [&'a str]);
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            for sql in self.2 {
                let _ = run(self.0, self.1, sql);
            }
        }
    }
    let _cleanup = Cleanup(&engine, &conn, cleanup);
    for sql in cleanup {
        run(&engine, &conn, sql);
    }
    for sql in setup {
        ok(&engine, &conn, sql);
    }
    futures::executor::block_on(engine.refresh_metadata(&conn)).unwrap().unwrap();
    ok(&engine, &conn, moved);
    let rs = ok(&engine, &conn, "select * from omni_same");
    assert_eq!(rs.cell_text(0, 1).as_deref(), Some("moved"), "{label}");
    match (engine.editability(&conn, &rs), expected) {
        (Ok(target), Some(schema)) => {
            assert_eq!(target.schema, schema, "{label}");
            let edit = RowEdit::Update { key: target.row_key(&rs, 0), set: vec![(target.columns[1].clone().unwrap(), CellValue::Text("edited".into()))] };
            futures::executor::block_on(engine.apply_edit(&conn, &target, edit)).unwrap().unwrap();
            assert_eq!(ok(&engine, &conn, "select * from omni_same").cell_text(0, 1).as_deref(), Some("edited"), "{label}");
        }
        (Err(_), None) => {}
        (got, _) => panic!("{label}: {got:?}"),
    }
}

#[test]
fn edits_follow_the_session() {
    if !live() {
        return;
    }
    follows_the_session(
        config(Dialect::Postgres, "127.0.0.1:5432/omni_test", "omni"),
        "omni",
        &["public", "omni_other"],
        &[
            "create schema omni_other",
            "create table public.omni_same (id int primary key, name text)",
            "create table omni_other.omni_same (id int primary key, name text)",
            "insert into public.omni_same values (1, 'home')",
            "insert into omni_other.omni_same values (1, 'moved')",
        ],
        "set search_path = omni_other, public",
        Some("omni_other"),
        &["drop table if exists public.omni_same", "drop schema if exists omni_other cascade"],
    );
    // Temporary tables hide the real one and exist only in the tab's session.
    follows_the_session(
        config(Dialect::Postgres, "127.0.0.1:5432/omni_test", "omni"),
        "omni",
        &["public"],
        &["create table public.omni_same (id int primary key, name text)", "insert into public.omni_same values (1, 'home')"],
        "create temporary table omni_same as select 1 as id, 'moved' as name",
        None,
        &["drop table if exists pg_temp.omni_same", "drop table if exists public.omni_same"],
    );
    // Edits run in the connection's database, not where USE went.
    let mut mssql = config(Dialect::SqlServer, "127.0.0.1:1433/master", "sa");
    mssql.options.insert("trustServerCertificate".into(), OptionValue::Bool(true));
    follows_the_session(
        mssql,
        "Omni!2024",
        &["dbo"],
        &[
            "create table dbo.omni_same (id int primary key, name nvarchar(20))",
            "insert into dbo.omni_same values (1, 'home')",
            "create table tempdb.dbo.omni_same (id int primary key, name nvarchar(20))",
            "insert into tempdb.dbo.omni_same values (1, 'moved')",
        ],
        "use tempdb",
        None,
        &["use master", "drop table if exists master.dbo.omni_same", "drop table if exists tempdb.dbo.omni_same"],
    );
}

#[test]
fn postgres() {
    if live() {
        exercise(config(Dialect::Postgres, "127.0.0.1:5432/omni_test", "omni"), "omni", "public", "varchar");
    }
}

#[test]
fn mysql() {
    if live() {
        exercise(config(Dialect::MySql, "127.0.0.1:3306/omni_test", "omni"), "omni", "omni_test", "varchar");
    }
}

#[test]
fn mariadb() {
    if live() {
        exercise(config(Dialect::MariaDb, "127.0.0.1:3307/omni_test", "omni"), "omni", "omni_test", "varchar");
    }
}

#[test]
fn sqlserver() {
    if live() {
        let mut c = config(Dialect::SqlServer, "127.0.0.1:1433/master", "sa");
        c.options.insert("trustServerCertificate".into(), OptionValue::Bool(true));
        exercise(c, "Omni!2024", "dbo", "nvarchar");
    }
}

#[test]
fn oracle() {
    if live() {
        exercise(config(Dialect::Oracle, "127.0.0.1:1521/XEPDB1", "omni"), "omni", "OMNI", "varchar2");
    }
}
