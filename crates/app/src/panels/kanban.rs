//! Kanban board renderer and drag-and-drop interaction for `ViewType::Kanban`.
//!
//! Pure domain lane projection lives in `teabloom_core::kanban::build_kanban_board`.
//! Writes reuse `WorkspaceView::commit_cell_value` (optimistic lock + formula recalc + Undo/Redo)
//! and `WorkspaceView::create_row_with_values` (`UndoEntry::RowCreated`).

use std::collections::HashSet;

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputState},
    menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem},
    scroll::Scrollbar,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    MouseButton, ParentElement as _, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement as _, Styled as _, WeakEntity, Window, div, px,
};
use teabloom_core::{
    CellValue, ChildDeletePolicy, ColType, ColumnSchema, KanbanBoardState, KanbanLane,
    KanbanLaneKey, KanbanViewConfig, RowId, build_kanban_board,
};

use crate::delegate::{TreeGridDelegate, format_timestamp_local_short};
use crate::i18n::{Locale, current_locale};
use crate::theme;
use crate::workspace::WorkspaceView;

use super::tree_grid::TreeGridPanel;

/// Drag payload carried by GPUI's native `on_drag` / `drag_over` / `on_drop` pipeline.
#[derive(Clone, Debug)]
pub(crate) struct KanbanDragPayload {
    pub row_id: RowId,
    pub source_lane: KanbanLaneKey,
    pub title: String,
}

/// Floating ghost preview rendered under the cursor while dragging a Kanban card.
struct KanbanDragGhost {
    title: String,
}

impl Render for KanbanDragGhost {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .w(px(240.0))
            .px_3()
            .py_2()
            .rounded(px(8.0))
            .bg(theme.background)
            .border_1()
            .border_color(theme.primary)
            .shadow_md()
            .text_xs()
            .font_weight(gpui_kit::FontWeight::MEDIUM)
            .text_color(theme.foreground)
            .overflow_hidden()
            .whitespace_nowrap()
            .text_ellipsis()
            .child(self.title.clone())
    }
}

pub(crate) struct KanbanRenderContext<'a> {
    pub ws_weak: WeakEntity<WorkspaceView>,
    pub panel_weak: WeakEntity<TreeGridPanel>,
    pub board_scroll_handle: &'a ScrollHandle,
    pub delegate: &'a TreeGridDelegate,
    pub config: &'a KanbanViewConfig,
    pub hidden_columns: &'a [String],
    pub selected_row_id: Option<RowId>,
    pub is_read_only: bool,
    pub is_view_locked: bool,
    pub active_filter_non_empty: bool,
    pub quick_add_lane: Option<&'a KanbanLaneKey>,
    pub quick_add_input: Option<&'a Entity<InputState>>,
    pub collapsed_lanes: &'a HashSet<KanbanLaneKey>,
    pub suppress_context_menu: bool,
}

/// Pure helper returning ordered target lanes for the "Move to Lane" card submenu:
/// `Ungrouped` followed by all defined `SelectOption` choices, excluding the card's
/// current lane and never listing orphan lanes as destinations.
pub(crate) fn move_to_lane_targets(
    group_col: &ColumnSchema,
    current_lane: &KanbanLaneKey,
) -> Vec<KanbanLaneKey> {
    let mut targets = Vec::with_capacity(group_col.options.choices.len() + 1);
    if !matches!(current_lane, KanbanLaneKey::Ungrouped) {
        targets.push(KanbanLaneKey::Ungrouped);
    }
    for choice in &group_col.options.choices {
        let key = KanbanLaneKey::Option(choice.value.clone());
        if &key != current_lane {
            targets.push(key);
        }
    }
    targets
}

/// Computes the next horizontal scroll offset `x` (clamped to `[-max_x, 0.0]`)
/// when a platform dispatches Shift+vertical wheel without pre-swapping `delta.y`
/// into `delta.x` (e.g. Wayland). Returns `None` if no horizontal scroll applies.
fn compute_shift_wheel_scroll_x(current_x: f32, max_x: f32, delta_y: f32) -> Option<f32> {
    if max_x <= 0.0 || delta_y == 0.0 || !delta_y.is_finite() {
        return None;
    }
    let clamped_current = current_x.clamp(-max_x, 0.0);
    let next_x = (clamped_current + delta_y).clamp(-max_x, 0.0);
    if (next_x - clamped_current).abs() <= f32::EPSILON {
        None
    } else {
        Some(next_x)
    }
}

