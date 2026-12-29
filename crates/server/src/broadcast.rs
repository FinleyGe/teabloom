use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use async_trait::async_trait;
use teabloom_core::{
    ActorSource, AuditContext, BatchRowOp, BatchWriteResult, CellValue, ChangeReceiver,
    ChangeSubscriber, ChildDeletePolicy, ColumnSchema, ColumnUpdatePatch, ImportCommitPlan,
    ImportCommitResult, NewColumnDef, NewTableDef, PageLayout, PasteCommitPlan, PasteCommitResult,
    PasteUndoRedoResult, RealtimeEvent, Result, RollbackResult, RowAuditEntry, RowData, RowId,
    StoreKind, TableSchema, TableSnapshot, TableSummary, ViewConfig, ViewDef, ViewType, WidgetLink,
    WorkspaceStore,
};
use tokio::sync::broadcast;

/// Transparent [`WorkspaceStore`] decorator that broadcasts [`RealtimeEvent`]s on an in-process
/// `tokio::sync::broadcast` channel after successful mutations when the underlying store does not
/// provide its own out-of-band push notification stream (e.g. `SqliteStore` and `InMemoryStore`).
///
/// Wrapping the store before constructing [`teabloom_core::CoreService`] guarantees that mutations
/// originating from both REST (`/api/v1/*`) and MCP (`/mcp`) trigger live SSE updates across all
/// connected browser tabs.
pub struct BroadcastingStore {
    inner: Arc<dyn WorkspaceStore>,
    tx: broadcast::Sender<RealtimeEvent>,
    emit_local_writes: bool,
}

impl BroadcastingStore {
    pub fn new(
        inner: Arc<dyn WorkspaceStore>,
        tx: broadcast::Sender<RealtimeEvent>,
    ) -> Self {
        let emit_local_writes = inner.kind() != StoreKind::Postgres;
        Self {
            inner,
            tx,
            emit_local_writes,
        }
    }

    async fn resolve_table_name_by_id(&self, table_id: i64) -> Option<String> {
        self.inner
            .list_tables()
            .await
            .ok()?
            .into_iter()
            .find(|t| t.id == table_id)
            .map(|t| t.name)
    }

    fn emit(&self, event: RealtimeEvent) {
        if self.emit_local_writes {
            let _ = self.tx.send(event);
        }
    }

    fn emit_row_upsert(&self, table: &str, row: &RowData) {
        if !self.emit_local_writes {
            return;
        }
        let mut versions = HashMap::with_capacity(1);
        versions.insert(row.id, row.row_version);
        let _ = self.tx.send(RealtimeEvent::RowChanges {
            table: table.to_string(),
            upserted_ids: vec![row.id],
            deleted_ids: Vec::new(),
            versions,
        });
    }

    fn emit_rows_upsert(&self, table: &str, rows: &[RowData]) {
        if !self.emit_local_writes || rows.is_empty() {
            return;
        }
        let mut upserted_ids = Vec::with_capacity(rows.len());
        let mut versions = HashMap::with_capacity(rows.len());
        for row in rows {
            upserted_ids.push(row.id);
            versions.insert(row.id, row.row_version);
        }
        let _ = self.tx.send(RealtimeEvent::RowChanges {
            table: table.to_string(),
            upserted_ids,
            deleted_ids: Vec::new(),
            versions,
        });
    }

    fn emit_row_delete(&self, table: &str, deleted_ids: Vec<RowId>) {
        if !self.emit_local_writes || deleted_ids.is_empty() {
            return;
        }
        let _ = self.tx.send(RealtimeEvent::RowChanges {
            table: table.to_string(),
            upserted_ids: Vec::new(),
            deleted_ids,
            versions: HashMap::new(),
        });
    }
}

impl ChangeSubscriber for BroadcastingStore {
    fn subscribe_changes(&self) -> Result<Option<ChangeReceiver>> {
        self.inner.subscribe_changes()
    }
}

