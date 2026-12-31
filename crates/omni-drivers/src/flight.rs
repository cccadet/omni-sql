//! Arrow Flight SQL (Dremio, GizmoSQL, Doris…) through Apache's
//! `arrow-flight`. The server already answers in Arrow, so its batches go to
//! the `ResultSet` as they are, apart from encodings the rest of the app does
//! not read (dictionaries, views).
//!
//! No HTTP/2 pings are sent: gRPC servers accept one every 5 minutes by
//! default and close the connection of a client that sends more (GOAWAY
//! `too_many_pings`), which killed Dremio queries after 90 s. TCP keepalive
//! finds dead connections without that.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use arrow::array::RecordBatch;
use arrow::compute::cast;
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use arrow_flight::error::FlightError;
use arrow_flight::sql::client::FlightSqlServiceClient;
use arrow_flight::sql::{CommandGetDbSchemas, CommandGetTables};
use arrow_flight::{CancelFlightInfoRequest, FlightClient, FlightInfo};
use async_trait::async_trait;
use futures::StreamExt;
use omni_core::{
    CancellationToken, ColumnMeta, ConnectParams, Connection, DefinitionKind, Driver, IndexMeta, Plan, RelationKind, RelationMeta,
    ResultSet, SchemaMeta,
};
use tonic::Code;
use tonic::transport::{Channel, ClientTlsConfig, Endpoint};

/// For opening the connection and signing in. Statements have no limit: a
/// client that gives up on an INSERT cannot tell whether it was applied.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Largest message accepted. tonic's default of 4 MB is smaller than the
/// batches servers send for wide rows.
const MAX_MESSAGE_BYTES: usize = 256 << 20;
/// How long to wait for the server to acknowledge a cancel; under the
/// engine's own grace period.
const CANCEL_TIMEOUT: Duration = Duration::from_secs(2);

/// The URI tonic expects, and whether it uses TLS.
fn transport_uri(endpoint: &str) -> Result<(String, bool)> {
    let endpoint = endpoint.trim();
    let (scheme, rest) = endpoint.split_once("://").unwrap_or(("grpc", endpoint));
    let tls = match scheme.to_ascii_lowercase().as_str() {
        "grpc" | "grpc+tcp" | "http" => false,
        "grpc+tls" | "https" => true,
        _ => bail!("A Flight SQL address starts with grpc:// or grpc+tls://"),
    };
    let host = rest.trim_end_matches('/');
    if host.is_empty() {
        bail!("Flight SQL needs an address such as grpc://host:32010");
    }
    if host.contains('@') {
        bail!("Put the user and password in their own fields, not in the address");
    }
    if host.contains(['/', '?', '#']) {
        bail!("A Flight SQL address is only grpc://host:port");
    }
    Ok((format!("{}://{host}", if tls { "https" } else { "http" }), tls))
}

/// The causes of a transport error, which its own text leaves out.
fn with_causes(e: &dyn std::error::Error) -> String {
    let mut text = e.to_string();
    let mut source = e.source();
    while let Some(cause) = source {
        let cause_text = cause.to_string();
        if !text.contains(&cause_text) {
            text = format!("{text}: {cause_text}");
        }
        source = cause.source();
    }
    text
}

/// The server's own message, without tonic's wrapping.
fn flight_err(e: FlightError) -> anyhow::Error {
    match e {
        FlightError::Tonic(status) => {
            let message = if status.message().is_empty() { status.code().to_string() } else { with_message(&status) };
            match status.code() {
                Code::Unauthenticated => anyhow!("authentication failed: {message}"),
                _ => anyhow!(message),
            }
        }
        other => anyhow!(with_causes(&other)),
    }
}

fn with_message(status: &tonic::Status) -> String {
    match std::error::Error::source(status) {
        Some(cause) => {
            let cause = with_causes(cause);
            if cause.contains(status.message()) { cause } else { format!("{}: {cause}", status.message()) }
        }
        None => status.message().to_string(),
    }
}

fn is_unimplemented(e: &FlightError) -> bool {
    matches!(e, FlightError::Tonic(s) if s.code() == Code::Unimplemented)
}

pub struct FlightDriver;

