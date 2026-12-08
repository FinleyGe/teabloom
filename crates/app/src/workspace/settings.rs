use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::Input,
    spinner::Spinner,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, InteractiveElement as _, IntoElement, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, Window, div, px,
};
use teabloom_core::{CoreError, PgStore, TeabloomConfig};

use crate::build_app_menus;
use crate::i18n::{I18n, Locale, LocalePreference, current_locale, current_preference};
use crate::sheets::{SettingsForm, SettingsSection};
use crate::theme;

use super::{CloseSettings, DbBackend, LoadingPhase, OpenSettings, WorkspaceView};

impl WorkspaceView {
    pub fn open_settings_page(
        &mut self,
        section: SettingsSection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(existing) = &mut self.settings_page {
            existing.section = section;
            existing.notice = None;
            cx.notify();
            return;
        }
        let current_url = match &self.db {
            DbBackend::Connected { core, .. } => Some(core.store().database_url().to_string()),
            _ => self.url_override.clone(),
        };
        self.active_sheet = None;
        self.close_column_popovers(cx);
        self.settings_page = Some(SettingsForm::new(
            section,
            current_url.as_deref(),
            window,
            cx,
        ));
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    pub fn toggle_settings_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings_page.is_some() {
            self.close_settings_page(window, cx);
        } else {
            self.open_settings_page(SettingsSection::General, window, cx);
        }
    }

    pub fn close_settings_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings_page = None;
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    pub fn clear_local_disk_cache(&mut self, cx: &mut Context<Self>) {
        let locale = current_locale(cx);
        let msg = if let (Some(disk_cache), Some(cache_key)) =
            (&self.disk_cache, self.cache_key().map(str::to_string))
        {
            match disk_cache.clear_namespace(&cache_key) {
                Ok(()) => {
                    self.table_cache.clear();
                    locale.settings_cache_cleared_disk().to_string()
                }
                Err(err) => locale.settings_cache_clear_failed(&err.to_string()),
            }
        } else {
            self.table_cache.clear();
            locale.settings_cache_cleared_mem().to_string()
        };
        if let Some(form) = &mut self.settings_page {
            form.notice = Some(msg);
        }
        cx.notify();
    }

    pub(super) fn set_locale_preference(
        &mut self,
        pref: LocalePreference,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let next = I18n::with_preference(pref);
        let locale = next.locale;
        cx.set_global(next);

        let config_val = match pref {
            LocalePreference::System => None,
            _ => Some(pref.as_config_str()),
        };
        if let Err(err) = TeabloomConfig::save_locale_preference(config_val) {
            tracing::warn!("Failed to persist locale preference: {err}");
        }

        self.filter_input.update(cx, |input, cx| {
            input.set_placeholder(locale.filter_placeholder(), window, cx);
        });
        self.table_state.update(cx, |table, cx| {
            table.refresh(cx);
        });
        self.dock_area.update(cx, |_, cx| {
            cx.notify();
        });
        cx.set_menus(build_app_menus(locale));
        window.refresh();
        cx.notify();
    }

