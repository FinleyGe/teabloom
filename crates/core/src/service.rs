use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};
use crate::formula::{
    EvaluateFilterFormulaResult, FormulaClock, FormulaEngine, RefTableIndex, TriggerPlan,
    TriggerWarning,
};
use crate::import_export::{
    DataFileFormat, ImportCommitPlan, ImportCommitResult, PasteCommitPlan, PasteCommitResult,
    PasteUndoRedoResult,
};
use crate::model::{
    ActorSource, AuditContext, BatchRowOp, BatchWriteResult, CellValue, ChildDeletePolicy, ColType,
    ColumnOptions, ColumnSchema, ColumnUpdatePatch, GetTreeOptions, NewColumnDef, NewTableDef,
    PageLayout, QueryRowsOptions, RollbackResult, RowAuditEntry, RowData, RowId, RowWriteResult,
    SortSpec, TableSchema, TableSummary, ViewConfig, ViewDef, ViewType, WidgetLink,
    supports_trigger_formula, validate_column_options,
};
use crate::protocol::{
    EvaluateFilterFormulaRequest, PreviewDefaultFormulaRequest, PreviewTriggerFormulaRequest,
};
use crate::store::{ChangeReceiver, MaybeSendSync, StoreKind, WorkspaceStore};
use crate::tree::{SortOrderPlan, TableSnapshot};

