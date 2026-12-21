use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _, h_flex,
    input::{Input, InputEvent, InputState},
    spinner::Spinner,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Context, Entity, EntityInputHandler as _, InteractiveElement as _, IntoElement, KeyDownEvent,
    MouseButton, ParentElement as _, ScrollHandle, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, Task, Window, div, hsla, px,
};
use teabloom_core::{RowId, ViewType};

use crate::command_palette::{
    BACKGROUND_ROW_SEARCH_THRESHOLD, MAX_ROW_RESULTS, PaletteActionContext, PaletteActionId,
    PaletteCategory, PaletteCommand, PaletteItem, filter_static_items, filter_workspace_items,
    merge_palette_items, row_hits_to_items, search_snapshot_rows,
};
use crate::i18n::{LocalePreference, current_locale};
use crate::sheets::SettingsSection;
use crate::theme::ThemePreference;

use super::*;

const ROW_SEARCH_DEBOUNCE_MS: u64 = 60;

pub(super) struct CommandPaletteState {
    pub(super) input: Entity<InputState>,
    pub(super) query: String,
    pub(super) static_items: Vec<PaletteItem>,
    pub(super) row_items: Vec<PaletteItem>,
    pub(super) items: Vec<PaletteItem>,
    pub(super) selected_index: usize,
    pub(super) searching_rows: bool,
    pub(super) search_seq: u64,
    pub(super) _row_search_task: Option<Task<()>>,
    pub(super) scroll_handle: ScrollHandle,
    pub(super) _subscriptions: Vec<Subscription>,
}

impl CommandPaletteState {
    fn child_index_for_item(&self, item_ix: usize) -> usize {
        child_index_for_item(&self.items, item_ix)
    }
}

fn child_index_for_item(items: &[PaletteItem], item_ix: usize) -> usize {
    let mut child_ix = 0usize;
    let mut last_cat: Option<PaletteCategory> = None;
    for (idx, item) in items.iter().enumerate() {
        if last_cat != Some(item.category) {
            child_ix += 1; // category header row
            last_cat = Some(item.category);
        }
        if idx == item_ix {
            return child_ix;
        }
        child_ix += 1;
    }
    0
}

