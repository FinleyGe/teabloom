use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex,
    input::{Input, InputState},
    popover::PopoverState,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Entity, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, StatefulInteractiveElement as _, Styled as _, WeakEntity, Window, div, px,
};
use teabloom_core::{
    ColType, StyleConditionOp, StyleTarget, supports_default_formula, supports_trigger_formula,
};

use crate::formula_autocomplete::FormulaAutocompleteState;
use crate::i18n::{Locale, current_locale};
use crate::sheets::{
    ADDABLE_COL_TYPES, DefaultValueMode, EditColumnTab, PHYSICAL_COL_TYPES, col_type_label,
};
use crate::theme::{self, STYLE_COLOR_PRESETS};
use crate::workspace::WorkspaceView;

use super::icon_for_col_type;

fn render_col_type_grid(
    id_prefix: &'static str,
    types: &'static [ColType],
    cur_type: ColType,
    locale: Locale,
    on_select: impl Fn(ColType, &mut Window, &mut Context<PopoverState>) + Clone + 'static,
    cx: &mut Context<PopoverState>,
) -> AnyElement {
    let theme = cx.theme().clone();
    let mut grid = v_flex().w_full().gap(px(5.0));
    for pair in types.chunks(2) {
        let mut row = h_flex().w_full().gap(px(5.0));
        for &ty in pair {
            let selected = ty == cur_type;
            let on_select_c = on_select.clone();
            row = row.child(
                h_flex()
                    .id((id_prefix, ty as usize))
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap(px(6.0))
                    .px(px(8.0))
                    .py(px(5.0))
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(if selected {
                        theme.primary
                    } else {
                        theme.border
                    })
                    .bg(if selected {
                        theme.primary.opacity(0.10)
                    } else {
                        theme.background
                    })
                    .text_xs()
                    .text_color(if selected {
                        theme.primary
                    } else {
                        theme.foreground
                    })
                    .cursor_pointer()
                    .on_click(cx.listener(move |_state, _, window, cx| {
                        on_select_c(ty, window, cx);
                    }))
                    .child(
                        Icon::new(icon_for_col_type(ty, false))
                            .size(px(12.0))
                            .text_color(if selected {
                                theme.primary
                            } else {
                                theme.muted_foreground
                            }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(col_type_label(ty, locale)),
                    ),
            );
        }
        grid = grid.child(row);
    }
    grid.into_any_element()
}

fn render_color_swatch_row(
    id_prefix: &'static str,
    selected: Option<&str>,
    is_bg: bool,
    is_dark: bool,
    on_pick: impl Fn(Option<String>, &mut Window, &mut Context<PopoverState>) + Clone + 'static,
    cx: &mut Context<PopoverState>,
) -> AnyElement {
    let theme = cx.theme().clone();
    let on_none = on_pick.clone();
    let mut row = h_flex().flex_wrap().items_center().gap(px(4.0)).child(
        div()
            .id((id_prefix, 999usize))
            .flex()
            .items_center()
            .justify_center()
            .w(px(18.0))
            .h(px(18.0))
            .rounded(px(4.0))
            .border_1()
            .border_color(if selected.is_none() {
                theme.primary
            } else {
                theme.border
            })
            .bg(theme.background)
            .text_xs()
            .text_color(theme.muted_foreground)
            .cursor_pointer()
            .on_click(cx.listener(move |_, _, window, cx| {
                on_none(None, window, cx);
            }))
            .child("∅"),
    );

    for (idx, &preset) in STYLE_COLOR_PRESETS.iter().enumerate() {
        let is_sel = selected.is_some_and(|s| s.eq_ignore_ascii_case(preset));
        let swatch_color = if is_bg {
            theme::resolve_style_bg(preset, is_dark).unwrap_or(theme.secondary)
        } else {
            theme::resolve_style_text(preset, is_dark).unwrap_or(theme.foreground)
        };
        let on_pick_c = on_pick.clone();
        row = row.child(
            div()
                .id((id_prefix, idx))
                .flex()
                .items_center()
                .justify_center()
                .w(px(18.0))
                .h(px(18.0))
                .rounded(px(4.0))
                .border_1()
                .border_color(if is_sel { theme.primary } else { theme.border })
                .bg(swatch_color)
                .cursor_pointer()
                .on_click(cx.listener(move |_, _, window, cx| {
                    on_pick_c(Some(preset.to_string()), window, cx);
                }))
                .when(is_sel, |el| {
                    el.child(
                        Icon::new(IconName::Check)
                            .size(px(10.0))
                            .text_color(if is_bg && !is_dark {
                                theme.foreground
                            } else {
                                theme.primary_foreground
                            }),
                    )
                }),
        );
    }
    row.into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_default_value_section(
    id_prefix: &'static str,
    col_type: ColType,
    default_mode: DefaultValueMode,
    default_value_input: &Entity<InputState>,
    default_formula_ac: &Entity<FormulaAutocompleteState>,
    formula_preview: Option<Result<String, String>>,
    locale: Locale,
    is_dark: bool,
    on_mode: impl Fn(DefaultValueMode, &mut Window, &mut Context<PopoverState>) + Clone + 'static,
    on_preset: impl Fn(&'static str, &mut Window, &mut Context<PopoverState>) + Clone + 'static,
    cx: &mut Context<PopoverState>,
) -> AnyElement {
    let theme = cx.theme().clone();
    let err_color = theme::error_color(is_dark);
    let can_formula = supports_default_formula(col_type);
    let effective_mode = if can_formula {
        default_mode
    } else {
        DefaultValueMode::Fixed
    };

    let on_mode_fixed = on_mode.clone();
    let on_mode_formula = on_mode;

    let header = h_flex()
        .w_full()
        .items_center()
        .justify_between()
        .gap(px(6.0))
        .child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(locale.field_default_value()),
        )
        .when(can_formula, |el| {
            let fixed_active = effective_mode == DefaultValueMode::Fixed;
            let formula_active = effective_mode == DefaultValueMode::Formula;
            el.child(
                h_flex()
                    .p(px(2.0))
                    .gap(px(2.0))
                    .rounded(px(5.0))
                    .bg(theme.secondary)
                    .border_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .id((id_prefix, 0usize))
                            .px(px(6.0))
                            .py(px(1.5))
                            .rounded(px(3.5))
                            .text_xs()
                            .cursor_pointer()
                            .bg(if fixed_active {
                                theme.background
                            } else {
                                theme.secondary
                            })
                            .text_color(if fixed_active {
                                theme.foreground
                            } else {
                                theme.muted_foreground
                            })
                            .font_weight(if fixed_active {
                                FontWeight::MEDIUM
                            } else {
                                FontWeight::NORMAL
                            })
                            .on_click(cx.listener(move |_, _, window, cx| {
                                on_mode_fixed(DefaultValueMode::Fixed, window, cx);
                            }))
                            .child(locale.default_mode_fixed()),
                    )
                    .child(
                        div()
                            .id((id_prefix, 1usize))
                            .px(px(6.0))
                            .py(px(1.5))
                            .rounded(px(3.5))
                            .text_xs()
                            .cursor_pointer()
                            .bg(if formula_active {
                                theme.background
                            } else {
                                theme.secondary
                            })
                            .text_color(if formula_active {
                                theme.primary
                            } else {
                                theme.muted_foreground
                            })
                            .font_weight(if formula_active {
                                FontWeight::MEDIUM
                            } else {
                                FontWeight::NORMAL
                            })
                            .on_click(cx.listener(move |_, _, window, cx| {
                                on_mode_formula(DefaultValueMode::Formula, window, cx);
                            }))
                            .child(locale.default_mode_formula()),
                    ),
            )
        });

    let mut container = v_flex().w_full().gap(px(5.0)).child(header);

    if effective_mode == DefaultValueMode::Fixed {
        container = container.child(Input::new(default_value_input).small());
    } else {
        container = container.child(default_formula_ac.clone());

        if col_type == ColType::Date {
            let presets: [(&str, &'static str); 4] = [
                (locale.preset_date_today(), "today()"),
                (locale.preset_date_tomorrow(), "addDays(today(), 1)"),
                (locale.preset_date_plus_7d(), "addDays(today(), 7)"),
                (locale.preset_date_start_of_month(), "startOfMonth()"),
            ];
            let mut chip_row = h_flex().w_full().flex_wrap().gap(px(4.0));
            for (idx, (label, expr)) in presets.into_iter().enumerate() {
                let on_preset_c = on_preset.clone();
                chip_row = chip_row.child(
                    div()
                        .id((id_prefix, 100usize + idx))
                        .px(px(7.0))
                        .py(px(2.0))
                        .rounded(px(4.0))
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.secondary)
                        .hover(|s| s.border_color(theme.primary).bg(theme.primary.opacity(0.08)))
                        .text_xs()
                        .text_color(theme.foreground)
                        .cursor_pointer()
                        .on_click(cx.listener(move |_, _, window, cx| {
                            on_preset_c(expr, window, cx);
                        }))
                        .child(label),
                );
            }
            container = container.child(chip_row);
        }

        if let Some(preview_res) = formula_preview {
            match preview_res {
                Ok(val) => {
                    container = container.child(
                        div()
                            .w_full()
                            .min_w_0()
                            .whitespace_normal()
                            .text_xs()
                            .text_color(theme.primary)
                            .child(locale.default_formula_preview(&val)),
                    );
                }
                Err(msg) => {
                    container = container.child(
                        div()
                            .w_full()
                            .min_w_0()
                            .whitespace_normal()
                            .text_xs()
                            .text_color(err_color)
                            .child(msg),
                    );
                }
            }
        }
    }

    container.into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_trigger_formula_section(
    id_prefix: &'static str,
    trigger_formula_ac: &Entity<FormulaAutocompleteState>,
    watch_columns: &[String],
    available_watch_cols: &[(String, String)],
    trigger_on_create: bool,
    trigger_preview: Option<Result<String, String>>,
    trigger_preview_context: Option<String>,
    trigger_ref_issues: &[teabloom_core::TriggerColumnRefIssue],
    dynamic_presets: &[crate::sheets::DynamicTriggerPreset],
    show_trigger_help: bool,
    locale: Locale,
    is_dark: bool,
    on_toggle_watch: impl Fn(String, &mut Window, &mut Context<PopoverState>) + Clone + 'static,
    on_toggle_create: impl Fn(bool, &mut Window, &mut Context<PopoverState>) + Clone + 'static,
    on_preset: impl Fn(String, Vec<String>, bool, &mut Window, &mut Context<PopoverState>)
        + Clone
        + 'static,
    on_toggle_help: impl Fn(&mut Context<PopoverState>) + Clone + 'static,
    on_insert_snippet: impl Fn(&'static str, &mut Window, &mut Context<PopoverState>)
        + Clone
        + 'static,
    on_fix_ref: impl Fn(String, String, String, &mut Window, &mut Context<PopoverState>)
        + Clone
        + 'static,
    cx: &mut Context<PopoverState>,
) -> AnyElement {
    let theme = cx.theme().clone();
    let err_color = theme::error_color(is_dark);
    let warn_color = theme::warning_color(is_dark);

    let on_toggle_help_c = on_toggle_help.clone();
    let mut container = v_flex()
        .w_full()
        .gap(px(5.0))
        .pt(px(4.0))
        .border_t_1()
        .border_color(theme.border.opacity(0.5))
        .child(
            h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(locale.field_trigger_formula()),
                )
                .child(
                    div()
                        .id((id_prefix, 150usize))
                        .px(px(6.0))
                        .py(px(1.5))
                        .rounded(px(4.0))
                        .border_1()
                        .border_color(if show_trigger_help {
                            theme.primary
                        } else {
                            theme.border
                        })
                        .bg(if show_trigger_help {
                            theme.primary.opacity(0.10)
                        } else {
                            theme.secondary
                        })
                        .text_xs()
                        .text_color(if show_trigger_help {
                            theme.primary
                        } else {
                            theme.muted_foreground
                        })
                        .cursor_pointer()
                        .on_click(cx.listener(move |_, _, _, cx| {
                            on_toggle_help_c(cx);
                        }))
                        .child(locale.trigger_help_toggle(show_trigger_help)),
                ),
        );

    // Collapsible Function Cheat-Sheet (函数速查)
    if show_trigger_help {
        let mut help_box = v_flex()
            .w_full()
            .gap(px(4.0))
            .p(px(6.0))
            .rounded(px(5.0))
            .border_1()
            .border_color(theme.border)
            .bg(theme.secondary.opacity(0.55))
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .whitespace_normal()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(locale.trigger_help_context()),
            );

        for (cat_idx, cat) in [
            teabloom_core::FormulaHelperCategory::Date,
            teabloom_core::FormulaHelperCategory::Text,
            teabloom_core::FormulaHelperCategory::Math,
        ]
        .into_iter()
        .enumerate()
        {
            let mut chips = h_flex().w_full().flex_wrap().items_center().gap(px(3.0));
            for (fn_idx, spec) in teabloom_core::TRIGGER_FORMULA_HELPERS
                .iter()
                .filter(|s| s.category == cat)
                .enumerate()
            {
                let snippet = spec.snippet;
                let on_insert_c = on_insert_snippet.clone();
                let desc = match locale {
                    Locale::En => spec.desc_en,
                    Locale::ZhCn => spec.desc_zh,
                };
                chips = chips.child(
                    div()
                        .id((id_prefix, 600usize + cat_idx * 50 + fn_idx))
                        .px(px(5.0))
                        .py(px(1.5))
                        .rounded(px(3.5))
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.background)
                        .hover(|s| s.border_color(theme.primary).bg(theme.primary.opacity(0.08)))
                        .text_xs()
                        .font_family(theme.mono_font_family.clone())
                        .text_color(theme.foreground)
                        .cursor_pointer()
                        .tooltip(move |window, cx| {
                            gpui_kit::component::tooltip::Tooltip::new(desc).build(window, cx)
                        })
                        .on_click(cx.listener(move |_, _, window, cx| {
                            on_insert_c(snippet, window, cx);
                        }))
                        .child(spec.signature),
                );
            }
            help_box = help_box.child(
                v_flex()
                    .w_full()
                    .gap(px(2.0))
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.muted_foreground)
                            .child(locale.trigger_help_category(cat)),
                    )
                    .child(chips),
            );
        }
        container = container.child(help_box);
    }

    // Watch columns multi-select pills (displaying `展示名(物理名)`)
    container = container.child(
        v_flex()
            .w_full()
            .gap(px(4.0))
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(locale.trigger_watch_columns_label()),
            )
            .child(if available_watch_cols.is_empty() {
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(locale.trigger_no_watchable_cols())
                    .into_any_element()
            } else {
                let mut pills = h_flex().w_full().flex_wrap().items_center().gap(px(4.0));
                for (idx, (cname, label)) in available_watch_cols.iter().enumerate() {
                    let selected = watch_columns.iter().any(|w| w == cname);
                    let cname_c = cname.clone();
                    let on_toggle_c = on_toggle_watch.clone();
                    pills = pills.child(
                        div()
                            .id((id_prefix, 200usize + idx))
                            .px(px(7.0))
                            .py(px(2.0))
                            .rounded(px(4.0))
                            .border_1()
                            .border_color(if selected {
                                theme.primary
                            } else {
                                theme.border
                            })
                            .bg(if selected {
                                theme.primary.opacity(0.12)
                            } else {
                                theme.background
                            })
                            .text_xs()
                            .text_color(if selected {
                                theme.primary
                            } else {
                                theme.foreground
                            })
                            .cursor_pointer()
                            .on_click(cx.listener(move |_, _, window, cx| {
                                on_toggle_c(cname_c.clone(), window, cx);
                            }))
                            .child(label.clone()),
                    );
                }
                pills.into_any_element()
            }),
    );

    // Also trigger on new rows checkbox
    container = container.child(
        Checkbox::new((id_prefix, 300usize))
            .checked(trigger_on_create)
            .label(locale.trigger_on_create_label())
            .on_click(cx.listener(move |_, checked, window, cx| {
                on_toggle_create(*checked, window, cx);
            })),
    );

    // Formula input (monospace + context-aware autocomplete)
    container = container.child(trigger_formula_ac.clone());

    // Dynamic schema-aware preset chips
    if !dynamic_presets.is_empty() {
        let mut chip_row = h_flex().w_full().flex_wrap().gap(px(4.0));
        for (idx, preset) in dynamic_presets.iter().enumerate() {
            let on_preset_c = on_preset.clone();
            let expr = preset.expr.clone();
            let watch_cols = preset.watch_columns.clone();
            let on_create = preset.trigger_on_create;
            let label = preset.label.clone();
            chip_row = chip_row.child(
                div()
                    .id((id_prefix, 400usize + idx))
                    .px(px(7.0))
                    .py(px(2.0))
                    .rounded(px(4.0))
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.secondary)
                    .hover(|s| s.border_color(theme.primary).bg(theme.primary.opacity(0.08)))
                    .text_xs()
                    .text_color(theme.foreground)
                    .cursor_pointer()
                    .on_click(cx.listener(move |_, _, window, cx| {
                        on_preset_c(expr.clone(), watch_cols.clone(), on_create, window, cx);
                    }))
                    .child(label),
            );
        }
        container = container.child(chip_row);
    }

    // row.<unknown> / old.<unknown> case-correction diagnostics (backed by core physical column set)
    for (idx, issue) in trigger_ref_issues.iter().enumerate() {
        if let Some(suggestion) = &issue.suggestion {
            let root_c = issue.root.clone();
            let wrong_c = issue.referenced.clone();
            let right_c = suggestion.clone();
            let on_fix_c = on_fix_ref.clone();
            container = container.child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .flex_wrap()
                    .items_center()
                    .gap(px(5.0))
                    .child(
                        div()
                            .min_w_0()
                            .whitespace_normal()
                            .text_xs()
                            .text_color(warn_color)
                            .child(locale.trigger_unknown_col_suggest(
                                &issue.root,
                                &issue.referenced,
                                suggestion,
                            )),
                    )
                    .child(
                        div()
                            .id((id_prefix, 500usize + idx))
                            .px(px(6.0))
                            .py(px(1.0))
                            .rounded(px(3.5))
                            .border_1()
                            .border_color(warn_color)
                            .bg(warn_color.opacity(0.12))
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(warn_color)
                            .cursor_pointer()
                            .on_click(cx.listener(move |_, _, window, cx| {
                                on_fix_c(
                                    root_c.clone(),
                                    wrong_c.clone(),
                                    right_c.clone(),
                                    window,
                                    cx,
                                );
                            }))
                            .child(locale.trigger_fix_btn()),
                    ),
            );
        } else {
            container = container.child(
                div()
                    .w_full()
                    .min_w_0()
                    .whitespace_normal()
                    .text_xs()
                    .text_color(warn_color)
                    .child(locale.trigger_unknown_col_hint(&issue.root, &issue.referenced)),
            );
        }
    }

    // Live preview / error line + AC-12 sample row context
    if let Some(preview_res) = trigger_preview {
        match preview_res {
            Ok(val) => {
                container = container.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_xs()
                        .text_color(theme.primary)
                        .child(locale.trigger_formula_preview(&val)),
                );
            }
            Err(msg) => {
                container = container.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_xs()
                        .text_color(err_color)
                        .child(msg),
                );
            }
        }
        if let Some(sample_ctx) = trigger_preview_context {
            container = container.child(
                div()
                    .w_full()
                    .min_w_0()
                    .whitespace_normal()
                    .text_size(px(10.5))
                    .text_color(theme.muted_foreground)
                    .child(sample_ctx),
            );
        }
    }

    container.into_any_element()
}

