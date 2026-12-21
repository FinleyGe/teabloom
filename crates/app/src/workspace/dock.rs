use std::time::Duration;

use gpui_kit::component::{
    Placement,
    dock::{
        DockArea, DockAreaState, DockLayout, DockPlacement, InsertTarget, NodeId, PaneNode,
        PaneRef, PanelId,
    },
};
use gpui_kit::{App, Context, Focusable, Window, px};

use crate::i18n::current_locale;
use crate::panels::{
    ChartWidgetFactory, ChartWidgetPanel, DetailCardPanel, DetailCardWidgetFactory,
    InventoryAlertPanel, InventoryAlertWidgetFactory, MarkdownNotesPanel,
    MarkdownNotesWidgetFactory, PANEL_CHART_WIDGET, PANEL_DETAIL_CARD, PANEL_INVENTORY_ALERT,
    PANEL_MARKDOWN_NOTES, PANEL_SUMMARY_BAR, PANEL_TREE_GRID, SummaryBarPanel,
    SummaryBarWidgetFactory, TreeGridWidgetFactory,
};
use crate::widgets::WidgetFactory;

use super::*;

impl WorkspaceView {
    pub(super) fn install_default_layout(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let host = self.widget_host_context(cx);
        let prev_suppress = self.suppress_layout_save;
        self.suppress_layout_save = true;

        let grid_panel = TreeGridWidgetFactory.create_panel(
            PANEL_TREE_GRID.to_string(),
            serde_json::Value::Null,
            host.clone(),
            window,
            cx,
        );
        let detail_panel = DetailCardWidgetFactory.create_panel(
            PANEL_DETAIL_CARD.to_string(),
            serde_json::Value::Null,
            host.clone(),
            window,
            cx,
        );
        let summary_panel = SummaryBarWidgetFactory.create_panel(
            PANEL_SUMMARY_BAR.to_string(),
            serde_json::Value::Null,
            host,
            window,
            cx,
        );

        let center_layout = DockLayout::tabs().panel_view(grid_panel, cx);
        let right_layout = DockLayout::v_split()
            .child(DockLayout::tabs().panel_view(detail_panel, cx), None)
            .child(
                DockLayout::tabs().panel_view(summary_panel, cx),
                Some(px(DEFAULT_SUMMARY_HEIGHT)),
            );

        self.dock_area.update(cx, |area, cx| {
            area.set_version(Some(DOCK_LAYOUT_VERSION), cx);
            area.set_center(center_layout, window, cx);
            area.set_dock(DockPlacement::Right, right_layout, window, cx);
            area.set_dock_size(
                DockPlacement::Right,
                px(DEFAULT_RIGHT_DOCK_WIDTH),
                window,
                cx,
            );
            if !area.is_dock_open(DockPlacement::Right) {
                area.toggle_dock(DockPlacement::Right, window, cx);
            }
        });
        self.last_right_dock_width = px(DEFAULT_RIGHT_DOCK_WIDTH);

        self.suppress_layout_save = prev_suppress;
    }

    pub fn reset_dock_layout(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sidebar_open = true;
        self.install_default_layout(window, cx);
        if !self.suppress_layout_save {
            self.schedule_layout_save(window, cx);
        }
        let msg = current_locale(cx).banner_layout_restored().to_string();
        if let Some(settings) = &mut self.settings_page {
            settings.notice = Some(msg);
        } else {
            self.banner = Some(BannerMessage {
                kind: BannerKind::Info,
                text: msg,
            });
        }
        cx.notify();
    }

