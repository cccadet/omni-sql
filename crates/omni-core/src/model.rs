//! Domain types shared by the store, drivers, SQL tooling and UI.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

/// Database family. The serialized ids match the ones the previous app
/// persisted, so imported connections keep working.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Dialect {
    #[serde(rename = "postgres")]
    Postgres,
    #[serde(rename = "mysql")]
    MySql,
    #[serde(rename = "mariadb")]
    MariaDb,
    #[serde(rename = "sqlserver")]
    SqlServer,
    #[serde(rename = "oracle")]
    Oracle,
    #[serde(rename = "sqlite")]
    Sqlite,
    #[serde(rename = "jdbc-generic")]
    Jdbc,
    #[serde(rename = "odbc")]
    Odbc,
    #[serde(rename = "flight-sql")]
    FlightSql,
    #[serde(rename = "mongodb")]
    MongoDb,
    #[serde(rename = "firestore")]
    Firestore,
    #[serde(rename = "duckdb")]
    DuckDb,
    #[serde(rename = "s3")]
    S3,
    #[serde(rename = "bigquery")]
    BigQuery,
    #[serde(rename = "snowflake")]
    Snowflake,
    #[serde(rename = "clickhouse")]
    ClickHouse,
    #[serde(rename = "trino")]
    Trino,
    /// CQL: Cassandra and ScyllaDB.
    #[serde(rename = "cassandra")]
    Cassandra,
    #[serde(rename = "hana")]
    Hana,
    #[serde(rename = "db2")]
    Db2,
}

impl Dialect {
    pub const ALL: [Dialect; 20] = [
        Dialect::Postgres,
        Dialect::MySql,
        Dialect::MariaDb,
        Dialect::SqlServer,
        Dialect::Oracle,
        Dialect::Sqlite,
        Dialect::DuckDb,
        Dialect::Odbc,
        Dialect::Jdbc,
        Dialect::FlightSql,
        Dialect::MongoDb,
        Dialect::Firestore,
        Dialect::S3,
        Dialect::BigQuery,
        Dialect::Snowflake,
        Dialect::ClickHouse,
        Dialect::Trino,
        Dialect::Cassandra,
        Dialect::Hana,
        Dialect::Db2,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Dialect::Postgres => "postgres",
            Dialect::MySql => "mysql",
            Dialect::MariaDb => "mariadb",
            Dialect::SqlServer => "sqlserver",
            Dialect::Oracle => "oracle",
            Dialect::Sqlite => "sqlite",
            Dialect::Jdbc => "jdbc-generic",
            Dialect::FlightSql => "flight-sql",
            Dialect::Odbc => "odbc",
            Dialect::MongoDb => "mongodb",
            Dialect::Firestore => "firestore",
            Dialect::DuckDb => "duckdb",
            Dialect::S3 => "s3",
            Dialect::BigQuery => "bigquery",
            Dialect::Snowflake => "snowflake",
            Dialect::ClickHouse => "clickhouse",
            Dialect::Trino => "trino",
            Dialect::Cassandra => "cassandra",
            Dialect::Hana => "hana",
            Dialect::Db2 => "db2",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|d| d.id() == id)
    }

    pub fn label(self) -> &'static str {
        match self {
            Dialect::Postgres => "PostgreSQL",
            Dialect::MySql => "MySQL",
            Dialect::MariaDb => "MariaDB",
            Dialect::SqlServer => "SQL Server",
            Dialect::Oracle => "Oracle",
            Dialect::Sqlite => "SQLite",
            Dialect::Jdbc => "JDBC",
            Dialect::FlightSql => "Arrow Flight SQL",
            Dialect::Odbc => "ODBC",
            Dialect::MongoDb => "MongoDB",
            Dialect::Firestore => "Firestore",
            Dialect::DuckDb => "DuckDB",
            Dialect::S3 => "S3",
            Dialect::BigQuery => "BigQuery",
            Dialect::Snowflake => "Snowflake",
            Dialect::ClickHouse => "ClickHouse",
            Dialect::Trino => "Trino",
            Dialect::Cassandra => "Cassandra",
            Dialect::Hana => "SAP HANA",
            Dialect::Db2 => "IBM Db2",
        }
    }

    pub fn default_port(self) -> Option<u16> {
        match self {
            Dialect::Postgres => Some(5432),
            Dialect::MySql | Dialect::MariaDb => Some(3306),
            Dialect::SqlServer => Some(1433),
            Dialect::Oracle => Some(1521),
            Dialect::MongoDb => Some(27017),
            Dialect::ClickHouse => Some(8123),
            Dialect::Trino => Some(8080),
            Dialect::Cassandra => Some(9042),
            Dialect::Hana => Some(39017),
            Dialect::Db2 => Some(50000),
            _ => None,
        }
    }

    /// Whether the endpoint is a local file path rather than host:port.
    pub fn is_file_based(self) -> bool {
        matches!(self, Dialect::Sqlite | Dialect::DuckDb)
    }

    /// Whether the grid can edit rows: the server has transactions the
    /// engine can roll back, and the driver keeps them in one session.
    pub fn edits_rows(self) -> bool {
        matches!(self, Dialect::Postgres | Dialect::MySql | Dialect::MariaDb | Dialect::SqlServer | Dialect::Oracle | Dialect::Sqlite)
    }

    /// Whether tables and schemas can be dumped to a SQL file.
    pub fn dumps(self) -> bool {
        self.edits_rows() || matches!(self, Dialect::Jdbc | Dialect::Odbc | Dialect::FlightSql)
    }

    /// Whether the driver refuses writes on a connection with the `readOnly`
    /// option, so read-only work runs in a session opened with it.
    pub fn enforces_read_only(self) -> bool {
        matches!(
            self,
            Dialect::Postgres | Dialect::MySql | Dialect::MariaDb | Dialect::BigQuery | Dialect::Snowflake | Dialect::ClickHouse | Dialect::Trino
                | Dialect::Cassandra | Dialect::Hana | Dialect::Db2 | Dialect::Firestore
        )
    }

    /// Quote an identifier the way this dialect expects.
    pub fn quote_ident(self, ident: &str) -> String {
        match self {
            Dialect::MySql | Dialect::MariaDb => format!("`{}`", ident.replace('`', "``")),
            Dialect::BigQuery | Dialect::ClickHouse => format!("`{}`", ident.replace('\\', "\\\\").replace('`', "\\`")),
            Dialect::SqlServer => format!("[{}]", ident.replace(']', "]]")),
            _ => format!("\"{}\"", ident.replace('"', "\"\"")),
        }
    }
}

