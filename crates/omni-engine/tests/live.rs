//! The engine against the databases of docker-compose.engines.yml.
//! Opt-in: `OMNI_SQL_LIVE=1 OMNI_SQL_LIVE_ENGINES=firestore cargo test --workspace --test live firestore`.

mod firestore {
    use std::io::{Read as _, Write as _};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use omni_core::{ConnectionConfig, Dialect, OptionValue, RelationMeta, ResultState, RunWarning};
    use omni_engine::Engine;
    use omni_engine::omni_store::Store;

    fn block<T>(rx: futures::channel::oneshot::Receiver<anyhow::Result<T>>) -> T {
        futures::executor::block_on(rx).unwrap().unwrap_or_else(|e| panic!("{e:#}"))
    }

    fn write(project: &str, count: usize) {
        let root = format!("projects/{project}/databases/(default)/documents");
        let writes: Vec<_> = (0..count).map(|n| serde_json::json!({ "update": { "name": format!("{root}/users/u{n}"), "fields": { "age": { "integerValue": n.to_string() } } } })).collect();
        let body = serde_json::json!({ "writes": writes }).to_string();
        let mut stream = std::net::TcpStream::connect("127.0.0.1:8087").expect("the Firestore emulator");
        write!(stream, "POST /v1/{root}:commit HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer owner\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        // The emulator keeps the connection open: the status line is enough.
        stream.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        let mut answer = [0; 512];
        let n = stream.read(&mut answer).unwrap();
        assert!(answer.starts_with(b"HTTP/1.1 200"), "{}", String::from_utf8_lossy(&answer[..n]));
    }

    #[test]
    fn firestore_fields_and_counts_are_read_once_and_kept() {
        let named = std::env::var("OMNI_SQL_LIVE_ENGINES").is_ok_and(|v| v.split(',').any(|e| e.trim() == "firestore"));
        if !named || std::env::var("OMNI_SQL_LIVE").as_deref() != Ok("1") {
            return;
        }
        let project = format!("omni-engine-{}", std::process::id());
        write(&project, 30);
        let engine = Engine::with_store(Store::open_in_memory().unwrap()).unwrap();
        let mut c = ConnectionConfig::new(Dialect::Firestore);
        let id = c.id.clone();
        c.endpoint = project;
        c.options.insert("apiEndpoint".into(), OptionValue::Text("http://127.0.0.1:8087".into()));
        c.options.insert("warnReads".into(), OptionValue::Text("25".into()));
        engine.save_connection(c, None).unwrap();
        let users = || -> RelationMeta { engine.catalog(&id).schemas[0].relations[0].clone() };

        assert_eq!(block(engine.refresh_metadata(&id)), 1);
        assert!(users().columns.is_empty(), "listing reads no document");

        // A result with every field teaches them, without another read.
        let run = engine.run_limited(&id, "tab", "SELECT * FROM users", 10, Arc::new(|| {}));
        let deadline = Instant::now() + Duration::from_secs(60);
        while !run.results.lock().last().is_some_and(|r| r.state().is_finished()) {
            assert!(Instant::now() < deadline, "the query did not finish");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(run.results.lock()[0].state(), ResultState::Truncated);
        let fields: Vec<_> = users().columns.iter().map(|c| (c.name.clone(), c.data_type.clone())).collect();
        assert_eq!(fields, [("__name__".into(), "STRING".into()), ("age".into(), "INTEGER".into())]);

        assert_eq!(block(engine.update_statistics(&id, "(default)", "users")), 30);
        let stats = users().stats.expect("counted");
        assert_eq!((stats.rows, stats.indexes), (30, None), "the emulator lists no indexes");
        block(engine.refresh_metadata(&id));
        assert_eq!((users().columns.len(), users().stats.map(|s| s.rows)), (2, Some(30)), "a refresh keeps them");

        assert_eq!(block(engine.preflight(&id, "SELECT * FROM users", 1000)), [RunWarning::ManyReads { at_least: 30 }]);
        assert!(block(engine.preflight(&id, "SELECT * FROM users", 10)).is_empty());
    }
}
