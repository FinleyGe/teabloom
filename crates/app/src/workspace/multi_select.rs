use std::collections::{BTreeMap, HashSet, VecDeque};

use chrono::Utc;
use gpui_kit::{App, ClipboardItem, Context, Focusable as _, Window};
use teabloom_core::{
    AuditContext, BatchRowOp, CellValue, ChildDeletePolicy, ColType, ColumnSchema,
    MAX_BATCH_ROW_OPS, RowData, RowId, SortOrderPlan, TableSnapshot,
};

use crate::delegate::format_formula_display;
use crate::i18n::current_locale;
use crate::sheets::BatchEditForm;
use crate::undo::{BatchRowMove, UndoEntry};

use super::cache::{recompute_table_formulas, summarize_demo_tables};
use super::*;

impl WorkspaceView {
    // -----------------------------------------------------------------------
    // Multi-Row Selection State Helpers
    // -----------------------------------------------------------------------

    pub(super) fn sync_delegate_multi_selection(&mut self, cx: &mut Context<Self>) {
        let (selected, focused) = {
            let ch = self.selection.read(cx);
            (ch.active_multi_selected(), ch.active_row_id())
        };
        self.table_state.update(cx, |table, cx| {
            let delegate = table.delegate_mut();
            let changed =
                delegate.set_focused_row_id(focused) | delegate.set_selected_rows(selected);
            if changed {
                cx.notify();
            }
        });
    }

    pub fn multi_selected_count(&self, cx: &App) -> usize {
        self.selection.read(cx).active_multi_count()
    }

    /// Return all currently multi-selected row IDs in visible (document) order,
    /// appending any selected IDs that are currently folded/filtered out at the end.
    pub fn multi_selected_row_ids_in_order(&self, cx: &App) -> Vec<RowId> {
        let selected = self.selection.read(cx).active_multi_selected();
        if selected.is_empty() {
            return Vec::new();
        }
        let table = self.table_state.read(cx);
        let snap = &table.delegate().snapshot;
        let mut ordered = Vec::with_capacity(selected.len());
        let mut seen = HashSet::with_capacity(selected.len());
        for vis in &snap.tree.visible_rows {
            if selected.contains(&vis.row_id) && seen.insert(vis.row_id) {
                ordered.push(vis.row_id);
            }
        }
        let mut hidden: Vec<RowId> = selected
            .into_iter()
            .filter(|id| !seen.contains(id) && snap.rows.contains_key(id))
            .collect();
        hidden.sort_unstable();
        ordered.extend(hidden);
        ordered
    }

    fn visible_row_ids(&self, cx: &App) -> Vec<RowId> {
        self.table_state
            .read(cx)
            .delegate()
            .snapshot
            .tree
            .visible_rows
            .iter()
            .map(|v| v.row_id)
            .collect()
    }

    pub fn toggle_row_selection_by_id(
        &mut self,
        row_id: RowId,
        seed_from_active: bool,
        cx: &mut Context<Self>,
    ) {
        let table_name = self.active_table_name.clone();
        if table_name.is_empty() {
            return;
        }
        self.selection.update(cx, |ch, cx| {
            ch.toggle_multi_row(table_name, row_id, seed_from_active, cx);
        });
        if self.selection.read(cx).active_multi_count() == 0 {
            self.batch_edit_popover = None;
        }
        self.sync_delegate_multi_selection(cx);
        cx.notify();
    }

    pub fn toggle_row_selection_at(
        &mut self,
        row_ix: usize,
        seed_from_active: bool,
        cx: &mut Context<Self>,
    ) {
        let row_id = self
            .table_state
            .read(cx)
            .delegate()
            .snapshot
            .data_row_at(row_ix)
            .map(|v| v.row_id);
        if let Some(id) = row_id {
            self.toggle_row_selection_by_id(id, seed_from_active, cx);
        }
    }

    pub fn select_row_range_to_id(&mut self, target_row_id: RowId, cx: &mut Context<Self>) {
        let table_name = self.active_table_name.clone();
        if table_name.is_empty() {
            return;
        }
        let visible_ids = self.visible_row_ids(cx);
        if visible_ids.is_empty() {
            return;
        }
        self.selection.update(cx, |ch, cx| {
            ch.select_range(table_name, &visible_ids, target_row_id, cx);
        });
        self.sync_delegate_multi_selection(cx);
        cx.notify();
    }

    pub fn select_row_range_to(&mut self, row_ix: usize, cx: &mut Context<Self>) {
        let row_id = self
            .table_state
            .read(cx)
            .delegate()
            .snapshot
            .data_row_at(row_ix)
            .map(|v| v.row_id);
        if let Some(id) = row_id {
            self.select_row_range_to_id(id, cx);
        }
    }

    pub fn select_all_visible_rows(&mut self, cx: &mut Context<Self>) {
        let table_name = self.active_table_name.clone();
        if table_name.is_empty() {
            return;
        }
        let visible_ids = self.visible_row_ids(cx);
        if visible_ids.is_empty() {
            return;
        }
        let active = self
            .selection
            .read(cx)
            .active_row_id()
            .filter(|id| visible_ids.contains(id))
            .or_else(|| visible_ids.first().copied());
        let set: HashSet<RowId> = visible_ids.into_iter().collect();
        self.selection.update(cx, |ch, cx| {
            ch.set_multi_selection(table_name, set, active, cx);
        });
        self.sync_delegate_multi_selection(cx);
        cx.notify();
    }

    pub fn toggle_select_all_visible(&mut self, cx: &mut Context<Self>) {
        let visible_ids = self.visible_row_ids(cx);
        if visible_ids.is_empty() {
            return;
        }
        let current = self.selection.read(cx).active_multi_selected();
        let all_selected = visible_ids.iter().all(|id| current.contains(id));
        if all_selected {
            self.clear_multi_selection(cx);
        } else {
            self.select_all_visible_rows(cx);
        }
    }

    pub fn clear_multi_selection(&mut self, cx: &mut Context<Self>) -> bool {
        let table_name = self.active_table_name.clone();
        self.batch_edit_popover = None;
        let cleared = self
            .selection
            .update(cx, |ch, cx| ch.clear_multi_selection(&table_name, cx));
        if cleared {
            self.sync_delegate_multi_selection(cx);
            cx.notify();
        }
        cleared
    }

    pub fn toggle_current_row_selection(&mut self, cx: &mut Context<Self>) {
        if self.is_grid_editing(cx) {
            return;
        }
        if let Some(row_id) = self.selected_row_id(cx) {
            self.toggle_row_selection_by_id(row_id, false, cx);
        }
    }

