//! Generic ODBC through `odbc-api`: a DSN or a full connection string, the
//! installed driver does the rest. Values are fetched as UTF-16 text (exact
//! decimals, correct accents on Windows code pages) and stored with the Arrow
//! type that fits the column. ODBC calls block, so each runs on Tokio's
//! blocking pool; cancellation is checked between fetched blocks (a
//! statement that never returns a block is stopped by the engine resetting
//! the session).

use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
#[allow(deprecated)] // ColumnarDynBuffer has no typed text views yet.
use odbc_api::buffers::{BufferDesc, ColumnarAnyBuffer};
use odbc_api::{ConnectionOptions, Cursor, DataType, Environment};
use omni_core::{
    CancellationToken, ColumnMeta, ConnectParams, Connection, DefinitionKind, Driver, IndexMeta, Plan, RelationKind, RelationMeta,
    ResultSet, SchemaMeta,
};

use crate::batch::{BatchWriter, ColSpec, Kind, Val};

const DEFAULT_TIMEOUT_SECS: u32 = 30;
const BATCH_ROWS: usize = 256;
/// Longest text kept per cell (characters); longer values are cut by the
/// driver.
const MAX_TEXT: usize = 16 * 1024;

fn environment() -> Result<&'static Environment> {
    static ENV: OnceLock<std::result::Result<Environment, String>> = OnceLock::new();
    ENV.get_or_init(|| Environment::new().map_err(|e| e.to_string()))
        .as_ref()
        .map_err(|e| anyhow!("The ODBC driver manager could not start: {e}. On Linux install unixODBC (libodbc2)."))
}

/// `DSN=name` for a bare name; a value with `=` is used as given. User and
/// password are appended as `UID`/`PWD`, braced so `;` and `}` are safe.
pub fn connection_string(endpoint: &str, user: &str, password: Option<&str>) -> String {
    let brace = |v: &str| format!("{{{}}}", v.replace('}', "}}"));
    let endpoint = endpoint.trim();
    let base = if endpoint.contains('=') { endpoint.to_string() } else { format!("DSN={}", brace(endpoint)) };
    let mut parts = vec![base.trim_end_matches(';').to_string()];
    if !user.is_empty() {
        parts.push(format!("UID={}", brace(user)));
    }
    if let Some(p) = password.filter(|p| !p.is_empty()) {
        parts.push(format!("PWD={}", brace(p)));
    }
    parts.join(";")
}

/// Hides any password a driver echoes back in a message.
fn mask(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    let mut rest = message;
    while let Some(i) = rest.to_ascii_uppercase().find("PWD=").or_else(|| rest.to_ascii_uppercase().find("PASSWORD=")) {
        let key_len = if rest[i..].to_ascii_uppercase().starts_with("PWD=") { 4 } else { 9 };
        out.push_str(&rest[..i + key_len]);
        out.push_str("***");
        let value = &rest[i + key_len..];
        let end = if value.starts_with('{') {
            // `}}` is an escaped brace inside a braced value.
            let b = value.as_bytes();
            let mut i = 1;
            loop {
                match b.get(i) {
                    None => break value.len(),
                    Some(b'}') if b.get(i + 1) == Some(&b'}') => i += 2,
                    Some(b'}') => break i + 1,
                    _ => i += 1,
                }
            }
        } else {
            value.find(';').unwrap_or(value.len())
        };
        rest = &value[end..];
    }
    out.push_str(rest);
    out
}

fn odbc_err(e: odbc_api::Error) -> anyhow::Error {
    anyhow!("{}", mask(&e.to_string()))
}

pub struct OdbcDriver;

#[async_trait]
impl Driver for OdbcDriver {
    async fn connect(&self, params: &ConnectParams) -> Result<Box<dyn Connection>> {
        let config = &params.config;
        if config.endpoint.trim().is_empty() {
            bail!("ODBC needs a DSN or a connection string");
        }
        let timeout = config.option_str("timeout").and_then(|t| t.parse().ok()).filter(|t| *t > 0).unwrap_or(DEFAULT_TIMEOUT_SECS);
        let cs = connection_string(&config.endpoint, &config.user, params.password.as_deref());
        let conn = tokio::task::spawn_blocking(move || -> Result<odbc_api::Connection<'static>> {
            let env = environment()?;
            let options = ConnectionOptions { login_timeout_sec: Some(timeout), ..Default::default() };
            env.connect_with_connection_string(&cs, options).map_err(odbc_err)
        })
        .await??;
        Ok(Box::new(OdbcConnection { conn: Arc::new(Mutex::new(conn)), timeout: timeout as usize }))
    }
}

pub struct OdbcConnection {
    conn: Arc<Mutex<odbc_api::Connection<'static>>>,
    timeout: usize,
}

impl OdbcConnection {
    async fn blocking<T: Send + 'static>(
        &self,
        f: impl FnOnce(&odbc_api::Connection<'static>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let conn = self.conn.clone();
        tokio::task::spawn_blocking(move || {
            let guard = conn.lock().map_err(|_| anyhow!("the ODBC connection is unusable after a crash"))?;
            f(&guard)
        })
        .await?
    }
}

