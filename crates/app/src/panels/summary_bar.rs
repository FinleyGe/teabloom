use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    dock::{BasePanel, BasePanelView, Panel, PanelEvent, panel_handle},
    h_flex,
    input::{Input, InputState},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px,
};
use teabloom_core::{CellValue, RowId};

use crate::delegate::format_formula_display;
use crate::formula_autocomplete::FormulaAutocompleteState;
use crate::i18n::{Locale, current_locale, format_usize};
use crate::theme;
use crate::widgets::{WidgetFactory, WidgetHostContext};

use super::PANEL_SUMMARY_BAR;

// ---------------------------------------------------------------------------
// 3. SummaryBarPanel — Table/Tree Metrics + Interactive QuickJS Formula Editor
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum FormulaFeedback {
    DryRunOk { samples: Vec<(RowId, String)> },
    Saved(String),
    Error(String),
}

pub struct SummaryBarPanel {
    host: WidgetHostContext,
    focus_handle: FocusHandle,
    col_name_input: Entity<InputState>,
    display_name_input: Entity<InputState>,
    unit_input: Entity<InputState>,
    expr_input: Entity<InputState>,
    expr_ac: Entity<FormulaAutocompleteState>,
    cached_locale: Locale,
    feedback: Option<FormulaFeedback>,
    _subscriptions: Vec<Subscription>,
}

