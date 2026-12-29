use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::RwLock;

use async_trait::async_trait;
use chrono::Utc;

use crate::error::{CoreError, Result};
use crate::ident::{
    validate_column_name, validate_column_name_for_type, validate_ident, validate_table_name,
};
use crate::import_export::{
    ImportCommitPlan, ImportCommitResult, MAX_IMPORT_ROWS, MAX_PASTE_ROWS, PasteCommitPlan,
    PasteCommitResult, PasteUndoRedoResult,
};
use crate::model::{
    ActorSource, AuditContext, BatchOpResult, BatchRowOp, BatchWriteResult, CellValue,
    ChildDeletePolicy, ColId, ColType, ColumnOptions, ColumnSchema, ColumnUpdatePatch,
    NewColumnDef, NewTableDef, PageLayout, RollbackResult, RowAuditEntry, RowData, RowId,
    TableSchema, TableSummary, ViewConfig, ViewDef, ViewType, WidgetLink,
    resolve_updated_column_options, validate_batch_ops_structure, validate_column_options,
};
use crate::seed::{
    SeedRowSpec, build_stress_test_snapshot, inventory_table_def, sample_inventory_rows,
    sample_suppliers_rows, sample_todos_rows, stress_inventory_table_def, suppliers_table_def,
    todos_table_def,
};
use crate::store::{ChangeSubscriber, StoreKind, WorkspaceStore};
use crate::tree::{SORT_ORDER_STEP, TableSnapshot};

#[derive(Debug, Clone)]
struct MemTable {
    schema: TableSchema,
    rows: BTreeMap<RowId, RowData>,
    next_row_id: RowId,
    views: Vec<ViewDef>,
}

#[derive(Debug, Clone, Default)]
struct MemState {
    tables: BTreeMap<String, MemTable>,
    table_order: Vec<String>,
    pages: BTreeMap<String, PageLayout>,
    widget_links: HashMap<i64, Vec<WidgetLink>>,
    audit_log: Vec<RowAuditEntry>,
    next_table_id: i64,
    next_col_id: ColId,
    next_view_id: i64,
    next_page_id: i64,
    next_widget_link_id: i64,
    next_audit_id: i64,
    next_batch_seq: u64,
}

impl MemState {
    fn new() -> Self {
        Self {
            next_table_id: 1,
            next_col_id: 1,
            next_view_id: 1,
            next_page_id: 1,
            next_widget_link_id: 1,
            next_audit_id: 1,
            next_batch_seq: 1,
            ..Default::default()
        }
    }

    fn alloc_batch_id(&mut self, override_id: Option<&str>) -> String {
        if let Some(existing) = override_id
            && !existing.trim().is_empty()
        {
            return existing.trim().to_string();
        }
        let seq = self.next_batch_seq;
        self.next_batch_seq += 1;
        format!("mem-batch-{seq:06}")
    }

    fn next_sort_order(&self, table_name: &str, parent_id: Option<RowId>) -> f64 {
        let Some(tbl) = self.tables.get(table_name) else {
            return SORT_ORDER_STEP;
        };
        let max_order = tbl
            .rows
            .values()
            .filter(|r| r.parent_id == parent_id)
            .map(|r| r.sort_order)
            .fold(0.0f64, f64::max);
        max_order + SORT_ORDER_STEP
    }

    fn record_audit(
        &mut self,
        table_name: &str,
        op: &str,
        ctx: &AuditContext,
        before: Option<&RowData>,
        after: Option<&RowData>,
    ) {
        let schema = match self.tables.get(table_name) {
            Some(t) => &t.schema,
            None => return,
        };
        let effective_op = ctx
            .op_override
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(op)
            .to_string();

        let before_map = before.map(|r| row_to_audit_map(schema, r));
        let after_map = after.map(|r| row_to_audit_map(schema, r));
        let (row_id, row_version, changed_fields) = match (&before_map, &after_map) {
            (None, Some(amap)) => {
                let row = after.expect("after row present");
                let mut changed: Vec<String> = amap
                    .iter()
                    .filter(|(k, v)| k.as_str() != "id" && k.as_str() != "sort_order" && !v.is_null())
                    .map(|(k, _)| k.clone())
                    .collect();
                changed.sort();
                (row.id, Some(row.row_version), changed)
            }
            (Some(_), None) => {
                let row = before.expect("before row present");
                (row.id, Some(row.row_version), Vec::new())
            }
            (Some(bmap), Some(amap)) => {
                let row = after.expect("after row present");
                let mut keys: HashSet<&String> = bmap.keys().collect();
                keys.extend(amap.keys());
                let mut changed: Vec<String> = keys
                    .into_iter()
                    .filter(|k| bmap.get(*k) != amap.get(*k))
                    .cloned()
                    .collect();
                changed.sort();
                if changed.is_empty() {
                    return;
                }
                (row.id, Some(row.row_version), changed)
            }
            (None, None) => return,
        };

        let id = self.next_audit_id;
        self.next_audit_id += 1;
        self.audit_log.push(RowAuditEntry {
            id,
            table_name: table_name.to_string(),
            row_id,
            op: effective_op,
            actor_source: ctx.source,
            actor_detail: ctx.detail.clone().filter(|s| !s.is_empty()),
            batch_id: ctx.batch_id.clone().filter(|s| !s.is_empty()),
            row_version,
            before_data: before_map,
            after_data: after_map,
            changed_fields,
            created_at: Utc::now(),
        });
    }
}

/// Thread-safe, zero-dependency in-memory implementation of [`WorkspaceStore`].
///
/// Used both by desktop Demo Mode (behind `CoreService`) and by fast unit/contract test suites
/// without requiring a running PostgreSQL instance.
pub struct InMemoryStore {
    state: RwLock<MemState>,
    default_audit: AuditContext,
}

impl Default for InMemoryStore {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryStore {
    pub fn new() -> Self {
        Self {
            state: RwLock::new(MemState::new()),
            default_audit: AuditContext::default(),
        }
    }

    pub fn with_audit_context(mut self, ctx: AuditContext) -> Self {
        self.default_audit = ctx;
        self
    }

    /// Create an [`InMemoryStore`] pre-populated with the built-in sample tables
    /// (`suppliers`, `todos`, `inventory`) in a synchronous, lock-safe constructor.
    pub fn with_sample_tables() -> Self {
        let store = Self::new();
        {
            let mut st = store.write_state();
            let _ = seed_sample_tables_inner(&mut st, &store.default_audit);
        }
        store
    }

    fn read_state(&self) -> std::sync::RwLockReadGuard<'_, MemState> {
        self.state.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write_state(&self) -> std::sync::RwLockWriteGuard<'_, MemState> {
        self.state.write().unwrap_or_else(|e| e.into_inner())
    }
}

impl ChangeSubscriber for InMemoryStore {
    fn subscribe_changes(&self) -> Result<Option<crate::store::ChangeReceiver>> {
        Ok(None)
    }
}

#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
impl WorkspaceStore for InMemoryStore {
    fn kind(&self) -> StoreKind {
        StoreKind::InMemory
    }

    fn connection_uri(&self) -> Option<&str> {
        None
    }

    fn audit_context(&self) -> &AuditContext {
        &self.default_audit
    }

    async fn create_table(&self, def: &NewTableDef) -> Result<TableSchema> {
        let mut st = self.write_state();
        create_table_inner(&mut st, def)
    }

    async fn list_tables(&self) -> Result<Vec<TableSummary>> {
        let st = self.read_state();
        let mut out = Vec::with_capacity(st.table_order.len());
        for name in &st.table_order {
            if let Some(tbl) = st.tables.get(name) {
                out.push(TableSummary {
                    id: tbl.schema.id,
                    name: tbl.schema.name.clone(),
                    display_name: tbl.schema.display_name.clone(),
                    tree_enabled: tbl.schema.tree_enabled,
                    primary_col_id: tbl.schema.primary_col_id,
                    row_count: tbl.rows.len() as i64,
                });
            }
        }
        Ok(out)
    }

    async fn load_table_schema(&self, table_name: &str) -> Result<TableSchema> {
        validate_table_name(table_name)?;
        let st = self.read_state();
        st.tables
            .get(table_name)
            .map(|t| t.schema.clone())
            .ok_or_else(|| CoreError::UnknownTable(table_name.to_string()))
    }

    async fn load_table_snapshot(&self, table_name: &str) -> Result<TableSnapshot> {
        validate_table_name(table_name)?;
        let st = self.read_state();
        let tbl = st
            .tables
            .get(table_name)
            .ok_or_else(|| CoreError::UnknownTable(table_name.to_string()))?;
        let mut rows: Vec<RowData> = tbl.rows.values().cloned().collect();
        for r in &mut rows {
            r.sync_system_timestamps(&tbl.schema);
        }
        Ok(TableSnapshot::new(tbl.schema.clone(), rows))
    }

    async fn add_column(&self, table_name: &str, def: &NewColumnDef) -> Result<ColumnSchema> {
        let mut st = self.write_state();
        add_column_inner(&mut st, table_name, def)
    }