    pub(super) fn restore_saved_layout(
        &mut self,
        layout_json: serde_json::Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let parsed: Result<DockAreaState, _> = serde_json::from_value(layout_json);
        let Ok(mut state) = parsed else {
            tracing::warn!("Saved DockAreaState JSON could not be parsed; keeping default layout");
            return;
        };

        // Gracefully skip any persisted `shell:*` plugin panels that are disabled or uninstalled.
        let allowed_shell_panels = self.plugin_host.read(cx).enabled_panel_names();
        if crate::plugins::prune_unknown_shell_panels(&mut state, &allowed_shell_panels) {
            tracing::info!("Pruned missing or disabled gpui-shell plugin panels from saved dock layout");
        }

        if state.version != Some(DOCK_LAYOUT_VERSION) {
            tracing::info!(
                "Migrating saved dock layout from version {:?} to v{DOCK_LAYOUT_VERSION}",
                state.version
            );
            self.install_default_layout(window, cx);
            if self.suppress_layout_save || self.is_read_only() {
                self.layout_needs_save = true;
            } else {
                self.schedule_layout_save(window, cx);
            }
            return;
        }

        let prev_suppress = self.suppress_layout_save;
        self.suppress_layout_save = true;
        let load_res = self.dock_area.update(cx, |area, cx| {
            let res = area.load(state, window, cx);
            if res.is_ok()
                && area.has_dock(DockPlacement::Right)
                && area.is_empty(DockPlacement::Right, cx)
            {
                area.remove_dock(DockPlacement::Right, window, cx);
            }
            res
        });
        if let Err(err) = load_res {
            tracing::warn!("DockArea::load failed ({err}); falling back to default layout");
            self.install_default_layout(window, cx);
        } else if let Some(size) = self
            .dock_area
            .read(cx)
            .dock_size(DockPlacement::Right)
            .filter(|s| *s > px(100.0))
        {
            self.last_right_dock_width = size;
        }
        self.suppress_layout_save = prev_suppress;
    }

    pub(super) fn focus_grid(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.table_state.read(cx).focus_handle(cx).focus(window, cx);
    }

