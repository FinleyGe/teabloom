use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};
use crate::formula::{FormulaEngine, RefTableIndex};
use crate::model::{
    CellValue, ChildDeletePolicy, ColType, ColumnOptions, ColumnSchema, ColumnUpdatePatch,
    NewColumnDef, NewTableDef, RowData, RowId, SortSpec, TableSchema, TableSummary, ViewConfig,
    ViewDef, ViewType,
};
use crate::pg::PgStore;
use crate::tree::{SortOrderPlan, TableSnapshot};

/// Shared core service combining `PgStore` and `FormulaEngine` so desktop UI and MCP Server
/// produce identical schema validation, tree semantics, and QuickJS formula results.
#[derive(Clone)]
pub struct CoreService {
    store: PgStore,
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
#[async_trait]
pub trait CommandHandler: Send + Sync {
    fn id(&self) -> &'static str;
    async fn execute(
        &self,
        input: serde_json::Value,
        core: Arc<CoreService>,
    ) -> Result<serde_json::Value>;
}

impl CoreService {
    pub fn new(store: PgStore, formula: FormulaEngine) -> Self {
        Self { store, formula }
    }

    pub fn store(&self) -> &PgStore {
        &self.store
    }

    pub fn formula(&self) -> &FormulaEngine {
        &self.formula
    }

    pub async fn list_tables(&self) -> Result<Vec<TableSummary>> {
        self.store.list_tables().await
    }

    pub async fn describe_table(&self, table: &str) -> Result<TableSchema> {
        self.store.load_table_schema(table).await
    }

    pub async fn create_table(&self, def: &NewTableDef) -> Result<TableSchema> {
        // Validate any inline formula expressions before mutating the database.
        for col in &def.columns {
            if col.is_formula || col.col_type == ColType::Formula {
                let expr = col.formula_expr.as_deref().unwrap_or("").trim();
                if expr.is_empty() {
                    return Err(CoreError::FormulaError {
                        column: col.name.clone(),
                        detail: "formula expression cannot be empty".to_string(),
                    });
                }
                self.formula.check_syntax(expr)?;
            }
        }
        self.store.create_table(def).await
    }

    pub async fn add_column(&self, table: &str, def: &NewColumnDef) -> Result<ColumnSchema> {
        self.store.add_column(table, def).await
    }

    pub async fn update_column(
        &self,
        table: &str,
        column: &str,
        patch: &ColumnUpdatePatch,
    ) -> Result<ColumnSchema> {
        self.store.update_column(table, column, patch).await
    }

    pub async fn drop_column(&self, table: &str, column: &str) -> Result<()> {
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
        self.store
            .update_view(view_id, name, view_type, config)
            .await
    }