fn kind_of(t: DataType) -> Kind {
    match t {
        DataType::TinyInt | DataType::SmallInt | DataType::Integer | DataType::BigInt => Kind::Int,
        DataType::Real | DataType::Float { .. } | DataType::Double => Kind::Float,
        DataType::Bit => Kind::Bool,
        _ => Kind::Text,
    }
}

fn type_name(t: DataType) -> String {
    match t {
        DataType::Char { length } => format!("CHAR({})", length.map_or(0, |l| l.get())),
        DataType::WChar { length } => format!("NCHAR({})", length.map_or(0, |l| l.get())),
        DataType::Varchar { .. } | DataType::LongVarchar { .. } => "VARCHAR".into(),
        DataType::WVarchar { .. } | DataType::WLongVarchar { .. } => "NVARCHAR".into(),
        DataType::Decimal { precision, scale } => format!("DECIMAL({precision},{scale})"),
        DataType::Numeric { precision, scale } => format!("NUMERIC({precision},{scale})"),
        DataType::TinyInt => "TINYINT".into(),
        DataType::SmallInt => "SMALLINT".into(),
        DataType::Integer => "INTEGER".into(),
        DataType::BigInt => "BIGINT".into(),
        DataType::Real => "REAL".into(),
        DataType::Float { .. } => "FLOAT".into(),
        DataType::Double => "DOUBLE".into(),
        DataType::Bit => "BIT".into(),
        DataType::Date => "DATE".into(),
        DataType::Time { .. } => "TIME".into(),
        DataType::Timestamp { .. } => "TIMESTAMP".into(),
        DataType::Binary { .. } | DataType::Varbinary { .. } | DataType::LongVarbinary { .. } => "BINARY".into(),
        other => format!("{other:?}").split([' ', '{']).next().unwrap_or("UNKNOWN").to_uppercase(),
    }
}

/// Reads the cursor in blocks into `out`; stops when the result is full or
/// the run is cancelled.
fn read_cursor(mut cursor: impl Cursor, out: &ResultSet, cancel: &CancellationToken) -> Result<()> {
    let n = cursor.num_result_cols().map_err(odbc_err)? as u16;
    let mut specs = Vec::with_capacity(n as usize);
    let mut numeric = Vec::with_capacity(n as usize);
    for i in 1..=n {
        let name = cursor.col_name(i).map_err(odbc_err)?;
        let t = cursor.col_data_type(i).map_err(odbc_err)?;
        numeric.push(matches!(t, DataType::Decimal { .. } | DataType::Numeric { .. } | DataType::Real | DataType::Float { .. } | DataType::Double));
        specs.push(ColSpec { name: if name.is_empty() { format!("column_{i}") } else { name }, db_type: type_name(t), kind: kind_of(t) });
    }
    let descs = (0..n).map(|_| BufferDesc::WText { max_str_len: MAX_TEXT });
    #[allow(deprecated)]
    let buffer = ColumnarAnyBuffer::from_descs(BATCH_ROWS, descs);
    let mut block = cursor.bind_buffer(buffer).map_err(odbc_err)?;
    let mut writer = BatchWriter::new(out, &specs);
    while let Some(batch) = block.fetch().map_err(odbc_err)? {
        if cancel.is_cancelled() {
            bail!("query cancelled");
        }
        let columns: Vec<_> = (0..n as usize).map(|c| batch.column(c).as_w_text_view()).collect();
        for row in 0..batch.num_rows() {
            let values = columns.iter().zip(&numeric).map(|(col, numeric)| match col.as_ref().and_then(|c| c.get(row)) {
                None => Val::Null,
                // Some drivers (e.g. Windows' "SQL Server") follow the
                // regional decimal comma; numbers never carry grouping.
                Some(u16s) if *numeric => Val::Text(String::from_utf16_lossy(u16s).replace(',', ".")),
                Some(u16s) => Val::Text(String::from_utf16_lossy(u16s)),
            });
            if !writer.push_row(values) {
                return Ok(());
            }
        }
    }
    Ok(())
}

fn text<const N: usize>(v: &odbc_api::parameter::VarCharArray<N>) -> Option<String> {
    v.as_str().ok().flatten().map(str::to_string).filter(|s| !s.is_empty())
}

#[async_trait]
impl Connection for OdbcConnection {
    async fn ping(&mut self) -> Result<()> {
        self.blocking(|c| if c.is_dead().map_err(odbc_err)? { bail!("the ODBC connection was lost") } else { Ok(()) }).await
    }

    async fn execute(&mut self, sql: &str, out: &ResultSet, cancel: &CancellationToken) -> Result<()> {
        let (sql, out, cancel, timeout) = (sql.to_string(), out.clone(), cancel.clone(), self.timeout);
        self.blocking(move |c| {
            let mut stmt = c.preallocate().map_err(odbc_err)?;
            stmt.set_query_timeout_sec(timeout).map_err(odbc_err)?;
            let rows = match stmt.execute(&sql, ()).map_err(odbc_err)? {
                Some(cursor) => {
                    read_cursor(cursor, &out, &cancel)?;
                    true
                }
                None => false,
            };
            if !rows && let Some(n) = stmt.row_count().map_err(odbc_err)? {
                out.set_rows_affected(n as u64);
            }
            Ok(())
        })
        .await
    }

