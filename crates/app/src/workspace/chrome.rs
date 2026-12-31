use std::collections::HashSet;
use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Placement, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::Input,
    menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenu, PopupMenuItem},
    skeleton::Skeleton,
    spinner::Spinner,
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AppContext as _, Context, DragMoveEvent, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _, Window,
    div, px,
};
#[cfg(not(target_family = "wasm"))]
use teabloom_core::display_database_target;
use teabloom_core::{
    ChildDeletePolicy, ColType, KanbanViewConfig, ViewType, available_gantt_date_columns,
    available_kanban_group_columns, resolve_kanban_card_columns,
};

use crate::date_picker::{DatePickerCallbacks, format_iso_date, render_date_picker_popover};
use crate::i18n::{current_locale, format_i64};
use crate::panels::{
    PANEL_CHART_WIDGET, PANEL_DETAIL_CARD, PANEL_SUMMARY_BAR,
};
use crate::sheets::SettingsSection;
use crate::theme;

use super::*;

/// Floating ghost preview rendered under the cursor while dragging a view tab.
struct ViewTabDragGhost {
    label: String,
    view_type: ViewType,
    locked: bool,
}

impl Render for ViewTabDragGhost {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let icon = match self.view_type {
            ViewType::TreeGrid => IconName::ListTree,
            ViewType::Grid => IconName::Table2,
            ViewType::Kanban => IconName::Kanban,
            ViewType::Gantt => IconName::Calendar,
        };
        h_flex()
            .px_2()
            .py(px(3.0))
            .gap_1()
            .items_center()
            .rounded(px(6.0))
            .bg(theme.background)
            .border_1()
            .border_color(theme.primary)
            .shadow_md()
            .child(Icon::new(icon).size(px(12.0)).text_color(theme.foreground))
            .child(
                div()
                    .text_xs()
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(theme.foreground)
                    .whitespace_nowrap()
                    .child(self.label.clone()),
            )
            .when(self.locked, |el| {
                el.child(
                    Icon::new(IconName::Lock)
                        .size(px(12.0))
                        .text_color(theme::live_accent(theme.is_dark())),
                )
            })
    }
}

impl WorkspaceView {
    // -----------------------------------------------------------------------
    // Rendering
    // -----------------------------------------------------------------------

