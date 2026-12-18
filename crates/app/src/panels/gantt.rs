//! Gantt timeline renderer and drag-to-reschedule interaction for `ViewType::Gantt`.
//!
//! Pure domain date projection, closed-interval math, parent summary bar rollups,
//! and drag snapping/clamping live in `teabloom_core::gantt`.
//! Writes reuse `WorkspaceView::commit_row_fields` (`CoreService::update_row` single-tx
//! optimistic locking + formula recalc + 1-step `UndoEntry::RowFieldsEdit`).

use std::collections::BTreeMap;

use chrono::{Datelike, Local, NaiveDate};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    menu::{DropdownMenu as _, PopupMenuItem},
    scroll::Scrollbar,
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, InteractiveElement as _, IntoElement, MouseButton, ParentElement as _,
    ScrollHandle, SharedString, StatefulInteractiveElement as _, Styled as _, WeakEntity, Window,
    div, point, px,
};
use teabloom_core::{
    CellValue, ColumnSchema, GANTT_HEADER_HEIGHT_PX, GANTT_RESIZE_HANDLE_PX, GANTT_ROW_HEIGHT_PX,
    GanttBoardState, GanttDragMode, GanttRow, GanttRowBar, GanttScale, GanttViewConfig, RowId,
    available_gantt_color_columns, available_gantt_date_columns, bar_span_px, build_gantt_board,
    build_header_groups, build_timeline_ticks, compute_gantt_drag_outcome, date_to_x, day_width_px,
    delta_px_to_days, timeline_total_width_px,
};

use crate::delegate::TreeGridDelegate;
use crate::i18n::{Locale, current_locale};
use crate::theme;
use crate::workspace::WorkspaceView;

use super::tree_grid::TreeGridPanel;

/// Fixed width (px) of the left tree/task-title column.
const LEFT_TREE_WIDTH_PX: f32 = 260.0;

/// Extra rows rendered above and below the visible viewport for smooth scrolling.
const WINDOW_OVERSCAN_ROWS: usize = 8;

/// Minimum pointer movement (px) before a press on a task bar becomes a drag instead of a click.
const DRAG_THRESHOLD_PX: f32 = 3.0;

/// Active interactive drag state on a Gantt task bar.
#[derive(Debug, Clone)]
pub(crate) struct GanttDragState {
    pub row_id: RowId,
    pub mode: GanttDragMode,
    pub start_col_name: String,
    pub end_col_name: Option<String>,
    pub orig_bar: GanttRowBar,
    pub start_mouse_x: f32,
    pub day_w: f32,
    pub current_delta_days: i64,
    pub has_moved: bool,
}

/// Persistent UI state for the Gantt panel held by `TreeGridPanel`.
pub(crate) struct GanttPanelState {
    pub v_scroll_handle: ScrollHandle,
    pub h_scroll_handle: ScrollHandle,
    pub drag: Option<GanttDragState>,
    pub auto_scrolled_scope: Option<(String, i64, GanttScale)>,
}

impl GanttPanelState {
    pub fn new() -> Self {
        Self {
            v_scroll_handle: ScrollHandle::new(),
            h_scroll_handle: ScrollHandle::new(),
            drag: None,
            auto_scrolled_scope: None,
        }
    }

    pub fn cancel_drag(&mut self) -> bool {
        self.drag.take().is_some()
    }

    pub fn update_drag_mouse_x(&mut self, mouse_x: f32) -> bool {
        let Some(drag) = self.drag.as_mut() else {
            return false;
        };
        let dx = mouse_x - drag.start_mouse_x;
        if !drag.has_moved && dx.abs() >= DRAG_THRESHOLD_PX {
            drag.has_moved = true;
        }
        if drag.has_moved {
            let next_delta = delta_px_to_days(dx, drag.day_w);
            if next_delta != drag.current_delta_days {
                drag.current_delta_days = next_delta;
                return true;
            }
        }
        false
    }

    pub fn scroll_horizontal_to_date(
        &self,
        target: NaiveDate,
        timeline_start: NaiveDate,
        scale: GanttScale,
    ) {
        let day_w = day_width_px(scale);
        let target_x = date_to_x(target, timeline_start, day_w);
        let bounds_w: f32 = self.h_scroll_handle.bounds().size.width.into();
        let viewport_w = if bounds_w > 120.0 { bounds_w } else { 720.0 };
        let max_x: f32 = self.h_scroll_handle.max_offset().x.into();
        let desired_x = -(target_x - viewport_w * 0.35).max(0.0);
        let clamped_x = if max_x > 0.0 {
            desired_x.clamp(-max_x, 0.0)
        } else {
            desired_x.min(0.0)
        };
        let cur_y = self.h_scroll_handle.offset().y;
        self.h_scroll_handle.set_offset(point(px(clamped_x), cur_y));
    }
}

pub(crate) struct GanttRenderContext<'a> {
    pub ws_weak: WeakEntity<WorkspaceView>,
    pub panel_weak: WeakEntity<TreeGridPanel>,
    pub state: &'a GanttPanelState,
    pub delegate: &'a TreeGridDelegate,
    pub config: &'a GanttViewConfig,
    pub selected_row_id: Option<RowId>,
    pub is_read_only: bool,
    pub is_view_locked: bool,
}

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