impl SummaryBarPanel {
    pub fn new(host: WidgetHostContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let locale = current_locale(cx);
        let col_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(locale.formula_id_placeholder()));
        let display_name_input = cx
            .new(|cx| InputState::new(window, cx).placeholder(locale.formula_title_placeholder()));
        let unit_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(locale.formula_unit_placeholder()));
        let expr_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(locale.formula_expr_placeholder()));
        let weak_table = host.table_state.downgrade();
        let expr_ac = cx.new(|cx| {
            FormulaAutocompleteState::new(
                expr_input.clone(),
                teabloom_core::FormulaAutocompleteContext::Summary,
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

        let mut subscriptions = Vec::new();
        subscriptions.push(cx.observe(&host.table_state, |_, _, cx| {
            cx.notify();
        }));
        subscriptions.push(cx.subscribe(&host.selection, |_, _, _, cx| {
            cx.notify();
        }));
        if let Some(ws) = host.workspace.upgrade() {
            subscriptions.push(cx.observe(&ws, |_, _, cx| {
                cx.notify();
            }));
        }

        Self {
            host,
            focus_handle: cx.focus_handle(),
            col_name_input,
            display_name_input,
            unit_input,
            expr_input,
            expr_ac,
            cached_locale: locale,
            feedback: None,
            _subscriptions: subscriptions,
        }
    }

    fn sync_placeholders_if_needed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let locale = current_locale(cx);
        if self.cached_locale == locale {
            return;
        }
        self.cached_locale = locale;
        self.col_name_input.update(cx, |s, cx| {
            s.set_placeholder(locale.formula_id_placeholder(), window, cx);
        });
        self.display_name_input.update(cx, |s, cx| {
            s.set_placeholder(locale.formula_title_placeholder(), window, cx);
        });
        self.unit_input.update(cx, |s, cx| {
            s.set_placeholder(locale.formula_unit_placeholder(), window, cx);
        });
        self.expr_input.update(cx, |s, cx| {
            s.set_placeholder(locale.formula_expr_placeholder(), window, cx);
        });
    }

    fn load_formula_into_inputs(
        &mut self,
        name: String,
        display_name: String,
        unit: String,
        expr: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.col_name_input
            .update(cx, |s, cx| s.set_value(name, window, cx));
        self.display_name_input
            .update(cx, |s, cx| s.set_value(display_name, window, cx));
        self.unit_input
            .update(cx, |s, cx| s.set_value(unit, window, cx));
        self.expr_ac.update(cx, |ac, cx| ac.close(cx));
        self.expr_input
            .update(cx, |s, cx| s.set_value(expr, window, cx));
        self.feedback = None;
        cx.notify();
    }

    fn read_form(&self, cx: &App) -> (String, String, Option<String>, String) {
        let name = self.col_name_input.read(cx).value().trim().to_string();
        let display_name = self.display_name_input.read(cx).value().trim().to_string();
        let unit_raw = self.unit_input.read(cx).value().trim().to_string();
        let unit = if unit_raw.is_empty() {
            None
        } else {
            Some(unit_raw)
        };
        let expr = self.expr_input.read(cx).value().trim().to_string();
        (name, display_name, unit, expr)
    }

    fn on_dry_run(&mut self, cx: &mut Context<Self>) {
        let locale = current_locale(cx);
        let (name, display_name, unit, expr) = self.read_form(cx);
        if name.is_empty() || expr.is_empty() {
            self.feedback = Some(FormulaFeedback::Error(
                locale
                    .pick(
                        "Enter both Column ID and formula expression.",
                        "请填写列标识和公式表达式。",
                    )
                    .to_string(),
            ));
            cx.notify();
            return;
        }
        let disp = if display_name.is_empty() {
            name.clone()
        } else {
            display_name
        };

        let res = self.host.workspace.update(cx, |ws, cx| {
            ws.dry_run_formula(&name, &disp, &expr, unit.clone(), cx)
        });
        match res {
            Ok(Ok(samples)) => {
                let formatted = samples
                    .into_iter()
                    .map(|(rid, val)| {
                        let txt = match &val {
                            CellValue::Error(e) => format!("{} ({})", e.badge(), e.detail()),
                            _ => format_formula_display(&val, unit.as_deref()),
                        };
                        (rid, txt)
                    })
                    .collect();
                self.feedback = Some(FormulaFeedback::DryRunOk { samples: formatted });
            }
            Ok(Err(err)) => {
                self.feedback = Some(FormulaFeedback::Error(err.to_string()));
            }
            Err(_) => {
                self.feedback = Some(FormulaFeedback::Error(
                    locale
                        .pick("Workspace unavailable", "工作区不可用")
                        .to_string(),
                ));
            }
        }
        cx.notify();
    }

    fn on_save_formula(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let locale = current_locale(cx);
        let (name, display_name, unit, expr) = self.read_form(cx);
        if name.is_empty() || expr.is_empty() {
            self.feedback = Some(FormulaFeedback::Error(
                locale
                    .pick(
                        "Enter both Column ID and formula expression.",
                        "请填写列标识和公式表达式。",
                    )
                    .to_string(),
            ));
            cx.notify();
            return;
        }
        let disp = if display_name.is_empty() {
            name.clone()
        } else {
            display_name
        };

        let res = self.host.workspace.update(cx, |ws, cx| {
            ws.save_formula_column(name.clone(), disp, expr, unit, window, cx)
        });
        match res {
            Ok(Ok(())) => {
                self.feedback = Some(FormulaFeedback::Saved(locale.formula_saved_msg(&name)));
            }
            Ok(Err(err)) => {
                self.feedback = Some(FormulaFeedback::Error(err.to_string()));
            }
            Err(_) => {
                self.feedback = Some(FormulaFeedback::Error(
                    locale
                        .pick("Workspace unavailable", "工作区不可用")
                        .to_string(),
                ));
            }
        }
        cx.notify();
    }

    fn on_delete_formula(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let locale = current_locale(cx);
        let name = self.col_name_input.read(cx).value().trim().to_string();
        if name.is_empty() {
            return;
        }
        let res = self
            .host
            .workspace
            .update(cx, |ws, cx| ws.drop_column(name.clone(), window, cx));
        match res {
            Ok(Ok(())) => {
                self.load_formula_into_inputs(
                    String::new(),
                    String::new(),
                    String::new(),
                    String::new(),
                    window,
                    cx,
                );
                self.feedback = Some(FormulaFeedback::Saved(locale.formula_removed_msg(&name)));
            }
            Ok(Err(err)) => {
                self.feedback = Some(FormulaFeedback::Error(err.to_string()));
            }
            Err(_) => {
                self.feedback = Some(FormulaFeedback::Error(
                    locale
                        .pick("Workspace unavailable", "工作区不可用")
                        .to_string(),
                ));
            }
        }
        cx.notify();
    }
}

