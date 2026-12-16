use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    dock::{BasePanel, BasePanelView, Panel, PanelEvent, panel_handle},
    h_flex,
    menu::{DropdownMenu as _, PopupMenuItem},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, EventEmitter, FocusHandle, Focusable, Hsla,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px, relative,
};
use teabloom_core::{
    ChartBar, ChartMetric, ChartOrientation, ChartWidgetConfig, available_chart_group_columns,
    available_chart_value_columns, compute_chart_aggregation, format_compact_number,
};

use crate::i18n::current_locale;
use crate::theme;
use crate::widgets::{WidgetFactory, WidgetHostContext};

use super::PANEL_CHART_WIDGET;

pub struct ChartWidgetPanel {
    host: WidgetHostContext,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl ChartWidgetPanel {
    pub fn new(host: WidgetHostContext, cx: &mut Context<Self>) -> Self {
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
            _subscriptions: subscriptions,
        }
    }

    fn current_config(&self, table_name: &str, cx: &App) -> ChartWidgetConfig {
        self.host
            .workspace
            .upgrade()
            .map(|ws| ws.read(cx).widgets_config().chart_for(table_name))
            .unwrap_or_default()
    }

    fn persist_config(
        &self,
        table_name: String,
        cfg: ChartWidgetConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(ws) = self.host.workspace.upgrade() {
            ws.update(cx, |ws, cx| {
                ws.update_chart_config(table_name, cfg, window, cx);
            });
        }
        cx.notify();
    }
}

impl EventEmitter<PanelEvent> for ChartWidgetPanel {}

impl Focusable for ChartWidgetPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for ChartWidgetPanel {
    fn panel_name(&self) -> &'static str {
        PANEL_CHART_WIDGET
    }
}

impl Panel for ChartWidgetPanel {
    fn title(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        current_locale(cx).panel_chart_title()
    }

    fn tab_name(&self, cx: &App) -> Option<SharedString> {
        Some(current_locale(cx).panel_chart_title().into())
    }

    fn inner_padding(&self, _cx: &App) -> bool {
        false
    }
}

fn bar_fill_color(bar: &ChartBar, index: usize, is_dark: bool) -> Hsla {
    let fallback = if is_dark {
        theme::TEA_MOSS_DARK
    } else {
        theme::TEA_MOSS_LIGHT
    };
    if bar.is_other {
        return theme::resolve_style_text("slate", is_dark).unwrap_or(fallback);
    }
    if let Some(opt) = &bar.option {
        let (dot, _, _) = theme::resolve_option_colors(Some(opt), is_dark);
        return dot;
    }
    const FALLBACK_PALETTE: &[&str] = &[
        "teal", "blue", "purple", "amber", "green", "pink", "red", "slate",
    ];
    let preset = FALLBACK_PALETTE[index % FALLBACK_PALETTE.len()];
    theme::resolve_style_text(preset, is_dark).unwrap_or(fallback)
}

fn format_bar_value(value: f64, unit: Option<&str>) -> String {
    let base = format_compact_number(value);
    match unit {
        Some("$") => format!("${base}"),
        Some("%") => format!("{base}%"),
        Some(u) if !u.is_empty() => format!("{base} {u}"),
        _ => base,
    }
}

