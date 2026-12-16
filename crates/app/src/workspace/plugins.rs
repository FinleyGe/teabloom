use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    dock::{DockLayout, DockPlacement, register_panel},
    h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Context, IntoElement, ParentElement as _, Styled as _, Window, div, px,
};
use teabloom_core::TeabloomConfig;

use crate::i18n::{Locale, current_locale};
use crate::plugins::{
    DiscoveredPlugin, PluginDiscoveryStatus, ShellWidgetFactory, ShellWidgetPanel,
    plugin_panel_name,
};
use crate::theme;
use crate::widgets::{DockHostRegistry, WidgetFactory};

use super::dock::find_panel_by_name;
use super::{BannerKind, BannerMessage, WorkspaceView};

impl WorkspaceView {
    /// Register `WidgetFactory` / `DockArea` deserialization callbacks for every discovered,
    /// policy-compliant, and explicitly enabled plugin.
    pub(super) fn register_enabled_plugin_panels(&self, cx: &mut App) {
        let to_register: Vec<(String, String)> = {
            let host = self.plugin_host.read(cx);
            host.discovered()
                .iter()
                .filter(|p| p.is_ready() && host.is_enabled(&p.id))
                .map(|p| (p.id.clone(), p.name.clone()))
                .collect()
        };
        for (id, name) in to_register {
            register_single_plugin_panel(&id, &name, cx);
        }
    }

    pub(super) fn rescan_plugins(&mut self, cx: &mut Context<Self>) {
        let count = self.plugin_host.update(cx, |host, cx| {
            host.rescan();
            cx.notify();
            host.discovered().len()
        });
        self.register_enabled_plugin_panels(cx);
        let msg = current_locale(cx).settings_plugins_rescanned(count);
        if let Some(settings) = &mut self.settings_page {
            settings.notice = Some(msg);
        }
        cx.notify();
    }

    pub(super) fn set_plugin_enabled(
        &mut self,
        plugin_id: &str,
        enabled: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (changed, meta, enabled_ids) = self.plugin_host.update(cx, |host, cx| {
            let changed = host.set_enabled(plugin_id, enabled);
            if changed {
                cx.notify();
            }
            let meta = host.find_plugin(plugin_id).cloned();
            let ids = host.sorted_enabled_ids();
            (changed, meta, ids)
        });
        if !changed {
            return;
        }

        let panel_name = plugin_panel_name(plugin_id);
        if enabled {
            if let Some(meta) = meta {
                register_single_plugin_panel(&meta.id, &meta.name, cx);
            }
        } else {
            self.remove_plugin_panel_from_dock(panel_name, window, cx);
        }

        if let Err(err) = TeabloomConfig::save_enabled_plugins(&enabled_ids) {
            tracing::warn!("Failed to persist enabled_plugins: {err}");
        }
        cx.notify();
    }

