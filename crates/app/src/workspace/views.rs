use std::time::Duration;

use gpui_kit::component::input::InputEvent;
use gpui_kit::{Context, EntityInputHandler as _, KeyDownEvent, Window};
use teabloom_core::{
    CoreError, GanttScale, GanttViewConfig, KanbanViewConfig, MAX_SORT_SPECS, SortDirection,
    SortSpec, ViewConfig, ViewDef, ViewType, available_gantt_date_columns,
    available_kanban_group_columns, default_kanban_card_columns, normalize_sort_specs,
};

use crate::sheets::{
    ActiveSheet, ViewForm, ViewFormMode, default_view_name, resolve_default_gantt_columns,
    resolve_default_kanban_group, validate_view_form_inputs,
};

use super::*;

/// Horizontal drop side relative to a target view tab during drag-to-reorder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewTabDropSide {
    Before,
    After,
}

/// Drag payload carried by GPUI's native `on_drag` / `on_drag_move` / `on_drop` pipeline
/// for reordering view tabs in the view bar.
#[derive(Debug, Clone)]
pub struct ViewTabDragPayload {
    pub view_id: i64,
    pub label: String,
    pub view_type: ViewType,
    pub locked: bool,
}

/// Resolved view tab drop target previewed during drag and committed on drop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewTabDropTarget {
    pub dragged_view_id: i64,
    pub target_view_id: i64,
    pub side: ViewTabDropSide,
}

/// Pure helper computing the reordered view ID sequence when `dragged_id` is dropped
/// `Before` or `After` `target_id`. Returns `None` when either ID is missing or the
/// drop would leave the view order unchanged (silent no-op).
pub fn compute_reordered_view_ids(
    views: &[ViewDef],
    dragged_id: i64,
    target_id: i64,
    side: ViewTabDropSide,
) -> Option<Vec<i64>> {
    if dragged_id == target_id || views.len() <= 1 {
        return None;
    }
    let src_idx = views.iter().position(|v| v.id == dragged_id)?;
    let dst_idx = views.iter().position(|v| v.id == target_id)?;
    let insert_at = match side {
        ViewTabDropSide::Before => dst_idx,
        ViewTabDropSide::After => dst_idx + 1,
    };
    if insert_at == src_idx || insert_at == src_idx + 1 {
        return None;
    }
    let mut ids: Vec<i64> = views.iter().map(|v| v.id).collect();
    let moved = ids.remove(src_idx);
    let final_idx = if src_idx < insert_at {
        insert_at - 1
    } else {
        insert_at
    };
    ids.insert(final_idx, moved);
    Some(ids)
}

impl WorkspaceView {
    // -----------------------------------------------------------------------
    // Multi-View Management (TreeGrid / Flat Grid, Filter, Sort, Hidden Cols)
    // -----------------------------------------------------------------------

    pub(super) fn ensure_table_has_default_view(
        &mut self,
        table_name: &str,
        table_id: i64,
        tree_enabled: bool,
    ) {
        let views = self
            .views_by_table
            .entry(table_name.to_string())
            .or_default();
        if views.is_empty() {
            let id = -table_id.max(1);
            views.push(ViewDef {
                id,
                table_id,
                name: "Default".to_string(),
                view_type: if tree_enabled {
                    ViewType::TreeGrid
                } else {
                    ViewType::Grid
                },
                config: ViewConfig::default(),
                position: 0,
            });
        }
        let current = self.active_view_id_by_table.get(table_name).copied();
        let valid = current.is_some_and(|cid| views.iter().any(|v| v.id == cid));
        if !valid && let Some(first) = views.first() {
            self.active_view_id_by_table
                .insert(table_name.to_string(), first.id);
        }
    }

