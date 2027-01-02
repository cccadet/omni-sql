//! A dump runs again on an empty place: dumped through the engine, dropped,
//! and restored from the file on the docker/test-dbs fixtures.
//! Opt-in: `OMNI_SQL_LIVE=1 cargo test -p omni-engine --test live_dump`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use omni_core::{CancellationToken, ConnectionConfig, Dialect, OptionValue, ResultState};
use omni_engine::omni_store::Store;
use omni_engine::{DumpRequest, Engine};

fn live() -> bool {
    std::env::var("OMNI_SQL_LIVE").is_ok_and(|v| v == "1")
}

/// Runs a script; the first failure, if any.
fn script(engine: &Engine, conn: &str, sql: &str) -> Result<(), String> {
    let dialect = engine.connection(conn).unwrap().dialect;
    let count = omni_sql::split(sql, omni_sql::SqlDialect::get(dialect)).len();
    let run = engine.run(conn, "dump", sql, Arc::new(|| {}));
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let results = run.results.lock().clone();
        if let Some(r) = results.iter().find(|r| matches!(r.state(), ResultState::Failed(_))) {
            return Err(format!("{}: {:?}", r.sql, r.state()));
        }
        if results.len() == count && results.iter().all(|r| r.state().is_finished()) {
            return Ok(());
        }
        assert!(Instant::now() < deadline, "the script did not finish");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn rows(engine: &Engine, conn: &str, sql: &str) -> Vec<Vec<String>> {
    let rs = futures::executor::block_on(engine.run_bounded(conn, sql, 100, true, CancellationToken::new())).unwrap().unwrap();
    (0..rs.row_count()).map(|r| (0..rs.columns().len()).map(|c| rs.cell_text(r, c).unwrap_or_else(|| "NULL".into())).collect()).collect()
}

struct Case {
    config: ConnectionConfig,
    password: &'static str,
    schema: &'static str,
    /// `a_child` sorts before the `b_parent` it references.
    setup: &'static [&'static str],
    whole_schema: bool,
    upper: bool,
}

fn restores(case: Case, extra: impl Fn(&Engine, &str)) {
    let dir = std::env::temp_dir().join(format!("omni-dump-live-{}-{}", std::process::id(), case.config.dialect.id()));
    std::fs::create_dir_all(&dir).unwrap();
    static KEYRING: std::sync::Once = std::sync::Once::new();
    // Tests only: secrets go to a throwaway file, never the OS keyring.
    KEYRING.call_once(|| unsafe { std::env::set_var("OMNI_SQL_DEV_KEYRING_FILE", std::env::temp_dir().join(format!("omni-live-dump-keyring-{}.json", std::process::id()))) });
    let engine = Engine::with_store(Store::open_in_memory().unwrap()).unwrap();
    let (conn, label) = (case.config.id.clone(), case.config.dialect.label());
    engine.save_connection(case.config, Some(case.password.to_string())).unwrap();
    let place = |name: &str| format!("{}.{name}", case.schema);
    let clean = || {
        for what in ["view", "table"] {
            for name in ["omni_dump_v", "omni_dump_a_child", "omni_dump_b_parent"] {
                let _ = script(&engine, &conn, &format!("drop {what} {}", place(name)));
            }
        }
        if case.whole_schema {
            let _ = script(&engine, &conn, &format!("drop schema {} cascade", case.schema));
        }
    };
    clean();
    for sql in case.setup {
        script(&engine, &conn, sql).unwrap_or_else(|e| panic!("{label} setup: {e}"));
    }
    let read = |engine: &Engine| {
        (
            rows(engine, &conn, &format!("select id, parent_id, note from {} order by id", place("omni_dump_a_child"))),
            rows(engine, &conn, &format!("select id, name from {} order by id", place("omni_dump_v"))),
        )
    };
    let before = read(&engine);
    assert_eq!(before.0.len(), 2);
    let name = |n: &str| if case.upper { n.to_uppercase() } else { n.to_string() };
    let path = dir.join("dump.sql");
    let request = DumpRequest {
        schema: case.schema.into(),
        tables: vec![name("omni_dump_a_child"), name("omni_dump_b_parent")],
        views: vec![name("omni_dump_v")],
        whole_schema: case.whole_schema,
        structure: true,
        data: true,
        row_limit: None,
        path: path.clone(),
    };
    let summary = futures::executor::block_on(engine.dump(&conn, request, CancellationToken::new())).unwrap().unwrap_or_else(|e| panic!("{label} dump: {e:#}"));
    assert_eq!((summary.tables, summary.rows), (2, 4));
    clean();
    let text = std::fs::read_to_string(&path).unwrap();
    script(&engine, &conn, &text).unwrap_or_else(|e| panic!("{label} restore: {e}\n{text}"));
    assert_eq!(read(&engine), before, "{label}");
    // The foreign key and the index are back.
    let orphan = format!("insert into {} (id, parent_id, note) values (9, 99, 'orphan')", place("omni_dump_a_child"));
    assert!(script(&engine, &conn, &orphan).is_err(), "{label}: the foreign key was not restored\n{text}");
    let indexes = futures::executor::block_on(engine.indexes(&conn, case.schema, &name("omni_dump_a_child"))).unwrap().unwrap();
    assert!(indexes.iter().any(|i| i.name.eq_ignore_ascii_case("omni_dump_ix")), "{label}: {indexes:?}");
    extra(&engine, &conn);
    clean();
    std::fs::remove_dir_all(dir).ok();
}