    async fn update_column(
        &self,
        table_name: &str,
        col_name: &str,
        patch: &ColumnUpdatePatch,
    ) -> Result<ColumnSchema> {
        validate_table_name(table_name)?;
        validate_ident(col_name)?;
        let mut st = self.write_state();
        let tbl = st
            .tables
            .get_mut(table_name)
            .ok_or_else(|| CoreError::UnknownTable(table_name.to_string()))?;

        let pos = tbl
            .schema
            .columns
            .iter()
            .position(|c| c.name == col_name)
            .ok_or_else(|| CoreError::UnknownColumn {
                table: table_name.to_string(),
                column: col_name.to_string(),
            })?;

        let cur_type = tbl.schema.columns[pos].col_type;
        let is_formula = tbl.schema.columns[pos].is_formula;

        let next_display = match &patch.display_name {
            Some(dn) => {
                let t = dn.trim();
                if t.is_empty() {
                    return Err(CoreError::InvalidValue {
                        column: "display_name".to_string(),
                        expected: "non-empty string".to_string(),
                        detail: "column display name cannot be empty".to_string(),
                    });
                }
                t.to_string()
            }
            None => tbl.schema.columns[pos].display_name.clone(),
        };

        let next_type = patch.col_type.unwrap_or(cur_type);
        let next_opts = resolve_updated_column_options(
            col_name,
            &tbl.schema.columns[pos].options,
            next_type,
            patch.options.as_ref(),
        )?;
        if next_type != cur_type {
            if is_formula || cur_type.is_virtual() || next_type.is_virtual() {
                return Err(CoreError::ConstraintViolation(
                    "cannot convert between physical, formula, and system timestamp column types"
                        .to_string(),
                ));
            }
            if cur_type == ColType::Attachment && next_type != ColType::Text {
                return Err(CoreError::ConstraintViolation(
                    "attachment columns can only be converted to text (filename list)".to_string(),
                ));
            }
            if cur_type != ColType::Attachment && next_type == ColType::Attachment {
                return Err(CoreError::ConstraintViolation(
                    "cannot convert an existing column into an attachment column".to_string(),
                ));
            }
            let lossless_text_swap = matches!(
                (cur_type, next_type),
                (ColType::Text, ColType::Url) | (ColType::Url, ColType::Text)
            );
            if !lossless_text_swap {
                for row in tbl.rows.values_mut() {
                    if let Some(val) = row.values.get(col_name) {
                        let raw = val.display_string();
                        let converted =
                            CellValue::parse_from_input(col_name, next_type, &raw, &next_opts)
                                .unwrap_or(CellValue::Null);
                        row.values.insert(col_name.to_string(), converted);
                    }
                }
            }
            tbl.schema.columns[pos].col_type = next_type;
        }

        tbl.schema.columns[pos].display_name = next_display;
        tbl.schema.columns[pos].options = next_opts;
        if let Some(width) = patch.width_px {
            tbl.schema.columns[pos].width_px = width.clamp(60.0, 1200.0);
        }

        Ok(tbl.schema.columns[pos].clone())
    }

    async fn drop_column(&self, table_name: &str, col_name: &str) -> Result<()> {
        validate_table_name(table_name)?;
        validate_ident(col_name)?;
        let mut st = self.write_state();
        let tbl = st
            .tables
            .get_mut(table_name)
            .ok_or_else(|| CoreError::UnknownTable(table_name.to_string()))?;

        let pos = tbl
            .schema
            .columns
            .iter()
            .position(|c| c.name == col_name)
            .ok_or_else(|| CoreError::UnknownColumn {
                table: table_name.to_string(),
                column: col_name.to_string(),
            })?;

        if tbl.schema.columns.len() <= 1 {
            return Err(CoreError::ConstraintViolation(format!(
                "cannot drop the last remaining column `{col_name}` in table `{table_name}`"
            )));
        }

        let removed = tbl.schema.columns.remove(pos);
        for row in tbl.rows.values_mut() {
            row.values.remove(col_name);
        }

        if tbl.schema.primary_col_id == Some(removed.id) {
            tbl.schema.primary_col_id = tbl
                .schema
                .columns
                .iter()
                .find(|c| !c.is_virtual())
                .or_else(|| tbl.schema.columns.first())
                .map(|c| c.id);
        }
        Ok(())
    }

    async fn drop_table(&self, table_name: &str) -> Result<()> {
        validate_table_name(table_name)?;
        let mut st = self.write_state();
        if st.tables.remove(table_name).is_none() {
            return Err(CoreError::UnknownTable(table_name.to_string()));
        }
        st.table_order.retain(|n| n != table_name);
        Ok(())
    }

    async fn update_table_meta(
        &self,
        table_name: &str,
        display_name: &str,
        tree_enabled: bool,
    ) -> Result<()> {
        validate_table_name(table_name)?;
        let trimmed = display_name.trim();
        if trimmed.is_empty() {
            return Err(CoreError::InvalidValue {
                column: "display_name".to_string(),
                expected: "non-empty string".to_string(),
                detail: "table display name cannot be empty".to_string(),
            });
        }
        let mut st = self.write_state();
        let tbl = st
            .tables
            .get_mut(table_name)
            .ok_or_else(|| CoreError::UnknownTable(table_name.to_string()))?;
        tbl.schema.display_name = trimmed.to_string();
        tbl.schema.tree_enabled = tree_enabled;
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
        let mut st = self.write_state();
        upsert_formula_column_inner(&mut st, table_name, col_name, display_name, formula_expr, unit)
    }

    async fn delete_formula_column(&self, table_name: &str, col_name: &str) -> Result<bool> {
        validate_table_name(table_name)?;
        validate_column_name(col_name)?;
        let mut st = self.write_state();
        let tbl = st
            .tables
            .get_mut(table_name)
            .ok_or_else(|| CoreError::UnknownTable(table_name.to_string()))?;
        if let Some(pos) = tbl
            .schema
            .columns
            .iter()
            .position(|c| c.name == col_name && c.is_formula)
        {
            tbl.schema.columns.remove(pos);
            for row in tbl.rows.values_mut() {
                row.values.remove(col_name);
            }
            Ok(true)
        } else {
            Ok(false)
        }
    }

    async fn create_row(
        &self,
        schema: &TableSchema,
        values: &BTreeMap<String, CellValue>,
        parent_id: Option<RowId>,
        sort_order: f64,
    ) -> Result<RowData> {
        let mut st = self.write_state();
        create_row_inner(
            &mut st,
            &schema.name,
            values,
            parent_id,
            sort_order,
            &self.default_audit,
            true,
        )
    }

    async fn update_row(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        patch: &BTreeMap<String, CellValue>,
        expected_row_version: i64,
    ) -> Result<RowData> {
        let mut st = self.write_state();
        if patch.is_empty() {
            let tbl = st
                .tables
                .get(&schema.name)
                .ok_or_else(|| CoreError::UnknownTable(schema.name.clone()))?;
            return tbl
                .rows
                .get(&row_id)
                .cloned()
                .map(|mut r| {
                    r.sync_system_timestamps(&tbl.schema);
                    r
                })
                .ok_or_else(|| CoreError::ConstraintViolation(format!("row {row_id} not found")));
        }
        update_row_inner(
            &mut st,
            &schema.name,
            row_id,
            patch,
            Some(expected_row_version),
            &self.default_audit,
        )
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
        let mut st = self.write_state();
        adjust_numeric_inner(
            &mut st,
            &schema.name,
            row_id,
            column_name,
            delta,
            min_value,
            max_value,
            &self.default_audit,
        )
    }

    async fn move_node(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        new_parent_id: Option<RowId>,
        new_sort_order: f64,
    ) -> Result<RowData> {
        self.move_node_with_rebalance(schema, row_id, new_parent_id, new_sort_order, &[])
            .await
    }

    async fn move_node_with_rebalance(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        new_parent_id: Option<RowId>,
        new_sort_order: f64,
        sibling_rebalance: &[(RowId, f64)],
    ) -> Result<RowData> {
        let mut st = self.write_state();
        let mut audit = self.default_audit.clone();
        if !sibling_rebalance.is_empty() {
            audit.batch_id = Some(st.alloc_batch_id(audit.batch_id.as_deref()));
        }
        move_node_inner(
            &mut st,
            &schema.name,
            row_id,
            new_parent_id,
            new_sort_order,
            sibling_rebalance,
            &audit,
        )
    }

    async fn delete_row(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        policy: ChildDeletePolicy,
    ) -> Result<u64> {
        let mut st = self.write_state();
        let mut audit = self.default_audit.clone();
        if !matches!(policy, ChildDeletePolicy::Reject) {
            audit.batch_id = Some(st.alloc_batch_id(audit.batch_id.as_deref()));
        }
        delete_row_inner(&mut st, &schema.name, row_id, policy, &audit)
    }

    async fn fetch_row_by_id(
        &self,
        schema: &TableSchema,
        row_id: RowId,
    ) -> Result<Option<RowData>> {
        let st = self.read_state();
        let tbl = st
            .tables
            .get(&schema.name)
            .ok_or_else(|| CoreError::UnknownTable(schema.name.clone()))?;
        Ok(tbl.rows.get(&row_id).cloned().map(|mut r| {
            r.sync_system_timestamps(&tbl.schema);
            r
        }))
    }

    async fn fetch_rows_by_ids(
        &self,
        schema: &TableSchema,
        row_ids: &[RowId],
    ) -> Result<Vec<RowData>> {
        if row_ids.is_empty() {
            return Ok(Vec::new());
        }
        let st = self.read_state();
        let tbl = st
            .tables
            .get(&schema.name)
            .ok_or_else(|| CoreError::UnknownTable(schema.name.clone()))?;
        let mut out = Vec::with_capacity(row_ids.len());
        let mut seen = HashSet::with_capacity(row_ids.len());
        for &rid in row_ids {
            if seen.insert(rid)
                && let Some(mut r) = tbl.rows.get(&rid).cloned()
            {
                r.sync_system_timestamps(&tbl.schema);
                out.push(r);
            }
        }
        Ok(out)
    }

    async fn query_subtree_ids(
        &self,
        table_name: &str,
        root_id: Option<RowId>,
        max_depth: Option<u32>,
    ) -> Result<Vec<(RowId, u32)>> {
        validate_table_name(table_name)?;
        let st = self.read_state();
        let tbl = st
            .tables
            .get(table_name)
            .ok_or_else(|| CoreError::UnknownTable(table_name.to_string()))?;

        let mut children_by_parent: HashMap<Option<RowId>, Vec<(RowId, f64)>> = HashMap::new();
        for r in tbl.rows.values() {
            children_by_parent
                .entry(r.parent_id)
                .or_default()
                .push((r.id, r.sort_order));
        }
        for siblings in children_by_parent.values_mut() {
            siblings.sort_by(|a, b| {
                a.1.partial_cmp(&b.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.0.cmp(&b.0))
            });
        }

        let mut queue: VecDeque<(RowId, u32)> = VecDeque::new();
        if let Some(rid) = root_id {
            if tbl.rows.contains_key(&rid) {
                queue.push_back((rid, 0));
            }
        } else if let Some(roots) = children_by_parent.get(&None) {
            for &(rid, _) in roots {
                queue.push_back((rid, 0));
            }
        }

        let mut out = Vec::new();
        let mut visited = HashSet::new();
        while let Some((rid, depth)) = queue.pop_front() {
            if !visited.insert(rid) {
                continue;
            }
            out.push((rid, depth));
            if max_depth.is_some_and(|m| depth >= m) {
                continue;
            }
            if let Some(children) = children_by_parent.get(&Some(rid)) {
                for &(cid, _) in children {
                    queue.push_back((cid, depth + 1));
                }
            }
        }
        Ok(out)
    }

