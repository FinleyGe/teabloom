//! Unified reusable calendar Date Picker component (`YYYY-MM-DD`, ISO 8601 Monday-first 6×7 grid).
//!
//! Used across:
//! 1. TreeGrid / Flat Grid inline cell editing
//! 2. `DetailCardPanel` Date fields
//! 3. `BatchEditForm` Date column
//! 4. `FilterPanel` Date single-value and `Between` start/end inputs

use std::rc::Rc;

use chrono::{Datelike, Duration, Local, NaiveDate};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    popover::{Popover, PopoverState},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Anchor, AnyElement, App, Context, ElementId, Entity, FocusHandle, Focusable, FontWeight,
    InteractiveElement as _, IntoElement, KeyDownEvent, MouseButton, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, Window, div, px,
};

use crate::i18n::current_locale;

/// Popover width in pixels (10px horizontal padding * 2 + 7 * 32px cells + 6 * 2px gaps = 256px).
pub const DATE_PICKER_POPOVER_WIDTH: f32 = 256.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatePickerViewMode {
    Days,
    Months,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CalendarCell {
    pub date: NaiveDate,
    pub in_current_month: bool,
    pub is_today: bool,
    pub is_selected: bool,
    pub is_focused: bool,
}

/// Strictly parse an ISO `YYYY-MM-DD` date string (trims surrounding whitespace).
pub fn parse_iso_date(raw: &str) -> Option<NaiveDate> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    NaiveDate::parse_from_str(trimmed, "%Y-%m-%d").ok()
}

/// Format a `NaiveDate` as canonical `YYYY-MM-DD`.
pub fn format_iso_date(date: NaiveDate) -> String {
    date.format("%Y-%m-%d").to_string()
}

/// Local system today as `NaiveDate`.
pub fn local_today() -> NaiveDate {
    Local::now().date_naive()
}

/// Return the number of calendar days in `(year, month)` (`month` in `1..=12`).
pub fn days_in_month(year: i32, month: u32) -> u32 {
    let (next_y, next_m) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    let Some(first_of_month) = NaiveDate::from_ymd_opt(year, month, 1) else {
        return 30;
    };
    let Some(first_of_next) = NaiveDate::from_ymd_opt(next_y, next_m, 1) else {
        return 31;
    };
    (first_of_next - first_of_month).num_days().max(1) as u32
}

fn clamped_ymd(year: i32, month: u32, day: u32) -> NaiveDate {
    let clamped_month = month.clamp(1, 12);
    let max_day = days_in_month(year, clamped_month);
    let clamped_day = day.clamp(1, max_day);
    NaiveDate::from_ymd_opt(year, clamped_month, clamped_day)
        .unwrap_or_else(|| NaiveDate::from_ymd_opt(2000, 1, 1).expect("valid fallback date"))
}

/// Build a fixed 6×7 (42-cell) Monday-first (ISO 8601) calendar grid for `(year, month)`.
pub fn build_month_grid(
    year: i32,
    month: u32,
    today: NaiveDate,
    selected: Option<NaiveDate>,
    focused: NaiveDate,
) -> [CalendarCell; 42] {
    let first = clamped_ymd(year, month, 1);
    let leading_days = first.weekday().num_days_from_monday() as i64;
    let start = first - Duration::days(leading_days);

    std::array::from_fn(|i| {
        let date = start + Duration::days(i as i64);
        CalendarCell {
            date,
            in_current_month: date.year() == year && date.month() == month,
            is_today: date == today,
            is_selected: selected == Some(date),
            is_focused: date == focused,
        }
    })
}

/// Pure calendar navigation and selection model (tested independently of GPUI).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatePickerModel {
    pub view_year: i32,
    pub view_month: u32,
    pub view_mode: DatePickerViewMode,
    pub selected: Option<NaiveDate>,
    pub focused: NaiveDate,
}

impl DatePickerModel {
    pub fn new(initial: Option<NaiveDate>, today: NaiveDate) -> Self {
        let anchor = initial.unwrap_or(today);
        Self {
            view_year: anchor.year(),
            view_month: anchor.month(),
            view_mode: DatePickerViewMode::Days,
            selected: initial,
            focused: anchor,
        }
    }