/// Shared core service combining a [`WorkspaceStore`] backend and [`FormulaEngine`] so desktop UI
/// and MCP Server produce identical schema validation, tree semantics, and QuickJS formula results.
#[derive(Clone)]
pub struct CoreService {
    store: Arc<dyn WorkspaceStore>,
    formula: FormulaEngine,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvaluatedRow {
    pub id: RowId,
    pub parent_id: Option<RowId>,
    pub sort_order: f64,
    pub row_version: i64,
    pub values: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryRowsResult {
    pub table: String,
    pub total_matched: usize,
    pub offset: usize,
    pub limit: usize,
    pub rows: Vec<EvaluatedRow>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TreeNodeResult {
    pub id: RowId,
    pub parent_id: Option<RowId>,
    pub depth: u32,
    pub sort_order: f64,
    pub row_version: i64,
    pub values: BTreeMap<String, serde_json::Value>,
    pub children: Vec<TreeNodeResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpsertFormulaResult {
    pub column: ColumnSchema,
    pub sample_preview: Vec<(RowId, serde_json::Value)>,
}

/// Result of [`CoreService::load_evaluated_snapshot_with_cache`], including any newly fetched
/// reference-table snapshots so callers can populate their local in-memory and disk caches.
pub struct LoadedSnapshotWithRefs {
    pub snapshot: TableSnapshot,
    pub ref_index: RefTableIndex,
    pub ref_schemas: HashMap<String, TableSchema>,
    pub fetched_ref_snapshots: HashMap<String, TableSnapshot>,
}

/// Extension command boundary for built-in commands, shortcuts, and future V0.3 plugins.
#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
pub trait CommandHandler: MaybeSendSync {
    fn id(&self) -> &'static str;
    async fn execute(
        &self,
        input: serde_json::Value,
        core: Arc<CoreService>,
    ) -> Result<serde_json::Value>;
}

impl CoreService {
    pub fn new(store: Arc<dyn WorkspaceStore>, formula: FormulaEngine) -> Self {
        Self { store, formula }
    }

    pub fn from_store<S: WorkspaceStore + 'static>(store: S, formula: FormulaEngine) -> Self {
        Self::new(Arc::new(store), formula)
    }

    pub fn formula(&self) -> &FormulaEngine {
        &self.formula
    }

    pub fn backend_kind(&self) -> StoreKind {
        self.store.kind()
    }

    pub fn connection_uri(&self) -> Option<&str> {
        self.store.connection_uri()
    }

    pub fn subscribe_changes(&self) -> Result<Option<ChangeReceiver>> {
        self.store.subscribe_changes()
    }

    async fn persist_trigger_warnings_audit(
        &self,
        table: &str,
        row_id: RowId,
        warnings: &mut [TriggerWarning],
        audit_override: Option<&AuditContext>,
    ) {
        if warnings.is_empty() {
            return;
        }
        for w in warnings.iter_mut() {
            if w.row_id.is_none() {
                w.row_id = Some(row_id);
            }
        }
        if let Err(_err) = self
            .store
            .record_trigger_warnings_audit(table, row_id, warnings, audit_override)
            .await
        {
            #[cfg(feature = "native")]
            tracing::warn!(
                table = %table,
                row_id,
                error = %_err,
                "failed to persist trigger_warning audit log entry"
            );
        }
    }

    pub async fn seed_sample_tables(&self) -> Result<Vec<String>> {
        self.store.seed_sample_tables().await
    }

    pub async fn seed_stress_table(&self, table_name: &str, total_rows: usize) -> Result<usize> {
        self.store.seed_stress_table(table_name, total_rows).await
    }

    pub async fn load_table_snapshot(&self, table: &str) -> Result<TableSnapshot> {
        self.store.load_table_snapshot(table).await
    }

    pub async fn fetch_row_by_id(
        &self,
        schema: &TableSchema,
        row_id: RowId,
    ) -> Result<Option<RowData>> {
        self.store.fetch_row_by_id(schema, row_id).await
    }

    pub async fn fetch_rows_by_ids(
        &self,
        schema: &TableSchema,
        row_ids: &[RowId],
    ) -> Result<Vec<RowData>> {
        self.store.fetch_rows_by_ids(schema, row_ids).await
    }

    pub async fn list_widget_links(&self, page_id: i64) -> Result<Vec<WidgetLink>> {
        self.store.list_widget_links(page_id).await
    }

    pub async fn replace_widget_links(
        &self,
        page_id: i64,
        links: &[WidgetLink],
    ) -> Result<Vec<WidgetLink>> {
        self.store.replace_widget_links(page_id, links).await
    }

    pub async fn list_tables(&self) -> Result<Vec<TableSummary>> {
        self.store.list_tables().await
    }

    pub async fn load_page_layout(&self, name: &str) -> Result<Option<PageLayout>> {
        self.store.load_page_layout(name).await
    }

    pub async fn save_page_layout(
        &self,
        name: &str,
        dock_state_json: &serde_json::Value,
    ) -> Result<PageLayout> {
        self.store.save_page_layout(name, dock_state_json).await
    }

    pub async fn describe_table(&self, table: &str) -> Result<TableSchema> {
        self.store.load_table_schema(table).await
    }

    pub async fn create_table(&self, def: &NewTableDef) -> Result<TableSchema> {
        // Validate any inline formula expressions, default_formula, and trigger_formula configs before mutating the database.
        for col in &def.columns {
            let effective_type = if col.is_formula {
                ColType::Formula
            } else {
                col.col_type
            };
            validate_column_options(&col.name, effective_type, &col.options)?;
            if col.is_formula || col.col_type == ColType::Formula {
                let expr = col.formula_expr.as_deref().unwrap_or("").trim();
                if expr.is_empty() {
                    return Err(CoreError::FormulaError {
                        column: col.name.clone(),
                        detail: "formula expression cannot be empty".to_string(),
                    });
                }
                self.formula.check_syntax(expr)?;
            } else if !self.store.kind().is_remote() {
                if let Some(expr) = col.options.default_formula.as_deref() {
                    self.formula
                        .validate_default_formula(&col.name, effective_type, &col.options, expr)?;
                }
                if let Some(expr) = col.options.trigger_formula.as_deref() {
                    self.formula.check_syntax(expr.trim())?;
                }
            }
        }
        if !self.store.kind().is_remote()
            && def.columns.iter().any(|c| c.options.has_trigger_formula())
        {
            let synthetic = TableSchema {
                id: 0,
                name: def.name.clone(),
                display_name: def.display_name.clone(),
                tree_enabled: def.tree_enabled,
                primary_col_id: None,
                columns: def
                    .columns
                    .iter()
                    .enumerate()
                    .map(|(i, c)| ColumnSchema {
                        id: i as i64 + 1,
                        table_id: 0,
                        name: c.name.clone(),
                        display_name: c.display_name.clone(),
                        col_type: if c.is_formula {
                            ColType::Formula
                        } else {
                            c.col_type
                        },
                        is_formula: c.is_formula,
                        formula_expr: c.formula_expr.clone(),
                        formula_version: 1,
                        options: c.options.clone(),
                        width_px: c.width_px,
                        position: i as i32,
                    })
                    .collect(),
            };
            let _ = TriggerPlan::build(&synthetic)?;
        }
        self.store.create_table(def).await
    }

    pub async fn add_column(&self, table: &str, def: &NewColumnDef) -> Result<ColumnSchema> {
        let effective_type = if def.is_formula {
            ColType::Formula
        } else {
            def.col_type
        };
        validate_column_options(&def.name, effective_type, &def.options)?;
        if !self.store.kind().is_remote() && !def.is_formula {
            if let Some(expr) = def.options.default_formula.as_deref() {
                self.formula
                    .validate_default_formula(&def.name, effective_type, &def.options, expr)?;
            }
            if let Some(expr) = def.options.trigger_formula.as_deref() {
                self.formula.check_syntax(expr.trim())?;
                let mut schema = self.store.load_table_schema(table).await?;
                schema.columns.push(ColumnSchema {
                    id: -1,
                    table_id: schema.id,
                    name: def.name.clone(),
                    display_name: def.display_name.clone(),
                    col_type: effective_type,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 1,
                    options: def.options.clone(),
                    width_px: def.width_px,
                    position: schema.columns.len() as i32,
                });
                let _ = TriggerPlan::build(&schema)?;
            }
        }
        self.store.add_column(table, def).await
    }

    pub async fn update_column(
        &self,
        table: &str,
        column: &str,
        patch: &ColumnUpdatePatch,
    ) -> Result<ColumnSchema> {
        if self.store.kind().is_remote() {
            return self.store.update_column(table, column, patch).await;
        }
        let schema = self.store.load_table_schema(table).await?;
        let Some(cur_col) = schema.column_by_name(column) else {
            return self.store.update_column(table, column, patch).await;
        };
        let next_type = patch.col_type.unwrap_or(cur_col.col_type);
        if let Some(opts) = &patch.options {
            validate_column_options(column, next_type, opts)?;
            if let Some(expr) = opts.default_formula.as_deref() {
                self.formula
                    .validate_default_formula(column, next_type, opts, expr)?;
            }
            if let Some(expr) = opts.trigger_formula.as_deref() {
                self.formula.check_syntax(expr.trim())?;
            }
            let mut candidate_schema = schema.clone();
            if let Some(col_mut) = candidate_schema
                .columns
                .iter_mut()
                .find(|c| c.name == column)
            {
                col_mut.col_type = next_type;
                col_mut.options = opts.clone();
            }
            let _ = TriggerPlan::build(&candidate_schema)?;
            return self.store.update_column(table, column, patch).await;
        }
        if patch.col_type.is_some() {
            let mut next_opts = cur_col.options.clone();
            let mut changed_opts = false;
            if next_type != ColType::Text && next_opts.markdown {
                next_opts.markdown = false;
                changed_opts = true;
            }
            if let Some(expr) = cur_col.options.default_formula.as_deref()
                && self
                    .formula
                    .validate_default_formula(column, next_type, &cur_col.options, expr)
                    .is_err()
            {
                next_opts.default_formula = None;
                changed_opts = true;
            }
            if !supports_trigger_formula(next_type)
                && (next_opts.trigger_formula.is_some()
                    || !next_opts.trigger_watch_columns.is_empty()
                    || next_opts.trigger_on_create)
            {
                next_opts.trigger_formula = None;
                next_opts.trigger_watch_columns.clear();
                next_opts.trigger_on_create = false;
                changed_opts = true;
            }
            if changed_opts {
                let mut effective_patch = patch.clone();
                effective_patch.options = Some(next_opts);
                return self
                    .store
                    .update_column(table, column, &effective_patch)
                    .await;
            }
        }
        self.store.update_column(table, column, patch).await
    }

    pub async fn drop_column(&self, table: &str, column: &str) -> Result<()> {
        if !self.store.kind().is_remote()
            && let Ok(schema) = self.store.load_table_schema(table).await
        {
            for col in &schema.columns {
                if col.name != column && col.options.trigger_watch_columns.iter().any(|w| w == column) {
                    let mut next_opts = col.options.clone();
                    next_opts.trigger_watch_columns.retain(|w| w != column);
                    let patch = ColumnUpdatePatch {
                        options: Some(next_opts),
                        ..Default::default()
                    };
                    self.store.update_column(table, &col.name, &patch).await?;
                }
            }
        }
        self.store.drop_column(table, column).await
    }

    pub async fn update_table_meta(
        &self,
        table: &str,
        display_name: &str,
        tree_enabled: bool,
    ) -> Result<()> {
        self.store
            .update_table_meta(table, display_name, tree_enabled)
            .await
    }

    pub async fn update_table_meta_partial(
        &self,
        table: &str,
        display_name: Option<&str>,
        tree_enabled: Option<bool>,
    ) -> Result<TableSchema> {
        let current = self.store.load_table_schema(table).await?;
        let next_display = display_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&current.display_name);
        let next_tree = tree_enabled.unwrap_or(current.tree_enabled);
        self.store
            .update_table_meta(table, next_display, next_tree)
            .await?;
        self.store.load_table_schema(table).await
    }

    pub async fn batch_write_rows(
        &self,
        table: &str,
        ops: &[BatchRowOp],
        audit_override: Option<&AuditContext>,
    ) -> Result<BatchWriteResult> {
        self.batch_write_rows_with_options(table, ops, audit_override, None, false)
            .await
    }

    pub async fn batch_write_rows_with_clock(
        &self,
        table: &str,
        ops: &[BatchRowOp],
        audit_override: Option<&AuditContext>,
        clock_override: Option<&FormulaClock>,
    ) -> Result<BatchWriteResult> {
        self.batch_write_rows_with_options(table, ops, audit_override, clock_override, false)
            .await
    }

    pub async fn batch_write_rows_with_options(
        &self,
        table: &str,
        ops: &[BatchRowOp],
        audit_override: Option<&AuditContext>,
        clock_override: Option<&FormulaClock>,
        skip_triggers: bool,
    ) -> Result<BatchWriteResult> {
        // Remote clients (WASM or remote Desktop) never evaluate defaults or triggers locally;
        // `teabloom-server` is the single authoritative evaluator.
        if self.store.kind().is_remote() {
            return self
                .store
                .batch_write_rows_with_options(table, ops, audit_override, skip_triggers)
                .await;
        }
        let has_create = ops
            .iter()
            .any(|op| matches!(op, BatchRowOp::Create { .. }));
        let has_update = ops
            .iter()
            .any(|op| matches!(op, BatchRowOp::Update { .. }));
        if !has_create && !has_update {
            return self
                .store
                .batch_write_rows(table, ops, audit_override)
                .await;
        }
        let schema = self.store.load_table_schema(table).await?;
        let need_defaults = has_create && schema_has_configured_defaults(&schema);
        let need_triggers = !skip_triggers && schema_has_triggers(&schema);
        if !need_defaults && !need_triggers {
            return self
                .store
                .batch_write_rows(table, ops, audit_override)
                .await;
        }
        let clock = clock_override.cloned().unwrap_or_else(FormulaClock::now);

        let old_rows_by_id: HashMap<RowId, RowData> = if need_triggers && has_update {
            let mut ids: Vec<RowId> = ops
                .iter()
                .filter_map(|op| match op {
                    BatchRowOp::Update { id: Some(rid), .. } => Some(*rid),
                    _ => None,
                })
                .collect();
            ids.sort_unstable();
            ids.dedup();
            self.store
                .fetch_rows_by_ids(&schema, &ids)
                .await?
                .into_iter()
                .map(|r| (r.id, r))
                .collect()
        } else {
            HashMap::new()
        };

        let mut enriched: Vec<BatchRowOp> = Vec::with_capacity(ops.len());
        let mut op_warnings: Vec<(usize, Option<RowId>, Vec<TriggerWarning>)> = Vec::new();
        for (op_idx, op) in ops.iter().enumerate() {
            match op {
                BatchRowOp::Create {
                    client_ref,
                    parent_id,
                    parent_ref,
                    sort_order,
                    values,
                } => {
                    let mut filled = values.clone();
                    let explicit_keys: HashSet<String> = values.keys().cloned().collect();
                    let mut typed = parse_json_values(&schema, values)?;
                    if need_defaults {
                        self.formula
                            .apply_configured_column_defaults(&schema, &mut typed, &clock);
                    }
                    if need_triggers {
                        let warns = self.formula.apply_trigger_formulas_for_create(
                            &schema,
                            &mut typed,
                            &explicit_keys,
                            &clock,
                        );
                        if !warns.is_empty() {
                            op_warnings.push((op_idx, None, warns));
                        }
                    }
                    for (k, v) in &typed {
                        if !explicit_keys.contains(k) {
                            filled.insert(k.clone(), v.to_plain_json());
                        }
                    }
                    enriched.push(BatchRowOp::Create {
                        client_ref: client_ref.clone(),
                        parent_id: *parent_id,
                        parent_ref: parent_ref.clone(),
                        sort_order: *sort_order,
                        values: filled,
                    });
                }
                BatchRowOp::Update {
                    id,
                    client_ref,
                    expected_row_version,
                    patch,
                } if need_triggers => {
                    if let Some(row_id) = id
                        && let Some(old_row) = old_rows_by_id.get(row_id)
                    {
                        if let Some(expected) = expected_row_version
                            && old_row.row_version != *expected
                        {
                            return Err(CoreError::VersionConflict {
                                row_id: *row_id,
                                expected_version: *expected,
                                current_row: Some(Box::new(old_row.clone())),
                            });
                        }
                        let mut typed_patch = parse_json_values(&schema, patch)?;
                        let explicit_keys: HashSet<String> = typed_patch.keys().cloned().collect();
                        let warns = self.formula.apply_trigger_formulas_for_update(
                            &schema,
                            &old_row.values,
                            &mut typed_patch,
                            &explicit_keys,
                            &clock,
                        );
                        if !warns.is_empty() {
                            op_warnings.push((op_idx, Some(*row_id), warns));
                        }
                        let mut merged_json = patch.clone();
                        for (k, v) in &typed_patch {
                            if !explicit_keys.contains(k) {
                                merged_json.insert(k.clone(), v.to_plain_json());
                            }
                        }
                        enriched.push(BatchRowOp::Update {
                            id: *id,
                            client_ref: client_ref.clone(),
                            expected_row_version: *expected_row_version,
                            patch: merged_json,
                        });
                    } else {
                        enriched.push(op.clone());
                    }
                }
                other => enriched.push(other.clone()),
            }
        }
        let mut result = self
            .store
            .batch_write_rows(table, &enriched, audit_override)
            .await?;
        if !op_warnings.is_empty() {
            let batch_audit = audit_override
                .cloned()
                .unwrap_or_else(|| self.store.audit_context().clone())
                .with_batch_id(result.batch_id.clone());
            for (op_idx, explicit_rid, mut warns) in op_warnings {
                let rid = explicit_rid
                    .or_else(|| result.results.get(op_idx).and_then(|r| r.row_id))
                    .unwrap_or(0);
                self.persist_trigger_warnings_audit(table, rid, &mut warns, Some(&batch_audit))
                    .await;
                result.trigger_warnings.extend(warns);
            }
        }
        Ok(result)
    }

    /// Atomically import 1..=5,000 pre-validated rows inside a single PostgreSQL transaction,
    /// reloading the latest schema first to guard against concurrent schema drift.
    pub async fn import_rows(
        &self,
        table: &str,
        plan: &ImportCommitPlan,
        format: DataFileFormat,
    ) -> Result<ImportCommitResult> {
        let audit = self
            .store
            .audit_context()
            .clone()
            .with_detail(format.audit_detail());
        self.import_rows_with_audit(table, plan, Some(&audit)).await
    }

    pub async fn import_rows_with_audit(
        &self,
        table: &str,
        plan: &ImportCommitPlan,
        audit_override: Option<&AuditContext>,
    ) -> Result<ImportCommitResult> {
        self.import_rows_with_audit_and_clock(table, plan, audit_override, None)
            .await
    }

    pub async fn import_rows_with_audit_and_clock(
        &self,
        table: &str,
        plan: &ImportCommitPlan,
        audit_override: Option<&AuditContext>,
        clock_override: Option<&FormulaClock>,
    ) -> Result<ImportCommitResult> {
        let schema = self.store.load_table_schema(table).await?;
        for row in &plan.rows {
            for col_name in row.values.keys() {
                match schema.column_by_name(col_name) {
                    Some(col) if !col.is_virtual() => {}
                    Some(col) => {
                        return Err(CoreError::InvalidValue {
                            column: col_name.clone(),
                            expected: "writable physical column".to_string(),
                            detail: if col.is_system_timestamp() {
                                format!("system timestamp column `{col_name}` is read-only")
                            } else {
                                format!("formula column `{col_name}` is read-only")
                            },
                        });
                    }
                    None => {
                        return Err(CoreError::UnknownColumn {
                            table: table.to_string(),
                            column: col_name.clone(),
                        });
                    }
                }
            }
        }
        let has_defaults = schema_has_configured_defaults(&schema);
        let has_triggers = schema_has_triggers(&schema);
        if !self.store.kind().is_remote() && (has_defaults || has_triggers) {
            let clock = clock_override.cloned().unwrap_or_else(FormulaClock::now);
            let mut enriched = plan.clone();
            let mut row_warnings: Vec<(usize, Vec<TriggerWarning>)> = Vec::new();
            for (idx, row) in enriched.rows.iter_mut().enumerate() {
                let explicit_keys: HashSet<String> = row.values.keys().cloned().collect();
                if has_defaults {
                    self.formula
                        .apply_configured_column_defaults(&schema, &mut row.values, &clock);
                }
                if has_triggers {
                    let warns = self.formula.apply_trigger_formulas_for_create(
                        &schema,
                        &mut row.values,
                        &explicit_keys,
                        &clock,
                    );
                    if !warns.is_empty() {
                        row_warnings.push((idx, warns));
                    }
                }
            }
            let mut result = self
                .store
                .import_rows_atomic(&schema, &enriched, audit_override)
                .await?;
            if !row_warnings.is_empty() {
                let batch_audit = audit_override
                    .cloned()
                    .unwrap_or_else(|| self.store.audit_context().clone())
                    .with_batch_id(result.batch_id.clone());
                for (idx, mut warns) in row_warnings {
                    let rid = result.inserted_rows.get(idx).map(|r| r.id).unwrap_or(0);
                    self.persist_trigger_warnings_audit(table, rid, &mut warns, Some(&batch_audit))
                        .await;
                    result.trigger_warnings.extend(warns);
                }
            }
            return Ok(result);
        }
        self.store
            .import_rows_atomic(&schema, plan, audit_override)
            .await
    }

    /// Delete an arbitrary set of root rows atomically inside a single PostgreSQL transaction.
    pub async fn delete_rows_atomic(
        &self,
        table: &str,
        root_ids: &[RowId],
        policy: ChildDeletePolicy,
        audit_detail: &str,
    ) -> Result<u64> {
        let audit = self
            .store
            .audit_context()
            .clone()
            .with_detail(audit_detail);
        self.delete_rows_by_ids_with_audit(table, root_ids, policy, Some(&audit))
            .await
    }

    pub async fn delete_rows_by_ids_with_audit(
        &self,
        table: &str,
        root_ids: &[RowId],
        policy: ChildDeletePolicy,
        audit_override: Option<&AuditContext>,
    ) -> Result<u64> {
        let schema = self.store.load_table_schema(table).await?;
        self.store
            .delete_rows_by_ids(&schema, root_ids, policy, audit_override)
            .await
    }

    /// Atomically execute a pre-validated TSV/Excel paste plan inside a single PostgreSQL
    /// transaction, reloading the latest schema first to guard against concurrent schema drift.
    pub async fn paste_rows(
        &self,
        table: &str,
        plan: &PasteCommitPlan,
    ) -> Result<PasteCommitResult> {
        let audit = self
            .store
            .audit_context()
            .clone()
            .with_detail("paste_tsv");
        self.paste_rows_with_audit(table, plan, Some(&audit)).await
    }

    pub async fn paste_rows_with_audit(
        &self,
        table: &str,
        plan: &PasteCommitPlan,
        audit_override: Option<&AuditContext>,
    ) -> Result<PasteCommitResult> {
        self.paste_rows_with_audit_and_clock(table, plan, audit_override, None)
            .await
    }

    pub async fn paste_rows_with_audit_and_clock(
        &self,
        table: &str,
        plan: &PasteCommitPlan,
        audit_override: Option<&AuditContext>,
        clock_override: Option<&FormulaClock>,
    ) -> Result<PasteCommitResult> {
        let schema = self.store.load_table_schema(table).await?;
        let validate_cols = |keys: std::collections::btree_map::Keys<'_, String, CellValue>| -> Result<()> {
            for col_name in keys {
                match schema.column_by_name(col_name) {
                    Some(col) if !col.is_virtual() => {}
                    Some(col) => {
                        return Err(CoreError::InvalidValue {
                            column: col_name.clone(),
                            expected: "writable physical column".to_string(),
                            detail: if col.is_system_timestamp() {
                                format!("system timestamp column `{col_name}` is read-only")
                            } else {
                                format!("formula column `{col_name}` is read-only")
                            },
                        });
                    }
                    None => {
                        return Err(CoreError::UnknownColumn {
                            table: table.to_string(),
                            column: col_name.clone(),
                        });
                    }
                }
            }
            Ok(())
        };

        for upd in &plan.updates {
            validate_cols(upd.patch.keys())?;
        }
        for ins in &plan.inserts {
            validate_cols(ins.values.keys())?;
        }

        let has_defaults = schema_has_configured_defaults(&schema);
        let has_triggers = schema_has_triggers(&schema);
        if !self.store.kind().is_remote()
            && ((!plan.inserts.is_empty() && (has_defaults || has_triggers))
                || (!plan.updates.is_empty() && has_triggers))
        {
            let clock = clock_override.cloned().unwrap_or_else(FormulaClock::now);
            let mut enriched = plan.clone();
            let mut insert_warnings: Vec<(usize, Vec<TriggerWarning>)> = Vec::new();
            let mut update_warnings: Vec<(RowId, Vec<TriggerWarning>)> = Vec::new();
            for (idx, ins) in enriched.inserts.iter_mut().enumerate() {
                let explicit_keys: HashSet<String> = ins.values.keys().cloned().collect();
                if has_defaults {
                    self.formula
                        .apply_configured_column_defaults(&schema, &mut ins.values, &clock);
                }
                if has_triggers {
                    let warns = self.formula.apply_trigger_formulas_for_create(
                        &schema,
                        &mut ins.values,
                        &explicit_keys,
                        &clock,
                    );
                    if !warns.is_empty() {
                        insert_warnings.push((idx, warns));
                    }
                }
            }
            if has_triggers && !enriched.updates.is_empty() {
                let mut ids: Vec<RowId> = enriched.updates.iter().map(|u| u.row_id).collect();
                ids.sort_unstable();
                ids.dedup();
                let old_rows_by_id: HashMap<RowId, RowData> = self
                    .store
                    .fetch_rows_by_ids(&schema, &ids)
                    .await?
                    .into_iter()
                    .map(|r| (r.id, r))
                    .collect();
                for upd in &mut enriched.updates {
                    if let Some(old_row) = old_rows_by_id.get(&upd.row_id) {
                        let explicit_keys: HashSet<String> = upd.patch.keys().cloned().collect();
                        let warns = self.formula.apply_trigger_formulas_for_update(
                            &schema,
                            &old_row.values,
                            &mut upd.patch,
                            &explicit_keys,
                            &clock,
                        );
                        if !warns.is_empty() {
                            update_warnings.push((upd.row_id, warns));
                        }
                    }
                }
            }
            let mut result = self
                .store
                .paste_rows_atomic(&schema, &enriched, audit_override)
                .await?;
            if !update_warnings.is_empty() || !insert_warnings.is_empty() {
                let batch_audit = audit_override
                    .cloned()
                    .unwrap_or_else(|| self.store.audit_context().clone())
                    .with_batch_id(result.batch_id.clone());
                for (rid, mut warns) in update_warnings {
                    self.persist_trigger_warnings_audit(table, rid, &mut warns, Some(&batch_audit))
                        .await;
                    result.trigger_warnings.extend(warns);
                }
                for (idx, mut warns) in insert_warnings {
                    let rid = result.inserted_rows.get(idx).map(|r| r.id).unwrap_or(0);
                    self.persist_trigger_warnings_audit(table, rid, &mut warns, Some(&batch_audit))
                        .await;
                    result.trigger_warnings.extend(warns);
                }
            }
            return Ok(result);
        }

        self.store
            .paste_rows_atomic(&schema, plan, audit_override)
            .await
    }

    /// Atomically undo or redo a composite `BatchPaste` operation inside a single PostgreSQL
    /// transaction.
    pub async fn apply_paste_undo_redo(
        &self,
        table: &str,
        updates: &[(RowId, BTreeMap<String, CellValue>)],
        delete_ids: &[RowId],
        restore_rows: &[RowData],
        audit_detail: &str,
    ) -> Result<PasteUndoRedoResult> {
        let audit = self
            .store
            .audit_context()
            .clone()
            .with_detail(audit_detail);
        self.apply_paste_undo_redo_with_audit(
            table,
            updates,
            delete_ids,
            restore_rows,
            Some(&audit),
        )
        .await
    }

    pub async fn apply_paste_undo_redo_with_audit(
        &self,
        table: &str,
        updates: &[(RowId, BTreeMap<String, CellValue>)],
        delete_ids: &[RowId],
        restore_rows: &[RowData],
        audit_override: Option<&AuditContext>,
    ) -> Result<PasteUndoRedoResult> {
        let schema = self.store.load_table_schema(table).await?;
        self.store
            .apply_paste_undo_redo_atomic(&schema, updates, delete_ids, restore_rows, audit_override)
            .await
    }

    pub async fn query_subtree_ids(
        &self,
        table: &str,
        root_id: Option<RowId>,
        max_depth: Option<u32>,
    ) -> Result<Vec<(RowId, u32)>> {
        self.store
            .query_subtree_ids(table, root_id, max_depth)
            .await
    }

    pub async fn get_audit_entry(&self, audit_id: i64) -> Result<Option<RowAuditEntry>> {
        self.store.get_audit_entry(audit_id).await
    }

    pub async fn delete_formula_column(&self, table: &str, column: &str) -> Result<bool> {
        self.store.delete_formula_column(table, column).await
    }

    pub async fn list_row_history(
        &self,
        table: &str,
        row_id: RowId,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<RowAuditEntry>> {
        self.store
            .list_row_history(table, row_id, limit, offset)
            .await
    }

    pub async fn list_table_recent_audit(
        &self,
        table: &str,
        actor_filter: Option<ActorSource>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<RowAuditEntry>> {
        self.store
            .list_table_recent_audit(table, actor_filter, limit, offset)
            .await
    }

    pub async fn rollback_row_to_audit(
        &self,
        audit_id: i64,
        detail: Option<&str>,
    ) -> Result<RollbackResult> {
        self.store.rollback_row_to_audit(audit_id, detail).await
    }

    pub async fn drop_table(&self, table: &str) -> Result<()> {
        self.store.drop_table(table).await
    }

    pub async fn restore_rows(
        &self,
        table: &str,
        rows: &[RowData],
        reparented_children: &[(RowId, Option<RowId>, Option<RowId>)],
    ) -> Result<Vec<RowData>> {
        let schema = self.store.load_table_schema(table).await?;
        self.store
            .restore_rows(&schema, rows, reparented_children)
            .await
    }

    pub async fn list_views(&self, table: &str) -> Result<Vec<ViewDef>> {
        self.store.list_views(table).await
    }

    pub async fn get_view(&self, view_id: i64) -> Result<ViewDef> {
        self.store.get_view(view_id).await
    }

    pub async fn create_view(
        &self,
        table: &str,
        name: &str,
        view_type: ViewType,
        config: &ViewConfig,
    ) -> Result<ViewDef> {
        self.store.create_view(table, name, view_type, config).await
    }

    pub async fn update_view(
        &self,
        view_id: i64,
        name: Option<&str>,
        view_type: Option<ViewType>,
        config: Option<&ViewConfig>,
    ) -> Result<ViewDef> {
        let existing = self.store.get_view(view_id).await?;
        if existing.config.locked {
            let next_locked = config.map(|c| c.locked).unwrap_or(true);
            if next_locked {
                let name_changed = name.is_some_and(|n| n.trim() != existing.name);
                let type_changed = view_type.is_some_and(|vt| vt != existing.view_type);
                let config_changed = config.is_some_and(|c| c != &existing.config);
                if name_changed || type_changed || config_changed {
                    return Err(CoreError::ConstraintViolation(format!(
                        "View '{}' is locked; unlock it (set locked=false) before modifying its settings.",
                        existing.name
                    )));
                }
            }
        }
        self.store
            .update_view(view_id, name, view_type, config)
            .await
    }

    pub async fn delete_view(&self, view_id: i64) -> Result<()> {
        let existing = self.store.get_view(view_id).await?;
        if existing.config.locked {
            return Err(CoreError::ConstraintViolation(format!(
                "View '{}' is locked; unlock it before deleting.",
                existing.name
            )));
        }
        self.store.delete_view(view_id).await
    }

    /// Atomically reorder all views of `table` according to `view_ids` (`position = 0..N`).
    ///
    /// Intentionally does **not** reject locked views because reordering tabs does not mutate
    /// any view's internal configuration.
    pub async fn reorder_views(&self, table: &str, view_ids: &[i64]) -> Result<Vec<ViewDef>> {
        self.store.reorder_views(table, view_ids).await
    }

    /// Load `table` plus any tables referenced by its `ColType::Reference` columns,
    /// evaluate all QuickJS formulas, and return `(snapshot, ref_index, ref_schemas)`.
    pub async fn load_evaluated_snapshot(
        &self,
        table: &str,
    ) -> Result<(TableSnapshot, RefTableIndex, HashMap<String, TableSchema>)> {
        let empty = HashMap::new();
        let loaded = self.load_evaluated_snapshot_with_cache(table, &empty).await?;
        Ok((loaded.snapshot, loaded.ref_index, loaded.ref_schemas))
    }

    /// Cache-aware & concurrent variant of [`Self::load_evaluated_snapshot`].
    ///
    /// Reuses any clean referenced-table snapshots passed in `cached_refs` and fetches all
    /// missing referenced tables concurrently via `tokio::task::JoinSet` so multiple `Reference`
    /// columns cost only one extra round-trip instead of K serial round-trips.
    pub async fn load_evaluated_snapshot_with_cache(
        &self,
        table: &str,
        cached_refs: &HashMap<String, TableSnapshot>,
    ) -> Result<LoadedSnapshotWithRefs> {
        let mut snapshot = self.store.load_table_snapshot(table).await?;
        let mut ref_snapshots: HashMap<String, TableSnapshot> = HashMap::new();
        let mut ref_schemas: HashMap<String, TableSchema> = HashMap::new();
        let mut fetched_ref_snapshots: HashMap<String, TableSnapshot> = HashMap::new();

        let mut missing_refs: Vec<String> = Vec::new();
        for ref_table in snapshot.schema.referenced_tables() {
            if ref_table == table {
                continue;
            }
            if let Some(cached) = cached_refs.get(&ref_table) {
                ref_schemas.insert(ref_table.clone(), cached.schema.clone());
                ref_snapshots.insert(ref_table, cached.clone());
            } else {
                missing_refs.push(ref_table);
            }
        }

        if !missing_refs.is_empty() {
            #[cfg(feature = "native")]
            {
                let mut join_set = tokio::task::JoinSet::new();
                for ref_table in missing_refs {
                    let store = self.store.clone();
                    join_set.spawn(async move {
                        let res = store.load_table_snapshot(&ref_table).await;
                        (ref_table, res)
                    });
                }
                while let Some(joined) = join_set.join_next().await {
                    if let Ok((ref_table, Ok(ref_snap))) = joined {
                        ref_schemas.insert(ref_table.clone(), ref_snap.schema.clone());
                        fetched_ref_snapshots.insert(ref_table.clone(), ref_snap.clone());
                        ref_snapshots.insert(ref_table, ref_snap);
                    }
                }
            }
            #[cfg(not(feature = "native"))]
            {
                for ref_table in missing_refs {
                    if let Ok(ref_snap) = self.store.load_table_snapshot(&ref_table).await {
                        ref_schemas.insert(ref_table.clone(), ref_snap.schema.clone());
                        fetched_ref_snapshots.insert(ref_table.clone(), ref_snap.clone());
                        ref_snapshots.insert(ref_table, ref_snap);
                    }
                }
            }
        }

        let ref_index = RefTableIndex::from_snapshots(&ref_snapshots);
        // Remote backends (`teabloom-server`) return authoritative server-evaluated QuickJS
        // formula results in `TableSnapshot.computed`; preserve them instead of overwriting.
        if !(self.store.kind().is_remote() && !snapshot.computed.is_empty()) {
            self.formula.evaluate_snapshot(&mut snapshot, &ref_index)?;
        }
        Ok(LoadedSnapshotWithRefs {
            snapshot,
            ref_index,
            ref_schemas,
            fetched_ref_snapshots,
        })
    }

    pub async fn query_rows(
        &self,
        table: &str,
        filters: Option<&serde_json::Map<String, serde_json::Value>>,
        sort: Option<SortSpec>,
        limit: usize,
        offset: usize,
        include_formulas: bool,
    ) -> Result<QueryRowsResult> {
        let options = QueryRowsOptions {
            filters: filters.cloned(),
            sort,
            sorts: None,
            limit,
            offset,
            include_formulas,
            columns: None,
            omit_nulls: false,
            view_id: None,
        };
        self.query_rows_with_options(table, &options).await
    }

    pub async fn query_rows_with_options(
        &self,
        table: &str,
        options: &QueryRowsOptions,
    ) -> Result<QueryRowsResult> {
        let schema = self.store.load_table_schema(table).await?;

        let view = match options.view_id {
            Some(vid) => {
                let views = self.store.list_views(table).await?;
                let found = views.into_iter().find(|v| v.id == vid).ok_or_else(|| {
                    CoreError::ConstraintViolation(format!(
                        "view {vid} not found on table `{table}`"
                    ))
                })?;
                Some(found)
            }
            None => None,
        };

        if let Some(ref filter_map) = options.filters {
            validate_structured_filters(&schema, filter_map)?;
        }

        let effective_sorts: Vec<SortSpec> = match &options.sorts {
            Some(sorts) if !sorts.is_empty() => {
                crate::model::normalize_sort_specs(sorts.iter().cloned())
            }
            _ => match &options.sort {
                Some(sort) => crate::model::normalize_sort_specs([sort.clone()]),
                None => view
                    .as_ref()
                    .map(|v| v.config.effective_sorts())
                    .unwrap_or_default(),
            },
        };

        let projected_columns =
            resolve_projected_columns(&schema, options.columns.as_deref(), view.as_ref())?;

        let view_filter_formula = view
            .as_ref()
            .and_then(|v| v.config.filter_formula.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let need_formulas = should_evaluate_formulas(
            &schema,
            options.include_formulas,
            projected_columns.as_ref(),
            options.filters.as_ref(),
            &effective_sorts,
            view.as_ref().map(|v| v.config.filter_query.as_str()),
            view.as_ref().and_then(|v| v.config.filters.as_ref()),
            view_filter_formula,
        );

        let (mut snapshot, _, _) = if need_formulas {
            self.load_evaluated_snapshot(table).await?
        } else {
            let snap = self.store.load_table_snapshot(table).await?;
            (snap, RefTableIndex::default(), HashMap::new())
        };

        if let Some(ref v) = view {
            if matches!(v.view_type, ViewType::Grid | ViewType::Kanban) {
                snapshot.set_flat_mode(true);
            }
            if !v.config.filter_query.trim().is_empty() {
                snapshot.set_filter(&v.config.filter_query);
            }
            if v.config.filters.is_some() {
                snapshot.set_structured_filters(v.config.filters.clone());
            }
            if let Some(expr) = view_filter_formula {
                let eval_res = if self.store.kind().is_remote() {
                    let req = EvaluateFilterFormulaRequest {
                        formula: expr.to_string(),
                        local_date: None,
                    };
                    self.evaluate_filter_formula(table, &req).await.ok()
                } else {
                    self.formula
                        .evaluate_filter_formula(&snapshot, expr, &FormulaClock::now())
                        .ok()
                };
                if let Some(res) = eval_res
                    && let Some(matched) = res.matched_set()
                {
                    snapshot.set_formula_matched_row_ids(Some(matched));
                }
            }
        }
        if !effective_sorts.is_empty() {
            snapshot.set_sorts(effective_sorts);
        }
        snapshot.expand_all();

        let mut matched_ids: Vec<RowId> = Vec::new();
        for vr in &snapshot.tree.visible_rows {
            if vr.is_context_ancestor {
                continue;
            }
            if let Some(ref filter_map) = options.filters
                && !row_matches_structured_filters(&snapshot, vr.row_id, filter_map)
            {
                continue;
            }
            matched_ids.push(vr.row_id);
        }

        let total_matched = matched_ids.len();
        let capped_limit = options.limit.clamp(1, 500);
        let slice = matched_ids
            .into_iter()
            .skip(options.offset)
            .take(capped_limit)
            .filter_map(|rid| {
                build_evaluated_row(
                    &snapshot,
                    rid,
                    need_formulas,
                    projected_columns.as_ref(),
                    options.omit_nulls,
                )
            })
            .collect();

        Ok(QueryRowsResult {
            table: table.to_string(),
            total_matched,
            offset: options.offset,
            limit: capped_limit,
            rows: slice,
        })
    }

    pub async fn get_tree(
        &self,
        table: &str,
        root_id: Option<RowId>,
        max_depth: Option<u32>,
        include_formulas: bool,
    ) -> Result<Vec<TreeNodeResult>> {
        let options = GetTreeOptions {
            root_id,
            max_depth,
            include_formulas,
            columns: None,
            omit_nulls: false,
        };
        self.get_tree_with_options(table, &options).await
    }

    pub async fn get_tree_with_options(
        &self,
        table: &str,
        options: &GetTreeOptions,
    ) -> Result<Vec<TreeNodeResult>> {
        let schema = self.store.load_table_schema(table).await?;
        let projected_columns =
            resolve_projected_columns(&schema, options.columns.as_deref(), None)?;
        let need_formulas = should_evaluate_formulas(
            &schema,
            options.include_formulas,
            projected_columns.as_ref(),
            None,
            &[],
            None,
            None,
            None,
        );

        // Use PostgreSQL recursive CTE to determine the exact subtree scope, then combine with
        // full bottom-up QuickJS evaluation so parent rollups include deeper descendants too.
        let subtree_pairs = self
            .store
            .query_subtree_ids(table, options.root_id, options.max_depth)
            .await?;
        let allowed_depth: HashMap<RowId, u32> = subtree_pairs.into_iter().collect();

        let (snapshot, _, _) = if need_formulas {
            self.load_evaluated_snapshot(table).await?
        } else {
            let snap = self.store.load_table_snapshot(table).await?;
            (snap, RefTableIndex::default(), HashMap::new())
        };

        fn build_node(
            snap: &TableSnapshot,
            row_id: RowId,
            depth: u32,
            allowed_depth: &HashMap<RowId, u32>,
            include_formulas: bool,
            projected_columns: Option<&HashSet<String>>,
            omit_nulls: bool,
        ) -> Option<TreeNodeResult> {
            let eval = build_evaluated_row(
                snap,
                row_id,
                include_formulas,
                projected_columns,
                omit_nulls,
            )?;
            let mut children = Vec::new();
            if let Some(child_ids) = snap.tree.children_by_parent.get(&Some(row_id)) {
                for &cid in child_ids {
                    if let Some(&cdepth) = allowed_depth.get(&cid)
                        && let Some(node) = build_node(
                            snap,
                            cid,
                            cdepth,
                            allowed_depth,
                            include_formulas,
                            projected_columns,
                            omit_nulls,
                        )
                    {
                        children.push(node);
                    }
                }
            }
            Some(TreeNodeResult {
                id: eval.id,
                parent_id: eval.parent_id,
                depth,
                sort_order: eval.sort_order,
                row_version: eval.row_version,
                values: eval.values,
                children,
            })
        }

        let mut roots = Vec::new();
        if let Some(rid) = options.root_id {
            if let Some(&d) = allowed_depth.get(&rid)
                && let Some(node) = build_node(
                    &snapshot,
                    rid,
                    d,
                    &allowed_depth,
                    need_formulas,
                    projected_columns.as_ref(),
                    options.omit_nulls,
                )
            {
                roots.push(node);
            }
        } else if let Some(top_ids) = snapshot.tree.children_by_parent.get(&None) {
            for &rid in top_ids {
                if let Some(&d) = allowed_depth.get(&rid)
                    && let Some(node) = build_node(
                        &snapshot,
                        rid,
                        d,
                        &allowed_depth,
                        need_formulas,
                        projected_columns.as_ref(),
                        options.omit_nulls,
                    )
                {
                    roots.push(node);
                }
            }
        }

        Ok(roots)
    }

    pub async fn create_row_json(
        &self,
        table: &str,
        values: &serde_json::Map<String, serde_json::Value>,
        parent_id: Option<RowId>,
        sort_order: Option<f64>,
    ) -> Result<RowData> {
        self.create_row_json_detailed(table, values, parent_id, sort_order)
            .await
            .map(|r| r.row)
    }

    pub async fn create_row_json_detailed(
        &self,
        table: &str,
        values: &serde_json::Map<String, serde_json::Value>,
        parent_id: Option<RowId>,
        sort_order: Option<f64>,
    ) -> Result<RowWriteResult> {
        let schema = self.store.load_table_schema(table).await?;
        let mut typed = parse_json_values(&schema, values)?;
        let mut warnings = Vec::new();
        if !self.store.kind().is_remote() {
            let explicit_keys: HashSet<String> = typed.keys().cloned().collect();
            let clock = FormulaClock::now();
            self.formula
                .apply_configured_column_defaults(&schema, &mut typed, &clock);
            if schema_has_triggers(&schema) {
                warnings = self.formula.apply_trigger_formulas_for_create(
                    &schema,
                    &mut typed,
                    &explicit_keys,
                    &clock,
                );
            }
        }

        // Verify parent_id exists if specified.
        if let Some(pid) = parent_id
            && self.store.fetch_row_by_id(&schema, pid).await?.is_none()
        {
            return Err(CoreError::ConstraintViolation(format!(
                "parent_id {pid} does not exist in table `{table}`"
            )));
        }

        let order = match sort_order {
            Some(o) => o,
            None => {
                let snap = self.store.load_table_snapshot(table).await?;
                snap.next_sort_order_for_parent(parent_id)
            }
        };

        let row = self.store.create_row(&schema, &typed, parent_id, order).await?;
        self.persist_trigger_warnings_audit(&schema.name, row.id, &mut warnings, None)
            .await;
        Ok(RowWriteResult::with_warnings(row, warnings))
    }

    pub async fn update_row(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        patch: &BTreeMap<String, CellValue>,
        expected_row_version: i64,
    ) -> Result<RowData> {
        self.update_row_with_options(schema, row_id, patch, expected_row_version, None, false)
            .await
    }

    pub async fn update_row_with_options(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        patch: &BTreeMap<String, CellValue>,
        expected_row_version: i64,
        clock_override: Option<&FormulaClock>,
        skip_triggers: bool,
    ) -> Result<RowData> {
        self.update_row_with_options_detailed(
            schema,
            row_id,
            patch,
            expected_row_version,
            clock_override,
            skip_triggers,
        )
        .await
        .map(|r| r.row)
    }

    pub async fn update_row_with_options_detailed(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        patch: &BTreeMap<String, CellValue>,
        expected_row_version: i64,
        clock_override: Option<&FormulaClock>,
        skip_triggers: bool,
    ) -> Result<RowWriteResult> {
        if self.store.kind().is_remote() {
            let row = self
                .store
                .update_row_with_options(
                    schema,
                    row_id,
                    patch,
                    expected_row_version,
                    skip_triggers,
                )
                .await?;
            return Ok(RowWriteResult::ok(row));
        }
        if !skip_triggers
            && schema_has_triggers(schema)
            && let Some(old_row) = self.store.fetch_row_by_id(schema, row_id).await?
        {
            if old_row.row_version != expected_row_version {
                return Err(CoreError::VersionConflict {
                    row_id,
                    expected_version: expected_row_version,
                    current_row: Some(Box::new(old_row)),
                });
            }
            let explicit_keys: HashSet<String> = patch.keys().cloned().collect();
            let mut effective_patch = patch.clone();
            let clock = clock_override.cloned().unwrap_or_else(FormulaClock::now);
            let mut warnings = self.formula.apply_trigger_formulas_for_update(
                schema,
                &old_row.values,
                &mut effective_patch,
                &explicit_keys,
                &clock,
            );
            let row = self
                .store
                .update_row(schema, row_id, &effective_patch, expected_row_version)
                .await?;
            self.persist_trigger_warnings_audit(&schema.name, row.id, &mut warnings, None)
                .await;
            return Ok(RowWriteResult::with_warnings(row, warnings));
        }
        let row = self
            .store
            .update_row(schema, row_id, patch, expected_row_version)
            .await?;
        Ok(RowWriteResult::ok(row))
    }

    pub async fn update_row_json(
        &self,
        table: &str,
        row_id: RowId,
        patch: &serde_json::Map<String, serde_json::Value>,
        expected_row_version: Option<i64>,
    ) -> Result<RowData> {
        self.update_row_json_detailed(table, row_id, patch, expected_row_version)
            .await
            .map(|r| r.row)
    }

    pub async fn update_row_json_detailed(
        &self,
        table: &str,
        row_id: RowId,
        patch: &serde_json::Map<String, serde_json::Value>,
        expected_row_version: Option<i64>,
    ) -> Result<RowWriteResult> {
        let schema = self.store.load_table_schema(table).await?;
        let typed = parse_json_values(&schema, patch)?;

        let version = match expected_row_version {
            Some(v) => v,
            None => self
                .store
                .fetch_row_by_id(&schema, row_id)
                .await?
                .ok_or_else(|| {
                    CoreError::ConstraintViolation(format!(
                        "row {row_id} not found in table `{table}`"
                    ))
                })?
                .row_version,
        };

        self.update_row_with_options_detailed(&schema, row_id, &typed, version, None, false)
            .await
    }

    pub async fn create_row_with_schema(
        &self,
        schema: &TableSchema,
        values: &BTreeMap<String, CellValue>,
        parent_id: Option<RowId>,
        sort_order: f64,
    ) -> Result<RowData> {
        self.create_row_with_schema_and_options(schema, values, parent_id, sort_order, None, false)
            .await
    }

    pub async fn create_row_with_schema_and_clock(
        &self,
        schema: &TableSchema,
        values: &BTreeMap<String, CellValue>,
        parent_id: Option<RowId>,
        sort_order: f64,
        clock_override: Option<&FormulaClock>,
    ) -> Result<RowData> {
        self.create_row_with_schema_and_options(
            schema,
            values,
            parent_id,
            sort_order,
            clock_override,
            false,
        )
        .await
    }

    pub async fn create_row_with_schema_and_options(
        &self,
        schema: &TableSchema,
        values: &BTreeMap<String, CellValue>,
        parent_id: Option<RowId>,
        sort_order: f64,
        clock_override: Option<&FormulaClock>,
        skip_triggers: bool,
    ) -> Result<RowData> {
        self.create_row_with_schema_and_options_detailed(
            schema,
            values,
            parent_id,
            sort_order,
            clock_override,
            skip_triggers,
        )
        .await
        .map(|r| r.row)
    }

    pub async fn create_row_with_schema_and_options_detailed(
        &self,
        schema: &TableSchema,
        values: &BTreeMap<String, CellValue>,
        parent_id: Option<RowId>,
        sort_order: f64,
        clock_override: Option<&FormulaClock>,
        skip_triggers: bool,
    ) -> Result<RowWriteResult> {
        if self.store.kind().is_remote() {
            let row = self
                .store
                .create_row_with_options(schema, values, parent_id, sort_order, skip_triggers)
                .await?;
            return Ok(RowWriteResult::ok(row));
        }
        let explicit_keys: HashSet<String> = values.keys().cloned().collect();
        let mut filled = values.clone();
        let clock = clock_override.cloned().unwrap_or_else(FormulaClock::now);
        self.formula
            .apply_configured_column_defaults(schema, &mut filled, &clock);
        let mut warnings = if !skip_triggers && schema_has_triggers(schema) {
            self.formula.apply_trigger_formulas_for_create(
                schema,
                &mut filled,
                &explicit_keys,
                &clock,
            )
        } else {
            Vec::new()
        };
        let row = self
            .store
            .create_row(schema, &filled, parent_id, sort_order)
            .await?;
        self.persist_trigger_warnings_audit(&schema.name, row.id, &mut warnings, None)
            .await;
        Ok(RowWriteResult::with_warnings(row, warnings))
    }

    pub async fn delete_row(
        &self,
        table: &str,
        row_id: RowId,
        policy: ChildDeletePolicy,
    ) -> Result<u64> {
        let schema = self.store.load_table_schema(table).await?;
        self.store.delete_row(&schema, row_id, policy).await
    }

    pub async fn delete_row_with_schema(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        policy: ChildDeletePolicy,
    ) -> Result<u64> {
        self.store.delete_row(schema, row_id, policy).await
    }

    pub async fn move_node(
        &self,
        table: &str,
        row_id: RowId,
        new_parent_id: Option<RowId>,
        new_sort_order: Option<f64>,
    ) -> Result<RowData> {
        let schema = self.store.load_table_schema(table).await?;
        let order = match new_sort_order {
            Some(o) => o,
            None => {
                let snap = self.store.load_table_snapshot(table).await?;
                snap.next_sort_order_for_parent(new_parent_id)
            }
        };
        self.store
            .move_node(&schema, row_id, new_parent_id, order)
            .await
    }

    pub async fn move_node_with_schema(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        new_parent_id: Option<RowId>,
        new_sort_order: f64,
    ) -> Result<RowData> {
        self.store
            .move_node(schema, row_id, new_parent_id, new_sort_order)
            .await
    }

    pub async fn move_node_with_rebalance(
        &self,
        table: &str,
        row_id: RowId,
        new_parent_id: Option<RowId>,
        plan: &SortOrderPlan,
    ) -> Result<RowData> {
        let schema = self.store.load_table_schema(table).await?;
        let (order, updates) = match plan {
            SortOrderPlan::Single(order) => (*order, &[][..]),
            SortOrderPlan::Rebalance { updates, new_order } => (*new_order, updates.as_slice()),
        };
        self.store
            .move_node_with_rebalance(&schema, row_id, new_parent_id, order, updates)
            .await
    }

    pub async fn adjust_numeric(
        &self,
        table: &str,
        row_id: RowId,
        column: &str,
        delta: f64,
        min_value: Option<f64>,
        max_value: Option<f64>,
    ) -> Result<RowData> {
        self.adjust_numeric_with_clock(table, row_id, column, delta, min_value, max_value, None)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn adjust_numeric_with_clock(
        &self,
        table: &str,
        row_id: RowId,
        column: &str,
        delta: f64,
        min_value: Option<f64>,
        max_value: Option<f64>,
        clock_override: Option<&FormulaClock>,
    ) -> Result<RowData> {
        self.adjust_numeric_with_clock_detailed(
            table,
            row_id,
            column,
            delta,
            min_value,
            max_value,
            clock_override,
        )
        .await
        .map(|r| r.row)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn adjust_numeric_with_clock_detailed(
        &self,
        table: &str,
        row_id: RowId,
        column: &str,
        delta: f64,
        min_value: Option<f64>,
        max_value: Option<f64>,
        clock_override: Option<&FormulaClock>,
    ) -> Result<RowWriteResult> {
        let schema = self.store.load_table_schema(table).await?;
        self.adjust_numeric_with_schema_and_clock_detailed(
            &schema,
            row_id,
            column,
            delta,
            min_value,
            max_value,
            clock_override,
        )
        .await
    }

    pub async fn adjust_numeric_with_schema(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        column: &str,
        delta: f64,
        min_value: Option<f64>,
        max_value: Option<f64>,
    ) -> Result<RowData> {
        self.adjust_numeric_with_schema_and_clock(
            schema, row_id, column, delta, min_value, max_value, None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn adjust_numeric_with_schema_and_clock(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        column: &str,
        delta: f64,
        min_value: Option<f64>,
        max_value: Option<f64>,
        clock_override: Option<&FormulaClock>,
    ) -> Result<RowData> {
        self.adjust_numeric_with_schema_and_clock_detailed(
            schema,
            row_id,
            column,
            delta,
            min_value,
            max_value,
            clock_override,
        )
        .await
        .map(|r| r.row)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn adjust_numeric_with_schema_and_clock_detailed(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        column: &str,
        delta: f64,
        min_value: Option<f64>,
        max_value: Option<f64>,
        clock_override: Option<&FormulaClock>,
    ) -> Result<RowWriteResult> {
        if !self.store.kind().is_remote() && schema_has_triggers(schema) {
            let col = schema.column_by_name(column).ok_or_else(|| {
                CoreError::UnknownColumn {
                    table: schema.name.clone(),
                    column: column.to_string(),
                }
            })?;
            if !matches!(col.col_type, ColType::Integer | ColType::Number) || col.is_virtual() {
                return Err(CoreError::InvalidValue {
                    column: column.to_string(),
                    expected: "integer or number column".to_string(),
                    detail: format!("cannot adjust numeric on `{}` column", col.col_type.as_str()),
                });
            }
            if !delta.is_finite() {
                return Err(CoreError::InvalidValue {
                    column: column.to_string(),
                    expected: "finite delta".to_string(),
                    detail: "delta must be finite".to_string(),
                });
            }
            if let Some(old_row) = self.store.fetch_row_by_id(schema, row_id).await? {
                let current = match old_row.values.get(column) {
                    Some(CellValue::Integer(i)) => *i as f64,
                    Some(CellValue::Number(n)) => *n,
                    _ => 0.0,
                };
                let mut next = current + delta;
                if let Some(min_v) = min_value {
                    next = next.max(min_v);
                }
                if let Some(max_v) = max_value {
                    next = next.min(max_v);
                }
                let next_cell = match col.col_type {
                    ColType::Integer => CellValue::Integer(next.round() as i64),
                    ColType::Number => CellValue::Number(next),
                    _ => unreachable!(),
                };
                let mut patch = BTreeMap::new();
                patch.insert(column.to_string(), next_cell);
                return self
                    .update_row_with_options_detailed(
                        schema,
                        row_id,
                        &patch,
                        old_row.row_version,
                        clock_override,
                        false,
                    )
                    .await;
            }
        }
        let row = self
            .store
            .adjust_numeric(schema, row_id, column, delta, min_value, max_value)
            .await?;
        Ok(RowWriteResult::ok(row))
    }

    /// Validate syntax, verify DAG has no cycles, dry-run on sample rows, and only then persist
    /// the formula column to `teabloom_meta.columns`.
    pub async fn upsert_formula_column(
        &self,
        table: &str,
        name: &str,
        display_name: &str,
        formula_expr: &str,
        unit: Option<String>,
    ) -> Result<UpsertFormulaResult> {
        let (snapshot, ref_index, _) = self.load_evaluated_snapshot(table).await?;

        if let Some(existing) = snapshot.schema.column_by_name(name)
            && !existing.is_formula
        {
            return Err(CoreError::ConstraintViolation(format!(
                "column `{name}` in table `{table}` is a physical column, not a formula column"
            )));
        }

        let candidate_id = snapshot
            .schema
            .column_by_name(name)
            .map(|c| c.id)
            .unwrap_or(-1);
        let candidate = ColumnSchema {
            id: candidate_id,
            table_id: snapshot.schema.id,
            name: name.to_string(),
            display_name: display_name.to_string(),
            col_type: ColType::Formula,
            is_formula: true,
            formula_expr: Some(formula_expr.to_string()),
            formula_version: 1,
            options: ColumnOptions {
                unit: unit.clone(),
                ..Default::default()
            },
            width_px: 120.0,
            position: snapshot.schema.columns.len() as i32,
        };

        let samples = self
            .formula
            .validate_and_dry_run(&snapshot.schema, &candidate, &snapshot, &ref_index, 5)?;

        let saved = self
            .store
            .upsert_formula_column(table, name, display_name, formula_expr, unit)
            .await?;

        let sample_preview = samples
            .into_iter()
            .map(|(rid, val)| (rid, val.to_plain_json()))
            .collect();

        Ok(UpsertFormulaResult {
            column: saved,
            sample_preview,
        })
    }

    /// Evaluate all QuickJS formulas on `table` and return computed cell values keyed by
    /// `row_id -> col_name -> CellValue`. If `row_ids` is non-empty, filters the returned map
    /// to those rows (still evaluating full table dependencies accurately).
    pub async fn evaluate_table_formulas(
        &self,
        table: &str,
        row_ids: &[RowId],
    ) -> Result<BTreeMap<RowId, BTreeMap<String, CellValue>>> {
        let (snapshot, _, _) = self.load_evaluated_snapshot(table).await?;
        let col_names: HashMap<i64, &str> = snapshot
            .schema
            .columns
            .iter()
            .map(|c| (c.id, c.name.as_str()))
            .collect();
        let filter_set: Option<HashSet<RowId>> = if row_ids.is_empty() {
            None
        } else {
            Some(row_ids.iter().copied().collect())
        };

        let mut computed: BTreeMap<RowId, BTreeMap<String, CellValue>> = BTreeMap::new();
        for (&(row_id, col_id), value) in &snapshot.computed {
            if let Some(ref allowed) = filter_set
                && !allowed.contains(&row_id)
            {
                continue;
            }
            if let Some(&col_name) = col_names.get(&col_id) {
                computed
                    .entry(row_id)
                    .or_default()
                    .insert(col_name.to_string(), value.clone());
            }
        }
        Ok(computed)
    }

    /// Validate syntax, check DAG acyclicity, and dry-run a candidate formula column without
    /// persisting any schema changes.
    pub async fn preview_formula_column(
        &self,
        table: &str,
        name: &str,
        display_name: &str,
        formula_expr: &str,
        unit: Option<String>,
        sample_limit: usize,
    ) -> Result<Vec<(RowId, CellValue)>> {
        let (snapshot, ref_index, _) = self.load_evaluated_snapshot(table).await?;
        if let Some(existing) = snapshot.schema.column_by_name(name)
            && !existing.is_formula
        {
            return Err(CoreError::ConstraintViolation(format!(
                "column `{name}` in table `{table}` is a physical column, not a formula column"
            )));
        }

        let candidate_id = snapshot
            .schema
            .column_by_name(name)
            .map(|c| c.id)
            .unwrap_or(-1);
        let candidate = ColumnSchema {
            id: candidate_id,
            table_id: snapshot.schema.id,
            name: name.to_string(),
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
            position: snapshot.schema.columns.len() as i32,
        };

        self.formula.validate_and_dry_run(
            &snapshot.schema,
            &candidate,
            &snapshot,
            &ref_index,
            sample_limit.clamp(1, 50),
        )
    }

    /// Validate and preview a column `default_formula` expression via QuickJS (locally on native
    /// stores, or authoritatively via `teabloom-server` when backed by `RemoteHttpStore`).
    pub async fn preview_default_formula(
        &self,
        table: &str,
        req: &PreviewDefaultFormulaRequest,
    ) -> Result<CellValue> {
        if self.store.kind().is_remote()
            && let Some(val) = self.store.preview_default_formula(table, req).await?
        {
            return Ok(val);
        }
        let clock = FormulaClock::from_optional_local_date(req.local_date.as_deref())?;
        self.formula.evaluate_default_formula(
            &req.col_name,
            req.col_type,
            &req.options,
            &req.formula_expr,
            &clock,
        )
    }

    /// Validate (syntax, watch columns, DAG acyclicity) and preview a column `trigger_formula`
    /// expression via QuickJS (locally on native stores, or authoritatively via `teabloom-server`
    /// when backed by `RemoteHttpStore`).
    pub async fn preview_trigger_formula(
        &self,
        table: &str,
        req: &PreviewTriggerFormulaRequest,
    ) -> Result<crate::formula::TriggerEvalOutcome> {
        if self.store.kind().is_remote()
            && let Some(outcome) = self.store.preview_trigger_formula(table, req).await?
        {
            return Ok(outcome);
        }
        let mut opts = req.options.clone();
        opts.trigger_formula = Some(req.formula_expr.clone());
        crate::formula::validate_trigger_formula_static(
            &req.col_name,
            req.col_type,
            &req.formula_expr,
            &opts.trigger_watch_columns,
        )?;
        self.formula.check_syntax(req.formula_expr.trim())?;
        if let Ok(mut schema) = self.store.load_table_schema(table).await {
            if let Some(existing) = schema.columns.iter_mut().find(|c| c.name == req.col_name) {
                existing.col_type = req.col_type;
                existing.options = opts.clone();
            } else {
                schema.columns.push(ColumnSchema {
                    id: -1,
                    table_id: schema.id,
                    name: req.col_name.clone(),
                    display_name: req.col_name.clone(),
                    col_type: req.col_type,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 1,
                    options: opts.clone(),
                    width_px: 120.0,
                    position: schema.columns.len() as i32,
                });
            }
            let _ = TriggerPlan::build(&schema)?;
        }
        let clock = FormulaClock::from_optional_local_date(req.local_date.as_deref())?;
        self.formula.evaluate_trigger_formula(
            &req.col_name,
            req.col_type,
            &opts,
            &req.formula_expr,
            &req.sample_row,
            req.sample_old.as_ref(),
            &req.sample_value,
            &clock,
        )
    }

    /// Authoritatively evaluate a view/table `filter_formula` against every row of `table`.
    ///
    /// - Remote backends (`RemoteHttpStore`) delegate to `POST /api/v1/tables/{table}/evaluate-filter`.
    /// - Local backends first ensure all formula columns on `table` are fully evaluated
    ///   (so filter formulas may reference formula columns like `row.is_finished`), then run
    ///   QuickJS with `HELPER_PRELUDE` and return structured match IDs and diagnostics.
    pub async fn evaluate_filter_formula(
        &self,
        table: &str,
        req: &EvaluateFilterFormulaRequest,
    ) -> Result<EvaluateFilterFormulaResult> {
        if self.store.kind().is_remote()
            && let Some(res) = self.store.evaluate_filter_formula(table, req).await?
        {
            return Ok(res);
        }
        let clock = FormulaClock::from_optional_local_date(req.local_date.as_deref())?;
        let (mut snapshot, ref_index, _) = self.load_evaluated_snapshot(table).await?;
        if req.local_date.is_some() && snapshot.schema.has_formula_columns() {
            self.formula
                .evaluate_snapshot_with_clock(&mut snapshot, &ref_index, &clock)?;
        }
        self.formula
            .evaluate_filter_formula(&snapshot, &req.formula, &clock)
    }
}

fn schema_has_triggers(schema: &TableSchema) -> bool {
    schema
        .columns
        .iter()
        .any(|c| !c.is_virtual() && c.options.has_trigger_formula())
}

fn schema_has_configured_defaults(schema: &TableSchema) -> bool {
    schema.columns.iter().any(|c| {
        !c.is_virtual()
            && (c
                .options
                .default_formula
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
                || c.options.default_value.as_ref().is_some_and(|v| !v.is_null()))
    })
}

fn parse_json_values(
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

fn resolve_projected_columns(
    schema: &TableSchema,
    explicit_columns: Option<&[String]>,
    view: Option<&ViewDef>,
) -> Result<Option<HashSet<String>>> {
    if let Some(cols) = explicit_columns {
        let mut set = HashSet::with_capacity(cols.len());
        for name in cols {
            if schema.column_by_name(name).is_none() {
                return Err(CoreError::UnknownColumn {
                    table: schema.name.clone(),
                    column: name.clone(),
                });
            }
            set.insert(name.clone());
        }
        return Ok(Some(set));
    }

    if let Some(v) = view
        && !v.config.hidden_columns.is_empty()
    {
        let hidden: HashSet<&str> = v.config.hidden_columns.iter().map(String::as_str).collect();
        let visible: HashSet<String> = schema
            .columns
            .iter()
            .filter(|c| !hidden.contains(c.name.as_str()))
            .map(|c| c.name.clone())
            .collect();
        return Ok(Some(visible));
    }

    Ok(None)
}

#[allow(clippy::too_many_arguments)]
fn should_evaluate_formulas(
    schema: &TableSchema,
    include_formulas: bool,
    projected_columns: Option<&HashSet<String>>,
    filters: Option<&serde_json::Map<String, serde_json::Value>>,
    sorts: &[SortSpec],
    view_filter_query: Option<&str>,
    view_structured_filters: Option<&crate::model::FilterGroup>,
    view_filter_formula: Option<&str>,
) -> bool {
    let formula_cols: HashSet<&str> = schema
        .columns
        .iter()
        .filter(|c| c.is_formula)
        .map(|c| c.name.as_str())
        .collect();
    if formula_cols.is_empty() {
        return false;
    }
    if view_filter_query.is_some_and(|q| !q.trim().is_empty()) {
        return true;
    }
    if view_filter_formula.is_some_and(|f| !f.trim().is_empty()) {
        return true;
    }
    if view_structured_filters
        .is_some_and(|fg| crate::filter::has_formula_filter_rule(schema, fg))
    {
        return true;
    }
    if sorts.iter().any(|s| {
        s.direction != crate::model::SortDirection::None
            && formula_cols.contains(s.column_name.as_str())
    }) {
        return true;
    }
    if let Some(fmap) = filters
        && fmap.keys().any(|k| formula_cols.contains(k.as_str()))
    {
        return true;
    }
    if !include_formulas {
        return false;
    }
    match projected_columns {
        Some(cols) => cols.iter().any(|c| formula_cols.contains(c.as_str())),
        None => true,
    }
}

fn validate_structured_filters(
    schema: &TableSchema,
    filters: &serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    for (col_name, expected) in filters {
        if col_name != "parent_id" && col_name != "id" && schema.column_by_name(col_name).is_none()
        {
            return Err(CoreError::UnknownColumn {
                table: schema.name.clone(),
                column: col_name.clone(),
            });
        }
        if let serde_json::Value::Object(ops) = expected {
            for op in ops.keys() {
                if !matches!(
                    op.as_str(),
                    "eq" | "ne"
                        | "contains"
                        | "starts_with"
                        | "gt"
                        | "gte"
                        | "lt"
                        | "lte"
                        | "in"
                        | "not_in"
                        | "is_null"
                ) {
                    return Err(CoreError::InvalidValue {
                        column: col_name.clone(),
                        expected: "one of eq, ne, contains, starts_with, gt, gte, lt, lte, in, not_in, is_null".to_string(),
                        detail: format!("unsupported filter operator `{op}`"),
                    });
                }
            }
        }
    }
    Ok(())
}

fn build_evaluated_row(
    snapshot: &TableSnapshot,
    row_id: RowId,
    include_formulas: bool,
    projected_columns: Option<&HashSet<String>>,
    omit_nulls: bool,
) -> Option<EvaluatedRow> {
    let row = snapshot.row(row_id)?;
    let mut values = BTreeMap::new();
    for col in &snapshot.schema.columns {
        if col.is_formula && !include_formulas {
            continue;
        }
        if let Some(cols) = projected_columns
            && !cols.contains(&col.name)
        {
            continue;
        }
        let val = snapshot.cell_value(row_id, col);
        if omit_nulls && val.is_null() {
            continue;
        }
        values.insert(col.name.clone(), val.to_plain_json());
    }
    Some(EvaluatedRow {
        id: row.id,
        parent_id: row.parent_id,
        sort_order: row.sort_order,
        row_version: row.row_version,
        values,
    })
}

fn row_matches_structured_filters(
    snapshot: &TableSnapshot,
    row_id: RowId,
    filters: &serde_json::Map<String, serde_json::Value>,
) -> bool {
    for (col_name, expected) in filters {
        if col_name == "parent_id" {
            let pid = snapshot.row(row_id).and_then(|r| r.parent_id);
            let synth = pid.map(CellValue::Integer).unwrap_or(CellValue::Null);
            if !cell_matches_filter_json(&synth, expected) {
                return false;
            }
            continue;
        }
        if col_name == "id" {
            let synth = CellValue::Integer(row_id);
            if !cell_matches_filter_json(&synth, expected) {
                return false;
            }
            continue;
        }
        let actual = snapshot.cell_value_by_name(row_id, col_name);
        if !cell_matches_filter_json(actual, expected) {
            return false;
        }
    }
    true
}

fn cell_equals_json(actual: &CellValue, expected: &serde_json::Value) -> bool {
    match expected {
        serde_json::Value::Null => actual.is_null(),
        serde_json::Value::Bool(b) => matches!(actual, CellValue::Boolean(v) if v == b),
        serde_json::Value::Number(n) => match actual {
            CellValue::Integer(i) => n.as_i64() == Some(*i) || n.as_f64() == Some(*i as f64),
            CellValue::Number(f) => n.as_f64().is_some_and(|e| (*f - e).abs() < 1e-9),
            _ => false,
        },
        serde_json::Value::String(s) => match actual {
            CellValue::Text(t) => t == s,
            CellValue::Date(d) => d.format("%Y-%m-%d").to_string() == *s,
            CellValue::Timestamp(dt) => crate::model::parse_timestamp_filter_range(s)
                .is_some_and(|range| *dt >= range.start && *dt <= range.end),
            CellValue::MultiSelect(items) => items.iter().any(|item| item == s),
            CellValue::Attachments(items) => items.iter().any(|a| a.filename == *s),
            _ => false,
        },
        serde_json::Value::Array(arr) => match actual {
            CellValue::MultiSelect(items) => {
                let expected_items: Option<Vec<&str>> =
                    arr.iter().map(|v| v.as_str()).collect();
                match expected_items {
                    Some(exp) => {
                        exp.len() == items.len()
                            && exp.iter().all(|e| items.iter().any(|i| i == e))
                    }
                    None => false,
                }
            }
            _ => false,
        },
        _ => false,
    }
}

fn compare_ordered_cell(actual: &CellValue, expected: &serde_json::Value, op: &str) -> bool {
    match actual {
        CellValue::Integer(i) => expected.as_f64().is_some_and(|e| {
            let a = *i as f64;
            match op {
                "gt" => a > e,
                "gte" => a >= e,
                "lt" => a < e,
                "lte" => a <= e,
                _ => false,
            }
        }),
        CellValue::Number(f) => expected.as_f64().is_some_and(|e| match op {
            "gt" => *f > e,
            "gte" => *f >= e,
            "lt" => *f < e,
            "lte" => *f <= e,
            _ => false,
        }),
        CellValue::Date(d) => expected
            .as_str()
            .and_then(|s| NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d").ok())
            .is_some_and(|e| match op {
                "gt" => *d > e,
                "gte" => *d >= e,
                "lt" => *d < e,
                "lte" => *d <= e,
                _ => false,
            }),
        CellValue::Timestamp(dt) => expected
            .as_str()
            .and_then(crate::model::parse_timestamp_filter_range)
            .is_some_and(|range| match op {
                "gt" => *dt > range.end,
                "gte" => *dt >= range.start,
                "lt" => *dt < range.start,
                "lte" => *dt <= range.end,
                _ => false,
            }),
        _ => false,
    }
}

fn cell_matches_filter_json(actual: &CellValue, expected: &serde_json::Value) -> bool {
    match expected {
        serde_json::Value::Null
        | serde_json::Value::Bool(_)
        | serde_json::Value::Number(_) => cell_equals_json(actual, expected),
        serde_json::Value::String(s) => {
            let needle = s.to_lowercase();
            match actual {
                CellValue::Text(t) => t.to_lowercase().contains(&needle),
                CellValue::Date(d) => d.format("%Y-%m-%d").to_string().contains(s),
                CellValue::MultiSelect(items) => {
                    items.iter().any(|item| item.to_lowercase() == needle)
                }
                CellValue::Attachments(items) => items
                    .iter()
                    .any(|a| a.filename.to_lowercase().contains(&needle)),
                _ => actual.display_string().to_lowercase().contains(&needle),
            }
        }
        serde_json::Value::Object(ops) => {
            // Supports operator objects: eq, ne, contains, starts_with, gt, gte, lt, lte, in, not_in, is_null.
            for (op, val) in ops {
                let ok = match op.as_str() {
                    "eq" => cell_equals_json(actual, val),
                    "ne" => !cell_equals_json(actual, val),
                    "contains" => val.as_str().is_some_and(|s| {
                        !actual.is_null()
                            && actual
                                .display_string()
                                .to_lowercase()
                                .contains(&s.to_lowercase())
                    }),
                    "starts_with" => val.as_str().is_some_and(|s| {
                        !actual.is_null()
                            && actual
                                .display_string()
                                .to_lowercase()
                                .starts_with(&s.to_lowercase())
                    }),
                    "in" => val
                        .as_array()
                        .is_some_and(|arr| arr.iter().any(|item| cell_equals_json(actual, item))),
                    "not_in" => val
                        .as_array()
                        .is_some_and(|arr| !arr.iter().any(|item| cell_equals_json(actual, item))),
                    "is_null" => val
                        .as_bool()
                        .is_some_and(|want_null| actual.is_null() == want_null),
                    "gt" | "gte" | "lt" | "lte" => compare_ordered_cell(actual, val, op.as_str()),
                    _ => false,
                };
                if !ok {
                    return false;
                }
            }
            true
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::seed::build_sample_todos_snapshot;
    use serde_json::json;

    #[test]
    fn structured_filter_eq_ne_exact_and_new_operators() {
        // Exact equality must distinguish "Done" from "Not Done".
        assert!(cell_matches_filter_json(
            &CellValue::Text("Done".into()),
            &json!({"eq": "Done"})
        ));
        assert!(!cell_matches_filter_json(
            &CellValue::Text("Not Done".into()),
            &json!({"eq": "Done"})
        ));
        assert!(cell_matches_filter_json(
            &CellValue::Text("Not Done".into()),
            &json!({"ne": "Done"})
        ));

        // Plain string still supports case-insensitive substring matching for compatibility.
        assert!(cell_matches_filter_json(
            &CellValue::Text("Not Done".into()),
            &json!("done")
        ));

        // starts_with, in, not_in, is_null
        assert!(cell_matches_filter_json(
            &CellValue::Text("Teabloom MCP".into()),
            &json!({"starts_with": "teabloom"})
        ));
        assert!(!cell_matches_filter_json(
            &CellValue::Text("Hello Teabloom".into()),
            &json!({"starts_with": "teabloom"})
        ));
        assert!(cell_matches_filter_json(
            &CellValue::Text("Doing".into()),
            &json!({"in": ["Todo", "Doing"]})
        ));
        assert!(cell_matches_filter_json(
            &CellValue::Text("Blocked".into()),
            &json!({"not_in": ["Todo", "Doing"]})
        ));
        assert!(cell_matches_filter_json(
            &CellValue::Null,
            &json!({"is_null": true})
        ));
        assert!(!cell_matches_filter_json(
            &CellValue::Text("x".into()),
            &json!({"is_null": true})
        ));

        // Date range comparisons
        let d = NaiveDate::from_ymd_opt(2026, 12, 10).unwrap();
        assert!(cell_matches_filter_json(
            &CellValue::Date(d),
            &json!({"gte": "2026-12-01", "lt": "2026-12-15"})
        ));
        assert!(!cell_matches_filter_json(
            &CellValue::Date(d),
            &json!({"gt": "2026-12-10"})
        ));
    }

    #[test]
    fn validate_filters_rejects_unknown_column_and_unknown_operator() {
        let snap = build_sample_todos_snapshot();

        let bad_col = json!({"nonexistent_col": {"eq": "x"}})
            .as_object()
            .unwrap()
            .clone();
        assert!(matches!(
            validate_structured_filters(&snap.schema, &bad_col),
            Err(CoreError::UnknownColumn { .. })
        ));

        let bad_op = json!({"status": {"regex": ".*"}})
            .as_object()
            .unwrap()
            .clone();
        assert!(matches!(
            validate_structured_filters(&snap.schema, &bad_op),
            Err(CoreError::InvalidValue { .. })
        ));

        let valid = json!({
            "parent_id": {"is_null": true},
            "status": {"in": ["Todo", "Doing"]}
        })
        .as_object()
        .unwrap()
        .clone();
        assert!(validate_structured_filters(&snap.schema, &valid).is_ok());
    }

    #[test]
    fn projection_and_omit_nulls_and_formula_skip() {
        let snap = build_sample_todos_snapshot();
        let cols = vec!["title".to_string(), "status".to_string()];
        let projected = resolve_projected_columns(&snap.schema, Some(&cols), None).unwrap();
        // Neither title nor status is a formula column, so formula evaluation can be skipped.
        assert!(!should_evaluate_formulas(
            &snap.schema,
            true,
            projected.as_ref(),
            None,
            &[],
            None,
            None,
            None,
        ));

        // Secondary sort on a formula column MUST trigger formula evaluation.
        let secondary_formula_sorts = vec![
            SortSpec {
                column_name: "status".into(),
                direction: crate::model::SortDirection::Ascending,
            },
            SortSpec {
                column_name: "progress".into(),
                direction: crate::model::SortDirection::Descending,
            },
        ];
        assert!(should_evaluate_formulas(
            &snap.schema,
            false,
            projected.as_ref(),
            None,
            &secondary_formula_sorts,
            None,
            None,
            None,
        ));

        // When a view's structured filter targets a formula column, formulas MUST be evaluated.
        let formula_filter = crate::model::FilterGroup {
            combinator: crate::model::FilterCombinator::And,
            rules: vec![crate::model::FilterRule {
                column: "progress".into(),
                op: crate::model::FilterOp::Gt,
                value: Some(serde_json::json!(50)),
                value_end: None,
            }],
        };
        assert!(should_evaluate_formulas(
            &snap.schema,
            false,
            projected.as_ref(),
            None,
            &[],
            None,
            Some(&formula_filter),
            None,
        ));
        // When a view's filter_formula is non-empty, formulas MUST be evaluated.
        assert!(should_evaluate_formulas(
            &snap.schema,
            false,
            projected.as_ref(),
            None,
            &[],
            None,
            None,
            Some("row.progress > 50"),
        ));

        let first_id = snap.tree.visible_rows[0].row_id;
        let row = build_evaluated_row(&snap, first_id, false, projected.as_ref(), true).unwrap();
        assert!(row.values.contains_key("title"));
        assert!(!row.values.contains_key("est_hours"));
        assert!(row.values.values().all(|v| !v.is_null()));
    }

    #[test]
    fn batch_ops_structural_validation_checks_refs_and_bounds() {
        use crate::model::{BatchRowOp, MAX_BATCH_ROW_OPS};
        use crate::model::validate_batch_ops_structure;

        assert!(validate_batch_ops_structure(&[]).is_err());

        // Forward ref (parent_ref referencing a client_ref declared later) must fail.
        let forward_ref = vec![
            BatchRowOp::Create {
                client_ref: Some("child".into()),
                parent_id: None,
                parent_ref: Some("parent".into()),
                sort_order: None,
                values: serde_json::Map::new(),
            },
            BatchRowOp::Create {
                client_ref: Some("parent".into()),
                parent_id: None,
                parent_ref: None,
                sort_order: None,
                values: serde_json::Map::new(),
            },
        ];
        assert!(validate_batch_ops_structure(&forward_ref).is_err());

        // Valid parent -> child chain + update by ref.
        let valid_chain = vec![
            BatchRowOp::Create {
                client_ref: Some("p".into()),
                parent_id: None,
                parent_ref: None,
                sort_order: None,
                values: serde_json::Map::new(),
            },
            BatchRowOp::Create {
                client_ref: Some("c".into()),
                parent_id: None,
                parent_ref: Some("p".into()),
                sort_order: None,
                values: serde_json::Map::new(),
            },
            BatchRowOp::Update {
                id: None,
                client_ref: Some("c".into()),
                expected_row_version: None,
                patch: serde_json::Map::new(),
            },
        ];
        assert!(validate_batch_ops_structure(&valid_chain).is_ok());

        // Too many ops rejected.
        let too_many: Vec<BatchRowOp> = (0..=MAX_BATCH_ROW_OPS)
            .map(|_| BatchRowOp::Create {
                client_ref: None,
                parent_id: None,
                parent_ref: None,
                sort_order: None,
                values: serde_json::Map::new(),
            })
            .collect();
        assert!(validate_batch_ops_structure(&too_many).is_err());
    }

    #[cfg(feature = "native")]
    async fn assert_reorder_views_contract(core: &CoreService) {
        use crate::model::{ColType, NewColumnDef, NewTableDef, ViewConfig, ViewType};

        core.create_table(&NewTableDef {
            name: "reorder_tbl".into(),
            display_name: "Reorder Table".into(),
            tree_enabled: true,
            primary_column_name: Some("title".into()),
            columns: vec![NewColumnDef {
                name: "title".into(),
                display_name: "Title".into(),
                col_type: ColType::Text,
                is_formula: false,
                formula_expr: None,
                options: Default::default(),
                width_px: 180.0,
            }],
        })
        .await
        .expect("create reorder_tbl");

        core.create_table(&NewTableDef {
            name: "other_tbl".into(),
            display_name: "Other Table".into(),
            tree_enabled: true,
            primary_column_name: Some("title".into()),
            columns: vec![NewColumnDef {
                name: "title".into(),
                display_name: "Title".into(),
                col_type: ColType::Text,
                is_formula: false,
                formula_expr: None,
                options: Default::default(),
                width_px: 180.0,
            }],
        })
        .await
        .expect("create other_tbl");

        let v1 = core
            .list_views("reorder_tbl")
            .await
            .expect("list default view")[0]
            .clone();
        let v2 = core
            .create_view("reorder_tbl", "Flat", ViewType::Grid, &ViewConfig::default())
            .await
            .expect("create v2");
        let v3 = core
            .create_view(
                "reorder_tbl",
                "Locked View",
                ViewType::TreeGrid,
                &ViewConfig {
                    locked: true,
                    ..Default::default()
                },
            )
            .await
            .expect("create locked v3");
        let other_view = core
            .list_views("other_tbl")
            .await
            .expect("list other_tbl views")[0]
            .clone();

        // Reordering including a locked view must succeed (locked only protects view config).
        let reordered = core
            .reorder_views("reorder_tbl", &[v3.id, v1.id, v2.id])
            .await
            .expect("reorder including locked view should succeed");
        let ids: Vec<i64> = reordered.iter().map(|v| v.id).collect();
        let positions: Vec<i32> = reordered.iter().map(|v| v.position).collect();
        assert_eq!(ids, vec![v3.id, v1.id, v2.id]);
        assert_eq!(positions, vec![0, 1, 2]);
        assert!(reordered[0].config.locked);

        // Verify persisted order via list_views.
        let listed = core.list_views("reorder_tbl").await.expect("list_views");
        assert_eq!(
            listed.iter().map(|v| v.id).collect::<Vec<_>>(),
            vec![v3.id, v1.id, v2.id]
        );

        // Duplicate IDs must be rejected atomically without altering existing order.
        let dup_err = core
            .reorder_views("reorder_tbl", &[v3.id, v3.id, v2.id])
            .await
            .expect_err("duplicate view_ids must fail");
        assert!(matches!(dup_err, CoreError::ConstraintViolation(_)));

        // Missing ID must be rejected.
        let missing_err = core
            .reorder_views("reorder_tbl", &[v3.id, v1.id])
            .await
            .expect_err("missing view_id must fail");
        assert!(matches!(missing_err, CoreError::ConstraintViolation(_)));

        // Extra / unknown ID must be rejected.
        let extra_err = core
            .reorder_views("reorder_tbl", &[v3.id, v1.id, v2.id, 999_999])
            .await
            .expect_err("extra view_id must fail");
        assert!(matches!(extra_err, CoreError::ConstraintViolation(_)));

        // Cross-table view ID must be rejected.
        let cross_err = core
            .reorder_views("reorder_tbl", &[v3.id, v1.id, other_view.id])
            .await
            .expect_err("cross-table view_id must fail");
        assert!(matches!(cross_err, CoreError::ConstraintViolation(_)));

        // Unknown table must return UnknownTable.
        let unknown_tbl_err = core
            .reorder_views("no_such_table", &[v1.id])
            .await
            .expect_err("unknown table must fail");
        assert!(matches!(unknown_tbl_err, CoreError::UnknownTable(_)));

        // Existing order must remain completely intact after all rejected calls.
        let after_errors = core.list_views("reorder_tbl").await.expect("list_views");
        assert_eq!(
            after_errors.iter().map(|v| v.id).collect::<Vec<_>>(),
            vec![v3.id, v1.id, v2.id]
        );
    }

    #[cfg(feature = "native")]
    #[tokio::test]
    async fn reorder_views_contract_in_memory_and_sqlite() {
        let mem = CoreService::from_store(
            crate::memory_store::InMemoryStore::new(),
            FormulaEngine::new(),
        );
        assert_reorder_views_contract(&mem).await;

        let dir = std::env::temp_dir().join(format!(
            "teabloom-reorder-views-sqlite-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("test.sqlite");
        let db_url = crate::config::TeabloomConfig::sqlite_url_for_path(&db_path);
        let sqlite_store = crate::sqlite_store::SqliteStore::connect(&db_url)
            .await
            .expect("connect_sqlite");
        let sqlite = CoreService::from_store(sqlite_store, FormulaEngine::new());
        assert_reorder_views_contract(&sqlite).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "native")]
    async fn assert_trigger_formula_contract(core: &CoreService) {
        let fixed_clock =
            FormulaClock::from_local_date(NaiveDate::from_ymd_opt(2026, 12, 28).unwrap());
        let expected_today = NaiveDate::from_ymd_opt(2026, 12, 28).unwrap();

        let schema = core
            .create_table(&NewTableDef {
                name: "trigger_tasks".into(),
                display_name: "Trigger Tasks".into(),
                tree_enabled: true,
                primary_column_name: Some("title".into()),
                columns: vec![
                    NewColumnDef {
                        name: "title".into(),
                        display_name: "Title".into(),
                        col_type: ColType::Text,
                        is_formula: false,
                        formula_expr: None,
                        options: ColumnOptions::default(),
                        width_px: 180.0,
                    },
                    NewColumnDef {
                        name: "status".into(),
                        display_name: "Status".into(),
                        col_type: ColType::SingleSelect,
                        is_formula: false,
                        formula_expr: None,
                        options: ColumnOptions {
                            choices: vec![
                                crate::model::SelectOption::new("Todo", None),
                                crate::model::SelectOption::new("Done", None),
                            ],
                            ..Default::default()
                        },
                        width_px: 120.0,
                    },
                    NewColumnDef {
                        name: "finish_date".into(),
                        display_name: "Finish Date".into(),
                        col_type: ColType::Date,
                        is_formula: false,
                        formula_expr: None,
                        options: ColumnOptions {
                            trigger_formula: Some(
                                "row.status === 'Done' ? (value ?? today()) : value".into(),
                            ),
                            trigger_watch_columns: vec!["status".into()],
                            trigger_on_create: true,
                            ..Default::default()
                        },
                        width_px: 120.0,
                    },
                    NewColumnDef {
                        name: "points".into(),
                        display_name: "Points".into(),
                        col_type: ColType::Integer,
                        is_formula: false,
                        formula_expr: None,
                        options: ColumnOptions {
                            stepper: true,
                            ..Default::default()
                        },
                        width_px: 100.0,
                    },
                    NewColumnDef {
                        name: "tier".into(),
                        display_name: "Tier".into(),
                        col_type: ColType::Text,
                        is_formula: false,
                        formula_expr: None,
                        options: ColumnOptions {
                            trigger_formula: Some(
                                "row.points >= 5 ? 'High' : 'Normal'".into(),
                            ),
                            trigger_watch_columns: vec!["points".into()],
                            trigger_on_create: false,
                            ..Default::default()
                        },
                        width_px: 100.0,
                    },
                ],
            })
            .await
            .expect("create trigger_tasks");

        // 1. Create with status=Done fires trigger_on_create (old === null)
        let done_on_create = core
            .create_row_with_schema_and_clock(
                &schema,
                &BTreeMap::from([
                    ("title".into(), CellValue::Text("Created Done".into())),
                    ("status".into(), CellValue::Text("Done".into())),
                ]),
                None,
                1000.0,
                Some(&fixed_clock),
            )
            .await
            .expect("create done row");
        assert_eq!(
            done_on_create.values.get("finish_date"),
            Some(&CellValue::Date(expected_today))
        );

        // 2. Create with status=Todo -> finish_date remains Null
        let todo_row = core
            .create_row_with_schema_and_clock(
                &schema,
                &BTreeMap::from([
                    ("title".into(), CellValue::Text("Todo Task".into())),
                    ("status".into(), CellValue::Text("Todo".into())),
                    ("points".into(), CellValue::Integer(4)),
                ]),
                None,
                2000.0,
                Some(&fixed_clock),
            )
            .await
            .expect("create todo row");
        assert!(
            todo_row
                .values
                .get("finish_date")
                .is_none_or(CellValue::is_null)
        );
        assert_eq!(todo_row.row_version, 1);

        // 3. Stale expected_row_version rejected before trigger write (anti-TOCTOU)
        let conflict = core
            .update_row_with_options(
                &schema,
                todo_row.id,
                &BTreeMap::from([("status".into(), CellValue::Text("Done".into()))]),
                999,
                Some(&fixed_clock),
                false,
            )
            .await
            .expect_err("stale version must fail");
        assert!(matches!(conflict, CoreError::VersionConflict { .. }));

        // 4. Valid update_row fires trigger in single transaction (+1 row_version only)
        let updated = core
            .update_row_with_options(
                &schema,
                todo_row.id,
                &BTreeMap::from([("status".into(), CellValue::Text("Done".into()))]),
                todo_row.row_version,
                Some(&fixed_clock),
                false,
            )
            .await
            .expect("update status to Done");
        assert_eq!(updated.row_version, todo_row.row_version + 1);
        assert_eq!(
            updated.values.get("finish_date"),
            Some(&CellValue::Date(expected_today))
        );

        // 5. Undo with skip_triggers=true restores both columns without re-triggering
        let undone = core
            .update_row_with_options(
                &schema,
                todo_row.id,
                &BTreeMap::from([
                    ("status".into(), CellValue::Text("Todo".into())),
                    ("finish_date".into(), CellValue::Null),
                ]),
                updated.row_version,
                Some(&fixed_clock),
                true,
            )
            .await
            .expect("undo with skip_triggers");
        assert_eq!(undone.values.get("status"), Some(&CellValue::Text("Todo".into())));
        assert!(
            undone
                .values
                .get("finish_date")
                .is_none_or(CellValue::is_null)
        );

        // 6. adjust_numeric stepper (4 + 1 = 5) triggers tier -> High
        let stepped = core
            .adjust_numeric_with_schema_and_clock(
                &schema,
                todo_row.id,
                "points",
                1.0,
                Some(0.0),
                None,
                Some(&fixed_clock),
            )
            .await
            .expect("adjust_numeric fires trigger");
        assert_eq!(stepped.values.get("points"), Some(&CellValue::Integer(5)));
        assert_eq!(
            stepped.values.get("tier"),
            Some(&CellValue::Text("High".into()))
        );

        // 7. drop_column safely removes watched column from dependent trigger_watch_columns
        core.drop_column("trigger_tasks", "points")
            .await
            .expect("drop watched column");
        let after_drop = core.describe_table("trigger_tasks").await.unwrap();
        let tier_col = after_drop.column_by_name("tier").unwrap();
        assert!(tier_col.options.trigger_watch_columns.is_empty());
    }

    #[cfg(feature = "native")]
    #[tokio::test]
    async fn trigger_formula_contract_in_memory_and_sqlite() {
        let mem = CoreService::from_store(
            crate::memory_store::InMemoryStore::new(),
            FormulaEngine::new(),
        );
        assert_trigger_formula_contract(&mem).await;

        let dir = std::env::temp_dir().join(format!(
            "teabloom-trigger-sqlite-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("test.sqlite");
        let db_url = crate::config::TeabloomConfig::sqlite_url_for_path(&db_path);
        let sqlite_store = crate::sqlite_store::SqliteStore::connect(&db_url)
            .await
            .expect("connect_sqlite");
        let sqlite = CoreService::from_store(sqlite_store, FormulaEngine::new());
        assert_trigger_formula_contract(&sqlite).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "native")]
    #[tokio::test]
    async fn evaluate_filter_formula_full_contract_and_tree_intersection() {
        use crate::model::{
            ColumnOptions, FilterCombinator, FilterGroup, FilterOp, FilterRule, NewColumnDef,
            NewTableDef, QueryRowsOptions, SelectOption, ViewConfig, ViewType,
        };

        let core = CoreService::from_store(
            crate::memory_store::InMemoryStore::new(),
            FormulaEngine::new(),
        );

        let schema = core
            .create_table(&NewTableDef {
                name: "ff_tasks".into(),
                display_name: "FF Tasks".into(),
                tree_enabled: true,
                primary_column_name: Some("task".into()),
                columns: vec![
                    NewColumnDef {
                        name: "task".into(),
                        display_name: "Task".into(),
                        col_type: ColType::Text,
                        is_formula: false,
                        formula_expr: None,
                        options: ColumnOptions::default(),
                        width_px: 180.0,
                    },
                    NewColumnDef {
                        name: "status".into(),
                        display_name: "Status".into(),
                        col_type: ColType::SingleSelect,
                        is_formula: false,
                        formula_expr: None,
                        options: ColumnOptions {
                            choices: vec![
                                SelectOption::new("Todo", Some("slate")),
                                SelectOption::new("Done", Some("green")),
                            ],
                            ..Default::default()
                        },
                        width_px: 120.0,
                    },
                    NewColumnDef {
                        name: "start_date".into(),
                        display_name: "Start Date".into(),
                        col_type: ColType::Date,
                        is_formula: false,
                        formula_expr: None,
                        options: ColumnOptions::default(),
                        width_px: 120.0,
                    },
                    NewColumnDef {
                        name: "score".into(),
                        display_name: "Score".into(),
                        col_type: ColType::Integer,
                        is_formula: false,
                        formula_expr: None,
                        options: ColumnOptions::default(),
                        width_px: 90.0,
                    },
                ],
            })
            .await
            .expect("create ff_tasks");

        // Add a formula column `is_finished` to verify filter formulas see computed formula columns.
        core.upsert_formula_column(
            "ff_tasks",
            "is_finished",
            "Is Finished",
            "row.status === 'Done'",
            None,
        )
        .await
        .expect("add is_finished formula column");

        // Row 1: Parent epic (Todo, 2026-11-15, score=0)
        let r1 = core
            .create_row_with_schema(
                &schema,
                &BTreeMap::from([
                    ("task".into(), CellValue::Text("Epic Alpha".into())),
                    ("status".into(), CellValue::Text("Todo".into())),
                    (
                        "start_date".into(),
                        CellValue::Date(NaiveDate::from_ymd_opt(2026, 11, 15).unwrap()),
                    ),
                    ("score".into(), CellValue::Integer(0)),
                ]),
                None,
                1000.0,
            )
            .await
            .unwrap();

        // Row 2: Child of r1 (Done, 2026-12-31, score=10, task="Ship filter")
        let r2 = core
            .create_row_with_schema(
                &schema,
                &BTreeMap::from([
                    ("task".into(), CellValue::Text("Ship filter".into())),
                    ("status".into(), CellValue::Text("Done".into())),
                    (
                        "start_date".into(),
                        CellValue::Date(NaiveDate::from_ymd_opt(2026, 12, 31).unwrap()),
                    ),
                    ("score".into(), CellValue::Integer(10)),
                ]),
                Some(r1.id),
                1000.0,
            )
            .await
            .unwrap();

        // Row 3: Sibling child of r1 (Done, 2027-01-01, score=5, task=Null -> triggers partial TypeError on .includes)
        let r3 = core
            .create_row_with_schema(
                &schema,
                &BTreeMap::from([
                    ("task".into(), CellValue::Null),
                    ("status".into(), CellValue::Text("Done".into())),
                    (
                        "start_date".into(),
                        CellValue::Date(NaiveDate::from_ymd_opt(2027, 1, 1).unwrap()),
                    ),
                    ("score".into(), CellValue::Integer(5)),
                ]),
                Some(r1.id),
                2000.0,
            )
            .await
            .unwrap();

        // Row 4: Unrelated root (Todo, 2026-12-10, score=0, task="")
        let r4 = core
            .create_row_with_schema(
                &schema,
                &BTreeMap::from([
                    ("task".into(), CellValue::Text(String::new())),
                    ("status".into(), CellValue::Text("Todo".into())),
                    (
                        "start_date".into(),
                        CellValue::Date(NaiveDate::from_ymd_opt(2026, 12, 10).unwrap()),
                    ),
                    ("score".into(), CellValue::Integer(0)),
                ]),
                None,
                2000.0,
            )
            .await
            .unwrap();

        // 1. Referencing formula column `row.is_finished` + cross-year `isSame(..., today(), 'week')`
        let res_week = core
            .evaluate_filter_formula(
                "ff_tasks",
                &EvaluateFilterFormulaRequest {
                    formula: "row.is_finished && isSame(row.start_date, today(), 'week')".into(),
                    local_date: Some("2026-12-31".into()),
                },
            )
            .await
            .expect("eval week + formula col");
        assert!(!res_week.is_formula_error());
        assert_eq!(res_week.total_rows, 4);
        assert_eq!(res_week.error_count, 0);
        assert_eq!(res_week.matched_row_ids, vec![r2.id, r3.id]);

        // 2. JS truthy/falsy semantics (`0`, `""`, `null`, `undefined`, `false` => falsy)
        let res_score = core
            .evaluate_filter_formula(
                "ff_tasks",
                &EvaluateFilterFormulaRequest {
                    formula: "row.score".into(),
                    local_date: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(res_score.matched_row_ids, vec![r2.id, r3.id]);

        let res_task = core
            .evaluate_filter_formula(
                "ff_tasks",
                &EvaluateFilterFormulaRequest {
                    formula: "row.task".into(),
                    local_date: None,
                },
            )
            .await
            .unwrap();
        // r3.task is null, r4.task is "" => both falsy!
        assert_eq!(res_task.matched_row_ids, vec![r1.id, r2.id]);

        // 3. Syntax error => structured syntax_error, is_formula_error == true, matched_set == None
        let res_syntax = core
            .evaluate_filter_formula(
                "ff_tasks",
                &EvaluateFilterFormulaRequest {
                    formula: "row.status === (".into(),
                    local_date: None,
                },
            )
            .await
            .expect("syntax error returns Ok with structured field");
        assert!(res_syntax.is_formula_error());
        assert!(res_syntax.syntax_error.is_some());
        assert!(!res_syntax.all_rows_errored);
        assert!(res_syntax.matched_set().is_none());

        // 4. Single-row runtime error (`row.task` is null on r3) => r3 is false, others still evaluated
        let res_partial = core
            .evaluate_filter_formula(
                "ff_tasks",
                &EvaluateFilterFormulaRequest {
                    formula: "row.task.includes('Ship')".into(),
                    local_date: None,
                },
            )
            .await
            .expect("partial runtime error");
        assert!(!res_partial.is_formula_error());
        assert!(!res_partial.all_rows_errored);
        assert_eq!(res_partial.matched_row_ids, vec![r2.id]);
        assert_eq!(res_partial.error_count, 1);
        let first_err = res_partial.first_error.as_ref().expect("first error sample");
        assert_eq!(first_err.row_id, r3.id);
        assert!(!first_err.message.is_empty());

        // 5. All-rows runtime error fallback (typo column -> every row throws TypeError)
        let res_all_err = core
            .evaluate_filter_formula(
                "ff_tasks",
                &EvaluateFilterFormulaRequest {
                    formula: "row.nonexistent_field.toUpperCase()".into(),
                    local_date: None,
                },
            )
            .await
            .expect("all-rows runtime error");
        assert!(res_all_err.is_formula_error());
        assert!(res_all_err.syntax_error.is_none());
        assert!(res_all_err.all_rows_errored);
        assert_eq!(res_all_err.error_count, 4);
        assert!(res_all_err.matched_row_ids.is_empty());
        assert!(res_all_err.matched_set().is_none());
        assert_eq!(res_all_err.first_error.as_ref().unwrap().row_id, r1.id);

        // 6. AND intersection with structured_filters + tree ancestor preservation
        let (mut snap, _, _) = core.load_evaluated_snapshot("ff_tasks").await.unwrap();
        snap.set_structured_filters(Some(FilterGroup {
            combinator: FilterCombinator::And,
            rules: vec![FilterRule {
                column: "score".into(),
                op: FilterOp::Gte,
                value: Some(serde_json::json!(10)),
                value_end: None,
            }],
        }));
        snap.set_formula_matched_row_ids(res_week.matched_set());
        // Formula matched [r2, r3], structured filter matched [r2] => AND intersection is [r2].
        // Tree view keeps r1 as context ancestor so r2 stays visible in hierarchy, and drops r3 & r4!
        assert_eq!(snap.matched_row_ids, vec![r2.id]);
        let vis_ids: Vec<(RowId, bool)> = snap
            .tree
            .visible_rows
            .iter()
            .map(|vr| (vr.row_id, vr.is_context_ancestor))
            .collect();
        assert_eq!(vis_ids, vec![(r1.id, true), (r2.id, false)]);

        // 7. query_rows_with_options with saved view's filter_formula produces identical matches
        let view = core
            .create_view(
                "ff_tasks",
                "High Score Finished",
                ViewType::TreeGrid,
                &ViewConfig {
                    filter_formula: Some("row.is_finished && row.score >= 10".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let qres = core
            .query_rows_with_options(
                "ff_tasks",
                &QueryRowsOptions {
                    view_id: Some(view.id),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(qres.total_matched, 1);
        assert_eq!(qres.rows[0].id, r2.id);
        let _ = r4;
    }
}