#[async_trait]
impl Driver for FlightDriver {
    async fn connect(&self, params: &ConnectParams) -> Result<Box<dyn Connection>> {
        let config = &params.config;
        let (uri, tls) = transport_uri(&config.endpoint)?;
        let mut endpoint = Endpoint::from_shared(uri)
            .map_err(|e| anyhow!("invalid Flight SQL address: {e}"))?
            .connect_timeout(CONNECT_TIMEOUT)
            .tcp_keepalive(Some(Duration::from_secs(30)));
        if tls {
            endpoint = endpoint.tls_config(ClientTlsConfig::new().with_native_roots()).map_err(|e| anyhow!(with_causes(&e)))?;
        }
        let channel = endpoint.connect().await.map_err(|e| anyhow!("cannot connect to {}: {}", config.endpoint.trim(), with_causes(&e)))?;
        let mut client = FlightSqlServiceClient::new(channel);
        let inner = client.inner().clone().max_decoding_message_size(MAX_MESSAGE_BYTES);
        *client.inner_mut() = inner;

        let password = params.password.as_deref().unwrap_or_default();
        if !config.user.is_empty() {
            tokio::time::timeout(CONNECT_TIMEOUT, client.handshake(&config.user, password))
                .await
                .map_err(|_| anyhow!("the server did not answer the sign-in in {} s", CONNECT_TIMEOUT.as_secs()))?
                .map_err(|e| anyhow!("authentication failed: {e}"))?;
        } else if !password.is_empty() {
            // No user: the secret is a token (e.g. a personal access token).
            client.set_token(password.to_string());
        }
        Ok(Box::new(FlightConnection { client }))
    }
}

pub struct FlightConnection {
    client: FlightSqlServiceClient<Channel>,
}

/// Statements that go through the update call, by their first word. The rest
/// is run as a query, which servers also accept for statements without rows.
const UPDATES: &[&str] = &[
    "INSERT", "UPDATE", "DELETE", "MERGE", "UPSERT", "CREATE", "DROP", "ALTER", "TRUNCATE", "GRANT", "REVOKE", "COMMENT", "ATTACH",
    "DETACH", "USE", "SET", "RESET", "INSTALL", "LOAD", "COPY", "VACUUM", "CHECKPOINT", "BEGIN", "COMMIT", "ROLLBACK",
];

fn is_update(sql: &str) -> bool {
    let mut rest = sql.trim_start();
    loop {
        rest = if rest.starts_with("--") {
            rest.split_once('\n').map_or("", |(_, r)| r)
        } else if rest.starts_with("/*") {
            rest.split_once("*/").map_or("", |(_, r)| r)
        } else {
            break;
        }
        .trim_start();
    }
    let word: String = rest.chars().take_while(char::is_ascii_alphabetic).collect();
    UPDATES.iter().any(|u| u.eq_ignore_ascii_case(&word))
}

/// The usual SQL name of an Arrow type.
fn sql_type(t: &DataType) -> String {
    match t {
        DataType::Boolean => "BOOLEAN".into(),
        DataType::Int8 => "TINYINT".into(),
        DataType::Int16 => "SMALLINT".into(),
        DataType::Int32 => "INTEGER".into(),
        DataType::Int64 => "BIGINT".into(),
        DataType::Float32 => "FLOAT".into(),
        DataType::Float64 => "DOUBLE".into(),
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => "VARCHAR".into(),
        DataType::Binary | DataType::LargeBinary | DataType::BinaryView | DataType::FixedSizeBinary(_) => "VARBINARY".into(),
        DataType::Date32 | DataType::Date64 => "DATE".into(),
        DataType::Time32(_) | DataType::Time64(_) => "TIME".into(),
        DataType::Timestamp(_, None) => "TIMESTAMP".into(),
        DataType::Timestamp(_, Some(_)) => "TIMESTAMP WITH TIME ZONE".into(),
        DataType::Decimal32(p, s) | DataType::Decimal64(p, s) | DataType::Decimal128(p, s) | DataType::Decimal256(p, s) => format!("DECIMAL({p},{s})"),
        DataType::Dictionary(_, value) => sql_type(value),
        DataType::RunEndEncoded(_, values) => sql_type(values.data_type()),
        other => other.to_string().to_uppercase(),
    }
}