pub(crate) fn render_kanban_board(
    ctx: &KanbanRenderContext<'_>,
    cx: &Context<TreeGridPanel>,
) -> AnyElement {
    let theme = cx.theme().clone();
    let is_dark = theme.is_dark();
    let locale = current_locale(cx);

    let board = build_kanban_board(&ctx.delegate.snapshot, ctx.config, ctx.hidden_columns);
    match board {
        KanbanBoardState::MissingGroupColumn {
            configured_name,
            available_select_cols,
        } => render_missing_group_column(
            &configured_name,
            &available_select_cols,
            &ctx.ws_weak,
            ctx.is_read_only,
            locale,
            &theme,
        ),
        KanbanBoardState::Ready {
            group_col,
            card_cols,
            lanes,
            total_cards: _,
            hidden_empty_lane_count,
        } => {
            if lanes.is_empty() && hidden_empty_lane_count > 0 {
                return render_all_lanes_hidden(ctx, locale, &theme);
            }

            let primary_col = ctx.delegate.snapshot.schema.primary_column().cloned();
            let ws_canvas = ctx.ws_weak.clone();
            let panel_canvas = ctx.panel_weak.clone();
            let hide_empty = ctx.config.hide_empty_lanes;
            let has_collapsed = !ctx.collapsed_lanes.is_empty();
            let read_only = ctx.is_read_only;
            let scroll_handle_wheel = ctx.board_scroll_handle.clone();
            let panel_weak_wheel = ctx.panel_weak.clone();

            // Flatten the horizontal scroll container so lanes are direct flex-row
            // children of the `overflow_x_scroll` element: GPUI computes `content_size`
            // from the bounding box of direct children, so wrapping lanes in an
            // intermediate block child previously clamped `scroll_max.x` to 0.
            let board_el = div()
                .relative()
                .size_full()
                .min_w_0()
                .min_h(px(0.0))
                .overflow_hidden()
                .bg(theme.background)
                .child(
                    h_flex()
                        .id("kanban-board-scroll")
                        .size_full()
                        .min_w_0()
                        .min_h(px(0.0))
                        .p_3()
                        .pb_4()
                        .gap_3()
                        .items_start()
                        .overflow_x_scroll()
                        .restrict_scroll_to_axis()
                        .track_scroll(ctx.board_scroll_handle)
                        .on_scroll(move |event, window, cx| {
                            if !event.modifiers.shift {
                                return;
                            }
                            let delta = event.delta.pixel_delta(window.line_height());
                            if delta.x != px(0.0) || delta.y == px(0.0) {
                                return;
                            }
                            let max_x: f32 = scroll_handle_wheel.max_offset().x.into();
                            let mut offset = scroll_handle_wheel.offset();
                            let current_x: f32 = offset.x.into();
                            let delta_y: f32 = delta.y.into();
                            if let Some(next_x) =
                                compute_shift_wheel_scroll_x(current_x, max_x, delta_y)
                            {
                                offset.x = px(next_x);
                                scroll_handle_wheel.set_offset(offset);
                                let _ = panel_weak_wheel.update(cx, |_, cx| cx.notify());
                                cx.stop_propagation();
                            }
                        })
                        .children(lanes.iter().enumerate().map(|(lane_ix, lane)| {
                            render_lane(
                                lane_ix,
                                lane,
                                &group_col,
                                primary_col.as_ref(),
                                &card_cols,
                                ctx,
                                locale,
                                &theme,
                                is_dark,
                            )
                        })),
                )
                .child(
                    div()
                        .absolute()
                        .left_0()
                        .right_0()
                        .bottom_0()
                        .h(Scrollbar::width())
                        .child(
                            Scrollbar::horizontal(ctx.board_scroll_handle)
                                .viewport_from_layout(),
                        ),
                );
            let is_view_locked = ctx.is_view_locked;
            if ctx.suppress_context_menu {
                board_el.into_any_element()
            } else {
                board_el
                    .context_menu(move |menu, _window, cx| {
                        build_board_canvas_context_menu(
                            menu,
                            &ws_canvas,
                            &panel_canvas,
                            hide_empty,
                            has_collapsed,
                            read_only,
                            is_view_locked,
                            current_locale(cx),
                        )
                    })
                    .into_any_element()
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_lane(
    lane_ix: usize,
    lane: &KanbanLane,
    group_col: &ColumnSchema,
    primary_col: Option<&ColumnSchema>,
    card_cols: &[ColumnSchema],
    ctx: &KanbanRenderContext<'_>,
    locale: Locale,
    theme: &gpui_kit::component::theme::Theme,
    is_dark: bool,
) -> AnyElement {
    let group_col_name = group_col.name.as_str();
    let lane_key = lane.key.clone();
    let lane_title: String = match &lane.key {
        KanbanLaneKey::Ungrouped => locale.kanban_ungrouped_lane().to_string(),
        KanbanLaneKey::Option(v) | KanbanLaneKey::Orphan(v) => v.clone(),
    };
    let card_count = lane.row_ids.len();
    let is_orphan = lane.key.is_orphan();
    let is_ungrouped = lane.key.is_ungrouped();
    let is_collapsed = ctx.collapsed_lanes.contains(&lane.key);
    let is_quick_adding = ctx.quick_add_lane == Some(&lane.key);

    let (dot_color, pill_bg, pill_fg) = if is_ungrouped {
        (
            theme.muted_foreground,
            theme.secondary,
            theme.muted_foreground,
        )
    } else if is_orphan {
        let warn = theme::warning_color(is_dark);
        (warn, warn.opacity(0.14), warn)
    } else {
        theme::resolve_option_colors(lane.option.as_ref(), is_dark)
    };

    let lane_key_for_drag_over = lane_key.clone();
    let lane_key_for_drop = lane_key.clone();
    let group_col_for_drop = group_col_name.to_string();
    let ws_for_drop = ctx.ws_weak.clone();
    let read_only = ctx.is_read_only;

    let lane_id = SharedString::from(format!("kanban-lane-{lane_ix}-{}", lane_key.stable_id()));
    let cards_scroll_id = SharedString::from(format!("kanban-lane-cards-{lane_ix}"));

    let ws_lane_menu = ctx.ws_weak.clone();
    let panel_lane_menu = ctx.panel_weak.clone();
    let lane_key_for_menu = lane_key.clone();
    let hide_empty = ctx.config.hide_empty_lanes;
    let has_collapsed = !ctx.collapsed_lanes.is_empty();

    if is_collapsed {
        let panel_expand = ctx.panel_weak.clone();
        let lane_key_for_expand = lane_key.clone();
        let compact_title: String = lane_title.chars().take(6).collect();
        let collapsed_el = v_flex()
            .id(lane_id)
            .w(px(44.0))
            .flex_shrink_0()
            .h_full()
            .min_h(px(160.0))
            .py_2()
            .px_1()
            .gap_2()
            .items_center()
            .rounded(px(10.0))
            .bg(theme.muted.opacity(0.65))
            .border_1()
            .border_color(theme.border)
            .cursor_pointer()
            .hover(|s| s.border_color(theme.primary.opacity(0.5)))
            .on_click(move |_, _window, cx| {
                let _ = panel_expand.update(cx, |panel, cx| {
                    panel.expand_kanban_lane(&lane_key_for_expand, cx);
                });
            })
            .when(!read_only, |el| {
                let primary = theme.primary;
                el.drag_over::<KanbanDragPayload>(move |style, payload, _window, _cx| {
                    if payload.source_lane != lane_key_for_drag_over {
                        style.border_color(primary).bg(primary.opacity(0.08))
                    } else {
                        style
                    }
                })
                .on_drop::<KanbanDragPayload>(move |payload, window, cx| {
                    if payload.source_lane == lane_key_for_drop {
                        return;
                    }
                    let target_val = lane_key_for_drop.target_cell_value();
                    let col_name = group_col_for_drop.clone();
                    let row_id = payload.row_id;
                    let _ = ws_for_drop.update(cx, |ws, cx| {
                        ws.commit_cell_value(row_id, col_name, target_val, window, cx);
                    });
                })
            })
            .child(div().size(px(8.0)).rounded_full().flex_shrink_0().bg(dot_color))
            .child(
                div()
                    .px_1()
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .bg(theme.background.opacity(0.85))
                    .text_xs()
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(theme.muted_foreground)
                    .child(card_count.to_string()),
            )
            .child(
                Icon::new(IconName::ChevronRight)
                    .size(px(12.0))
                    .text_color(theme.muted_foreground),
            )
            .child(
                div()
                    .w_full()
                    .px(px(2.0))
                    .text_xs()
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(pill_fg)
                    .text_center()
                    .overflow_hidden()
                    .child(compact_title),
            );
        let is_view_locked = ctx.is_view_locked;
        return if ctx.suppress_context_menu {
            collapsed_el.into_any_element()
        } else {
            collapsed_el
                .context_menu(move |menu, _window, cx| {
                    build_lane_context_menu(
                        menu,
                        &ws_lane_menu,
                        &panel_lane_menu,
                        &lane_key_for_menu,
                        true,
                        has_collapsed,
                        hide_empty,
                        read_only,
                        is_view_locked,
                        current_locale(cx),
                    )
                })
                .into_any_element()
        };
    }

    let header = h_flex()
        .w_full()
        .px_2()
        .py_2()
        .gap_2()
        .items_center()
        .justify_between()
        .child(
            h_flex()
                .min_w_0()
                .flex_1()
                .gap_1p5()
                .items_center()
                .child(
                    h_flex()
                        .min_w_0()
                        .px_2()
                        .py(px(2.0))
                        .gap_1p5()
                        .items_center()
                        .rounded(px(5.0))
                        .bg(pill_bg)
                        .child(div().size(px(7.0)).rounded_full().flex_shrink_0().bg(dot_color))
                        .child(
                            div()
                                .min_w_0()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(pill_fg)
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(lane_title),
                        ),
                )
                .when(is_orphan, |el| {
                    el.child(
                        div()
                            .flex_shrink_0()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(locale.kanban_orphan_badge()),
                    )
                }),
        )
        .child(
            div()
                .flex_shrink_0()
                .px_1p5()
                .py(px(1.0))
                .rounded(px(4.0))
                .bg(theme.background.opacity(0.8))
                .text_xs()
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .text_color(theme.muted_foreground)
                .child(card_count.to_string()),
        );

    let cards_container = div()
        .id(cards_scroll_id)
        .flex_1()
        .min_h(px(36.0))
        .w_full()
        .overflow_y_scroll()
        .restrict_scroll_to_axis()
        .px_2()
        .pb_2()
        .child(
            v_flex()
                .w_full()
                .gap_2()
                .when(lane.row_ids.is_empty(), |el| {
                    el.child(
                        div()
                            .w_full()
                            .py_5()
                            .px_2()
                            .rounded(px(6.0))
                            .border_1()
                            .border_color(theme.border.opacity(0.6))
                            .text_xs()
                            .text_color(theme.muted_foreground.opacity(0.75))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(locale.kanban_empty_lane()),
                    )
                })
                .children(lane.row_ids.iter().map(|&row_id| {
                    render_card(
                        row_id,
                        &lane_key,
                        group_col,
                        primary_col,
                        card_cols,
                        ctx,
                        theme,
                        is_dark,
                    )
                })),
        );

    let footer = if read_only {
        None
    } else if is_quick_adding {
        if let Some(input_entity) = ctx.quick_add_input {
            let panel_commit = ctx.panel_weak.clone();
            let panel_cancel = ctx.panel_weak.clone();
            Some(
                v_flex()
                    .w_full()
                    .px_2()
                    .pb_2()
                    .gap_1p5()
                    .child(Input::new(input_entity).small())
                    .child(
                        h_flex()
                            .w_full()
                            .justify_end()
                            .gap_1()
                            .child(
                                Button::new(("kanban-qa-cancel", lane_ix))
                                    .xsmall()
                                    .ghost()
                                    .label(locale.btn_cancel())
                                    .on_click(move |_, _window, cx| {
                                        let _ = panel_cancel.update(cx, |panel, cx| {
                                            panel.cancel_kanban_quick_add(cx);
                                        });
                                    }),
                            )
                            .child(
                                Button::new(("kanban-qa-submit", lane_ix))
                                    .xsmall()
                                    .primary()
                                    .icon(IconName::Plus)
                                    .label(locale.kanban_add_card())
                                    .on_click(move |_, window, cx| {
                                        let _ = panel_commit.update(cx, |panel, cx| {
                                            panel.commit_kanban_quick_add(window, cx);
                                        });
                                    }),
                            ),
                    )
                    .into_any_element(),
            )
        } else {
            None
        }
    } else {
        let panel_start = ctx.panel_weak.clone();
        let lane_key_for_add = lane_key.clone();
        Some(
            div()
                .w_full()
                .px_2()
                .pb_2()
                .child(
                    Button::new(("kanban-lane-add", lane_ix))
                        .small()
                        .ghost()
                        .w_full()
                        .icon(IconName::Plus)
                        .label(locale.kanban_add_card())
                        .on_click(move |_, window, cx| {
                            let _ = panel_start.update(cx, |panel, cx| {
                                panel.start_kanban_quick_add(lane_key_for_add.clone(), window, cx);
                            });
                        }),
                )
                .into_any_element(),
        )
    };

    let lane_el = v_flex()
        .id(lane_id)
        .w(px(288.0))
        .flex_shrink_0()
        .max_h_full()
        .rounded(px(10.0))
        .bg(theme.muted.opacity(0.65))
        .border_1()
        .border_color(theme.border)
        .when(!read_only, |el| {
            let primary = theme.primary;
            el.drag_over::<KanbanDragPayload>(move |style, payload, _window, _cx| {
                if payload.source_lane != lane_key_for_drag_over {
                    style.border_color(primary).bg(primary.opacity(0.08))
                } else {
                    style
                }
            })
            .on_drop::<KanbanDragPayload>(move |payload, window, cx| {
                if payload.source_lane == lane_key_for_drop {
                    return;
                }
                let target_val = lane_key_for_drop.target_cell_value();
                let col_name = group_col_for_drop.clone();
                let row_id = payload.row_id;
                let _ = ws_for_drop.update(cx, |ws, cx| {
                    ws.commit_cell_value(row_id, col_name, target_val, window, cx);
                });
            })
        })
        .child(header)
        .child(cards_container)
        .when_some(footer, |el, f| el.child(f));
    let is_view_locked = ctx.is_view_locked;
    if ctx.suppress_context_menu {
        lane_el.into_any_element()
    } else {
        lane_el
            .context_menu(move |menu, _window, cx| {
                build_lane_context_menu(
                    menu,
                    &ws_lane_menu,
                    &panel_lane_menu,
                    &lane_key_for_menu,
                    false,
                    has_collapsed,
                    hide_empty,
                    read_only,
                    is_view_locked,
                    current_locale(cx),
                )
            })
            .into_any_element()
    }
}

#[allow(clippy::too_many_arguments)]
fn render_card(
    row_id: RowId,
    lane_key: &KanbanLaneKey,
    group_col: &ColumnSchema,
    primary_col: Option<&ColumnSchema>,
    card_cols: &[ColumnSchema],
    ctx: &KanbanRenderContext<'_>,
    theme: &gpui_kit::component::theme::Theme,
    is_dark: bool,
) -> AnyElement {
    let snap = &ctx.delegate.snapshot;
    let is_selected = ctx.selected_row_id == Some(row_id);
    let raw_title = primary_col
        .map(|col| format_cell_plain(ctx.delegate, row_id, col))
        .unwrap_or_default();
    let title = if raw_title.trim().is_empty() {
        format!("#{row_id}")
    } else {
        raw_title
    };

    let ws_click = ctx.ws_weak.clone();
    let ws_rclick = ctx.ws_weak.clone();
    let ws_menu = ctx.ws_weak.clone();
    let group_col_name = group_col.name.clone();
    let move_targets = move_to_lane_targets(group_col, lane_key);
    let title_for_menu = title.clone();
    let read_only = ctx.is_read_only;
    let drag_payload = KanbanDragPayload {
        row_id,
        source_lane: lane_key.clone(),
        title: title.clone(),
    };

    let mut preview_rows: Vec<AnyElement> = Vec::new();
    for col in card_cols {
        let val = snap.cell_value(row_id, col);
        if matches!(val, CellValue::Null) {
            continue;
        }
        if let CellValue::Text(s) = val
            && s.trim().is_empty()
        {
            continue;
        }
        if let CellValue::MultiSelect(items) = val
            && items.is_empty()
        {
            continue;
        }
        preview_rows.push(render_card_field_row(
            ctx.delegate,
            row_id,
            col,
            val,
            theme,
            is_dark,
        ));
    }

    let card_border = if is_selected {
        theme.primary
    } else {
        theme.border
    };
    let card_bg = if is_selected {
        theme.table_active
    } else {
        theme.background
    };

    let card_el = v_flex()
        .id(("kanban-card", row_id as usize))
        .w_full()
        .p(px(10.0))
        .gap_1p5()
        .rounded(px(8.0))
        .bg(card_bg)
        .border_1()
        .border_color(card_border)
        .shadow_xs()
        .cursor_pointer()
        .hover(|s| {
            if is_selected {
                s
            } else {
                s.border_color(theme.primary.opacity(0.5))
            }
        })
        .on_click(move |_, _window, cx| {
            let _ = ws_click.update(cx, |ws, cx| {
                ws.select_row_by_id(row_id, cx);
            });
        })
        .when(!ctx.suppress_context_menu, |el| {
            el.on_mouse_down(MouseButton::Right, move |_, _window, cx| {
                if !cx.has_active_drag() {
                    let _ = ws_rclick.update(cx, |ws, cx| {
                        ws.select_row_by_id(row_id, cx);
                    });
                }
            })
        })
        .when(!ctx.is_read_only, |el| {
            el.on_drag(drag_payload, |payload, _pos, _window, cx| {
                cx.new(|_| KanbanDragGhost {
                    title: payload.title.clone(),
                })
            })
        })
        .child(
            div()
                .w_full()
                .text_sm()
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .child(title),
        )
        .when(!preview_rows.is_empty(), |el| {
            el.child(v_flex().w_full().gap_1().children(preview_rows))
        });

    if ctx.suppress_context_menu {
        card_el.into_any_element()
    } else {
        card_el
            .context_menu(move |menu, window, cx| {
                build_card_context_menu(
                    menu,
                    window,
                    cx,
                    &ws_menu,
                    row_id,
                    &title_for_menu,
                    &group_col_name,
                    &move_targets,
                    read_only,
                )
            })
            .into_any_element()
    }
}

fn format_cell_plain(delegate: &TreeGridDelegate, row_id: RowId, col: &ColumnSchema) -> String {
    let val = delegate.snapshot.cell_value(row_id, col);
    if col.col_type == ColType::Reference {
        return val
            .as_row_id()
            .map(|id| delegate.reference_display_label(col, id))
            .unwrap_or_default();
    }
    let mut s = val.display_string();
    if let Some(unit) = col.options.unit.as_deref()
        && !unit.is_empty()
        && !s.is_empty()
        && !matches!(val, CellValue::Error(_))
    {
        s.push(' ');
        s.push_str(unit);
    }
    s
}

fn render_card_field_row(
    delegate: &TreeGridDelegate,
    row_id: RowId,
    col: &ColumnSchema,
    val: &CellValue,
    theme: &gpui_kit::component::theme::Theme,
    is_dark: bool,
) -> AnyElement {
    let value_el: AnyElement = match (col.col_type, val) {
        (_, CellValue::Error(_)) => div()
            .text_xs()
            .text_color(theme::error_color(is_dark))
            .overflow_hidden()
            .whitespace_nowrap()
            .text_ellipsis()
            .child(val.display_string())
            .into_any_element(),
        (ColType::SingleSelect, CellValue::Text(v)) => {
            let opt = col.options.choices.iter().find(|o| o.value == *v);
            let (dot, bg, fg) = theme::resolve_option_colors(opt, is_dark);
            h_flex()
                .px_1p5()
                .py(px(1.0))
                .gap_1()
                .items_center()
                .rounded(px(4.0))
                .bg(bg)
                .child(div().size(px(6.0)).rounded_full().bg(dot))
                .child(div().text_xs().text_color(fg).child(v.clone()))
                .into_any_element()
        }
        (ColType::MultiSelect, CellValue::MultiSelect(items)) => h_flex()
            .flex_wrap()
            .gap_1()
            .children(items.iter().take(3).map(|item| {
                let opt = col.options.choices.iter().find(|o| o.value == *item);
                let (_dot, bg, fg) = theme::resolve_option_colors(opt, is_dark);
                div()
                    .px_1p5()
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .bg(bg)
                    .text_xs()
                    .text_color(fg)
                    .child(item.clone())
            }))
            .into_any_element(),
        (ColType::Boolean, CellValue::Boolean(b)) => h_flex()
            .items_center()
            .gap_1()
            .child(
                Icon::new(if *b {
                    IconName::SquareCheck
                } else {
                    IconName::CircleDot
                })
                .size(px(12.0))
                .text_color(if *b {
                    theme.primary
                } else {
                    theme.muted_foreground
                }),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.foreground)
                    .child(if *b { "true" } else { "false" }),
            )
            .into_any_element(),
        (ColType::Reference, _) => {
            let label = val
                .as_row_id()
                .map(|id| delegate.reference_display_label(col, id))
                .unwrap_or_else(|| val.display_string());
            h_flex()
                .px_1p5()
                .py(px(1.0))
                .gap_1()
                .items_center()
                .rounded(px(4.0))
                .bg(theme.secondary)
                .child(
                    Icon::new(IconName::ArrowUpRight)
                        .size(px(10.0))
                        .text_color(theme.muted_foreground),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.foreground)
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(label),
                )
                .into_any_element()
        }
        (ColType::Attachment, CellValue::Attachments(items)) if !items.is_empty() => {
            let first = &items[0];
            let extra = items.len().saturating_sub(1);
            h_flex()
                .min_w_0()
                .items_center()
                .gap(px(4.0))
                .child(
                    Icon::new(if first.is_previewable_image() {
                        IconName::Image
                    } else {
                        IconName::Paperclip
                    })
                    .size(px(12.0))
                    .text_color(theme.muted_foreground),
                )
                .child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_xs()
                        .text_color(theme.foreground)
                        .child(first.filename.clone()),
                )
                .when(extra > 0, |el| {
                    el.child(
                        div()
                            .px(px(4.0))
                            .py(px(1.0))
                            .rounded(px(4.0))
                            .bg(theme.secondary)
                            .text_size(px(10.0))
                            .text_color(theme.muted_foreground)
                            .child(format!("+{extra}")),
                    )
                })
                .into_any_element()
        }
        (ColType::Url, CellValue::Text(raw)) if teabloom_core::is_safe_url(raw.trim()) => {
            let full_url = raw.trim().to_string();
            let label = teabloom_core::display_url_text(&full_url).to_string();
            let open_url = full_url.clone();
            h_flex()
                .id(("kb-url-link", (row_id as usize) * 131 + col.id as usize))
                .min_w_0()
                .items_center()
                .gap(px(3.0))
                .cursor_pointer()
                .text_xs()
                .text_color(theme.primary)
                .hover(|s| s.underline())
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    if teabloom_core::is_safe_url(&open_url) {
                        cx.open_url(&open_url);
                    }
                })
                .child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(label),
                )
                .child(
                    Icon::new(IconName::ExternalLink)
                        .size(px(10.0))
                        .flex_shrink_0()
                        .text_color(theme.primary.opacity(0.8)),
                )
                .into_any_element()
        }
        (ColType::CreatedAt | ColType::UpdatedAt, CellValue::Timestamp(dt)) => div()
            .min_w_0()
            .text_xs()
            .text_color(theme.muted_foreground)
            .overflow_hidden()
            .whitespace_nowrap()
            .text_ellipsis()
            .child(format_timestamp_local_short(dt))
            .into_any_element(),
        _ => {
            let text = format_cell_plain(delegate, row_id, col);
            div()
                .min_w_0()
                .text_xs()
                .text_color(if col.is_formula {
                    theme.primary
                } else {
                    theme.foreground
                })
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .child(text)
                .into_any_element()
        }
    };

    h_flex()
        .w_full()
        .min_w_0()
        .items_center()
        .justify_between()
        .gap_2()
        .child(
            div()
                .flex_shrink_0()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(col.display_name.clone()),
        )
        .child(
            div()
                .min_w_0()
                .flex()
                .justify_end()
                .overflow_hidden()
                .child(value_el),
        )
        .into_any_element()
}