    /// Synchronize calendar highlight and visible month from a raw input string.
    ///
    /// - Valid `YYYY-MM-DD`: updates `selected`, `focused`, `view_year`, and `view_month`.
    /// - Empty / whitespace-only: clears `selected` without changing the visible month.
    /// - Invalid string: tolerant no-op (keeps current calendar state intact).
    pub fn sync_from_text(&mut self, raw: &str) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            self.selected = None;
            return;
        }
        if let Some(date) = parse_iso_date(trimmed) {
            self.selected = Some(date);
            self.focused = date;
            self.view_year = date.year();
            self.view_month = date.month();
        }
    }

    pub fn prev_month(&mut self) {
        if self.view_month == 1 {
            self.view_year -= 1;
            self.view_month = 12;
        } else {
            self.view_month -= 1;
        }
        self.focused = clamped_ymd(self.view_year, self.view_month, self.focused.day());
    }

    pub fn next_month(&mut self) {
        if self.view_month == 12 {
            self.view_year += 1;
            self.view_month = 1;
        } else {
            self.view_month += 1;
        }
        self.focused = clamped_ymd(self.view_year, self.view_month, self.focused.day());
    }

    pub fn prev_year(&mut self) {
        self.view_year -= 1;
        self.focused = clamped_ymd(self.view_year, self.view_month, self.focused.day());
    }

    pub fn next_year(&mut self) {
        self.view_year += 1;
        self.focused = clamped_ymd(self.view_year, self.view_month, self.focused.day());
    }

    pub fn select_month(&mut self, month: u32) {
        self.view_month = month.clamp(1, 12);
        self.view_mode = DatePickerViewMode::Days;
        self.focused = clamped_ymd(self.view_year, self.view_month, self.focused.day());
    }

    pub fn toggle_view_mode(&mut self) {
        self.view_mode = match self.view_mode {
            DatePickerViewMode::Days => DatePickerViewMode::Months,
            DatePickerViewMode::Months => DatePickerViewMode::Days,
        };
    }

    pub fn move_focus_days(&mut self, delta_days: i64) {
        let next = self.focused + Duration::days(delta_days);
        self.focused = next;
        self.view_year = next.year();
        self.view_month = next.month();
    }

    pub fn move_focus_months(&mut self, delta_months: i32) {
        let total = self.view_year * 12 + (self.view_month as i32 - 1) + delta_months;
        let next_year = total.div_euclid(12);
        let next_month = (total.rem_euclid(12) + 1) as u32;
        self.view_year = next_year;
        self.view_month = next_month;
        self.focused = clamped_ymd(self.view_year, self.view_month, self.focused.day());
    }

    pub fn select_date(&mut self, date: NaiveDate) {
        self.selected = Some(date);
        self.focused = date;
        self.view_year = date.year();
        self.view_month = date.month();
        self.view_mode = DatePickerViewMode::Days;
    }

    pub fn select_today(&mut self, today: NaiveDate) {
        self.select_date(today);
    }

    pub fn clear(&mut self) {
        self.selected = None;
    }

    pub fn grid(&self, today: NaiveDate) -> [CalendarCell; 42] {
        build_month_grid(
            self.view_year,
            self.view_month,
            today,
            self.selected,
            self.focused,
        )
    }
}

/// GPUI entity holding a DatePicker's calendar state and focus handle.
pub struct DatePickerState {
    pub model: DatePickerModel,
    pub focus_handle: FocusHandle,
}

impl DatePickerState {
    pub fn new(initial: Option<NaiveDate>, cx: &mut Context<Self>) -> Self {
        Self {
            model: DatePickerModel::new(initial, local_today()),
            focus_handle: cx.focus_handle(),
        }
    }

    pub fn sync_from_text(&mut self, raw: &str, cx: &mut Context<Self>) {
        self.model.sync_from_text(raw);
        cx.notify();
    }

    pub fn reset_to_text(&mut self, raw: &str, cx: &mut Context<Self>) {
        let initial = parse_iso_date(raw);
        self.model = DatePickerModel::new(initial, local_today());
        cx.notify();
    }
}