/// The type a column is kept in: encodings only the wire needs are undone.
fn plain_type(t: &DataType) -> DataType {
    match t {
        DataType::Dictionary(_, value) => plain_type(value),
        DataType::RunEndEncoded(_, values) => plain_type(values.data_type()),
        DataType::Utf8View => DataType::Utf8,
        DataType::BinaryView => DataType::Binary,
        // Dremio's dates: milliseconds that are always midnight.
        DataType::Date64 => DataType::Date32,
        other => other.clone(),
    }
}

fn plain_schema(schema: &Schema) -> SchemaRef {
    let fields: Vec<Field> = schema
        .fields()
        .iter()
        .map(|f| {
            // Nullable whatever the server says: some mark columns NOT NULL and send NULLs.
            Field::new(f.name(), plain_type(f.data_type()), true)
                .with_metadata(HashMap::from([("db_type".to_string(), sql_type(f.data_type()))]))
        })
        .collect();
    Arc::new(Schema::new(fields))
}

fn plain_batch(batch: &RecordBatch) -> Result<RecordBatch> {
    let schema = plain_schema(&batch.schema());
    let columns = batch
        .columns()
        .iter()
        .zip(schema.fields())
        .map(|(c, f)| if c.data_type() == f.data_type() { Ok(c.clone()) } else { cast(c, f.data_type()) })
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let options = arrow::array::RecordBatchOptions::new().with_row_count(Some(batch.num_rows()));
    Ok(RecordBatch::try_new_with_options(schema, columns, &options)?)
}

/// Asks the server to stop the query behind `info`. Not every server has the
/// call; closing the stream, which the caller does too, is the other signal.
async fn cancel_on_server(client: FlightSqlServiceClient<Channel>, info: FlightInfo) {
    let mut flight = FlightClient::new_from_inner(client.inner().clone());
    if let Some(token) = client.token()
        && flight.add_header("authorization", &format!("Bearer {token}")).is_err()
    {
        return;
    }
    match tokio::time::timeout(CANCEL_TIMEOUT, flight.cancel_flight_info(CancelFlightInfoRequest::new(info))).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => tracing::debug!("Flight SQL cancel refused: {e}"),
        Err(_) => tracing::debug!("Flight SQL cancel not acknowledged in time"),
    }
}

impl FlightConnection {
    /// Reads every endpoint of `info` in order. False when the result is full
    /// and rows were left on the server.
    async fn read(&mut self, info: &FlightInfo, out: &ResultSet) -> Result<bool> {
        if let Ok(schema) = info.clone().try_decode_schema()
            && !schema.fields().is_empty()
        {
            out.set_schema(plain_schema(&schema));
        }
        for endpoint in &info.endpoint {
            let Some(ticket) = endpoint.ticket.clone() else { continue };
            let mut stream = self.client.do_get(ticket).await.map_err(flight_err)?;
            while let Some(batch) = stream.next().await {
                let batch = batch.map_err(flight_err)?;
                if batch.num_columns() > 0 && !out.push(plain_batch(&batch)?) {
                    return Ok(false);
                }
            }
            if out.schema().is_none()
                && let Some(schema) = stream.schema().filter(|s| !s.fields().is_empty())
            {
                out.set_schema(plain_schema(schema));
            }
        }
        Ok(true)
    }

    /// Runs a metadata query and returns its rows as text.
    async fn rows(&mut self, sql: &str) -> Result<Vec<Vec<Option<String>>>> {
        let info = self.client.execute(sql.to_string(), None).await.map_err(flight_err)?;
        self.collect(&info).await
    }

    async fn collect(&mut self, info: &FlightInfo) -> Result<Vec<Vec<Option<String>>>> {
        let rs = ResultSet::new("");
        self.read(info, &rs).await?;
        let columns = rs.columns().len();
        Ok((0..rs.row_count()).map(|r| (0..columns).map(|c| rs.cell_text(r, c)).collect()).collect())
    }

    /// The catalog names resolve in, where the server has more than one.
    async fn current_catalog(&mut self) -> Option<String> {
        self.rows("SELECT current_catalog").await.ok()?.into_iter().next()?.into_iter().next()?
    }

