//! IBM Db2 for Linux, UNIX and Windows, over the JDBC bridge ([`crate::jdbc`])
//! with IBM's driver, which its licence keeps out of this app: the user
//! chooses the jar. The bridge runs statements; this driver adds the catalog
//! (SYSCAT), transactions, plans and the read-only mode.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use omni_core::{
    CancellationToken, ColumnMeta, ColumnRef, ConnectParams, Connection, ConstraintKind, DefinitionKind, Dialect, Driver, FunctionKind, FunctionMeta,
    IndexMeta, Plan, PlanFormat, RelationKind, RelationMeta, ResultSet, SchemaMeta,
};
use serde_json::{Value, json};

use crate::endpoint::parse_host_endpoint;
use crate::hana::shared::{self, Catalog, Control, Row, Tx, cell, literal};
use crate::jdbc::{self, JdbcConnection};

const DEFAULT_PORT: u16 = 50000;
const DRIVER_CLASS: &str = "com.ibm.db2.jcc.DB2Driver";
/// Includes starting the JVM, the first time; the driver's own limit is 15 s.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const QUERIES: &[&str] = &["SELECT", "WITH", "VALUES"];
const EXPLAINABLE: &[&str] = &["SELECT", "WITH", "VALUES", "INSERT", "UPDATE", "DELETE", "MERGE"];
/// Creates the tables EXPLAIN writes to. It changes the database, so the user runs it.
const CREATE_EXPLAIN_TABLES: &str =
    "CALL SYSPROC.SYSINSTALLOBJECTS('EXPLAIN', 'C', CAST(NULL AS VARCHAR(128)), CAST(NULL AS VARCHAR(128)))";
/// The key the explain tables share.
const EXPLAIN_KEY: &[&str] =
    &["EXPLAIN_REQUESTER", "EXPLAIN_TIME", "SOURCE_NAME", "SOURCE_SCHEMA", "SOURCE_VERSION", "EXPLAIN_LEVEL", "STMTNO", "SECTNO"];

/// What opens a session, again after one is lost.
struct Target {
    config_id: String,
    /// The bridge's `connect` request, without the properties of the mode.
    request: Value,
    url: String,
    schema: Option<String>,
    read_only: bool,
}

impl Target {
    fn new(params: &ConnectParams) -> Result<Self> {
        let config = &params.config;
        let jar = config.option_str("driverJar").ok_or_else(|| anyhow!("Choose the Db2 driver .jar (IBM's jcc, from com.ibm.db2:jcc on Maven Central)"))?;
        let tls = config.option_bool("tls").unwrap_or(false);
        let trust = tls && config.option_bool("trustServerCertificate").unwrap_or(false);
        let (host, port, url) = url(&config.endpoint, tls, trust)?;
        let mut request = json!({
            "jarPath": jar,
            "driverClassName": DRIVER_CLASS,
            "user": (!config.user.is_empty()).then_some(&config.user),
            "password": params.password,
        });
        if trust {
            // The driver cannot skip the check; it can be given the certificate to trust.
            request["trustServer"] = json!({ "host": host, "port": port, "property": "sslCertLocation" });
        }
        Ok(Self {
            config_id: config.id.clone(),
            request,
            url,
            schema: config.option_str("schema").map(str::to_string),
            read_only: config.option_bool("readOnly").unwrap_or(false),
        })
    }

    async fn open(&self, schema: Option<&str>, read_only: bool) -> Result<JdbcConnection> {
        let mut request = self.request.clone();
        request["jdbcUrl"] = json!(if read_only { format!("{}readOnly=true;", self.url) } else { self.url.clone() });
        let mut conn = tokio::time::timeout(CONNECT_TIMEOUT, jdbc::open(&self.config_id, request))
            .await
            .map_err(|_| anyhow!("Db2 did not answer in {} s", CONNECT_TIMEOUT.as_secs()))?
            .map_err(login_error)?;
        conn.binary = true;
        check_server(&conn.product, &conn.version)?;
        if let Some(schema) = schema {
            run(&mut conn, &format!("SET CURRENT SCHEMA = {}", literal(schema))).await?;
        }
        Ok(conn)
    }
}

