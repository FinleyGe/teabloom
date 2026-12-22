use thiserror::Error;

use crate::model::{RowData, RowId};

pub type Result<T> = std::result::Result<T, CoreError>;

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("PostgreSQL connection config missing: {0}")]
    ConfigMissing(String),

    #[error("Invalid SQL identifier: {0}")]
    InvalidIdentifier(String),

    #[error("Unknown table: {0}")]
    UnknownTable(String),

    #[error("Unknown column `{column}` in table `{table}`")]
    UnknownColumn { table: String, column: String },

    #[error("Invalid value for column `{column}` (expected {expected}): {detail}")]
    InvalidValue {
        column: String,
        expected: String,
        detail: String,
    },

    #[error(
        "Version conflict on row {row_id}: expected row_version {expected_version}, row was modified concurrently"
    )]
    VersionConflict {
        row_id: RowId,
        expected_version: i64,
        current_row: Option<Box<RowData>>,
    },

    #[error("Cycle detected: cannot move row {row_id} under descendant or self {target_parent_id}")]
    CycleDetected {
        row_id: RowId,
        target_parent_id: RowId,
    },

    #[error("Cannot delete row {row_id}: it still has {child_count} child row(s)")]
    HasChildren { row_id: RowId, child_count: usize },

    #[error("Formula dependency cycle detected: {}", .0.join(" -> "))]
    FormulaCycle(Vec<String>),

    #[error("Formula error in column `{column}`: {detail}")]
    FormulaError { column: String, detail: String },

    #[error("Constraint violation: {0}")]
    ConstraintViolation(String),

    #[error("Resource not found: {0}")]
    NotFound(String),

    #[error("Unauthorized: {0}")]
    Unauthorized(String),

    #[error("Forbidden: {0}")]
    Forbidden(String),

    #[error("Remote backend error: {0}")]
    Remote(String),

    #[cfg(feature = "native")]
    #[error("Database error: {0}")]
    Database(#[from] sqlx::Error),

    #[cfg(feature = "native")]
    #[error("Migration error: {0}")]
    Migration(#[from] sqlx::migrate::MigrateError),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[cfg(feature = "native")]
    #[error("Config parse error: {0}")]
    Toml(#[from] toml::de::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("Object storage error: {0}")]
    Storage(String),
}