impl WorkspaceView {
    pub fn toggle_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.command_palette.is_some() {
            self.close_command_palette(window, cx);
        } else {
            self.open_command_palette(window, cx);
        }
    }

    pub fn open_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_sheet.is_some() || self.changelog_modal.is_some() {
            return;
        }
        // Safely exit any active inline edit and close popovers/pickers before opening.
        self.cancel_active_edit(window, cx);
        self.close_column_popovers(cx);
        self.close_picker_if_open(window, cx);

        let locale = current_locale(cx);
        let placeholder = locale.palette_placeholder();
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));

        let sub = cx.subscribe_in(&input, window, |this, state, event, window, cx| {
            if matches!(event, InputEvent::Change) {
                let next_query = state.read(cx).value().to_string();
                this.on_palette_query_changed(next_query, window, cx);
            }
        });

        let static_items = self.compute_palette_static_items("", cx);
        let items = merge_palette_items("", static_items.clone(), Vec::new());

        let focus_inp = input.clone();
        self.command_palette = Some(CommandPaletteState {
            input,
            query: String::new(),
            static_items,
            row_items: Vec::new(),
            items,
            selected_index: 0,
            searching_rows: false,
            search_seq: 0,
            _row_search_task: None,
            scroll_handle: ScrollHandle::new(),
            _subscriptions: vec![sub],
        });

        window.defer(cx, move |window, cx| {
            focus_inp.update(cx, |s, cx| s.focus(window, cx));
        });
        cx.notify();
    }

    pub fn close_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.command_palette.take().is_none() {
            return;
        }
        if self.settings_page.is_some() {
            window.focus(&self.focus_handle, cx);
        } else {
            self.focus_grid(window, cx);
        }
        cx.notify();
    }

    fn palette_action_context(&self, cx: &App) -> PaletteActionContext {
        let is_kanban_view = self
            .active_view()
            .is_some_and(|v| matches!(v.view_type, ViewType::Kanban | ViewType::Gantt));
        let is_tree_view = !self.active_table_name.is_empty()
            && !is_kanban_view
            && self
                .table_state
                .read(cx)
                .delegate()
                .snapshot
                .is_tree_view();
        PaletteActionContext {
            is_read_only: self.is_read_only(),
            is_blocking_grid: self.loading_phase.is_blocking_grid(),
            has_active_table: !self.active_table_name.is_empty(),
            is_tree_view,
            is_kanban_view,
            is_view_locked: self.is_active_view_locked(),
            can_undo: self.undo.can_undo(&self.active_table_name),
            can_redo: self.undo.can_redo(&self.active_table_name),
            is_macos: cfg!(target_os = "macos"),
        }
    }

    fn compute_palette_static_items(&self, query: &str, cx: &App) -> Vec<PaletteItem> {
        let locale = current_locale(cx);
        let ctx = self.palette_action_context(cx);
        let views = self.views_for_active_table();
        let active_view_id = self.active_view().map(|v| v.id);
        let mut items = filter_workspace_items(
            query,
            locale,
            &self.workspaces,
            self.active_workspace_id.as_deref(),
        );
        items.extend(filter_static_items(
            query,
            locale,
            ctx,
            &self.tables,
            &self.active_table_name,
            views,
            active_view_id,
        ));
        items
    }

    fn on_palette_query_changed(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let static_items = self.compute_palette_static_items(&query, cx);
        let is_blocking = self.loading_phase.is_blocking_grid();
        let has_active_table = !self.active_table_name.is_empty();
        let query_trimmed = query.trim().to_string();

        let next_seq = {
            let Some(pal) = &mut self.command_palette else {
                return;
            };
            pal.query = query.clone();
            pal.static_items = static_items.clone();
            pal.selected_index = 0;
            pal.search_seq = pal.search_seq.wrapping_add(1);
            if query_trimmed.is_empty() || is_blocking || !has_active_table {
                pal.row_items.clear();
                pal.searching_rows = false;
                pal._row_search_task = None;
                pal.items = merge_palette_items(&query, static_items, Vec::new());
                pal.scroll_handle.scroll_to_item(0);
                cx.notify();
                return;
            }
            // Show instant static results while debounced row search runs.
            pal.searching_rows = true;
            pal.items = merge_palette_items(&query, static_items, Vec::new());
            pal.scroll_handle.scroll_to_item(0);
            pal.search_seq
        };
        cx.notify();

        let locale = current_locale(cx);
        let task = cx.spawn_in(window, async move |weak, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(ROW_SEARCH_DEBOUNCE_MS))
                .await;

            // Check if still current and inspect table size on main thread.
            enum RowSearchPlan {
                Abort,
                Sync(Vec<PaletteItem>),
                Background(Box<teabloom_core::TableSnapshot>),
            }

            let plan = weak
                .update(cx, |this, cx| {
                    let Some(pal) = &this.command_palette else {
                        return RowSearchPlan::Abort;
                    };
                    if pal.search_seq != next_seq
                        || this.loading_phase.is_blocking_grid()
                        || this.active_table_name.is_empty()
                    {
                        return RowSearchPlan::Abort;
                    }
                    let snap = &this.table_state.read(cx).delegate().snapshot;
                    if snap.total_rows() > BACKGROUND_ROW_SEARCH_THRESHOLD {
                        RowSearchPlan::Background(Box::new(snap.clone()))
                    } else {
                        let hits = search_snapshot_rows(snap, &query_trimmed, MAX_ROW_RESULTS);
                        RowSearchPlan::Sync(row_hits_to_items(&hits, locale))
                    }
                })
                .unwrap_or(RowSearchPlan::Abort);

            let row_items = match plan {
                RowSearchPlan::Abort => return,
                RowSearchPlan::Sync(items) => items,
                RowSearchPlan::Background(snap) => {
                    let q_bg = query_trimmed.clone();
                    cx.background_executor()
                        .spawn(async move {
                            let hits = search_snapshot_rows(&snap, &q_bg, MAX_ROW_RESULTS);
                            row_hits_to_items(&hits, locale)
                        })
                        .await
                }
            };

            let _ = weak.update(cx, |this, cx| {
                let Some(pal) = &mut this.command_palette else {
                    return;
                };
                if pal.search_seq != next_seq {
                    return;
                }
                pal.searching_rows = false;
                pal.row_items = row_items.clone();
                pal.items = merge_palette_items(&pal.query, pal.static_items.clone(), row_items);
                if pal.selected_index >= pal.items.len() {
                    pal.selected_index = 0;
                }
                cx.notify();
            });
        });

        if let Some(pal) = &mut self.command_palette {
            pal._row_search_task = Some(task);
        }
    }

    fn move_palette_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(pal) = &mut self.command_palette else {
            return;
        };
        let len = pal.items.len();
        if len == 0 {
            return;
        }
        let next = if delta > 0 {
            (pal.selected_index + delta as usize) % len
        } else {
            let step = (-delta) as usize % len;
            (pal.selected_index + len - step) % len
        };
        pal.selected_index = next;
        let child_ix = pal.child_index_for_item(next);
        pal.scroll_handle.scroll_to_item(child_ix);
        cx.notify();
    }

    fn handle_palette_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pal) = &self.command_palette else {
            return;
        };
        // CJK IME composition guard: never intercept navigation/confirm/close while composing.
        let is_composing = pal
            .input
            .update(cx, |s, cx| s.marked_text_range(window, cx).is_some());
        if is_composing {
            return;
        }

        let key = event.keystroke.key.as_str();
        let mods = &event.keystroke.modifiers;

        if key == "escape" && !mods.control && !mods.platform && !mods.alt {
            cx.stop_propagation();
            self.close_command_palette(window, cx);
            return;
        }
        if key == "up" || (key == "p" && mods.control && !mods.platform && !mods.alt) {
            cx.stop_propagation();
            self.move_palette_selection(-1, cx);
            return;
        }
        if key == "down" || (key == "n" && mods.control && !mods.platform && !mods.alt) {
            cx.stop_propagation();
            self.move_palette_selection(1, cx);
            return;
        }
        if key == "enter" && !mods.control && !mods.platform && !mods.alt {
            cx.stop_propagation();
            self.execute_selected_palette_item(window, cx);
        }
    }

    fn execute_selected_palette_item(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let item = self
            .command_palette
            .as_ref()
            .and_then(|p| p.items.get(p.selected_index).cloned());
        let Some(item) = item else {
            return;
        };
        self.execute_palette_item(item, window, cx);
    }

    fn execute_palette_item(
        &mut self,
        item: PaletteItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if item.is_disabled() {
            return;
        }

        // Close palette first so subsequent focus/sheet transitions take effect cleanly.
        self.command_palette = None;

        // Workspace commands automatically exit settings page if it is open.
        let exits_settings = !matches!(
            item.command,
            PaletteCommand::Action(
                PaletteActionId::ToggleDarkMode
                    | PaletteActionId::ThemeSystem
                    | PaletteActionId::ThemeLight
                    | PaletteActionId::ThemeDark
                    | PaletteActionId::LocaleEn
                    | PaletteActionId::LocaleZhCn
                    | PaletteActionId::LocaleSystem
                    | PaletteActionId::OpenSettings
                    | PaletteActionId::OpenWelcome
                    | PaletteActionId::StartOnboarding
                    | PaletteActionId::CheckForUpdates
                    | PaletteActionId::OpenChangelog
            )
        );
        if exits_settings && self.settings_page.is_some() {
            self.settings_page = None;
        }

        // Move focus away from the destroyed palette input before dispatching the command so
        // overlays like the Changelog modal do not capture a dangling FocusHandle.
        if self.settings_page.is_some() {
            window.focus(&self.focus_handle, cx);
        } else {
            self.focus_grid(window, cx);
        }

        match item.command {
            PaletteCommand::Action(action) => self.run_palette_action(action, window, cx),
            PaletteCommand::SwitchWorkspace { workspace_id } => {
                self.switch_workspace(workspace_id, window, cx);
            }
            PaletteCommand::SwitchTable { table_name } => {
                if table_name != self.active_table_name {
                    self.select_table(table_name, window, cx);
                }
                self.focus_grid(window, cx);
            }
            PaletteCommand::SwitchView { view_id } => {
                self.select_view(view_id, window, cx);
                self.focus_grid(window, cx);
            }
            PaletteCommand::JumpToRow {
                row_id,
                is_hidden_by_filter,
            } => {
                self.jump_to_row_from_palette(row_id, is_hidden_by_filter, window, cx);
            }
        }
        cx.notify();
    }

    pub(super) fn run_palette_action(
        &mut self,
        action: PaletteActionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            PaletteActionId::NewTable => self.open_create_table_sheet(window, cx),
            PaletteActionId::NewView => self.open_create_view_sheet(window, cx),
            PaletteActionId::DuplicateView => self.duplicate_active_view(window, cx),
            PaletteActionId::ImportData => self.trigger_import_file_picker(window, cx),
            PaletteActionId::ExportData => self.open_export_sheet(cx),
            PaletteActionId::RefreshTable => {
                self.refresh_current_table(window, cx);
                self.focus_grid(window, cx);
            }
            PaletteActionId::ToggleDarkMode => {
                self.toggle_dark_mode(window, cx);
                if self.settings_page.is_none() {
                    self.focus_grid(window, cx);
                }
            }
            PaletteActionId::ThemeSystem => {
                self.set_theme_preference(ThemePreference::System, window, cx);
                if self.settings_page.is_none() {
                    self.focus_grid(window, cx);
                }
            }
            PaletteActionId::ThemeLight => {
                self.set_theme_preference(ThemePreference::Light, window, cx);
                if self.settings_page.is_none() {
                    self.focus_grid(window, cx);
                }
            }
            PaletteActionId::ThemeDark => {
                self.set_theme_preference(ThemePreference::Dark, window, cx);
                if self.settings_page.is_none() {
                    self.focus_grid(window, cx);
                }
            }
            PaletteActionId::LocaleEn => {
                self.set_locale_preference(LocalePreference::En, window, cx);
                if self.settings_page.is_none() {
                    self.focus_grid(window, cx);
                }
            }
            PaletteActionId::LocaleZhCn => {
                self.set_locale_preference(LocalePreference::ZhCn, window, cx);
                if self.settings_page.is_none() {
                    self.focus_grid(window, cx);
                }
            }
            PaletteActionId::LocaleSystem => {
                self.set_locale_preference(LocalePreference::System, window, cx);
                if self.settings_page.is_none() {
                    self.focus_grid(window, cx);
                }
            }
            PaletteActionId::ExpandAllRows => {
                self.expand_all_rows(cx);
                self.focus_grid(window, cx);
            }
            PaletteActionId::CollapseAllRows => {
                self.collapse_all_rows(cx);
                self.focus_grid(window, cx);
            }
            PaletteActionId::ToggleLeftSidebar => {
                self.toggle_left_sidebar(window, cx);
                self.focus_grid(window, cx);
            }
            PaletteActionId::ToggleRightDock => {
                self.toggle_right_dock(window, cx);
                self.focus_grid(window, cx);
            }
            PaletteActionId::ToggleChartPanel => {
                self.toggle_right_panel(crate::panels::PANEL_CHART_WIDGET, window, cx);
            }
            PaletteActionId::ToggleNotesPanel => {
                self.toggle_right_panel(crate::panels::PANEL_MARKDOWN_NOTES, window, cx);
            }
            PaletteActionId::ToggleInventoryAlertPanel => {
                self.toggle_right_panel(crate::panels::PANEL_INVENTORY_ALERT, window, cx);
            }
            PaletteActionId::ToggleRowNumbers => {
                self.toggle_row_numbers(window, cx);
                self.focus_grid(window, cx);
            }
            PaletteActionId::ToggleFreezeFirstColumn => {
                self.toggle_freeze_first_column(window, cx);
                self.focus_grid(window, cx);
            }
            PaletteActionId::ToggleLockView => {
                self.toggle_active_view_lock(window, cx);
                self.focus_grid(window, cx);
            }
            PaletteActionId::FocusFilter => self.focus_filter_input(window, cx),
            PaletteActionId::OpenSettings => {
                self.open_settings_page(SettingsSection::General, window, cx);
            }
            PaletteActionId::ManageWorkspaces => {
                self.open_settings_page(SettingsSection::Workspaces, window, cx);
            }
            PaletteActionId::NewWorkspace => {
                self.open_new_workspace_editor(window, cx);
            }
            PaletteActionId::OpenWelcome => self.open_welcome_screen(window, cx),
            PaletteActionId::StartOnboarding => self.start_onboarding(window, cx),
            PaletteActionId::CheckForUpdates => self.open_updater_and_check(window, cx),
            PaletteActionId::OpenChangelog => self.open_changelog_modal(window, cx),
            PaletteActionId::Undo => {
                self.perform_undo(window, cx);
                self.focus_grid(window, cx);
            }
            PaletteActionId::Redo => {
                self.perform_redo(window, cx);
                self.focus_grid(window, cx);
            }
        }
    }

    /// Public row jump reused by Command Palette and Inventory Alert Widget:
    /// if the target row is hidden by active view filter, clear filter with a gentle info banner,
    /// expand all ancestors in tree mode, select, scroll into view, sync DetailCardPanel, and focus grid.
    pub fn jump_to_row(
        &mut self,
        row_id: RowId,
        hint_hidden_by_filter: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.jump_to_row_from_palette(row_id, hint_hidden_by_filter, window, cx);
    }

    /// Gate 1 (2A) row jump: if the target row is hidden by active view filter, clear filter
    /// with a gentle info banner, expand all ancestors in tree mode, select, scroll into view,
    /// sync DetailCardPanel, and return focus to the grid.
    fn jump_to_row_from_palette(
        &mut self,
        row_id: RowId,
        hint_hidden_by_filter: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let locale = current_locale(cx);
        let view_locked = self.is_active_view_locked();
        let mut cleared_filter = false;
        let mut blocked_by_lock = false;

        let vis_ix = self.table_state.update(cx, |table, cx| {
            let snap = &mut table.delegate_mut().snapshot;
            snap.row(row_id)?;

            let has_structured = snap
                .structured_filters
                .as_ref()
                .is_some_and(|fg| teabloom_core::count_active_filter_rules(&snap.schema, fg) > 0);
            let has_filter = !snap.filter_query.trim().is_empty()
                || snap.foreign_key_filter.is_some()
                || has_structured;
            let currently_visible = snap.display_index_of_row(row_id).is_some();

            if has_filter && (hint_hidden_by_filter || !currently_visible) {
                if view_locked {
                    // Try expanding ancestors/groups first; if the row is truly hidden by a filter,
                    // do not clear the locked view's filters.
                    if snap.is_grouped() && !currently_visible {
                        snap.expand_all();
                    } else if snap.is_tree_view() {
                        let ancestors = snap.ancestor_chain(row_id);
                        for anc_id in ancestors {
                            snap.set_expanded(anc_id, true);
                        }
                    }
                    let pos = snap.display_index_of_row(row_id);
                    table.refresh(cx);
                    if let Some(ix) = pos {
                        table.set_selected_row(ix, cx);
                        table.scroll_to_row(ix, cx);
                        return Some(ix);
                    }
                    blocked_by_lock = true;
                    return None;
                }
                snap.set_filter("");
                snap.set_structured_filters(None);
                snap.set_foreign_key_filter(None);
                cleared_filter = true;
            }

            if snap.is_grouped() && snap.display_index_of_row(row_id).is_none() {
                snap.expand_all();
            } else if snap.is_tree_view() {
                let ancestors = snap.ancestor_chain(row_id);
                for anc_id in ancestors {
                    snap.set_expanded(anc_id, true);
                }
            }

            // Re-check visibility in case a filter was still hiding it after ancestor expansion.
            let mut pos = snap.display_index_of_row(row_id);
            let still_filtered = !snap.filter_query.trim().is_empty()
                || snap.foreign_key_filter.is_some()
                || snap
                    .structured_filters
                    .as_ref()
                    .is_some_and(|fg| teabloom_core::count_active_filter_rules(&snap.schema, fg) > 0);
            if pos.is_none() && still_filtered {
                if view_locked {
                    table.refresh(cx);
                    blocked_by_lock = true;
                    return None;
                }
                snap.set_filter("");
                snap.set_structured_filters(None);
                snap.set_foreign_key_filter(None);
                cleared_filter = true;
                if snap.is_grouped() {
                    snap.expand_all();
                } else if snap.is_tree_view() {
                    let ancestors = snap.ancestor_chain(row_id);
                    for anc_id in ancestors {
                        snap.set_expanded(anc_id, true);
                    }
                }
                pos = snap.display_index_of_row(row_id);
            }

            table.refresh(cx);
            if let Some(ix) = pos {
                table.set_selected_row(ix, cx);
                table.scroll_to_row(ix, cx);
            }
            pos
        });

        if blocked_by_lock {
            self.banner = Some(BannerMessage {
                kind: BannerKind::Info,
                text: locale.banner_view_locked_jump_filter().to_string(),
            });
            cx.notify();
            return;
        }

        if cleared_filter {
            self.suppress_filter_sync = true;
            self.filter_input.update(cx, |inp, cx| {
                inp.set_value("", window, cx);
            });
            self.suppress_filter_sync = false;
            if let Some(view) = self.active_view_mut() {
                view.config.filter_query.clear();
                view.config.filters = None;
            }
            if self.filter_panel.is_some() {
                self.rebuild_filter_panel_inputs(window, cx);
            }
            self.schedule_active_view_save(window, cx);
            self.banner = Some(BannerMessage {
                kind: BannerKind::Info,
                text: locale.palette_cleared_filter_banner(row_id),
            });
        }

        if let Some(ix) = vis_ix {
            self.sync_selection_from_row_ix(Some(ix), cx);
        }
        self.focus_grid(window, cx);
    }

    pub(super) fn render_command_palette(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        let pal = self.command_palette.as_ref()?;
        let theme = cx.theme();
        let locale = current_locale(cx);
        let is_dark = theme.is_dark();

        let backdrop_bg = if is_dark {
            hsla(0.0, 0.0, 0.0, 0.55)
        } else {
            hsla(0.0, 0.0, 0.0, 0.28)
        };
        let card_bg = theme.background;
        let border_color = theme.border;
        let muted = theme.muted_foreground;
        let fg = theme.foreground;
        let mono_font = theme.mono_font_family.clone();
        let active_row_bg = theme.secondary;
        let hover_row_bg = theme.secondary.opacity(0.6);

        let is_empty_query = pal.query.trim().is_empty();
        let searching_rows = pal.searching_rows;
        let selected_index = pal.selected_index;
        let scroll_handle = pal.scroll_handle.clone();

        // Build grouped list children
        let mut list_children: Vec<gpui_kit::AnyElement> = Vec::new();
        let mut last_cat: Option<PaletteCategory> = None;

        for (idx, item) in pal.items.iter().enumerate() {
            if last_cat != Some(item.category) {
                last_cat = Some(item.category);
                let header_label = match item.category {
                    PaletteCategory::Workspaces => locale.palette_cat_workspaces(),
                    PaletteCategory::Actions => locale.palette_group_actions(),
                    PaletteCategory::Tables => locale.palette_group_tables(),
                    PaletteCategory::Views => locale.palette_group_views(),
                    PaletteCategory::Rows => locale.palette_group_rows(),
                };
                list_children.push(
                    div()
                        .w_full()
                        .flex_shrink_0()
                        .px_3()
                        .pt_2()
                        .pb_1()
                        .text_xs()
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(muted)
                        .child(header_label)
                        .into_any_element(),
                );
            }

            let is_selected = idx == selected_index;
            let is_disabled = item.is_disabled();
            let icon_name = palette_item_icon(&item.command, self, cx);
            let item_for_click = item.clone();

            let row_el = h_flex()
                .id(("palette-item", idx))
                .w_full()
                .flex_shrink_0()
                .px_3()
                .py(px(7.0))
                .gap_2()
                .items_center()
                .justify_between()
                .rounded(px(6.0))
                .when(is_selected, |el| el.bg(active_row_bg))
                .when(!is_selected && !is_disabled, |el| {
                    el.hover(move |s| s.bg(hover_row_bg))
                })
                .when(!is_disabled, |el| el.cursor_pointer())
                .when(is_disabled, |el| el.opacity(0.55))
                .on_hover(cx.listener(move |this, hovered: &bool, _window, cx| {
                    if *hovered
                        && let Some(p) = &mut this.command_palette
                        && p.selected_index != idx
                    {
                        p.selected_index = idx;
                        cx.notify();
                    }
                }))
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.execute_palette_item(item_for_click.clone(), window, cx);
                }))
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .items_center()
                        .gap_2()
                        .child(
                            Icon::new(icon_name)
                                .size(px(14.0))
                                .text_color(if is_selected && !is_disabled {
                                    theme.primary
                                } else {
                                    muted
                                }),
                        )
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap(px(1.0))
                                .child(
                                    div()
                                        .w_full()
                                        .text_sm()
                                        .text_color(if is_disabled { muted } else { fg })
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_ellipsis()
                                        .child(item.title.clone()),
                                )
                                .when_some(item.subtitle.clone(), |el, sub| {
                                    el.child(
                                        div()
                                            .w_full()
                                            .text_xs()
                                            .text_color(muted)
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .text_ellipsis()
                                            .child(sub),
                                    )
                                }),
                        ),
                )
                .child(
                    h_flex()
                        .flex_shrink_0()
                        .items_center()
                        .gap_1()
                        .when_some(item.badge.clone(), |el, badge| {
                            el.child(
                                div()
                                    .px(px(6.0))
                                    .py(px(1.0))
                                    .rounded(px(4.0))
                                    .bg(theme.secondary)
                                    .border_1()
                                    .border_color(border_color)
                                    .text_xs()
                                    .text_color(muted)
                                    .child(badge),
                            )
                        })
                        .when_some(item.shortcut, |el, sc| {
                            el.child(
                                div()
                                    .px(px(5.0))
                                    .py(px(1.0))
                                    .rounded(px(4.0))
                                    .border_1()
                                    .border_color(border_color)
                                    .text_xs()
                                    .font_family(mono_font.clone())
                                    .text_color(muted)
                                    .child(sc),
                            )
                        }),
                )
                .into_any_element();

            list_children.push(row_el);
        }

        let is_empty_results = list_children.is_empty();
        let footer_left: SharedString = if searching_rows {
            locale.palette_searching_rows().into()
        } else if is_empty_query {
            locale.palette_footer_hint_empty().into()
        } else {
            locale.palette_footer_nav_hint().into()
        };

        Some(
            div()
                .id("command-palette-backdrop")
                .key_context("TeabloomCommandPalette")
                .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                    this.handle_palette_key_down(event, window, cx);
                }))
                .on_action(cx.listener(|this, _: &ToggleCommandPalette, window, cx| {
                    this.close_command_palette(window, cx);
                }))
                .absolute()
                .inset_0()
                .flex()
                .justify_center()
                .items_start()
                .pt(px(72.0))
                .px_4()
                .bg(backdrop_bg)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| {
                        cx.stop_propagation();
                        this.close_command_palette(window, cx);
                    }),
                )
                .child(
                    v_flex()
                        .id("command-palette-card")
                        .w(px(620.0))
                        .max_w_full()
                        .max_h(px(480.0))
                        .rounded(px(10.0))
                        .border_1()
                        .border_color(border_color)
                        .bg(card_bg)
                        .shadow_lg()
                        .overflow_hidden()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        // Search bar header
                        .child(
                            h_flex()
                                .w_full()
                                .px_3()
                                .py_2()
                                .gap_2()
                                .items_center()
                                .border_b_1()
                                .border_color(border_color)
                                .child(
                                    Icon::new(IconName::Search)
                                        .size(px(15.0))
                                        .text_color(muted),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .child(
                                            Input::new(&pal.input)
                                                .small()
                                                .appearance(false)
                                                .cleanable(true),
                                        ),
                                )
                                .when(searching_rows, |el| {
                                    el.child(Spinner::new().xsmall().color(theme.primary))
                                })
                                .child(
                                    div()
                                        .px(px(5.0))
                                        .py(px(1.0))
                                        .rounded(px(4.0))
                                        .border_1()
                                        .border_color(border_color)
                                        .text_xs()
                                        .font_family(mono_font.clone())
                                        .text_color(muted)
                                        .child("Esc"),
                                ),
                        )
                        // Scrollable results body
                        .child(
                            v_flex()
                                .id("command-palette-results")
                                .w_full()
                                .flex_1()
                                .min_h(px(120.0))
                                .max_h(px(360.0))
                                .overflow_y_scroll()
                                .track_scroll(&scroll_handle)
                                .px_2()
                                .py_1()
                                .gap(px(1.0))
                                .when(is_empty_results && !searching_rows, |el| {
                                    el.child(
                                        v_flex()
                                            .w_full()
                                            .py_8()
                                            .gap_1()
                                            .items_center()
                                            .justify_center()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                    .text_color(fg)
                                                    .child(locale.palette_empty_title()),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(muted)
                                                    .child(locale.palette_empty_hint()),
                                            ),
                                    )
                                })
                                .when(!is_empty_results, |el| el.children(list_children)),
                        )
                        // Footer hint bar
                        .child(
                            h_flex()
                                .w_full()
                                .px_3()
                                .py(px(6.0))
                                .items_center()
                                .justify_between()
                                .border_t_1()
                                .border_color(border_color)
                                .bg(theme.sidebar)
                                .text_xs()
                                .text_color(muted)
                                .child(div().min_w_0().truncate().child(footer_left))
                                .when(is_empty_query && !searching_rows, |el| {
                                    el.child(
                                        div()
                                            .flex_shrink_0()
                                            .ml_2()
                                            .child(locale.palette_footer_nav_hint()),
                                    )
                                }),
                        ),
                ),
        )
    }
}