impl EventEmitter<PanelEvent> for SummaryBarPanel {}

impl Focusable for SummaryBarPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for SummaryBarPanel {
    fn panel_name(&self) -> &'static str {
        PANEL_SUMMARY_BAR
    }
}

impl Panel for SummaryBarPanel {
    fn title(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        current_locale(cx).panel_formulas_title()
    }

    fn tab_name(&self, cx: &App) -> Option<SharedString> {
        Some(current_locale(cx).panel_formulas_tab().into())
    }

    fn inner_padding(&self, _cx: &App) -> bool {
        false
    }
}

impl Render for SummaryBarPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_placeholders_if_needed(window, cx);
        let theme = cx.theme().clone();
        let is_dark = theme.is_dark();
        let locale = current_locale(cx);
        let is_read_only = self
            .host
            .workspace
            .upgrade()
            .map(|ws| ws.read(cx).is_read_only())
            .unwrap_or(false);

        // Compute lightweight summary statistics + list existing formula columns.
        let (total_rows, visible_rows, root_count, formula_cols, rollup_metrics) = {
            let table = self.host.table_state.read(cx);
            let snap = &table.delegate().snapshot;
            let total = snap.total_rows();
            let visible = if snap.is_grouped() {
                snap.matched_count()
            } else {
                snap.visible_count()
            };
            let roots = snap
                .tree
                .children_by_parent
                .get(&None)
                .cloned()
                .unwrap_or_default();
            let fcols: Vec<(String, String, String, String)> = snap
                .schema
                .columns
                .iter()
                .filter(|c| c.is_formula)
                .map(|c| {
                    (
                        c.name.clone(),
                        c.display_name.clone(),
                        c.options.unit.clone().unwrap_or_default(),
                        c.formula_expr.clone().unwrap_or_default(),
                    )
                })
                .collect();

            // Summarize up to 3 numeric/formula columns across top-level roots (or all visible rows).
            let mut metrics: Vec<(String, String)> = Vec::new();
            for col in &snap.schema.columns {
                if metrics.len() >= 3 {
                    break;
                }
                if !(col.is_formula || col.col_type.is_numeric()) {
                    continue;
                }
                let ids: Vec<RowId> =
                    if col.is_formula && snap.is_tree_view() && !roots.is_empty() {
                        roots.clone()
                    } else if snap.is_grouped() {
                        snap.matched_row_ids.clone()
                    } else {
                        snap.tree.visible_rows.iter().map(|v| v.row_id).collect()
                    };
                let mut sum = 0.0f64;
                let mut count = 0usize;
                let mut errors = 0usize;
                for rid in ids {
                    match snap.cell_value(rid, col) {
                        CellValue::Integer(i) => {
                            sum += *i as f64;
                            count += 1;
                        }
                        CellValue::Number(f) => {
                            sum += *f;
                            count += 1;
                        }
                        CellValue::Error(_) => {
                            errors += 1;
                        }
                        _ => {}
                    }
                }
                if errors > 0 {
                    metrics.push((
                        col.display_name.clone(),
                        format!("{errors} {}", locale.formula_err_suffix()),
                    ));
                } else if count > 0 {
                    let is_pct = col.options.unit.as_deref() == Some("%");
                    let val = if is_pct { sum / count as f64 } else { sum };
                    let num_cell = if (val.fract()).abs() < 1e-6 {
                        CellValue::Integer(val.round() as i64)
                    } else {
                        CellValue::Number((val * 100.0).round() / 100.0)
                    };
                    let label = if is_pct {
                        format!(
                            "{} {}",
                            locale.formula_avg_prefix(),
                            format_formula_display(&num_cell, col.options.unit.as_deref())
                        )
                    } else {
                        format_formula_display(&num_cell, col.options.unit.as_deref())
                    };
                    metrics.push((col.display_name.clone(), label));
                }
            }

            (total, visible, roots.len(), fcols, metrics)
        };

        let editing_col_name = self.col_name_input.read(cx).value().trim().to_string();
        let can_delete_formula = !editing_col_name.is_empty()
            && formula_cols
                .iter()
                .any(|(n, _, _, _)| n == &editing_col_name);

        let mut formula_pills = h_flex().flex_wrap().gap_1();
        for (idx, (name, disp, unit, expr)) in formula_cols.iter().enumerate() {
            let n = name.clone();
            let d = disp.clone();
            let u = unit.clone();
            let e = expr.clone();
            let is_selected = editing_col_name == *name;
            formula_pills = formula_pills.child(
                h_flex()
                    .id(("formula-chip", idx))
                    .items_center()
                    .gap(px(4.0))
                    .px_2()
                    .py(px(2.0))
                    .rounded(px(4.0))
                    .border_1()
                    .border_color(if is_selected {
                        theme.ring
                    } else {
                        theme.border
                    })
                    .bg(theme.secondary)
                    .text_color(theme.foreground)
                    .text_xs()
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.load_formula_into_inputs(
                            n.clone(),
                            d.clone(),
                            u.clone(),
                            e.clone(),
                            window,
                            cx,
                        );
                    }))
                    .child(
                        Icon::new(IconName::SquareFunction)
                            .size(px(11.0))
                            .text_color(theme::live_accent(is_dark)),
                    )
                    .child(name.clone()),
            );
        }
        formula_pills = formula_pills.child(
            h_flex()
                .id("formula-chip-new")
                .items_center()
                .gap(px(4.0))
                .px_2()
                .py(px(2.0))
                .rounded(px(4.0))
                .border_1()
                .border_color(theme.border)
                .text_xs()
                .text_color(theme.muted_foreground)
                .hover(|s| s.bg(theme.secondary).text_color(theme.foreground))
                .cursor_pointer()
                .on_click(cx.listener(|this, _, window, cx| {
                    this.load_formula_into_inputs(
                        String::new(),
                        String::new(),
                        String::new(),
                        String::new(),
                        window,
                        cx,
                    );
                }))
                .child(Icon::new(IconName::Plus).size(px(11.0)))
                .child(locale.btn_new()),
        );

        v_flex()
            .id("summary-bar-scroll")
            .track_focus(&self.focus_handle)
            .size_full()
            .overflow_y_scroll()
            .p_3()
            .gap_3()
            .bg(theme.background)
            .child(
                // Compact metric tiles
                h_flex()
                    .flex_wrap()
                    .gap_2()
                    .child(metric_tile(
                        locale.metric_visible_total(),
                        format!(
                            "{} / {}",
                            format_usize(visible_rows),
                            format_usize(total_rows)
                        ),
                        &theme,
                    ))
                    .child(metric_tile(
                        locale.metric_top_roots(),
                        format_usize(root_count),
                        &theme,
                    ))
                    .children(
                        rollup_metrics
                            .into_iter()
                            .map(|(k, v)| metric_tile(k, v, &theme)),
                    ),
            )
            .child(
                // QuickJS Formula Editor & Sandbox Tester
                v_flex()
                    .w_full()
                    .pt_2()
                    .gap_2()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .child(locale.formula_studio_heading()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child("row / children / parent / ref()"),
                            ),
                    )
                    .child(formula_pills)
                    .child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(locale.formula_col_id()),
                                    )
                                    .child(Input::new(&self.col_name_input).small()),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(locale.formula_title()),
                                    )
                                    .child(Input::new(&self.display_name_input).small()),
                            )
                            .child(
                                v_flex()
                                    .w(px(72.0))
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(locale.formula_unit()),
                                    )
                                    .child(Input::new(&self.unit_input).small()),
                            ),
                    )
                    .child(
                        v_flex()
                            .w_full()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(locale.formula_expr_label()),
                            )
                            .child(self.expr_ac.clone()),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .gap_2()
                            .child(
                                Button::new("btn-formula-dry-run")
                                    .small()
                                    .outline()
                                    .label(locale.btn_dry_run())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.on_dry_run(cx);
                                    })),
                            )
                            .child(
                                Button::new("btn-formula-save")
                                    .small()
                                    .primary()
                                    .label(locale.btn_save_formula())
                                    .disabled(is_read_only)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.on_save_formula(window, cx);
                                    })),
                            )
                            .when(can_delete_formula, |el| {
                                el.child(
                                    Button::new("btn-formula-delete")
                                        .small()
                                        .danger()
                                        .label(locale.btn_delete())
                                        .disabled(is_read_only)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.on_delete_formula(window, cx);
                                        })),
                                )
                            })
                            .when(is_read_only, |el| {
                                el.child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(locale.formula_ro_hint()),
                                )
                            }),
                    )
                    .when_some(self.feedback.clone(), |el, fb| {
                        el.child(render_formula_feedback(&fb, locale, &theme))
                    }),
            )
    }
}