    /// Tables and columns from `information_schema`, in two queries. Asking
    /// for the same through GetTables makes some servers (Dremio) open every
    /// table to describe it.
    async fn list_from_information_schema(&mut self, schemas: &[String]) -> Result<Vec<Table>> {
        let filter = if schemas.is_empty() {
            String::new()
        } else {
            let names: Vec<String> = schemas.iter().map(|s| format!("'{}'", s.replace('\'', "''"))).collect();
            format!(" WHERE table_schema IN ({})", names.join(", "))
        };
        // Quoted: TABLES and COLUMNS are reserved words in some servers.
        let tables = self
            .rows(&format!("SELECT table_catalog, table_schema, table_name, table_type FROM information_schema.\"TABLES\"{filter}"))
            .await?;
        let columns = self
            .rows(&format!(
                "SELECT table_catalog, table_schema, table_name, column_name, data_type, is_nullable \
                 FROM information_schema.\"COLUMNS\"{filter} ORDER BY table_catalog, table_schema, table_name, ordinal_position"
            ))
            .await?;
        let mut by_table: HashMap<[Option<String>; 3], Vec<ColumnMeta>> = HashMap::new();
        for row in columns {
            let Ok([catalog, schema, table, Some(name), data_type, nullable]) = <[_; 6]>::try_from(row) else { continue };
            by_table.entry([catalog, schema, table]).or_default().push(column(
                name,
                data_type.unwrap_or_default(),
                nullable.is_none_or(|n| !n.eq_ignore_ascii_case("NO")),
            ));
        }
        Ok(tables
            .into_iter()
            .filter_map(|row| {
                let [catalog, schema, name, kind] = <[_; 4]>::try_from(row).ok()?;
                let columns = by_table.remove(&[catalog.clone(), schema.clone(), name.clone()]).unwrap_or_default();
                Some(Table { catalog, schema, name: name?, view: is_view(kind.as_deref()), columns })
            })
            .collect())
    }

    /// The protocol's own listing, for servers without `information_schema`.
    async fn list_from_get_tables(&mut self, schemas: &[String]) -> Result<Vec<Table>> {
        let command = |include_schema| CommandGetTables {
            catalog: None,
            db_schema_filter_pattern: None,
            table_name_filter_pattern: None,
            table_types: vec![],
            include_schema,
        };
        let info = match self.client.get_tables(command(true)).await {
            Ok(info) => info,
            Err(_) => self.client.get_tables(command(false)).await.map_err(flight_err)?,
        };
        let rs = ResultSet::new("");
        self.read(&info, &rs).await?;
        let position = |name: &str| rs.columns().iter().position(|c| c.name == name);
        let name = position("table_name").context("the server's table list has no table_name")?;
        let (catalog, schema, kind, ipc) = (position("catalog_name"), position("db_schema_name"), position("table_type"), position("table_schema"));
        let text = |row: usize, col: Option<usize>| col.and_then(|c| rs.cell_text(row, c));
        let mut tables = vec![];
        for row in 0..rs.row_count() {
            let table_schema = text(row, schema);
            if !schemas.is_empty() && !schemas.contains(&display_schema(text(row, catalog).as_deref(), table_schema.as_deref())) {
                continue;
            }
            let columns = match ipc.map(|c| rs.cell_value(row, c)) {
                Some(omni_core::result::CellValue::Bytes(bytes)) => arrow::ipc::convert::try_schema_from_ipc_buffer(&bytes)
                    .map(|s| s.fields().iter().map(|f| column(f.name().clone(), sql_type(f.data_type()), f.is_nullable())).collect())
                    .unwrap_or_default(),
                _ => vec![],
            };
            let Some(name) = rs.cell_text(row, name) else { continue };
            tables.push(Table { catalog: text(row, catalog), schema: table_schema, name, view: is_view(text(row, kind).as_deref()), columns });
        }
        Ok(tables)
    }
}

struct Table {
    catalog: Option<String>,
    schema: Option<String>,
    name: String,
    view: bool,
    columns: Vec<ColumnMeta>,
}

fn is_view(kind: Option<&str>) -> bool {
    kind.is_some_and(|k| k.to_ascii_uppercase().contains("VIEW"))
}

fn column(name: String, data_type: String, nullable: bool) -> ColumnMeta {
    ColumnMeta { name, data_type, nullable, is_primary_key: false, default_value: None, description: None, foreign_key_to: None, fields: vec![] }
}

