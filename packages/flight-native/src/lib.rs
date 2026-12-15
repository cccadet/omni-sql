//! Arrow Flight SQL client exposed to Node through Node-API (napi-rs).
//!
//! The backend adapter (`@omni-sql/adapters-flight`) drives this addon. Results
//! cross the boundary as JSON strings: one parse in JS is cheaper and simpler
//! than building nested napi objects cell by cell, and the cell encoding below
//! keeps values JSON-safe (64-bit integers outside the JS safe range, decimals,
//! temporals and binaries become strings).

use std::collections::{HashMap, VecDeque};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use arrow_array::cast::AsArray;
use arrow_array::types::{
    Float16Type, Float32Type, Float64Type, Int16Type, Int32Type, Int64Type, Int8Type, UInt16Type,
    UInt32Type, UInt64Type, UInt8Type,
};
use arrow_array::{Array, ArrayRef, RecordBatch};
use arrow_cast::display::{ArrayFormatter, FormatOptions};
use arrow_flight::decode::FlightRecordBatchStream;
use arrow_flight::sql::client::FlightSqlServiceClient;
use arrow_flight::sql::{CommandGetDbSchemas, CommandGetTables};
use arrow_flight::{FlightInfo, Ticket};
use arrow_schema::{DataType, Schema, SchemaRef};
use futures::StreamExt;
use napi::bindgen_prelude::*;
use napi_derive::napi;
use serde_json::{json, Map, Value};
use tokio::sync::Mutex;
use tonic::transport::{Channel, ClientTlsConfig, Endpoint};

const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;
const DEFAULT_TIMEOUT_MS: u32 = 30_000;

#[napi(object)]
pub struct ConnectOptions {
    /// `grpc://host:port`, `grpc+tcp://host:port` or `grpc+tls://host:port`.
    pub endpoint: String,
    pub username: Option<String>,
    pub password: Option<String>,
    /// Bearer token used when there is no username (e.g. personal access tokens).
    pub token: Option<String>,
    /// Extra gRPC metadata sent on every call (e.g. routing or catalog hints).
    pub headers: Option<HashMap<String, String>>,
    pub timeout_ms: Option<u32>,
}

fn err(message: impl std::fmt::Display) -> Error {
    Error::from_reason(message.to_string())
}

/// Maps a user-facing Flight URI to the URI tonic expects, returning whether TLS is on.
fn transport_uri(endpoint: &str) -> Result<(String, bool)> {
    let trimmed = endpoint.trim();
    let (rest, tls) = if let Some(rest) = trimmed.strip_prefix("grpc+tls://") {
        (rest, true)
    } else if let Some(rest) = trimmed.strip_prefix("grpc+tcp://") {
        (rest, false)
    } else if let Some(rest) = trimmed.strip_prefix("grpc://") {
        (rest, false)
    } else if let Some(rest) = trimmed.strip_prefix("https://") {
        (rest, true)
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        (rest, false)
    } else if !trimmed.contains("://") {
        (trimmed, false)
    } else {
        return Err(err(format!(
            "unsupported Flight URI scheme in '{trimmed}'; use grpc://, grpc+tcp:// or grpc+tls://"
        )));
    };
    let host = rest.trim_end_matches('/');
    if host.is_empty() {
        return Err(err("Flight endpoint requires host:port"));
    }
    Ok((format!("{}://{host}", if tls { "https" } else { "http" }), tls))
}

async fn open_channel(endpoint: &str, timeout: Duration) -> Result<Channel> {
    let (uri, tls) = transport_uri(endpoint)?;
    let mut builder = Endpoint::from_str(&uri)
        .map_err(|e| err(format!("invalid Flight endpoint: {e}")))?
        .connect_timeout(timeout)
        .tcp_keepalive(Some(Duration::from_secs(30)))
        .http2_keep_alive_interval(Duration::from_secs(30))
        .keep_alive_while_idle(true);
    if tls {
        builder = builder
            .tls_config(ClientTlsConfig::new().with_native_roots())
            .map_err(|e| err(format!("TLS configuration failed: {e}")))?;
    }
    builder
        .connect()
        .await
        .map_err(|e| err(format!("network: cannot connect to Flight endpoint {endpoint}: {}", source_chain(&e))))
}

fn source_chain(error: &dyn std::error::Error) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(inner) = source {
        let text = inner.to_string();
        if !message.contains(&text) {
            message.push_str(": ");
            message.push_str(&text);
        }
        source = inner.source();
    }
    message
}

#[napi]
pub struct FlightSqlConnection {
    client: FlightSqlServiceClient<Channel>,
    timeout: Duration,
}