fn metric_tile(
    label: impl Into<SharedString>,
    value: impl Into<SharedString>,
    theme: &gpui_kit::component::theme::Theme,
) -> impl IntoElement {
    v_flex()
        .px_3()
        .py_2()
        .rounded(px(6.0))
        .border_1()
        .border_color(theme.border)
        .bg(theme.muted)
        .min_w(px(96.0))
        .child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(label.into()),
        )
        .child(
            div()
                .text_sm()
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .child(value.into()),
        )
}

fn render_formula_feedback(
    feedback: &FormulaFeedback,
    locale: Locale,
    theme: &gpui_kit::component::theme::Theme,
) -> impl IntoElement {
    let is_dark = theme.is_dark();
    match feedback {
        FormulaFeedback::DryRunOk { samples } => {
            let accent = theme::live_accent(is_dark);
            v_flex()
                .w_full()
                .p_2()
                .gap_1()
                .rounded(px(6.0))
                .border_1()
                .border_color(accent.opacity(0.32))
                .bg(accent.opacity(0.08))
                .child(
                    div()
                        .text_xs()
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(accent)
                        .child(locale.formula_dry_run_ok()),
                )
                .children(samples.iter().map(|(rid, txt)| {
                    div()
                        .text_xs()
                        .text_color(theme.foreground)
                        .child(format!("#{rid} → {txt}"))
                }))
                .into_any_element()
        }
        FormulaFeedback::Saved(msg) => {
            let accent = theme::live_accent(is_dark);
            div()
                .w_full()
                .p_2()
                .rounded(px(6.0))
                .border_1()
                .border_color(accent.opacity(0.32))
                .bg(accent.opacity(0.08))
                .text_xs()
                .text_color(accent)
                .child(msg.clone())
                .into_any_element()
        }
        FormulaFeedback::Error(msg) => {
            let err_fg = theme::error_color(is_dark);
            div()
                .w_full()
                .p_2()
                .rounded(px(6.0))
                .border_1()
                .border_color(err_fg.opacity(0.35))
                .bg(err_fg.opacity(0.08))
                .text_xs()
                .text_color(err_fg)
                .child(msg.clone())
                .into_any_element()
        }
    }
}

pub struct SummaryBarWidgetFactory;

impl WidgetFactory for SummaryBarWidgetFactory {
    fn kind(&self) -> &'static str {
        PANEL_SUMMARY_BAR
    }

    fn create_panel(
        &self,
        _widget_id: String,
        _config: serde_json::Value,
        ctx: WidgetHostContext,
        window: &mut Window,
        cx: &mut App,
    ) -> Arc<dyn BasePanelView> {
        let panel = cx.new(|cx| SummaryBarPanel::new(ctx, window, cx));
        panel_handle(panel)
    }
}
