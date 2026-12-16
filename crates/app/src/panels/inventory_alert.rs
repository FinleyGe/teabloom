use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    dock::{BasePanel, BasePanelView, Panel, PanelEvent, panel_handle},
    h_flex,
    input::{Input, InputEvent, InputState},
    menu::{DropdownMenu as _, PopupMenuItem},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px,
};
use teabloom_core::{
    AlertSeverity, InventoryAlertConfig, RowId, ThresholdMode, ThresholdOp,
    available_chart_value_columns, compute_inventory_alerts, format_compact_number,
};

use crate::i18n::current_locale;
use crate::theme;
use crate::widgets::{WidgetFactory, WidgetHostContext};

use super::PANEL_INVENTORY_ALERT;

pub struct InventoryAlertPanel {
    host: WidgetHostContext,
    focus_handle: FocusHandle,
    threshold_input: Entity<InputState>,
    synced_table: String,
    synced_threshold_str: String,
    suppress_input_sync: bool,
    _subscriptions: Vec<Subscription>,
}

impl InventoryAlertPanel {
    pub fn new(host: WidgetHostContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let threshold_input = cx.new(|cx| InputState::new(window, cx).placeholder("10"));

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
        subscriptions.push(cx.subscribe_in(
            &threshold_input,
            window,
            |this, state, event, window, cx| {
                if !matches!(event, InputEvent::Change) || this.suppress_input_sync {
                    return;
                }
                let raw = state.read(cx).value().trim().to_string();
                let Ok(val) = raw.parse::<f64>() else {
                    return;
                };
                if !val.is_finite() {
                    return;
                }
                this.synced_threshold_str = raw;
                let tname = this.active_table_name(cx);
                let mut cfg = this.current_config(&tname, cx);
                cfg.threshold_mode = Some(ThresholdMode::Fixed);
                cfg.fixed_threshold = val;
                this.persist_config(tname, cfg, window, cx);
            },
        ));

        Self {
            host,
            focus_handle: cx.focus_handle(),
            threshold_input,
            synced_table: String::new(),
            synced_threshold_str: String::new(),
            suppress_input_sync: false,
            _subscriptions: subscriptions,
        }
    }

    fn active_table_name(&self, cx: &App) -> String {
        self.host
            .table_state
            .read(cx)
            .delegate()
            .snapshot
            .schema
            .name
            .clone()
    }

    fn current_config(&self, table_name: &str, cx: &App) -> InventoryAlertConfig {
        self.host
            .workspace
            .upgrade()
            .map(|ws| ws.read(cx).widgets_config().inventory_alert_for(table_name))
            .unwrap_or_default()
    }

    fn persist_config(
        &self,
        table_name: String,
        cfg: InventoryAlertConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(ws) = self.host.workspace.upgrade() {
            ws.update(cx, |ws, cx| {
                ws.update_inventory_alert_config(table_name, cfg, window, cx);
            });
        }
        cx.notify();
    }

    fn sync_threshold_input_if_needed(
        &mut self,
        table_name: &str,
        fixed_threshold: f64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let formatted = format_compact_number(fixed_threshold);
        let table_changed = self.synced_table != table_name;
        let external_changed = !table_changed
            && self.synced_threshold_str != formatted
            && !self.threshold_input.focus_handle(cx).is_focused(window);
        if table_changed || external_changed {
            self.synced_table = table_name.to_string();
            self.synced_threshold_str = formatted.clone();
            self.suppress_input_sync = true;
            self.threshold_input
                .update(cx, |s, cx| s.set_value(formatted, window, cx));
            self.suppress_input_sync = false;
        }
    }

    fn jump_to_alert_row(
        &self,
        row_id: RowId,
        hidden_by_filter: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(ws) = self.host.workspace.upgrade() {
            ws.update(cx, |ws, cx| {
                ws.jump_to_row(row_id, hidden_by_filter, window, cx);
            });
        }
    }
}

impl EventEmitter<PanelEvent> for InventoryAlertPanel {}

