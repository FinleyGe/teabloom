use std::collections::{BTreeMap, HashSet};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};
use crate::import_export::{
    ImportCommitPlan, ImportCommitResult, PasteCommitPlan, PasteCommitResult, PasteUndoRedoResult,
};
use crate::model::{
    ActorSource, AuditContext, BatchRowOp, BatchWriteResult, CellValue, ChildDeletePolicy,
    ColumnSchema, ColumnUpdatePatch, NewColumnDef, NewTableDef, PageLayout, RollbackResult,
    RowAuditEntry, RowData, RowId, TableSchema, TableSummary, ViewConfig, ViewDef, ViewType,
    WidgetLink,
};
use crate::protocol::{
    EvaluateFilterFormulaRequest, PreviewDefaultFormulaRequest, PreviewTriggerFormulaRequest,
};
#[cfg(feature = "native")]
use crate::realtime::RealtimeEvent;
use crate::tree::TableSnapshot;

/// Cross-platform concurrency marker: requires `Send + Sync` on native targets,
/// and relaxes those bounds on `wasm32` where browser `JsFuture`/`EventSource` handles are `!Send`.
#[cfg(not(target_arch = "wasm32"))]
pub trait MaybeSendSync: Send + Sync {}
#[cfg(not(target_arch = "wasm32"))]
impl<T: Send + Sync + ?Sized> MaybeSendSync for T {}

/// Cross-platform concurrency marker relaxed on `wasm32` (single-threaded JS event loop).
#[cfg(target_arch = "wasm32")]
pub trait MaybeSendSync {}
#[cfg(target_arch = "wasm32")]
impl<T: ?Sized> MaybeSendSync for T {}

/// Realtime change event channel types.
///
/// On `native`, these alias `tokio::sync::mpsc::{Sender, Receiver}` for 100% compatibility with
/// existing Tokio-based desktop/server callers. Without `native` (e.g. `wasm32`), a lightweight
/// zero-dependency pure-Rust bounded async channel is used instead so `teabloom-core` has zero
/// dependency on `tokio`.
#[cfg(feature = "native")]
pub type ChangeSender = tokio::sync::mpsc::Sender<RealtimeEvent>;

#[cfg(feature = "native")]
pub type ChangeReceiver = tokio::sync::mpsc::Receiver<RealtimeEvent>;

#[cfg(feature = "native")]
pub fn change_channel(capacity: usize) -> (ChangeSender, ChangeReceiver) {
    tokio::sync::mpsc::channel(capacity.max(1))
}

#[cfg(not(feature = "native"))]
mod portable_channel {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use std::task::{Poll, Waker};

    use crate::realtime::RealtimeEvent;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum ChangeTryRecvError {
        Empty,
        Disconnected,
    }

    struct ChannelState {
        queue: VecDeque<RealtimeEvent>,
        capacity: usize,
        closed: bool,
        sender_count: usize,
        waker: Option<Waker>,
    }

    pub struct ChangeSender {
        state: Arc<Mutex<ChannelState>>,
    }

    impl Clone for ChangeSender {
        fn clone(&self) -> Self {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.sender_count += 1;
            drop(guard);
            Self {
                state: Arc::clone(&self.state),
            }
        }
    }

    pub struct ChangeReceiver {
        state: Arc<Mutex<ChannelState>>,
    }

    pub fn change_channel(capacity: usize) -> (ChangeSender, ChangeReceiver) {
        let state = Arc::new(Mutex::new(ChannelState {
            queue: VecDeque::new(),
            capacity: capacity.max(1),
            closed: false,
            sender_count: 1,
            waker: None,
        }));
        (
            ChangeSender {
                state: Arc::clone(&state),
            },
            ChangeReceiver { state },
        )
    }

    impl ChangeSender {
        pub fn try_send(&self, event: RealtimeEvent) -> std::result::Result<(), RealtimeEvent> {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.closed || guard.queue.len() >= guard.capacity {
                return Err(event);
            }
            guard.queue.push_back(event);
            if let Some(waker) = guard.waker.take() {
                drop(guard);
                waker.wake();
            }
            Ok(())
        }

