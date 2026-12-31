use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};

use crate::error::{CoreError, Result};
use crate::filter::{
    cell_as_f64, count_active_filter_rules, evaluate_filter_group, is_cell_empty,
};
use crate::model::{
    CellValue, ChildDeletePolicy, ColId, ColType, ColumnSchema, ColumnUpdatePatch, FilterGroup,
    GroupAggOp, GroupByConfig, RowData, RowId, SortDirection, SortSpec, TableSchema,
    resolve_updated_column_options,
};

pub const SORT_ORDER_STEP: f64 = 1000.0;
pub const MIN_SORT_ORDER_GAP: f64 = 1e-9;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibleRow {
    pub row_id: RowId,
    pub depth: u16,
    pub has_children: bool,
    pub is_expanded: bool,
    /// True when this row did not match the active filter directly, but is kept
    /// visible as dimmed hierarchy context for a matching descendant.
    pub is_context_ancestor: bool,
}

#[derive(Debug, Clone, Default)]
pub struct TreeIndex {
    pub children_by_parent: HashMap<Option<RowId>, Vec<RowId>>,
    pub expanded: HashSet<RowId>,
    pub visible_rows: Vec<VisibleRow>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SortOrderPlan {
    Single(f64),
    Rebalance {
        updates: Vec<(RowId, f64)>,
        new_order: f64,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum GroupAggValue {
    Empty,
    Count(usize),
    Sum(f64),
    Avg(f64),
}

#[derive(Debug, Clone, PartialEq)]
pub struct GroupHeaderRow {
    /// `None` represents the bottom "Uncategorized" bucket (Null or blank single-select values).
    pub key: Option<String>,
    /// Option label for named buckets (empty string for Uncategorized; UI localizes when `key.is_none()`).
    pub label: String,
    pub color: Option<String>,
    pub bg_color: Option<String>,
    pub text_color: Option<String>,
    pub row_count: usize,
    pub collapsed: bool,
    pub aggregates: BTreeMap<String, GroupAggValue>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum DisplayRow {
    GroupHeader(GroupHeaderRow),
    Data(VisibleRow),
}

#[derive(Debug, Clone)]
pub struct TableSnapshot {
    pub schema: TableSchema,
    pub rows: HashMap<RowId, RowData>,
    pub computed: HashMap<(RowId, ColId), CellValue>,
    pub tree: TreeIndex,
    pub sorts: Vec<SortSpec>,
    pub filter_query: String,
    pub structured_filters: Option<FilterGroup>,
    /// Optional row-ID allowlist produced by evaluating a view's `filter_formula` via QuickJS.
    /// Intersected (`AND`) with `structured_filters`, `filter_query`, and `foreign_key_filter`
    /// while sharing the same tree ancestor-preservation pipeline.
    pub formula_matched_row_ids: Option<HashSet<RowId>>,
    pub group_by: Option<GroupByConfig>,
    pub collapsed_groups: HashSet<Option<String>>,
    pub display_rows: Vec<DisplayRow>,
    pub matched_row_ids: Vec<RowId>,
    pub foreign_key_filter: Option<(String, RowId)>,
    /// When true, flatten tree tables into a flat list view without mutating `schema.tree_enabled`.
    pub flat_mode: bool,
    /// Monotonically incremented whenever `display_rows` is rebuilt (expand/collapse, filter, sort, group, flat mode, row edits).
    pub display_revision: u64,
}

impl TableSnapshot {
    pub fn new(schema: TableSchema, rows: Vec<RowData>) -> Self {
        let mut row_map = HashMap::with_capacity(rows.len());
        let mut parent_ids_with_children = HashSet::new();
        for mut row in rows {
            row.sync_system_timestamps(&schema);
            if let Some(pid) = row.parent_id {
                parent_ids_with_children.insert(pid);
            }
            row_map.insert(row.id, row);
        }

        // Default expansion: expand depth-0 and depth-1 parent nodes for comfortable initial overview.
        let mut expanded = HashSet::new();
        if schema.tree_enabled {
            for (&id, row) in &row_map {
                if parent_ids_with_children.contains(&id) {
                    let is_root = row.parent_id.is_none()
                        || !row_map.contains_key(&row.parent_id.unwrap());
                    let is_depth_1 = row
                        .parent_id
                        .and_then(|pid| row_map.get(&pid))
                        .is_some_and(|p| {
                            p.parent_id.is_none()
                                || !row_map.contains_key(&p.parent_id.unwrap())
                        });
                    if is_root || is_depth_1 {
                        expanded.insert(id);
                    }
                }
            }
        }

        let mut snapshot = Self {
            schema,
            rows: row_map,
            computed: HashMap::new(),
            tree: TreeIndex {
                children_by_parent: HashMap::new(),
                expanded,
                visible_rows: Vec::new(),
            },
            sorts: Vec::new(),
            filter_query: String::new(),
            structured_filters: None,
            formula_matched_row_ids: None,
            group_by: None,
            collapsed_groups: HashSet::new(),
            display_rows: Vec::new(),
            matched_row_ids: Vec::new(),
            foreign_key_filter: None,
            flat_mode: false,
            display_revision: 0,
        };
        snapshot.rebuild_index();
        snapshot
    }

    pub fn row(&self, row_id: RowId) -> Option<&RowData> {
        self.rows.get(&row_id)
    }

    /// Return the effective value for `(row_id, col)` — computed cache for formula columns,
    /// raw stored value otherwise.
    pub fn cell_value(&self, row_id: RowId, col: &ColumnSchema) -> &CellValue {
        if col.is_formula {
            self.computed
                .get(&(row_id, col.id))
                .unwrap_or(&CellValue::Null)
        } else {
            self.rows
                .get(&row_id)
                .map(|r| r.get(&col.name))
                .unwrap_or(&CellValue::Null)
        }
    }

    pub fn cell_value_by_name(&self, row_id: RowId, col_name: &str) -> &CellValue {
        if let Some(col) = self.schema.column_by_name(col_name) {
            self.cell_value(row_id, col)
        } else {
            &CellValue::Null
        }
    }

    pub fn set_foreign_key_filter(&mut self, filter: Option<(String, RowId)>) {
        if self.foreign_key_filter != filter {
            self.foreign_key_filter = filter;
            self.rebuild_visible_rows();
        }
    }

    /// Return ancestors of `row_id` ordered from immediate parent up to root (cycle-safe).
    pub fn ancestor_chain(&self, row_id: RowId) -> Vec<RowId> {
        let mut chain = Vec::new();
        let mut visited = HashSet::new();
        visited.insert(row_id);
        let mut curr = self.rows.get(&row_id).and_then(|r| r.parent_id);
        while let Some(pid) = curr {
            if !visited.insert(pid) || !self.rows.contains_key(&pid) {
                break;
            }
            chain.push(pid);
            curr = self.rows.get(&pid).and_then(|r| r.parent_id);
        }
        chain
    }

    /// Return all row IDs in post-order DFS (all descendants appear before their ancestors).
    pub fn post_order_row_ids(&self) -> Vec<RowId> {
        let mut out = Vec::with_capacity(self.rows.len());
        let mut visited = HashSet::with_capacity(self.rows.len());

        fn visit(
            row_id: RowId,
            children_map: &HashMap<Option<RowId>, Vec<RowId>>,
            visited: &mut HashSet<RowId>,
            out: &mut Vec<RowId>,
        ) {
            if !visited.insert(row_id) {
                return;
            }
            if let Some(children) = children_map.get(&Some(row_id)) {
                for &cid in children {
                    visit(cid, children_map, visited, out);
                }
            }
            out.push(row_id);
        }

        if let Some(roots) = self.tree.children_by_parent.get(&None) {
            for &rid in roots {
                visit(rid, &self.tree.children_by_parent, &mut visited, &mut out);
            }
        }
        // Cover any remaining rows (e.g. if a DB cycle somehow existed).
        let mut remaining: Vec<RowId> = self
            .rows
            .keys()
            .copied()
            .filter(|id| !visited.contains(id))
            .collect();
        remaining.sort_unstable();
        for rid in remaining {
            visit(rid, &self.tree.children_by_parent, &mut visited, &mut out);
        }
        out
    }

    pub fn visible_row(&self, row_ix: usize) -> Option<&VisibleRow> {
        self.tree.visible_rows.get(row_ix)
    }

    pub fn visible_count(&self) -> usize {
        self.tree.visible_rows.len()
    }

    pub fn display_row(&self, display_ix: usize) -> Option<&DisplayRow> {
        self.display_rows.get(display_ix)
    }

    pub fn display_count(&self) -> usize {
        self.display_rows.len()
    }

    /// Return the underlying real `VisibleRow` if `display_ix` points to a data row (returns
    /// `None` for virtual group header rows or out-of-bounds indices).
    pub fn data_row_at(&self, display_ix: usize) -> Option<&VisibleRow> {
        match self.display_rows.get(display_ix) {
            Some(DisplayRow::Data(vr)) => Some(vr),
            _ => None,
        }
    }

    pub fn display_index_of_row(&self, row_id: RowId) -> Option<usize> {
        self.display_rows.iter().position(|dr| match dr {
            DisplayRow::Data(vr) => vr.row_id == row_id,
            DisplayRow::GroupHeader(_) => false,
        })
    }

    pub fn visible_index_of_row(&self, row_id: RowId) -> Option<usize> {
        self.tree
            .visible_rows
            .iter()
            .position(|vr| vr.row_id == row_id)
    }

    pub fn matched_count(&self) -> usize {
        self.matched_row_ids.len()
    }

    pub fn total_rows(&self) -> usize {
        self.rows.len()
    }

    /// Returns the active grouping column if `group_by` references an existing `SingleSelect`
    /// column. Automatically falls back to `None` on schema drift (dropped or re-typed column).
    pub fn effective_group_by_column(&self) -> Option<&ColumnSchema> {
        let gb = self.group_by.as_ref()?;
        self.schema
            .column_by_name(&gb.column)
            .filter(|c| c.col_type == ColType::SingleSelect)
    }

    pub fn is_grouped(&self) -> bool {
        self.effective_group_by_column().is_some()
    }

    /// True when the active view should render as a tree hierarchy.
    /// Per Gate 1 decision 1A, enabling Group By flattens rows without mutating `schema.tree_enabled`.
    pub fn is_tree_view(&self) -> bool {
        self.schema.tree_enabled && !self.flat_mode && !self.is_grouped()
    }

    pub fn set_flat_mode(&mut self, flat: bool) {
        if self.flat_mode != flat {
            self.flat_mode = flat;
            self.rebuild_index();
        }
    }

    pub fn set_structured_filters(&mut self, filters: Option<FilterGroup>) {
        if self.structured_filters != filters {
            self.structured_filters = filters;
            self.rebuild_visible_rows();
        }
    }

    pub fn set_formula_matched_row_ids(&mut self, matched: Option<HashSet<RowId>>) {
        if self.formula_matched_row_ids != matched {
            self.formula_matched_row_ids = matched;
            self.rebuild_visible_rows();
        }
    }

    pub fn set_group_by(&mut self, group_by: Option<GroupByConfig>) {
        if self.group_by != group_by {
            let prev_col = self.group_by.as_ref().map(|g| g.column.as_str());
            let next_col = group_by.as_ref().map(|g| g.column.as_str());
            if prev_col != next_col {
                self.collapsed_groups.clear();
            }
            self.group_by = group_by;
            self.rebuild_index();
        }
    }

    pub fn toggle_group_collapsed(&mut self, key: &Option<String>) {
        if !self.is_grouped() {
            return;
        }
        if !self.collapsed_groups.remove(key) {
            self.collapsed_groups.insert(key.clone());
        }
        self.rebuild_visible_rows();
    }

    pub fn toggle_expand(&mut self, row_id: RowId) {
        if !self.is_tree_view() {
            return;
        }
        if !self.tree.expanded.remove(&row_id) {
            self.tree.expanded.insert(row_id);
        }
        self.rebuild_visible_rows();
    }

    pub fn set_expanded(&mut self, row_id: RowId, expanded: bool) {
        if !self.is_tree_view() {
            return;
        }
        if expanded {
            self.tree.expanded.insert(row_id);
        } else {
            self.tree.expanded.remove(&row_id);
        }
        self.rebuild_visible_rows();
    }

    pub fn expand_all(&mut self) {
        if self.is_grouped() {
            self.collapsed_groups.clear();
            self.rebuild_visible_rows();
            return;
        }
        if !self.is_tree_view() {
            return;
        }
        for (&parent_opt, children) in &self.tree.children_by_parent {
            if let Some(pid) = parent_opt
                && !children.is_empty()
            {
                self.tree.expanded.insert(pid);
            }
        }
        self.rebuild_visible_rows();
    }

    pub fn collapse_all(&mut self) {
        if self.is_grouped() {
            for dr in &self.display_rows {
                if let DisplayRow::GroupHeader(h) = dr {
                    self.collapsed_groups.insert(h.key.clone());
                }
            }
            self.rebuild_visible_rows();
            return;
        }
        self.tree.expanded.clear();
        self.rebuild_visible_rows();
    }

    pub fn set_sort(&mut self, sort: Option<SortSpec>) {
        self.set_sorts(sort.into_iter().collect());
    }

    pub fn set_sorts(&mut self, sorts: Vec<SortSpec>) {
        self.sorts = crate::model::normalize_sort_specs(sorts);
        self.rebuild_index();
    }

    pub fn active_sorts(&self) -> &[SortSpec] {
        &self.sorts
    }

    pub fn set_filter(&mut self, query: impl Into<String>) {
        let next = query.into();
        if self.filter_query != next {
            self.filter_query = next;
            self.rebuild_visible_rows();
        }
    }

    pub fn upsert_row(&mut self, mut row: RowData) {
        row.sync_system_timestamps(&self.schema);
        if let Some(pid) = row.parent_id {
            self.tree.expanded.insert(pid);
        }
        self.rows.insert(row.id, row);
        self.rebuild_index();
    }

    pub fn remove_row_local(
        &mut self,
        row_id: RowId,
        policy: ChildDeletePolicy,
    ) -> Result<usize> {
        self.remove_rows_local(&[row_id], policy)
    }

    /// Batch-remove multiple root rows from the in-memory snapshot in O(N) time with a single
    /// `rebuild_index()` pass, avoiding O(N^2 log N) UI-thread stalls when undoing large imports.
    pub fn remove_rows_local(
        &mut self,
        root_ids: &[RowId],
        policy: ChildDeletePolicy,
    ) -> Result<usize> {
        if root_ids.is_empty() {
            return Ok(0);
        }

        let mut targets: HashSet<RowId> = HashSet::with_capacity(root_ids.len());
        let mut ordered_targets: Vec<RowId> = Vec::with_capacity(root_ids.len());
        for &rid in root_ids {
            if self.rows.contains_key(&rid) && targets.insert(rid) {
                ordered_targets.push(rid);
            }
        }
        if targets.is_empty() {
            return Ok(0);
        }

        let mut children_map: HashMap<RowId, Vec<RowId>> = HashMap::new();
        for r in self.rows.values() {
            if let Some(pid) = r.parent_id {
                children_map.entry(pid).or_default().push(r.id);
            }
        }

        match policy {
            ChildDeletePolicy::Reject => {
                for &rid in &ordered_targets {
                    if let Some(kids) = children_map.get(&rid) {
                        let surviving_children =
                            kids.iter().filter(|cid| !targets.contains(cid)).count();
                        if surviving_children > 0 {
                            return Err(CoreError::HasChildren {
                                row_id: rid,
                                child_count: surviving_children,
                            });
                        }
                    }
                }
                let count = targets.len();
                for id in &targets {
                    self.rows.remove(id);
                    self.tree.expanded.remove(id);
                }
                self.computed.retain(|(rid, _), _| !targets.contains(rid));
                self.rebuild_index();
                Ok(count)
            }
            ChildDeletePolicy::Reparent => {
                // Precompute each deleted target's nearest surviving ancestor so reparenting
                // multi-node batches is order-independent and O(N).
                let mut surviving_ancestor: HashMap<RowId, Option<RowId>> =
                    HashMap::with_capacity(targets.len());
                for &rid in &ordered_targets {
                    let mut curr = self.rows.get(&rid).and_then(|r| r.parent_id);
                    let mut seen = HashSet::new();
                    seen.insert(rid);
                    while let Some(pid) = curr {
                        if !targets.contains(&pid) {
                            break;
                        }
                        if !seen.insert(pid) {
                            curr = None;
                            break;
                        }
                        curr = self.rows.get(&pid).and_then(|r| r.parent_id);
                    }
                    surviving_ancestor.insert(rid, curr);
                }

                for &rid in &ordered_targets {
                    if let Some(kids) = children_map.get(&rid) {
                        let new_parent = surviving_ancestor.get(&rid).copied().flatten();
                        for &cid in kids {
                            if !targets.contains(&cid)
                                && let Some(child) = self.rows.get_mut(&cid)
                            {
                                child.parent_id = new_parent;
                            }
                        }
                    }
                }

                let count = targets.len();
                for id in &targets {
                    self.rows.remove(id);
                    self.tree.expanded.remove(id);
                }
                self.computed.retain(|(rid, _), _| !targets.contains(rid));
                self.rebuild_index();
                Ok(count)
            }
            ChildDeletePolicy::Cascade => {
                let mut to_remove: HashSet<RowId> = HashSet::with_capacity(targets.len());
                let mut stack = ordered_targets;
                while let Some(curr) = stack.pop() {
                    if to_remove.insert(curr)
                        && let Some(kids) = children_map.get(&curr)
                    {
                        stack.extend(kids.iter().copied());
                    }
                }
                let count = to_remove.len();
                for id in &to_remove {
                    self.rows.remove(id);
                    self.tree.expanded.remove(id);
                }
                self.computed.retain(|(rid, _), _| !to_remove.contains(rid));
                self.rebuild_index();
                Ok(count)
            }
        }
    }

    /// Returns true if moving `row_id` under `new_parent_id` would create a cycle.
    pub fn would_create_cycle(&self, row_id: RowId, new_parent_id: Option<RowId>) -> bool {
        let Some(mut curr) = new_parent_id else {
            return false;
        };
        let mut visited = HashSet::new();
        while visited.insert(curr) {
            if curr == row_id {
                return true;
            }
            match self.rows.get(&curr).and_then(|r| r.parent_id) {
                Some(parent) => curr = parent,
                None => return false,
            }
        }
        false
    }

    /// Compute a sparse `sort_order` to append a new row as the last child of `parent_id`.
    pub fn next_sort_order_for_parent(&self, parent_id: Option<RowId>) -> f64 {
        self.rows
            .values()
            .filter(|r| r.parent_id == parent_id)
            .map(|r| r.sort_order)
            .fold(0.0_f64, f64::max)
            + SORT_ORDER_STEP
    }

    /// Return the natural `sort_order`-ordered sibling IDs under `parent_id`
    /// (independent of any temporary column-header sort).
    pub fn siblings_of(&self, parent_id: Option<RowId>) -> Vec<RowId> {
        let mut siblings: Vec<&RowData> = self
            .rows
            .values()
            .filter(|r| {
                let effective_parent = if self.is_tree_view() {
                    r.parent_id
                        .filter(|pid| *pid != r.id && self.rows.contains_key(pid))
                } else {
                    None
                };
                effective_parent == parent_id
            })
            .collect();
        siblings.sort_by(|a, b| {
            a.sort_order
                .total_cmp(&b.sort_order)
                .then_with(|| a.id.cmp(&b.id))
        });
        siblings.into_iter().map(|r| r.id).collect()
    }

    /// Plan moving `row_id` under `new_parent_id` right after `after_sibling`
    /// (`None` places `row_id` at the start of `new_parent_id`'s sibling list).
    /// Rejects moves that would create a parent/descendant cycle.
    pub fn plan_move_row(
        &self,
        row_id: RowId,
        new_parent_id: Option<RowId>,
        after_sibling: Option<RowId>,
    ) -> Result<SortOrderPlan> {
        if let Some(target_pid) = new_parent_id
            && self.would_create_cycle(row_id, Some(target_pid))
        {
            return Err(CoreError::CycleDetected {
                row_id,
                target_parent_id: target_pid,
            });
        }

        let mut siblings: Vec<&RowData> = self
            .rows
            .values()
            .filter(|r| r.id != row_id && r.parent_id == new_parent_id)
            .collect();
        siblings.sort_by(|a, b| {
            a.sort_order
                .total_cmp(&b.sort_order)
                .then_with(|| a.id.cmp(&b.id))
        });

        if siblings.is_empty() {
            return Ok(SortOrderPlan::Single(SORT_ORDER_STEP));
        }

        let insert_idx = match after_sibling {
            None => 0,
            Some(after_id) => siblings
                .iter()
                .position(|r| r.id == after_id)
                .map(|pos| pos + 1)
                .unwrap_or(siblings.len()),
        };

        if insert_idx == 0 {
            let first = siblings[0].sort_order;
            let candidate = first - SORT_ORDER_STEP;
            if (first - candidate).abs() >= MIN_SORT_ORDER_GAP {
                return Ok(SortOrderPlan::Single(candidate));
            }
        } else if insert_idx >= siblings.len() {
            let last = siblings[siblings.len() - 1].sort_order;
            return Ok(SortOrderPlan::Single(last + SORT_ORDER_STEP));
        } else {
            let prev = siblings[insert_idx - 1].sort_order;
            let next = siblings[insert_idx].sort_order;
            let gap = next - prev;
            if gap >= MIN_SORT_ORDER_GAP * 2.0 {
                return Ok(SortOrderPlan::Single(prev + gap * 0.5));
            }
        }

        let mut updates = Vec::with_capacity(siblings.len());
        let mut new_order = SORT_ORDER_STEP;
        let mut slot = 1usize;
        for (idx, sib) in siblings.iter().enumerate() {
            if idx == insert_idx {
                new_order = (slot as f64) * SORT_ORDER_STEP;
                slot += 1;
            }
            updates.push((sib.id, (slot as f64) * SORT_ORDER_STEP));
            slot += 1;
        }
        if insert_idx >= siblings.len() {
            new_order = (slot as f64) * SORT_ORDER_STEP;
        }
        Ok(SortOrderPlan::Rebalance { updates, new_order })
    }

    /// Apply a planned node move (and any sibling rebalance) directly to the in-memory snapshot.
    pub fn apply_move_local(
        &mut self,
        row_id: RowId,
        new_parent_id: Option<RowId>,
        plan: &SortOrderPlan,
    ) -> Result<()> {
        if let Some(target_pid) = new_parent_id
            && self.would_create_cycle(row_id, Some(target_pid))
        {
            return Err(CoreError::CycleDetected {
                row_id,
                target_parent_id: target_pid,
            });
        }
        let new_order = match plan {
            SortOrderPlan::Single(order) => *order,
            SortOrderPlan::Rebalance { updates, new_order } => {
                for &(sib_id, sib_order) in updates {
                    if let Some(sib) = self.rows.get_mut(&sib_id) {
                        sib.sort_order = sib_order;
                    }
                }
                *new_order
            }
        };
        let row = self.rows.get_mut(&row_id).ok_or_else(|| {
            CoreError::ConstraintViolation(format!("row {row_id} not found in snapshot"))
        })?;
        row.parent_id = new_parent_id;
        row.sort_order = new_order;
        row.row_version += 1;
        row.updated_at = chrono::Utc::now();
        row.sync_system_timestamps(&self.schema);
        if let Some(pid) = new_parent_id {
            self.tree.expanded.insert(pid);
        }
        self.rebuild_index();
        Ok(())
    }

    /// Add a column to the in-memory schema (used by Demo Mode and local optimistic sync).
    pub fn add_column_local(&mut self, col: crate::model::ColumnSchema) {
        if self.schema.primary_col_id.is_none() {
            self.schema.primary_col_id = Some(col.id);
        }
        let col_type = col.col_type;
        let col_name = col.name.clone();
        self.schema.columns.push(col);
        if col_type.is_system_timestamp() {
            for row in self.rows.values_mut() {
                let ts = match col_type {
                    ColType::CreatedAt => row.created_at,
                    ColType::UpdatedAt => row.updated_at,
                    _ => unreachable!(),
                };
                row.values.insert(col_name.clone(), CellValue::Timestamp(ts));
            }
        }
        self.rebuild_index();
    }

    /// Update a column's metadata and/or type in the in-memory snapshot (Demo Mode / optimistic sync).
    pub fn update_column_local(
        &mut self,
        col_name: &str,
        patch: &ColumnUpdatePatch,
    ) -> Result<ColumnSchema> {
        let Some(pos) = self
            .schema
            .columns
            .iter()
            .position(|c| c.name == col_name)
        else {
            return Err(CoreError::UnknownColumn {
                table: self.schema.name.clone(),
                column: col_name.to_string(),
            });
        };

        let is_formula = self.schema.columns[pos].is_formula;
        let old_type = self.schema.columns[pos].col_type;
        let next_type = patch.col_type.unwrap_or(old_type);

        let next_display = match &patch.display_name {
            Some(dn) => {
                let trimmed = dn.trim();
                if trimmed.is_empty() {
                    return Err(CoreError::InvalidValue {
                        column: "display_name".to_string(),
                        expected: "non-empty string".to_string(),
                        detail: "column display name cannot be empty".to_string(),
                    });
                }
                Some(trimmed.to_string())
            }
            None => None,
        };

        let next_opts = resolve_updated_column_options(
            col_name,
            &self.schema.columns[pos].options,
            next_type,
            patch.options.as_ref(),
        )?;

        if next_type != old_type {
            if is_formula || old_type.is_virtual() || next_type.is_virtual() {
                return Err(CoreError::ConstraintViolation(
                    "cannot convert between physical, formula, and system timestamp column types"
                        .to_string(),
                ));
            }
            if old_type == ColType::Attachment && next_type != ColType::Text {
                return Err(CoreError::ConstraintViolation(
                    "attachment columns can only be converted to text (filename list)".to_string(),
                ));
            }
            if old_type != ColType::Attachment && next_type == ColType::Attachment {
                return Err(CoreError::ConstraintViolation(
                    "cannot convert an existing column into an attachment column".to_string(),
                ));
            }
            self.schema.columns[pos].col_type = next_type;
            let lossless_text_swap = matches!(
                (old_type, next_type),
                (ColType::Text, ColType::Url) | (ColType::Url, ColType::Text)
            );
            if !lossless_text_swap {
                for row in self.rows.values_mut() {
                    if let Some(val) = row.values.get(col_name) {
                        let raw = val.display_string();
                        let converted =
                            CellValue::parse_from_input(col_name, next_type, &raw, &next_opts)
                                .unwrap_or(CellValue::Null);
                        row.values.insert(col_name.to_string(), converted);
                    }
                }
            }
        }

        if let Some(dn) = next_display {
            self.schema.columns[pos].display_name = dn;
        }
        self.schema.columns[pos].options = next_opts;
        if let Some(width) = patch.width_px {
            self.schema.columns[pos].width_px = width.clamp(60.0, 1200.0);
        }

        let updated = self.schema.columns[pos].clone();
        self.rebuild_index();
        Ok(updated)
    }

    /// Restore previously deleted rows (preserving IDs and reparented children) in memory for Undo.
    pub fn restore_rows_local(
        &mut self,
        rows: &[RowData],
        reparented_children: &[(RowId, Option<RowId>, Option<RowId>)],
    ) {
        for row in rows {
            let mut cloned = row.clone();
            cloned.sync_system_timestamps(&self.schema);
            if let Some(pid) = cloned.parent_id {
                self.tree.expanded.insert(pid);
            }
            self.rows.insert(cloned.id, cloned);
        }
        for &(child_id, old_parent_id, _) in reparented_children {
            if let Some(child) = self.rows.get_mut(&child_id) {
                child.parent_id = old_parent_id;
                child.updated_at = chrono::Utc::now();
                child.sync_system_timestamps(&self.schema);
            }
            if let Some(pid) = old_parent_id {
                self.tree.expanded.insert(pid);
            }
        }
        self.rebuild_index();
    }

    /// Remove a column (physical or formula) from the in-memory schema and cached cell values.
    pub fn drop_column_local(&mut self, col_name: &str) -> Result<()> {
        if self.schema.columns.len() <= 1 {
            return Err(CoreError::ConstraintViolation(
                "cannot drop the last remaining column".to_string(),
            ));
        }
        let Some(pos) = self
            .schema
            .columns
            .iter()
            .position(|c| c.name == col_name)
        else {
            return Err(CoreError::UnknownColumn {
                table: self.schema.name.clone(),
                column: col_name.to_string(),
            });
        };
        let removed = self.schema.columns.remove(pos);
        if self.schema.primary_col_id == Some(removed.id) {
            self.schema.primary_col_id = self
                .schema
                .columns
                .iter()
                .find(|c| !c.is_virtual())
                .or_else(|| self.schema.columns.first())
                .map(|c| c.id);
        }
        if removed.is_formula {
            self.computed.retain(|(_, cid), _| *cid != removed.id);
        } else {
            for row in self.rows.values_mut() {
                row.values.remove(col_name);
            }
        }
        self.sorts.retain(|s| s.column_name != col_name);
        if let Some(group) = &mut self.structured_filters {
            group.rules.retain(|r| r.column != col_name);
            if group.rules.is_empty() {
                self.structured_filters = None;
            }
        }
        if let Some(gb) = &mut self.group_by {
            if gb.column == col_name {
                self.group_by = None;
                self.collapsed_groups.clear();
            } else {
                gb.aggregations.remove(col_name);
            }
        }
        self.rebuild_index();
        Ok(())
    }

    /// Plan a `sort_order` to insert a node under `parent_id` right after `after_sibling`
    /// (`None` inserts at the start of the sibling list). Triggers sibling rebalance if the
    /// gap between adjacent sort keys falls below `MIN_SORT_ORDER_GAP`.
    pub fn plan_insert_sort_order(
        &self,
        parent_id: Option<RowId>,
        after_sibling: Option<RowId>,
    ) -> SortOrderPlan {
        let mut siblings: Vec<&RowData> = self
            .rows
            .values()
            .filter(|r| r.parent_id == parent_id)
            .collect();
        siblings.sort_by(|a, b| {
            a.sort_order
                .total_cmp(&b.sort_order)
                .then_with(|| a.id.cmp(&b.id))
        });

        if siblings.is_empty() {
            return SortOrderPlan::Single(SORT_ORDER_STEP);
        }

        let insert_idx = match after_sibling {
            None => 0,
            Some(after_id) => siblings
                .iter()
                .position(|r| r.id == after_id)
                .map(|pos| pos + 1)
                .unwrap_or(siblings.len()),
        };

        if insert_idx == 0 {
            let first = siblings[0].sort_order;
            let candidate = first - SORT_ORDER_STEP;
            if (first - candidate).abs() >= MIN_SORT_ORDER_GAP {
                return SortOrderPlan::Single(candidate);
            }
        } else if insert_idx >= siblings.len() {
            let last = siblings[siblings.len() - 1].sort_order;
            return SortOrderPlan::Single(last + SORT_ORDER_STEP);
        } else {
            let prev = siblings[insert_idx - 1].sort_order;
            let next = siblings[insert_idx].sort_order;
            let gap = next - prev;
            if gap >= MIN_SORT_ORDER_GAP * 2.0 {
                return SortOrderPlan::Single(prev + gap * 0.5);
            }
        }

        // Rebalance all siblings cleanly with generous gaps and place the new item at `insert_idx`.
        let mut updates = Vec::with_capacity(siblings.len());
        let mut new_order = SORT_ORDER_STEP;
        let mut slot = 1usize;
        for (idx, sib) in siblings.iter().enumerate() {
            if idx == insert_idx {
                new_order = (slot as f64) * SORT_ORDER_STEP;
                slot += 1;
            }
            updates.push((sib.id, (slot as f64) * SORT_ORDER_STEP));
            slot += 1;
        }
        if insert_idx >= siblings.len() {
            new_order = (slot as f64) * SORT_ORDER_STEP;
        }
        SortOrderPlan::Rebalance { updates, new_order }
    }

    pub fn rebuild_index(&mut self) {
        if self
            .schema
            .columns
            .iter()
            .any(|c| c.is_system_timestamp())
        {
            for row in self.rows.values_mut() {
                row.sync_system_timestamps(&self.schema);
            }
        }
        let mut children_by_parent: HashMap<Option<RowId>, Vec<RowId>> = HashMap::new();
        let tree_view = self.is_tree_view();
        for (&id, row) in &self.rows {
            let effective_parent = if tree_view {
                row.parent_id
                    .filter(|pid| *pid != id && self.rows.contains_key(pid))
            } else {
                None
            };
            children_by_parent
                .entry(effective_parent)
                .or_default()
                .push(id);
        }

        let active_sorts: Vec<(&ColumnSchema, crate::model::ColumnSortKey<'_>, SortDirection)> =
            self.sorts
                .iter()
                .filter(|s| s.direction != SortDirection::None)
                .filter_map(|s| {
                    self.schema.column_by_name(&s.column_name).map(|col| {
                        (col, crate::model::ColumnSortKey::for_column(col), s.direction)
                    })
                })
                .collect();
        let subtree_extrema: Vec<Option<HashMap<RowId, Option<&CellValue>>>> = active_sorts
            .iter()
            .map(|(col, sort_key, direction)| {
                if tree_view {
                    Some(compute_subtree_sort_extrema(
                        self,
                        &children_by_parent,
                        col,
                        sort_key,
                        *direction,
                    ))
                } else {
                    None
                }
            })
            .collect();
        for siblings in children_by_parent.values_mut() {
            siblings.sort_by(|a_id, b_id| {
                let a = &self.rows[a_id];
                let b = &self.rows[b_id];
                for (level_idx, (col, sort_key, direction)) in active_sorts.iter().enumerate() {
                    let va =
                        effective_sort_value(self, *a_id, col, subtree_extrema[level_idx].as_ref());
                    let vb =
                        effective_sort_value(self, *b_id, col, subtree_extrema[level_idx].as_ref());
                    let ord = sort_key.compare(va, vb, *direction);
                    if ord != Ordering::Equal {
                        return ord;
                    }
                }
                a.sort_order
                    .total_cmp(&b.sort_order)
                    .then_with(|| a.id.cmp(&b.id))
            });
        }
        drop(subtree_extrema);
        drop(active_sorts);

        self.tree.children_by_parent = children_by_parent;
        self.rebuild_visible_rows();
    }

    fn rebuild_visible_rows(&mut self) {
        self.display_revision = self.display_revision.wrapping_add(1);
        let query = self.filter_query.trim().to_lowercase();
        let has_text_filter = !query.is_empty();
        let fk_filter = self.foreign_key_filter.clone();
        let active_structured = self
            .structured_filters
            .as_ref()
            .filter(|fg| count_active_filter_rules(&self.schema, fg) > 0)
            .cloned();
        let active_formula_filter = self.formula_matched_row_ids.as_ref();
        let filter_active = has_text_filter
            || fk_filter.is_some()
            || active_structured.is_some()
            || active_formula_filter.is_some();

        let (matched, included): (HashSet<RowId>, HashSet<RowId>) = if filter_active {
            let mut matched = HashSet::new();
            for (&id, row) in &self.rows {
                let fk_ok = match &fk_filter {
                    Some((col_name, target_id)) => {
                        row.get(col_name).as_row_id() == Some(*target_id)
                    }
                    None => true,
                };
                if !fk_ok {
                    continue;
                }
                let text_ok = if has_text_filter {
                    self.schema
                        .columns
                        .iter()
                        .any(|col| self.cell_value(id, col).matches_query(&query))
                } else {
                    true
                };
                if !text_ok {
                    continue;
                }
                let formula_ok = match active_formula_filter {
                    Some(allowed) => allowed.contains(&id),
                    None => true,
                };
                if !formula_ok {
                    continue;
                }
                let structured_ok = match &active_structured {
                    Some(group) => evaluate_filter_group(self, id, group),
                    None => true,
                };
                if structured_ok {
                    matched.insert(id);
                }
            }
            let mut included = matched.clone();
            if self.is_tree_view() {
                for &id in &matched {
                    let mut curr = self.rows.get(&id).and_then(|r| r.parent_id);
                    let mut guard = HashSet::new();
                    while let Some(pid) = curr {
                        if !guard.insert(pid) || !self.rows.contains_key(&pid) {
                            break;
                        }
                        included.insert(pid);
                        curr = self.rows.get(&pid).and_then(|r| r.parent_id);
                    }
                }
            }
            (matched, included)
        } else {
            (HashSet::new(), HashSet::new())
        };

        if let Some(group_col) = self.effective_group_by_column().cloned() {
            let aggregations = self
                .group_by
                .as_ref()
                .map(|g| g.aggregations.clone())
                .unwrap_or_default();

            let mut buckets: HashMap<Option<String>, Vec<RowId>> = HashMap::new();
            if let Some(flat_ids) = self.tree.children_by_parent.get(&None) {
                for &row_id in flat_ids {
                    if filter_active && !matched.contains(&row_id) {
                        continue;
                    }
                    let key = match self.cell_value(row_id, &group_col) {
                        CellValue::Text(s) if !s.trim().is_empty() => Some(s.clone()),
                        _ => None,
                    };
                    buckets.entry(key).or_default().push(row_id);
                }
            }

            struct GroupBucket {
                key: Option<String>,
                label: String,
                color: Option<String>,
                bg_color: Option<String>,
                text_color: Option<String>,
                ids: Vec<RowId>,
            }
            let mut ordered_groups: Vec<GroupBucket> = Vec::new();

            // 1. Defined choice order.
            for choice in &group_col.options.choices {
                if let Some(ids) = buckets.remove(&Some(choice.value.clone()))
                    && !ids.is_empty()
                {
                    ordered_groups.push(GroupBucket {
                        key: Some(choice.value.clone()),
                        label: choice.value.clone(),
                        color: choice.color.clone(),
                        bg_color: choice.bg_color.clone(),
                        text_color: choice.text_color.clone(),
                        ids,
                    });
                }
            }

            // 2. Legacy/undefined values sorted lexicographically.
            let uncategorized = buckets.remove(&None);
            let mut legacy: Vec<(String, Vec<RowId>)> = buckets
                .into_iter()
                .filter_map(|(k, ids)| {
                    let label = k?;
                    if ids.is_empty() {
                        None
                    } else {
                        Some((label, ids))
                    }
                })
                .collect();
            legacy.sort_by(|a, b| a.0.cmp(&b.0));
            for (label, ids) in legacy {
                ordered_groups.push(GroupBucket {
                    key: Some(label.clone()),
                    label,
                    color: None,
                    bg_color: None,
                    text_color: None,
                    ids,
                });
            }

            // 3. Uncategorized (Null / blank) fixed at the bottom.
            if let Some(ids) = uncategorized
                && !ids.is_empty()
            {
                ordered_groups.push(GroupBucket {
                    key: None,
                    label: String::new(),
                    color: None,
                    bg_color: None,
                    text_color: None,
                    ids,
                });
            }

            let mut visible = Vec::with_capacity(self.rows.len());
            let mut display = Vec::with_capacity(self.rows.len() + ordered_groups.len());
            let mut matched_ids = Vec::with_capacity(self.rows.len());

            for GroupBucket {
                key,
                label,
                color,
                bg_color,
                text_color,
                ids,
            } in ordered_groups
            {
                let collapsed = self.collapsed_groups.contains(&key);
                let mut agg_map = BTreeMap::new();
                for (col_name, &op) in &aggregations {
                    if op == GroupAggOp::None {
                        continue;
                    }
                    let Some(col) = self.schema.column_by_name(col_name) else {
                        continue;
                    };
                    let val = self.compute_group_aggregation(&ids, col, op);
                    agg_map.insert(col_name.clone(), val);
                }

                display.push(DisplayRow::GroupHeader(GroupHeaderRow {
                    key,
                    label,
                    color,
                    bg_color,
                    text_color,
                    row_count: ids.len(),
                    collapsed,
                    aggregates: agg_map,
                }));

                for row_id in ids {
                    matched_ids.push(row_id);
                    if !collapsed {
                        let vr = VisibleRow {
                            row_id,
                            depth: 0,
                            has_children: false,
                            is_expanded: false,
                            is_context_ancestor: false,
                        };
                        visible.push(vr.clone());
                        display.push(DisplayRow::Data(vr));
                    }
                }
            }

            self.tree.visible_rows = visible;
            self.display_rows = display;
            self.matched_row_ids = matched_ids;
            return;
        }

        let mut visible = Vec::with_capacity(self.rows.len());
        let mut visited = HashSet::with_capacity(self.rows.len());
        self.flatten_subtree(
            None,
            0,
            filter_active,
            &matched,
            &included,
            &mut visited,
            &mut visible,
        );
        self.display_rows = visible.iter().cloned().map(DisplayRow::Data).collect();
        self.matched_row_ids = visible
            .iter()
            .filter(|vr| !vr.is_context_ancestor)
            .map(|vr| vr.row_id)
            .collect();
        self.tree.visible_rows = visible;
    }

    fn compute_group_aggregation(
        &self,
        row_ids: &[RowId],
        col: &ColumnSchema,
        op: GroupAggOp,
    ) -> GroupAggValue {
        match op {
            GroupAggOp::None => GroupAggValue::Empty,
            GroupAggOp::CountNonEmpty => {
                let count = row_ids
                    .iter()
                    .filter(|&&rid| {
                        let cell = self.cell_value(rid, col);
                        !is_cell_empty(cell) && !matches!(cell, CellValue::Error(_))
                    })
                    .count();
                GroupAggValue::Count(count)
            }
            GroupAggOp::Sum => {
                let mut sum = 0.0_f64;
                let mut count = 0usize;
                for &rid in row_ids {
                    if let Some(n) = cell_as_f64(self.cell_value(rid, col)) {
                        sum += n;
                        count += 1;
                    }
                }
                if count == 0 {
                    GroupAggValue::Empty
                } else {
                    GroupAggValue::Sum(sum)
                }
            }
            GroupAggOp::Avg => {
                let mut sum = 0.0_f64;
                let mut count = 0usize;
                for &rid in row_ids {
                    if let Some(n) = cell_as_f64(self.cell_value(rid, col)) {
                        sum += n;
                        count += 1;
                    }
                }
                if count == 0 {
                    GroupAggValue::Empty
                } else {
                    GroupAggValue::Avg(sum / (count as f64))
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn flatten_subtree(
        &self,
        parent_id: Option<RowId>,
        depth: u16,
        filter_active: bool,
        matched: &HashSet<RowId>,
        included: &HashSet<RowId>,
        visited: &mut HashSet<RowId>,
        out: &mut Vec<VisibleRow>,
    ) {
        let Some(children) = self.tree.children_by_parent.get(&parent_id) else {
            return;
        };

        for &row_id in children {
            if filter_active && !included.contains(&row_id) {
                continue;
            }
            if !visited.insert(row_id) {
                continue;
            }

            let child_list = self.tree.children_by_parent.get(&Some(row_id));
            let has_visible_children = match child_list {
                Some(list) if filter_active => list.iter().any(|cid| included.contains(cid)),
                Some(list) => !list.is_empty(),
                None => false,
            };

            let is_context_ancestor = filter_active && !matched.contains(&row_id);
            let is_expanded = if !self.is_tree_view() || !has_visible_children {
                false
            } else if filter_active {
                // Auto-expand ancestor paths when filtering so matched descendants are revealed.
                true
            } else {
                self.tree.expanded.contains(&row_id)
            };

            out.push(VisibleRow {
                row_id,
                depth,
                has_children: has_visible_children,
                is_expanded,
                is_context_ancestor,
            });

            if is_expanded {
                self.flatten_subtree(
                    Some(row_id),
                    depth.saturating_add(1),
                    filter_active,
                    matched,
                    included,
                    visited,
                    out,
                );
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SubtreeVisit {
    Visiting,
    Visited,
}

/// Precompute for each row the extremum valid `CellValue` across its subtree
/// (including itself) in O(N) time using an iterative post-order traversal
/// with cycle protection.
///
/// In `Ascending` order this picks the minimum valid value; in `Descending`
/// order it picks the maximum valid value (both correspond to `Ordering::Less`
/// under `ColumnSortKey::compare`).
fn compute_subtree_sort_extrema<'a>(
    snapshot: &'a TableSnapshot,
    children_by_parent: &HashMap<Option<RowId>, Vec<RowId>>,
    col: &ColumnSchema,
    sort_key: &crate::model::ColumnSortKey<'_>,
    direction: SortDirection,
) -> HashMap<RowId, Option<&'a CellValue>> {
    let mut extrema: HashMap<RowId, Option<&'a CellValue>> =
        HashMap::with_capacity(snapshot.rows.len());
    let mut state: HashMap<RowId, SubtreeVisit> = HashMap::with_capacity(snapshot.rows.len());
    let mut stack: Vec<(RowId, bool)> = Vec::new();

    for &start_id in snapshot.rows.keys() {
        if state.contains_key(&start_id) {
            continue;
        }
        stack.push((start_id, false));
        while let Some((id, expanded)) = stack.pop() {
            if !expanded {
                if state.contains_key(&id) {
                    continue;
                }
                state.insert(id, SubtreeVisit::Visiting);
                stack.push((id, true));
                if let Some(children) = children_by_parent.get(&Some(id)) {
                    for &cid in children {
                        if !state.contains_key(&cid) {
                            stack.push((cid, false));
                        }
                    }
                }
            } else {
                state.insert(id, SubtreeVisit::Visited);
                let own = snapshot.cell_value(id, col);
                let mut best: Option<&'a CellValue> = (!own.is_sort_missing()).then_some(own);
                if let Some(children) = children_by_parent.get(&Some(id)) {
                    for &cid in children {
                        if let Some(Some(child_best)) = extrema.get(&cid) {
                            best = match best {
                                None => Some(*child_best),
                                Some(curr)
                                    if sort_key.compare(child_best, curr, direction)
                                        == Ordering::Less =>
                                {
                                    Some(*child_best)
                                }
                                Some(curr) => Some(curr),
                            };
                        }
                    }
                }
                extrema.insert(id, best);
            }
        }
    }
    extrema
}

/// Resolve the effective sort key for `row_id` on `col`:
/// 1. If the row has its own valid (non-Null, non-Error) value, always use it.
/// 2. Otherwise in TreeGrid mode, fall back to the precomputed descendant extremum.
/// 3. Otherwise keep the row's own missing value (`Null` / `Error`) so it sorts strictly last.
fn effective_sort_value<'a>(
    snapshot: &'a TableSnapshot,
    row_id: RowId,
    col: &ColumnSchema,
    subtree_extrema: Option<&HashMap<RowId, Option<&'a CellValue>>>,
) -> &'a CellValue {
    let own = snapshot.cell_value(row_id, col);
    if !own.is_sort_missing() {
        return own;
    }
    if let Some(extrema) = subtree_extrema
        && let Some(Some(fallback)) = extrema.get(&row_id)
    {
        return fallback;
    }
    own
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use chrono::Utc;

    use super::*;
    use crate::model::{CellValue, ColType, ColumnOptions, ColumnSchema};

    fn test_schema(tree_enabled: bool) -> TableSchema {
        TableSchema {
            id: 1,
            name: "todos".to_string(),
            display_name: "Todos".to_string(),
            tree_enabled,
            primary_col_id: Some(1),
            columns: vec![
                ColumnSchema {
                    id: 1,
                    table_id: 1,
                    name: "title".to_string(),
                    display_name: "Title".to_string(),
                    col_type: ColType::Text,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 1,
                    options: ColumnOptions::default(),
                    width_px: 240.0,
                    position: 0,
                },
                ColumnSchema {
                    id: 2,
                    table_id: 1,
                    name: "priority".to_string(),
                    display_name: "Priority".to_string(),
                    col_type: ColType::Integer,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 1,
                    options: ColumnOptions::default(),
                    width_px: 100.0,
                    position: 1,
                },
            ],
        }
    }

    fn make_row(
        id: RowId,
        parent_id: Option<RowId>,
        sort_order: f64,
        title: &str,
        priority: i64,
    ) -> RowData {
        let mut values = BTreeMap::new();
        values.insert("title".to_string(), CellValue::Text(title.to_string()));
        values.insert("priority".to_string(), CellValue::Integer(priority));
        RowData {
            id,
            parent_id,
            sort_order,
            row_version: 1,
            values,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[test]
    fn tree_flatten_expand_and_collapse() {
        let rows = vec![
            make_row(1, None, 1000.0, "Project Alpha", 1),
            make_row(2, Some(1), 1000.0, "Design Schema", 2),
            make_row(3, Some(2), 1000.0, "Write SQL Migration", 3),
            make_row(4, None, 2000.0, "Project Beta", 1),
        ];
        let mut snap = TableSnapshot::new(test_schema(true), rows);

        // Depth 0 (1) and Depth 1 (2) are expanded by default.
        let ids: Vec<(RowId, u16)> = snap
            .tree
            .visible_rows
            .iter()
            .map(|r| (r.row_id, r.depth))
            .collect();
        assert_eq!(ids, vec![(1, 0), (2, 1), (3, 2), (4, 0)]);

        // Collapse root 1 -> hides 2 and 3.
        snap.toggle_expand(1);
        let ids: Vec<RowId> = snap.tree.visible_rows.iter().map(|r| r.row_id).collect();
        assert_eq!(ids, vec![1, 4]);

        // Expand all restores entire tree.
        snap.expand_all();
        assert_eq!(snap.visible_count(), 4);
    }

    #[test]
    fn filter_preserves_ancestors_as_context_rows() {
        let rows = vec![
            make_row(1, None, 1000.0, "Warehouse A", 1),
            make_row(2, Some(1), 1000.0, "Zone North", 2),
            make_row(3, Some(2), 1000.0, "Laser Sensor X1", 3),
            make_row(4, None, 2000.0, "Warehouse B", 1),
        ];
        let mut snap = TableSnapshot::new(test_schema(true), rows);
        snap.collapse_all();
        assert_eq!(snap.visible_count(), 2);

        snap.set_filter("laser");
        assert_eq!(snap.tree.visible_rows.len(), 3);
        assert_eq!(snap.tree.visible_rows[0].row_id, 1);
        assert!(snap.tree.visible_rows[0].is_context_ancestor);
        assert_eq!(snap.tree.visible_rows[1].row_id, 2);
        assert!(snap.tree.visible_rows[1].is_context_ancestor);
        assert_eq!(snap.tree.visible_rows[2].row_id, 3);
        assert!(!snap.tree.visible_rows[2].is_context_ancestor);
    }

    #[test]
    fn sibling_sort_keeps_hierarchy_intact() {
        let rows = vec![
            make_row(1, None, 1000.0, "Zebra Root", 10),
            make_row(2, Some(1), 1000.0, "Child B", 2),
            make_row(3, Some(1), 2000.0, "Child A", 1),
            make_row(4, None, 2000.0, "Alpha Root", 5),
        ];
        let mut snap = TableSnapshot::new(test_schema(true), rows);
        snap.set_sort(Some(SortSpec {
            column_name: "title".to_string(),
            direction: SortDirection::Ascending,
        }));

        let ids: Vec<(RowId, u16)> = snap
            .tree
            .visible_rows
            .iter()
            .map(|r| (r.row_id, r.depth))
            .collect();
        assert_eq!(ids, vec![(4, 0), (1, 0), (3, 1), (2, 1)]);
    }

    #[test]
    fn cycle_detection_rejects_self_and_descendants() {
        let rows = vec![
            make_row(1, None, 1000.0, "Root", 1),
            make_row(2, Some(1), 1000.0, "Child", 1),
            make_row(3, Some(2), 1000.0, "Grandchild", 1),
            make_row(4, None, 2000.0, "Other", 1),
        ];
        let snap = TableSnapshot::new(test_schema(true), rows);

        assert!(snap.would_create_cycle(1, Some(1)));
        assert!(snap.would_create_cycle(1, Some(2)));
        assert!(snap.would_create_cycle(1, Some(3)));
        assert!(!snap.would_create_cycle(1, Some(4)));
        assert!(!snap.would_create_cycle(3, None));
    }

    #[test]
    fn sort_order_midpoint_and_rebalance() {
        let rows = vec![
            make_row(1, None, 1000.0, "A", 1),
            make_row(2, None, 2000.0, "B", 1),
        ];
        let snap = TableSnapshot::new(test_schema(true), rows);
        assert_eq!(
            snap.plan_insert_sort_order(None, Some(1)),
            SortOrderPlan::Single(1500.0)
        );

        // Tight gap triggers rebalance.
        let tight_rows = vec![
            make_row(1, None, 1000.0, "A", 1),
            make_row(2, None, 1000.0 + 1e-10, "B", 1),
        ];
        let tight_snap = TableSnapshot::new(test_schema(true), tight_rows);
        match tight_snap.plan_insert_sort_order(None, Some(1)) {
            SortOrderPlan::Rebalance { updates, new_order } => {
                assert_eq!(updates, vec![(1, 1000.0), (2, 3000.0)]);
                assert_eq!(new_order, 2000.0);
            }
            other => panic!("expected Rebalance, got {other:?}"),
        }
    }

    #[test]
    fn delete_policies_behave_as_specified() {
        let rows = vec![
            make_row(1, None, 1000.0, "Root", 1),
            make_row(2, Some(1), 1000.0, "Child", 1),
            make_row(3, Some(2), 1000.0, "Leaf", 1),
        ];

        // Reject fails when children exist.
        let mut s1 = TableSnapshot::new(test_schema(true), rows.clone());
        assert!(matches!(
            s1.remove_row_local(1, ChildDeletePolicy::Reject),
            Err(CoreError::HasChildren {
                row_id: 1,
                child_count: 1
            })
        ));

        // Reparent promotes direct children to grandparent.
        let mut s2 = TableSnapshot::new(test_schema(true), rows.clone());
        assert_eq!(
            s2.remove_row_local(2, ChildDeletePolicy::Reparent).unwrap(),
            1
        );
        assert_eq!(s2.row(3).unwrap().parent_id, Some(1));

        // Cascade removes entire subtree.
        let mut s3 = TableSnapshot::new(test_schema(true), rows);
        assert_eq!(
            s3.remove_row_local(1, ChildDeletePolicy::Cascade).unwrap(),
            3
        );
        assert_eq!(s3.total_rows(), 0);
    }

    #[test]
    fn plan_and_apply_move_row_reorders_indents_and_rejects_cycles() {
        let rows = vec![
            make_row(1, None, 1000.0, "A", 1),
            make_row(2, None, 2000.0, "B", 2),
            make_row(3, None, 3000.0, "C", 3),
        ];
        let mut snap = TableSnapshot::new(test_schema(true), rows);

        // Move C to the start of root list (before A).
        let plan_top = snap.plan_move_row(3, None, None).unwrap();
        snap.apply_move_local(3, None, &plan_top).unwrap();
        assert_eq!(snap.siblings_of(None), vec![3, 1, 2]);

        // Indent B under A.
        let plan_indent = snap.plan_move_row(2, Some(1), None).unwrap();
        snap.apply_move_local(2, Some(1), &plan_indent).unwrap();
        assert_eq!(snap.siblings_of(None), vec![3, 1]);
        assert_eq!(snap.siblings_of(Some(1)), vec![2]);

        // Moving A under its child B must be rejected as a cycle.
        assert!(matches!(
            snap.plan_move_row(1, Some(2), None),
            Err(CoreError::CycleDetected {
                row_id: 1,
                target_parent_id: 2
            })
        ));
    }

    #[test]
    fn flat_mode_update_column_and_restore_rows_local() {
        let rows = vec![
            make_row(1, None, 1000.0, "Root", 10),
            make_row(2, Some(1), 1000.0, "Child", 20),
            make_row(3, Some(2), 1000.0, "Grandchild", 30),
        ];
        let mut snap = TableSnapshot::new(test_schema(true), rows.clone());
        assert!(snap.is_tree_view());
        assert_eq!(snap.tree.visible_rows[2].depth, 2);

        // Flat mode renders all rows at depth 0 without mutating schema.tree_enabled.
        snap.set_flat_mode(true);
        assert!(!snap.is_tree_view());
        assert!(snap.schema.tree_enabled);
        assert!(snap.tree.visible_rows.iter().all(|v| v.depth == 0));

        // Update column display name and type in memory.
        let updated = snap
            .update_column_local(
                "priority",
                &ColumnUpdatePatch {
                    display_name: Some("Score".to_string()),
                    col_type: Some(ColType::Number),
                    options: None,
                    width_px: Some(140.0),
                },
            )
            .unwrap();
        assert_eq!(updated.display_name, "Score");
        assert_eq!(updated.col_type, ColType::Number);
        assert_eq!(snap.row(1).unwrap().get("priority"), &CellValue::Number(10.0));

        // Delete with Cascade and restore with original IDs.
        snap.set_flat_mode(false);
        let saved: Vec<RowData> = vec![
            snap.row(2).unwrap().clone(),
            snap.row(3).unwrap().clone(),
        ];
        snap.remove_row_local(2, ChildDeletePolicy::Cascade).unwrap();
        assert_eq!(snap.total_rows(), 1);
        snap.restore_rows_local(&saved, &[]);
        assert_eq!(snap.total_rows(), 3);
        assert_eq!(snap.row(3).unwrap().parent_id, Some(2));
    }

    #[test]
    fn remove_rows_local_handles_multi_root_policies_and_large_batch() {
        let rows = vec![
            make_row(1, None, 1000.0, "Root A", 1),
            make_row(2, Some(1), 1000.0, "Child A1", 2),
            make_row(3, Some(2), 1000.0, "Leaf A1a", 3),
            make_row(4, None, 2000.0, "Root B", 4),
            make_row(5, Some(4), 1000.0, "Child B1", 5),
        ];

        // Reject fails atomically without mutating snapshot if any target has surviving children.
        let mut s_reject = TableSnapshot::new(test_schema(true), rows.clone());
        assert!(matches!(
            s_reject.remove_rows_local(&[4, 2], ChildDeletePolicy::Reject),
            Err(CoreError::HasChildren {
                row_id: 4,
                child_count: 1
            })
        ));
        assert_eq!(s_reject.total_rows(), 5);
        // Reject succeeds when every child is also part of the target batch.
        assert_eq!(
            s_reject
                .remove_rows_local(&[4, 5], ChildDeletePolicy::Reject)
                .unwrap(),
            2
        );
        assert_eq!(s_reject.total_rows(), 3);

        // Reparent promotes surviving descendants past multiple deleted ancestors regardless of order.
        let mut s_reparent = TableSnapshot::new(test_schema(true), rows.clone());
        assert_eq!(
            s_reparent
                .remove_rows_local(&[2, 1], ChildDeletePolicy::Reparent)
                .unwrap(),
            2
        );
        assert_eq!(s_reparent.row(3).unwrap().parent_id, None);
        assert_eq!(s_reparent.total_rows(), 3);

        // Cascade removes all descendants of multiple roots in one pass (including duplicate/missing IDs).
        let mut s_cascade = TableSnapshot::new(test_schema(true), rows);
        assert_eq!(
            s_cascade
                .remove_rows_local(&[1, 4, 4, 999], ChildDeletePolicy::Cascade)
                .unwrap(),
            5
        );
        assert_eq!(s_cascade.total_rows(), 0);
        assert_eq!(s_cascade.visible_count(), 0);

        // 5,000-row batch removal (matching max import Undo) completes in a single O(N) rebuild.
        let bulk_rows: Vec<RowData> = (1..=5_005)
            .map(|i| make_row(i, None, (i as f64) * 1000.0, &format!("Row {i}"), i))
            .collect();
        let mut s_bulk = TableSnapshot::new(test_schema(false), bulk_rows);
        let to_undo: Vec<RowId> = (6..=5_005).collect();
        let removed = s_bulk
            .remove_rows_local(&to_undo, ChildDeletePolicy::Cascade)
            .unwrap();
        assert_eq!(removed, 5_000);
        assert_eq!(s_bulk.total_rows(), 5);
        assert_eq!(s_bulk.visible_count(), 5);
    }

    #[test]
    fn drop_column_local_prunes_active_view_state_and_protects_last_column() {
        #[cfg(feature = "native")]
        use crate::formula::FormulaEngine;
        use crate::model::{
            ColumnOptions, FilterCombinator, FilterGroup, FilterOp, FilterRule, GroupAggOp,
            GroupByConfig, SortDirection, SortSpec,
        };

        let mut schema = test_schema(true);
        schema.columns.push(ColumnSchema {
            id: 3,
            table_id: 1,
            name: "status".to_string(),
            display_name: "Status".to_string(),
            col_type: ColType::SingleSelect,
            is_formula: false,
            formula_expr: None,
            formula_version: 0,
            options: ColumnOptions::default(),
            width_px: 120.0,
            position: 2,
        });
        schema.columns.push(ColumnSchema {
            id: 4,
            table_id: 1,
            name: "double_pts".to_string(),
            display_name: "Double".to_string(),
            col_type: ColType::Formula,
            is_formula: true,
            formula_expr: Some("(row.priority || 0) * 2".to_string()),
            formula_version: 1,
            options: ColumnOptions::default(),
            width_px: 120.0,
            position: 3,
        });

        let mut r1 = make_row(1, None, 1000.0, "Alpha", 10);
        r1.values
            .insert("status".to_string(), CellValue::Text("Todo".to_string()));
        let mut r2 = make_row(2, None, 2000.0, "Beta", 20);
        r2.values
            .insert("status".to_string(), CellValue::Text("Done".to_string()));

        let mut snap = TableSnapshot::new(schema, vec![r1, r2]);
        snap.sorts = vec![SortSpec {
            column_name: "status".to_string(),
            direction: SortDirection::Ascending,
        }];
        snap.structured_filters = Some(FilterGroup {
            combinator: FilterCombinator::And,
            rules: vec![FilterRule {
                column: "status".to_string(),
                op: FilterOp::Eq,
                value: Some(serde_json::json!("Todo")),
                value_end: None,
            }],
        });
        snap.group_by = Some(GroupByConfig {
            column: "status".to_string(),
            aggregations: BTreeMap::from([("priority".to_string(), GroupAggOp::Sum)]),
        });
        snap.collapsed_groups.insert(Some("Todo".to_string()));
        snap.rebuild_index();
        assert_eq!(snap.visible_count(), 0);
        assert_eq!(snap.display_count(), 1);

        // 1. Dropping `status` clears sort, structured_filters, group_by, and restores all rows.
        snap.drop_column_local("status").expect("drop status");
        assert!(snap.schema.column_by_name("status").is_none());
        assert!(snap.sorts.is_empty());
        assert!(snap.structured_filters.is_none());
        assert!(snap.group_by.is_none());
        assert!(snap.collapsed_groups.is_empty());
        assert_eq!(snap.visible_count(), 2);

        // 2. Dropping `priority` (referenced by formula `double_pts`) still allows safe formula evaluation.
        snap.drop_column_local("priority").expect("drop priority");
        #[cfg(feature = "native")]
        {
            let engine = FormulaEngine::new();
            engine
                .evaluate_snapshot(&mut snap, &crate::formula::RefTableIndex::default())
                .expect("evaluate formula after dropping referenced column");
            assert_eq!(
                snap.cell_value_by_name(1, "double_pts"),
                &CellValue::Integer(0)
            );
        }

        // 3. Dropping primary column `title` promotes the remaining column.
        snap.drop_column_local("title").expect("drop primary title");
        assert_eq!(snap.schema.columns.len(), 1);
        assert_eq!(
            snap.schema.primary_column().map(|c| c.name.as_str()),
            Some("double_pts")
        );

        // 4. Dropping the last remaining column is rejected with ConstraintViolation.
        let err = snap.drop_column_local("double_pts").unwrap_err();
        assert!(matches!(err, CoreError::ConstraintViolation(_)));
    }

    fn date_schema(tree_enabled: bool) -> TableSchema {
        TableSchema {
            id: 1,
            name: "tasks".to_string(),
            display_name: "Tasks".to_string(),
            tree_enabled,
            primary_col_id: Some(1),
            columns: vec![
                ColumnSchema {
                    id: 1,
                    table_id: 1,
                    name: "title".to_string(),
                    display_name: "Title".to_string(),
                    col_type: ColType::Text,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 1,
                    options: ColumnOptions::default(),
                    width_px: 240.0,
                    position: 0,
                },
                ColumnSchema {
                    id: 2,
                    table_id: 1,
                    name: "due_date".to_string(),
                    display_name: "Due Date".to_string(),
                    col_type: ColType::Date,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 1,
                    options: ColumnOptions::default(),
                    width_px: 120.0,
                    position: 1,
                },
                ColumnSchema {
                    id: 3,
                    table_id: 1,
                    name: "status".to_string(),
                    display_name: "Status".to_string(),
                    col_type: ColType::SingleSelect,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 1,
                    options: ColumnOptions {
                        choices: vec![crate::model::SelectOption::new("Todo", None)],
                        ..Default::default()
                    },
                    width_px: 100.0,
                    position: 2,
                },
                ColumnSchema {
                    id: 4,
                    table_id: 1,
                    name: "score_formula".to_string(),
                    display_name: "Score".to_string(),
                    col_type: ColType::Formula,
                    is_formula: true,
                    formula_expr: Some("1".to_string()),
                    formula_version: 1,
                    options: ColumnOptions::default(),
                    width_px: 100.0,
                    position: 3,
                },
            ],
        }
    }

    fn make_date_row(
        id: RowId,
        parent_id: Option<RowId>,
        sort_order: f64,
        title: &str,
        due: Option<&str>,
    ) -> RowData {
        let mut values = BTreeMap::new();
        values.insert("title".to_string(), CellValue::Text(title.to_string()));
        values.insert(
            "due_date".to_string(),
            match due {
                Some(d) => CellValue::Date(chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").unwrap()),
                None => CellValue::Null,
            },
        );
        values.insert("status".to_string(), CellValue::Text("Todo".to_string()));
        RowData {
            id,
            parent_id,
            sort_order,
            row_version: 1,
            values,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[test]
    fn tree_sort_date_asc_null_parent_uses_min_descendant_and_keeps_nulls_last() {
        // Mirrors the reported screenshot scenario:
        // - 3 roots with 2026-12-17
        // - Null parent "FastGPT-Plugin" with child 2026-12-16 -> must sort BEFORE 2026-12-17
        // - Null parent "Multi SSO" with child 2026-12-18 -> must sort AFTER 2026-12-17
        // - All-null parent + child -> must sort strictly LAST
        let rows = vec![
            make_date_row(1, None, 1000.0, "FastGPT advisories", Some("2026-12-17")),
            make_date_row(2, None, 2000.0, "Plugin Log", Some("2026-12-17")),
            make_date_row(3, None, 3000.0, "npm sdk release", Some("2026-12-17")),
            make_date_row(4, None, 4000.0, "FastGPT-Plugin", None),
            make_date_row(5, Some(4), 1000.0, "Compat Opt", Some("2026-12-16")),
            make_date_row(6, None, 5000.0, "Multi SSO", None),
            make_date_row(7, Some(6), 1000.0, "Phase 1", Some("2026-12-18")),
            make_date_row(8, None, 6000.0, "Unscheduled Parent", None),
            make_date_row(9, Some(8), 1000.0, "Unscheduled Child", None),
        ];
        let mut snap = TableSnapshot::new(date_schema(true), rows);
        snap.set_sort(Some(SortSpec {
            column_name: "due_date".to_string(),
            direction: SortDirection::Ascending,
        }));

        let ids: Vec<RowId> = snap.tree.visible_rows.iter().map(|r| r.row_id).collect();
        assert_eq!(ids, vec![4, 5, 1, 2, 3, 6, 7, 8, 9]);

        // Descending: Multi SSO (2026-12-18) -> 12-17 roots -> FastGPT-Plugin (2026-12-16) -> Unscheduled (NULLS LAST)
        snap.set_sort(Some(SortSpec {
            column_name: "due_date".to_string(),
            direction: SortDirection::Descending,
        }));
        let desc_ids: Vec<RowId> = snap.tree.visible_rows.iter().map(|r| r.row_id).collect();
        assert_eq!(desc_ids, vec![6, 7, 1, 2, 3, 4, 5, 8, 9]);
    }

    #[test]
    fn tree_sort_parent_own_value_takes_priority_over_descendants() {
        // Parent 1 has own value 2026-12-20, even though child 2 has earlier 2026-12-10.
        // Parent 3 has own value 2026-12-15.
        // In Ascending order, Parent 3 (12-15) must come before Parent 1 (12-20).
        let rows = vec![
            make_date_row(1, None, 1000.0, "Parent Own Late", Some("2026-12-20")),
            make_date_row(2, Some(1), 1000.0, "Child Early", Some("2026-12-10")),
            make_date_row(3, None, 2000.0, "Parent Mid", Some("2026-12-15")),
        ];
        let mut snap = TableSnapshot::new(date_schema(true), rows);
        snap.set_sort(Some(SortSpec {
            column_name: "due_date".to_string(),
            direction: SortDirection::Ascending,
        }));
        let asc_ids: Vec<RowId> = snap.tree.visible_rows.iter().map(|r| r.row_id).collect();
        assert_eq!(asc_ids, vec![3, 1, 2]);

        // In Descending order, Parent 1 (12-20) comes before Parent 3 (12-15).
        snap.set_sort(Some(SortSpec {
            column_name: "due_date".to_string(),
            direction: SortDirection::Descending,
        }));
        let desc_ids: Vec<RowId> = snap.tree.visible_rows.iter().map(|r| r.row_id).collect();
        assert_eq!(desc_ids, vec![1, 2, 3]);
    }

    #[test]
    fn tree_sort_multilevel_nesting_and_flat_and_group_by_nulls_last() {
        // Root 10 (Null) -> Child 11 (Null) -> Grandchild 12 (2026-12-05)
        // Root 20 (Null) -> Child 21 (2026-12-20) -> Grandchild 22 (2026-12-01)
        //   Root 20 is Null so its subtree min = 2026-12-01, subtree max = 2026-12-20!
        // Root 30 (2026-12-10)
        // Root 40 (Null)
        let rows = vec![
            make_date_row(10, None, 1000.0, "Deep Null Root", None),
            make_date_row(11, Some(10), 1000.0, "Deep Null Mid", None),
            make_date_row(12, Some(11), 1000.0, "Deep Leaf", Some("2026-12-05")),
            make_date_row(20, None, 2000.0, "Mixed Root", None),
            make_date_row(21, Some(20), 1000.0, "Mixed Mid", Some("2026-12-20")),
            make_date_row(22, Some(21), 1000.0, "Mixed Leaf", Some("2026-12-01")),
            make_date_row(30, None, 3000.0, "Direct Root", Some("2026-12-10")),
            make_date_row(40, None, 4000.0, "All Null", None),
        ];
        let mut snap = TableSnapshot::new(date_schema(true), rows);

        // TreeGrid Ascending: 20 (min 12-01) -> 10 (min 12-05) -> 30 (12-10) -> 40 (Null)
        snap.set_sort(Some(SortSpec {
            column_name: "due_date".to_string(),
            direction: SortDirection::Ascending,
        }));
        let asc_ids: Vec<RowId> = snap.tree.visible_rows.iter().map(|r| r.row_id).collect();
        assert_eq!(asc_ids, vec![20, 21, 22, 10, 11, 12, 30, 40]);

        // TreeGrid Descending: 20 (max 12-20) -> 30 (12-10) -> 10 (max 12-05) -> 40 (Null)
        snap.set_sort(Some(SortSpec {
            column_name: "due_date".to_string(),
            direction: SortDirection::Descending,
        }));
        let desc_ids: Vec<RowId> = snap.tree.visible_rows.iter().map(|r| r.row_id).collect();
        assert_eq!(desc_ids, vec![20, 21, 22, 30, 10, 11, 12, 40]);

        // Flat mode Descending: each row uses only its own value; Nulls strictly last.
        snap.set_flat_mode(true);
        let flat_desc: Vec<RowId> = snap.tree.visible_rows.iter().map(|r| r.row_id).collect();
        assert_eq!(flat_desc, vec![21, 30, 12, 22, 10, 11, 20, 40]);

        // Group By Descending: within group, Nulls strictly last.
        snap.set_flat_mode(false);
        snap.set_group_by(Some(GroupByConfig {
            column: "status".to_string(),
            aggregations: BTreeMap::new(),
        }));
        let grouped_desc: Vec<RowId> = snap.tree.visible_rows.iter().map(|r| r.row_id).collect();
        assert_eq!(grouped_desc, vec![21, 30, 12, 22, 10, 11, 20, 40]);
    }

    #[test]
    fn sort_descending_keeps_formula_errors_and_nulls_last_and_handles_cycles() {
        let rows = vec![
            make_date_row(1, None, 1000.0, "Valid Low", None),
            make_date_row(2, None, 2000.0, "Error Row", None),
            make_date_row(3, None, 3000.0, "Null Row", None),
            make_date_row(4, None, 4000.0, "Valid High", None),
            // Dirty cycle: 5 -> 6 -> 5 (must not hang or panic)
            make_date_row(5, Some(6), 5000.0, "Cycle A", None),
            make_date_row(6, Some(5), 6000.0, "Cycle B", None),
        ];
        let mut snap = TableSnapshot::new(date_schema(true), rows);
        snap.computed.insert((1, 4), CellValue::Number(10.0));
        snap.computed.insert(
            (2, 4),
            CellValue::Error(crate::model::FormulaError::Runtime("div/0".to_string())),
        );
        snap.computed.insert((3, 4), CellValue::Null);
        snap.computed.insert((4, 4), CellValue::Number(99.0));
        snap.computed.insert((5, 4), CellValue::Null);
        snap.computed.insert((6, 4), CellValue::Number(50.0));

        snap.set_sort(Some(SortSpec {
            column_name: "score_formula".to_string(),
            direction: SortDirection::Descending,
        }));
        let root_ids: Vec<RowId> = snap
            .tree
            .children_by_parent
            .get(&None)
            .cloned()
            .unwrap_or_default();
        // Valid High (99) -> Valid Low (10) -> Error -> Null
        assert_eq!(root_ids, vec![4, 1, 2, 3]);
    }

    #[test]
    fn multi_column_sort_tree_flat_groupby_dropped_col_and_tiebreakers() {
        let mut r1 = make_date_row(1, None, 1000.0, "Alpha", Some("2026-05-02"));
        r1.values
            .insert("status".into(), CellValue::Text("Todo".into()));
        let mut r2 = make_date_row(2, None, 2000.0, "Beta", Some("2026-05-01"));
        r2.values
            .insert("status".into(), CellValue::Text("Todo".into()));
        let mut r3 = make_date_row(3, None, 3000.0, "Gamma", None);
        r3.values
            .insert("status".into(), CellValue::Text("Todo".into()));
        let mut r4 = make_date_row(4, None, 4000.0, "Delta", Some("2026-05-03"));
        r4.values
            .insert("status".into(), CellValue::Text("Done".into()));
        // Parent with null status & null due_date, whose child gives status="Todo" and due_date=2026-04-30
        let mut p5 = make_date_row(5, None, 5000.0, "Parent Fallback", None);
        p5.values.insert("status".into(), CellValue::Null);
        let mut c51 = make_date_row(51, Some(5), 1000.0, "Child Early", Some("2026-04-30"));
        c51.values
            .insert("status".into(), CellValue::Text("Todo".into()));
        // Error row on score_formula + tiebreaker rows
        let mut r6 = make_date_row(6, None, 6000.0, "Tie A", Some("2026-05-01"));
        r6.values
            .insert("status".into(), CellValue::Text("Todo".into()));

        let mut snap = TableSnapshot::new(date_schema(true), vec![r1, r2, r3, r4, p5, c51, r6]);
        snap.expand_all();

        // Include a nonexistent/dropped column at level 0 — must be silently skipped.
        snap.set_sorts(vec![
            SortSpec {
                column_name: "deleted_col".into(),
                direction: SortDirection::Ascending,
            },
            SortSpec {
                column_name: "status".into(),
                direction: SortDirection::Ascending,
            },
            SortSpec {
                column_name: "due_date".into(),
                direction: SortDirection::Ascending,
            },
        ]);

        // TreeGrid root order:
        // Option order in date_schema for `status` is ["Todo", "Done"], so "Todo" precedes "Done".
        // Within "Todo":
        //   p5 (fallback status="Todo", fallback due_date=2026-04-30) ->
        //   r2 (2026-05-01, sort_order 2000) ->
        //   r6 (2026-05-01, sort_order 6000) ->
        //   r1 (2026-05-02) ->
        //   r3 (Null due_date, NULLS LAST)
        // Followed by "Done": r4.
        let root_ids: Vec<RowId> = snap
            .tree
            .children_by_parent
            .get(&None)
            .cloned()
            .unwrap_or_default();
        assert_eq!(root_ids, vec![5, 2, 6, 1, 3, 4]);

        // Flat Grid: p5 has own status=Null so it sorts strictly last; c51 is first among "Todo".
        snap.set_flat_mode(true);
        let flat_ids: Vec<RowId> = snap.tree.visible_rows.iter().map(|r| r.row_id).collect();
        assert_eq!(flat_ids, vec![51, 2, 6, 1, 3, 4, 5]);

        // Group By `status` with multi-sort `due_date ASC, title DESC`:
        // Within "Todo" group: c51 (04-30), r6 ("Tie A" > "Beta" on 05-01), r2 ("Beta" on 05-01), r1 (05-02), r3 (Null)
        snap.set_flat_mode(false);
        snap.set_sorts(vec![
            SortSpec {
                column_name: "due_date".into(),
                direction: SortDirection::Ascending,
            },
            SortSpec {
                column_name: "title".into(),
                direction: SortDirection::Descending,
            },
        ]);
        snap.set_group_by(Some(GroupByConfig {
            column: "status".into(),
            aggregations: BTreeMap::new(),
        }));
        let grouped_ids: Vec<RowId> = snap.tree.visible_rows.iter().map(|r| r.row_id).collect();
        // Option order in date_schema: Todo, Done, then ungrouped (Null)
        assert_eq!(grouped_ids, vec![51, 6, 2, 1, 3, 4, 5]);
    }

    fn priority_select_schema(tree_enabled: bool) -> TableSchema {
        use crate::model::SelectOption;
        TableSchema {
            id: 20,
            name: "issues".to_string(),
            display_name: "Issues".to_string(),
            tree_enabled,
            primary_col_id: Some(1),
            columns: vec![
                ColumnSchema {
                    id: 1,
                    table_id: 20,
                    name: "title".to_string(),
                    display_name: "Title".to_string(),
                    col_type: ColType::Text,
                    position: 0,
                    width_px: 200.0,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 0,
                    options: ColumnOptions::default(),
                },
                ColumnSchema {
                    id: 2,
                    table_id: 20,
                    name: "priority".to_string(),
                    display_name: "Priority".to_string(),
                    col_type: ColType::SingleSelect,
                    position: 1,
                    width_px: 120.0,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 0,
                    options: ColumnOptions {
                        // Deliberately non-alphabetical: High (0) -> Medium (1) -> Low (2)
                        choices: vec![
                            SelectOption::new("High", Some("red")),
                            SelectOption::new("Medium", Some("amber")),
                            SelectOption::new("Low", Some("blue")),
                        ],
                        ..Default::default()
                    },
                },
                ColumnSchema {
                    id: 3,
                    table_id: 20,
                    name: "status".to_string(),
                    display_name: "Status".to_string(),
                    col_type: ColType::SingleSelect,
                    position: 2,
                    width_px: 120.0,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 0,
                    options: ColumnOptions {
                        choices: vec![
                            SelectOption::new("Todo", Some("slate")),
                            SelectOption::new("Done", Some("green")),
                        ],
                        ..Default::default()
                    },
                },
                ColumnSchema {
                    id: 4,
                    table_id: 20,
                    name: "score".to_string(),
                    display_name: "Score".to_string(),
                    col_type: ColType::Integer,
                    position: 3,
                    width_px: 80.0,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 0,
                    options: ColumnOptions::default(),
                },
            ],
        }
    }

    fn make_issue_row(
        id: RowId,
        parent_id: Option<RowId>,
        sort_order: f64,
        title: &str,
        priority: CellValue,
        status: CellValue,
        score: Option<i64>,
    ) -> RowData {
        let mut values = BTreeMap::new();
        values.insert("title".to_string(), CellValue::Text(title.to_string()));
        values.insert("priority".to_string(), priority);
        values.insert("status".to_string(), status);
        values.insert(
            "score".to_string(),
            score.map(CellValue::Integer).unwrap_or(CellValue::Null),
        );
        RowData {
            id,
            parent_id,
            sort_order,
            row_version: 1,
            values,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[test]
    fn single_select_sort_follows_custom_choice_order_with_orphans_and_nulls_last() {
        let rows = vec![
            make_issue_row(
                1,
                None,
                1000.0,
                "NullRow",
                CellValue::Null,
                CellValue::Text("Todo".into()),
                Some(1),
            ),
            make_issue_row(
                2,
                None,
                2000.0,
                "LowRow",
                CellValue::Text("Low".into()),
                CellValue::Text("Todo".into()),
                Some(2),
            ),
            make_issue_row(
                3,
                None,
                3000.0,
                "OrphanZ",
                CellValue::Text("ZetaLegacy".into()),
                CellValue::Text("Todo".into()),
                Some(3),
            ),
            make_issue_row(
                4,
                None,
                4000.0,
                "HighRow",
                CellValue::Text("High".into()),
                CellValue::Text("Todo".into()),
                Some(4),
            ),
            make_issue_row(
                5,
                None,
                5000.0,
                "ErrRow",
                CellValue::Error(crate::model::FormulaError::Runtime("boom".into())),
                CellValue::Text("Todo".into()),
                Some(5),
            ),
            make_issue_row(
                6,
                None,
                6000.0,
                "OrphanA",
                CellValue::Text("alphaLegacy".into()),
                CellValue::Text("Todo".into()),
                Some(6),
            ),
            make_issue_row(
                7,
                None,
                7000.0,
                "MedRow",
                CellValue::Text("Medium".into()),
                CellValue::Text("Todo".into()),
                Some(7),
            ),
            make_issue_row(
                8,
                None,
                8000.0,
                "OrphanACaps",
                CellValue::Text("AlphaLegacy".into()),
                CellValue::Text("Todo".into()),
                Some(8),
            ),
        ];

        let mut snap = TableSnapshot::new(priority_select_schema(false), rows);

        // Ascending: High(4) -> Medium(7) -> Low(2) -> Orphan("AlphaLegacy" 8 < "alphaLegacy" 6 < "ZetaLegacy" 3) -> #ERR(5) -> Null(1)
        snap.set_sort(Some(SortSpec {
            column_name: "priority".into(),
            direction: SortDirection::Ascending,
        }));
        let asc_ids: Vec<RowId> = snap.tree.visible_rows.iter().map(|r| r.row_id).collect();
        assert_eq!(asc_ids, vec![4, 7, 2, 8, 6, 3, 5, 1]);

        // Descending: Low(2) -> Medium(7) -> High(4) -> Orphans STILL after defined in stable asc order (8, 6, 3) -> #ERR(5) -> Null(1)
        snap.set_sort(Some(SortSpec {
            column_name: "priority".into(),
            direction: SortDirection::Descending,
        }));
        let desc_ids: Vec<RowId> = snap.tree.visible_rows.iter().map(|r| r.row_id).collect();
        assert_eq!(desc_ids, vec![2, 7, 4, 8, 6, 3, 5, 1]);

        // Reorder choices via update_column_local to ["Low", "High", "Medium"] -> immediate re-sort!
        snap.set_sort(Some(SortSpec {
            column_name: "priority".into(),
            direction: SortDirection::Ascending,
        }));
        snap.update_column_local(
            "priority",
            &crate::model::ColumnUpdatePatch {
                display_name: None,
                col_type: None,
                options: Some(ColumnOptions {
                    choices: vec![
                        crate::model::SelectOption::new("Low", Some("blue")),
                        crate::model::SelectOption::new("High", Some("red")),
                        crate::model::SelectOption::new("Medium", Some("amber")),
                    ],
                    ..Default::default()
                }),
                width_px: None,
            },
        )
        .expect("update priority choices");
        let reordered_ids: Vec<RowId> = snap.tree.visible_rows.iter().map(|r| r.row_id).collect();
        assert_eq!(reordered_ids, vec![2, 4, 7, 8, 6, 3, 5, 1]);
    }

    #[test]
    fn single_select_sort_tree_subtree_extrema_multi_column_and_group_by() {
        // Parent 10 (Null priority) has children with "Low" and "High" -> Asc fallback="High"(0), Desc fallback="Low"(2)
        // Parent 20 (Null priority) has children with "Medium" and orphan "Legacy" -> defined "Medium"(1) beats orphan in both Asc & Desc!
        // Parent 30 (Null priority) has only orphan "Legacy" -> fallback="Legacy" (after all defined options)
        // Root 40 has own priority="Medium" and score=10
        // Root 41 has own priority="Medium" and score=50
        let rows = vec![
            make_issue_row(10, None, 1000.0, "P10", CellValue::Null, CellValue::Text("Todo".into()), Some(1)),
            make_issue_row(11, Some(10), 1000.0, "C11", CellValue::Text("Low".into()), CellValue::Text("Todo".into()), Some(2)),
            make_issue_row(12, Some(10), 2000.0, "C12", CellValue::Text("High".into()), CellValue::Text("Todo".into()), Some(3)),
            make_issue_row(20, None, 2000.0, "P20", CellValue::Null, CellValue::Text("Todo".into()), Some(100)),
            make_issue_row(21, Some(20), 1000.0, "C21", CellValue::Text("Legacy".into()), CellValue::Text("Todo".into()), Some(4)),
            make_issue_row(22, Some(20), 2000.0, "C22", CellValue::Text("Medium".into()), CellValue::Text("Todo".into()), Some(5)),
            make_issue_row(30, None, 3000.0, "P30", CellValue::Null, CellValue::Text("Todo".into()), Some(6)),
            make_issue_row(31, Some(30), 1000.0, "C31", CellValue::Text("Legacy".into()), CellValue::Text("Todo".into()), Some(7)),
            make_issue_row(40, None, 4000.0, "R40", CellValue::Text("Medium".into()), CellValue::Text("Todo".into()), Some(10)),
            make_issue_row(41, None, 5000.0, "R41", CellValue::Text("Medium".into()), CellValue::Text("Todo".into()), Some(50)),
        ];

        let mut snap = TableSnapshot::new(priority_select_schema(true), rows);
        snap.expand_all();

        // Multi-column sort: priority ASC, score DESC
        // Expected roots:
        //   P10 (fallback "High"=0)
        //   P20 (fallback "Medium"=1, own score=100) -> R41 ("Medium"=1, score=50) -> R40 ("Medium"=1, score=10)
        //   P30 (fallback "Legacy"=orphan)
        snap.set_sorts(vec![
            SortSpec {
                column_name: "priority".into(),
                direction: SortDirection::Ascending,
            },
            SortSpec {
                column_name: "score".into(),
                direction: SortDirection::Descending,
            },
        ]);
        let asc_roots: Vec<RowId> = snap
            .tree
            .children_by_parent
            .get(&None)
            .cloned()
            .unwrap_or_default();
        assert_eq!(asc_roots, vec![10, 20, 41, 40, 30]);
        // Inside P10: C12 ("High") before C11 ("Low")
        assert_eq!(snap.tree.children_by_parent[&Some(10)], vec![12, 11]);
        // Inside P20: C22 ("Medium") before C21 ("Legacy" orphan)
        assert_eq!(snap.tree.children_by_parent[&Some(20)], vec![22, 21]);

        // Multi-column sort: priority DESC, score ASC
        // Expected roots:
        //   P10 (fallback "Low"=2)
        //   R40 ("Medium"=1, score=10) -> R41 ("Medium"=1, score=50) -> P20 (fallback "Medium"=1, own score=100)
        //   P30 (fallback "Legacy"=orphan, STILL after defined options)
        snap.set_sorts(vec![
            SortSpec {
                column_name: "priority".into(),
                direction: SortDirection::Descending,
            },
            SortSpec {
                column_name: "score".into(),
                direction: SortDirection::Ascending,
            },
        ]);
        let desc_roots: Vec<RowId> = snap
            .tree
            .children_by_parent
            .get(&None)
            .cloned()
            .unwrap_or_default();
        assert_eq!(desc_roots, vec![10, 40, 41, 20, 30]);
        // Inside P10: C11 ("Low") before C12 ("High")
        assert_eq!(snap.tree.children_by_parent[&Some(10)], vec![11, 12]);
        // Inside P20: C22 ("Medium") STILL before C21 ("Legacy" orphan)
        assert_eq!(snap.tree.children_by_parent[&Some(20)], vec![22, 21]);

        // Group By `status` with intra-group sort `priority ASC`:
        // All rows are in "Todo" group, sorted flat:
        //   High: C12(12)
        //   Medium: C22(22), R40(40), R41(41)
        //   Low: C11(11)
        //   Orphan "Legacy": C21(21), C31(31)
        //   Null: P10(10), P20(20), P30(30)
        snap.set_sorts(vec![SortSpec {
            column_name: "priority".into(),
            direction: SortDirection::Ascending,
        }]);
        snap.set_group_by(Some(GroupByConfig {
            column: "status".into(),
            aggregations: BTreeMap::new(),
        }));
        let grouped: Vec<RowId> = snap.tree.visible_rows.iter().map(|r| r.row_id).collect();
        assert_eq!(grouped, vec![12, 22, 40, 41, 11, 21, 31, 10, 20, 30]);
    }
}