fn display_schema(catalog: Option<&str>, schema: Option<&str>) -> String {
    schema.filter(|s| !s.is_empty()).or(catalog.filter(|c| !c.is_empty())).unwrap_or("default").to_string()
}

/// Whether rows of more than one catalog are listed.
fn many_catalogs<'a>(mut catalogs: impl Iterator<Item = &'a Option<String>>) -> bool {
    catalogs.next().is_some_and(|first| catalogs.any(|c| c != first))
}

/// Tables as the catalog shows them, grouped by schema. A name found again in
/// another catalog is left out: `schema.table` cannot mean both.
fn group(tables: Vec<Table>) -> Vec<SchemaMeta> {
    let mut grouped: std::collections::BTreeMap<String, Vec<RelationMeta>> = Default::default();
    let mut seen = std::collections::HashSet::new();
    for t in tables {
        let schema = display_schema(t.catalog.as_deref(), t.schema.as_deref());
        if !seen.insert((schema.clone(), t.name.clone())) {
            continue;
        }
        let kind = if t.view { RelationKind::View } else { RelationKind::Table };
        grouped.entry(schema).or_default().push(RelationMeta { name: t.name, kind, description: None, columns: t.columns, constraints: vec![], stats: None });
    }
    grouped
        .into_iter()
        .map(|(name, mut relations)| {
            relations.sort_by_key(|r| r.name.to_lowercase());
            SchemaMeta { name, relations, functions: vec![] }
        })
        .collect()
}

#[async_trait]
impl Connection for FlightConnection {
    async fn ping(&mut self) -> Result<()> {
        self.rows("SELECT 1").await.map(|_| ())
    }

