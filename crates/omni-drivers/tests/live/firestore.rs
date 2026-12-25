use super::*;
use omni_core::{DocValue, ResultState, RunWarning};
use serde_json::{Value, json};

const EMULATOR: &str = "http://127.0.0.1:8087";

/// The emulator of the fixture. It checks no credentials and asks for no
/// composite indexes; the driver's unit tests cover those. Each test has a
/// project of its own, which the emulator creates.
struct Fixture {
    project: String,
    connection: Box<dyn omni_core::Connection>,
}

impl Fixture {
    async fn open(name: &str, warn_reads: &str) -> Self {
        let project = format!("omni-{name}-{}", std::process::id());
        let mut c = config(Dialect::Firestore, &project, "");
        c.options.insert("apiEndpoint".into(), OptionValue::Text(EMULATOR.into()));
        c.options.insert("warnReads".into(), OptionValue::Text(warn_reads.into()));
        let connection = omni_drivers::driver_for(Dialect::Firestore).unwrap().connect(&ConnectParams { config: c, password: None }).await.expect("connect");
        Self { project, connection }
    }

    async fn write(&self, documents: impl IntoIterator<Item = (String, Value)>) {
        let root = format!("projects/{}/databases/(default)/documents", self.project);
        let writes: Vec<Value> = documents.into_iter().map(|(path, fields)| json!({ "update": { "name": format!("{root}/{path}"), "fields": fields } })).collect();
        let http = reqwest::Client::new();
        for part in writes.chunks(400) {
            let answer = http.post(format!("{EMULATOR}/v1/{root}:commit")).bearer_auth("owner").json(&json!({ "writes": part })).send().await.unwrap();
            assert!(answer.status().is_success(), "{}", answer.text().await.unwrap());
        }
    }

    async fn run(&mut self, sql: &str) -> anyhow::Result<ResultSet> {
        self.run_limited(sql, usize::MAX).await
    }

    async fn run_limited(&mut self, sql: &str, rows: usize) -> anyhow::Result<ResultSet> {
        let rs = ResultSet::with_budget(sql, usize::MAX, rows);
        self.connection.execute(sql, &rs, &CancellationToken::new()).await.map(|()| rs)
    }

    /// The first column of the result, joined.
    async fn ids(&mut self, sql: &str) -> String {
        let rs = self.run(sql).await.unwrap_or_else(|e| panic!("{sql}: {e:#}"));
        (0..rs.row_count()).map(|r| rs.cell_text(r, 0).unwrap_or_default()).collect::<Vec<_>>().join(" ")
    }
}

