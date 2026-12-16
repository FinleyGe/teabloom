use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    dock::{BasePanel, BasePanelView, Panel, PanelEvent, panel_handle},
    h_flex, v_flex,
};
use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable, IntoElement,
    ParentElement as _, Render, SharedString, Styled as _, Subscription, Window, div, px,
};
use gpui_shell::ScriptView;

use crate::i18n::current_locale;
use crate::theme;
use crate::widgets::{WidgetFactory, WidgetHostContext};

use super::plugin_panel_name;

/// Dockable panel hosting one `gpui-shell` QuickJS plugin `ScriptView`.
///
/// Subscribes to `SelectionChannel`, `TableState`, and `WorkspaceView` so the plugin re-renders
/// automatically on table switches, row selection changes, or cell edits. When the plugin fails
/// to load or throws during render, renders an isolated bilingual error card with a Reload button
/// while keeping the main grid and all built-in panels unaffected.
pub struct ShellWidgetPanel {
    plugin_id: String,
    plugin_name: String,
    panel_name: &'static str,
    host: WidgetHostContext,
    script_view: Option<Entity<ScriptView>>,
    load_error: Option<String>,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl ShellWidgetPanel {
    pub fn new(
        plugin_id: String,
        plugin_name: String,
        host: WidgetHostContext,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let panel_name = plugin_panel_name(&plugin_id);
        let mut subscriptions = Vec::new();

        subscriptions.push(cx.observe(&host.table_state, |this, _, cx| {
            this.refresh_script(cx);
        }));
        subscriptions.push(cx.subscribe(&host.selection, |this, _, _, cx| {
            this.refresh_script(cx);
        }));
        if let Some(ws) = host.workspace.upgrade() {
            subscriptions.push(cx.observe(&ws, |this, _, cx| {
                this.refresh_script(cx);
            }));
        }

        let mut panel = Self {
            plugin_id,
            plugin_name,
            panel_name,
            host,
            script_view: None,
            load_error: None,
            focus_handle: cx.focus_handle(),
            _subscriptions: subscriptions,
        };
        panel.ensure_loaded(false, window, cx);
        panel
    }

    fn refresh_script(&mut self, cx: &mut Context<Self>) {
        if let Some(view) = &self.script_view {
            view.update(cx, |script_view, cx| {
                script_view.refresh(cx);
            });
        }
        cx.notify();
    }

    pub fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.ensure_loaded(true, window, cx);
        cx.notify();
    }

    pub fn apply_load_result(
        &mut self,
        result: Result<Entity<ScriptView>, String>,
        cx: &mut Context<Self>,
    ) {
        self.store_load_result(result);
        cx.notify();
    }

    fn store_load_result(&mut self, result: Result<Entity<ScriptView>, String>) {
        match result {
            Ok(view) => {
                self.script_view = Some(view);
                self.load_error = None;
            }
            Err(err) => {
                self.script_view = None;
                self.load_error = Some(err);
            }
        }
    }

    fn ensure_loaded(&mut self, force_reload: bool, window: &mut Window, cx: &mut Context<Self>) {
        let host_ctx = self.host.clone();
        let plugin_id = self.plugin_id.clone();
        let result = self.host.plugin_host.update(cx, |plugin_host, cx| {
            let res = if force_reload {
                plugin_host.reload_plugin(&plugin_id, host_ctx, window, cx)
            } else {
                plugin_host.ensure_plugin_loaded(&plugin_id, host_ctx, window, cx)
            };
            cx.notify();
            res
        });

        self.store_load_result(result);
    }
}

impl EventEmitter<PanelEvent> for ShellWidgetPanel {}

impl Focusable for ShellWidgetPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for ShellWidgetPanel {
    fn panel_name(&self) -> &'static str {
        self.panel_name
    }
}

impl Panel for ShellWidgetPanel {
    fn title(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        self.plugin_name.clone()
    }

    fn tab_name(&self, _cx: &App) -> Option<SharedString> {
        Some(self.plugin_name.clone().into())
    }