    async fn execute(&mut self, sql: &str, out: &ResultSet, cancel: &CancellationToken) -> Result<()> {
        if cancel.is_cancelled() {
            bail!("query cancelled");
        }
        if is_update(sql) {
            let done = tokio::select! {
                biased;
                _ = cancel.cancelled() => bail!("query cancelled"),
                r = self.client.execute_update(sql.to_string(), None) => r,
            };
            match done {
                // -1: the server does not know how many.
                Ok(n) => {
                    if let Ok(n) = u64::try_from(n) {
                        out.set_rows_affected(n);
                    }
                    return Ok(());
                }
                // Nothing ran: the server takes every statement as a query.
                Err(e) if is_unimplemented(&e) => {}
                Err(e) => return Err(flight_err(e)),
            }
        }
        // Dropping the call when cancelled resets it on the server.
        let info = tokio::select! {
            biased;
            _ = cancel.cancelled() => bail!("query cancelled"),
            r = self.client.execute(sql.to_string(), None) => r.map_err(flight_err)?,
        };
        let read = tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            r = self.read(&info, out) => Some(r),
        };
        match read {
            Some(Ok(true)) => Ok(()),
            Some(Ok(false)) => {
                // Waited for: servers that cancel by session would otherwise
                // interrupt the next statement.
                cancel_on_server(self.client.clone(), info).await;
                Ok(())
            }
            Some(Err(e)) => Err(e),
            None => {
                cancel_on_server(self.client.clone(), info).await;
                bail!("query cancelled")
            }
        }
    }

    async fn list_schemas(&mut self) -> Result<Vec<String>> {
        let info = self
            .client
            .get_db_schemas(CommandGetDbSchemas { catalog: None, db_schema_filter_pattern: None })
            .await
            .map_err(flight_err)?;
        // catalog_name, db_schema_name
        let mut rows: Vec<(Option<String>, Option<String>)> =
            self.collect(&info).await?.into_iter().map(|r| { let mut r = r.into_iter(); (r.next().flatten(), r.next().flatten()) }).collect();
        if many_catalogs(rows.iter().map(|r| &r.0))
            && let current @ Some(_) = self.current_catalog().await
            && rows.iter().any(|r| r.0 == current)
        {
            rows.retain(|r| r.0 == current);
        }
        let mut names: Vec<String> = rows.iter().map(|(c, s)| display_schema(c.as_deref(), s.as_deref())).collect();
        names.sort_by_key(|s| s.to_lowercase());
        names.dedup();
        Ok(names)
    }

    async fn introspect(&mut self, schemas: &[String]) -> Result<Vec<SchemaMeta>> {
        let mut tables = match self.list_from_information_schema(schemas).await {
            Ok(tables) => tables,
            Err(e) => {
                tracing::debug!("no information_schema over Flight SQL ({e:#}); using GetTables");
                self.list_from_get_tables(schemas).await?
            }
        };
        // Like the other databases: only what the connection's own catalog holds.
        if many_catalogs(tables.iter().map(|t| &t.catalog))
            && let current @ Some(_) = self.current_catalog().await
            && tables.iter().any(|t| t.catalog == current)
        {
            tables.retain(|t| t.catalog == current);
        }
        Ok(group(tables))
    }

    async fn indexes(&mut self, _schema: &str, _table: &str) -> Result<Vec<IndexMeta>> {
        Ok(vec![])
    }

    async fn definition(&mut self, _kind: DefinitionKind, _schema: &str, _name: &str) -> Result<String> {
        bail!("Object definitions are not portable over Flight SQL")
    }

    async fn explain(&mut self, _sql: &str) -> Result<Plan> {
        bail!("EXPLAIN is not portable over Flight SQL")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::{ArrayRef, DictionaryArray, Int64Array, StringViewArray};
    use arrow::datatypes::Int32Type;

    #[test]
    fn reads_addresses() {
        assert_eq!(transport_uri("grpc://localhost:31337").unwrap(), ("http://localhost:31337".into(), false));
        assert_eq!(transport_uri(" grpc+tls://db.example:443/ ").unwrap(), ("https://db.example:443".into(), true));
        assert_eq!(transport_uri("db:32010").unwrap(), ("http://db:32010".into(), false));
        for bad in ["postgres://db", "grpc://", "", "grpc://ana:secret@db:1", "grpc://db:1/sales"] {
            let e = transport_uri(bad).unwrap_err().to_string();
            assert!(!e.contains("secret"), "{e}");
        }
    }

    #[test]
    fn tells_updates_from_queries() {
        assert!(is_update("-- note\n /* x */ insert into t values (1)"));
        assert!(is_update("CREATE TABLE t (id int)"));
        assert!(!is_update("SELECT 1"));
        assert!(!is_update("with x as (select 1) select * from x"));
        assert!(!is_update("/* insert */ select 1"));
        assert!(!is_update("-- insert"));
    }

    #[test]
    fn wire_encodings_become_plain_columns() {
        let dictionary: DictionaryArray<Int32Type> = vec![Some("a"), None, Some("a")].into_iter().collect();
        let batch = RecordBatch::try_from_iter(vec![
            ("d", Arc::new(dictionary) as ArrayRef),
            ("v", Arc::new(StringViewArray::from(vec!["x", "y", "a text longer than a view keeps inline"])) as ArrayRef),
            ("n", Arc::new(Int64Array::from(vec![1, 2, 3])) as ArrayRef),
        ])
        .unwrap();
        let rs = ResultSet::new("");
        rs.set_schema(plain_schema(&batch.schema()));
        assert!(rs.push(plain_batch(&batch).unwrap()));
        assert_eq!(rs.columns().iter().map(|c| c.data_type.as_str()).collect::<Vec<_>>(), ["VARCHAR", "VARCHAR", "BIGINT"]);
        assert_eq!(rs.cell_text(2, 0).as_deref(), Some("a"));
        assert!(rs.is_null(1, 0));
        assert_eq!(rs.cell_text(2, 1).as_deref(), Some("a text longer than a view keeps inline"));
    }

    #[test]
    fn a_table_name_is_listed_once_per_schema() {
        let table = |catalog: &str, columns: usize| Table {
            catalog: Some(catalog.into()),
            schema: Some("main".into()),
            name: "t".into(),
            view: false,
            columns: (0..columns).map(|i| column(format!("c{i}"), "INTEGER".into(), true)).collect(),
        };
        let metas = group(vec![table("a", 1), table("b", 2)]);
        assert_eq!(metas.len(), 1);
        assert_eq!(metas[0].relations.len(), 1);
        assert_eq!(metas[0].relations[0].columns.len(), 1, "columns of two tables are not mixed");
    }
}