        pub fn is_closed(&self) -> bool {
            let guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.closed
        }

        pub fn close(&self) {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.closed = true;
            if let Some(waker) = guard.waker.take() {
                drop(guard);
                waker.wake();
            }
        }
    }

    impl Drop for ChangeSender {
        fn drop(&mut self) {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.sender_count = guard.sender_count.saturating_sub(1);
            if guard.sender_count == 0 {
                if let Some(waker) = guard.waker.take() {
                    drop(guard);
                    waker.wake();
                }
            }
        }
    }

    impl ChangeReceiver {
        pub async fn recv(&mut self) -> Option<RealtimeEvent> {
            std::future::poll_fn(|cx| {
                let mut guard = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(ev) = guard.queue.pop_front() {
                    return Poll::Ready(Some(ev));
                }
                if guard.closed || guard.sender_count == 0 {
                    return Poll::Ready(None);
                }
                guard.waker = Some(cx.waker().clone());
                Poll::Pending
            })
            .await
        }

        pub fn try_recv(&mut self) -> std::result::Result<RealtimeEvent, ChangeTryRecvError> {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(ev) = guard.queue.pop_front() {
                return Ok(ev);
            }
            if guard.closed || guard.sender_count == 0 {
                Err(ChangeTryRecvError::Disconnected)
            } else {
                Err(ChangeTryRecvError::Empty)
            }
        }

        pub fn close(&mut self) {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.closed = true;
            guard.waker = None;
        }
    }

    impl Drop for ChangeReceiver {
        fn drop(&mut self) {
            self.close();
        }
    }
}

#[cfg(not(feature = "native"))]
pub use portable_channel::{ChangeReceiver, ChangeSender, ChangeTryRecvError, change_channel};

/// Identifies the storage engine backing a [`CoreService`] instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoreKind {
    Postgres,
    Sqlite,
    Remote,
    InMemory,
}

impl StoreKind {
    /// Returns `true` for durable backends (`Postgres`, `Sqlite`, `Remote`),
    /// as opposed to ephemeral `InMemory` demo/test stores.
    pub fn is_persistent_backend(self) -> bool {
        matches!(self, Self::Postgres | Self::Sqlite | Self::Remote)
    }

    /// Returns `true` when the backend communicates with a remote `teabloom-server` over HTTP/SSE.
    pub fn is_remote(self) -> bool {
        matches!(self, Self::Remote)
    }
}

/// Realtime change subscription boundary implemented by storage backends.
///
/// Backends that support external push notifications (e.g. PostgreSQL `LISTEN/NOTIFY` or SSE)
/// return `Ok(Some(rx))`; local single-process backends (e.g. `InMemoryStore`) return `Ok(None)`.
pub trait ChangeSubscriber: MaybeSendSync {
    fn subscribe_changes(&self) -> Result<Option<ChangeReceiver>> {
        Ok(None)
    }
}

/// Abstract storage boundary for Teabloom workspaces.
///
/// Both `PgStore` (strongly typed PostgreSQL physical tables) and `InMemoryStore` (demo/test
/// backend) implement this trait, and future backends (such as single-file SQLite or remote API)
/// can plug in behind `CoreService` without modifying UI, formula evaluation, or MCP tools.
#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
pub trait WorkspaceStore: ChangeSubscriber + MaybeSendSync {
    fn kind(&self) -> StoreKind;

    /// Optional backend connection URI (e.g. PostgreSQL connection string for cache namespacing
    /// and MCP config display). Returns `None` for ephemeral in-memory stores.
    fn connection_uri(&self) -> Option<&str> {
        None
    }

    fn audit_context(&self) -> &AuditContext;

    // -----------------------------------------------------------------------
    // Table & Column DDL
    // -----------------------------------------------------------------------