/// Compute the visible row slice `[start_idx, end_idx)` for virtualized/windowed rendering.
fn compute_visible_row_window(
    total_rows: usize,
    scroll_offset_y: f32,
    viewport_height_px: f32,
) -> (usize, usize) {
    if total_rows == 0 {
        return (0, 0);
    }
    let scrolled_px = (-scroll_offset_y).max(0.0);
    let eff_viewport = if viewport_height_px > 64.0 {
        viewport_height_px
    } else {
        900.0
    };
    let first_visible = (scrolled_px / GANTT_ROW_HEIGHT_PX).floor() as usize;
    let visible_count = (eff_viewport / GANTT_ROW_HEIGHT_PX).ceil() as usize + 1;
    let start = first_visible.saturating_sub(WINDOW_OVERSCAN_ROWS);
    let end = (first_visible + visible_count + WINDOW_OVERSCAN_ROWS).min(total_rows);
    (start.min(total_rows), end)
}

pub(crate) fn render_gantt_view(
    ctx: &GanttRenderContext<'_>,
    cx: &Context<TreeGridPanel>,
) -> AnyElement {
    let theme = cx.theme().clone();
    let is_dark = theme.is_dark();
    let locale = current_locale(cx);
    let today = Local::now().date_naive();

    let board = build_gantt_board(&ctx.delegate.snapshot, ctx.config, today);

    match board {
        GanttBoardState::MissingStartColumn {
            configured_name,
            available_date_cols,
        } => render_missing_start_column(
            &configured_name,
            &available_date_cols,
            &ctx.ws_weak,
            ctx.is_read_only,
            ctx.is_view_locked,
            locale,
            &theme,
            is_dark,
        ),
        GanttBoardState::Ready {
            start_col,
            end_col,
            color_col,
            scale,
            rows,
            timeline_start,
            timeline_end,
            today,
            scheduled_count: _,
        } => {
            let schema = &ctx.delegate.snapshot.schema;
            let date_cols = available_gantt_date_columns(schema);
            let color_cols = available_gantt_color_columns(schema);
            let primary_col_name = schema
                .primary_column()
                .map(|c| c.name.as_str())
                .unwrap_or("title");

            let toolbar = render_gantt_toolbar(
                &start_col,
                end_col.as_deref(),
                color_col.as_deref(),
                scale,
                &date_cols,
                &color_cols,
                timeline_start,
                today,
                ctx,
                locale,
                &theme,
            );

            if rows.is_empty() {
                return v_flex()
                    .size_full()
                    .bg(theme.background)
                    .child(toolbar)
                    .child(
                        v_flex()
                            .flex_1()
                            .items_center()
                            .justify_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(theme.muted_foreground)
                                    .child(locale.gantt_empty_rows()),
                            ),
                    )
                    .into_any_element();
            }

            let day_w = day_width_px(scale);
            let total_w = timeline_total_width_px(timeline_start, timeline_end, scale);
            let total_rows = rows.len();
            let total_h = total_rows as f32 * GANTT_ROW_HEIGHT_PX;

            let v_offset_y: f32 = ctx.state.v_scroll_handle.offset().y.into();
            let v_viewport_h: f32 = ctx.state.v_scroll_handle.bounds().size.height.into();
            let (win_start, win_end) =
                compute_visible_row_window(total_rows, v_offset_y, v_viewport_h);
            let top_spacer_h = win_start as f32 * GANTT_ROW_HEIGHT_PX;
            let bottom_spacer_h = (total_rows.saturating_sub(win_end)) as f32 * GANTT_ROW_HEIGHT_PX;

            let h_offset_x = ctx.state.h_scroll_handle.offset().x;
            let ticks = build_timeline_ticks(timeline_start, timeline_end, today, scale);
            let header_groups = build_header_groups(timeline_start, timeline_end, scale);
            let today_x = date_to_x(today, timeline_start, day_w) + day_w * 0.5;

            let sticky_header = render_sticky_header(
                &header_groups,
                &ticks,
                scale,
                total_w,
                h_offset_x,
                today_x,
                locale,
                &theme,
                is_dark,
            );

            // Build windowed left tree rows
            let mut left_col = v_flex()
                .w(px(LEFT_TREE_WIDTH_PX))
                .flex_shrink_0()
                .border_r_1()
                .border_color(theme.border)
                .bg(theme.background);
            if top_spacer_h > 0.0 {
                left_col = left_col.child(div().h(px(top_spacer_h)).w_full());
            }
            for row in &rows[win_start..win_end] {
                left_col = left_col.child(render_left_tree_row(
                    row,
                    primary_col_name,
                    ctx,
                    &theme,
                ));
            }
            if bottom_spacer_h > 0.0 {
                left_col = left_col.child(div().h(px(bottom_spacer_h)).w_full());
            }

            // Build right timeline canvas (background grid + today line + windowed bar tracks)
            let today_line_color = theme::error_color(is_dark);
            let mut canvas = div()
                .relative()
                .w(px(total_w))
                .h(px(total_h))
                .bg(theme.background);

            // Vertical tick gridlines & weekend shading
            for (ix, tick) in ticks.iter().enumerate() {
                if tick.is_weekend {
                    canvas = canvas.child(
                        div()
                            .id(("gantt-wknd", ix))
                            .absolute()
                            .top_0()
                            .bottom_0()
                            .left(px(tick.x_px))
                            .w(px(tick.width_px))
                            .bg(theme.muted.opacity(0.35)),
                    );
                }
                canvas = canvas.child(
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left(px(tick.x_px))
                        .w(px(1.0))
                        .bg(theme.border.opacity(0.35)),
                );
            }

            // Windowed timeline rows
            let has_end_col = end_col.is_some();
            for (rel_ix, row) in rows[win_start..win_end].iter().enumerate() {
                let abs_ix = win_start + rel_ix;
                let row_top = abs_ix as f32 * GANTT_ROW_HEIGHT_PX;
                canvas = canvas.child(render_timeline_row(
                    row,
                    row_top,
                    primary_col_name,
                    &start_col.name,
                    end_col.as_deref().map(|c| c.name.as_str()),
                    has_end_col,
                    timeline_start,
                    day_w,
                    ctx,
                    locale,
                    &theme,
                    is_dark,
                ));
            }

            // 1.5px red "Today" vertical line
            if today_x >= 0.0 && today_x <= total_w {
                canvas = canvas.child(
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left(px(today_x))
                        .w(px(1.5))
                        .bg(today_line_color.opacity(0.85)),
                );
            }

            let panel_v_scroll = ctx.panel_weak.clone();
            let panel_h_scroll = ctx.panel_weak.clone();
            let h_handle_wheel = ctx.state.h_scroll_handle.clone();

            let right_scroll = div()
                .id("gantt-h-scroll")
                .flex_1()
                .min_w_0()
                .overflow_x_scroll()
                .restrict_scroll_to_axis()
                .track_scroll(&ctx.state.h_scroll_handle)
                .on_scroll(move |event, window, cx| {
                    if event.modifiers.shift {
                        let delta = event.delta.pixel_delta(window.line_height());
                        if delta.x == px(0.0) && delta.y != px(0.0) {
                            let max_x: f32 = h_handle_wheel.max_offset().x.into();
                            let mut offset = h_handle_wheel.offset();
                            let current_x: f32 = offset.x.into();
                            let delta_y: f32 = delta.y.into();
                            if let Some(next_x) =
                                compute_shift_wheel_scroll_x(current_x, max_x, delta_y)
                            {
                                offset.x = px(next_x);
                                h_handle_wheel.set_offset(offset);
                                cx.stop_propagation();
                            }
                        }
                    }
                    let _ = panel_h_scroll.update(cx, |_, cx| cx.notify());
                })
                .child(canvas);

            let split_body = div()
                .relative()
                .flex_1()
                .min_h(px(0.0))
                .w_full()
                .child(
                    div()
                        .id("gantt-v-scroll")
                        .size_full()
                        .overflow_y_scroll()
                        .track_scroll(&ctx.state.v_scroll_handle)
                        .on_scroll(move |_event, _window, cx| {
                            let _ = panel_v_scroll.update(cx, |_, cx| cx.notify());
                        })
                        .child(
                            h_flex()
                                .w_full()
                                .min_w_0()
                                .items_start()
                                .child(left_col)
                                .child(right_scroll),
                        ),
                )
                // Vertical scrollbar overlay
                .child(
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .right_0()
                        .w(Scrollbar::width())
                        .child(
                            Scrollbar::vertical(&ctx.state.v_scroll_handle)
                                .viewport_from_layout(),
                        ),
                )
                // Horizontal scrollbar overlay along bottom of right timeline pane
                .child(
                    div()
                        .absolute()
                        .left(px(LEFT_TREE_WIDTH_PX))
                        .right_0()
                        .bottom_0()
                        .h(Scrollbar::width())
                        .child(
                            Scrollbar::horizontal(&ctx.state.h_scroll_handle)
                                .viewport_from_layout(),
                        ),
                );

            v_flex()
                .size_full()
                .min_h(px(0.0))
                .bg(theme.background)
                .child(toolbar)
                .child(sticky_header)
                .child(split_body)
                .into_any_element()
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_gantt_toolbar(
    start_col: &ColumnSchema,
    end_col: Option<&ColumnSchema>,
    color_col: Option<&ColumnSchema>,
    scale: GanttScale,
    date_cols: &[ColumnSchema],
    color_cols: &[ColumnSchema],
    timeline_start: NaiveDate,
    today: NaiveDate,
    ctx: &GanttRenderContext<'_>,
    locale: Locale,
    theme: &gpui_kit::component::theme::Theme,
) -> impl IntoElement {
    let ws_start = ctx.ws_weak.clone();
    let ws_end = ctx.ws_weak.clone();
    let ws_color = ctx.ws_weak.clone();
    let ws_scale = ctx.ws_weak.clone();
    let panel_today = ctx.panel_weak.clone();

    let start_cols_menu = date_cols.to_vec();
    let start_col_name = start_col.name.clone();
    let end_cols_menu: Vec<ColumnSchema> = date_cols
        .iter()
        .filter(|c| c.name != start_col.name)
        .cloned()
        .collect();
    let cur_end_name = end_col.map(|c| c.name.clone());
    let color_cols_menu = color_cols.to_vec();
    let cur_color_name = color_col.map(|c| c.name.clone());
    let is_ro = ctx.is_read_only;
    let is_locked = ctx.is_view_locked;

    h_flex()
        .w_full()
        .h(px(36.0))
        .px_3()
        .gap_2()
        .items_center()
        .justify_between()
        .bg(theme.sidebar)
        .border_b_1()
        .border_color(theme.border)
        .child(
            h_flex()
                .items_center()
                .gap_2()
                // Start Date column dropdown
                .child(
                    Button::new("btn-gantt-start-col")
                        .xsmall()
                        .ghost()
                        .disabled(is_ro || is_locked)
                        .when(is_locked, |b| b.tooltip(locale.tooltip_view_locked()))
                        .icon(IconName::Calendar)
                        .label(format!(
                            "{} {}",
                            locale.gantt_start_col_label(),
                            start_col.display_name
                        ))
                        .dropdown_menu(move |mut menu, _, _| {
                            for col in &start_cols_menu {
                                let cn = col.name.clone();
                                let checked = cn == start_col_name;
                                let ws = ws_start.clone();
                                menu = menu.item(
                                    PopupMenuItem::new(col.display_name.clone())
                                        .checked(checked)
                                        .on_click(move |_, window, cx| {
                                            let _ = ws.update(cx, |ws, cx| {
                                                ws.set_gantt_start_col(cn.clone(), window, cx);
                                            });
                                        }),
                                );
                            }
                            menu
                        }),
                )
                // End Date column dropdown
                .child(
                    Button::new("btn-gantt-end-col")
                        .xsmall()
                        .ghost()
                        .disabled(is_ro || is_locked)
                        .when(is_locked, |b| b.tooltip(locale.tooltip_view_locked()))
                        .label(format!(
                            "{} {}",
                            locale.gantt_end_col_label(),
                            end_col
                                .map(|c| c.display_name.as_str())
                                .unwrap_or(locale.gantt_end_col_none())
                        ))
                        .dropdown_menu(move |mut menu, _, _| {
                            let ws_none = ws_end.clone();
                            menu = menu.item(
                                PopupMenuItem::new(locale.gantt_end_col_none())
                                    .checked(cur_end_name.is_none())
                                    .on_click(move |_, window, cx| {
                                        let _ = ws_none.update(cx, |ws, cx| {
                                            ws.set_gantt_end_col(None, window, cx);
                                        });
                                    }),
                            );
                            for col in &end_cols_menu {
                                let cn = col.name.clone();
                                let checked = cur_end_name.as_deref() == Some(cn.as_str());
                                let ws = ws_end.clone();
                                menu = menu.item(
                                    PopupMenuItem::new(col.display_name.clone())
                                        .checked(checked)
                                        .on_click(move |_, window, cx| {
                                            let _ = ws.update(cx, |ws, cx| {
                                                ws.set_gantt_end_col(
                                                    Some(cn.clone()),
                                                    window,
                                                    cx,
                                                );
                                            });
                                        }),
                                );
                            }
                            menu
                        }),
                )
                // Color By column dropdown
                .when(!color_cols.is_empty(), |el| {
                    el.child(
                        Button::new("btn-gantt-color-col")
                            .xsmall()
                            .ghost()
                            .disabled(is_ro || is_locked)
                            .when(is_locked, |b| b.tooltip(locale.tooltip_view_locked()))
                            .icon(IconName::Tags)
                            .label(format!(
                                "{} {}",
                                locale.gantt_color_col_label(),
                                color_col
                                    .map(|c| c.display_name.as_str())
                                    .unwrap_or(locale.gantt_color_col_none())
                            ))
                            .dropdown_menu(move |mut menu, _, _| {
                                    let ws_none = ws_color.clone();
                                    menu = menu.item(
                                        PopupMenuItem::new(locale.gantt_color_col_none())
                                            .checked(cur_color_name.is_none())
                                            .on_click(move |_, window, cx| {
                                                let _ = ws_none.update(cx, |ws, cx| {
                                                    ws.set_gantt_color_col(None, window, cx);
                                                });
                                            }),
                                    );
                                    for col in &color_cols_menu {
                                        let cn = col.name.clone();
                                        let checked =
                                            cur_color_name.as_deref() == Some(cn.as_str());
                                        let ws = ws_color.clone();
                                        menu = menu.item(
                                            PopupMenuItem::new(col.display_name.clone())
                                                .checked(checked)
                                                .on_click(move |_, window, cx| {
                                                    let _ = ws.update(cx, |ws, cx| {
                                                        ws.set_gantt_color_col(
                                                            Some(cn.clone()),
                                                            window,
                                                            cx,
                                                        );
                                                    });
                                                }),
                                        );
                                    }
                                    menu
                                },
                            ),
                    )
                }),
        )
        .child(
            h_flex()
                .items_center()
                .gap_2()
                // Scale segmented controls: Day / Week / Month
                .child(
                    h_flex()
                        .items_center()
                        .p(px(2.0))
                        .gap(px(2.0))
                        .rounded(px(6.0))
                        .bg(theme.muted)
                        .border_1()
                        .border_color(theme.border)
                        .children(
                            [
                                (GanttScale::Day, locale.gantt_scale_day(), "gantt-scale-day"),
                                (
                                    GanttScale::Week,
                                    locale.gantt_scale_week(),
                                    "gantt-scale-week",
                                ),
                                (
                                    GanttScale::Month,
                                    locale.gantt_scale_month(),
                                    "gantt-scale-month",
                                ),
                            ]
                            .into_iter()
                            .map(|(sc, label, id)| {
                                let active = sc == scale;
                                let ws = ws_scale.clone();
                                let locked_tip = locale.tooltip_view_locked();
                                div()
                                    .id(id)
                                    .px_2()
                                    .py(px(2.0))
                                    .rounded(px(4.0))
                                    .text_xs()
                                    .when(!is_locked, |el| el.cursor_pointer())
                                    .when(is_locked, |el| {
                                        el.opacity(0.55).tooltip(move |window, cx| {
                                            Tooltip::new(locked_tip).build(window, cx)
                                        })
                                    })
                                    .bg(if active {
                                        theme.background
                                    } else {
                                        gpui_kit::transparent_black()
                                    })
                                    .text_color(if active {
                                        theme.foreground
                                    } else {
                                        theme.muted_foreground
                                    })
                                    .font_weight(if active {
                                        gpui_kit::FontWeight::MEDIUM
                                    } else {
                                        gpui_kit::FontWeight::NORMAL
                                    })
                                    .when(!is_locked, |el| {
                                        el.on_click(move |_, window, cx| {
                                            let _ = ws.update(cx, |ws, cx| {
                                                ws.set_gantt_scale(sc, window, cx);
                                            });
                                        })
                                    })
                                    .child(label)
                            }),
                        ),
                )
                // Jump to Today button
                .child(
                    Button::new("btn-gantt-today")
                        .xsmall()
                        .outline()
                        .label(locale.gantt_today_btn())
                        .on_click(move |_, _, cx| {
                            let _ = panel_today.update(cx, |panel, cx| {
                                panel.gantt_state.scroll_horizontal_to_date(
                                    today,
                                    timeline_start,
                                    scale,
                                );
                                cx.notify();
                            });
                        }),
                ),
        )
}

#[allow(clippy::too_many_arguments)]
fn render_sticky_header(
    groups: &[teabloom_core::GanttHeaderGroup],
    ticks: &[teabloom_core::GanttTick],
    scale: GanttScale,
    total_w: f32,
    h_offset_x: gpui_kit::Pixels,
    today_x: f32,
    locale: Locale,
    theme: &gpui_kit::component::theme::Theme,
    is_dark: bool,
) -> impl IntoElement {
    let today_color = theme::error_color(is_dark);

    let mut top_tier = div().relative().w(px(total_w)).h(px(22.0));
    for (ix, g) in groups.iter().enumerate() {
        let label = match scale {
            GanttScale::Day | GanttScale::Week => locale.gantt_month_label(g.year, g.month),
            GanttScale::Month => format!("{}", g.year),
        };
        top_tier = top_tier.child(
            div()
                .id(("gantt-grp", ix))
                .absolute()
                .top_0()
                .bottom_0()
                .left(px(g.x_px))
                .w(px(g.width_px))
                .px_2()
                .flex()
                .items_center()
                .border_r_1()
                .border_color(theme.border.opacity(0.6))
                .text_xs()
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .overflow_hidden()
                .whitespace_nowrap()
                .child(label),
        );
    }

    let mut bottom_tier = div().relative().w(px(total_w)).h(px(22.0));
    for (ix, tick) in ticks.iter().enumerate() {
        let label = match scale {
            GanttScale::Day => format!("{}", tick.start.day()),
            GanttScale::Week => locale.gantt_week_short(tick.start.iso_week().week()),
            GanttScale::Month => locale.gantt_month_short(tick.start.month()).to_string(),
        };
        bottom_tier = bottom_tier.child(
            div()
                .id(("gantt-tick", ix))
                .absolute()
                .top_0()
                .bottom_0()
                .left(px(tick.x_px))
                .w(px(tick.width_px))
                .flex()
                .items_center()
                .justify_center()
                .border_r_1()
                .border_color(theme.border.opacity(0.45))
                .when(tick.is_weekend, |d| d.bg(theme.muted.opacity(0.45)))
                .text_xs()
                .text_color(if tick.contains_today {
                    today_color
                } else {
                    theme.muted_foreground
                })
                .font_weight(if tick.contains_today {
                    gpui_kit::FontWeight::SEMIBOLD
                } else {
                    gpui_kit::FontWeight::NORMAL
                })
                .overflow_hidden()
                .whitespace_nowrap()
                .child(label),
        );
    }

    // Small red indicator dot on header for today
    if today_x >= 0.0 && today_x <= total_w {
        bottom_tier = bottom_tier.child(
            div()
                .absolute()
                .bottom_0()
                .left(px(today_x - 3.0))
                .w(px(6.0))
                .h(px(6.0))
                .rounded(px(3.0))
                .bg(today_color),
        );
    }

    h_flex()
        .w_full()
        .h(px(GANTT_HEADER_HEIGHT_PX))
        .flex_shrink_0()
        .bg(theme.muted.opacity(0.4))
        .border_b_1()
        .border_color(theme.border)
        .child(
            h_flex()
                .w(px(LEFT_TREE_WIDTH_PX))
                .h_full()
                .flex_shrink_0()
                .px_3()
                .items_center()
                .border_r_1()
                .border_color(theme.border)
                .text_xs()
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_color(theme.muted_foreground)
                .child(locale.gantt_task_col_header()),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .h_full()
                .overflow_hidden()
                .relative()
                .child(
                    v_flex()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left(h_offset_x)
                        .w(px(total_w))
                        .child(top_tier)
                        .child(bottom_tier),
                ),
        )
}

fn render_left_tree_row(
    row: &GanttRow,
    primary_col_name: &str,
    ctx: &GanttRenderContext<'_>,
    theme: &gpui_kit::component::theme::Theme,
) -> impl IntoElement {
    let row_id = row.row_id;
    let is_selected = ctx.selected_row_id == Some(row_id);
    let title = ctx
        .delegate
        .snapshot
        .row(row_id)
        .map(|r| r.get(primary_col_name).display_string())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("#{row_id}"));

    let indent_px = 8.0 + (row.depth.min(8) as f32) * 14.0;
    let ws_sel = ctx.ws_weak.clone();
    let ws_exp = ctx.ws_weak.clone();

    h_flex()
        .id(("gantt-left-row", row_id as usize))
        .w_full()
        .h(px(GANTT_ROW_HEIGHT_PX))
        .pl(px(indent_px))
        .pr_2()
        .gap_1()
        .items_center()
        .border_b_1()
        .border_color(theme.border.opacity(0.45))
        .bg(if is_selected {
            theme.primary.opacity(0.12)
        } else {
            gpui_kit::transparent_black()
        })
        .hover(|s| {
            if is_selected {
                s
            } else {
                s.bg(theme.secondary.opacity(0.45))
            }
        })
        .cursor_pointer()
        .on_click(move |_, _, cx| {
            let _ = ws_sel.update(cx, |ws, cx| {
                ws.select_row_by_id(row_id, cx);
            });
        })
        .child(if row.has_children {
            div()
                .id(("gantt-exp", row_id as usize))
                .w(px(18.0))
                .h(px(18.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(4.0))
                .hover(|s| s.bg(theme.muted))
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    let _ = ws_exp.update(cx, |ws, cx| {
                        ws.toggle_row_expanded(row_id, cx);
                    });
                })
                .child(
                    Icon::new(if row.is_expanded {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .size(px(12.0))
                    .text_color(theme.muted_foreground),
                )
                .into_any_element()
        } else {
            div().w(px(18.0)).flex_shrink_0().into_any_element()
        })
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_xs()
                .text_color(if row.is_context_ancestor {
                    theme.muted_foreground
                } else {
                    theme.foreground
                })
                .font_weight(if row.has_children {
                    gpui_kit::FontWeight::MEDIUM
                } else {
                    gpui_kit::FontWeight::NORMAL
                })
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .child(title),
        )
}

#[allow(clippy::too_many_arguments)]
fn render_timeline_row(
    row: &GanttRow,
    row_top_px: f32,
    primary_col_name: &str,
    start_col_name: &str,
    end_col_name: Option<&str>,
    has_end_col: bool,
    timeline_start: NaiveDate,
    day_w: f32,
    ctx: &GanttRenderContext<'_>,
    locale: Locale,
    theme: &gpui_kit::component::theme::Theme,
    is_dark: bool,
) -> impl IntoElement {
    let row_id = row.row_id;
    let is_selected = ctx.selected_row_id == Some(row_id);
    let title = ctx
        .delegate
        .snapshot
        .row(row_id)
        .map(|r| r.get(primary_col_name).display_string())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("#{row_id}"));

    let active_drag = ctx
        .state
        .drag
        .as_ref()
        .filter(|d| d.row_id == row_id && d.has_moved);

    let mut track = div()
        .absolute()
        .top(px(row_top_px))
        .left_0()
        .right_0()
        .h(px(GANTT_ROW_HEIGHT_PX))
        .border_b_1()
        .border_color(theme.border.opacity(0.45))
        .when(is_selected, |el| el.bg(theme.primary.opacity(0.06)));

    match &row.bar {
        GanttRowBar::None => {}
        GanttRowBar::Summary {
            start,
            end,
            duration_days,
        } => {
            let (left_x, raw_w) = bar_span_px(*start, *end, timeline_start, day_w);
            let bar_w = raw_w.max(12.0);
            let tip: SharedString = format!(
                "{title}\n{} → {} ({})\n{}",
                start.format("%Y-%m-%d"),
                end.format("%Y-%m-%d"),
                locale.gantt_duration_days(*duration_days),
                locale.gantt_summary_tag(),
            )
            .into();
            let ws_sel = ctx.ws_weak.clone();

            track = track.child(
                div()
                    .id(("gantt-summary", row_id as usize))
                    .absolute()
                    .top(px(12.0))
                    .left(px(left_x))
                    .w(px(bar_w))
                    .h(px(8.0))
                    .rounded(px(3.0))
                    .bg(theme.muted_foreground.opacity(0.35))
                    .border_1()
                    .border_color(theme.muted_foreground.opacity(0.6))
                    .cursor_pointer()
                    .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                    .on_click(move |_, _, cx| {
                        let _ = ws_sel.update(cx, |ws, cx| {
                            ws.select_row_by_id(row_id, cx);
                        });
                    }),
            );
        }
        GanttRowBar::Task {
            start,
            end,
            duration_days,
            is_milestone,
            is_inverted,
            ..
        } => {
            let (eff_start, eff_end, eff_dur) = if let Some(drag) = active_drag {
                if let Some(out) = compute_gantt_drag_outcome(
                    &drag.orig_bar,
                    drag.end_col_name.is_some(),
                    drag.mode,
                    drag.current_delta_days,
                ) {
                    (out.preview_start, out.preview_end, out.preview_duration_days)
                } else {
                    (*start, *end, *duration_days)
                }
            } else {
                (*start, *end, *duration_days)
            };

            let (left_x, raw_w) = bar_span_px(eff_start, eff_end, timeline_start, day_w);
            let is_ms = *is_milestone && eff_start == eff_end;
            let bar_w = if is_ms { raw_w.max(18.0) } else { raw_w.max(16.0) };
            let bar_left = if is_ms && raw_w < 18.0 {
                left_x - (18.0 - raw_w) * 0.5
            } else {
                left_x
            };

            let (bar_bg, bar_fg, bar_border) = if let Some(opt) = row.color_option.as_ref() {
                let (dot, bg, fg) = theme::resolve_option_colors(Some(opt), is_dark);
                (bg, fg, dot)
            } else {
                (
                    theme.primary.opacity(if is_dark { 0.35 } else { 0.22 }),
                    theme.foreground,
                    theme.primary.opacity(0.75),
                )
            };

            let warn_color = theme::warning_color(is_dark);
            let final_border = if *is_inverted && active_drag.is_none() {
                warn_color
            } else if is_selected {
                theme.primary
            } else {
                bar_border
            };

            let mut tip_lines = vec![title.clone()];
            if is_ms {
                tip_lines.push(format!(
                    "{} · {}",
                    eff_start.format("%Y-%m-%d"),
                    locale.gantt_milestone_tag()
                ));
            } else {
                tip_lines.push(format!(
                    "{} → {} ({})",
                    eff_start.format("%Y-%m-%d"),
                    eff_end.format("%Y-%m-%d"),
                    locale.gantt_duration_days(eff_dur)
                ));
            }
            if *is_inverted && active_drag.is_none() {
                tip_lines.push(locale.gantt_inverted_warn().to_string());
            }
            let tip: SharedString = tip_lines.join("\n").into();

            let panel_move = ctx.panel_weak.clone();
            let ws_click = ctx.ws_weak.clone();
            let orig_bar_move = row.bar.clone();
            let start_col_move = start_col_name.to_string();
            let end_col_move = end_col_name.map(str::to_string);
            let is_ro = ctx.is_read_only;

            let mut bar_el = div()
                .id(("gantt-bar", row_id as usize))
                .absolute()
                .top(px(6.0))
                .left(px(bar_left))
                .w(px(bar_w))
                .h(px(20.0))
                .rounded(px(if is_ms { 10.0 } else { 5.0 }))
                .bg(bar_bg)
                .border_1()
                .border_color(final_border)
                .when(active_drag.is_some(), |d| d.shadow_md().opacity(0.92))
                .flex()
                .items_center()
                .overflow_hidden()
                .cursor(if is_ro {
                    gpui_kit::CursorStyle::PointingHand
                } else {
                    gpui_kit::CursorStyle::OpenHand
                })
                .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                .on_mouse_down(MouseButton::Left, move |event, _window, cx| {
                    cx.stop_propagation();
                    if is_ro {
                        let _ = ws_click.update(cx, |ws, cx| {
                            ws.select_row_by_id(row_id, cx);
                        });
                        return;
                    }
                    let mouse_x: f32 = event.position.x.into();
                    let _ = panel_move.update(cx, |panel, cx| {
                        panel.gantt_state.drag = Some(GanttDragState {
                            row_id,
                            mode: GanttDragMode::Move,
                            start_col_name: start_col_move.clone(),
                            end_col_name: end_col_move.clone(),
                            orig_bar: orig_bar_move.clone(),
                            start_mouse_x: mouse_x,
                            day_w,
                            current_delta_days: 0,
                            has_moved: false,
                        });
                        cx.notify();
                    });
                });

            // Left 6px resize handle (only in dual-date mode and writable)
            if has_end_col && !is_ro {
                let panel_rs = ctx.panel_weak.clone();
                let orig_bar_rs = row.bar.clone();
                let start_col_rs = start_col_name.to_string();
                let end_col_rs = end_col_name.map(str::to_string);
                bar_el = bar_el.child(
                    div()
                        .id(("gantt-rs", row_id as usize))
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left_0()
                        .w(px(GANTT_RESIZE_HANDLE_PX))
                        .cursor_col_resize()
                        .hover(|s| s.bg(theme.primary.opacity(0.35)))
                        .on_mouse_down(MouseButton::Left, move |event, _window, cx| {
                            cx.stop_propagation();
                            let mouse_x: f32 = event.position.x.into();
                            let _ = panel_rs.update(cx, |panel, cx| {
                                panel.gantt_state.drag = Some(GanttDragState {
                                    row_id,
                                    mode: GanttDragMode::ResizeStart,
                                    start_col_name: start_col_rs.clone(),
                                    end_col_name: end_col_rs.clone(),
                                    orig_bar: orig_bar_rs.clone(),
                                    start_mouse_x: mouse_x,
                                    day_w,
                                    current_delta_days: 0,
                                    has_moved: false,
                                });
                                cx.notify();
                            });
                        }),
                );
            }

            // Inner label (clipped cleanly when bar is wide enough)
            if bar_w >= 44.0 {
                bar_el = bar_el.child(
                    div()
                        .px_2()
                        .w_full()
                        .text_xs()
                        .text_color(bar_fg)
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(title),
                );
            } else if is_ms {
                bar_el = bar_el.child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .w(px(6.0))
                                .h(px(6.0))
                                .rounded(px(3.0))
                                .bg(bar_border),
                        ),
                );
            }

            // Right 6px resize handle (only in dual-date mode and writable)
            if has_end_col && !is_ro {
                let panel_re = ctx.panel_weak.clone();
                let orig_bar_re = row.bar.clone();
                let start_col_re = start_col_name.to_string();
                let end_col_re = end_col_name.map(str::to_string);
                bar_el = bar_el.child(
                    div()
                        .id(("gantt-re", row_id as usize))
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .right_0()
                        .w(px(GANTT_RESIZE_HANDLE_PX))
                        .cursor_col_resize()
                        .hover(|s| s.bg(theme.primary.opacity(0.35)))
                        .on_mouse_down(MouseButton::Left, move |event, _window, cx| {
                            cx.stop_propagation();
                            let mouse_x: f32 = event.position.x.into();
                            let _ = panel_re.update(cx, |panel, cx| {
                                panel.gantt_state.drag = Some(GanttDragState {
                                    row_id,
                                    mode: GanttDragMode::ResizeEnd,
                                    start_col_name: start_col_re.clone(),
                                    end_col_name: end_col_re.clone(),
                                    orig_bar: orig_bar_re.clone(),
                                    start_mouse_x: mouse_x,
                                    day_w,
                                    current_delta_days: 0,
                                    has_moved: false,
                                });
                                cx.notify();
                            });
                        }),
                );
            }

            track = track.child(bar_el);

            // Floating preview date pill while actively dragging
            if active_drag.is_some() {
                let pill_text = if is_ms {
                    eff_start.format("%Y-%m-%d").to_string()
                } else {
                    format!(
                        "{} → {} ({})",
                        eff_start.format("%m-%d"),
                        eff_end.format("%m-%d"),
                        locale.gantt_duration_days(eff_dur)
                    )
                };
                track = track.child(
                    div()
                        .absolute()
                        .top(px(5.0))
                        .left(px(bar_left + bar_w + 6.0))
                        .px(px(6.0))
                        .py(px(2.0))
                        .rounded(px(4.0))
                        .bg(theme.popover)
                        .border_1()
                        .border_color(theme.primary)
                        .shadow_sm()
                        .text_xs()
                        .text_color(theme.foreground)
                        .whitespace_nowrap()
                        .child(pill_text),
                );
            }
        }
    }

    track
}