    pub async fn delete_view(&self, view_id: i64) -> Result<()> {
        self.store.delete_view(view_id).await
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

        let ref_index = RefTableIndex::from_snapshots(&ref_snapshots);
        self.formula.evaluate_snapshot(&mut snapshot, &ref_index)?;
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
        let (mut snapshot, _, _) = if include_formulas {
            self.load_evaluated_snapshot(table).await?
        } else {
            let snap = self.store.load_table_snapshot(table).await?;
            (snap, RefTableIndex::default(), HashMap::new())
        };

        if sort.is_some() {
            snapshot.set_sort(sort);
        }
        snapshot.expand_all();

        let mut matched_ids: Vec<RowId> = Vec::new();
        for vr in &snapshot.tree.visible_rows {
            if let Some(filter_map) = filters
                && !row_matches_structured_filters(&snapshot, vr.row_id, filter_map)
            {
                continue;
            }
            matched_ids.push(vr.row_id);
        }

        let total_matched = matched_ids.len();
        let capped_limit = limit.clamp(1, 500);
        let slice = matched_ids
            .into_iter()
            .skip(offset)
            .take(capped_limit)
            .filter_map(|rid| build_evaluated_row(&snapshot, rid, include_formulas))
            .collect();

        Ok(QueryRowsResult {
            table: table.to_string(),
            total_matched,
            offset,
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
        // Use PostgreSQL recursive CTE to determine the exact subtree scope, then combine with
        // full bottom-up QuickJS evaluation so parent rollups include deeper descendants too.
        let subtree_pairs = self
            .store
            .query_subtree_ids(table, root_id, max_depth)
            .await?;
        let allowed_depth: HashMap<RowId, u32> = subtree_pairs.into_iter().collect();

        let (snapshot, _, _) = if include_formulas {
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
        ) -> Option<TreeNodeResult> {
            let eval = build_evaluated_row(snap, row_id, include_formulas)?;
            let mut children = Vec::new();
            if let Some(child_ids) = snap.tree.children_by_parent.get(&Some(row_id)) {
                for &cid in child_ids {
                    if let Some(&cdepth) = allowed_depth.get(&cid)
                        && let Some(node) =
                            build_node(snap, cid, cdepth, allowed_depth, include_formulas)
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
        if let Some(rid) = root_id {
            if let Some(&d) = allowed_depth.get(&rid)
                && let Some(node) = build_node(&snapshot, rid, d, &allowed_depth, include_formulas)
            {
                roots.push(node);
            }
        } else if let Some(top_ids) = snapshot.tree.children_by_parent.get(&None) {
            for &rid in top_ids {
                if let Some(&d) = allowed_depth.get(&rid)
                    && let Some(node) =
                        build_node(&snapshot, rid, d, &allowed_depth, include_formulas)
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
        let schema = self.store.load_table_schema(table).await?;
        let typed = parse_json_values(&schema, values)?;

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

        self.store.create_row(&schema, &typed, parent_id, order).await
    }

    pub async fn update_row_json(
        &self,
        table: &str,
        row_id: RowId,
        patch: &serde_json::Map<String, serde_json::Value>,
        expected_row_version: Option<i64>,
    ) -> Result<RowData> {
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

        self.store.update_row(&schema, row_id, &typed, version).await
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
        let schema = self.store.load_table_schema(table).await?;
        self.store
            .adjust_numeric(&schema, row_id, column, delta, min_value, max_value)
            .await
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

fn build_evaluated_row(
    snapshot: &TableSnapshot,
    row_id: RowId,
    include_formulas: bool,
) -> Option<EvaluatedRow> {
    let row = snapshot.row(row_id)?;
    let mut values = BTreeMap::new();
    for col in &snapshot.schema.columns {
        if col.is_formula && !include_formulas {
            continue;
        }
        let val = snapshot.cell_value(row_id, col);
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
            match expected {
                serde_json::Value::Null => {
                    if pid.is_some() {
                        return false;
                    }
                }
                serde_json::Value::Number(n) => {
                    if pid != n.as_i64() {
                        return false;
                    }
                }
                _ => return false,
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

fn cell_matches_filter_json(actual: &CellValue, expected: &serde_json::Value) -> bool {
    match expected {
        serde_json::Value::Null => actual.is_null(),
        serde_json::Value::Bool(b) => matches!(actual, CellValue::Boolean(v) if v == b),
        serde_json::Value::Number(n) => match actual {
            CellValue::Integer(i) => n.as_i64() == Some(*i) || n.as_f64() == Some(*i as f64),
            CellValue::Number(f) => n.as_f64().is_some_and(|e| (*f - e).abs() < 1e-9),
            _ => false,
        },
        serde_json::Value::String(s) => {
            let needle = s.to_lowercase();
            match actual {
                CellValue::Text(t) => t.to_lowercase().contains(&needle),
                CellValue::Date(d) => d.format("%Y-%m-%d").to_string().contains(s),
                CellValue::MultiSelect(items) => {
                    items.iter().any(|item| item.to_lowercase() == needle)
                }
                _ => actual.display_string().to_lowercase().contains(&needle),
            }
        }
        serde_json::Value::Object(ops) => {
            // Supports operator objects like {"eq": 10, "gt": 5, "gte": 0, "lt": 100, "contains": "foo"}
            for (op, val) in ops {
                let ok = match op.as_str() {
                    "eq" => cell_matches_filter_json(actual, val),
                    "ne" => !cell_matches_filter_json(actual, val),
                    "contains" => val.as_str().is_some_and(|s| {
                        actual
                            .display_string()
                            .to_lowercase()
                            .contains(&s.to_lowercase())
                    }),
                    "gt" | "gte" | "lt" | "lte" => {
                        let a_num = match actual {
                            CellValue::Integer(i) => Some(*i as f64),
                            CellValue::Number(f) => Some(*f),
                            _ => None,
                        };
                        let e_num = val.as_f64();
                        match (a_num, e_num) {
                            (Some(a), Some(e)) => match op.as_str() {
                                "gt" => a > e,
                                "gte" => a >= e,
                                "lt" => a < e,
                                "lte" => a <= e,
                                _ => false,
                            },
                            _ => false,
                        }
                    }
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
