use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex,
    input::Input,
    popover::PopoverState,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, WeakEntity, Window, div, px,
};
use teabloom_core::ColType;

use crate::i18n::{Locale, current_locale};
use crate::sheets::{PHYSICAL_COL_TYPES, col_type_label};
use crate::theme;
use crate::workspace::WorkspaceView;

use super::icon_for_col_type;

fn render_col_type_grid(
    id_prefix: &'static str,
    cur_type: ColType,
    locale: Locale,
    on_select: impl Fn(ColType, &mut Window, &mut Context<PopoverState>) + Clone + 'static,
    cx: &mut Context<PopoverState>,
) -> AnyElement {
    let theme = cx.theme().clone();
    let mut grid = v_flex().w_full().gap(px(5.0));
    for pair in PHYSICAL_COL_TYPES.chunks(2) {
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
        cur_type,
        cur_ref,
        cur_stepper,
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
            form.col_type,
            form.ref_table.clone(),
            form.stepper,
            form.submitting,
            form.error.clone(),
            ws_ref.available_table_names(),
        )
    };

    let theme = cx.theme().clone();
    let is_dark = theme.is_dark();
    let locale = current_locale(cx);
    let err_color = theme::error_color(is_dark);

    let ws_type = ws.clone();
    let type_grid = render_col_type_grid(
        "qac-pop-type",
        cur_type,
        locale,
        move |ty, _window, cx| {
            let _ = ws_type.update(cx, |ws, cx| ws.set_quick_add_col_type(ty, cx));
            cx.notify();
        },
        cx,
    );

    let ws_stepper = ws.clone();
    let ws_submit = ws.clone();

    v_flex()
        .w_full()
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
        .when_some(error_text, |el, msg| {
            el.child(div().text_xs().text_color(err_color).child(msg))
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
                    Button::new("btn-cancel-qac-pop")
                        .xsmall()
                        .ghost()
                        .label(locale.btn_cancel())
                        .on_click(cx.listener(|state, _, window, cx| {
                            state.dismiss(window, cx);
                        })),
                )
                .child(
                    Button::new("btn-submit-qac-pop")
                        .xsmall()
                        .primary()
                        .loading(submitting)
                        .disabled(submitting)
                        .label(locale.pick("Add", "添加"))
                        .on_click(cx.listener(move |_state, _, window, cx| {
                            let _ = ws_submit.update(cx, |ws, cx| {
                                ws.submit_quick_add_column(window, cx);
                            });
                            cx.notify();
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
        display_name_input,
        choices_input,
        unit_input,
        cur_type,
        cur_ref,
        cur_stepper,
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
            form.display_name_input.clone(),
            form.choices_input.clone(),
            form.unit_input.clone(),
            form.col_type,
            form.ref_table.clone(),
            form.stepper,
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
    let type_changed = !is_formula && cur_type != original_type;

    let ws_type = ws.clone();
    let type_grid = if !is_formula {
        Some(render_col_type_grid(
            "ec-pop-type",
            cur_type,
            locale,
            move |ty, _window, cx| {
                let _ = ws_type.update(cx, |ws, cx| ws.set_edit_col_type(ty, cx));
                cx.notify();
            },
            cx,
        ))
    } else {
        None
    };

    let ws_stepper = ws.clone();
    let ws_submit = ws.clone();
    let ws_drop = ws.clone();
    let ws_ask_drop = ws.clone();
    let ws_cancel_drop = ws.clone();
    let drop_col_name = col_name.clone();

    v_flex()
        .w_full()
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
            el.child(div().text_xs().text_color(warn_color).child(msg))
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
                                "Formula column: edit the JS expression in Formulas; display name and unit can be updated here.",
                                "公式列：请在「公式」面板编辑表达式，此处可修改列名与单位。",
                            )),
                    )
                    .child(Input::new(&unit_input).small()),
            )
        })
        .when(
            !is_formula && matches!(cur_type, ColType::SingleSelect | ColType::MultiSelect),
            |el| el.child(Input::new(&choices_input).small()),
        )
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
        .when_some(error_text, |el, msg| {
            el.child(div().text_xs().text_color(err_color).child(msg))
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
                                    .label(locale.btn_confirm_delete())
                                    .on_click(cx.listener(move |_state, _, window, cx| {
                                        let _ = ws_drop.update(cx, |ws, cx| {
                                            let _ = ws.drop_column(
                                                drop_col_name.clone(),
                                                window,
                                                cx,
                                            );
                                        });
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("btn-cancel-drop-col-pop")
                                    .xsmall()
                                    .ghost()
                                    .label(locale.btn_cancel())
                                    .on_click(cx.listener(move |_state, _, _, cx| {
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
                            .label(locale.col_menu_delete())
                            .on_click(cx.listener(move |_state, _, _, cx| {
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
                                .xsmall()
                                .ghost()
                                .label(locale.btn_cancel())
                                .on_click(cx.listener(|state, _, window, cx| {
                                    state.dismiss(window, cx);
                                })),
                        )
                        .child(
                            Button::new("btn-submit-edit-col-pop")
                                .xsmall()
                                .primary()
                                .loading(submitting)
                                .disabled(submitting)
                                .label(locale.btn_save())
                                .on_click(cx.listener(move |_state, _, window, cx| {
                                    let _ = ws_submit.update(cx, |ws, cx| {
                                        ws.submit_edit_column(window, cx);
                                    });
                                    cx.notify();
                                })),
                        ),
                ),
        )
        .into_any_element()
}