    async fn restore_rows(
        &self,
        schema: &TableSchema,
        rows: &[RowData],
        reparented_children: &[(RowId, Option<RowId>, Option<RowId>)],
    ) -> Result<Vec<RowData>> {
        let mut st = self.write_state();
        let mut staged = st.clone();
        let mut audit = self.default_audit.clone();
        audit.batch_id = Some(staged.alloc_batch_id(audit.batch_id.as_deref()));

        let restored = restore_rows_inner(&mut staged, &schema.name, rows, reparented_children, &audit)?;
        *st = staged;
        Ok(restored)
    }

    async fn batch_write_rows(
        &self,
        table_name: &str,
        ops: &[BatchRowOp],
        audit_override: Option<&AuditContext>,
    ) -> Result<BatchWriteResult> {
        validate_batch_ops_structure(ops)?;
        validate_table_name(table_name)?;

        let mut st = self.write_state();
        if !st.tables.contains_key(table_name) {
            return Err(CoreError::UnknownTable(table_name.to_string()));
        }

        // Clone-stage -> validate & apply -> atomic swap for all-or-nothing rollback.
        let mut staged = st.clone();
        let mut audit = audit_override
            .cloned()
            .unwrap_or_else(|| self.default_audit.clone());
        if audit.detail.is_none() {
            audit.detail = Some("batch_write_rows".to_string());
        }
        let batch_id = staged.alloc_batch_id(audit.batch_id.as_deref());
        audit.batch_id = Some(batch_id.clone());

        let mut ref_map: BTreeMap<String, RowId> = BTreeMap::new();
        let mut results = Vec::with_capacity(ops.len());

        for (op_index, op) in ops.iter().enumerate() {
            let schema = staged
                .tables
                .get(table_name)
                .ok_or_else(|| CoreError::UnknownTable(table_name.to_string()))?
                .schema
                .clone();

            match op {
                BatchRowOp::Create {
                    client_ref,
                    parent_id,
                    parent_ref,
                    sort_order,
                    values,
                } => {
                    let resolved_parent = match (parent_id, parent_ref) {
                        (Some(pid), None) => {
                            if !staged.tables[table_name].rows.contains_key(pid) {
                                return Err(CoreError::ConstraintViolation(format!(
                                    "batch op #{op_index}: parent_id {pid} does not exist in table `{table_name}`"
                                )));
                            }
                            Some(*pid)
                        }
                        (None, Some(pref)) => {
                            let pid = *ref_map.get(pref.trim()).ok_or_else(|| {
                                CoreError::ConstraintViolation(format!(
                                    "batch op #{op_index}: unknown parent_ref `{pref}`"
                                ))
                            })?;
                            Some(pid)
                        }
                        (None, None) => None,
                        (Some(_), Some(_)) => unreachable!("validated by validate_batch_ops_structure"),
                    };
                    let typed = parse_json_values_strict(&schema, values)
                        .map_err(|e| prefix_batch_err(op_index, e))?;
                    let order = sort_order
                        .unwrap_or_else(|| staged.next_sort_order(table_name, resolved_parent));
                    let row = create_row_inner(
                        &mut staged,
                        table_name,
                        &typed,
                        resolved_parent,
                        order,
                        &audit,
                        true,
                    )
                    .map_err(|e| prefix_batch_err(op_index, e))?;

                    let trimmed_ref = client_ref.as_deref().map(|r| r.trim().to_string());
                    if let Some(ref key) = trimmed_ref {
                        ref_map.insert(key.clone(), row.id);
                    }
                    results.push(BatchOpResult {
                        op_index,
                        op: "create".to_string(),
                        client_ref: trimmed_ref,
                        row_id: Some(row.id),
                        row_version: Some(row.row_version),
                        deleted_count: None,
                    });
                }
                BatchRowOp::Update {
                    id,
                    client_ref,
                    expected_row_version,
                    patch,
                } => {
                    let row_id =
                        resolve_batch_target_id(op_index, *id, client_ref.as_deref(), &ref_map)?;
                    let typed = parse_json_values_strict(&schema, patch)
                        .map_err(|e| prefix_batch_err(op_index, e))?;
                    let row = if typed.is_empty() {
                        staged.tables[table_name]
                            .rows
                            .get(&row_id)
                            .cloned()
                            .ok_or_else(|| {
                                CoreError::ConstraintViolation(format!(
                                    "batch op #{op_index}: row {row_id} not found in table `{table_name}`"
                                ))
                            })?
                    } else {
                        let ver = match expected_row_version {
                            Some(v) => Some(*v),
                            None => Some(
                                staged.tables[table_name]
                                    .rows
                                    .get(&row_id)
                                    .ok_or_else(|| {
                                        CoreError::ConstraintViolation(format!(
                                            "batch op #{op_index}: row {row_id} not found in table `{table_name}`"
                                        ))
                                    })?
                                    .row_version,
                            ),
                        };
                        update_row_inner(&mut staged, table_name, row_id, &typed, ver, &audit)
                            .map_err(|e| prefix_batch_err(op_index, e))?
                    };
                    results.push(BatchOpResult {
                        op_index,
                        op: "update".to_string(),
                        client_ref: client_ref.as_deref().map(|r| r.trim().to_string()),
                        row_id: Some(row.id),
                        row_version: Some(row.row_version),
                        deleted_count: None,
                    });
                }
                BatchRowOp::Delete { id, child_policy } => {
                    let deleted =
                        delete_row_inner(&mut staged, table_name, *id, *child_policy, &audit)
                            .map_err(|e| prefix_batch_err(op_index, e))?;
                    results.push(BatchOpResult {
                        op_index,
                        op: "delete".to_string(),
                        client_ref: None,
                        row_id: Some(*id),
                        row_version: None,
                        deleted_count: Some(deleted),
                    });
                }
                BatchRowOp::MoveNode {
                    id,
                    client_ref,
                    new_parent_id,
                    new_parent_ref,
                    new_sort_order,
                } => {
                    let row_id =
                        resolve_batch_target_id(op_index, *id, client_ref.as_deref(), &ref_map)?;
                    let resolved_parent = match (new_parent_id, new_parent_ref) {
                        (Some(pid), None) => {
                            if !staged.tables[table_name].rows.contains_key(pid) {
                                return Err(CoreError::ConstraintViolation(format!(
                                    "batch op #{op_index}: new_parent_id {pid} does not exist in table `{table_name}`"
                                )));
                            }
                            Some(*pid)
                        }
                        (None, Some(pref)) => {
                            let pid = *ref_map.get(pref.trim()).ok_or_else(|| {
                                CoreError::ConstraintViolation(format!(
                                    "batch op #{op_index}: unknown new_parent_ref `{pref}`"
                                ))
                            })?;
                            Some(pid)
                        }
                        (None, None) => None,
                        (Some(_), Some(_)) => unreachable!("validated by validate_batch_ops_structure"),
                    };
                    let order = new_sort_order
                        .unwrap_or_else(|| staged.next_sort_order(table_name, resolved_parent));
                    let row = move_node_inner(
                        &mut staged,
                        table_name,
                        row_id,
                        resolved_parent,
                        order,
                        &[],
                        &audit,
                    )
                    .map_err(|e| prefix_batch_err(op_index, e))?;
                    results.push(BatchOpResult {
                        op_index,
                        op: "move_node".to_string(),
                        client_ref: client_ref.as_deref().map(|r| r.trim().to_string()),
                        row_id: Some(row.id),
                        row_version: Some(row.row_version),
                        deleted_count: None,
                    });
                }
                BatchRowOp::AdjustNumeric {
                    id,
                    client_ref,
                    column,
                    delta,
                    min_value,
                    max_value,
                } => {
                    let row_id =
                        resolve_batch_target_id(op_index, *id, client_ref.as_deref(), &ref_map)?;
                    let row = adjust_numeric_inner(
                        &mut staged,
                        table_name,
                        row_id,
                        column,
                        *delta,
                        *min_value,
                        *max_value,
                        &audit,
                    )
                    .map_err(|e| prefix_batch_err(op_index, e))?;
                    results.push(BatchOpResult {
                        op_index,
                        op: "adjust_numeric".to_string(),
                        client_ref: client_ref.as_deref().map(|r| r.trim().to_string()),
                        row_id: Some(row.id),
                        row_version: Some(row.row_version),
                        deleted_count: None,
                    });
                }
            }
        }

        *st = staged;
        Ok(BatchWriteResult {
            table: table_name.to_string(),
            batch_id,
            applied_count: results.len(),
            ref_map,
            results,
            trigger_warnings: Vec::new(),
        })
    }