    pub(super) fn toggle_left_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sidebar_open = !self.sidebar_open;
        if !self.sidebar_open && window.focused(cx).is_none() {
            self.focus_grid(window, cx);
        }
        cx.notify();
    }

    pub(super) fn is_panel_visible(&self, panel_name: &str, cx: &App) -> bool {
        find_panel_by_name(self.dock_area.read(cx), panel_name, cx)
            .is_some_and(|loc| loc.is_visible)
    }

    pub(super) fn is_right_dock_open(&self, cx: &App) -> bool {
        let area = self.dock_area.read(cx);
        area.is_dock_open(DockPlacement::Right) && !area.is_empty(DockPlacement::Right, cx)
    }

    pub(super) fn toggle_right_dock(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let right_empty = self.dock_area.read(cx).is_empty(DockPlacement::Right, cx);
        if right_empty {
            let (detail_loc, summary_loc) = {
                let area = self.dock_area.read(cx);
                (
                    find_panel_by_name(area, PANEL_DETAIL_CARD, cx),
                    find_panel_by_name(area, PANEL_SUMMARY_BAR, cx),
                )
            };
            let host = self.widget_host_context(cx);
            let layout = match (detail_loc.is_some(), summary_loc.is_some()) {
                (false, false) => {
                    let detail = DetailCardWidgetFactory.create_panel(
                        PANEL_DETAIL_CARD.to_string(),
                        serde_json::Value::Null,
                        host.clone(),
                        window,
                        cx,
                    );
                    let summary = SummaryBarWidgetFactory.create_panel(
                        PANEL_SUMMARY_BAR.to_string(),
                        serde_json::Value::Null,
                        host,
                        window,
                        cx,
                    );
                    DockLayout::v_split()
                        .child(DockLayout::tabs().panel_view(detail, cx), None)
                        .child(
                            DockLayout::tabs().panel_view(summary, cx),
                            Some(px(DEFAULT_SUMMARY_HEIGHT)),
                        )
                }
                (false, true) => {
                    let detail = DetailCardWidgetFactory.create_panel(
                        PANEL_DETAIL_CARD.to_string(),
                        serde_json::Value::Null,
                        host,
                        window,
                        cx,
                    );
                    DockLayout::tabs().panel_view(detail, cx)
                }
                (true, false) => {
                    let summary = SummaryBarWidgetFactory.create_panel(
                        PANEL_SUMMARY_BAR.to_string(),
                        serde_json::Value::Null,
                        host,
                        window,
                        cx,
                    );
                    DockLayout::tabs().panel_view(summary, cx)
                }
                (true, true) => {
                    // Both panels were dragged out of the right dock (e.g. into Center);
                    // re-dock them into the right dock cleanly.
                    self.dock_area.update(cx, |area, cx| {
                        if let Some(loc) = detail_loc
                            && let Some(view) = area.panel(loc.panel_id).map(|p| p.view())
                            && let Ok(entity) = view.downcast::<DetailCardPanel>()
                        {
                            area.remove_panel(entity, window, cx);
                        }
                        if let Some(loc) = summary_loc
                            && let Some(view) = area.panel(loc.panel_id).map(|p| p.view())
                            && let Ok(entity) = view.downcast::<SummaryBarPanel>()
                        {
                            area.remove_panel(entity, window, cx);
                        }
                    });
                    let detail = DetailCardWidgetFactory.create_panel(
                        PANEL_DETAIL_CARD.to_string(),
                        serde_json::Value::Null,
                        host.clone(),
                        window,
                        cx,
                    );
                    let summary = SummaryBarWidgetFactory.create_panel(
                        PANEL_SUMMARY_BAR.to_string(),
                        serde_json::Value::Null,
                        host,
                        window,
                        cx,
                    );
                    DockLayout::v_split()
                        .child(DockLayout::tabs().panel_view(detail, cx), None)
                        .child(
                            DockLayout::tabs().panel_view(summary, cx),
                            Some(px(DEFAULT_SUMMARY_HEIGHT)),
                        )
                }
            };

            let width = self.last_right_dock_width;
            self.dock_area.update(cx, |area, cx| {
                area.set_dock(DockPlacement::Right, layout, window, cx);
                area.set_dock_size(DockPlacement::Right, width, window, cx);
                if !area.is_dock_open(DockPlacement::Right) {
                    area.toggle_dock(DockPlacement::Right, window, cx);
                }
            });
            cx.notify();
            return;
        }

        let (was_open, right_had_focus) = {
            let area = self.dock_area.read(cx);
            (
                area.is_dock_open(DockPlacement::Right),
                right_dock_contains_focus(area, window, cx),
            )
        };
        self.dock_area.update(cx, |area, cx| {
            area.toggle_dock(DockPlacement::Right, window, cx);
        });
        if was_open && (right_had_focus || window.focused(cx).is_none()) {
            self.focus_grid(window, cx);
        }
        cx.notify();
    }

    /// Ensure the right-hand `DetailCardPanel` is open and selected without
    /// closing it if it is already visible.
    pub fn open_detail_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(loc) = find_panel_by_name(self.dock_area.read(cx), PANEL_DETAIL_CARD, cx) {
            if !loc.is_visible {
                self.dock_area.update(cx, |area, cx| {
                    if loc.placement != DockPlacement::Center && !area.is_dock_open(loc.placement) {
                        area.toggle_dock(loc.placement, window, cx);
                    }
                    area.select_panel(loc.panel_id, window, cx);
                });
                cx.notify();
            }
            return;
        }
        self.toggle_right_panel(PANEL_DETAIL_CARD, window, cx);
    }

    pub(super) fn toggle_right_panel(
        &mut self,
        panel_name: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let existing = find_panel_by_name(self.dock_area.read(cx), panel_name, cx);
        if let Some(loc) = existing {
            if loc.is_visible {
                let had_focus = self
                    .dock_area
                    .read(cx)
                    .panel(loc.panel_id)
                    .is_some_and(|v| v.focus_handle(cx).contains_focused(window, cx));
                self.dock_area.update(cx, |area, cx| {
                    let view = area.panel(loc.panel_id).map(|p| p.view());
                    if let Some(view) = view {
                        match panel_name {
                            PANEL_DETAIL_CARD => {
                                if let Ok(entity) = view.downcast::<DetailCardPanel>() {
                                    area.remove_panel(entity, window, cx);
                                }
                            }
                            PANEL_SUMMARY_BAR => {
                                if let Ok(entity) = view.downcast::<SummaryBarPanel>() {
                                    area.remove_panel(entity, window, cx);
                                }
                            }
                            PANEL_CHART_WIDGET => {
                                if let Ok(entity) = view.downcast::<ChartWidgetPanel>() {
                                    area.remove_panel(entity, window, cx);
                                }
                            }
                            PANEL_MARKDOWN_NOTES => {
                                if let Ok(entity) = view.downcast::<MarkdownNotesPanel>() {
                                    area.remove_panel(entity, window, cx);
                                }
                            }
                            PANEL_INVENTORY_ALERT => {
                                if let Ok(entity) = view.downcast::<InventoryAlertPanel>() {
                                    area.remove_panel(entity, window, cx);
                                }
                            }
                            _ => {}
                        }
                    }
                    if area.has_dock(DockPlacement::Right)
                        && area.is_empty(DockPlacement::Right, cx)
                    {
                        area.remove_dock(DockPlacement::Right, window, cx);
                    }
                });
                if had_focus || window.focused(cx).is_none() {
                    self.focus_grid(window, cx);
                }
            } else {
                self.dock_area.update(cx, |area, cx| {
                    if loc.placement != DockPlacement::Center && !area.is_dock_open(loc.placement) {
                        area.toggle_dock(loc.placement, window, cx);
                    }
                    area.select_panel(loc.panel_id, window, cx);
                });
            }
            cx.notify();
            return;
        }

        // Panel was previously closed — recreate and dock it on the right.
        let host = self.widget_host_context(cx);
        let is_opt_in_widget = matches!(
            panel_name,
            PANEL_CHART_WIDGET | PANEL_MARKDOWN_NOTES | PANEL_INVENTORY_ALERT
        );
        let new_panel = match panel_name {
            PANEL_DETAIL_CARD => DetailCardWidgetFactory.create_panel(
                PANEL_DETAIL_CARD.to_string(),
                serde_json::Value::Null,
                host,
                window,
                cx,
            ),
            PANEL_SUMMARY_BAR => SummaryBarWidgetFactory.create_panel(
                PANEL_SUMMARY_BAR.to_string(),
                serde_json::Value::Null,
                host,
                window,
                cx,
            ),
            PANEL_CHART_WIDGET => ChartWidgetFactory.create_panel(
                PANEL_CHART_WIDGET.to_string(),
                serde_json::Value::Null,
                host,
                window,
                cx,
            ),
            PANEL_MARKDOWN_NOTES => MarkdownNotesWidgetFactory.create_panel(
                PANEL_MARKDOWN_NOTES.to_string(),
                serde_json::Value::Null,
                host,
                window,
                cx,
            ),
            PANEL_INVENTORY_ALERT => InventoryAlertWidgetFactory.create_panel(
                PANEL_INVENTORY_ALERT.to_string(),
                serde_json::Value::Null,
                host,
                window,
                cx,
            ),
            _ => return,
        };
        let new_panel_id = new_panel.panel_id(cx);
        let width = self.last_right_dock_width;

        self.dock_area.update(cx, |area, cx| {
            if area.is_empty(DockPlacement::Right, cx) {
                area.set_dock(
                    DockPlacement::Right,
                    DockLayout::tabs().panel_view(new_panel, cx),
                    window,
                    cx,
                );
                area.set_dock_size(DockPlacement::Right, width, window, cx);
                if !area.is_dock_open(DockPlacement::Right) {
                    area.toggle_dock(DockPlacement::Right, window, cx);
                }
            } else {
                let anchor_node = first_tabs_node_in(area, DockPlacement::Right);
                area.add_panel_view(new_panel, DockPlacement::Right, None, window, cx);
                if !is_opt_in_widget
                    && let Some(target_node) = anchor_node
                {
                    let (placement, size) = if panel_name == PANEL_DETAIL_CARD {
                        (Placement::Top, None)
                    } else {
                        (Placement::Bottom, Some(px(DEFAULT_SUMMARY_HEIGHT)))
                    };
                    area.move_panel(
                        new_panel_id,
                        InsertTarget::Split {
                            node: target_node,
                            placement,
                            size,
                        },
                        window,
                        cx,
                    );
                } else {
                    area.select_panel(new_panel_id, window, cx);
                }
                if !area.is_dock_open(DockPlacement::Right) {
                    area.toggle_dock(DockPlacement::Right, window, cx);
                }
            }
        });
        cx.notify();
    }

    pub fn widgets_config(&self) -> &WorkspaceWidgetsConfig {
        &self.widgets_config
    }

    pub fn widgets_save_status(&self) -> WidgetsSaveStatus {
        self.widgets_save_status
    }

    pub fn update_chart_config(
        &mut self,
        table: String,
        cfg: ChartWidgetConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if table.is_empty() {
            return;
        }
        self.widgets_config.charts.insert(table, cfg);
        self.schedule_widgets_config_save(window, cx);
        cx.notify();
    }

    pub fn update_notes_config(
        &mut self,
        f: impl FnOnce(&mut NotesWidgetConfig),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        f(&mut self.widgets_config.notes);
        self.schedule_widgets_config_save(window, cx);
        cx.notify();
    }

    pub fn update_inventory_alert_config(
        &mut self,
        table: String,
        cfg: InventoryAlertConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if table.is_empty() {
            return;
        }
        self.widgets_config.inventory_alerts.insert(table, cfg);
        self.schedule_widgets_config_save(window, cx);
        cx.notify();
    }

    pub(super) fn schedule_widgets_config_save(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_read_only() {
            self.widgets_save_status = WidgetsSaveStatus::ReadOnly;
            return;
        }
        self.widgets_save_seq = self.widgets_save_seq.wrapping_add(1);
        let seq = self.widgets_save_seq;
        self.widgets_save_status = WidgetsSaveStatus::Saving;

        let task = cx.spawn_in(window, async move |weak, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(LAYOUT_SAVE_DEBOUNCE_MS))
                .await;
            let _ = weak.update(cx, |this, cx| {
                if this.widgets_save_seq != seq || this.is_read_only() {
                    return;
                }
                let Ok(json) = serde_json::to_value(&this.widgets_config) else {
                    return;
                };
                match &this.db {
                    DbBackend::Ready { core, .. } => {
                        let core = core.clone();
                        let rx = this.tokio.spawn(async move {
                            core.save_page_layout(WORKSPACE_WIDGETS_LAYOUT_NAME, &json)
                                .await
                        });
                        cx.spawn(async move |weak2, cx| {
                            let res = rx.await;
                            let _ = weak2.update(cx, |this2, cx| {
                                if this2.widgets_save_seq != seq {
                                    return;
                                }
                                match res {
                                    Ok(Ok(_)) => {
                                        this2.widgets_save_status = WidgetsSaveStatus::Saved;
                                    }
                                    Ok(Err(err)) => {
                                        tracing::warn!("Failed to persist widget config: {err}");
                                        this2.widgets_save_status = WidgetsSaveStatus::Idle;
                                    }
                                    Err(_) => {
                                        this2.widgets_save_status = WidgetsSaveStatus::Idle;
                                    }
                                }
                                cx.notify();
                            });
                        })
                        .detach();
                    }
                    DbBackend::Connecting { .. } => {
                        this.widgets_save_status = WidgetsSaveStatus::ReadOnly;
                    }
                }
            });
        });

        self._widgets_save_task = Some(task);
    }

    pub(super) fn schedule_layout_save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_read_only() {
            return;
        }
        self.layout_save_seq = self.layout_save_seq.wrapping_add(1);
        let seq = self.layout_save_seq;

        let task = cx.spawn_in(window, async move |weak, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(LAYOUT_SAVE_DEBOUNCE_MS))
                .await;
            let _ = weak.update(cx, |this, cx| {
                if this.layout_save_seq != seq || this.suppress_layout_save || this.is_read_only() {
                    return;
                }
                let state = this.dock_area.read(cx).dump(cx);
                let Ok(json) = serde_json::to_value(&state) else {
                    return;
                };
                match &this.db {
                    DbBackend::Ready {
                        core, cache_key, ..
                    } => {
                        let core = core.clone();
                        if cache_key.is_some() {
                            this.cached_layout = Some(json.clone());
                            this.schedule_disk_flush(None, true, cx);
                        }
                        this.tokio.spawn_detached(async move {
                            if let Err(err) =
                                core.save_page_layout(DEFAULT_LAYOUT_NAME, &json).await
                            {
                                tracing::warn!("Failed to persist dock layout: {err}");
                            }
                        });
                    }
                    DbBackend::Connecting { .. } => {}
                }
            });
        });

        self._layout_save_task = Some(task);
    }
}

