//! Shared HTTP/SSE Wire Protocol DTOs for `teabloom-server` and `RemoteHttpStore`.
//!
//! Compiled unconditionally on both `native` and `wasm32-unknown-unknown` targets with zero
//! transport-layer dependencies (pure `serde` types reusing domain models from [`crate::model`]).

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};

use crate::error::CoreError;
use crate::import_export::{ImportCommitPlan, PasteCommitPlan};
use crate::model::{
    ActorSource, AuditContext, BatchRowOp, CellValue, ChildDeletePolicy, ColType, ColumnOptions,
    ColumnUpdatePatch, NewColumnDef, NewTableDef, PageLayout, RowAuditEntry, RowData, RowId,
    TableSchema, TableSummary, ViewConfig, ViewDef, ViewType, WidgetLink,
};
use crate::realtime::RealtimeEvent;
use crate::store::StoreKind;
use crate::tree::TableSnapshot;

/// Base path prefix for all versioned REST endpoints exposed by `teabloom-server`.
pub const API_PREFIX: &str = "/api/v1";

/// Unauthenticated liveness & version endpoint.
pub const HEALTH_PATH: &str = "/healthz";

/// Server-Sent Events (SSE) realtime change stream endpoint.
pub const EVENTS_PATH: &str = "/api/v1/events";

/// Optional HTTP header carrying [`ActorSource`] for audit attribution.
pub const HEADER_ACTOR_SOURCE: &str = "x-teabloom-actor-source";

/// Optional HTTP header carrying operator detail (e.g. display name) for audit attribution.
pub const HEADER_ACTOR_DETAIL: &str = "x-teabloom-actor-detail";

/// Optional HTTP header carrying a client-generated request correlation id.
pub const HEADER_REQUEST_ID: &str = "x-teabloom-request-id";

// ===========================================================================
// Unified Error Envelope (CoreError <-> HTTP JSON lossless mapping)
// ===========================================================================

/// Stable machine-readable error code returned by `teabloom-server`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiErrorCode {
    ConfigMissing,
    InvalidIdentifier,
    UnknownTable,
    UnknownColumn,
    InvalidValue,
    VersionConflict,
    CycleDetected,
    HasChildren,
    FormulaCycle,
    FormulaError,
    ConstraintViolation,
    NotFound,
    Unauthorized,
    Forbidden,
    Storage,
    Internal,
}

impl ApiErrorCode {
    /// Semantic HTTP status code for this error category.
    pub fn http_status_code(self) -> u16 {
        match self {
            Self::InvalidIdentifier
            | Self::UnknownColumn
            | Self::InvalidValue
            | Self::FormulaCycle
            | Self::FormulaError => 400,
            Self::Unauthorized => 401,
            Self::Forbidden => 403,
            Self::UnknownTable | Self::NotFound => 404,
            Self::VersionConflict
            | Self::CycleDetected
            | Self::HasChildren
            | Self::ConstraintViolation => 409,
            Self::Storage => 502,
            Self::ConfigMissing => 503,
            Self::Internal => 500,
        }
    }
}

/// Structured payload attached to [`ApiError`] so `RemoteHttpStore` can losslessly reconstruct
/// rich [`CoreError`] variants (such as optimistic-lock [`CoreError::VersionConflict`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ApiErrorDetail {
    UnknownColumn {
        table: String,
        column: String,
    },
    InvalidValue {
        column: String,
        expected: String,
        detail: String,
    },
    VersionConflict {
        row_id: RowId,
        expected_version: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        current_row: Option<Box<RowData>>,
    },
    CycleDetected {
        row_id: RowId,
        target_parent_id: RowId,
    },
    HasChildren {
        row_id: RowId,
        child_count: usize,
    },
    FormulaCycle {
        cycle: Vec<String>,
    },
    FormulaError {
        column: String,
        detail: String,
    },
}

/// Unified JSON error response body shared between `teabloom-server` and `RemoteHttpStore`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApiError {
    pub code: ApiErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<ApiErrorDetail>,
}