    async fn import_rows_atomic(
        &self,
        schema: &TableSchema,
        plan: &ImportCommitPlan,
        audit_override: Option<&AuditContext>,
    ) -> Result<ImportCommitResult> {
        if plan.rows.is_empty() {
            return Err(CoreError::InvalidValue {
                column: "rows".to_string(),
                expected: format!("1..={MAX_IMPORT_ROWS} rows"),
                detail: "import plan contains no rows".to_string(),
            });
        }
        if plan.rows.len() > MAX_IMPORT_ROWS {
            return Err(CoreError::InvalidValue {
                column: "rows".to_string(),
                expected: format!("at most {MAX_IMPORT_ROWS} rows"),
                detail: format!("import plan has {} rows", plan.rows.len()),
            });
        }

        let mut st = self.write_state();
        if !st.tables.contains_key(&schema.name) {
            return Err(CoreError::UnknownTable(schema.name.clone()));
        }

        let mut staged = st.clone();
        let mut audit = audit_override
            .cloned()
            .unwrap_or_else(|| self.default_audit.clone());
        let batch_id = staged.alloc_batch_id(audit.batch_id.as_deref());
        audit.batch_id = Some(batch_id.clone());

        let mut source_key_to_id: HashMap<String, RowId> = HashMap::new();
        let mut inserted_rows = Vec::with_capacity(plan.rows.len());

        for planned in &plan.rows {
            let parent_id = if plan.restore_hierarchy {
                match planned.parent_source_key.as_deref() {
                    Some(pk) => Some(*source_key_to_id.get(pk).ok_or_else(|| {
                        CoreError::ConstraintViolation(format!(
                            "import line {}: unresolved parent source key `{pk}`",
                            planned.source_line
                        ))
                    })?),
                    None => None,
                }
            } else {
                None
            };
            let sort_order = staged.next_sort_order(&schema.name, parent_id);
            let row = create_row_inner(
                &mut staged,
                &schema.name,
                &planned.values,
                parent_id,
                sort_order,
                &audit,
                true,
            )?;
            if let Some(ref key) = planned.source_key {
                source_key_to_id.insert(key.clone(), row.id);
            }
            inserted_rows.push(row);
        }

        *st = staged;
        Ok(ImportCommitResult {
            table: schema.name.clone(),
            batch_id,
            inserted_count: inserted_rows.len(),
            inserted_rows,
            trigger_warnings: Vec::new(),
        })
    }

    async fn delete_rows_by_ids(
        &self,
        schema: &TableSchema,
        root_ids: &[RowId],
        policy: ChildDeletePolicy,
        audit_override: Option<&AuditContext>,
    ) -> Result<u64> {
        if root_ids.is_empty() {
            return Ok(0);
        }
        let mut st = self.write_state();
        let mut staged = st.clone();
        let mut audit = audit_override
            .cloned()
            .unwrap_or_else(|| self.default_audit.clone());
        audit.batch_id = Some(staged.alloc_batch_id(audit.batch_id.as_deref()));

        let mut total = 0u64;
        for &rid in root_ids {
            total += delete_row_inner(&mut staged, &schema.name, rid, policy, &audit)?;
        }
        *st = staged;
        Ok(total)
    }

    async fn paste_rows_atomic(
        &self,
        schema: &TableSchema,
        plan: &PasteCommitPlan,
        audit_override: Option<&AuditContext>,
    ) -> Result<PasteCommitResult> {
        let total_rows = plan.updates.len() + plan.inserts.len();
        if total_rows == 0 {
            return Err(CoreError::InvalidValue {
                column: "rows".to_string(),
                expected: format!("1..={MAX_PASTE_ROWS} rows"),
                detail: "paste plan contains no updates or inserts".to_string(),
            });
        }
        if total_rows > MAX_PASTE_ROWS {
            return Err(CoreError::InvalidValue {
                column: "rows".to_string(),
                expected: format!("at most {MAX_PASTE_ROWS} rows"),
                detail: format!("paste plan has {total_rows} rows"),
            });
        }

        let mut st = self.write_state();
        if !st.tables.contains_key(&schema.name) {
            return Err(CoreError::UnknownTable(schema.name.clone()));
        }

        let mut staged = st.clone();
        let mut audit = audit_override
            .cloned()
            .unwrap_or_else(|| self.default_audit.clone());
        let batch_id = staged.alloc_batch_id(audit.batch_id.as_deref());
        audit.batch_id = Some(batch_id.clone());

        let mut updated_rows = Vec::with_capacity(plan.updates.len());
        for upd in &plan.updates {
            if upd.patch.is_empty() {
                continue;
            }
            let row = update_row_inner(
                &mut staged,
                &schema.name,
                upd.row_id,
                &upd.patch,
                Some(upd.expected_row_version),
                &audit,
            )?;
            updated_rows.push(row);
        }

        let mut inserted_rows = Vec::with_capacity(plan.inserts.len());
        for ins in &plan.inserts {
            let sort_order = staged.next_sort_order(&schema.name, None);
            let row = create_row_inner(
                &mut staged,
                &schema.name,
                &ins.values,
                None,
                sort_order,
                &audit,
                true,
            )?;
            inserted_rows.push(row);
        }

        *st = staged;
        Ok(PasteCommitResult {
            table: schema.name.clone(),
            batch_id,
            updated_rows,
            inserted_rows,
            trigger_warnings: Vec::new(),
        })
    }

    async fn apply_paste_undo_redo_atomic(
        &self,
        schema: &TableSchema,
        updates: &[(RowId, BTreeMap<String, CellValue>)],
        delete_ids: &[RowId],
        restore_rows: &[RowData],
        audit_override: Option<&AuditContext>,
    ) -> Result<PasteUndoRedoResult> {
        let mut st = self.write_state();
        if !st.tables.contains_key(&schema.name) {
            return Err(CoreError::UnknownTable(schema.name.clone()));
        }

        let mut staged = st.clone();
        let mut audit = audit_override
            .cloned()
            .unwrap_or_else(|| self.default_audit.clone());
        audit.batch_id = Some(staged.alloc_batch_id(audit.batch_id.as_deref()));

        let mut updated_rows = Vec::with_capacity(updates.len());
        for (row_id, patch) in updates {
            if patch.is_empty() {
                continue;
            }
            if staged.tables[&schema.name].rows.contains_key(row_id) {
                let row = update_row_inner(&mut staged, &schema.name, *row_id, patch, None, &audit)?;
                updated_rows.push(row);
            }
        }

        let mut deleted_count = 0u64;
        for &rid in delete_ids {
            deleted_count +=
                delete_row_inner(&mut staged, &schema.name, rid, ChildDeletePolicy::Cascade, &audit)?;
        }

        let restored_rows = restore_rows_inner(&mut staged, &schema.name, restore_rows, &[], &audit)?;

        *st = staged;
        Ok(PasteUndoRedoResult {
            updated_rows,
            restored_rows,
            deleted_count,
        })
    }

    async fn list_views(&self, table_name: &str) -> Result<Vec<ViewDef>> {
        validate_table_name(table_name)?;
        let mut st = self.write_state();
        let next_vid = st.next_view_id;
        let tbl = st
            .tables
            .get_mut(table_name)
            .ok_or_else(|| CoreError::UnknownTable(table_name.to_string()))?;

        if tbl.views.is_empty() {
            let default_type = if tbl.schema.tree_enabled {
                ViewType::TreeGrid
            } else {
                ViewType::Grid
            };
            tbl.views.push(ViewDef {
                id: next_vid,
                table_id: tbl.schema.id,
                name: "Default".to_string(),
                view_type: default_type,
                config: ViewConfig::default(),
                position: 0,
            });
            let views = tbl.views.clone();
            st.next_view_id += 1;
            return Ok(views);
        }

        let mut views = tbl.views.clone();
        views.sort_by_key(|v| (v.position, v.id));
        Ok(views)
    }

    async fn get_view(&self, view_id: i64) -> Result<ViewDef> {
        let st = self.read_state();
        for tbl in st.tables.values() {
            if let Some(v) = tbl.views.iter().find(|v| v.id == view_id) {
                return Ok(v.clone());
            }
        }
        Err(CoreError::ConstraintViolation(format!(
            "view {view_id} not found"
        )))
    }