fn render_missing_group_column(
    configured_name: &str,
    available_select_cols: &[ColumnSchema],
    ws_weak: &WeakEntity<WorkspaceView>,
    is_read_only: bool,
    locale: Locale,
    theme: &gpui_kit::component::theme::Theme,
) -> AnyElement {
    let ws_default = ws_weak.clone();
    div()
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .bg(theme.background)
        .p_6()
        .child(
            v_flex()
                .w(px(420.0))
                .p_5()
                .gap_3()
                .rounded(px(12.0))
                .bg(theme.muted)
                .border_1()
                .border_color(theme.border)
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(
                            Icon::new(IconName::Kanban)
                                .size(px(16.0))
                                .text_color(theme.primary),
                        )
                        .child(
                            div()
                                .text_sm()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .child(locale.kanban_missing_group_title()),
                        ),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(locale.kanban_missing_group_desc(configured_name)),
                )
                .when(!available_select_cols.is_empty(), |el| {
                    el.child(
                        v_flex()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(theme.foreground)
                                    .child(locale.kanban_pick_group_prompt()),
                            )
                            .child(h_flex().flex_wrap().gap_2().children(
                                available_select_cols.iter().enumerate().map(|(ix, col)| {
                                    let ws_pick = ws_weak.clone();
                                    let col_name = col.name.clone();
                                    Button::new(("kanban-rebind-col", ix))
                                        .small()
                                        .primary()
                                        .disabled(is_read_only)
                                        .label(col.display_name.clone())
                                        .on_click(move |_, window, cx| {
                                            let _ = ws_pick.update(cx, |ws, cx| {
                                                ws.set_kanban_group_by_column(
                                                    col_name.clone(),
                                                    window,
                                                    cx,
                                                );
                                            });
                                        })
                                }),
                            )),
                    )
                })
                .when(available_select_cols.is_empty(), |el| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(locale.kanban_no_select_columns()),
                    )
                })
                .child(
                    h_flex().justify_end().pt_1().child(
                        Button::new("kanban-fallback-default-view")
                            .small()
                            .ghost()
                            .label(locale.kanban_switch_default_view())
                            .on_click(move |_, window, cx| {
                                let _ = ws_default.update(cx, |ws, cx| {
                                    ws.switch_to_default_view(window, cx);
                                });
                            }),
                    ),
                ),
        )
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn build_card_context_menu(
    menu: PopupMenu,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
    ws_weak: &WeakEntity<WorkspaceView>,
    row_id: RowId,
    title: &str,
    group_col_name: &str,
    move_targets: &[KanbanLaneKey],
    read_only: bool,
) -> PopupMenu {
    let locale = current_locale(cx);
    let ws_detail = ws_weak.clone();
    let ws_copy_title = ws_weak.clone();
    let ws_copy_row = ws_weak.clone();
    let ws_dup = ws_weak.clone();
    let ws_del = ws_weak.clone();
    let title_copy = title.to_string();

    let mut m = menu
        .item(
            PopupMenuItem::new(locale.kanban_ctx_open_detail())
                .icon(IconName::Pencil)
                .on_click(move |_, window, cx| {
                    let _ = ws_detail.update(cx, |ws, cx| {
                        ws.select_row_by_id(row_id, cx);
                        ws.open_detail_panel(window, cx);
                    });
                }),
        )
        .separator();

    if read_only || move_targets.is_empty() {
        m = m.item(
            PopupMenuItem::new(locale.kanban_ctx_move_to_lane())
                .icon(IconName::ArrowUpRight)
                .disabled(true),
        );
    } else {
        let ws_move = ws_weak.clone();
        let col_name = group_col_name.to_string();
        let targets = move_targets.to_vec();
        m = m.submenu_with_icon(
            Some(Icon::new(IconName::ArrowUpRight)),
            locale.kanban_ctx_move_to_lane(),
            window,
            cx,
            move |mut sub, _window, cx| {
                let sub_locale = current_locale(cx);
                for target in &targets {
                    let label = match target {
                        KanbanLaneKey::Ungrouped => sub_locale.kanban_ungrouped_lane().to_string(),
                        KanbanLaneKey::Option(v) | KanbanLaneKey::Orphan(v) => v.clone(),
                    };
                    let ws_t = ws_move.clone();
                    let col_t = col_name.clone();
                    let target_val = target.target_cell_value();
                    sub = sub.item(PopupMenuItem::new(label).on_click(move |_, window, cx| {
                        let _ = ws_t.update(cx, |ws, cx| {
                            ws.commit_cell_value(row_id, col_t.clone(), target_val.clone(), window, cx);
                        });
                    }));
                }
                sub
            },
        );
    }

    m.separator()
        .item(
            PopupMenuItem::new(locale.kanban_ctx_copy_title())
                .icon(IconName::Copy)
                .on_click(move |_, _window, cx| {
                    let _ = ws_copy_title.update(cx, |ws, cx| {
                        ws.copy_text_to_clipboard(title_copy.clone(), cx);
                    });
                }),
        )
        .item(
            PopupMenuItem::new(locale.kanban_ctx_copy_row_tsv())
                .icon(IconName::Copy)
                .on_click(move |_, _window, cx| {
                    let _ = ws_copy_row.update(cx, |ws, cx| {
                        ws.copy_rows_to_clipboard(&[row_id], cx);
                    });
                }),
        )
        .item(
            PopupMenuItem::new(locale.kanban_ctx_duplicate_card())
                .icon(IconName::CopyPlus)
                .disabled(read_only)
                .on_click(move |_, window, cx| {
                    let _ = ws_dup.update(cx, |ws, cx| {
                        ws.duplicate_rows(&[row_id], window, cx);
                    });
                }),
        )
        .separator()
        .item(
            PopupMenuItem::new(locale.kanban_ctx_delete_card())
                .icon(IconName::Trash)
                .disabled(read_only)
                .on_click(move |_, window, cx| {
                    let _ = ws_del.update(cx, |ws, cx| {
                        ws.delete_row_with_policy(row_id, ChildDeletePolicy::Reject, window, cx);
                    });
                }),
        )
}

