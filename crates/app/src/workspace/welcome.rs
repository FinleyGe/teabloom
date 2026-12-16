use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    spinner::Spinner,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FocusHandle, InteractiveElement as _, IntoElement, KeyDownEvent,
    ParentElement as _, StatefulInteractiveElement as _, Styled as _, Window, div, px,
};
use teabloom_core::{
    AuditContext, CoreError, TeabloomConfig, TemplateId, TemplateLocale, ViewDef, ViewType,
    all_template_specs, build_demo_template_snapshot, build_template_batch_ops,
    resolve_unique_table_name, template_spec,
};

use crate::i18n::{Locale, current_locale};
use crate::sheets::SettingsSection;
use crate::theme;

use super::cache::summarize_demo_tables;
use super::*;

pub const ONBOARDING_TOTAL_STEPS: usize = 4;

/// Launch mode cards rendered on the Welcome screen.
/// `LocalSqliteComingSoon` reserves the extension slot for P2-1b.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchModeSlot {
    ConnectPostgreSql,
    LocalSqliteComingSoon,
    DemoMode,
}

impl LaunchModeSlot {
    pub const ALL: [Self; 3] = [
        Self::ConnectPostgreSql,
        Self::LocalSqliteComingSoon,
        Self::DemoMode,
    ];
}

pub(super) struct WelcomeState {
    pub(super) focus_handle: FocusHandle,
    pub(super) creating_template: Option<TemplateId>,
}

#[derive(Debug, Clone)]
pub(super) struct OnboardingState {
    pub(super) step: usize,
    pub(super) focus_handle: FocusHandle,
}

fn to_template_locale(locale: Locale) -> TemplateLocale {
    match locale {
        Locale::En => TemplateLocale::En,
        Locale::ZhCn => TemplateLocale::ZhCn,
    }
}

fn template_icon(id: TemplateId) -> IconName {
    match id {
        TemplateId::Todo => IconName::ListChecks,
        TemplateId::Inventory => IconName::Table2,
        TemplateId::ProjectManagement => IconName::Calendar,
    }
}

fn view_type_badge_label(vtype: ViewType, locale: Locale) -> &'static str {
    match vtype {
        ViewType::TreeGrid => locale.view_type_tree(),
        ViewType::Grid => locale.view_type_flat(),
        ViewType::Kanban => locale.view_type_kanban(),
        ViewType::Gantt => locale.view_type_gantt(),
    }
}

