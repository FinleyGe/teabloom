use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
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
use teabloom_core::{
    CoreError, ObjectStore as _, PgStore, S3ObjectStore, SqliteStore, TeabloomConfig,
    UpdateChannel, current_app_version, display_database_target, format_bytes,
    sanitize_database_error, validate_postgres_url,
};

use crate::build_app_menus;
use crate::i18n::{I18n, Locale, LocalePreference, current_locale, current_preference};
use crate::sheets::{
    DatabaseBackendMode, McpBinaryStatus, McpClientTarget, McpTransportPreset, SettingsForm,
    SettingsSection, WorkspaceEditorForm, build_claude_code_cli_command, build_mcp_config_snippet,
    build_mcp_http_launch_command, resolve_teabloom_mcp_binary,
};
use crate::theme;

use super::{
    BackendKind, BannerKind, BannerMessage, CheckForUpdates, CloseSettings, DbBackend,
    OpenChangelog,
    LoadingPhase, OpenSettings, ToggleCommandPalette, UndoManager, UpdaterPhase, WorkspaceView,
    download_percentage,
};

impl WorkspaceView {
    pub fn open_settings_page(
        &mut self,
        section: SettingsSection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.reload_workspace_registry();
        if let Some(existing) = &mut self.settings_page {
            existing.section = section;
            existing.notice = None;
            cx.notify();
            return;
        }
        let current_url = match &self.db {
            DbBackend::Ready { core, .. } => core
                .connection_uri()
                .map(ToOwned::to_owned)
                .or_else(|| self.url_override.clone()),
            _ => self.url_override.clone(),
        };
        self.active_sheet = None;
        self.close_column_popovers(cx);
        self.settings_page = Some(SettingsForm::new(
            section,
            current_url.as_deref(),
            self.global_actor_name.as_deref(),
            window,
            cx,
        ));
        self.check_mcp_binary_status(window, cx);
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    pub fn open_new_workspace_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_settings_page(SettingsSection::Workspaces, window, cx);
        if let Some(settings) = &mut self.settings_page {
            settings.workspaces.confirm_delete_id = None;
            settings.workspaces.editor = Some(WorkspaceEditorForm::new(None, window, cx));
        }
        cx.notify();
    }

    pub(super) fn save_global_actor_name(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let raw = match &self.settings_page {
            Some(s) => s
                .workspaces
                .global_actor_input
                .read(cx)
                .value()
                .trim()
                .to_string(),
            None => return,
        };
        let opt = (!raw.is_empty()).then_some(raw.as_str());
        let locale = current_locale(cx);
        match TeabloomConfig::save_actor_name(opt) {
            Ok(_) => {
                self.global_actor_name = opt.map(str::to_string);
                if let Some(s) = &mut self.settings_page {
                    s.notice = Some(locale.ws_actor_saved_notice(opt));
                }
                // Apply updated actor attribution immediately to active backend.
                if self.is_postgres_connected() {
                    self.connect_postgres(window, cx);
                } else if let DbBackend::Ready {
                    kind: BackendKind::Demo { reason },
                    ..
                } = &self.db
                {
                    let reason = reason.clone();
                    let banner = self.banner.clone().unwrap_or(BannerMessage {
                        kind: BannerKind::Info,
                        text: locale.ws_actor_saved_notice(opt),
                    });
                    self.fallback_to_demo(reason, banner, cx);
                }
            }
            Err(err) => {
                if let Some(s) = &mut self.settings_page {
                    s.notice = Some(locale.settings_conn_save_failed(&err.to_string()));
                }
            }
        }
        cx.notify();
    }