#[allow(clippy::too_many_arguments)]
fn build_lane_context_menu(
    menu: PopupMenu,
    ws_weak: &WeakEntity<WorkspaceView>,
    panel_weak: &WeakEntity<TreeGridPanel>,
    lane_key: &KanbanLaneKey,
    is_collapsed: bool,
    has_collapsed_lanes: bool,
    hide_empty_lanes: bool,
    read_only: bool,
    is_view_locked: bool,
    locale: Locale,
) -> PopupMenu {
    let panel_add = panel_weak.clone();
    let lane_for_add = lane_key.clone();
    let panel_toggle = panel_weak.clone();
    let lane_for_toggle = lane_key.clone();
    let panel_expand_all = panel_weak.clone();
    let ws_hide_empty = ws_weak.clone();

    let (toggle_label, toggle_icon) = if is_collapsed {
        (locale.kanban_ctx_expand_lane(), IconName::UnfoldVertical)
    } else {
        (locale.kanban_ctx_collapse_lane(), IconName::FoldVertical)
    };
    let (empty_label, empty_icon) = if hide_empty_lanes {
        (locale.kanban_show_empty_lanes(), IconName::Eye)
    } else {
        (locale.kanban_hide_empty_lanes(), IconName::EyeOff)
    };

    menu.item(
        PopupMenuItem::new(locale.kanban_ctx_new_card_in_lane())
            .icon(IconName::Plus)
            .disabled(read_only)
            .on_click(move |_, window, cx| {
                let _ = panel_add.update(cx, |panel, cx| {
                    panel.start_kanban_quick_add(lane_for_add.clone(), window, cx);
                });
            }),
    )
    .separator()
    .item(
        PopupMenuItem::new(toggle_label)
            .icon(toggle_icon)
            .on_click(move |_, _window, cx| {
                let _ = panel_toggle.update(cx, |panel, cx| {
                    panel.toggle_kanban_lane_collapsed(lane_for_toggle.clone(), cx);
                });
            }),
    )
    .item(
        PopupMenuItem::new(locale.kanban_ctx_expand_all_lanes())
            .icon(IconName::UnfoldVertical)
            .disabled(!has_collapsed_lanes)
            .on_click(move |_, _window, cx| {
                let _ = panel_expand_all.update(cx, |panel, cx| {
                    panel.expand_all_kanban_lanes(cx);
                });
            }),
    )
    .separator()
    .item(
        PopupMenuItem::new(empty_label)
            .icon(empty_icon)
            .disabled(read_only || is_view_locked)
            .on_click(move |_, window, cx| {
                let _ = ws_hide_empty.update(cx, |ws, cx| {
                    ws.toggle_kanban_hide_empty_lanes(window, cx);
                });
            }),
    )
}