    pub(super) fn open_or_toggle_plugin_panel(
        &mut self,
        plugin_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (meta, is_enabled) = {
            let host = self.plugin_host.read(cx);
            (host.find_plugin(plugin_id).cloned(), host.is_enabled(plugin_id))
        };
        let Some(meta) = meta else {
            return;
        };
        if !meta.is_ready() || !is_enabled {
            return;
        }
        register_single_plugin_panel(&meta.id, &meta.name, cx);

        let panel_name = plugin_panel_name(&meta.id);
        let existing = find_panel_by_name(self.dock_area.read(cx), panel_name, cx);
        if let Some(loc) = existing {
            if loc.is_visible {
                self.remove_plugin_panel_from_dock(panel_name, window, cx);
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

        // Close Settings overlay if open so the user sees the docked plugin immediately.
        if self.settings_page.is_some() {
            self.settings_page = None;
        }

        let host = self.widget_host_context(cx);
        let factory = ShellWidgetFactory::new(meta.id, meta.name);
        let new_panel = factory.create_panel(
            panel_name.to_string(),
            serde_json::Value::Null,
            host,
            window,
            cx,
        );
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
                area.add_panel_view(new_panel, DockPlacement::Right, None, window, cx);
                area.select_panel(new_panel_id, window, cx);
                if !area.is_dock_open(DockPlacement::Right) {
                    area.toggle_dock(DockPlacement::Right, window, cx);
                }
            }
        });
        cx.notify();
    }

    pub(super) fn reload_plugin_from_settings(
        &mut self,
        plugin_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let locale = current_locale(cx);
        let display_name = self
            .plugin_host
            .read(cx)
            .find_plugin(plugin_id)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| plugin_id.to_string());
        let host_ctx = self.widget_host_context(cx);
        let result = self.plugin_host.update(cx, |host, cx| {
            let res = host.reload_plugin(plugin_id, host_ctx, window, cx);
            cx.notify();
            res
        });

        // If the panel is currently docked, bind the freshly loaded ScriptView/error directly
        // without reloading the plugin a second time.
        let panel_name = plugin_panel_name(plugin_id);
        if let Some(loc) = find_panel_by_name(self.dock_area.read(cx), panel_name, cx) {
            let view = self
                .dock_area
                .read(cx)
                .panel(loc.panel_id)
                .map(|p| p.view());
            if let Some(view) = view
                && let Ok(entity) = view.downcast::<ShellWidgetPanel>()
            {
                let panel_result = result.clone();
                entity.update(cx, |panel, cx| {
                    panel.apply_load_result(panel_result, cx);
                });
            }
        }

        let msg = match result {
            Ok(_) => locale.settings_plugins_reloaded(&display_name),
            Err(err) => locale.settings_plugins_reload_failed(&display_name, &err),
        };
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

    pub(super) fn remove_plugin_panel_from_dock(
        &mut self,
        panel_name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(loc) = find_panel_by_name(self.dock_area.read(cx), panel_name, cx) else {
            return;
        };
        self.dock_area.update(cx, |area, cx| {
            if let Some(view) = area.panel(loc.panel_id).map(|p| p.view())
                && let Ok(entity) = view.downcast::<ShellWidgetPanel>()
            {
                area.remove_panel(entity, window, cx);
            }
            if area.has_dock(DockPlacement::Right) && area.is_empty(DockPlacement::Right, cx) {
                area.remove_dock(DockPlacement::Right, window, cx);
            }
        });
    }

    pub(super) fn open_plugins_folder(&mut self, cx: &mut Context<Self>) {
        let locale = current_locale(cx);
        let Some(dir) = self
            .plugin_host
            .read(cx)
            .plugins_dir()
            .map(std::path::Path::to_path_buf)
        else {
            if let Some(settings) = &mut self.settings_page {
                settings.notice = Some(
                    locale.settings_plugins_dir_open_failed("Could not resolve plugins directory"),
                );
            }
            cx.notify();
            return;
        };

        if let Err(err) = std::fs::create_dir_all(&dir) {
            if let Some(settings) = &mut self.settings_page {
                settings.notice = Some(locale.settings_plugins_dir_open_failed(&err.to_string()));
            }
            cx.notify();
            return;
        }

        #[cfg(target_os = "macos")]
        let spawn_res = std::process::Command::new("open").arg(&dir).spawn();
        #[cfg(target_os = "linux")]
        let spawn_res = std::process::Command::new("xdg-open").arg(&dir).spawn();
        #[cfg(target_os = "windows")]
        let spawn_res = std::process::Command::new("explorer").arg(&dir).spawn();

        let msg = match spawn_res {
            Ok(_) => locale.settings_plugins_dir_opened(&dir.display().to_string()),
            Err(err) => locale.settings_plugins_dir_open_failed(&err.to_string()),
        };
        if let Some(settings) = &mut self.settings_page {
            settings.notice = Some(msg);
        }
        cx.notify();
    }

    pub(super) fn render_settings_plugins(
        &self,
        locale: Locale,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let is_dark = theme.is_dark();
        let border = theme.border;
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let card_bg = theme.secondary;
        let mono_font = theme.mono_font_family.clone();

        let (_, ok_bg, ok_fg) = theme::tag_colors(Some("green"), is_dark);
        let (_, warn_bg, warn_fg) = theme::tag_colors(Some("amber"), is_dark);
        let (_, err_bg, err_fg) = theme::tag_colors(Some("red"), is_dark);

        let (plugins_dir_str, discovered, enabled_flags, load_errors): (
            String,
            Vec<DiscoveredPlugin>,
            Vec<bool>,
            Vec<Option<String>>,
        ) = {
            let host = self.plugin_host.read(cx);
            let dir_str = host
                .plugins_dir()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "~/.config/teabloom/plugins".to_string());
            let discovered: Vec<DiscoveredPlugin> = host.discovered().to_vec();
            let enabled_flags = discovered
                .iter()
                .map(|p| p.is_ready() && host.is_enabled(&p.id))
                .collect();
            let load_errors = discovered
                .iter()
                .map(|p| host.load_error(&p.id).map(str::to_string))
                .collect();
            (dir_str, discovered, enabled_flags, load_errors)
        };

        let mut list = v_flex().gap(px(12.0));

        // Directory & actions card
        list = list.child(
            v_flex()
                .p(px(14.0))
                .gap(px(10.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(border)
                .bg(card_bg)
                .child(
                    h_flex()
                        .items_center()
                        .justify_between()
                        .gap(px(12.0))
                        .child(
                            v_flex()
                                .gap(px(3.0))
                                .min_w_0()
                                .flex_1()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(fg)
                                        .child(locale.settings_plugins_dir_label()),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .font_family(mono_font.clone())
                                        .text_color(muted)
                                        .truncate()
                                        .child(plugins_dir_str),
                                ),
                        )
                        .child(
                            h_flex()
                                .gap(px(8.0))
                                .flex_shrink_0()
                                .child(
                                    Button::new("settings-plugins-open-dir")
                                        .small()
                                        .outline()
                                        .icon(IconName::FolderOpen)
                                        .label(locale.settings_plugins_btn_open_dir())
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.open_plugins_folder(cx);
                                        })),
                                )
                                .child(
                                    Button::new("settings-plugins-rescan")
                                        .small()
                                        .outline()
                                        .icon(IconName::RefreshCw)
                                        .label(locale.settings_plugins_btn_rescan())
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.rescan_plugins(cx);
                                        })),
                                ),
                        ),
                )
                .child(
                    h_flex()
                        .items_start()
                        .gap(px(8.0))
                        .p(px(10.0))
                        .rounded(px(6.0))
                        .bg(theme.background)
                        .border_1()
                        .border_color(border)
                        .child(
                            Icon::new(IconName::ShieldCheck)
                                .small()
                                .text_color(ok_fg)
                                .mt(px(1.0)),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child(locale.settings_plugins_sandbox_note()),
                        ),
                ),
        );

        if discovered.is_empty() {
            list = list.child(
                v_flex()
                    .p(px(24.0))
                    .gap(px(8.0))
                    .items_center()
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(border)
                    .bg(card_bg)
                    .child(Icon::new(IconName::Puzzle).size(px(24.0)).text_color(muted))
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(fg)
                            .child(locale.settings_plugins_empty_title()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .text_center()
                            .max_w(px(460.0))
                            .child(locale.settings_plugins_empty_hint()),
                    ),
            );
        } else {
            for (idx, plugin) in discovered.into_iter().enumerate() {
                let plugin_id = plugin.id.clone();
                let is_ready = plugin.is_ready();
                let is_enabled = enabled_flags[idx];
                let load_error = load_errors[idx].clone();

                let (badge_label, badge_bg, badge_fg) = match &plugin.status {
                    PluginDiscoveryStatus::Ready { .. } if is_enabled => {
                        (locale.settings_plugins_status_enabled(), ok_bg, ok_fg)
                    }
                    PluginDiscoveryStatus::Ready { .. } => (
                        locale.settings_plugins_status_disabled(),
                        theme.background,
                        muted,
                    ),
                    PluginDiscoveryStatus::PolicyBlocked { .. } => {
                        (locale.settings_plugins_status_blocked(), warn_bg, warn_fg)
                    }
                    PluginDiscoveryStatus::InvalidManifest { .. } => {
                        (locale.settings_plugins_status_invalid(), err_bg, err_fg)
                    }
                };

                let detail_error: Option<String> = match &plugin.status {
                    PluginDiscoveryStatus::PolicyBlocked { violations } => {
                        Some(locale.settings_plugins_blocked_detail(&violations.join(", ")))
                    }
                    PluginDiscoveryStatus::InvalidManifest { error } => Some(error.clone()),
                    PluginDiscoveryStatus::Ready { .. } => load_error,
                };

                let pid_toggle = plugin_id.clone();
                let pid_open = plugin_id.clone();
                let pid_reload = plugin_id.clone();

                list = list.child(
                    v_flex()
                        .p(px(14.0))
                        .gap(px(8.0))
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(border)
                        .bg(card_bg)
                        .child(
                            h_flex()
                                .items_center()
                                .justify_between()
                                .gap(px(12.0))
                                .child(
                                    v_flex()
                                        .gap(px(2.0))
                                        .min_w_0()
                                        .flex_1()
                                        .child(
                                            h_flex()
                                                .items_center()
                                                .gap(px(8.0))
                                                .child(
                                                    div()
                                                        .text_sm()
                                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                        .text_color(fg)
                                                        .child(plugin.name.clone()),
                                                )
                                                .when(!plugin.version.is_empty(), |el| {
                                                    el.child(
                                                        div()
                                                            .text_xs()
                                                            .font_family(mono_font.clone())
                                                            .text_color(muted)
                                                            .child(format!("v{}", plugin.version)),
                                                    )
                                                })
                                                .child(
                                                    div()
                                                        .px(px(6.0))
                                                        .py(px(2.0))
                                                        .rounded(px(4.0))
                                                        .bg(badge_bg)
                                                        .text_xs()
                                                        .text_color(badge_fg)
                                                        .child(badge_label),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_family(mono_font.clone())
                                                .text_color(muted)
                                                .truncate()
                                                .child(plugin.id.clone()),
                                        ),
                                )
                                .child(
                                    h_flex()
                                        .gap(px(6.0))
                                        .flex_shrink_0()
                                        .when(is_enabled, |el| {
                                            el.child(
                                                Button::new(("settings-plugin-open", idx))
                                                    .small()
                                                    .primary()
                                                    .label(locale.settings_plugins_btn_open_panel())
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.open_or_toggle_plugin_panel(
                                                                &pid_open, window, cx,
                                                            );
                                                        },
                                                    )),
                                            )
                                            .child(
                                                Button::new(("settings-plugin-reload", idx))
                                                    .small()
                                                    .outline()
                                                    .icon(IconName::RefreshCw)
                                                    .label(locale.settings_plugins_btn_reload())
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.reload_plugin_from_settings(
                                                                &pid_reload, window, cx,
                                                            );
                                                        },
                                                    )),
                                            )
                                        })
                                        .child(
                                            Button::new(("settings-plugin-toggle", idx))
                                                .small()
                                                .outline()
                                                .disabled(!is_ready)
                                                .label(if is_enabled {
                                                    locale.settings_plugins_btn_disable()
                                                } else {
                                                    locale.settings_plugins_btn_enable()
                                                })
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        this.set_plugin_enabled(
                                                            &pid_toggle,
                                                            !is_enabled,
                                                            window,
                                                            cx,
                                                        );
                                                    },
                                                )),
                                        ),
                                ),
                        )
                        .when(is_ready, |el| {
                            el.child(
                                h_flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .flex_wrap()
                                    .child(
                                        div()
                                            .px(px(6.0))
                                            .py(px(2.0))
                                            .rounded(px(4.0))
                                            .bg(theme.background)
                                            .border_1()
                                            .border_color(border)
                                            .text_xs()
                                            .text_color(muted)
                                            .child(locale.settings_plugins_perm_readonly()),
                                    )
                                    .when(plugin.requests_storage(), |row| {
                                        row.child(
                                            div()
                                                .px(px(6.0))
                                                .py(px(2.0))
                                                .rounded(px(4.0))
                                                .bg(theme.background)
                                                .border_1()
                                                .border_color(border)
                                                .text_xs()
                                                .text_color(muted)
                                                .child(locale.settings_plugins_perm_storage()),
                                        )
                                    }),
                            )
                        })
                        .when_some(detail_error, |el, err| {
                            el.child(
                                h_flex()
                                    .items_start()
                                    .gap(px(6.0))
                                    .p(px(8.0))
                                    .rounded(px(6.0))
                                    .bg(err_bg)
                                    .child(
                                        Icon::new(IconName::ShieldAlert)
                                            .small()
                                            .text_color(err_fg)
                                            .mt(px(1.0)),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_family(mono_font.clone())
                                            .text_color(err_fg)
                                            .child(err),
                                    ),
                            )
                        }),
                );
            }
        }

        list.into_any_element()
    }
}

fn register_single_plugin_panel(plugin_id: &str, plugin_name: &str, cx: &mut App) {
    let factory = std::sync::Arc::new(ShellWidgetFactory::new(plugin_id, plugin_name));
    let kind = factory.kind();
    let factory_ref = factory.clone();
    register_panel(cx, kind, move |build_ctx, window, cx| {
        let dock_id = build_ctx.dock_area().entity_id();
        let host = DockHostRegistry::lookup(dock_id, cx)
            .expect("DockHostRegistry must contain WidgetHostContext before DockArea::load");
        factory_ref.create_panel(kind.to_string(), serde_json::Value::Null, host, window, cx)
    });
}