#[napi]
impl FlightSqlConnection {
    /// Opens the gRPC channel and authenticates (basic handshake or bearer token).
    #[napi(factory)]
    pub async fn connect(options: ConnectOptions) -> Result<FlightSqlConnection> {
        let timeout = Duration::from_millis(u64::from(options.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS).max(1)));
        let channel = open_channel(&options.endpoint, timeout).await?;
        let mut client = FlightSqlServiceClient::new(channel);
        for (key, value) in options.headers.unwrap_or_default() {
            client.set_header(key.to_ascii_lowercase(), value);
        }
        let username = options.username.unwrap_or_default();
        if !username.is_empty() {
            let password = options.password.unwrap_or_default();
            tokio::time::timeout(timeout, client.handshake(&username, &password))
                .await
                .map_err(|_| err("timeout: Flight handshake timed out"))?
                .map_err(|e| err(format!("credentials: Flight handshake failed: {e}")))?;
        } else if let Some(token) = options.token.or(options.password).filter(|t| !t.is_empty()) {
            client.set_token(token);
        }
        Ok(FlightSqlConnection { client, timeout })
    }

    /// Starts a query and returns a cursor over its record batches.
    #[napi]
    pub async fn query(&self, sql: String) -> Result<FlightCursor> {
        let mut client = self.client.clone();
        let info = tokio::time::timeout(self.timeout, client.execute(sql, None))
            .await
            .map_err(|_| err("timeout: Flight query planning timed out"))?
            .map_err(|e| err(e))?;
        Ok(FlightCursor::new(client, info))
    }

    /// Runs a statement through the Flight SQL update path and returns the affected row count.
    #[napi]
    pub async fn execute_update(&self, sql: String) -> Result<i64> {
        let mut client = self.client.clone();
        tokio::time::timeout(self.timeout, client.execute_update(sql, None))
            .await
            .map_err(|_| err("timeout: Flight update timed out"))?
            .map_err(|e| err(e))
    }

    /// Returns JSON `[{catalog, schema}]` from GetDbSchemas.
    #[napi]
    pub async fn schemas(&self) -> Result<String> {
        let mut client = self.client.clone();
        let info = client
            .get_db_schemas(CommandGetDbSchemas { catalog: None, db_schema_filter_pattern: None })
            .await
            .map_err(|e| err(e))?;
        let batches = collect(client, info).await?;
        let mut out = Vec::new();
        for batch in &batches {
            let catalogs = string_column(batch, "catalog_name")?;
            let schemas = string_column(batch, "db_schema_name")?;
            for row in 0..batch.num_rows() {
                out.push(json!({ "catalog": catalogs[row], "schema": schemas[row] }));
            }
        }
        Ok(Value::Array(out).to_string())
    }

    /// Returns JSON `[{catalog, schema, name, type, columns?}]` from GetTables.
    /// Column lists come from the IPC schema when the server can include it.
    #[napi]
    pub async fn tables(&self, schema: Option<String>) -> Result<String> {
        let mut client = self.client.clone();
        let command = |include_schema| CommandGetTables {
            catalog: None,
            db_schema_filter_pattern: schema.clone().map(|value| like_literal(&value)),
            table_name_filter_pattern: None,
            table_types: vec![],
            include_schema,
        };
        let (info, with_schema) = match client.get_tables(command(true)).await {
            Ok(info) => (info, true),
            Err(_) => (client.get_tables(command(false)).await.map_err(|e| err(e))?, false),
        };
        let batches = collect(client, info).await?;
        let mut out = Vec::new();
        for batch in &batches {
            let catalogs = string_column(batch, "catalog_name")?;
            let schemas = string_column(batch, "db_schema_name")?;
            let names = string_column(batch, "table_name")?;
            let types = string_column(batch, "table_type")?;
            let ipc = if with_schema { batch.column_by_name("table_schema") } else { None };
            for row in 0..batch.num_rows() {
                let mut table = Map::new();
                table.insert("catalog".into(), json!(catalogs[row]));
                table.insert("schema".into(), json!(schemas[row]));
                table.insert("name".into(), json!(names[row]));
                table.insert("type".into(), json!(types[row]));
                if let Some(columns) = ipc.and_then(|array| table_columns(array, row)) {
                    table.insert("columns".into(), columns);
                }
                out.push(Value::Object(table));
            }
        }
        Ok(Value::Array(out).to_string())
    }
}

/// Escapes LIKE metacharacters so a schema filter matches one schema exactly.
fn like_literal(value: &str) -> String {
    value.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
}

fn table_columns(array: &ArrayRef, row: usize) -> Option<Value> {
    if array.is_null(row) {
        return None;
    }
    let bytes: &[u8] = match array.data_type() {
        DataType::Binary => array.as_binary::<i32>().value(row),
        DataType::LargeBinary => array.as_binary::<i64>().value(row),
        DataType::BinaryView => array.as_binary_view().value(row),
        _ => return None,
    };
    let schema = arrow_ipc::convert::try_schema_from_ipc_buffer(bytes).ok()?;
    Some(columns_json(&schema))
}

