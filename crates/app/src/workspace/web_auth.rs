#![cfg(target_family = "wasm")]

use std::collections::HashMap;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, Styled as _, Subscription, Window, div, px,
};
use teabloom_core::{
    CoreError, CoreService, FormulaEngine, RemoteHttpStore, WORKSPACE_WIDGETS_LAYOUT_NAME,
    WorkspaceWidgetsConfig,
};

use crate::i18n::{I18n, Locale, LocalePreference, current_locale};
use crate::web_platform::{
    WebAuthStatus, WebLoginError, check_auth_me, post_auth_login, post_auth_logout, save_web_pref,
    sync_ime_from_input_state,
};

use super::{
    BackendKind, BannerKind, BannerMessage, CachedTable, DEFAULT_LAYOUT_NAME, DbBackend,
    LoadingPhase, WorkspaceView,
};

pub(super) struct WebLoginState {
    pub password_input: Entity<InputState>,
    pub submitting: bool,
    pub error: Option<String>,
    pub _subscription: Subscription,
}

impl WorkspaceView {
    pub(super) fn open_web_login(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let placeholder = current_locale(cx).web_login_password_placeholder();
        let password_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(placeholder)
                .masked(true)
        });
        let sub = cx.subscribe_in(
            &password_input,
            window,
            |this, _state, event, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.submit_web_login(window, cx);
                }
            },
        );
        password_input.update(cx, |state, cx| {
            state.focus(window, cx);
        });
        self.loading_phase = LoadingPhase::Idle;
        self.web_login = Some(WebLoginState {
            password_input,
            submitting: false,
            error: None,
            _subscription: sub,
        });
        cx.notify();
    }

    pub(super) fn start_web_remote_boot(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.connect_seq = self.connect_seq.wrapping_add(1);
        let connect_seq = self.connect_seq;
        self.loading_phase = LoadingPhase::ConnectingInitial {
            source_label: current_locale(cx).status_web_remote().to_string(),
        };
        cx.notify();

        let rx = self.tokio.spawn(async move { check_auth_me().await });
        cx.spawn_in(window, async move |weak, cx| {
            let res = rx.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                if this.connect_seq != connect_seq {
                    return;
                }
                match res {
                    Ok(Ok(WebAuthStatus::Authenticated)) => {
                        this.connect_web_remote_store(window, cx);
                    }
                    Ok(Ok(WebAuthStatus::Unauthenticated)) => {
                        this.open_web_login(window, cx);
                    }
                    Ok(Ok(WebAuthStatus::ServerError(404))) => {
                        // Server running without auth middleware (e.g. loopback dev mode):
                        // connect directly to `/api/v1`.
                        this.connect_web_remote_store(window, cx);
                    }
                    Ok(Ok(WebAuthStatus::ServerError(code))) => {
                        this.loading_phase = LoadingPhase::Idle;
                        this.banner = Some(BannerMessage {
                            kind: BannerKind::Error,
                            text: current_locale(cx)
                                .web_login_error_network(&format!("HTTP {code}")),
                        });
                        this.open_web_login(window, cx);
                    }
                    Ok(Err(err)) => {
                        this.loading_phase = LoadingPhase::Idle;
                        this.banner = Some(BannerMessage {
                            kind: BannerKind::Error,
                            text: current_locale(cx).web_login_error_network(&err),
                        });
                        cx.notify();
                    }
                    Err(_) => {}
                }
            });
        })
        .detach();
    }

    pub(super) fn submit_web_login(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let password = {
            let Some(login) = &mut self.web_login else {
                return;
            };
            if login.submitting {
                return;
            }
            let pwd = login.password_input.read(cx).value().to_string();
            login.submitting = true;
            login.error = None;
            pwd
        };
        cx.notify();

        let rx = self.tokio.spawn(async move { post_auth_login(&password).await });
        cx.spawn_in(window, async move |weak, cx| {
            let res = rx.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                let locale = current_locale(cx);
                match res {
                    Ok(Ok(())) => {
                        this.web_login = None;
                        this.banner = None;
                        this.connect_web_remote_store(window, cx);
                    }
                    Ok(Err(err)) => {
                        let msg = match err {
                            WebLoginError::InvalidCredentials => {
                                locale.web_login_error_invalid().to_string()
                            }
                            WebLoginError::RateLimited => {
                                locale.web_login_error_rate_limited().to_string()
                            }
                            WebLoginError::Server(code, detail) => {
                                if detail.is_empty() {
                                    locale.web_login_error_network(&format!("HTTP {code}"))
                                } else {
                                    locale.web_login_error_network(&format!("HTTP {code}: {detail}"))
                                }
                            }
                            WebLoginError::Network(detail) => {
                                locale.web_login_error_network(&detail)
                            }
                        };
                        if let Some(login) = &mut this.web_login {
                            login.submitting = false;
                            login.error = Some(msg);
                        }
                        cx.notify();
                    }
                    Err(_) => {
                        if let Some(login) = &mut this.web_login {
                            login.submitting = false;
                        }
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub fn web_logout(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self._realtime_task = None;
        self.live_sync_active = false;
        self.tables.clear();
        self.table_cache.clear();
        self.active_table_name.clear();
        self.views_by_table.clear();
        self.active_view_id_by_table.clear();
        self.settings_page = None;
        self.active_sheet = None;
        self.tokio.spawn_detached(async move {
            let _ = post_auth_logout().await;
        });
        self.open_web_login(window, cx);
    }

    pub(super) fn connect_web_remote_store(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.connect_seq = self.connect_seq.wrapping_add(1);
        let connect_seq = self.connect_seq;
        let locale = current_locale(cx);
        self.loading_phase = LoadingPhase::ConnectingInitial {
            source_label: locale.status_web_remote().to_string(),
        };
        cx.notify();

        let rx = self.tokio.spawn(async move {
            let store = RemoteHttpStore::same_origin()?;
            let core = Arc::new(CoreService::new(Arc::new(store), FormulaEngine::new()));
            let tables = core.list_tables().await?;
            let target_table = tables.first().map(|t| t.name.clone());

            let empty_refs = HashMap::new();
            let snapshot_fut = async {
                match &target_table {
                    Some(name) => core
                        .load_evaluated_snapshot_with_cache(name, &empty_refs)
                        .await
                        .map(Some),
                    None => Ok(None),
                }
            };
            let layout_fut = async {
                core.load_page_layout(DEFAULT_LAYOUT_NAME)
                    .await
                    .ok()
                    .flatten()
                    .map(|p| p.dock_state_json)
            };
            let widgets_fut = async {
                core.load_page_layout(WORKSPACE_WIDGETS_LAYOUT_NAME)
                    .await
                    .ok()
                    .flatten()
                    .map(|p| p.dock_state_json)
            };
            let views_fut = async {
                match &target_table {
                    Some(name) => core.list_views(name).await.unwrap_or_default(),
                    None => Vec::new(),
                }
            };

            let (first_loaded_res, saved_layout, saved_widgets, first_views) =
                crate::runtime::join4(snapshot_fut, layout_fut, widgets_fut, views_fut).await;
            let first_loaded = first_loaded_res?;
            Ok::<_, CoreError>((
                core,
                tables,
                first_loaded,
                saved_layout,
                saved_widgets,
                first_views,
            ))
        });

        cx.spawn_in(window, async move |weak, cx| {
            let res = rx.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                if this.connect_seq != connect_seq {
                    return;
                }
                match res {
                    Ok(Ok((
                        core,
                        tables,
                        first_loaded,
                        saved_layout,
                        saved_widgets,
                        first_views,
                    ))) => {
                        this.set_db(DbBackend::Ready {
                            core: core.clone(),
                            kind: BackendKind::Remote,
                            cache_key: None,
                        });
                        this.tables = tables;
                        this.loading_phase = LoadingPhase::Idle;
                        this.web_login = None;
                        this.banner = None;
                        this.widgets_config = saved_widgets
                            .as_ref()
                            .and_then(|v| serde_json::from_value(v.clone()).ok())
                            .unwrap_or_else(WorkspaceWidgetsConfig::default);

                        if let Some(loaded) = first_loaded {
                            let active_name = loaded.snapshot.schema.name.clone();
                            this.active_table_name = active_name.clone();
                            this.table_cache.insert(
                                active_name.clone(),
                                CachedTable {
                                    snapshot: loaded.snapshot.clone(),
                                    dirty: false,
                                },
                            );
                            this.apply_loaded_snapshot(
                                loaded.snapshot,
                                loaded.ref_index,
                                loaded.ref_schemas,
                                None,
                                cx,
                            );
                            if !first_views.is_empty() {
                                let first_id = first_views[0].id;
                                this.views_by_table
                                    .insert(active_name.clone(), first_views);
                                this.active_view_id_by_table
                                    .insert(active_name, first_id);
                                this.apply_active_view_to_grid(cx);
                                this.maybe_reevaluate_active_filter_formula(cx);
                            }
                        } else {
                            this.apply_empty_tables_state(cx);
                        }

                        if let Some(layout_json) = saved_layout {
                            this.cached_layout = Some(layout_json.clone());
                            this.restore_saved_layout(layout_json, window, cx);
                        }

                        this.start_realtime_listener(core, window, cx);
                        cx.notify();
                    }
                    Ok(Err(err)) => {
                        let msg = err.to_string();
                        let lower = msg.to_ascii_lowercase();
                        if lower.contains("401")
                            || lower.contains("unauthorized")
                            || lower.contains("authentication required")
                        {
                            this.open_web_login(window, cx);
                            return;
                        }
                        this.loading_phase = LoadingPhase::Idle;
                        this.banner = Some(BannerMessage {
                            kind: BannerKind::Error,
                            text: current_locale(cx).web_login_error_network(&msg),
                        });
                        cx.notify();
                    }
                    Err(_) => {
                        this.loading_phase = LoadingPhase::Idle;
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub(super) fn render_web_login_overlay(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let login = self.web_login.as_ref()?;
        sync_ime_from_input_state(&login.password_input, window, cx);

        let locale = current_locale(cx);
        let theme = cx.theme();
        let next_locale = match locale {
            Locale::En => LocalePreference::ZhCn,
            Locale::ZhCn => LocalePreference::En,
        };
        let lang_label = match locale {
            Locale::En => "中文",
            Locale::ZhCn => "EN",
        };

        Some(
            div()
                .id("web-login-overlay")
                .size_full()
                .bg(theme.background)
                .flex()
                .items_center()
                .justify_center()
                .child(
                    v_flex()
                        .w(px(380.0))
                        .p(px(28.0))
                        .gap(px(16.0))
                        .bg(theme.popover)
                        .border_1()
                        .border_color(theme.border)
                        .rounded(px(12.0))
                        .child(
                            h_flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(
                                            Icon::new(IconName::Leaf)
                                                .size(px(20.0))
                                                .text_color(theme.primary),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(17.0))
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(theme.foreground)
                                                .child(locale.web_login_title()),
                                        ),
                                )
                                .child(
                                    Button::new("web-login-lang-toggle")
                                        .xsmall()
                                        .ghost()
                                        .label(lang_label)
                                        .on_click(cx.listener(move |_, _, _, cx| {
                                            save_web_pref("locale", next_locale.as_config_str());
                                            cx.set_global(I18n::with_preference(next_locale));
                                            cx.notify();
                                        })),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(12.5))
                                .text_color(theme.muted_foreground)
                                .child(locale.web_login_subtitle()),
                        )
                        .child(Input::new(&login.password_input).cleanable(false))
                        .when_some(login.error.clone(), |this, err| {
                            this.child(
                                div()
                                    .px(px(10.0))
                                    .py(px(8.0))
                                    .rounded(px(6.0))
                                    .bg(theme.danger.opacity(0.12))
                                    .border_1()
                                    .border_color(theme.danger.opacity(0.35))
                                    .text_size(px(12.0))
                                    .text_color(theme.danger)
                                    .child(err),
                            )
                        })
                        .child(
                            Button::new("web-login-submit")
                                .primary()
                                .w_full()
                                .disabled(login.submitting)
                                .label(if login.submitting {
                                    locale.web_login_submitting()
                                } else {
                                    locale.web_login_submit()
                                })
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.submit_web_login(window, cx);
                                })),
                        ),
                )
                .into_any_element(),
        )
    }

    /// Synchronize `gpui_platform_web`'s hidden IME `<textarea>` to whichever text input is
    /// currently focused inside the workspace so desktop CJK IME candidate popups track the caret.
    pub(super) fn sync_web_ime_cursor(&self, window: &Window, cx: &Context<Self>) {
        if sync_ime_from_input_state(&self.filter_input, window, cx) {
            return;
        }
        if let Some(palette) = &self.command_palette
            && sync_ime_from_input_state(&palette.input, window, cx)
        {
            return;
        }
        if let Some(fp) = &self.filter_panel {
            if sync_ime_from_input_state(&fp.formula_input, window, cx) {
                return;
            }
            for row in &fp.rows {
                if sync_ime_from_input_state(&row.value_input, window, cx)
                    || sync_ime_from_input_state(&row.value_end_input, window, cx)
                {
                    return;
                }
            }
        }
        let table = self.table_state.read(cx);
        let delegate = table.delegate();
        if let Some(input) = delegate.active_inline_input()
            && sync_ime_from_input_state(input, window, cx)
        {
            return;
        }
        if let Some(input) = delegate.quick_add_input()
            && sync_ime_from_input_state(input, window, cx)
        {
            return;
        }
        if let Some(input) = delegate.header_rename_input()
            && sync_ime_from_input_state(input, window, cx)
        {
            return;
        }
        let _ = (window, cx);
    }
}