    pub(super) fn submit_connection_settings(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let raw_url = match &self.settings_page {
            Some(settings) => settings
                .connection
                .url_input
                .read(cx)
                .value()
                .trim()
                .to_string(),
            None => return,
        };
        let cfg = TeabloomConfig {
            database_url: raw_url,
            locale: None,
        };
        let validated_url = match cfg.validate() {
            Ok(u) => u,
            Err(err) => {
                if let Some(settings) = &mut self.settings_page {
                    settings.connection.error = Some(err.to_string());
                    settings.connection.status = None;
                }
                cx.notify();
                return;
            }
        };

        let locale = current_locale(cx);
        if let Some(settings) = &mut self.settings_page {
            settings.connection.testing = true;
            settings.connection.error = None;
            settings.connection.status = Some(locale.status_connecting().to_string());
        }
        cx.notify();

        let test_url = validated_url.clone();
        let rx = self.tokio.spawn(async move {
            let store = PgStore::connect(&test_url).await?;
            // Lightweight round-trip check before persisting credentials.
            store.run_migrations().await?;
            Ok::<_, CoreError>(())
        });

        cx.spawn_in(window, async move |weak, cx| {
            let res = rx.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                let locale = current_locale(cx);
                match res {
                    Ok(Ok(())) => {
                        let save_cfg = TeabloomConfig {
                            database_url: validated_url.clone(),
                            locale: None,
                        };
                        match save_cfg.save_to_default_path() {
                            Ok(_saved_path) => {
                                this.url_override = Some(validated_url);
                                this.table_cache.clear();
                                this.settings_page = None;
                                this.banner = None;
                                this.focus_handle.focus(window, cx);
                                this.connect_postgres(window, cx);
                            }
                            Err(err) => {
                                if let Some(settings) = &mut this.settings_page {
                                    settings.connection.testing = false;
                                    settings.connection.status = None;
                                    settings.connection.error =
                                        Some(locale.settings_conn_save_failed(&err.to_string()));
                                }
                            }
                        }
                    }
                    Ok(Err(err)) => {
                        if let Some(settings) = &mut this.settings_page {
                            settings.connection.testing = false;
                            settings.connection.status = None;
                            settings.connection.error =
                                Some(locale.settings_conn_failed(&err.to_string()));
                        }
                    }
                    Err(_) => {
                        if let Some(settings) = &mut this.settings_page {
                            settings.connection.testing = false;
                            settings.connection.status = None;
                            settings.connection.error =
                                Some(locale.settings_conn_worker_stopped().to_string());
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn render_settings_page(
        &self,
        settings: &SettingsForm,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme().clone();
        let locale = current_locale(cx);
        let is_dark = theme.is_dark();
        let warn_color = theme::warning_color(is_dark);
        let live_color = theme::live_accent(is_dark);
        let section = settings.section;

        let is_pg = matches!(self.db, DbBackend::Connected { .. });
        let is_connecting = matches!(
            self.loading_phase,
            LoadingPhase::ConnectingInitial { .. } | LoadingPhase::RevalidatingCache { .. }
        );
        let is_offline_cached = matches!(
            self.db,
            DbBackend::Connecting {
                offline_error: Some(_),
                ..
            }
        );

        let db_dot_color = if is_pg {
            live_color
        } else if is_offline_cached || is_connecting {
            warn_color
        } else {
            theme.muted_foreground.opacity(0.45)
        };

        let nav_items: [(SettingsSection, IconName, &str); 4] = [
            (
                SettingsSection::General,
                IconName::SlidersHorizontal,
                locale.settings_nav_general(),
            ),
            (
                SettingsSection::Database,
                IconName::Database,
                locale.settings_nav_database(),
            ),
            (
                SettingsSection::Workspace,
                IconName::HardDrive,
                locale.settings_nav_workspace(),
            ),
            (
                SettingsSection::Developer,
                IconName::Terminal,
                locale.settings_nav_developer(),
            ),
        ];

        let border_color = theme.border;
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let mono_font = theme.mono_font_family.clone();

        let (page_title, page_subtitle) = match section {
            SettingsSection::General => (
                locale.settings_nav_general(),
                locale.settings_general_subtitle(),
            ),
            SettingsSection::Database => (
                locale.settings_nav_database(),
                locale.settings_database_subtitle(),
            ),
            SettingsSection::Workspace => (
                locale.settings_nav_workspace(),
                locale.settings_workspace_subtitle(),
            ),
            SettingsSection::Developer => (
                locale.settings_nav_developer(),
                locale.settings_developer_subtitle(),
            ),
        };

        let section_body: AnyElement = match section {
            SettingsSection::General => self.render_settings_general(locale, cx),
            SettingsSection::Database => {
                self.render_settings_database(settings, db_dot_color, locale, cx)
            }
            SettingsSection::Workspace => self.render_settings_workspace(settings, locale, cx),
            SettingsSection::Developer => self.render_settings_developer(settings, locale, cx),
        };

        h_flex()
            .key_context("TeabloomSettings")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &OpenSettings, window, cx| {
                this.close_settings_page(window, cx);
            }))
            .on_action(cx.listener(|this, _: &CloseSettings, window, cx| {
                this.close_settings_page(window, cx);
            }))
            .size_full()
            .bg(theme.background)
            .text_color(fg)
            .child(
                v_flex()
                    .w(px(240.0))
                    .flex_shrink_0()
                    .h_full()
                    .bg(theme.sidebar)
                    .border_r_1()
                    .border_color(border_color)
                    .child(
                        h_flex()
                            .w_full()
                            .h(px(44.0))
                            .px_2()
                            .items_center()
                            .justify_between()
                            .border_b_1()
                            .border_color(border_color)
                            .child(
                                Button::new("btn-settings-back")
                                    .small()
                                    .ghost()
                                    .icon(IconName::ArrowLeft)
                                    .label(locale.settings_back_to_workspace())
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.close_settings_page(window, cx);
                                    })),
                            )
                            .child(
                                div()
                                    .px(px(5.0))
                                    .py(px(1.0))
                                    .rounded(px(4.0))
                                    .border_1()
                                    .border_color(border_color)
                                    .text_xs()
                                    .font_family(mono_font)
                                    .text_color(muted)
                                    .child("Esc"),
                            ),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .p_2()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .px_2()
                                    .pt_2()
                                    .pb_1()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(muted)
                                    .child(locale.sheet_settings_title()),
                            )
                            .children(nav_items.into_iter().enumerate().map(
                                |(idx, (item_section, icon, label))| {
                                    let active = section == item_section;
                                    h_flex()
                                        .id(("settings-nav", idx))
                                        .w_full()
                                        .h(px(34.0))
                                        .px_2()
                                        .gap_2()
                                        .items_center()
                                        .justify_between()
                                        .rounded(px(6.0))
                                        .cursor_pointer()
                                        .bg(if active {
                                            theme.secondary
                                        } else {
                                            gpui_kit::transparent_black()
                                        })
                                        .hover(|s| {
                                            if active {
                                                s
                                            } else {
                                                s.bg(theme.secondary.opacity(0.6))
                                            }
                                        })
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            if let Some(s) = &mut this.settings_page {
                                                s.section = item_section;
                                                s.notice = None;
                                                this.focus_handle.focus(window, cx);
                                                cx.notify();
                                            }
                                        }))
                                        .child(
                                            h_flex()
                                                .items_center()
                                                .gap_2()
                                                .child(
                                                    Icon::new(icon).size(px(14.0)).text_color(
                                                        if active { fg } else { muted },
                                                    ),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_weight(if active {
                                                            gpui_kit::FontWeight::MEDIUM
                                                        } else {
                                                            gpui_kit::FontWeight::NORMAL
                                                        })
                                                        .text_color(if active { fg } else { muted })
                                                        .child(label),
                                                ),
                                        )
                                        .when(item_section == SettingsSection::Database, |el| {
                                            el.child(
                                                div()
                                                    .w(px(6.0))
                                                    .h(px(6.0))
                                                    .rounded(px(3.0))
                                                    .bg(db_dot_color),
                                            )
                                        })
                                },
                            )),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .px_3()
                            .py_2()
                            .gap_2()
                            .items_center()
                            .border_t_1()
                            .border_color(border_color)
                            .child(
                                Icon::new(IconName::Leaf)
                                    .size(px(12.0))
                                    .text_color(theme.primary),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(format!("Teabloom v{}", env!("CARGO_PKG_VERSION"))),
                            ),
                    ),
            )
            .child(
                div()
                    .id("settings-scroll-body")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .overflow_y_scroll()
                    .bg(theme.background)
                    .child(
                        v_flex().w_full().items_center().child(
                            v_flex()
                                .w_full()
                                .max_w(px(640.0))
                                .px_8()
                                .py_8()
                                .gap_6()
                                .child(
                                    v_flex()
                                        .w_full()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_lg()
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(fg)
                                                .child(page_title),
                                        )
                                        .child(
                                            div().text_xs().text_color(muted).child(page_subtitle),
                                        ),
                                )
                                .child(section_body),
                        ),
                    ),
            )
    }

    fn render_settings_general(&self, locale: Locale, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let pref = current_preference(cx);
        let card_bg = theme.sidebar.opacity(0.42);
        let border_color = theme.border;
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let mono_font = theme.mono_font_family.clone();

        let lang_options = [
            (LocalePreference::System, locale.lang_follow_system()),
            (LocalePreference::En, "English"),
            (LocalePreference::ZhCn, "简体中文"),
        ];
        let shortcuts: [(&str, &str); 11] = if cfg!(target_os = "macos") {
            [
                (locale.shortcut_new_row(), "⌘N"),
                (locale.shortcut_new_child(), "⇧⌘N"),
                (locale.shortcut_edit_cell(), "Enter"),
                (locale.shortcut_toggle_expand(), "Space"),
                (locale.shortcut_undo_redo(), "⌘Z / ⇧⌘Z"),
                (locale.shortcut_indent_outdent(), "⌘] / ⌘["),
                (locale.shortcut_move_row(), "⌥↑ / ⌥↓"),
                (locale.shortcut_delete_row(), "⌘⌫"),
                (locale.shortcut_toggle_left_sidebar(), "⌘B"),
                (locale.shortcut_toggle_right_dock(), "⌥⌘B"),
                (locale.shortcut_open_settings(), "⌘,"),
            ]
        } else {
            [
                (locale.shortcut_new_row(), "Ctrl+N"),
                (locale.shortcut_new_child(), "Ctrl+Shift+N"),
                (locale.shortcut_edit_cell(), "Enter"),
                (locale.shortcut_toggle_expand(), "Space"),
                (locale.shortcut_undo_redo(), "Ctrl+Z / Ctrl+Y"),
                (locale.shortcut_indent_outdent(), "Ctrl+] / Ctrl+["),
                (locale.shortcut_move_row(), "Alt+↑ / Alt+↓"),
                (locale.shortcut_delete_row(), "Ctrl+Backspace"),
                (locale.shortcut_toggle_left_sidebar(), "Ctrl+B"),
                (locale.shortcut_toggle_right_dock(), "Ctrl+Alt+B"),
                (locale.shortcut_open_settings(), "Ctrl+,"),
            ]
        };

        v_flex()
            .w_full()
            .gap_6()
            .child(
                v_flex()
                    .w_full()
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(border_color)
                    .bg(card_bg)
                    .child(
                        h_flex()
                            .w_full()
                            .px_4()
                            .py_3()
                            .gap_4()
                            .items_center()
                            .justify_between()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap(px(2.0))
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                Icon::new(IconName::Languages)
                                                    .size(px(14.0))
                                                    .text_color(muted),
                                            )
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                    .text_color(fg)
                                                    .child(locale.settings_language_heading()),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted)
                                            .child(locale.settings_language_desc()),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .flex_shrink_0()
                                    .p(px(2.0))
                                    .gap(px(2.0))
                                    .rounded(px(8.0))
                                    .bg(theme.secondary)
                                    .border_1()
                                    .border_color(border_color)
                                    .children(lang_options.into_iter().enumerate().map(
                                        |(i, (opt, lbl))| {
                                            let selected = pref == opt;
                                            div()
                                                .id(("settings-lang", i))
                                                .px(px(10.0))
                                                .py(px(4.0))
                                                .rounded(px(6.0))
                                                .border_1()
                                                .border_color(if selected {
                                                    border_color
                                                } else {
                                                    gpui_kit::transparent_black()
                                                })
                                                .bg(if selected {
                                                    theme.background
                                                } else {
                                                    gpui_kit::transparent_black()
                                                })
                                                .text_xs()
                                                .font_weight(if selected {
                                                    gpui_kit::FontWeight::MEDIUM
                                                } else {
                                                    gpui_kit::FontWeight::NORMAL
                                                })
                                                .text_color(if selected { fg } else { muted })
                                                .cursor_pointer()
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        this.set_locale_preference(opt, window, cx);
                                                    },
                                                ))
                                                .child(lbl)
                                        },
                                    )),
                            ),
                    ),
            )
            .child(
                v_flex()
                    .w_full()
                    .gap_2()
                    .child(
                        v_flex()
                            .w_full()
                            .px_1()
                            .gap(px(2.0))
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        Icon::new(IconName::Keyboard)
                                            .size(px(14.0))
                                            .text_color(muted),
                                    )
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(fg)
                                            .child(locale.settings_shortcuts_heading()),
                                    ),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(locale.settings_shortcuts_desc()),
                            ),
                    )
                    .child(
                        v_flex()
                            .w_full()
                            .rounded(px(10.0))
                            .border_1()
                            .border_color(border_color)
                            .bg(card_bg)
                            .children(shortcuts.into_iter().enumerate().map(
                                |(idx, (label, keys))| {
                                    h_flex()
                                        .w_full()
                                        .px_4()
                                        .py(px(9.0))
                                        .items_center()
                                        .justify_between()
                                        .when(idx > 0, |el| {
                                            el.border_t_1().border_color(border_color)
                                        })
                                        .child(div().text_xs().text_color(fg).child(label))
                                        .child(
                                            div()
                                                .px(px(7.0))
                                                .py(px(2.0))
                                                .rounded(px(4.0))
                                                .border_1()
                                                .border_color(border_color)
                                                .bg(theme.background)
                                                .text_xs()
                                                .font_family(mono_font.clone())
                                                .text_color(muted)
                                                .child(keys),
                                        )
                                },
                            )),
                    ),
            )
            .into_any_element()
    }

    fn render_settings_database(
        &self,
        settings: &SettingsForm,
        db_dot_color: gpui_kit::Hsla,
        locale: Locale,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let is_dark = theme.is_dark();
        let err_color = theme::error_color(is_dark);
        let warn_color = theme::warning_color(is_dark);
        let card_bg = theme.sidebar.opacity(0.42);
        let border_color = theme.border;
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let mono_font = theme.mono_font_family.clone();

        let conn = &settings.connection;
        let testing = conn.testing;
        let error_text = conn.error.clone();
        let status_text = conn.status.clone();
        let env_override = conn.env_override_active;

        let is_pg = matches!(self.db, DbBackend::Connected { .. });
        let is_connecting = matches!(
            self.loading_phase,
            LoadingPhase::ConnectingInitial { .. } | LoadingPhase::RevalidatingCache { .. }
        );
        let is_offline_cached = matches!(
            self.db,
            DbBackend::Connecting {
                offline_error: Some(_),
                ..
            }
        );
        let db_status_label = if is_pg {
            locale.settings_pg_status_connected(self.live_sync_active)
        } else if is_offline_cached {
            locale.settings_pg_status_offline()
        } else if is_connecting {
            locale.settings_pg_status_connecting()
        } else {
            locale.settings_pg_status_demo()
        };
        let cfg_path = TeabloomConfig::default_config_path()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "~/.config/teabloom/config.toml".to_string());

        v_flex()
            .w_full()
            .gap_4()
            .child(
                v_flex()
                    .w_full()
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(border_color)
                    .bg(card_bg)
                    .child(
                        h_flex()
                            .w_full()
                            .px_4()
                            .py_3()
                            .items_center()
                            .justify_between()
                            .border_b_1()
                            .border_color(border_color)
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .w(px(8.0))
                                            .h(px(8.0))
                                            .rounded(px(4.0))
                                            .bg(db_dot_color),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(fg)
                                            .child(db_status_label),
                                    ),
                            )
                            .when(env_override, |el| {
                                el.child(
                                    div()
                                        .px_2()
                                        .py(px(2.0))
                                        .rounded(px(4.0))
                                        .bg(warn_color.opacity(0.12))
                                        .text_xs()
                                        .font_family(mono_font.clone())
                                        .text_color(warn_color)
                                        .child("DATABASE_URL"),
                                )
                            }),
                    )
                    .child(
                        v_flex()
                            .w_full()
                            .p_4()
                            .gap_3()
                            .child(
                                v_flex()
                                    .w_full()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(fg)
                                            .child(locale.settings_pg_uri_label()),
                                    )
                                    .child(
                                        div().w_full().child(
                                            Input::new(&conn.url_input).small().mask_toggle(),
                                        ),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted)
                                            .child(locale.settings_pg_hint(&cfg_path)),
                                    ),
                            )
                            .when(env_override, |el| {
                                el.child(
                                    div()
                                        .px_3()
                                        .py_2()
                                        .rounded(px(6.0))
                                        .bg(warn_color.opacity(0.10))
                                        .border_1()
                                        .border_color(warn_color.opacity(0.28))
                                        .text_xs()
                                        .text_color(warn_color)
                                        .child(locale.settings_env_override_note()),
                                )
                            })
                            .when_some(status_text, |el, msg| {
                                el.child(
                                    h_flex()
                                        .items_center()
                                        .gap_2()
                                        .child(Spinner::new().xsmall().color(theme.primary))
                                        .child(div().text_xs().text_color(muted).child(msg)),
                                )
                            })
                            .when_some(error_text, |el, msg| {
                                el.child(
                                    div()
                                        .px_3()
                                        .py_2()
                                        .rounded(px(6.0))
                                        .bg(err_color.opacity(0.10))
                                        .border_1()
                                        .border_color(err_color.opacity(0.28))
                                        .text_xs()
                                        .text_color(err_color)
                                        .child(msg),
                                )
                            })
                            .child(
                                h_flex().w_full().justify_end().child(
                                    Button::new("btn-submit-db-connect")
                                        .small()
                                        .primary()
                                        .loading(testing)
                                        .disabled(testing)
                                        .label(locale.btn_test_connect())
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.submit_connection_settings(window, cx);
                                        })),
                                ),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn render_settings_workspace(
        &self,
        settings: &SettingsForm,
        locale: Locale,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let card_bg = theme.sidebar.opacity(0.42);
        let border_color = theme.border;
        let fg = theme.foreground;
        let muted = theme.muted_foreground;

        let notice = settings.notice.clone();
        let is_refreshing = matches!(
            self.loading_phase,
            LoadingPhase::ConnectingInitial { .. }
                | LoadingPhase::RevalidatingCache { .. }
                | LoadingPhase::RefreshingTable { .. }
        );
        let cached_count = self.table_cache.len();

        v_flex()
            .w_full()
            .gap_4()
            .child(
                v_flex()
                    .w_full()
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(border_color)
                    .bg(card_bg)
                    .child(
                        h_flex()
                            .w_full()
                            .px_4()
                            .py_3()
                            .gap_4()
                            .items_center()
                            .justify_between()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap(px(2.0))
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(fg)
                                            .child(locale.settings_reset_layout_title()),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted)
                                            .child(locale.settings_reset_layout_desc()),
                                    ),
                            )
                            .child(
                                h_flex().flex_shrink_0().child(
                                    Button::new("btn-settings-reset-layout")
                                        .small()
                                        .outline()
                                        .label(locale.btn_reset_layout())
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.reset_dock_layout(window, cx);
                                        })),
                                ),
                            ),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .px_4()
                            .py_3()
                            .gap_4()
                            .items_center()
                            .justify_between()
                            .border_t_1()
                            .border_color(border_color)
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap(px(2.0))
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(fg)
                                            .child(locale.settings_refresh_title()),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted)
                                            .child(locale.settings_refresh_desc()),
                                    ),
                            )
                            .child(
                                h_flex().flex_shrink_0().child(
                                    Button::new("btn-settings-refresh")
                                        .small()
                                        .outline()
                                        .loading(is_refreshing)
                                        .disabled(is_refreshing)
                                        .label(locale.btn_refresh_tables())
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            let msg = current_locale(cx)
                                                .settings_refresh_triggered()
                                                .to_string();
                                            if let Some(s) = &mut this.settings_page {
                                                s.notice = Some(msg);
                                            }
                                            this.refresh_current_table(window, cx);
                                        })),
                                ),
                            ),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .px_4()
                            .py_3()
                            .gap_4()
                            .items_center()
                            .justify_between()
                            .border_t_1()
                            .border_color(border_color)
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap(px(2.0))
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(fg)
                                            .child(locale.settings_clear_cache_title()),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted)
                                            .child(locale.settings_clear_cache_desc(cached_count)),
                                    ),
                            )
                            .child(
                                h_flex().flex_shrink_0().child(
                                    Button::new("btn-settings-clear-cache")
                                        .small()
                                        .outline()
                                        .label(locale.btn_clear_cache())
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.clear_local_disk_cache(cx);
                                        })),
                                ),
                            ),
                    ),
            )
            .when_some(notice, |el, msg| {
                el.child(
                    div()
                        .px_3()
                        .py_2()
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(border_color)
                        .bg(theme.secondary.opacity(0.6))
                        .text_xs()
                        .text_color(fg)
                        .child(msg),
                )
            })
            .into_any_element()
    }

    fn render_settings_developer(
        &self,
        settings: &SettingsForm,
        locale: Locale,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let card_bg = theme.sidebar.opacity(0.42);
        let border_color = theme.border;
        let fg = theme.foreground;
        let muted = theme.muted_foreground;

        let notice = settings.notice.clone();
        let is_pg = matches!(self.db, DbBackend::Connected { .. });
        let is_seeding = matches!(self.loading_phase, LoadingPhase::Seeding { .. });

        v_flex()
            .w_full()
            .gap_4()
            .when(!is_pg, |el| {
                el.child(
                    h_flex()
                        .w_full()
                        .p_4()
                        .gap_4()
                        .items_center()
                        .justify_between()
                        .rounded(px(10.0))
                        .border_1()
                        .border_color(border_color)
                        .bg(card_bg)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .text_color(muted)
                                .child(locale.settings_dev_requires_pg()),
                        )
                        .child(
                            h_flex().flex_shrink_0().child(
                                Button::new("btn-settings-dev-go-db")
                                    .small()
                                    .outline()
                                    .label(locale.settings_go_to_database())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(s) = &mut this.settings_page {
                                            s.section = SettingsSection::Database;
                                            s.notice = None;
                                            cx.notify();
                                        }
                                    })),
                            ),
                        ),
                )
            })
            .when(is_pg, |el| {
                el.child(
                    v_flex()
                        .w_full()
                        .rounded(px(10.0))
                        .border_1()
                        .border_color(border_color)
                        .bg(card_bg)
                        .child(
                            h_flex()
                                .w_full()
                                .px_4()
                                .py_3()
                                .gap_4()
                                .items_center()
                                .justify_between()
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .gap(px(2.0))
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                .text_color(fg)
                                                .child(locale.btn_seed_samples()),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(muted)
                                                .child(locale.settings_seed_samples_desc()),
                                        ),
                                )
                                .child(
                                    h_flex().flex_shrink_0().child(
                                        Button::new("btn-settings-seed-samples")
                                            .small()
                                            .outline()
                                            .disabled(is_seeding)
                                            .loading(is_seeding)
                                            .label(locale.btn_seed_samples())
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.seed_pg_samples(window, cx);
                                            })),
                                    ),
                                ),
                        )
                        .child(
                            h_flex()
                                .w_full()
                                .px_4()
                                .py_3()
                                .gap_4()
                                .items_center()
                                .justify_between()
                                .border_t_1()
                                .border_color(border_color)
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .gap(px(2.0))
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                .text_color(fg)
                                                .child(locale.btn_seed_10k()),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(muted)
                                                .child(locale.settings_seed_10k_desc()),
                                        ),
                                )
                                .child(
                                    h_flex().flex_shrink_0().child(
                                        Button::new("btn-settings-seed-10k")
                                            .small()
                                            .outline()
                                            .disabled(is_seeding)
                                            .loading(is_seeding)
                                            .label(locale.btn_seed_10k())
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.seed_pg_stress_10k(window, cx);
                                            })),
                                    ),
                                ),
                        ),
                )
            })
            .when_some(
                self.loading_phase
                    .status_text(locale)
                    .filter(|_| is_seeding),
                |el, msg| {
                    el.child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(Spinner::new().xsmall().color(theme.primary))
                            .child(div().text_xs().text_color(muted).child(msg)),
                    )
                },
            )
            .when_some(notice, |el, msg| {
                el.child(
                    div()
                        .px_3()
                        .py_2()
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(border_color)
                        .bg(theme.secondary.opacity(0.6))
                        .text_xs()
                        .text_color(fg)
                        .child(msg),
                )
            })
            .into_any_element()
    }
}