fn palette_item_icon(cmd: &PaletteCommand, ws: &WorkspaceView, _cx: &App) -> IconName {
    match cmd {
        PaletteCommand::Action(id) => match id {
            PaletteActionId::NewTable => IconName::Plus,
            PaletteActionId::NewView => IconName::Plus,
            PaletteActionId::DuplicateView => IconName::Copy,
            PaletteActionId::ImportData => IconName::FileUp,
            PaletteActionId::ExportData => IconName::FileDown,
            PaletteActionId::RefreshTable => IconName::RefreshCw,
            PaletteActionId::ToggleDarkMode
            | PaletteActionId::ThemeSystem
            | PaletteActionId::ThemeLight
            | PaletteActionId::ThemeDark => IconName::Moon,
            PaletteActionId::LocaleEn
            | PaletteActionId::LocaleZhCn
            | PaletteActionId::LocaleSystem => IconName::Languages,
            PaletteActionId::ExpandAllRows => IconName::UnfoldVertical,
            PaletteActionId::CollapseAllRows => IconName::FoldVertical,
            PaletteActionId::ToggleLeftSidebar => IconName::PanelLeft,
            PaletteActionId::ToggleRightDock => IconName::PanelRight,
            PaletteActionId::ToggleChartPanel => IconName::ChartColumn,
            PaletteActionId::ToggleNotesPanel => IconName::NotebookPen,
            PaletteActionId::ToggleInventoryAlertPanel => IconName::TriangleAlert,
            PaletteActionId::ToggleRowNumbers => IconName::Hash,
            PaletteActionId::ToggleFreezeFirstColumn => IconName::PanelLeft,
            PaletteActionId::ToggleLockView => {
                if ws.is_active_view_locked() {
                    IconName::LockOpen
                } else {
                    IconName::Lock
                }
            }
            PaletteActionId::FocusFilter => IconName::Search,
            PaletteActionId::OpenSettings => IconName::Settings,
            PaletteActionId::ManageWorkspaces => IconName::Database,
            PaletteActionId::NewWorkspace => IconName::Plus,
            PaletteActionId::OpenWelcome => IconName::Leaf,
            PaletteActionId::StartOnboarding => IconName::ListChecks,
            PaletteActionId::CheckForUpdates => IconName::Download,
            PaletteActionId::OpenChangelog => IconName::FileText,
            PaletteActionId::Undo => IconName::Undo2,
            PaletteActionId::Redo => IconName::Redo2,
        },
        PaletteCommand::SwitchWorkspace { .. } => IconName::Database,
        PaletteCommand::SwitchTable { .. } => IconName::Table2,
        PaletteCommand::SwitchView { view_id } => {
            let is_tree = ws
                .views_for_active_table()
                .iter()
                .find(|v| v.id == *view_id)
                .is_some_and(|v| v.view_type == ViewType::TreeGrid);
            if is_tree {
                IconName::ListTree
            } else {
                IconName::Table2
            }
        }
        PaletteCommand::JumpToRow { .. } => IconName::CornerDownRight,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_item(category: PaletteCategory, idx: usize) -> PaletteItem {
        let command = match category {
            PaletteCategory::Workspaces => PaletteCommand::SwitchWorkspace {
                workspace_id: "default".to_string(),
            },
            PaletteCategory::Actions => PaletteCommand::Action(PaletteActionId::RefreshTable),
            PaletteCategory::Tables => PaletteCommand::SwitchTable {
                table_name: format!("t_{idx}"),
            },
            PaletteCategory::Views => PaletteCommand::SwitchView {
                view_id: idx as i64,
            },
            PaletteCategory::Rows => PaletteCommand::JumpToRow {
                row_id: idx as i64,
                is_hidden_by_filter: false,
            },
        };
        PaletteItem {
            category,
            title: format!("Item {idx}"),
            subtitle: None,
            badge: None,
            shortcut: None,
            command,
            disabled_reason: None,
            score: 100,
        }
    }

    #[test]
    fn child_index_for_item_accounts_for_category_headers_and_bounds() {
        // Empty list returns 0.
        assert_eq!(child_index_for_item(&[], 0), 0);

        // Single category: [Header(Actions)=0, item0=1, item1=2, item2=3]
        let single = vec![
            dummy_item(PaletteCategory::Actions, 0),
            dummy_item(PaletteCategory::Actions, 1),
            dummy_item(PaletteCategory::Actions, 2),
        ];
        assert_eq!(child_index_for_item(&single, 0), 1);
        assert_eq!(child_index_for_item(&single, 1), 2);
        assert_eq!(child_index_for_item(&single, 2), 3);
        assert_eq!(child_index_for_item(&single, 3), 0);

        // Multi-category:
        // 0: Header(Actions)
        // 1: item 0 (Actions)
        // 2: item 1 (Actions)
        // 3: Header(Tables)
        // 4: item 2 (Tables)
        // 5: Header(Views)
        // 6: item 3 (Views)
        // 7: Header(Rows)
        // 8: item 4 (Rows)
        // 9: item 5 (Rows)
        let grouped = vec![
            dummy_item(PaletteCategory::Actions, 0),
            dummy_item(PaletteCategory::Actions, 1),
            dummy_item(PaletteCategory::Tables, 2),
            dummy_item(PaletteCategory::Views, 3),
            dummy_item(PaletteCategory::Rows, 4),
            dummy_item(PaletteCategory::Rows, 5),
        ];
        assert_eq!(child_index_for_item(&grouped, 0), 1);
        assert_eq!(child_index_for_item(&grouped, 1), 2);
        assert_eq!(child_index_for_item(&grouped, 2), 4);
        assert_eq!(child_index_for_item(&grouped, 3), 6);
        assert_eq!(child_index_for_item(&grouped, 4), 8);
        assert_eq!(child_index_for_item(&grouped, 5), 9);
        assert_eq!(child_index_for_item(&grouped, 6), 0);
    }
}