pub(super) struct PanelLocation {
    pub(super) placement: DockPlacement,
    pub(super) panel_id: PanelId,
    pub(super) is_visible: bool,
}

pub(super) fn find_panel_by_name(
    area: &DockArea,
    target_name: &str,
    cx: &App,
) -> Option<PanelLocation> {
    for placement in [
        DockPlacement::Right,
        DockPlacement::Center,
        DockPlacement::Left,
        DockPlacement::Bottom,
    ] {
        let Some(tree) = area.layout(placement) else {
            continue;
        };
        let region_open = placement == DockPlacement::Center || area.is_dock_open(placement);
        let mut found: Option<PanelLocation> = None;
        tree.root().walk(&mut |node: &PaneNode| {
            if found.is_some() {
                return;
            }
            if let PaneRef::Tabs { panels, active_ix } = node.kind() {
                for (ix, &panel_id) in panels.iter().enumerate() {
                    if area
                        .panel(panel_id)
                        .is_some_and(|view| view.panel_name(cx) == target_name)
                    {
                        found = Some(PanelLocation {
                            placement,
                            panel_id,
                            is_visible: region_open && ix == active_ix,
                        });
                        return;
                    }
                }
            }
        });
        if found.is_some() {
            return found;
        }
    }
    None
}

pub(super) fn first_tabs_node_in(area: &DockArea, placement: DockPlacement) -> Option<NodeId> {
    let tree = area.layout(placement)?;
    let mut found = None;
    tree.root().walk(&mut |node: &PaneNode| {
        if found.is_none() && matches!(node.kind(), PaneRef::Tabs { .. }) {
            found = Some(node.id());
        }
    });
    found
}