#[async_trait]
impl WorkspaceStore for BroadcastingStore {
    fn kind(&self) -> StoreKind {
        self.inner.kind()
    }

    fn connection_uri(&self) -> Option<&str> {
        self.inner.connection_uri()
    }

    fn audit_context(&self) -> &AuditContext {
        self.inner.audit_context()
    }

    async fn create_table(&self, def: &NewTableDef) -> Result<TableSchema> {
        let schema = self.inner.create_table(def).await?;
        self.emit(RealtimeEvent::TablesChanged);
        Ok(schema)
    }

    async fn list_tables(&self) -> Result<Vec<TableSummary>> {
        self.inner.list_tables().await
    }

    async fn load_table_schema(&self, table_name: &str) -> Result<TableSchema> {
        self.inner.load_table_schema(table_name).await
    }

    async fn load_table_snapshot(&self, table_name: &str) -> Result<TableSnapshot> {
        self.inner.load_table_snapshot(table_name).await
    }

    async fn add_column(&self, table_name: &str, def: &NewColumnDef) -> Result<ColumnSchema> {
        let col = self.inner.add_column(table_name, def).await?;
        self.emit(RealtimeEvent::SchemaChanged {
            table: table_name.to_string(),
        });
        Ok(col)
    }

    async fn update_column(
        &self,
        table_name: &str,
        col_name: &str,
        patch: &ColumnUpdatePatch,
    ) -> Result<ColumnSchema> {
        let col = self.inner.update_column(table_name, col_name, patch).await?;
        self.emit(RealtimeEvent::SchemaChanged {
            table: table_name.to_string(),
        });
        Ok(col)
    }

    async fn drop_column(&self, table_name: &str, col_name: &str) -> Result<()> {
        self.inner.drop_column(table_name, col_name).await?;
        self.emit(RealtimeEvent::SchemaChanged {
            table: table_name.to_string(),
        });
        Ok(())
    }

    async fn drop_table(&self, table_name: &str) -> Result<()> {
        self.inner.drop_table(table_name).await?;
        self.emit(RealtimeEvent::TablesChanged);
        Ok(())
    }

    async fn update_table_meta(
        &self,
        table_name: &str,
        display_name: &str,
        tree_enabled: bool,
    ) -> Result<()> {
        self.inner
            .update_table_meta(table_name, display_name, tree_enabled)
            .await?;
        self.emit(RealtimeEvent::TablesChanged);
        self.emit(RealtimeEvent::SchemaChanged {
            table: table_name.to_string(),
        });
        Ok(())
    }

    async fn upsert_formula_column(
        &self,
        table_name: &str,
        col_name: &str,
        display_name: &str,
        formula_expr: &str,
        unit: Option<String>,
    ) -> Result<ColumnSchema> {
        let col = self
            .inner
            .upsert_formula_column(table_name, col_name, display_name, formula_expr, unit)
            .await?;
        self.emit(RealtimeEvent::SchemaChanged {
            table: table_name.to_string(),
        });
        Ok(col)
    }

    async fn delete_formula_column(&self, table_name: &str, col_name: &str) -> Result<bool> {
        let deleted = self.inner.delete_formula_column(table_name, col_name).await?;
        if deleted {
            self.emit(RealtimeEvent::SchemaChanged {
                table: table_name.to_string(),
            });
        }
        Ok(deleted)
    }

    async fn create_row(
        &self,
        schema: &TableSchema,
        values: &BTreeMap<String, CellValue>,
        parent_id: Option<RowId>,
        sort_order: f64,
    ) -> Result<RowData> {
        let row = self
            .inner
            .create_row(schema, values, parent_id, sort_order)
            .await?;
        self.emit_row_upsert(&schema.name, &row);
        Ok(row)
    }

    async fn update_row(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        patch: &BTreeMap<String, CellValue>,
        expected_row_version: i64,
    ) -> Result<RowData> {
        let row = self
            .inner
            .update_row(schema, row_id, patch, expected_row_version)
            .await?;
        self.emit_row_upsert(&schema.name, &row);
        Ok(row)
    }