    #[cfg(target_family = "wasm")]
    fn render_sidebar_workspace_switcher(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let locale = current_locale(cx);
        h_flex()
            .w_full()
            .mt_1()
            .px_2()
            .py_1()
            .rounded(px(6.0))
            .border_1()
            .border_color(theme.border)
            .items_center()
            .justify_between()
            .gap_1()
            .child(
                h_flex()
                    .min_w_0()
                    .items_center()
                    .gap_1p5()
                    .child(
                        Icon::new(IconName::Database)
                            .size(px(12.0))
                            .text_color(theme.primary),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.foreground)
                            .truncate()
                            .child(locale.status_web_remote()),
                    ),
            )
            .child(
                Button::new("web-sidebar-logout")
                    .xsmall()
                    .ghost()
                    .compact()
                    .label(locale.web_logout_btn())
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.web_logout(window, cx);
                    })),
            )
    }

    #[cfg(not(target_family = "wasm"))]
    fn render_sidebar_workspace_switcher(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let locale = current_locale(cx);
        let is_dark = theme.is_dark();
        let workspaces = self.workspaces.clone();
        let active_id = self.active_workspace_id.clone();
        let env_override = self.env_url_override_active;
        let ws_weak = cx.entity().downgrade();

        let current_label: String = if env_override {
            locale.ws_switcher_env_badge().to_string()
        } else if let Some(active) = self.active_workspace_profile() {
            active.name.clone()
        } else {
            locale.ws_switcher_demo_label().to_string()
        };

        let btn = Button::new("sidebar-workspace-switcher")
            .xsmall()
            .outline()
            .w_full()
            .mt_1()
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap_1p5()
                            .child(
                                Icon::new(IconName::Database)
                                    .size(px(12.0))
                                    .text_color(if env_override {
                                        theme::warning_color(is_dark)
                                    } else {
                                        theme.muted_foreground
                                    }),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(theme.foreground)
                                    .child(current_label),
                            ),
                    )
                    .child(
                        Icon::new(IconName::ChevronsUpDown)
                            .size(px(12.0))
                            .text_color(theme.muted_foreground),
                    ),
            );

        btn.dropdown_menu(move |mut menu, _window, _cx| {
            if env_override {
                menu = menu
                    .item(
                        PopupMenuItem::new(format!("{} (DATABASE_URL)", locale.ws_switcher_env_badge()))
                            .disabled(true),
                    )
                    .separator();
            }

            for ws in &workspaces {
                let ws_id = ws.id.clone();
                let is_active = !env_override && active_id.as_deref() == Some(ws.id.as_str());
                let target = display_database_target(&ws.database_url);
                let label = if target.is_empty() {
                    ws.name.clone()
                } else {
                    format!("{}  ·  {}", ws.name, target)
                };
                let weak_sw = ws_weak.clone();
                menu = menu.item(
                    PopupMenuItem::new(label)
                        .checked(is_active)
                        .on_click(move |_, window, cx| {
                            let _ = weak_sw.update(cx, |this, cx| {
                                this.switch_workspace(ws_id.clone(), window, cx);
                            });
                        }),
                );
            }

            if !workspaces.is_empty() {
                menu = menu.separator();
            }

            let weak_new = ws_weak.clone();
            let weak_mgr = ws_weak.clone();
            menu.item(
                PopupMenuItem::new(locale.ws_switcher_new())
                    .icon(IconName::Plus)
                    .on_click(move |_, window, cx| {
                        let _ = weak_new.update(cx, |this, cx| {
                            this.open_new_workspace_editor(window, cx);
                        });
                    }),
            )
            .item(
                PopupMenuItem::new(locale.ws_switcher_manage())
                    .icon(IconName::Settings)
                    .on_click(move |_, window, cx| {
                        let _ = weak_mgr.update(cx, |this, cx| {
                            this.open_settings_page(SettingsSection::Workspaces, window, cx);
                        });
                    }),
            )
        })
    }

    pub(super) fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let locale = current_locale(cx);
        let is_dark = theme.is_dark();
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
        let is_seeding = matches!(self.loading_phase, LoadingPhase::Seeding { .. });
        let is_refreshing = matches!(
            self.loading_phase,
            LoadingPhase::ConnectingInitial { .. }
                | LoadingPhase::RevalidatingCache { .. }
                | LoadingPhase::RefreshingTable { .. }
        );
        let show_sidebar_skeleton =
            matches!(self.loading_phase, LoadingPhase::ConnectingInitial { .. })
                && self.tables.is_empty();

        let status_dot = if is_persistent {
            theme::live_accent(is_dark)
        } else if is_offline_cached {
            theme::error_color(is_dark)
        } else {
            theme::warning_color(is_dark)
        };
        let status_label = match (&self.db, &self.loading_phase) {
            (_, LoadingPhase::ConnectingInitial { .. }) => locale.status_connecting(),
            (_, LoadingPhase::RevalidatingCache { .. }) => locale.status_syncing(),
            (
                DbBackend::Connecting {
                    offline_error: Some(_),
                    ..
                },
                _,
            ) => locale.status_offline_ro(),
            (DbBackend::Connecting { .. }, _) => locale.status_connecting(),
            (
                DbBackend::Ready {
                    kind: BackendKind::Postgres | BackendKind::Sqlite { .. },
                    ..
                },
                LoadingPhase::Seeding { .. },
            ) => locale.status_seeding(),
            (
                DbBackend::Ready {
                    kind: BackendKind::Postgres | BackendKind::Remote,
                    ..
                },
                _,
            ) => {
                if self.live_sync_active {
                    locale.status_live()
                } else {
                    locale.status_connected()
                }
            }
            (
                DbBackend::Ready {
                    kind: BackendKind::Sqlite { .. },
                    ..
                },
                _,
            ) => locale.status_sqlite_local(),
            (
                DbBackend::Ready {
                    kind: BackendKind::Demo { .. },
                    ..
                },
                _,
            ) => locale.status_demo(),
        };

        v_flex()
            .w(px(240.0))
            .h_full()
            .flex_shrink_0()
            .border_r_1()
            .border_color(theme.border)
            .bg(theme.sidebar)
            .child(
                v_flex()
                    .px_3()
                    .py_3()
                    .gap_1()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        Icon::new(IconName::Leaf)
                                            .size(px(14.0))
                                            .text_color(theme::live_accent(is_dark)),
                                    )
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(theme.foreground)
                                            .child("Teabloom"),
                                    ),
                            )
                            .child(
                                Button::new("btn-sidebar-changelog")
                                    .xsmall()
                                    .ghost()
                                    .compact()
                                    .label(format!("v{}", env!("CARGO_PKG_VERSION")))
                                    .tooltip(locale.sidebar_version_changelog_tooltip())
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_changelog_modal(window, cx);
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(if is_connecting || is_seeding {
                                Spinner::new()
                                    .xsmall()
                                    .color(theme.primary)
                                    .into_any_element()
                            } else {
                                div()
                                    .w(px(6.0))
                                    .h(px(6.0))
                                    .rounded_full()
                                    .bg(status_dot)
                                    .into_any_element()
                            })
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(status_label),
                            ),
                    )
                    .child(self.render_sidebar_workspace_switcher(cx)),
            )
            .child(
                v_flex()
                    .flex_1()
                    .p_2()
                    .gap_1()
                    .child(
                        h_flex()
                            .px_2()
                            .py_1()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(theme.muted_foreground)
                                    .child(locale.sidebar_tables()),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        Button::new("btn-open-templates")
                                            .xsmall()
                                            .ghost()
                                            .icon(IconName::Leaf)
                                            .tooltip(locale.sidebar_btn_templates())
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.open_welcome_screen(window, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("btn-new-table")
                                            .xsmall()
                                            .ghost()
                                            .disabled(self.is_read_only() || is_connecting)
                                            .icon(IconName::Plus)
                                            .label(locale.btn_new())
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.open_create_table_sheet(window, cx);
                                            })),
                                    ),
                            ),
                    )
                    .when(show_sidebar_skeleton, |el| {
                        el.children((0..5).map(|i| {
                            let width = match i % 3 {
                                0 => px(112.0),
                                1 => px(88.0),
                                _ => px(132.0),
                            };
                            h_flex()
                                .w_full()
                                .px_2()
                                .py_2()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            Skeleton::new()
                                                .w(px(14.0))
                                                .h(px(14.0))
                                                .rounded(px(4.0)),
                                        )
                                        .child(
                                            Skeleton::new().w(width).h(px(12.0)).rounded(px(4.0)),
                                        ),
                                )
                                .child(
                                    Skeleton::new()
                                        .secondary()
                                        .w(px(24.0))
                                        .h(px(10.0))
                                        .rounded(px(4.0)),
                                )
                        }))
                    })
                    .when(!show_sidebar_skeleton && self.tables.is_empty(), |el| {
                        el.child(
                            div()
                                .px_2()
                                .py_3()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(locale.empty_tables_title()),
                        )
                    })
                    .when(!show_sidebar_skeleton, |el| {
                        let is_read_only = self.is_read_only();
                        let ws_weak = cx.entity().downgrade();
                        el.children(self.tables.iter().map(|tbl| {
                            let is_active = tbl.name == self.active_table_name;
                            let is_tbl_loading = match &self.loading_phase {
                                LoadingPhase::LoadingTable { table_name }
                                | LoadingPhase::RefreshingTable { table_name } => {
                                    table_name == &tbl.name
                                }
                                LoadingPhase::RevalidatingCache { .. } => is_active,
                                _ => false,
                            };
                            let tbl_name = tbl.name.clone();
                            let tbl_name_menu = tbl.name.clone();
                            let ws_menu = ws_weak.clone();
                            let menu_disabled = is_read_only || is_connecting;
                            h_flex()
                                .id(("sidebar-table", tbl.id as usize))
                                .w_full()
                                .px_2()
                                .py_1()
                                .gap_1()
                                .rounded(px(6.0))
                                .items_center()
                                .justify_between()
                                .bg(if is_active {
                                    theme.secondary
                                } else {
                                    gpui_kit::transparent_black()
                                })
                                .hover(|s| s.bg(theme.secondary.opacity(0.7)))
                                .child(
                                    h_flex()
                                        .id(("sidebar-table-select", tbl.id as usize))
                                        .flex_1()
                                        .min_w_0()
                                        .py(px(2.0))
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.select_table(tbl_name.clone(), window, cx);
                                        }))
                                        .child(
                                            h_flex()
                                                .items_center()
                                                .gap_2()
                                                .min_w_0()
                                                .child(
                                                    Icon::new(if tbl.tree_enabled {
                                                        IconName::ListTree
                                                    } else {
                                                        IconName::Table2
                                                    })
                                                    .size(px(14.0))
                                                    .text_color(if is_active {
                                                        theme::live_accent(is_dark)
                                                    } else {
                                                        theme.muted_foreground
                                                    }),
                                                )
                                                .child(
                                                    div()
                                                        .text_sm()
                                                        .font_weight(if is_active {
                                                            gpui_kit::FontWeight::MEDIUM
                                                        } else {
                                                            gpui_kit::FontWeight::NORMAL
                                                        })
                                                        .overflow_hidden()
                                                        .whitespace_nowrap()
                                                        .text_ellipsis()
                                                        .text_color(theme.foreground)
                                                        .child(tbl.display_name.clone()),
                                                ),
                                        )
                                        .child(
                                            h_flex()
                                                .items_center()
                                                .gap_1()
                                                .flex_shrink_0()
                                                .when(is_tbl_loading, |row_el| {
                                                    row_el.child(
                                                        Spinner::new()
                                                            .xsmall()
                                                            .color(theme.muted_foreground),
                                                    )
                                                })
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(theme.muted_foreground)
                                                        .child(format_i64(tbl.row_count)),
                                                ),
                                        ),
                                )
                                .child(
                                    Button::new(("sidebar-tbl-menu", tbl.id as usize))
                                        .xsmall()
                                        .ghost()
                                        .compact()
                                        .disabled(menu_disabled)
                                        .icon(IconName::Ellipsis)
                                        .dropdown_menu(move |menu, _window, _cx| {
                                            let ws_r = ws_menu.clone();
                                            let tn_r = tbl_name_menu.clone();
                                            let ws_d = ws_menu.clone();
                                            let tn_d = tbl_name_menu.clone();
                                            menu.item(
                                                PopupMenuItem::new(locale.menu_rename_table())
                                                    .icon(IconName::Settings2)
                                                    .on_click(move |_, window, cx| {
                                                        let _ = ws_r.update(cx, |ws, cx| {
                                                            ws.open_rename_table_sheet(
                                                                tn_r.clone(),
                                                                window,
                                                                cx,
                                                            );
                                                        });
                                                    }),
                                            )
                                            .separator()
                                            .item(
                                                PopupMenuItem::new(locale.menu_delete_table())
                                                    .icon(IconName::Trash)
                                                    .on_click(move |_, _window, cx| {
                                                        let _ = ws_d.update(cx, |ws, cx| {
                                                            ws.request_drop_table(tn_d.clone(), cx);
                                                        });
                                                    }),
                                            )
                                        }),
                                )
                        }))
                    }),
            )
            .child(
                h_flex()
                    .px_2()
                    .py_2()
                    .gap_1()
                    .items_center()
                    .justify_between()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(
                        Button::new("btn-open-settings")
                            .small()
                            .ghost()
                            .icon(IconName::Settings)
                            .label(locale.btn_settings())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_settings_page(SettingsSection::General, window, cx);
                            })),
                    )
                    .child(
                        Button::new("btn-refresh-footer")
                            .small()
                            .ghost()
                            .loading(is_refreshing)
                            .icon(IconName::RefreshCw)
                            .tooltip(locale.btn_refresh_tables())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.refresh_current_table(window, cx);
                            })),
                    ),
            )
    }

    pub(super) fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let locale = current_locale(cx);
        let is_dark = theme.is_dark();
        let (
            title,
            is_tree_view,
            is_grouped,
            active_filter_count,
            active_group_title,
            visible,
            total,
            all_cols,
            primary_col_name,
            select_cols,
            active_card_col_names,
        ) = {
            let snap = &self.table_state.read(cx).delegate().snapshot;
            let kb_cfg = self
                .active_view()
                .and_then(|v| v.config.kanban.clone())
                .unwrap_or_default();
            let hidden_slice: Vec<String> = self
                .active_view()
                .map(|v| v.config.hidden_columns.clone())
                .unwrap_or_default();
            let resolved_card_names: HashSet<String> = resolve_kanban_card_columns(
                &snap.schema,
                &kb_cfg.group_by_column,
                &kb_cfg.card_columns,
                &hidden_slice,
            )
            .into_iter()
            .map(|c| c.name)
            .collect();
            let active_structured_filters = snap
                .structured_filters
                .as_ref()
                .map(|fg| teabloom_core::count_active_filter_rules(&snap.schema, fg))
                .unwrap_or(0);
            let active_formula_filter = usize::from(
                self.active_view()
                    .and_then(|v| v.config.filter_formula.as_deref())
                    .is_some_and(|s| !s.trim().is_empty()),
            );
            let active_filters = active_structured_filters + active_formula_filter;
            let group_title = snap
                .effective_group_by_column()
                .map(|c| c.display_name.clone());
            let vis = if snap.is_grouped() {
                snap.matched_count()
            } else {
                snap.visible_count()
            };
            (
                snap.schema.display_name.clone(),
                snap.is_tree_view(),
                snap.is_grouped(),
                active_filters,
                group_title,
                vis,
                snap.total_rows(),
                snap.schema
                    .columns
                    .iter()
                    .map(|c| (c.name.clone(), c.display_name.clone()))
                    .collect::<Vec<_>>(),
                snap.schema.primary_column().map(|c| c.name.clone()),
                available_kanban_group_columns(&snap.schema)
                    .into_iter()
                    .map(|c| (c.name, c.display_name))
                    .collect::<Vec<_>>(),
                resolved_card_names,
            )
        };
        let is_kanban = self
            .active_view()
            .is_some_and(|v| v.view_type == ViewType::Kanban);
        let is_gantt = self
            .active_view()
            .is_some_and(|v| v.view_type == ViewType::Gantt);
        let active_sort_count = self.active_sorts(cx).len();
        let active_kanban_cfg: KanbanViewConfig = self
            .active_view()
            .and_then(|v| v.config.kanban.clone())
            .unwrap_or_default();
        let filter_panel_open = self.filter_panel.is_some();
        let sort_panel_open = self.sort_panel_open;
        let group_panel_open = self.group_by_panel_open;
        let hidden_cols: HashSet<String> = self
            .active_view()
            .map(|v| v.config.hidden_columns.iter().cloned().collect())
            .unwrap_or_default();
        let hidden_count = hidden_cols.len();
        let is_read_only = self.is_read_only();
        let is_blocking = self.loading_phase.is_blocking_grid();
        let no_active_table = self.active_table_name.is_empty();
        let write_disabled = is_read_only || is_blocking || no_active_table;
        let title = if no_active_table && !is_blocking {
            locale.empty_tables_title().to_string()
        } else {
            title
        };
        let is_view_locked = self.is_active_view_locked();
        let has_active_view = self.active_view().is_some();
        let can_undo = self.undo.can_undo(&self.active_table_name);
        let can_redo = self.undo.can_redo(&self.active_table_name);
        let phase_badge = self.loading_phase.short_label(locale);
        let ws_weak = cx.entity().downgrade();

        h_flex()
            .w_full()
            .min_w_0()
            .h(px(44.0))
            .px_3()
            .gap_3()
            .items_center()
            .justify_between()
            .overflow_hidden()
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.background)
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .overflow_hidden()
                    .child(
                        div()
                            .min_w_0()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(title),
                    )
                    .when(!is_blocking && !no_active_table, |el| {
                        el.child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(locale.row_count_compact(visible, total)),
                        )
                    })
                    .when(is_read_only && !is_blocking, |el| {
                        let warn = theme::warning_color(is_dark);
                        el.child(
                            div()
                                .flex_shrink_0()
                                .px_2()
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .bg(warn.opacity(0.12))
                                .text_xs()
                                .text_color(warn)
                                .child(locale.read_only_badge()),
                        )
                    })
                    .when_some(phase_badge, |el, label| {
                        el.child(
                            h_flex()
                                .flex_shrink_0()
                                .px_2()
                                .py(px(2.0))
                                .gap_1()
                                .items_center()
                                .rounded(px(4.0))
                                .bg(theme.secondary)
                                .child(Spinner::new().xsmall().color(theme.primary))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(label),
                                ),
                        )
                    }),
            )
            .child(
                h_flex()
                    .min_w_0()
                    .flex_shrink(1.0)
                    .items_center()
                    .gap_2()
                    .child({
                        let locked_tip = locale.tooltip_view_locked();
                        div()
                            .id("toolbar-filter-input-wrap")
                            .w(px(168.0))
                            .min_w(px(88.0))
                            .flex_shrink(1.0)
                            .when(is_view_locked, |el| {
                                el.tooltip(move |window, cx| {
                                    Tooltip::new(locked_tip).build(window, cx)
                                })
                            })
                            .child(
                                Input::new(&self.filter_input)
                                    .small()
                                    .disabled(is_blocking || is_view_locked || no_active_table),
                            )
                    })
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap_2()
                            .when(is_kanban && !all_cols.is_empty() && !is_blocking, |el| {
                                let kb_group_cols = select_cols.clone();
                                let kb_all_cols = all_cols.clone();
                                let kb_primary = primary_col_name.clone();
                                let kb_cfg = active_kanban_cfg.clone();
                                let kb_active_cards = active_card_col_names.clone();
                                let ws_kb = ws_weak.clone();
                                el.child(
                                    Button::new("btn-kanban-settings")
                                        .small()
                                        .ghost()
                                        .disabled(write_disabled || is_view_locked)
                                        .when(is_view_locked, |b| {
                                            b.tooltip(locale.tooltip_view_locked())
                                        })
                                        .icon(IconName::SlidersHorizontal)
                                        .label(locale.kanban_settings_btn())
                                        .dropdown_menu(move |mut menu, _window, _cx| {
                                            if !kb_group_cols.is_empty() {
                                                menu = menu.item(
                                                    PopupMenuItem::new(locale.kanban_group_by_label())
                                                        .disabled(true),
                                                );
                                                for (col_name, col_title) in &kb_group_cols {
                                                    let is_cur = kb_cfg.group_by_column == *col_name;
                                                    let ws_g = ws_kb.clone();
                                                    let cn = col_name.clone();
                                                    menu = menu.item(
                                                        PopupMenuItem::new(col_title.clone())
                                                            .checked(is_cur)
                                                            .on_click(move |_, window, cx| {
                                                                let _ = ws_g.update(cx, |ws, cx| {
                                                                    ws.set_kanban_group_by_column(
                                                                        cn.clone(),
                                                                        window,
                                                                        cx,
                                                                    );
                                                                });
                                                            }),
                                                    );
                                                }
                                                menu = menu.separator();
                                            }
                                            menu = menu.item(
                                                PopupMenuItem::new(
                                                    locale.kanban_card_fields_section(),
                                                )
                                                .disabled(true),
                                            );
                                            for (col_name, col_title) in &kb_all_cols {
                                                if kb_primary.as_deref() == Some(col_name.as_str())
                                                    || kb_cfg.group_by_column == *col_name
                                                {
                                                    continue;
                                                }
                                                let is_shown = kb_active_cards.contains(col_name);
                                                let ws_c = ws_kb.clone();
                                                let cn = col_name.clone();
                                                menu = menu.item(
                                                    PopupMenuItem::new(col_title.clone())
                                                        .checked(is_shown)
                                                        .on_click(move |_, window, cx| {
                                                            let _ = ws_c.update(cx, |ws, cx| {
                                                                ws.toggle_kanban_card_column(
                                                                    cn.clone(),
                                                                    window,
                                                                    cx,
                                                                );
                                                            });
                                                        }),
                                                );
                                            }
                                            if !kb_cfg.card_columns.is_empty() {
                                                let ws_r = ws_kb.clone();
                                                menu = menu.item(
                                                    PopupMenuItem::new(
                                                        locale.kanban_card_fields_default(),
                                                    )
                                                    .on_click(move |_, window, cx| {
                                                        let _ = ws_r.update(cx, |ws, cx| {
                                                            ws.reset_kanban_card_columns(window, cx);
                                                        });
                                                    }),
                                                );
                                            }
                                            let ws_h = ws_kb.clone();
                                            menu = menu.separator().item(
                                                PopupMenuItem::new(locale.kanban_hide_empty_lanes())
                                                    .checked(kb_cfg.hide_empty_lanes)
                                                    .on_click(move |_, window, cx| {
                                                        let _ = ws_h.update(cx, |ws, cx| {
                                                            ws.toggle_kanban_hide_empty_lanes(
                                                                window, cx,
                                                            );
                                                        });
                                                    }),
                                            );
                                            menu
                                        }),
                                )
                            })
                            .when(!all_cols.is_empty() && !is_blocking, |el| {
                                let filter_active = active_filter_count > 0 || filter_panel_open;
                                let sort_active = active_sort_count > 0 || sort_panel_open;
                                let group_active = is_grouped || group_panel_open;
                                let ws_flt = ws_weak.clone();
                                let ws_srt = ws_weak.clone();
                                let ws_grp = ws_weak.clone();
                                el.child(
                                    Button::new("btn-structured-filter")
                                        .small()
                                        .disabled(is_view_locked)
                                        .when(is_view_locked, |b| {
                                            b.tooltip(locale.tooltip_view_locked())
                                        })
                                        .map(|b| if filter_active { b.primary() } else { b.ghost() })
                                        .icon(IconName::SlidersHorizontal)
                                        .label(locale.btn_filter(active_filter_count))
                                        .on_click(move |_, window, cx| {
                                            let _ = ws_flt.update(cx, |ws, cx| {
                                                ws.toggle_filter_panel(window, cx);
                                            });
                                        }),
                                )
                                .when(!is_gantt, |el| {
                                    el.child(
                                        Button::new("btn-multi-sort")
                                            .small()
                                            .disabled(is_view_locked)
                                            .when(is_view_locked, |b| {
                                                b.tooltip(locale.tooltip_view_locked())
                                            })
                                            .map(|b| if sort_active { b.primary() } else { b.ghost() })
                                            .icon(IconName::ArrowDownUp)
                                            .label(locale.btn_sort(active_sort_count))
                                            .on_click(move |_, _window, cx| {
                                                let _ = ws_srt.update(cx, |ws, cx| {
                                                    ws.toggle_sort_panel(cx);
                                                });
                                            }),
                                    )
                                })
                                .when(!is_kanban && !is_gantt, |el| {
                                    el.child(
                                        Button::new("btn-group-by")
                                            .small()
                                            .disabled(is_view_locked)
                                            .when(is_view_locked, |b| {
                                                b.tooltip(locale.tooltip_view_locked())
                                            })
                                            .map(|b| {
                                                if group_active {
                                                    b.primary()
                                                } else {
                                                    b.ghost()
                                                }
                                            })
                                            .icon(IconName::Tags)
                                            .label(locale.btn_group_by(active_group_title.as_deref()))
                                            .on_click(move |_, _window, cx| {
                                                let _ = ws_grp.update(cx, |ws, cx| {
                                                    ws.toggle_group_by_panel(cx);
                                                });
                                            }),
                                    )
                                })
                            })
                            .when(!is_kanban && !is_gantt && !all_cols.is_empty() && !is_blocking, |el| {
                                let fields_label = locale.fields_label(hidden_count);
                                let cols_for_menu = all_cols.clone();
                                let hidden_for_menu = hidden_cols.clone();
                                let show_row_nums = self
                                    .active_view()
                                    .is_none_or(|v| v.config.show_row_numbers);
                                let freeze_first_col = self
                                    .active_view()
                                    .is_none_or(|v| v.config.freeze_first_column);
                                let has_custom_widths = self
                                    .active_view()
                                    .is_some_and(|v| !v.config.column_widths.is_empty());
                                let has_custom_order = self
                                    .active_view()
                                    .is_some_and(|v| !v.config.column_order.is_empty());
                                let ws_fields = ws_weak.clone();
                                el.child(
                                    Button::new("btn-fields-visibility")
                                        .small()
                                        .ghost()
                                        .disabled(is_view_locked)
                                        .when(is_view_locked, |b| {
                                            b.tooltip(locale.tooltip_view_locked())
                                        })
                                        .icon(if hidden_count > 0 {
                                            IconName::EyeOff
                                        } else {
                                            IconName::Eye
                                        })
                                        .label(fields_label)
                                        .dropdown_menu(move |mut menu, _window, _cx| {
                                            let ws_rn = ws_fields.clone();
                                            let ws_frz = ws_fields.clone();
                                            menu = menu
                                                .item(
                                                    PopupMenuItem::new(locale.menu_row_numbers())
                                                        .checked(show_row_nums)
                                                        .on_click(move |_, window, cx| {
                                                            let _ = ws_rn.update(cx, |ws, cx| {
                                                                ws.toggle_row_numbers(window, cx);
                                                            });
                                                        }),
                                                )
                                                .item(
                                                    PopupMenuItem::new(
                                                        locale.menu_freeze_first_column(),
                                                    )
                                                    .checked(freeze_first_col)
                                                    .on_click(move |_, window, cx| {
                                                        let _ = ws_frz.update(cx, |ws, cx| {
                                                            ws.toggle_freeze_first_column(
                                                                window, cx,
                                                            );
                                                        });
                                                    }),
                                                )
                                                .separator();
                                            for (col_name, col_title) in &cols_for_menu {
                                                let is_vis = !hidden_for_menu.contains(col_name);
                                                let ws_t = ws_fields.clone();
                                                let cn = col_name.clone();
                                                menu = menu.item(
                                                    PopupMenuItem::new(col_title.clone())
                                                        .checked(is_vis)
                                                        .on_click(move |_, window, cx| {
                                                            let _ = ws_t.update(cx, |ws, cx| {
                                                                ws.toggle_column_visibility(
                                                                    cn.clone(),
                                                                    window,
                                                                    cx,
                                                                );
                                                            });
                                                        }),
                                                );
                                            }
                                            if !hidden_for_menu.is_empty() {
                                                let ws_all = ws_fields.clone();
                                                menu = menu.separator().item(
                                                    PopupMenuItem::new(locale.show_all_columns())
                                                        .on_click(move |_, window, cx| {
                                                            let _ = ws_all.update(cx, |ws, cx| {
                                                                ws.show_all_columns(window, cx);
                                                            });
                                                        }),
                                                );
                                            }
                                            let ws_reset_all = ws_fields.clone();
                                            let ws_reset_order = ws_fields.clone();
                                            menu = menu
                                                .separator()
                                                .item(
                                                    PopupMenuItem::new(
                                                        locale.menu_reset_all_column_widths(),
                                                    )
                                                    .icon(IconName::RefreshCw)
                                                    .disabled(!has_custom_widths)
                                                    .on_click(move |_, window, cx| {
                                                        let _ = ws_reset_all.update(cx, |ws, cx| {
                                                            ws.reset_all_column_widths(window, cx);
                                                        });
                                                    }),
                                                )
                                                .item(
                                                    PopupMenuItem::new(
                                                        locale.menu_reset_column_order(),
                                                    )
                                                    .icon(IconName::RefreshCw)
                                                    .disabled(
                                                        !has_custom_order
                                                            || is_view_locked
                                                            || write_disabled,
                                                    )
                                                    .on_click(move |_, window, cx| {
                                                        let _ =
                                                            ws_reset_order.update(cx, |ws, cx| {
                                                                ws.reset_column_order(window, cx);
                                                            });
                                                    }),
                                                );
                                            menu
                                        }),
                                )
                            })
                            .when(has_active_view && !is_blocking, |el| {
                                let ws_lock = ws_weak.clone();
                                el.child(
                                    Button::new("btn-lock-view")
                                        .small()
                                        .disabled(write_disabled)
                                        .map(|b| {
                                            if is_view_locked {
                                                b.primary()
                                            } else {
                                                b.ghost()
                                            }
                                        })
                                        .icon(if is_view_locked {
                                            IconName::Lock
                                        } else {
                                            IconName::LockOpen
                                        })
                                        .label(if is_view_locked {
                                            locale.btn_view_locked()
                                        } else {
                                            locale.btn_lock_view()
                                        })
                                        .tooltip(if is_view_locked {
                                            locale.tooltip_unlock_view()
                                        } else {
                                            locale.tooltip_lock_view()
                                        })
                                        .on_click(move |_, window, cx| {
                                            let _ = ws_lock.update(cx, |ws, cx| {
                                                ws.toggle_active_view_lock(window, cx);
                                            });
                                        }),
                                )
                            })
                            .when((is_tree_view || is_grouped) && !is_blocking, |el| {
                                let ws_fold = ws_weak.clone();
                                el.child(
                                    Button::new("btn-tree-fold")
                                        .small()
                                        .ghost()
                                        .icon(IconName::ChevronsUpDown)
                                        .tooltip(format!(
                                            "{} / {}",
                                            locale.expand_all(),
                                            locale.collapse_all()
                                        ))
                                        .dropdown_menu(move |menu, _window, _cx| {
                                            let ws_e = ws_fold.clone();
                                            let ws_c = ws_fold.clone();
                                            menu.item(
                                                PopupMenuItem::new(locale.expand_all())
                                                    .icon(IconName::UnfoldVertical)
                                                    .on_click(move |_, _window, cx| {
                                                        let _ = ws_e.update(cx, |ws, cx| {
                                                            ws.table_state.update(
                                                                cx,
                                                                |table, cx| {
                                                                    table
                                                                        .delegate_mut()
                                                                        .snapshot
                                                                        .expand_all();
                                                                    table.refresh(cx);
                                                                },
                                                            );
                                                            cx.notify();
                                                        });
                                                    }),
                                            )
                                            .item(
                                                PopupMenuItem::new(locale.collapse_all())
                                                    .icon(IconName::FoldVertical)
                                                    .on_click(move |_, _window, cx| {
                                                        let _ = ws_c.update(cx, |ws, cx| {
                                                            ws.table_state.update(
                                                                cx,
                                                                |table, cx| {
                                                                    table
                                                                        .delegate_mut()
                                                                        .snapshot
                                                                        .collapse_all();
                                                                    table.refresh(cx);
                                                                },
                                                            );
                                                            cx.notify();
                                                        });
                                                    }),
                                            )
                                        }),
                                )
                            })
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap(px(2.0))
                                    .child(
                                        Button::new("btn-undo")
                                            .small()
                                            .ghost()
                                            .disabled(write_disabled || !can_undo)
                                            .icon(IconName::Undo2)
                                            .tooltip(format!("{} (Cmd+Z)", locale.menu_undo()))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.perform_undo(window, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("btn-redo")
                                            .small()
                                            .ghost()
                                            .disabled(write_disabled || !can_redo)
                                            .icon(IconName::Redo2)
                                            .tooltip(format!(
                                                "{} (Shift+Cmd+Z)",
                                                locale.menu_redo()
                                            ))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.perform_redo(window, cx);
                                            })),
                                    ),
                            )
                            .when(!self.active_table_name.is_empty() && !is_blocking, |el| {
                                let ws_io = ws_weak.clone();
                                el.child(
                                    Button::new("btn-import-export")
                                        .small()
                                        .ghost()
                                        .icon(IconName::ArrowDownUp)
                                        .tooltip(locale.menu_import_export())
                                        .dropdown_menu(move |menu, _window, _cx| {
                                            let ws_exp = ws_io.clone();
                                            let ws_imp = ws_io.clone();
                                            menu.item(
                                                PopupMenuItem::new(locale.menu_export_data())
                                                    .icon(IconName::FileDown)
                                                    .on_click(move |_, _window, cx| {
                                                        let _ = ws_exp.update(cx, |ws, cx| {
                                                            ws.open_export_sheet(cx);
                                                        });
                                                    }),
                                            )
                                            .item(
                                                PopupMenuItem::new(locale.menu_import_data())
                                                    .icon(IconName::FileUp)
                                                    .disabled(write_disabled)
                                                    .on_click(move |_, window, cx| {
                                                        let _ = ws_imp.update(cx, |ws, cx| {
                                                            ws.trigger_import_file_picker(
                                                                window, cx,
                                                            );
                                                        });
                                                    }),
                                            )
                                        }),
                                )
                            })
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap(px(2.0))
                                    .child(
                                        Button::new("btn-add-row")
                                            .small()
                                            .primary()
                                            .disabled(write_disabled)
                                            .icon(IconName::Plus)
                                            .label(locale.btn_new_row())
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.add_row(false, window, cx);
                                            })),
                                    )
                                    .when(is_tree_view, |el| {
                                        let ws_add = ws_weak.clone();
                                        el.child(
                                            Button::new("btn-add-row-menu")
                                                .small()
                                                .ghost()
                                                .compact()
                                                .disabled(write_disabled)
                                                .icon(IconName::ChevronDown)
                                                .tooltip(locale.menu_new_child_row())
                                                .dropdown_menu(move |menu, _window, _cx| {
                                                    let ws_s = ws_add.clone();
                                                    let ws_c = ws_add.clone();
                                                    menu.item(
                                                        PopupMenuItem::new(
                                                            locale.menu_new_sibling_row(),
                                                        )
                                                        .icon(IconName::Plus)
                                                        .on_click(move |_, window, cx| {
                                                            let _ = ws_s.update(cx, |ws, cx| {
                                                                ws.add_row(false, window, cx);
                                                            });
                                                        }),
                                                    )
                                                    .item(
                                                        PopupMenuItem::new(
                                                            locale.menu_new_child_row(),
                                                        )
                                                        .icon(IconName::CornerDownRight)
                                                        .on_click(move |_, window, cx| {
                                                            let _ = ws_c.update(cx, |ws, cx| {
                                                                ws.add_row(true, window, cx);
                                                            });
                                                        }),
                                                    )
                                                }),
                                        )
                                    }),
                            ),
                    ),
            )
    }

    pub(super) fn render_view_bar(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if self.active_table_name.is_empty() || self.loading_phase.is_blocking_grid() {
            return None;
        }
        let views = self.views_for_active_table();
        if views.is_empty() {
            return None;
        }
        let theme = cx.theme();
        let locale = current_locale(cx);
        let active_vid = self.active_view().map(|v| v.id);
        let (tree_enabled, has_select_col, has_date_col) = {
            let schema = &self.table_state.read(cx).delegate().snapshot.schema;
            (
                schema.tree_enabled,
                !available_kanban_group_columns(schema).is_empty(),
                !available_gantt_date_columns(schema).is_empty(),
            )
        };
        let can_delete = views.len() > 1;
        let write_disabled = self.is_read_only();
        let can_reorder =
            !write_disabled && views.len() > 1 && views.iter().all(|v| v.id > 0);
        let active_drop_target = if can_reorder && cx.has_active_drag() {
            self.view_tab_drop_target
        } else {
            None
        };
        let ws_weak = cx.entity().downgrade();

        Some(
            h_flex()
                .w_full()
                .min_w_0()
                .flex_wrap()
                .px_3()
                .py_1()
                .gap_1()
                .items_center()
                .border_b_1()
                .border_color(theme.border)
                .bg(theme.sidebar)
                .children(views.iter().map(|v| {
                    let vid = v.id;
                    let is_active = active_vid == Some(vid);
                    let is_locked = v.config.locked;
                    let vtype = v.view_type;
                    let icon = match vtype {
                        ViewType::TreeGrid => IconName::ListTree,
                        ViewType::Grid => IconName::Table2,
                        ViewType::Kanban => IconName::Kanban,
                        ViewType::Gantt => IconName::Calendar,
                    };
                    let view_label = if v.name == "Default" {
                        locale.view_default_name().to_string()
                    } else {
                        v.name.clone()
                    };
                    let ws_ctx = ws_weak.clone();
                    let ws_m = ws_weak.clone();
                    let ws_drag_move = ws_weak.clone();
                    let ws_drop = ws_weak.clone();
                    let lock_icon_color = if is_active {
                        theme::live_accent(theme.is_dark())
                    } else {
                        theme.muted_foreground
                    };
                    let is_being_dragged =
                        active_drop_target.is_some_and(|t| t.dragged_view_id == vid);
                    let drop_indicator_side = active_drop_target
                        .filter(|t| t.target_view_id == vid)
                        .map(|t| t.side);
                    let drag_payload = can_reorder.then(|| views::ViewTabDragPayload {
                        view_id: vid,
                        label: view_label.clone(),
                        view_type: vtype,
                        locked: is_locked,
                    });
                    h_flex()
                        .id(("view-pill", vid as usize))
                        .relative()
                        .px_2()
                        .py(px(3.0))
                        .gap_1()
                        .items_center()
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(if is_active {
                            theme.border
                        } else {
                            gpui_kit::transparent_black()
                        })
                        .bg(if is_active {
                            theme.background
                        } else {
                            gpui_kit::transparent_black()
                        })
                        .when(is_being_dragged, |el| el.opacity(0.45))
                        .hover(|s| {
                            if is_active {
                                s
                            } else {
                                s.bg(theme.secondary.opacity(0.6))
                            }
                        })
                        .when(can_reorder, |el| {
                            el.on_drag_move::<views::ViewTabDragPayload>(
                                move |e: &DragMoveEvent<views::ViewTabDragPayload>, _window, cx| {
                                    if e.bounds.contains(&e.event.position)
                                        && e.bounds.size.width > px(0.0)
                                    {
                                        let x_ratio = ((e.event.position.x - e.bounds.origin.x)
                                            / e.bounds.size.width)
                                            .clamp(0.0, 1.0);
                                        let dragged_id = e.drag(cx).view_id;
                                        let _ = ws_drag_move.update(cx, |ws, cx| {
                                            ws.update_view_tab_drag_target(
                                                dragged_id, vid, x_ratio, cx,
                                            );
                                        });
                                    } else {
                                        let _ = ws_drag_move.update(cx, |ws, cx| {
                                            ws.clear_view_tab_drag_target_if(vid, cx);
                                        });
                                    }
                                },
                            )
                            .on_drop::<views::ViewTabDragPayload>(
                                move |payload, window, cx| {
                                    let dragged_id = payload.view_id;
                                    let _ = ws_drop.update(cx, |ws, cx| {
                                        ws.commit_view_tab_drag_drop(dragged_id, vid, window, cx);
                                    });
                                },
                            )
                        })
                        .context_menu(move |menu, _window, cx| {
                            build_view_pill_menu(
                                menu,
                                &ws_ctx,
                                vid,
                                vtype,
                                is_locked,
                                write_disabled,
                                tree_enabled,
                                has_select_col,
                                has_date_col,
                                can_delete,
                                current_locale(cx),
                            )
                        })
                        .child(
                            h_flex()
                                .id(("view-pill-select", vid as usize))
                                .items_center()
                                .gap_1()
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.select_view(vid, window, cx);
                                }))
                                .when_some(drag_payload, |el, payload| {
                                    el.on_drag(payload, |payload, _pos, _window, cx| {
                                        cx.new(|_| ViewTabDragGhost {
                                            label: payload.label.clone(),
                                            view_type: payload.view_type,
                                            locked: payload.locked,
                                        })
                                    })
                                })
                                .child(Icon::new(icon).size(px(12.0)).text_color(if is_active {
                                    theme.foreground
                                } else {
                                    theme.muted_foreground
                                }))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(if is_active {
                                            gpui_kit::FontWeight::MEDIUM
                                        } else {
                                            gpui_kit::FontWeight::NORMAL
                                        })
                                        .text_color(if is_active {
                                            theme.foreground
                                        } else {
                                            theme.muted_foreground
                                        })
                                        .child(view_label),
                                )
                                .when(is_locked, |el| {
                                    el.child(
                                        Icon::new(IconName::Lock)
                                            .size(px(12.0))
                                            .text_color(lock_icon_color),
                                    )
                                }),
                        )
                        .when(is_active, |el| {
                            el.child(
                                Button::new(("view-pill-menu", vid as usize))
                                    .xsmall()
                                    .ghost()
                                    .compact()
                                    .disabled(write_disabled)
                                    .icon(IconName::Ellipsis)
                                    .dropdown_menu(move |menu, _window, _cx| {
                                        build_view_pill_menu(
                                            menu,
                                            &ws_m,
                                            vid,
                                            vtype,
                                            is_locked,
                                            write_disabled,
                                            tree_enabled,
                                            has_select_col,
                                            has_date_col,
                                            can_delete,
                                            locale,
                                        )
                                    }),
                            )
                        })
                        .when_some(drop_indicator_side, |el, side| {
                            let bar = div()
                                .absolute()
                                .top(px(2.0))
                                .bottom(px(2.0))
                                .w(px(2.0))
                                .rounded_full()
                                .bg(theme.primary);
                            el.child(match side {
                                views::ViewTabDropSide::Before => bar.left(px(-3.0)),
                                views::ViewTabDropSide::After => bar.right(px(-3.0)),
                            })
                        })
                }))
                .child(
                    Button::new("btn-add-view")
                        .xsmall()
                        .ghost()
                        .disabled(write_disabled)
                        .icon(IconName::Plus)
                        .label(locale.btn_add_view())
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_create_view_sheet(window, cx);
                        })),
                ),
        )
    }

    pub(super) fn render_multi_select_bar(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let count = self.multi_selected_count(cx);
        if count == 0 {
            return None;
        }
        let theme = cx.theme().clone();
        let is_dark = theme.is_dark();
        let locale = current_locale(cx);
        let (visible_count, is_tree_view, editable_cols, active_col, ref_choices) = {
            let table = self.table_state.read(cx);
            let delegate = table.delegate();
            let snap = &delegate.snapshot;
            let editable: Vec<teabloom_core::ColumnSchema> = snap
                .schema
                .columns
                .iter()
                .filter(|c| !c.is_virtual())
                .cloned()
                .collect();
            let active = self
                .batch_edit_popover
                .as_ref()
                .and_then(|f| snap.schema.column_by_name(&f.col_name).cloned());
            let refs = active
                .as_ref()
                .filter(|c| c.col_type == ColType::Reference)
                .map(|c| delegate.reference_choices(c))
                .unwrap_or_default();
            (
                snap.visible_count(),
                snap.is_tree_view(),
                editable,
                active,
                refs,
            )
        };
        let write_disabled = self.is_read_only() || self.loading_phase.is_blocking_grid();
        let all_visible_selected = visible_count > 0 && count >= visible_count;
        let batch_open = self.batch_edit_popover.is_some();
        let mod_key = if cfg!(target_os = "macos") { "⌘" } else { "Ctrl+" };
        let alt_key = if cfg!(target_os = "macos") { "⌥" } else { "Alt+" };
        let del_key = if cfg!(target_os = "macos") { "⌘⌫" } else { "Ctrl+Backspace" };

        let batch_editor_panel = if let (Some(form), Some(col)) = (&self.batch_edit_popover, active_col) {
            let col_type = col.col_type;
            let clear_to_null = form.clear_to_null;
            let bool_val = form.bool_value;
            let select_val = form.select_value.clone();
            let multi_vals = form.multi_values.clone();
            let ref_val = form.ref_value;
            let value_input = form.value_input.clone();
            let date_picker = form.date_picker.clone();
            let date_picker_open = form.date_picker_open;
            let is_read_only = self.is_read_only();
            let err_text = form.error.clone();
            let choices = col.options.choices.clone();

            let value_editor: gpui_kit::AnyElement = if clear_to_null {
                div()
                    .px_2()
                    .py_1()
                    .rounded(px(4.0))
                    .bg(theme.secondary)
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(locale.batch_edit_will_clear())
                    .into_any_element()
            } else {
                match col_type {
                    ColType::Boolean => h_flex()
                        .items_center()
                        .gap_1()
                        .child({
                            let mut b = Button::new("batch-bool-true").xsmall().label("true");
                            b = if bool_val { b.primary() } else { b.outline() };
                            b.on_click(cx.listener(|this, _, _, cx| {
                                if let Some(f) = &mut this.batch_edit_popover {
                                    f.bool_value = true;
                                    f.error = None;
                                }
                                cx.notify();
                            }))
                        })
                        .child({
                            let mut b = Button::new("batch-bool-false").xsmall().label("false");
                            b = if !bool_val { b.primary() } else { b.outline() };
                            b.on_click(cx.listener(|this, _, _, cx| {
                                if let Some(f) = &mut this.batch_edit_popover {
                                    f.bool_value = false;
                                    f.error = None;
                                }
                                cx.notify();
                            }))
                        })
                        .into_any_element(),
                    ColType::SingleSelect => h_flex()
                        .flex_wrap()
                        .items_center()
                        .gap_1()
                        .children(choices.into_iter().enumerate().map(|(idx, opt)| {
                            let active = select_val.as_deref() == Some(opt.value.as_str());
                            let val = opt.value.clone();
                            let mut b = Button::new(("batch-sel-opt", idx))
                                .xsmall()
                                .label(opt.value);
                            b = if active { b.primary() } else { b.outline() };
                            b.on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(f) = &mut this.batch_edit_popover {
                                    f.select_value = Some(val.clone());
                                    f.error = None;
                                }
                                cx.notify();
                            }))
                        }))
                        .into_any_element(),
                    ColType::MultiSelect => h_flex()
                        .flex_wrap()
                        .items_center()
                        .gap_1()
                        .children(choices.into_iter().enumerate().map(|(idx, opt)| {
                            let active = multi_vals.contains(&opt.value);
                            let val = opt.value.clone();
                            let mut b = Button::new(("batch-msel-opt", idx))
                                .xsmall()
                                .label(opt.value);
                            b = if active { b.primary() } else { b.outline() };
                            b.on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(f) = &mut this.batch_edit_popover {
                                    if let Some(pos) = f.multi_values.iter().position(|x| x == &val)
                                    {
                                        f.multi_values.remove(pos);
                                    } else {
                                        f.multi_values.push(val.clone());
                                    }
                                    f.error = None;
                                }
                                cx.notify();
                            }))
                        }))
                        .into_any_element(),
                    ColType::Reference => h_flex()
                        .flex_wrap()
                        .items_center()
                        .gap_1()
                        .children(ref_choices.into_iter().take(16).enumerate().map(
                            |(idx, (rid, label))| {
                                let active = ref_val == Some(rid);
                                let mut b = Button::new(("batch-ref-opt", idx))
                                    .xsmall()
                                    .label(label);
                                b = if active { b.primary() } else { b.outline() };
                                b.on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(f) = &mut this.batch_edit_popover {
                                        f.ref_value = Some(rid);
                                        f.error = None;
                                    }
                                    cx.notify();
                                }))
                            },
                        ))
                        .into_any_element(),
                    ColType::Date => {
                        let ws_sel = cx.entity().downgrade();
                        let ws_clr = ws_sel.clone();
                        let ws_open = ws_sel.clone();
                        let inp_sel = value_input.clone();
                        let inp_clr = value_input.clone();
                        let inp_open = value_input.clone();
                        let dp_open = date_picker.clone();
                        let callbacks = DatePickerCallbacks {
                            on_select: Rc::new(move |date, window, cx| {
                                let formatted = format_iso_date(date);
                                inp_sel.update(cx, |inp, cx| {
                                    inp.set_value(&formatted, window, cx);
                                });
                                let _ = ws_sel.update(cx, |ws, cx| {
                                    if let Some(f) = &mut ws.batch_edit_popover {
                                        f.clear_to_null = false;
                                        f.error = None;
                                        f.date_picker_open = false;
                                    }
                                    cx.notify();
                                });
                            }),
                            on_clear: Rc::new(move |window, cx| {
                                inp_clr.update(cx, |inp, cx| {
                                    inp.set_value("", window, cx);
                                });
                                let _ = ws_clr.update(cx, |ws, cx| {
                                    if let Some(f) = &mut ws.batch_edit_popover {
                                        f.clear_to_null = true;
                                        f.error = None;
                                        f.date_picker_open = false;
                                    }
                                    cx.notify();
                                });
                            }),
                            on_open_change: Rc::new(move |open, _, cx| {
                                if open {
                                    let raw = inp_open.read(cx).value().to_string();
                                    dp_open.update(cx, |p, cx| p.reset_to_text(&raw, cx));
                                }
                                let _ = ws_open.update(cx, |ws, cx| {
                                    if let Some(f) = &mut ws.batch_edit_popover {
                                        f.date_picker_open = open;
                                    }
                                    cx.notify();
                                });
                            }),
                        };
                        h_flex()
                            .items_center()
                            .gap_1()
                            .child(
                                div()
                                    .w(px(180.0))
                                    .child(Input::new(&value_input).xsmall()),
                            )
                            .child(render_date_picker_popover(
                                "batch-date-pop",
                                "batch-date-trigger",
                                date_picker,
                                !is_read_only && date_picker_open,
                                is_read_only,
                                gpui_kit::Anchor::TopLeft,
                                None,
                                callbacks,
                                cx,
                            ))
                            .into_any_element()
                    }
                    ColType::Text
                    | ColType::Url
                    | ColType::Attachment
                    | ColType::Integer
                    | ColType::Number
                    | ColType::CreatedAt
                    | ColType::UpdatedAt
                    | ColType::Formula => {
                        div()
                            .w(px(220.0))
                            .child(Input::new(&value_input).xsmall())
                            .into_any_element()
                    }
                }
            };

            Some(
                v_flex()
                    .w_full()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .bg(theme.sidebar)
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        h_flex()
                            .w_full()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(theme.muted_foreground)
                                    .child(locale.batch_edit_column_label()),
                            )
                            .children(editable_cols.into_iter().enumerate().map(|(idx, c)| {
                                let active = c.name == col.name;
                                let col_clone = c.clone();
                                let mut b = Button::new(("batch-col-pick", idx))
                                    .xsmall()
                                    .label(c.display_name);
                                b = if active { b.primary() } else { b.outline() };
                                b.on_click(cx.listener(move |this, _, window, cx| {
                                    if let Some(f) = &mut this.batch_edit_popover {
                                        f.switch_column(&col_clone, window, cx);
                                    }
                                    cx.notify();
                                }))
                            })),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(theme.muted_foreground)
                                            .child(locale.batch_edit_value_label()),
                                    )
                                    .child(value_editor)
                                    .child({
                                        let mut b = Button::new("batch-toggle-clear")
                                            .xsmall()
                                            .label(locale.batch_edit_clear_value());
                                        b = if clear_to_null { b.primary() } else { b.ghost() };
                                        b.on_click(cx.listener(|this, _, _, cx| {
                                            if let Some(f) = &mut this.batch_edit_popover {
                                                f.clear_to_null = !f.clear_to_null;
                                                f.error = None;
                                            }
                                            cx.notify();
                                        }))
                                    }),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        Button::new("batch-edit-cancel")
                                            .xsmall()
                                            .ghost()
                                            .label(locale.btn_cancel())
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.close_batch_edit_popover(cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("batch-edit-apply")
                                            .xsmall()
                                            .primary()
                                            .disabled(write_disabled)
                                            .icon(IconName::Check)
                                            .label(locale.batch_edit_apply(count))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.submit_batch_edit(window, cx);
                                            })),
                                    ),
                            ),
                    )
                    .when_some(err_text, |el, msg| {
                        el.child(
                            div()
                                .text_xs()
                                .text_color(theme::error_color(is_dark))
                                .child(msg),
                        )
                    }),
            )
        } else {
            None
        };

        Some(
            v_flex()
                .w_full()
                .children(batch_editor_panel)
                .child(
                    h_flex()
                        .w_full()
                        .min_h(px(36.0))
                        .px_3()
                        .py_1()
                        .gap_2()
                        .items_center()
                        .justify_between()
                        .bg(theme.primary.opacity(0.08))
                        .border_t_1()
                        .border_color(theme.primary.opacity(0.24))
                        .child(
                            h_flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_1()
                                        .px_2()
                                        .py(px(2.0))
                                        .rounded(px(4.0))
                                        .bg(theme.primary.opacity(0.16))
                                        .child(
                                            Icon::new(IconName::ListChecks)
                                                .size(px(13.0))
                                                .text_color(theme.primary),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(theme.primary)
                                                .child(locale.multi_selected_count(count)),
                                        ),
                                )
                                .when(!all_visible_selected, |el| {
                                    el.child(
                                        Button::new("btn-multi-select-all")
                                            .xsmall()
                                            .ghost()
                                            .label(locale.btn_select_all_visible(visible_count))
                                            .tooltip(format!("{mod_key}A"))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.select_all_visible_rows(cx);
                                            })),
                                    )
                                })
                                .child(
                                    Button::new("btn-multi-clear")
                                        .xsmall()
                                        .ghost()
                                        .label(locale.btn_clear_selection())
                                        .tooltip("Esc")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.clear_multi_selection(cx);
                                        })),
                                ),
                        )
                        .child(
                            h_flex()
                                .items_center()
                                .gap_1()
                                .child({
                                    let mut b = Button::new("btn-multi-batch-edit")
                                        .xsmall()
                                        .disabled(write_disabled)
                                        .icon(IconName::Pencil)
                                        .label(locale.batch_edit_label());
                                    b = if batch_open { b.primary() } else { b.outline() };
                                    b.on_click(cx.listener(|this, _, window, cx| {
                                        if this.batch_edit_popover.is_some() {
                                            this.close_batch_edit_popover(cx);
                                        } else {
                                            this.open_batch_edit_popover(window, cx);
                                        }
                                    }))
                                })
                                .child(
                                    Button::new("btn-multi-copy")
                                        .xsmall()
                                        .ghost()
                                        .icon(IconName::Copy)
                                        .label(locale.btn_copy())
                                        .tooltip(format!("{mod_key}C"))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.copy_selection_to_clipboard(cx);
                                        })),
                                )
                                .child(
                                    Button::new("btn-multi-duplicate")
                                        .xsmall()
                                        .ghost()
                                        .disabled(write_disabled)
                                        .icon(IconName::CopyPlus)
                                        .label(locale.btn_duplicate())
                                        .tooltip(format!("{mod_key}D"))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.duplicate_selected_rows(window, cx);
                                        })),
                                )
                                .when(is_tree_view, |el| {
                                    el.child(
                                        Button::new("btn-multi-move-up")
                                            .xsmall()
                                            .ghost()
                                            .compact()
                                            .disabled(write_disabled)
                                            .icon(IconName::ArrowUp)
                                            .tooltip(format!("{alt_key}↑"))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.move_selected_row_vertical(-1, window, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("btn-multi-move-down")
                                            .xsmall()
                                            .ghost()
                                            .compact()
                                            .disabled(write_disabled)
                                            .icon(IconName::ArrowDown)
                                            .tooltip(format!("{alt_key}↓"))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.move_selected_row_vertical(1, window, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("btn-multi-indent")
                                            .xsmall()
                                            .ghost()
                                            .compact()
                                            .disabled(write_disabled)
                                            .icon(IconName::ListIndentIncrease)
                                            .tooltip(format!("{mod_key}]"))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.indent_selected_row(window, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("btn-multi-outdent")
                                            .xsmall()
                                            .ghost()
                                            .compact()
                                            .disabled(write_disabled)
                                            .icon(IconName::ListIndentDecrease)
                                            .tooltip(format!("{mod_key}["))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.outdent_selected_row(window, cx);
                                            })),
                                    )
                                })
                                .child(
                                    Button::new("btn-multi-delete")
                                        .xsmall()
                                        .danger()
                                        .disabled(write_disabled)
                                        .icon(IconName::Trash)
                                        .label(locale.btn_delete())
                                        .tooltip(del_key)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.handle_delete_selected_row(window, cx);
                                        })),
                                ),
                        ),
                )
        )
    }

    pub(super) fn render_banner(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let banner = self.banner.as_ref()?;
        let theme = cx.theme();
        let locale = current_locale(cx);
        let is_dark = theme.is_dark();
        let (bg, border, text_col) = match &banner.kind {
            BannerKind::Info => (theme.muted, theme.border, theme.foreground),
            BannerKind::Warning
            | BannerKind::OfflineCached
            | BannerKind::VersionConflict
            | BannerKind::ConfirmDeleteChildren { .. }
            | BannerKind::ConfirmBatchDeleteChildren { .. } => {
                let warn = theme::warning_color(is_dark);
                (warn.opacity(0.10), warn.opacity(0.28), theme.foreground)
            }
            BannerKind::Error | BannerKind::ConfirmDeleteTable { .. } => {
                let err = theme::error_color(is_dark);
                (err.opacity(0.10), err.opacity(0.28), theme.foreground)
            }
        };

        let kind = banner.kind.clone();
        let text = banner.text.clone();

        Some(
            h_flex()
                .w_full()
                .min_w_0()
                .px_3()
                .py_2()
                .gap_3()
                .items_center()
                .justify_between()
                .bg(bg)
                .border_b_1()
                .border_color(border)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_xs()
                        .text_color(text_col)
                        .child(text),
                )
                .child(
                    h_flex()
                        .flex_shrink_0()
                        .items_center()
                        .gap_1()
                        .when_some(
                            match kind {
                                BannerKind::ConfirmDeleteChildren { row_id, .. } => Some(row_id),
                                _ => None,
                            },
                            |el, row_id| {
                                el.child(
                                    Button::new("btn-del-reparent")
                                        .small()
                                        .outline()
                                        .label(locale.btn_reparent_children())
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.delete_row_with_policy(
                                                row_id,
                                                ChildDeletePolicy::Reparent,
                                                window,
                                                cx,
                                            );
                                        })),
                                )
                                .child(
                                    Button::new("btn-del-cascade")
                                        .small()
                                        .danger()
                                        .label(locale.btn_delete_subtree())
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.delete_row_with_policy(
                                                row_id,
                                                ChildDeletePolicy::Cascade,
                                                window,
                                                cx,
                                            );
                                        })),
                                )
                            },
                        )
                        .when_some(
                            match &kind {
                                BannerKind::ConfirmBatchDeleteChildren { row_ids } => {
                                    Some(row_ids.clone())
                                }
                                _ => None,
                            },
                            |el, row_ids| {
                                let ids_reparent = row_ids.clone();
                                let ids_cascade = row_ids;
                                el.child(
                                    Button::new("btn-batch-del-reparent")
                                        .small()
                                        .outline()
                                        .label(locale.btn_reparent_children())
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.delete_rows_with_policy(
                                                ids_reparent.clone(),
                                                ChildDeletePolicy::Reparent,
                                                window,
                                                cx,
                                            );
                                        })),
                                )
                                .child(
                                    Button::new("btn-batch-del-cascade")
                                        .small()
                                        .danger()
                                        .label(locale.btn_delete_subtree())
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.delete_rows_with_policy(
                                                ids_cascade.clone(),
                                                ChildDeletePolicy::Cascade,
                                                window,
                                                cx,
                                            );
                                        })),
                                )
                            },
                        )
                        .when(matches!(kind, BannerKind::VersionConflict), |el| {
                            el.child(
                                Button::new("btn-reload-conflict")
                                    .small()
                                    .outline()
                                    .label(locale.btn_reload_table())
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.refresh_current_table(window, cx);
                                    })),
                            )
                        })
                        .when_some(
                            match kind.clone() {
                                BannerKind::ConfirmDeleteTable { table_name } => Some(table_name),
                                _ => None,
                            },
                            |el, table_name| {
                                el.child(
                                    Button::new("btn-confirm-drop-table")
                                        .small()
                                        .danger()
                                        .label(locale.btn_confirm_delete_table())
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.confirm_drop_table(table_name.clone(), window, cx);
                                        })),
                                )
                            },
                        )
                        .when(matches!(kind, BannerKind::OfflineCached), |el| {
                            el.child(
                                Button::new("btn-retry-offline")
                                    .small()
                                    .outline()
                                    .label(locale.btn_retry_connect())
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.connect_postgres(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("btn-config-pg-offline")
                                    .small()
                                    .ghost()
                                    .label(locale.btn_configure_pg())
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_settings_page(
                                            SettingsSection::Database,
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                        })
                        .when(
                            matches!(kind, BannerKind::Info | BannerKind::Warning)
                                && self.is_demo_mode(),
                            |el| {
                                el.child(
                                    Button::new("btn-config-pg-demo")
                                        .small()
                                        .outline()
                                        .label(locale.btn_connect_pg())
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.open_settings_page(
                                                SettingsSection::Database,
                                                window,
                                                cx,
                                            );
                                        })),
                                )
                            },
                        )
                        .child(
                            Button::new("btn-dismiss-banner")
                                .small()
                                .ghost()
                                .label(locale.btn_dismiss())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.banner = None;
                                    cx.notify();
                                })),
                        ),
                ),
        )
    }

    pub(super) fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let locale = current_locale(cx);
        let multi_count = self.multi_selected_count(cx);
        let selected_info: SharedString = if multi_count > 0 {
            locale.status_multi_selected(multi_count).into()
        } else {
            let table = self.table_state.read(cx);
            let delegate = table.delegate();
            let snap = &delegate.snapshot;
            if let Some((r, c)) = table.selected_cell() {
                if let Some(vis) = snap.data_row_at(r) {
                    let ver = snap.row(vis.row_id).map(|row| row.row_version).unwrap_or(0);
                    let col_name = if delegate.is_selection_col(c) {
                        "✓"
                    } else if delegate.is_row_num_col(c) {
                        "#"
                    } else if delegate.is_add_column_slot(c) {
                        "+"
                    } else {
                        delegate
                            .visible_column(c)
                            .map(|col| col.display_name.as_str())
                            .unwrap_or("?")
                    };
                    locale
                        .status_cell_info(r + 1, col_name, vis.row_id, ver, vis.depth)
                        .into()
                } else {
                    locale.status_ready().into()
                }
            } else if let Some(rid) = self.selection.read(cx).active_row_id() {
                locale.status_row_selected(rid).into()
            } else if self.tables.is_empty() && !self.loading_phase.is_blocking_grid() {
                locale.empty_tables_title().into()
            } else {
                locale.status_select_cell().into()
            }
        };

        let cached_count = self.table_cache.len();
        let right_hint: SharedString = match &self.db {
            DbBackend::Connecting {
                hydrated_from_cache,
                offline_error,
                ..
            } => {
                if offline_error.is_some() {
                    locale.status_pg_offline().into()
                } else if *hydrated_from_cache {
                    locale.status_pg_revalidating().into()
                } else {
                    locale.phase_connecting().into()
                }
            }
            DbBackend::Ready {
                kind: BackendKind::Postgres,
                ..
            } => locale
                .status_pg_connected(self.live_sync_active, cached_count)
                .into(),
            DbBackend::Ready {
                kind: BackendKind::Remote,
                ..
            } => {
                if self.live_sync_active {
                    format!("{} · {}", locale.status_web_remote(), locale.status_live()).into()
                } else {
                    format!(
                        "{} · {}",
                        locale.status_web_remote(),
                        locale.status_connected()
                    )
                    .into()
                }
            }
            DbBackend::Ready {
                kind: BackendKind::Sqlite { display_name },
                ..
            } => format!("SQLite · {display_name}").into(),
            DbBackend::Ready {
                kind: BackendKind::Demo { .. },
                ..
            } => locale.status_demo_hint().into(),
        };

        let phase_status = self.loading_phase.status_text(locale);
        let left_open = self.sidebar_open;
        let detail_visible = self.is_panel_visible(PANEL_DETAIL_CARD, cx);
        let summary_visible = self.is_panel_visible(PANEL_SUMMARY_BAR, cx);
        let chart_visible = self.is_panel_visible(PANEL_CHART_WIDGET, cx);
        let right_dock_open = self.is_right_dock_open(cx);
        let active_icon_color = theme.primary;
        let inactive_icon_color = theme.muted_foreground;
        #[cfg(not(target_family = "wasm"))]
        let is_dark = theme.is_dark();
        #[cfg(not(target_family = "wasm"))]
        let live_color = theme::live_accent(is_dark);

        #[cfg(not(target_family = "wasm"))]
        let update_badge: Option<(String, gpui_kit::Hsla, bool)> = match &self.updater.phase {
            UpdaterPhase::UpdateAvailable { manifest } => Some((
                locale.update_badge_available(&manifest.version),
                theme.primary,
                false,
            )),
            UpdaterPhase::Downloading {
                received_bytes,
                total_bytes,
                ..
            } => Some((
                locale.update_badge_downloading(download_percentage(*received_bytes, *total_bytes)),
                theme.primary,
                true,
            )),
            UpdaterPhase::Verifying { .. } => {
                Some((locale.update_badge_downloading(None), theme.primary, true))
            }
            UpdaterPhase::ReadyToRestart { .. } => {
                Some((locale.update_badge_ready().to_string(), live_color, false))
            }
            _ => None,
        };
        #[cfg(target_family = "wasm")]
        let update_badge: Option<(String, gpui_kit::Hsla, bool)> = None;

        h_flex()
            .w_full()
            .h(px(28.0))
            .px_2()
            .gap_1()
            .items_center()
            .border_t_1()
            .border_color(theme.border)
            .bg(theme.sidebar)
            .text_xs()
            .text_color(theme.muted_foreground)
            .child(
                h_flex()
                    .flex_shrink_0()
                    .items_center()
                    .child(
                        Button::new("status-toggle-left-sidebar")
                            .xsmall()
                            .ghost()
                            .compact()
                            .selected(left_open)
                            .toggled(left_open)
                            .icon(Icon::new(IconName::PanelLeft).size(px(14.0)).text_color(
                                if left_open {
                                    active_icon_color
                                } else {
                                    inactive_icon_color
                                },
                            ))
                            .tooltip_with_action(
                                locale.status_toggle_left_sidebar(),
                                &ToggleLeftSidebar,
                                Some("TeabloomWorkspace"),
                            )
                            .tooltip_placement(Placement::Top)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_left_sidebar(window, cx);
                            })),
                    )
                    .child(div().h(px(14.0)).w(px(1.0)).mx(px(6.0)).bg(theme.border))
                    .child(
                        Button::new("status-command-palette")
                            .xsmall()
                            .ghost()
                            .compact()
                            .icon(
                                Icon::new(IconName::Search)
                                    .size(px(12.0))
                                    .text_color(inactive_icon_color),
                            )
                            .label(if cfg!(target_os = "macos") {
                                "⌘K"
                            } else {
                                "Ctrl+K"
                            })
                            .tooltip_with_action(
                                locale.status_command_palette_tooltip(),
                                &ToggleCommandPalette,
                                None,
                            )
                            .tooltip_placement(Placement::Top)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_command_palette(window, cx);
                            })),
                    )
                    .child(div().h(px(14.0)).w(px(1.0)).mx(px(6.0)).bg(theme.border)),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .items_center()
                            .gap_2()
                            .when_some(phase_status, |el, status| {
                                el.child(Spinner::new().xsmall().color(theme.primary))
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .text_color(theme.foreground)
                                            .child(status),
                                    )
                                    .child(div().flex_shrink_0().child("·"))
                            })
                            .child(div().min_w_0().truncate().child(selected_info)),
                    )
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap_2()
                            .when_some(update_badge, |el, (badge_label, accent, spinning)| {
                                el.child(
                                    Button::new("status-update-badge")
                                        .xsmall()
                                        .ghost()
                                        .compact()
                                        .loading(spinning)
                                        .label(badge_label)
                                        .tooltip(locale.update_badge_tooltip())
                                        .tooltip_placement(Placement::Top)
                                        .text_color(accent)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.open_settings_page(
                                                SettingsSection::General,
                                                window,
                                                cx,
                                            );
                                        })),
                                )
                            })
                            .child(div().flex_shrink_0().child(right_hint)),
                    ),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap(px(2.0))
                    .child(div().h(px(14.0)).w(px(1.0)).mx(px(6.0)).bg(theme.border))
                    .child(
                        Button::new("status-toggle-detail-panel")
                            .xsmall()
                            .ghost()
                            .compact()
                            .selected(detail_visible)
                            .toggled(detail_visible)
                            .icon(Icon::new(IconName::FileText).size(px(14.0)).text_color(
                                if detail_visible {
                                    active_icon_color
                                } else {
                                    inactive_icon_color
                                },
                            ))
                            .tooltip(locale.status_toggle_detail_panel())
                            .tooltip_placement(Placement::Top)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_right_panel(PANEL_DETAIL_CARD, window, cx);
                            })),
                    )
                    .child(
                        Button::new("status-toggle-summary-panel")
                            .xsmall()
                            .ghost()
                            .compact()
                            .selected(summary_visible)
                            .toggled(summary_visible)
                            .icon(Icon::new(IconName::ChartPie).size(px(14.0)).text_color(
                                if summary_visible {
                                    active_icon_color
                                } else {
                                    inactive_icon_color
                                },
                            ))
                            .tooltip(locale.status_toggle_summary_panel())
                            .tooltip_placement(Placement::Top)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_right_panel(PANEL_SUMMARY_BAR, window, cx);
                            })),
                    )
                    .child(
                        Button::new("status-toggle-chart-panel")
                            .xsmall()
                            .ghost()
                            .compact()
                            .selected(chart_visible)
                            .toggled(chart_visible)
                            .icon(Icon::new(IconName::ChartColumn).size(px(14.0)).text_color(
                                if chart_visible {
                                    active_icon_color
                                } else {
                                    inactive_icon_color
                                },
                            ))
                            .tooltip(locale.status_toggle_chart_panel())
                            .tooltip_placement(Placement::Top)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_right_panel(PANEL_CHART_WIDGET, window, cx);
                            })),
                    )
                    .children({
                        #[cfg(not(target_family = "wasm"))]
                        let plugin_buttons: Vec<_> = {
                            let enabled_plugins: Vec<(String, String, Option<&'static str>)> = {
                                let host = self.plugin_host.read(cx);
                                host.discovered()
                                    .iter()
                                    .filter(|p| p.is_ready() && host.is_enabled(&p.id))
                                    .map(|p| (p.id.clone(), p.name.clone(), p.panel_name))
                                    .collect()
                            };
                            enabled_plugins
                                .into_iter()
                                .enumerate()
                                .map(|(idx, (pid, pname, panel_name))| {
                                    let visible = panel_name
                                        .is_some_and(|pn| self.is_panel_visible(pn, cx));
                                    Button::new(("status-toggle-plugin-panel", idx))
                                        .xsmall()
                                        .ghost()
                                        .compact()
                                        .selected(visible)
                                        .toggled(visible)
                                        .icon(Icon::new(IconName::Puzzle).size(px(14.0)).text_color(
                                            if visible {
                                                active_icon_color
                                            } else {
                                                inactive_icon_color
                                            },
                                        ))
                                        .tooltip(locale.status_toggle_plugin_panel(&pname))
                                        .tooltip_placement(Placement::Top)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.open_or_toggle_plugin_panel(&pid, window, cx);
                                        }))
                                })
                                .collect()
                        };
                        #[cfg(target_family = "wasm")]
                        let plugin_buttons: Vec<Button> = Vec::new();
                        plugin_buttons
                    })
                    .child(
                        Button::new("status-toggle-right-dock")
                            .xsmall()
                            .ghost()
                            .compact()
                            .selected(right_dock_open)
                            .toggled(right_dock_open)
                            .icon(Icon::new(IconName::PanelRight).size(px(14.0)).text_color(
                                if right_dock_open {
                                    active_icon_color
                                } else {
                                    inactive_icon_color
                                },
                            ))
                            .tooltip_with_action(
                                locale.status_toggle_right_dock(),
                                &ToggleRightDock,
                                Some("TeabloomWorkspace"),
                            )
                            .tooltip_placement(Placement::Top)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_right_dock(window, cx);
                            })),
                    ),
            )
    }
}