/// A database that speaks the protocol and SQL of another one. It is saved as
/// that dialect plus the `product` option, so everything written for the
/// dialect applies; drivers check the option where the product differs.
#[derive(Debug, PartialEq, Eq)]
pub struct Product {
    pub id: &'static str,
    pub label: &'static str,
    pub dialect: Dialect,
    pub default_port: u16,
    /// Example for the empty database field.
    pub database: &'static str,
    /// The service only accepts encrypted connections.
    pub requires_tls: bool,
}

const fn product(id: &'static str, label: &'static str, dialect: Dialect, default_port: u16, database: &'static str) -> Product {
    Product { id, label, dialect, default_port, database, requires_tls: false }
}

pub const PRODUCTS: &[Product] = &[
    product("cockroachdb", "CockroachDB", Dialect::Postgres, 26257, "defaultdb"),
    product("yugabytedb", "YugabyteDB", Dialect::Postgres, 5433, "yugabyte"),
    product("timescaledb", "TimescaleDB", Dialect::Postgres, 5432, "postgres"),
    Product { requires_tls: true, ..product("supabase", "Supabase", Dialect::Postgres, 5432, "postgres") },
    Product { requires_tls: true, ..product("neon", "Neon", Dialect::Postgres, 5432, "neondb") },
    product("tidb", "TiDB", Dialect::MySql, 4000, "test"),
    product("singlestore", "SingleStore", Dialect::MySql, 3306, "db"),
    product("scylladb", "ScyllaDB", Dialect::Cassandra, 9042, ""),
];

impl fmt::Display for Dialect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// A connection option value, stored as JSON in the app database.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum OptionValue {
    Bool(bool),
    Number(f64),
    Text(String),
}

impl OptionValue {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            OptionValue::Text(s) => Some(s),
            _ => None,
        }
    }
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            OptionValue::Bool(b) => Some(*b),
            OptionValue::Text(s) => match s.as_str() {
                "true" | "1" => Some(true),
                "false" | "0" => Some(false),
                _ => None,
            },
            OptionValue::Number(n) => Some(*n != 0.0),
        }
    }
}