#[allow(clippy::too_many_arguments)]
fn build_board_canvas_context_menu(
    menu: PopupMenu,
    ws_weak: &WeakEntity<WorkspaceView>,
    panel_weak: &WeakEntity<TreeGridPanel>,
    hide_empty_lanes: bool,
    has_collapsed_lanes: bool,
    read_only: bool,
    is_view_locked: bool,
    locale: Locale,
) -> PopupMenu {
    let panel_expand_all = panel_weak.clone();
    let ws_hide_empty = ws_weak.clone();
    let ws_refresh = ws_weak.clone();

    let (empty_label, empty_icon) = if hide_empty_lanes {
        (locale.kanban_show_empty_lanes(), IconName::Eye)
    } else {
        (locale.kanban_hide_empty_lanes(), IconName::EyeOff)
    };

    menu.item(
        PopupMenuItem::new(locale.kanban_ctx_expand_all_lanes())
            .icon(IconName::UnfoldVertical)
            .disabled(!has_collapsed_lanes)
            .on_click(move |_, _window, cx| {
                let _ = panel_expand_all.update(cx, |panel, cx| {
                    panel.expand_all_kanban_lanes(cx);
                });
            }),
    )
    .item(
        PopupMenuItem::new(empty_label)
            .icon(empty_icon)
            .disabled(read_only || is_view_locked)
            .on_click(move |_, window, cx| {
                let _ = ws_hide_empty.update(cx, |ws, cx| {
                    ws.toggle_kanban_hide_empty_lanes(window, cx);
                });
            }),
    )
    .separator()
    .item(
        PopupMenuItem::new(locale.kanban_ctx_refresh())
            .icon(IconName::RefreshCw)
            .on_click(move |_, window, cx| {
                let _ = ws_refresh.update(cx, |ws, cx| {
                    ws.refresh_current_table(window, cx);
                });
            }),
    )
}