/// Host, port and JDBC URL. The host and the database are checked: a `:` or
/// `;` in them would add properties to the URL.
fn url(endpoint: &str, tls: bool, trust: bool) -> Result<(String, u16, String)> {
    let endpoint = parse_host_endpoint(endpoint);
    let host = endpoint.host;
    let ipv6 = host.parse::<std::net::Ipv6Addr>().is_ok();
    if !ipv6 && !host.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')) {
        bail!("invalid Db2 host: an address is host:port/DATABASE");
    }
    let database = endpoint.database.ok_or_else(|| anyhow!("Db2 needs a database: host:port/DATABASE"))?;
    if !database.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '$' | '#' | '@')) {
        bail!("invalid Db2 database name: an address is host:port/DATABASE, without properties");
    }
    let port = endpoint.port.unwrap_or(DEFAULT_PORT);
    // Without the first property an error is only its SQLCODE.
    let mut url = format!(
        "jdbc:db2://{}:{port}/{database}:retrieveMessagesFromServerOnGetMessage=true;loginTimeout=15;",
        if ipv6 { format!("[{host}]") } else { host.clone() }
    );
    if tls {
        url.push_str("sslConnection=true;");
    }
    if trust {
        url.push_str("sslClientHostnameValidation=OFF;");
    }
    Ok((host, port, url))
}

/// The SQLSTATE the bridge puts at the end of an error.
fn sql_state(e: &anyhow::Error) -> Option<String> {
    let text = e.to_string();
    let (_, state) = text.rsplit_once("(SQLSTATE ")?;
    Some(state.trim_end_matches(')').to_string())
}

fn state_starts(e: &anyhow::Error, class: &str) -> bool {
    sql_state(e).is_some_and(|s| s.starts_with(class))
}

fn login_error(e: anyhow::Error) -> anyhow::Error {
    if state_starts(&e, "28") { anyhow!("authentication failed: {e}") } else { e }
}

/// Db2 for z/OS and for i answer the same driver with another catalog.
fn check_server(product: &str, version: &str) -> Result<()> {
    let other = if version.starts_with("DSN") {
        "Db2 for z/OS"
    } else if version.starts_with("QSQ") || product.starts_with("AS") {
        "Db2 for i"
    } else {
        return Ok(());
    };
    bail!("this server is {other}; this connection type only supports Db2 for Linux, UNIX and Windows. Use a JDBC connection with the same driver .jar")
}

pub struct Db2Driver;

#[async_trait]
impl Driver for Db2Driver {
    async fn connect(&self, params: &ConnectParams) -> Result<Box<dyn Connection>> {
        let target = Target::new(params)?;
        let conn = target.open(target.schema.as_deref(), target.read_only).await?;
        Ok(Box::new(Db2Connection { target, conn: Some(conn), tx: Tx::None, stateful: false, lost: false }))
    }
}

pub struct Db2Connection {
    target: Target,
    /// None while a statement runs, and after one that did not end.
    conn: Option<JdbcConnection>,
    tx: Tx,
    /// A statement may have left something in the session (registers, temporary tables).
    stateful: bool,
    /// A session with a transaction or state was replaced; the next statement must say so.
    lost: bool,
}

/// Runs a statement of the driver itself.
async fn run(conn: &mut JdbcConnection, sql: &str) -> Result<ResultSet> {
    let rs = ResultSet::with_budget(sql, usize::MAX, usize::MAX);
    conn.execute(sql, &rs, &CancellationToken::new()).await?;
    Ok(rs)
}

async fn rows(conn: &mut JdbcConnection, sql: &str) -> Result<Vec<Row>> {
    let rs = run(conn, sql).await?;
    let columns = rs.columns().len();
    // Some catalog columns are CHAR, padded with blanks.
    Ok((0..rs.row_count()).map(|r| (0..columns).map(|c| rs.cell_text(r, c).map(|t| t.trim_end().to_string())).collect()).collect())
}

impl Db2Connection {
    /// The session, or a new one when it was lost.
    async fn checkout(&mut self) -> Result<JdbcConnection> {
        if let Some(conn) = self.conn.take().filter(JdbcConnection::alive) {
            return Ok(conn);
        }
        self.lost |= self.stateful || self.tx != Tx::None;
        (self.stateful, self.tx) = (false, Tx::None);
        self.target.open(self.target.schema.as_deref(), self.target.read_only).await
    }

    /// Keeps the session unless it is busy or its connection is gone.
    fn put_back<T>(&mut self, conn: JdbcConnection, result: &Result<T>) {
        if !conn.stuck && !result.as_ref().is_err_and(|e| state_starts(e, "08")) {
            self.conn = Some(conn);
        }
    }

    async fn rows(&mut self, sql: &str) -> Result<Vec<Row>> {
        let mut conn = self.checkout().await?;
        let result = rows(&mut conn, sql).await;
        self.put_back(conn, &result);
        result
    }