impl Render for ChartWidgetPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let is_dark = theme.is_dark();
        let locale = current_locale(cx);

        let (table_name, group_cols, value_cols, config, agg) = {
            let table = self.host.table_state.read(cx);
            let snap = &table.delegate().snapshot;
            let tname = snap.schema.name.clone();
            let cfg = self.current_config(&tname, cx);
            let gcols: Vec<(String, String)> = available_chart_group_columns(&snap.schema)
                .into_iter()
                .map(|c| (c.name.clone(), c.display_name.clone()))
                .collect();
            let vcols: Vec<(String, String)> = available_chart_value_columns(&snap.schema)
                .into_iter()
                .map(|c| (c.name.clone(), c.display_name.clone()))
                .collect();
            let agg = compute_chart_aggregation(
                snap,
                &cfg,
                locale.chart_uncategorized(),
                locale.chart_other(),
            );
            (tname, gcols, vcols, cfg, agg)
        };

        let active_group_col = agg
            .as_ref()
            .map(|a| a.group_column.clone())
            .or_else(|| config.group_column.clone())
            .unwrap_or_default();
        let active_group_label = agg
            .as_ref()
            .map(|a| a.group_display_name.clone())
            .unwrap_or_else(|| "—".to_string());

        let active_metric = agg.as_ref().map(|a| a.metric).unwrap_or(config.metric);
        let active_value_col = agg
            .as_ref()
            .and_then(|a| a.value_column.clone())
            .or_else(|| config.value_column.clone())
            .unwrap_or_default();
        let active_value_label = agg
            .as_ref()
            .and_then(|a| a.value_display_name.clone())
            .unwrap_or_else(|| "—".to_string());
        let orientation = config.orientation;
        let has_value_cols = !value_cols.is_empty();

        let panel_entity = cx.entity().downgrade();

        // Group column selector dropdown
        let group_btn = {
            let tname = table_name.clone();
            let cfg_base = config.clone();
            let gcols = group_cols.clone();
            let active_g = active_group_col.clone();
            let panel = panel_entity.clone();
            Button::new("chart-group-col-btn")
                .xsmall()
                .outline()
                .label(format!("{}: {}", locale.chart_group_by(), active_group_label))
                .icon(IconName::ChevronDown)
                .dropdown_menu(move |mut menu, _window, _cx| {
                    for (col_name, col_label) in &gcols {
                        let checked = *col_name == active_g;
                        let tname_c = tname.clone();
                        let mut next_cfg = cfg_base.clone();
                        next_cfg.group_column = Some(col_name.clone());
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

        // Value column selector dropdown (shown when Sum or Avg)
        let value_btn = if matches!(active_metric, ChartMetric::Sum | ChartMetric::Avg) && has_value_cols {
            let tname = table_name.clone();
            let cfg_base = config.clone();
            let vcols = value_cols.clone();
            let active_v = active_value_col.clone();
            let panel = panel_entity.clone();
            Some(
                Button::new("chart-value-col-btn")
                    .xsmall()
                    .outline()
                    .label(format!("{}: {}", locale.chart_value_col(), active_value_label))
                    .icon(IconName::ChevronDown)
                    .dropdown_menu(move |mut menu, _window, _cx| {
                        for (col_name, col_label) in &vcols {
                            let checked = *col_name == active_v;
                            let tname_c = tname.clone();
                            let mut next_cfg = cfg_base.clone();
                            next_cfg.value_column = Some(col_name.clone());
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

        // Metric toggle buttons (Count / Sum / Avg)
        let make_metric_btn = |id: &'static str, metric: ChartMetric, label: &'static str, disabled: bool| {
            let selected = active_metric == metric;
            let tname = table_name.clone();
            let mut next_cfg = config.clone();
            next_cfg.metric = metric;
            let btn = Button::new(id)
                .xsmall()
                .compact()
                .ghost()
                .selected(selected)
                .toggled(selected)
                .label(label);
            if disabled {
                btn
            } else {
                btn.on_click(cx.listener(move |this, _, window, cx| {
                    this.persist_config(tname.clone(), next_cfg.clone(), window, cx);
                }))
            }
        };

        // Orientation toggle buttons (Horizontal / Vertical)
        let horiz_btn = {
            let selected = orientation == ChartOrientation::Horizontal;
            let tname = table_name.clone();
            let mut next_cfg = config.clone();
            next_cfg.orientation = ChartOrientation::Horizontal;
            Button::new("chart-orient-horiz")
                .xsmall()
                .compact()
                .ghost()
                .selected(selected)
                .toggled(selected)
                .icon(IconName::ChartBar)
                .tooltip(locale.chart_orientation_horizontal())
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.persist_config(tname.clone(), next_cfg.clone(), window, cx);
                }))
        };
        let vert_btn = {
            let selected = orientation == ChartOrientation::Vertical;
            let tname = table_name.clone();
            let mut next_cfg = config.clone();
            next_cfg.orientation = ChartOrientation::Vertical;
            Button::new("chart-orient-vert")
                .xsmall()
                .compact()
                .ghost()
                .selected(selected)
                .toggled(selected)
                .icon(IconName::ChartColumn)
                .tooltip(locale.chart_orientation_vertical())
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.persist_config(tname.clone(), next_cfg.clone(), window, cx);
                }))
        };

        v_flex()
            .id("chart-widget-panel-root")
            .size_full()
            .bg(theme.background)
            .overflow_hidden()
            // Control toolbar
            .child(
                v_flex()
                    .w_full()
                    .px_3()
                    .py_2()
                    .gap_2()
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
                                    .gap_1()
                                    .flex_wrap()
                                    .when(!group_cols.is_empty(), |el| el.child(group_btn))
                                    .when_some(value_btn, |el, vb| el.child(vb)),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap(px(2.0))
                                    .flex_shrink_0()
                                    .child(horiz_btn)
                                    .child(vert_btn),
                            ),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap(px(2.0))
                                    .p(px(2.0))
                                    .rounded(px(6.0))
                                    .bg(theme.muted)
                                    .child(make_metric_btn(
                                        "chart-metric-count",
                                        ChartMetric::Count,
                                        locale.chart_metric_count(),
                                        false,
                                    ))
                                    .when(has_value_cols, |el| {
                                        el.child(make_metric_btn(
                                            "chart-metric-sum",
                                            ChartMetric::Sum,
                                            locale.chart_metric_sum(),
                                            false,
                                        ))
                                        .child(make_metric_btn(
                                            "chart-metric-avg",
                                            ChartMetric::Avg,
                                            locale.chart_metric_avg(),
                                            false,
                                        ))
                                    }),
                            )
                            .when_some(agg.as_ref(), |el, a| {
                                el.child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .truncate()
                                        .child(locale.chart_rows_summary(a.total_rows, a.skipped_values)),
                                )
                            }),
                    ),
            )
            // Chart body
            .child(
                v_flex()
                    .id("chart-widget-scroll-body")
                    .flex_1()
                    .w_full()
                    .overflow_y_scroll()
                    .p_3()
                    .child(match agg {
                        None => div()
                            .w_full()
                            .py_8()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap_2()
                            .child(
                                Icon::new(IconName::ChartColumn)
                                    .size(px(24.0))
                                    .text_color(theme.muted_foreground.opacity(0.6)),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(locale.chart_no_group_col()),
                            )
                            .into_any_element(),
                        Some(a) if a.bars.is_empty() => div()
                            .w_full()
                            .py_8()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap_2()
                            .child(
                                Icon::new(IconName::ChartBar)
                                    .size(px(24.0))
                                    .text_color(theme.muted_foreground.opacity(0.6)),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(locale.chart_empty_hint()),
                            )
                            .into_any_element(),
                        Some(a) => match orientation {
                            ChartOrientation::Horizontal => {
                                render_horizontal_bars(&a, is_dark, &theme).into_any_element()
                            }
                            ChartOrientation::Vertical => {
                                render_vertical_columns(&a, is_dark, &theme).into_any_element()
                            }
                        },
                    }),
            )
    }
}