    async fn create_view(
        &self,
        table_name: &str,
        name: &str,
        view_type: ViewType,
        config: &ViewConfig,
    ) -> Result<ViewDef> {
        validate_table_name(table_name)?;
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(CoreError::InvalidValue {
                column: "name".to_string(),
                expected: "non-empty string".to_string(),
                detail: "view name cannot be empty".to_string(),
            });
        }
        let mut st = self.write_state();
        let vid = st.next_view_id;
        let tbl = st
            .tables
            .get_mut(table_name)
            .ok_or_else(|| CoreError::UnknownTable(table_name.to_string()))?;
        if tbl.views.iter().any(|v| v.name == trimmed) {
            return Err(CoreError::ConstraintViolation(format!(
                "view `{trimmed}` already exists on table `{table_name}`"
            )));
        }
        let next_pos = tbl.views.iter().map(|v| v.position).max().unwrap_or(-1) + 1;
        let view = ViewDef {
            id: vid,
            table_id: tbl.schema.id,
            name: trimmed.to_string(),
            view_type,
            config: config.clone(),
            position: next_pos,
        };
        tbl.views.push(view.clone());
        st.next_view_id += 1;
        Ok(view)
    }

    async fn update_view(
        &self,
        view_id: i64,
        name: Option<&str>,
        view_type: Option<ViewType>,
        config: Option<&ViewConfig>,
    ) -> Result<ViewDef> {
        let mut st = self.write_state();
        for tbl in st.tables.values_mut() {
            if let Some(pos) = tbl.views.iter().position(|v| v.id == view_id) {
                let next_name = match name {
                    Some(n) => {
                        let t = n.trim();
                        if t.is_empty() {
                            return Err(CoreError::InvalidValue {
                                column: "name".to_string(),
                                expected: "non-empty string".to_string(),
                                detail: "view name cannot be empty".to_string(),
                            });
                        }
                        if tbl
                            .views
                            .iter()
                            .enumerate()
                            .any(|(i, v)| i != pos && v.name == t)
                        {
                            return Err(CoreError::ConstraintViolation(format!(
                                "view `{t}` already exists"
                            )));
                        }
                        t.to_string()
                    }
                    None => tbl.views[pos].name.clone(),
                };
                let existing_extra = tbl.views[pos].config.extra.clone();
                if let Some(incoming) = config {
                    let mut merged = incoming.clone();
                    for (k, v) in existing_extra {
                        merged.extra.entry(k).or_insert(v);
                    }
                    tbl.views[pos].config = merged;
                }
                tbl.views[pos].name = next_name;
                if let Some(vt) = view_type {
                    tbl.views[pos].view_type = vt;
                }
                return Ok(tbl.views[pos].clone());
            }
        }
        Err(CoreError::ConstraintViolation(format!(
            "view {view_id} not found"
        )))
    }

    async fn delete_view(&self, view_id: i64) -> Result<()> {
        let mut st = self.write_state();
        for tbl in st.tables.values_mut() {
            if let Some(pos) = tbl.views.iter().position(|v| v.id == view_id) {
                if tbl.views.len() <= 1 {
                    return Err(CoreError::ConstraintViolation(
                        "cannot delete the last remaining view of a table".to_string(),
                    ));
                }
                tbl.views.remove(pos);
                return Ok(());
            }
        }
        Err(CoreError::ConstraintViolation(format!(
            "view {view_id} not found"
        )))
    }

    async fn reorder_views(&self, table_name: &str, view_ids: &[i64]) -> Result<Vec<ViewDef>> {
        validate_table_name(table_name)?;
        let mut st = self.write_state();
        let tbl = st
            .tables
            .get_mut(table_name)
            .ok_or_else(|| CoreError::UnknownTable(table_name.to_string()))?;
        let existing_ids: Vec<i64> = tbl.views.iter().map(|v| v.id).collect();
        crate::store::validate_view_reorder_ids(table_name, &existing_ids, view_ids)?;

        let pos_by_id: HashMap<i64, i32> = view_ids
            .iter()
            .enumerate()
            .map(|(pos, &vid)| {
                let pos_i32 = i32::try_from(pos).map_err(|_| {
                    CoreError::ConstraintViolation("view position overflow".to_string())
                })?;
                Ok((vid, pos_i32))
            })
            .collect::<Result<_>>()?;

        for v in &mut tbl.views {
            if let Some(&pos) = pos_by_id.get(&v.id) {
                v.position = pos;
            }
        }
        tbl.views.sort_by_key(|v| (v.position, v.id));
        Ok(tbl.views.clone())
    }

    async fn save_page_layout(
        &self,
        name: &str,
        dock_state_json: &serde_json::Value,
    ) -> Result<PageLayout> {
        let mut st = self.write_state();
        let now = Utc::now();
        if let Some(existing) = st.pages.get_mut(name) {
            existing.dock_state_json = dock_state_json.clone();
            existing.updated_at = now;
            return Ok(existing.clone());
        }
        let id = st.next_page_id;
        st.next_page_id += 1;
        let layout = PageLayout {
            id,
            name: name.to_string(),
            dock_state_json: dock_state_json.clone(),
            updated_at: now,
        };
        st.pages.insert(name.to_string(), layout.clone());
        Ok(layout)
    }

    async fn load_page_layout(&self, name: &str) -> Result<Option<PageLayout>> {
        let st = self.read_state();
        Ok(st.pages.get(name).cloned())
    }

    async fn list_widget_links(&self, page_id: i64) -> Result<Vec<WidgetLink>> {
        let st = self.read_state();
        Ok(st.widget_links.get(&page_id).cloned().unwrap_or_default())
    }

    async fn replace_widget_links(
        &self,
        page_id: i64,
        links: &[WidgetLink],
    ) -> Result<Vec<WidgetLink>> {
        let mut st = self.write_state();
        let mut saved = Vec::with_capacity(links.len());
        for link in links {
            let id = st.next_widget_link_id;
            st.next_widget_link_id += 1;
            saved.push(WidgetLink {
                id,
                page_id,
                source_widget_id: link.source_widget_id.clone(),
                target_widget_id: link.target_widget_id.clone(),
                link_kind: link.link_kind.clone(),
                target_column_name: link.target_column_name.clone(),
            });
        }
        st.widget_links.insert(page_id, saved.clone());
        Ok(saved)
    }

    async fn list_row_history(
        &self,
        table_name: &str,
        row_id: RowId,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<RowAuditEntry>> {
        validate_table_name(table_name)?;
        let capped = limit.clamp(1, 200);
        let st = self.read_state();
        Ok(st
            .audit_log
            .iter()
            .rev()
            .filter(|e| e.table_name == table_name && e.row_id == row_id)
            .skip(offset)
            .take(capped)
            .cloned()
            .collect())
    }

    async fn list_table_recent_audit(
        &self,
        table_name: &str,
        actor_filter: Option<ActorSource>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<RowAuditEntry>> {
        validate_table_name(table_name)?;
        let capped = limit.clamp(1, 200);
        let st = self.read_state();
        Ok(st
            .audit_log
            .iter()
            .rev()
            .filter(|e| {
                e.table_name == table_name
                    && actor_filter.is_none_or(|actor| e.actor_source == actor)
            })
            .skip(offset)
            .take(capped)
            .cloned()
            .collect())
    }

    async fn get_audit_entry(&self, audit_id: i64) -> Result<Option<RowAuditEntry>> {
        let st = self.read_state();
        Ok(st.audit_log.iter().find(|e| e.id == audit_id).cloned())
    }

    async fn rollback_row_to_audit(
        &self,
        audit_id: i64,
        detail: Option<&str>,
    ) -> Result<RollbackResult> {
        let mut st = self.write_state();
        let entry = st
            .audit_log
            .iter()
            .find(|e| e.id == audit_id)
            .cloned()
            .ok_or_else(|| {
                CoreError::ConstraintViolation(format!("audit entry {audit_id} not found"))
            })?;
        if entry.op == crate::store::AUDIT_OP_TRIGGER_WARNING {
            return Err(CoreError::ConstraintViolation(
                "trigger_warning audit entries are informational and cannot be rolled back"
                    .to_string(),
            ));
        }

        let schema = st
            .tables
            .get(&entry.table_name)
            .ok_or_else(|| CoreError::UnknownTable(entry.table_name.clone()))?
            .schema
            .clone();

        let mut audit_ctx = AuditContext::rollback(
            detail
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| format!("rollback:audit#{audit_id}")),
        );
        audit_ctx.batch_id = Some(st.alloc_batch_id(None));

        // Case A: Reverting an insertion (no `before_data`).
        let Some(before_map) = entry.before_data.as_ref() else {
            let exists = st.tables[&entry.table_name].rows.contains_key(&entry.row_id);
            if !exists {
                return Ok(RollbackResult {
                    audit_id,
                    table_name: entry.table_name,
                    row_id: entry.row_id,
                    action: "noop_already_deleted".to_string(),
                    restored_row: None,
                    deleted_row_id: None,
                    skipped_columns: Vec::new(),
                    parent_reset_to_root: false,
                });
            }
            let _ = delete_row_inner(
                &mut st,
                &entry.table_name,
                entry.row_id,
                ChildDeletePolicy::Reparent,
                &audit_ctx,
            )?;
            return Ok(RollbackResult {
                audit_id,
                table_name: entry.table_name,
                row_id: entry.row_id,
                action: "deleted_inserted_row".to_string(),
                restored_row: None,
                deleted_row_id: Some(entry.row_id),
                skipped_columns: Vec::new(),
                parent_reset_to_root: false,
            });
        };

        // Case B: Reverting an update, delete, or prior rollback using `before_data`.
        let (mut parent_id, sort_order, typed_values, skipped_columns) =
            extract_audit_row_values(&schema, before_map);

        let existing_row = st.tables[&entry.table_name]
            .rows
            .get(&entry.row_id)
            .cloned();
        let mut parent_reset_to_root = false;

        if let Some(pid) = parent_id {
            let parent_exists = st.tables[&entry.table_name].rows.contains_key(&pid);
            let would_cycle = if !parent_exists {
                false
            } else if existing_row.is_some() {
                would_create_cycle(&st.tables[&entry.table_name].rows, entry.row_id, pid)
            } else {
                pid == entry.row_id
            };
            if !parent_exists || would_cycle {
                parent_id = None;
                parent_reset_to_root = true;
            }
        }

        let now = Utc::now();
        let (restored_row, action) = if let Some(before_existing) = existing_row {
            let tbl = st.tables.get_mut(&entry.table_name).unwrap();
            let row = tbl.rows.get_mut(&entry.row_id).unwrap();
            row.parent_id = parent_id;
            row.sort_order = sort_order;
            for (col_name, val) in typed_values {
                if let Some(col) = schema.column_by_name(&col_name)
                    && !col.is_virtual()
                {
                    row.values.insert(col.name.clone(), val);
                }
            }
            row.row_version += 1;
            row.updated_at = now;
            row.sync_system_timestamps(&schema);
            let updated = row.clone();
            st.record_audit(
                &entry.table_name,
                "rollback",
                &audit_ctx,
                Some(&before_existing),
                Some(&updated),
            );
            (updated, "restored_values".to_string())
        } else {
            let mut values = BTreeMap::new();
            for col in &schema.columns {
                if col.is_virtual() {
                    continue;
                }
                if let Some(val) = typed_values.get(&col.name) {
                    values.insert(col.name.clone(), val.clone());
                }
            }
            let mut row = RowData {
                id: entry.row_id,
                parent_id,
                sort_order,
                row_version: 1,
                values,
                created_at: now,
                updated_at: now,
            };
            row.sync_system_timestamps(&schema);
            let tbl = st.tables.get_mut(&entry.table_name).unwrap();
            tbl.rows.insert(row.id, row.clone());
            if row.id >= tbl.next_row_id {
                tbl.next_row_id = row.id + 1;
            }
            st.record_audit(&entry.table_name, "rollback", &audit_ctx, None, Some(&row));
            (row, "recreated_row".to_string())
        };

        Ok(RollbackResult {
            audit_id,
            table_name: entry.table_name,
            row_id: entry.row_id,
            action,
            restored_row: Some(restored_row),
            deleted_row_id: None,
            skipped_columns,
            parent_reset_to_root,
        })
    }

    async fn record_trigger_warnings_audit(
        &self,
        table_name: &str,
        row_id: RowId,
        warnings: &[crate::formula::TriggerWarning],
        audit_override: Option<&AuditContext>,
    ) -> Result<()> {
        if warnings.is_empty() {
            return Ok(());
        }
        let ctx = audit_override.unwrap_or(&self.default_audit);
        let (actor_detail, after_map, changed_fields) =
            crate::store::build_trigger_warning_audit_payload(warnings, ctx);
        let mut st = self.write_state();
        let id = st.next_audit_id;
        st.next_audit_id += 1;
        st.audit_log.push(RowAuditEntry {
            id,
            table_name: table_name.to_string(),
            row_id,
            op: crate::store::AUDIT_OP_TRIGGER_WARNING.to_string(),
            actor_source: ctx.source,
            actor_detail,
            batch_id: ctx.batch_id.clone().filter(|s| !s.is_empty()),
            row_version: None,
            before_data: None,
            after_data: Some(after_map),
            changed_fields,
            created_at: Utc::now(),
        });
        Ok(())
    }

    async fn seed_sample_tables(&self) -> Result<Vec<String>> {
        let mut st = self.write_state();
        seed_sample_tables_inner(&mut st, &self.default_audit)
    }

    async fn seed_stress_table(&self, table_name: &str, total_rows: usize) -> Result<usize> {
        validate_table_name(table_name)?;
        let mut st = self.write_state();
        if st.tables.contains_key(table_name) {
            return Ok(0);
        }
        let def = stress_inventory_table_def(table_name, total_rows);
        let schema = create_table_inner(&mut st, &def)?;
        let snap = build_stress_test_snapshot(total_rows);
        let tbl = st.tables.get_mut(table_name).unwrap();
        let mut max_id = 0i64;
        for mut row in snap.rows.into_values() {
            row.sync_system_timestamps(&schema);
            max_id = max_id.max(row.id);
            tbl.rows.insert(row.id, row);
        }
        tbl.next_row_id = max_id + 1;
        Ok(tbl.rows.len())
    }
}