    /// Extend or shrink contiguous row selection with `Shift+Up` / `Shift+Down`.
    pub fn extend_selection_vertical(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.is_grid_editing(cx) {
            return;
        }
        let (rows_count, current_row_ix, current_col_ix, target_row_id) = {
            let table = self.table_state.read(cx);
            let delegate = table.delegate();
            let count = delegate.snapshot.visible_count();
            if count == 0 {
                return;
            }
            let (cur_row, cur_col) = match table.selected_cell() {
                Some((r, c)) => (r, c),
                None => {
                    let r = table
                        .selected_row()
                        .or_else(|| {
                            self.selection
                                .read(cx)
                                .active_row_id()
                                .and_then(|id| delegate.snapshot.display_index_of_row(id))
                        })
                        .unwrap_or(0);
                    (r, delegate.data_col_offset())
                }
            };
            let display_total = delegate.snapshot.display_count();
            let mut next_row = cur_row as isize + delta;
            let mut found = None;
            while next_row >= 0 && (next_row as usize) < display_total {
                let candidate = next_row as usize;
                if let Some(v) = delegate.snapshot.data_row_at(candidate) {
                    found = Some((candidate, v.row_id));
                    break;
                }
                next_row += if delta >= 0 { 1 } else { -1 };
            }
            let (target_ix, rid) = match found {
                Some((ix, id)) => (ix, Some(id)),
                None => (cur_row, None),
            };
            (display_total, target_ix, cur_col, rid)
        };
        if rows_count == 0 {
            return;
        }
        let Some(target_row_id) = target_row_id else {
            return;
        };

        self.suppress_table_select_sync = true;
        self.table_state.update(cx, |table, cx| {
            table.set_selected_cell(current_row_ix, current_col_ix, cx);
            table.scroll_to_row(current_row_ix, cx);
        });
        self.suppress_table_select_sync = false;

        self.select_row_range_to_id(target_row_id, cx);
    }

    /// Handle `Escape` inside the grid: cancel edit -> close batch edit -> clear multi-selection.
    pub fn handle_grid_escape(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.cancel_row_drag(window, cx) {
            return;
        }
        if self.cancel_fill_drag(cx) {
            return;
        }
        if self.is_grid_editing(cx) {
            self.cancel_active_edit(window, cx);
            return;
        }
        if self.batch_edit_popover.is_some() {
            self.batch_edit_popover = None;
            cx.notify();
            return;
        }
        if self.clear_multi_selection(cx) {
            return;
        }
        if self.banner.is_some() {
            self.banner = None;
            cx.notify();
        }
    }