    async fn list_schemas(&mut self) -> Result<Vec<String>> {
        let mut names: Vec<String> = self.table_refs().await?.into_iter().map(|t| t.display_schema).collect();
        names.sort_by_key(|s| s.to_lowercase());
        names.dedup();
        Ok(names)
    }

    async fn introspect(&mut self, schemas: &[String]) -> Result<Vec<SchemaMeta>> {
        let refs: Vec<TableRef> =
            self.table_refs().await?.into_iter().filter(|r| schemas.is_empty() || schemas.contains(&r.display_schema)).collect();
        let metas = self
            .blocking(move |c| {
                let mut grouped: Vec<SchemaMeta> = vec![];
                for r in refs {
                    let mut columns = vec![];
                    for row in c.columns(r.catalog.as_deref().unwrap_or(""), r.schema.as_deref().unwrap_or(""), &r.name, "").map_err(odbc_err)? {
                        let row = row.map_err(odbc_err)?;
                        columns.push(ColumnMeta {
                            name: text(&row.column_name).unwrap_or_else(|| format!("column_{}", columns.len() + 1)),
                            data_type: text(&row.type_name).unwrap_or_else(|| row.data_type.to_string()),
                            nullable: row.nullable != 0,
                            is_primary_key: false,
                            default_value: text(&row.column_default),
                            description: text(&row.remarks).map(|s| s.trim().to_string()),
                            foreign_key_to: None,
                            fields: vec![],
                        });
                    }
                    // Not every driver implements SQLPrimaryKeys; no key is fine.
                    if let Ok(keys) = c.primary_keys(r.catalog.as_deref(), r.schema.as_deref(), &r.name) {
                        for key in keys.flatten() {
                            if let Some(name) = text(&key.column)
                                && let Some(col) = columns.iter_mut().find(|c| c.name == name)
                            {
                                col.is_primary_key = true;
                            }
                        }
                    }
                    let relation = RelationMeta { name: r.name, kind: r.kind, description: r.description, columns, constraints: vec![], stats: None };
                    match grouped.iter_mut().find(|s| s.name == r.display_schema) {
                        Some(s) => s.relations.push(relation),
                        None => grouped.push(SchemaMeta { name: r.display_schema, relations: vec![relation], functions: vec![] }),
                    }
                }
                grouped.sort_by_key(|s| s.name.to_lowercase());
                Ok(grouped)
            })
            .await?;
        Ok(metas)
    }

    async fn indexes(&mut self, _schema: &str, _table: &str) -> Result<Vec<IndexMeta>> {
        Ok(vec![])
    }

    async fn definition(&mut self, _kind: DefinitionKind, _schema: &str, _name: &str) -> Result<String> {
        bail!("Object definitions are not portable over ODBC")
    }

    async fn explain(&mut self, _sql: &str) -> Result<Plan> {
        bail!("EXPLAIN is not portable over ODBC")
    }
}

struct TableRef {
    catalog: Option<String>,
    schema: Option<String>,
    display_schema: String,
    name: String,
    kind: RelationKind,
    description: Option<String>,
}

impl OdbcConnection {
    async fn table_refs(&self) -> Result<Vec<TableRef>> {
        self.blocking(|c| {
            let mut refs: Vec<TableRef> = vec![];
            for row in c.tables("", "", "", "TABLE,VIEW").map_err(odbc_err)? {
                let row = row.map_err(odbc_err)?;
                let Some(name) = text(&row.table) else { continue };
                let (catalog, schema) = (text(&row.catalog), text(&row.schema));
                if refs.iter().any(|r| r.catalog == catalog && r.schema == schema && r.name == name) {
                    continue;
                }
                let kind = if text(&row.table_type).is_some_and(|t| t.to_uppercase().contains("VIEW")) {
                    RelationKind::View
                } else {
                    RelationKind::Table
                };
                let display_schema = schema.clone().or_else(|| catalog.clone()).unwrap_or_else(|| "default".into());
                refs.push(TableRef { catalog, schema, display_schema, name, kind, description: text(&row.remarks).map(|s| s.trim().to_string()) });
            }
            Ok(refs)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_connection_strings() {
        assert_eq!(connection_string("Sales", "ana", Some("p;w}d")), "DSN={Sales};UID={ana};PWD={p;w}}d}");
        assert_eq!(connection_string("DRIVER={SQLite3};Database=x.db;", "", None), "DRIVER={SQLite3};Database=x.db");
    }

    #[test]
    fn masks_passwords() {
        assert_eq!(mask("bad DSN=x;PWD={a;b}};c};UID=u"), "bad DSN=x;PWD=***;UID=u");
        assert_eq!(mask("password=secret;x"), "password=***;x");
        assert_eq!(mask("nothing here"), "nothing here");
    }
}
