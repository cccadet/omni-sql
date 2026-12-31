//! omni-sql core: domain types, the driver contract and Arrow result sets.

pub mod driver;
pub mod model;
pub mod paths;
pub mod result;

pub use driver::{CancellationToken, CatalogNotes, ConnectParams, Connection, Driver, RunWarning, TableDump};
pub use model::*;
pub use result::{cell_value, BatchSink, CellValue, DocValue, ResultColumn, ResultSet, ResultState};
