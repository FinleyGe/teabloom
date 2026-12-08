use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex,
    input::Input,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, InteractiveElement as _, IntoElement, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, div, px,
};
use teabloom_core::{ColType, ViewType};

use crate::i18n::{Locale, current_locale};
use crate::sheets::{
    ActiveSheet, CreateTableForm, DraftColumnInput, PHYSICAL_COL_TYPES, RenameTableForm, ViewForm,
    ViewFormMode, col_type_label,
};
use crate::theme;

use super::WorkspaceView;

impl WorkspaceView {
    pub(super) fn render_active_sheet(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let sheet = self.active_sheet.as_ref()?;
        let locale = current_locale(cx);

        match sheet {
            ActiveSheet::CreateTable(form) => {
                Some(self.render_create_table_sheet(form, locale, cx))
            }
            ActiveSheet::RenameTable(form) => {
                Some(self.render_rename_table_sheet(form, locale, cx))
            }
            ActiveSheet::ViewForm(form) => Some(self.render_view_form_sheet(form, locale, cx)),
        }
    }

    fn render_create_table_sheet(
        &self,
        form: &CreateTableForm,
        locale: Locale,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let err_color = theme::error_color(theme.is_dark());
        let available_tables: Vec<String> = self.tables.iter().map(|t| t.name.clone()).collect();
        let tree_enabled = form.tree_enabled;
        let show_advanced = form.show_advanced;
        let submitting = form.submitting;
        let error_text = form.error.clone();
        let col_count = form.columns.len();

        let mut cols_list = v_flex().w_full().gap_2();
        for (idx, draft) in form.columns.iter().enumerate() {
            let cur_type = draft.col_type;
            let cur_ref = draft.ref_table.clone();
            let cur_stepper = draft.stepper;

            let mut type_pills = h_flex().flex_wrap().gap_1();
            for &ty in PHYSICAL_COL_TYPES {
                let selected = ty == cur_type;
                type_pills = type_pills.child(
                    div()
                        .id(("ct-type", idx * 16 + ty as usize))
                        .px_2()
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
                        .text_color(theme.foreground)
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(ActiveSheet::CreateTable(f)) = &mut this.active_sheet
                                && let Some(c) = f.columns.get_mut(idx)
                            {
                                c.col_type = ty;
                                cx.notify();
                            }
                        }))
                        .child(col_type_label(ty, locale)),
                );
            }

            let mut row_card = v_flex()
                .w_full()
                .p_2()
                .gap_2()
                .rounded(px(6.0))
                .border_1()
                .border_color(theme.border)
                .bg(theme.background)
                .child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .gap_2()
                        .child(div().flex_1().child(Input::new(&draft.title_input).small()))
                        .child(div().flex_1().child(Input::new(&draft.id_input).small()))
                        .when(col_count > 1, |el| {
                            el.child(
                                Button::new(("ct-rm-col", idx))
                                    .xsmall()
                                    .ghost()
                                    .label(locale.btn_delete())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(ActiveSheet::CreateTable(f)) =
                                            &mut this.active_sheet
                                            && f.columns.len() > 1
                                            && idx < f.columns.len()
                                        {
                                            f.columns.remove(idx);
                                            cx.notify();
                                        }
                                    })),
                            )
                        }),
                )
                .child(type_pills);

            if matches!(cur_type, ColType::SingleSelect | ColType::MultiSelect) {
                row_card = row_card.child(Input::new(&draft.choices_input).small());
            } else if cur_type == ColType::Reference {
                let mut ref_pills = h_flex().flex_wrap().items_center().gap_1().child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(locale.field_reference_target()),
                );
                for (t_idx, tname) in available_tables.iter().enumerate() {
                    let selected = cur_ref.as_deref() == Some(tname.as_str());
                    let t_c = tname.clone();
                    ref_pills = ref_pills.child(
                        div()
                            .id(("ct-ref", idx * 64 + t_idx))
                            .px_2()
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
                                theme.secondary.opacity(0.4)
                            })
                            .text_xs()
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(ActiveSheet::CreateTable(f)) = &mut this.active_sheet
                                    && let Some(c) = f.columns.get_mut(idx)
                                {
                                    c.ref_table = Some(t_c.clone());
                                    cx.notify();
                                }
                            }))
                            .child(tname.clone()),
                    );
                }
                row_card = row_card.child(ref_pills);
            } else if cur_type.is_numeric() {
                row_card = row_card.child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .child(
                            Checkbox::new(("ct-stepper", idx))
                                .checked(cur_stepper)
                                .on_click(cx.listener(move |this, next, _, cx| {
                                    if let Some(ActiveSheet::CreateTable(f)) =
                                        &mut this.active_sheet
                                        && let Some(c) = f.columns.get_mut(idx)
                                    {
                                        c.stepper = *next;
                                        cx.notify();
                                    }
                                })),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(locale.field_stepper()),
                        ),
                );
            }

            cols_list = cols_list.child(row_card);
        }

        v_flex()
            .w_full()
            .max_h(px(360.0))
            .id("sheet-create-table")
            .overflow_y_scroll()
            .p_3()
            .gap_3()
            .bg(theme.sidebar)
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child(locale.sheet_create_table_title()),
                    )
                    .child(
                        Button::new("btn-close-create-table")
                            .xsmall()
                            .ghost()
                            .label(locale.btn_close())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.close_sheet(cx);
                            })),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_2()
                    .child(
                        v_flex()
                            .flex_1()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(locale.field_display_name()),
                            )
                            .child(Input::new(&form.display_name_input).small()),
                    )
                    .when(show_advanced, |el| {
                        el.child(
                            v_flex()
                                .flex_1()
                                .gap_1()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(locale.field_table_id()),
                                )
                                .child(Input::new(&form.table_id_input).small()),
                        )
                    })
                    .child(
                        h_flex()
                            .pt_4()
                            .items_center()
                            .gap_2()
                            .child(
                                Checkbox::new("ct-tree-enabled")
                                    .checked(tree_enabled)
                                    .on_click(cx.listener(|this, next, _, cx| {
                                        if let Some(ActiveSheet::CreateTable(f)) =
                                            &mut this.active_sheet
                                        {
                                            f.tree_enabled = *next;
                                            cx.notify();
                                        }
                                    })),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.foreground)
                                    .child(locale.field_tree_hierarchy()),
                            ),
                    ),
            )
            .child(
                h_flex().items_center().justify_between().child(
                    Button::new("btn-ct-toggle-advanced")
                        .xsmall()
                        .ghost()
                        .icon(if show_advanced {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .label(if show_advanced {
                            locale.toggle_advanced_open()
                        } else {
                            locale.toggle_advanced_closed()
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(ActiveSheet::CreateTable(f)) = &mut this.active_sheet {
                                f.show_advanced = !f.show_advanced;
                                cx.notify();
                            }
                        })),
                ),
            )
            .when(show_advanced, |el| {
                el.child(
                    v_flex()
                        .w_full()
                        .gap_2()
                        .child(
                            h_flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(theme.muted_foreground)
                                        .child(locale.initial_columns_heading()),
                                )
                                .child(
                                    Button::new("btn-ct-add-col")
                                        .xsmall()
                                        .outline()
                                        .icon(IconName::Plus)
                                        .label(locale.btn_add_field())
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            let default_ref =
                                                this.tables.first().map(|t| t.name.clone());
                                            let draft = DraftColumnInput::new(
                                                "",
                                                "",
                                                ColType::Text,
                                                default_ref,
                                                window,
                                                cx,
                                            );
                                            if let Some(ActiveSheet::CreateTable(f)) =
                                                &mut this.active_sheet
                                            {
                                                f.columns.push(draft);
                                                cx.notify();
                                            }
                                        })),
                                ),
                        )
                        .child(cols_list),
                )
            })
            .when_some(error_text, |el, msg| {
                el.child(div().text_xs().text_color(err_color).child(msg))
            })
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("btn-submit-create-table")
                            .small()
                            .primary()
                            .loading(submitting)
                            .disabled(submitting)
                            .label(locale.btn_create_table())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_create_table(window, cx);
                            })),
                    )
                    .child(
                        Button::new("btn-cancel-create-table")
                            .small()
                            .ghost()
                            .label(locale.btn_cancel())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.close_sheet(cx);
                            })),
                    ),
            )
            .into_any_element()
    }

    fn render_rename_table_sheet(
        &self,
        form: &RenameTableForm,
        locale: Locale,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let err_color = theme::error_color(theme.is_dark());
        let table_name = form.table_name.clone();
        let tree_enabled = form.tree_enabled;
        let submitting = form.submitting;
        let error_text = form.error.clone();
        let can_delete_table = self.tables.len() > 1;
        let drop_name = table_name.clone();

        v_flex()
            .w_full()
            .p_3()
            .gap_2()
            .bg(theme.sidebar)
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child(locale.sheet_table_settings_title(&table_name)),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .when(can_delete_table, |el| {
                                el.child(
                                    Button::new("btn-rename-sheet-delete-table")
                                        .xsmall()
                                        .danger()
                                        .label(locale.menu_delete_table())
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.request_drop_table(drop_name.clone(), cx);
                                        })),
                                )
                            })
                            .child(
                                Button::new("btn-close-rename-table")
                                    .xsmall()
                                    .ghost()
                                    .label(locale.btn_close())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.close_sheet(cx);
                                    })),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&form.display_name_input).small()),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Checkbox::new("rt-tree-enabled")
                                    .checked(tree_enabled)
                                    .on_click(cx.listener(|this, next, _, cx| {
                                        if let Some(ActiveSheet::RenameTable(f)) =
                                            &mut this.active_sheet
                                        {
                                            f.tree_enabled = *next;
                                            cx.notify();
                                        }
                                    })),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.foreground)
                                    .child(locale.field_tree_hierarchy()),
                            ),
                    )
                    .child(
                        Button::new("btn-submit-rename-table")
                            .small()
                            .primary()
                            .loading(submitting)
                            .disabled(submitting)
                            .label(locale.btn_save())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_rename_table(window, cx);
                            })),
                    ),
            )
            .when_some(error_text, |el, msg| {
                el.child(div().text_xs().text_color(err_color).child(msg))
            })
            .into_any_element()
    }

    fn render_view_form_sheet(
        &self,
        form: &ViewForm,
        locale: Locale,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let err_color = theme::error_color(theme.is_dark());
        let is_create = matches!(form.mode, ViewFormMode::Create);
        let cur_type = form.view_type;
        let submitting = form.submitting;
        let error_text = form.error.clone();
        let tree_enabled = self
            .table_state
            .read(cx)
            .delegate()
            .snapshot
            .schema
            .tree_enabled;

        v_flex()
            .w_full()
            .p_3()
            .gap_2()
            .bg(theme.sidebar)
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child(if is_create {
                                locale.sheet_new_view_title()
                            } else {
                                locale.sheet_rename_view_title()
                            }),
                    )
                    .child(
                        Button::new("btn-close-view-form")
                            .xsmall()
                            .ghost()
                            .label(locale.btn_close())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.close_sheet(cx);
                            })),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&form.name_input).small()))
                    .when(tree_enabled, |el| {
                        el.child(
                            h_flex()
                                .gap_1()
                                .child(
                                    div()
                                        .id("vf-type-tree")
                                        .px_2()
                                        .py_1()
                                        .rounded(px(4.0))
                                        .border_1()
                                        .border_color(if cur_type == ViewType::TreeGrid {
                                            theme.primary
                                        } else {
                                            theme.border
                                        })
                                        .bg(if cur_type == ViewType::TreeGrid {
                                            theme.primary.opacity(0.12)
                                        } else {
                                            theme.background
                                        })
                                        .text_xs()
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let Some(ActiveSheet::ViewForm(f)) =
                                                &mut this.active_sheet
                                            {
                                                f.view_type = ViewType::TreeGrid;
                                                cx.notify();
                                            }
                                        }))
                                        .child(locale.view_type_tree()),
                                )
                                .child(
                                    div()
                                        .id("vf-type-flat")
                                        .px_2()
                                        .py_1()
                                        .rounded(px(4.0))
                                        .border_1()
                                        .border_color(if cur_type == ViewType::Grid {
                                            theme.primary
                                        } else {
                                            theme.border
                                        })
                                        .bg(if cur_type == ViewType::Grid {
                                            theme.primary.opacity(0.12)
                                        } else {
                                            theme.background
                                        })
                                        .text_xs()
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let Some(ActiveSheet::ViewForm(f)) =
                                                &mut this.active_sheet
                                            {
                                                f.view_type = ViewType::Grid;
                                                cx.notify();
                                            }
                                        }))
                                        .child(locale.view_type_flat()),
                                ),
                        )
                    })
                    .child(
                        Button::new("btn-submit-view-form")
                            .small()
                            .primary()
                            .loading(submitting)
                            .disabled(submitting)
                            .label(if is_create {
                                locale.btn_create_view()
                            } else {
                                locale.btn_save()
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_view_form(window, cx);
                            })),
                    ),
            )
            .when_some(error_text, |el, msg| {
                el.child(div().text_xs().text_color(err_color).child(msg))
            })
            .into_any_element()
    }
}
