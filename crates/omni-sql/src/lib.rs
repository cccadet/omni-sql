//! SQL understanding shared by the editor, the engine and MCP: lexing,
//! statement boundaries, completion, safety checks and formatting.

pub mod complete;
pub mod dialect;
pub mod format;
pub mod lexer;
pub mod risk;
mod scope;
pub mod split;

pub use complete::{complete, Catalog, Completion, CompletionItem, ItemKind};
pub use dialect::SqlDialect;
pub use format::format_sql;
pub use risk::{analyze_risk, check_read_only, RiskAnalysis, RiskKind, RiskLevel};
pub use split::{split, statement_at, Statement};