    pub fn views_for_active_table(&self) -> &[ViewDef] {
        self.views_by_table
            .get(&self.active_table_name)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn active_view_for(&self, table_name: &str) -> Option<&ViewDef> {
        let views = self.views_by_table.get(table_name)?;
        if let Some(&vid) = self.active_view_id_by_table.get(table_name)
            && let Some(v) = views.iter().find(|v| v.id == vid)
        {
            return Some(v);
        }
        views.first()
    }

    pub fn active_view(&self) -> Option<&ViewDef> {
        self.active_view_for(&self.active_table_name)
    }

    pub fn is_active_view_locked(&self) -> bool {
        self.active_view().is_some_and(|v| v.config.locked)
    }

    pub fn is_view_locked(&self, view_id: i64) -> bool {
        self.views_for_active_table()
            .iter()
            .find(|v| v.id == view_id)
            .is_some_and(|v| v.config.locked)
    }

    pub(super) fn show_view_locked_banner(&mut self, cx: &mut Context<Self>) {
        self.banner = Some(BannerMessage {
            kind: BannerKind::Info,
            text: current_locale(cx).tooltip_view_locked().to_string(),
        });
        cx.notify();
    }

    pub(super) fn guard_view_unlocked(&mut self, cx: &mut Context<Self>) -> bool {
        if self.is_active_view_locked() {
            self.show_view_locked_banner(cx);
            return false;
        }
        true
    }

    pub fn toggle_active_view_lock(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(vid) = self.active_view().map(|v| v.id) else {
            return;
        };
        self.toggle_view_lock(vid, window, cx);
    }

    pub fn toggle_view_lock(&mut self, view_id: i64, _window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_writable(cx) || self.active_table_name.is_empty() {
            return;
        }
        let active_table = self.active_table_name.clone();
        let next_view = if let Some(views) = self.views_by_table.get_mut(&active_table)
            && let Some(v) = views.iter_mut().find(|v| v.id == view_id)
        {
            v.config.locked = !v.config.locked;
            Some(v.clone())
        } else {
            None
        };
        let Some(updated) = next_view else {
            return;
        };
        let is_active = self.active_view().is_some_and(|v| v.id == view_id);
        if is_active {
            if updated.config.locked {
                self.filter_panel = None;
                self.sort_panel_open = false;
                self.group_by_panel_open = false;
            }
            self.apply_active_view_to_grid(cx);
        }
        // Cancel any pending debounced save so an older unlocked snapshot cannot overwrite this toggle.
        self.view_save_seq = self.view_save_seq.wrapping_add(1);
        if let Some(core) = self.active_core() {
            drop(self.tokio.spawn(async move {
                let _ = core
                    .update_view(
                        updated.id,
                        Some(&updated.name),
                        Some(updated.view_type),
                        Some(&updated.config),
                    )
                    .await;
            }));
        }
        cx.notify();
    }

    pub(super) fn active_view_mut(&mut self) -> Option<&mut ViewDef> {
        let active_table = self.active_table_name.clone();
        let active_id = self.active_view_id_by_table.get(&active_table).copied();
        let views = self.views_by_table.get_mut(&active_table)?;
        if let Some(vid) = active_id
            && let Some(pos) = views.iter().position(|v| v.id == vid)
        {
            return views.get_mut(pos);
        }
        views.first_mut()
    }

    pub(super) fn sync_filter_input_from_active_view(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let q = self
            .active_view()
            .map(|v| v.config.filter_query.clone())
            .unwrap_or_default();
        self.suppress_filter_sync = true;
        self.filter_input.update(cx, |input, cx| {
            input.set_value(&q, window, cx);
        });
        self.suppress_filter_sync = false;
    }

    pub(super) fn apply_active_view_to_grid(&mut self, cx: &mut Context<Self>) {
        let Some(view) = self.active_view().cloned() else {
            return;
        };
        let flat = matches!(view.view_type, ViewType::Grid | ViewType::Kanban);
        let effective_sorts = view.config.effective_sorts();
        let is_read_only = self.is_read_only();
        let has_filter_formula = view
            .config
            .filter_formula
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        let cached_formula_matches = if has_filter_formula {
            self.filter_eval_tracker
                .last_valid_matched(&self.active_table_name, view.id)
                .cloned()
        } else {
            None
        };
        self.table_state.update(cx, |table, cx| {
            let delegate = table.delegate_mut();
            delegate.snapshot.set_flat_mode(flat);
            delegate.snapshot.set_filter(view.config.filter_query);
            delegate
                .snapshot
                .set_structured_filters(view.config.filters);
            delegate
                .snapshot
                .set_formula_matched_row_ids(cached_formula_matches);
            delegate.snapshot.set_group_by(view.config.group_by);
            delegate.snapshot.set_sorts(effective_sorts);
            delegate.set_view_projection(
                &view.config.hidden_columns,
                &view.config.column_order,
                view.config.show_row_numbers,
                view.config.freeze_first_column,
                &view.config.column_widths,
                is_read_only,
                view.config.locked,
            );
            table.refresh(cx);
        });
    }

    pub fn toggle_row_numbers(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_view_unlocked(cx) {
            return;
        }
        let Some(view) = self.active_view_mut() else {
            return;
        };
        view.config.show_row_numbers = !view.config.show_row_numbers;
        self.apply_active_view_to_grid(cx);
        self.schedule_active_view_save(window, cx);
        cx.notify();
    }

    pub fn toggle_freeze_first_column(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_view_unlocked(cx) {
            return;
        }
        let Some(view) = self.active_view_mut() else {
            return;
        };
        if matches!(view.view_type, ViewType::Kanban | ViewType::Gantt) {
            return;
        }
        view.config.freeze_first_column = !view.config.freeze_first_column;
        self.apply_active_view_to_grid(cx);
        self.schedule_active_view_save(window, cx);
        cx.notify();
    }

    pub fn reset_column_width(
        &mut self,
        col_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_view_unlocked(cx) {
            return;
        }
        let Some(view) = self.active_view_mut() else {
            return;
        };
        if view.config.column_widths.remove(&col_name).is_none() {
            return;
        }
        self.apply_active_view_to_grid(cx);
        self.schedule_active_view_save(window, cx);
        cx.notify();
    }

    pub fn reset_all_column_widths(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_view_unlocked(cx) {
            return;
        }
        let Some(view) = self.active_view_mut() else {
            return;
        };
        if view.config.column_widths.is_empty() {
            return;
        }
        view.config.column_widths.clear();
        self.apply_active_view_to_grid(cx);
        self.schedule_active_view_save(window, cx);
        cx.notify();
    }

    pub fn apply_reordered_column_order(
        &mut self,
        column_order: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_read_only()
            || self.is_active_view_locked()
            || self
                .active_view()
                .is_none_or(|v| matches!(v.view_type, ViewType::Kanban | ViewType::Gantt))
        {
            self.apply_active_view_to_grid(cx);
            return;
        }
        let changed = {
            let Some(view) = self.active_view_mut() else {
                return;
            };
            if view.config.column_order == column_order {
                false
            } else {
                view.config.column_order = column_order;
                true
            }
        };
        self.apply_active_view_to_grid(cx);
        if changed {
            self.schedule_active_view_save(window, cx);
        }
        cx.notify();
    }

    pub fn reset_column_order(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_writable(cx) || !self.guard_view_unlocked(cx) {
            return;
        }
        let Some(view) = self.active_view_mut() else {
            return;
        };
        if view.config.column_order.is_empty() {
            return;
        }
        view.config.column_order.clear();
        self.apply_active_view_to_grid(cx);
        self.schedule_active_view_save(window, cx);
        cx.notify();
    }

    pub(super) fn handle_column_widths_changed(
        &mut self,
        widths: &[gpui_kit::Pixels],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_active_view_locked()
            || self
                .active_view()
                .is_none_or(|v| matches!(v.view_type, ViewType::Kanban | ViewType::Gantt))
        {
            return;
        }
        let candidates: Vec<(String, f32, f32)> = {
            let delegate = self.table_state.read(cx).delegate();
            widths
                .iter()
                .enumerate()
                .filter_map(|(col_ix, &w_px)| {
                    let col = delegate.visible_column(col_ix)?;
                    let rounded = f32::from(w_px).round();
                    let clamped = teabloom_core::clamp_column_width(rounded)?;
                    let default_w = teabloom_core::clamp_column_width(col.width_px).unwrap_or(160.0);
                    Some((col.name.clone(), clamped, default_w))
                })
                .collect()
        };
        if candidates.is_empty() {
            return;
        }

        let mut changed = false;
        let updated_map = {
            let Some(view) = self.active_view_mut() else {
                return;
            };
            for (col_name, new_w, default_w) in candidates {
                let prev_w = view
                    .config
                    .column_widths
                    .get(&col_name)
                    .copied()
                    .unwrap_or(default_w);
                if (new_w - prev_w).abs() >= 0.5 {
                    view.config.column_widths.insert(col_name, new_w);
                    changed = true;
                }
            }
            if !changed {
                return;
            }
            view.config.column_widths.clone()
        };

        self.table_state.update(cx, |table, _| {
            table.delegate_mut().set_column_widths(&updated_map);
        });
        self.schedule_active_view_save(window, cx);
        cx.notify();
    }

    pub(super) fn schedule_active_view_save(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(core) = self.active_core() else {
            return;
        };
        let Some(view) = self.active_view().cloned() else {
            return;
        };
        self.view_save_seq = self.view_save_seq.wrapping_add(1);
        let seq = self.view_save_seq;
        let task = cx.spawn_in(window, async move |weak, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(VIEW_SAVE_DEBOUNCE_MS))
                .await;
            let should_run = weak
                .read_with(cx, |this, _| this.view_save_seq == seq)
                .unwrap_or(false);
            if !should_run {
                return;
            }
            let _ = weak.update(cx, |this, _| {
                let core = core.clone();
                let name = view.name.clone();
                let vtype = view.view_type;
                let cfg = view.config.clone();
                let vid = view.id;
                drop(this.tokio.spawn(async move {
                    let _ = core
                        .update_view(vid, Some(&name), Some(vtype), Some(&cfg))
                        .await;
                }));
            });
        });
        self._view_save_task = Some(task);
    }

    pub(super) fn bump_view_list_seq(&mut self, table_name: &str) -> u64 {
        let entry = self
            .view_list_seq_by_table
            .entry(table_name.to_string())
            .or_insert(0);
        *entry = entry.wrapping_add(1);
        *entry
    }

    pub(super) fn load_views_for_table(
        &mut self,
        table_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(core) = self.active_core() else {
            return;
        };
        if table_name.is_empty() {
            return;
        }
        let seq = self.bump_view_list_seq(&table_name);
        let target = table_name.clone();
        let rx = self
            .tokio
            .spawn(async move { core.list_views(&target).await });
        cx.spawn_in(window, async move |weak, cx| {
            if let Ok(Ok(views)) = rx.await {
                let _ = weak.update_in(cx, |this, window, cx| {
                    if this.view_list_seq_by_table.get(&table_name).copied() != Some(seq) {
                        return;
                    }
                    if views.is_empty() {
                        return;
                    }
                    let prev_active = this.active_view_for(&table_name).cloned();
                    let prev_id = this.active_view_id_by_table.get(&table_name).copied();
                    let next_id = prev_id
                        .filter(|id| views.iter().any(|v| v.id == *id))
                        .unwrap_or_else(|| views[0].id);
                    this.views_by_table.insert(table_name.clone(), views);
                    this.active_view_id_by_table
                        .insert(table_name.clone(), next_id);
                    let next_active = this.active_view_for(&table_name);
                    let active_view_changed = match (prev_active.as_ref(), next_active) {
                        (Some(a), Some(b)) => {
                            a.id != b.id
                                || a.name != b.name
                                || a.view_type != b.view_type
                                || a.config != b.config
                        }
                        _ => true,
                    };
                    if this.active_table_name == table_name && active_view_changed {
                        if let Some(prev) = prev_active.as_ref()
                            && Some(prev.id) != next_active.map(|v| v.id)
                        {
                            this.filter_eval_tracker
                                .cancel_inflight(&table_name, prev.id);
                        }
                        this.sync_filter_input_from_active_view(window, cx);
                        this.apply_active_view_to_grid(cx);
                        if this.filter_panel.is_some() {
                            this.rebuild_filter_panel_inputs(window, cx);
                        }
                        this.maybe_reevaluate_active_filter_formula(cx);
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub fn update_view_tab_drag_target(
        &mut self,
        dragged_view_id: i64,
        target_view_id: i64,
        x_ratio: f32,
        cx: &mut Context<Self>,
    ) {
        if self.is_read_only() || self.views_for_active_table().len() <= 1 {
            if self.view_tab_drop_target.take().is_some() {
                cx.notify();
            }
            return;
        }
        let side = if x_ratio < 0.5 {
            ViewTabDropSide::Before
        } else {
            ViewTabDropSide::After
        };
        let next = if compute_reordered_view_ids(
            self.views_for_active_table(),
            dragged_view_id,
            target_view_id,
            side,
        )
        .is_some()
        {
            Some(ViewTabDropTarget {
                dragged_view_id,
                target_view_id,
                side,
            })
        } else {
            None
        };
        if self.view_tab_drop_target != next {
            self.view_tab_drop_target = next;
            cx.notify();
        }
    }

    pub fn clear_view_tab_drag_target_if(&mut self, target_view_id: i64, cx: &mut Context<Self>) {
        if self
            .view_tab_drop_target
            .is_some_and(|t| t.target_view_id == target_view_id)
        {
            self.view_tab_drop_target = None;
            cx.notify();
        }
    }

    pub fn clear_view_tab_drag_target(&mut self, cx: &mut Context<Self>) -> bool {
        if self.view_tab_drop_target.take().is_some() {
            cx.notify();
            true
        } else {
            false
        }
    }

    pub fn cancel_view_tab_drag(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let had_target = self.view_tab_drop_target.take().is_some();
        let stopped = if had_target || cx.has_active_drag() {
            cx.stop_active_drag(window)
        } else {
            false
        };
        if had_target || stopped {
            cx.notify();
            true
        } else {
            false
        }
    }

    pub fn commit_view_tab_drag_drop(
        &mut self,
        dragged_view_id: i64,
        target_view_id: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = self.view_tab_drop_target.take();
        cx.notify();
        if self.is_read_only() || self.active_table_name.is_empty() {
            return;
        }
        let Some(target) = target.filter(|t| {
            t.dragged_view_id == dragged_view_id && t.target_view_id == target_view_id
        }) else {
            return;
        };
        let Some(new_ids) = compute_reordered_view_ids(
            self.views_for_active_table(),
            dragged_view_id,
            target_view_id,
            target.side,
        ) else {
            return;
        };

        let active_table = self.active_table_name.clone();
        let previous_views = self.views_for_active_table().to_vec();
        if let Some(views) = self.views_by_table.get_mut(&active_table) {
            let by_id: HashMap<i64, ViewDef> =
                views.drain(..).map(|v| (v.id, v)).collect();
            for (pos, &vid) in new_ids.iter().enumerate() {
                if let Some(mut v) = by_id.get(&vid).cloned() {
                    v.position = pos as i32;
                    views.push(v);
                }
            }
        }
        let seq = self.bump_view_list_seq(&active_table);
        cx.notify();

        let Some(core) = self.active_core() else {
            return;
        };
        let table_for_req = active_table.clone();
        let ids_for_req = new_ids.clone();
        let rx = self
            .tokio
            .spawn(async move { core.reorder_views(&table_for_req, &ids_for_req).await });
        cx.spawn_in(window, async move |weak, cx| match rx.await {
            Ok(Ok(updated_views)) => {
                let _ = weak.update_in(cx, |this, _window, cx| {
                    if this.view_list_seq_by_table.get(&active_table).copied() != Some(seq)
                        || updated_views.is_empty()
                    {
                        return;
                    }
                    let prev_id = this.active_view_id_by_table.get(&active_table).copied();
                    let next_id = prev_id
                        .filter(|id| updated_views.iter().any(|v| v.id == *id))
                        .unwrap_or_else(|| updated_views[0].id);
                    this.views_by_table
                        .insert(active_table.clone(), updated_views);
                    this.active_view_id_by_table
                        .insert(active_table.clone(), next_id);
                    cx.notify();
                });
            }
            Ok(Err(err)) => {
                let _ = weak.update_in(cx, |this, window, cx| {
                    if this.view_list_seq_by_table.get(&active_table).copied() == Some(seq) {
                        this.views_by_table
                            .insert(active_table.clone(), previous_views);
                    }
                    this.banner = Some(BannerMessage {
                        kind: BannerKind::Error,
                        text: current_locale(cx).banner_view_reorder_failed(&err.to_string()),
                    });
                    this.load_views_for_table(active_table, window, cx);
                    cx.notify();
                });
            }
            Err(_) => {
                let _ = weak.update_in(cx, |this, window, cx| {
                    if this.view_list_seq_by_table.get(&active_table).copied() == Some(seq) {
                        this.views_by_table
                            .insert(active_table.clone(), previous_views);
                    }
                    this.banner = Some(BannerMessage {
                        kind: BannerKind::Error,
                        text: current_locale(cx).banner_view_reorder_failed("task canceled"),
                    });
                    this.load_views_for_table(active_table, window, cx);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub fn select_view(&mut self, view_id: i64, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_table_name.is_empty() {
            return;
        }
        let prev_view_id = self.active_view().map(|v| v.id);
        let active_table = self.active_table_name.clone();
        if let Some(old_id) = prev_view_id
            && old_id != view_id
        {
            self.filter_eval_tracker
                .cancel_inflight(&active_table, old_id);
        }
        self.cancel_active_edit(window, cx);
        self.sort_panel_open = false;
        self.active_view_id_by_table
            .insert(self.active_table_name.clone(), view_id);
        if self.is_active_view_locked() {
            self.filter_panel = None;
            self.group_by_panel_open = false;
        }
        self.sync_filter_input_from_active_view(window, cx);
        self.apply_active_view_to_grid(cx);
        if self.filter_panel.is_some() {
            self.rebuild_filter_panel_inputs(window, cx);
        }
        self.maybe_reevaluate_active_filter_formula(cx);
        cx.notify();
    }

    pub fn open_create_view_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_writable(cx) || self.active_table_name.is_empty() {
            return;
        }
        self.cancel_active_edit(window, cx);
        self.close_column_popovers(cx);
        self.close_picker_if_open(window, cx);
        self.command_palette = None;

        let (tree_enabled, select_columns, date_columns) = {
            let schema = &self.table_state.read(cx).delegate().snapshot.schema;
            let select_cols = available_kanban_group_columns(schema)
                .into_iter()
                .map(|c| (c.name, c.display_name))
                .collect();
            let date_cols = available_gantt_date_columns(schema)
                .into_iter()
                .map(|c| (c.name, c.display_name))
                .collect();
            (schema.tree_enabled, select_cols, date_cols)
        };
        let default_type = if tree_enabled {
            ViewType::TreeGrid
        } else {
            ViewType::Grid
        };
        let existing_view_names: Vec<String> = self
            .views_for_active_table()
            .iter()
            .map(|v| v.name.clone())
            .collect();
        let mut form = ViewForm::new_create(
            default_type,
            select_columns,
            date_columns,
            existing_view_names,
            window,
            cx,
        );
        let name_input = form.name_input.clone();
        let sub = cx.subscribe_in(&name_input, window, |this, _, event, _, cx| {
            if matches!(event, InputEvent::Change)
                && let Some(ActiveSheet::ViewForm(f)) = &mut this.active_sheet
            {
                if !f.suppress_name_sync {
                    f.name_customized = true;
                }
                f.error = None;
                cx.notify();
            }
        });
        form._subscriptions.push(sub);
        self.active_sheet = Some(ActiveSheet::ViewForm(form));
        window.defer(cx, move |window, cx| {
            name_input.update(cx, |s, cx| s.focus(window, cx));
        });
        cx.notify();
    }

    pub fn open_rename_view_sheet(
        &mut self,
        view_id: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) || self.active_table_name.is_empty() {
            return;
        }
        if self.is_view_locked(view_id) {
            self.show_view_locked_banner(cx);
            return;
        }
        self.cancel_active_edit(window, cx);
        self.close_column_popovers(cx);
        self.close_picker_if_open(window, cx);
        self.command_palette = None;

        let Some(view) = self
            .views_for_active_table()
            .iter()
            .find(|v| v.id == view_id)
            .cloned()
        else {
            return;
        };
        let (select_columns, date_columns) = {
            let schema = &self.table_state.read(cx).delegate().snapshot.schema;
            let select_cols = available_kanban_group_columns(schema)
                .into_iter()
                .map(|c| (c.name, c.display_name))
                .collect();
            let date_cols = available_gantt_date_columns(schema)
                .into_iter()
                .map(|c| (c.name, c.display_name))
                .collect();
            (select_cols, date_cols)
        };
        let current_group_by = view
            .config
            .kanban
            .as_ref()
            .map(|k| k.group_by_column.clone());
        let existing_view_names: Vec<String> = self
            .views_for_active_table()
            .iter()
            .map(|v| v.name.clone())
            .collect();
        let mut form = ViewForm::new_rename(
            view.id,
            &view.name,
            view.view_type,
            select_columns,
            current_group_by,
            date_columns,
            view.config.gantt.as_ref(),
            existing_view_names,
            window,
            cx,
        );
        let name_input = form.name_input.clone();
        let sub = cx.subscribe_in(&name_input, window, |this, _, event, _, cx| {
            if matches!(event, InputEvent::Change)
                && let Some(ActiveSheet::ViewForm(f)) = &mut this.active_sheet
            {
                f.error = None;
                cx.notify();
            }
        });
        form._subscriptions.push(sub);
        self.active_sheet = Some(ActiveSheet::ViewForm(form));
        window.defer(cx, move |window, cx| {
            name_input.update(cx, |s, cx| s.focus(window, cx));
        });
        cx.notify();
    }

    pub(super) fn select_view_form_type(
        &mut self,
        next_type: ViewType,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tree_enabled = self
            .table_state
            .read(cx)
            .delegate()
            .snapshot
            .schema
            .tree_enabled;
        if next_type == ViewType::TreeGrid && !tree_enabled {
            return;
        }
        let locale = current_locale(cx);
        let auto_name_update = if let Some(ActiveSheet::ViewForm(f)) = &mut self.active_sheet {
            f.view_type = next_type;
            if next_type == ViewType::Kanban {
                f.kanban_group_by = resolve_default_kanban_group(
                    f.kanban_group_by.as_deref(),
                    &f.select_columns,
                );
            } else if next_type == ViewType::Gantt {
                let (start, end) = resolve_default_gantt_columns(
                    f.gantt_start_col.as_deref(),
                    f.gantt_end_col.as_deref(),
                    &f.date_columns,
                    f.gantt_end_col.is_none(),
                );
                f.gantt_start_col = start;
                f.gantt_end_col = end;
            }
            f.error = None;
            if matches!(f.mode, ViewFormMode::Create) && !f.name_customized {
                f.suppress_name_sync = true;
                Some((
                    f.name_input.clone(),
                    default_view_name(next_type, locale, &f.existing_view_names),
                ))
            } else {
                None
            }
        } else {
            return;
        };

        if let Some((input, next_name)) = auto_name_update {
            input.update(cx, |s, cx| {
                s.set_value(&next_name, window, cx);
            });
            if let Some(ActiveSheet::ViewForm(f)) = &mut self.active_sheet {
                f.suppress_name_sync = false;
            }
        }
        cx.notify();
    }

    pub fn close_view_form_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.active_sheet, Some(ActiveSheet::ViewForm(_))) {
            return;
        }
        self.active_sheet = None;
        if self.settings_page.is_none() {
            self.focus_grid(window, cx);
        }
        cx.notify();
    }

    pub(super) fn handle_view_form_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (name_input, submitting) = match &self.active_sheet {
            Some(ActiveSheet::ViewForm(form)) => (form.name_input.clone(), form.submitting),
            _ => return,
        };
        // CJK IME composition guard: never intercept Enter/Esc while composing.
        let is_composing =
            name_input.update(cx, |s, cx| s.marked_text_range(window, cx).is_some());
        if is_composing {
            return;
        }
        let key = event.keystroke.key.as_str();
        let mods = &event.keystroke.modifiers;
        if key == "escape" && !mods.control && !mods.platform && !mods.alt {
            cx.stop_propagation();
            self.close_view_form_modal(window, cx);
            return;
        }
        if key == "enter" && !mods.control && !mods.platform && !mods.alt && !mods.shift {
            cx.stop_propagation();
            if !submitting {
                self.submit_view_form(window, cx);
            }
        }
    }

    pub fn switch_view_to_type(
        &mut self,
        view_id: i64,
        target_type: ViewType,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) || self.active_table_name.is_empty() {
            return;
        }
        if self.is_view_locked(view_id) {
            self.show_view_locked_banner(cx);
            return;
        }
        let (first_select_col, first_date_col, second_date_col) = {
            let schema = &self.table_state.read(cx).delegate().snapshot.schema;
            if target_type == ViewType::TreeGrid && !schema.tree_enabled {
                return;
            }
            let first_sel = available_kanban_group_columns(schema)
                .into_iter()
                .next()
                .map(|c| c.name);
            let date_cols = available_gantt_date_columns(schema);
            let first_date = date_cols.first().map(|c| c.name.clone());
            let second_date = date_cols.get(1).map(|c| c.name.clone());
            (first_sel, first_date, second_date)
        };
        if target_type == ViewType::Kanban && first_select_col.is_none() {
            let locale = current_locale(cx);
            self.set_warning_banner(locale.kanban_no_select_columns().to_string(), cx);
            return;
        }
        if target_type == ViewType::Gantt && first_date_col.is_none() {
            let locale = current_locale(cx);
            self.set_warning_banner(locale.gantt_no_date_columns().to_string(), cx);
            return;
        }
        let active_table = self.active_table_name.clone();
        let next_view = if let Some(views) = self.views_by_table.get_mut(&active_table)
            && let Some(v) = views.iter_mut().find(|v| v.id == view_id)
        {
            v.view_type = target_type;
            if target_type == ViewType::Kanban {
                let kb = v.config.kanban.get_or_insert_with(KanbanViewConfig::default);
                if kb.group_by_column.trim().is_empty()
                    && let Some(col) = first_select_col
                {
                    kb.group_by_column = col;
                }
            } else if target_type == ViewType::Gantt {
                let gt = v.config.gantt.get_or_insert_with(GanttViewConfig::default);
                if gt.start_date_col.trim().is_empty()
                    && let Some(col) = first_date_col
                {
                    gt.start_date_col = col;
                    if gt.end_date_col.is_none() {
                        gt.end_date_col = second_date_col;
                    }
                }
            }
            Some(v.clone())
        } else {
            None
        };
        let Some(updated) = next_view else {
            return;
        };
        if self.active_view().is_some_and(|v| v.id == view_id) {
            self.apply_active_view_to_grid(cx);
        }
        if let Some(core) = self.active_core() {
            drop(self.tokio.spawn(async move {
                let _ = core
                    .update_view(
                        updated.id,
                        Some(&updated.name),
                        Some(updated.view_type),
                        Some(&updated.config),
                    )
                    .await;
            }));
        }
        cx.notify();
    }

    pub(super) fn submit_view_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_writable(cx) {
            return;
        }
        let (
            mode,
            raw_name,
            view_type,
            kanban_group_by,
            gantt_start,
            gantt_end,
            gantt_color,
            existing_names,
            original_name,
        ) = match &self.active_sheet {
            Some(ActiveSheet::ViewForm(form)) => (
                form.mode,
                form.name_input.read(cx).value().to_string(),
                form.view_type,
                form.kanban_group_by.clone(),
                form.gantt_start_col.clone(),
                form.gantt_end_col.clone(),
                form.gantt_color_col.clone(),
                form.existing_view_names.clone(),
                form.original_name.clone(),
            ),
            _ => return,
        };
        let locale = current_locale(cx);
        let name = match validate_view_form_inputs(
            &raw_name,
            view_type,
            kanban_group_by.as_deref(),
            gantt_start.as_deref(),
            &existing_names,
            original_name.as_deref(),
        ) {
            Ok(valid) => valid,
            Err(err) => {
                if let Some(ActiveSheet::ViewForm(form)) = &mut self.active_sheet {
                    form.error = Some(err.message(locale));
                }
                cx.notify();
                return;
            }
        };

        let active_table = self.active_table_name.clone();

        match mode {
            ViewFormMode::Create => {
                let mut config = ViewConfig::default();
                if view_type == ViewType::Kanban
                    && let Some(group_col) = kanban_group_by
                {
                    config.kanban = Some(KanbanViewConfig {
                        group_by_column: group_col,
                        card_columns: Vec::new(),
                        hide_empty_lanes: false,
                    });
                } else if view_type == ViewType::Gantt
                    && let Some(start_col) = gantt_start
                {
                    let end_col = gantt_end.filter(|e| e != &start_col && !e.trim().is_empty());
                    config.gantt = Some(GanttViewConfig {
                        start_date_col: start_col,
                        end_date_col: end_col,
                        color_by_column: gantt_color.filter(|c| !c.trim().is_empty()),
                        scale: GanttScale::Week,
                    });
                }
                match &self.db {
                    DbBackend::Connecting { .. } => {}
                    DbBackend::Ready { core, .. } => {
                        if let Some(ActiveSheet::ViewForm(form)) = &mut self.active_sheet {
                            form.submitting = true;
                            form.error = None;
                        }
                        cx.notify();
                        let core = core.clone();
                        let target = active_table.clone();
                        let name_c = name.clone();
                        let cfg_c = config.clone();
                        let rx = self.tokio.spawn(async move {
                            let created = core
                                .create_view(&target, &name_c, view_type, &cfg_c)
                                .await?;
                            let all = core.list_views(&target).await?;
                            Ok::<_, CoreError>((created, all))
                        });
                        cx.spawn_in(window, async move |weak, cx| {
                            let res = rx.await;
                            let _ = weak.update_in(cx, |this, window, cx| {
                                match res {
                                    Ok(Ok((created, all))) => {
                                        this.views_by_table.insert(active_table.clone(), all);
                                        this.active_sheet = None;
                                        if this.active_table_name == active_table {
                                            this.select_view(created.id, window, cx);
                                        }
                                        if this.settings_page.is_none() {
                                            this.focus_grid(window, cx);
                                        }
                                    }
                                    Ok(Err(err)) => {
                                        if let Some(ActiveSheet::ViewForm(form)) =
                                            &mut this.active_sheet
                                        {
                                            form.submitting = false;
                                            form.error = Some(err.to_string());
                                        }
                                    }
                                    Err(_) => {
                                        if let Some(ActiveSheet::ViewForm(form)) =
                                            &mut this.active_sheet
                                        {
                                            form.submitting = false;
                                            form.error = Some("Background task stopped.".to_string());
                                        }
                                    }
                                }
                                cx.notify();
                            });
                        })
                        .detach();
                    }
                }
            }
            ViewFormMode::Rename { view_id } => {
                let mut updated_config: Option<ViewConfig> = None;
                if let Some(existing) = self
                    .views_by_table
                    .get(&active_table)
                    .and_then(|vs| vs.iter().find(|v| v.id == view_id))
                {
                    if view_type == ViewType::Kanban
                        && let Some(group_col) = kanban_group_by.clone()
                    {
                        let mut cfg = existing.config.clone();
                        let kb = cfg.kanban.get_or_insert_with(KanbanViewConfig::default);
                        kb.group_by_column = group_col;
                        updated_config = Some(cfg);
                    } else if view_type == ViewType::Gantt
                        && let Some(start_col) = gantt_start.clone()
                    {
                        let mut cfg = existing.config.clone();
                        let gt = cfg.gantt.get_or_insert_with(GanttViewConfig::default);
                        gt.start_date_col = start_col.clone();
                        gt.end_date_col = gantt_end
                            .clone()
                            .filter(|e| e != &start_col && !e.trim().is_empty());
                        gt.color_by_column =
                            gantt_color.clone().filter(|c| !c.trim().is_empty());
                        updated_config = Some(cfg);
                    }
                }
                match &self.db {
                    DbBackend::Connecting { .. } => {}
                    DbBackend::Ready { core, .. } => {
                        if let Some(ActiveSheet::ViewForm(form)) = &mut self.active_sheet {
                            form.submitting = true;
                            form.error = None;
                        }
                        cx.notify();
                        let core = core.clone();
                        let target = active_table.clone();
                        let name_c = name.clone();
                        let cfg_c = updated_config.clone();
                        let rx = self.tokio.spawn(async move {
                            let _ = core
                                .update_view(view_id, Some(&name_c), Some(view_type), cfg_c.as_ref())
                                .await?;
                            core.list_views(&target).await
                        });
                        cx.spawn_in(window, async move |weak, cx| {
                            let res = rx.await;
                            let _ = weak.update_in(cx, |this, window, cx| {
                                match res {
                                    Ok(Ok(all)) => {
                                        this.views_by_table.insert(active_table.clone(), all);
                                        this.active_sheet = None;
                                        if this.active_table_name == active_table {
                                            this.sync_filter_input_from_active_view(window, cx);
                                            this.apply_active_view_to_grid(cx);
                                        }
                                        if this.settings_page.is_none() {
                                            this.focus_grid(window, cx);
                                        }
                                    }
                                    Ok(Err(err)) => {
                                        if let Some(ActiveSheet::ViewForm(form)) =
                                            &mut this.active_sheet
                                        {
                                            form.submitting = false;
                                            form.error = Some(err.to_string());
                                        }
                                    }
                                    Err(_) => {
                                        if let Some(ActiveSheet::ViewForm(form)) =
                                            &mut this.active_sheet
                                        {
                                            form.submitting = false;
                                            form.error = Some("Background task stopped.".to_string());
                                        }
                                    }
                                }
                                cx.notify();
                            });
                        })
                        .detach();
                    }
                }
            }
        }
    }

    pub fn duplicate_active_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(vid) = self.active_view().map(|v| v.id) else {
            return;
        };
        self.duplicate_view(vid, window, cx);
    }

    pub fn duplicate_view(&mut self, view_id: i64, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_writable(cx) || self.active_table_name.is_empty() {
            return;
        }
        let Some(source) = self
            .views_for_active_table()
            .iter()
            .find(|v| v.id == view_id)
            .cloned()
        else {
            return;
        };
        self.cancel_active_edit(window, cx);
        self.close_column_popovers(cx);
        self.close_picker_if_open(window, cx);
        self.command_palette = None;

        let active_table = self.active_table_name.clone();
        let existing_names: Vec<String> = self
            .views_for_active_table()
            .iter()
            .map(|v| v.name.clone())
            .collect();
        let locale = current_locale(cx);
        let copy_name = teabloom_core::duplicate_view_name(
            &source.name,
            locale.view_copy_suffix(),
            &existing_names,
        );
        let copy_config = source.config.cloned_for_duplicate();
        let copy_type = source.view_type;

        match &self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::Ready { core, .. } => {
                let core = core.clone();
                let target = active_table.clone();
                let name_c = copy_name.clone();
                let cfg_c = copy_config.clone();
                let rx = self.tokio.spawn(async move {
                    let created = core
                        .create_view(&target, &name_c, copy_type, &cfg_c)
                        .await?;
                    let all = core.list_views(&target).await?;
                    Ok::<_, CoreError>((created, all))
                });
                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update_in(cx, |this, window, cx| {
                        match res {
                            Ok(Ok((created, all))) => {
                                this.views_by_table.insert(active_table.clone(), all);
                                if this.active_table_name == active_table {
                                    this.select_view(created.id, window, cx);
                                    if this.settings_page.is_none() {
                                        this.focus_grid(window, cx);
                                    }
                                }
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Info,
                                    text: current_locale(cx).banner_view_duplicated(&created.name),
                                });
                            }
                            Ok(Err(err)) => {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Error,
                                    text: current_locale(cx)
                                        .banner_view_duplicate_failed(&err.to_string()),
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

    pub fn delete_view(&mut self, view_id: i64, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_writable(cx) || self.active_table_name.is_empty() {
            return;
        }
        if self.is_view_locked(view_id) {
            self.show_view_locked_banner(cx);
            return;
        }
        let active_table = self.active_table_name.clone();
        if self.views_for_active_table().len() <= 1 {
            self.set_warning_banner("A table must keep at least one view.".to_string(), cx);
            return;
        }
        match &self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::Ready { core, .. } => {
                let core = core.clone();
                let target = active_table.clone();
                let rx = self.tokio.spawn(async move {
                    core.delete_view(view_id).await?;
                    core.list_views(&target).await
                });
                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update_in(cx, |this, window, cx| {
                        match res {
                            Ok(Ok(views)) => {
                                if !views.is_empty() {
                                    let next_id = this
                                        .active_view_id_by_table
                                        .get(&active_table)
                                        .copied()
                                        .filter(|id| views.iter().any(|v| v.id == *id))
                                        .unwrap_or_else(|| views[0].id);
                                    this.views_by_table.insert(active_table.clone(), views);
                                    this.active_view_id_by_table
                                        .insert(active_table.clone(), next_id);
                                    if this.active_table_name == active_table {
                                        this.sync_filter_input_from_active_view(window, cx);
                                        this.apply_active_view_to_grid(cx);
                                    }
                                }
                            }
                            Ok(Err(err)) => {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Error,
                                    text: format!("Failed to delete view: {err}"),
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

    pub fn active_sorts(&self, cx: &App) -> Vec<SortSpec> {
        self.table_state
            .read(cx)
            .delegate()
            .snapshot
            .active_sorts()
            .to_vec()
    }

    pub fn set_view_sorts(
        &mut self,
        sorts: Vec<SortSpec>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_view_unlocked(cx) {
            return;
        }
        let normalized = normalize_sort_specs(sorts);
        self.table_state.update(cx, |table, cx| {
            table.delegate_mut().snapshot.set_sorts(normalized.clone());
            table.refresh(cx);
        });
        if let Some(view) = self.active_view_mut() {
            view.config.set_sorts(normalized);
        }
        if !self.is_read_only() {
            self.schedule_active_view_save(window, cx);
        }
        cx.notify();
    }

    pub fn set_view_sort(
        &mut self,
        spec: Option<SortSpec>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_view_sorts(spec.into_iter().collect(), window, cx);
    }

    pub fn add_sort_rule(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut current = self.active_sorts(cx);
        if current.len() >= MAX_SORT_SPECS {
            return;
        }
        let used: HashSet<String> = current.iter().map(|s| s.column_name.clone()).collect();
        let next_col = self
            .table_state
            .read(cx)
            .delegate()
            .snapshot
            .schema
            .columns
            .iter()
            .find(|c| !used.contains(&c.name))
            .map(|c| c.name.clone());
        if let Some(col_name) = next_col {
            current.push(SortSpec {
                column_name: col_name,
                direction: SortDirection::Ascending,
            });
            self.set_view_sorts(current, window, cx);
        }
    }

    pub fn update_sort_rule_column(
        &mut self,
        index: usize,
        col_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut current = self.active_sorts(cx);
        if index >= current.len() {
            return;
        }
        if current
            .iter()
            .enumerate()
            .any(|(i, s)| i != index && s.column_name == col_name)
        {
            return;
        }
        current[index].column_name = col_name;
        self.set_view_sorts(current, window, cx);
    }

    pub fn toggle_sort_rule_direction(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut current = self.active_sorts(cx);
        if let Some(spec) = current.get_mut(index) {
            spec.direction = match spec.direction {
                SortDirection::Ascending => SortDirection::Descending,
                SortDirection::Descending | SortDirection::None => SortDirection::Ascending,
            };
            self.set_view_sorts(current, window, cx);
        }
    }

    pub fn move_sort_rule_up(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut current = self.active_sorts(cx);
        if index > 0 && index < current.len() {
            current.swap(index - 1, index);
            self.set_view_sorts(current, window, cx);
        }
    }

    pub fn move_sort_rule_down(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut current = self.active_sorts(cx);
        if index + 1 < current.len() {
            current.swap(index, index + 1);
            self.set_view_sorts(current, window, cx);
        }
    }

    pub fn remove_sort_rule(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut current = self.active_sorts(cx);
        if index < current.len() {
            current.remove(index);
            self.set_view_sorts(current, window, cx);
        }
    }

    pub fn clear_all_sorts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_view_sorts(Vec::new(), window, cx);
    }

    pub fn toggle_column_visibility(
        &mut self,
        col_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_view_unlocked(cx) {
            return;
        }
        let total_cols = self
            .table_state
            .read(cx)
            .delegate()
            .snapshot
            .schema
            .columns
            .len();
        let Some(view) = self.active_view_mut() else {
            return;
        };
        if let Some(pos) = view
            .config
            .hidden_columns
            .iter()
            .position(|n| n == &col_name)
        {
            view.config.hidden_columns.remove(pos);
        } else {
            if view.config.hidden_columns.len() + 1 >= total_cols {
                self.set_warning_banner(
                    "At least one column must remain visible in this view.".to_string(),
                    cx,
                );
                return;
            }
            view.config.hidden_columns.push(col_name);
        }
        self.apply_active_view_to_grid(cx);
        self.schedule_active_view_save(window, cx);
        cx.notify();
    }

    pub fn show_all_columns(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_view_unlocked(cx) {
            return;
        }
        if let Some(view) = self.active_view_mut() {
            view.config.hidden_columns.clear();
        }
        self.apply_active_view_to_grid(cx);
        self.schedule_active_view_save(window, cx);
        cx.notify();
    }

    pub fn set_kanban_group_by_column(
        &mut self,
        col_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) || !self.guard_view_unlocked(cx) {
            return;
        }
        let Some(view) = self.active_view_mut() else {
            return;
        };
        let kb = view
            .config
            .kanban
            .get_or_insert_with(KanbanViewConfig::default);
        if kb.group_by_column == col_name {
            return;
        }
        kb.group_by_column = col_name.clone();
        kb.card_columns.retain(|c| c != &col_name);
        self.schedule_active_view_save(window, cx);
        cx.notify();
    }

    pub fn toggle_kanban_card_column(
        &mut self,
        col_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) || !self.guard_view_unlocked(cx) {
            return;
        }
        let schema = self.table_state.read(cx).delegate().snapshot.schema.clone();
        let Some(view) = self.active_view_mut() else {
            return;
        };
        let hidden = view.config.hidden_columns.clone();
        let kb = view
            .config
            .kanban
            .get_or_insert_with(KanbanViewConfig::default);
        // Materialize default fields on first toggle so toggling one field off keeps the others.
        if kb.card_columns.is_empty() {
            kb.card_columns = default_kanban_card_columns(&schema, &kb.group_by_column, &hidden)
                .into_iter()
                .map(|c| c.name)
                .collect();
        }
        if let Some(pos) = kb.card_columns.iter().position(|c| c == &col_name) {
            kb.card_columns.remove(pos);
        } else {
            kb.card_columns.push(col_name);
        }
        self.schedule_active_view_save(window, cx);
        cx.notify();
    }

    pub fn reset_kanban_card_columns(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_writable(cx) || !self.guard_view_unlocked(cx) {
            return;
        }
        let Some(view) = self.active_view_mut() else {
            return;
        };
        if let Some(kb) = view.config.kanban.as_mut() {
            kb.card_columns.clear();
        }
        self.schedule_active_view_save(window, cx);
        cx.notify();
    }

    pub fn toggle_kanban_hide_empty_lanes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_writable(cx) || !self.guard_view_unlocked(cx) {
            return;
        }
        let Some(view) = self.active_view_mut() else {
            return;
        };
        let kb = view
            .config
            .kanban
            .get_or_insert_with(KanbanViewConfig::default);
        kb.hide_empty_lanes = !kb.hide_empty_lanes;
        self.schedule_active_view_save(window, cx);
        cx.notify();
    }

    pub fn clear_active_view_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_view_unlocked(cx) {
            return;
        }
        if let Some(view) = self.active_view_mut() {
            view.config.filter_query.clear();
        }
        self.sync_filter_input_from_active_view(window, cx);
        self.apply_active_view_to_grid(cx);
        self.schedule_active_view_save(window, cx);
        cx.notify();
    }

    pub fn set_gantt_start_col(
        &mut self,
        col_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) || !self.guard_view_unlocked(cx) {
            return;
        }
        let Some(view) = self.active_view_mut() else {
            return;
        };
        let gt = view
            .config
            .gantt
            .get_or_insert_with(GanttViewConfig::default);
        if gt.start_date_col == col_name {
            return;
        }
        gt.start_date_col = col_name.clone();
        if gt.end_date_col.as_deref() == Some(col_name.as_str()) {
            gt.end_date_col = None;
        }
        self.schedule_active_view_save(window, cx);
        cx.notify();
    }

    pub fn set_gantt_end_col(
        &mut self,
        col_name: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) || !self.guard_view_unlocked(cx) {
            return;
        }
        let Some(view) = self.active_view_mut() else {
            return;
        };
        let gt = view
            .config
            .gantt
            .get_or_insert_with(GanttViewConfig::default);
        let next = col_name.filter(|c| !c.trim().is_empty() && c != &gt.start_date_col);
        if gt.end_date_col == next {
            return;
        }
        gt.end_date_col = next;
        self.schedule_active_view_save(window, cx);
        cx.notify();
    }

    pub fn set_gantt_color_col(
        &mut self,
        col_name: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) || !self.guard_view_unlocked(cx) {
            return;
        }
        let Some(view) = self.active_view_mut() else {
            return;
        };
        let gt = view
            .config
            .gantt
            .get_or_insert_with(GanttViewConfig::default);
        let next = col_name.filter(|c| !c.trim().is_empty());
        if gt.color_by_column == next {
            return;
        }
        gt.color_by_column = next;
        self.schedule_active_view_save(window, cx);
        cx.notify();
    }

    pub fn set_gantt_scale(
        &mut self,
        scale: GanttScale,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_view_unlocked(cx) {
            return;
        }
        let Some(view) = self.active_view_mut() else {
            return;
        };
        let gt = view
            .config
            .gantt
            .get_or_insert_with(GanttViewConfig::default);
        if gt.scale == scale {
            return;
        }
        gt.scale = scale;
        if !self.is_read_only() {
            self.schedule_active_view_save(window, cx);
        }
        cx.notify();
    }

    pub fn switch_to_default_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let fallback_id = self
            .views_for_active_table()
            .iter()
            .find(|v| !matches!(v.view_type, ViewType::Kanban | ViewType::Gantt))
            .or_else(|| self.views_for_active_table().first())
            .map(|v| v.id);
        if let Some(vid) = fallback_id {
            self.select_view(vid, window, cx);
        }
    }
}

#[cfg(test)]
mod sort_interaction_tests {
    use super::*;
    use crate::i18n::Locale;

    #[test]
    fn sort_empty_hint_guides_right_click_and_toolbar_without_header_left_click() {
        let en = Locale::En.sort_empty_hint();
        assert!(
            en.contains("right-click"),
            "EN sort_empty_hint should mention right-click: {en}"
        );
        assert!(
            !en.contains("Shift+Click") && !en.contains("or click a column header"),
            "EN sort_empty_hint must not advertise header left-click sorting: {en}"
        );

        let zh = Locale::ZhCn.sort_empty_hint();
        assert!(
            zh.contains("右键"),
            "zh-CN sort_empty_hint should mention 右键: {zh}"
        );
        assert!(
            !zh.contains("Shift") && !zh.contains("或点击列头"),
            "zh-CN sort_empty_hint must not advertise header left-click sorting: {zh}"
        );
    }

    #[test]
    fn view_tab_reorder_computes_target_order_and_detects_noops() {
        let make_view = |id: i64, name: &str, locked: bool, pos: i32| ViewDef {
            id,
            table_id: 1,
            name: name.to_string(),
            view_type: ViewType::TreeGrid,
            config: ViewConfig {
                locked,
                ..Default::default()
            },
            position: pos,
        };
        let views = vec![
            make_view(10, "Default", false, 0),
            make_view(20, "Board", true, 1),
            make_view(30, "Timeline", false, 2),
            make_view(40, "Summary", false, 3),
        ];

        // Drag first after second -> [20, 10, 30, 40]
        assert_eq!(
            compute_reordered_view_ids(&views, 10, 20, ViewTabDropSide::After),
            Some(vec![20, 10, 30, 40])
        );
        // Drag locked view (20) to end -> [10, 30, 40, 20]
        assert_eq!(
            compute_reordered_view_ids(&views, 20, 40, ViewTabDropSide::After),
            Some(vec![10, 30, 40, 20])
        );
        // Drag last before first -> [40, 10, 20, 30]
        assert_eq!(
            compute_reordered_view_ids(&views, 40, 10, ViewTabDropSide::Before),
            Some(vec![40, 10, 20, 30])
        );
        // Drag 30 before 20 -> [10, 30, 20, 40]
        assert_eq!(
            compute_reordered_view_ids(&views, 30, 20, ViewTabDropSide::Before),
            Some(vec![10, 30, 20, 40])
        );

        // Silent no-ops: drop on self, before immediate next, after immediate prev, single view, unknown ID
        assert_eq!(
            compute_reordered_view_ids(&views, 20, 20, ViewTabDropSide::Before),
            None
        );
        assert_eq!(
            compute_reordered_view_ids(&views, 10, 20, ViewTabDropSide::Before),
            None
        );
        assert_eq!(
            compute_reordered_view_ids(&views, 20, 10, ViewTabDropSide::After),
            None
        );
        assert_eq!(
            compute_reordered_view_ids(&views[..1], 10, 10, ViewTabDropSide::After),
            None
        );
        assert_eq!(
            compute_reordered_view_ids(&views, 999, 20, ViewTabDropSide::Before),
            None
        );

        // Bilingual error banner check
        assert!(Locale::En.banner_view_reorder_failed("boom").contains("boom"));
        assert!(Locale::ZhCn.banner_view_reorder_failed("boom").contains("boom"));
    }

    #[test]
    fn normalize_sort_specs_dedups_filters_none_and_caps_max() {
        let mut specs = vec![
            SortSpec {
                column_name: "status".into(),
                direction: SortDirection::None,
            },
            SortSpec {
                column_name: "priority".into(),
                direction: SortDirection::Ascending,
            },
            SortSpec {
                column_name: "priority".into(),
                direction: SortDirection::Descending,
            },
        ];
        for i in 0..MAX_SORT_SPECS {
            specs.push(SortSpec {
                column_name: format!("col_{i}"),
                direction: SortDirection::Descending,
            });
        }
        let normalized = normalize_sort_specs(specs);
        assert_eq!(normalized.len(), MAX_SORT_SPECS);
        assert_eq!(normalized[0].column_name, "priority");
        assert_eq!(normalized[0].direction, SortDirection::Ascending);
        assert!(normalized.iter().all(|s| s.column_name != "status"));
    }
}