    async fn create_table(&self, def: &NewTableDef) -> Result<TableSchema>;
    async fn list_tables(&self) -> Result<Vec<TableSummary>>;
    async fn load_table_schema(&self, table_name: &str) -> Result<TableSchema>;
    async fn load_table_snapshot(&self, table_name: &str) -> Result<TableSnapshot>;
    async fn add_column(&self, table_name: &str, def: &NewColumnDef) -> Result<ColumnSchema>;
    async fn update_column(
        &self,
        table_name: &str,
        col_name: &str,
        patch: &ColumnUpdatePatch,
    ) -> Result<ColumnSchema>;
    async fn drop_column(&self, table_name: &str, col_name: &str) -> Result<()>;
    async fn drop_table(&self, table_name: &str) -> Result<()>;
    async fn update_table_meta(
        &self,
        table_name: &str,
        display_name: &str,
        tree_enabled: bool,
    ) -> Result<()>;
    async fn upsert_formula_column(
        &self,
        table_name: &str,
        col_name: &str,
        display_name: &str,
        formula_expr: &str,
        unit: Option<String>,
    ) -> Result<ColumnSchema>;
    async fn delete_formula_column(&self, table_name: &str, col_name: &str) -> Result<bool>;

    // -----------------------------------------------------------------------
    // Row CRUD & Tree Operations
    // -----------------------------------------------------------------------

    async fn create_row(
        &self,
        schema: &TableSchema,
        values: &BTreeMap<String, CellValue>,
        parent_id: Option<RowId>,
        sort_order: f64,
    ) -> Result<RowData>;
    async fn create_row_with_options(
        &self,
        schema: &TableSchema,
        values: &BTreeMap<String, CellValue>,
        parent_id: Option<RowId>,
        sort_order: f64,
        _skip_triggers: bool,
    ) -> Result<RowData> {
        self.create_row(schema, values, parent_id, sort_order).await
    }
    async fn update_row(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        patch: &BTreeMap<String, CellValue>,
        expected_row_version: i64,
    ) -> Result<RowData>;
    async fn update_row_with_options(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        patch: &BTreeMap<String, CellValue>,
        expected_row_version: i64,
        _skip_triggers: bool,
    ) -> Result<RowData> {
        self.update_row(schema, row_id, patch, expected_row_version)
            .await
    }
    async fn adjust_numeric(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        column_name: &str,
        delta: f64,
        min_value: Option<f64>,
        max_value: Option<f64>,
    ) -> Result<RowData>;
    async fn move_node(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        new_parent_id: Option<RowId>,
        new_sort_order: f64,
    ) -> Result<RowData>;
    async fn move_node_with_rebalance(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        new_parent_id: Option<RowId>,
        new_sort_order: f64,
        sibling_rebalance: &[(RowId, f64)],
    ) -> Result<RowData>;
    async fn delete_row(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        policy: ChildDeletePolicy,
    ) -> Result<u64>;
    async fn fetch_row_by_id(
        &self,
        schema: &TableSchema,
        row_id: RowId,
    ) -> Result<Option<RowData>>;
    async fn fetch_rows_by_ids(
        &self,
        schema: &TableSchema,
        row_ids: &[RowId],
    ) -> Result<Vec<RowData>>;
    async fn query_subtree_ids(
        &self,
        table_name: &str,
        root_id: Option<RowId>,
        max_depth: Option<u32>,
    ) -> Result<Vec<(RowId, u32)>>;
    async fn restore_rows(
        &self,
        schema: &TableSchema,
        rows: &[RowData],
        reparented_children: &[(RowId, Option<RowId>, Option<RowId>)],
    ) -> Result<Vec<RowData>>;

    // -----------------------------------------------------------------------
    // Atomic Batch, Import & Paste Operations
    // -----------------------------------------------------------------------