    async fn adjust_numeric(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        column_name: &str,
        delta: f64,
        min_value: Option<f64>,
        max_value: Option<f64>,
    ) -> Result<RowData> {
        let row = self
            .inner
            .adjust_numeric(schema, row_id, column_name, delta, min_value, max_value)
            .await?;
        self.emit_row_upsert(&schema.name, &row);
        Ok(row)
    }

    async fn move_node(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        new_parent_id: Option<RowId>,
        new_sort_order: f64,
    ) -> Result<RowData> {
        let row = self
            .inner
            .move_node(schema, row_id, new_parent_id, new_sort_order)
            .await?;
        self.emit_row_upsert(&schema.name, &row);
        Ok(row)
    }

    async fn move_node_with_rebalance(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        new_parent_id: Option<RowId>,
        new_sort_order: f64,
        sibling_rebalance: &[(RowId, f64)],
    ) -> Result<RowData> {
        let row = self
            .inner
            .move_node_with_rebalance(
                schema,
                row_id,
                new_parent_id,
                new_sort_order,
                sibling_rebalance,
            )
            .await?;
        if self.emit_local_writes {
            let mut upserted_ids = Vec::with_capacity(sibling_rebalance.len() + 1);
            upserted_ids.push(row.id);
            for &(sib_id, _) in sibling_rebalance {
                if sib_id != row.id {
                    upserted_ids.push(sib_id);
                }
            }
            let mut versions = HashMap::with_capacity(1);
            versions.insert(row.id, row.row_version);
            self.emit(RealtimeEvent::RowChanges {
                table: schema.name.clone(),
                upserted_ids,
                deleted_ids: Vec::new(),
                versions,
            });
        }
        Ok(row)
    }

    async fn delete_row(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        policy: ChildDeletePolicy,
    ) -> Result<u64> {
        let count = self.inner.delete_row(schema, row_id, policy).await?;
        if count > 0 {
            self.emit_row_delete(&schema.name, vec![row_id]);
        }
        Ok(count)
    }

    async fn fetch_row_by_id(
        &self,
        schema: &TableSchema,
        row_id: RowId,
    ) -> Result<Option<RowData>> {
        self.inner.fetch_row_by_id(schema, row_id).await
    }

    async fn fetch_rows_by_ids(
        &self,
        schema: &TableSchema,
        row_ids: &[RowId],
    ) -> Result<Vec<RowData>> {
        self.inner.fetch_rows_by_ids(schema, row_ids).await
    }

    async fn query_subtree_ids(
        &self,
        table_name: &str,
        root_id: Option<RowId>,
        max_depth: Option<u32>,
    ) -> Result<Vec<(RowId, u32)>> {
        self.inner
            .query_subtree_ids(table_name, root_id, max_depth)
            .await
    }

    async fn restore_rows(
        &self,
        schema: &TableSchema,
        rows: &[RowData],
        reparented_children: &[(RowId, Option<RowId>, Option<RowId>)],
    ) -> Result<Vec<RowData>> {
        let restored = self
            .inner
            .restore_rows(schema, rows, reparented_children)
            .await?;
        self.emit_rows_upsert(&schema.name, &restored);
        Ok(restored)
    }

    async fn batch_write_rows(
        &self,
        table_name: &str,
        ops: &[BatchRowOp],
        audit_override: Option<&AuditContext>,
    ) -> Result<BatchWriteResult> {
        let res = self
            .inner
            .batch_write_rows(table_name, ops, audit_override)
            .await?;
        if self.emit_local_writes && !res.results.is_empty() {
            let mut upserted_ids = Vec::new();
            let mut deleted_ids = Vec::new();
            let mut versions = HashMap::new();
            for item in &res.results {
                if item.op == "delete" {
                    if let Some(id) = item.row_id {
                        deleted_ids.push(id);
                    }
                } else if let Some(id) = item.row_id {
                    upserted_ids.push(id);
                    if let Some(ver) = item.row_version {
                        versions.insert(id, ver);
                    }
                }
            }
            if !upserted_ids.is_empty() || !deleted_ids.is_empty() {
                self.emit(RealtimeEvent::RowChanges {
                    table: table_name.to_string(),
                    upserted_ids,
                    deleted_ids,
                    versions,
                });
            }
        }
        Ok(res)
    }

