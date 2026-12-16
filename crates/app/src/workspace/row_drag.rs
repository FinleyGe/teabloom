use std::collections::{BTreeMap, HashSet};

use chrono::Utc;
use gpui_kit::{Context, Window};
use teabloom_core::{
    AuditContext, BatchRowOp, CellValue, ColType, ColumnSchema, CoreError, RowData, RowId,
    TableSnapshot, VisibleRow, build_default_row_values,
};

use crate::i18n::current_locale;
use crate::undo::UndoEntry;

use super::cache::{recompute_table_formulas, summarize_demo_tables};
use super::*;

/// Vertical drop zone relative to a target row during TreeGrid row drag-and-drop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowDropPosition {
    /// Insert before the target row as a sibling.
    Before,
    /// Insert as the last child of the target row (tree view only).
    Into,
    /// Insert after the target row (or as first child when target is expanded with children in tree view).
    After,
}

/// Drag payload carried by GPUI's native `on_drag` / `on_drag_move` / `on_drop` pipeline.
#[derive(Clone, Debug)]
pub struct RowDragPayload {
    pub row_id: RowId,
    pub title: String,
    pub descendant_count: usize,
}

/// Resolved drop target previewed during drag and committed on drop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowDropTarget {
    pub target_row_id: RowId,
    pub position: RowDropPosition,
    pub new_parent_id: Option<RowId>,
    pub after_sibling: Option<RowId>,
    /// Tree indentation level used to draw the horizontal insertion line.
    pub indicator_depth: usize,
}

/// Classify the vertical pointer ratio `[0.0, 1.0]` within a row into a drop zone.
///
/// - Tree view: top 25% = `Before`, middle 50% = `Into`, bottom 25% = `After`.
/// - Flat view: top 50% = `Before`, bottom 50% = `After` (no `Into`).
/// - Context ancestor placeholder rows (under active filter): only `Into` is allowed in tree view.
pub fn classify_drop_zone(
    y_ratio: f32,
    is_tree_view: bool,
    is_context_ancestor: bool,
) -> Option<RowDropPosition> {
    if is_context_ancestor {
        return is_tree_view.then_some(RowDropPosition::Into);
    }
    let ratio = y_ratio.clamp(0.0, 1.0);
    if is_tree_view {
        if ratio < 0.25 {
            Some(RowDropPosition::Before)
        } else if ratio > 0.75 {
            Some(RowDropPosition::After)
        } else {
            Some(RowDropPosition::Into)
        }
    } else if ratio < 0.5 {
        Some(RowDropPosition::Before)
    } else {
        Some(RowDropPosition::After)
    }
}

/// Count all descendants of `row_id` in `snap` (cycle-safe).
pub fn count_descendants(snap: &TableSnapshot, row_id: RowId) -> usize {
    if !snap.is_tree_view() {
        return 0;
    }
    let mut children_by_parent: HashMap<RowId, Vec<RowId>> = HashMap::new();
    for row in snap.rows.values() {
        if let Some(pid) = row.parent_id
            && pid != row.id
            && snap.rows.contains_key(&pid)
        {
            children_by_parent.entry(pid).or_default().push(row.id);
        }
    }
    let mut visited = HashSet::new();
    visited.insert(row_id);
    let mut stack = vec![row_id];
    let mut count = 0usize;
    while let Some(curr) = stack.pop() {
        if let Some(children) = children_by_parent.get(&curr) {
            for &child in children {
                if visited.insert(child) {
                    count += 1;
                    stack.push(child);
                }
            }
        }
    }
    count
}

