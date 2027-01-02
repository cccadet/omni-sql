//! SQL understanding shared by the editor, the engine and MCP: lexing,
//! statement boundaries, completion, safety checks and formatting.

pub mod complete;
pub mod cte_preview;
pub mod diagnostics;
pub mod dialect;
pub mod edit;
pub mod editability;
pub mod firestore;
pub mod format;
pub mod lexer;
pub mod mongo_complete;
pub mod mongo_sql;
pub mod risk;
mod scope;
pub mod split;
pub mod table_ddl;
pub mod variables;

pub use complete::{column_at, complete, Catalog, Completion, CompletionItem, ItemKind};
pub use cte_preview::{cte_names, cte_preview, CtePreview, CtePreviewError};
pub use diagnostics::{error_location, function_diagnostics, syntax_error_diagnostic, transpile, Severity, SqlDiagnostic};
pub use dialect::SqlDialect;
pub use edit::{edit_sql, EditTarget, RowEdit};
pub use editability::{analyze_editability, Editability, NotEditableReason, SourceTable};
pub use firestore::{firestore_query, FirestoreQuery};
pub use format::{format_sql, format_sql_with, Case, FormatOptions};
pub use mongo_complete::initial_mongo_query;
pub use mongo_sql::{mongo_command_sql, mongo_sql_to_native};
pub use risk::{analyze_risk, changes_schema, check_read_only, RiskAnalysis, RiskKind, RiskLevel};
pub use split::{split, statement_at, Statement};
pub use variables::{substitute_variables, variables};