// ---------------------------------------------------------------------------
// Internal State Helpers (always called under short synchronous RwLock)
// ---------------------------------------------------------------------------

fn create_table_inner(st: &mut MemState, def: &NewTableDef) -> Result<TableSchema> {
    validate_table_name(&def.name)?;
    if def.columns.is_empty() {
        return Err(CoreError::InvalidValue {
            column: "columns".to_string(),
            expected: "at least 1 column".to_string(),
            detail: "cannot create a table without columns".to_string(),
        });
    }
    if st.tables.contains_key(&def.name) {
        return Err(CoreError::ConstraintViolation(format!(
            "table `{}` already exists",
            def.name
        )));
    }
    let mut seen_cols = HashSet::new();
    for col in &def.columns {
        validate_column_name_for_type(&col.name, col.col_type)?;
        let effective_type = if col.is_formula || col.col_type == ColType::Formula {
            ColType::Formula
        } else {
            col.col_type
        };
        validate_column_options(&col.name, effective_type, &col.options)?;
        if !seen_cols.insert(&col.name) {
            return Err(CoreError::ConstraintViolation(format!(
                "duplicate column `{}` in table `{}`",
                col.name, def.name
            )));
        }
    }

    let table_id = st.next_table_id;
    st.next_table_id += 1;

    let mut columns = Vec::with_capacity(def.columns.len());
    let mut primary_col_id = None;
    for (idx, c) in def.columns.iter().enumerate() {
        let col_id = st.next_col_id;
        st.next_col_id += 1;
        let is_formula = c.is_formula || c.col_type == ColType::Formula;
        let col_type = if is_formula {
            ColType::Formula
        } else {
            c.col_type
        };
        if def.primary_column_name.as_deref() == Some(c.name.as_str()) {
            primary_col_id = Some(col_id);
        }
        columns.push(ColumnSchema {
            id: col_id,
            table_id,
            name: c.name.clone(),
            display_name: c.display_name.clone(),
            col_type,
            is_formula,
            formula_expr: c.formula_expr.clone(),
            formula_version: 1,
            options: c.options.clone(),
            width_px: if c.width_px > 0.0 { c.width_px } else { 150.0 },
            position: idx as i32,
        });
    }
    if primary_col_id.is_none() {
        primary_col_id = columns
            .iter()
            .find(|c| !c.is_virtual())
            .or_else(|| columns.first())
            .map(|c| c.id);
    }

    let schema = TableSchema {
        id: table_id,
        name: def.name.clone(),
        display_name: def.display_name.clone(),
        tree_enabled: def.tree_enabled,
        primary_col_id,
        columns,
    };

    let view_id = st.next_view_id;
    st.next_view_id += 1;
    let default_view = ViewDef {
        id: view_id,
        table_id,
        name: "Default".to_string(),
        view_type: if def.tree_enabled {
            ViewType::TreeGrid
        } else {
            ViewType::Grid
        },
        config: ViewConfig::default(),
        position: 0,
    };

    st.tables.insert(
        def.name.clone(),
        MemTable {
            schema: schema.clone(),
            rows: BTreeMap::new(),
            next_row_id: 1,
            views: vec![default_view],
        },
    );
    st.table_order.push(def.name.clone());
    Ok(schema)
}

fn add_column_inner(
    st: &mut MemState,
    table_name: &str,
    def: &NewColumnDef,
) -> Result<ColumnSchema> {
    validate_table_name(table_name)?;
    validate_column_name_for_type(&def.name, def.col_type)?;

    if def.is_formula || def.col_type == ColType::Formula {
        return Err(CoreError::InvalidValue {
            column: def.name.clone(),
            expected: "physical column type".to_string(),
            detail: "use upsert_formula_column to add or update formula columns".to_string(),
        });
    }
    validate_column_options(&def.name, def.col_type, &def.options)?;

    if !st.tables.contains_key(table_name) {
        return Err(CoreError::UnknownTable(table_name.to_string()));
    }

    if def.col_type == ColType::Reference {
        let ref_table = def
            .options
            .ref_table
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| CoreError::InvalidValue {
                column: def.name.clone(),
                expected: "options.ref_table".to_string(),
                detail: "reference columns require a target table name".to_string(),
            })?;
        validate_table_name(ref_table)?;
        if !st.tables.contains_key(ref_table) {
            return Err(CoreError::UnknownTable(ref_table.to_string()));
        }
    }

    let col_id = st.next_col_id;
    let tbl = st.tables.get_mut(table_name).unwrap();
    if tbl.schema.column_by_name(&def.name).is_some() {
        return Err(CoreError::ConstraintViolation(format!(
            "column `{}` already exists in table `{table_name}`",
            def.name
        )));
    }
    let next_pos = tbl
        .schema
        .columns
        .iter()
        .map(|c| c.position)
        .max()
        .unwrap_or(-1)
        + 1;
    let col = ColumnSchema {
        id: col_id,
        table_id: tbl.schema.id,
        name: def.name.clone(),
        display_name: def.display_name.clone(),
        col_type: def.col_type,
        is_formula: false,
        formula_expr: None,
        formula_version: 1,
        options: def.options.clone(),
        width_px: if def.width_px > 0.0 {
            def.width_px
        } else {
            150.0
        },
        position: next_pos,
    };
    tbl.schema.columns.push(col.clone());
    if col.is_system_timestamp() {
        let schema_clone = tbl.schema.clone();
        for row in tbl.rows.values_mut() {
            row.sync_system_timestamps(&schema_clone);
        }
    }
    st.next_col_id += 1;
    Ok(col)
}

fn upsert_formula_column_inner(
    st: &mut MemState,
    table_name: &str,
    col_name: &str,
    display_name: &str,
    formula_expr: &str,
    unit: Option<String>,
) -> Result<ColumnSchema> {
    validate_table_name(table_name)?;
    validate_column_name(col_name)?;

    let next_col_id = st.next_col_id;
    let tbl = st
        .tables
        .get_mut(table_name)
        .ok_or_else(|| CoreError::UnknownTable(table_name.to_string()))?;

    if let Some(existing) = tbl.schema.columns.iter_mut().find(|c| c.name == col_name) {
        if !existing.is_formula {
            return Err(CoreError::ConstraintViolation(format!(
                "column `{col_name}` in table `{table_name}` is a physical column and cannot be overwritten with a formula"
            )));
        }
        existing.display_name = display_name.to_string();
        existing.formula_expr = Some(formula_expr.to_string());
        existing.formula_version += 1;
        existing.options.unit = unit;
        return Ok(existing.clone());
    }

    let next_pos = tbl
        .schema
        .columns
        .iter()
        .map(|c| c.position)
        .max()
        .unwrap_or(-1)
        + 1;
    let col = ColumnSchema {
        id: next_col_id,
        table_id: tbl.schema.id,
        name: col_name.to_string(),
        display_name: display_name.to_string(),
        col_type: ColType::Formula,
        is_formula: true,
        formula_expr: Some(formula_expr.to_string()),
        formula_version: 1,
        options: ColumnOptions {
            unit,
            ..Default::default()
        },
        width_px: 120.0,
        position: next_pos,
    };
    tbl.schema.columns.push(col.clone());
    st.next_col_id += 1;
    Ok(col)
}

fn create_row_inner(
    st: &mut MemState,
    table_name: &str,
    values: &BTreeMap<String, CellValue>,
    parent_id: Option<RowId>,
    sort_order: f64,
    audit_ctx: &AuditContext,
    record_audit: bool,
) -> Result<RowData> {
    let tbl = st
        .tables
        .get_mut(table_name)
        .ok_or_else(|| CoreError::UnknownTable(table_name.to_string()))?;

    if let Some(pid) = parent_id
        && !tbl.rows.contains_key(&pid)
    {
        return Err(CoreError::ConstraintViolation(format!(
            "parent_id {pid} does not exist in table `{table_name}`"
        )));
    }

    let mut stored_values = BTreeMap::new();
    for (name, val) in values {
        let col = tbl
            .schema
            .column_by_name(name)
            .ok_or_else(|| CoreError::UnknownColumn {
                table: table_name.to_string(),
                column: name.clone(),
            })?;
        if col.is_formula {
            continue;
        }
        if col.is_system_timestamp() {
            return Err(CoreError::InvalidValue {
                column: col.name.clone(),
                expected: "writable column".to_string(),
                detail: "system timestamp columns are read-only".to_string(),
            });
        }
        let coerced = coerce_cell_for_column(col, val)?;
        stored_values.insert(col.name.clone(), coerced);
    }

    let now = Utc::now();
    let row_id = tbl.next_row_id;
    tbl.next_row_id += 1;
    let mut row = RowData {
        id: row_id,
        parent_id,
        sort_order,
        row_version: 1,
        values: stored_values,
        created_at: now,
        updated_at: now,
    };
    row.sync_system_timestamps(&tbl.schema);
    tbl.rows.insert(row_id, row.clone());

    if record_audit {
        st.record_audit(table_name, "insert", audit_ctx, None, Some(&row));
    }
    Ok(row)
}