fn config(dialect: Dialect, endpoint: &str, user: &str) -> ConnectionConfig {
    let mut c = ConnectionConfig::new(dialect);
    c.endpoint = endpoint.into();
    c.user = user.into();
    c
}

#[test]
fn postgres() {
    if !live() {
        return;
    }
    let case = Case {
        config: config(Dialect::Postgres, "127.0.0.1:5432/omni_test", "omni"),
        password: "omni",
        schema: "omni_dump",
        setup: &[
            "create schema omni_dump",
            "create table omni_dump.omni_dump_b_parent (id serial primary key, name varchar(40) not null default 'x' check (name <> ''), up int references omni_dump.omni_dump_b_parent (id), size int generated always as (length(name)) stored)",
            "create table omni_dump.omni_dump_a_child (id int generated always as identity primary key, parent_id int references omni_dump.omni_dump_b_parent (id) on delete cascade, note text)",
            "create index omni_dump_ix on omni_dump.omni_dump_a_child (parent_id)",
            "comment on column omni_dump.omni_dump_b_parent.name is 'It''s a name'",
            "insert into omni_dump.omni_dump_b_parent (name, up) values ('O''Hara ção', 2), ('two', null)",
            "insert into omni_dump.omni_dump_a_child (parent_id, note) values (1, 'line one' || chr(10) || 'line two'), (2, null)",
            "create view omni_dump.omni_dump_v as select c.id, p.name from omni_dump.omni_dump_a_child c join omni_dump.omni_dump_b_parent p on p.id = c.parent_id",
        ],
        whole_schema: true,
        upper: false,
    };
    // The self-reference inserts row 1 before row 2.
    restores(case, |engine, conn| {
        assert_eq!(rows(engine, conn, "select size from omni_dump.omni_dump_b_parent where id = 2"), [["3"]]);
        assert_eq!(rows(engine, conn, "select col_description('omni_dump.omni_dump_b_parent'::regclass, 2)"), [["It's a name"]]);
        // Serial and identity columns go on from where they were.
        script(engine, conn, "insert into omni_dump.omni_dump_b_parent (name) values ('three'); insert into omni_dump.omni_dump_a_child (parent_id) values (3)").unwrap();
        assert_eq!(rows(engine, conn, "select max(p.id), max(c.id) from omni_dump.omni_dump_b_parent p, omni_dump.omni_dump_a_child c"), [["3", "3"]]);
        assert!(script(engine, conn, "insert into omni_dump.omni_dump_b_parent (name) values ('')").is_err(), "the check is back");
    });
}