pub(super) fn render_quick_add_col_popover(
    ws: &WeakEntity<WorkspaceView>,
    cx: &mut Context<PopoverState>,
) -> AnyElement {
    let Some(ws_ent) = ws.upgrade() else {
        return div().into_any_element();
    };
    let (
        display_name_input,
        choices_input,
        unit_input,
        default_mode,
        default_value_input,
        default_formula_ac,
        formula_preview,
        trigger_formula_ac,
        trigger_watch_columns,
        trigger_on_create,
        trigger_preview,
        trigger_preview_context,
        trigger_ref_issues,
        show_trigger_help,
        dynamic_presets,
        available_watch_cols,
        cur_type,
        cur_ref,
        cur_stepper,
        cur_markdown,
        submitting,
        error_text,
        available_tables,
    ) = {
        let ws_ref = ws_ent.read(cx);
        let Some(form) = ws_ref.quick_add_col_popover() else {
            return div().into_any_element();
        };
        (
            form.display_name_input.clone(),
            form.choices_input.clone(),
            form.unit_input.clone(),
            form.default_mode,
            form.default_value_input.clone(),
            form.default_formula_ac.clone(),
            form.default_formula_preview.clone(),
            form.trigger_formula_ac.clone(),
            form.trigger_watch_columns.clone(),
            form.trigger_on_create,
            form.trigger_formula_preview.clone(),
            form.trigger_preview_context.clone(),
            form.trigger_ref_issues.clone(),
            form.show_trigger_help,
            ws_ref.dynamic_trigger_presets_for_quick_add(cx),
            ws_ref.available_trigger_watch_columns(None, cx),
            form.col_type,
            form.ref_table.clone(),
            form.stepper,
            form.markdown,
            form.submitting,
            form.error.clone(),
            ws_ref.available_table_names(),
        )
    };
    let formula_invalid =
        matches!(&formula_preview, Some(Err(_))) || matches!(&trigger_preview, Some(Err(_)));

    let theme = cx.theme().clone();
    let is_dark = theme.is_dark();
    let locale = current_locale(cx);
    let err_color = theme::error_color(is_dark);

    let ws_type = ws.clone();
    let type_grid = render_col_type_grid(
        "qac-pop-type",
        ADDABLE_COL_TYPES,
        cur_type,
        locale,
        move |ty, window, cx| {
            let _ = ws_type.update(cx, |ws, cx| ws.set_quick_add_col_type(ty, window, cx));
            cx.notify();
        },
        cx,
    );

    let ws_stepper = ws.clone();
    let ws_markdown = ws.clone();
    let ws_submit = ws.clone();
    let ws_def_mode = ws.clone();
    let ws_def_preset = ws.clone();
    let default_section = if !cur_type.is_virtual() {
        Some(render_default_value_section(
            "qac-def",
            cur_type,
            default_mode,
            &default_value_input,
            &default_formula_ac,
            formula_preview,
            locale,
            is_dark,
            move |mode, window, cx| {
                let _ = ws_def_mode.update(cx, |ws, cx| {
                    ws.set_quick_add_col_default_mode(mode, window, cx);
                });
                cx.notify();
            },
            move |expr, window, cx| {
                let _ = ws_def_preset.update(cx, |ws, cx| {
                    ws.apply_quick_add_col_default_preset(expr, window, cx);
                });
                cx.notify();
            },
            cx,
        ))
    } else {
        None
    };

    let ws_trg_watch = ws.clone();
    let ws_trg_create = ws.clone();
    let ws_trg_preset = ws.clone();
    let ws_trg_help = ws.clone();
    let ws_trg_snippet = ws.clone();
    let ws_trg_fix = ws.clone();
    let trigger_section = if supports_trigger_formula(cur_type) {
        Some(render_trigger_formula_section(
            "qac-trg",
            &trigger_formula_ac,
            &trigger_watch_columns,
            &available_watch_cols,
            trigger_on_create,
            trigger_preview,
            trigger_preview_context,
            &trigger_ref_issues,
            &dynamic_presets,
            show_trigger_help,
            locale,
            is_dark,
            move |cname, window, cx| {
                let _ = ws_trg_watch.update(cx, |ws, cx| {
                    ws.toggle_quick_add_col_trigger_watch(cname, window, cx);
                });
                cx.notify();
            },
            move |on_create, window, cx| {
                let _ = ws_trg_create.update(cx, |ws, cx| {
                    ws.set_quick_add_col_trigger_on_create(on_create, window, cx);
                });
                cx.notify();
            },
            move |expr, watch_cols, on_create, window, cx| {
                let _ = ws_trg_preset.update(cx, |ws, cx| {
                    ws.apply_quick_add_col_trigger_preset(expr, watch_cols, on_create, window, cx);
                });
                cx.notify();
            },
            move |cx| {
                let _ = ws_trg_help.update(cx, |ws, cx| {
                    ws.toggle_quick_add_trigger_help(cx);
                });
                cx.notify();
            },
            move |snippet, window, cx| {
                let _ = ws_trg_snippet.update(cx, |ws, cx| {
                    ws.insert_quick_add_trigger_snippet(snippet, window, cx);
                });
                cx.notify();
            },
            move |root, wrong, right, window, cx| {
                let _ = ws_trg_fix.update(cx, |ws, cx| {
                    ws.fix_quick_add_trigger_column_ref(&root, &wrong, &right, window, cx);
                });
                cx.notify();
            },
            cx,
        ))
    } else {
        None
    };

    v_flex()
        .w_full()
        .min_w_0()
        .whitespace_normal()
        .gap(px(10.0))
        .on_action(cx.listener(
            |state, _: &gpui_kit::component::input::Escape, window, cx| {
                state.dismiss(window, cx);
            },
        ))
        .child(
            div()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .child(locale.sheet_add_column_title()),
        )
        .child(Input::new(&display_name_input).small())
        .child(
            v_flex()
                .w_full()
                .gap(px(5.0))
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(locale.pick("Field type", "列类型")),
                )
                .child(type_grid),
        )
        .when(
            matches!(cur_type, ColType::SingleSelect | ColType::MultiSelect),
            |el| el.child(Input::new(&choices_input).small()),
        )
        .when(cur_type == ColType::Reference, |el| {
            let mut ref_pills = h_flex().w_full().flex_wrap().items_center().gap(px(5.0));
            for (t_idx, tname) in available_tables.iter().enumerate() {
                let selected = cur_ref.as_deref() == Some(tname.as_str());
                let t_c = tname.clone();
                let ws_ref = ws.clone();
                ref_pills = ref_pills.child(
                    div()
                        .id(("qac-pop-ref", t_idx))
                        .px(px(8.0))
                        .py(px(3.0))
                        .rounded(px(5.0))
                        .border_1()
                        .border_color(if selected {
                            theme.primary
                        } else {
                            theme.border
                        })
                        .bg(if selected {
                            theme.primary.opacity(0.10)
                        } else {
                            theme.background
                        })
                        .text_xs()
                        .text_color(if selected {
                            theme.primary
                        } else {
                            theme.foreground
                        })
                        .cursor_pointer()
                        .on_click(cx.listener(move |_state, _, _, cx| {
                            let _ = ws_ref.update(cx, |ws, cx| {
                                ws.set_quick_add_col_ref_table(t_c.clone(), cx);
                            });
                            cx.notify();
                        }))
                        .child(tname.clone()),
                );
            }
            el.child(
                v_flex()
                    .w_full()
                    .gap(px(5.0))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(locale.field_reference_target()),
                    )
                    .child(ref_pills),
            )
        })
        .when(cur_type == ColType::Text, |el| {
            el.child(
                v_flex()
                    .w_full()
                    .gap(px(3.0))
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                Checkbox::new("qac-pop-markdown")
                                    .checked(cur_markdown)
                                    .disabled(submitting)
                                    .on_click(cx.listener(move |_state, next, _, cx| {
                                        let _ = ws_markdown.update(cx, |ws, cx| {
                                            ws.set_quick_add_col_markdown(*next, cx);
                                        });
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.foreground)
                                    .child(locale.field_enable_markdown()),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .whitespace_normal()
                            .text_size(px(10.5))
                            .text_color(theme.muted_foreground)
                            .child(locale.field_enable_markdown_hint()),
                    ),
            )
        })
        .when(cur_type.is_numeric(), |el| {
            el.child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap(px(8.0))
                    .child(div().w(px(110.0)).child(Input::new(&unit_input).small()))
                    .child(
                        h_flex()
                            .flex_1()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                Checkbox::new("qac-pop-stepper")
                                    .checked(cur_stepper)
                                    .on_click(cx.listener(move |_state, next, _, cx| {
                                        let _ = ws_stepper.update(cx, |ws, cx| {
                                            ws.set_quick_add_col_stepper(*next, cx);
                                        });
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(locale.field_stepper()),
                            ),
                    ),
            )
        })
        .when(cur_type.is_system_timestamp(), |el| {
            el.child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(locale.readonly_system_timestamp_hint()),
            )
        })
        .when_some(default_section, |el, section| el.child(section))
        .when_some(trigger_section, |el, section| el.child(section))
        .when_some(error_text, |el, msg| {
            el.child(
                div()
                    .w_full()
                    .min_w_0()
                    .whitespace_normal()
                    .overflow_hidden()
                    .text_xs()
                    .text_color(err_color)
                    .child(msg),
            )
        })
        .child(
            h_flex()
                .w_full()
                .pt(px(8.0))
                .border_t_1()
                .border_color(theme.border)
                .items_center()
                .justify_end()
                .gap(px(6.0))
                .child(
                    Button::new("btn-cancel-add-col-pop")
                        .small()
                        .ghost()
                        .label(locale.btn_cancel())
                        .on_click(cx.listener(|state, _, window, cx| {
                            state.dismiss(window, cx);
                        })),
                )
                .child(
                    Button::new("btn-submit-add-col-pop")
                        .small()
                        .primary()
                        .disabled(submitting || formula_invalid)
                        .label(if submitting {
                            locale.btn_adding()
                        } else {
                            locale.btn_add_column()
                        })
                        .on_click(cx.listener(move |_state, _, window, cx| {
                            let _ = ws_submit.update(cx, |ws, cx| {
                                ws.submit_quick_add_column(window, cx);
                            });
                        })),
                ),
        )
        .into_any_element()
}