/// Finish an active Gantt bar drag: commit changed dates via `WorkspaceView::commit_row_fields`
/// or select the row when it was a plain click without dragging.
pub(crate) fn finish_gantt_drag(
    drag: GanttDragState,
    ws_weak: &WeakEntity<WorkspaceView>,
    window: &mut Window,
    cx: &mut Context<TreeGridPanel>,
) {
    if !drag.has_moved {
        let row_id = drag.row_id;
        let _ = ws_weak.update(cx, |ws, cx| {
            ws.select_row_by_id(row_id, cx);
        });
        return;
    }

    if drag.current_delta_days == 0 {
        return;
    }

    let Some(outcome) = compute_gantt_drag_outcome(
        &drag.orig_bar,
        drag.end_col_name.is_some(),
        drag.mode,
        drag.current_delta_days,
    ) else {
        return;
    };

    let mut patch = BTreeMap::new();
    if let Some(s) = outcome.start_col_value {
        patch.insert(drag.start_col_name, CellValue::Date(s));
    }
    if let (Some(end_col), Some(e)) = (drag.end_col_name, outcome.end_col_value) {
        patch.insert(end_col, CellValue::Date(e));
    }
    if patch.is_empty() {
        return;
    }

    let row_id = drag.row_id;
    let _ = ws_weak.update(cx, |ws, cx| {
        ws.commit_row_fields(row_id, patch, window, cx);
    });
}