impl Focusable for DatePickerState {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

pub type DateSelectCallback = Rc<dyn Fn(NaiveDate, &mut Window, &mut App)>;
pub type DateClearCallback = Rc<dyn Fn(&mut Window, &mut App)>;
pub type DateOpenChangeCallback = Rc<dyn Fn(bool, &mut Window, &mut App)>;

/// Callbacks wired by each host surface (Grid, DetailCard, BatchEdit, FilterPanel).
#[derive(Clone)]
pub struct DatePickerCallbacks {
    pub on_select: DateSelectCallback,
    pub on_clear: DateClearCallback,
    pub on_open_change: DateOpenChangeCallback,
}

/// Handle keyboard navigation when the DatePicker surface has focus.
fn handle_date_picker_key_down(
    state: &Entity<DatePickerState>,
    event: &KeyDownEvent,
    pop_state: &mut PopoverState,
    callbacks: &DatePickerCallbacks,
    window: &mut Window,
    cx: &mut Context<PopoverState>,
) {
    let key = event.keystroke.key.as_str();
    let shift = event.keystroke.modifiers.shift;
    let mode = state.read(cx).model.view_mode;

    match key {
        "escape" => {
            cx.stop_propagation();
            pop_state.dismiss(window, cx);
        }
        "enter" => {
            cx.stop_propagation();
            match mode {
                DatePickerViewMode::Days => {
                    let chosen = state.update(cx, |s, cx| {
                        let d = s.model.focused;
                        s.model.select_date(d);
                        cx.notify();
                        d
                    });
                    (callbacks.on_select)(chosen, window, cx);
                    pop_state.dismiss(window, cx);
                }
                DatePickerViewMode::Months => {
                    state.update(cx, |s, cx| {
                        s.model.view_mode = DatePickerViewMode::Days;
                        cx.notify();
                    });
                    cx.notify();
                }
            }
        }
        "left" => {
            cx.stop_propagation();
            state.update(cx, |s, cx| {
                match s.model.view_mode {
                    DatePickerViewMode::Days => s.model.move_focus_days(-1),
                    DatePickerViewMode::Months => s.model.move_focus_months(-1),
                }
                cx.notify();
            });
            cx.notify();
        }
        "right" => {
            cx.stop_propagation();
            state.update(cx, |s, cx| {
                match s.model.view_mode {
                    DatePickerViewMode::Days => s.model.move_focus_days(1),
                    DatePickerViewMode::Months => s.model.move_focus_months(1),
                }
                cx.notify();
            });
            cx.notify();
        }
        "up" => {
            cx.stop_propagation();
            state.update(cx, |s, cx| {
                match s.model.view_mode {
                    DatePickerViewMode::Days => s.model.move_focus_days(-7),
                    DatePickerViewMode::Months => s.model.move_focus_months(-4),
                }
                cx.notify();
            });
            cx.notify();
        }
        "down" => {
            cx.stop_propagation();
            state.update(cx, |s, cx| {
                match s.model.view_mode {
                    DatePickerViewMode::Days => s.model.move_focus_days(7),
                    DatePickerViewMode::Months => s.model.move_focus_months(4),
                }
                cx.notify();
            });
            cx.notify();
        }
        "pageup" => {
            cx.stop_propagation();
            state.update(cx, |s, cx| {
                if shift || s.model.view_mode == DatePickerViewMode::Months {
                    s.model.prev_year();
                } else {
                    s.model.prev_month();
                }
                cx.notify();
            });
            cx.notify();
        }
        "pagedown" => {
            cx.stop_propagation();
            state.update(cx, |s, cx| {
                if shift || s.model.view_mode == DatePickerViewMode::Months {
                    s.model.next_year();
                } else {
                    s.model.next_month();
                }
                cx.notify();
            });
            cx.notify();
        }
        _ => {}
    }
}

/// Render the calendar body inside a `Popover` content closure.
pub fn render_date_picker_body(
    state: Entity<DatePickerState>,
    callbacks: DatePickerCallbacks,
    cx: &mut Context<PopoverState>,
) -> AnyElement {
    let theme = cx.theme().clone();
    let locale = current_locale(cx);
    let today = local_today();
    let (model, focus_handle) = {
        let s = state.read(cx);
        (s.model.clone(), s.focus_handle.clone())
    };

    let state_prev_y = state.clone();
    let state_prev_m = state.clone();
    let state_toggle = state.clone();
    let state_next_m = state.clone();
    let state_next_y = state.clone();
    let state_today = state.clone();
    let state_clear = state.clone();
    let state_keys = state.clone();
    let cb_keys = callbacks.clone();

    let header_title = match model.view_mode {
        DatePickerViewMode::Days => locale.date_picker_month_year(model.view_year, model.view_month),
        DatePickerViewMode::Months => locale.date_picker_year_label(model.view_year),
    };

    let header = h_flex()
        .w_full()
        .items_center()
        .justify_between()
        .gap(px(2.0))
        .child(
            h_flex()
                .items_center()
                .gap(px(2.0))
                .child(
                    Button::new("dp-prev-year")
                        .xsmall()
                        .ghost()
                        .icon(IconName::ChevronsLeft)
                        .tooltip(locale.date_picker_prev_year())
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.stop_propagation();
                            state_prev_y.update(cx, |s, cx| {
                                s.model.prev_year();
                                cx.notify();
                            });
                            cx.notify();
                        })),
                )
                .when(model.view_mode == DatePickerViewMode::Days, |row| {
                    row.child(
                        Button::new("dp-prev-month")
                            .xsmall()
                            .ghost()
                            .icon(IconName::ChevronLeft)
                            .tooltip(locale.date_picker_prev_month())
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.stop_propagation();
                                state_prev_m.update(cx, |s, cx| {
                                    s.model.prev_month();
                                    cx.notify();
                                });
                                cx.notify();
                            })),
                    )
                }),
        )
        .child(
            Button::new("dp-toggle-mode")
                .xsmall()
                .ghost()
                .label(header_title)
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.stop_propagation();
                    state_toggle.update(cx, |s, cx| {
                        s.model.toggle_view_mode();
                        cx.notify();
                    });
                    cx.notify();
                })),
        )
        .child(
            h_flex()
                .items_center()
                .gap(px(2.0))
                .when(model.view_mode == DatePickerViewMode::Days, |row| {
                    row.child(
                        Button::new("dp-next-month")
                            .xsmall()
                            .ghost()
                            .icon(IconName::ChevronRight)
                            .tooltip(locale.date_picker_next_month())
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.stop_propagation();
                                state_next_m.update(cx, |s, cx| {
                                    s.model.next_month();
                                    cx.notify();
                                });
                                cx.notify();
                            })),
                    )
                })
                .child(
                    Button::new("dp-next-year")
                        .xsmall()
                        .ghost()
                        .icon(IconName::ChevronsRight)
                        .tooltip(locale.date_picker_next_year())
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.stop_propagation();
                            state_next_y.update(cx, |s, cx| {
                                s.model.next_year();
                                cx.notify();
                            });
                            cx.notify();
                        })),
                ),
        );

    let grid_body: AnyElement = match model.view_mode {
        DatePickerViewMode::Days => {
            let weekdays = locale.date_picker_weekdays();
            let weekday_row = h_flex().w_full().gap(px(2.0)).children(weekdays.into_iter().map(
                |day_lbl| {
                    div()
                        .w(px(32.0))
                        .h(px(22.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.muted_foreground)
                        .child(day_lbl)
                },
            ));

            let cells = model.grid(today);
            let mut weeks_col = v_flex().w_full().gap(px(2.0)).child(weekday_row);

            for week_idx in 0..6 {
                let mut week_row = h_flex().w_full().gap(px(2.0));
                for col_idx in 0..7 {
                    let cell = cells[week_idx * 7 + col_idx];
                    let date = cell.date;
                    let state_pick = state.clone();
                    let on_select = callbacks.on_select.clone();

                    let bg = if cell.is_selected {
                        theme.primary
                    } else if cell.is_today {
                        theme.primary.opacity(0.14)
                    } else {
                        gpui_kit::transparent_black()
                    };

                    let fg = if cell.is_selected {
                        theme.primary_foreground
                    } else if cell.is_today {
                        theme.primary
                    } else if cell.in_current_month {
                        theme.foreground
                    } else {
                        theme.muted_foreground.opacity(0.5)
                    };

                    let border_col = if cell.is_focused {
                        theme.ring
                    } else if cell.is_today && !cell.is_selected {
                        theme.primary.opacity(0.65)
                    } else {
                        gpui_kit::transparent_black()
                    };

                    let hover_bg = if cell.is_selected {
                        theme.primary
                    } else {
                        theme.secondary
                    };

                    week_row = week_row.child(
                        div()
                            .id(("dp-day", week_idx * 7 + col_idx))
                            .w(px(32.0))
                            .h(px(28.0))
                            .rounded(px(5.0))
                            .border_1()
                            .border_color(border_col)
                            .bg(bg)
                            .text_color(fg)
                            .text_xs()
                            .when(cell.is_selected, |d| d.font_weight(FontWeight::SEMIBOLD))
                            .when(cell.is_today && !cell.is_selected, |d| {
                                d.font_weight(FontWeight::MEDIUM)
                            })
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover_bg))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .on_click(cx.listener(move |pop_state, _, window, cx| {
                                cx.stop_propagation();
                                state_pick.update(cx, |s, cx| {
                                    s.model.select_date(date);
                                    cx.notify();
                                });
                                (on_select)(date, window, cx);
                                pop_state.dismiss(window, cx);
                            }))
                            .child(format!("{}", date.day())),
                    );
                }
                weeks_col = weeks_col.child(week_row);
            }
            weeks_col.into_any_element()
        }
        DatePickerViewMode::Months => {
            let mut rows_col = v_flex().w_full().py(px(6.0)).gap(px(6.0));
            for row_idx in 0..3 {
                let mut m_row = h_flex().w_full().gap(px(6.0));
                for col_idx in 0..4 {
                    let month = (row_idx * 4 + col_idx + 1) as u32;
                    let is_current_view = month == model.view_month;
                    let is_today_month =
                        model.view_year == today.year() && month == today.month();
                    let state_m = state.clone();

                    let bg = if is_current_view {
                        theme.primary
                    } else if is_today_month {
                        theme.primary.opacity(0.14)
                    } else {
                        gpui_kit::transparent_black()
                    };
                    let fg = if is_current_view {
                        theme.primary_foreground
                    } else if is_today_month {
                        theme.primary
                    } else {
                        theme.foreground
                    };
                    let border_col = if is_today_month && !is_current_view {
                        theme.primary.opacity(0.65)
                    } else {
                        gpui_kit::transparent_black()
                    };
                    let hover_bg = if is_current_view {
                        theme.primary
                    } else {
                        theme.secondary
                    };

                    m_row = m_row.child(
                        div()
                            .id(("dp-month", month as usize))
                            .flex_1()
                            .h(px(34.0))
                            .rounded(px(5.0))
                            .border_1()
                            .border_color(border_col)
                            .bg(bg)
                            .text_color(fg)
                            .text_xs()
                            .when(is_current_view, |d| d.font_weight(FontWeight::SEMIBOLD))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover_bg))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.stop_propagation();
                                state_m.update(cx, |s, cx| {
                                    s.model.select_month(month);
                                    cx.notify();
                                });
                                cx.notify();
                            }))
                            .child(locale.date_picker_month_short(month)),
                    );
                }
                rows_col = rows_col.child(m_row);
            }
            rows_col.into_any_element()
        }
    };

    let on_today_cb = callbacks.on_select.clone();
    let on_clear_cb = callbacks.on_clear.clone();
    let footer = h_flex()
        .w_full()
        .pt(px(6.0))
        .border_t_1()
        .border_color(theme.border)
        .items_center()
        .justify_between()
        .child(
            Button::new("dp-today")
                .xsmall()
                .ghost()
                .label(locale.date_picker_today())
                .on_click(cx.listener(move |pop_state, _, window, cx| {
                    cx.stop_propagation();
                    let today_now = local_today();
                    state_today.update(cx, |s, cx| {
                        s.model.select_today(today_now);
                        cx.notify();
                    });
                    (on_today_cb)(today_now, window, cx);
                    pop_state.dismiss(window, cx);
                })),
        )
        .child(
            Button::new("dp-clear")
                .xsmall()
                .ghost()
                .label(locale.date_picker_clear())
                .on_click(cx.listener(move |pop_state, _, window, cx| {
                    cx.stop_propagation();
                    state_clear.update(cx, |s, cx| {
                        s.model.clear();
                        cx.notify();
                    });
                    (on_clear_cb)(window, cx);
                    pop_state.dismiss(window, cx);
                })),
        );

    v_flex()
        .id("date-picker-surface")
        .track_focus(&focus_handle)
        .w_full()
        .gap(px(6.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_key_down(cx.listener(move |pop_state, ev: &KeyDownEvent, window, cx| {
            handle_date_picker_key_down(&state_keys, ev, pop_state, &cb_keys, window, cx);
        }))
        .child(header)
        .child(grid_body)
        .child(footer)
        .into_any_element()
}

/// Build a controlled `Popover` anchored to a calendar icon button.
///
/// When `tracked_focus` is `Some(h)`, that handle is passed to `Popover::track_focus` (used by
/// Grid inline editing so typing in the cell `Input` stays focused while the Popover is open).
/// When `None`, the `DatePickerState`'s own focus handle is tracked so keyboard navigation works
/// immediately after opening via the calendar icon button.
#[allow(clippy::too_many_arguments)]
pub fn render_date_picker_popover(
    popover_id: impl Into<ElementId>,
    trigger_id: impl Into<ElementId>,
    state: Entity<DatePickerState>,
    is_open: bool,
    disabled: bool,
    anchor: Anchor,
    tracked_focus: Option<FocusHandle>,
    callbacks: DatePickerCallbacks,
    cx: &App,
) -> AnyElement {
    let locale = current_locale(cx);

    if disabled {
        return Button::new(trigger_id)
            .xsmall()
            .ghost()
            .disabled(true)
            .icon(IconName::Calendar)
            .tooltip(locale.date_picker_open_tooltip())
            .into_any_element();
    }

    let focus_h = tracked_focus.unwrap_or_else(|| state.focus_handle(cx));
    let on_open = callbacks.on_open_change.clone();
    let cb_content = callbacks.clone();

    Popover::new(popover_id)
        .anchor(anchor)
        .w(px(DATE_PICKER_POPOVER_WIDTH))
        .p(px(10.0))
        .open(is_open)
        .track_focus(&focus_h)
        .on_open_change(move |open, window, cx| {
            (on_open)(*open, window, cx);
        })
        .trigger(
            Button::new(trigger_id)
                .xsmall()
                .ghost()
                .icon(IconName::Calendar)
                .tooltip(locale.date_picker_open_tooltip()),
        )
        .content(move |_pop_state, _window, cx| {
            render_date_picker_body(state.clone(), cb_content.clone(), cx)
        })
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Weekday;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).expect("valid test date")
    }

    #[test]
    fn days_in_month_handles_leap_and_non_leap_february() {
        assert_eq!(days_in_month(2024, 2), 29); // leap year (divisible by 4)
        assert_eq!(days_in_month(2025, 2), 28); // common year
        assert_eq!(days_in_month(2000, 2), 29); // divisible by 400
        assert_eq!(days_in_month(1900, 2), 28); // divisible by 100, not 400
        assert_eq!(days_in_month(2026, 12), 31);
        assert_eq!(days_in_month(2026, 4), 30);
    }

    #[test]
    fn month_grid_is_fixed_42_cells_starting_on_monday() {
        // 2025-02-01 is a Saturday -> 5 leading days from Jan 27 (Mon) .. Jan 31 (Fri)
        let today = d(2025, 2, 14);
        let selected = Some(d(2025, 2, 20));
        let grid = build_month_grid(2025, 2, today, selected, d(2025, 2, 20));
        assert_eq!(grid.len(), 42);
        assert_eq!(grid[0].date.weekday(), Weekday::Mon);
        assert_eq!(grid[0].date, d(2025, 1, 27));
        assert!(!grid[0].in_current_month);

        // Feb 1 is index 5, Feb 28 is index 32
        assert_eq!(grid[5].date, d(2025, 2, 1));
        assert!(grid[5].in_current_month);
        assert_eq!(grid[32].date, d(2025, 2, 28));
        assert!(grid[32].in_current_month);

        // Trailing March days start at index 33 (2025-03-01)
        assert_eq!(grid[33].date, d(2025, 3, 1));
        assert!(!grid[33].in_current_month);
        assert_eq!(grid[41].date, d(2025, 3, 9));

        // Today and selected flags
        let today_cell = grid.iter().find(|c| c.date == today).unwrap();
        assert!(today_cell.is_today);
        assert!(!today_cell.is_selected);

        let sel_cell = grid.iter().find(|c| c.date == d(2025, 2, 20)).unwrap();
        assert!(sel_cell.is_selected);
        assert!(sel_cell.is_focused);
    }

    #[test]
    fn leap_year_february_grid_includes_feb_29() {
        let today = d(2024, 2, 10);
        let grid = build_month_grid(2024, 2, today, None, today);
        let feb_cells: Vec<_> = grid.iter().filter(|c| c.in_current_month).collect();
        assert_eq!(feb_cells.len(), 29);
        assert_eq!(feb_cells.last().unwrap().date, d(2024, 2, 29));
    }

    #[test]
    fn cross_year_month_and_year_navigation_clamps_dates_safely() {
        let mut model = DatePickerModel::new(Some(d(2025, 1, 31)), d(2025, 1, 15));
        model.prev_month();
        assert_eq!((model.view_year, model.view_month), (2024, 12));
        assert_eq!(model.focused, d(2024, 12, 31));

        model.next_month();
        assert_eq!((model.view_year, model.view_month), (2025, 1));
        assert_eq!(model.focused, d(2025, 1, 31));

        // Jan 31 -> next month Feb (common year 2025) clamps to Feb 28
        model.next_month();
        assert_eq!((model.view_year, model.view_month), (2025, 2));
        assert_eq!(model.focused, d(2025, 2, 28));

        // Leap day 2024-02-29 -> next_year clamps to 2025-02-28
        let mut leap_model = DatePickerModel::new(Some(d(2024, 2, 29)), d(2024, 2, 29));
        leap_model.next_year();
        assert_eq!((leap_model.view_year, leap_model.view_month), (2025, 2));
        assert_eq!(leap_model.focused, d(2025, 2, 28));

        // Dec -> Jan year rollover
        let mut dec_model = DatePickerModel::new(Some(d(2025, 12, 15)), d(2025, 12, 15));
        dec_model.next_month();
        assert_eq!((dec_model.view_year, dec_model.view_month), (2026, 1));
        dec_model.prev_year();
        assert_eq!((dec_model.view_year, dec_model.view_month), (2025, 1));
    }

    #[test]
    fn clicking_adjacent_month_date_selects_and_jumps_month() {
        let today = d(2025, 2, 14);
        let mut model = DatePickerModel::new(None, today);
        assert_eq!((model.view_year, model.view_month), (2025, 2));

        // Click a trailing March cell from February's 6×7 grid
        let grid = model.grid(today);
        let march_first = grid.iter().find(|c| c.date == d(2025, 3, 1)).unwrap();
        assert!(!march_first.in_current_month);

        model.select_date(march_first.date);
        assert_eq!(model.selected, Some(d(2025, 3, 1)));
        assert_eq!(model.focused, d(2025, 3, 1));
        assert_eq!((model.view_year, model.view_month), (2025, 3));
        assert_eq!(model.view_mode, DatePickerViewMode::Days);
    }

    #[test]
    fn invalid_date_inputs_are_tolerated_without_corrupting_state() {
        assert_eq!(parse_iso_date("2025-02-29"), None);
        assert_eq!(parse_iso_date("2025-13-01"), None);
        assert_eq!(parse_iso_date("not-a-date"), None);
        assert_eq!(parse_iso_date(""), None);
        assert_eq!(parse_iso_date("  2024-02-29  "), Some(d(2024, 2, 29)));

        let mut model = DatePickerModel::new(Some(d(2026, 5, 10)), d(2026, 5, 1));
        model.sync_from_text("2025-02-29");
        assert_eq!(model.selected, Some(d(2026, 5, 10)));
        assert_eq!((model.view_year, model.view_month), (2026, 5));

        model.sync_from_text("2026-08-20");
        assert_eq!(model.selected, Some(d(2026, 8, 20)));
        assert_eq!((model.view_year, model.view_month), (2026, 8));

        model.sync_from_text("   ");
        assert_eq!(model.selected, None);
        assert_eq!((model.view_year, model.view_month), (2026, 8));
    }

    #[test]
    fn keyboard_focus_and_today_clear_actions_work() {
        let today = d(2026, 12, 16);
        let mut model = DatePickerModel::new(Some(d(2026, 12, 31)), today);
        model.move_focus_days(1);
        assert_eq!(model.focused, d(2027, 1, 1));
        assert_eq!((model.view_year, model.view_month), (2027, 1));

        model.move_focus_days(-7);
        assert_eq!(model.focused, d(2026, 12, 25));
        assert_eq!((model.view_year, model.view_month), (2026, 12));

        model.toggle_view_mode();
        assert_eq!(model.view_mode, DatePickerViewMode::Months);
        model.select_month(3);
        assert_eq!(model.view_mode, DatePickerViewMode::Days);
        assert_eq!((model.view_year, model.view_month), (2026, 3));

        model.select_today(today);
        assert_eq!(model.selected, Some(today));
        assert_eq!(format_iso_date(today), "2026-12-16");

        model.clear();
        assert_eq!(model.selected, None);
    }
}