    async fn control(&mut self, conn: &JdbcConnection, control: Control, out: &ResultSet) -> Result<()> {
        match (control, self.tx) {
            (Control::Begin, Tx::None) => {
                conn.transaction("begin").await?;
                self.tx = Tx::Open;
            }
            (Control::Begin, Tx::Open) => out.add_message("a transaction is already open"),
            (Control::Begin, Tx::RolledBack) => bail!(shared::ROLLED_BACK),
            (Control::Commit | Control::Rollback, Tx::None) => out.add_message("no transaction is open"),
            (Control::Commit, Tx::Open) => {
                self.tx = Tx::None;
                if let Err(e) = conn.transaction("commit").await {
                    // The bridge undid the work; this turns autocommit on again.
                    let _ = conn.transaction("rollback").await;
                    return Err(e);
                }
            }
            (Control::Commit | Control::Rollback, was) => {
                self.tx = Tx::None;
                conn.transaction("rollback").await?;
                if (control, was) == (Control::Commit, Tx::RolledBack) {
                    bail!("nothing was committed: the server had already rolled the transaction back");
                }
            }
        }
        Ok(())
    }

    /// Relations with their columns and keys. `filter` writes the condition
    /// for a schema and a table column.
    async fn relations(&mut self, filter: impl Fn(&str, &str) -> String) -> Result<Catalog> {
        let mut catalog = Catalog::default();
        let sql = format!(
            "SELECT TABSCHEMA, TABNAME, TYPE, REMARKS FROM SYSCAT.TABLES WHERE {} AND TYPE IN ('T','U','S','N','G','V','W','A') WITH UR",
            filter("TABSCHEMA", "TABNAME")
        );
        for mut r in self.rows(&sql).await? {
            let kind = if matches!(r[2].as_deref(), Some("V" | "W")) { RelationKind::View } else { RelationKind::Table };
            catalog.relation(cell(&mut r, 0), cell(&mut r, 1), kind, cell(&mut r, 3));
        }
        let columns = "C.COLNAME, C.COLNO, C.TYPESCHEMA, C.TYPENAME, C.LENGTH, C.SCALE, C.STRINGUNITSLENGTH, C.CODEPAGE, C.NULLS, C.\"DEFAULT\", C.REMARKS";
        // An alias has no columns of its own: it shows those of its table.
        let sql = format!(
            "SELECT C.TABSCHEMA, C.TABNAME, {columns} FROM SYSCAT.COLUMNS C WHERE {} AND C.HIDDEN <> 'S' \
             UNION ALL SELECT A.TABSCHEMA, A.TABNAME, {columns} FROM SYSCAT.TABLES A JOIN SYSCAT.COLUMNS C ON C.TABSCHEMA = A.BASE_TABSCHEMA \
             AND C.TABNAME = A.BASE_TABNAME WHERE A.TYPE = 'A' AND {} AND C.HIDDEN <> 'S' ORDER BY 1, 2, 4 WITH UR",
            filter("C.TABSCHEMA", "C.TABNAME"),
            filter("A.TABSCHEMA", "A.TABNAME")
        );
        for mut r in self.rows(&sql).await? {
            let column = ColumnMeta {
                name: cell(&mut r, 2),
                data_type: type_of(&mut r, 4),
                nullable: cell(&mut r, 10) != "N",
                is_primary_key: false,
                default_value: r[11].take(),
                description: r[12].take().filter(|d| !d.is_empty()),
                foreign_key_to: None,
                fields: vec![],
            };
            catalog.column(&cell(&mut r, 0), &cell(&mut r, 1), column);
        }
        let sql = format!(
            "SELECT C.TABSCHEMA, C.TABNAME, C.CONSTNAME, C.TYPE, K.COLNAME, K.COLSEQ FROM SYSCAT.TABCONST C JOIN SYSCAT.KEYCOLUSE K \
             ON K.CONSTNAME = C.CONSTNAME AND K.TABSCHEMA = C.TABSCHEMA AND K.TABNAME = C.TABNAME WHERE {} AND C.TYPE IN ('P','U') ORDER BY 1, 2, 3, 6 WITH UR",
            filter("C.TABSCHEMA", "C.TABNAME")
        );
        for mut r in self.rows(&sql).await? {
            let kind = if cell(&mut r, 3) == "P" { ConstraintKind::Primary } else { ConstraintKind::Unique };
            catalog.key(&cell(&mut r, 0), &cell(&mut r, 1), cell(&mut r, 2), kind, cell(&mut r, 4), None);
        }
        for mut r in self.foreign_keys(&filter("R.TABSCHEMA", "R.TABNAME")).await? {
            let target = ColumnRef { schema: cell(&mut r, 4), table: cell(&mut r, 5), column: cell(&mut r, 6) };
            catalog.key(&cell(&mut r, 0), &cell(&mut r, 1), cell(&mut r, 2), ConstraintKind::Foreign, cell(&mut r, 3), Some(target));
        }
        Ok(catalog)
    }