    async fn batch_write_rows(
        &self,
        table_name: &str,
        ops: &[BatchRowOp],
        audit_override: Option<&AuditContext>,
    ) -> Result<BatchWriteResult>;
    async fn batch_write_rows_with_options(
        &self,
        table_name: &str,
        ops: &[BatchRowOp],
        audit_override: Option<&AuditContext>,
        _skip_triggers: bool,
    ) -> Result<BatchWriteResult> {
        self.batch_write_rows(table_name, ops, audit_override).await
    }
    async fn import_rows_atomic(
        &self,
        schema: &TableSchema,
        plan: &ImportCommitPlan,
        audit_override: Option<&AuditContext>,
    ) -> Result<ImportCommitResult>;
    async fn delete_rows_by_ids(
        &self,
        schema: &TableSchema,
        root_ids: &[RowId],
        policy: ChildDeletePolicy,
        audit_override: Option<&AuditContext>,
    ) -> Result<u64>;
    async fn paste_rows_atomic(
        &self,
        schema: &TableSchema,
        plan: &PasteCommitPlan,
        audit_override: Option<&AuditContext>,
    ) -> Result<PasteCommitResult>;
    async fn apply_paste_undo_redo_atomic(
        &self,
        schema: &TableSchema,
        updates: &[(RowId, BTreeMap<String, CellValue>)],
        delete_ids: &[RowId],
        restore_rows: &[RowData],
        audit_override: Option<&AuditContext>,
    ) -> Result<PasteUndoRedoResult>;

    // -----------------------------------------------------------------------
    // Views
    // -----------------------------------------------------------------------

    async fn list_views(&self, table_name: &str) -> Result<Vec<ViewDef>>;
    async fn get_view(&self, view_id: i64) -> Result<ViewDef>;
    async fn create_view(
        &self,
        table_name: &str,
        name: &str,
        view_type: ViewType,
        config: &ViewConfig,
    ) -> Result<ViewDef>;
    async fn update_view(
        &self,
        view_id: i64,
        name: Option<&str>,
        view_type: Option<ViewType>,
        config: Option<&ViewConfig>,
    ) -> Result<ViewDef>;
    async fn delete_view(&self, view_id: i64) -> Result<()>;
    async fn reorder_views(&self, table_name: &str, view_ids: &[i64]) -> Result<Vec<ViewDef>>;

    // -----------------------------------------------------------------------
    // Page Layouts & Widget Links
    // -----------------------------------------------------------------------

    async fn save_page_layout(
        &self,
        name: &str,
        dock_state_json: &serde_json::Value,
    ) -> Result<PageLayout>;
    async fn load_page_layout(&self, name: &str) -> Result<Option<PageLayout>>;
    async fn list_widget_links(&self, page_id: i64) -> Result<Vec<WidgetLink>>;
    async fn replace_widget_links(
        &self,
        page_id: i64,
        links: &[WidgetLink],
    ) -> Result<Vec<WidgetLink>>;

    // -----------------------------------------------------------------------
    // Row-Level Audit & Rollback
    // -----------------------------------------------------------------------

