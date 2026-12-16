use std::collections::BTreeMap;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::error::Result;
use crate::import_export::{
    ImportCommitPlan, ImportCommitResult, PasteCommitPlan, PasteCommitResult, PasteUndoRedoResult,
};
use crate::model::{
    ActorSource, AuditContext, BatchRowOp, BatchWriteResult, CellValue, ChildDeletePolicy,
    ColumnSchema, ColumnUpdatePatch, NewColumnDef, NewTableDef, PageLayout, RollbackResult,
    RowAuditEntry, RowData, RowId, TableSchema, TableSummary, ViewConfig, ViewDef, ViewType,
    WidgetLink,
};
use crate::realtime::RealtimeEvent;
use crate::tree::TableSnapshot;

/// Identifies the storage engine backing a [`CoreService`] instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoreKind {
    Postgres,
    Sqlite,
    InMemory,
}

/// Realtime change subscription boundary implemented by storage backends.
///
/// Backends that support external push notifications (e.g. PostgreSQL `LISTEN/NOTIFY`)
/// return `Ok(Some(rx))`; local single-process backends (e.g. `InMemoryStore`) return `Ok(None)`.
pub trait ChangeSubscriber: Send + Sync {
    fn subscribe_changes(&self) -> Result<Option<mpsc::Receiver<RealtimeEvent>>> {
        Ok(None)
    }
}

/// Abstract storage boundary for Teabloom workspaces.
///
/// Both `PgStore` (strongly typed PostgreSQL physical tables) and `InMemoryStore` (demo/test
/// backend) implement this trait, and future backends (such as single-file SQLite or remote API)
/// can plug in behind `CoreService` without modifying UI, formula evaluation, or MCP tools.
#[async_trait]
pub trait WorkspaceStore: ChangeSubscriber + Send + Sync {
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
    async fn update_row(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        patch: &BTreeMap<String, CellValue>,
        expected_row_version: i64,
    ) -> Result<RowData>;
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

    // -----------------------------------------------------------------------
    // Seeding
    // -----------------------------------------------------------------------

    async fn seed_sample_tables(&self) -> Result<Vec<String>>;
    async fn seed_stress_table(&self, table_name: &str, total_rows: usize) -> Result<usize>;
}