fn columns_json(schema: &Schema) -> Value {
    Value::Array(
        schema
            .fields()
            .iter()
            .map(|field| json!({ "name": field.name(), "dataType": type_name(field.data_type()), "nullable": field.is_nullable() }))
            .collect(),
    )
}

fn type_name(data_type: &DataType) -> String {
    data_type.to_string()
}

fn string_column(batch: &RecordBatch, name: &str) -> Result<Vec<Option<String>>> {
    let Some(array) = batch.column_by_name(name) else {
        return Ok(vec![None; batch.num_rows()]);
    };
    let utf8 = arrow_cast::cast(array, &DataType::Utf8).map_err(|e| err(e))?;
    let strings = utf8.as_string::<i32>();
    Ok((0..strings.len()).map(|row| (!strings.is_null(row)).then(|| strings.value(row).to_string())).collect())
}

async fn collect(mut client: FlightSqlServiceClient<Channel>, info: FlightInfo) -> Result<Vec<RecordBatch>> {
    let mut batches = Vec::new();
    for endpoint in info.endpoint {
        let Some(ticket) = endpoint.ticket else { continue };
        let mut stream = client.do_get(ticket).await.map_err(|e| err(e))?;
        while let Some(batch) = stream.next().await {
            batches.push(batch.map_err(|e| err(e))?);
        }
    }
    Ok(batches)
}

struct CursorState {
    client: FlightSqlServiceClient<Channel>,
    tickets: VecDeque<Ticket>,
    stream: Option<FlightRecordBatchStream>,
    pending: Option<RecordBatch>,
    schema: Option<SchemaRef>,
    closed: bool,
}

/// Pull-based reader over a query's endpoints. Each `next` returns at most
/// `maxRows` rows so the adapter can honor row limits and stream batches.
#[napi]
pub struct FlightCursor {
    state: Arc<Mutex<CursorState>>,
}

impl FlightCursor {
    fn new(client: FlightSqlServiceClient<Channel>, info: FlightInfo) -> Self {
        let schema = info.clone().try_decode_schema().ok().filter(|schema| !schema.fields().is_empty()).map(Arc::new);
        let tickets = info.endpoint.into_iter().filter_map(|endpoint| endpoint.ticket).collect();
        FlightCursor {
            state: Arc::new(Mutex::new(CursorState { client, tickets, stream: None, pending: None, schema, closed: false })),
        }
    }
}

#[napi]
impl FlightCursor {
    /// JSON `{columns, rows, done}`. `done` means no further call will return rows.
    #[napi]
    pub async fn next(&self, max_rows: u32) -> Result<String> {
        let max_rows = max_rows.max(1) as usize;
        let mut guard = self.state.lock().await;
        let state = &mut *guard;
        loop {
            if state.closed {
                return Ok(page(state.schema.as_deref(), None, true));
            }
            if let Some(batch) = state.pending.take() {
                if batch.num_rows() > max_rows {
                    state.pending = Some(batch.slice(max_rows, batch.num_rows() - max_rows));
                    let head = batch.slice(0, max_rows);
                    return Ok(page(Some(head.schema().as_ref()), Some(&head), false));
                }
                if batch.num_rows() > 0 {
                    return Ok(page(Some(batch.schema().as_ref()), Some(&batch), false));
                }
                continue;
            }
            if let Some(stream) = state.stream.as_mut() {
                match stream.next().await {
                    Some(Ok(batch)) => {
                        if state.schema.is_none() {
                            state.schema = Some(batch.schema());
                        }
                        state.pending = Some(batch);
                        continue;
                    }
                    Some(Err(error)) => {
                        state.closed = true;
                        state.stream = None;
                        return Err(err(error));
                    }
                    None => {
                        if state.schema.is_none() {
                            state.schema = stream.schema().cloned();
                        }
                        state.stream = None;
                        continue;
                    }
                }
            }
            let Some(ticket) = state.tickets.pop_front() else {
                state.closed = true;
                return Ok(page(state.schema.as_deref(), None, true));
            };
            let mut client = state.client.clone();
            let stream = client.do_get(ticket).await.map_err(|e| err(e))?;
            state.stream = Some(stream);
        }
    }

    /// Drops the open stream, which cancels the gRPC call on the server.
    #[napi]
    pub async fn close(&self) -> Result<()> {
        let mut state = self.state.lock().await;
        state.closed = true;
        state.stream = None;
        state.pending = None;
        state.tickets.clear();
        Ok(())
    }
}