pub(super) fn right_dock_contains_focus(area: &DockArea, window: &Window, cx: &App) -> bool {
    let Some(tree) = area.layout(DockPlacement::Right) else {
        return false;
    };
    let mut focused = false;
    tree.root().walk(&mut |node: &PaneNode| {
        if focused {
            return;
        }
        if let PaneRef::Tabs { panels, .. } = node.kind() {
            for &panel_id in panels {
                if area
                    .panel(panel_id)
                    .is_some_and(|view| view.focus_handle(cx).contains_focused(window, cx))
                {
                    focused = true;
                    return;
                }
            }
        }
    });
    focused
}

#[cfg(test)]
mod tests {
    use gpui_kit::TestAppContext;
    use teabloom_core::NotesScope;

    use super::*;
    use crate::i18n::I18n;
    use crate::panels::register_builtin_panels;
    use crate::runtime::TokioBridge;

    #[gpui_kit::test]
    fn toggle_all_right_panels_inside_workspace_update_without_reentrant_panic(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            gpui_shell::init(cx);
            cx.set_global(I18n::from_config(None));
            register_builtin_panels(cx);
        });

        let tokio = TokioBridge::new();
        let window_handle = cx.add_window(move |window, cx| WorkspaceView::new(tokio, window, cx));

        window_handle
            .update(cx, |ws, window, cx| {
                // Persist a non-default notes scope so we also verify lazy sync after open.
                ws.widgets_config.notes.last_scope = NotesScope::Workspace;

                // Close panels that are already open in the default layout so that toggling
                // them back on actually constructs fresh panel instances via `WidgetFactory::create_panel`
                // while `&mut WorkspaceView` is actively borrowed.
                for pre_open in [PANEL_DETAIL_CARD, PANEL_SUMMARY_BAR] {
                    if ws.is_panel_visible(pre_open, cx) {
                        ws.toggle_right_panel(pre_open, window, cx);
                    }
                    assert!(
                        !ws.is_panel_visible(pre_open, cx),
                        "{pre_open} should be closed before fresh construction test"
                    );
                }

                // Open every built-in right-side panel synchronously inside `&mut WorkspaceView`.
                // Previously `MarkdownNotesPanel::new` called `ws.read(cx)` here and panicked
                // with a GPUI reentrant entity borrow error.
                let all_right_panels = [
                    PANEL_MARKDOWN_NOTES,
                    PANEL_CHART_WIDGET,
                    PANEL_INVENTORY_ALERT,
                    PANEL_DETAIL_CARD,
                    PANEL_SUMMARY_BAR,
                ];
                for panel_name in all_right_panels {
                    ws.toggle_right_panel(panel_name, window, cx);
                    assert!(
                        ws.is_panel_visible(panel_name, cx),
                        "{panel_name} should be visible after toggle_right_panel"
                    );
                }

                // Select Markdown Notes (it was moved to a background tab by later panels),
                // then close it and reopen a fresh instance inside `&mut WorkspaceView`.
                ws.toggle_right_panel(PANEL_MARKDOWN_NOTES, window, cx);
                assert!(ws.is_panel_visible(PANEL_MARKDOWN_NOTES, cx));
                ws.toggle_right_panel(PANEL_MARKDOWN_NOTES, window, cx);
                assert!(!ws.is_panel_visible(PANEL_MARKDOWN_NOTES, cx));
                ws.toggle_right_panel(PANEL_MARKDOWN_NOTES, window, cx);
                assert!(ws.is_panel_visible(PANEL_MARKDOWN_NOTES, cx));
            })
            .expect("toggling all right panels inside WorkspaceView update must not panic");

        cx.run_until_parked();

        // Render the window outside `&mut WorkspaceView` and confirm `MarkdownNotesPanel`
        // lazily restored `NotesScope::Workspace`.
        let notes_panel = window_handle
            .read_with(cx, |ws, cx| {
                let loc = find_panel_by_name(ws.dock_area.read(cx), PANEL_MARKDOWN_NOTES, cx)
                    .expect("MarkdownNotesPanel should exist in dock_area");
                ws.dock_area
                    .read(cx)
                    .panel(loc.panel_id)
                    .expect("panel view should exist")
                    .view()
                    .downcast::<MarkdownNotesPanel>()
                    .expect("panel should downcast to MarkdownNotesPanel")
            })
            .expect("reading dock_area should succeed");

        cx.update_window(window_handle.into(), |_, window, cx| {
            gpui_kit::test::TestWindowExt::render_frame(window, cx);
        })
        .expect("render_frame should succeed");

        cx.read(|cx| {
            assert_eq!(
                notes_panel.read(cx).scope(),
                NotesScope::Workspace,
                "MarkdownNotesPanel should lazily sync last_scope on first render"
            );
        });
    }

    #[gpui_kit::test]
    fn markdown_notes_palette_open_scope_edit_preview_and_reopen_lifecycle(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            gpui_shell::init(cx);
            cx.set_global(I18n::from_config(None));
            register_builtin_panels(cx);
        });

        let tokio = TokioBridge::new();
        let window_handle = cx.add_window(move |window, cx| WorkspaceView::new(tokio, window, cx));

        // Open Markdown Notes via the Command Palette (`Cmd/Ctrl+K`) action path.
        window_handle
            .update(cx, |ws, window, cx| {
                ws.run_palette_action(
                    crate::command_palette::PaletteActionId::ToggleNotesPanel,
                    window,
                    cx,
                );
                assert!(ws.is_panel_visible(PANEL_MARKDOWN_NOTES, cx));
            })
            .expect("opening Markdown Notes from command palette must not panic");

        cx.run_until_parked();
        cx.update_window(window_handle.into(), |_, window, cx| {
            gpui_kit::test::TestWindowExt::render_frame(window, cx);
        })
        .expect("initial render after palette open should succeed");

        let notes_panel = window_handle
            .read_with(cx, |ws, cx| {
                let loc = find_panel_by_name(ws.dock_area.read(cx), PANEL_MARKDOWN_NOTES, cx)
                    .expect("MarkdownNotesPanel should exist");
                ws.dock_area
                    .read(cx)
                    .panel(loc.panel_id)
                    .expect("panel view should exist")
                    .view()
                    .downcast::<MarkdownNotesPanel>()
                    .expect("panel should downcast to MarkdownNotesPanel")
            })
            .expect("panel lookup should succeed");

        // Switch scope Table -> Workspace -> Table, edit markdown via the Textarea entity
        // (matching real user input outside `MarkdownNotesPanel::update`), switch to Preview, and render.
        let editor = cx.read(|cx| notes_panel.read(cx).editor_for_test());
        cx.update_window(window_handle.into(), |_, window, cx| {
            notes_panel.update(cx, |panel, cx| {
                panel.set_scope_for_test(NotesScope::Workspace, window, cx);
                panel.set_preview_mode_for_test(false, cx);
            });
            editor.update(cx, |s, cx| {
                gpui_kit::EntityInputHandler::replace_text_in_range(
                    s,
                    None,
                    "# Workspace Note\n- item 1",
                    window,
                    cx,
                );
            });
        })
        .expect("workspace note edit should succeed");
        cx.run_until_parked();

        cx.update_window(window_handle.into(), |_, window, cx| {
            notes_panel.update(cx, |panel, cx| {
                panel.set_preview_mode_for_test(true, cx);
            });
            gpui_kit::test::TestWindowExt::render_frame(window, cx);
            notes_panel.update(cx, |panel, cx| {
                panel.set_scope_for_test(NotesScope::Table, window, cx);
                panel.set_preview_mode_for_test(false, cx);
            });
            editor.update(cx, |s, cx| {
                gpui_kit::EntityInputHandler::replace_text_in_range(
                    s,
                    None,
                    "**Table Note**",
                    window,
                    cx,
                );
            });
        })
        .expect("table note edit should succeed");
        cx.run_until_parked();

        cx.update_window(window_handle.into(), |_, window, cx| {
            notes_panel.update(cx, |panel, cx| {
                panel.set_preview_mode_for_test(true, cx);
            });
            gpui_kit::test::TestWindowExt::render_frame(window, cx);
        })
        .expect("preview render should succeed");

        cx.read(|cx| {
            let p = notes_panel.read(cx);
            assert_eq!(p.scope(), NotesScope::Table);
            assert!(p.is_preview_for_test());
            assert_eq!(p.synced_text_for_test(), "**Table Note**");
        });

        // Close and reopen Markdown Notes via Command Palette and verify persisted note & scope.
        window_handle
            .update(cx, |ws, window, cx| {
                ws.run_palette_action(
                    crate::command_palette::PaletteActionId::ToggleNotesPanel,
                    window,
                    cx,
                );
                assert!(!ws.is_panel_visible(PANEL_MARKDOWN_NOTES, cx));
                ws.run_palette_action(
                    crate::command_palette::PaletteActionId::ToggleNotesPanel,
                    window,
                    cx,
                );
                assert!(ws.is_panel_visible(PANEL_MARKDOWN_NOTES, cx));
            })
            .expect("closing and reopening Markdown Notes via command palette must not panic");

        cx.run_until_parked();
        cx.update_window(window_handle.into(), |_, window, cx| {
            gpui_kit::test::TestWindowExt::render_frame(window, cx);
        })
        .expect("reopen render_frame should succeed");

        let reopened_panel = window_handle
            .read_with(cx, |ws, cx| {
                let loc = find_panel_by_name(ws.dock_area.read(cx), PANEL_MARKDOWN_NOTES, cx)
                    .expect("reopened MarkdownNotesPanel should exist");
                ws.dock_area
                    .read(cx)
                    .panel(loc.panel_id)
                    .expect("reopened panel view should exist")
                    .view()
                    .downcast::<MarkdownNotesPanel>()
                    .expect("reopened panel should downcast to MarkdownNotesPanel")
            })
            .expect("reopened panel lookup should succeed");

        cx.read(|cx| {
            let p = reopened_panel.read(cx);
            assert_eq!(p.scope(), NotesScope::Table);
            assert_eq!(p.synced_text_for_test(), "**Table Note**");
            assert!(p.is_preview_for_test());
        });
    }
}