fn render_horizontal_bars(
    agg: &teabloom_core::ChartAggregation,
    is_dark: bool,
    theme: &gpui_kit::component::theme::Theme,
) -> impl IntoElement {
    let max_val = agg.max_value.max(1e-9);
    let unit = agg.value_unit.as_deref();

    v_flex()
        .w_full()
        .gap_3()
        .children(agg.bars.iter().enumerate().map(|(ix, bar)| {
            let ratio = (bar.value.max(0.0) / max_val) as f32;
            let bar_frac = if bar.value > 0.0 {
                ratio.clamp(0.03, 1.0)
            } else {
                0.0
            };
            let fill = bar_fill_color(bar, ix, is_dark);
            let val_text = format_bar_value(bar.value, unit);
            let pct_text = format!("{:.0}%", bar.share);

            v_flex()
                .w_full()
                .gap_1()
                .child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .justify_between()
                        .gap_2()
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
                                        .bg(fill),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(theme.foreground)
                                        .truncate()
                                        .child(bar.label.clone()),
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
                                        .text_color(theme.foreground)
                                        .child(val_text),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(pct_text),
                                ),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .h(px(8.0))
                        .rounded(px(4.0))
                        .bg(theme.muted)
                        .overflow_hidden()
                        .when(bar_frac > 0.0, |el| {
                            el.child(
                                div()
                                    .h_full()
                                    .w(relative(bar_frac))
                                    .rounded(px(4.0))
                                    .bg(fill),
                            )
                        }),
                )
        }))
}