    async fn foreign_keys(&mut self, filter: &str) -> Result<Vec<Row>> {
        self.rows(&format!(
            "SELECT R.TABSCHEMA, R.TABNAME, R.CONSTNAME, FK.COLNAME, R.REFTABSCHEMA, R.REFTABNAME, PK.COLNAME, R.DELETERULE, R.UPDATERULE, FK.COLSEQ \
             FROM SYSCAT.REFERENCES R JOIN SYSCAT.KEYCOLUSE FK ON FK.CONSTNAME = R.CONSTNAME AND FK.TABSCHEMA = R.TABSCHEMA AND FK.TABNAME = R.TABNAME \
             JOIN SYSCAT.KEYCOLUSE PK ON PK.CONSTNAME = R.REFKEYNAME AND PK.TABSCHEMA = R.REFTABSCHEMA AND PK.TABNAME = R.REFTABNAME \
             AND PK.COLSEQ = FK.COLSEQ WHERE {filter} ORDER BY 1, 2, 3, 10 WITH UR"
        ))
        .await
    }

    async fn functions(&mut self, catalog: &mut Catalog, schemas: &str) -> Result<()> {
        let mut parameters: HashMap<(String, String), (Vec<String>, Vec<String>)> = HashMap::new();
        let sql = format!(
            "SELECT ROUTINESCHEMA, SPECIFICNAME, ROWTYPE, PARMNAME, TYPESCHEMA, TYPENAME, LENGTH, SCALE, ORDINAL FROM SYSCAT.ROUTINEPARMS \
             WHERE {schemas} AND ROWTYPE IN ('P','B','O','C') ORDER BY 1, 2, 9 WITH UR"
        );
        for mut r in self.rows(&sql).await? {
            let data_type = catalog_type(&cell(&mut r, 4), &cell(&mut r, 5), &cell(&mut r, 6), &cell(&mut r, 7), "", "");
            let (mode, name) = (cell(&mut r, 2), cell(&mut r, 3));
            let entry = parameters.entry((cell(&mut r, 0), cell(&mut r, 1))).or_default();
            let mode = match mode.as_str() {
                "C" => {
                    entry.1.push(data_type);
                    continue;
                }
                "O" => "OUT ",
                "B" => "INOUT ",
                _ => "",
            };
            entry.0.push(format!("{mode}{name}{}{data_type}", if name.is_empty() { "" } else { " " }));
        }
        let sql = format!(
            "SELECT ROUTINESCHEMA, ROUTINENAME, SPECIFICNAME, ROUTINETYPE FROM SYSCAT.ROUTINES WHERE {schemas} AND ROUTINETYPE IN ('F','P') \
             AND ROUTINEMODULENAME IS NULL ORDER BY 1, 2, 3 WITH UR"
        );
        for mut r in self.rows(&sql).await? {
            let schema = cell(&mut r, 0);
            let (arguments, mut returned) = parameters.remove(&(schema.clone(), cell(&mut r, 2))).unwrap_or_default();
            let function = FunctionMeta {
                name: cell(&mut r, 1),
                signature: format!("({})", arguments.join(", ")),
                return_type: if returned.len() > 1 { Some("TABLE".into()) } else { returned.pop() },
                kind: if cell(&mut r, 3) == "P" { FunctionKind::Procedure } else { FunctionKind::Function },
            };
            catalog.function(schema, function);
        }
        Ok(())
    }

