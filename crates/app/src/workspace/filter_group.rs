use std::collections::BTreeMap;
use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState},
    menu::{DropdownMenu as _, PopupMenuItem},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Anchor, AnyElement, Context, Entity, EntityInputHandler as _, Focusable as _, IntoElement,
    ParentElement as _, Styled as _, Subscription, Window, div, px,
};
use teabloom_core::{
    ColType, ColumnSchema, FilterCombinator, FilterGroup, FilterOp, FilterRule, FilterRuleStatus,
    GroupAggOp, GroupByConfig, allowed_filter_ops, check_filter_rule_status, default_filter_op,
};

use crate::date_picker::{
    DatePickerCallbacks, DatePickerState, format_iso_date, parse_iso_date,
    render_date_picker_popover,
};
use crate::i18n::current_locale;
use crate::theme;

use super::*;

pub(super) struct FilterRuleInputRow {
    pub value_input: Entity<InputState>,
    pub value_end_input: Entity<InputState>,
    pub date_picker_start: Entity<DatePickerState>,
    pub date_picker_end: Entity<DatePickerState>,
    _subs: Vec<Subscription>,
}

pub(super) struct FilterPanelState {
    pub table_name: String,
    pub rows: Vec<FilterRuleInputRow>,
    /// Currently open date picker popover: `(rule_idx, is_end)`.
    pub open_date_picker: Option<(usize, bool)>,
}

fn json_value_to_input_string(v: Option<&serde_json::Value>) -> String {
    match v {
        None | Some(serde_json::Value::Null) => String::new(),
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Number(n)) => n.to_string(),
        Some(serde_json::Value::Bool(b)) => b.to_string(),
        Some(other) => other.to_string(),
    }
}

fn input_string_to_json_value(s: &str) -> Option<serde_json::Value> {
    if s.trim().is_empty() {
        None
    } else {
        Some(serde_json::Value::String(s.to_string()))
    }
}