/// Resolve a candidate drag-and-drop move against the current snapshot.
///
/// Returns `None` if the drop is disabled (grouped mode), invalid (onto self or
/// into a descendant cycle), or a strict no-op (exact same parent and sibling slot).
pub fn resolve_row_drop_target(
    snap: &TableSnapshot,
    dragged_row_id: RowId,
    target_vis: &VisibleRow,
    y_ratio: f32,
) -> Option<RowDropTarget> {
    if snap.is_grouped() || dragged_row_id == target_vis.row_id {
        return None;
    }
    let dragged_row = snap.row(dragged_row_id)?;
    let target_row = snap.row(target_vis.row_id)?;
    let is_tree = snap.is_tree_view();

    let position = classify_drop_zone(y_ratio, is_tree, target_vis.is_context_ancestor)?;

    let effective_parent = |row: &RowData| -> Option<RowId> {
        if is_tree {
            row.parent_id
                .filter(|pid| *pid != row.id && snap.rows.contains_key(pid))
        } else {
            None
        }
    };

    let target_parent = effective_parent(target_row);
    let old_parent = effective_parent(dragged_row);

    let (new_parent_id, after_sibling, indicator_depth) = match position {
        RowDropPosition::Before => {
            let siblings_without_self: Vec<RowId> = snap
                .siblings_of(target_parent)
                .into_iter()
                .filter(|&id| id != dragged_row_id)
                .collect();
            let pos = siblings_without_self
                .iter()
                .position(|&id| id == target_vis.row_id)?;
            let after_sib = pos
                .checked_sub(1)
                .and_then(|idx| siblings_without_self.get(idx).copied());
            (target_parent, after_sib, target_vis.depth)
        }
        RowDropPosition::Into => {
            if !is_tree {
                return None;
            }
            let after_sib = snap
                .siblings_of(Some(target_vis.row_id))
                .into_iter()
                .rfind(|&id| id != dragged_row_id);
            (Some(target_vis.row_id), after_sib, target_vis.depth + 1)
        }
        RowDropPosition::After => {
            if is_tree && target_vis.is_expanded && target_vis.has_children {
                (Some(target_vis.row_id), None, target_vis.depth + 1)
            } else {
                (target_parent, Some(target_vis.row_id), target_vis.depth)
            }
        }
    };

    if is_tree && snap.would_create_cycle(dragged_row_id, new_parent_id) {
        return None;
    }

    // Strict no-op detection: same parent and same predecessor in natural sibling order.
    if old_parent == new_parent_id {
        let old_siblings = snap.siblings_of(old_parent);
        let current_prev = old_siblings
            .iter()
            .position(|&id| id == dragged_row_id)
            .and_then(|pos| pos.checked_sub(1).map(|p| old_siblings[p]));
        if current_prev == after_sibling {
            return None;
        }
    }

    Some(RowDropTarget {
        target_row_id: target_vis.row_id,
        position,
        new_parent_id,
        after_sibling,
        indicator_depth: usize::from(indicator_depth),
    })
}

/// Choose the preferred column index (within `visible_cols`) to enter inline edit mode
/// immediately after quick-adding a child row.
///
/// Prefers the primary (first visible) column when editable; if it is a formula column,
/// falls back to the first non-formula non-boolean column, and finally any non-formula column.
pub fn find_preferred_edit_col(visible_cols: &[&ColumnSchema]) -> Option<usize> {
    let is_formula = |c: &ColumnSchema| c.is_formula || c.col_type == ColType::Formula;

    if let Some(first) = visible_cols.first()
        && !is_formula(first)
        && first.col_type != ColType::Boolean
    {
        return Some(0);
    }
    if let Some(idx) = visible_cols
        .iter()
        .position(|c| !is_formula(c) && c.col_type != ColType::Boolean)
    {
        return Some(idx);
    }
    visible_cols.iter().position(|c| !is_formula(c))
}