fn render_vertical_columns(
    agg: &teabloom_core::ChartAggregation,
    is_dark: bool,
    theme: &gpui_kit::component::theme::Theme,
) -> impl IntoElement {
    let max_val = agg.max_value.max(1e-9);
    let unit = agg.value_unit.as_deref();
    let max_bar_px: f32 = 148.0;

    v_flex()
        .w_full()
        .gap_3()
        .child(
            h_flex()
                .w_full()
                .h(px(max_bar_px + 48.0))
                .items_end()
                .gap_2()
                .px_1()
                .pt_2()
                .border_b_1()
                .border_color(theme.border)
                .children(agg.bars.iter().enumerate().map(|(ix, bar)| {
                    let ratio = (bar.value.max(0.0) / max_val) as f32;
                    let bar_h = if bar.value > 0.0 {
                        (ratio * max_bar_px).max(6.0)
                    } else {
                        2.0
                    };
                    let fill = bar_fill_color(bar, ix, is_dark);
                    let val_text = format_bar_value(bar.value, unit);

                    v_flex()
                        .flex_1()
                        .min_w(px(26.0))
                        .items_center()
                        .justify_end()
                        .gap_1()
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .truncate()
                                .child(val_text),
                        )
                        .child(
                            div()
                                .w(px(22.0))
                                .h(px(bar_h))
                                .rounded_t(px(4.0))
                                .bg(fill),
                        )
                })),
        )
        // Compact legend below vertical bars
        .child(
            v_flex()
                .w_full()
                .gap_1()
                .children(agg.bars.iter().enumerate().map(|(ix, bar)| {
                    let fill = bar_fill_color(bar, ix, is_dark);
                    let val_text = format_bar_value(bar.value, unit);
                    h_flex()
                        .w_full()
                        .items_center()
                        .justify_between()
                        .gap_2()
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
                                        .bg(fill),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.foreground)
                                        .truncate()
                                        .child(bar.label.clone()),
                                ),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .flex_shrink_0()
                                .child(format!("{val_text} ({:.0}%)", bar.share)),
                        )
                })),
        )
}

pub struct ChartWidgetFactory;

impl WidgetFactory for ChartWidgetFactory {
    fn kind(&self) -> &'static str {
        PANEL_CHART_WIDGET
    }

    fn create_panel(
        &self,
        _widget_id: String,
        _config: serde_json::Value,
        ctx: WidgetHostContext,
        _window: &mut Window,
        cx: &mut App,
    ) -> Arc<dyn BasePanelView> {
        let panel = cx.new(|cx| ChartWidgetPanel::new(ctx, cx));
        panel_handle(panel)
    }
}