pub(super) fn render_edit_col_popover(
    ws: &WeakEntity<WorkspaceView>,
    can_drop: bool,
    cx: &mut Context<PopoverState>,
) -> AnyElement {
    let Some(ws_ent) = ws.upgrade() else {
        return div().into_any_element();
    };
    let (
        col_name,
        original_type,
        is_formula,
        active_tab,
        display_name_input,
        choices,
        new_choice_input,
        selected_choice_idx,
        unit_input,
        default_mode,
        default_value_input,
        default_formula_ac,
        formula_preview,
        trigger_formula_ac,
        trigger_watch_columns,
        trigger_on_create,
        trigger_preview,
        trigger_preview_context,
        trigger_ref_issues,
        show_trigger_help,
        dynamic_presets,
        available_watch_cols,
        cur_type,
        cur_ref,
        cur_stepper,
        cur_markdown,
        style_rules,
        draft_rule_op,
        draft_rule_value_input,
        draft_rule_target,
        draft_rule_bg,
        draft_rule_text,
        draft_rule_bold,
        draft_rule_strike,
        confirm_delete,
        submitting,
        error_text,
        available_tables,
    ) = {
        let ws_ref = ws_ent.read(cx);
        let Some(form) = ws_ref.edit_col_popover() else {
            return div().into_any_element();
        };
        (
            form.col_name.clone(),
            form.original_type,
            form.is_formula,
            form.active_tab,
            form.display_name_input.clone(),
            form.choices.clone(),
            form.new_choice_input.clone(),
            form.selected_choice_idx,
            form.unit_input.clone(),
            form.default_mode,
            form.default_value_input.clone(),
            form.default_formula_ac.clone(),
            form.default_formula_preview.clone(),
            form.trigger_formula_ac.clone(),
            form.trigger_watch_columns.clone(),
            form.trigger_on_create,
            form.trigger_formula_preview.clone(),
            form.trigger_preview_context.clone(),
            form.trigger_ref_issues.clone(),
            form.show_trigger_help,
            ws_ref.dynamic_trigger_presets_for_edit_col(cx),
            ws_ref.available_trigger_watch_columns(Some(&form.col_name), cx),
            form.col_type,
            form.ref_table.clone(),
            form.stepper,
            form.markdown,
            form.style_rules.clone(),
            form.draft_rule_op,
            form.draft_rule_value_input.clone(),
            form.draft_rule_target,
            form.draft_rule_bg.clone(),
            form.draft_rule_text.clone(),
            form.draft_rule_bold,
            form.draft_rule_strike,
            form.confirm_delete,
            form.submitting,
            form.error.clone(),
            ws_ref.available_table_names(),
        )
    };

    let theme = cx.theme().clone();
    let is_dark = theme.is_dark();
    let locale = current_locale(cx);
    let err_color = theme::error_color(is_dark);
    let warn_color = theme::warning_color(is_dark);
    let formula_invalid =
        matches!(&formula_preview, Some(Err(_))) || matches!(&trigger_preview, Some(Err(_)));
    let is_system_ts = cur_type.is_system_timestamp() || original_type.is_system_timestamp();
    let is_locked_type = is_formula || is_system_ts;
    let type_changed = !is_locked_type && cur_type != original_type;
    let is_select_type =
        !is_locked_type && matches!(cur_type, ColType::SingleSelect | ColType::MultiSelect);

    // Tab strip: General | Options (select only) | Styles
    let mut tab_strip = h_flex().w_full().gap(px(4.0));
    let mut tabs: Vec<(EditColumnTab, String)> = vec![(
        EditColumnTab::General,
        locale.col_tab_general().to_string(),
    )];
    if is_select_type {
        tabs.push((
            EditColumnTab::Options,
            locale.col_tab_options(choices.len()),
        ));
    }
    tabs.push((
        EditColumnTab::Styles,
        locale.col_tab_styles(style_rules.len()),
    ));
    for (idx, (tab, label)) in tabs.into_iter().enumerate() {
        let is_active = active_tab == tab;
        let ws_tab = ws.clone();
        let mut btn = Button::new(("ec-tab", idx)).xsmall().label(label);
        btn = if is_active { btn.primary() } else { btn.ghost() };
        tab_strip = tab_strip.child(btn.on_click(cx.listener(move |_, _, _, cx| {
            let _ = ws_tab.update(cx, |ws, cx| ws.set_edit_col_tab(tab, cx));
            cx.notify();
        })));
    }

    let body: AnyElement = match active_tab {
        EditColumnTab::General => {
            let ws_type = ws.clone();
            let type_grid = if !is_locked_type {
                Some(render_col_type_grid(
                    "ec-pop-type",
                    PHYSICAL_COL_TYPES,
                    cur_type,
                    locale,
                    move |ty, window, cx| {
                        let _ = ws_type.update(cx, |ws, cx| ws.set_edit_col_type(ty, window, cx));
                        cx.notify();
                    },
                    cx,
                ))
            } else {
                None
            };
            let ws_stepper = ws.clone();
            let ws_markdown = ws.clone();

            v_flex()
                .w_full()
                .min_w_0()
                .gap(px(9.0))
                .child(Input::new(&display_name_input).small())
                .when_some(type_grid, |el, grid| {
                    el.child(
                        v_flex()
                            .w_full()
                            .gap(px(5.0))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(locale.pick("Field type", "列类型")),
                            )
                            .child(grid),
                    )
                })
                .when(type_changed, |el| {
                    let from_ty = col_type_label(original_type, locale);
                    let to_ty = col_type_label(cur_type, locale);
                    let msg = match locale {
                        Locale::En => format!(
                            "Converting {from_ty} → {to_ty}: unparseable values will become empty."
                        ),
                        Locale::ZhCn => {
                            format!("将 {from_ty} 转换为 {to_ty}：无法解析的已有值将被清空。")
                        }
                    };
                    el.child(
                        div()
                            .w_full()
                            .min_w_0()
                            .whitespace_normal()
                            .overflow_hidden()
                            .text_xs()
                            .text_color(warn_color)
                            .child(msg),
                    )
                })
                .when(is_formula, |el| {
                    el.child(
                        v_flex()
                            .w_full()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(locale.pick(
                                        "Formula column: edit JS expression in Formulas; display name, unit & styles can be updated here.",
                                        "公式列：请在「公式」面板编辑表达式，此处可修改列名、单位和条件样式。",
                                    )),
                            )
                            .child(Input::new(&unit_input).small()),
                    )
                })
                .when(!is_formula && cur_type == ColType::Reference, |el| {
                    let mut ref_pills = h_flex().w_full().flex_wrap().items_center().gap(px(5.0));
                    for (t_idx, tname) in available_tables.iter().enumerate() {
                        let selected = cur_ref.as_deref() == Some(tname.as_str());
                        let t_c = tname.clone();
                        let ws_ref = ws.clone();
                        ref_pills = ref_pills.child(
                            div()
                                .id(("ec-pop-ref", t_idx))
                                .px(px(8.0))
                                .py(px(3.0))
                                .rounded(px(5.0))
                                .border_1()
                                .border_color(if selected {
                                    theme.primary
                                } else {
                                    theme.border
                                })
                                .bg(if selected {
                                    theme.primary.opacity(0.10)
                                } else {
                                    theme.background
                                })
                                .text_xs()
                                .text_color(if selected {
                                    theme.primary
                                } else {
                                    theme.foreground
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(move |_state, _, _, cx| {
                                    let _ = ws_ref.update(cx, |ws, cx| {
                                        ws.set_edit_col_ref_table(t_c.clone(), cx);
                                    });
                                    cx.notify();
                                }))
                                .child(tname.clone()),
                        );
                    }
                    el.child(
                        v_flex()
                            .w_full()
                            .gap(px(5.0))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(locale.field_reference_target()),
                            )
                            .child(ref_pills),
                    )
                })
                .when(!is_formula && cur_type == ColType::Text, |el| {
                    el.child(
                        v_flex()
                            .w_full()
                            .gap(px(3.0))
                            .child(
                                h_flex()
                                    .w_full()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        Checkbox::new("ec-pop-markdown")
                                            .checked(cur_markdown)
                                            .disabled(submitting)
                                            .on_click(cx.listener(move |_state, next, _, cx| {
                                                let _ = ws_markdown.update(cx, |ws, cx| {
                                                    ws.set_edit_col_markdown(*next, cx);
                                                });
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(theme.foreground)
                                            .child(locale.field_enable_markdown()),
                                    ),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .whitespace_normal()
                                    .text_size(px(10.5))
                                    .text_color(theme.muted_foreground)
                                    .child(locale.field_enable_markdown_hint()),
                            ),
                    )
                })
                .when(!is_formula && cur_type.is_numeric(), |el| {
                    el.child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .gap(px(8.0))
                            .child(div().w(px(110.0)).child(Input::new(&unit_input).small()))
                            .child(
                                h_flex()
                                    .flex_1()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(Checkbox::new("ec-pop-stepper").checked(cur_stepper).on_click(
                                        cx.listener(move |_state, next, _, cx| {
                                            let _ = ws_stepper.update(cx, |ws, cx| {
                                                ws.set_edit_col_stepper(*next, cx);
                                            });
                                            cx.notify();
                                        }),
                                    ))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(locale.field_stepper()),
                                    ),
                            ),
                    )
                })
                .when(is_system_ts, |el| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(locale.readonly_system_timestamp_hint()),
                    )
                })
                .when(!is_locked_type, |el| {
                    let ws_def_mode = ws.clone();
                    let ws_def_preset = ws.clone();
                    el.child(render_default_value_section(
                        "ec-def",
                        cur_type,
                        default_mode,
                        &default_value_input,
                        &default_formula_ac,
                        formula_preview,
                        locale,
                        is_dark,
                        move |mode, window, cx| {
                            let _ = ws_def_mode.update(cx, |ws, cx| {
                                ws.set_edit_col_default_mode(mode, window, cx);
                            });
                            cx.notify();
                        },
                        move |expr, window, cx| {
                            let _ = ws_def_preset.update(cx, |ws, cx| {
                                ws.apply_edit_col_default_preset(expr, window, cx);
                            });
                            cx.notify();
                        },
                        cx,
                    ))
                })
                .when(!is_locked_type && supports_trigger_formula(cur_type), |el| {
                    let ws_trg_watch = ws.clone();
                    let ws_trg_create = ws.clone();
                    let ws_trg_preset = ws.clone();
                    let ws_trg_help = ws.clone();
                    let ws_trg_snippet = ws.clone();
                    let ws_trg_fix = ws.clone();
                    el.child(render_trigger_formula_section(
                        "ec-trg",
                        &trigger_formula_ac,
                        &trigger_watch_columns,
                        &available_watch_cols,
                        trigger_on_create,
                        trigger_preview,
                        trigger_preview_context,
                        &trigger_ref_issues,
                        &dynamic_presets,
                        show_trigger_help,
                        locale,
                        is_dark,
                        move |cname, window, cx| {
                            let _ = ws_trg_watch.update(cx, |ws, cx| {
                                ws.toggle_edit_col_trigger_watch(cname, window, cx);
                            });
                            cx.notify();
                        },
                        move |on_create, window, cx| {
                            let _ = ws_trg_create.update(cx, |ws, cx| {
                                ws.set_edit_col_trigger_on_create(on_create, window, cx);
                            });
                            cx.notify();
                        },
                        move |expr, watch_cols, on_create, window, cx| {
                            let _ = ws_trg_preset.update(cx, |ws, cx| {
                                ws.apply_edit_col_trigger_preset(
                                    expr, watch_cols, on_create, window, cx,
                                );
                            });
                            cx.notify();
                        },
                        move |cx| {
                            let _ = ws_trg_help.update(cx, |ws, cx| {
                                ws.toggle_edit_col_trigger_help(cx);
                            });
                            cx.notify();
                        },
                        move |snippet, window, cx| {
                            let _ = ws_trg_snippet.update(cx, |ws, cx| {
                                ws.insert_edit_col_trigger_snippet(snippet, window, cx);
                            });
                            cx.notify();
                        },
                        move |root, wrong, right, window, cx| {
                            let _ = ws_trg_fix.update(cx, |ws, cx| {
                                ws.fix_edit_col_trigger_column_ref(
                                    &root, &wrong, &right, window, cx,
                                );
                            });
                            cx.notify();
                        },
                        cx,
                    ))
                })
                .into_any_element()
        }
        EditColumnTab::Options => {
            let ws_add = ws.clone();
            let choices_len = choices.len();
            let mut list = v_flex().w_full().gap(px(4.0));
            for (idx, opt) in choices.iter().enumerate() {
                let is_sel = selected_choice_idx == Some(idx);
                let (dot, bg, fg) = theme::resolve_option_colors(Some(opt), is_dark);
                let ws_sel = ws.clone();
                let ws_up = ws.clone();
                let ws_down = ws.clone();
                let ws_rm = ws.clone();
                list = list.child(
                    h_flex()
                        .id(("ec-choice-row", idx))
                        .w_full()
                        .px(px(6.0))
                        .py(px(4.0))
                        .rounded(px(5.0))
                        .border_1()
                        .border_color(if is_sel {
                            theme.primary
                        } else {
                            theme.border.opacity(0.5)
                        })
                        .bg(if is_sel {
                            theme.primary.opacity(0.06)
                        } else {
                            theme.background
                        })
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .cursor_pointer()
                        .on_click(cx.listener(move |_, _, _, cx| {
                            let _ = ws_sel.update(cx, |ws, cx| ws.select_edit_col_choice(idx, cx));
                            cx.notify();
                        }))
                        .child(
                            h_flex()
                                .min_w_0()
                                .items_center()
                                .gap(px(6.0))
                                .px(px(8.0))
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .bg(bg)
                                .text_color(fg)
                                .text_xs()
                                .child(
                                    div()
                                        .w(px(6.0))
                                        .h(px(6.0))
                                        .flex_shrink_0()
                                        .rounded_full()
                                        .bg(dot),
                                )
                                .child(div().truncate().child(opt.value.clone())),
                        )
                        .child(
                            h_flex()
                                .flex_shrink_0()
                                .items_center()
                                .gap(px(2.0))
                                .child(
                                    Button::new(("ec-choice-up", idx))
                                        .xsmall()
                                        .ghost()
                                        .compact()
                                        .icon(IconName::ArrowUp)
                                        .tooltip(locale.tooltip_move_up())
                                        .disabled(submitting || idx == 0)
                                        .on_click(cx.listener(move |_, _, _, cx| {
                                            cx.stop_propagation();
                                            let _ = ws_up.update(cx, |ws, cx| {
                                                ws.move_edit_col_choice_up(idx, cx)
                                            });
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new(("ec-choice-down", idx))
                                        .xsmall()
                                        .ghost()
                                        .compact()
                                        .icon(IconName::ArrowDown)
                                        .tooltip(locale.tooltip_move_down())
                                        .disabled(submitting || idx + 1 >= choices_len)
                                        .on_click(cx.listener(move |_, _, _, cx| {
                                            cx.stop_propagation();
                                            let _ = ws_down.update(cx, |ws, cx| {
                                                ws.move_edit_col_choice_down(idx, cx)
                                            });
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new(("ec-choice-rm", idx))
                                        .xsmall()
                                        .ghost()
                                        .compact()
                                        .icon(IconName::Close)
                                        .disabled(submitting)
                                        .on_click(cx.listener(move |_, _, _, cx| {
                                            cx.stop_propagation();
                                            let _ = ws_rm.update(cx, |ws, cx| {
                                                ws.remove_edit_col_choice(idx, cx)
                                            });
                                            cx.notify();
                                        })),
                                ),
                        ),
                );
            }

            let color_editor = selected_choice_idx.and_then(|idx| {
                let opt = choices.get(idx)?;
                let ws_bg = ws.clone();
                let ws_fg = ws.clone();
                let bg_swatches = render_color_swatch_row(
                    "ec-opt-bg",
                    opt.bg_color.as_deref().or(opt.color.as_deref()),
                    true,
                    is_dark,
                    move |color, _, cx| {
                        let _ = ws_bg.update(cx, |ws, cx| {
                            ws.set_edit_col_choice_bg(idx, color.clone(), cx);
                        });
                        cx.notify();
                    },
                    cx,
                );
                let fg_swatches = render_color_swatch_row(
                    "ec-opt-fg",
                    opt.text_color.as_deref(),
                    false,
                    is_dark,
                    move |color, _, cx| {
                        let _ = ws_fg.update(cx, |ws, cx| {
                            ws.set_edit_col_choice_text(idx, color.clone(), cx);
                        });
                        cx.notify();
                    },
                    cx,
                );
                Some(
                    v_flex()
                        .w_full()
                        .p(px(8.0))
                        .gap(px(6.0))
                        .rounded(px(6.0))
                        .bg(theme.sidebar)
                        .border_1()
                        .border_color(theme.border)
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.foreground)
                                .child(locale.option_style_heading(&opt.value)),
                        )
                        .child(
                            v_flex()
                                .gap(px(3.0))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(locale.style_bg_label()),
                                )
                                .child(bg_swatches),
                        )
                        .child(
                            v_flex()
                                .gap(px(3.0))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(locale.style_text_label()),
                                )
                                .child(fg_swatches),
                        ),
                )
            });

            v_flex()
                .w_full()
                .gap(px(8.0))
                .child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .gap(px(5.0))
                        .child(div().flex_1().min_w_0().child(Input::new(&new_choice_input).small()))
                        .child(
                            Button::new("ec-add-choice-btn")
                                .small()
                                .outline()
                                .icon(IconName::Plus)
                                .on_click(cx.listener(move |_, _, window, cx| {
                                    let _ = ws_add.update(cx, |ws, cx| {
                                        ws.add_edit_col_choice(window, cx);
                                    });
                                    cx.notify();
                                })),
                        ),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(locale.option_order_hint()),
                )
                .child(list)
                .children(color_editor)
                .into_any_element()
        }
        EditColumnTab::Styles => {
            let mut rules_list = v_flex().w_full().gap(px(4.0));
            if style_rules.is_empty() {
                rules_list = rules_list.child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(locale.style_rules_empty()),
                );
            } else {
                for (idx, rule) in style_rules.iter().enumerate() {
                    let ws_rm = ws.clone();
                    let preview_bg = rule
                        .bg_color
                        .as_deref()
                        .and_then(|s| theme::resolve_style_bg(s, is_dark))
                        .unwrap_or(theme.secondary);
                    let preview_fg = rule
                        .text_color
                        .as_deref()
                        .and_then(|s| theme::resolve_style_text(s, is_dark))
                        .unwrap_or(theme.foreground);
                    let cond_text = format!(
                        "{} {}",
                        locale.style_op_label(rule.op),
                        rule.value.as_deref().unwrap_or("")
                    );
                    let scope_label = match rule.target {
                        StyleTarget::Cell => locale.style_target_cell(),
                        StyleTarget::Row => locale.style_target_row(),
                    };
                    rules_list = rules_list.child(
                        h_flex()
                            .w_full()
                            .px(px(6.0))
                            .py(px(4.0))
                            .rounded(px(5.0))
                            .border_1()
                            .border_color(theme.border)
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .px(px(6.0))
                                            .py(px(1.0))
                                            .rounded(px(4.0))
                                            .bg(preview_bg)
                                            .text_color(preview_fg)
                                            .text_xs()
                                            .when(rule.bold, |el| el.font_weight(FontWeight::SEMIBOLD))
                                            .when(rule.strikethrough, |el| el.line_through())
                                            .child(cond_text.trim().to_string()),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(scope_label),
                                    ),
                            )
                            .child(
                                Button::new(("ec-rule-rm", idx))
                                    .xsmall()
                                    .ghost()
                                    .compact()
                                    .icon(IconName::Close)
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        let _ = ws_rm.update(cx, |ws, cx| {
                                            ws.remove_edit_col_style_rule(idx, cx);
                                        });
                                        cx.notify();
                                    })),
                            ),
                    );
                }
            }

            let op_pills = h_flex().w_full().flex_wrap().gap(px(3.0)).children(
                StyleConditionOp::ALL
                    .iter()
                    .enumerate()
                    .map(|(idx, &op)| {
                        let active = op == draft_rule_op;
                        let ws_op = ws.clone();
                        let mut b = Button::new(("ec-rule-op", idx))
                            .xsmall()
                            .label(locale.style_op_label(op));
                        b = if active { b.primary() } else { b.outline() };
                        b.on_click(cx.listener(move |_, _, _, cx| {
                            let _ = ws_op.update(cx, |ws, cx| ws.set_edit_col_rule_op(op, cx));
                            cx.notify();
                        }))
                    }),
            );

            let quick_choice_chips = if is_select_type && draft_rule_op.needs_value() && !choices.is_empty() {
                Some(h_flex().w_full().flex_wrap().gap(px(4.0)).children(
                    choices.iter().enumerate().map(|(idx, opt)| {
                        let val = opt.value.clone();
                        let ws_v = ws.clone();
                        let (_, bg, fg) = theme::resolve_option_colors(Some(opt), is_dark);
                        div()
                            .id(("ec-rule-chip", idx))
                            .px(px(6.0))
                            .py(px(1.0))
                            .rounded(px(4.0))
                            .bg(bg)
                            .text_color(fg)
                            .text_xs()
                            .cursor_pointer()
                            .on_click(cx.listener(move |_, _, window, cx| {
                                let _ = ws_v.update(cx, |ws, cx| {
                                    ws.set_edit_col_rule_value(val.clone(), window, cx);
                                });
                                cx.notify();
                            }))
                            .child(opt.value.clone())
                    }),
                ))
            } else {
                None
            };

            let ws_bg = ws.clone();
            let ws_fg = ws.clone();
            let bg_swatches = render_color_swatch_row(
                "ec-rule-bg",
                draft_rule_bg.as_deref(),
                true,
                is_dark,
                move |color, _, cx| {
                    let _ = ws_bg.update(cx, |ws, cx| ws.set_edit_col_rule_bg(color.clone(), cx));
                    cx.notify();
                },
                cx,
            );
            let fg_swatches = render_color_swatch_row(
                "ec-rule-fg",
                draft_rule_text.as_deref(),
                false,
                is_dark,
                move |color, _, cx| {
                    let _ = ws_fg.update(cx, |ws, cx| ws.set_edit_col_rule_text(color.clone(), cx));
                    cx.notify();
                },
                cx,
            );

            let ws_t_cell = ws.clone();
            let ws_t_row = ws.clone();
            let ws_bold = ws.clone();
            let ws_strike = ws.clone();
            let ws_add_rule = ws.clone();

            v_flex()
                .w_full()
                .gap(px(8.0))
                .child(rules_list)
                .child(
                    v_flex()
                        .w_full()
                        .p(px(8.0))
                        .gap(px(6.0))
                        .rounded(px(6.0))
                        .bg(theme.sidebar)
                        .border_1()
                        .border_color(theme.border)
                        .child(op_pills)
                        .when(draft_rule_op.needs_value(), |el| {
                            el.child(Input::new(&draft_rule_value_input).xsmall())
                                .children(quick_choice_chips)
                        })
                        .child(
                            h_flex()
                                .w_full()
                                .items_center()
                                .justify_between()
                                .gap(px(6.0))
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap(px(4.0))
                                        .child({
                                            let mut b = Button::new("ec-rule-t-cell")
                                                .xsmall()
                                                .label(locale.style_target_cell());
                                            b = if draft_rule_target == StyleTarget::Cell {
                                                b.primary()
                                            } else {
                                                b.outline()
                                            };
                                            b.on_click(cx.listener(move |_, _, _, cx| {
                                                let _ = ws_t_cell.update(cx, |ws, cx| {
                                                    ws.set_edit_col_rule_target(StyleTarget::Cell, cx);
                                                });
                                                cx.notify();
                                            }))
                                        })
                                        .child({
                                            let mut b = Button::new("ec-rule-t-row")
                                                .xsmall()
                                                .label(locale.style_target_row());
                                            b = if draft_rule_target == StyleTarget::Row {
                                                b.primary()
                                            } else {
                                                b.outline()
                                            };
                                            b.on_click(cx.listener(move |_, _, _, cx| {
                                                let _ = ws_t_row.update(cx, |ws, cx| {
                                                    ws.set_edit_col_rule_target(StyleTarget::Row, cx);
                                                });
                                                cx.notify();
                                            }))
                                        }),
                                )
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap(px(4.0))
                                        .child({
                                            let mut b = Button::new("ec-rule-bold")
                                                .xsmall()
                                                .label("B");
                                            b = if draft_rule_bold { b.primary() } else { b.outline() };
                                            b.on_click(cx.listener(move |_, _, _, cx| {
                                                let _ = ws_bold
                                                    .update(cx, |ws, cx| ws.toggle_edit_col_rule_bold(cx));
                                                cx.notify();
                                            }))
                                        })
                                        .child({
                                            let mut b = Button::new("ec-rule-strike")
                                                .xsmall()
                                                .label("S");
                                            b = if draft_rule_strike {
                                                b.primary()
                                            } else {
                                                b.outline()
                                            };
                                            b.on_click(cx.listener(move |_, _, _, cx| {
                                                let _ = ws_strike.update(cx, |ws, cx| {
                                                    ws.toggle_edit_col_rule_strike(cx);
                                                });
                                                cx.notify();
                                            }))
                                        }),
                                ),
                        )
                        .child(
                            v_flex()
                                .gap(px(3.0))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(locale.style_bg_label()),
                                )
                                .child(bg_swatches),
                        )
                        .child(
                            v_flex()
                                .gap(px(3.0))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(locale.style_text_label()),
                                )
                                .child(fg_swatches),
                        )
                        .child(
                            h_flex().w_full().justify_end().child(
                                Button::new("ec-add-style-rule-btn")
                                    .xsmall()
                                    .outline()
                                    .icon(IconName::Plus)
                                    .label(locale.style_add_rule())
                                    .on_click(cx.listener(move |_, _, window, cx| {
                                        let _ = ws_add_rule.update(cx, |ws, cx| {
                                            ws.add_edit_col_style_rule(window, cx);
                                        });
                                        cx.notify();
                                    })),
                            ),
                        ),
                )
                .into_any_element()
        }
    };

    let ws_submit = ws.clone();
    let ws_drop = ws.clone();
    let ws_ask_drop = ws.clone();
    let ws_cancel_drop = ws.clone();
    let drop_col_name = col_name.clone();

    v_flex()
        .w_full()
        .min_w_0()
        .whitespace_normal()
        .gap(px(10.0))
        .on_action(cx.listener(
            |state, _: &gpui_kit::component::input::Escape, window, cx| {
                state.dismiss(window, cx);
            },
        ))
        .child(
            h_flex()
                .w_full()
                .items_center()
                .gap(px(6.0))
                .child(
                    Icon::new(icon_for_col_type(cur_type, is_formula))
                        .size(px(12.0))
                        .text_color(if is_formula {
                            theme::live_accent(is_dark)
                        } else {
                            theme.muted_foreground
                        }),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child(locale.sheet_edit_column_title(&col_name)),
                ),
        )
        .child(tab_strip)
        .child(body)
        .when_some(error_text, |el, msg| {
            el.child(
                div()
                    .w_full()
                    .min_w_0()
                    .whitespace_normal()
                    .overflow_hidden()
                    .text_xs()
                    .text_color(err_color)
                    .child(msg),
            )
        })
        .child(
            h_flex()
                .w_full()
                .pt(px(8.0))
                .border_t_1()
                .border_color(theme.border)
                .items_center()
                .justify_between()
                .gap(px(6.0))
                .child(if can_drop {
                    if confirm_delete {
                        h_flex()
                            .items_center()
                            .gap(px(4.0))
                            .child(
                                Button::new("btn-confirm-drop-col-pop")
                                    .xsmall()
                                    .danger()
                                    .disabled(submitting)
                                    .label(if submitting {
                                        locale.btn_deleting()
                                    } else {
                                        locale.btn_confirm_delete()
                                    })
                                    .on_click(cx.listener(move |_state, _, window, cx| {
                                        let _ = ws_drop.update(cx, |ws, cx| {
                                            let _ = ws.drop_column(
                                                drop_col_name.clone(),
                                                window,
                                                cx,
                                            );
                                        });
                                    })),
                            )
                            .child(
                                Button::new("btn-cancel-drop-col-pop")
                                    .xsmall()
                                    .ghost()
                                    .disabled(submitting)
                                    .label(locale.btn_cancel())
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        let _ = ws_cancel_drop.update(cx, |ws, cx| {
                                            ws.set_edit_col_confirm_delete(false, cx);
                                        });
                                        cx.notify();
                                    })),
                            )
                            .into_any_element()
                    } else {
                        Button::new("btn-ask-drop-col-pop")
                            .xsmall()
                            .ghost()
                            .icon(IconName::Trash)
                            .on_click(cx.listener(move |_, _, _, cx| {
                                let _ = ws_ask_drop.update(cx, |ws, cx| {
                                    ws.set_edit_col_confirm_delete(true, cx);
                                });
                                cx.notify();
                            }))
                            .into_any_element()
                    }
                } else {
                    div().into_any_element()
                })
                .child(
                    h_flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            Button::new("btn-cancel-edit-col-pop")
                                .small()
                                .ghost()
                                .label(locale.btn_cancel())
                                .on_click(cx.listener(|state, _, window, cx| {
                                    state.dismiss(window, cx);
                                })),
                        )
                        .child(
                            Button::new("btn-submit-edit-col-pop")
                                .small()
                                .primary()
                                .disabled(submitting || formula_invalid)
                                .label(if submitting {
                                    locale.btn_saving()
                                } else {
                                    locale.btn_save()
                                })
                                .on_click(cx.listener(move |_state, _, window, cx| {
                                    let _ = ws_submit.update(cx, |ws, cx| {
                                        ws.submit_edit_column(window, cx);
                                    });
                                })),
                        ),
                ),
        )
        .into_any_element()
}
