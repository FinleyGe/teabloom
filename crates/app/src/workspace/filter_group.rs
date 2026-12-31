use std::collections::{BTreeMap, HashMap, HashSet};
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
    ColType, ColumnSchema, EvaluateFilterFormulaRequest, EvaluateFilterFormulaResult,
    FilterCombinator, FilterFormulaErrorSample, FilterGroup, FilterOp, FilterRule,
    FilterRuleStatus, FormulaAutocompleteContext, FormulaClock, GroupAggOp, GroupByConfig, RowId,
    allowed_filter_ops, check_filter_rule_status, default_filter_op,
};

use crate::date_picker::{
    DatePickerCallbacks, DatePickerState, format_iso_date, parse_iso_date,
    render_date_picker_popover,
};
use crate::formula_autocomplete::FormulaAutocompleteState;
use crate::i18n::current_locale;
use crate::theme;

use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterFormulaErrorKind {
    Syntax,
    AllRowsErrored,
    LocalMessage,
}

/// Visual and diagnostic evaluation status for a view's `filter_formula`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum FilterFormulaEvalStatus {
    #[default]
    Idle,
    Evaluating,
    Applied {
        matched_count: usize,
        total_rows: usize,
        error_count: usize,
        first_error: Option<FilterFormulaErrorSample>,
    },
    Error {
        kind: FilterFormulaErrorKind,
        message: String,
        error_count: usize,
        first_error: Option<FilterFormulaErrorSample>,
    },
}

/// Action returned by [`FilterFormulaEvalTracker::apply_response`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilterFormulaApplyAction {
    /// Response belongs to an older sequence or a view/table that is no longer active; discard.
    IgnoredStale,
    /// Formula failed (syntax error, all-rows error, or transport/WASM error); keep the table's
    /// previous valid rows or full rows untouched so the grid is never blanked.
    PreserveExistingTable,
    /// Valid evaluation result; apply the matched row IDs to `TableSnapshot`.
    ApplyMatchedRows(HashSet<RowId>),
}

/// Pure `(table, view_id)` monotonic sequence tracker protecting async `evaluate_filter_formula`
/// calls from out-of-order overwrites across view switches, rapid Apply clicks, and Clear actions.
#[derive(Debug, Default)]
pub struct FilterFormulaEvalTracker {
    seq_by_key: HashMap<(String, i64), u64>,
    status_by_key: HashMap<(String, i64), FilterFormulaEvalStatus>,
    last_valid_matched_by_key: HashMap<(String, i64), HashSet<RowId>>,
}

impl FilterFormulaEvalTracker {
    pub fn next_seq(&mut self, table: &str, view_id: i64) -> u64 {
        let key = (table.to_string(), view_id);
        let next = self.seq_by_key.get(&key).copied().unwrap_or(0).wrapping_add(1);
        self.seq_by_key.insert(key.clone(), next);
        self.status_by_key
            .insert(key, FilterFormulaEvalStatus::Evaluating);
        next
    }

    /// Increment the sequence for `(table, view_id)` so any in-flight evaluation becomes stale,
    /// while preserving cached valid matches and status for when the user returns to this view.
    pub fn cancel_inflight(&mut self, table: &str, view_id: i64) -> u64 {
        let key = (table.to_string(), view_id);
        let next = self.seq_by_key.get(&key).copied().unwrap_or(0).wrapping_add(1);
        self.seq_by_key.insert(key.clone(), next);
        if matches!(
            self.status_by_key.get(&key),
            Some(FilterFormulaEvalStatus::Evaluating)
        ) {
            self.status_by_key.insert(key, FilterFormulaEvalStatus::Idle);
        }
        next
    }

    /// Clear the active formula filter and increment the sequence to discard any in-flight eval.
    pub fn cancel_and_clear(&mut self, table: &str, view_id: i64) -> u64 {
        let key = (table.to_string(), view_id);
        let next = self.seq_by_key.get(&key).copied().unwrap_or(0).wrapping_add(1);
        self.seq_by_key.insert(key.clone(), next);
        self.last_valid_matched_by_key.remove(&key);
        self.status_by_key.insert(key, FilterFormulaEvalStatus::Idle);
        next
    }