fn page(schema: Option<&Schema>, batch: Option<&RecordBatch>, done: bool) -> String {
    let columns = schema.map(columns_json).unwrap_or_else(|| Value::Array(vec![]));
    let rows = batch.map(rows_json).unwrap_or_default();
    json!({ "columns": columns, "rows": rows, "done": done }).to_string()
}

fn rows_json(batch: &RecordBatch) -> Vec<Value> {
    let options = FormatOptions::default().with_display_error(true);
    let formatters: Vec<Option<ArrayFormatter>> =
        batch.columns().iter().map(|array| ArrayFormatter::try_new(array.as_ref(), &options).ok()).collect();
    (0..batch.num_rows())
        .map(|row| {
            Value::Array(
                batch
                    .columns()
                    .iter()
                    .zip(&formatters)
                    .map(|(array, formatter)| cell(array, formatter.as_ref(), row))
                    .collect(),
            )
        })
        .collect()
}

fn safe_i64(value: i64) -> Value {
    if (-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(&value) { json!(value) } else { json!(value.to_string()) }
}

fn float(value: f64) -> Value {
    if value.is_finite() { json!(value) } else { json!(value.to_string()) }
}

fn cell(array: &ArrayRef, formatter: Option<&ArrayFormatter>, row: usize) -> Value {
    if array.is_null(row) {
        return Value::Null;
    }
    match array.data_type() {
        DataType::Null => Value::Null,
        DataType::Boolean => json!(array.as_boolean().value(row)),
        DataType::Int8 => json!(array.as_primitive::<Int8Type>().value(row)),
        DataType::Int16 => json!(array.as_primitive::<Int16Type>().value(row)),
        DataType::Int32 => json!(array.as_primitive::<Int32Type>().value(row)),
        DataType::Int64 => safe_i64(array.as_primitive::<Int64Type>().value(row)),
        DataType::UInt8 => json!(array.as_primitive::<UInt8Type>().value(row)),
        DataType::UInt16 => json!(array.as_primitive::<UInt16Type>().value(row)),
        DataType::UInt32 => json!(array.as_primitive::<UInt32Type>().value(row)),
        DataType::UInt64 => {
            let value = array.as_primitive::<UInt64Type>().value(row);
            if value <= MAX_SAFE_INTEGER as u64 { json!(value) } else { json!(value.to_string()) }
        }
        DataType::Float16 => float(f64::from(array.as_primitive::<Float16Type>().value(row))),
        DataType::Float32 => float(f64::from(array.as_primitive::<Float32Type>().value(row))),
        DataType::Float64 => float(array.as_primitive::<Float64Type>().value(row)),
        DataType::Utf8 => json!(array.as_string::<i32>().value(row)),
        DataType::LargeUtf8 => json!(array.as_string::<i64>().value(row)),
        DataType::Utf8View => json!(array.as_string_view().value(row)),
        _ => formatter.map(|f| json!(f.value(row).to_string())).unwrap_or(Value::Null),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_array::{Int64Array, StringArray, TimestampMicrosecondArray};
    use arrow_schema::{Field, TimeUnit};

    #[test]
    fn maps_flight_uris_to_transport_uris() {
        assert_eq!(transport_uri("grpc://localhost:31337").unwrap(), ("http://localhost:31337".into(), false));
        assert_eq!(transport_uri("grpc+tcp://db:1/").unwrap(), ("http://db:1".into(), false));
        assert_eq!(transport_uri("grpc+tls://db.example:443").unwrap(), ("https://db.example:443".into(), true));
        assert_eq!(transport_uri("db:31337").unwrap(), ("http://db:31337".into(), false));
        assert!(transport_uri("postgres://db").is_err());
        assert!(transport_uri("grpc://").is_err());
    }

    #[test]
    fn encodes_cells_json_safely() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("big", DataType::Int64, true),
            Field::new("name", DataType::Utf8, true),
            Field::new("at", DataType::Timestamp(TimeUnit::Microsecond, None), true),
        ]));
        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(Int64Array::from(vec![Some(1), Some(i64::MAX), None])),
                Arc::new(StringArray::from(vec![Some("a"), None, Some("c")])),
                Arc::new(TimestampMicrosecondArray::from(vec![Some(0), None, None])),
            ],
        )
        .unwrap();
        let rows = rows_json(&batch);
        assert_eq!(rows[0], json!([1, "a", "1970-01-01T00:00:00"]));
        assert_eq!(rows[1], json!([i64::MAX.to_string(), null, null]));
        assert_eq!(rows[2], json!([null, "c", null]));
    }

    #[test]
    fn escapes_like_patterns() {
        assert_eq!(like_literal("my_schema%"), "my\\_schema\\%");
    }
}
