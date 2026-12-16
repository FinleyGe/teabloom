use std::collections::BTreeMap;

use chrono::Utc;
use gpui_kit::{App, Context, Window};
use teabloom_core::{
    AuditContext, BatchRowOp, CellValue, ChildDeletePolicy, ColType, CoreError, RowAuditEntry,
    RowData, RowId, SortOrderPlan, build_default_row_values,
};

use crate::undo::UndoEntry;

use super::*;

use super::cache::{recompute_table_formulas, summarize_demo_tables};
use super::undo_ops::capture_delete_undo;

impl WorkspaceView {
    pub fn selected_row_id(&self, cx: &App) -> Option<RowId> {
        let table = self.table_state.read(cx);
        let row_ix = table
            .selected_cell()
            .map(|(r, _)| r)
            .or_else(|| table.selected_row());
        row_ix
            .and_then(|ix| table.delegate().snapshot.data_row_at(ix).map(|v| v.row_id))
            .or_else(|| self.selection.read(cx).active_row_id())
    }

    pub fn add_row(
        &mut self,
        as_child_of_selected: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) {
            return;
        }
        let (schema, parent_id, sort_order) = {
            let table = self.table_state.read(cx);
            let snap = &table.delegate().snapshot;
            if snap.schema.name.is_empty() {
                return;
            }
            let parent_id = if snap.is_tree_view() && as_child_of_selected {
                self.selected_row_id(cx)
            } else if snap.is_tree_view() {
                self.selected_row_id(cx)
                    .and_then(|id| snap.row(id))
                    .and_then(|r| r.parent_id)
            } else {
                None
            };
            let sort_order = snap.next_sort_order_for_parent(parent_id);
            (snap.schema.clone(), parent_id, sort_order)
        };