impl WorkspaceView {
    pub fn update_row_drag_target(
        &mut self,
        dragged_row_id: RowId,
        target_row_id: RowId,
        y_ratio: f32,
        cx: &mut Context<Self>,
    ) {
        if self.is_read_only() {
            self.clear_row_drag_target(cx);
            return;
        }
        self.table_state.update(cx, |table, cx| {
            let delegate = table.delegate_mut();
            if delegate.is_editing() || delegate.fill_drag.is_some() {
                if delegate.row_drop_target.take().is_some() {
                    cx.notify();
                }
                return;
            }
            let next = delegate
                .snapshot
                .display_index_of_row(target_row_id)
                .and_then(|ix| delegate.snapshot.data_row_at(ix))
                .and_then(|vis| {
                    resolve_row_drop_target(&delegate.snapshot, dragged_row_id, vis, y_ratio)
                });
            if delegate.row_drop_target != next {
                delegate.row_drop_target = next;
                cx.notify();
            }
        });
    }

    pub fn clear_row_drag_target_if(&mut self, target_row_id: RowId, cx: &mut Context<Self>) {
        self.table_state.update(cx, |table, cx| {
            let delegate = table.delegate_mut();
            if delegate
                .row_drop_target
                .is_some_and(|t| t.target_row_id == target_row_id)
            {
                delegate.row_drop_target = None;
                cx.notify();
            }
        });
    }

    pub fn clear_row_drag_target(&mut self, cx: &mut Context<Self>) -> bool {
        self.table_state.update(cx, |table, cx| {
            let had = table.delegate_mut().row_drop_target.take().is_some();
            if had {
                cx.notify();
            }
            had
        })
    }

    pub fn cancel_row_drag(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let stopped = cx.stop_active_drag(window);
        let cleared = self.clear_row_drag_target(cx);
        stopped || cleared
    }

    pub fn commit_row_drag_drop(
        &mut self,
        dragged_row_id: RowId,
        target_row_id: RowId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let preview_target = self.table_state.update(cx, |table, cx| {
            let target = table.delegate_mut().row_drop_target.take();
            if target.is_some() {
                cx.notify();
            }
            target
        });

        if !self.guard_writable(cx) {
            return;
        }

        let Some(target) = preview_target.filter(|t| t.target_row_id == target_row_id) else {
            return;
        };

        let (had_col_sort, is_grouped, is_tree) = {
            let snap = &self.table_state.read(cx).delegate().snapshot;
            (snap.sort.is_some(), snap.is_grouped(), snap.is_tree_view())
        };
        if is_grouped {
            return;
        }

        // Re-verify cycle safety right before committing.
        if is_tree
            && self
                .table_state
                .read(cx)
                .delegate()
                .snapshot
                .would_create_cycle(dragged_row_id, target.new_parent_id)
        {
            return;
        }

        if had_col_sort {
            self.table_state.update(cx, |table, cx| {
                table.delegate_mut().snapshot.set_sort(None);
                table.refresh(cx);
            });
            self.banner = Some(BannerMessage {
                kind: BannerKind::Info,
                text: current_locale(cx)
                    .banner_switched_to_manual_order()
                    .to_string(),
            });
            cx.notify();
        }

        // Auto-expand the destination parent when dropping into or as first child of a parent.
        if let Some(pid) = target.new_parent_id {
            self.table_state.update(cx, |table, _| {
                table.delegate_mut().snapshot.set_expanded(pid, true);
            });
        }

        self.execute_move_row(
            dragged_row_id,
            target.new_parent_id,
            target.after_sibling,
            window,
            cx,
        );
    }

    /// Quick-add a child row under `parent_id` from the TreeGrid hover `+` button:
    /// expands `parent_id`, inserts a row with column defaults, recomputes formulas,
    /// records a single Undo entry, and enters inline edit on the primary/first editable column.
    pub fn quick_add_child_row(
        &mut self,
        parent_id: RowId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) || self.quick_add_child_in_flight {
            return;
        }
        let (schema, sort_order) = {
            let table = self.table_state.read(cx);
            let snap = &table.delegate().snapshot;
            if snap.schema.name.is_empty()
                || !snap.is_tree_view()
                || snap.is_grouped()
                || !snap.rows.contains_key(&parent_id)
            {
                return;
            }
            let sort_order = snap.next_sort_order_for_parent(Some(parent_id));
            (snap.schema.clone(), sort_order)
        };