    pub fn focus_filter_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings_page.is_some() {
            return;
        }
        self.filter_input.update(cx, |inp, cx| {
            inp.focus(window, cx);
            inp.select_all(window, cx);
        });
    }

    pub fn set_filter_query(&mut self, query: String, window: &mut Window, cx: &mut Context<Self>) {
        self.suppress_filter_sync = true;
        self.filter_input.update(cx, |inp, cx| {
            inp.set_value(&query, window, cx);
        });
        self.suppress_filter_sync = false;
        self.table_state.update(cx, |table, cx| {
            table.delegate_mut().snapshot.set_filter(query.clone());
            table.refresh(cx);
        });
        if let Some(view) = self.active_view_mut() {
            view.config.filter_query = query;
        }
        self.schedule_active_view_save(window, cx);
        cx.notify();
    }

    pub fn copy_text_to_clipboard(&mut self, text: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.banner = Some(BannerMessage {
            kind: BannerKind::Info,
            text: current_locale(cx).banner_copied_cell().to_string(),
        });
        cx.notify();
    }

    pub fn expand_all_rows(&mut self, cx: &mut Context<Self>) {
        self.table_state.update(cx, |table, cx| {
            table.delegate_mut().snapshot.expand_all();
            table.refresh(cx);
        });
        cx.notify();
    }

    pub fn collapse_all_rows(&mut self, cx: &mut Context<Self>) {
        self.table_state.update(cx, |table, cx| {
            table.delegate_mut().snapshot.collapse_all();
            table.refresh(cx);
        });
        cx.notify();
    }

    // -----------------------------------------------------------------------
    // Copy Selection to Clipboard (TSV / Cell)
    // -----------------------------------------------------------------------

    pub fn copy_selection_to_clipboard(&mut self, cx: &mut Context<Self>) {
        if self.is_grid_editing(cx) {
            return;
        }
        let multi = self.multi_selected_row_ids_in_order(cx);
        if !multi.is_empty() {
            self.copy_rows_to_clipboard(&multi, cx);
            return;
        }

        // Single focused cell -> copy that cell's formatted text; fallback to active row TSV.
        let single_cell_text: Option<String> = {
            let table = self.table_state.read(cx);
            let delegate = table.delegate();
            table.selected_cell().and_then(|(row_ix, col_ix)| {
                let col = delegate.visible_column(col_ix)?;
                let vis = delegate.snapshot.data_row_at(row_ix)?;
                Some(format_cell_for_clipboard(delegate, vis.row_id, col))
            })
        };

        let locale = current_locale(cx);
        if let Some(text) = single_cell_text {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            self.banner = Some(BannerMessage {
                kind: BannerKind::Info,
                text: locale.banner_copied_cell().to_string(),
            });
            cx.notify();
        } else if let Some(row_id) = self.selected_row_id(cx) {
            self.copy_rows_to_clipboard(&[row_id], cx);
        }
    }

    pub fn copy_rows_to_clipboard(&mut self, row_ids: &[RowId], cx: &mut Context<Self>) {
        if row_ids.is_empty() {
            return;
        }
        let tsv = {
            let table = self.table_state.read(cx);
            let delegate = table.delegate();
            let offset = delegate.data_col_offset();
            let cols: Vec<&ColumnSchema> = (offset..offset + delegate.snapshot.schema.columns.len())
                .filter_map(|ix| delegate.visible_column(ix))
                .collect();
            build_rows_tsv(delegate, &cols, row_ids, row_ids.len() > 1)
        };
        cx.write_to_clipboard(ClipboardItem::new_string(tsv));
        let locale = current_locale(cx);
        self.banner = Some(BannerMessage {
            kind: BannerKind::Info,
            text: locale.banner_copied_rows(row_ids.len()),
        });
        cx.notify();
    }

    // -----------------------------------------------------------------------
    // Batch Edit Popover & Execution
    // -----------------------------------------------------------------------

    pub fn open_batch_edit_popover(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_writable(cx) || self.multi_selected_count(cx) == 0 {
            return;
        }
        let first_editable = {
            let table = self.table_state.read(cx);
            table
                .delegate()
                .snapshot
                .schema
                .columns
                .iter()
                .find(|c| !c.is_formula && c.col_type != ColType::Formula)
                .cloned()
        };
        let Some(col) = first_editable else {
            return;
        };
        self.close_column_popovers(cx);
        let form = BatchEditForm::new(&col, window, cx);
        if matches!(
            col.col_type,
            ColType::Text | ColType::Integer | ColType::Number | ColType::Date
        ) {
            let handle = form.value_input.focus_handle(cx);
            window.focus(&handle, cx);
        }
        self.batch_edit_popover = Some(form);
        cx.notify();
    }

    pub fn close_batch_edit_popover(&mut self, cx: &mut Context<Self>) {
        if self.batch_edit_popover.take().is_some() {
            cx.notify();
        }
    }

    pub fn submit_batch_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_writable(cx) {
            return;
        }
        let row_ids = self.multi_selected_row_ids_in_order(cx);
        if row_ids.is_empty() {
            self.batch_edit_popover = None;
            cx.notify();
            return;
        }

        let (col_name, clear_to_null, raw_text, bool_val, select_val, multi_vals, ref_val) = {
            let Some(form) = &self.batch_edit_popover else {
                return;
            };
            (
                form.col_name.clone(),
                form.clear_to_null,
                form.value_input.read(cx).value().to_string(),
                form.bool_value,
                form.select_value.clone(),
                form.multi_values.clone(),
                form.ref_value,
            )
        };

        let col = {
            let table = self.table_state.read(cx);
            table
                .delegate()
                .snapshot
                .schema
                .column_by_name(&col_name)
                .cloned()
        };
        let Some(col) = col else {
            return;
        };
        if col.is_formula || col.col_type == ColType::Formula {
            return;
        }

        let new_value = if clear_to_null {
            CellValue::Null
        } else {
            match col.col_type {
                ColType::Boolean => CellValue::Boolean(bool_val),
                ColType::SingleSelect => match select_val {
                    Some(v) if !v.is_empty() => CellValue::Text(v),
                    _ => CellValue::Null,
                },
                ColType::MultiSelect => {
                    if multi_vals.is_empty() {
                        CellValue::Null
                    } else {
                        CellValue::MultiSelect(multi_vals)
                    }
                }
                ColType::Reference => match ref_val {
                    Some(id) => CellValue::Integer(id),
                    None => CellValue::Null,
                },
                ColType::Text | ColType::Integer | ColType::Number | ColType::Date => {
                    match CellValue::parse_from_input(&col.name, col.col_type, &raw_text, &col.options)
                    {
                        Ok(v) => v,
                        Err(err) => {
                            if let Some(form) = &mut self.batch_edit_popover {
                                form.error = Some(err.to_string());
                            }
                            cx.notify();
                            return;
                        }
                    }
                }
                ColType::Formula => return,
            }
        };

        self.apply_batch_cell_edit(row_ids, col.name, new_value, window, cx);
    }

    pub fn apply_batch_cell_edit(
        &mut self,
        row_ids: Vec<RowId>,
        col_name: String,
        new_value: CellValue,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) || row_ids.is_empty() {
            return;
        }

        let target_table = self.active_table_name.clone();
        let changes: Vec<(RowId, CellValue, CellValue)> = {
            let snap = &self.table_state.read(cx).delegate().snapshot;
            row_ids
                .iter()
                .filter_map(|&id| {
                    let row = snap.row(id)?;
                    let old_val = row.get(&col_name).clone();
                    if old_val == new_value {
                        None
                    } else {
                        Some((id, old_val, new_value.clone()))
                    }
                })
                .collect()
        };

        self.batch_edit_popover = None;
        if changes.is_empty() {
            cx.notify();
            return;
        }

        let changed_ids: Vec<RowId> = changes.iter().map(|(id, _, _)| *id).collect();
        let locale = current_locale(cx);

        match &mut self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::DemoInMemory { tables, .. } => {
                self.table_state.update(cx, |table, cx| {
                    let snap = &mut table.delegate_mut().snapshot;
                    let now = Utc::now();
                    for (id, _, val) in &changes {
                        if let Some(mut row) = snap.row(*id).cloned() {
                            row.values.insert(col_name.clone(), val.clone());
                            row.row_version += 1;
                            row.updated_at = now;
                            snap.upsert_row(row);
                        }
                    }
                    table.refresh(cx);
                });
                recompute_table_formulas(
                    &self.formula,
                    &self.table_state,
                    &self.selection,
                    &changed_ids,
                    cx,
                );
                let snap = self.table_state.read(cx).delegate().snapshot.clone();
                tables.insert(target_table.clone(), snap);
                self.undo.record(
                    &target_table,
                    UndoEntry::BatchCellEdit {
                        col_name,
                        changes,
                    },
                );
                self.banner = Some(BannerMessage {
                    kind: BannerKind::Info,
                    text: locale.banner_batch_updated(changed_ids.len()),
                });
                cx.notify();
            }
            DbBackend::Connected { core, .. } => {
                let core = core.clone();
                let table_c = target_table.clone();
                let json_val = new_value.to_plain_json();
                let ops: Vec<BatchRowOp> = changes
                    .iter()
                    .map(|(id, _, _)| {
                        let mut patch = serde_json::Map::new();
                        patch.insert(col_name.clone(), json_val.clone());
                        BatchRowOp::Update {
                            id: Some(*id),
                            client_ref: None,
                            expected_row_version: None,
                            patch,
                        }
                    })
                    .collect();

                let rx = self.tokio.spawn(async move {
                    let audit = AuditContext::desktop().with_detail("batch_edit");
                    let mut version_updates: Vec<(RowId, i64)> = Vec::with_capacity(ops.len());
                    for chunk in ops.chunks(MAX_BATCH_ROW_OPS) {
                        let res = core.batch_write_rows(&table_c, chunk, Some(&audit)).await?;
                        for item in res.results {
                            if let (Some(rid), Some(ver)) = (item.row_id, item.row_version) {
                                version_updates.push((rid, ver));
                            }
                        }
                    }
                    Ok::<Vec<(RowId, i64)>, teabloom_core::CoreError>(version_updates)
                });

                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update(cx, |this, cx| {
                        match res {
                            Ok(Ok(version_updates)) => {
                                let ver_map: HashMap<RowId, i64> =
                                    version_updates.into_iter().collect();
                                if this.active_table_name == target_table {
                                    this.table_state.update(cx, |table, cx| {
                                        let snap = &mut table.delegate_mut().snapshot;
                                        let now = Utc::now();
                                        for (id, _, val) in &changes {
                                            if let Some(mut row) = snap.row(*id).cloned() {
                                                row.values.insert(col_name.clone(), val.clone());
                                                if let Some(&v) = ver_map.get(id) {
                                                    row.row_version = v;
                                                } else {
                                                    row.row_version += 1;
                                                }
                                                row.updated_at = now;
                                                snap.upsert_row(row);
                                            }
                                        }
                                        table.refresh(cx);
                                    });
                                    this.recompute_active_formulas_for(&changed_ids, cx);
                                    this.mirror_active_snapshot_to_cache(false, cx);
                                } else if let Some(entry) = this.table_cache.get_mut(&target_table)
                                {
                                    entry.dirty = true;
                                }
                                this.undo.record(
                                    &target_table,
                                    UndoEntry::BatchCellEdit { col_name, changes },
                                );
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Info,
                                    text: current_locale(cx)
                                        .banner_batch_updated(changed_ids.len()),
                                });
                            }
                            Ok(Err(err)) => {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Error,
                                    text: format!("Batch edit failed: {err}"),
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
    // Batch Delete (Tree-Safe, Single Undo Entry)
    // -----------------------------------------------------------------------

    pub fn delete_rows_with_policy(
        &mut self,
        row_ids: Vec<RowId>,
        policy: ChildDeletePolicy,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) || row_ids.is_empty() {
            return;
        }
        if row_ids.len() == 1 {
            self.delete_row_with_policy(row_ids[0], policy, window, cx);
            return;
        }

        let target_table = self.active_table_name.clone();
        let selected_set: HashSet<RowId> = row_ids.iter().copied().collect();

        let (effective_policy, delete_plan_ids, undo_entry, parent_ids_to_recompute, unselected_children) = {
            let snap = &self.table_state.read(cx).delegate().snapshot;
            let unselected_children = count_unselected_children(snap, &selected_set);
            if policy == ChildDeletePolicy::Reject && unselected_children > 0 {
                (
                    policy,
                    Vec::new(),
                    None,
                    Vec::new(),
                    unselected_children,
                )
            } else {
                // When Reject has zero unselected children, every child of a selected parent
                // is itself selected, so cascading the top-level selected roots deletes the exact set.
                let eff_policy = if policy == ChildDeletePolicy::Reject {
                    ChildDeletePolicy::Cascade
                } else {
                    policy
                };
                let (plan_ids, undo) = capture_batch_delete_undo(snap, &row_ids, eff_policy);
                let mut parents = Vec::new();
                for &id in &plan_ids {
                    if let Some(pid) = snap.row(id).and_then(|r| r.parent_id)
                        && !selected_set.contains(&pid)
                    {
                        parents.push(pid);
                    }
                }
                (eff_policy, plan_ids, Some(undo), parents, 0)
            }
        };

        if policy == ChildDeletePolicy::Reject && unselected_children > 0 {
            let locale = current_locale(cx);
            self.banner = Some(BannerMessage {
                kind: BannerKind::ConfirmBatchDeleteChildren {
                    row_ids: row_ids.clone(),
                },
                text: locale.banner_batch_delete_has_children(row_ids.len(), unselected_children),
            });
            cx.notify();
            return;
        }

        let Some(undo_entry) = undo_entry else {
            return;
        };
        if delete_plan_ids.is_empty() {
            return;
        }
        let deleted_total = match &undo_entry {
            UndoEntry::BatchRowsDeleted { deleted_rows, .. } => deleted_rows.len(),
            _ => delete_plan_ids.len(),
        };

        match &mut self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::DemoInMemory { tables, .. } => {
                self.table_state.update(cx, |table, cx| {
                    let snap = &mut table.delegate_mut().snapshot;
                    let _ = snap.remove_rows_local(&delete_plan_ids, effective_policy);
                    table.refresh(cx);
                });
                if !parent_ids_to_recompute.is_empty() {
                    recompute_table_formulas(
                        &self.formula,
                        &self.table_state,
                        &self.selection,
                        &parent_ids_to_recompute,
                        cx,
                    );
                }
                let snap = self.table_state.read(cx).delegate().snapshot.clone();
                let next_sel = snap.visible_row(0).map(|v| v.row_id);
                tables.insert(target_table.clone(), snap);
                self.tables = summarize_demo_tables(tables);
                self.undo.record(&target_table, undo_entry);
                self.batch_edit_popover = None;
                self.selection.update(cx, |ch, cx| {
                    ch.set_selection(target_table, next_sel, cx);
                });
                self.sync_delegate_multi_selection(cx);
                self.banner = Some(BannerMessage {
                    kind: BannerKind::Info,
                    text: current_locale(cx).banner_batch_deleted(deleted_total),
                });
                cx.notify();
            }
            DbBackend::Connected { core, .. } => {
                let core = core.clone();
                let table_c = target_table.clone();
                let ops: Vec<BatchRowOp> = delete_plan_ids
                    .iter()
                    .map(|&id| BatchRowOp::Delete {
                        id,
                        child_policy: effective_policy,
                    })
                    .collect();
                let rx = self.tokio.spawn(async move {
                    let audit = AuditContext::desktop().with_detail("batch_delete");
                    let mut total_deleted: u64 = 0;
                    for chunk in ops.chunks(MAX_BATCH_ROW_OPS) {
                        let res = core.batch_write_rows(&table_c, chunk, Some(&audit)).await?;
                        for item in res.results {
                            total_deleted += item.deleted_count.unwrap_or(0);
                        }
                    }
                    Ok::<u64, teabloom_core::CoreError>(total_deleted)
                });

                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update(cx, |this, cx| {
                        match res {
                            Ok(Ok(total_deleted)) => {
                                this.undo.record(&target_table, undo_entry);
                                if let Some(sum) =
                                    this.tables.iter_mut().find(|t| t.name == target_table)
                                {
                                    sum.row_count = (sum.row_count - total_deleted as i64).max(0);
                                }
                                if this.active_table_name == target_table {
                                    this.table_state.update(cx, |table, cx| {
                                        let snap = &mut table.delegate_mut().snapshot;
                                        let _ = snap
                                            .remove_rows_local(&delete_plan_ids, effective_policy);
                                        table.refresh(cx);
                                    });
                                    if !parent_ids_to_recompute.is_empty() {
                                        this.recompute_active_formulas_for(
                                            &parent_ids_to_recompute,
                                            cx,
                                        );
                                    }
                                    let next_sel = this
                                        .table_state
                                        .read(cx)
                                        .delegate()
                                        .snapshot
                                        .visible_row(0)
                                        .map(|v| v.row_id);
                                    this.batch_edit_popover = None;
                                    this.selection.update(cx, |ch, cx| {
                                        ch.set_selection(target_table.clone(), next_sel, cx);
                                    });
                                    this.sync_delegate_multi_selection(cx);
                                    this.mirror_active_snapshot_to_cache(true, cx);
                                } else if let Some(entry) = this.table_cache.get_mut(&target_table)
                                {
                                    entry.dirty = true;
                                }
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Info,
                                    text: current_locale(cx)
                                        .banner_batch_deleted(total_deleted as usize),
                                });
                            }
                            Ok(Err(err)) => {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Error,
                                    text: format!("Batch delete failed: {err}"),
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
    // Duplicate Row(s) (Cmd/Ctrl + D)
    // -----------------------------------------------------------------------

    pub fn duplicate_selected_rows(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_grid_editing(cx) {
            return;
        }
        let multi = self.multi_selected_row_ids_in_order(cx);
        let targets = if !multi.is_empty() {
            multi
        } else if let Some(id) = self.selected_row_id(cx) {
            vec![id]
        } else {
            return;
        };
        self.duplicate_rows(&targets, window, cx);
    }

    pub fn duplicate_rows(
        &mut self,
        source_ids: &[RowId],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) || source_ids.is_empty() {
            return;
        }
        let target_table = self.active_table_name.clone();

        // Collect source row clones and compute clean sort_orders for each parent.
        let planned: Vec<(Option<RowId>, f64, BTreeMap<String, CellValue>)> = {
            let snap = &self.table_state.read(cx).delegate().snapshot;
            let physical_cols: HashSet<&str> = snap
                .schema
                .columns
                .iter()
                .filter(|c| !c.is_formula && c.col_type != ColType::Formula)
                .map(|c| c.name.as_str())
                .collect();
            let mut next_order_by_parent: HashMap<Option<RowId>, f64> = HashMap::new();
            let mut out = Vec::with_capacity(source_ids.len());
            for &id in source_ids {
                let Some(row) = snap.row(id) else {
                    continue;
                };
                let parent_id = if snap.is_tree_view() {
                    row.parent_id
                } else {
                    None
                };
                let sort_order = *next_order_by_parent
                    .entry(parent_id)
                    .and_modify(|v| *v += 1000.0)
                    .or_insert_with(|| snap.next_sort_order_for_parent(parent_id));
                let mut vals = BTreeMap::new();
                for (k, v) in &row.values {
                    if physical_cols.contains(k.as_str()) {
                        vals.insert(k.clone(), v.clone());
                    }
                }
                out.push((parent_id, sort_order, vals));
            }
            out
        };

        if planned.is_empty() {
            return;
        }

        match &mut self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::DemoInMemory {
                tables,
                next_demo_id,
                ..
            } => {
                let now = Utc::now();
                let mut created_rows = Vec::with_capacity(planned.len());
                for (parent_id, sort_order, values) in planned {
                    let id = *next_demo_id;
                    *next_demo_id += 1;
                    created_rows.push(RowData {
                        id,
                        parent_id,
                        sort_order,
                        row_version: 1,
                        values,
                        created_at: now,
                        updated_at: now,
                    });
                }
                let created_ids: Vec<RowId> = created_rows.iter().map(|r| r.id).collect();
                self.table_state.update(cx, |table, cx| {
                    let snap = &mut table.delegate_mut().snapshot;
                    for row in &created_rows {
                        snap.upsert_row(row.clone());
                    }
                    table.refresh(cx);
                });
                recompute_table_formulas(
                    &self.formula,
                    &self.table_state,
                    &self.selection,
                    &created_ids,
                    cx,
                );
                let snap = self.table_state.read(cx).delegate().snapshot.clone();
                tables.insert(target_table.clone(), snap);
                self.tables = summarize_demo_tables(tables);
                self.undo.record(
                    &target_table,
                    UndoEntry::BatchRowsCreated {
                        rows: created_rows,
                        is_import: false,
                    },
                );
                if created_ids.len() == 1 {
                    self.selection.update(cx, |ch, cx| {
                        ch.set_selection(target_table, Some(created_ids[0]), cx);
                    });
                } else {
                    let first = created_ids.first().copied();
                    let set: HashSet<RowId> = created_ids.iter().copied().collect();
                    self.selection.update(cx, |ch, cx| {
                        ch.set_multi_selection(target_table, set, first, cx);
                    });
                }
                self.sync_delegate_multi_selection(cx);
                self.banner = Some(BannerMessage {
                    kind: BannerKind::Info,
                    text: current_locale(cx).banner_duplicated_rows(created_ids.len()),
                });
                cx.notify();
            }
            DbBackend::Connected { core, .. } => {
                let core = core.clone();
                let table_c = target_table.clone();
                let planned_c = planned.clone();
                let ops: Vec<BatchRowOp> = planned
                    .iter()
                    .map(|(parent_id, sort_order, vals)| {
                        let mut map = serde_json::Map::new();
                        for (k, v) in vals {
                            map.insert(k.clone(), v.to_plain_json());
                        }
                        BatchRowOp::Create {
                            client_ref: None,
                            parent_id: *parent_id,
                            parent_ref: None,
                            sort_order: Some(*sort_order),
                            values: map,
                        }
                    })
                    .collect();

                let rx = self.tokio.spawn(async move {
                    let audit = AuditContext::desktop().with_detail("duplicate_rows");
                    let mut created_meta: Vec<(RowId, i64)> = Vec::with_capacity(ops.len());
                    for chunk in ops.chunks(MAX_BATCH_ROW_OPS) {
                        let res = core.batch_write_rows(&table_c, chunk, Some(&audit)).await?;
                        for item in res.results {
                            if let Some(rid) = item.row_id {
                                created_meta.push((rid, item.row_version.unwrap_or(1)));
                            }
                        }
                    }
                    Ok::<Vec<(RowId, i64)>, teabloom_core::CoreError>(created_meta)
                });

                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update(cx, |this, cx| {
                        match res {
                            Ok(Ok(created_meta)) => {
                                let now = Utc::now();
                                let created_rows: Vec<RowData> = created_meta
                                    .into_iter()
                                    .zip(planned_c)
                                    .map(|((id, row_version), (parent_id, sort_order, values))| {
                                        RowData {
                                            id,
                                            parent_id,
                                            sort_order,
                                            row_version,
                                            values,
                                            created_at: now,
                                            updated_at: now,
                                        }
                                    })
                                    .collect();
                                let created_ids: Vec<RowId> =
                                    created_rows.iter().map(|r| r.id).collect();
                                if let Some(sum) =
                                    this.tables.iter_mut().find(|t| t.name == target_table)
                                {
                                    sum.row_count += created_rows.len() as i64;
                                }
                                this.undo.record(
                                    &target_table,
                                    UndoEntry::BatchRowsCreated {
                                        rows: created_rows.clone(),
                                        is_import: false,
                                    },
                                );
                                if this.active_table_name == target_table {
                                    this.table_state.update(cx, |table, cx| {
                                        let snap = &mut table.delegate_mut().snapshot;
                                        for row in &created_rows {
                                            snap.upsert_row(row.clone());
                                        }
                                        table.refresh(cx);
                                    });
                                    this.recompute_active_formulas_for(&created_ids, cx);
                                    if created_ids.len() == 1 {
                                        this.selection.update(cx, |ch, cx| {
                                            ch.set_selection(
                                                target_table.clone(),
                                                Some(created_ids[0]),
                                                cx,
                                            );
                                        });
                                    } else {
                                        let first = created_ids.first().copied();
                                        let set: HashSet<RowId> =
                                            created_ids.iter().copied().collect();
                                        this.selection.update(cx, |ch, cx| {
                                            ch.set_multi_selection(
                                                target_table.clone(),
                                                set,
                                                first,
                                                cx,
                                            );
                                        });
                                    }
                                    this.sync_delegate_multi_selection(cx);
                                    this.mirror_active_snapshot_to_cache(true, cx);
                                } else if let Some(entry) = this.table_cache.get_mut(&target_table)
                                {
                                    entry.dirty = true;
                                }
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Info,
                                    text: current_locale(cx)
                                        .banner_duplicated_rows(created_ids.len()),
                                });
                            }
                            Ok(Err(err)) => {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Error,
                                    text: format!("Duplicate failed: {err}"),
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
    // Batch Tree Moves (Indent / Outdent / Move Up / Move Down)
    // -----------------------------------------------------------------------

    pub(super) fn batch_indent_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let selected = self.multi_selected_row_ids_in_order(cx);
        if selected.len() <= 1 {
            return;
        }
        let moves = {
            let mut sim = self.table_state.read(cx).delegate().snapshot.clone();
            if !sim.is_tree_view() {
                return;
            }
            let selected_set: HashSet<RowId> = selected.iter().copied().collect();
            let top_roots = filter_top_level_roots(&sim, &selected_set, &selected);
            let mut planned = Vec::new();
            for row_id in top_roots {
                let Some(row) = sim.row(row_id).cloned() else {
                    continue;
                };
                let siblings = sim.siblings_of(row.parent_id);
                let Some(pos) = siblings.iter().position(|&id| id == row_id) else {
                    continue;
                };
                if pos == 0 {
                    continue;
                }
                let new_parent = Some(siblings[pos - 1]);
                let after_sibling = sim.siblings_of(new_parent).last().copied();
                if let Ok(plan) = sim.plan_move_row(row_id, new_parent, after_sibling) {
                    let new_sort = extract_target_sort(&plan);
                    apply_plan_to_snapshot(&mut sim, row_id, new_parent, &plan);
                    planned.push(BatchRowMove {
                        row_id,
                        old_parent_id: row.parent_id,
                        old_sort_order: row.sort_order,
                        new_parent_id: new_parent,
                        new_sort_order: new_sort,
                    });
                }
            }
            planned
        };
        if !moves.is_empty() {
            self.execute_batch_moves(moves, "batch_indent", window, cx);
        }
    }

    pub(super) fn batch_outdent_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let selected = self.multi_selected_row_ids_in_order(cx);
        if selected.len() <= 1 {
            return;
        }
        let moves = {
            let mut sim = self.table_state.read(cx).delegate().snapshot.clone();
            if !sim.is_tree_view() {
                return;
            }
            let selected_set: HashSet<RowId> = selected.iter().copied().collect();
            // Process in reverse visible order so outdented siblings preserve their relative order.
            let mut top_roots = filter_top_level_roots(&sim, &selected_set, &selected);
            top_roots.reverse();
            let mut planned = Vec::new();
            for row_id in top_roots {
                let Some(row) = sim.row(row_id).cloned() else {
                    continue;
                };
                let Some(parent_id) = row.parent_id else {
                    continue;
                };
                let grandparent_id = sim.row(parent_id).and_then(|p| p.parent_id);
                if let Ok(plan) = sim.plan_move_row(row_id, grandparent_id, Some(parent_id)) {
                    let new_sort = extract_target_sort(&plan);
                    apply_plan_to_snapshot(&mut sim, row_id, grandparent_id, &plan);
                    planned.push(BatchRowMove {
                        row_id,
                        old_parent_id: row.parent_id,
                        old_sort_order: row.sort_order,
                        new_parent_id: grandparent_id,
                        new_sort_order: new_sort,
                    });
                }
            }
            planned
        };
        if !moves.is_empty() {
            self.execute_batch_moves(moves, "batch_outdent", window, cx);
        }
    }

    pub(super) fn batch_move_selected_vertical(
        &mut self,
        delta: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let selected = self.multi_selected_row_ids_in_order(cx);
        if selected.len() <= 1 {
            return;
        }
        let (moves, had_sort) = {
            let mut sim = self.table_state.read(cx).delegate().snapshot.clone();
            if !sim.is_tree_view() {
                return;
            }
            let had_sort = sim.sort.is_some();
            if had_sort {
                sim.set_sort(None);
            }
            let selected_set: HashSet<RowId> = selected.iter().copied().collect();
            let mut top_roots = filter_top_level_roots(&sim, &selected_set, &selected);
            if delta > 0 {
                top_roots.reverse();
            }
            let mut planned = Vec::new();
            for row_id in top_roots {
                let Some(row) = sim.row(row_id).cloned() else {
                    continue;
                };
                let siblings = sim.siblings_of(row.parent_id);
                let Some(pos) = siblings.iter().position(|&id| id == row_id) else {
                    continue;
                };
                let target_pos =
                    (pos as isize + delta).clamp(0, siblings.len().saturating_sub(1) as isize)
                        as usize;
                if target_pos == pos {
                    continue;
                }
                let without_self: Vec<RowId> =
                    siblings.into_iter().filter(|&id| id != row_id).collect();
                let after_sibling = if target_pos == 0 {
                    None
                } else {
                    without_self.get(target_pos - 1).copied()
                };
                if let Ok(plan) = sim.plan_move_row(row_id, row.parent_id, after_sibling) {
                    let new_sort = extract_target_sort(&plan);
                    apply_plan_to_snapshot(&mut sim, row_id, row.parent_id, &plan);
                    planned.push(BatchRowMove {
                        row_id,
                        old_parent_id: row.parent_id,
                        old_sort_order: row.sort_order,
                        new_parent_id: row.parent_id,
                        new_sort_order: new_sort,
                    });
                }
            }
            (planned, had_sort)
        };
        if had_sort {
            self.table_state.update(cx, |table, cx| {
                table.delegate_mut().snapshot.set_sort(None);
                table.refresh(cx);
            });
        }
        if !moves.is_empty() {
            self.execute_batch_moves(moves, "batch_move", window, cx);
        }
    }

    pub(super) fn execute_batch_moves(
        &mut self,
        moves: Vec<BatchRowMove>,
        audit_detail: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if moves.is_empty() {
            return;
        }
        let target_table = self.active_table_name.clone();
        let mut recompute_ids: Vec<RowId> = Vec::new();
        for m in &moves {
            recompute_ids.push(m.row_id);
            if let Some(p) = m.old_parent_id {
                recompute_ids.push(p);
            }
            if let Some(p) = m.new_parent_id {
                recompute_ids.push(p);
            }
        }

        match &mut self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::DemoInMemory { tables, .. } => {
                self.table_state.update(cx, |table, cx| {
                    let snap = &mut table.delegate_mut().snapshot;
                    let now = Utc::now();
                    for m in &moves {
                        if let Some(row) = snap.rows.get_mut(&m.row_id) {
                            row.parent_id = m.new_parent_id;
                            row.sort_order = m.new_sort_order;
                            row.row_version += 1;
                            row.updated_at = now;
                        }
                        if let Some(pid) = m.new_parent_id {
                            snap.tree.expanded.insert(pid);
                        }
                    }
                    snap.rebuild_index();
                    table.refresh(cx);
                });
                recompute_table_formulas(
                    &self.formula,
                    &self.table_state,
                    &self.selection,
                    &recompute_ids,
                    cx,
                );
                let snap = self.table_state.read(cx).delegate().snapshot.clone();
                tables.insert(target_table.clone(), snap);
                self.undo
                    .record(&target_table, UndoEntry::BatchRowsMoved { moves });
                self.banner = None;
                cx.notify();
            }
            DbBackend::Connected { core, .. } => {
                let core = core.clone();
                let table_c = target_table.clone();
                let ops: Vec<BatchRowOp> = moves
                    .iter()
                    .map(|m| BatchRowOp::MoveNode {
                        id: Some(m.row_id),
                        client_ref: None,
                        new_parent_id: m.new_parent_id,
                        new_parent_ref: None,
                        new_sort_order: Some(m.new_sort_order),
                    })
                    .collect();

                let rx = self.tokio.spawn(async move {
                    let audit = AuditContext::desktop().with_detail(audit_detail);
                    let mut versions: Vec<(RowId, i64)> = Vec::with_capacity(ops.len());
                    for chunk in ops.chunks(MAX_BATCH_ROW_OPS) {
                        let res = core.batch_write_rows(&table_c, chunk, Some(&audit)).await?;
                        for item in res.results {
                            if let (Some(rid), Some(ver)) = (item.row_id, item.row_version) {
                                versions.push((rid, ver));
                            }
                        }
                    }
                    Ok::<Vec<(RowId, i64)>, teabloom_core::CoreError>(versions)
                });

                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update(cx, |this, cx| {
                        match res {
                            Ok(Ok(versions)) => {
                                let ver_map: HashMap<RowId, i64> = versions.into_iter().collect();
                                if this.active_table_name == target_table {
                                    this.table_state.update(cx, |table, cx| {
                                        let snap = &mut table.delegate_mut().snapshot;
                                        let now = Utc::now();
                                        for m in &moves {
                                            if let Some(row) = snap.rows.get_mut(&m.row_id) {
                                                row.parent_id = m.new_parent_id;
                                                row.sort_order = m.new_sort_order;
                                                if let Some(&v) = ver_map.get(&m.row_id) {
                                                    row.row_version = v;
                                                } else {
                                                    row.row_version += 1;
                                                }
                                                row.updated_at = now;
                                            }
                                            if let Some(pid) = m.new_parent_id {
                                                snap.tree.expanded.insert(pid);
                                            }
                                        }
                                        snap.rebuild_index();
                                        table.refresh(cx);
                                    });
                                    this.recompute_active_formulas_for(&recompute_ids, cx);
                                    this.mirror_active_snapshot_to_cache(false, cx);
                                } else if let Some(entry) = this.table_cache.get_mut(&target_table)
                                {
                                    entry.dirty = true;
                                }
                                this.undo
                                    .record(&target_table, UndoEntry::BatchRowsMoved { moves });
                                this.banner = None;
                            }
                            Ok(Err(err)) => {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Error,
                                    text: format!("Batch move failed: {err}"),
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
}

// ---------------------------------------------------------------------------
// Pure Helpers (Tested)
// ---------------------------------------------------------------------------

fn format_cell_for_clipboard(
    delegate: &TreeGridDelegate,
    row_id: RowId,
    col: &ColumnSchema,
) -> String {
    let val = delegate.snapshot.cell_value(row_id, col);
    let raw = if col.col_type == ColType::Reference {
        val.as_row_id()
            .map(|id| delegate.reference_display_label(col, id))
            .unwrap_or_default()
    } else if col.is_formula || col.col_type == ColType::Formula {
        format_formula_display(val, col.options.unit.as_deref())
    } else {
        val.display_string()
    };
    sanitize_tsv_cell(&raw)
}

fn sanitize_tsv_cell(raw: &str) -> String {
    raw.replace(['\t', '\r', '\n'], " ")
}

fn build_rows_tsv(
    delegate: &TreeGridDelegate,
    cols: &[&ColumnSchema],
    row_ids: &[RowId],
    include_header: bool,
) -> String {
    let mut lines = Vec::with_capacity(row_ids.len() + usize::from(include_header));
    if include_header {
        let header: Vec<String> = cols
            .iter()
            .map(|c| sanitize_tsv_cell(&c.display_name))
            .collect();
        lines.push(header.join("\t"));
    }
    for &rid in row_ids {
        let cells: Vec<String> = cols
            .iter()
            .map(|col| format_cell_for_clipboard(delegate, rid, col))
            .collect();
        lines.push(cells.join("\t"));
    }
    lines.join("\n")
}

/// Filter `ordered_ids` to only rows that have no ancestor in `selected_set`.
pub(super) fn filter_top_level_roots(
    snap: &TableSnapshot,
    selected_set: &HashSet<RowId>,
    ordered_ids: &[RowId],
) -> Vec<RowId> {
    let mut roots = Vec::new();
    for &id in ordered_ids {
        if !selected_set.contains(&id) {
            continue;
        }
        let mut has_selected_ancestor = false;
        let mut cursor = snap.row(id).and_then(|r| r.parent_id);
        let mut guard = 0usize;
        while let Some(pid) = cursor {
            if selected_set.contains(&pid) {
                has_selected_ancestor = true;
                break;
            }
            cursor = snap.row(pid).and_then(|r| r.parent_id);
            guard += 1;
            if guard > 256 {
                break;
            }
        }
        if !has_selected_ancestor {
            roots.push(id);
        }
    }
    roots
}

/// Count direct children of rows in `selected_set` that are NOT themselves selected.
pub(super) fn count_unselected_children(
    snap: &TableSnapshot,
    selected_set: &HashSet<RowId>,
) -> usize {
    snap.rows
        .values()
        .filter(|row| {
            !selected_set.contains(&row.id)
                && row.parent_id.is_some_and(|pid| selected_set.contains(&pid))
        })
        .count()
}

/// Compute the delete order and reversible [`UndoEntry::BatchRowsDeleted`] BEFORE deleting.
pub(super) fn capture_batch_delete_undo(
    snap: &TableSnapshot,
    ordered_ids: &[RowId],
    policy: ChildDeletePolicy,
) -> (Vec<RowId>, UndoEntry) {
    let selected_set: HashSet<RowId> = ordered_ids.iter().copied().collect();
    match policy {
        ChildDeletePolicy::Cascade | ChildDeletePolicy::Reject => {
            let roots = filter_top_level_roots(snap, &selected_set, ordered_ids);
            let mut deleted_rows = Vec::new();
            let mut seen = HashSet::new();
            let mut queue = VecDeque::new();
            for &root in &roots {
                queue.push_back(root);
            }
            while let Some(cur) = queue.pop_front() {
                if !seen.insert(cur) {
                    continue;
                }
                if let Some(row) = snap.row(cur) {
                    deleted_rows.push(row.clone());
                }
                let mut children: Vec<&RowData> = snap
                    .rows
                    .values()
                    .filter(|r| r.parent_id == Some(cur))
                    .collect();
                children.sort_by(|a, b| {
                    a.sort_order
                        .total_cmp(&b.sort_order)
                        .then_with(|| a.id.cmp(&b.id))
                });
                for ch in children {
                    queue.push_back(ch.id);
                }
            }
            let entry = UndoEntry::BatchRowsDeleted {
                policy: ChildDeletePolicy::Cascade,
                root_ids: roots.clone(),
                deleted_rows,
                reparented_children: Vec::new(),
            };
            (roots, entry)
        }
        ChildDeletePolicy::Reparent => {
            // Sort selected rows by depth descending (deepest first) for safe bottom-up deletion,
            // and depth ascending (parent before child) for restoring on Undo.
            let mut with_depth: Vec<(usize, usize, RowId)> = ordered_ids
                .iter()
                .enumerate()
                .filter(|(_, id)| snap.rows.contains_key(id))
                .map(|(ord, &id)| (row_depth(snap, id), ord, id))
                .collect();

            // Parent-before-child order for Undo restore:
            with_depth.sort_by_key(|&(d, ord, _)| (d, ord));
            let deleted_rows: Vec<RowData> = with_depth
                .iter()
                .filter_map(|(_, _, id)| snap.row(*id).cloned())
                .collect();

            // Surviving children whose direct parent is being deleted get reparented to the
            // nearest surviving ancestor.
            let reparented_children: Vec<(RowId, Option<RowId>, Option<RowId>)> = snap
                .rows
                .values()
                .filter(|r| {
                    !selected_set.contains(&r.id)
                        && r.parent_id.is_some_and(|pid| selected_set.contains(&pid))
                })
                .map(|child| {
                    let old_parent = child.parent_id;
                    let mut new_parent = old_parent;
                    let mut guard = 0usize;
                    while let Some(pid) = new_parent {
                        if !selected_set.contains(&pid) {
                            break;
                        }
                        new_parent = snap.row(pid).and_then(|r| r.parent_id);
                        guard += 1;
                        if guard > 256 {
                            new_parent = None;
                            break;
                        }
                    }
                    (child.id, old_parent, new_parent)
                })
                .collect();

            // Bottom-up delete order (deepest first) so each PG DELETE reparents cleanly.
            with_depth.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            let delete_order: Vec<RowId> = with_depth.into_iter().map(|(_, _, id)| id).collect();

            let entry = UndoEntry::BatchRowsDeleted {
                policy: ChildDeletePolicy::Reparent,
                root_ids: delete_order.clone(),
                deleted_rows,
                reparented_children,
            };
            (delete_order, entry)
        }
    }
}

fn row_depth(snap: &TableSnapshot, row_id: RowId) -> usize {
    let mut depth = 0usize;
    let mut cursor = snap.row(row_id).and_then(|r| r.parent_id);
    while let Some(pid) = cursor {
        depth += 1;
        cursor = snap.row(pid).and_then(|r| r.parent_id);
        if depth > 256 {
            break;
        }
    }
    depth
}

fn extract_target_sort(plan: &SortOrderPlan) -> f64 {
    match plan {
        SortOrderPlan::Single(new_order) | SortOrderPlan::Rebalance { new_order, .. } => *new_order,
    }
}

fn apply_plan_to_snapshot(
    snap: &mut TableSnapshot,
    row_id: RowId,
    new_parent_id: Option<RowId>,
    plan: &SortOrderPlan,
) {
    match plan {
        SortOrderPlan::Single(new_order) => {
            if let Some(row) = snap.rows.get_mut(&row_id) {
                row.parent_id = new_parent_id;
                row.sort_order = *new_order;
            }
        }
        SortOrderPlan::Rebalance { updates, new_order } => {
            for &(id, sort_order) in updates {
                if let Some(row) = snap.rows.get_mut(&id) {
                    row.sort_order = sort_order;
                }
            }
            if let Some(row) = snap.rows.get_mut(&row_id) {
                row.parent_id = new_parent_id;
                row.sort_order = *new_order;
            }
        }
    }
    if let Some(pid) = new_parent_id {
        snap.tree.expanded.insert(pid);
    }
    snap.rebuild_index();
}

#[cfg(test)]
mod tests {
    use super::*;
    use teabloom_core::{ColumnOptions, TableSchema};

    fn test_snapshot() -> TableSnapshot {
        let now = Utc::now();
        let schema = TableSchema {
            id: 1,
            name: "tasks".to_string(),
            display_name: "Tasks".to_string(),
            tree_enabled: true,
            primary_col_id: Some(1),
            columns: vec![ColumnSchema {
                id: 1,
                table_id: 1,
                name: "title".to_string(),
                display_name: "Title".to_string(),
                col_type: ColType::Text,
                is_formula: false,
                formula_expr: None,
                formula_version: 0,
                options: ColumnOptions::default(),
                width_px: 200.0,
                position: 0,
            }],
        };
        let row = |id: RowId, parent_id: Option<RowId>, sort: f64| RowData {
            id,
            parent_id,
            sort_order: sort,
            row_version: 1,
            values: BTreeMap::from([("title".into(), CellValue::Text(format!("Item {id}")))]),
            created_at: now,
            updated_at: now,
        };
        // Tree: 1 -> (2 -> 4, 3), 5
        TableSnapshot::new(
            schema,
            vec![
                row(1, None, 1000.0),
                row(2, Some(1), 1000.0),
                row(4, Some(2), 1000.0),
                row(3, Some(1), 2000.0),
                row(5, None, 2000.0),
            ],
        )
    }

    #[test]
    fn filter_top_level_roots_drops_selected_descendants() {
        let snap = test_snapshot();
        let ordered = vec![1, 2, 4, 5];
        let set: HashSet<RowId> = ordered.iter().copied().collect();
        assert_eq!(filter_top_level_roots(&snap, &set, &ordered), vec![1, 5]);
    }

    #[test]
    fn count_unselected_children_detects_orphaned_subtrees() {
        let snap = test_snapshot();
        // Selecting 1 and 2 leaves child 3 (of 1) and child 4 (of 2) unselected.
        assert_eq!(count_unselected_children(&snap, &HashSet::from([1, 2])), 2);
        // Selecting entire subtree 1, 2, 3, 4 leaves 0 unselected children.
        assert_eq!(
            count_unselected_children(&snap, &HashSet::from([1, 2, 3, 4])),
            0
        );
    }

    #[test]
    fn capture_batch_delete_reparent_resolves_grandparent_and_bottom_up_order() {
        let snap = test_snapshot();
        // Delete 1 and 2 with Reparent -> 3 and 4 should reparent to None (root);
        // delete order is deepest first: [2, 1], restore order is parent first: [1, 2].
        let (plan_ids, entry) =
            capture_batch_delete_undo(&snap, &[1, 2], ChildDeletePolicy::Reparent);
        assert_eq!(plan_ids, vec![2, 1]);
        match entry {
            UndoEntry::BatchRowsDeleted {
                deleted_rows,
                reparented_children,
                ..
            } => {
                let restore_ids: Vec<RowId> = deleted_rows.iter().map(|r| r.id).collect();
                assert_eq!(restore_ids, vec![1, 2]);
                let mut rep = reparented_children;
                rep.sort_by_key(|(id, _, _)| *id);
                assert_eq!(rep, vec![(3, Some(1), None), (4, Some(2), None)]);
            }
            _ => panic!("expected BatchRowsDeleted"),
        }
    }
}
