//! Database drivers. Every driver streams rows into Arrow batches held by a
//! `ResultSet`; the UI reads only the cells it shows.

pub mod batch;
pub mod bigquery;
pub mod cassandra;
pub mod clickhouse;
pub mod db2;
pub mod ddl;
pub mod endpoint;
pub mod firestore;
pub mod flight;
mod google;
pub mod hana;
pub mod http;
pub mod jdbc;
mod jwt;
pub mod mongo;
pub mod mssql;
pub mod mysql;
pub mod odbc;
pub mod oracle;
pub mod postgres;
pub mod snowflake;
pub mod sqlite;
pub mod trino;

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
        Dialect::Firestore => Arc::new(firestore::FirestoreDriver),
        Dialect::Odbc => Arc::new(odbc::OdbcDriver),
        Dialect::Jdbc => Arc::new(jdbc::JdbcDriver),
        Dialect::FlightSql => Arc::new(flight::FlightDriver),
        Dialect::BigQuery => Arc::new(bigquery::BigQueryDriver),
        Dialect::Snowflake => Arc::new(snowflake::SnowflakeDriver),
        Dialect::ClickHouse => Arc::new(clickhouse::ClickHouseDriver),
        Dialect::Trino => Arc::new(trino::TrinoDriver),
        Dialect::Cassandra => Arc::new(cassandra::CassandraDriver),
        Dialect::Hana => Arc::new(hana::HanaDriver),
        Dialect::Db2 => Arc::new(db2::Db2Driver),
        _ => return None,
    })
}