        let mut values: BTreeMap<String, CellValue> =
            build_default_row_values(&schema, Some("New Child Item"));
        if let Some(primary) = schema.primary_column()
            && primary.col_type == ColType::Text
            && !primary.is_formula
            && values
                .get(&primary.name)
                .is_none_or(|v| v.display_string().trim().is_empty())
        {
            values.insert(
                primary.name.clone(),
                CellValue::Text("New Child Item".to_string()),
            );
        }

        match &mut self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::DemoInMemory {
                tables,
                next_demo_id,
                ..
            } => {
                let id = *next_demo_id;
                *next_demo_id += 1;
                let now = Utc::now();
                let row = RowData {
                    id,
                    parent_id: Some(parent_id),
                    sort_order,
                    row_version: 1,
                    values,
                    created_at: now,
                    updated_at: now,
                };
                let row_for_undo = row.clone();
                self.table_state.update(cx, |table, cx| {
                    let snap = &mut table.delegate_mut().snapshot;
                    snap.set_expanded(parent_id, true);
                    snap.upsert_row(row);
                    table.refresh(cx);
                });
                recompute_table_formulas(
                    &self.formula,
                    &self.table_state,
                    &self.selection,
                    &[id, parent_id],
                    cx,
                );
                let snap = self.table_state.read(cx).delegate().snapshot.clone();
                tables.insert(self.active_table_name.clone(), snap);
                self.tables = summarize_demo_tables(tables);
                self.undo
                    .record(&schema.name, UndoEntry::RowCreated { row: row_for_undo });
                self.focus_and_edit_new_child_row(id, window, cx);
                cx.notify();
            }
            DbBackend::Connected { core, .. } => {
                self.quick_add_child_in_flight = true;
                let core = core.clone();
                let target_table = schema.name.clone();
                let load_seq = self.table_load_seq;
                let values_c = values.clone();
                let mut json_map = serde_json::Map::new();
                for (k, v) in &values {
                    json_map.insert(k.clone(), v.to_plain_json());
                }
                let op = BatchRowOp::Create {
                    client_ref: None,
                    parent_id: Some(parent_id),
                    parent_ref: None,
                    sort_order: Some(sort_order),
                    values: json_map,
                };
                let rx = self.tokio.spawn(async move {
                    let audit = AuditContext::desktop().with_detail("quick_add_child");
                    let res = core
                        .batch_write_rows(&target_table, &[op], Some(&audit))
                        .await?;
                    let item = res.results.into_iter().next().ok_or_else(|| {
                        CoreError::ConstraintViolation(
                            "quick_add_child returned no result".to_string(),
                        )
                    })?;
                    let id = item.row_id.ok_or_else(|| {
                        CoreError::ConstraintViolation(
                            "quick_add_child returned no row_id".to_string(),
                        )
                    })?;
                    let now = Utc::now();
                    Ok::<RowData, CoreError>(RowData {
                        id,
                        parent_id: Some(parent_id),
                        sort_order,
                        row_version: item.row_version.unwrap_or(1),
                        values: values_c,
                        created_at: now,
                        updated_at: now,
                    })
                });
                let target_table = schema.name.clone();
                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update_in(cx, |this, window, cx| {
                        this.quick_add_child_in_flight = false;
                        match res {
                            Ok(Ok(row)) => {
                                let rid = row.id;
                                this.undo.record(
                                    &target_table,
                                    UndoEntry::RowCreated { row: row.clone() },
                                );
                                if let Some(sum) =
                                    this.tables.iter_mut().find(|t| t.name == target_table)
                                {
                                    sum.row_count += 1;
                                }
                                if this.table_load_seq == load_seq
                                    && this.active_table_name == target_table
                                {
                                    this.table_state.update(cx, |table, cx| {
                                        let snap = &mut table.delegate_mut().snapshot;
                                        snap.set_expanded(parent_id, true);
                                        snap.upsert_row(row);
                                        table.refresh(cx);
                                    });
                                    this.recompute_active_formulas_for(&[rid, parent_id], cx);
                                    this.mirror_active_snapshot_to_cache(true, cx);
                                    this.focus_and_edit_new_child_row(rid, window, cx);
                                } else if let Some(entry) = this.table_cache.get_mut(&target_table)
                                {
                                    entry.dirty = true;
                                }
                            }
                            Ok(Err(err)) => {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Error,
                                    text: format!("Add child row failed: {err}"),
                                });
                            }
                            Err(_) => {}
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
        }
    }