    async fn list_row_history(
        &self,
        table_name: &str,
        row_id: RowId,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<RowAuditEntry>>;
    async fn list_table_recent_audit(
        &self,
        table_name: &str,
        actor_filter: Option<ActorSource>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<RowAuditEntry>>;
    async fn get_audit_entry(&self, audit_id: i64) -> Result<Option<RowAuditEntry>>;
    async fn rollback_row_to_audit(
        &self,
        audit_id: i64,
        detail: Option<&str>,
    ) -> Result<RollbackResult>;

    /// Append a non-mutating informational audit entry when trigger formula execution degrades
    /// (plan build failure, per-column evaluation error, or [`crate::MAX_TRIGGER_EVALS_PER_WRITE`] abort).
    async fn record_trigger_warnings_audit(
        &self,
        _table_name: &str,
        _row_id: RowId,
        _warnings: &[crate::formula::TriggerWarning],
        _audit_override: Option<&AuditContext>,
    ) -> Result<()> {
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Seeding
    // -----------------------------------------------------------------------

    async fn seed_sample_tables(&self) -> Result<Vec<String>>;
    async fn seed_stress_table(&self, table_name: &str, total_rows: usize) -> Result<usize>;

    // -----------------------------------------------------------------------
    // Optional Remote Authoritative Formula Preview
    // -----------------------------------------------------------------------

    /// Optional server-side preview for `default_formula` expressions (implemented by
    /// `RemoteHttpStore` so WASM and remote desktop clients delegate preview to `teabloom-server`).
    /// Local stores return `Ok(None)` and `CoreService` evaluates via its local `FormulaEngine`.
    async fn preview_default_formula(
        &self,
        _table_name: &str,
        _req: &PreviewDefaultFormulaRequest,
    ) -> Result<Option<CellValue>> {
        Ok(None)
    }

    /// Optional remote preview hook for `ColumnOptions::trigger_formula`.
    /// Local stores return `Ok(None)` and `CoreService` evaluates via its local `FormulaEngine`.
    async fn preview_trigger_formula(
        &self,
        _table_name: &str,
        _req: &PreviewTriggerFormulaRequest,
    ) -> Result<Option<crate::formula::TriggerEvalOutcome>> {
        Ok(None)
    }

    /// Optional remote authoritative filter formula evaluation
    /// (`POST /api/v1/tables/{table}/evaluate-filter`).
    /// Local stores return `Ok(None)` and `CoreService` evaluates via its local `FormulaEngine`.
    async fn evaluate_filter_formula(
        &self,
        _table_name: &str,
        _req: &EvaluateFilterFormulaRequest,
    ) -> Result<Option<crate::formula::EvaluateFilterFormulaResult>> {
        Ok(None)
    }
}

/// Audit `op` tag for non-mutating trigger degradation entries (plan build error, eval error,
/// or [`crate::MAX_TRIGGER_EVALS_PER_WRITE`] batch abort). Informational only; rejected by rollback.
pub const AUDIT_OP_TRIGGER_WARNING: &str = "trigger_warning";

/// Build `(actor_detail, after_data, changed_fields)` for a `trigger_warning` audit log entry.
pub fn build_trigger_warning_audit_payload(
    warnings: &[crate::formula::TriggerWarning],
    ctx: &AuditContext,
) -> (
    Option<String>,
    serde_json::Map<String, serde_json::Value>,
    Vec<String>,
) {
    let summary = warnings
        .iter()
        .map(|w| w.message.as_str())
        .collect::<Vec<_>>()
        .join("; ");
    let mut detail = match ctx
        .detail
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(prefix) => format!("{prefix}: {summary}"),
        None => summary,
    };
    if detail.len() > 1000 {
        let mut cut = 997;
        while cut > 0 && !detail.is_char_boundary(cut) {
            cut -= 1;
        }
        detail.truncate(cut);
        detail.push_str("...");
    }

    let mut after_map = serde_json::Map::new();
    if let Ok(val) = serde_json::to_value(warnings) {
        after_map.insert("warnings".to_string(), val);
    }

    let mut changed_fields: Vec<String> = Vec::new();
    for w in warnings {
        if let Some(col) = &w.column
            && !changed_fields.contains(col)
        {
            changed_fields.push(col.clone());
        }
    }
    if changed_fields.is_empty() {
        changed_fields.push("*".to_string());
    }
    changed_fields.sort();

    (
        if detail.is_empty() {
            None
        } else {
            Some(detail)
        },
        after_map,
        changed_fields,
    )
}

/// Strictly validate that `requested_ids` contains no duplicates and is an exact set match
/// for `existing_ids` on `table_name`.
pub fn validate_view_reorder_ids(
    table_name: &str,
    existing_ids: &[i64],
    requested_ids: &[i64],
) -> Result<()> {
    let mut seen = HashSet::with_capacity(requested_ids.len());
    for &id in requested_ids {
        if !seen.insert(id) {
            return Err(CoreError::ConstraintViolation(format!(
                "duplicate view id {id} in reorder request for table `{table_name}`"
            )));
        }
    }
    let existing_set: HashSet<i64> = existing_ids.iter().copied().collect();
    if seen != existing_set {
        return Err(CoreError::ConstraintViolation(format!(
            "view_ids do not match current views of table `{table_name}` (expected {} views, got {})",
            existing_set.len(),
            seen.len()
        )));
    }
    Ok(())
}