const MYSQL: &[&str] = &[
    "create table omni_test.omni_dump_b_parent (id int primary key, name varchar(40) not null comment 'It''s a name')",
    "create table omni_test.omni_dump_a_child (id int primary key auto_increment, parent_id int, note text, key omni_dump_ix (parent_id, id), constraint omni_dump_fk foreign key (parent_id) references omni_test.omni_dump_b_parent (id))",
    "insert into omni_test.omni_dump_b_parent values (1, 'O''Hara ção'), (2, 'two')",
    "insert into omni_test.omni_dump_a_child (parent_id, note) values (1, 'line one\\nline two'), (2, null)",
    "create view omni_test.omni_dump_v as select c.id, p.name from omni_test.omni_dump_a_child c join omni_test.omni_dump_b_parent p on p.id = c.parent_id",
];

#[test]
fn mysql() {
    if live() {
        restores(Case { config: config(Dialect::MySql, "127.0.0.1:3306/omni_test", "omni"), password: "omni", schema: "omni_test", setup: MYSQL, whole_schema: false, upper: false }, |_, _| {});
    }
}

#[test]
fn mariadb() {
    if live() {
        restores(Case { config: config(Dialect::MariaDb, "127.0.0.1:3307/omni_test", "omni"), password: "omni", schema: "omni_test", setup: MYSQL, whole_schema: false, upper: false }, |_, _| {});
    }
}

#[test]
fn sqlserver() {
    if !live() {
        return;
    }
    let mut config = config(Dialect::SqlServer, "127.0.0.1:1433/master", "sa");
    config.options.insert("trustServerCertificate".into(), OptionValue::Bool(true));
    let case = Case {
        config,
        password: "Omni!2024",
        schema: "dbo",
        setup: &[
            "create table dbo.omni_dump_b_parent (id int primary key, name nvarchar(40) not null)",
            "create table dbo.omni_dump_a_child (id int primary key, parent_id int constraint omni_dump_fk references dbo.omni_dump_b_parent (id) on delete cascade, note nvarchar(max))",
            "create index omni_dump_ix on dbo.omni_dump_a_child (parent_id)",
            "exec sp_addextendedproperty N'MS_Description', N'It''s a name', N'SCHEMA', N'dbo', N'TABLE', N'omni_dump_b_parent', N'COLUMN', N'name'",
            "insert into dbo.omni_dump_b_parent values (1, N'O''Hara ção'), (2, N'two')",
            "insert into dbo.omni_dump_a_child values (1, 1, N'line one' + char(10) + N'line two'), (2, 2, null)",
            "create view dbo.omni_dump_v as select c.id, p.name from dbo.omni_dump_a_child c join dbo.omni_dump_b_parent p on p.id = c.parent_id",
        ],
        whole_schema: false,
        upper: false,
    };
    restores(case, |engine, conn| {
        let sql = "select cast(value as nvarchar(100)) from sys.extended_properties where major_id = object_id('dbo.omni_dump_b_parent')";
        assert_eq!(rows(engine, conn, sql), [["It's a name"]]);
    });
}

#[test]
fn oracle() {
    if !live() {
        return;
    }
    let case = Case {
        config: config(Dialect::Oracle, "127.0.0.1:1521/XEPDB1", "omni"),
        password: "omni",
        schema: "OMNI",
        setup: &[
            "create table omni_dump_b_parent (id number(9) primary key, name varchar2(40) not null)",
            "create table omni_dump_a_child (id number(9) primary key, parent_id number(9) constraint omni_dump_fk references omni_dump_b_parent (id) on delete cascade, note varchar2(100))",
            "create index omni_dump_ix on omni_dump_a_child (parent_id)",
            "comment on column omni_dump_b_parent.name is 'It''s a name'",
            "insert into omni_dump_b_parent values (1, 'O''Hara ção')",
            "insert into omni_dump_b_parent values (2, 'two')",
            "insert into omni_dump_a_child values (1, 1, 'line one' || chr(10) || 'line two')",
            "insert into omni_dump_a_child values (2, 2, null)",
            "create view omni_dump_v as select c.id, p.name from omni_dump_a_child c join omni_dump_b_parent p on p.id = c.parent_id",
        ],
        whole_schema: false,
        upper: true,
    };
    restores(case, |engine, conn| {
        assert_eq!(rows(engine, conn, "select comments from user_col_comments where table_name = 'OMNI_DUMP_B_PARENT' and column_name = 'NAME'"), [["It's a name"]]);
    });
}