    fn focus_and_edit_new_child_row(
        &mut self,
        row_id: RowId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (display_ix, edit_col_ix) = {
            let table = self.table_state.read(cx);
            let delegate = table.delegate();
            let display_ix = delegate.snapshot.display_index_of_row(row_id);
            let offset = delegate.data_col_offset();
            let visible_cols: Vec<&ColumnSchema> = (0..delegate.visible_column_names().len())
                .filter_map(|i| delegate.visible_column(offset + i))
                .collect();
            let edit_col_ix = find_preferred_edit_col(&visible_cols).map(|i| offset + i);
            (display_ix, edit_col_ix)
        };

        let Some(row_ix) = display_ix else {
            self.banner = Some(BannerMessage {
                kind: BannerKind::Info,
                text: current_locale(cx)
                    .banner_child_created_hidden_by_filter()
                    .to_string(),
            });
            cx.notify();
            return;
        };

        self.table_state.update(cx, |table, cx| {
            table.set_selected_row(row_ix, cx);
            table.scroll_to_row(row_ix, cx);
        });
        self.sync_selection_from_row_ix(Some(row_ix), cx);
        self.banner = None;

        if let Some(col_ix) = edit_col_ix {
            self.begin_edit_at(row_ix, col_ix, window, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use teabloom_core::{ColumnOptions, GroupByConfig, TableSchema};

    fn make_col(id: i64, name: &str, col_type: ColType, is_formula: bool) -> ColumnSchema {
        ColumnSchema {
            id,
            table_id: 1,
            name: name.to_string(),
            display_name: name.to_string(),
            col_type,
            is_formula,
            formula_expr: is_formula.then(|| "1".to_string()),
            formula_version: 1,
            options: ColumnOptions::default(),
            width_px: 140.0,
            position: id as i32,
        }
    }

    fn make_row(id: RowId, parent_id: Option<RowId>, sort_order: f64, title: &str) -> RowData {
        let now = Utc::now();
        let mut values = BTreeMap::new();
        values.insert("title".to_string(), CellValue::Text(title.to_string()));
        RowData {
            id,
            parent_id,
            sort_order,
            row_version: 1,
            values,
            created_at: now,
            updated_at: now,
        }
    }

    fn make_tree_snapshot() -> TableSnapshot {
        let schema = TableSchema {
            id: 1,
            name: "tasks".to_string(),
            display_name: "Tasks".to_string(),
            tree_enabled: true,
            primary_col_id: Some(1),
            columns: vec![
                make_col(1, "title", ColType::Text, false),
                make_col(2, "status", ColType::SingleSelect, false),
            ],
        };
        let rows = vec![
            make_row(1, None, 1000.0, "Root A"),
            make_row(2, Some(1), 1000.0, "Child A1"),
            make_row(3, Some(2), 1000.0, "Grandchild A1a"),
            make_row(4, None, 2000.0, "Root B"),
            make_row(5, None, 3000.0, "Root C"),
        ];
        TableSnapshot::new(schema, rows)
    }

    fn vis_of(snap: &TableSnapshot, row_id: RowId) -> VisibleRow {
        let ix = snap.display_index_of_row(row_id).expect("row visible");
        snap.data_row_at(ix).expect("data row").clone()
    }

    #[test]
    fn classify_drop_zone_tree_vs_flat_vs_context_ancestor() {
        // Tree view: 25% / 50% / 25%
        assert_eq!(classify_drop_zone(0.0, true, false), Some(RowDropPosition::Before));
        assert_eq!(classify_drop_zone(0.24, true, false), Some(RowDropPosition::Before));
        assert_eq!(classify_drop_zone(0.25, true, false), Some(RowDropPosition::Into));
        assert_eq!(classify_drop_zone(0.50, true, false), Some(RowDropPosition::Into));
        assert_eq!(classify_drop_zone(0.75, true, false), Some(RowDropPosition::Into));
        assert_eq!(classify_drop_zone(0.76, true, false), Some(RowDropPosition::After));
        assert_eq!(classify_drop_zone(1.0, true, false), Some(RowDropPosition::After));

        // Flat view: 50% / 50%
        assert_eq!(classify_drop_zone(0.0, false, false), Some(RowDropPosition::Before));
        assert_eq!(classify_drop_zone(0.49, false, false), Some(RowDropPosition::Before));
        assert_eq!(classify_drop_zone(0.50, false, false), Some(RowDropPosition::After));
        assert_eq!(classify_drop_zone(1.0, false, false), Some(RowDropPosition::After));

        // Context ancestor placeholder: only Into in tree view
        assert_eq!(classify_drop_zone(0.05, true, true), Some(RowDropPosition::Into));
        assert_eq!(classify_drop_zone(0.95, true, true), Some(RowDropPosition::Into));
        assert_eq!(classify_drop_zone(0.50, false, true), None);
    }

    #[test]
    fn resolve_drop_before_into_after_and_expanded_parent_after() {
        let mut snap = make_tree_snapshot();
        snap.expand_all();

        // Drag Root C (5) Before Root A (1) -> root level, after_sibling = None
        let vis_1 = vis_of(&snap, 1);
        let t_before = resolve_row_drop_target(&snap, 5, &vis_1, 0.1).unwrap();
        assert_eq!(t_before.position, RowDropPosition::Before);
        assert_eq!(t_before.new_parent_id, None);
        assert_eq!(t_before.after_sibling, None);
        assert_eq!(t_before.indicator_depth, 0);

        // Drag Root C (5) Into Root A (1) -> child of 1, after_sibling = Some(2)
        let t_into = resolve_row_drop_target(&snap, 5, &vis_1, 0.5).unwrap();
        assert_eq!(t_into.position, RowDropPosition::Into);
        assert_eq!(t_into.new_parent_id, Some(1));
        assert_eq!(t_into.after_sibling, Some(2));
        assert_eq!(t_into.indicator_depth, 1);

        // Drag Root C (5) After expanded Root A (1, which has children) -> first child of 1!
        let t_after_exp = resolve_row_drop_target(&snap, 5, &vis_1, 0.9).unwrap();
        assert_eq!(t_after_exp.position, RowDropPosition::After);
        assert_eq!(t_after_exp.new_parent_id, Some(1));
        assert_eq!(t_after_exp.after_sibling, None);
        assert_eq!(t_after_exp.indicator_depth, 1);

        // Collapse Root A (1): now After Root A inserts as sibling right after 1.
        snap.set_expanded(1, false);
        let vis_1_collapsed = vis_of(&snap, 1);
        let t_after_col = resolve_row_drop_target(&snap, 5, &vis_1_collapsed, 0.9).unwrap();
        assert_eq!(t_after_col.position, RowDropPosition::After);
        assert_eq!(t_after_col.new_parent_id, None);
        assert_eq!(t_after_col.after_sibling, Some(1));
        assert_eq!(t_after_col.indicator_depth, 0);
    }

    #[test]
    fn resolve_drop_prevents_cycles_and_noops_and_grouped_mode() {
        let mut snap = make_tree_snapshot();
        snap.expand_all();

        // Self drop -> None
        let vis_1 = vis_of(&snap, 1);
        assert_eq!(resolve_row_drop_target(&snap, 1, &vis_1, 0.5), None);

        // Descendant cycle: drag Root A (1) Into Child A1 (2) or Grandchild A1a (3) -> None
        let vis_2 = vis_of(&snap, 2);
        let vis_3 = vis_of(&snap, 3);
        assert_eq!(resolve_row_drop_target(&snap, 1, &vis_2, 0.5), None);
        assert_eq!(resolve_row_drop_target(&snap, 1, &vis_2, 0.1), None);
        assert_eq!(resolve_row_drop_target(&snap, 1, &vis_3, 0.5), None);

        // No-op: Root B (4) is already immediately before Root C (5) and after Root A (1)
        let vis_5 = vis_of(&snap, 5);
        assert_eq!(resolve_row_drop_target(&snap, 4, &vis_5, 0.1), None);
        // Also Root C (5) After Root B (4) is a no-op
        let vis_4 = vis_of(&snap, 4);
        assert_eq!(resolve_row_drop_target(&snap, 5, &vis_4, 0.9), None);

        // Grouped mode disables all row drops
        snap.set_group_by(Some(GroupByConfig {
            column: "status".to_string(),
            aggregations: BTreeMap::new(),
        }));
        assert_eq!(resolve_row_drop_target(&snap, 5, &vis_1, 0.1), None);
    }

    #[test]
    fn resolve_drop_context_ancestor_allows_only_into() {
        let mut snap = make_tree_snapshot();
        snap.expand_all();
        // Filter matching only Grandchild A1a (3) and Root C (5) -> Root A (1) becomes context ancestor
        snap.set_filter("A1a".to_string());
        let vis_1 = vis_of(&snap, 1);
        assert!(vis_1.is_context_ancestor);

        // Top 10% on context ancestor still resolves to Into
        let t = resolve_row_drop_target(&snap, 5, &vis_1, 0.1).unwrap();
        assert_eq!(t.position, RowDropPosition::Into);
        assert_eq!(t.new_parent_id, Some(1));
    }

    #[test]
    fn resolve_drop_flat_view_sibling_reorder() {
        let mut snap = make_tree_snapshot();
        snap.schema.tree_enabled = false;
        snap.rebuild_index();

        let vis_1 = vis_of(&snap, 1);
        let t_before = resolve_row_drop_target(&snap, 5, &vis_1, 0.3).unwrap();
        assert_eq!(t_before.position, RowDropPosition::Before);
        assert_eq!(t_before.new_parent_id, None);
        assert_eq!(t_before.after_sibling, None);

        let t_after = resolve_row_drop_target(&snap, 5, &vis_1, 0.7).unwrap();
        assert_eq!(t_after.position, RowDropPosition::After);
        assert_eq!(t_after.new_parent_id, None);
        assert_eq!(t_after.after_sibling, Some(1));
    }

    #[test]
    fn count_descendants_returns_subtree_size() {
        let snap = make_tree_snapshot();
        assert_eq!(count_descendants(&snap, 1), 2); // Child A1 + Grandchild A1a
        assert_eq!(count_descendants(&snap, 2), 1); // Grandchild A1a
        assert_eq!(count_descendants(&snap, 3), 0);
        assert_eq!(count_descendants(&snap, 4), 0);
    }

    #[test]
    fn find_preferred_edit_col_falls_back_past_formula_and_boolean() {
        let f_col = make_col(1, "total", ColType::Formula, true);
        let b_col = make_col(2, "done", ColType::Boolean, false);
        let t_col = make_col(3, "title", ColType::Text, false);

        // Primary is Text -> picks 0
        assert_eq!(find_preferred_edit_col(&[&t_col, &f_col, &b_col]), Some(0));
        // Primary is Formula, second is Boolean, third is Text -> picks Text (2)
        assert_eq!(find_preferred_edit_col(&[&f_col, &b_col, &t_col]), Some(2));
        // Only Formula + Boolean -> falls back to Boolean (1)
        assert_eq!(find_preferred_edit_col(&[&f_col, &b_col]), Some(1));
        // Only Formula -> None
        assert_eq!(find_preferred_edit_col(&[&f_col]), None);
    }
}