    fn inner_padding(&self, _cx: &App) -> bool {
        false
    }
}

impl Render for ShellWidgetPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let locale = current_locale(cx);
        let theme = cx.theme();
        let is_dark = theme.is_dark();

        // Check both load-time error and runtime render error on ScriptView.
        let runtime_error = self
            .script_view
            .as_ref()
            .and_then(|v| v.read(cx).build_error().map(str::to_string));
        let active_error = self.load_error.clone().or(runtime_error);

        if let Some(error_text) = active_error {
            let (_, warn_bg, warn_fg) = theme::tag_colors(Some("red"), is_dark);
            let border = theme.border;
            let fg = theme.foreground;
            let muted = theme.muted_foreground;
            let mono_font = theme.mono_font_family.clone();

            return v_flex()
                .size_full()
                .p(px(16.0))
                .gap(px(12.0))
                .bg(theme.background)
                .child(
                    v_flex()
                        .p(px(14.0))
                        .gap(px(10.0))
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(border)
                        .bg(warn_bg)
                        .child(
                            h_flex()
                                .items_center()
                                .gap(px(8.0))
                                .child(Icon::new(IconName::TriangleAlert).small().text_color(warn_fg))
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(fg)
                                        .child(locale.plugin_error_title(&self.plugin_name)),
                                ),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child(locale.plugin_error_hint()),
                        )
                        .child(
                            div()
                                .p(px(8.0))
                                .rounded(px(6.0))
                                .bg(theme.secondary)
                                .font_family(mono_font)
                                .text_xs()
                                .text_color(warn_fg)
                                .child(error_text),
                        )
                        .child(
                            h_flex().gap(px(8.0)).child(
                                Button::new(("plugin-reload-btn", cx.entity_id()))
                                    .small()
                                    .icon(IconName::RefreshCw)
                                    .label(locale.plugin_btn_reload())
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.reload(window, cx);
                                    })),
                            ),
                        ),
                )
                .into_any_element();
        }

        if let Some(view) = &self.script_view {
            return div()
                .size_full()
                .bg(theme.background)
                .child(view.clone())
                .into_any_element();
        }

        v_flex()
            .size_full()
            .p(px(16.0))
            .items_center()
            .justify_center()
            .gap(px(8.0))
            .bg(theme.background)
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(locale.plugin_not_loaded()),
            )
            .child(
                Button::new(("plugin-retry-btn", cx.entity_id()))
                    .small()
                    .ghost()
                    .icon(IconName::RefreshCw)
                    .label(locale.plugin_btn_reload())
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.reload(window, cx);
                    })),
            )
            .into_any_element()
    }
}

/// [`WidgetFactory`] implementation bridging `gpui-shell` plugins into Teabloom's `DockArea`
/// (`docs/design.md` §6.3).
pub struct ShellWidgetFactory {
    plugin_id: String,
    plugin_name: String,
    panel_name: &'static str,
}

impl ShellWidgetFactory {
    pub fn new(plugin_id: impl Into<String>, plugin_name: impl Into<String>) -> Self {
        let plugin_id = plugin_id.into();
        let plugin_name = plugin_name.into();
        let panel_name = plugin_panel_name(&plugin_id);
        Self {
            plugin_id,
            plugin_name,
            panel_name,
        }
    }
}

impl WidgetFactory for ShellWidgetFactory {
    fn kind(&self) -> &'static str {
        self.panel_name
    }

    fn create_panel(
        &self,
        _widget_id: String,
        _config: serde_json::Value,
        ctx: WidgetHostContext,
        window: &mut Window,
        cx: &mut App,
    ) -> Arc<dyn BasePanelView> {
        let plugin_id = self.plugin_id.clone();
        let plugin_name = self.plugin_name.clone();
        let entity =
            cx.new(|cx| ShellWidgetPanel::new(plugin_id, plugin_name, ctx, window, cx));
        panel_handle(entity)
    }
}
