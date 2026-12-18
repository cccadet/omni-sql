//! The contract every database driver implements.

use async_trait::async_trait;
pub use tokio_util::sync::CancellationToken;

use crate::model::{ConnectionConfig, DefinitionKind, IndexMeta, Plan, SchemaMeta};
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

    /// Execution plan without running the statement.
    async fn explain(&mut self, sql: &str) -> anyhow::Result<Plan>;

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