fn update_row_inner(
    st: &mut MemState,
    table_name: &str,
    row_id: RowId,
    patch: &BTreeMap<String, CellValue>,
    expected_row_version: Option<i64>,
    audit_ctx: &AuditContext,
) -> Result<RowData> {
    let tbl = st
        .tables
        .get_mut(table_name)
        .ok_or_else(|| CoreError::UnknownTable(table_name.to_string()))?;

    let mut validated: Vec<(String, CellValue)> = Vec::with_capacity(patch.len());
    for (name, val) in patch {
        let col = tbl
            .schema
            .column_by_name(name)
            .ok_or_else(|| CoreError::UnknownColumn {
                table: table_name.to_string(),
                column: name.clone(),
            })?;
        if col.is_formula {
            return Err(CoreError::InvalidValue {
                column: col.name.clone(),
                expected: "writable column".to_string(),
                detail: "formula columns are read-only".to_string(),
            });
        }
        if col.is_system_timestamp() {
            return Err(CoreError::InvalidValue {
                column: col.name.clone(),
                expected: "writable column".to_string(),
                detail: "system timestamp columns are read-only".to_string(),
            });
        }
        validated.push((col.name.clone(), coerce_cell_for_column(col, val)?));
    }

    let Some(existing) = tbl.rows.get(&row_id).cloned() else {
        return Err(CoreError::ConstraintViolation(format!(
            "row {row_id} not found in `{table_name}`"
        )));
    };
    if let Some(expected_ver) = expected_row_version
        && existing.row_version != expected_ver
    {
        return Err(CoreError::VersionConflict {
            row_id,
            expected_version: expected_ver,
            current_row: Some(Box::new(existing)),
        });
    }

    let row = tbl.rows.get_mut(&row_id).unwrap();
    for (col_name, val) in validated {
        row.values.insert(col_name, val);
    }
    row.row_version += 1;
    row.updated_at = Utc::now();
    row.sync_system_timestamps(&tbl.schema);
    let updated = row.clone();

    st.record_audit(
        table_name,
        "update",
        audit_ctx,
        Some(&existing),
        Some(&updated),
    );
    Ok(updated)
}

#[allow(clippy::too_many_arguments)]
fn adjust_numeric_inner(
    st: &mut MemState,
    table_name: &str,
    row_id: RowId,
    column_name: &str,
    delta: f64,
    min_value: Option<f64>,
    max_value: Option<f64>,
    audit_ctx: &AuditContext,
) -> Result<RowData> {
    let tbl = st
        .tables
        .get_mut(table_name)
        .ok_or_else(|| CoreError::UnknownTable(table_name.to_string()))?;

    let col = tbl
        .schema
        .column_by_name(column_name)
        .ok_or_else(|| CoreError::UnknownColumn {
            table: table_name.to_string(),
            column: column_name.to_string(),
        })?
        .clone();

    if !col.col_type.is_numeric() {
        return Err(CoreError::InvalidValue {
            column: col.name.clone(),
            expected: "integer or number column".to_string(),
            detail: format!("column type is `{}`", col.col_type.as_str()),
        });
    }

    let Some(existing) = tbl.rows.get(&row_id).cloned() else {
        return Err(CoreError::ConstraintViolation(format!(
            "row {row_id} not found in `{table_name}`"
        )));
    };

    let next_val = match col.col_type {
        ColType::Integer => {
            if delta.fract() != 0.0 {
                return Err(CoreError::InvalidValue {
                    column: col.name.clone(),
                    expected: "integer delta".to_string(),
                    detail: format!("delta {delta} has fractional component"),
                });
            }
            let cur = match existing.values.get(&col.name) {
                Some(CellValue::Integer(i)) => *i,
                Some(CellValue::Number(n)) => *n as i64,
                _ => 0,
            };
            let candidate = cur + (delta as i64);
            if let Some(min) = min_value
                && candidate < min.ceil() as i64
            {
                return Err(CoreError::ConstraintViolation(format!(
                    "adjust_numeric on `{}.{}` violated min/max bounds",
                    table_name, col.name
                )));
            }
            if let Some(max) = max_value
                && candidate > max.floor() as i64
            {
                return Err(CoreError::ConstraintViolation(format!(
                    "adjust_numeric on `{}.{}` violated min/max bounds",
                    table_name, col.name
                )));
            }
            CellValue::Integer(candidate)
        }
        ColType::Number => {
            let cur = match existing.values.get(&col.name) {
                Some(CellValue::Number(n)) => *n,
                Some(CellValue::Integer(i)) => *i as f64,
                _ => 0.0,
            };
            let candidate = cur + delta;
            if let Some(min) = min_value
                && candidate < min
            {
                return Err(CoreError::ConstraintViolation(format!(
                    "adjust_numeric on `{}.{}` violated min/max bounds",
                    table_name, col.name
                )));
            }
            if let Some(max) = max_value
                && candidate > max
            {
                return Err(CoreError::ConstraintViolation(format!(
                    "adjust_numeric on `{}.{}` violated min/max bounds",
                    table_name, col.name
                )));
            }
            CellValue::Number(candidate)
        }
        _ => unreachable!(),
    };

    let row = tbl.rows.get_mut(&row_id).unwrap();
    row.values.insert(col.name, next_val);
    row.row_version += 1;
    row.updated_at = Utc::now();
    row.sync_system_timestamps(&tbl.schema);
    let updated = row.clone();

    st.record_audit(
        table_name,
        "update",
        audit_ctx,
        Some(&existing),
        Some(&updated),
    );
    Ok(updated)
}

fn would_create_cycle(rows: &BTreeMap<RowId, RowData>, row_id: RowId, target_pid: RowId) -> bool {
    if target_pid == row_id {
        return true;
    }
    let mut cur = Some(target_pid);
    let mut guard = 0usize;
    while let Some(id) = cur {
        if id == row_id {
            return true;
        }
        guard += 1;
        if guard > rows.len() + 1 {
            return true;
        }
        cur = rows.get(&id).and_then(|r| r.parent_id);
    }
    false
}

fn move_node_inner(
    st: &mut MemState,
    table_name: &str,
    row_id: RowId,
    new_parent_id: Option<RowId>,
    new_sort_order: f64,
    sibling_rebalance: &[(RowId, f64)],
    audit_ctx: &AuditContext,
) -> Result<RowData> {
    if new_parent_id == Some(row_id) {
        return Err(CoreError::CycleDetected {
            row_id,
            target_parent_id: row_id,
        });
    }

    let tbl = st
        .tables
        .get_mut(table_name)
        .ok_or_else(|| CoreError::UnknownTable(table_name.to_string()))?;

    if let Some(target_pid) = new_parent_id {
        if !tbl.rows.contains_key(&target_pid) {
            return Err(CoreError::ConstraintViolation(format!(
                "target parent_id {target_pid} not found in `{table_name}`"
            )));
        }
        if would_create_cycle(&tbl.rows, row_id, target_pid) {
            return Err(CoreError::CycleDetected {
                row_id,
                target_parent_id: target_pid,
            });
        }
    }

    let Some(existing) = tbl.rows.get(&row_id).cloned() else {
        return Err(CoreError::ConstraintViolation(format!(
            "row {row_id} not found in `{table_name}`"
        )));
    };

    let now = Utc::now();
    let mut rebalanced_audits: Vec<(RowData, RowData)> = Vec::new();
    for &(sib_id, sib_order) in sibling_rebalance {
        if let Some(sib) = tbl.rows.get_mut(&sib_id) {
            let before = sib.clone();
            sib.sort_order = sib_order;
            sib.updated_at = now;
            sib.sync_system_timestamps(&tbl.schema);
            rebalanced_audits.push((before, sib.clone()));
        }
    }

    let row = tbl.rows.get_mut(&row_id).unwrap();
    row.parent_id = new_parent_id;
    row.sort_order = new_sort_order;
    row.row_version += 1;
    row.updated_at = now;
    row.sync_system_timestamps(&tbl.schema);
    let updated = row.clone();

    for (b, a) in &rebalanced_audits {
        st.record_audit(table_name, "update", audit_ctx, Some(b), Some(a));
    }
    st.record_audit(
        table_name,
        "update",
        audit_ctx,
        Some(&existing),
        Some(&updated),
    );
    Ok(updated)
}