    /// CREATE TABLE put together from the catalog: Db2 keeps no text of it.
    async fn table_definition(&mut self, schema: &str, name: &str) -> Result<String> {
        let this = |s: &str, t: &str| format!("{s} = {} AND {t} = {}", literal(schema), literal(name));
        let found = self.relations(this).await?.finish().into_iter().flat_map(|s| s.relations).next();
        let mut relation: RelationMeta = found.ok_or_else(|| anyhow!("{schema}.{name} was not found"))?;
        let sql = format!("SELECT COLNAME, IDENTITY, GENERATED, TEXT FROM SYSCAT.COLUMNS WHERE {} AND GENERATED <> '' WITH UR", this("TABSCHEMA", "TABNAME"));
        for mut r in self.rows(&sql).await? {
            let (column, identity, always, expression) = (cell(&mut r, 0), cell(&mut r, 1) == "Y", cell(&mut r, 2) == "A", cell(&mut r, 3));
            if let Some(c) = relation.columns.iter_mut().find(|c| c.name == column)
                && (identity || !expression.is_empty())
            {
                let when = if always { "ALWAYS" } else { "BY DEFAULT" };
                c.data_type.push_str(&format!(" GENERATED {when} {}", if identity { "AS IDENTITY" } else { expression.trim() }));
                c.default_value = None;
            }
        }
        let q = |s: &str| Dialect::Db2.quote_ident(s);
        let table = format!("{}.{}", q(schema), q(name));
        let mut parts = vec![crate::ddl::create_table_alone(Dialect::Db2, schema, &relation).trim_end_matches(';').to_string()];

        let checks = format!("SELECT CONSTNAME, TEXT FROM SYSCAT.CHECKS WHERE {} AND TYPE = 'C' ORDER BY CONSTNAME WITH UR", this("TABSCHEMA", "TABNAME"));
        for mut r in self.rows(&checks).await? {
            parts.push(format!("ALTER TABLE {table} ADD CONSTRAINT {} CHECK ({})", q(&cell(&mut r, 0)), cell(&mut r, 1)));
        }
        let foreign = self.foreign_keys(&this("R.TABSCHEMA", "R.TABNAME")).await?;
        let foreign = foreign.into_iter().map(|mut r| {
            let actions = format!("{}{}", delete_rule(&cell(&mut r, 7)), if cell(&mut r, 8) == "R" { " ON UPDATE RESTRICT" } else { "" });
            [cell(&mut r, 2), cell(&mut r, 3), cell(&mut r, 4), cell(&mut r, 5), cell(&mut r, 6), actions]
        });
        for (constraint, text) in crate::ddl::foreign_keys(Dialect::Db2, foreign.collect()) {
            parts.push(format!("ALTER TABLE {table} ADD CONSTRAINT {} {text}", q(&constraint)));
        }
        let indexes = self.indexes(schema, name).await?;
        parts.extend(crate::ddl::create_indexes(Dialect::Db2, schema, &relation, &indexes));
        if let Some(remarks) = &relation.description {
            parts.push(format!("COMMENT ON TABLE {table} IS {}", literal(remarks)));
        }
        for c in &relation.columns {
            if let Some(remarks) = &c.description {
                parts.push(format!("COMMENT ON COLUMN {table}.{} IS {}", q(&c.name), literal(remarks)));
            }
        }
        Ok(format!("{};", parts.join(";\n\n")))
    }
}

fn delete_rule(rule: &str) -> &'static str {
    match rule {
        "C" => " ON DELETE CASCADE",
        "N" => " ON DELETE SET NULL",
        "R" => " ON DELETE RESTRICT",
        _ => "",
    }
}

/// The type in six cells from `i`: schema, name, length, scale, length in string units, code page.
fn type_of(row: &mut Row, i: usize) -> String {
    let [schema, name, length, scale, units, code_page] = std::array::from_fn(|n| cell(row, i + n));
    catalog_type(&schema, &name, &length, &scale, &units, &code_page)
}

fn catalog_type(schema: &str, name: &str, length: &str, scale: &str, units: &str, code_page: &str) -> String {
    if schema != "SYSIBM" && !schema.is_empty() {
        return format!("{}.{}", Dialect::Db2.quote_ident(schema), Dialect::Db2.quote_ident(name));
    }
    match name {
        "DECIMAL" => format!("DECIMAL({length},{scale})"),
        // The length is in bytes.
        "DECFLOAT" => format!("DECFLOAT({})", if length == "8" { "16" } else { "34" }),
        "CHARACTER" | "VARCHAR" | "GRAPHIC" | "VARGRAPHIC" => {
            let bits = if code_page == "0" { " FOR BIT DATA" } else { "" };
            format!("{name}({}){bits}", if units.is_empty() { length } else { units })
        }
        "BINARY" | "VARBINARY" | "BLOB" | "CLOB" | "DBCLOB" => format!("{name}({length})"),
        "TIMESTAMP" => format!("TIMESTAMP({scale})"),
        _ => name.to_string(),
    }
}

/// An edge of the plan: rows from an operator or object into another.
struct Stream {
    source: Option<i64>,
    target: Option<i64>,
    object: String,
    rows: String,
}

/// The plan as a tree, from the operator nothing reads from.
fn plan_text(operators: &[(i64, String, String)], streams: &[Stream]) -> String {
    fn branch(id: i64, rows: &str, path: &mut Vec<i64>, operators: &[(i64, String, String)], streams: &[Stream], out: &mut Vec<String>) {
        let Some((_, kind, cost)) = operators.iter().find(|o| o.0 == id) else { return };
        // A shared subexpression is read twice; a cycle would never end.
        if path.contains(&id) || out.len() > 5000 {
            return;
        }
        let indent = "  ".repeat(path.len());
        let into: Vec<&str> = streams.iter().filter(|s| s.source == Some(id) && s.target.is_none()).map(|s| s.object.as_str()).collect();
        let into = if into.is_empty() { String::new() } else { format!(" into {}", into.join(", ")) };
        let rows = if rows.is_empty() { String::new() } else { format!("rows={rows} ") };
        out.push(format!("{indent}{kind} ({id}){into}  ({rows}cost={cost})"));
        path.push(id);
        for s in streams.iter().filter(|s| s.target == Some(id)) {
            match s.source {
                Some(source) => branch(source, &s.rows, path, operators, streams, out),
                None => out.push(format!("{indent}  {}  (rows={})", s.object, s.rows)),
            }
        }
        path.pop();
    }
    let mut out = vec![];
    for (id, ..) in operators.iter().filter(|o| !streams.iter().any(|s| s.source == Some(o.0) && s.target.is_some())) {
        branch(*id, "", &mut vec![], operators, streams, &mut out);
    }
    out.join("\n")
}