fn render_all_lanes_hidden(
    ctx: &KanbanRenderContext<'_>,
    locale: Locale,
    theme: &gpui_kit::component::theme::Theme,
) -> AnyElement {
    let ws_show = ctx.ws_weak.clone();
    let ws_clear = ctx.ws_weak.clone();
    let ws_canvas = ctx.ws_weak.clone();
    let panel_canvas = ctx.panel_weak.clone();
    let hide_empty = ctx.config.hide_empty_lanes;
    let has_collapsed = !ctx.collapsed_lanes.is_empty();
    let is_read_only = ctx.is_read_only;
    let active_filter_non_empty = ctx.active_filter_non_empty;

    let empty_el = div()
        .id("kanban-all-lanes-hidden")
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .bg(theme.background)
        .p_6()
        .child(
            v_flex()
                .w(px(380.0))
                .p_5()
                .gap_3()
                .items_center()
                .rounded(px(12.0))
                .bg(theme.muted)
                .border_1()
                .border_color(theme.border)
                .child(
                    Icon::new(IconName::Kanban)
                        .size(px(20.0))
                        .text_color(theme.muted_foreground),
                )
                .child(
                    div()
                        .text_sm()
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child(locale.kanban_all_lanes_hidden_title()),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(locale.kanban_all_lanes_hidden_desc()),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .pt_1()
                        .child(
                            Button::new("kanban-show-empty-lanes")
                                .small()
                                .primary()
                                .disabled(is_read_only || ctx.is_view_locked)
                                .when(ctx.is_view_locked, |b| b.tooltip(locale.tooltip_view_locked()))
                                .label(locale.kanban_show_empty_lanes())
                                .on_click(move |_, window, cx| {
                                    let _ = ws_show.update(cx, |ws, cx| {
                                        ws.toggle_kanban_hide_empty_lanes(window, cx);
                                    });
                                }),
                        )
                        .when(active_filter_non_empty, |el| {
                            el.child(
                                Button::new("kanban-clear-search")
                                    .small()
                                    .ghost()
                                    .disabled(ctx.is_view_locked)
                                    .when(ctx.is_view_locked, |b| {
                                        b.tooltip(locale.tooltip_view_locked())
                                    })
                                    .label(locale.kanban_clear_filter())
                                    .on_click(move |_, window, cx| {
                                        let _ = ws_clear.update(cx, |ws, cx| {
                                            ws.clear_active_view_filter(window, cx);
                                        });
                                    }),
                            )
                        }),
                ),
        );

    let is_view_locked = ctx.is_view_locked;
    if ctx.suppress_context_menu {
        empty_el.into_any_element()
    } else {
        empty_el
            .context_menu(move |menu, _window, cx| {
                build_board_canvas_context_menu(
                    menu,
                    &ws_canvas,
                    &panel_canvas,
                    hide_empty,
                    has_collapsed,
                    is_read_only,
                    is_view_locked,
                    current_locale(cx),
                )
            })
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use teabloom_core::{ColumnOptions, SelectOption};

    fn sample_status_col(choices: &[&str]) -> ColumnSchema {
        ColumnSchema {
            id: 1,
            table_id: 1,
            name: "status".to_string(),
            display_name: "Status".to_string(),
            col_type: ColType::SingleSelect,
            is_formula: false,
            formula_expr: None,
            formula_version: 0,
            options: ColumnOptions {
                choices: choices
                    .iter()
                    .map(|v| SelectOption::new(*v, None))
                    .collect(),
                ..Default::default()
            },
            width_px: 140.0,
            position: 1,
        }
    }

    #[test]
    fn move_to_lane_targets_excludes_current_option_and_keeps_ungrouped_first() {
        let col = sample_status_col(&["Todo", "Doing", "Done"]);
        let targets = move_to_lane_targets(&col, &KanbanLaneKey::Option("Doing".to_string()));
        assert_eq!(
            targets,
            vec![
                KanbanLaneKey::Ungrouped,
                KanbanLaneKey::Option("Todo".to_string()),
                KanbanLaneKey::Option("Done".to_string()),
            ]
        );
    }

    #[test]
    fn move_to_lane_targets_excludes_ungrouped_when_card_is_ungrouped() {
        let col = sample_status_col(&["Todo", "Done"]);
        let targets = move_to_lane_targets(&col, &KanbanLaneKey::Ungrouped);
        assert_eq!(
            targets,
            vec![
                KanbanLaneKey::Option("Todo".to_string()),
                KanbanLaneKey::Option("Done".to_string()),
            ]
        );
    }

    #[test]
    fn move_to_lane_targets_allows_orphan_cards_to_migrate_out_without_listing_orphans() {
        let col = sample_status_col(&["Todo", "Done"]);
        let targets = move_to_lane_targets(&col, &KanbanLaneKey::Orphan("Legacy".to_string()));
        assert_eq!(
            targets,
            vec![
                KanbanLaneKey::Ungrouped,
                KanbanLaneKey::Option("Todo".to_string()),
                KanbanLaneKey::Option("Done".to_string()),
            ]
        );
        assert!(targets.iter().all(|k| !k.is_orphan()));
    }

    #[test]
    fn move_to_lane_targets_is_empty_for_ungrouped_card_when_column_has_no_choices() {
        let col = sample_status_col(&[]);
        let targets = move_to_lane_targets(&col, &KanbanLaneKey::Ungrouped);
        assert!(targets.is_empty());
    }

    #[test]
    fn kanban_context_menu_labels_are_localized_in_en_and_zh() {
        let pairs = [
            (
                Locale::En.kanban_ctx_open_detail(),
                Locale::ZhCn.kanban_ctx_open_detail(),
            ),
            (
                Locale::En.kanban_ctx_move_to_lane(),
                Locale::ZhCn.kanban_ctx_move_to_lane(),
            ),
            (
                Locale::En.kanban_ctx_copy_title(),
                Locale::ZhCn.kanban_ctx_copy_title(),
            ),
            (
                Locale::En.kanban_ctx_copy_row_tsv(),
                Locale::ZhCn.kanban_ctx_copy_row_tsv(),
            ),
            (
                Locale::En.kanban_ctx_duplicate_card(),
                Locale::ZhCn.kanban_ctx_duplicate_card(),
            ),
            (
                Locale::En.kanban_ctx_delete_card(),
                Locale::ZhCn.kanban_ctx_delete_card(),
            ),
            (
                Locale::En.kanban_ctx_new_card_in_lane(),
                Locale::ZhCn.kanban_ctx_new_card_in_lane(),
            ),
            (
                Locale::En.kanban_ctx_collapse_lane(),
                Locale::ZhCn.kanban_ctx_collapse_lane(),
            ),
            (
                Locale::En.kanban_ctx_expand_lane(),
                Locale::ZhCn.kanban_ctx_expand_lane(),
            ),
            (
                Locale::En.kanban_ctx_expand_all_lanes(),
                Locale::ZhCn.kanban_ctx_expand_all_lanes(),
            ),
            (
                Locale::En.kanban_ctx_refresh(),
                Locale::ZhCn.kanban_ctx_refresh(),
            ),
        ];
        for (en, zh) in pairs {
            assert!(!en.is_empty());
            assert!(!zh.is_empty());
            assert_ne!(en, zh);
        }
    }

    #[test]
    fn shift_wheel_scroll_clamps_within_horizontal_bounds() {
        // Scroll right (negative offset) from start.
        assert_eq!(super::compute_shift_wheel_scroll_x(0.0, 500.0, -120.0), Some(-120.0));
        // Clamp at far right edge.
        assert_eq!(super::compute_shift_wheel_scroll_x(-450.0, 500.0, -120.0), Some(-500.0));
        // Already at far right edge -> None (no-op).
        assert_eq!(super::compute_shift_wheel_scroll_x(-500.0, 500.0, -120.0), None);
        // Scroll back left toward 0 and clamp at 0.
        assert_eq!(super::compute_shift_wheel_scroll_x(-80.0, 500.0, 120.0), Some(0.0));
        // Already at left edge -> None.
        assert_eq!(super::compute_shift_wheel_scroll_x(0.0, 500.0, 120.0), None);
    }

    #[test]
    fn shift_wheel_scroll_ignores_non_overflowing_or_zero_delta() {
        assert_eq!(super::compute_shift_wheel_scroll_x(0.0, 0.0, -60.0), None);
        assert_eq!(super::compute_shift_wheel_scroll_x(0.0, -10.0, -60.0), None);
        assert_eq!(super::compute_shift_wheel_scroll_x(-50.0, 500.0, 0.0), None);
        assert_eq!(super::compute_shift_wheel_scroll_x(-50.0, 500.0, f32::NAN), None);
    }
}