    /// Record a synchronous local error (e.g. local WASM unsupported or offline) without wiping
    /// `last_valid_matched_by_key` or blanking the grid.
    pub fn set_local_error(&mut self, table: &str, view_id: i64, message: String) -> u64 {
        let key = (table.to_string(), view_id);
        let next = self.seq_by_key.get(&key).copied().unwrap_or(0).wrapping_add(1);
        self.seq_by_key.insert(key.clone(), next);
        self.status_by_key.insert(
            key,
            FilterFormulaEvalStatus::Error {
                kind: FilterFormulaErrorKind::LocalMessage,
                message,
                error_count: 0,
                first_error: None,
            },
        );
        next
    }

    pub fn status(&self, table: &str, view_id: i64) -> &FilterFormulaEvalStatus {
        static IDLE: FilterFormulaEvalStatus = FilterFormulaEvalStatus::Idle;
        self.status_by_key
            .get(&(table.to_string(), view_id))
            .unwrap_or(&IDLE)
    }

    pub fn last_valid_matched(&self, table: &str, view_id: i64) -> Option<&HashSet<RowId>> {
        self.last_valid_matched_by_key
            .get(&(table.to_string(), view_id))
    }

    pub fn apply_response(
        &mut self,
        table: &str,
        view_id: i64,
        seq: u64,
        current_active: (&str, i64),
        outcome: std::result::Result<EvaluateFilterFormulaResult, String>,
    ) -> FilterFormulaApplyAction {
        let key = (table.to_string(), view_id);
        if self.seq_by_key.get(&key).copied() != Some(seq) {
            return FilterFormulaApplyAction::IgnoredStale;
        }
        if current_active.0 != table || current_active.1 != view_id {
            return FilterFormulaApplyAction::IgnoredStale;
        }

        match outcome {
            Err(err_msg) => {
                self.status_by_key.insert(
                    key,
                    FilterFormulaEvalStatus::Error {
                        kind: FilterFormulaErrorKind::LocalMessage,
                        message: err_msg,
                        error_count: 0,
                        first_error: None,
                    },
                );
                FilterFormulaApplyAction::PreserveExistingTable
            }
            Ok(res) if res.is_formula_error() => {
                let kind = if res.syntax_error.is_some() {
                    FilterFormulaErrorKind::Syntax
                } else {
                    FilterFormulaErrorKind::AllRowsErrored
                };
                let message = res.error_message().unwrap_or_default();
                self.status_by_key.insert(
                    key,
                    FilterFormulaEvalStatus::Error {
                        kind,
                        message,
                        error_count: res.error_count,
                        first_error: res.first_error,
                    },
                );
                FilterFormulaApplyAction::PreserveExistingTable
            }
            Ok(res) => {
                let matched_set: HashSet<RowId> = res.matched_row_ids.iter().copied().collect();
                let matched_count = res.matched_row_ids.len();
                self.last_valid_matched_by_key
                    .insert(key.clone(), matched_set.clone());
                self.status_by_key.insert(
                    key,
                    FilterFormulaEvalStatus::Applied {
                        matched_count,
                        total_rows: res.total_rows,
                        error_count: res.error_count,
                        first_error: res.first_error,
                    },
                );
                FilterFormulaApplyAction::ApplyMatchedRows(matched_set)
            }
        }
    }
}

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
    pub formula_input: Entity<InputState>,
    pub formula_ac: Entity<FormulaAutocompleteState>,
    _formula_subs: Vec<Subscription>,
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
        self.rebuild_filter_panel_inputs_with_draft(false, window, cx);
    }

    fn rebuild_filter_panel_inputs_with_draft(
        &mut self,
        preserve_formula_draft: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let locale = current_locale(cx);
        let existing_formula_draft = if preserve_formula_draft {
            self.filter_panel
                .as_ref()
                .filter(|p| p.table_name == self.active_table_name)
                .map(|p| p.formula_input.read(cx).value().to_string())
        } else {
            None
        };
        let formula_initial = existing_formula_draft.unwrap_or_else(|| {
            self.active_view()
                .and_then(|v| v.config.filter_formula.clone())
                .unwrap_or_default()
        });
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

        let formula_input = cx.new(|cx| {
            let mut st =
                InputState::new(window, cx).placeholder(locale.filter_formula_placeholder());
            if !formula_initial.is_empty() {
                st.set_value(&formula_initial, window, cx);
            }
            st
        });
        let weak_table = self.table_state.downgrade();
        let formula_ac = cx.new(|cx| {
            FormulaAutocompleteState::new(
                formula_input.clone(),
                FormulaAutocompleteContext::Unit,
                move |cx| {
                    weak_table
                        .upgrade()
                        .map(|t| t.read(cx).delegate().snapshot.schema.columns.clone())
                        .unwrap_or_default()
                },
                window,
                cx,
            )
        });
        let ac_for_sub = formula_ac.clone();
        let formula_sub = cx.subscribe_in(
            &formula_input,
            window,
            move |this, state, event, window, cx| match event {
                InputEvent::PressEnter {
                    secondary: true, ..
                } => {
                    let is_composing = state
                        .update(cx, |s, cx| s.marked_text_range(window, cx).is_some());
                    if is_composing {
                        return;
                    }
                    ac_for_sub.update(cx, |ac, cx| ac.close(cx));
                    this.apply_formula_filter_from_panel(window, cx);
                }
                InputEvent::Change => {
                    // Only re-render panel button enablement (Clear button); never auto-evaluate on keystroke.
                    cx.notify();
                }
                _ => {}
            },
        );

        self.filter_panel = Some(FilterPanelState {
            table_name: self.active_table_name.clone(),
            rows,
            open_date_picker: None,
            formula_input,
            formula_ac,
            _formula_subs: vec![formula_sub],
        });
    }

    pub fn apply_formula_filter_from_panel(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_view_unlocked(cx) {
            return;
        }
        let raw = match self.filter_panel.as_ref() {
            Some(panel) => panel.formula_input.read(cx).value().to_string(),
            None => return,
        };
        let trimmed = raw.trim().to_string();
        if trimmed.is_empty() {
            self.clear_formula_filter(window, cx);
            return;
        }
        if let Some(view) = self.active_view_mut() {
            view.config.filter_formula = Some(trimmed);
        }
        self.schedule_active_view_save(window, cx);
        self.evaluate_active_filter_formula(cx);
    }

    pub fn clear_formula_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_view_unlocked(cx) {
            return;
        }
        if let Some(panel) = self.filter_panel.as_ref() {
            panel.formula_ac.update(cx, |ac, cx| {
                ac.suppress_next_change();
                ac.close(cx);
            });
            panel.formula_input.update(cx, |inp, cx| {
                inp.set_value("", window, cx);
            });
        }
        let table_name = self.active_table_name.clone();
        let view_id = self.active_view().map(|v| v.id);
        if let Some(view) = self.active_view_mut() {
            view.config.filter_formula = None;
        }
        if let Some(vid) = view_id {
            self.filter_eval_tracker.cancel_and_clear(&table_name, vid);
        }
        self.table_state.update(cx, |table, cx| {
            table
                .delegate_mut()
                .snapshot
                .set_formula_matched_row_ids(None);
            table.refresh(cx);
        });
        self.selection.update(cx, |ch, cx| {
            ch.notify_data_updated(cx);
        });
        self.schedule_active_view_save(window, cx);
        cx.notify();
    }

    pub(super) fn maybe_reevaluate_active_filter_formula(&mut self, cx: &mut Context<Self>) {
        if self.active_table_name.is_empty() {
            return;
        }
        let has_formula = self
            .active_view()
            .and_then(|v| v.config.filter_formula.as_deref())
            .is_some_and(|s| !s.trim().is_empty());
        if has_formula {
            self.evaluate_active_filter_formula(cx);
        } else {
            let needs_clear = self
                .table_state
                .read(cx)
                .delegate()
                .snapshot
                .formula_matched_row_ids
                .is_some();
            if needs_clear {
                self.table_state.update(cx, |table, cx| {
                    table
                        .delegate_mut()
                        .snapshot
                        .set_formula_matched_row_ids(None);
                    table.refresh(cx);
                });
            }
        }
    }

    pub(super) fn evaluate_active_filter_formula(&mut self, cx: &mut Context<Self>) {
        let table_name = self.active_table_name.clone();
        if table_name.is_empty() {
            return;
        }
        let Some(view) = self.active_view().cloned() else {
            return;
        };
        let view_id = view.id;
        let expr = view
            .config
            .filter_formula
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        if expr.is_empty() {
            self.filter_eval_tracker
                .cancel_and_clear(&table_name, view_id);
            self.table_state.update(cx, |table, cx| {
                table
                    .delegate_mut()
                    .snapshot
                    .set_formula_matched_row_ids(None);
                table.refresh(cx);
            });
            cx.notify();
            return;
        }

        // On Web/WASM builds without a connected remote server, explicitly report unsupported
        // instead of ever falling back to browser `eval`.
        #[cfg(target_family = "wasm")]
        {
            let is_remote = matches!(
                self.db,
                DbBackend::Ready {
                    kind: BackendKind::Remote,
                    ..
                }
            );
            if !is_remote {
                let msg = current_locale(cx)
                    .filter_formula_wasm_unsupported()
                    .to_string();
                self.filter_eval_tracker
                    .set_local_error(&table_name, view_id, msg);
                cx.notify();
                return;
            }
        }

        let Some(core) = self.active_core() else {
            let msg = current_locale(cx)
                .filter_formula_offline_error()
                .to_string();
            self.filter_eval_tracker
                .set_local_error(&table_name, view_id, msg);
            cx.notify();
            return;
        };

        let seq = self.filter_eval_tracker.next_seq(&table_name, view_id);
        cx.notify();

        let target_table = table_name.clone();
        let req = EvaluateFilterFormulaRequest {
            formula: expr,
            local_date: Some(FormulaClock::now().local_date_string()),
        };
        let rx = self.tokio.spawn(async move {
            core.evaluate_filter_formula(&target_table, &req).await
        });

        cx.spawn(async move |weak, cx| {
            let res = rx.await;
            let _ = weak.update(cx, |this, cx| {
                let active_table = this.active_table_name.clone();
                let active_view_id = this.active_view().map(|v| v.id).unwrap_or(i64::MIN);
                let outcome = match res {
                    Ok(Ok(eval_res)) => Ok(eval_res),
                    Ok(Err(err)) => Err(err.to_string()),
                    Err(_) => Err("Filter formula evaluation task cancelled".to_string()),
                };
                match this.filter_eval_tracker.apply_response(
                    &table_name,
                    view_id,
                    seq,
                    (&active_table, active_view_id),
                    outcome,
                ) {
                    FilterFormulaApplyAction::IgnoredStale => {}
                    FilterFormulaApplyAction::PreserveExistingTable => {
                        cx.notify();
                    }
                    FilterFormulaApplyAction::ApplyMatchedRows(matched_set) => {
                        this.table_state.update(cx, |table, cx| {
                            table
                                .delegate_mut()
                                .snapshot
                                .set_formula_matched_row_ids(Some(matched_set));
                            table.refresh(cx);
                        });
                        this.selection.update(cx, |ch, cx| {
                            ch.notify_data_updated(cx);
                        });
                        cx.notify();
                    }
                }
            });
        })
        .detach();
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
        self.rebuild_filter_panel_inputs_with_draft(true, window, cx);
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
            self.rebuild_filter_panel_inputs_with_draft(true, window, cx);
        }
    }

    pub fn clear_all_filter_rules(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.apply_structured_filters_and_save(None, window, cx);
        if self.filter_panel.is_some() {
            self.rebuild_filter_panel_inputs_with_draft(true, window, cx);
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
            self.rebuild_filter_panel_inputs_with_draft(true, window, cx);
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
            self.rebuild_filter_panel_inputs_with_draft(true, window, cx);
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
                .child(self.render_formula_filter_section(panel, &theme, is_dark, cx))
                .into_any_element(),
        )
    }

    fn render_formula_filter_section(
        &self,
        panel: &FilterPanelState,
        theme: &gpui_kit::component::theme::Theme,
        is_dark: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let locale = current_locale(cx);
        let ws_weak = cx.entity().downgrade();
        let active_view_id = self.active_view().map(|v| v.id).unwrap_or(0);
        let saved_formula = self
            .active_view()
            .and_then(|v| v.config.filter_formula.as_deref())
            .map(str::trim)
            .unwrap_or("");
        let draft_value = panel.formula_input.read(cx).value().to_string();
        let status = self
            .filter_eval_tracker
            .status(&self.active_table_name, active_view_id)
            .clone();
        let is_evaluating = matches!(status, FilterFormulaEvalStatus::Evaluating);
        let is_error = matches!(status, FilterFormulaEvalStatus::Error { .. });
        let can_clear = !draft_value.trim().is_empty()
            || !saved_formula.is_empty()
            || !matches!(status, FilterFormulaEvalStatus::Idle);

        let ws_apply = ws_weak.clone();
        let ws_clear = ws_weak;

        let feedback_el: Option<AnyElement> = match &status {
            FilterFormulaEvalStatus::Idle => None,
            FilterFormulaEvalStatus::Evaluating => Some(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(locale.filter_formula_evaluating())
                    .into_any_element(),
            ),
            FilterFormulaEvalStatus::Applied {
                matched_count,
                total_rows,
                error_count,
                first_error,
            } => {
                let mut block = v_flex().w_full().gap_1().child(
                    div()
                        .text_xs()
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(theme::live_accent(is_dark))
                        .child(locale.filter_formula_matched_summary(*matched_count, *total_rows)),
                );
                if *error_count > 0 {
                    let warn_text = match first_error {
                        Some(sample) => locale.filter_formula_partial_error_warning(
                            *error_count,
                            sample.row_id,
                            &sample.message,
                        ),
                        None => locale.filter_formula_partial_error_warning_no_sample(*error_count),
                    };
                    let warn_color = theme::warning_color(is_dark);
                    block = block.child(
                        div()
                            .w_full()
                            .px_2()
                            .py_1()
                            .rounded(px(4.0))
                            .border_1()
                            .border_color(warn_color.opacity(0.45))
                            .bg(warn_color.opacity(0.10))
                            .text_xs()
                            .text_color(warn_color)
                            .child(warn_text),
                    );
                }
                Some(block.into_any_element())
            }
            FilterFormulaEvalStatus::Error {
                kind,
                message,
                error_count,
                first_error,
            } => {
                let err_text = match kind {
                    FilterFormulaErrorKind::Syntax => locale.filter_formula_syntax_error(message),
                    FilterFormulaErrorKind::AllRowsErrored => match first_error {
                        Some(sample) => locale.filter_formula_all_rows_errored(
                            *error_count,
                            sample.row_id,
                            &sample.message,
                        ),
                        None => locale.filter_formula_syntax_error(message),
                    },
                    FilterFormulaErrorKind::LocalMessage => message.clone(),
                };
                Some(
                    div()
                        .w_full()
                        .px_2()
                        .py_1()
                        .rounded(px(4.0))
                        .border_1()
                        .border_color(theme.danger.opacity(0.55))
                        .bg(theme.danger.opacity(0.10))
                        .text_xs()
                        .text_color(theme.danger)
                        .child(err_text)
                        .into_any_element(),
                )
            }
        };

        v_flex()
            .w_full()
            .pt_2()
            .mt_1()
            .gap_1p5()
            .border_t_1()
            .border_color(theme.border.opacity(0.75))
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
                                    .child(locale.filter_formula_section_title()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(locale.filter_formula_and_hint()),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(locale.filter_formula_shortcut_hint()),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .rounded(px(6.0))
                            .when(is_error, |el| {
                                el.border_1().border_color(theme.danger.opacity(0.75))
                            })
                            .child(panel.formula_ac.clone()),
                    )
                    .child(
                        Button::new("flt-formula-apply")
                            .xsmall()
                            .primary()
                            .disabled(is_evaluating)
                            .label(locale.filter_formula_apply())
                            .on_click(move |_, window, cx| {
                                let _ = ws_apply.update(cx, |ws, cx| {
                                    ws.apply_formula_filter_from_panel(window, cx);
                                });
                            }),
                    )
                    .when(can_clear, |el| {
                        el.child(
                            Button::new("flt-formula-clear")
                                .xsmall()
                                .ghost()
                                .label(locale.filter_formula_clear())
                                .on_click(move |_, window, cx| {
                                    let _ = ws_clear.update(cx, |ws, cx| {
                                        ws.clear_formula_filter(window, cx);
                                    });
                                }),
                        )
                    }),
            )
            .children(feedback_el)
            .into_any_element()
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