impl Focusable for InventoryAlertPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for InventoryAlertPanel {
    fn panel_name(&self) -> &'static str {
        PANEL_INVENTORY_ALERT
    }
}

impl Panel for InventoryAlertPanel {
    fn title(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        current_locale(cx).panel_inventory_alert_title()
    }

    fn tab_name(&self, cx: &App) -> Option<SharedString> {
        Some(current_locale(cx).panel_inventory_alert_title().into())
    }

    fn inner_padding(&self, _cx: &App) -> bool {
        false
    }
}

impl Render for InventoryAlertPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let is_dark = theme.is_dark();
        let locale = current_locale(cx);

        let (table_name, tree_enabled, numeric_cols, config, summary) = {
            let table = self.host.table_state.read(cx);
            let snap = &table.delegate().snapshot;
            let tname = snap.schema.name.clone();
            let cfg = self.current_config(&tname, cx);
            let ncols: Vec<(String, String)> = available_chart_value_columns(&snap.schema)
                .into_iter()
                .map(|c| (c.name.clone(), c.display_name.clone()))
                .collect();
            let sum = compute_inventory_alerts(snap, &cfg);
            (tname, snap.schema.tree_enabled, ncols, cfg, sum)
        };

        self.sync_threshold_input_if_needed(&table_name, config.fixed_threshold, window, cx);

        let active_qty_col = summary
            .as_ref()
            .map(|s| s.qty_column.clone())
            .unwrap_or_default();
        let active_qty_label = summary
            .as_ref()
            .map(|s| s.qty_display_name.clone())
            .unwrap_or_else(|| "—".to_string());
        let active_mode = summary
            .as_ref()
            .map(|s| s.threshold_mode)
            .unwrap_or(ThresholdMode::Fixed);
        let active_threshold_col = summary
            .as_ref()
            .and_then(|s| s.threshold_column.clone())
            .unwrap_or_default();
        let active_threshold_label = summary
            .as_ref()
            .and_then(|s| s.threshold_display_name.clone())
            .unwrap_or_else(|| "—".to_string());
        let active_leaf_only = summary
            .as_ref()
            .map(|s| s.leaf_only)
            .unwrap_or(tree_enabled);
        let active_op = config.fixed_op;

        let threshold_candidates: Vec<(String, String)> = numeric_cols
            .iter()
            .filter(|(n, _)| n != &active_qty_col)
            .cloned()
            .collect();
        let has_threshold_candidates = !threshold_candidates.is_empty();

        let panel_entity = cx.entity().downgrade();

        // Quantity column selector
        let qty_btn = {
            let tname = table_name.clone();
            let cfg_base = config.clone();
            let ncols = numeric_cols.clone();
            let active_q = active_qty_col.clone();
            let panel = panel_entity.clone();
            Button::new("alert-qty-col-btn")
                .xsmall()
                .outline()
                .label(format!("{}: {}", locale.alert_qty_col(), active_qty_label))
                .icon(IconName::ChevronDown)
                .dropdown_menu(move |mut menu, _window, _cx| {
                    for (col_name, col_label) in &ncols {
                        let checked = *col_name == active_q;
                        let tname_c = tname.clone();
                        let mut next_cfg = cfg_base.clone();
                        next_cfg.qty_column = Some(col_name.clone());
                        let panel_c = panel.clone();
                        menu = menu.item(
                            PopupMenuItem::new(col_label.clone())
                                .checked(checked)
                                .on_click(move |_, window, cx| {
                                    if let Some(p) = panel_c.upgrade() {
                                        p.update(cx, |this, cx| {
                                            this.persist_config(
                                                tname_c.clone(),
                                                next_cfg.clone(),
                                                window,
                                                cx,
                                            );
                                        });
                                    }
                                }),
                        );
                    }
                    menu
                })
        };

        // Threshold column selector (in Column mode)
        let threshold_col_btn = if active_mode == ThresholdMode::Column && has_threshold_candidates {
            let tname = table_name.clone();
            let cfg_base = config.clone();
            let tcands = threshold_candidates.clone();
            let active_t = active_threshold_col.clone();
            let panel = panel_entity.clone();
            Some(
                Button::new("alert-threshold-col-btn")
                    .xsmall()
                    .outline()
                    .label(format!("≤ {}", active_threshold_label))
                    .icon(IconName::ChevronDown)
                    .dropdown_menu(move |mut menu, _window, _cx| {
                        for (col_name, col_label) in &tcands {
                            let checked = *col_name == active_t;
                            let tname_c = tname.clone();
                            let mut next_cfg = cfg_base.clone();
                            next_cfg.threshold_mode = Some(ThresholdMode::Column);
                            next_cfg.threshold_column = Some(col_name.clone());
                            let panel_c = panel.clone();
                            menu = menu.item(
                                PopupMenuItem::new(col_label.clone())
                                    .checked(checked)
                                    .on_click(move |_, window, cx| {
                                        if let Some(p) = panel_c.upgrade() {
                                            p.update(cx, |this, cx| {
                                                this.persist_config(
                                                    tname_c.clone(),
                                                    next_cfg.clone(),
                                                    window,
                                                    cx,
                                                );
                                            });
                                        }
                                    }),
                            );
                        }
                        menu
                    }),
            )
        } else {
            None
        };

        let red = theme::error_color(is_dark);
        let amber = theme::warning_color(is_dark);
        let green = theme::live_accent(is_dark);

        v_flex()
            .id("inventory-alert-panel-root")
            .size_full()
            .bg(theme.background)
            .overflow_hidden()
            // Top summary + config bar
            .child(
                v_flex()
                    .w_full()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .border_b_1()
                    .border_color(theme.border)
                    // Status pill counts
                    .when_some(summary.as_ref(), |el, sum| {
                        el.child(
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
                                            h_flex()
                                                .items_center()
                                                .gap_1()
                                                .px_2()
                                                .py(px(2.0))
                                                .rounded(px(999.0))
                                                .bg(red.opacity(0.12))
                                                .border_1()
                                                .border_color(red.opacity(0.30))
                                                .child(
                                                    div()
                                                        .w(px(6.0))
                                                        .h(px(6.0))
                                                        .rounded_full()
                                                        .bg(red),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                        .text_color(red)
                                                        .child(format!(
                                                            "{} {}",
                                                            locale.alert_out_of_stock(),
                                                            sum.out_of_stock_count
                                                        )),
                                                ),
                                        )
                                        .child(
                                            h_flex()
                                                .items_center()
                                                .gap_1()
                                                .px_2()
                                                .py(px(2.0))
                                                .rounded(px(999.0))
                                                .bg(amber.opacity(0.12))
                                                .border_1()
                                                .border_color(amber.opacity(0.30))
                                                .child(
                                                    div()
                                                        .w(px(6.0))
                                                        .h(px(6.0))
                                                        .rounded_full()
                                                        .bg(amber),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                        .text_color(amber)
                                                        .child(format!(
                                                            "{} {}",
                                                            locale.alert_low_stock(),
                                                            sum.low_stock_count
                                                        )),
                                                ),
                                        ),
                                )
                                .when(tree_enabled, |el| {
                                    let tname = table_name.clone();
                                    let mut next_cfg = config.clone();
                                    next_cfg.leaf_only = Some(!active_leaf_only);
                                    el.child(
                                        Button::new("alert-leaf-only-toggle")
                                            .xsmall()
                                            .compact()
                                            .ghost()
                                            .selected(active_leaf_only)
                                            .toggled(active_leaf_only)
                                            .icon(IconName::Leaf)
                                            .label(locale.alert_leaf_only())
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.persist_config(
                                                    tname.clone(),
                                                    next_cfg.clone(),
                                                    window,
                                                    cx,
                                                );
                                            })),
                                    )
                                }),
                        )
                    })
                    // Column & threshold controls
                    .when(!numeric_cols.is_empty(), |el| {
                        let tname_col = table_name.clone();
                        let mut cfg_col_mode = config.clone();
                        cfg_col_mode.threshold_mode = Some(ThresholdMode::Column);

                        let tname_fix = table_name.clone();
                        let mut cfg_fix_mode = config.clone();
                        cfg_fix_mode.threshold_mode = Some(ThresholdMode::Fixed);

                        let tname_op = table_name.clone();
                        let mut cfg_toggle_op = config.clone();
                        cfg_toggle_op.threshold_mode = Some(ThresholdMode::Fixed);
                        cfg_toggle_op.fixed_op = match active_op {
                            ThresholdOp::Lte => ThresholdOp::Lt,
                            ThresholdOp::Lt => ThresholdOp::Lte,
                        };

                        el.child(
                            h_flex()
                                .w_full()
                                .items_center()
                                .flex_wrap()
                                .gap_1p5()
                                .child(qty_btn)
                                .when(has_threshold_candidates, |el| {
                                    el.child(
                                        h_flex()
                                            .items_center()
                                            .gap(px(2.0))
                                            .p(px(2.0))
                                            .rounded(px(6.0))
                                            .bg(theme.muted)
                                            .child(
                                                Button::new("alert-mode-col")
                                                    .xsmall()
                                                    .compact()
                                                    .ghost()
                                                    .selected(active_mode == ThresholdMode::Column)
                                                    .toggled(active_mode == ThresholdMode::Column)
                                                    .label(locale.alert_threshold_mode_column())
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.persist_config(
                                                                tname_col.clone(),
                                                                cfg_col_mode.clone(),
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                            )
                                            .child(
                                                Button::new("alert-mode-fixed")
                                                    .xsmall()
                                                    .compact()
                                                    .ghost()
                                                    .selected(active_mode == ThresholdMode::Fixed)
                                                    .toggled(active_mode == ThresholdMode::Fixed)
                                                    .label(locale.alert_threshold_mode_fixed())
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.persist_config(
                                                                tname_fix.clone(),
                                                                cfg_fix_mode.clone(),
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                            ),
                                    )
                                })
                                .when_some(threshold_col_btn, |el, btn| el.child(btn))
                                .when(active_mode == ThresholdMode::Fixed, |el| {
                                    el.child(
                                        Button::new("alert-fixed-op-btn")
                                            .xsmall()
                                            .outline()
                                            .compact()
                                            .label(match active_op {
                                                ThresholdOp::Lte => "≤",
                                                ThresholdOp::Lt => "<",
                                            })
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.persist_config(
                                                    tname_op.clone(),
                                                    cfg_toggle_op.clone(),
                                                    window,
                                                    cx,
                                                );
                                            })),
                                    )
                                    .child(
                                        div()
                                            .w(px(64.0))
                                            .child(Input::new(&self.threshold_input).xsmall()),
                                    )
                                }),
                        )
                    }),
            )
            // Gentle hint banner when alert items are hidden by current view filter
            .when_some(
                summary.as_ref().filter(|s| s.hidden_count > 0),
                |el, sum| {
                    el.child(
                        div()
                            .w_full()
                            .px_3()
                            .py_1p5()
                            .bg(amber.opacity(0.08))
                            .border_b_1()
                            .border_color(amber.opacity(0.22))
                            .text_xs()
                            .text_color(amber)
                            .child(locale.alert_hidden_summary(sum.hidden_count)),
                    )
                },
            )
            // Alert items list
            .child(
                v_flex()
                    .id("inventory-alert-scroll-body")
                    .flex_1()
                    .w_full()
                    .overflow_y_scroll()
                    .p_2()
                    .gap_1p5()
                    .child(match summary {
                        None => div()
                            .w_full()
                            .py_8()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap_2()
                            .child(
                                Icon::new(IconName::TriangleAlert)
                                    .size(px(22.0))
                                    .text_color(theme.muted_foreground.opacity(0.6)),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(locale.alert_no_numeric_col()),
                            )
                            .into_any_element(),
                        Some(sum) if sum.items.is_empty() => div()
                            .w_full()
                            .py_8()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap_1p5()
                            .child(
                                Icon::new(IconName::Check)
                                    .size(px(22.0))
                                    .text_color(green),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(theme.foreground)
                                    .child(locale.alert_healthy_title()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(locale.alert_healthy_hint(sum.scanned_rows)),
                            )
                            .into_any_element(),
                        Some(sum) => v_flex()
                            .w_full()
                            .gap_1p5()
                            .children(sum.items.into_iter().map(|item| {
                                let is_oos = item.severity == AlertSeverity::OutOfStock;
                                let sev_color = if is_oos { red } else { amber };
                                let sev_label = if is_oos {
                                    locale.alert_out_of_stock()
                                } else {
                                    locale.alert_low_stock()
                                };
                                let rid = item.row_id;
                                let hidden = item.hidden_by_filter;
                                let qty_str = format_compact_number(item.qty);
                                let thr_str = format_compact_number(item.threshold);

                                h_flex()
                                    .id(("alert-item", rid as usize))
                                    .w_full()
                                    .px_2p5()
                                    .py_2()
                                    .gap_2()
                                    .items_center()
                                    .justify_between()
                                    .rounded(px(6.0))
                                    .border_1()
                                    .border_color(sev_color.opacity(0.28))
                                    .bg(sev_color.opacity(0.06))
                                    .hover(|s| s.bg(sev_color.opacity(0.13)))
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.jump_to_alert_row(rid, hidden, window, cx);
                                    }))
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .gap(px(2.0))
                                            .child(
                                                h_flex()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .min_w_0()
                                                    .child(
                                                        div()
                                                            .w(px(7.0))
                                                            .h(px(7.0))
                                                            .rounded_full()
                                                            .flex_shrink_0()
                                                            .bg(sev_color),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .font_weight(
                                                                gpui_kit::FontWeight::MEDIUM,
                                                            )
                                                            .text_color(theme.foreground)
                                                            .truncate()
                                                            .child(item.title),
                                                    ),
                                            )
                                            .child(
                                                h_flex()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .flex_wrap()
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .font_weight(
                                                                gpui_kit::FontWeight::MEDIUM,
                                                            )
                                                            .text_color(sev_color)
                                                            .child(sev_label),
                                                    )
                                                    .when_some(item.sku, |el, sku| {
                                                        el.child(
                                                            div()
                                                                .text_xs()
                                                                .font_family(
                                                                    theme.mono_font_family.clone(),
                                                                )
                                                                .text_color(theme.muted_foreground)
                                                                .child(sku),
                                                        )
                                                    })
                                                    .when(hidden, |el| {
                                                        el.child(
                                                            div()
                                                                .px_1()
                                                                .rounded(px(4.0))
                                                                .bg(theme.muted)
                                                                .text_xs()
                                                                .text_color(theme.muted_foreground)
                                                                .child(
                                                                    locale
                                                                        .alert_hidden_by_filter_badge(
                                                                        ),
                                                                ),
                                                        )
                                                    }),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .gap_1p5()
                                            .flex_shrink_0()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .text_color(sev_color)
                                                    .child(format!("{qty_str} / {thr_str}")),
                                            )
                                            .child(
                                                Icon::new(IconName::ArrowUpRight)
                                                    .size(px(12.0))
                                                    .text_color(theme.muted_foreground),
                                            ),
                                    )
                            }))
                            .into_any_element(),
                    }),
            )
    }
}

pub struct InventoryAlertWidgetFactory;

impl WidgetFactory for InventoryAlertWidgetFactory {
    fn kind(&self) -> &'static str {
        PANEL_INVENTORY_ALERT
    }

    fn create_panel(
        &self,
        _widget_id: String,
        _config: serde_json::Value,
        ctx: WidgetHostContext,
        window: &mut Window,
        cx: &mut App,
    ) -> Arc<dyn BasePanelView> {
        let panel = cx.new(|cx| InventoryAlertPanel::new(ctx, window, cx));
        panel_handle(panel)
    }
}