#[tokio::test]
async fn firestore_documents_filters_and_aggregates() {
    if !live_engine("firestore") {
        return;
    }
    let mut f = Fixture::open("docs", "10000").await;
    let s = |v: &str| json!({ "stringValue": v });
    let i = |v: i64| json!({ "integerValue": v.to_string() });
    f.write([
        ("users/ana".into(), json!({ "name": s("Ana"), "age": i(30), "vip": { "booleanValue": true }, "since": { "timestampValue": "2024-02-29T10:11:12.123456Z" },
            "tags": { "arrayValue": { "values": [s("a"), s("b")] } }, "address": { "mapValue": { "fields": { "city": s("São Paulo"), "zip.code": i(1) } } } })),
        ("users/bia".into(), json!({ "name": s("Bia"), "age": i(9007199254740993), "tags": { "arrayValue": { "values": [s("b")] } }, "gone": { "nullValue": null } })),
        ("users/caio".into(), json!({ "name": s("Caio"), "score": { "doubleValue": 1.5 } })),
        ("users/ana/orders/1".into(), json!({ "total": i(10) })),
        ("users/ana/orders/2".into(), json!({ "total": { "doubleValue": 2.5 } })),
        ("users/bia/orders/3".into(), json!({ "total": i(5) })),
    ])
    .await;

    let rs = f.run("SELECT __name__, name, age, address.city AS city, address, tags, since FROM users ORDER BY name").await.unwrap();
    let row = |r: usize| (0..7).map(|c| rs.cell_text(r, c).unwrap_or("NULL".into())).collect::<Vec<_>>();
    // Only the documents with every field of ORDER BY; other fields may be missing.
    assert_eq!(row(0), ["ana", "Ana", "30", "São Paulo", r#"{"city":"São Paulo","zip.code":1}"#, r#"["a","b"]"#, "2024-02-29T10:11:12.123456Z"]);
    assert_eq!((rs.row_count(), row(1)[2].as_str(), row(1)[3].as_str()), (3, "9007199254740993", "NULL"));
    let types: Vec<String> = rs.columns().into_iter().map(|c| c.data_type).collect();
    assert_eq!(types, ["STRING", "STRING", "INTEGER", "STRING", "MAP", "STRING[]", "TIMESTAMP"]);
    let documents = rs.documents().expect("the document view");
    assert!(matches!(&documents[0], DocValue::Object(o) if o[0].0 == "__name__"), "{:?}", documents[0]);

    for (sql, ids) in [
        ("SELECT * FROM users WHERE __name__ = 'bia'", "bia"),
        ("SELECT * FROM users WHERE __name__ > 'ana'", "bia caio"),
        ("SELECT * FROM users WHERE address.city = 'São Paulo' AND vip", "ana"),
        ("SELECT * FROM users WHERE since >= TIMESTAMP '2024-02-29 10:11:12' AND since < TIMESTAMP '2024-03-01'", "ana"),
        ("SELECT * FROM users WHERE since = '2024-02-29T10:11:12.123456Z'", ""),
        ("SELECT * FROM users WHERE ARRAY_CONTAINS(tags, 'b')", "ana bia"),
        ("SELECT * FROM users WHERE name LIKE 'B%' OR age = 30 ORDER BY name DESC", "bia ana"),
        ("SELECT * FROM users WHERE name NOT IN ('Ana', 'Bia')", "caio"),
        ("SELECT * FROM users WHERE gone IS NULL", "bia"),
        ("SELECT * FROM users ORDER BY age DESC", "bia ana"),
        ("SELECT * FROM users ORDER BY name LIMIT 1 OFFSET 1", "bia"),
        ("SELECT * FROM \"(default)\".\"users/ana/orders\"", "1 2"),
        ("SELECT * FROM \"*/orders\" ORDER BY total", "users/ana/orders/2 users/bia/orders/3 users/ana/orders/1"),
    ] {
        assert_eq!(f.ids(sql).await, ids, "{sql}");
    }

    let rs = f.run("SELECT COUNT(*) AS n, SUM(total) AS t, AVG(total) FROM \"*/orders\"").await.unwrap();
    assert_eq!((rs.cell_text(0, 0).as_deref(), rs.cell_text(0, 1).as_deref()), (Some("3"), Some("17.5")));
    assert!(rs.documents().is_none());
    let rs = f.run("SELECT AVG(age) FROM users WHERE name = 'nobody'").await.unwrap();
    assert!(rs.is_null(0, 0));

    let e = f.run("DELETE FROM users").await.unwrap_err();
    assert!(format!("{e:#}").contains("only reads"), "{e:#}");
    f.connection.ping().await.expect("usable after an error");
}

#[tokio::test]
async fn firestore_pages_catalog_and_checks() {
    if !live_engine("firestore") {
        return;
    }
    let mut f = Fixture::open("pages", "1000").await;
    // Equal values across pages: the cursor needs the document's name too.
    f.write((0..1500).map(|n| (format!("t/d{n:04}"), json!({ "n": { "integerValue": (n % 3).to_string() } })))).await;

    let rs = f.run("SELECT __name__, n FROM t ORDER BY n DESC").await.unwrap();
    let ids: std::collections::BTreeSet<_> = (0..rs.row_count()).filter_map(|r| rs.cell_text(r, 0)).collect();
    assert_eq!((rs.row_count(), ids.len(), rs.state()), (1500, 1500, ResultState::Running));
    assert_eq!((rs.cell_text(0, 1).as_deref(), rs.cell_text(1499, 0).as_deref()), (Some("2"), Some("d0000")));
    let rs = f.run_limited("SELECT * FROM t OFFSET 1000", 450).await.unwrap();
    assert_eq!((rs.row_count(), rs.state(), rs.cell_text(449, 0).as_deref()), (450, ResultState::Truncated, Some("d1449")));
    let rs = f.run("SELECT * FROM t LIMIT 120").await.unwrap();
    assert_eq!((rs.row_count(), rs.state()), (120, ResultState::Running), "a LIMIT is not a cut");

    assert_eq!(f.connection.list_schemas().await.unwrap(), ["(default)"]);
    let meta = f.connection.introspect(&[]).await.unwrap();
    assert_eq!((meta[0].name.as_str(), meta[0].relations[0].name.as_str(), meta[0].relations[0].columns.len()), ("(default)", "t", 0));
    let columns = f.connection.sample("(default)", "t").await.unwrap();
    assert_eq!(columns.iter().map(|c| (c.name.as_str(), c.data_type.as_str(), c.is_primary_key)).collect::<Vec<_>>(), [("__name__", "STRING", true), ("n", "INTEGER", false)]);
    assert_eq!(f.connection.count_rows("(default)", "t").await.unwrap(), 1500);

    let warned = [RunWarning::ManyReads { at_least: 1000 }];
    assert_eq!(f.connection.preflight("SELECT * FROM t", 10_000, None).await.unwrap(), warned);
    assert!(f.connection.preflight("SELECT * FROM t WHERE n = 1", 10_000, None).await.unwrap().is_empty());
    assert!(f.connection.preflight("SELECT * FROM t LIMIT 10", 10_000, None).await.unwrap().is_empty());
}

#[tokio::test]
async fn firestore_cancels() {
    if !live_engine("firestore") {
        return;
    }
    let mut f = Fixture::open("cancel", "1000").await;
    f.write([("t/a".into(), json!({}))]).await;
    let token = CancellationToken::new();
    token.cancel();
    let rs = ResultSet::new("");
    assert!(f.connection.execute("SELECT * FROM t", &rs, &token).await.is_err());
    assert_eq!(f.ids("SELECT * FROM t").await, "a");
}