fn number(text: &str, decimals: usize) -> String {
    text.parse::<f64>().map_or_else(|_| text.to_string(), |n| format!("{n:.decimals$}"))
}

/// Explains `sql` in a session without an open transaction; everything it
/// writes is rolled back.
async fn plan(conn: &mut JdbcConnection, sql: &str) -> Result<String> {
    let found = rows(
        conn,
        "SELECT TABSCHEMA FROM SYSCAT.TABLES WHERE TABNAME = 'EXPLAIN_OPERATOR' AND TABSCHEMA IN (SESSION_USER, 'SYSTOOLS') \
         ORDER BY CASE TABSCHEMA WHEN 'SYSTOOLS' THEN 1 ELSE 0 END WITH UR",
    )
    .await?;
    let Some(schema) = found.into_iter().next().map(|mut r| Dialect::Db2.quote_ident(&cell(&mut r, 0))) else {
        bail!("this database has no explain tables. Create them once, then explain again: {CREATE_EXPLAIN_TABLES}");
    };
    static NEXT: AtomicU64 = AtomicU64::new(1);
    // QUERYTAG holds 20 characters.
    let tag = format!("omni{:x}.{:x}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
    let read = |table: &str, columns: &str, order: &str| {
        let key: Vec<String> = EXPLAIN_KEY.iter().map(|k| format!("X.{k} = S.{k}")).collect();
        format!(
            "SELECT {columns} FROM {schema}.EXPLAIN_STATEMENT S JOIN {schema}.{table} X ON {} WHERE S.QUERYTAG = '{tag}' AND S.EXPLAIN_LEVEL = 'P' ORDER BY {order}",
            key.join(" AND ")
        )
    };
    conn.transaction("begin").await?;
    let text = async {
        run(conn, &format!("EXPLAIN PLAN SET QUERYNO = 1 SET QUERYTAG = '{tag}' FOR {sql}")).await?;
        let operators: Vec<(i64, String, String)> = rows(conn, &read("EXPLAIN_OPERATOR", "X.OPERATOR_ID, X.OPERATOR_TYPE, X.TOTAL_COST", "X.OPERATOR_ID"))
            .await?
            .iter_mut()
            .filter_map(|r| Some((cell(r, 0).trim().parse().ok()?, cell(r, 1), number(&cell(r, 2), 2))))
            .collect();
        let columns = "X.SOURCE_TYPE, X.SOURCE_ID, X.TARGET_TYPE, X.TARGET_ID, X.OBJECT_SCHEMA, X.OBJECT_NAME, X.STREAM_COUNT";
        let streams: Vec<Stream> = rows(conn, &read("EXPLAIN_STREAM", columns, "X.STREAM_ID"))
            .await?
            .iter_mut()
            .map(|r| {
                // O operator, D table or index.
                let mut end = |i: usize| (cell(r, i) == "O").then(|| cell(r, i + 1).trim().parse().ok()).flatten();
                let (source, target) = (end(0), end(2));
                let (schema, name) = (cell(r, 4), cell(r, 5));
                Stream { source, target, object: if schema.is_empty() { name } else { format!("{schema}.{name}") }, rows: number(&cell(r, 6), 0) }
            })
            .collect();
        if operators.is_empty() {
            bail!("the server returned no plan");
        }
        Ok(plan_text(&operators, &streams))
    }
    .await;
    if conn.transaction("rollback").await.is_err() {
        // Autocommit may still be off: the session is not used again.
        conn.stuck = true;
    }
    text
}

#[async_trait]
impl Connection for Db2Connection {
    async fn ping(&mut self) -> Result<()> {
        let mut conn = self.checkout().await?;
        let result = conn.ping().await;
        // A dead one is not kept, so the next use opens another.
        if result.is_ok() && !conn.stuck {
            self.conn = Some(conn);
        }
        result
    }

    async fn execute(&mut self, sql: &str, out: &ResultSet, cancel: &CancellationToken) -> Result<()> {
        if cancel.is_cancelled() {
            bail!("query cancelled");
        }
        let control = shared::control(sql);
        if self.target.read_only {
            if control.is_some() {
                out.add_message("this connection is read-only: it has no transactions");
                return Ok(());
            }
            shared::check_read_only(sql, QUERIES)?;
        }
        let mut conn = tokio::select! {
            conn = self.checkout() => conn?,
            _ = cancel.cancelled() => bail!("query cancelled"),
        };
        if std::mem::take(&mut self.lost) {
            self.conn = Some(conn);
            bail!(shared::SESSION_LOST);
        }
        if let Some(control) = control {
            let result = self.control(&conn, control, out).await;
            self.put_back(conn, &result);
            return result;
        }
        if self.tx == Tx::RolledBack {
            self.conn = Some(conn);
            bail!(shared::ROLLED_BACK);
        }
        self.stateful |= shared::leaves_state(sql);
        if self.target.read_only {
            // The server does not promise to refuse writes on a read-only
            // connection: whatever a query's functions wrote is undone.
            conn.transaction("begin").await?;
        }
        let result = conn.execute(shared::statement(sql), out, cancel).await;
        if self.target.read_only && !conn.stuck && conn.transaction("rollback").await.is_err() {
            conn.stuck = true;
        }
        // Class 40 (deadlock, lock timeout) ends the transaction, not only the statement.
        if self.tx == Tx::Open && result.as_ref().is_err_and(|e| state_starts(e, "40")) {
            self.tx = Tx::RolledBack;
        }
        self.put_back(conn, &result);
        result
    }

    async fn list_schemas(&mut self) -> Result<Vec<String>> {
        let rows = self.rows("SELECT SCHEMANAME FROM SYSCAT.SCHEMATA ORDER BY SCHEMANAME WITH UR").await?;
        Ok(rows.into_iter().map(|mut r| cell(&mut r, 0)).collect())
    }

    async fn introspect(&mut self, schemas: &[String]) -> Result<Vec<SchemaMeta>> {
        let names = schemas.iter().map(|s| literal(s)).collect::<Vec<_>>().join(", ");
        let filter = |schema: &str| match schemas {
            [] => format!("{schema} NOT LIKE 'SYS%' AND {schema} NOT IN ('NULLID', 'SQLJ', 'ERRSCHEMA')"),
            _ => format!("{schema} IN ({names})"),
        };
        let mut catalog = self.relations(|schema, _| filter(schema)).await?;
        self.functions(&mut catalog, &filter("ROUTINESCHEMA")).await?;
        Ok(catalog.finish())
    }

    async fn indexes(&mut self, schema: &str, table: &str) -> Result<Vec<IndexMeta>> {
        // COLORDER I: columns only carried by the index.
        let sql = format!(
            "SELECT I.INDNAME, I.UNIQUERULE, U.COLNAME, U.COLSEQ, I.INDSCHEMA FROM SYSCAT.INDEXES I JOIN SYSCAT.INDEXCOLUSE U ON U.INDSCHEMA = I.INDSCHEMA \
             AND U.INDNAME = I.INDNAME WHERE I.TABSCHEMA = {} AND I.TABNAME = {} AND U.COLORDER <> 'I' ORDER BY 1, 5, 4 WITH UR",
            literal(schema),
            literal(table)
        );
        Ok(shared::group_indexes(self.rows(&sql).await?.iter_mut().map(|r| {
            let rule = cell(r, 1);
            (cell(r, 0), matches!(rule.as_str(), "P" | "U"), rule == "P", cell(r, 2))
        })))
    }

    async fn definition(&mut self, kind: DefinitionKind, schema: &str, name: &str) -> Result<String> {
        let routine = |t: &str| {
            format!(
                "SELECT TEXT FROM SYSCAT.ROUTINES WHERE ROUTINESCHEMA = {} AND ROUTINENAME = {} AND ROUTINETYPE = '{t}' AND ROUTINEMODULENAME IS NULL \
                 ORDER BY SPECIFICNAME WITH UR",
                literal(schema),
                literal(name)
            )
        };
        let sql = match kind {
            DefinitionKind::Function => routine("F"),
            DefinitionKind::Procedure => routine("P"),
            // Materialized query tables are listed as tables, with their text here.
            _ => format!("SELECT TEXT FROM SYSCAT.VIEWS WHERE VIEWSCHEMA = {} AND VIEWNAME = {} WITH UR", literal(schema), literal(name)),
        };
        let rows = self.rows(&sql).await?;
        let found = !rows.is_empty();
        let texts: Vec<String> = rows.into_iter().map(|mut r| cell(&mut r, 0).trim().to_string()).filter(|t| !t.is_empty()).collect();
        match kind {
            _ if !texts.is_empty() => Ok(texts.join("\n\n")),
            DefinitionKind::Table if !found => self.table_definition(schema, name).await,
            _ if found => bail!("the server keeps no text for {schema}.{name} (only for objects written in SQL)"),
            _ => bail!("{schema}.{name} was not found"),
        }
    }

    async fn explain(&mut self, sql: &str) -> Result<Plan> {
        let sql = shared::explainable(sql, EXPLAINABLE)?;
        let mut conn = self.checkout().await?;
        // Its rollback would undo an open transaction, and a read-only
        // session may not write the plan: those get a session of their own.
        let text = if self.target.read_only || self.tx != Tx::None {
            let schema = rows(&mut conn, "VALUES CURRENT SCHEMA").await;
            self.put_back(conn, &schema);
            let schema = schema?.first_mut().map(|r| cell(r, 0));
            let mut own = self.target.open(schema.as_deref(), false).await?;
            plan(&mut own, sql).await?
        } else {
            let text = plan(&mut conn, sql).await;
            self.put_back(conn, &text);
            text?
        };
        Ok(Plan { format: PlanFormat::Text, text })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_take_no_properties_from_the_address() {
        let (host, port, text) = url("db.local/OMNI", false, false).unwrap();
        assert_eq!((host.as_str(), port), ("db.local", 50000));
        assert_eq!(text, "jdbc:db2://db.local:50000/OMNI:retrieveMessagesFromServerOnGetMessage=true;loginTimeout=15;");
        assert!(url("[::1]:50001/OMNI", true, true).unwrap().2.starts_with("jdbc:db2://[::1]:50001/OMNI:"));
        assert!(url("h:1/OMNI", true, false).unwrap().2.ends_with("sslConnection=true;"));
        for bad in ["h:50000", "h/OMNI:user=x;", "h/OMNI;traceFile=x", "h;x=1/OMNI", "h:5a/OMNI", "h/a/b", "h?x/OMNI"] {
            assert!(url(bad, false, false).is_err(), "{bad}");
        }
    }

    #[test]
    fn errors_are_told_apart_by_sqlstate() {
        let login = login_error(anyhow!("[jcc][t4] User ID or Password invalid. ERRORCODE=-4214, SQLSTATE=28000 (SQLSTATE 28000)"));
        assert!(login.to_string().starts_with("authentication failed: "));
        assert!(!login_error(anyhow!("refused (SQLSTATE 08001)")).to_string().contains("authentication failed"));
        assert!(state_starts(&anyhow!("deadlock (SQLSTATE 40001)"), "40"));
        assert!(!state_starts(&anyhow!("query cancelled"), "40"));
    }

    #[test]
    fn other_db2_families_are_refused() {
        assert!(check_server("DB2/LINUXX8664", "SQL120106").is_ok());
        assert!(check_server("", "").is_ok());
        assert!(check_server("DB2", "DSN13015").unwrap_err().to_string().contains("z/OS"));
        assert!(check_server("AS", "QSQ07050").unwrap_err().to_string().contains("Db2 for i"));
    }

    #[test]
    fn catalog_types_read_as_ddl() {
        let t = |name, length, scale, units, page| catalog_type("SYSIBM", name, length, scale, units, page);
        assert_eq!(t("DECIMAL", "10", "2", "", "0"), "DECIMAL(10,2)");
        assert_eq!(t("DECFLOAT", "8", "0", "", "0"), "DECFLOAT(16)");
        assert_eq!(t("VARCHAR", "80", "0", "20", "1208"), "VARCHAR(20)");
        assert_eq!(t("CHARACTER", "4", "0", "", "0"), "CHARACTER(4) FOR BIT DATA");
        assert_eq!(t("TIMESTAMP", "10", "6", "", "0"), "TIMESTAMP(6)");
        assert_eq!(t("INTEGER", "4", "0", "", "0"), "INTEGER");
        assert_eq!(catalog_type("APP", "MONEY", "8", "0", "", ""), "\"APP\".\"MONEY\"");
    }

    #[test]
    fn plans_are_drawn_from_the_root() {
        let operator = |id, kind: &str| (id, kind.to_string(), "1.50".to_string());
        let stream = |source, target, object: &str| Stream { source, target, object: object.into(), rows: "3".into() };
        let text = plan_text(
            &[operator(1, "RETURN"), operator(2, "FETCH"), operator(3, "IXSCAN")],
            &[stream(Some(2), Some(1), ""), stream(Some(3), Some(2), ""), stream(None, Some(3), "S.IX"), stream(None, Some(2), "S.T")],
        );
        assert_eq!(
            text,
            "RETURN (1)  (cost=1.50)\n  FETCH (2)  (rows=3 cost=1.50)\n    IXSCAN (3)  (rows=3 cost=1.50)\n      S.IX  (rows=3)\n    S.T  (rows=3)"
        );
    }
}