#[cfg(test)]
mod tests {
    use super::*;
    use teabloom_core::build_sample_todos_snapshot;

    fn ok_eval(matched: Vec<RowId>, total_rows: usize) -> EvaluateFilterFormulaResult {
        EvaluateFilterFormulaResult {
            matched_row_ids: matched,
            total_rows,
            syntax_error: None,
            all_rows_errored: false,
            error_count: 0,
            first_error: None,
        }
    }

    #[test]
    fn filter_eval_seq_discards_stale_responses_across_reapply_clear_and_view_switch() {
        let mut tracker = FilterFormulaEvalTracker::default();

        // 1. Rapid Apply clicks on (todos, view 1): seq 1 arrives after seq 2 -> discarded.
        let seq1 = tracker.next_seq("todos", 1);
        let seq2 = tracker.next_seq("todos", 1);
        assert!(seq2 > seq1);

        let stale = tracker.apply_response(
            "todos",
            1,
            seq1,
            ("todos", 1),
            Ok(ok_eval(vec![1], 5)),
        );
        assert_eq!(stale, FilterFormulaApplyAction::IgnoredStale);
        assert_eq!(
            tracker.status("todos", 1),
            &FilterFormulaEvalStatus::Evaluating
        );

        let fresh = tracker.apply_response(
            "todos",
            1,
            seq2,
            ("todos", 1),
            Ok(ok_eval(vec![2, 3], 5)),
        );
        assert_eq!(
            fresh,
            FilterFormulaApplyAction::ApplyMatchedRows(HashSet::from([2, 3]))
        );
        assert_eq!(
            tracker.status("todos", 1),
            &FilterFormulaEvalStatus::Applied {
                matched_count: 2,
                total_rows: 5,
                error_count: 0,
                first_error: None,
            }
        );

        // 2. View switch while seq 3 is in flight on view 1 -> cancelled & discarded.
        let seq3 = tracker.next_seq("todos", 1);
        let _cancelled = tracker.cancel_inflight("todos", 1);
        let switched = tracker.apply_response(
            "todos",
            1,
            seq3,
            ("todos", 2),
            Ok(ok_eval(vec![4], 5)),
        );
        assert_eq!(switched, FilterFormulaApplyAction::IgnoredStale);

        // Even if seq matches current_seq on view 1, arriving while view 2 is active is discarded.
        let seq4 = tracker.next_seq("todos", 1);
        let wrong_view = tracker.apply_response(
            "todos",
            1,
            seq4,
            ("todos", 2),
            Ok(ok_eval(vec![5], 5)),
        );
        assert_eq!(wrong_view, FilterFormulaApplyAction::IgnoredStale);

        // 3. Clear during in-flight eval discards late response and resets to Idle.
        let seq5 = tracker.next_seq("todos", 2);
        let clear_seq = tracker.cancel_and_clear("todos", 2);
        assert!(clear_seq > seq5);
        assert_eq!(tracker.status("todos", 2), &FilterFormulaEvalStatus::Idle);
        assert!(tracker.last_valid_matched("todos", 2).is_none());
        let after_clear = tracker.apply_response(
            "todos",
            2,
            seq5,
            ("todos", 2),
            Ok(ok_eval(vec![1], 5)),
        );
        assert_eq!(after_clear, FilterFormulaApplyAction::IgnoredStale);
    }

