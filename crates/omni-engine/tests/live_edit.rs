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

/// A result read before its connection moved to another database: applying
/// its edits there would change rows nobody looked at. Always runs (SQLite).
#[test]
fn edits_stay_in_the_database_they_were_read_from() {
    let engine = engine();
    let dir = std::env::temp_dir().join(format!("omni-edit-moved-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = |name: &str| dir.join(name).display().to_string();
    let mut cfg = config(Dialect::Sqlite, &path("a.db"), "");
    let conn = cfg.id.clone();
    let setup = "create table t (id integer primary key, name text)";
    for file in ["b.db", "a.db"] {
        cfg.endpoint = path(file);
        std::fs::File::create(&cfg.endpoint).unwrap();
        engine.save_connection(cfg.clone(), None).unwrap();
        ok(&engine, &conn, setup);
        ok(&engine, &conn, "insert into t values (1, 'home')");
    }
    futures::executor::block_on(engine.refresh_metadata(&conn)).unwrap().unwrap();
    let rs = ok(&engine, &conn, "select * from t");
    let target = engine.editability(&conn, &rs).unwrap();
    let rename = || RowEdit::Update { key: target.row_key(&rs, 0), set: vec![("name".into(), CellValue::Text("moved".into()))] };

    cfg.endpoint = path("b.db");
    engine.save_connection(cfg.clone(), None).unwrap();
    let err = futures::executor::block_on(engine.apply_edit(&conn, &target, rename())).unwrap().unwrap_err();
    assert!(err.is::<omni_engine::SourceChanged>(), "{err:#}");
    assert_eq!(names(&ok(&engine, &conn, "select * from t")), ["home"]);

    // Back where it was read, the same edit applies.
    cfg.endpoint = path("a.db");
    engine.save_connection(cfg, None).unwrap();
    assert_eq!(futures::executor::block_on(engine.apply_edit(&conn, &target, rename())).unwrap().unwrap(), 1);
    engine.disconnect(&conn);
    std::fs::remove_dir_all(&dir).ok();
}

/// What the table dialogs write runs on the database: every suggested default,
/// then a type change, a new column with a default and a new NOT NULL.
fn table_sql(cfg: ConnectionConfig, password: &str, schema: &str) {
    use omni_sql::table_ddl::{alter_table_sql, create_table_sql, default_options, type_options, DraftColumn};
    let (engine, d, conn) = (engine(), cfg.dialect, cfg.id.clone());
    let mut cfg = cfg;
    cfg.schemas = vec![schema.to_string()];
    engine.save_connection(cfg, Some(password.to_string())).unwrap();
    let column = |name: &str, data_type: &str, default: &str, primary_key: bool| DraftColumn {
        original: None,
        name: name.into(),
        data_type: data_type.into(),
        nullable: !primary_key,
        primary_key,
        default_value: default.into(),
    };
    let int = type_options(d)[0];
    let text = if d == Dialect::Oracle { "VARCHAR2(255)" } else { "varchar(255)" };
    let id = format!("{}", omni_engine::omni_store::now_ms() % 1_000_000_000);
    let table = format!("omni_ddl_{id}");
    let name = format!("{schema}.{table}");
    // Oracle takes one statement at a time, without the semicolon.
    let exec = |sql: &str| {
        for s in sql.split(";\n") {
            ok(&engine, &conn, s.trim_end_matches(';'));
        }
    };
    for default in default_options(d).iter().filter(|o| !o.contains("sequence_name")) {
        let data_type = match *default {
            "true" | "false" if d == Dialect::Postgres => "boolean",
            "0" | "1" | "true" | "false" => int,
            "CURRENT_DATE" => "date",
            "CURRENT_TIMESTAMP" if d != Dialect::Sqlite => "timestamp",
            "gen_random_uuid()" => "uuid",
            "NEWID()" | "NEWSEQUENTIALID()" => "uniqueidentifier",
            "GETDATE()" | "SYSDATETIME()" => "datetime2",
            "SYSDATE" | "SYSTIMESTAMP" => "TIMESTAMP",
            "SYS_GUID()" => "RAW(16)",
            _ => text,
        };
        exec(&create_table_sql(d, schema, &table, &[column("id", int, "", true), column("c", data_type, default, false)]));
        ok(&engine, &conn, &format!("drop table {name}"));
    }

    let key = match d {
        Dialect::MySql | Dialect::MariaDb => "int auto_increment primary key comment 'chave, a (b)'",
        Dialect::Oracle => "number(5) primary key",
        _ => "int primary key",
    };
    ok(&engine, &conn, &format!("create table {name} (id {key}, s {text} default 'it''s' not null, n {int})"));
    futures::executor::block_on(engine.refresh_metadata(&conn)).unwrap().unwrap();
    let catalog = engine.catalog(&conn);
    let relation = catalog.schemas.iter().flat_map(|s| &s.relations).find(|r| r.name.eq_ignore_ascii_case(&table)).unwrap().clone();
    let ddl = futures::executor::block_on(engine.definition(&conn, omni_core::DefinitionKind::Table, &catalog.schemas[0].name, &relation.name)).unwrap().ok();
    let mut draft: Vec<DraftColumn> = relation
        .columns
        .iter()
        .map(|c| DraftColumn {
            original: Some(c.name.clone()),
            name: c.name.clone(),
            data_type: c.data_type.clone(),
            nullable: c.nullable && !c.is_primary_key,
            primary_key: c.is_primary_key,
            default_value: c.default_value.clone().unwrap_or_default(),
        })
        .collect();
    // SQL Server cannot change a key column's type; the text column does there.
    if matches!(d, Dialect::MySql | Dialect::MariaDb) {
        draft[0].data_type = "bigint".into();
    }
    draft[1].data_type = if d == Dialect::Oracle { "VARCHAR2(300)".into() } else { "varchar(300)".into() };
    draft[2].nullable = false;
    let mut added = column("added", int, "7", false);
    added.nullable = false;
    draft.push(added);
    let sql = alter_table_sql(d, &catalog.schemas[0].name, &relation.name, &relation.columns, &draft, None, ddl.as_deref());
    // SQL Server binds a default to the column by name: only the type changes.
    exec(&sql);
    if matches!(d, Dialect::MySql | Dialect::MariaDb) {
        ok(&engine, &conn, &format!("insert into {name} (n) values (1)"));
        let rs = ok(&engine, &conn, &format!("select id, s, n, added from {name}"));
        assert_eq!((rs.cell_text(0, 0), rs.cell_text(0, 1), rs.cell_text(0, 3)), (Some("1".into()), Some("it's".into()), Some("7".into())), "{sql}");
        let after = futures::executor::block_on(engine.definition(&conn, omni_core::DefinitionKind::Table, &catalog.schemas[0].name, &relation.name)).unwrap().unwrap();
        assert!(after.contains("AUTO_INCREMENT") && after.contains("chave, a (b)"), "{after}");
    }
    ok(&engine, &conn, &format!("drop table {name}"));
    engine.delete_connection(&conn).ok();
}

#[test]
fn table_dialog_sql_runs_postgres_mysql_mariadb() {
    if live() {
        table_sql(config(Dialect::Postgres, "127.0.0.1:5432/omni_test", "omni"), "omni", "public");
        table_sql(config(Dialect::MySql, "127.0.0.1:3306/omni_test", "omni"), "omni", "omni_test");
        table_sql(config(Dialect::MariaDb, "127.0.0.1:3307/omni_test", "omni"), "omni", "omni_test");
    }
}

#[test]
fn table_dialog_sql_runs_mssql_oracle() {
    if live() {
        let mut mssql = config(Dialect::SqlServer, "127.0.0.1:1433/master", "sa");
        mssql.options.insert("trustServerCertificate".into(), OptionValue::Bool(true));
        table_sql(mssql, "Omni!2024", "dbo");
        table_sql(config(Dialect::Oracle, "127.0.0.1:1521/XEPDB1", "omni"), "omni", "OMNI");
    }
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