impl ApiError {
    pub fn new(code: ApiErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            detail: None,
        }
    }

    pub fn with_detail(
        code: ApiErrorCode,
        message: impl Into<String>,
        detail: ApiErrorDetail,
    ) -> Self {
        Self {
            code,
            message: message.into(),
            detail: Some(detail),
        }
    }

    pub fn http_status_code(&self) -> u16 {
        self.code.http_status_code()
    }

    /// Convert a [`CoreError`] into a wire-safe [`ApiError`].
    pub fn from_core_error(err: &CoreError) -> Self {
        match err {
            CoreError::ConfigMissing(msg) => Self::new(ApiErrorCode::ConfigMissing, msg.clone()),
            CoreError::InvalidIdentifier(msg) => {
                Self::new(ApiErrorCode::InvalidIdentifier, msg.clone())
            }
            CoreError::UnknownTable(name) => Self::new(ApiErrorCode::UnknownTable, name.clone()),
            CoreError::UnknownColumn { table, column } => Self::with_detail(
                ApiErrorCode::UnknownColumn,
                err.to_string(),
                ApiErrorDetail::UnknownColumn {
                    table: table.clone(),
                    column: column.clone(),
                },
            ),
            CoreError::InvalidValue {
                column,
                expected,
                detail,
            } => Self::with_detail(
                ApiErrorCode::InvalidValue,
                err.to_string(),
                ApiErrorDetail::InvalidValue {
                    column: column.clone(),
                    expected: expected.clone(),
                    detail: detail.clone(),
                },
            ),
            CoreError::VersionConflict {
                row_id,
                expected_version,
                current_row,
            } => Self::with_detail(
                ApiErrorCode::VersionConflict,
                err.to_string(),
                ApiErrorDetail::VersionConflict {
                    row_id: *row_id,
                    expected_version: *expected_version,
                    current_row: current_row.clone(),
                },
            ),
            CoreError::CycleDetected {
                row_id,
                target_parent_id,
            } => Self::with_detail(
                ApiErrorCode::CycleDetected,
                err.to_string(),
                ApiErrorDetail::CycleDetected {
                    row_id: *row_id,
                    target_parent_id: *target_parent_id,
                },
            ),
            CoreError::HasChildren {
                row_id,
                child_count,
            } => Self::with_detail(
                ApiErrorCode::HasChildren,
                err.to_string(),
                ApiErrorDetail::HasChildren {
                    row_id: *row_id,
                    child_count: *child_count,
                },
            ),
            CoreError::FormulaCycle(cycle) => Self::with_detail(
                ApiErrorCode::FormulaCycle,
                err.to_string(),
                ApiErrorDetail::FormulaCycle {
                    cycle: cycle.clone(),
                },
            ),
            CoreError::FormulaError { column, detail } => Self::with_detail(
                ApiErrorCode::FormulaError,
                err.to_string(),
                ApiErrorDetail::FormulaError {
                    column: column.clone(),
                    detail: detail.clone(),
                },
            ),
            CoreError::ConstraintViolation(msg) => {
                Self::new(ApiErrorCode::ConstraintViolation, msg.clone())
            }
            CoreError::NotFound(msg) => Self::new(ApiErrorCode::NotFound, msg.clone()),
            CoreError::Unauthorized(msg) => Self::new(ApiErrorCode::Unauthorized, msg.clone()),
            CoreError::Forbidden(msg) => Self::new(ApiErrorCode::Forbidden, msg.clone()),
            CoreError::Storage(msg) => Self::new(ApiErrorCode::Storage, msg.clone()),
            CoreError::Remote(msg) => Self::new(ApiErrorCode::Internal, msg.clone()),
            #[cfg(feature = "native")]
            CoreError::Database(_) | CoreError::Migration(_) | CoreError::Toml(_) => {
                Self::new(ApiErrorCode::Internal, err.to_string())
            }
            CoreError::Io(_) | CoreError::Json(_) => {
                Self::new(ApiErrorCode::Internal, err.to_string())
            }
        }
    }

    /// Reconstruct a [`CoreError`] from a wire [`ApiError`].
    pub fn into_core_error(self) -> CoreError {
        match (self.code, self.detail) {
            (ApiErrorCode::ConfigMissing, _) => CoreError::ConfigMissing(self.message),
            (ApiErrorCode::InvalidIdentifier, _) => CoreError::InvalidIdentifier(self.message),
            (ApiErrorCode::UnknownTable, _) => CoreError::UnknownTable(self.message),
            (
                ApiErrorCode::UnknownColumn,
                Some(ApiErrorDetail::UnknownColumn { table, column }),
            ) => CoreError::UnknownColumn { table, column },
            (ApiErrorCode::UnknownColumn, _) => CoreError::UnknownColumn {
                table: String::new(),
                column: self.message,
            },
            (
                ApiErrorCode::InvalidValue,
                Some(ApiErrorDetail::InvalidValue {
                    column,
                    expected,
                    detail,
                }),
            ) => CoreError::InvalidValue {
                column,
                expected,
                detail,
            },
            (ApiErrorCode::InvalidValue, _) => CoreError::InvalidValue {
                column: String::new(),
                expected: String::new(),
                detail: self.message,
            },
            (
                ApiErrorCode::VersionConflict,
                Some(ApiErrorDetail::VersionConflict {
                    row_id,
                    expected_version,
                    current_row,
                }),
            ) => CoreError::VersionConflict {
                row_id,
                expected_version,
                current_row,
            },
            (ApiErrorCode::VersionConflict, _) => CoreError::VersionConflict {
                row_id: 0,
                expected_version: 0,
                current_row: None,
            },
            (
                ApiErrorCode::CycleDetected,
                Some(ApiErrorDetail::CycleDetected {
                    row_id,
                    target_parent_id,
                }),
            ) => CoreError::CycleDetected {
                row_id,
                target_parent_id,
            },
            (ApiErrorCode::CycleDetected, _) => CoreError::ConstraintViolation(self.message),
            (
                ApiErrorCode::HasChildren,
                Some(ApiErrorDetail::HasChildren {
                    row_id,
                    child_count,
                }),
            ) => CoreError::HasChildren {
                row_id,
                child_count,
            },
            (ApiErrorCode::HasChildren, _) => CoreError::ConstraintViolation(self.message),
            (ApiErrorCode::FormulaCycle, Some(ApiErrorDetail::FormulaCycle { cycle })) => {
                CoreError::FormulaCycle(cycle)
            }
            (ApiErrorCode::FormulaCycle, _) => CoreError::FormulaCycle(vec![self.message]),
            (
                ApiErrorCode::FormulaError,
                Some(ApiErrorDetail::FormulaError { column, detail }),
            ) => CoreError::FormulaError { column, detail },
            (ApiErrorCode::FormulaError, _) => CoreError::FormulaError {
                column: String::new(),
                detail: self.message,
            },
            (ApiErrorCode::ConstraintViolation, _) => CoreError::ConstraintViolation(self.message),
            (ApiErrorCode::NotFound, _) => CoreError::NotFound(self.message),
            (ApiErrorCode::Unauthorized, _) => CoreError::Unauthorized(self.message),
            (ApiErrorCode::Forbidden, _) => CoreError::Forbidden(self.message),
            (ApiErrorCode::Storage, _) => CoreError::Storage(self.message),
            (ApiErrorCode::Internal, _) => CoreError::Remote(self.message),
        }
    }
}