        let fallback_label = if parent_id.is_some() {
            "New Child Item"
        } else {
            "New Item"
        };
        let values = build_default_row_values(&schema, Some(fallback_label));
        let _ = (schema, sort_order);
        self.create_row_with_values(values, parent_id, window, cx);
    }

    /// Insert a new row with explicit physical values (used by both toolbar `+ Row` and bottom inline Quick-Add Row).
    pub fn create_row_with_values(
        &mut self,
        mut values: BTreeMap<String, CellValue>,
        parent_id: Option<RowId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) {
            return;
        }
        let (schema, sort_order) = {
            let table = self.table_state.read(cx);
            let snap = &table.delegate().snapshot;
            if snap.schema.name.is_empty() {
                return;
            }
            let sort_order = snap.next_sort_order_for_parent(parent_id);
            (snap.schema.clone(), sort_order)
        };
        // Ensure non-empty fallback title only if primary column is Text and completely missing/empty.
        if let Some(primary) = schema.primary_column()
            && primary.col_type == ColType::Text
            && !primary.is_virtual()
            && values
                .get(&primary.name)
                .is_none_or(|v| v.display_string().trim().is_empty())
        {
            values.insert(primary.name.clone(), CellValue::Text("New Item".to_string()));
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
                    parent_id,
                    sort_order,
                    row_version: 1,
                    values,
                    created_at: now,
                    updated_at: now,
                };
                let row_for_undo = row.clone();
                self.table_state.update(cx, |table, _| {
                    table.delegate_mut().snapshot.upsert_row(row);
                });
                recompute_table_formulas(
                    &self.formula,
                    &self.table_state,
                    &self.selection,
                    &[id],
                    cx,
                );
                let snap = self.table_state.read(cx).delegate().snapshot.clone();
                tables.insert(self.active_table_name.clone(), snap);
                self.tables = summarize_demo_tables(tables);
                self.undo
                    .record(&schema.name, UndoEntry::RowCreated { row: row_for_undo });
                self.selection.update(cx, |ch, cx| {
                    ch.set_selection(self.active_table_name.clone(), Some(id), cx);
                });
                self.banner = None;
                cx.notify();
            }
            DbBackend::Connected { core, .. } => {
                let core = core.clone();
                let target_table = schema.name.clone();
                let values_c = values.clone();
                let mut json_map = serde_json::Map::new();
                for (k, v) in &values {
                    json_map.insert(k.clone(), v.to_plain_json());
                }
                let op = BatchRowOp::Create {
                    client_ref: None,
                    parent_id,
                    parent_ref: None,
                    sort_order: Some(sort_order),
                    values: json_map,
                };
                let rx = self.tokio.spawn(async move {
                    let audit = AuditContext::desktop().with_detail("create_row");
                    let res = core
                        .batch_write_rows(&target_table, &[op], Some(&audit))
                        .await?;
                    let item = res.results.into_iter().next().ok_or_else(|| {
                        CoreError::ConstraintViolation("create_row returned no result".to_string())
                    })?;
                    let id = item.row_id.ok_or_else(|| {
                        CoreError::ConstraintViolation("create_row returned no row_id".to_string())
                    })?;
                    let now = Utc::now();
                    Ok::<RowData, CoreError>(RowData {
                        id,
                        parent_id,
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
                    let _ = weak.update_in(cx, |this, _window, cx| {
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
                                if this.active_table_name == target_table {
                                    this.table_state.update(cx, |table, _| {
                                        table.delegate_mut().snapshot.upsert_row(row);
                                    });
                                    this.recompute_active_formulas_for(&[rid], cx);
                                    this.selection.update(cx, |ch, cx| {
                                        ch.set_selection(
                                            this.active_table_name.clone(),
                                            Some(rid),
                                            cx,
                                        );
                                    });
                                    this.mirror_active_snapshot_to_cache(true, cx);
                                } else if let Some(entry) = this.table_cache.get_mut(&target_table)
                                {
                                    entry.dirty = true;
                                }
                                this.banner = None;
                            }
                            Ok(Err(err)) => {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Error,
                                    text: format!("Add row failed: {err}"),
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

    pub fn delete_row_with_policy(
        &mut self,
        row_id: RowId,
        policy: ChildDeletePolicy,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) {
            return;
        }
        let (schema, parent_before_delete, undo_entry) = {
            let snap = &self.table_state.read(cx).delegate().snapshot;
            (
                snap.schema.clone(),
                snap.row(row_id).and_then(|r| r.parent_id),
                capture_delete_undo(snap, row_id, policy),
            )
        };

        match &mut self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::DemoInMemory { tables, .. } => {
                let res = self.table_state.update(cx, |table, cx| {
                    let r = table
                        .delegate_mut()
                        .snapshot
                        .remove_row_local(row_id, policy);
                    if r.is_ok() {
                        table.refresh(cx);
                    }
                    r
                });
                match res {
                    Ok(_) => {
                        if let Some(entry) = undo_entry {
                            self.undo.record(&schema.name, entry);
                        }
                        if let Some(pid) = parent_before_delete {
                            recompute_table_formulas(
                                &self.formula,
                                &self.table_state,
                                &self.selection,
                                &[pid],
                                cx,
                            );
                        }
                        let snap = self.table_state.read(cx).delegate().snapshot.clone();
                        let next_sel = snap.visible_row(0).map(|v| v.row_id);
                        tables.insert(self.active_table_name.clone(), snap);
                        self.tables = summarize_demo_tables(tables);
                        self.selection.update(cx, |ch, cx| {
                            ch.set_selection(self.active_table_name.clone(), next_sel, cx);
                        });
                        self.banner = None;
                    }
                    Err(CoreError::HasChildren {
                        row_id,
                        child_count,
                    }) => {
                        self.banner = Some(BannerMessage {
                            kind: BannerKind::ConfirmDeleteChildren { row_id },
                            text: format!(
                                "Row #{row_id} has {child_count} child row(s). Choose how to delete:"
                            ),
                        });
                    }
                    Err(err) => {
                        self.banner = Some(BannerMessage {
                            kind: BannerKind::Error,
                            text: err.to_string(),
                        });
                    }
                }
                cx.notify();
            }
            DbBackend::Connected { core, .. } => {
                let store = core.store().clone();
                let target_table = schema.name.clone();
                let rx = self
                    .tokio
                    .spawn(async move { store.delete_row(&schema, row_id, policy).await });
                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update_in(cx, |this, _window, cx| {
                        match res {
                            Ok(Ok(deleted)) => {
                                if let Some(entry) = undo_entry {
                                    this.undo.record(&target_table, entry);
                                }
                                if let Some(sum) = this
                                    .tables
                                    .iter_mut()
                                    .find(|t| t.name == target_table)
                                {
                                    sum.row_count = (sum.row_count - deleted as i64).max(0);
                                }
                                if this.active_table_name == target_table {
                                    this.table_state.update(cx, |table, cx| {
                                        let _ = table
                                            .delegate_mut()
                                            .snapshot
                                            .remove_row_local(row_id, policy);
                                        table.refresh(cx);
                                    });
                                    if let Some(pid) = parent_before_delete {
                                        this.recompute_active_formulas_for(&[pid], cx);
                                    }
                                    let next_sel = this
                                        .table_state
                                        .read(cx)
                                        .delegate()
                                        .snapshot
                                        .visible_row(0)
                                        .map(|v| v.row_id);
                                    this.selection.update(cx, |ch, cx| {
                                        ch.set_selection(
                                            this.active_table_name.clone(),
                                            next_sel,
                                            cx,
                                        );
                                    });
                                    this.mirror_active_snapshot_to_cache(true, cx);
                                } else if let Some(entry) = this.table_cache.get_mut(&target_table)
                                {
                                    entry.dirty = true;
                                }
                                this.banner = None;
                            }
                            Ok(Err(CoreError::HasChildren {
                                row_id,
                                child_count,
                            })) => {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::ConfirmDeleteChildren { row_id },
                                    text: format!(
                                        "Row #{row_id} has {child_count} child row(s). Choose how to delete:"
                                    ),
                                });
                            }
                            Ok(Err(err)) => {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Error,
                                    text: format!("Delete failed: {err}"),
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

    // -----------------------------------------------------------------------
    // Grid Action Dispatch (invoked from TreeGridPanel)
    // -----------------------------------------------------------------------

    pub fn handle_start_edit_cell(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.table_state.read(cx).delegate().is_editing() {
            return;
        }
        let target = {
            let table = self.table_state.read(cx);
            let delegate = table.delegate();
            table.selected_cell().map(|(row_ix, col_ix)| {
                let edit_col = if delegate.is_gutter_col(col_ix) {
                    delegate.data_col_offset()
                } else {
                    col_ix
                };
                (row_ix, edit_col)
            })
        };
        if let Some((row_ix, col_ix)) = target {
            self.begin_edit_at(row_ix, col_ix, window, cx);
        }
    }

    pub fn handle_toggle_expand_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.table_state.read(cx).delegate().is_editing() {
            return;
        }
        let selected = self.table_state.read(cx).selected_cell();
        if let Some((row_ix, col_ix)) = selected {
            let group_key = match self
                .table_state
                .read(cx)
                .delegate()
                .snapshot
                .display_row(row_ix)
            {
                Some(DisplayRow::GroupHeader(h)) => Some(h.key.clone()),
                _ => None,
            };
            if let Some(key) = group_key {
                self.toggle_group_collapsed(key, cx);
                return;
            }
            if self.table_state.read(cx).delegate().is_gutter_col(col_ix) {
                self.toggle_row_selection_at(row_ix, false, cx);
                return;
            }
            let cell_info = {
                let table = self.table_state.read(cx);
                let delegate = table.delegate();
                let snap = &delegate.snapshot;
                let vis = snap.data_row_at(row_ix).cloned();
                let col = delegate.visible_column(col_ix).cloned();
                let is_tree = snap.is_tree_view();
                vis.zip(col).map(|(v, c)| {
                    let val = snap.cell_value(v.row_id, &c).clone();
                    (v, c, val, is_tree)
                })
            };
            if let Some((vis, col, val, is_tree)) = cell_info {
                if col.col_type == ColType::Boolean && !col.is_formula {
                    let next = !matches!(val, CellValue::Boolean(true));
                    self.commit_cell_value(
                        vis.row_id,
                        col.name,
                        CellValue::Boolean(next),
                        window,
                        cx,
                    );
                } else if vis.has_children && is_tree {
                    self.table_state.update(cx, |table, cx| {
                        table.delegate_mut().snapshot.toggle_expand(vis.row_id);
                        table.refresh(cx);
                    });
                    cx.notify();
                }
            }
        }
    }

    pub fn handle_delete_selected_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let multi = self.multi_selected_row_ids_in_order(cx);
        if !multi.is_empty() {
            self.delete_rows_with_policy(multi, ChildDeletePolicy::Reject, window, cx);
        } else if let Some(row_id) = self.selected_row_id(cx) {
            self.delete_row_with_policy(row_id, ChildDeletePolicy::Reject, window, cx);
        }
    }

    // -----------------------------------------------------------------------
    // Tree Node Movement & Reordering (Up / Down / Indent / Outdent / Reparent)
    // -----------------------------------------------------------------------

    pub fn move_selected_row_vertical(
        &mut self,
        delta: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) {
            return;
        }
        if self.multi_selected_count(cx) > 1 {
            self.batch_move_selected_vertical(delta, window, cx);
            return;
        }
        let Some(row_id) = self.selected_row_id(cx) else {
            return;
        };

        let move_info = {
            let snap = &self.table_state.read(cx).delegate().snapshot;
            if !snap.is_tree_view() {
                return;
            }
            let Some(row) = snap.row(row_id) else {
                return;
            };
            let parent_id = row.parent_id;
            let siblings = snap.siblings_of(parent_id);
            let Some(pos) = siblings.iter().position(|&id| id == row_id) else {
                return;
            };
            let target_pos =
                (pos as isize + delta).clamp(0, siblings.len().saturating_sub(1) as isize) as usize;
            if target_pos == pos {
                return;
            }
            let without_self: Vec<RowId> =
                siblings.into_iter().filter(|&id| id != row_id).collect();
            let after_sibling = if target_pos == 0 {
                None
            } else {
                without_self.get(target_pos - 1).copied()
            };
            let had_col_sort = snap.sort.is_some();
            (parent_id, after_sibling, had_col_sort)
        };

        let (parent_id, after_sibling, had_col_sort) = move_info;
        if had_col_sort {
            self.table_state.update(cx, |table, cx| {
                table.delegate_mut().snapshot.set_sort(None);
                table.refresh(cx);
            });
        }
        self.execute_move_row(row_id, parent_id, after_sibling, window, cx);
    }

    pub fn indent_selected_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_writable(cx) {
            return;
        }
        {
            let snap = &self.table_state.read(cx).delegate().snapshot;
            if snap.is_grouped() && snap.schema.tree_enabled {
                let msg = current_locale(cx)
                    .banner_group_mode_hierarchy_disabled()
                    .to_string();
                self.set_warning_banner(msg, cx);
                return;
            }
        }
        if self.multi_selected_count(cx) > 1 {
            self.batch_indent_selected(window, cx);
            return;
        }
        let Some(row_id) = self.selected_row_id(cx) else {
            return;
        };
        let target = {
            let snap = &self.table_state.read(cx).delegate().snapshot;
            if !snap.is_tree_view() {
                return;
            }
            let Some(row) = snap.row(row_id) else {
                return;
            };
            let siblings = snap.siblings_of(row.parent_id);
            let Some(pos) = siblings.iter().position(|&id| id == row_id) else {
                return;
            };
            if pos == 0 {
                None
            } else {
                let new_parent = siblings[pos - 1];
                let last_child = snap.siblings_of(Some(new_parent)).last().copied();
                Some((Some(new_parent), last_child))
            }
        };
        match target {
            Some((new_parent, after_sibling)) => {
                self.execute_move_row(row_id, new_parent, after_sibling, window, cx);
            }
            None => {
                self.banner = Some(BannerMessage {
                    kind: BannerKind::Info,
                    text: "Cannot indent: row is already the first sibling at this level."
                        .to_string(),
                });
                cx.notify();
            }
        }
    }

    pub fn outdent_selected_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_writable(cx) {
            return;
        }
        {
            let snap = &self.table_state.read(cx).delegate().snapshot;
            if snap.is_grouped() && snap.schema.tree_enabled {
                let msg = current_locale(cx)
                    .banner_group_mode_hierarchy_disabled()
                    .to_string();
                self.set_warning_banner(msg, cx);
                return;
            }
        }
        if self.multi_selected_count(cx) > 1 {
            self.batch_outdent_selected(window, cx);
            return;
        }
        let Some(row_id) = self.selected_row_id(cx) else {
            return;
        };
        let target = {
            let snap = &self.table_state.read(cx).delegate().snapshot;
            if !snap.is_tree_view() {
                return;
            }
            let Some(row) = snap.row(row_id) else {
                return;
            };
            let Some(parent_id) = row.parent_id else {
                return;
            };
            let grandparent_id = snap.row(parent_id).and_then(|p| p.parent_id);
            (grandparent_id, Some(parent_id))
        };
        self.execute_move_row(row_id, target.0, target.1, window, cx);
    }

    pub fn reparent_row(
        &mut self,
        row_id: RowId,
        new_parent_id: Option<RowId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) {
            return;
        }
        let after_sibling = {
            let snap = &self.table_state.read(cx).delegate().snapshot;
            if !snap.schema.tree_enabled {
                return;
            }
            if snap.row(row_id).map(|r| r.parent_id) == Some(new_parent_id) {
                return;
            }
            snap.siblings_of(new_parent_id)
                .into_iter()
                .rfind(|&id| id != row_id)
        };
        self.execute_move_row(row_id, new_parent_id, after_sibling, window, cx);
    }

    pub(super) fn execute_move_row(
        &mut self,
        row_id: RowId,
        new_parent_id: Option<RowId>,
        after_sibling: Option<RowId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let plan_res = {
            let snap = &self.table_state.read(cx).delegate().snapshot;
            let old_parent_id = snap.row(row_id).and_then(|r| r.parent_id);
            let old_sort_order = snap.row(row_id).map(|r| r.sort_order).unwrap_or(0.0);
            snap.plan_move_row(row_id, new_parent_id, after_sibling)
                .map(|plan| (old_parent_id, old_sort_order, plan))
        };

        let (old_parent_id, old_sort_order, plan) = match plan_res {
            Ok(triple) => triple,
            Err(err) => {
                self.banner = Some(BannerMessage {
                    kind: BannerKind::Error,
                    text: format!("Cannot move row #{row_id}: {err}"),
                });
                cx.notify();
                return;
            }
        };

        let mut recompute_ids = vec![row_id];
        if let Some(old_pid) = old_parent_id {
            recompute_ids.push(old_pid);
        }
        if let Some(new_pid) = new_parent_id {
            recompute_ids.push(new_pid);
        }

        let active_table = self.active_table_name.clone();
        let new_sort_order = match &plan {
            SortOrderPlan::Single(order) => *order,
            SortOrderPlan::Rebalance { new_order, .. } => *new_order,
        };
        let move_undo = UndoEntry::RowMoved {
            row_id,
            old_parent_id,
            old_sort_order,
            new_parent_id,
            new_sort_order,
        };

        match &mut self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::DemoInMemory { tables, .. } => {
                let apply_res = self.table_state.update(cx, |table, cx| {
                    let res = table.delegate_mut().snapshot.apply_move_local(
                        row_id,
                        new_parent_id,
                        &plan,
                    );
                    if res.is_ok() {
                        table.refresh(cx);
                    }
                    res
                });
                if let Err(err) = apply_res {
                    self.banner = Some(BannerMessage {
                        kind: BannerKind::Error,
                        text: format!("Cannot move row #{row_id}: {err}"),
                    });
                    cx.notify();
                    return;
                }
                self.undo.record(&active_table, move_undo);
                recompute_table_formulas(
                    &self.formula,
                    &self.table_state,
                    &self.selection,
                    &recompute_ids,
                    cx,
                );
                let snap = self.table_state.read(cx).delegate().snapshot.clone();
                tables.insert(active_table, snap);
                self.select_row_by_id(row_id, cx);
                cx.notify();
            }
            DbBackend::Connected { core, .. } => {
                let core = core.clone();
                let plan_clone = plan.clone();
                let table_name = active_table.clone();
                let rx = self.tokio.spawn(async move {
                    core.move_node_with_rebalance(&table_name, row_id, new_parent_id, &plan_clone)
                        .await
                });
                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update(cx, |this, cx| {
                        match res {
                            Ok(Ok(updated_row)) => {
                                this.undo.record(&active_table, move_undo);
                                if this.active_table_name == active_table {
                                    this.table_state.update(cx, |table, cx| {
                                        let snap = &mut table.delegate_mut().snapshot;
                                        let _ = snap.apply_move_local(row_id, new_parent_id, &plan);
                                        snap.upsert_row(updated_row);
                                        table.refresh(cx);
                                    });
                                    this.recompute_active_formulas_for(&recompute_ids, cx);
                                    this.mirror_active_snapshot_to_cache(false, cx);
                                    this.select_row_by_id(row_id, cx);
                                }
                            }
                            Ok(Err(err)) => {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Error,
                                    text: format!("Failed to move row #{row_id}: {err}"),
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

    pub fn toggle_row_expanded(&mut self, row_id: RowId, cx: &mut Context<Self>) {
        self.table_state.update(cx, |table, cx| {
            table.delegate_mut().snapshot.toggle_expand(row_id);
            table.refresh(cx);
        });
        cx.notify();
    }

    pub fn select_row_by_id(&mut self, row_id: RowId, cx: &mut Context<Self>) {
        let display_ix = self
            .table_state
            .read(cx)
            .delegate()
            .snapshot
            .display_index_of_row(row_id);
        if let Some(ix) = display_ix {
            self.table_state.update(cx, |table, cx| {
                table.set_selected_row(ix, cx);
            });
            self.sync_selection_from_row_ix(Some(ix), cx);
        }
    }

    /// Returns `true` when connected to a live PostgreSQL database (not Demo or Connecting).
    pub fn is_pg_connected(&self) -> bool {
        matches!(self.db, DbBackend::Connected { .. })
    }

    /// Returns the audit entry ID currently being rolled back, if any.
    pub fn rolling_back_audit_id(&self) -> Option<i64> {
        self.rolling_back_audit_id
    }

    /// Asynchronously load row-level audit history via `TokioBridge` (never blocks GPUI UI thread).
    /// Returns `None` when not connected to PostgreSQL (e.g. Demo mode).
    pub fn fetch_row_history(
        &self,
        table_name: String,
        row_id: RowId,
        limit: usize,
    ) -> Option<tokio::sync::oneshot::Receiver<Result<Vec<RowAuditEntry>, String>>> {
        let DbBackend::Connected { core, .. } = &self.db else {
            return None;
        };
        let core = core.clone();
        Some(self.tokio.spawn(async move {
            core.list_row_history(&table_name, row_id, limit, 0)
                .await
                .map_err(|e| e.to_string())
        }))
    }

    /// Roll back a single row to the state immediately before `audit_id` and refresh the active table.
    pub fn rollback_row_to_audit(
        &mut self,
        table_name: String,
        row_id: RowId,
        audit_id: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) || self.rolling_back_audit_id.is_some() {
            return;
        }
        let DbBackend::Connected { core, .. } = &self.db else {
            return;
        };
        self.rolling_back_audit_id = Some(audit_id);
        cx.notify();
        let core = core.clone();
        let preserved = self.capture_view_state(cx);
        let load_seq = self.table_load_seq;
        let target_table = table_name.clone();

        let rx = self.tokio.spawn(async move {
            let rb = core
                .rollback_row_to_audit(audit_id, Some("desktop-detail-card"))
                .await?;
            let empty_refs = HashMap::new();
            let (tables_res, loaded_res) = tokio::join!(
                core.list_tables(),
                core.load_evaluated_snapshot_with_cache(&target_table, &empty_refs)
            );
            Ok::<_, CoreError>((rb, tables_res?, loaded_res?))
        });

        cx.spawn_in(window, async move |weak, cx| {
            let res = rx.await;
            let _ = weak.update_in(cx, |this, _window, cx| {
                this.rolling_back_audit_id = None;
                let locale = crate::i18n::current_locale(cx);
                match res {
                    Ok(Ok((rb, tables, loaded))) => {
                        this.tables = tables;
                        this.prune_removed_tables_from_cache();
                        let is_current = this.table_load_seq == load_seq
                            && this.active_table_name == table_name;
                        this.record_loaded_into_cache(&loaded, is_current, cx);
                        if is_current {
                            this.apply_loaded_snapshot(
                                loaded.snapshot,
                                loaded.ref_index,
                                loaded.ref_schemas,
                                Some(preserved),
                                cx,
                            );
                            if rb.restored_row.is_some() {
                                this.select_row_by_id(row_id, cx);
                            } else {
                                this.selection.update(cx, |sel, cx| {
                                    sel.set_selection(this.active_table_name.clone(), None, cx);
                                });
                            }
                            this.selection.update(cx, |sel, cx| {
                                sel.notify_data_updated(cx);
                            });
                        }
                        this.banner = Some(BannerMessage {
                            kind: BannerKind::Info,
                            text: locale.history_rollback_success(
                                rb.row_id,
                                rb.skipped_columns.len(),
                                rb.parent_reset_to_root,
                            ),
                        });
                    }
                    Ok(Err(err)) => {
                        this.banner = Some(BannerMessage {
                            kind: BannerKind::Error,
                            text: locale.history_rollback_failed(&err.to_string()),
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
