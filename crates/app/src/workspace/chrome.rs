use std::collections::HashSet;

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Placement, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::Input,
    menu::{DropdownMenu as _, PopupMenuItem},
    skeleton::Skeleton,
    spinner::Spinner,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Context, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, div, px,
};
use teabloom_core::{ChildDeletePolicy, ViewType};

use crate::i18n::{current_locale, format_i64};
use crate::panels::{PANEL_DETAIL_CARD, PANEL_SUMMARY_BAR};
use crate::sheets::SettingsSection;
use crate::theme;

use super::*;

impl WorkspaceView {
    // -----------------------------------------------------------------------
    // Rendering
    // -----------------------------------------------------------------------

    pub(super) fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let locale = current_locale(cx);
        let is_dark = theme.is_dark();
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

        let status_dot = if is_pg {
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
            (DbBackend::Connected { .. }, LoadingPhase::Seeding { .. }) => locale.status_seeding(),
            (DbBackend::Connected { .. }, _) => {
                if self.live_sync_active {
                    locale.status_live()
                } else {
                    locale.status_connected()
                }
            }
            (DbBackend::DemoInMemory { .. }, _) => locale.status_demo(),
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
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(concat!("v", env!("CARGO_PKG_VERSION"))),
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
                    ),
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
        let (title, is_tree_view, visible, total, all_cols) = {
            let snap = &self.table_state.read(cx).delegate().snapshot;
            (
                snap.schema.display_name.clone(),
                snap.is_tree_view(),
                snap.visible_count(),
                snap.total_rows(),
                snap.schema
                    .columns
                    .iter()
                    .map(|c| (c.name.clone(), c.display_name.clone()))
                    .collect::<Vec<_>>(),
            )
        };
        let hidden_cols: HashSet<String> = self
            .active_view()
            .map(|v| v.config.hidden_columns.iter().cloned().collect())
            .unwrap_or_default();
        let hidden_count = hidden_cols.len();
        let is_read_only = self.is_read_only();
        let is_blocking = self.loading_phase.is_blocking_grid();
        let write_disabled = is_read_only || is_blocking;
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
                    .when(!is_blocking, |el| {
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
                    .child(
                        div()
                            .w(px(168.0))
                            .min_w(px(88.0))
                            .flex_shrink(1.0)
                            .child(Input::new(&self.filter_input).small().disabled(is_blocking)),
                    )
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap_2()
                            .when(!all_cols.is_empty() && !is_blocking, |el| {
                                let fields_label = locale.fields_label(hidden_count);
                                let cols_for_menu = all_cols.clone();
                                let hidden_for_menu = hidden_cols.clone();
                                let ws_fields = ws_weak.clone();
                                el.child(
                                    Button::new("btn-fields-visibility")
                                        .small()
                                        .ghost()
                                        .icon(if hidden_count > 0 {
                                            IconName::EyeOff
                                        } else {
                                            IconName::Eye
                                        })
                                        .label(fields_label)
                                        .dropdown_menu(move |mut menu, _window, _cx| {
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
                                            menu
                                        }),
                                )
                            })
                            .when(is_tree_view && !is_blocking, |el| {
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
        let tree_enabled = self
            .table_state
            .read(cx)
            .delegate()
            .snapshot
            .schema
            .tree_enabled;
        let can_delete = views.len() > 1;
        let write_disabled = self.is_read_only();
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
                    let vtype = v.view_type;
                    let icon = match vtype {
                        ViewType::TreeGrid => IconName::ListTree,
                        ViewType::Grid => IconName::Table2,
                    };
                    let view_label = if v.name == "Default" {
                        locale.view_default_name().to_string()
                    } else {
                        v.name.clone()
                    };
                    let ws_m = ws_weak.clone();
                    h_flex()
                        .id(("view-pill", vid as usize))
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
                        .hover(|s| {
                            if is_active {
                                s
                            } else {
                                s.bg(theme.secondary.opacity(0.6))
                            }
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
                                ),
                        )
                        .when(is_active, |el| {
                            el.child(
                                Button::new(("view-pill-menu", vid as usize))
                                    .xsmall()
                                    .ghost()
                                    .compact()
                                    .disabled(write_disabled)
                                    .icon(IconName::Ellipsis)
                                    .dropdown_menu(move |mut menu, _window, _cx| {
                                        let ws_r = ws_m.clone();
                                        menu = menu.item(
                                            PopupMenuItem::new(locale.menu_rename_view())
                                                .icon(IconName::Settings2)
                                                .on_click(move |_, window, cx| {
                                                    let _ = ws_r.update(cx, |ws, cx| {
                                                        ws.open_rename_view_sheet(vid, window, cx);
                                                    });
                                                }),
                                        );
                                        if tree_enabled {
                                            let ws_t = ws_m.clone();
                                            let toggle_label = match vtype {
                                                ViewType::TreeGrid => locale.menu_switch_flat(),
                                                ViewType::Grid => locale.menu_switch_tree(),
                                            };
                                            menu = menu.item(
                                                PopupMenuItem::new(toggle_label).on_click(
                                                    move |_, window, cx| {
                                                        let _ = ws_t.update(cx, |ws, cx| {
                                                            ws.toggle_view_type(vid, window, cx);
                                                        });
                                                    },
                                                ),
                                            );
                                        }
                                        let ws_d = ws_m.clone();
                                        menu = menu.separator().item(
                                            PopupMenuItem::new(locale.menu_delete_view())
                                                .icon(IconName::Trash)
                                                .disabled(!can_delete)
                                                .on_click(move |_, window, cx| {
                                                    let _ = ws_d.update(cx, |ws, cx| {
                                                        ws.delete_view(vid, window, cx);
                                                    });
                                                }),
                                        );
                                        menu
                                    }),
                            )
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
            | BannerKind::ConfirmDeleteChildren { .. } => {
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
                .px_3()
                .py_2()
                .gap_2()
                .items_center()
                .justify_between()
                .bg(bg)
                .border_b_1()
                .border_color(border)
                .child(div().text_xs().text_color(text_col).child(text))
                .child(
                    h_flex()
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
                                && matches!(self.db, DbBackend::DemoInMemory { .. }),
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
        let selected_info: SharedString = {
            let table = self.table_state.read(cx);
            let delegate = table.delegate();
            let snap = &delegate.snapshot;
            if let Some((r, c)) = table.selected_cell() {
                if let Some(vis) = snap.visible_row(r) {
                    let ver = snap.row(vis.row_id).map(|row| row.row_version).unwrap_or(0);
                    let col_name = if delegate.is_add_column_slot(c) {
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
            DbBackend::Connected { .. } => locale
                .status_pg_connected(self.live_sync_active, cached_count)
                .into(),
            DbBackend::DemoInMemory { .. } => locale.status_demo_hint().into(),
        };

        let phase_status = self.loading_phase.status_text(locale);
        let left_open = self.sidebar_open;
        let detail_visible = self.is_panel_visible(PANEL_DETAIL_CARD, cx);
        let summary_visible = self.is_panel_visible(PANEL_SUMMARY_BAR, cx);
        let right_dock_open = self.is_right_dock_open(cx);
        let active_icon_color = theme.primary;
        let inactive_icon_color = theme.muted_foreground;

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
                    .child(div().flex_shrink_0().child(right_hint)),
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
