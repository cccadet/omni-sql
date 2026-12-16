//! Database drivers. Every driver streams rows into Arrow batches held by a
//! `ResultSet`; the UI reads only the cells it shows.

pub mod batch;
pub mod ddl;
pub mod endpoint;
pub mod mssql;
pub mod mysql;
pub mod oracle;
pub mod postgres;
pub mod sqlite;

use std::sync::Arc;

use omni_core::{Dialect, Driver};

/// The driver for a dialect, or `None` when it is not available in this
/// build yet.
pub fn driver_for(dialect: Dialect) -> Option<Arc<dyn Driver>> {
    Some(match dialect {
        Dialect::Postgres => Arc::new(postgres::PostgresDriver),
        Dialect::MySql | Dialect::MariaDb => Arc::new(mysql::MySqlDriver),
        Dialect::SqlServer => Arc::new(mssql::MssqlDriver),
        Dialect::Sqlite => Arc::new(sqlite::SqliteDriver),
        Dialect::Oracle => Arc::new(oracle::OracleDriver),
        _ => return None,
    })
}