#[allow(clippy::too_many_arguments)]
fn build_view_pill_menu(
    mut menu: PopupMenu,
    ws: &gpui_kit::WeakEntity<WorkspaceView>,
    vid: i64,
    vtype: ViewType,
    is_locked: bool,
    write_disabled: bool,
    tree_enabled: bool,
    has_select_col: bool,
    has_date_col: bool,
    can_delete: bool,
    locale: crate::i18n::Locale,
) -> PopupMenu {
    let ws_lock = ws.clone();
    let (lock_label, lock_icon) = if is_locked {
        (locale.menu_unlock_view(), IconName::LockOpen)
    } else {
        (locale.menu_lock_view(), IconName::Lock)
    };
    let config_disabled = write_disabled || is_locked;

    menu = menu
        .item(
            PopupMenuItem::new(lock_label)
                .icon(lock_icon)
                .disabled(write_disabled)
                .on_click(move |_, window, cx| {
                    let _ = ws_lock.update(cx, |ws, cx| {
                        ws.toggle_view_lock(vid, window, cx);
                    });
                }),
        )
        .separator();

    let ws_r = ws.clone();
    menu = menu.item(
        PopupMenuItem::new(locale.menu_rename_view())
            .icon(IconName::Settings2)
            .disabled(config_disabled)
            .on_click(move |_, window, cx| {
                let _ = ws_r.update(cx, |ws, cx| {
                    ws.open_rename_view_sheet(vid, window, cx);
                });
            }),
    );

    let ws_dup = ws.clone();
    menu = menu.item(
        PopupMenuItem::new(locale.menu_duplicate_view())
            .icon(IconName::Copy)
            .disabled(write_disabled)
            .on_click(move |_, window, cx| {
                let _ = ws_dup.update(cx, |ws, cx| {
                    ws.duplicate_view(vid, window, cx);
                });
            }),
    );

    match vtype {
        ViewType::TreeGrid => {
            let ws_t = ws.clone();
            menu = menu.item(
                PopupMenuItem::new(locale.menu_switch_flat())
                    .disabled(config_disabled)
                    .on_click(move |_, window, cx| {
                        let _ = ws_t.update(cx, |ws, cx| {
                            ws.switch_view_to_type(vid, ViewType::Grid, window, cx);
                        });
                    }),
            );
            if has_select_col {
                let ws_k = ws.clone();
                menu = menu.item(
                    PopupMenuItem::new(locale.menu_switch_kanban())
                        .icon(IconName::Kanban)
                        .disabled(config_disabled)
                        .on_click(move |_, window, cx| {
                            let _ = ws_k.update(cx, |ws, cx| {
                                ws.switch_view_to_type(vid, ViewType::Kanban, window, cx);
                            });
                        }),
                );
            }
            if has_date_col {
                let ws_g = ws.clone();
                menu = menu.item(
                    PopupMenuItem::new(locale.menu_switch_gantt())
                        .icon(IconName::Calendar)
                        .disabled(config_disabled)
                        .on_click(move |_, window, cx| {
                            let _ = ws_g.update(cx, |ws, cx| {
                                ws.switch_view_to_type(vid, ViewType::Gantt, window, cx);
                            });
                        }),
                );
            }
        }
        ViewType::Grid => {
            if tree_enabled {
                let ws_t = ws.clone();
                menu = menu.item(
                    PopupMenuItem::new(locale.menu_switch_tree())
                        .disabled(config_disabled)
                        .on_click(move |_, window, cx| {
                            let _ = ws_t.update(cx, |ws, cx| {
                                ws.switch_view_to_type(vid, ViewType::TreeGrid, window, cx);
                            });
                        }),
                );
            }
            if has_select_col {
                let ws_k = ws.clone();
                menu = menu.item(
                    PopupMenuItem::new(locale.menu_switch_kanban())
                        .icon(IconName::Kanban)
                        .disabled(config_disabled)
                        .on_click(move |_, window, cx| {
                            let _ = ws_k.update(cx, |ws, cx| {
                                ws.switch_view_to_type(vid, ViewType::Kanban, window, cx);
                            });
                        }),
                );
            }
            if has_date_col {
                let ws_g = ws.clone();
                menu = menu.item(
                    PopupMenuItem::new(locale.menu_switch_gantt())
                        .icon(IconName::Calendar)
                        .disabled(config_disabled)
                        .on_click(move |_, window, cx| {
                            let _ = ws_g.update(cx, |ws, cx| {
                                ws.switch_view_to_type(vid, ViewType::Gantt, window, cx);
                            });
                        }),
                );
            }
        }
        ViewType::Kanban => {
            let ws_t = ws.clone();
            let (label, target) = if tree_enabled {
                (locale.menu_switch_tree(), ViewType::TreeGrid)
            } else {
                (locale.menu_switch_flat(), ViewType::Grid)
            };
            menu = menu.item(
                PopupMenuItem::new(label)
                    .disabled(config_disabled)
                    .on_click(move |_, window, cx| {
                        let _ = ws_t.update(cx, |ws, cx| {
                            ws.switch_view_to_type(vid, target, window, cx);
                        });
                    }),
            );
            if has_date_col {
                let ws_g = ws.clone();
                menu = menu.item(
                    PopupMenuItem::new(locale.menu_switch_gantt())
                        .icon(IconName::Calendar)
                        .disabled(config_disabled)
                        .on_click(move |_, window, cx| {
                            let _ = ws_g.update(cx, |ws, cx| {
                                ws.switch_view_to_type(vid, ViewType::Gantt, window, cx);
                            });
                        }),
                );
            }
        }
        ViewType::Gantt => {
            let ws_t = ws.clone();
            let (label, target) = if tree_enabled {
                (locale.menu_switch_tree(), ViewType::TreeGrid)
            } else {
                (locale.menu_switch_flat(), ViewType::Grid)
            };
            menu = menu.item(
                PopupMenuItem::new(label)
                    .disabled(config_disabled)
                    .on_click(move |_, window, cx| {
                        let _ = ws_t.update(cx, |ws, cx| {
                            ws.switch_view_to_type(vid, target, window, cx);
                        });
                    }),
            );
            if has_select_col {
                let ws_k = ws.clone();
                menu = menu.item(
                    PopupMenuItem::new(locale.menu_switch_kanban())
                        .icon(IconName::Kanban)
                        .disabled(config_disabled)
                        .on_click(move |_, window, cx| {
                            let _ = ws_k.update(cx, |ws, cx| {
                                ws.switch_view_to_type(vid, ViewType::Kanban, window, cx);
                            });
                        }),
                );
            }
        }
    }

    let ws_d = ws.clone();
    menu.separator().item(
        PopupMenuItem::new(locale.menu_delete_view())
            .icon(IconName::Trash)
            .disabled(config_disabled || !can_delete)
            .on_click(move |_, window, cx| {
                let _ = ws_d.update(cx, |ws, cx| {
                    ws.delete_view(vid, window, cx);
                });
            }),
    )
}