    #[test]
    fn filter_eval_errors_preserve_existing_table_and_recover_after_fix() {
        let mut snap = build_sample_todos_snapshot();
        let all_row_ids: Vec<RowId> = snap.rows.keys().copied().collect();
        let total = all_row_ids.len();
        assert!(total >= 2);
        let first_id = all_row_ids[0];
        let second_id = all_row_ids[1];

        let mut tracker = FilterFormulaEvalTracker::default();

        // 1. Syntax error on unfiltered table -> PreserveExistingTable, snapshot keeps all rows!
        let s1 = tracker.next_seq("todos", 1);
        let act1 = tracker.apply_response(
            "todos",
            1,
            s1,
            ("todos", 1),
            Ok(EvaluateFilterFormulaResult {
                matched_row_ids: Vec::new(),
                total_rows: total,
                syntax_error: Some("Unexpected token".into()),
                all_rows_errored: false,
                error_count: 0,
                first_error: None,
            }),
        );
        assert_eq!(act1, FilterFormulaApplyAction::PreserveExistingTable);
        assert!(snap.formula_matched_row_ids.is_none());
        assert_eq!(snap.visible_count(), total);
        assert!(matches!(
            tracker.status("todos", 1),
            FilterFormulaEvalStatus::Error {
                kind: FilterFormulaErrorKind::Syntax,
                ..
            }
        ));

        // 2. Valid formula applied -> filters to [first_id]
        let s2 = tracker.next_seq("todos", 1);
        let act2 = tracker.apply_response(
            "todos",
            1,
            s2,
            ("todos", 1),
            Ok(ok_eval(vec![first_id], total)),
        );
        let FilterFormulaApplyAction::ApplyMatchedRows(matched) = act2 else {
            panic!("expected ApplyMatchedRows");
        };
        snap.set_formula_matched_row_ids(Some(matched));
        assert_eq!(snap.matched_row_ids, vec![first_id]);

        // 3. All-rows runtime error after valid filter -> PreserveExistingTable, keeps [first_id] (NOT blanked!)
        let s3 = tracker.next_seq("todos", 1);
        let act3 = tracker.apply_response(
            "todos",
            1,
            s3,
            ("todos", 1),
            Ok(EvaluateFilterFormulaResult {
                matched_row_ids: Vec::new(),
                total_rows: total,
                syntax_error: None,
                all_rows_errored: true,
                error_count: total,
                first_error: Some(FilterFormulaErrorSample {
                    row_id: first_id,
                    message: "TypeError: cannot read property".into(),
                }),
            }),
        );
        assert_eq!(act3, FilterFormulaApplyAction::PreserveExistingTable);
        assert_eq!(snap.matched_row_ids, vec![first_id]);
        assert!(matches!(
            tracker.status("todos", 1),
            FilterFormulaEvalStatus::Error {
                kind: FilterFormulaErrorKind::AllRowsErrored,
                ..
            }
        ));

        // 4. Local error (e.g. non-native local WASM unsupported) -> keeps last valid rows, never blanks!
        let _s4 = tracker.set_local_error("todos", 1, "WASM unsupported".into());
        assert_eq!(snap.matched_row_ids, vec![first_id]);
        assert!(matches!(
            tracker.status("todos", 1),
            FilterFormulaEvalStatus::Error {
                kind: FilterFormulaErrorKind::LocalMessage,
                ..
            }
        ));

        // 5. Fixing formula clears error state and applies new matched rows [second_id]
        let s5 = tracker.next_seq("todos", 1);
        let act5 = tracker.apply_response(
            "todos",
            1,
            s5,
            ("todos", 1),
            Ok(EvaluateFilterFormulaResult {
                matched_row_ids: vec![second_id],
                total_rows: total,
                syntax_error: None,
                all_rows_errored: false,
                error_count: 1,
                first_error: Some(FilterFormulaErrorSample {
                    row_id: first_id,
                    message: "TypeError: null".into(),
                }),
            }),
        );
        let FilterFormulaApplyAction::ApplyMatchedRows(matched2) = act5 else {
            panic!("expected ApplyMatchedRows after fix");
        };
        snap.set_formula_matched_row_ids(Some(matched2));
        assert_eq!(snap.matched_row_ids, vec![second_id]);
        assert!(matches!(
            tracker.status("todos", 1),
            FilterFormulaEvalStatus::Applied {
                matched_count: 1,
                error_count: 1,
                ..
            }
        ));
    }
}
