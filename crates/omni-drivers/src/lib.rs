//! Database drivers. Every driver streams rows into Arrow batches held by a
//! `ResultSet`; the UI reads only the cells it shows.

pub mod batch;
pub mod ddl;
pub mod endpoint;
pub mod flight;
pub mod jdbc;
pub mod mongo;
pub mod mssql;
pub mod mysql;
pub mod odbc;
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
        Dialect::MongoDb => Arc::new(mongo::MongoDriver),
        Dialect::Odbc => Arc::new(odbc::OdbcDriver),
        Dialect::Jdbc => Arc::new(jdbc::JdbcDriver),
        Dialect::FlightSql => Arc::new(flight::FlightDriver),
        _ => return None,
    })
}
