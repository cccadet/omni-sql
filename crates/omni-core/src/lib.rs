//! omni-sql core: domain types, the driver contract and Arrow result sets.

pub mod driver;
pub mod model;
pub mod result;

pub use driver::{CancellationToken, ConnectParams, Connection, Driver};
pub use model::*;
pub use result::{CellValue, ResultColumn, ResultSet, ResultState};