#[allow(clippy::too_many_arguments)]
fn render_missing_start_column(
    configured_name: &str,
    available_date_cols: &[ColumnSchema],
    ws_weak: &WeakEntity<WorkspaceView>,
    is_read_only: bool,
    is_view_locked: bool,
    locale: Locale,
    theme: &gpui_kit::component::theme::Theme,
    is_dark: bool,
) -> AnyElement {
    let warn = theme::warning_color(is_dark);
    let ws_fallback = ws_weak.clone();

    v_flex()
        .size_full()
        .items_center()
        .justify_center()
        .p_6()
        .bg(theme.background)
        .child(
            v_flex()
                .max_w(px(460.0))
                .p_5()
                .gap_3()
                .rounded(px(10.0))
                .bg(theme.sidebar)
                .border_1()
                .border_color(theme.border)
                .child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .child(Icon::new(IconName::Calendar).size(px(16.0)).text_color(warn))
                        .child(
                            div()
                                .text_sm()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .child(locale.gantt_missing_start_title()),
                        ),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(locale.gantt_missing_start_desc(configured_name)),
                )
                .when(!available_date_cols.is_empty(), |el| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(theme.foreground)
                            .child(locale.gantt_pick_start_prompt()),
                    )
                    .child(h_flex().flex_wrap().gap_2().children(
                        available_date_cols.iter().enumerate().map(|(ix, col)| {
                            let cn = col.name.clone();
                            let ws = ws_weak.clone();
                            Button::new(("gantt-restore-col", ix))
                                .small()
                                .outline()
                                .disabled(is_read_only || is_view_locked)
                                .when(is_view_locked, |b| {
                                    b.tooltip(locale.tooltip_view_locked())
                                })
                                .label(col.display_name.clone())
                                .on_click(move |_, window, cx| {
                                    let _ = ws.update(cx, |ws, cx| {
                                        ws.set_gantt_start_col(cn.clone(), window, cx);
                                    });
                                })
                        }),
                    ))
                })
                .when(available_date_cols.is_empty(), |el| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(warn)
                            .child(locale.gantt_no_date_columns()),
                    )
                })
                .child(
                    h_flex().pt_1().child(
                        Button::new("btn-gantt-fallback-view")
                            .small()
                            .ghost()
                            .label(locale.kanban_switch_default_view())
                            .on_click(move |_, window, cx| {
                                let _ = ws_fallback.update(cx, |ws, cx| {
                                    ws.switch_to_default_view(window, cx);
                                });
                            }),
                    ),
                ),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visible_row_window_virtualizes_ten_thousand_rows() {
        let (start, end) = compute_visible_row_window(10_000, -3200.0, 640.0);
        // 3200 / 32 = row 100; 640 / 32 = 20 rows + overscan 8 on each side
        assert_eq!(start, 92);
        assert_eq!(end, 129);
        assert!(end - start < 50);

        assert_eq!(compute_visible_row_window(0, 0.0, 640.0), (0, 0));
    }

    #[test]
    fn shift_wheel_scroll_x_clamps_within_bounds() {
        assert_eq!(compute_shift_wheel_scroll_x(0.0, 500.0, -120.0), Some(-120.0));
        assert_eq!(compute_shift_wheel_scroll_x(-450.0, 500.0, -120.0), Some(-500.0));
        assert_eq!(compute_shift_wheel_scroll_x(-500.0, 500.0, -10.0), None);
        assert_eq!(compute_shift_wheel_scroll_x(0.0, 0.0, -10.0), None);
    }

    #[test]
    fn gantt_labels_are_localized_in_en_and_zh() {
        assert_ne!(Locale::En.view_type_gantt(), Locale::ZhCn.view_type_gantt());
        assert_ne!(
            Locale::En.menu_switch_gantt(),
            Locale::ZhCn.menu_switch_gantt()
        );
        assert_ne!(Locale::En.gantt_today_btn(), Locale::ZhCn.gantt_today_btn());
        assert_ne!(Locale::En.gantt_scale_day(), Locale::ZhCn.gantt_scale_day());
        assert_ne!(Locale::En.gantt_scale_week(), Locale::ZhCn.gantt_scale_week());
        assert_ne!(
            Locale::En.gantt_scale_month(),
            Locale::ZhCn.gantt_scale_month()
        );
        assert_ne!(
            Locale::En.gantt_no_date_columns(),
            Locale::ZhCn.gantt_no_date_columns()
        );
        assert_ne!(
            Locale::En.gantt_duration_days(5),
            Locale::ZhCn.gantt_duration_days(5)
        );
    }
}