impl WorkspaceView {
    pub fn toggle_filter_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.filter_panel.is_some() {
            self.filter_panel = None;
            cx.notify();
            return;
        }
        if !self.guard_view_unlocked(cx) {
            return;
        }
        self.sort_panel_open = false;
        self.group_by_panel_open = false;
        self.rebuild_filter_panel_inputs(window, cx);
        cx.notify();
    }

    pub fn close_filter_panel(&mut self, cx: &mut Context<Self>) {
        if self.filter_panel.take().is_some() {
            cx.notify();
        }
    }

    pub fn toggle_sort_panel(&mut self, cx: &mut Context<Self>) {
        if self.sort_panel_open {
            self.sort_panel_open = false;
            cx.notify();
            return;
        }
        if !self.guard_view_unlocked(cx) {
            return;
        }
        self.sort_panel_open = true;
        self.filter_panel = None;
        self.group_by_panel_open = false;
        cx.notify();
    }

    pub fn close_sort_panel(&mut self, cx: &mut Context<Self>) {
        if self.sort_panel_open {
            self.sort_panel_open = false;
            cx.notify();
        }
    }

    pub fn toggle_group_by_panel(&mut self, cx: &mut Context<Self>) {
        if self.group_by_panel_open {
            self.group_by_panel_open = false;
            cx.notify();
            return;
        }
        if !self.guard_view_unlocked(cx) {
            return;
        }
        self.group_by_panel_open = true;
        self.filter_panel = None;
        self.sort_panel_open = false;
        cx.notify();
    }

    pub fn close_group_by_panel(&mut self, cx: &mut Context<Self>) {
        if self.group_by_panel_open {
            self.group_by_panel_open = false;
            cx.notify();
        }
    }

    pub fn open_filter_for_column(
        &mut self,
        col_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_view_unlocked(cx) {
            return;
        }
        self.sort_panel_open = false;
        self.group_by_panel_open = false;
        self.add_filter_rule(Some(col_name), window, cx);
    }

    pub(super) fn rebuild_filter_panel_inputs(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let locale = current_locale(cx);
        let schema = self.table_state.read(cx).delegate().snapshot.schema.clone();
        let rules: Vec<FilterRule> = self
            .active_view()
            .and_then(|v| v.config.filters.as_ref())
            .map(|fg| fg.rules.clone())
            .unwrap_or_default();

        let mut rows = Vec::with_capacity(rules.len());
        for (idx, rule) in rules.iter().enumerate() {
            let col_type = schema
                .column_by_name(&rule.column)
                .map(|c| c.col_type)
                .unwrap_or(ColType::Text);
            let val_str = json_value_to_input_string(rule.value.as_ref());
            let end_str = json_value_to_input_string(rule.value_end.as_ref());
            let ph_start = if rule.op.is_between() {
                locale.filter_range_start_placeholder(col_type)
            } else {
                locale.filter_value_placeholder(col_type)
            };
            let ph_end = locale.filter_range_end_placeholder(col_type);

            let value_input = cx.new(|cx| {
                let mut st = InputState::new(window, cx).placeholder(ph_start);
                if !val_str.is_empty() {
                    st.set_value(&val_str, window, cx);
                }
                st
            });
            let value_end_input = cx.new(|cx| {
                let mut st = InputState::new(window, cx).placeholder(ph_end);
                if !end_str.is_empty() {
                    st.set_value(&end_str, window, cx);
                }
                st
            });
            let date_picker_start = cx.new(|cx| DatePickerState::new(parse_iso_date(&val_str), cx));
            let date_picker_end = cx.new(|cx| DatePickerState::new(parse_iso_date(&end_str), cx));

            let mut subs = Vec::new();
            let dp_start_sub = date_picker_start.clone();
            subs.push(cx.subscribe_in(
                &value_input,
                window,
                move |this, state, event, window, cx| {
                    if matches!(event, InputEvent::Change) {
                        let is_composing = state
                            .update(cx, |s, cx| s.marked_text_range(window, cx).is_some());
                        if is_composing {
                            return;
                        }
                        let raw = state.read(cx).value().to_string();
                        dp_start_sub.update(cx, |p, cx| p.sync_from_text(&raw, cx));
                        this.update_filter_rule_value(
                            idx,
                            input_string_to_json_value(&raw),
                            window,
                            cx,
                        );
                    }
                },
            ));
            let dp_end_sub = date_picker_end.clone();
            subs.push(cx.subscribe_in(
                &value_end_input,
                window,
                move |this, state, event, window, cx| {
                    if matches!(event, InputEvent::Change) {
                        let is_composing = state
                            .update(cx, |s, cx| s.marked_text_range(window, cx).is_some());
                        if is_composing {
                            return;
                        }
                        let raw = state.read(cx).value().to_string();
                        dp_end_sub.update(cx, |p, cx| p.sync_from_text(&raw, cx));
                        this.update_filter_rule_value_end(
                            idx,
                            input_string_to_json_value(&raw),
                            window,
                            cx,
                        );
                    }
                },
            ));

            rows.push(FilterRuleInputRow {
                value_input,
                value_end_input,
                date_picker_start,
                date_picker_end,
                _subs: subs,
            });
        }

        self.filter_panel = Some(FilterPanelState {
            table_name: self.active_table_name.clone(),
            rows,
            open_date_picker: None,
        });
    }

    fn apply_structured_filters_and_save(
        &mut self,
        next_filters: Option<FilterGroup>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_view_unlocked(cx) {
            return;
        }
        let normalized = next_filters.filter(|fg| !fg.rules.is_empty());
        if let Some(view) = self.active_view_mut() {
            view.config.filters = normalized.clone();
        }
        self.table_state.update(cx, |table, cx| {
            table
                .delegate_mut()
                .snapshot
                .set_structured_filters(normalized);
            table.refresh(cx);
        });
        self.schedule_active_view_save(window, cx);
        cx.notify();
    }

    pub fn set_filter_combinator(
        &mut self,
        combinator: FilterCombinator,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut fg = self
            .active_view()
            .and_then(|v| v.config.filters.clone())
            .unwrap_or_default();
        if fg.combinator == combinator {
            return;
        }
        fg.combinator = combinator;
        self.apply_structured_filters_and_save(Some(fg), window, cx);
    }

    pub fn add_filter_rule(
        &mut self,
        col_name: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let schema = self.table_state.read(cx).delegate().snapshot.schema.clone();
        let target_col = col_name
            .as_deref()
            .and_then(|name| schema.column_by_name(name))
            .or_else(|| schema.columns.first());
        let Some(col) = target_col else {
            return;
        };

        let mut fg = self
            .active_view()
            .and_then(|v| v.config.filters.clone())
            .unwrap_or_default();
        fg.rules.push(FilterRule {
            column: col.name.clone(),
            op: default_filter_op(col.col_type),
            value: None,
            value_end: None,
        });

        self.apply_structured_filters_and_save(Some(fg), window, cx);
        self.rebuild_filter_panel_inputs(window, cx);
        if let Some(last) = self.filter_panel.as_ref().and_then(|p| p.rows.last()) {
            let fh = last.value_input.read(cx).focus_handle(cx);
            window.focus(&fh, cx);
        }
    }

    pub fn remove_filter_rule(
        &mut self,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut fg = self
            .active_view()
            .and_then(|v| v.config.filters.clone())
            .unwrap_or_default();
        if idx < fg.rules.len() {
            fg.rules.remove(idx);
        }
        self.apply_structured_filters_and_save(Some(fg), window, cx);
        if self.filter_panel.is_some() {
            self.rebuild_filter_panel_inputs(window, cx);
        }
    }

    pub fn clear_all_filter_rules(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.apply_structured_filters_and_save(None, window, cx);
        if self.filter_panel.is_some() {
            self.rebuild_filter_panel_inputs(window, cx);
        }
    }

    pub fn update_filter_rule_column(
        &mut self,
        idx: usize,
        col_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let col_type = self
            .table_state
            .read(cx)
            .delegate()
            .snapshot
            .schema
            .column_by_name(&col_name)
            .map(|c| c.col_type)
            .unwrap_or(ColType::Text);
        let mut fg = self
            .active_view()
            .and_then(|v| v.config.filters.clone())
            .unwrap_or_default();
        if let Some(rule) = fg.rules.get_mut(idx) {
            rule.column = col_name;
            let allowed = allowed_filter_ops(col_type);
            if !allowed.contains(&rule.op) {
                rule.op = default_filter_op(col_type);
            }
            rule.value = None;
            rule.value_end = None;
        }
        self.apply_structured_filters_and_save(Some(fg), window, cx);
        if self.filter_panel.is_some() {
            self.rebuild_filter_panel_inputs(window, cx);
        }
    }

    pub fn update_filter_rule_op(
        &mut self,
        idx: usize,
        op: FilterOp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut fg = self
            .active_view()
            .and_then(|v| v.config.filters.clone())
            .unwrap_or_default();
        if let Some(rule) = fg.rules.get_mut(idx) {
            rule.op = op;
            if !op.needs_value() {
                rule.value = None;
                rule.value_end = None;
            } else if !op.is_between() {
                rule.value_end = None;
            }
        }
        self.apply_structured_filters_and_save(Some(fg), window, cx);
        if self.filter_panel.is_some() {
            self.rebuild_filter_panel_inputs(window, cx);
        }
    }

    pub fn update_filter_rule_value(
        &mut self,
        idx: usize,
        value: Option<serde_json::Value>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut fg = self
            .active_view()
            .and_then(|v| v.config.filters.clone())
            .unwrap_or_default();
        if let Some(rule) = fg.rules.get_mut(idx) {
            if rule.value == value {
                return;
            }
            rule.value = value;
        }
        self.apply_structured_filters_and_save(Some(fg), window, cx);
    }

    pub fn update_filter_rule_value_end(
        &mut self,
        idx: usize,
        value_end: Option<serde_json::Value>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut fg = self
            .active_view()
            .and_then(|v| v.config.filters.clone())
            .unwrap_or_default();
        if let Some(rule) = fg.rules.get_mut(idx) {
            if rule.value_end == value_end {
                return;
            }
            rule.value_end = value_end;
        }
        self.apply_structured_filters_and_save(Some(fg), window, cx);
    }

    pub fn set_group_by_column(
        &mut self,
        col_name: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_view_unlocked(cx) {
            return;
        }
        let next_group = col_name.map(|column| {
            let existing_aggs = self
                .active_view()
                .and_then(|v| v.config.group_by.as_ref())
                .map(|g| g.aggregations.clone())
                .unwrap_or_default();
            GroupByConfig {
                column,
                aggregations: existing_aggs,
            }
        });
        if let Some(view) = self.active_view_mut() {
            view.config.group_by = next_group.clone();
        }
        self.table_state.update(cx, |table, cx| {
            table.delegate_mut().snapshot.set_group_by(next_group);
            table.refresh(cx);
        });
        self.schedule_active_view_save(window, cx);
        cx.notify();
    }

    pub fn set_group_aggregation(
        &mut self,
        col_name: String,
        op: GroupAggOp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_view_unlocked(cx) {
            return;
        }
        let Some(mut gb) = self
            .active_view()
            .and_then(|v| v.config.group_by.clone())
        else {
            return;
        };
        if op == GroupAggOp::None {
            gb.aggregations.remove(&col_name);
        } else {
            gb.aggregations.insert(col_name, op);
        }
        if let Some(view) = self.active_view_mut() {
            view.config.group_by = Some(gb.clone());
        }
        self.table_state.update(cx, |table, cx| {
            table.delegate_mut().snapshot.set_group_by(Some(gb));
            table.refresh(cx);
        });
        self.schedule_active_view_save(window, cx);
        cx.notify();
    }

    pub fn toggle_group_collapsed(&mut self, key: Option<String>, cx: &mut Context<Self>) {
        self.table_state.update(cx, |table, cx| {
            table
                .delegate_mut()
                .snapshot
                .toggle_group_collapsed(&key);
            table.refresh(cx);
        });
        cx.notify();
    }

    pub(super) fn render_filter_panel(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let panel = self.filter_panel.as_ref()?;
        let theme = cx.theme().clone();
        let locale = current_locale(cx);
        let is_dark = theme.is_dark();
        let ws_weak = cx.entity().downgrade();

        let (schema, ref_choices_by_col): (TableSchema, BTreeMap<String, Vec<(RowId, String)>>) = {
            let table = self.table_state.read(cx);
            let delegate = table.delegate();
            let schema = delegate.snapshot.schema.clone();
            let mut refs = BTreeMap::new();
            for col in &schema.columns {
                if col.col_type == ColType::Reference {
                    refs.insert(col.name.clone(), delegate.reference_choices(col));
                }
            }
            (schema, refs)
        };

        let fg = self
            .active_view()
            .and_then(|v| v.config.filters.clone())
            .unwrap_or_default();
        let combinator = fg.combinator;

        let mut rule_rows: Vec<AnyElement> = Vec::with_capacity(fg.rules.len());
        for (idx, rule) in fg.rules.iter().enumerate() {
            let Some(input_row) = panel.rows.get(idx) else {
                continue;
            };
            let col_opt = schema.column_by_name(&rule.column).cloned();
            let col_display = col_opt
                .as_ref()
                .map(|c| c.display_name.clone())
                .unwrap_or_else(|| rule.column.clone());
            let col_type = col_opt
                .as_ref()
                .map(|c| c.col_type)
                .unwrap_or(ColType::Text);
            let status = col_opt
                .as_ref()
                .map(|c| check_filter_rule_status(rule, c))
                .unwrap_or(FilterRuleStatus::InvalidFormat);

            // Column selector dropdown
            let all_cols = schema.columns.clone();
            let cur_col_name = rule.column.clone();
            let ws_col = ws_weak.clone();
            let col_btn = Button::new(("flt-col-btn", idx))
                .xsmall()
                .ghost()
                .label(col_display)
                .icon(IconName::ChevronDown)
                .dropdown_menu(move |mut menu, _window, _cx| {
                    for c in &all_cols {
                        let cn = c.name.clone();
                        let checked = cn == cur_col_name;
                        let ws_c = ws_col.clone();
                        menu = menu.item(
                            PopupMenuItem::new(c.display_name.clone())
                                .checked(checked)
                                .on_click(move |_, window, cx| {
                                    let _ = ws_c.update(cx, |ws, cx| {
                                        ws.update_filter_rule_column(idx, cn.clone(), window, cx);
                                    });
                                }),
                        );
                    }
                    menu
                });

            // Operator selector dropdown
            let allowed_ops = allowed_filter_ops(col_type);
            let cur_op = rule.op;
            let ws_op = ws_weak.clone();
            let op_btn = Button::new(("flt-op-btn", idx))
                .xsmall()
                .ghost()
                .label(locale.filter_op_label(cur_op))
                .icon(IconName::ChevronDown)
                .dropdown_menu(move |mut menu, _window, _cx| {
                    for &op in allowed_ops {
                        let checked = op == cur_op;
                        let ws_o = ws_op.clone();
                        menu = menu.item(
                            PopupMenuItem::new(locale.filter_op_label(op))
                                .checked(checked)
                                .on_click(move |_, window, cx| {
                                    let _ = ws_o.update(cx, |ws, cx| {
                                        ws.update_filter_rule_op(idx, op, window, cx);
                                    });
                                }),
                        );
                    }
                    menu
                });

            // Value editor control
            let value_control: Option<AnyElement> = if !rule.op.needs_value() {
                None
            } else if rule.op.is_between() && col_type == ColType::Date {
                let start_open = panel.open_date_picker == Some((idx, false));
                let end_open = panel.open_date_picker == Some((idx, true));

                let make_date_callbacks = |is_end: bool,
                                           input_ent: Entity<InputState>,
                                           dp_ent: Entity<DatePickerState>| {
                    let ws_sel = ws_weak.clone();
                    let ws_clr = ws_weak.clone();
                    let ws_open = ws_weak.clone();
                    let inp_sel = input_ent.clone();
                    let inp_clr = input_ent.clone();
                    let inp_open = input_ent;
                    let dp_open = dp_ent;
                    DatePickerCallbacks {
                        on_select: Rc::new(move |date, window, cx| {
                            let formatted = format_iso_date(date);
                            inp_sel.update(cx, |inp, cx| {
                                inp.set_value(&formatted, window, cx);
                            });
                            let _ = ws_sel.update(cx, |ws, cx| {
                                if is_end {
                                    ws.update_filter_rule_value_end(
                                        idx,
                                        Some(serde_json::Value::String(formatted.clone())),
                                        window,
                                        cx,
                                    );
                                } else {
                                    ws.update_filter_rule_value(
                                        idx,
                                        Some(serde_json::Value::String(formatted.clone())),
                                        window,
                                        cx,
                                    );
                                }
                                if let Some(p) = &mut ws.filter_panel {
                                    p.open_date_picker = None;
                                }
                                cx.notify();
                            });
                        }),
                        on_clear: Rc::new(move |window, cx| {
                            inp_clr.update(cx, |inp, cx| {
                                inp.set_value("", window, cx);
                            });
                            let _ = ws_clr.update(cx, |ws, cx| {
                                if is_end {
                                    ws.update_filter_rule_value_end(idx, None, window, cx);
                                } else {
                                    ws.update_filter_rule_value(idx, None, window, cx);
                                }
                                if let Some(p) = &mut ws.filter_panel {
                                    p.open_date_picker = None;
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
                                if let Some(p) = &mut ws.filter_panel {
                                    if open {
                                        p.open_date_picker = Some((idx, is_end));
                                    } else if p.open_date_picker == Some((idx, is_end)) {
                                        p.open_date_picker = None;
                                    }
                                }
                                cx.notify();
                            });
                        }),
                    }
                };

                let start_cb = make_date_callbacks(
                    false,
                    input_row.value_input.clone(),
                    input_row.date_picker_start.clone(),
                );
                let end_cb = make_date_callbacks(
                    true,
                    input_row.value_end_input.clone(),
                    input_row.date_picker_end.clone(),
                );

                Some(
                    h_flex()
                        .items_center()
                        .gap_1()
                        .child(
                            div()
                                .w(px(116.0))
                                .child(Input::new(&input_row.value_input).xsmall()),
                        )
                        .child(render_date_picker_popover(
                            ("flt-date-start-pop", idx),
                            ("flt-date-start-trig", idx),
                            input_row.date_picker_start.clone(),
                            start_open,
                            false,
                            Anchor::TopLeft,
                            None,
                            start_cb,
                            cx,
                        ))
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("~"),
                        )
                        .child(
                            div()
                                .w(px(116.0))
                                .child(Input::new(&input_row.value_end_input).xsmall()),
                        )
                        .child(render_date_picker_popover(
                            ("flt-date-end-pop", idx),
                            ("flt-date-end-trig", idx),
                            input_row.date_picker_end.clone(),
                            end_open,
                            false,
                            Anchor::TopLeft,
                            None,
                            end_cb,
                            cx,
                        ))
                        .into_any_element(),
                )
            } else if rule.op.is_between() {
                Some(
                    h_flex()
                        .items_center()
                        .gap_1()
                        .child(
                            div()
                                .w(px(120.0))
                                .child(Input::new(&input_row.value_input).xsmall()),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("~"),
                        )
                        .child(
                            div()
                                .w(px(120.0))
                                .child(Input::new(&input_row.value_end_input).xsmall()),
                        )
                        .into_any_element(),
                )
            } else if let Some(col) = &col_opt
                && matches!(
                    (col.col_type, rule.op),
                    (ColType::SingleSelect, FilterOp::Eq | FilterOp::Ne)
                        | (ColType::MultiSelect, FilterOp::Contains | FilterOp::Ne)
                )
                && !col.options.choices.is_empty()
            {
                let choices = col.options.choices.clone();
                let current_val = json_value_to_input_string(rule.value.as_ref());
                let label = if current_val.is_empty() {
                    locale.filter_select_option_placeholder().to_string()
                } else {
                    current_val.clone()
                };
                let ws_val = ws_weak.clone();
                Some(
                    Button::new(("flt-choice-btn", idx))
                        .xsmall()
                        .ghost()
                        .label(label)
                        .icon(IconName::ChevronDown)
                        .dropdown_menu(move |mut menu, _window, _cx| {
                            for ch in &choices {
                                let v = ch.value.clone();
                                let checked = v == current_val;
                                let ws_v = ws_val.clone();
                                menu = menu.item(
                                    PopupMenuItem::new(v.clone())
                                        .checked(checked)
                                        .on_click(move |_, window, cx| {
                                            let _ = ws_v.update(cx, |ws, cx| {
                                                ws.update_filter_rule_value(
                                                    idx,
                                                    Some(serde_json::Value::String(v.clone())),
                                                    window,
                                                    cx,
                                                );
                                            });
                                        }),
                                );
                            }
                            menu
                        })
                        .into_any_element(),
                )
            } else if col_type == ColType::Reference {
                let choices = ref_choices_by_col
                    .get(&rule.column)
                    .cloned()
                    .unwrap_or_default();
                let current_id = rule.value.as_ref().and_then(|v| {
                    v.as_i64()
                        .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
                });
                let label = current_id
                    .and_then(|id| {
                        choices
                            .iter()
                            .find(|(cid, _)| *cid == id)
                            .map(|(_, name)| name.clone())
                    })
                    .unwrap_or_else(|| locale.filter_select_ref_placeholder().to_string());
                let ws_val = ws_weak.clone();
                Some(
                    Button::new(("flt-ref-btn", idx))
                        .xsmall()
                        .ghost()
                        .label(label)
                        .icon(IconName::ChevronDown)
                        .dropdown_menu(move |mut menu, _window, _cx| {
                            for (rid, name) in &choices {
                                let rid = *rid;
                                let checked = current_id == Some(rid);
                                let ws_v = ws_val.clone();
                                menu = menu.item(
                                    PopupMenuItem::new(name.clone())
                                        .checked(checked)
                                        .on_click(move |_, window, cx| {
                                            let _ = ws_v.update(cx, |ws, cx| {
                                                ws.update_filter_rule_value(
                                                    idx,
                                                    Some(serde_json::Value::from(rid)),
                                                    window,
                                                    cx,
                                                );
                                            });
                                        }),
                                );
                            }
                            menu
                        })
                        .into_any_element(),
                )
            } else if col_type == ColType::Date {
                let is_open = panel.open_date_picker == Some((idx, false));
                let ws_sel = ws_weak.clone();
                let ws_clr = ws_weak.clone();
                let ws_open = ws_weak.clone();
                let inp_sel = input_row.value_input.clone();
                let inp_clr = input_row.value_input.clone();
                let inp_open = input_row.value_input.clone();
                let dp_open = input_row.date_picker_start.clone();

                let callbacks = DatePickerCallbacks {
                    on_select: Rc::new(move |date, window, cx| {
                        let formatted = format_iso_date(date);
                        inp_sel.update(cx, |inp, cx| {
                            inp.set_value(&formatted, window, cx);
                        });
                        let _ = ws_sel.update(cx, |ws, cx| {
                            ws.update_filter_rule_value(
                                idx,
                                Some(serde_json::Value::String(formatted.clone())),
                                window,
                                cx,
                            );
                            if let Some(p) = &mut ws.filter_panel {
                                p.open_date_picker = None;
                            }
                            cx.notify();
                        });
                    }),
                    on_clear: Rc::new(move |window, cx| {
                        inp_clr.update(cx, |inp, cx| {
                            inp.set_value("", window, cx);
                        });
                        let _ = ws_clr.update(cx, |ws, cx| {
                            ws.update_filter_rule_value(idx, None, window, cx);
                            if let Some(p) = &mut ws.filter_panel {
                                p.open_date_picker = None;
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
                            if let Some(p) = &mut ws.filter_panel {
                                if open {
                                    p.open_date_picker = Some((idx, false));
                                } else if p.open_date_picker == Some((idx, false)) {
                                    p.open_date_picker = None;
                                }
                            }
                            cx.notify();
                        });
                    }),
                };

                Some(
                    h_flex()
                        .items_center()
                        .gap_1()
                        .child(
                            div()
                                .w(px(150.0))
                                .child(Input::new(&input_row.value_input).xsmall()),
                        )
                        .child(render_date_picker_popover(
                            ("flt-date-single-pop", idx),
                            ("flt-date-single-trig", idx),
                            input_row.date_picker_start.clone(),
                            is_open,
                            false,
                            Anchor::TopLeft,
                            None,
                            callbacks,
                            cx,
                        ))
                        .into_any_element(),
                )
            } else {
                Some(
                    div()
                        .w(px(180.0))
                        .child(Input::new(&input_row.value_input).xsmall())
                        .into_any_element(),
                )
            };

            let status_hint = match status {
                FilterRuleStatus::Active => None,
                FilterRuleStatus::InvalidFormat => Some(
                    div()
                        .text_xs()
                        .text_color(theme::warning_color(is_dark))
                        .child(locale.filter_invalid_format_hint()),
                ),
                FilterRuleStatus::Incomplete => Some(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground.opacity(0.7))
                        .child(locale.filter_incomplete_hint()),
                ),
            };

            let ws_rm = ws_weak.clone();
            rule_rows.push(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_2()
                    .child(col_btn)
                    .child(op_btn)
                    .children(value_control)
                    .children(status_hint)
                    .child(div().flex_1())
                    .child(
                        Button::new(("flt-rm-btn", idx))
                            .xsmall()
                            .ghost()
                            .icon(IconName::Trash)
                            .on_click(move |_, window, cx| {
                                let _ = ws_rm.update(cx, |ws, cx| {
                                    ws.remove_filter_rule(idx, window, cx);
                                });
                            }),
                    )
                    .into_any_element(),
            );
        }

        let ws_and = ws_weak.clone();
        let ws_or = ws_weak.clone();
        let ws_add = ws_weak.clone();
        let ws_clear = ws_weak.clone();
        let ws_close = ws_weak.clone();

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
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            h_flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(theme.foreground)
                                        .child(locale.filter_panel_title()),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(locale.filter_match_prefix()),
                                )
                                .child(
                                    Button::new("flt-comb-and")
                                        .xsmall()
                                        .map(|b| {
                                            if combinator == FilterCombinator::And {
                                                b.primary()
                                            } else {
                                                b.ghost()
                                            }
                                        })
                                        .label(locale.filter_combinator_label(FilterCombinator::And))
                                        .on_click(move |_, window, cx| {
                                            let _ = ws_and.update(cx, |ws, cx| {
                                                ws.set_filter_combinator(
                                                    FilterCombinator::And,
                                                    window,
                                                    cx,
                                                );
                                            });
                                        }),
                                )
                                .child(
                                    Button::new("flt-comb-or")
                                        .xsmall()
                                        .map(|b| {
                                            if combinator == FilterCombinator::Or {
                                                b.primary()
                                            } else {
                                                b.ghost()
                                            }
                                        })
                                        .label(locale.filter_combinator_label(FilterCombinator::Or))
                                        .on_click(move |_, window, cx| {
                                            let _ = ws_or.update(cx, |ws, cx| {
                                                ws.set_filter_combinator(
                                                    FilterCombinator::Or,
                                                    window,
                                                    cx,
                                                );
                                            });
                                        }),
                                ),
                        )
                        .child(
                            h_flex()
                                .items_center()
                                .gap_1()
                                .child(
                                    Button::new("flt-add-rule")
                                        .xsmall()
                                        .ghost()
                                        .icon(IconName::Plus)
                                        .label(locale.filter_add_rule())
                                        .on_click(move |_, window, cx| {
                                            let _ = ws_add.update(cx, |ws, cx| {
                                                ws.add_filter_rule(None, window, cx);
                                            });
                                        }),
                                )
                                .when(!fg.rules.is_empty(), |el| {
                                    el.child(
                                        Button::new("flt-clear-all")
                                            .xsmall()
                                            .ghost()
                                            .label(locale.filter_clear_all())
                                            .on_click(move |_, window, cx| {
                                                let _ = ws_clear.update(cx, |ws, cx| {
                                                    ws.clear_all_filter_rules(window, cx);
                                                });
                                            }),
                                    )
                                })
                                .child(
                                    Button::new("flt-close")
                                        .xsmall()
                                        .ghost()
                                        .icon(IconName::Close)
                                        .on_click(move |_, _, cx| {
                                            let _ = ws_close.update(cx, |ws, cx| {
                                                ws.close_filter_panel(cx);
                                            });
                                        }),
                                ),
                        ),
                )
                .when(rule_rows.is_empty(), |el| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(locale.filter_empty_hint()),
                    )
                })
                .children(rule_rows)
                .into_any_element(),
        )
    }

    pub(super) fn render_group_by_panel(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.group_by_panel_open {
            return None;
        }
        let theme = cx.theme().clone();
        let locale = current_locale(cx);
        let ws_weak = cx.entity().downgrade();

        let (schema, effective_group_col_name): (TableSchema, Option<String>) = {
            let snap = &self.table_state.read(cx).delegate().snapshot;
            (
                snap.schema.clone(),
                snap.effective_group_by_column().map(|c| c.name.clone()),
            )
        };

        let single_select_cols: Vec<ColumnSchema> = schema
            .columns
            .iter()
            .filter(|c| c.col_type == ColType::SingleSelect)
            .cloned()
            .collect();

        let current_aggs: BTreeMap<String, GroupAggOp> = self
            .active_view()
            .and_then(|v| v.config.group_by.as_ref())
            .map(|g| g.aggregations.clone())
            .unwrap_or_default();

        let ws_clear = ws_weak.clone();
        let ws_close = ws_weak.clone();

        let mut col_buttons: Vec<AnyElement> = Vec::new();
        let ws_none = ws_weak.clone();
        col_buttons.push(
            Button::new("grp-col-none")
                .xsmall()
                .map(|b| {
                    if effective_group_col_name.is_none() {
                        b.primary()
                    } else {
                        b.ghost()
                    }
                })
                .label(locale.group_none())
                .on_click(move |_, window, cx| {
                    let _ = ws_none.update(cx, |ws, cx| {
                        ws.set_group_by_column(None, window, cx);
                    });
                })
                .into_any_element(),
        );
        for (i, col) in single_select_cols.iter().enumerate() {
            let cn = col.name.clone();
            let active = effective_group_col_name.as_deref() == Some(cn.as_str());
            let ws_c = ws_weak.clone();
            col_buttons.push(
                Button::new(("grp-col-pick", i))
                    .xsmall()
                    .map(|b| if active { b.primary() } else { b.ghost() })
                    .label(col.display_name.clone())
                    .on_click(move |_, window, cx| {
                        let _ = ws_c.update(cx, |ws, cx| {
                            ws.set_group_by_column(Some(cn.clone()), window, cx);
                        });
                    })
                    .into_any_element(),
            );
        }

        let agg_controls: Vec<AnyElement> = if effective_group_col_name.is_some() {
            schema
                .columns
                .iter()
                .enumerate()
                .map(|(i, col)| {
                    let col_name = col.name.clone();
                    let supports_math =
                        col.col_type.is_numeric() || col.is_formula || col.col_type == ColType::Formula;
                    let cur_op = current_aggs
                        .get(&col_name)
                        .copied()
                        .unwrap_or(GroupAggOp::None);
                    let ops: Vec<GroupAggOp> = if supports_math {
                        vec![
                            GroupAggOp::None,
                            GroupAggOp::CountNonEmpty,
                            GroupAggOp::Sum,
                            GroupAggOp::Avg,
                        ]
                    } else {
                        vec![GroupAggOp::None, GroupAggOp::CountNonEmpty]
                    };
                    let ws_agg = ws_weak.clone();
                    let btn_label = format!(
                        "{}: {}",
                        col.display_name,
                        locale.group_agg_label(cur_op)
                    );
                    Button::new(("grp-agg-btn", i))
                        .xsmall()
                        .map(|b| {
                            if cur_op != GroupAggOp::None {
                                b.primary()
                            } else {
                                b.ghost()
                            }
                        })
                        .label(btn_label)
                        .icon(IconName::ChevronDown)
                        .dropdown_menu(move |mut menu, _window, _cx| {
                            for &op in &ops {
                                let checked = op == cur_op;
                                let cn = col_name.clone();
                                let ws_a = ws_agg.clone();
                                menu = menu.item(
                                    PopupMenuItem::new(locale.group_agg_label(op))
                                        .checked(checked)
                                        .on_click(move |_, window, cx| {
                                            let _ = ws_a.update(cx, |ws, cx| {
                                                ws.set_group_aggregation(
                                                    cn.clone(),
                                                    op,
                                                    window,
                                                    cx,
                                                );
                                            });
                                        }),
                                );
                            }
                            menu
                        })
                        .into_any_element()
                })
                .collect()
        } else {
            Vec::new()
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
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .child(locale.group_panel_title()),
                        )
                        .child(
                            h_flex()
                                .items_center()
                                .gap_1()
                                .when(effective_group_col_name.is_some(), |el| {
                                    el.child(
                                        Button::new("grp-clear")
                                            .xsmall()
                                            .ghost()
                                            .label(locale.group_clear())
                                            .on_click(move |_, window, cx| {
                                                let _ = ws_clear.update(cx, |ws, cx| {
                                                    ws.set_group_by_column(None, window, cx);
                                                });
                                            }),
                                    )
                                })
                                .child(
                                    Button::new("grp-close")
                                        .xsmall()
                                        .ghost()
                                        .icon(IconName::Close)
                                        .on_click(move |_, _, cx| {
                                            let _ = ws_close.update(cx, |ws, cx| {
                                                ws.close_group_by_panel(cx);
                                            });
                                        }),
                                ),
                        ),
                )
                .when(single_select_cols.is_empty(), |el| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(locale.group_no_single_select_hint()),
                    )
                })
                .when(!single_select_cols.is_empty(), |el| {
                    el.child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .flex_wrap()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(locale.group_by_column_label()),
                            )
                            .children(col_buttons),
                    )
                    .when(!agg_controls.is_empty(), |el| {
                        el.child(
                            h_flex()
                                .w_full()
                                .items_center()
                                .flex_wrap()
                                .gap_2()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(locale.group_subtotals_label()),
                                )
                                .children(agg_controls),
                        )
                    })
                })
                .into_any_element(),
        )
    }

    pub(super) fn render_sort_panel(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.sort_panel_open {
            return None;
        }
        if self
            .active_view()
            .is_some_and(|v| v.view_type == teabloom_core::ViewType::Gantt)
        {
            return None;
        }

        let theme = cx.theme();
        let locale = current_locale(cx);
        let ws_weak = cx.entity().downgrade();
        let schema = self.table_state.read(cx).delegate().snapshot.schema.clone();
        let all_cols: Vec<(String, String)> = schema
            .columns
            .iter()
            .map(|c| (c.name.clone(), c.display_name.clone()))
            .collect();
        let sorts = self.active_sorts(cx);
        let total_sorts = sorts.len();
        let used_cols: HashSet<String> = sorts.iter().map(|s| s.column_name.clone()).collect();
        let can_add = total_sorts < teabloom_core::MAX_SORT_SPECS
            && all_cols.iter().any(|(n, _)| !used_cols.contains(n));

        let mut rule_rows: Vec<AnyElement> = Vec::with_capacity(total_sorts);
        for (idx, spec) in sorts.iter().enumerate() {
            let col_label = all_cols
                .iter()
                .find(|(n, _)| n == &spec.column_name)
                .map(|(_, d)| d.clone())
                .unwrap_or_else(|| spec.column_name.clone());

            let is_asc = spec.direction == teabloom_core::SortDirection::Ascending;
            let dir_icon = if is_asc {
                IconName::ArrowUp
            } else {
                IconName::ArrowDown
            };
            let dir_label = if is_asc {
                locale.sort_dir_asc()
            } else {
                locale.sort_dir_desc()
            };

            let cols_for_menu: Vec<(String, String)> = all_cols
                .iter()
                .filter(|(n, _)| n == &spec.column_name || !used_cols.contains(n))
                .cloned()
                .collect();
            let cur_col_name = spec.column_name.clone();
            let ws_col = ws_weak.clone();
            let ws_dir = ws_weak.clone();
            let ws_up = ws_weak.clone();
            let ws_down = ws_weak.clone();
            let ws_rm = ws_weak.clone();

            rule_rows.push(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .w(px(20.0))
                            .h(px(20.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(4.0))
                            .bg(theme.secondary)
                            .text_xs()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(theme.muted_foreground)
                            .child(format!("{}", idx + 1)),
                    )
                    .child(
                        Button::new(("sort-rule-col", idx))
                            .xsmall()
                            .outline()
                            .label(col_label)
                            .icon(IconName::ChevronDown)
                            .dropdown_menu(move |mut menu, _window, _cx| {
                                for (cn, cd) in &cols_for_menu {
                                    let is_cur = cn == &cur_col_name;
                                    let ws_pick = ws_col.clone();
                                    let cn_pick = cn.clone();
                                    menu = menu.item(
                                        PopupMenuItem::new(cd.clone())
                                            .checked(is_cur)
                                            .on_click(move |_, window, cx| {
                                                let _ = ws_pick.update(cx, |ws, cx| {
                                                    ws.update_sort_rule_column(
                                                        idx,
                                                        cn_pick.clone(),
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
                    .child(
                        Button::new(("sort-rule-dir", idx))
                            .xsmall()
                            .outline()
                            .icon(dir_icon)
                            .label(dir_label)
                            .on_click(move |_, window, cx| {
                                let _ = ws_dir.update(cx, |ws, cx| {
                                    ws.toggle_sort_rule_direction(idx, window, cx);
                                });
                            }),
                    )
                    .child(
                        Button::new(("sort-rule-up", idx))
                            .xsmall()
                            .ghost()
                            .icon(IconName::ArrowUp)
                            .disabled(idx == 0)
                            .on_click(move |_, window, cx| {
                                let _ = ws_up.update(cx, |ws, cx| {
                                    ws.move_sort_rule_up(idx, window, cx);
                                });
                            }),
                    )
                    .child(
                        Button::new(("sort-rule-down", idx))
                            .xsmall()
                            .ghost()
                            .icon(IconName::ArrowDown)
                            .disabled(idx + 1 >= total_sorts)
                            .on_click(move |_, window, cx| {
                                let _ = ws_down.update(cx, |ws, cx| {
                                    ws.move_sort_rule_down(idx, window, cx);
                                });
                            }),
                    )
                    .child(
                        Button::new(("sort-rule-rm", idx))
                            .xsmall()
                            .ghost()
                            .icon(IconName::Trash)
                            .on_click(move |_, window, cx| {
                                let _ = ws_rm.update(cx, |ws, cx| {
                                    ws.remove_sort_rule(idx, window, cx);
                                });
                            }),
                    )
                    .into_any_element(),
            );
        }

        let ws_add = ws_weak.clone();
        let ws_clear = ws_weak.clone();
        let ws_close = ws_weak.clone();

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
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .child(locale.sort_panel_title()),
                        )
                        .child(
                            h_flex()
                                .items_center()
                                .gap_1()
                                .when(total_sorts > 0, |el| {
                                    el.child(
                                        Button::new("sort-panel-clear")
                                            .xsmall()
                                            .ghost()
                                            .label(locale.sort_clear_all())
                                            .on_click(move |_, window, cx| {
                                                let _ = ws_clear.update(cx, |ws, cx| {
                                                    ws.clear_all_sorts(window, cx);
                                                });
                                            }),
                                    )
                                })
                                .child(
                                    Button::new("sort-panel-close")
                                        .xsmall()
                                        .ghost()
                                        .icon(IconName::Close)
                                        .on_click(move |_, _, cx| {
                                            let _ = ws_close.update(cx, |ws, cx| {
                                                ws.close_sort_panel(cx);
                                            });
                                        }),
                                ),
                        ),
                )
                .when(rule_rows.is_empty(), |el| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(locale.sort_empty_hint()),
                    )
                })
                .children(rule_rows)
                .child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .gap_2()
                        .child(
                            Button::new("sort-panel-add")
                                .xsmall()
                                .ghost()
                                .icon(IconName::Plus)
                                .label(locale.sort_add_rule())
                                .disabled(!can_add)
                                .on_click(move |_, window, cx| {
                                    let _ = ws_add.update(cx, |ws, cx| {
                                        ws.add_sort_rule(window, cx);
                                    });
                                }),
                        )
                        .when(total_sorts >= teabloom_core::MAX_SORT_SPECS, |el| {
                            el.child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(locale.sort_max_reached(teabloom_core::MAX_SORT_SPECS)),
                            )
                        }),
                )
                .into_any_element(),
        )
    }
}