    async fn import_rows_atomic(
        &self,
        schema: &TableSchema,
        plan: &ImportCommitPlan,
        audit_override: Option<&AuditContext>,
    ) -> Result<ImportCommitResult> {
        let res = self
            .inner
            .import_rows_atomic(schema, plan, audit_override)
            .await?;
        self.emit_rows_upsert(&schema.name, &res.inserted_rows);
        Ok(res)
    }

    async fn delete_rows_by_ids(
        &self,
        schema: &TableSchema,
        root_ids: &[RowId],
        policy: ChildDeletePolicy,
        audit_override: Option<&AuditContext>,
    ) -> Result<u64> {
        let count = self
            .inner
            .delete_rows_by_ids(schema, root_ids, policy, audit_override)
            .await?;
        if count > 0 {
            self.emit_row_delete(&schema.name, root_ids.to_vec());
        }
        Ok(count)
    }

    async fn paste_rows_atomic(
        &self,
        schema: &TableSchema,
        plan: &PasteCommitPlan,
        audit_override: Option<&AuditContext>,
    ) -> Result<PasteCommitResult> {
        let res = self
            .inner
            .paste_rows_atomic(schema, plan, audit_override)
            .await?;
        if self.emit_local_writes {
            let mut all_rows = Vec::with_capacity(res.updated_rows.len() + res.inserted_rows.len());
            all_rows.extend_from_slice(&res.updated_rows);
            all_rows.extend_from_slice(&res.inserted_rows);
            self.emit_rows_upsert(&schema.name, &all_rows);
        }
        Ok(res)
    }

    async fn apply_paste_undo_redo_atomic(
        &self,
        schema: &TableSchema,
        updates: &[(RowId, BTreeMap<String, CellValue>)],
        delete_ids: &[RowId],
        restore_rows: &[RowData],
        audit_override: Option<&AuditContext>,
    ) -> Result<PasteUndoRedoResult> {
        let res = self
            .inner
            .apply_paste_undo_redo_atomic(schema, updates, delete_ids, restore_rows, audit_override)
            .await?;
        if self.emit_local_writes {
            let mut upserted_ids =
                Vec::with_capacity(res.updated_rows.len() + res.restored_rows.len());
            let mut versions = HashMap::new();
            for row in res.updated_rows.iter().chain(res.restored_rows.iter()) {
                upserted_ids.push(row.id);
                versions.insert(row.id, row.row_version);
            }
            if !upserted_ids.is_empty() || !delete_ids.is_empty() {
                self.emit(RealtimeEvent::RowChanges {
                    table: schema.name.clone(),
                    upserted_ids,
                    deleted_ids: delete_ids.to_vec(),
                    versions,
                });
            }
        }
        Ok(res)
    }

    async fn list_views(&self, table_name: &str) -> Result<Vec<ViewDef>> {
        self.inner.list_views(table_name).await
    }

    async fn get_view(&self, view_id: i64) -> Result<ViewDef> {
        self.inner.get_view(view_id).await
    }

    async fn create_view(
        &self,
        table_name: &str,
        name: &str,
        view_type: ViewType,
        config: &ViewConfig,
    ) -> Result<ViewDef> {
        let view = self
            .inner
            .create_view(table_name, name, view_type, config)
            .await?;
        self.emit(RealtimeEvent::ViewsChanged {
            table: table_name.to_string(),
        });
        Ok(view)
    }