/// Per-connection permission for MCP clients.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpAccess {
    Off,
    #[default]
    Read,
    Write,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConnectionConfig {
    pub id: String,
    pub label: String,
    pub dialect: Dialect,
    /// host[:port][/database], file path, DSN or URL depending on the dialect.
    pub endpoint: String,
    pub user: String,
    #[serde(default)]
    pub options: BTreeMap<String, OptionValue>,
    /// Schemas to introspect; empty means all.
    #[serde(default)]
    pub schemas: Vec<String>,
    #[serde(default)]
    pub group_id: Option<String>,
}

impl ConnectionConfig {
    pub fn new(dialect: Dialect) -> Self {
        Self {
            id: format!("conn-{}", uuid::Uuid::new_v4()),
            label: String::new(),
            dialect,
            endpoint: String::new(),
            user: String::new(),
            options: BTreeMap::new(),
            schemas: Vec::new(),
            group_id: None,
        }
    }

    pub fn option_str(&self, key: &str) -> Option<&str> {
        self.options.get(key).and_then(OptionValue::as_str).filter(|s| !s.is_empty())
    }

    pub fn option_bool(&self, key: &str) -> Option<bool> {
        self.options.get(key).and_then(OptionValue::as_bool)
    }

    /// The product behind a compatible protocol, when it is not the dialect's own.
    pub fn product(&self) -> Option<&'static Product> {
        let id = self.option_str("product")?;
        PRODUCTS.iter().find(|p| p.id == id && p.dialect == self.dialect)
    }

    /// The database's name for the user: the product's, else the dialect's.
    pub fn type_label(&self) -> &'static str {
        self.product().map_or(self.dialect.label(), |p| p.label)
    }

    pub fn mcp_access(&self) -> McpAccess {
        match self.option_str("mcpAccess") {
            Some("off") => McpAccess::Off,
            Some("write") => McpAccess::Write,
            _ => McpAccess::Read,
        }
    }

    /// Keyring slot holding this connection's secret.
    pub fn password_slot(&self) -> String {
        format!("connection:{}", self.id)
    }

    /// Environment tag (production, staging, ...) used to warn before risky SQL.
    pub fn environment(&self) -> Option<&str> {
        self.option_str("environment")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionGroup {
    pub id: String,
    pub name: String,
}

// ───────────────────────── metadata

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RelationKind {
    Table,
    View,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnRef {
    pub schema: String,
    pub table: String,
    pub column: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ColumnMeta {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    #[serde(default)]
    pub is_primary_key: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreign_key_to: Option<ColumnRef>,
    /// Sampled document fields (MongoDB).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<ColumnMeta>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConstraintKind {
    Primary,
    Foreign,
    Unique,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConstraintMeta {
    pub name: String,
    pub kind: ConstraintKind,
    pub columns: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RelationMeta {
    pub name: String,
    pub kind: RelationKind,
    #[serde(default)]
    pub description: Option<String>,
    pub columns: Vec<ColumnMeta>,
    #[serde(default)]
    pub constraints: Vec<ConstraintMeta>,
    /// Counted when the user asks (Firestore charges for it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stats: Option<RelationStats>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelationStats {
    pub rows: u64,
    /// Milliseconds since 1970.
    pub counted_at: i64,
    /// `None`: they could not be read.
    #[serde(default)]
    pub indexes: Option<Vec<IndexMeta>>,
}

impl RelationMeta {
    pub fn primary_key(&self) -> Vec<&str> {
        let from_constraint = self
            .constraints
            .iter()
            .find(|c| c.kind == ConstraintKind::Primary)
            .map(|c| c.columns.iter().map(String::as_str).collect::<Vec<_>>());
        from_constraint.unwrap_or_else(|| {
            self.columns.iter().filter(|c| c.is_primary_key).map(|c| c.name.as_str()).collect()
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FunctionMeta {
    pub name: String,
    #[serde(default)]
    pub signature: String,
    #[serde(default)]
    pub return_type: Option<String>,
    #[serde(default)]
    pub kind: FunctionKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FunctionKind {
    #[default]
    Function,
    Procedure,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SchemaMeta {
    pub name: String,
    pub relations: Vec<RelationMeta>,
    #[serde(default)]
    pub functions: Vec<FunctionMeta>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexMeta {
    pub name: String,
    pub unique: bool,
    pub primary: bool,
    pub columns: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DefinitionKind {
    Table,
    View,
    Function,
    Procedure,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlanFormat {
    Text,
    Json,
    Xml,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    pub format: PlanFormat,
    pub text: String,
}