impl From<&CoreError> for ApiError {
    fn from(err: &CoreError) -> Self {
        Self::from_core_error(err)
    }
}

impl From<ApiError> for CoreError {
    fn from(err: ApiError) -> Self {
        err.into_core_error()
    }
}

// ===========================================================================
// Health & Server Metadata (/healthz)
// ===========================================================================

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthResponse {
    pub status: String,
    pub version: String,
    pub store_kind: StoreKind,
}

// ===========================================================================
// Table & Column DDL
// ===========================================================================

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ListTablesResponse {
    pub tables: Vec<TableSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateTableRequest {
    pub def: NewTableDef,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TableSchemaResponse {
    pub schema: TableSchema,
}

/// Wire representation of a loaded table snapshot, optionally carrying server-evaluated
/// QuickJS formula values keyed by `row_id -> column_name -> CellValue`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TableSnapshotResponse {
    pub schema: TableSchema,
    pub rows: Vec<RowData>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub computed: BTreeMap<RowId, BTreeMap<String, CellValue>>,
}

impl TableSnapshotResponse {
    /// Serialize a [`TableSnapshot`] (including its evaluated formula cells) into a wire DTO.
    pub fn from_snapshot(snapshot: &TableSnapshot) -> Self {
        let col_names: HashMap<i64, &str> = snapshot
            .schema
            .columns
            .iter()
            .map(|c| (c.id, c.name.as_str()))
            .collect();

        let mut computed: BTreeMap<RowId, BTreeMap<String, CellValue>> = BTreeMap::new();
        for (&(row_id, col_id), value) in &snapshot.computed {
            if let Some(&col_name) = col_names.get(&col_id) {
                computed
                    .entry(row_id)
                    .or_default()
                    .insert(col_name.to_string(), value.clone());
            }
        }

        let mut rows: Vec<RowData> = snapshot.rows.values().cloned().collect();
        rows.sort_by_key(|r| r.id);

        Self {
            schema: snapshot.schema.clone(),
            rows,
            computed,
        }
    }

    /// Reconstruct a client-side [`TableSnapshot`] with tree index and computed formula values.
    pub fn into_snapshot(self) -> TableSnapshot {
        let mut snapshot = TableSnapshot::new(self.schema, self.rows);
        for (row_id, cols) in self.computed {
            for (col_name, val) in cols {
                if let Some(col) = snapshot.schema.column_by_name(&col_name) {
                    snapshot.computed.insert((row_id, col.id), val);
                }
            }
        }
        snapshot
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateTableMetaRequest {
    pub display_name: String,
    pub tree_enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddColumnRequest {
    pub def: NewColumnDef,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpdateColumnRequest {
    pub patch: ColumnUpdatePatch,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpsertFormulaColumnRequest {
    pub col_name: String,
    pub display_name: String,
    pub formula_expr: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteFormulaColumnResponse {
    pub deleted: bool,
}

// ===========================================================================
// Row CRUD & Tree Operations
// ===========================================================================

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CreateRowRequest {
    pub values: BTreeMap<String, CellValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<RowId>,
    pub sort_order: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit: Option<AuditContext>,
    /// Optional client local calendar date (`"YYYY-MM-DD"`) so server-side `today()` matches the
    /// caller's local calendar.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_date: Option<String>,
    /// When `true`, bypasses column trigger formulas (used by Undo/Redo & audit rollback).
    #[serde(default, skip_serializing_if = "is_false")]
    pub skip_triggers: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpdateRowRequest {
    pub patch: BTreeMap<String, CellValue>,
    pub expected_row_version: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit: Option<AuditContext>,
    /// Optional client local calendar date (`"YYYY-MM-DD"`) so server-side `today()` matches the
    /// caller's local calendar during trigger evaluation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_date: Option<String>,
    /// When `true`, bypasses column trigger formulas (used by Undo/Redo & audit rollback).
    #[serde(default, skip_serializing_if = "is_false")]
    pub skip_triggers: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AdjustNumericRequest {
    pub column_name: String,
    pub delta: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_value: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_value: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit: Option<AuditContext>,
    /// Optional client local calendar date (`"YYYY-MM-DD"`) for trigger formula `today()`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_date: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MoveNodeRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_parent_id: Option<RowId>,
    pub new_sort_order: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sibling_rebalance: Vec<(RowId, f64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit: Option<AuditContext>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteRowQuery {
    pub policy: ChildDeletePolicy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteRowsResponse {
    pub deleted_count: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FetchRowResponse {
    pub row: Option<RowData>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchRowsByIdsRequest {
    pub row_ids: Vec<RowId>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FetchRowsResponse {
    pub rows: Vec<RowData>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuerySubtreeIdsQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_id: Option<RowId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_depth: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubtreeIdEntry {
    pub row_id: RowId,
    pub depth: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuerySubtreeIdsResponse {
    pub entries: Vec<SubtreeIdEntry>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RestoreRowsRequest {
    pub rows: Vec<RowData>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reparented_children: Vec<(RowId, Option<RowId>, Option<RowId>)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit: Option<AuditContext>,
}

// ===========================================================================
// Atomic Batch, Import & Paste Operations
// ===========================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchWriteRowsRequest {
    pub ops: Vec<BatchRowOp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit_override: Option<AuditContext>,
    /// Optional client local calendar date (`"YYYY-MM-DD"`) for `today()` evaluation on `Create` / `Update` ops.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_date: Option<String>,
    /// When `true`, bypasses column trigger formulas (used by Undo/Redo).
    #[serde(default, skip_serializing_if = "is_false")]
    pub skip_triggers: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImportRowsAtomicRequest {
    pub plan: ImportCommitPlan,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit_override: Option<AuditContext>,
    /// Optional client local calendar date (`"YYYY-MM-DD"`) for `default_formula` evaluation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_date: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteRowsByIdsRequest {
    pub root_ids: Vec<RowId>,
    pub policy: ChildDeletePolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit_override: Option<AuditContext>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PasteRowsAtomicRequest {
    pub plan: PasteCommitPlan,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit_override: Option<AuditContext>,
    /// Optional client local calendar date (`"YYYY-MM-DD"`) for `default_formula` evaluation on inserts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_date: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApplyPasteUndoRedoRequest {
    pub updates: Vec<(RowId, BTreeMap<String, CellValue>)>,
    pub delete_ids: Vec<RowId>,
    pub restore_rows: Vec<RowData>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit_override: Option<AuditContext>,
}

// ===========================================================================
// Formula Recalculation & Dry-Run
// ===========================================================================

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvaluateFormulasRequest {
    /// Optional subset of changed row IDs for incremental recalculation.
    /// Empty means evaluate all rows in the table.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub row_ids: Vec<RowId>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvaluateFormulasResponse {
    pub table: String,
    pub computed: BTreeMap<RowId, BTreeMap<String, CellValue>>,
}

/// Request body for `POST /api/v1/tables/{table}/evaluate-filter`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvaluateFilterFormulaRequest {
    pub formula: String,
    /// Optional client local calendar date (`"YYYY-MM-DD"`) so `today()` matches the caller's calendar.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_date: Option<String>,
}

/// Response body for `POST /api/v1/tables/{table}/evaluate-filter`.
pub type EvaluateFilterFormulaResponse = crate::formula::EvaluateFilterFormulaResult;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewFormulaRequest {
    pub col_name: String,
    pub display_name: String,
    pub formula_expr: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_limit: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreviewFormulaResponse {
    pub samples: Vec<(RowId, CellValue)>,
}

/// Request body for `POST /api/v1/tables/{table}/formulas/preview-default`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreviewDefaultFormulaRequest {
    pub col_name: String,
    pub col_type: ColType,
    pub formula_expr: String,
    #[serde(default)]
    pub options: ColumnOptions,
    /// Optional client local calendar date (`"YYYY-MM-DD"`) so `today()` matches the caller's calendar.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_date: Option<String>,
}

/// Response body for `POST /api/v1/tables/{table}/formulas/preview-default`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreviewDefaultFormulaResponse {
    pub value: CellValue,
}

fn default_cell_null() -> CellValue {
    CellValue::Null
}

/// Request body for `POST /api/v1/tables/{table}/formulas/preview-trigger`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreviewTriggerFormulaRequest {
    pub col_name: String,
    pub col_type: ColType,
    pub formula_expr: String,
    #[serde(default)]
    pub options: ColumnOptions,
    /// Sample post-change physical row values (`row` in JS).
    #[serde(default)]
    pub sample_row: BTreeMap<String, CellValue>,
    /// Sample pre-change physical row values (`old` in JS; `None` -> JS `null` for create preview).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_old: Option<BTreeMap<String, CellValue>>,
    /// Sample current value of the target column (`value` in JS).
    #[serde(default = "default_cell_null")]
    pub sample_value: CellValue,
    /// Optional client local calendar date (`"YYYY-MM-DD"`) so `today()` matches the caller's calendar.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_date: Option<String>,
}

/// Response body for `POST /api/v1/tables/{table}/formulas/preview-trigger`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreviewTriggerFormulaResponse {
    pub value: CellValue,
    /// `true` when the trigger formula returned `undefined` (keep existing value unchanged).
    #[serde(default, skip_serializing_if = "is_false")]
    pub keep_existing: bool,
}

impl PreviewTriggerFormulaResponse {
    pub fn from_outcome(
        outcome: crate::formula::TriggerEvalOutcome,
        sample_value: &CellValue,
    ) -> Self {
        match outcome {
            crate::formula::TriggerEvalOutcome::Keep => Self {
                value: sample_value.clone(),
                keep_existing: true,
            },
            crate::formula::TriggerEvalOutcome::Set(value) => Self {
                value,
                keep_existing: false,
            },
        }
    }

    pub fn into_outcome(self) -> crate::formula::TriggerEvalOutcome {
        if self.keep_existing {
            crate::formula::TriggerEvalOutcome::Keep
        } else {
            crate::formula::TriggerEvalOutcome::Set(self.value)
        }
    }
}

// ===========================================================================
// Views
// ===========================================================================

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ListViewsResponse {
    pub views: Vec<ViewDef>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CreateViewRequest {
    pub name: String,
    pub view_type: ViewType,
    pub config: ViewConfig,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UpdateViewRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view_type: Option<ViewType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<ViewConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReorderViewsRequest {
    pub view_ids: Vec<i64>,
}

// ===========================================================================
// Page Layouts & Widget Links
// ===========================================================================

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavePageLayoutRequest {
    pub dock_state_json: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LoadPageLayoutResponse {
    pub layout: Option<PageLayout>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListWidgetLinksResponse {
    pub links: Vec<WidgetLink>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplaceWidgetLinksRequest {
    pub links: Vec<WidgetLink>,
}

// ===========================================================================
// Row-Level Audit & Rollback
// ===========================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListRowHistoryQuery {
    pub limit: usize,
    pub offset: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListTableAuditQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_filter: Option<ActorSource>,
    pub limit: usize,
    pub offset: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuditEntriesResponse {
    pub entries: Vec<RowAuditEntry>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuditEntryResponse {
    pub entry: Option<RowAuditEntry>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackRowRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit: Option<AuditContext>,
}

// ===========================================================================
// Seeding
// ===========================================================================

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeedSampleTablesResponse {
    pub created_tables: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeedStressTableRequest {
    pub table_name: String,
    pub total_rows: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeedStressTableResponse {
    pub inserted_rows: usize,
}

// ===========================================================================
// Server-Sent Events (/api/v1/events)
// ===========================================================================

/// Wire event pushed over `/api/v1/events` SSE stream.
///
/// Mirrors [`RealtimeEvent`] losslessly and adds an explicit `Heartbeat` keep-alive frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SseEvent {
    RowChanges {
        table: String,
        upserted_ids: Vec<RowId>,
        deleted_ids: Vec<RowId>,
        #[serde(with = "crate::realtime::row_version_map")]
        versions: HashMap<RowId, i64>,
    },
    SchemaChanged {
        table: String,
    },
    ViewsChanged {
        table: String,
    },
    TablesChanged,
    Reconnected,
    Heartbeat {
        server_time_ms: i64,
    },
}

impl SseEvent {
    /// SSE `event:` field name for this message.
    pub fn event_name(&self) -> &'static str {
        match self {
            Self::RowChanges { .. } => "row_changes",
            Self::SchemaChanged { .. } => "schema_changed",
            Self::ViewsChanged { .. } => "views_changed",
            Self::TablesChanged => "tables_changed",
            Self::Reconnected => "reconnected",
            Self::Heartbeat { .. } => "heartbeat",
        }
    }

    /// Convert a data-change SSE event into a domain [`RealtimeEvent`].
    /// Returns `None` for keep-alive `Heartbeat` frames.
    pub fn into_realtime_event(self) -> Option<RealtimeEvent> {
        match self {
            Self::RowChanges {
                table,
                upserted_ids,
                deleted_ids,
                versions,
            } => Some(RealtimeEvent::RowChanges {
                table,
                upserted_ids,
                deleted_ids,
                versions,
            }),
            Self::SchemaChanged { table } => Some(RealtimeEvent::SchemaChanged { table }),
            Self::ViewsChanged { table } => Some(RealtimeEvent::ViewsChanged { table }),
            Self::TablesChanged => Some(RealtimeEvent::TablesChanged),
            Self::Reconnected => Some(RealtimeEvent::Reconnected),
            Self::Heartbeat { .. } => None,
        }
    }
}

impl From<RealtimeEvent> for SseEvent {
    fn from(event: RealtimeEvent) -> Self {
        match event {
            RealtimeEvent::RowChanges {
                table,
                upserted_ids,
                deleted_ids,
                versions,
            } => Self::RowChanges {
                table,
                upserted_ids,
                deleted_ids,
                versions,
            },
            RealtimeEvent::SchemaChanged { table } => Self::SchemaChanged { table },
            RealtimeEvent::ViewsChanged { table } => Self::ViewsChanged { table },
            RealtimeEvent::TablesChanged => Self::TablesChanged,
            RealtimeEvent::Reconnected => Self::Reconnected,
        }
    }
}

// Re-export commonly paired response types from `model` / `import_export` for callers importing `protocol::*`.
pub use crate::import_export::{
    ImportCommitResult as ImportRowsAtomicResponse, PasteCommitResult as PasteRowsAtomicResponse,
    PasteUndoRedoResult as ApplyPasteUndoRedoResponse,
};
pub use crate::model::{
    BatchWriteResult as BatchWriteRowsResponse, ColumnSchema as ColumnSchemaResponse,
    PageLayout as SavePageLayoutResponse, RollbackResult as RollbackRowResponse,
    RowData as RowResponse, RowWriteResult as RowWriteResponse, ViewDef as ViewResponse,
};

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};

    use super::*;
    use crate::import_export::{PlannedImportRow, PlannedPasteInsert, PlannedPasteUpdate};
    use crate::model::{ColType, ColumnOptions, WidgetLinkKind};
    use crate::seed::build_sample_todos_snapshot;

    fn sample_row() -> RowData {
        let ts = Utc.with_ymd_and_hms(2026, 12, 22, 10, 0, 0).unwrap();
        let mut values = BTreeMap::new();
        values.insert("title".to_string(), CellValue::Text("Ship Web P1-1A".into()));
        values.insert("qty".to_string(), CellValue::Integer(42));
        RowData {
            id: 7,
            parent_id: Some(1),
            sort_order: 2000.0,
            row_version: 5,
            values,
            created_at: ts,
            updated_at: ts,
        }
    }

    #[test]
    fn api_error_roundtrips_all_core_error_variants_and_http_statuses() {
        // 409 VersionConflict with full current_row payload
        let conflict = CoreError::VersionConflict {
            row_id: 7,
            expected_version: 4,
            current_row: Some(Box::new(sample_row())),
        };
        let wire = ApiError::from_core_error(&conflict);
        assert_eq!(wire.code, ApiErrorCode::VersionConflict);
        assert_eq!(wire.http_status_code(), 409);
        let json = serde_json::to_string(&wire).unwrap();
        let decoded: ApiError = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, wire);
        match decoded.into_core_error() {
            CoreError::VersionConflict {
                row_id,
                expected_version,
                current_row,
            } => {
                assert_eq!(row_id, 7);
                assert_eq!(expected_version, 4);
                assert_eq!(current_row.unwrap().row_version, 5);
            }
            other => panic!("expected VersionConflict, got {other:?}"),
        }

        // 401 Unauthorized & 403 Forbidden
        let unauth = ApiError::from_core_error(&CoreError::Unauthorized("missing session".into()));
        assert_eq!(unauth.code, ApiErrorCode::Unauthorized);
        assert_eq!(unauth.http_status_code(), 401);
        let unauth_rt: ApiError =
            serde_json::from_str(&serde_json::to_string(&unauth).unwrap()).unwrap();
        assert!(matches!(
            unauth_rt.into_core_error(),
            CoreError::Unauthorized(ref m) if m == "missing session"
        ));

        let forbidden =
            ApiError::from_core_error(&CoreError::Forbidden("insufficient role".into()));
        assert_eq!(forbidden.code, ApiErrorCode::Forbidden);
        assert_eq!(forbidden.http_status_code(), 403);
        let forbidden_rt: ApiError =
            serde_json::from_str(&serde_json::to_string(&forbidden).unwrap()).unwrap();
        assert!(matches!(
            forbidden_rt.into_core_error(),
            CoreError::Forbidden(ref m) if m == "insufficient role"
        ));

        // 404 NotFound & UnknownTable
        let not_found = ApiError::from_core_error(&CoreError::NotFound("view 99".into()));
        assert_eq!(not_found.http_status_code(), 404);
        assert!(matches!(
            serde_json::from_str::<ApiError>(&serde_json::to_string(&not_found).unwrap())
                .unwrap()
                .into_core_error(),
            CoreError::NotFound(ref m) if m == "view 99"
        ));

        let unknown_table = ApiError::from_core_error(&CoreError::UnknownTable("ghost".into()));
        assert_eq!(unknown_table.http_status_code(), 404);
        assert!(matches!(
            unknown_table.into_core_error(),
            CoreError::UnknownTable(ref t) if t == "ghost"
        ));

        // 400 InvalidValue, UnknownColumn, InvalidIdentifier, FormulaCycle, FormulaError
        let invalid_val = ApiError::from_core_error(&CoreError::InvalidValue {
            column: "qty".into(),
            expected: "integer".into(),
            detail: "got string".into(),
        });
        assert_eq!(invalid_val.http_status_code(), 400);
        assert!(matches!(
            serde_json::from_str::<ApiError>(&serde_json::to_string(&invalid_val).unwrap())
                .unwrap()
                .into_core_error(),
            CoreError::InvalidValue { ref column, ref expected, ref detail }
                if column == "qty" && expected == "integer" && detail == "got string"
        ));

        let unknown_col = ApiError::from_core_error(&CoreError::UnknownColumn {
            table: "todos".into(),
            column: "nope".into(),
        });
        assert_eq!(unknown_col.http_status_code(), 400);
        assert!(matches!(
            unknown_col.into_core_error(),
            CoreError::UnknownColumn { ref table, ref column }
                if table == "todos" && column == "nope"
        ));

        let cycle = ApiError::from_core_error(&CoreError::FormulaCycle(vec![
            "a".into(),
            "b".into(),
            "a".into(),
        ]));
        assert_eq!(cycle.http_status_code(), 400);
        assert!(matches!(
            cycle.into_core_error(),
            CoreError::FormulaCycle(ref c) if c == &vec!["a".to_string(), "b".to_string(), "a".to_string()]
        ));

        let formula_err = ApiError::from_core_error(&CoreError::FormulaError {
            column: "total".into(),
            detail: "ReferenceError".into(),
        });
        assert_eq!(formula_err.http_status_code(), 400);
        assert!(matches!(
            formula_err.into_core_error(),
            CoreError::FormulaError { ref column, ref detail }
                if column == "total" && detail == "ReferenceError"
        ));

        // 409 ConstraintViolation, CycleDetected, HasChildren
        let constraint =
            ApiError::from_core_error(&CoreError::ConstraintViolation("view locked".into()));
        assert_eq!(constraint.http_status_code(), 409);
        assert!(matches!(
            constraint.into_core_error(),
            CoreError::ConstraintViolation(ref m) if m == "view locked"
        ));

        let tree_cycle = ApiError::from_core_error(&CoreError::CycleDetected {
            row_id: 2,
            target_parent_id: 5,
        });
        assert_eq!(tree_cycle.http_status_code(), 409);
        assert!(matches!(
            tree_cycle.into_core_error(),
            CoreError::CycleDetected {
                row_id: 2,
                target_parent_id: 5
            }
        ));

        let has_children = ApiError::from_core_error(&CoreError::HasChildren {
            row_id: 1,
            child_count: 3,
        });
        assert_eq!(has_children.http_status_code(), 409);
        assert!(matches!(
            has_children.into_core_error(),
            CoreError::HasChildren {
                row_id: 1,
                child_count: 3
            }
        ));

        // 500 Remote / Internal & 502 Storage
        let remote = ApiError::from_core_error(&CoreError::Remote("upstream boom".into()));
        assert_eq!(remote.http_status_code(), 500);
        assert!(matches!(
            remote.into_core_error(),
            CoreError::Remote(ref m) if m == "upstream boom"
        ));

        let storage = ApiError::from_core_error(&CoreError::Storage("s3 timeout".into()));
        assert_eq!(storage.http_status_code(), 502);
        assert!(matches!(
            storage.into_core_error(),
            CoreError::Storage(ref m) if m == "s3 timeout"
        ));
    }

    #[test]
    fn sse_event_roundtrips_with_realtime_event_and_heartbeat() {
        let mut versions = HashMap::new();
        versions.insert(10, 3);
        let cases = vec![
            RealtimeEvent::RowChanges {
                table: "todos".into(),
                upserted_ids: vec![10],
                deleted_ids: vec![11],
                versions,
            },
            RealtimeEvent::SchemaChanged {
                table: "todos".into(),
            },
            RealtimeEvent::ViewsChanged {
                table: "todos".into(),
            },
            RealtimeEvent::TablesChanged,
            RealtimeEvent::Reconnected,
        ];

        for rt in cases {
            let sse: SseEvent = rt.clone().into();
            assert!(!sse.event_name().is_empty());
            let json = serde_json::to_string(&sse).unwrap();
            let decoded: SseEvent = serde_json::from_str(&json).unwrap();
            assert_eq!(decoded, sse);
            assert_eq!(decoded.into_realtime_event(), Some(rt));
        }

        let hb = SseEvent::Heartbeat {
            server_time_ms: 1_797_950_200_000,
        };
        assert_eq!(hb.event_name(), "heartbeat");
        let hb_rt: SseEvent = serde_json::from_str(&serde_json::to_string(&hb).unwrap()).unwrap();
        assert_eq!(hb_rt, hb);
        assert_eq!(hb_rt.into_realtime_event(), None);
    }

    #[test]
    fn snapshot_response_roundtrips_schema_rows_and_computed_formulas() {
        let mut snap = build_sample_todos_snapshot();
        let first_row_id = *snap.rows.keys().next().unwrap();
        let formula_col_id = snap
            .schema
            .columns
            .iter()
            .find(|c| c.is_formula)
            .map(|c| c.id)
            .unwrap_or_else(|| snap.schema.columns[0].id);
        let formula_col_name = snap
            .schema
            .columns
            .iter()
            .find(|c| c.id == formula_col_id)
            .unwrap()
            .name
            .clone();
        snap.computed
            .insert((first_row_id, formula_col_id), CellValue::Number(123.5));

        let wire = TableSnapshotResponse::from_snapshot(&snap);
        let json = serde_json::to_string(&wire).unwrap();
        let decoded: TableSnapshotResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(
            decoded
                .computed
                .get(&first_row_id)
                .and_then(|m| m.get(&formula_col_name)),
            Some(&CellValue::Number(123.5))
        );

        let rebuilt = decoded.into_snapshot();
        assert_eq!(rebuilt.schema.name, snap.schema.name);
        assert_eq!(rebuilt.rows.len(), snap.rows.len());
        assert_eq!(
            rebuilt.computed.get(&(first_row_id, formula_col_id)),
            Some(&CellValue::Number(123.5))
        );
    }

    #[test]
    fn wire_request_and_response_dtos_roundtrip_json() {
        let health = HealthResponse {
            status: "ok".into(),
            version: "0.2.0".into(),
            store_kind: StoreKind::Sqlite,
        };
        assert_eq!(
            serde_json::from_str::<HealthResponse>(&serde_json::to_string(&health).unwrap())
                .unwrap(),
            health
        );

        let create_row = CreateRowRequest {
            values: sample_row().values,
            parent_id: Some(1),
            sort_order: 1500.0,
            audit: Some(AuditContext::desktop_with_actor(Some("Finley"))),
            local_date: Some("2026-12-28".into()),
            skip_triggers: false,
        };
        assert_eq!(
            serde_json::from_str::<CreateRowRequest>(&serde_json::to_string(&create_row).unwrap())
                .unwrap(),
            create_row
        );

        let move_req = MoveNodeRequest {
            new_parent_id: Some(2),
            new_sort_order: 3000.0,
            sibling_rebalance: vec![(10, 1000.0), (11, 2000.0)],
            audit: None,
        };
        assert_eq!(
            serde_json::from_str::<MoveNodeRequest>(&serde_json::to_string(&move_req).unwrap())
                .unwrap(),
            move_req
        );

        let import_req = ImportRowsAtomicRequest {
            plan: ImportCommitPlan {
                restore_hierarchy: true,
                rows: vec![PlannedImportRow {
                    source_line: 2,
                    source_key: Some("k1".into()),
                    parent_source_key: None,
                    depth: 0,
                    values: sample_row().values,
                }],
            },
            audit_override: Some(AuditContext::desktop()),
            local_date: None,
        };
        assert_eq!(
            serde_json::from_str::<ImportRowsAtomicRequest>(
                &serde_json::to_string(&import_req).unwrap()
            )
            .unwrap(),
            import_req
        );

        let paste_req = PasteRowsAtomicRequest {
            plan: PasteCommitPlan {
                updates: vec![PlannedPasteUpdate {
                    row_id: 7,
                    expected_row_version: 5,
                    patch: sample_row().values,
                    old_values: BTreeMap::new(),
                }],
                inserts: vec![PlannedPasteInsert {
                    source_line: 1,
                    values: sample_row().values,
                }],
                skipped_header: true,
                skipped_formula_cells: 1,
                ignored_overflow_columns: 0,
                target_cell_count: 4,
            },
            audit_override: None,
            local_date: Some("2026-12-28".into()),
        };
        assert_eq!(
            serde_json::from_str::<PasteRowsAtomicRequest>(
                &serde_json::to_string(&paste_req).unwrap()
            )
            .unwrap(),
            paste_req
        );

        let view_req = CreateViewRequest {
            name: "Board".into(),
            view_type: ViewType::Kanban,
            config: ViewConfig::default(),
        };
        assert_eq!(
            serde_json::from_str::<CreateViewRequest>(&serde_json::to_string(&view_req).unwrap())
                .unwrap(),
            view_req
        );

        let reorder_req = ReorderViewsRequest {
            view_ids: vec![3, 1, 2],
        };
        assert_eq!(
            serde_json::from_str::<ReorderViewsRequest>(
                &serde_json::to_string(&reorder_req).unwrap()
            )
            .unwrap(),
            reorder_req
        );

        let links_req = ReplaceWidgetLinksRequest {
            links: vec![WidgetLink {
                id: 1,
                page_id: 2,
                source_widget_id: "grid".into(),
                target_widget_id: "detail".into(),
                link_kind: WidgetLinkKind::DetailOfSelected,
                target_column_name: None,
            }],
        };
        assert_eq!(
            serde_json::from_str::<ReplaceWidgetLinksRequest>(
                &serde_json::to_string(&links_req).unwrap()
            )
            .unwrap(),
            links_req
        );

        let eval_req = EvaluateFormulasRequest {
            row_ids: vec![7, 8],
        };
        assert_eq!(
            serde_json::from_str::<EvaluateFormulasRequest>(
                &serde_json::to_string(&eval_req).unwrap()
            )
            .unwrap(),
            eval_req
        );

        let col_patch = UpdateColumnRequest {
            patch: ColumnUpdatePatch {
                display_name: Some("Notes".into()),
                col_type: Some(ColType::Text),
                options: Some(ColumnOptions {
                    markdown: true,
                    ..Default::default()
                }),
                width_px: Some(240.0),
            },
        };
        assert_eq!(
            serde_json::from_str::<UpdateColumnRequest>(
                &serde_json::to_string(&col_patch).unwrap()
            )
            .unwrap(),
            col_patch
        );

        let audit_q = ListTableAuditQuery {
            actor_filter: Some(ActorSource::Mcp),
            limit: 50,
            offset: 0,
        };
        assert_eq!(
            serde_json::from_str::<ListTableAuditQuery>(
                &serde_json::to_string(&audit_q).unwrap()
            )
            .unwrap(),
            audit_q
        );
    }
}