impl WorkspaceView {
    pub(super) fn persist_welcome_dismissed(&self, dismissed: bool) {
        drop(self.tokio.spawn(async move {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = TeabloomConfig::save_welcome_dismissed(dismissed);
            })
            .await;
        }));
    }

    pub(super) fn persist_onboarding_completed(&self, completed: bool) {
        drop(self.tokio.spawn(async move {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = TeabloomConfig::save_onboarding_completed(completed);
            })
            .await;
        }));
    }

    pub fn open_welcome_screen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_active_edit(window, cx);
        self.close_column_popovers(cx);
        self.command_palette = None;
        self.settings_page = None;
        let focus_handle = cx.focus_handle();
        let focus_clone = focus_handle.clone();
        self.welcome_state = Some(WelcomeState {
            focus_handle,
            creating_template: None,
        });
        window.defer(cx, move |window, cx| {
            focus_clone.focus(window, cx);
        });
        cx.notify();
    }

    pub fn dismiss_welcome_screen(
        &mut self,
        maybe_start_onboarding: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.welcome_state = None;
        if !self.welcome_dismissed {
            self.welcome_dismissed = true;
            self.persist_welcome_dismissed(true);
        }
        if maybe_start_onboarding
            && !self.onboarding_completed
            && self.onboarding_state.is_none()
            && matches!(self.db, DbBackend::DemoInMemory { .. })
        {
            self.start_onboarding(window, cx);
            return;
        }
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    pub fn start_onboarding(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.welcome_state = None;
        self.settings_page = None;
        self.command_palette = None;
        let focus_handle = cx.focus_handle();
        self.onboarding_state = Some(OnboardingState {
            step: 0,
            focus_handle,
        });
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    pub fn finish_onboarding(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.onboarding_state = None;
        if !self.onboarding_completed {
            self.onboarding_completed = true;
            self.persist_onboarding_completed(true);
        }
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    pub fn next_onboarding_step(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let should_finish = self
            .onboarding_state
            .as_ref()
            .is_some_and(|s| s.step + 1 >= ONBOARDING_TOTAL_STEPS);
        if should_finish {
            self.finish_onboarding(window, cx);
        } else if let Some(state) = &mut self.onboarding_state {
            state.step += 1;
            cx.notify();
        }
    }

    pub fn prev_onboarding_step(&mut self, cx: &mut Context<Self>) {
        if let Some(state) = &mut self.onboarding_state
            && state.step > 0
        {
            state.step -= 1;
            cx.notify();
        }
    }

    pub fn create_table_from_template(
        &mut self,
        template_id: TemplateId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) {
            return;
        }
        if self
            .welcome_state
            .as_ref()
            .is_some_and(|w| w.creating_template.is_some())
        {
            return;
        }

        let locale = current_locale(cx);
        let spec = template_spec(template_id, to_template_locale(locale));

        match &mut self.db {
            DbBackend::DemoInMemory {
                tables,
                next_demo_id,
                ..
            } => {
                let existing_names: Vec<String> = tables.keys().cloned().collect();
                let unique_name = resolve_unique_table_name(&spec.table_def.name, &existing_names);
                let new_table_id = tables
                    .values()
                    .map(|s| s.schema.id)
                    .max()
                    .unwrap_or(0)
                    + 1;
                let start_row_id = *next_demo_id;

                match build_demo_template_snapshot(
                    &spec,
                    &unique_name,
                    new_table_id,
                    start_row_id,
                    &self.formula,
                ) {
                    Ok((snap, next_id)) => {
                        *next_demo_id = next_id;
                        let display_name = snap.schema.display_name.clone();
                        tables.insert(unique_name.clone(), snap);
                        self.tables = summarize_demo_tables(tables);

                        // Register template views in memory.
                        let mut views = Vec::with_capacity(spec.views.len());
                        for (pos, v) in spec.views.iter().enumerate() {
                            let vid = self.next_demo_view_id;
                            self.next_demo_view_id += 1;
                            views.push(ViewDef {
                                id: vid,
                                table_id: new_table_id,
                                name: v.name.clone(),
                                view_type: v.view_type,
                                config: v.config.clone(),
                                position: pos as i32,
                            });
                        }
                        if let Some(first_vid) = views.first().map(|v| v.id) {
                            self.active_view_id_by_table
                                .insert(unique_name.clone(), first_vid);
                        }
                        self.views_by_table.insert(unique_name.clone(), views);

                        self.dismiss_welcome_screen(true, window, cx);
                        self.select_table(unique_name.clone(), window, cx);
                        self.banner = Some(BannerMessage {
                            kind: BannerKind::Info,
                            text: locale.template_created_banner(&display_name, &unique_name),
                        });
                        cx.notify();
                    }
                    Err(err) => {
                        self.banner = Some(BannerMessage {
                            kind: BannerKind::Error,
                            text: locale.template_create_failed_banner(&err.to_string()),
                        });
                        cx.notify();
                    }
                }
            }
            DbBackend::Connected { core, .. } => {
                if let Some(w) = &mut self.welcome_state {
                    w.creating_template = Some(template_id);
                }
                let core = core.clone();
                let batch_ops = build_template_batch_ops(&spec);
                let base_def = spec.table_def.clone();
                let view_specs = spec.views.clone();
                let display_name = base_def.display_name.clone();

                let rx = self.tokio.spawn(async move {
                    let existing_tables = core.list_tables().await?;
                    let existing_names: Vec<String> =
                        existing_tables.into_iter().map(|t| t.name).collect();
                    let unique_name = resolve_unique_table_name(&base_def.name, &existing_names);

                    let mut table_def = base_def;
                    table_def.name = unique_name.clone();

                    core.create_table(&table_def).await?;
                    if !batch_ops.is_empty() {
                        core.batch_write_rows(
                            &unique_name,
                            &batch_ops,
                            Some(&AuditContext::desktop()),
                        )
                        .await?;
                    }
                    for v in &view_specs {
                        let _ = core
                            .create_view(&unique_name, &v.name, v.view_type, &v.config)
                            .await?;
                    }

                    let (snap, refs, ref_schemas) = core.load_evaluated_snapshot(&unique_name).await?;
                    let tables = core.list_tables().await?;
                    let views = core.list_views(&unique_name).await.unwrap_or_default();
                    Ok::<_, CoreError>((unique_name, display_name, snap, refs, ref_schemas, tables, views))
                });

                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update_in(cx, |this, window, cx| {
                        if let Some(w) = &mut this.welcome_state {
                            w.creating_template = None;
                        }
                        let locale = current_locale(cx);
                        match res {
                            Ok(Ok((
                                unique_name,
                                display_name,
                                snap,
                                refs,
                                ref_schemas,
                                tables,
                                views,
                            ))) => {
                                this.tables = tables;
                                if let Some(first_vid) = views.first().map(|v| v.id) {
                                    this.active_view_id_by_table
                                        .insert(unique_name.clone(), first_vid);
                                }
                                this.views_by_table.insert(unique_name.clone(), views);
                                this.table_cache.insert(
                                    unique_name.clone(),
                                    CachedTable {
                                        snapshot: snap.clone(),
                                        dirty: false,
                                    },
                                );
                                this.dismiss_welcome_screen(false, window, cx);
                                this.apply_loaded_snapshot(snap, refs, ref_schemas, None, cx);
                                this.sync_filter_input_from_active_view(window, cx);
                                this.schedule_disk_flush(Some(unique_name.clone()), true, cx);
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Info,
                                    text: locale.template_created_banner(&display_name, &unique_name),
                                });
                            }
                            Ok(Err(err)) => {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Error,
                                    text: locale.template_create_failed_banner(&err.to_string()),
                                });
                            }
                            Err(_) => {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Error,
                                    text: locale.template_create_failed_banner("task cancelled"),
                                });
                            }
                        }
                        cx.notify();
                    });
                })
                .detach();
                cx.notify();
            }
            DbBackend::Connecting { .. } => {}
        }
    }

    pub(super) fn render_welcome_overlay(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let state = self.welcome_state.as_ref()?;
        let theme = cx.theme().clone();
        let locale = current_locale(cx);
        let is_dark = theme.is_dark();
        let is_pg_connected = matches!(self.db, DbBackend::Connected { .. });
        let is_read_only = self.is_read_only();
        let creating_template = state.creating_template;
        let specs = all_template_specs(to_template_locale(locale));
        let accent = theme::live_accent(is_dark);

        let backdrop = if is_dark {
            gpui_kit::hsla(0.0, 0.0, 0.0, 0.62)
        } else {
            gpui_kit::hsla(0.0, 0.0, 0.08, 0.36)
        };

        let card_bg = theme.sidebar.opacity(0.55);

        Some(
            div()
                .id("welcome-overlay-backdrop")
                .absolute()
                .inset_0()
                .track_focus(&state.focus_handle)
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" {
                        this.dismiss_welcome_screen(false, window, cx);
                        cx.stop_propagation();
                    }
                }))
                .bg(backdrop)
                .flex()
                .items_center()
                .justify_center()
                .p_6()
                .child(
                    v_flex()
                        .id("welcome-overlay-card")
                        .w(px(900.0))
                        .max_w_full()
                        .max_h_full()
                        .rounded(px(14.0))
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.background)
                        .shadow_lg()
                        .overflow_hidden()
                        // Header
                        .child(
                            h_flex()
                                .w_full()
                                .px_6()
                                .py_4()
                                .border_b_1()
                                .border_color(theme.border)
                                .items_center()
                                .justify_between()
                                .gap_4()
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_3()
                                        .child(
                                            div()
                                                .w(px(36.0))
                                                .h(px(36.0))
                                                .rounded(px(10.0))
                                                .bg(accent.opacity(0.14))
                                                .border_1()
                                                .border_color(accent.opacity(0.32))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .child(
                                                    Icon::new(IconName::Leaf)
                                                        .size(px(18.0))
                                                        .text_color(accent),
                                                ),
                                        )
                                        .child(
                                            v_flex()
                                                .gap(px(2.0))
                                                .child(
                                                    div()
                                                        .text_base()
                                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                        .text_color(theme.foreground)
                                                        .child(locale.welcome_title()),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(theme.muted_foreground)
                                                        .child(locale.welcome_subtitle()),
                                                ),
                                        ),
                                )
                                .child(
                                    Button::new("welcome-close-btn")
                                        .xsmall()
                                        .ghost()
                                        .icon(IconName::Close)
                                        .tooltip(locale.welcome_btn_skip_close())
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.dismiss_welcome_screen(false, window, cx);
                                        })),
                                ),
                        )
                        // Body (scrollable on smaller screens)
                        .child(
                            v_flex()
                                .id("welcome-overlay-scroll")
                                .flex_1()
                                .min_h_0()
                                .overflow_y_scroll()
                                .px_6()
                                .py_5()
                                .gap_6()
                                // Upper section: 3-column LaunchModeSlot cards
                                .child(
                                    v_flex()
                                        .gap_3()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(theme.muted_foreground)
                                                .child(locale.welcome_section_launch()),
                                        )
                                        .child(
                                            h_flex()
                                                .w_full()
                                                .gap_3()
                                                .items_stretch()
                                                .children(LaunchModeSlot::ALL.into_iter().map(
                                                    |slot| {
                                                        self.render_launch_slot_card(
                                                            slot,
                                                            is_pg_connected,
                                                            card_bg,
                                                            accent,
                                                            locale,
                                                            cx,
                                                        )
                                                    },
                                                )),
                                        ),
                                )
                                // Lower section: Starter Templates
                                .child(
                                    v_flex()
                                        .gap_3()
                                        .child(
                                            v_flex()
                                                .gap(px(2.0))
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                        .text_color(theme.muted_foreground)
                                                        .child(locale.welcome_section_templates()),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(theme.muted_foreground)
                                                        .child(locale.welcome_templates_subtitle()),
                                                ),
                                        )
                                        .when(is_read_only, |el| {
                                            el.child(
                                                h_flex()
                                                    .w_full()
                                                    .px_3()
                                                    .py_2()
                                                    .gap_2()
                                                    .rounded(px(8.0))
                                                    .border_1()
                                                    .border_color(
                                                        theme::warning_color(is_dark).opacity(0.45),
                                                    )
                                                    .bg(theme::warning_color(is_dark).opacity(0.10))
                                                    .items_center()
                                                    .child(
                                                        Icon::new(IconName::TriangleAlert)
                                                            .size(px(14.0))
                                                            .text_color(theme::warning_color(
                                                                is_dark,
                                                            )),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(theme.foreground)
                                                            .child(
                                                                locale
                                                                    .welcome_offline_templates_hint(
                                                                    ),
                                                            ),
                                                    ),
                                            )
                                        })
                                        .child(
                                            h_flex()
                                                .w_full()
                                                .gap_3()
                                                .items_stretch()
                                                .children(specs.into_iter().map(|spec| {
                                                    let tpl_id = spec.id;
                                                    let is_creating =
                                                        creating_template == Some(tpl_id);
                                                    let any_creating =
                                                        creating_template.is_some();
                                                    let row_count = spec.rows.len();
                                                    let view_count = spec.views.len();
                                                    let view_labels: Vec<&'static str> = spec
                                                        .views
                                                        .iter()
                                                        .map(|v| {
                                                            view_type_badge_label(
                                                                v.view_type,
                                                                locale,
                                                            )
                                                        })
                                                        .collect();
                                                    v_flex()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .p_4()
                                                        .gap_3()
                                                        .rounded(px(10.0))
                                                        .border_1()
                                                        .border_color(theme.border)
                                                        .bg(card_bg)
                                                        .justify_between()
                                                        .child(
                                                            v_flex()
                                                                .gap_2()
                                                                .child(
                                                                    h_flex()
                                                                        .items_center()
                                                                        .gap_2()
                                                                        .child(
                                                                            Icon::new(
                                                                                template_icon(
                                                                                    tpl_id,
                                                                                ),
                                                                            )
                                                                            .size(px(15.0))
                                                                            .text_color(accent),
                                                                        )
                                                                        .child(
                                                                            div()
                                                                                .text_sm()
                                                                                .font_weight(
                                                                                    gpui_kit::FontWeight::SEMIBOLD,
                                                                                )
                                                                                .text_color(
                                                                                    theme.foreground,
                                                                                )
                                                                                .child(spec.title),
                                                                        ),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .text_xs()
                                                                        .text_color(
                                                                            theme.muted_foreground,
                                                                        )
                                                                        .child(spec.description),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .text_xs()
                                                                        .text_color(
                                                                            theme.muted_foreground,
                                                                        )
                                                                        .child(
                                                                            locale
                                                                                .template_meta_counts(
                                                                                    row_count,
                                                                                    view_count,
                                                                                ),
                                                                        ),
                                                                )
                                                                .child(
                                                                    h_flex()
                                                                        .flex_wrap()
                                                                        .gap_1()
                                                                        .children(
                                                                            view_labels
                                                                                .into_iter()
                                                                                .map(|lbl| {
                                                                                    div()
                                                                                        .px(px(6.0))
                                                                                        .py(px(2.0))
                                                                                        .rounded(px(
                                                                                            4.0,
                                                                                        ))
                                                                                        .bg(theme
                                                                                            .secondary)
                                                                                        .text_xs()
                                                                                        .text_color(
                                                                                            theme.muted_foreground,
                                                                                        )
                                                                                        .child(lbl)
                                                                                }),
                                                                        ),
                                                                ),
                                                        )
                                                        .child(
                                                            h_flex()
                                                                .w_full()
                                                                .pt_1()
                                                                .child(
                                                                    Button::new((
                                                                        "welcome-use-template",
                                                                        tpl_id as usize,
                                                                    ))
                                                                    .small()
                                                                    .w_full()
                                                                    .outline()
                                                                    .disabled(
                                                                        is_read_only
                                                                            || any_creating,
                                                                    )
                                                                    .child(
                                                                        h_flex()
                                                                            .items_center()
                                                                            .justify_center()
                                                                            .gap_2()
                                                                            .when(
                                                                                is_creating,
                                                                                |el| {
                                                                                    el.child(
                                                                                        Spinner::new()
                                                                                            .xsmall(),
                                                                                    )
                                                                                },
                                                                            )
                                                                            .when(
                                                                                !is_creating,
                                                                                |el| {
                                                                                    el.child(
                                                                                        Icon::new(
                                                                                            IconName::Plus,
                                                                                        )
                                                                                        .size(px(
                                                                                            13.0,
                                                                                        )),
                                                                                    )
                                                                                },
                                                                            )
                                                                            .child(if is_creating {
                                                                                locale.welcome_btn_creating_template()
                                                                            } else {
                                                                                locale.welcome_btn_use_template()
                                                                            }),
                                                                    )
                                                                    .on_click(cx.listener(
                                                                        move |this, _, window, cx| {
                                                                            this.create_table_from_template(
                                                                                tpl_id, window, cx,
                                                                            );
                                                                        },
                                                                    )),
                                                                ),
                                                        )
                                                })),
                                        ),
                                ),
                        )
                        // Footer
                        .child(
                            h_flex()
                                .w_full()
                                .px_6()
                                .py_3()
                                .border_t_1()
                                .border_color(theme.border)
                                .items_center()
                                .justify_between()
                                .gap_3()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(locale.welcome_footer_hint()),
                                )
                                .child(
                                    Button::new("welcome-footer-close")
                                        .small()
                                        .ghost()
                                        .label(locale.welcome_btn_skip_close())
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.dismiss_welcome_screen(false, window, cx);
                                        })),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }

    fn render_launch_slot_card(
        &self,
        slot: LaunchModeSlot,
        is_pg_connected: bool,
        card_bg: gpui_kit::Hsla,
        accent: gpui_kit::Hsla,
        locale: Locale,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        match slot {
            LaunchModeSlot::ConnectPostgreSql => v_flex()
                .flex_1()
                .min_w_0()
                .p_4()
                .gap_3()
                .rounded(px(10.0))
                .border_1()
                .border_color(theme.border)
                .bg(card_bg)
                .justify_between()
                .child(
                    v_flex()
                        .gap_2()
                        .child(
                            h_flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            Icon::new(IconName::Database)
                                                .size(px(16.0))
                                                .text_color(accent),
                                        )
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(theme.foreground)
                                                .child(locale.welcome_slot_pg_title()),
                                        ),
                                )
                                .when(is_pg_connected, |el| {
                                    el.child(
                                        div()
                                            .px(px(6.0))
                                            .py(px(2.0))
                                            .rounded(px(999.0))
                                            .bg(accent.opacity(0.14))
                                            .text_xs()
                                            .text_color(accent)
                                            .child(locale.welcome_slot_pg_connected_badge()),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(locale.welcome_slot_pg_desc()),
                        ),
                )
                .child(
                    Button::new("welcome-slot-pg-btn")
                        .small()
                        .w_full()
                        .primary()
                        .label(locale.welcome_slot_pg_cta())
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.dismiss_welcome_screen(false, window, cx);
                            this.open_settings_page(SettingsSection::Database, window, cx);
                        })),
                )
                .into_any_element(),

            LaunchModeSlot::LocalSqliteComingSoon => v_flex()
                .flex_1()
                .min_w_0()
                .p_4()
                .gap_3()
                .rounded(px(10.0))
                .border_1()
                .border_color(theme.border.opacity(0.65))
                .bg(card_bg.opacity(0.55))
                .opacity(0.75)
                .justify_between()
                .child(
                    v_flex()
                        .gap_2()
                        .child(
                            h_flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            Icon::new(IconName::HardDrive)
                                                .size(px(16.0))
                                                .text_color(theme.muted_foreground),
                                        )
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(theme.foreground)
                                                .child(locale.welcome_slot_sqlite_title()),
                                        ),
                                )
                                .child(
                                    div()
                                        .px(px(6.0))
                                        .py(px(2.0))
                                        .rounded(px(999.0))
                                        .bg(theme.secondary)
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(locale.welcome_slot_coming_soon()),
                                ),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(locale.welcome_slot_sqlite_desc()),
                        ),
                )
                .child(
                    Button::new("welcome-slot-sqlite-btn")
                        .small()
                        .w_full()
                        .outline()
                        .disabled(true)
                        .label(locale.welcome_slot_coming_soon()),
                )
                .into_any_element(),

            LaunchModeSlot::DemoMode => {
                let cta = if is_pg_connected {
                    locale.welcome_slot_demo_continue_cta()
                } else {
                    locale.welcome_slot_demo_cta()
                };
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .p_4()
                    .gap_3()
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(theme.border)
                    .bg(card_bg)
                    .justify_between()
                    .child(
                        v_flex()
                            .gap_2()
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        Icon::new(IconName::ListTree)
                                            .size(px(16.0))
                                            .text_color(accent),
                                    )
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(theme.foreground)
                                            .child(locale.welcome_slot_demo_title()),
                                    ),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(locale.welcome_slot_demo_desc()),
                            ),
                    )
                    .child(
                        Button::new("welcome-slot-demo-btn")
                            .small()
                            .w_full()
                            .outline()
                            .label(cta)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.dismiss_welcome_screen(true, window, cx);
                            })),
                    )
                    .into_any_element()
            }
        }
    }

    pub(super) fn render_onboarding_card(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        // Hide while full-window welcome or settings overlay is active.
        if self.welcome_state.is_some() || self.settings_page.is_some() {
            return None;
        }
        let state = self.onboarding_state.as_ref()?;
        let theme = cx.theme().clone();
        let locale = current_locale(cx);
        let is_dark = theme.is_dark();
        let accent = theme::live_accent(is_dark);
        let is_macos = cfg!(target_os = "macos");
        let is_pg = matches!(self.db, DbBackend::Connected { .. });
        let step = state.step.min(ONBOARDING_TOTAL_STEPS - 1);
        let is_last = step + 1 >= ONBOARDING_TOTAL_STEPS;

        let (step_icon, title, body) = match step {
            0 => (
                IconName::Database,
                locale.onboarding_step1_title(),
                if is_pg {
                    locale.onboarding_step1_body_pg()
                } else {
                    locale.onboarding_step1_body_demo()
                },
            ),
            1 => (
                IconName::ListTree,
                locale.onboarding_step2_title(),
                locale.onboarding_step2_body(is_macos),
            ),
            2 => (
                IconName::SquareFunction,
                locale.onboarding_step3_title(),
                locale.onboarding_step3_body(),
            ),
            _ => (
                IconName::Kanban,
                locale.onboarding_step4_title(),
                locale.onboarding_step4_body(is_macos),
            ),
        };

        Some(
            v_flex()
                .id("onboarding-guide-card")
                .absolute()
                .right(px(20.0))
                .bottom(px(40.0))
                .w(px(344.0))
                .rounded(px(12.0))
                .border_1()
                .border_color(accent.opacity(0.45))
                .bg(theme.background)
                .shadow_lg()
                .p_4()
                .gap_3()
                .track_focus(&state.focus_handle)
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" {
                        this.finish_onboarding(window, cx);
                        cx.stop_propagation();
                    }
                }))
                // Top row: badge + step counter + close button
                .child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .justify_between()
                        .child(
                            h_flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .px(px(7.0))
                                        .py(px(2.0))
                                        .rounded(px(999.0))
                                        .bg(accent.opacity(0.15))
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(accent)
                                        .child(locale.onboarding_badge()),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(locale.onboarding_step_counter(
                                            step + 1,
                                            ONBOARDING_TOTAL_STEPS,
                                        )),
                                ),
                        )
                        .child(
                            Button::new("onboarding-close-btn")
                                .xsmall()
                                .ghost()
                                .icon(IconName::Close)
                                .tooltip(locale.onboarding_btn_skip())
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.finish_onboarding(window, cx);
                                })),
                        ),
                )
                // Step title + body
                .child(
                    v_flex()
                        .gap_2()
                        .child(
                            h_flex()
                                .items_center()
                                .gap_2()
                                .child(Icon::new(step_icon).size(px(15.0)).text_color(accent))
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(theme.foreground)
                                        .child(title),
                                ),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(body),
                        )
                        .when(step == 0 && !is_pg, |el| {
                            el.child(
                                h_flex().pt_1().child(
                                    Button::new("onboarding-open-db-settings")
                                        .xsmall()
                                        .outline()
                                        .icon(IconName::Settings)
                                        .label(locale.onboarding_step1_action_settings())
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.open_settings_page(
                                                SettingsSection::Database,
                                                window,
                                                cx,
                                            );
                                        })),
                                ),
                            )
                        }),
                )
                // Progress dots
                .child(
                    h_flex()
                        .items_center()
                        .gap(px(5.0))
                        .children((0..ONBOARDING_TOTAL_STEPS).map(|idx| {
                            let active = idx == step;
                            div()
                                .h(px(5.0))
                                .w(if active { px(18.0) } else { px(6.0) })
                                .rounded_full()
                                .bg(if active {
                                    accent
                                } else {
                                    theme.border
                                })
                        })),
                )
                // Action buttons
                .child(
                    h_flex()
                        .w_full()
                        .pt_1()
                        .items_center()
                        .justify_between()
                        .child(
                            Button::new("onboarding-skip-btn")
                                .xsmall()
                                .ghost()
                                .label(locale.onboarding_btn_skip())
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.finish_onboarding(window, cx);
                                })),
                        )
                        .child(
                            h_flex()
                                .items_center()
                                .gap_2()
                                .when(step > 0, |el| {
                                    el.child(
                                        Button::new("onboarding-prev-btn")
                                            .xsmall()
                                            .outline()
                                            .icon(IconName::ChevronLeft)
                                            .label(locale.onboarding_btn_prev())
                                            .on_click(cx.listener(|this, _, _window, cx| {
                                                this.prev_onboarding_step(cx);
                                            })),
                                    )
                                })
                                .child(
                                    Button::new("onboarding-next-btn")
                                        .xsmall()
                                        .primary()
                                        .label(if is_last {
                                            locale.onboarding_btn_done()
                                        } else {
                                            locale.onboarding_btn_next()
                                        })
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.next_onboarding_step(window, cx);
                                        })),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }
}
