use std::collections::{BTreeMap, HashMap};

use chrono::Utc;
use gpui_kit::{Context, Window};
use teabloom_core::{
    AuditContext, BatchRowOp, CellValue, ChildDeletePolicy, MAX_BATCH_ROW_OPS, RowData, RowId,
    TableSchema, TableSnapshot,
};
use crate::undo::UndoEntry;

use super::cache::{recompute_table_formulas, summarize_demo_tables};
use super::{BannerKind, BannerMessage, DbBackend, WorkspaceView};

impl WorkspaceView {
    // -----------------------------------------------------------------------
    // Per-Table Undo / Redo Execution
    // -----------------------------------------------------------------------

    pub fn perform_undo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_writable(cx) || self.is_grid_editing(cx) || self.active_table_name.is_empty()
        {
            return;
        }
        let table = self.active_table_name.clone();
        let Some(entry) = self.undo.pop_undo(&table) else {
            return;
        };
        self.undo.push_redo(&table, entry.clone());
        self.apply_undo_or_redo(table, entry, true, window, cx);
    }

    pub fn perform_redo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_writable(cx) || self.is_grid_editing(cx) || self.active_table_name.is_empty()
        {
            return;
        }
        let table = self.active_table_name.clone();
        let Some(entry) = self.undo.pop_redo(&table) else {
            return;
        };
        self.undo.push_undo_only(&table, entry.clone());
        self.apply_undo_or_redo(table, entry, false, window, cx);
    }

    pub(super) fn apply_undo_or_redo(
        &mut self,
        target_table: String,
        entry: UndoEntry,
        is_undo: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let verb = if is_undo { "Undid" } else { "Redid" };
        let label = entry.label();
        let schema = self.table_state.read(cx).delegate().snapshot.schema.clone();

        match entry {
            UndoEntry::CellEdit {
                row_id,
                col_name,
                old_value,
                new_value,
            } => {
                let target_val = if is_undo { old_value } else { new_value };
                self.apply_undo_cell_edit(
                    target_table,
                    schema,
                    row_id,
                    col_name,
                    target_val,
                    verb,
                    label,
                    window,
                    cx,
                );
            }
            UndoEntry::RowFieldsEdit {
                row_id,
                old_values,
                new_values,
            } => {
                let patch = if is_undo { old_values } else { new_values };
                self.apply_undo_row_fields_edit(
                    target_table,
                    schema,
                    row_id,
                    patch,
                    verb,
                    label,
                    window,
                    cx,
                );
            }
            UndoEntry::RowCreated { row } => {
                if is_undo {
                    self.apply_delete_row_for_undo(
                        target_table,
                        schema,
                        row.id,
                        row.parent_id,
                        ChildDeletePolicy::Cascade,
                        verb,
                        label,
                        window,
                        cx,
                    );
                } else {
                    self.apply_restore_rows_for_undo(
                        target_table,
                        vec![row],
                        Vec::new(),
                        verb,
                        label,
                        window,
                        cx,
                    );
                }
            }
            UndoEntry::RowsDeleted {
                policy,
                deleted_rows,
                reparented_children,
            } => {
                if is_undo {
                    self.apply_restore_rows_for_undo(
                        target_table,
                        deleted_rows,
                        reparented_children,
                        verb,
                        label,
                        window,
                        cx,
                    );
                } else if let Some(root) = deleted_rows.first() {
                    self.apply_delete_row_for_undo(
                        target_table,
                        schema,
                        root.id,
                        root.parent_id,
                        policy,
                        verb,
                        label,
                        window,
                        cx,
                    );
                }
            }
            UndoEntry::RowMoved {
                row_id,
                old_parent_id,
                old_sort_order,
                new_parent_id,
                new_sort_order,
            } => {
                let (dest_parent, dest_sort) = if is_undo {
                    (old_parent_id, old_sort_order)
                } else {
                    (new_parent_id, new_sort_order)
                };
                let mut recompute_ids = vec![row_id];
                if let Some(pid) = old_parent_id {
                    recompute_ids.push(pid);
                }
                if let Some(pid) = new_parent_id {
                    recompute_ids.push(pid);
                }
                self.apply_undo_row_moved(
                    target_table,
                    schema,
                    row_id,
                    dest_parent,
                    dest_sort,
                    recompute_ids,
                    verb,
                    label,
                    window,
                    cx,
                );
            }
            UndoEntry::BatchCellEdit { col_name, changes } => {
                let updates: Vec<(RowId, CellValue)> = changes
                    .into_iter()
                    .map(|(rid, old_v, new_v)| (rid, if is_undo { old_v } else { new_v }))
                    .collect();
                self.apply_undo_batch_cell_edit(
                    target_table,
                    col_name,
                    updates,
                    verb,
                    label,
                    window,
                    cx,
                );
            }
            UndoEntry::BatchRowsCreated { rows, .. } => {
                if is_undo {
                    let inserted_set: std::collections::HashSet<RowId> =
                        rows.iter().map(|r| r.id).collect();
                    let root_ids: Vec<RowId> = rows
                        .iter()
                        .filter(|r| r.parent_id.is_none_or(|pid| !inserted_set.contains(&pid)))
                        .map(|r| r.id)
                        .collect();
                    let parent_ids: Vec<RowId> = rows
                        .iter()
                        .filter_map(|r| r.parent_id)
                        .filter(|pid| !inserted_set.contains(pid))
                        .collect();
                    self.apply_batch_delete_for_undo(
                        target_table,
                        root_ids,
                        parent_ids,
                        ChildDeletePolicy::Cascade,
                        verb,
                        label,
                        window,
                        cx,
                    );
                } else {
                    self.apply_restore_rows_for_undo(
                        target_table,
                        rows,
                        Vec::new(),
                        verb,
                        label,
                        window,
                        cx,
                    );
                }
            }
            UndoEntry::BatchRowsDeleted {
                policy,
                root_ids,
                deleted_rows,
                reparented_children,
            } => {
                if is_undo {
                    self.apply_restore_rows_for_undo(
                        target_table,
                        deleted_rows,
                        reparented_children,
                        verb,
                        label,
                        window,
                        cx,
                    );
                } else {
                    let parent_ids: Vec<RowId> =
                        deleted_rows.iter().filter_map(|r| r.parent_id).collect();
                    self.apply_batch_delete_for_undo(
                        target_table,
                        root_ids,
                        parent_ids,
                        policy,
                        verb,
                        label,
                        window,
                        cx,
                    );
                }
            }
            UndoEntry::BatchRowsMoved { moves } => {
                let ordered_moves: Vec<(RowId, Option<RowId>, f64)> = if is_undo {
                    moves
                        .iter()
                        .rev()
                        .map(|m| (m.row_id, m.old_parent_id, m.old_sort_order))
                        .collect()
                } else {
                    moves
                        .iter()
                        .map(|m| (m.row_id, m.new_parent_id, m.new_sort_order))
                        .collect()
                };
                let mut recompute_ids = Vec::new();
                for m in &moves {
                    recompute_ids.push(m.row_id);
                    if let Some(p) = m.old_parent_id {
                        recompute_ids.push(p);
                    }
                    if let Some(p) = m.new_parent_id {
                        recompute_ids.push(p);
                    }
                }
                self.apply_undo_batch_moved(
                    target_table,
                    ordered_moves,
                    recompute_ids,
                    verb,
                    label,
                    window,
                    cx,
                );
            }
            UndoEntry::BatchPaste {
                updated_cells,
                inserted_rows,
            } => {
                let updates: Vec<(RowId, BTreeMap<String, CellValue>)> = updated_cells
                    .into_iter()
                    .map(|(rid, old_v, new_v)| (rid, if is_undo { old_v } else { new_v }))
                    .collect();
                let (delete_ids, restore_rows, audit_detail) = if is_undo {
                    (
                        inserted_rows.iter().map(|r| r.id).collect(),
                        Vec::new(),
                        "undo_paste_tsv",
                    )
                } else {
                    (Vec::new(), inserted_rows, "redo_paste_tsv")
                };
                self.apply_undo_batch_paste(
                    target_table,
                    updates,
                    delete_ids,
                    restore_rows,
                    audit_detail,
                    verb,
                    label,
                    window,
                    cx,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_undo_row_fields_edit(
        &mut self,
        target_table: String,
        schema: TableSchema,
        row_id: RowId,
        patch: BTreeMap<String, CellValue>,
        verb: &'static str,
        label: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if patch.is_empty() {
            return;
        }
        match &mut self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::DemoInMemory { tables, .. } => {
                let updated = self.table_state.update(cx, |table, cx| {
                    let snap = &mut table.delegate_mut().snapshot;
                    let Some(mut row) = snap.row(row_id).cloned() else {
                        return false;
                    };
                    for (k, v) in &patch {
                        row.values.insert(k.clone(), v.clone());
                    }
                    row.row_version += 1;
                    row.updated_at = Utc::now();
                    snap.upsert_row(row);
                    table.refresh(cx);
                    true
                });
                if updated {
                    recompute_table_formulas(
                        &self.formula,
                        &self.table_state,
                        &self.selection,
                        &[row_id],
                        cx,
                    );
                    let snap = self.table_state.read(cx).delegate().snapshot.clone();
                    tables.insert(target_table, snap);
                    self.banner = Some(BannerMessage {
                        kind: BannerKind::Info,
                        text: format!("{verb} {label}."),
                    });
                }
                cx.notify();
            }
            DbBackend::Connected { core, .. } => {
                let prev_row = self
                    .table_state
                    .read(cx)
                    .delegate()
                    .snapshot
                    .row(row_id)
                    .cloned();
                let Some(prev_row) = prev_row else {
                    return;
                };
                let expected_version = prev_row.row_version;
                self.table_state.update(cx, |table, cx| {
                    let snap = &mut table.delegate_mut().snapshot;
                    let mut next = prev_row.clone();
                    for (k, v) in &patch {
                        next.values.insert(k.clone(), v.clone());
                    }
                    next.updated_at = Utc::now();
                    snap.upsert_row(next);
                    table.refresh(cx);
                });
                recompute_table_formulas(
                    &self.formula,
                    &self.table_state,
                    &self.selection,
                    &[row_id],
                    cx,
                );
                let core = core.clone();
                let schema_c = schema.clone();
                let patch_c = patch.clone();
                let rx = self.tokio.spawn(async move {
                    core.update_row(&schema_c, row_id, &patch_c, expected_version)
                        .await
                });
                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update_in(cx, |this, _window, cx| {
                        let same_table = this.active_table_name == target_table;
                        match res {
                            Ok(Ok(committed_row)) => {
                                if same_table {
                                    this.table_state.update(cx, |table, _| {
                                        table.delegate_mut().snapshot.upsert_row(committed_row);
                                    });
                                    this.recompute_active_formulas_for(&[row_id], cx);
                                    this.mirror_active_snapshot_to_cache(false, cx);
                                } else if let Some(entry) = this.table_cache.get_mut(&target_table)
                                {
                                    entry.dirty = true;
                                }
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Info,
                                    text: format!("{verb} {label}."),
                                });
                            }
                            Ok(Err(err)) => {
                                if same_table {
                                    this.table_state.update(cx, |table, _| {
                                        table.delegate_mut().snapshot.upsert_row(prev_row);
                                    });
                                    this.recompute_active_formulas_for(&[row_id], cx);
                                }
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Error,
                                    text: format!("{verb} failed: {err}"),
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

    #[allow(clippy::too_many_arguments)]
    fn apply_undo_cell_edit(
        &mut self,
        target_table: String,
        schema: TableSchema,
        row_id: RowId,
        col_name: String,
        target_val: CellValue,
        verb: &'static str,
        label: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match &mut self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::DemoInMemory { tables, .. } => {
                let updated = self.table_state.update(cx, |table, cx| {
                    let snap = &mut table.delegate_mut().snapshot;
                    let Some(mut row) = snap.row(row_id).cloned() else {
                        return false;
                    };
                    row.values.insert(col_name.clone(), target_val.clone());
                    row.row_version += 1;
                    row.updated_at = Utc::now();
                    snap.upsert_row(row);
                    table.refresh(cx);
                    true
                });
                if updated {
                    recompute_table_formulas(
                        &self.formula,
                        &self.table_state,
                        &self.selection,
                        &[row_id],
                        cx,
                    );
                    let snap = self.table_state.read(cx).delegate().snapshot.clone();
                    tables.insert(target_table, snap);
                    self.banner = Some(BannerMessage {
                        kind: BannerKind::Info,
                        text: format!("{verb} {label}."),
                    });
                }
                cx.notify();
            }
            DbBackend::Connected { core, .. } => {
                let expected_version = self
                    .table_state
                    .read(cx)
                    .delegate()
                    .snapshot
                    .row(row_id)
                    .map(|r| r.row_version)
                    .unwrap_or(1);
                let store = core.store().clone();
                let mut patch = BTreeMap::new();
                patch.insert(col_name, target_val);
                let rx = self.tokio.spawn(async move {
                    store
                        .update_row(&schema, row_id, &patch, expected_version)
                        .await
                });
                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update(cx, |this, cx| {
                        match res {
                            Ok(Ok(committed_row)) => {
                                let rid = committed_row.id;
                                if this.active_table_name == target_table {
                                    this.table_state.update(cx, |table, cx| {
                                        table.delegate_mut().snapshot.upsert_row(committed_row);
                                        table.refresh(cx);
                                    });
                                    this.recompute_active_formulas_for(&[rid], cx);
                                    this.mirror_active_snapshot_to_cache(false, cx);
                                }
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Info,
                                    text: format!("{verb} {label}."),
                                });
                            }
                            Ok(Err(err)) => {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Warning,
                                    text: format!("{verb} {label} failed: {err}"),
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

    #[allow(clippy::too_many_arguments)]
    fn apply_delete_row_for_undo(
        &mut self,
        target_table: String,
        schema: TableSchema,
        row_id: RowId,
        parent_id: Option<RowId>,
        policy: ChildDeletePolicy,
        verb: &'static str,
        label: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match &mut self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::DemoInMemory { tables, .. } => {
                let _ = self.table_state.update(cx, |table, cx| {
                    let r = table
                        .delegate_mut()
                        .snapshot
                        .remove_row_local(row_id, policy);
                    table.refresh(cx);
                    r
                });
                if let Some(pid) = parent_id {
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
                tables.insert(target_table.clone(), snap);
                self.tables = summarize_demo_tables(tables);
                self.selection.update(cx, |ch, cx| {
                    ch.set_selection(target_table, next_sel, cx);
                });
                self.banner = Some(BannerMessage {
                    kind: BannerKind::Info,
                    text: format!("{verb} {label}."),
                });
                cx.notify();
            }
            DbBackend::Connected { core, .. } => {
                let store = core.store().clone();
                let rx = self
                    .tokio
                    .spawn(async move { store.delete_row(&schema, row_id, policy).await });
                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update(cx, |this, cx| {
                        match res {
                            Ok(Ok(deleted)) => {
                                if let Some(sum) =
                                    this.tables.iter_mut().find(|t| t.name == target_table)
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
                                    if let Some(pid) = parent_id {
                                        this.recompute_active_formulas_for(&[pid], cx);
                                    }
                                    this.mirror_active_snapshot_to_cache(true, cx);
                                }
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Info,
                                    text: format!("{verb} {label}."),
                                });
                            }
                            Ok(Err(err)) => {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Warning,
                                    text: format!("{verb} {label} failed: {err}"),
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

    #[allow(clippy::too_many_arguments)]
    fn apply_undo_row_moved(
        &mut self,
        target_table: String,
        schema: TableSchema,
        row_id: RowId,
        dest_parent: Option<RowId>,
        dest_sort: f64,
        recompute_ids: Vec<RowId>,
        verb: &'static str,
        label: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match &mut self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::DemoInMemory { tables, .. } => {
                self.table_state.update(cx, |table, cx| {
                    let snap = &mut table.delegate_mut().snapshot;
                    if let Some(row) = snap.rows.get_mut(&row_id) {
                        row.parent_id = dest_parent;
                        row.sort_order = dest_sort;
                        row.row_version += 1;
                        row.updated_at = Utc::now();
                    }
                    if let Some(pid) = dest_parent {
                        snap.tree.expanded.insert(pid);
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
                tables.insert(target_table, snap);
                self.select_row_by_id(row_id, cx);
                self.banner = Some(BannerMessage {
                    kind: BannerKind::Info,
                    text: format!("{verb} {label}."),
                });
                cx.notify();
            }
            DbBackend::Connected { core, .. } => {
                let store = core.store().clone();
                let rx = self.tokio.spawn(async move {
                    store
                        .move_node(&schema, row_id, dest_parent, dest_sort)
                        .await
                });
                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update(cx, |this, cx| {
                        match res {
                            Ok(Ok(updated_row)) => {
                                if this.active_table_name == target_table {
                                    this.table_state.update(cx, |table, cx| {
                                        let snap = &mut table.delegate_mut().snapshot;
                                        if let Some(pid) = dest_parent {
                                            snap.tree.expanded.insert(pid);
                                        }
                                        snap.upsert_row(updated_row);
                                        table.refresh(cx);
                                    });
                                    this.recompute_active_formulas_for(&recompute_ids, cx);
                                    this.mirror_active_snapshot_to_cache(false, cx);
                                    this.select_row_by_id(row_id, cx);
                                }
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Info,
                                    text: format!("{verb} {label}."),
                                });
                            }
                            Ok(Err(err)) => {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Warning,
                                    text: format!("{verb} {label} failed: {err}"),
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

    #[allow(clippy::too_many_arguments)]
    pub(super) fn apply_restore_rows_for_undo(
        &mut self,
        target_table: String,
        rows: Vec<RowData>,
        reparented_children: Vec<(RowId, Option<RowId>, Option<RowId>)>,
        verb: &'static str,
        label: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if rows.is_empty() {
            return;
        }
        let first_id = rows[0].id;
        let mut recompute_ids: Vec<RowId> = rows.iter().map(|r| r.id).collect();
        if let Some(pid) = rows[0].parent_id {
            recompute_ids.push(pid);
        }
        match &mut self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::DemoInMemory { tables, .. } => {
                self.table_state.update(cx, |table, cx| {
                    table
                        .delegate_mut()
                        .snapshot
                        .restore_rows_local(&rows, &reparented_children);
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
                tables.insert(target_table, snap);
                self.tables = summarize_demo_tables(tables);
                self.select_row_by_id(first_id, cx);
                self.banner = Some(BannerMessage {
                    kind: BannerKind::Info,
                    text: format!("{verb} {label}."),
                });
                cx.notify();
            }
            DbBackend::Connected { core, .. } => {
                let core = core.clone();
                let target_c = target_table.clone();
                let rows_c = rows.clone();
                let reparent_c = reparented_children.clone();
                let rx = self
                    .tokio
                    .spawn(async move { core.restore_rows(&target_c, &rows_c, &reparent_c).await });
                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update(cx, |this, cx| {
                        match res {
                            Ok(Ok(restored)) => {
                                let count = restored.len() as i64;
                                if let Some(sum) =
                                    this.tables.iter_mut().find(|t| t.name == target_table)
                                {
                                    sum.row_count += count;
                                }
                                if this.active_table_name == target_table {
                                    this.table_state.update(cx, |table, cx| {
                                        table
                                            .delegate_mut()
                                            .snapshot
                                            .restore_rows_local(&restored, &reparented_children);
                                        table.refresh(cx);
                                    });
                                    this.recompute_active_formulas_for(&recompute_ids, cx);
                                    this.mirror_active_snapshot_to_cache(true, cx);
                                    this.select_row_by_id(first_id, cx);
                                }
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Info,
                                    text: format!("{verb} {label}."),
                                });
                            }
                            Ok(Err(err)) => {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Warning,
                                    text: format!("{verb} {label} failed: {err}"),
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

    #[allow(clippy::too_many_arguments)]
    fn apply_undo_batch_cell_edit(
        &mut self,
        target_table: String,
        col_name: String,
        updates: Vec<(RowId, CellValue)>,
        verb: &'static str,
        label: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if updates.is_empty() {
            return;
        }
        let changed_ids: Vec<RowId> = updates.iter().map(|(id, _)| *id).collect();
        match &mut self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::DemoInMemory { tables, .. } => {
                self.table_state.update(cx, |table, cx| {
                    let snap = &mut table.delegate_mut().snapshot;
                    let now = Utc::now();
                    for (rid, val) in &updates {
                        if let Some(mut row) = snap.row(*rid).cloned() {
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
                tables.insert(target_table, snap);
                self.banner = Some(BannerMessage {
                    kind: BannerKind::Info,
                    text: format!("{verb} {label}."),
                });
                cx.notify();
            }
            DbBackend::Connected { core, .. } => {
                let core = core.clone();
                let table_c = target_table.clone();
                let ops: Vec<BatchRowOp> = updates
                    .iter()
                    .map(|(rid, val)| {
                        let mut patch = serde_json::Map::new();
                        patch.insert(col_name.clone(), val.to_plain_json());
                        BatchRowOp::Update {
                            id: Some(*rid),
                            client_ref: None,
                            expected_row_version: None,
                            patch,
                        }
                    })
                    .collect();
                let rx = self.tokio.spawn(async move {
                    let audit = AuditContext::desktop().with_detail("undo_batch_edit");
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
                                        for (rid, val) in &updates {
                                            if let Some(mut row) = snap.row(*rid).cloned() {
                                                row.values.insert(col_name.clone(), val.clone());
                                                if let Some(&v) = ver_map.get(rid) {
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
                                }
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Info,
                                    text: format!("{verb} {label}."),
                                });
                            }
                            Ok(Err(err)) => {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Warning,
                                    text: format!("{verb} {label} failed: {err}"),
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

    #[allow(clippy::too_many_arguments)]
    fn apply_batch_delete_for_undo(
        &mut self,
        target_table: String,
        root_ids: Vec<RowId>,
        parent_ids: Vec<RowId>,
        policy: ChildDeletePolicy,
        verb: &'static str,
        label: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if root_ids.is_empty() {
            return;
        }
        match &mut self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::DemoInMemory { tables, .. } => {
                self.table_state.update(cx, |table, cx| {
                    let snap = &mut table.delegate_mut().snapshot;
                    let _ = snap.remove_rows_local(&root_ids, policy);
                    table.refresh(cx);
                });
                if !parent_ids.is_empty() {
                    recompute_table_formulas(
                        &self.formula,
                        &self.table_state,
                        &self.selection,
                        &parent_ids,
                        cx,
                    );
                }
                let snap = self.table_state.read(cx).delegate().snapshot.clone();
                let next_sel = snap.visible_row(0).map(|v| v.row_id);
                tables.insert(target_table.clone(), snap);
                self.tables = summarize_demo_tables(tables);
                self.selection.update(cx, |ch, cx| {
                    ch.set_selection(target_table, next_sel, cx);
                });
                self.sync_delegate_multi_selection(cx);
                self.banner = Some(BannerMessage {
                    kind: BannerKind::Info,
                    text: format!("{verb} {label}."),
                });
                cx.notify();
            }
            DbBackend::Connected { core, .. } => {
                let core = core.clone();
                let table_c = target_table.clone();
                let root_ids_for_pg = root_ids.clone();
                let rx = self.tokio.spawn(async move {
                    core.delete_rows_atomic(&table_c, &root_ids_for_pg, policy, "undo_batch_delete")
                        .await
                });
                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update(cx, |this, cx| {
                        match res {
                            Ok(Ok(deleted)) => {
                                if let Some(sum) =
                                    this.tables.iter_mut().find(|t| t.name == target_table)
                                {
                                    sum.row_count = (sum.row_count - deleted as i64).max(0);
                                }
                                if this.active_table_name == target_table {
                                    this.table_state.update(cx, |table, cx| {
                                        let snap = &mut table.delegate_mut().snapshot;
                                        let _ = snap.remove_rows_local(&root_ids, policy);
                                        table.refresh(cx);
                                    });
                                    if !parent_ids.is_empty() {
                                        this.recompute_active_formulas_for(&parent_ids, cx);
                                    }
                                    let next_sel = this
                                        .table_state
                                        .read(cx)
                                        .delegate()
                                        .snapshot
                                        .visible_row(0)
                                        .map(|v| v.row_id);
                                    this.selection.update(cx, |ch, cx| {
                                        ch.set_selection(target_table.clone(), next_sel, cx);
                                    });
                                    this.sync_delegate_multi_selection(cx);
                                    this.mirror_active_snapshot_to_cache(true, cx);
                                }
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Info,
                                    text: format!("{verb} {label}."),
                                });
                            }
                            Ok(Err(err)) => {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Warning,
                                    text: format!("{verb} {label} failed: {err}"),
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

    #[allow(clippy::too_many_arguments)]
    fn apply_undo_batch_moved(
        &mut self,
        target_table: String,
        ordered_moves: Vec<(RowId, Option<RowId>, f64)>,
        recompute_ids: Vec<RowId>,
        verb: &'static str,
        label: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if ordered_moves.is_empty() {
            return;
        }
        match &mut self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::DemoInMemory { tables, .. } => {
                self.table_state.update(cx, |table, cx| {
                    let snap = &mut table.delegate_mut().snapshot;
                    let now = Utc::now();
                    for &(rid, dest_p, dest_sort) in &ordered_moves {
                        if let Some(row) = snap.rows.get_mut(&rid) {
                            row.parent_id = dest_p;
                            row.sort_order = dest_sort;
                            row.row_version += 1;
                            row.updated_at = now;
                        }
                        if let Some(pid) = dest_p {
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
                tables.insert(target_table, snap);
                self.banner = Some(BannerMessage {
                    kind: BannerKind::Info,
                    text: format!("{verb} {label}."),
                });
                cx.notify();
            }
            DbBackend::Connected { core, .. } => {
                let core = core.clone();
                let table_c = target_table.clone();
                let ops: Vec<BatchRowOp> = ordered_moves
                    .iter()
                    .map(|&(rid, dest_p, dest_sort)| BatchRowOp::MoveNode {
                        id: Some(rid),
                        client_ref: None,
                        new_parent_id: dest_p,
                        new_parent_ref: None,
                        new_sort_order: Some(dest_sort),
                    })
                    .collect();
                let rx = self.tokio.spawn(async move {
                    let audit = AuditContext::desktop().with_detail("undo_batch_move");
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
                                        for &(rid, dest_p, dest_sort) in &ordered_moves {
                                            if let Some(row) = snap.rows.get_mut(&rid) {
                                                row.parent_id = dest_p;
                                                row.sort_order = dest_sort;
                                                if let Some(&v) = ver_map.get(&rid) {
                                                    row.row_version = v;
                                                } else {
                                                    row.row_version += 1;
                                                }
                                                row.updated_at = now;
                                            }
                                            if let Some(pid) = dest_p {
                                                snap.tree.expanded.insert(pid);
                                            }
                                        }
                                        snap.rebuild_index();
                                        table.refresh(cx);
                                    });
                                    this.recompute_active_formulas_for(&recompute_ids, cx);
                                    this.mirror_active_snapshot_to_cache(false, cx);
                                }
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Info,
                                    text: format!("{verb} {label}."),
                                });
                            }
                            Ok(Err(err)) => {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Warning,
                                    text: format!("{verb} {label} failed: {err}"),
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

    #[allow(clippy::too_many_arguments)]
    fn apply_undo_batch_paste(
        &mut self,
        target_table: String,
        updates: Vec<(RowId, BTreeMap<String, CellValue>)>,
        delete_ids: Vec<RowId>,
        restore_rows: Vec<RowData>,
        audit_detail: &'static str,
        verb: &'static str,
        label: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if updates.is_empty() && delete_ids.is_empty() && restore_rows.is_empty() {
            return;
        }
        match &mut self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::DemoInMemory { tables, .. } => {
                let now = Utc::now();
                self.table_state.update(cx, |table, cx| {
                    let delegate = table.delegate_mut();
                    let snap = &mut delegate.snapshot;
                    for (rid, patch) in &updates {
                        if let Some(row) = snap.rows.get_mut(rid) {
                            for (k, v) in patch {
                                row.values.insert(k.clone(), v.clone());
                            }
                            row.row_version += 1;
                            row.updated_at = now;
                        }
                    }
                    if !delete_ids.is_empty() {
                        let _ = snap.remove_rows_local(&delete_ids, ChildDeletePolicy::Cascade);
                    }
                    if !restore_rows.is_empty() {
                        for row in &restore_rows {
                            snap.rows.insert(row.id, row.clone());
                        }
                    }
                    snap.rebuild_index();
                    if snap.schema.has_formula_columns()
                        && let Err(err) = self.formula.evaluate_snapshot(snap, &delegate.ref_index)
                    {
                        tracing::warn!("Formula eval after demo paste undo/redo failed: {err}");
                    }
                    table.refresh(cx);
                });
                let snap = self.table_state.read(cx).delegate().snapshot.clone();
                let next_sel = restore_rows
                    .first()
                    .map(|r| r.id)
                    .or_else(|| updates.first().map(|(id, _)| *id))
                    .filter(|id| snap.row(*id).is_some())
                    .or_else(|| snap.visible_row(0).map(|v| v.row_id));
                tables.insert(target_table.clone(), snap);
                self.tables = summarize_demo_tables(tables);
                self.selection.update(cx, |ch, cx| {
                    ch.set_selection(target_table, next_sel, cx);
                    ch.notify_data_updated(cx);
                });
                self.sync_delegate_multi_selection(cx);
                self.banner = Some(BannerMessage {
                    kind: BannerKind::Info,
                    text: format!("{verb} {label}."),
                });
                cx.notify();
            }
            DbBackend::Connected { core, .. } => {
                let core = core.clone();
                let table_c = target_table.clone();
                let updates_pg = updates.clone();
                let delete_ids_pg = delete_ids.clone();
                let restore_rows_pg = restore_rows.clone();
                let rx = self.tokio.spawn(async move {
                    core.apply_paste_undo_redo(
                        &table_c,
                        &updates_pg,
                        &delete_ids_pg,
                        &restore_rows_pg,
                        audit_detail,
                    )
                    .await
                });
                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update(cx, |this, cx| {
                        match res {
                            Ok(Ok(outcome)) => {
                                let row_delta = outcome.restored_rows.len() as i64
                                    - outcome.deleted_count as i64;
                                if row_delta != 0
                                    && let Some(sum) =
                                        this.tables.iter_mut().find(|t| t.name == target_table)
                                {
                                    sum.row_count = (sum.row_count + row_delta).max(0);
                                }
                                if this.active_table_name == target_table {
                                    this.table_state.update(cx, |table, cx| {
                                        let delegate = table.delegate_mut();
                                        let snap = &mut delegate.snapshot;
                                        for row in &outcome.updated_rows {
                                            snap.rows.insert(row.id, row.clone());
                                        }
                                        if !delete_ids.is_empty() {
                                            let _ = snap.remove_rows_local(
                                                &delete_ids,
                                                ChildDeletePolicy::Cascade,
                                            );
                                        }
                                        for row in &outcome.restored_rows {
                                            snap.rows.insert(row.id, row.clone());
                                        }
                                        snap.rebuild_index();
                                        if snap.schema.has_formula_columns()
                                            && let Err(err) = this
                                                .formula
                                                .evaluate_snapshot(snap, &delegate.ref_index)
                                        {
                                            tracing::warn!(
                                                "Formula eval after paste undo/redo failed: {err}"
                                            );
                                        }
                                        table.refresh(cx);
                                    });
                                    let next_sel = {
                                        let snap =
                                            &this.table_state.read(cx).delegate().snapshot;
                                        outcome
                                            .restored_rows
                                            .first()
                                            .map(|r| r.id)
                                            .or_else(|| outcome.updated_rows.first().map(|r| r.id))
                                            .filter(|id| snap.row(*id).is_some())
                                            .or_else(|| snap.visible_row(0).map(|v| v.row_id))
                                    };
                                    this.selection.update(cx, |ch, cx| {
                                        ch.set_selection(target_table.clone(), next_sel, cx);
                                        ch.notify_data_updated(cx);
                                    });
                                    this.sync_delegate_multi_selection(cx);
                                    this.mirror_active_snapshot_to_cache(row_delta != 0, cx);
                                } else if let Some(entry) = this.table_cache.get_mut(&target_table)
                                {
                                    entry.dirty = true;
                                }
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Info,
                                    text: format!("{verb} {label}."),
                                });
                            }
                            Ok(Err(err)) => {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Warning,
                                    text: format!("{verb} {label} failed: {err}"),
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

/// Capture a reversible [`UndoEntry::RowsDeleted`] snapshot BEFORE deleting `row_id`.
pub(super) fn capture_delete_undo(
    snap: &TableSnapshot,
    row_id: RowId,
    policy: ChildDeletePolicy,
) -> Option<UndoEntry> {
    let target = snap.row(row_id)?.clone();
    match policy {
        ChildDeletePolicy::Reject => Some(UndoEntry::RowsDeleted {
            policy,
            deleted_rows: vec![target],
            reparented_children: Vec::new(),
        }),
        ChildDeletePolicy::Reparent => {
            let grandparent = target.parent_id;
            let reparented_children: Vec<(RowId, Option<RowId>, Option<RowId>)> = snap
                .rows
                .values()
                .filter(|r| r.parent_id == Some(row_id))
                .map(|child| (child.id, Some(row_id), grandparent))
                .collect();
            Some(UndoEntry::RowsDeleted {
                policy,
                deleted_rows: vec![target],
                reparented_children,
            })
        }
        ChildDeletePolicy::Cascade => {
            // BFS guarantees parent-before-child ordering so restore never violates parent FK.
            let mut deleted_rows = Vec::new();
            let mut queue = std::collections::VecDeque::new();
            queue.push_back(row_id);
            while let Some(cur) = queue.pop_front() {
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
            Some(UndoEntry::RowsDeleted {
                policy,
                deleted_rows,
                reparented_children: Vec::new(),
            })
        }
    }
}
