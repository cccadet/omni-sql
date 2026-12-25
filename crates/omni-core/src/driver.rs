//! The contract every database driver implements.

use async_trait::async_trait;
pub use tokio_util::sync::CancellationToken;

use crate::model::{ColumnMeta, ConnectionConfig, DefinitionKind, IndexMeta, Plan, RelationMeta, SchemaMeta};
use crate::result::ResultSet;

/// Everything a driver needs to open a connection.
#[derive(Clone)]
pub struct ConnectParams {
    pub config: ConnectionConfig,
    pub password: Option<String>,
}

impl std::fmt::Debug for ConnectParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectParams")
            .field("config", &self.config)
            .field("password", &self.password.as_ref().map(|_| "***"))
            .finish()
    }
}

/// What the last introspection could not show in the catalog itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CatalogNotes {
    /// The listing hit a size bound, so some objects may be missing.
    pub truncated: bool,
    /// S3 prefixes holding DuckLake data files that no configured catalog covers.
    pub ducklake_candidates: Vec<String>,
}

/// What a statement would meet if it ran, for databases that charge by what
/// is read (Firestore).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunWarning {
    /// The database refuses it until an index exists. `create_url` opens the
    /// provider's own page for creating it.
    MissingIndex { message: String, create_url: Option<String> },
    /// It would read this many documents or more.
    ManyReads { at_least: u64 },
}

/// The statements that recreate a table in a dump, by when they must run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TableDump {
    /// Before the table (the sequences its defaults use).
    pub before: Vec<String>,
    pub create: String,
    /// After its rows: indexes, checks, comments.
    pub after: Vec<String>,
    /// After its rows, only when the dump has them: sequence positions.
    pub after_rows: Vec<String>,
    /// Name and `FOREIGN KEY …` definition, added once every table is loaded.
    /// Empty when `create` already has them.
    pub foreign_keys: Vec<(String, String)>,
    /// Columns the server computes: they take no value in an INSERT.
    pub generated: Vec<String>,
}

/// An open database connection. One statement runs at a time; the engine
/// keeps separate connections for metadata and for each editor tab.
#[async_trait]
pub trait Connection: Send {
    /// Cheap liveness check.
    async fn ping(&mut self) -> anyhow::Result<()>;

    /// Runs one statement. Row-returning statements set the schema and push
    /// Arrow batches into `out` until it reports the budget is full; others
    /// set `rows_affected`. Must stop promptly when `cancel` fires (and ask
    /// the server to stop where the protocol allows it). The engine sets the
    /// final state and elapsed time.
    async fn execute(&mut self, sql: &str, out: &ResultSet, cancel: &CancellationToken) -> anyhow::Result<()>;

    async fn list_schemas(&mut self) -> anyhow::Result<Vec<String>>;

    /// Tables, views (with columns and constraints) and functions of the
    /// given schemas; all schemas when empty.
    async fn introspect(&mut self, schemas: &[String]) -> anyhow::Result<Vec<SchemaMeta>>;

    async fn indexes(&mut self, schema: &str, table: &str) -> anyhow::Result<Vec<IndexMeta>>;

    async fn definition(&mut self, kind: DefinitionKind, schema: &str, name: &str) -> anyhow::Result<String>;

    /// What a dump writes for `table`. By default its definition alone.
    async fn dump_table(&mut self, schema: &str, table: &RelationMeta) -> anyhow::Result<TableDump> {
        Ok(TableDump { create: self.definition(DefinitionKind::Table, schema, &table.name).await?, ..Default::default() })
    }

    /// Execution plan without running the statement.
    async fn explain(&mut self, sql: &str) -> anyhow::Result<Plan>;

    /// The columns seen in a few rows, for databases whose listing has none.
    async fn sample(&mut self, _schema: &str, _table: &str) -> anyhow::Result<Vec<ColumnMeta>> {
        anyhow::bail!("this database lists its columns")
    }

    /// How many rows the table has now.
    async fn count_rows(&mut self, _schema: &str, _table: &str) -> anyhow::Result<u64> {
        anyhow::bail!("counting rows is not available for this database")
    }

    /// Checks a statement before it runs with at most `max_rows` rows kept.
    /// `known_rows` is the table's last count.
    async fn preflight(&mut self, _sql: &str, _max_rows: usize, _known_rows: Option<u64>) -> anyhow::Result<Vec<RunWarning>> {
        Ok(vec![])
    }

    /// Notes about the last `introspect`; none by default.
    fn catalog_notes(&self) -> CatalogNotes {
        CatalogNotes::default()
    }
}

/// Opens connections for one or more dialects.
#[async_trait]
pub trait Driver: Send + Sync {
    async fn connect(&self, params: &ConnectParams) -> anyhow::Result<Box<dyn Connection>>;
}