    async fn update_view(
        &self,
        view_id: i64,
        name: Option<&str>,
        view_type: Option<ViewType>,
        config: Option<&ViewConfig>,
    ) -> Result<ViewDef> {
        let view = self
            .inner
            .update_view(view_id, name, view_type, config)
            .await?;
        if self.emit_local_writes {
            if let Some(table) = self.resolve_table_name_by_id(view.table_id).await {
                self.emit(RealtimeEvent::ViewsChanged { table });
            } else {
                self.emit(RealtimeEvent::TablesChanged);
            }
        }
        Ok(view)
    }

    async fn delete_view(&self, view_id: i64) -> Result<()> {
        let table_id = if self.emit_local_writes {
            self.inner.get_view(view_id).await.ok().map(|v| v.table_id)
        } else {
            None
        };
        self.inner.delete_view(view_id).await?;
        if self.emit_local_writes {
            if let Some(tid) = table_id
                && let Some(table) = self.resolve_table_name_by_id(tid).await
            {
                self.emit(RealtimeEvent::ViewsChanged { table });
            } else {
                self.emit(RealtimeEvent::TablesChanged);
            }
        }
        Ok(())
    }

    async fn reorder_views(&self, table_name: &str, view_ids: &[i64]) -> Result<Vec<ViewDef>> {
        let views = self.inner.reorder_views(table_name, view_ids).await?;
        self.emit(RealtimeEvent::ViewsChanged {
            table: table_name.to_string(),
        });
        Ok(views)
    }

    async fn save_page_layout(
        &self,
        name: &str,
        dock_state_json: &serde_json::Value,
    ) -> Result<PageLayout> {
        self.inner.save_page_layout(name, dock_state_json).await
    }

    async fn load_page_layout(&self, name: &str) -> Result<Option<PageLayout>> {
        self.inner.load_page_layout(name).await
    }

    async fn list_widget_links(&self, page_id: i64) -> Result<Vec<WidgetLink>> {
        self.inner.list_widget_links(page_id).await
    }

    async fn replace_widget_links(
        &self,
        page_id: i64,
        links: &[WidgetLink],
    ) -> Result<Vec<WidgetLink>> {
        self.inner.replace_widget_links(page_id, links).await
    }

    async fn list_row_history(
        &self,
        table_name: &str,
        row_id: RowId,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<RowAuditEntry>> {
        self.inner
            .list_row_history(table_name, row_id, limit, offset)
            .await
    }

    async fn list_table_recent_audit(
        &self,
        table_name: &str,
        actor_filter: Option<ActorSource>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<RowAuditEntry>> {
        self.inner
            .list_table_recent_audit(table_name, actor_filter, limit, offset)
            .await
    }

    async fn get_audit_entry(&self, audit_id: i64) -> Result<Option<RowAuditEntry>> {
        self.inner.get_audit_entry(audit_id).await
    }

    async fn rollback_row_to_audit(
        &self,
        audit_id: i64,
        detail: Option<&str>,
    ) -> Result<RollbackResult> {
        let res = self.inner.rollback_row_to_audit(audit_id, detail).await?;
        if self.emit_local_writes {
            if let Some(ref row) = res.restored_row {
                self.emit_row_upsert(&res.table_name, row);
            } else {
                self.emit_row_delete(&res.table_name, vec![res.row_id]);
            }
        }
        Ok(res)
    }

    async fn record_trigger_warnings_audit(
        &self,
        table_name: &str,
        row_id: RowId,
        warnings: &[teabloom_core::TriggerWarning],
        audit_override: Option<&AuditContext>,
    ) -> Result<()> {
        self.inner
            .record_trigger_warnings_audit(table_name, row_id, warnings, audit_override)
            .await
    }

    async fn seed_sample_tables(&self) -> Result<Vec<String>> {
        let created = self.inner.seed_sample_tables().await?;
        if !created.is_empty() {
            self.emit(RealtimeEvent::TablesChanged);
        }
        Ok(created)
    }

    async fn seed_stress_table(&self, table_name: &str, total_rows: usize) -> Result<usize> {
        let inserted = self
            .inner
            .seed_stress_table(table_name, total_rows)
            .await?;
        self.emit(RealtimeEvent::TablesChanged);
        Ok(inserted)
    }
}
