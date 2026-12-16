//! Kanban board renderer and drag-and-drop interaction for `ViewType::Kanban`.
//!
//! Pure domain lane projection lives in `teabloom_core::kanban::build_kanban_board`.
//! Writes reuse `WorkspaceView::commit_cell_value` (optimistic lock + formula recalc + Undo/Redo)
//! and `WorkspaceView::create_row_with_values` (`UndoEntry::RowCreated`).

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputState},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    WeakEntity, Window, div, px,
};
use teabloom_core::{
    CellValue, ColType, ColumnSchema, KanbanBoardState, KanbanLane, KanbanLaneKey,
    KanbanViewConfig, RowId, build_kanban_board,
};

use crate::delegate::TreeGridDelegate;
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
    pub delegate: &'a TreeGridDelegate,
    pub config: &'a KanbanViewConfig,
    pub hidden_columns: &'a [String],
    pub selected_row_id: Option<RowId>,
    pub is_read_only: bool,
    pub active_filter_non_empty: bool,
    pub quick_add_lane: Option<&'a KanbanLaneKey>,
    pub quick_add_input: Option<&'a Entity<InputState>>,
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
                return render_all_lanes_hidden(
                    &ctx.ws_weak,
                    ctx.active_filter_non_empty,
                    ctx.is_read_only,
                    locale,
                    &theme,
                );
            }

            let primary_col = ctx.delegate.snapshot.schema.primary_column().cloned();
            let group_col_name = group_col.name.clone();

            div()
                .id("kanban-board-scroll")
                .size_full()
                .overflow_x_scroll()
                .bg(theme.background)
                .child(
                    h_flex()
                        .h_full()
                        .min_h(px(0.0))
                        .p_3()
                        .gap_3()
                        .items_start()
                        .children(lanes.iter().enumerate().map(|(lane_ix, lane)| {
                            render_lane(
                                lane_ix,
                                lane,
                                &group_col_name,
                                primary_col.as_ref(),
                                &card_cols,
                                ctx,
                                locale,
                                &theme,
                                is_dark,
                            )
                        })),
                )
                .into_any_element()
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_lane(
    lane_ix: usize,
    lane: &KanbanLane,
    group_col_name: &str,
    primary_col: Option<&ColumnSchema>,
    card_cols: &[ColumnSchema],
    ctx: &KanbanRenderContext<'_>,
    locale: Locale,
    theme: &gpui_kit::component::theme::Theme,
    is_dark: bool,
) -> AnyElement {
    let lane_key = lane.key.clone();
    let lane_title: String = match &lane.key {
        KanbanLaneKey::Ungrouped => locale.kanban_ungrouped_lane().to_string(),
        KanbanLaneKey::Option(v) | KanbanLaneKey::Orphan(v) => v.clone(),
    };
    let card_count = lane.row_ids.len();
    let is_orphan = lane.key.is_orphan();
    let is_ungrouped = lane.key.is_ungrouped();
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

    v_flex()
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
        .when_some(footer, |el, f| el.child(f))
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_card(
    row_id: RowId,
    lane_key: &KanbanLaneKey,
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

    v_flex()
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
        })
        .into_any_element()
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

fn render_all_lanes_hidden(
    ws_weak: &WeakEntity<WorkspaceView>,
    active_filter_non_empty: bool,
    is_read_only: bool,
    locale: Locale,
    theme: &gpui_kit::component::theme::Theme,
) -> AnyElement {
    let ws_show = ws_weak.clone();
    let ws_clear = ws_weak.clone();
    div()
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
                                .disabled(is_read_only)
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
                                    .label(locale.kanban_clear_filter())
                                    .on_click(move |_, window, cx| {
                                        let _ = ws_clear.update(cx, |ws, cx| {
                                            ws.clear_active_view_filter(window, cx);
                                        });
                                    }),
                            )
                        }),
                ),
        )
        .into_any_element()
}