    pub(super) fn test_workspace_editor_connection(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let raw_url = match self
            .settings_page
            .as_ref()
            .and_then(|s| s.workspaces.editor.as_ref())
        {
            Some(ed) => ed.url_input.read(cx).value().trim().to_string(),
            None => return,
        };
        let validated_url = match validate_postgres_url(&raw_url) {
            Ok(u) => u,
            Err(err) => {
                if let Some(ed) = self
                    .settings_page
                    .as_mut()
                    .and_then(|s| s.workspaces.editor.as_mut())
                {
                    ed.error = Some(err.to_string());
                    ed.test_status = None;
                }
                cx.notify();
                return;
            }
        };

        let locale = current_locale(cx);
        if let Some(ed) = self
            .settings_page
            .as_mut()
            .and_then(|s| s.workspaces.editor.as_mut())
        {
            ed.testing = true;
            ed.error = None;
            ed.test_status = Some(locale.status_connecting().to_string());
        }
        cx.notify();

        let test_url = validated_url.clone();
        let rx = self.tokio.spawn(async move {
            let store = PgStore::connect(&test_url).await?;
            store.run_migrations().await?;
            Ok::<_, CoreError>(())
        });

        cx.spawn_in(window, async move |weak, cx| {
            let res = rx.await;
            let _ = weak.update(cx, |this, cx| {
                let locale = current_locale(cx);
                if let Some(ed) = this
                    .settings_page
                    .as_mut()
                    .and_then(|s| s.workspaces.editor.as_mut())
                {
                    ed.testing = false;
                    match res {
                        Ok(Ok(())) => {
                            ed.error = None;
                            ed.test_status = Some(locale.ws_test_ok().to_string());
                        }
                        Ok(Err(err)) => {
                            let safe = sanitize_database_error(&err.to_string(), &validated_url);
                            ed.test_status = None;
                            ed.error = Some(locale.settings_conn_failed(&safe));
                        }
                        Err(_) => {
                            ed.test_status = None;
                            ed.error = Some(locale.settings_conn_worker_stopped().to_string());
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn save_workspace_editor(
        &mut self,
        switch_after: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (editing_id, name, url, actor) = match self
            .settings_page
            .as_ref()
            .and_then(|s| s.workspaces.editor.as_ref())
        {
            Some(ed) => (
                ed.editing_id.clone(),
                ed.name_input.read(cx).value().trim().to_string(),
                ed.url_input.read(cx).value().trim().to_string(),
                ed.actor_input.read(cx).value().trim().to_string(),
            ),
            None => return,
        };

        let mut reg = TeabloomConfig::load_workspace_registry();
        let saved = match reg.upsert_workspace(
            editing_id.as_deref(),
            &name,
            &url,
            (!actor.is_empty()).then_some(actor.as_str()),
            switch_after,
        ) {
            Ok(profile) => profile,
            Err(err) => {
                if let Some(ed) = self
                    .settings_page
                    .as_mut()
                    .and_then(|s| s.workspaces.editor.as_mut())
                {
                    ed.error = Some(err.to_string());
                }
                cx.notify();
                return;
            }
        };

        let locale = current_locale(cx);
        if let Err(err) = reg.save_workspace_state() {
            if let Some(ed) = self
                .settings_page
                .as_mut()
                .and_then(|s| s.workspaces.editor.as_mut())
            {
                ed.error = Some(locale.settings_conn_save_failed(&err.to_string()));
            }
            cx.notify();
            return;
        }

        let was_active = self.active_workspace_id.as_deref() == Some(saved.id.as_str());
        self.workspaces = reg.effective_workspaces();
        self.active_workspace_id = reg.active_workspace().map(|w| w.id);
        self.global_actor_name = reg.actor_name;

        if let Some(s) = &mut self.settings_page {
            s.workspaces.editor = None;
            s.notice = Some(locale.ws_saved_notice(&saved.name));
        }

        if switch_after || was_active {
            self.switch_workspace(saved.id, window, cx);
        }
        cx.notify();
    }

    pub(super) fn delete_workspace_profile(
        &mut self,
        workspace_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let deleted_name = self
            .workspaces
            .iter()
            .find(|w| w.id == workspace_id)
            .map(|w| w.name.clone())
            .unwrap_or_else(|| workspace_id.clone());
        let was_active = self.active_workspace_id.as_deref() == Some(workspace_id.as_str());

        let mut reg = TeabloomConfig::load_workspace_registry();
        reg.ensure_migrated_workspaces();
        let next_active = match reg.delete_workspace(&workspace_id) {
            Ok(next) => next,
            Err(err) => {
                if let Some(s) = &mut self.settings_page {
                    s.notice = Some(err.to_string());
                    s.workspaces.confirm_delete_id = None;
                }
                cx.notify();
                return;
            }
        };

        let locale = current_locale(cx);
        if let Err(err) = reg.save_workspace_state() {
            if let Some(s) = &mut self.settings_page {
                s.notice = Some(locale.settings_conn_save_failed(&err.to_string()));
                s.workspaces.confirm_delete_id = None;
            }
            cx.notify();
            return;
        }

        self.workspaces = reg.effective_workspaces();
        self.active_workspace_id = reg.active_workspace().map(|w| w.id);
        if let Some(s) = &mut self.settings_page {
            s.workspaces.confirm_delete_id = None;
            if s.workspaces
                .editor
                .as_ref()
                .and_then(|e| e.editing_id.as_deref())
                == Some(workspace_id.as_str())
            {
                s.workspaces.editor = None;
            }
            s.notice = Some(locale.ws_deleted_notice(&deleted_name));
        }

        if was_active {
            if let Some(next) = next_active {
                self.switch_workspace(next.id, window, cx);
            } else {
                // No remaining workspaces: cleanly disconnect, clear caches, fall back to Demo
                // and surface Welcome screen.
                self._realtime_task = None;
                self.live_sync_active = false;
                self.connect_seq = self.connect_seq.wrapping_add(1);
                self.table_load_seq = self.table_load_seq.wrapping_add(1);
                self.url_override = None;
                self.table_cache.clear();
                self.undo = UndoManager::new();
                let notice = locale.ws_deleted_notice(&deleted_name);
                self.fallback_to_demo(
                    notice.clone(),
                    BannerMessage {
                        kind: BannerKind::Info,
                        text: notice,
                    },
                    cx,
                );
                self.settings_page = None;
                self.open_welcome_screen(window, cx);
            }
        }
        cx.notify();
    }

    pub(super) fn check_mcp_binary_status(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(settings) = &mut self.settings_page {
            settings.mcp.status = McpBinaryStatus::Checking;
        }
        cx.notify();

        let rx = self.tokio.spawn(async move {
            let Some(path) = resolve_teabloom_mcp_binary() else {
                return McpBinaryStatus::NotFound;
            };
            let path_str = path.to_string_lossy().to_string();
            let output = tokio::task::spawn_blocking(move || {
                std::process::Command::new(&path).arg("--version").output()
            })
            .await
            .ok()
            .and_then(|res| res.ok());
            let version = match output {
                Some(out) if out.status.success() => {
                    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    if text.is_empty() {
                        "teabloom-mcp".to_string()
                    } else {
                        text
                    }
                }
                _ => "teabloom-mcp".to_string(),
            };
            McpBinaryStatus::Found {
                path: path_str,
                version,
            }
        });

        cx.spawn_in(window, async move |weak, cx| {
            if let Ok(status) = rx.await {
                let _ = weak.update(cx, |this, cx| {
                    if let Some(settings) = &mut this.settings_page {
                        settings.mcp.status = status;
                    }
                    cx.notify();
                });
            }
        })
        .detach();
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

        if let Some(pal) = &self.command_palette {
            pal.input.update(cx, |input, cx| {
                input.set_placeholder(locale.palette_placeholder(), window, cx);
            });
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

    pub(super) fn set_theme_preference(
        &mut self,
        pref: crate::theme::ThemePreference,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        crate::theme::apply_theme_preference(pref, Some(window), cx);
        let config_val = match pref {
            crate::theme::ThemePreference::System => None,
            _ => Some(pref.as_config_str()),
        };
        if let Err(err) = TeabloomConfig::save_theme_preference(config_val) {
            tracing::warn!("Failed to persist theme preference: {err}");
        }
        self.table_state.update(cx, |table, cx| table.refresh(cx));
        self.dock_area.update(cx, |_, cx| cx.notify());
        window.refresh();
        cx.notify();
    }

    pub fn toggle_dark_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = if cx.theme().is_dark() {
            crate::theme::ThemePreference::Light
        } else {
            crate::theme::ThemePreference::Dark
        };
        self.set_theme_preference(next, window, cx);
    }

    pub(super) fn submit_connection_settings(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let raw_url = match &self.settings_page {
            Some(settings) => match settings.connection.backend_mode {
                DatabaseBackendMode::Sqlite => {
                    let raw = settings
                        .connection
                        .sqlite_path_input
                        .read(cx)
                        .value()
                        .trim()
                        .to_string();
                    if raw.is_empty() {
                        String::new()
                    } else if raw == "sqlite::memory:" || raw.starts_with("sqlite://") {
                        raw
                    } else {
                        format!("sqlite://{raw}")
                    }
                }
                DatabaseBackendMode::Postgres => settings
                    .connection
                    .url_input
                    .read(cx)
                    .value()
                    .trim()
                    .to_string(),
            },
            None => return,
        };
        let cfg = TeabloomConfig {
            database_url: raw_url,
            ..Default::default()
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
            if TeabloomConfig::is_sqlite_url(&test_url) {
                let _store = SqliteStore::connect(&test_url).await?;
            } else {
                let store = PgStore::connect(&test_url).await?;
                // Lightweight round-trip check before persisting credentials.
                store.run_migrations().await?;
            }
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
                            ..Default::default()
                        };
                        match save_cfg.save_to_default_path() {
                            Ok(_saved_path) => {
                                this.reload_workspace_registry();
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
                            let safe = sanitize_database_error(&err.to_string(), &validated_url);
                            settings.connection.error = Some(locale.settings_conn_failed(&safe));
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

        let is_persistent = self.is_persistent_backend();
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

        let db_dot_color = if is_persistent {
            live_color
        } else if is_offline_cached || is_connecting {
            warn_color
        } else {
            theme.muted_foreground.opacity(0.45)
        };

        let nav_items: [(SettingsSection, IconName, &str); 8] = [
            (
                SettingsSection::General,
                IconName::SlidersHorizontal,
                locale.settings_nav_general(),
            ),
            (
                SettingsSection::Workspaces,
                IconName::Database,
                locale.settings_nav_workspaces(),
            ),
            (
                SettingsSection::Database,
                IconName::Database,
                locale.settings_nav_database(),
            ),
            (
                SettingsSection::Storage,
                IconName::Paperclip,
                locale.settings_nav_storage(),
            ),
            (
                SettingsSection::Mcp,
                IconName::Settings2,
                locale.settings_nav_mcp(),
            ),
            (
                SettingsSection::Plugins,
                IconName::Puzzle,
                locale.settings_nav_plugins(),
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
            SettingsSection::Workspaces => (
                locale.settings_nav_workspaces(),
                locale.settings_workspaces_subtitle(),
            ),
            SettingsSection::Database => (
                locale.settings_nav_database(),
                locale.settings_database_subtitle(),
            ),
            SettingsSection::Storage => (
                locale.settings_nav_storage(),
                locale.settings_storage_subtitle(),
            ),
            SettingsSection::Mcp => (locale.settings_nav_mcp(), locale.settings_mcp_subtitle()),
            SettingsSection::Plugins => (
                locale.settings_nav_plugins(),
                locale.settings_plugins_subtitle(),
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
            SettingsSection::Workspaces => {
                self.render_settings_workspaces(settings, locale, cx)
            }
            SettingsSection::Database => {
                self.render_settings_database(settings, db_dot_color, locale, cx)
            }
            SettingsSection::Storage => self.render_settings_storage(settings, locale, cx),
            SettingsSection::Mcp => self.render_settings_mcp(settings, locale, cx),
            SettingsSection::Plugins => self.render_settings_plugins(locale, cx),
            SettingsSection::Workspace => self.render_settings_workspace(settings, locale, cx),
            SettingsSection::Developer => self.render_settings_developer(settings, locale, cx),
        };

        h_flex()
            .key_context("TeabloomSettings")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &ToggleCommandPalette, window, cx| {
                this.toggle_command_palette(window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenSettings, window, cx| {
                this.close_settings_page(window, cx);
            }))
            .on_action(cx.listener(|this, _: &CloseSettings, window, cx| {
                this.close_settings_page(window, cx);
            }))
            .on_action(cx.listener(|this, _: &CheckForUpdates, window, cx| {
                this.open_updater_and_check(window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenChangelog, window, cx| {
                this.open_changelog_modal(window, cx);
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
                                        .when(
                                            item_section == SettingsSection::General
                                                && self.updater.has_attention_badge(),
                                            |el| {
                                                el.child(
                                                    div()
                                                        .w(px(6.0))
                                                        .h(px(6.0))
                                                        .rounded(px(3.0))
                                                        .bg(theme.primary),
                                                )
                                            },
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
                                    .child(format!("Teabloom v{}", current_app_version())),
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
        let shortcuts: [(&str, &str); 22] = if cfg!(target_os = "macos") {
            [
                (locale.shortcut_command_palette(), "⌘K"),
                (locale.shortcut_new_row(), "⌘N"),
                (locale.shortcut_new_child(), "⇧⌘N"),
                (locale.shortcut_edit_cell(), "Enter / F2"),
                (locale.shortcut_toggle_expand(), "Space"),
                (locale.shortcut_select_rows_click(), "⌘Click / ⇧Click"),
                (locale.shortcut_select_range_keys(), "⇧↑ / ⇧↓"),
                (locale.shortcut_toggle_row_select(), "⇧Space"),
                (locale.shortcut_select_all(), "⌘A"),
                (locale.shortcut_clear_selection(), "Esc"),
                (locale.shortcut_copy_selection(), "⌘C"),
                (locale.shortcut_paste_selection(), "⌘V"),
                (locale.shortcut_duplicate_rows(), "⌘D"),
                (locale.shortcut_undo_redo(), "⌘Z / ⇧⌘Z"),
                (locale.shortcut_indent_outdent(), "⌘] / ⌘["),
                (locale.shortcut_move_row(), "⌥↑ / ⌥↓"),
                (locale.shortcut_delete_row(), "⌘⌫ / Del"),
                (locale.shortcut_focus_filter(), "⌘F"),
                (locale.shortcut_refresh_table(), "⌘R"),
                (locale.shortcut_expand_collapse_all(), "⇧⌘E / ⇧⌘C"),
                (locale.shortcut_toggle_left_sidebar(), "⌘B / ⌥⌘B"),
                (locale.shortcut_open_settings(), "⌘,"),
            ]
        } else {
            [
                (locale.shortcut_command_palette(), "Ctrl+K"),
                (locale.shortcut_new_row(), "Ctrl+N"),
                (locale.shortcut_new_child(), "Ctrl+Shift+N"),
                (locale.shortcut_edit_cell(), "Enter / F2"),
                (locale.shortcut_toggle_expand(), "Space"),
                (locale.shortcut_select_rows_click(), "Ctrl+Click / Shift+Click"),
                (locale.shortcut_select_range_keys(), "Shift+↑ / Shift+↓"),
                (locale.shortcut_toggle_row_select(), "Shift+Space"),
                (locale.shortcut_select_all(), "Ctrl+A"),
                (locale.shortcut_clear_selection(), "Esc"),
                (locale.shortcut_copy_selection(), "Ctrl+C"),
                (locale.shortcut_paste_selection(), "Ctrl+V"),
                (locale.shortcut_duplicate_rows(), "Ctrl+D"),
                (locale.shortcut_undo_redo(), "Ctrl+Z / Ctrl+Y"),
                (locale.shortcut_indent_outdent(), "Ctrl+] / Ctrl+["),
                (locale.shortcut_move_row(), "Alt+↑ / Alt+↓"),
                (locale.shortcut_delete_row(), "Ctrl+Backspace / Del"),
                (locale.shortcut_focus_filter(), "Ctrl+F"),
                (locale.shortcut_refresh_table(), "Ctrl+R"),
                (locale.shortcut_expand_collapse_all(), "Ctrl+Shift+E / C"),
                (locale.shortcut_toggle_left_sidebar(), "Ctrl+B / Ctrl+Alt+B"),
                (locale.shortcut_open_settings(), "Ctrl+,"),
            ]
        };

        let theme_pref = crate::theme::current_theme_preference(cx);
        let theme_options = [
            (crate::theme::ThemePreference::System, locale.theme_follow_system()),
            (crate::theme::ThemePreference::Light, locale.theme_light()),
            (crate::theme::ThemePreference::Dark, locale.theme_dark()),
        ];

        v_flex()
            .w_full()
            .gap_6()
            .child(self.render_settings_update_card(locale, cx))
            .child(
                v_flex()
                    .w_full()
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(border_color)
                    .bg(card_bg)
                    .px_4()
                    .py_3()
                    .gap_3()
                    .child(
                        v_flex()
                            .gap(px(2.0))
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        Icon::new(IconName::Leaf)
                                            .size(px(14.0))
                                            .text_color(muted),
                                    )
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(fg)
                                            .child(locale.settings_onboarding_heading()),
                                    ),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(locale.settings_onboarding_desc()),
                            ),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Button::new("settings-open-welcome-btn")
                                    .small()
                                    .outline()
                                    .icon(IconName::Leaf)
                                    .label(locale.settings_btn_open_welcome())
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_welcome_screen(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("settings-replay-guide-btn")
                                    .small()
                                    .outline()
                                    .icon(IconName::ListChecks)
                                    .label(locale.settings_btn_replay_guide())
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.start_onboarding(window, cx);
                                    })),
                            ),
                    ),
            )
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
                            .border_b_1()
                            .border_color(border_color)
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
                                                Icon::new(IconName::Moon)
                                                    .size(px(14.0))
                                                    .text_color(muted),
                                            )
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                    .text_color(fg)
                                                    .child(locale.settings_appearance_heading()),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted)
                                            .child(locale.settings_appearance_desc()),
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
                                    .children(theme_options.into_iter().enumerate().map(
                                        |(i, (opt, lbl))| {
                                            let selected = theme_pref == opt;
                                            div()
                                                .id(("settings-theme", i))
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
                                                        this.set_theme_preference(opt, window, cx);
                                                    },
                                                ))
                                                .child(lbl)
                                        },
                                    )),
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

    fn render_settings_update_card(&self, locale: Locale, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let is_dark = theme.is_dark();
        let card_bg = theme.sidebar.opacity(0.42);
        let border_color = theme.border;
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let live_color = theme::live_accent(is_dark);
        let warn_color = theme::warning_color(is_dark);
        let err_color = theme::error_color(is_dark);

        let cur_ver = current_app_version();
        let last_checked_str = self.updater.formatted_last_checked(locale);
        let channel = self.updater.channel;
        let auto_check = self.updater.auto_check_enabled;
        let busy_transfer = self.updater.is_busy_transfer();
        let is_checking = matches!(self.updater.phase, UpdaterPhase::Checking);

        let can_install = self
            .updater
            .capability
            .as_ref()
            .is_some_and(|c| c.can_install_in_place());
        let cap_hint = self
            .updater
            .capability
            .as_ref()
            .and_then(|c| locale.update_capability_hint(c));

        let release_url = match &self.updater.phase {
            UpdaterPhase::UpdateAvailable { manifest }
            | UpdaterPhase::Downloading { manifest, .. }
            | UpdaterPhase::Verifying { manifest }
            | UpdaterPhase::ReadyToRestart { manifest, .. } => manifest.release_url.clone(),
            UpdaterPhase::Error { release_url, .. } => release_url.clone(),
            _ => channel.default_releases_url().to_string(),
        };
        let release_url_for_btn = release_url.clone();

        let status_body: Option<AnyElement> = match &self.updater.phase {
            UpdaterPhase::Idle => None,
            UpdaterPhase::Checking => Some(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_2()
                    .child(Spinner::new().xsmall().color(theme.primary))
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(locale.update_status_checking()),
                    )
                    .into_any_element(),
            ),
            UpdaterPhase::UpToDate {
                current_version, ..
            } => Some(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .size(px(7.0))
                            .rounded(px(4.0))
                            .bg(live_color),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(live_color)
                            .child(locale.update_status_up_to_date(current_version)),
                    )
                    .into_any_element(),
            ),
            UpdaterPhase::UpdateAvailable { manifest } => {
                let size_label = manifest
                    .assets
                    .current_platform()
                    .map(|a| format_bytes(a.size_bytes));
                let notes = manifest.notes_summary.trim().to_string();
                let ver = manifest.version.clone();
                Some(
                    v_flex()
                        .w_full()
                        .gap_2()
                        .p_3()
                        .rounded(px(8.0))
                        .bg(theme.primary.opacity(0.08))
                        .border_1()
                        .border_color(theme.primary.opacity(0.28))
                        .child(
                            h_flex()
                                .w_full()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            Icon::new(IconName::ArrowUp)
                                                .size(px(13.0))
                                                .text_color(theme.primary),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                .text_color(fg)
                                                .child(locale.update_status_available(&ver)),
                                        ),
                                )
                                .when_some(size_label, |el, sz| {
                                    el.child(div().text_xs().text_color(muted).child(sz))
                                }),
                        )
                        .when(!notes.is_empty(), |el| {
                            el.child(div().text_xs().text_color(muted).child(notes))
                        })
                        .into_any_element(),
                )
            }
            UpdaterPhase::Downloading {
                received_bytes,
                total_bytes,
                ..
            } => {
                let pct = download_percentage(*received_bytes, *total_bytes);
                let rec_s = format_bytes(*received_bytes);
                let tot_s = total_bytes.map(format_bytes);
                let label = locale.update_status_downloading(&rec_s, tot_s.as_deref(), pct);
                let fill_ratio = pct.unwrap_or(0) as f32 / 100.0;
                Some(
                    v_flex()
                        .w_full()
                        .gap_2()
                        .p_3()
                        .rounded(px(8.0))
                        .bg(theme.secondary.opacity(0.5))
                        .border_1()
                        .border_color(border_color)
                        .child(
                            h_flex()
                                .w_full()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_2()
                                        .child(Spinner::new().xsmall().color(theme.primary))
                                        .child(div().text_xs().text_color(fg).child(label)),
                                ),
                        )
                        .child(
                            div()
                                .w_full()
                                .h(px(6.0))
                                .rounded(px(3.0))
                                .bg(theme.border)
                                .overflow_hidden()
                                .child(
                                    div()
                                        .h_full()
                                        .w(gpui_kit::relative(fill_ratio))
                                        .rounded(px(3.0))
                                        .bg(theme.primary),
                                ),
                        )
                        .into_any_element(),
                )
            }
            UpdaterPhase::Verifying { .. } => Some(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_2()
                    .child(Spinner::new().xsmall().color(theme.primary))
                    .child(
                        div()
                            .text_xs()
                            .text_color(fg)
                            .child(locale.update_status_verifying()),
                    )
                    .into_any_element(),
            ),
            UpdaterPhase::ReadyToRestart { manifest, .. } => Some(
                h_flex()
                    .w_full()
                    .p_3()
                    .gap_2()
                    .items_center()
                    .rounded(px(8.0))
                    .bg(live_color.opacity(0.10))
                    .border_1()
                    .border_color(live_color.opacity(0.32))
                    .child(
                        Icon::new(IconName::Check)
                            .size(px(14.0))
                            .text_color(live_color),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .text_color(fg)
                            .child(locale.update_status_ready_to_restart(&manifest.version)),
                    )
                    .into_any_element(),
            ),
            UpdaterPhase::Installing { version } => Some(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_2()
                    .child(Spinner::new().xsmall().color(theme.primary))
                    .child(
                        div()
                            .text_xs()
                            .text_color(fg)
                            .child(locale.update_status_installing(version)),
                    )
                    .into_any_element(),
            ),
            UpdaterPhase::Error {
                kind, status_code, ..
            } => Some(
                div()
                    .w_full()
                    .px_3()
                    .py_2()
                    .rounded(px(6.0))
                    .bg(err_color.opacity(0.10))
                    .border_1()
                    .border_color(err_color.opacity(0.28))
                    .text_xs()
                    .text_color(err_color)
                    .child(locale.format_update_error(*kind, *status_code))
                    .into_any_element(),
            ),
        };

        let primary_action: AnyElement = match &self.updater.phase {
            UpdaterPhase::UpdateAvailable { .. } => {
                if can_install {
                    Button::new("btn-settings-update-download")
                        .small()
                        .primary()
                        .icon(IconName::Download)
                        .label(locale.btn_download_update())
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.start_update_download(window, cx);
                        }))
                        .into_any_element()
                } else {
                    Button::new("btn-settings-update-recheck-avail")
                        .small()
                        .outline()
                        .icon(IconName::RefreshCw)
                        .label(locale.btn_check_updates())
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.check_for_updates(true, window, cx);
                        }))
                        .into_any_element()
                }
            }
            UpdaterPhase::Downloading { .. } => Button::new("btn-settings-update-cancel")
                .small()
                .outline()
                .icon(IconName::Close)
                .label(locale.btn_cancel_download())
                .on_click(cx.listener(|this, _, _, cx| {
                    this.cancel_update_download(cx);
                }))
                .into_any_element(),
            UpdaterPhase::Verifying { .. } | UpdaterPhase::Installing { .. } => {
                Button::new("btn-settings-update-busy")
                    .small()
                    .outline()
                    .loading(true)
                    .disabled(true)
                    .label(locale.btn_check_updates())
                    .into_any_element()
            }
            UpdaterPhase::ReadyToRestart { .. } => Button::new("btn-settings-update-restart")
                .small()
                .primary()
                .icon(IconName::RefreshCw)
                .label(locale.btn_restart_to_update())
                .on_click(cx.listener(|this, _, window, cx| {
                    this.restart_and_apply_update(window, cx);
                }))
                .into_any_element(),
            UpdaterPhase::Error { .. } => Button::new("btn-settings-update-retry")
                .small()
                .outline()
                .icon(IconName::RefreshCw)
                .label(locale.btn_retry_update())
                .on_click(cx.listener(|this, _, window, cx| {
                    this.check_for_updates(true, window, cx);
                }))
                .into_any_element(),
            UpdaterPhase::Idle | UpdaterPhase::Checking | UpdaterPhase::UpToDate { .. } => {
                Button::new("btn-settings-update-check")
                    .small()
                    .outline()
                    .icon(IconName::RefreshCw)
                    .loading(is_checking)
                    .disabled(is_checking)
                    .label(locale.btn_check_updates())
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.check_for_updates(true, window, cx);
                    }))
                    .into_any_element()
            }
        };

        let channel_options = [
            (
                UpdateChannel::Stable,
                locale.update_channel_name(UpdateChannel::Stable),
            ),
            (
                UpdateChannel::Nightly,
                locale.update_channel_name(UpdateChannel::Nightly),
            ),
        ];
        let auto_options = [
            (true, locale.settings_update_toggle_on()),
            (false, locale.settings_update_toggle_off()),
        ];
        let notice = self.updater.notice.clone();

        v_flex()
            .w_full()
            .rounded(px(10.0))
            .border_1()
            .border_color(border_color)
            .bg(card_bg)
            // Header + status + actions
            .child(
                v_flex()
                    .w_full()
                    .p_4()
                    .gap_3()
                    .child(
                        v_flex()
                            .w_full()
                            .gap_3()
                            .child(
                                v_flex()
                                    .w_full()
                                    .min_w_0()
                                    .gap(px(2.0))
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                Icon::new(IconName::Download)
                                                    .size(px(14.0))
                                                    .text_color(muted),
                                            )
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                    .text_color(fg)
                                                    .child(locale.settings_update_heading()),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .w_full()
                                            .text_xs()
                                            .text_color(muted)
                                            .child(locale.settings_update_desc()),
                                    )
                                    .child(
                                        h_flex()
                                            .w_full()
                                            .flex_wrap()
                                            .items_center()
                                            .gap_2()
                                            .pt(px(2.0))
                                            .text_xs()
                                            .text_color(muted)
                                            .child(locale.settings_update_current_version(cur_ver))
                                            .child("·")
                                            .child(
                                                locale
                                                    .settings_update_last_checked(&last_checked_str),
                                            ),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .w_full()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_2()
                                    .child(primary_action)
                                    .child(
                                        Button::new("btn-settings-view-changelog")
                                            .small()
                                            .ghost()
                                            .icon(IconName::FileText)
                                            .label(locale.btn_view_changelog())
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.open_changelog_modal(window, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("btn-settings-update-open-github")
                                            .small()
                                            .ghost()
                                            .icon(IconName::ArrowUpRight)
                                            .label(locale.btn_open_github_releases())
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.open_update_release_url(
                                                    &release_url_for_btn,
                                                    cx,
                                                );
                                            })),
                                    ),
                            ),
                    )
                    .children(status_body)
                    .when_some(notice, |el, msg| {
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
                                .child(msg),
                        )
                    })
                    .when_some(cap_hint, |el, hint| {
                        el.child(
                            div()
                                .px_3()
                                .py_2()
                                .rounded(px(6.0))
                                .bg(theme.secondary.opacity(0.55))
                                .border_1()
                                .border_color(border_color)
                                .text_xs()
                                .text_color(muted)
                                .child(hint),
                        )
                    }),
            )
            // Channel switcher (1B: Stable / Nightly)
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
                                    .child(locale.settings_update_channel_label()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(locale.settings_update_channel_desc()),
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
                            .children(channel_options.into_iter().enumerate().map(
                                |(i, (opt, lbl))| {
                                    let selected = channel == opt;
                                    div()
                                        .id(("settings-update-channel", i))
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
                                        .when(!busy_transfer, |el| el.cursor_pointer())
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.set_update_channel(opt, window, cx);
                                        }))
                                        .child(lbl)
                                },
                            )),
                    ),
            )
            // Startup auto-check toggle (2A: 5s delay, 24h throttle)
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
                                    .child(locale.settings_update_auto_check_label()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(locale.settings_update_auto_check_desc()),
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
                            .children(auto_options.into_iter().enumerate().map(
                                |(i, (opt, lbl))| {
                                    let selected = auto_check == opt;
                                    div()
                                        .id(("settings-update-auto", i))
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
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.set_auto_check_updates(opt, cx);
                                        }))
                                        .child(lbl)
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
        let backend_mode = conn.backend_mode;
        let testing = conn.testing;
        let error_text = conn.error.clone();
        let status_text = conn.status.clone();
        let env_override = conn.env_override_active;

        let is_pg = self.is_postgres_connected();
        let sqlite_name = self.sqlite_display_name().map(ToOwned::to_owned);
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
        let db_status_label: String = if let Some(ref filename) = sqlite_name {
            locale.settings_sqlite_status_connected(filename)
        } else if is_pg {
            locale
                .settings_pg_status_connected(self.live_sync_active)
                .to_string()
        } else if is_offline_cached {
            locale.settings_pg_status_offline().to_string()
        } else if is_connecting {
            locale.settings_pg_status_connecting().to_string()
        } else {
            locale.settings_pg_status_demo().to_string()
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
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(fg)
                                            .child(locale.settings_db_mode_label()),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .child(
                                                Button::new("btn-db-mode-sqlite")
                                                    .small()
                                                    .icon(IconName::HardDrive)
                                                    .label(locale.settings_db_mode_sqlite())
                                                    .when(
                                                        backend_mode == DatabaseBackendMode::Sqlite,
                                                        |b| b.primary(),
                                                    )
                                                    .when(
                                                        backend_mode != DatabaseBackendMode::Sqlite,
                                                        |b| b.outline(),
                                                    )
                                                    .disabled(testing)
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        if let Some(s) = &mut this.settings_page {
                                                            s.connection.backend_mode =
                                                                DatabaseBackendMode::Sqlite;
                                                            s.connection.error = None;
                                                            cx.notify();
                                                        }
                                                    })),
                                            )
                                            .child(
                                                Button::new("btn-db-mode-postgres")
                                                    .small()
                                                    .icon(IconName::Database)
                                                    .label(locale.settings_db_mode_postgres())
                                                    .when(
                                                        backend_mode
                                                            == DatabaseBackendMode::Postgres,
                                                        |b| b.primary(),
                                                    )
                                                    .when(
                                                        backend_mode
                                                            != DatabaseBackendMode::Postgres,
                                                        |b| b.outline(),
                                                    )
                                                    .disabled(testing)
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        if let Some(s) = &mut this.settings_page {
                                                            s.connection.backend_mode =
                                                                DatabaseBackendMode::Postgres;
                                                            s.connection.error = None;
                                                            cx.notify();
                                                        }
                                                    })),
                                            ),
                                    ),
                            )
                            .when(backend_mode == DatabaseBackendMode::Sqlite, |el| {
                                el.child(
                                    v_flex()
                                        .w_full()
                                        .gap_1()
                                        .child(
                                            h_flex()
                                                .w_full()
                                                .items_center()
                                                .justify_between()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                        .text_color(fg)
                                                        .child(locale.settings_sqlite_path_label()),
                                                )
                                                .child(
                                                    Button::new("btn-sqlite-reset-default")
                                                        .xsmall()
                                                        .ghost()
                                                        .disabled(testing)
                                                        .label(locale.settings_sqlite_reset_default())
                                                        .on_click(cx.listener(
                                                            |this, _, window, cx| {
                                                                if let (Some(s), Some(def)) = (
                                                                    &this.settings_page,
                                                                    TeabloomConfig::default_sqlite_path(),
                                                                ) {
                                                                    let val = def
                                                                        .to_string_lossy()
                                                                        .to_string();
                                                                    s.connection
                                                                        .sqlite_path_input
                                                                        .update(cx, |inp, cx| {
                                                                            inp.set_value(
                                                                                &val, window, cx,
                                                                            );
                                                                        });
                                                                }
                                                            },
                                                        )),
                                                ),
                                        )
                                        .child(
                                            div().w_full().child(
                                                Input::new(&conn.sqlite_path_input).small(),
                                            ),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(muted)
                                                .child(locale.settings_sqlite_hint(&cfg_path)),
                                        ),
                                )
                            })
                            .when(backend_mode == DatabaseBackendMode::Postgres, |el| {
                                el.child(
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
                            })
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
        let is_pg = self.is_persistent_backend();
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

    fn render_settings_mcp(
        &self,
        settings: &SettingsForm,
        locale: Locale,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let is_dark = theme.is_dark();
        let border_color = theme.border;
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let mono_font = theme.mono_font_family.clone();
        let live_color = theme::live_accent(is_dark);
        let warn_color = theme::warning_color(is_dark);

        let client = settings.mcp.client;
        let transport = settings.mcp.transport;
        let status = settings.mcp.status.clone();
        let notice = settings.notice.clone();

        let resolved_bin = match &status {
            McpBinaryStatus::Found { path, .. } => path.clone(),
            _ => "teabloom-mcp".to_string(),
        };

        let snippet = build_mcp_config_snippet(client, transport, &resolved_bin);
        let snippet_for_copy = snippet.clone();
        let cli_cmd = (client == McpClientTarget::ClaudeCode
            && transport == McpTransportPreset::Stdio)
            .then(|| build_claude_code_cli_command(&resolved_bin));
        let http_cmd = (transport == McpTransportPreset::Http)
            .then(|| build_mcp_http_launch_command(&resolved_bin));

        let is_checking = matches!(status, McpBinaryStatus::Checking);

        v_flex()
            .w_full()
            .gap_5()
            // Card 1: MCP Server Binary Status
            .child(
                v_flex()
                    .w_full()
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(border_color)
                    .bg(theme.sidebar.opacity(0.4))
                    .overflow_hidden()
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
                                    .gap(px(4.0))
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                    .text_color(fg)
                                                    .child(locale.settings_mcp_binary_heading()),
                                            )
                                            .child(match &status {
                                                McpBinaryStatus::Checking => h_flex()
                                                    .items_center()
                                                    .gap_1()
                                                    .child(
                                                        Spinner::new()
                                                            .xsmall()
                                                            .color(theme.primary),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(muted)
                                                            .child(locale.settings_mcp_checking()),
                                                    )
                                                    .into_any_element(),
                                                McpBinaryStatus::Found { version, .. } => h_flex()
                                                    .items_center()
                                                    .gap_1()
                                                    .px_2()
                                                    .py(px(1.0))
                                                    .rounded(px(99.0))
                                                    .bg(live_color.opacity(0.14))
                                                    .child(
                                                        div()
                                                            .size(px(6.0))
                                                            .rounded(px(3.0))
                                                            .bg(live_color),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(live_color)
                                                            .child(
                                                                locale.settings_mcp_found(version),
                                                            ),
                                                    )
                                                    .into_any_element(),
                                                McpBinaryStatus::NotFound => h_flex()
                                                    .items_center()
                                                    .gap_1()
                                                    .px_2()
                                                    .py(px(1.0))
                                                    .rounded(px(99.0))
                                                    .bg(warn_color.opacity(0.14))
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(warn_color)
                                                            .child(locale.settings_mcp_not_found()),
                                                    )
                                                    .into_any_element(),
                                            }),
                                    )
                                    .child(match &status {
                                        McpBinaryStatus::Found { path, .. } => div()
                                            .text_xs()
                                            .font_family(mono_font.clone())
                                            .text_color(muted)
                                            .child(path.clone()),
                                        McpBinaryStatus::NotFound => div()
                                            .text_xs()
                                            .text_color(muted)
                                            .child(locale.settings_mcp_build_hint()),
                                        McpBinaryStatus::Checking => div()
                                            .text_xs()
                                            .text_color(muted)
                                            .child(locale.settings_mcp_checking()),
                                    }),
                            )
                            .child(
                                Button::new("btn-settings-mcp-recheck")
                                    .small()
                                    .outline()
                                    .icon(IconName::RefreshCw)
                                    .disabled(is_checking)
                                    .label(locale.settings_mcp_recheck())
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.check_mcp_binary_status(window, cx);
                                    })),
                            ),
                    ),
            )
            // Card 2: Client Configuration Snippet
            .child(
                v_flex()
                    .w_full()
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(border_color)
                    .bg(theme.sidebar.opacity(0.4))
                    .overflow_hidden()
                    .child(
                        v_flex()
                            .w_full()
                            .p_4()
                            .gap_3()
                            .child(
                                h_flex()
                                    .w_full()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(fg)
                                            .child(locale.settings_mcp_client_heading()),
                                    )
                                    .child(
                                        Button::new("btn-settings-mcp-copy")
                                            .small()
                                            .primary()
                                            .label(locale.settings_mcp_copy())
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.write_to_clipboard(
                                                    gpui_kit::ClipboardItem::new_string(
                                                        snippet_for_copy.clone(),
                                                    ),
                                                );
                                                let loc = current_locale(cx);
                                                if let Some(s) = &mut this.settings_page {
                                                    s.notice =
                                                        Some(loc.settings_mcp_copied().to_string());
                                                }
                                                cx.notify();
                                            })),
                                    ),
                            )
                            // Client + Transport selectors
                            .child(
                                h_flex()
                                    .w_full()
                                    .items_center()
                                    .justify_between()
                                    .gap_3()
                                    .child(
                                        h_flex().gap_1().children(
                                            [
                                                McpClientTarget::Delta,
                                                McpClientTarget::ClaudeCode,
                                                McpClientTarget::Cursor,
                                            ]
                                            .into_iter()
                                            .enumerate()
                                            .map(|(i, target)| {
                                                let active = client == target;
                                                let mut btn = Button::new(("mcp-client", i))
                                                    .xsmall()
                                                    .label(target.label());
                                                btn = if active {
                                                    btn.primary()
                                                } else {
                                                    btn.outline()
                                                };
                                                btn.on_click(cx.listener(move |this, _, _, cx| {
                                                    if let Some(s) = &mut this.settings_page {
                                                        s.mcp.client = target;
                                                        s.notice = None;
                                                    }
                                                    cx.notify();
                                                }))
                                            }),
                                        ),
                                    )
                                    .child(
                                        h_flex().gap_1().children(
                                            [
                                                (
                                                    McpTransportPreset::Stdio,
                                                    locale.settings_mcp_transport_stdio(),
                                                ),
                                                (
                                                    McpTransportPreset::Http,
                                                    locale.settings_mcp_transport_http(),
                                                ),
                                            ]
                                            .into_iter()
                                            .enumerate()
                                            .map(|(i, (preset, label))| {
                                                let active = transport == preset;
                                                let mut btn = Button::new(("mcp-transport", i))
                                                    .xsmall()
                                                    .label(label);
                                                btn = if active {
                                                    btn.primary()
                                                } else {
                                                    btn.outline()
                                                };
                                                btn.on_click(cx.listener(move |this, _, _, cx| {
                                                    if let Some(s) = &mut this.settings_page {
                                                        s.mcp.transport = preset;
                                                        s.notice = None;
                                                    }
                                                    cx.notify();
                                                }))
                                            }),
                                        ),
                                    ),
                            )
                            // JSON Code Preview
                            .child(
                                div()
                                    .w_full()
                                    .p_3()
                                    .rounded(px(6.0))
                                    .border_1()
                                    .border_color(border_color)
                                    .bg(theme.background)
                                    .font_family(mono_font.clone())
                                    .text_xs()
                                    .text_color(fg)
                                    .child(snippet),
                            )
                            // Optional Claude Code CLI command
                            .when_some(cli_cmd, |el, cmd| {
                                let cmd_copy = cmd.clone();
                                el.child(
                                    v_flex()
                                        .w_full()
                                        .gap_1()
                                        .child(
                                            h_flex()
                                                .items_center()
                                                .justify_between()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(muted)
                                                        .child(locale.settings_mcp_cli_hint_label()),
                                                )
                                                .child(
                                                    Button::new("btn-settings-mcp-copy-cli")
                                                        .xsmall()
                                                        .outline()
                                                        .label(locale.settings_mcp_copy_cmd())
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                cx.write_to_clipboard(
                                                                    gpui_kit::ClipboardItem::new_string(
                                                                        cmd_copy.clone(),
                                                                    ),
                                                                );
                                                                let loc = current_locale(cx);
                                                                if let Some(s) =
                                                                    &mut this.settings_page
                                                                {
                                                                    s.notice = Some(
                                                                        loc.settings_mcp_copied()
                                                                            .to_string(),
                                                                    );
                                                                }
                                                                cx.notify();
                                                            },
                                                        )),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .w_full()
                                                .px_3()
                                                .py_2()
                                                .rounded(px(6.0))
                                                .border_1()
                                                .border_color(border_color)
                                                .bg(theme.background)
                                                .font_family(mono_font.clone())
                                                .text_xs()
                                                .text_color(fg)
                                                .child(cmd),
                                        ),
                                )
                            })
                            // Optional HTTP server launch command
                            .when_some(http_cmd, |el, cmd| {
                                let cmd_copy = cmd.clone();
                                el.child(
                                    v_flex()
                                        .w_full()
                                        .gap_1()
                                        .child(
                                            h_flex()
                                                .items_center()
                                                .justify_between()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(muted)
                                                        .child(locale.settings_mcp_http_cmd_label()),
                                                )
                                                .child(
                                                    Button::new("btn-settings-mcp-copy-http")
                                                        .xsmall()
                                                        .outline()
                                                        .label(locale.settings_mcp_copy_cmd())
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                cx.write_to_clipboard(
                                                                    gpui_kit::ClipboardItem::new_string(
                                                                        cmd_copy.clone(),
                                                                    ),
                                                                );
                                                                let loc = current_locale(cx);
                                                                if let Some(s) =
                                                                    &mut this.settings_page
                                                                {
                                                                    s.notice = Some(
                                                                        loc.settings_mcp_copied()
                                                                            .to_string(),
                                                                    );
                                                                }
                                                                cx.notify();
                                                            },
                                                        )),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .w_full()
                                                .px_3()
                                                .py_2()
                                                .rounded(px(6.0))
                                                .border_1()
                                                .border_color(border_color)
                                                .bg(theme.background)
                                                .font_family(mono_font.clone())
                                                .text_xs()
                                                .text_color(fg)
                                                .child(cmd),
                                        ),
                                )
                            })
                            // Security invariant note
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(locale.settings_mcp_security_note()),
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

    fn save_storage_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let locale = current_locale(cx);
        let Some(settings) = &self.settings_page else {
            return;
        };
        if settings.storage.env_override_active {
            return;
        }
        let cfg = settings.storage.build_config(cx);
        let validated = match cfg.validated() {
            Ok(v) => v,
            Err(err) => {
                if let Some(settings) = &mut self.settings_page {
                    settings.storage.error = Some(err.to_string());
                    settings.storage.status = None;
                }
                cx.notify();
                return;
            }
        };

        let cfg_bg = validated.clone();
        let rx = self.tokio.spawn(async move {
            tokio::task::spawn_blocking(move || TeabloomConfig::save_storage_config(&cfg_bg))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
            Ok::<(), String>(())
        });

        let saved_msg = locale.settings_storage_saved().to_string();
        cx.spawn_in(window, async move |weak, cx| {
            let res = rx.await;
            let _ = weak.update(cx, |this, cx| {
                match res {
                    Ok(Ok(())) => {
                        this.storage_config = Some(validated);
                        this.attachment_thumb_paths.clear();
                        if let Some(settings) = &mut this.settings_page {
                            settings.storage.error = None;
                            settings.storage.status = Some(saved_msg);
                        }
                    }
                    Ok(Err(err)) => {
                        if let Some(settings) = &mut this.settings_page {
                            settings.storage.error = Some(err);
                            settings.storage.status = None;
                        }
                    }
                    Err(err) => {
                        if let Some(settings) = &mut this.settings_page {
                            settings.storage.error = Some(err.to_string());
                            settings.storage.status = None;
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn clear_storage_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let locale = current_locale(cx);
        if self
            .settings_page
            .as_ref()
            .is_some_and(|s| s.storage.env_override_active)
        {
            return;
        }

        let rx = self.tokio.spawn(async move {
            tokio::task::spawn_blocking(TeabloomConfig::clear_storage_config)
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
            Ok::<(), String>(())
        });

        let cleared_msg = locale.settings_storage_cleared().to_string();
        cx.spawn_in(window, async move |weak, cx| {
            let res = rx.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                match res {
                    Ok(Ok(())) => {
                        this.storage_config = None;
                        this.attachment_thumb_paths.clear();
                        if let Some(settings) = &mut this.settings_page {
                            settings.storage.clear_inputs(window, cx);
                            settings.storage.status = Some(cleared_msg);
                        }
                    }
                    Ok(Err(err)) => {
                        if let Some(settings) = &mut this.settings_page {
                            settings.storage.error = Some(err);
                            settings.storage.status = None;
                        }
                    }
                    Err(err) => {
                        if let Some(settings) = &mut this.settings_page {
                            settings.storage.error = Some(err.to_string());
                            settings.storage.status = None;
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn test_storage_connection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let locale = current_locale(cx);
        let Some(settings) = &mut self.settings_page else {
            return;
        };
        if settings.storage.testing {
            return;
        }
        let cfg = settings.storage.build_config(cx);
        let validated = match cfg.validated() {
            Ok(v) => v,
            Err(err) => {
                settings.storage.error = Some(err.to_string());
                settings.storage.status = None;
                cx.notify();
                return;
            }
        };
        settings.storage.testing = true;
        settings.storage.error = None;
        settings.storage.status = None;
        cx.notify();

        let ok_msg = locale.settings_storage_test_ok().to_string();
        let rx = self.tokio.spawn(async move {
            let s3 = S3ObjectStore::new(validated).map_err(|e| e.to_string())?;
            s3.head_bucket().await.map_err(|e| e.to_string())
        });

        cx.spawn_in(window, async move |weak, cx| {
            let res = rx.await;
            let _ = weak.update(cx, |this, cx| {
                if let Some(settings) = &mut this.settings_page {
                    settings.storage.testing = false;
                    match res {
                        Ok(Ok(())) => {
                            settings.storage.error = None;
                            settings.storage.status = Some(ok_msg);
                        }
                        Ok(Err(err)) => {
                            settings.storage.error = Some(err);
                            settings.storage.status = None;
                        }
                        Err(err) => {
                            settings.storage.error = Some(err.to_string());
                            settings.storage.status = None;
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn render_settings_storage(
        &self,
        settings: &SettingsForm,
        locale: Locale,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let border_color = theme.border;
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let card_bg = theme.secondary.opacity(0.32);
        let st = &settings.storage;
        let readonly = st.env_override_active;
        let testing = st.testing;

        v_flex()
            .gap(px(16.0))
            .when(readonly, |el| {
                el.child(
                    div()
                        .px_3()
                        .py_2()
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(theme.warning.opacity(0.5))
                        .bg(theme.warning.opacity(0.12))
                        .text_xs()
                        .text_color(fg)
                        .child(locale.settings_storage_env_notice()),
                )
            })
            .child(
                v_flex()
                    .p(px(16.0))
                    .gap(px(12.0))
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(border_color)
                    .bg(card_bg)
                    .child(
                        v_flex()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(fg)
                                    .child(locale.settings_storage_endpoint()),
                            )
                            .child(Input::new(&st.endpoint_input).small().disabled(readonly)),
                    )
                    .child(
                        h_flex()
                            .gap(px(12.0))
                            .child(
                                v_flex()
                                    .flex_1()
                                    .gap(px(4.0))
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(fg)
                                            .child(locale.settings_storage_region()),
                                    )
                                    .child(Input::new(&st.region_input).small().disabled(readonly)),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .gap(px(4.0))
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(fg)
                                            .child(locale.settings_storage_bucket()),
                                    )
                                    .child(Input::new(&st.bucket_input).small().disabled(readonly)),
                            ),
                    )
                    .child(
                        v_flex()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(fg)
                                    .child(locale.settings_storage_prefix()),
                            )
                            .child(Input::new(&st.prefix_input).small().disabled(readonly)),
                    )
                    .child(
                        h_flex()
                            .gap(px(12.0))
                            .child(
                                v_flex()
                                    .flex_1()
                                    .gap(px(4.0))
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(fg)
                                            .child(locale.settings_storage_access_key()),
                                    )
                                    .child(
                                        Input::new(&st.access_key_input).small().disabled(readonly),
                                    ),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .gap(px(4.0))
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(fg)
                                            .child(locale.settings_storage_secret_key()),
                                    )
                                    .child(
                                        Input::new(&st.secret_key_input)
                                            .small()
                                            .mask_toggle()
                                            .disabled(readonly),
                                    ),
                            ),
                    )
                    .child(
                        Checkbox::new("storage-path-style")
                            .checked(st.path_style)
                            .disabled(readonly)
                            .label(locale.settings_storage_path_style())
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                if let Some(settings) = &mut this.settings_page {
                                    settings.storage.path_style = *checked;
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        h_flex()
                            .gap(px(8.0))
                            .pt(px(4.0))
                            .items_center()
                            .child(
                                Button::new("storage-save-btn")
                                    .small()
                                    .primary()
                                    .disabled(readonly || testing)
                                    .label(locale.settings_storage_btn_save())
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.save_storage_settings(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("storage-test-btn")
                                    .small()
                                    .outline()
                                    .disabled(testing)
                                    .label(if testing {
                                        locale.settings_storage_btn_testing()
                                    } else {
                                        locale.settings_storage_btn_test()
                                    })
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.test_storage_connection(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("storage-clear-btn")
                                    .small()
                                    .ghost()
                                    .disabled(readonly || testing)
                                    .label(locale.settings_storage_btn_clear())
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.clear_storage_settings(window, cx);
                                    })),
                            )
                            .when(testing, |el| el.child(Spinner::new().xsmall())),
                    )
                    .when_some(st.error.clone(), |el, err| {
                        el.child(
                            div()
                                .px_3()
                                .py_2()
                                .rounded(px(6.0))
                                .border_1()
                                .border_color(theme.danger.opacity(0.45))
                                .bg(theme.danger.opacity(0.1))
                                .text_xs()
                                .text_color(theme.danger)
                                .child(err),
                        )
                    })
                    .when_some(st.status.clone(), |el, ok| {
                        el.child(
                            div()
                                .px_3()
                                .py_2()
                                .rounded(px(6.0))
                                .border_1()
                                .border_color(theme.success.opacity(0.45))
                                .bg(theme.success.opacity(0.1))
                                .text_xs()
                                .text_color(fg)
                                .child(ok),
                        )
                    })
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(locale.settings_storage_security_hint()),
                    ),
            )
            .into_any_element()
    }

    fn render_settings_workspaces(
        &self,
        settings: &SettingsForm,
        locale: Locale,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let is_dark = theme.is_dark();
        let border_color = theme.border;
        let card_bg = theme.sidebar.opacity(0.45);
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let mono_font = theme.mono_font_family.clone();
        let live_color = theme::live_accent(is_dark);
        let warn_color = theme::warning_color(is_dark);
        let err_color = theme::error_color(is_dark);

        let notice = settings.notice.clone();
        let confirm_delete_id = settings.workspaces.confirm_delete_id.clone();
        let active_id = self.active_workspace_id.clone();
        let env_override = self.env_url_override_active;
        let global_actor_input = settings.workspaces.global_actor_input.clone();

        let mut root = v_flex().w_full().gap_4();

        // 1. ENV override notice banner (when DATABASE_URL env var is active)
        if env_override {
            root = root.child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .items_center()
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(warn_color.opacity(0.5))
                    .bg(warn_color.opacity(0.1))
                    .child(
                        Icon::new(IconName::TriangleAlert)
                            .size(px(14.0))
                            .text_color(warn_color),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(fg)
                            .child(locale.ws_switcher_env_notice()),
                    ),
            );
        }

        // 2. Global Operator Identity (Audit Attribution) card
        root = root.child(
            v_flex()
                .w_full()
                .p_4()
                .gap_3()
                .rounded(px(8.0))
                .border_1()
                .border_color(border_color)
                .bg(card_bg)
                .child(
                    v_flex()
                        .gap_1()
                        .child(
                            div()
                                .text_sm()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(fg)
                                .child(locale.ws_actor_heading()),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child(locale.ws_actor_desc()),
                        ),
                )
                .child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .gap_2()
                        .child(div().flex_1().child(Input::new(&global_actor_input).small()))
                        .child(
                            Button::new("ws-save-global-actor")
                                .small()
                                .outline()
                                .label(locale.ws_actor_save_btn())
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.save_global_actor_name(window, cx);
                                })),
                        ),
                ),
        );

        // 3. Workspace Profiles list card
        let mut profiles_card = v_flex()
            .w_full()
            .p_4()
            .gap_3()
            .rounded(px(8.0))
            .border_1()
            .border_color(border_color)
            .bg(card_bg)
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(fg)
                            .child(locale.ws_profiles_heading()),
                    )
                    .child(
                        Button::new("ws-add-new-btn")
                            .xsmall()
                            .primary()
                            .icon(IconName::Plus)
                            .label(locale.ws_btn_add_new())
                            .on_click(cx.listener(|this, _, window, cx| {
                                if let Some(s) = &mut this.settings_page {
                                    s.workspaces.confirm_delete_id = None;
                                    s.workspaces.editor =
                                        Some(WorkspaceEditorForm::new(None, window, cx));
                                }
                                cx.notify();
                            })),
                    ),
            );

        if self.workspaces.is_empty() {
            profiles_card = profiles_card.child(
                div()
                    .py_3()
                    .text_xs()
                    .text_color(muted)
                    .child(locale.ws_profiles_empty()),
            );
        } else {
            let mut list = v_flex().w_full().gap_2();
            for (idx, ws) in self.workspaces.iter().enumerate() {
                let is_active = !env_override && active_id.as_deref() == Some(ws.id.as_str());
                let is_confirming_delete = confirm_delete_id.as_deref() == Some(ws.id.as_str());
                let target = display_database_target(&ws.database_url);
                let ws_id_switch = ws.id.clone();
                let ws_clone_edit = ws.clone();
                let ws_id_del = ws.id.clone();
                let ws_id_confirm = ws.id.clone();
                let ws_name_for_confirm = ws.name.clone();

                let mut row_card = v_flex()
                    .w_full()
                    .p_3()
                    .gap_2()
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(if is_active {
                        live_color.opacity(0.6)
                    } else {
                        border_color
                    })
                    .bg(theme.background)
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_1()
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                    .text_color(fg)
                                                    .child(ws.name.clone()),
                                            )
                                            .child(
                                                div()
                                                    .px(px(6.0))
                                                    .py(px(1.0))
                                                    .rounded(px(4.0))
                                                    .bg(theme.secondary)
                                                    .text_xs()
                                                    .text_color(muted)
                                                    .child(locale.ws_kind_postgres()),
                                            )
                                            .when(is_active, |el| {
                                                el.child(
                                                    div()
                                                        .px(px(6.0))
                                                        .py(px(1.0))
                                                        .rounded(px(4.0))
                                                        .bg(live_color.opacity(0.16))
                                                        .text_xs()
                                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                        .text_color(live_color)
                                                        .child(locale.ws_active_badge()),
                                                )
                                            }),
                                    )
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_family(mono_font.clone())
                                                    .text_color(muted)
                                                    .child(target),
                                            )
                                            .when_some(ws.actor_name.clone(), |el, actor| {
                                                el.child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(muted)
                                                        .child(format!("· {actor}")),
                                                )
                                            }),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_1()
                                    .when(!is_active, |el| {
                                        el.child(
                                            Button::new(("ws-switch", idx))
                                                .xsmall()
                                                .primary()
                                                .label(locale.ws_btn_switch())
                                                .on_click(cx.listener(move |this, _, window, cx| {
                                                    this.switch_workspace(
                                                        ws_id_switch.clone(),
                                                        window,
                                                        cx,
                                                    );
                                                })),
                                        )
                                    })
                                    .child(
                                        Button::new(("ws-edit", idx))
                                            .xsmall()
                                            .outline()
                                            .icon(IconName::Pencil)
                                            .label(locale.ws_btn_edit())
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                if let Some(s) = &mut this.settings_page {
                                                    s.workspaces.confirm_delete_id = None;
                                                    s.workspaces.editor = Some(
                                                        WorkspaceEditorForm::new(
                                                            Some(&ws_clone_edit),
                                                            window,
                                                            cx,
                                                        ),
                                                    );
                                                }
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new(("ws-del", idx))
                                            .xsmall()
                                            .ghost()
                                            .icon(IconName::Trash)
                                            .label(locale.ws_btn_delete())
                                            .on_click(cx.listener(move |this, _, _window, cx| {
                                                if let Some(s) = &mut this.settings_page {
                                                    s.workspaces.confirm_delete_id =
                                                        Some(ws_id_del.clone());
                                                }
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    );

                if is_confirming_delete {
                    row_card = row_card.child(
                        v_flex()
                            .w_full()
                            .mt_1()
                            .p_2()
                            .gap_2()
                            .rounded(px(6.0))
                            .border_1()
                            .border_color(err_color.opacity(0.5))
                            .bg(err_color.opacity(0.08))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(fg)
                                    .child(locale.ws_delete_confirm_title(&ws_name_for_confirm)),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(locale.ws_delete_confirm_note()),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        Button::new(("ws-del-confirm", idx))
                                            .xsmall()
                                            .danger()
                                            .label(locale.ws_delete_confirm_btn())
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.delete_workspace_profile(
                                                    ws_id_confirm.clone(),
                                                    window,
                                                    cx,
                                                );
                                            })),
                                    )
                                    .child(
                                        Button::new(("ws-del-cancel", idx))
                                            .xsmall()
                                            .outline()
                                            .label(locale.btn_cancel())
                                            .on_click(cx.listener(|this, _, _window, cx| {
                                                if let Some(s) = &mut this.settings_page {
                                                    s.workspaces.confirm_delete_id = None;
                                                }
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    );
                }

                list = list.child(row_card);
            }
            profiles_card = profiles_card.child(list);
        }

        root = root.child(profiles_card);

        // 4. Create / Edit Workspace form (shown when creating or editing a profile)
        if let Some(ed) = &settings.workspaces.editor {
            let form_title = match &ed.editing_id {
                Some(id) => {
                    let existing_name = self
                        .workspaces
                        .iter()
                        .find(|w| &w.id == id)
                        .map(|w| w.name.as_str())
                        .unwrap_or(id.as_str());
                    locale.ws_form_edit_title(existing_name)
                }
                None => locale.ws_form_create_title().to_string(),
            };
            let testing = ed.testing;
            let test_status = ed.test_status.clone();
            let err_msg = ed.error.clone();
            let name_input = ed.name_input.clone();
            let url_input = ed.url_input.clone();
            let actor_input = ed.actor_input.clone();

            root = root.child(
                v_flex()
                    .w_full()
                    .p_4()
                    .gap_3()
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(theme.primary.opacity(0.6))
                    .bg(card_bg)
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(fg)
                            .child(form_title),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .child(div().text_xs().text_color(muted).child(locale.ws_field_name()))
                            .child(Input::new(&name_input).small()),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .child(div().text_xs().text_color(muted).child(locale.ws_field_url()))
                            .child(Input::new(&url_input).small().mask_toggle()),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(locale.ws_field_actor()),
                            )
                            .child(Input::new(&actor_input).small()),
                    )
                    .when_some(test_status, |el, msg| {
                        el.child(div().text_xs().text_color(live_color).child(msg))
                    })
                    .when_some(err_msg, |el, msg| {
                        el.child(div().text_xs().text_color(err_color).child(msg))
                    })
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Button::new("ws-form-test")
                                    .small()
                                    .outline()
                                    .disabled(testing)
                                    .label(locale.ws_btn_test_connection())
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.test_workspace_editor_connection(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("ws-form-save")
                                    .small()
                                    .outline()
                                    .disabled(testing)
                                    .label(locale.ws_btn_save())
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.save_workspace_editor(false, window, cx);
                                    })),
                            )
                            .child(
                                Button::new("ws-form-save-switch")
                                    .small()
                                    .primary()
                                    .disabled(testing)
                                    .label(locale.ws_btn_save_and_switch())
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.save_workspace_editor(true, window, cx);
                                    })),
                            )
                            .child(
                                Button::new("ws-form-cancel")
                                    .small()
                                    .ghost()
                                    .label(locale.btn_cancel())
                                    .on_click(cx.listener(|this, _, _window, cx| {
                                        if let Some(s) = &mut this.settings_page {
                                            s.workspaces.editor = None;
                                        }
                                        cx.notify();
                                    })),
                            ),
                    ),
            );
        }

        root.when_some(notice, |el, msg| {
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