fn delete_row_inner(
    st: &mut MemState,
    table_name: &str,
    row_id: RowId,
    policy: ChildDeletePolicy,
    audit_ctx: &AuditContext,
) -> Result<u64> {
    let tbl = st
        .tables
        .get_mut(table_name)
        .ok_or_else(|| CoreError::UnknownTable(table_name.to_string()))?;

    let Some(target) = tbl.rows.get(&row_id).cloned() else {
        return Ok(0);
    };

    let child_ids: Vec<RowId> = tbl
        .rows
        .values()
        .filter(|r| r.parent_id == Some(row_id))
        .map(|r| r.id)
        .collect();

    match policy {
        ChildDeletePolicy::Reject => {
            if !child_ids.is_empty() {
                return Err(CoreError::HasChildren {
                    row_id,
                    child_count: child_ids.len(),
                });
            }
            let removed = tbl.rows.remove(&row_id);
            if let Some(ref r) = removed {
                st.record_audit(table_name, "delete", audit_ctx, Some(r), None);
                Ok(1)
            } else {
                Ok(0)
            }
        }
        ChildDeletePolicy::Reparent => {
            let grandparent = target.parent_id;
            let now = Utc::now();
            let mut reparent_audits = Vec::with_capacity(child_ids.len());
            for cid in child_ids {
                if let Some(child) = tbl.rows.get_mut(&cid) {
                    let before = child.clone();
                    child.parent_id = grandparent;
                    child.row_version += 1;
                    child.updated_at = now;
                    child.sync_system_timestamps(&tbl.schema);
                    reparent_audits.push((before, child.clone()));
                }
            }
            let removed = tbl.rows.remove(&row_id);
            for (b, a) in &reparent_audits {
                st.record_audit(table_name, "update", audit_ctx, Some(b), Some(a));
            }
            if let Some(ref r) = removed {
                st.record_audit(table_name, "delete", audit_ctx, Some(r), None);
                Ok(1)
            } else {
                Ok(0)
            }
        }
        ChildDeletePolicy::Cascade => {
            let mut to_delete = Vec::new();
            let mut queue = VecDeque::new();
            let mut visited = HashSet::new();
            queue.push_back(row_id);
            while let Some(id) = queue.pop_front() {
                if !visited.insert(id) {
                    continue;
                }
                to_delete.push(id);
                for r in tbl.rows.values() {
                    if r.parent_id == Some(id) {
                        queue.push_back(r.id);
                    }
                }
            }
            let mut removed_rows = Vec::with_capacity(to_delete.len());
            for id in to_delete {
                if let Some(r) = tbl.rows.remove(&id) {
                    removed_rows.push(r);
                }
            }
            for r in &removed_rows {
                st.record_audit(table_name, "delete", audit_ctx, Some(r), None);
            }
            Ok(removed_rows.len() as u64)
        }
    }
}

fn restore_rows_inner(
    st: &mut MemState,
    table_name: &str,
    rows: &[RowData],
    reparented_children: &[(RowId, Option<RowId>, Option<RowId>)],
    audit_ctx: &AuditContext,
) -> Result<Vec<RowData>> {
    let tbl = st
        .tables
        .get_mut(table_name)
        .ok_or_else(|| CoreError::UnknownTable(table_name.to_string()))?;

    let mut restored = Vec::with_capacity(rows.len());
    for row in rows {
        if tbl.rows.contains_key(&row.id) {
            continue;
        }
        let mut cloned = row.clone();
        cloned.sync_system_timestamps(&tbl.schema);
        if cloned.id >= tbl.next_row_id {
            tbl.next_row_id = cloned.id + 1;
        }
        tbl.rows.insert(cloned.id, cloned.clone());
        restored.push(cloned);
    }

    let now = Utc::now();
    let mut reparent_audits = Vec::new();
    for &(child_id, old_parent_id, _) in reparented_children {
        if let Some(child) = tbl.rows.get_mut(&child_id) {
            let before = child.clone();
            child.parent_id = old_parent_id;
            child.row_version += 1;
            child.updated_at = now;
            child.sync_system_timestamps(&tbl.schema);
            reparent_audits.push((before, child.clone()));
        }
    }

    for r in &restored {
        st.record_audit(table_name, "insert", audit_ctx, None, Some(r));
    }
    for (b, a) in &reparent_audits {
        st.record_audit(table_name, "update", audit_ctx, Some(b), Some(a));
    }
    Ok(restored)
}

fn seed_sample_tables_inner(st: &mut MemState, audit_ctx: &AuditContext) -> Result<Vec<String>> {
    let mut created = Vec::new();
    if !st.tables.contains_key("suppliers") {
        create_table_inner(st, &suppliers_table_def())?;
        insert_seed_rows_inner(st, "suppliers", sample_suppliers_rows(), audit_ctx)?;
        created.push("suppliers".to_string());
    }
    if !st.tables.contains_key("todos") {
        create_table_inner(st, &todos_table_def())?;
        insert_seed_rows_inner(st, "todos", sample_todos_rows(), audit_ctx)?;
        created.push("todos".to_string());
    }
    if !st.tables.contains_key("inventory") {
        create_table_inner(st, &inventory_table_def())?;
        insert_seed_rows_inner(st, "inventory", sample_inventory_rows(), audit_ctx)?;
        created.push("inventory".to_string());
    }
    Ok(created)
}

fn insert_seed_rows_inner(
    st: &mut MemState,
    table_name: &str,
    specs: Vec<SeedRowSpec>,
    audit_ctx: &AuditContext,
) -> Result<()> {
    let mut key_to_id: HashMap<&'static str, RowId> = HashMap::new();
    for (idx, spec) in specs.into_iter().enumerate() {
        let parent_id = spec.parent_key.and_then(|pk| key_to_id.get(pk).copied());
        let row = create_row_inner(
            st,
            table_name,
            &spec.values,
            parent_id,
            ((idx + 1) as f64) * SORT_ORDER_STEP,
            audit_ctx,
            false,
        )?;
        key_to_id.insert(spec.local_key, row.id);
    }
    Ok(())
}

pub(crate) fn coerce_cell_for_column(col: &ColumnSchema, val: &CellValue) -> Result<CellValue> {
    match (col.col_type, val) {
        (_, CellValue::Null) => Ok(CellValue::Null),
        (ColType::Text | ColType::SingleSelect, CellValue::Text(s)) => Ok(CellValue::Text(s.clone())),
        (ColType::Url, CellValue::Text(s)) => {
            match crate::model::validate_and_normalize_url(&col.name, s)? {
                Some(norm) => Ok(CellValue::Text(norm)),
                None => Ok(CellValue::Null),
            }
        }
        (ColType::Integer | ColType::Reference, CellValue::Integer(i)) => Ok(CellValue::Integer(*i)),
        (ColType::Number, CellValue::Number(n)) => Ok(CellValue::Number(*n)),
        (ColType::Number, CellValue::Integer(i)) => Ok(CellValue::Number(*i as f64)),
        (ColType::Boolean, CellValue::Boolean(b)) => Ok(CellValue::Boolean(*b)),
        (ColType::Date, CellValue::Date(d)) => Ok(CellValue::Date(*d)),
        (ColType::MultiSelect, CellValue::MultiSelect(items)) => {
            Ok(CellValue::MultiSelect(items.clone()))
        }
        (ColType::Attachment, CellValue::Attachments(items)) => {
            crate::model::validate_attachments(&col.name, items)?;
            Ok(CellValue::Attachments(items.clone()))
        }
        (ty, other) => Err(CoreError::InvalidValue {
            column: col.name.clone(),
            expected: ty.as_str().to_string(),
            detail: format!("cannot store `{other:?}` into `{}` column", ty.as_str()),
        }),
    }
}

pub(crate) fn row_to_audit_map(
    schema: &TableSchema,
    row: &RowData,
) -> serde_json::Map<String, serde_json::Value> {
    let mut map = serde_json::Map::new();
    map.insert("id".to_string(), serde_json::json!(row.id));
    map.insert("parent_id".to_string(), serde_json::json!(row.parent_id));
    map.insert("sort_order".to_string(), serde_json::json!(row.sort_order));
    for col in &schema.columns {
        if col.is_virtual() {
            continue;
        }
        let val = row
            .values
            .get(&col.name)
            .map(CellValue::to_plain_json)
            .unwrap_or(serde_json::Value::Null);
        map.insert(col.name.clone(), val);
    }
    map
}

pub(crate) fn extract_audit_row_values(
    schema: &TableSchema,
    snapshot_map: &serde_json::Map<String, serde_json::Value>,
) -> (Option<RowId>, f64, BTreeMap<String, CellValue>, Vec<String>) {
    let parent_id = snapshot_map.get("parent_id").and_then(|v| v.as_i64());
    let sort_order = snapshot_map
        .get("sort_order")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);

    let mut typed = BTreeMap::new();
    let mut skipped = Vec::new();

    for (key, raw_val) in snapshot_map {
        if matches!(
            key.as_str(),
            "id" | "parent_id" | "sort_order" | "row_version" | "created_at" | "updated_at"
        ) {
            continue;
        }
        let Some(col) = schema.column_by_name(key) else {
            skipped.push(key.clone());
            continue;
        };
        if col.is_virtual() {
            continue;
        }
        let mut lenient_col = col.clone();
        if matches!(col.col_type, ColType::SingleSelect | ColType::MultiSelect) {
            lenient_col.options.choices.clear();
        }
        match CellValue::from_json_for_column(&lenient_col, raw_val) {
            Ok(cell) => {
                typed.insert(col.name.clone(), cell);
            }
            Err(_) => {
                skipped.push(key.clone());
            }
        }
    }

    skipped.sort();
    (parent_id, sort_order, typed, skipped)
}

pub(crate) fn parse_json_values_strict(
    schema: &TableSchema,
    raw: &serde_json::Map<String, serde_json::Value>,
) -> Result<BTreeMap<String, CellValue>> {
    let mut typed = BTreeMap::new();
    for (col_name, val) in raw {
        let col = schema
            .column_by_name(col_name)
            .ok_or_else(|| CoreError::UnknownColumn {
                table: schema.name.clone(),
                column: col_name.clone(),
            })?;
        let parsed = CellValue::from_json_for_column(col, val)?;
        typed.insert(col.name.clone(), parsed);
    }
    Ok(typed)
}

pub(crate) fn resolve_batch_target_id(
    op_index: usize,
    id: Option<RowId>,
    client_ref: Option<&str>,
    ref_map: &BTreeMap<String, RowId>,
) -> Result<RowId> {
    match (id, client_ref) {
        (Some(rid), None) => Ok(rid),
        (None, Some(cref)) => ref_map.get(cref.trim()).copied().ok_or_else(|| {
            CoreError::ConstraintViolation(format!(
                "batch op #{op_index}: unknown client_ref `{cref}`"
            ))
        }),
        _ => unreachable!("validated by validate_batch_ops_structure"),
    }
}

pub(crate) fn prefix_batch_err(op_index: usize, err: CoreError) -> CoreError {
    match err {
        CoreError::VersionConflict { .. }
        | CoreError::CycleDetected { .. }
        | CoreError::HasChildren { .. }
        | CoreError::UnknownColumn { .. }
        | CoreError::UnknownTable(_) => err,
        other => CoreError::ConstraintViolation(format!("batch op #{op_index}: {other}")),
    }
}
