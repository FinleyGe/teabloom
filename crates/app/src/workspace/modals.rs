use std::collections::HashMap;

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex,
    input::Input,
    menu::{DropdownMenu as _, PopupMenuItem},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, InteractiveElement as _, IntoElement, KeyDownEvent, MouseButton,
    ParentElement as _, StatefulInteractiveElement as _, Styled as _, div, hsla, px,
};
use teabloom_core::{
    ColType, DataFileFormat, ExportScope, IMPORT_MAX_DISPLAY_ERRORS, IMPORT_PREVIEW_SAMPLE_ROWS,
    ImportColumnTarget, ViewType,
};

use crate::i18n::{Locale, current_locale};
use crate::sheets::{
    ActiveSheet, CreateTableForm, DraftColumnInput, ExportTableForm, ImportTableForm,
    ADDABLE_COL_TYPES, RenameTableForm, ViewForm, ViewFormMode, col_type_label,
};
use crate::theme;

use super::{ToggleCommandPalette, WorkspaceView};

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
            // ViewForm & MarkdownFocus render as centered full-window modal overlays.
            ActiveSheet::ViewForm(_) | ActiveSheet::MarkdownFocus(_) => None,
            ActiveSheet::ExportTable(form) => {
                if form.table_name != self.active_table_name {
                    return None;
                }
                Some(self.render_export_table_sheet(form, locale, cx))
            }
            ActiveSheet::ImportTable(form) => {
                if form.table_name != self.active_table_name {
                    return None;
                }
                Some(self.render_import_table_sheet(form, locale, cx))
            }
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
            let cur_markdown = draft.markdown;

            let mut type_pills = h_flex().flex_wrap().gap_1();
            for &ty in ADDABLE_COL_TYPES {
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
            } else if cur_type == ColType::Text {
                row_card = row_card.child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .child(
                            Checkbox::new(("ct-markdown", idx))
                                .checked(cur_markdown)
                                .on_click(cx.listener(move |this, next, _, cx| {
                                    if let Some(ActiveSheet::CreateTable(f)) =
                                        &mut this.active_sheet
                                        && let Some(c) = f.columns.get_mut(idx)
                                    {
                                        c.markdown = *next;
                                        cx.notify();
                                    }
                                })),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(locale.field_enable_markdown()),
                        ),
                );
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
        let can_delete_table = !self.tables.is_empty();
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

    pub(super) fn render_markdown_focus_modal(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let Some(ActiveSheet::MarkdownFocus(form)) = &self.active_sheet else {
            return None;
        };
        if form.table_name != self.active_table_name {
            return None;
        }
        let locale = current_locale(cx);
        let theme = cx.theme().clone();
        let is_dark = theme.is_dark();
        let backdrop_bg = if is_dark {
            hsla(0.0, 0.0, 0.0, 0.58)
        } else {
            hsla(0.0, 0.0, 0.0, 0.30)
        };

        let (editor_mode, is_dirty, is_read_only) = {
            let ed = form.editor.read(cx);
            (ed.mode(), ed.is_dirty(), ed.is_read_only() || form.read_only)
        };
        let is_wysiwyg = editor_mode == crate::markdown_editor::MarkdownEditorMode::Wysiwyg;
        let row_title = form.row_title.clone();
        let col_display_name = form.col_display_name.clone();
        let editor = form.editor.clone();

        let (status_label, status_color) = if is_read_only {
            (locale.markdown_status_readonly(), theme.muted_foreground)
        } else if is_dirty {
            (
                locale.markdown_status_unsaved(),
                theme::warning_color(is_dark),
            )
        } else {
            (locale.markdown_status_saved(), theme::live_accent(is_dark))
        };

        Some(
            div()
                .id("markdown-focus-modal-backdrop")
                .key_context("TeabloomMarkdownFocusModal")
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .bg(backdrop_bg)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| {
                        cx.stop_propagation();
                        this.close_markdown_focus_modal(window, cx);
                    }),
                )
                .capture_action(cx.listener(
                    |this, _: &zorite_editor::Dismiss, window, cx| {
                        cx.stop_propagation();
                        this.close_markdown_focus_modal(window, cx);
                    },
                ))
                .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                    if ev.keystroke.key == "escape" {
                        cx.stop_propagation();
                        this.close_markdown_focus_modal(window, cx);
                    }
                }))
                .on_action(cx.listener(|_, _: &ToggleCommandPalette, _, cx| {
                    cx.stop_propagation();
                }))
                .child(
                    v_flex()
                        .id("markdown-focus-modal-card")
                        .w(px(780.0))
                        .max_w(gpui_kit::relative(0.92))
                        .h(px(620.0))
                        .max_h(gpui_kit::relative(0.86))
                        .rounded(px(10.0))
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.background)
                        .shadow_lg()
                        .overflow_hidden()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .child(
                            // Modal header: Row title · Column name | Save status | WYSIWYG/Source | Close
                            h_flex()
                                .w_full()
                                .px_4()
                                .py_3()
                                .border_b_1()
                                .border_color(theme.border)
                                .bg(theme.sidebar.opacity(0.45))
                                .items_center()
                                .justify_between()
                                .gap_3()
                                .child(
                                    h_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .items_center()
                                        .gap_2()
                                        .overflow_hidden()
                                        .child(
                                            Icon::new(IconName::FileText)
                                                .size(px(14.0))
                                                .flex_shrink_0()
                                                .text_color(theme.primary),
                                        )
                                        .child(
                                            div()
                                                .min_w_0()
                                                .overflow_hidden()
                                                .whitespace_nowrap()
                                                .text_ellipsis()
                                                .text_sm()
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(theme.foreground)
                                                .child(row_title),
                                        )
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child("·"),
                                        )
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .px(px(6.0))
                                                .py(px(1.5))
                                                .rounded(px(4.0))
                                                .bg(theme.secondary)
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child(col_display_name),
                                        ),
                                )
                                .child(
                                    h_flex()
                                        .flex_shrink_0()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div()
                                                .px(px(6.0))
                                                .py(px(2.0))
                                                .rounded(px(4.0))
                                                .bg(status_color.opacity(0.12))
                                                .text_xs()
                                                .text_color(status_color)
                                                .child(status_label),
                                        )
                                        .child(
                                            Button::new("btn-md-focus-mode-toggle")
                                                .xsmall()
                                                .outline()
                                                .icon(Icon::new(if is_wysiwyg {
                                                    IconName::Code
                                                } else {
                                                    IconName::Eye
                                                }))
                                                .label(if is_wysiwyg {
                                                    locale.markdown_mode_source()
                                                } else {
                                                    locale.markdown_mode_wysiwyg()
                                                })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.toggle_markdown_focus_mode(cx);
                                                })),
                                        )
                                        .child(
                                            Button::new("btn-md-focus-close")
                                                .xsmall()
                                                .ghost()
                                                .icon(IconName::Close)
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.close_markdown_focus_modal(window, cx);
                                                })),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .id("markdown-focus-modal-body")
                                .flex_1()
                                .min_h_0()
                                .w_full()
                                .overflow_y_scroll()
                                .p_4()
                                .bg(theme.background)
                                .child(editor),
                        )
                        .child(
                            h_flex()
                                .w_full()
                                .px_4()
                                .py_2()
                                .border_t_1()
                                .border_color(theme.border)
                                .bg(theme.sidebar.opacity(0.35))
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(locale.markdown_modal_esc_hint()),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(if is_wysiwyg {
                                            locale.markdown_mode_wysiwyg()
                                        } else {
                                            locale.markdown_mode_source()
                                        }),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }

    pub(super) fn render_view_form_modal(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let Some(ActiveSheet::ViewForm(form)) = &self.active_sheet else {
            return None;
        };
        let locale = current_locale(cx);
        let theme = cx.theme().clone();
        let is_dark = theme.is_dark();
        let err_color = theme::error_color(is_dark);
        let warn_color = theme::warning_color(is_dark);
        let backdrop_bg = if is_dark {
            hsla(0.0, 0.0, 0.0, 0.55)
        } else {
            hsla(0.0, 0.0, 0.0, 0.28)
        };
        let hover_card_bg = theme.secondary.opacity(0.6);

        let is_create = matches!(form.mode, ViewFormMode::Create);
        let cur_type = form.view_type;
        let submitting = form.submitting;
        let error_text = form.error.clone();
        let name_is_empty = form.name_input.read(cx).value().trim().is_empty();
        let select_columns = form.select_columns.clone();
        let date_columns = form.date_columns.clone();
        let kanban_blocked = cur_type == ViewType::Kanban && select_columns.is_empty();
        let gantt_blocked = cur_type == ViewType::Gantt && date_columns.is_empty();
        let submit_disabled = submitting || name_is_empty || kanban_blocked || gantt_blocked;

        let (tree_enabled, table_display) = {
            let schema = &self.table_state.read(cx).delegate().snapshot.schema;
            (schema.tree_enabled, schema.display_name.clone())
        };

        let render_type_card = |id: &'static str,
                                target: ViewType,
                                icon: IconName,
                                title: &'static str,
                                desc: &'static str,
                                disabled: bool,
                                cx: &mut Context<Self>| {
            let selected = cur_type == target;
            let border_col = if selected {
                theme.primary
            } else {
                theme.border
            };
            let bg_col = if selected {
                theme.primary.opacity(if is_dark { 0.16 } else { 0.10 })
            } else if disabled {
                theme.sidebar.opacity(0.6)
            } else {
                theme.background
            };
            let icon_col = if selected {
                theme.primary
            } else {
                theme.muted_foreground
            };

            v_flex()
                .id(id)
                .flex_1()
                .min_w_0()
                .p_3()
                .gap(px(4.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(border_col)
                .bg(bg_col)
                .when(!disabled, |el| el.cursor_pointer())
                .when(!disabled && !selected, |el| {
                    el.hover(move |s| s.bg(hover_card_bg))
                })
                .when(disabled, |el| el.opacity(0.5))
                .when(!disabled, |el| {
                    el.on_click(cx.listener(move |this, _, window, cx| {
                        this.select_view_form_type(target, window, cx);
                    }))
                })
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
                                .min_w_0()
                                .child(Icon::new(icon).size(px(15.0)).text_color(icon_col))
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(theme.foreground)
                                        .child(title),
                                ),
                        )
                        .child(
                            div()
                                .w(px(14.0))
                                .h(px(14.0))
                                .rounded_full()
                                .border_1()
                                .border_color(if selected {
                                    theme.primary
                                } else {
                                    theme.border
                                })
                                .flex()
                                .items_center()
                                .justify_center()
                                .when(selected, |dot| {
                                    dot.child(
                                        div()
                                            .w(px(6.0))
                                            .h(px(6.0))
                                            .rounded_full()
                                            .bg(theme.primary),
                                    )
                                }),
                        ),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(if disabled && target == ViewType::TreeGrid {
                            locale.view_type_tree_disabled_hint()
                        } else {
                            desc
                        }),
                )
        };

        let type_grid = v_flex()
            .w_full()
            .gap_2()
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .child(render_type_card(
                        "vf-type-tree",
                        ViewType::TreeGrid,
                        IconName::ListTree,
                        locale.view_type_tree(),
                        locale.view_type_desc(ViewType::TreeGrid),
                        !tree_enabled,
                        cx,
                    ))
                    .child(render_type_card(
                        "vf-type-flat",
                        ViewType::Grid,
                        IconName::Table2,
                        locale.view_type_flat(),
                        locale.view_type_desc(ViewType::Grid),
                        false,
                        cx,
                    )),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .child(render_type_card(
                        "vf-type-kanban",
                        ViewType::Kanban,
                        IconName::Kanban,
                        locale.view_type_kanban(),
                        locale.view_type_desc(ViewType::Kanban),
                        false,
                        cx,
                    ))
                    .child(render_type_card(
                        "vf-type-gantt",
                        ViewType::Gantt,
                        IconName::Calendar,
                        locale.view_type_gantt(),
                        locale.view_type_desc(ViewType::Gantt),
                        false,
                        cx,
                    )),
            );

        let config_panel = self.render_view_form_config_panel(form, locale, warn_color, cx);

        Some(
            div()
                .id("view-form-modal-backdrop")
                .key_context("TeabloomViewModal")
                .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                    this.handle_view_form_key_down(event, window, cx);
                }))
                .on_action(cx.listener(|_, _: &ToggleCommandPalette, _, cx| {
                    cx.stop_propagation();
                }))
                .absolute()
                .inset_0()
                .flex()
                .justify_center()
                .items_center()
                .p_4()
                .bg(backdrop_bg)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| {
                        cx.stop_propagation();
                        this.close_view_form_modal(window, cx);
                    }),
                )
                .child(
                    v_flex()
                        .id("view-form-modal-card")
                        .w(px(520.0))
                        .max_w_full()
                        .max_h(px(640.0))
                        .rounded(px(12.0))
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.background)
                        .shadow_lg()
                        .overflow_hidden()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        // Header
                        .child(
                            h_flex()
                                .w_full()
                                .px_5()
                                .py_4()
                                .items_center()
                                .justify_between()
                                .border_b_1()
                                .border_color(theme.border)
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_2()
                                        .min_w_0()
                                        .child(
                                            div()
                                                .text_base()
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(theme.foreground)
                                                .child(if is_create {
                                                    locale.sheet_new_view_title()
                                                } else {
                                                    locale.sheet_rename_view_title()
                                                }),
                                        )
                                        .when(!table_display.is_empty(), |el| {
                                            el.child(
                                                div()
                                                    .px(px(6.0))
                                                    .py(px(1.0))
                                                    .rounded(px(4.0))
                                                    .bg(theme.secondary)
                                                    .text_xs()
                                                    .text_color(theme.muted_foreground)
                                                    .child(table_display),
                                            )
                                        }),
                                )
                                .child(
                                    Button::new("btn-close-view-form")
                                        .xsmall()
                                        .ghost()
                                        .icon(IconName::Close)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.close_view_form_modal(window, cx);
                                        })),
                                ),
                        )
                        // Body
                        .child(
                            v_flex()
                                .id("view-form-modal-body")
                                .w_full()
                                .p_5()
                                .gap_4()
                                .overflow_y_scroll()
                                // View name input
                                .child(
                                    v_flex()
                                        .w_full()
                                        .gap(px(6.0))
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                .text_color(theme.muted_foreground)
                                                .child(locale.field_view_name()),
                                        )
                                        .child(Input::new(&form.name_input).small()),
                                )
                                // View type card grid
                                .child(
                                    v_flex()
                                        .w_full()
                                        .gap(px(6.0))
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                .text_color(theme.muted_foreground)
                                                .child(locale.field_view_type()),
                                        )
                                        .child(type_grid),
                                )
                                // Optional type-specific initial settings
                                .children(config_panel)
                                // Validation / server error
                                .when_some(error_text, |el, msg| {
                                    el.child(div().text_xs().text_color(err_color).child(msg))
                                }),
                        )
                        // Footer
                        .child(
                            h_flex()
                                .w_full()
                                .px_5()
                                .py_3()
                                .items_center()
                                .justify_between()
                                .border_t_1()
                                .border_color(theme.border)
                                .bg(theme.sidebar)
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(locale.view_form_keyboard_hint()),
                                )
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            Button::new("btn-cancel-view-form")
                                                .small()
                                                .ghost()
                                                .label(locale.btn_cancel())
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.close_view_form_modal(window, cx);
                                                })),
                                        )
                                        .child(
                                            Button::new("btn-submit-view-form")
                                                .small()
                                                .primary()
                                                .loading(submitting)
                                                .disabled(submit_disabled)
                                                .label(if is_create {
                                                    locale.btn_create_view()
                                                } else {
                                                    locale.btn_save()
                                                })
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.submit_view_form(window, cx);
                                                })),
                                        ),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }

    fn render_view_form_config_panel(
        &self,
        form: &ViewForm,
        locale: Locale,
        warn_color: gpui_kit::Hsla,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let theme = cx.theme().clone();
        let cur_type = form.view_type;
        let select_columns = form.select_columns.clone();
        let selected_group_by = form.kanban_group_by.clone();
        let date_columns = form.date_columns.clone();
        let selected_gantt_start = form.gantt_start_col.clone();
        let selected_gantt_end = form.gantt_end_col.clone();
        let selected_gantt_color = form.gantt_color_col.clone();

        if !matches!(cur_type, ViewType::Kanban | ViewType::Gantt) {
            return None;
        }

        let content: AnyElement = match cur_type {
            ViewType::Kanban => {
                if select_columns.is_empty() {
                    div()
                        .text_xs()
                        .text_color(warn_color)
                        .child(locale.kanban_no_select_columns())
                        .into_any_element()
                } else {
                    h_flex()
                        .w_full()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(locale.kanban_group_by_label()),
                        )
                        .children(select_columns.iter().enumerate().map(|(ix, (col_name, disp))| {
                            let is_sel = selected_group_by.as_deref() == Some(col_name.as_str());
                            let cn = col_name.clone();
                            div()
                                .id(("vf-kanban-col", ix))
                                .px_2()
                                .py(px(3.0))
                                .rounded(px(5.0))
                                .border_1()
                                .border_color(if is_sel { theme.primary } else { theme.border })
                                .bg(if is_sel {
                                    theme.primary.opacity(0.12)
                                } else {
                                    theme.background
                                })
                                .text_xs()
                                .text_color(if is_sel {
                                    theme.foreground
                                } else {
                                    theme.muted_foreground
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(ActiveSheet::ViewForm(f)) = &mut this.active_sheet {
                                        f.kanban_group_by = Some(cn.clone());
                                        f.error = None;
                                        cx.notify();
                                    }
                                }))
                                .child(disp.clone())
                        }))
                        .into_any_element()
                }
            }
            ViewType::Gantt => {
                if date_columns.is_empty() {
                    div()
                        .text_xs()
                        .text_color(warn_color)
                        .child(locale.gantt_no_date_columns())
                        .into_any_element()
                } else {
                    v_flex()
                        .w_full()
                        .gap_2()
                        .child(
                            h_flex()
                                .w_full()
                                .flex_wrap()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(locale.gantt_start_col_label()),
                                )
                                .children(date_columns.iter().enumerate().map(
                                    |(ix, (col_name, disp))| {
                                        let is_sel = selected_gantt_start.as_deref()
                                            == Some(col_name.as_str());
                                        let cn = col_name.clone();
                                        div()
                                            .id(("vf-gantt-start-col", ix))
                                            .px_2()
                                            .py(px(3.0))
                                            .rounded(px(5.0))
                                            .border_1()
                                            .border_color(if is_sel {
                                                theme.primary
                                            } else {
                                                theme.border
                                            })
                                            .bg(if is_sel {
                                                theme.primary.opacity(0.12)
                                            } else {
                                                theme.background
                                            })
                                            .text_xs()
                                            .text_color(if is_sel {
                                                theme.foreground
                                            } else {
                                                theme.muted_foreground
                                            })
                                            .cursor_pointer()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Some(ActiveSheet::ViewForm(f)) =
                                                    &mut this.active_sheet
                                                {
                                                    f.gantt_start_col = Some(cn.clone());
                                                    if f.gantt_end_col.as_deref()
                                                        == Some(cn.as_str())
                                                    {
                                                        f.gantt_end_col = None;
                                                    }
                                                    f.error = None;
                                                    cx.notify();
                                                }
                                            }))
                                            .child(disp.clone())
                                    },
                                )),
                        )
                        .child(
                            h_flex()
                                .w_full()
                                .flex_wrap()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(locale.gantt_end_col_label()),
                                )
                                .child({
                                    let is_none = selected_gantt_end.is_none();
                                    div()
                                        .id("vf-gantt-end-none")
                                        .px_2()
                                        .py(px(3.0))
                                        .rounded(px(5.0))
                                        .border_1()
                                        .border_color(if is_none {
                                            theme.primary
                                        } else {
                                            theme.border
                                        })
                                        .bg(if is_none {
                                            theme.primary.opacity(0.12)
                                        } else {
                                            theme.background
                                        })
                                        .text_xs()
                                        .text_color(if is_none {
                                            theme.foreground
                                        } else {
                                            theme.muted_foreground
                                        })
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let Some(ActiveSheet::ViewForm(f)) =
                                                &mut this.active_sheet
                                            {
                                                f.gantt_end_col = None;
                                                cx.notify();
                                            }
                                        }))
                                        .child(locale.gantt_end_col_none())
                                })
                                .children(date_columns.iter().enumerate().filter_map(
                                    |(ix, (col_name, disp))| {
                                        if selected_gantt_start.as_deref()
                                            == Some(col_name.as_str())
                                        {
                                            return None;
                                        }
                                        let is_sel = selected_gantt_end.as_deref()
                                            == Some(col_name.as_str());
                                        let cn = col_name.clone();
                                        Some(
                                            div()
                                                .id(("vf-gantt-end-col", ix))
                                                .px_2()
                                                .py(px(3.0))
                                                .rounded(px(5.0))
                                                .border_1()
                                                .border_color(if is_sel {
                                                    theme.primary
                                                } else {
                                                    theme.border
                                                })
                                                .bg(if is_sel {
                                                    theme.primary.opacity(0.12)
                                                } else {
                                                    theme.background
                                                })
                                                .text_xs()
                                                .text_color(if is_sel {
                                                    theme.foreground
                                                } else {
                                                    theme.muted_foreground
                                                })
                                                .cursor_pointer()
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if let Some(ActiveSheet::ViewForm(f)) =
                                                        &mut this.active_sheet
                                                    {
                                                        f.gantt_end_col = Some(cn.clone());
                                                        cx.notify();
                                                    }
                                                }))
                                                .child(disp.clone()),
                                        )
                                    },
                                )),
                        )
                        .when(!select_columns.is_empty(), |col_box| {
                            col_box.child(
                                h_flex()
                                    .w_full()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(locale.gantt_color_col_label()),
                                    )
                                    .child({
                                        let is_none = selected_gantt_color.is_none();
                                        div()
                                            .id("vf-gantt-color-none")
                                            .px_2()
                                            .py(px(3.0))
                                            .rounded(px(5.0))
                                            .border_1()
                                            .border_color(if is_none {
                                                theme.primary
                                            } else {
                                                theme.border
                                            })
                                            .bg(if is_none {
                                                theme.primary.opacity(0.12)
                                            } else {
                                                theme.background
                                            })
                                            .text_xs()
                                            .text_color(if is_none {
                                                theme.foreground
                                            } else {
                                                theme.muted_foreground
                                            })
                                            .cursor_pointer()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if let Some(ActiveSheet::ViewForm(f)) =
                                                    &mut this.active_sheet
                                                {
                                                    f.gantt_color_col = None;
                                                    cx.notify();
                                                }
                                            }))
                                            .child(locale.gantt_color_col_none())
                                    })
                                    .children(select_columns.iter().enumerate().map(
                                        |(ix, (col_name, disp))| {
                                            let is_sel = selected_gantt_color.as_deref()
                                                == Some(col_name.as_str());
                                            let cn = col_name.clone();
                                            div()
                                                .id(("vf-gantt-color-col", ix))
                                                .px_2()
                                                .py(px(3.0))
                                                .rounded(px(5.0))
                                                .border_1()
                                                .border_color(if is_sel {
                                                    theme.primary
                                                } else {
                                                    theme.border
                                                })
                                                .bg(if is_sel {
                                                    theme.primary.opacity(0.12)
                                                } else {
                                                    theme.background
                                                })
                                                .text_xs()
                                                .text_color(if is_sel {
                                                    theme.foreground
                                                } else {
                                                    theme.muted_foreground
                                                })
                                                .cursor_pointer()
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if let Some(ActiveSheet::ViewForm(f)) =
                                                        &mut this.active_sheet
                                                    {
                                                        f.gantt_color_col = Some(cn.clone());
                                                        cx.notify();
                                                    }
                                                }))
                                                .child(disp.clone())
                                        },
                                    )),
                            )
                        })
                        .into_any_element()
                }
            }
            ViewType::TreeGrid | ViewType::Grid => return None,
        };

        Some(
            v_flex()
                .w_full()
                .p_3()
                .gap_2()
                .rounded(px(8.0))
                .border_1()
                .border_color(theme.border)
                .bg(theme.sidebar)
                .child(
                    div()
                        .text_xs()
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(theme.muted_foreground)
                        .child(locale.view_config_section_title()),
                )
                .child(content)
                .into_any_element(),
        )
    }

    fn render_export_table_sheet(
        &self,
        form: &ExportTableForm,
        locale: Locale,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let err_color = theme::error_color(theme.is_dark());
        let (table_display, tree_enabled, visible_count, total_count) = {
            let snap = &self.table_state.read(cx).delegate().snapshot;
            (
                snap.schema.display_name.clone(),
                snap.schema.tree_enabled,
                if snap.is_grouped() {
                    snap.matched_count()
                } else {
                    snap.visible_count()
                },
                snap.total_rows(),
            )
        };
        let format = form.format;
        let scope = form.scope;
        let include_formulas = form.include_formulas;
        let include_hierarchy = form.include_hierarchy;
        let exclude_hidden_columns = form.exclude_hidden_columns;
        let submitting = form.submitting;
        let error_text = form.error.clone();

        v_flex()
            .w_full()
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
                            .child(locale.sheet_export_title(&table_display)),
                    )
                    .child(
                        Button::new("btn-close-export-sheet")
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
                    .flex_wrap()
                    .items_center()
                    .gap_4()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(theme.muted_foreground)
                                    .child(locale.export_format_label()),
                            )
                            .child(
                                div()
                                    .id("exp-fmt-csv")
                                    .px_2()
                                    .py_1()
                                    .rounded(px(4.0))
                                    .border_1()
                                    .border_color(if format == DataFileFormat::Csv {
                                        theme.primary
                                    } else {
                                        theme.border
                                    })
                                    .bg(if format == DataFileFormat::Csv {
                                        theme.primary.opacity(0.12)
                                    } else {
                                        theme.background
                                    })
                                    .text_xs()
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(ActiveSheet::ExportTable(f)) =
                                            &mut this.active_sheet
                                        {
                                            f.format = DataFileFormat::Csv;
                                            f.error = None;
                                            cx.notify();
                                        }
                                    }))
                                    .child(locale.export_format_csv()),
                            )
                            .child(
                                div()
                                    .id("exp-fmt-json")
                                    .px_2()
                                    .py_1()
                                    .rounded(px(4.0))
                                    .border_1()
                                    .border_color(if format == DataFileFormat::Json {
                                        theme.primary
                                    } else {
                                        theme.border
                                    })
                                    .bg(if format == DataFileFormat::Json {
                                        theme.primary.opacity(0.12)
                                    } else {
                                        theme.background
                                    })
                                    .text_xs()
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(ActiveSheet::ExportTable(f)) =
                                            &mut this.active_sheet
                                        {
                                            f.format = DataFileFormat::Json;
                                            f.error = None;
                                            cx.notify();
                                        }
                                    }))
                                    .child(locale.export_format_json()),
                            ),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(theme.muted_foreground)
                                    .child(locale.export_scope_label()),
                            )
                            .child(
                                div()
                                    .id("exp-scope-view")
                                    .px_2()
                                    .py_1()
                                    .rounded(px(4.0))
                                    .border_1()
                                    .border_color(if scope == ExportScope::CurrentView {
                                        theme.primary
                                    } else {
                                        theme.border
                                    })
                                    .bg(if scope == ExportScope::CurrentView {
                                        theme.primary.opacity(0.12)
                                    } else {
                                        theme.background
                                    })
                                    .text_xs()
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(ActiveSheet::ExportTable(f)) =
                                            &mut this.active_sheet
                                        {
                                            f.scope = ExportScope::CurrentView;
                                            cx.notify();
                                        }
                                    }))
                                    .child(locale.export_scope_current_view(visible_count)),
                            )
                            .child(
                                div()
                                    .id("exp-scope-all")
                                    .px_2()
                                    .py_1()
                                    .rounded(px(4.0))
                                    .border_1()
                                    .border_color(if scope == ExportScope::AllRows {
                                        theme.primary
                                    } else {
                                        theme.border
                                    })
                                    .bg(if scope == ExportScope::AllRows {
                                        theme.primary.opacity(0.12)
                                    } else {
                                        theme.background
                                    })
                                    .text_xs()
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(ActiveSheet::ExportTable(f)) =
                                            &mut this.active_sheet
                                        {
                                            f.scope = ExportScope::AllRows;
                                            cx.notify();
                                        }
                                    }))
                                    .child(locale.export_scope_all_rows(total_count)),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .flex_wrap()
                    .items_center()
                    .gap_4()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .text_color(theme.muted_foreground)
                            .child(locale.export_options_label()),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Checkbox::new("exp-opt-formulas")
                                    .checked(include_formulas)
                                    .on_click(cx.listener(|this, next, _, cx| {
                                        if let Some(ActiveSheet::ExportTable(f)) =
                                            &mut this.active_sheet
                                        {
                                            f.include_formulas = *next;
                                            cx.notify();
                                        }
                                    })),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.foreground)
                                    .child(locale.export_include_formulas()),
                            ),
                    )
                    .when(tree_enabled, |el| {
                        el.child(
                            h_flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    Checkbox::new("exp-opt-hierarchy")
                                        .checked(include_hierarchy)
                                        .on_click(cx.listener(|this, next, _, cx| {
                                            if let Some(ActiveSheet::ExportTable(f)) =
                                                &mut this.active_sheet
                                            {
                                                f.include_hierarchy = *next;
                                                cx.notify();
                                            }
                                        })),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.foreground)
                                        .child(locale.export_include_hierarchy()),
                                ),
                        )
                    })
                    .when(scope == ExportScope::CurrentView, |el| {
                        el.child(
                            h_flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    Checkbox::new("exp-opt-exclude-hidden")
                                        .checked(exclude_hidden_columns)
                                        .on_click(cx.listener(|this, next, _, cx| {
                                            if let Some(ActiveSheet::ExportTable(f)) =
                                                &mut this.active_sheet
                                            {
                                                f.exclude_hidden_columns = *next;
                                                cx.notify();
                                            }
                                        })),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.foreground)
                                        .child(locale.export_exclude_hidden_cols()),
                                ),
                        )
                    }),
            )
            .when_some(error_text, |el, msg| {
                el.child(div().text_xs().text_color(err_color).child(msg))
            })
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("btn-submit-export")
                            .small()
                            .primary()
                            .icon(IconName::Download)
                            .loading(submitting)
                            .disabled(submitting)
                            .label(if submitting {
                                locale.btn_exporting()
                            } else {
                                locale.btn_export_file()
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_export_table(window, cx);
                            })),
                    )
                    .child(
                        Button::new("btn-cancel-export")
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

    fn render_import_table_sheet(
        &self,
        form: &ImportTableForm,
        locale: Locale,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let is_dark = theme.is_dark();
        let err_color = theme::error_color(is_dark);
        let ok_color = theme::live_accent(is_dark);
        let schema = self.table_state.read(cx).delegate().snapshot.schema.clone();
        let ws_weak = cx.entity().downgrade();

        let writable_cols: Vec<(String, String)> = schema
            .columns
            .iter()
            .filter(|c| !c.is_virtual())
            .map(|c| (c.name.clone(), c.display_name.clone()))
            .collect();

        let mut target_counts: HashMap<ImportColumnTarget, usize> = HashMap::new();
        for m in &form.mapping.mappings {
            if m.target != ImportColumnTarget::Ignore {
                *target_counts.entry(m.target.clone()).or_insert(0) += 1;
            }
        }

        let restore_hierarchy = form.mapping.restore_hierarchy;
        let submitting = form.submitting;
        let can_commit = !submitting && form.report.plan.is_some();
        let total_rows = form.report.total_rows;
        let total_errors = form.report.total_error_count;
        let error_text = form.error.clone();
        let summary_text = locale.import_source_summary(
            &form.file_name,
            form.parsed.format.display_label(),
            form.parsed.rows.len(),
        );

        let mut mapping_rows = v_flex().w_full().gap_1();
        for m in &form.mapping.mappings {
            let src_idx = m.source_index;
            let sample = form
                .parsed
                .rows
                .first()
                .and_then(|r| r.cells.get(src_idx))
                .map(|c| c.preview_string())
                .unwrap_or_default();
            let sample_short: String = sample.chars().take(48).collect();
            let is_dup = m.target != ImportColumnTarget::Ignore
                && target_counts.get(&m.target).copied().unwrap_or(0) > 1;
            let target_label = match &m.target {
                ImportColumnTarget::Ignore => locale.import_target_ignore().to_string(),
                ImportColumnTarget::SourceId => locale.import_target_source_id().to_string(),
                ImportColumnTarget::SourceParentId => {
                    locale.import_target_source_parent_id().to_string()
                }
                ImportColumnTarget::Column(name) => schema
                    .column_by_name(name)
                    .map(|c| format!("{} ({})", c.display_name, c.name))
                    .unwrap_or_else(|| name.clone()),
            };

            let cols_for_menu = writable_cols.clone();
            let ws_m = ws_weak.clone();
            let cur_target = m.target.clone();
            let allow_hierarchy_targets = schema.tree_enabled && restore_hierarchy;

            let mut target_btn = Button::new(("imp-map-target", src_idx))
                .xsmall()
                .disabled(submitting)
                .label(target_label)
                .icon(IconName::ChevronDown);
            target_btn = if is_dup {
                target_btn.danger()
            } else if m.target == ImportColumnTarget::Ignore {
                target_btn.ghost()
            } else {
                target_btn.outline()
            };

            mapping_rows = mapping_rows.child(
                h_flex()
                    .w_full()
                    .px_2()
                    .py_1()
                    .gap_2()
                    .items_center()
                    .rounded(px(4.0))
                    .border_1()
                    .border_color(if is_dup { err_color } else { theme.border })
                    .bg(theme.background)
                    .child(
                        div()
                            .w(px(160.0))
                            .flex_shrink_0()
                            .text_xs()
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .truncate()
                            .child(m.source_header.clone()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .truncate()
                            .child(if sample_short.is_empty() {
                                "—".to_string()
                            } else {
                                sample_short
                            }),
                    )
                    .child(target_btn.dropdown_menu(move |mut menu, _window, _cx| {
                        let ws_ig = ws_m.clone();
                        menu = menu.item(
                            PopupMenuItem::new(locale.import_target_ignore())
                                .checked(cur_target == ImportColumnTarget::Ignore)
                                .on_click(move |_, _window, cx| {
                                    let _ = ws_ig.update(cx, |ws, cx| {
                                        ws.set_import_column_target(
                                            src_idx,
                                            ImportColumnTarget::Ignore,
                                            cx,
                                        );
                                    });
                                }),
                        );
                        if allow_hierarchy_targets {
                            let ws_id = ws_m.clone();
                            let ws_pid = ws_m.clone();
                            menu = menu
                                .separator()
                                .item(
                                    PopupMenuItem::new(locale.import_target_source_id())
                                        .checked(cur_target == ImportColumnTarget::SourceId)
                                        .on_click(move |_, _window, cx| {
                                            let _ = ws_id.update(cx, |ws, cx| {
                                                ws.set_import_column_target(
                                                    src_idx,
                                                    ImportColumnTarget::SourceId,
                                                    cx,
                                                );
                                            });
                                        }),
                                )
                                .item(
                                    PopupMenuItem::new(locale.import_target_source_parent_id())
                                        .checked(cur_target == ImportColumnTarget::SourceParentId)
                                        .on_click(move |_, _window, cx| {
                                            let _ = ws_pid.update(cx, |ws, cx| {
                                                ws.set_import_column_target(
                                                    src_idx,
                                                    ImportColumnTarget::SourceParentId,
                                                    cx,
                                                );
                                            });
                                        }),
                                );
                        }
                        menu = menu.separator();
                        for (col_name, col_display) in &cols_for_menu {
                            let ws_c = ws_m.clone();
                            let cn = col_name.clone();
                            let is_sel = cur_target == ImportColumnTarget::Column(col_name.clone());
                            menu = menu.item(
                                PopupMenuItem::new(format!("{col_display} ({col_name})"))
                                    .checked(is_sel)
                                    .on_click(move |_, _window, cx| {
                                        let _ = ws_c.update(cx, |ws, cx| {
                                            ws.set_import_column_target(
                                                src_idx,
                                                ImportColumnTarget::Column(cn.clone()),
                                                cx,
                                            );
                                        });
                                    }),
                            );
                        }
                        menu
                    })),
            );
        }

        // First 5 rows sample preview table
        let preview_count = form.parsed.rows.len().min(IMPORT_PREVIEW_SAMPLE_ROWS);
        let mut preview_header_row = h_flex()
            .gap_2()
            .px_2()
            .py_1()
            .bg(theme.secondary)
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .w(px(48.0))
                    .flex_shrink_0()
                    .text_xs()
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(theme.muted_foreground)
                    .child(locale.import_preview_line_col()),
            );
        for hdr in &form.parsed.headers {
            preview_header_row = preview_header_row.child(
                div()
                    .w(px(120.0))
                    .flex_shrink_0()
                    .text_xs()
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .truncate()
                    .child(hdr.clone()),
            );
        }

        let mut preview_table = v_flex()
            .rounded(px(4.0))
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .child(preview_header_row);
        for row in form.parsed.rows.iter().take(preview_count) {
            let mut r_el = h_flex()
                .gap_2()
                .px_2()
                .py(px(3.0))
                .border_b_1()
                .border_color(theme.border.opacity(0.5))
                .child(
                    div()
                        .w(px(48.0))
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(row.source_line.to_string()),
                );
            for cell in &row.cells {
                let text: String = cell.preview_string().chars().take(40).collect();
                r_el = r_el.child(
                    div()
                        .w(px(120.0))
                        .flex_shrink_0()
                        .text_xs()
                        .truncate()
                        .child(if text.is_empty() {
                            "—".to_string()
                        } else {
                            text
                        }),
                );
            }
            preview_table = preview_table.child(r_el);
        }

        // Validation status box (1A strict blocking)
        let validation_box: AnyElement = if total_errors == 0 && form.report.plan.is_some() {
            div()
                .w_full()
                .px_2()
                .py_2()
                .rounded(px(6.0))
                .border_1()
                .border_color(ok_color.opacity(0.4))
                .bg(ok_color.opacity(0.10))
                .text_xs()
                .text_color(theme.foreground)
                .child(locale.import_validation_ready(total_rows))
                .into_any_element()
        } else {
            let displayed = form.report.errors.len().min(IMPORT_MAX_DISPLAY_ERRORS);
            let remaining = total_errors.saturating_sub(displayed);
            let mut err_list = v_flex()
                .id("imp-error-list")
                .w_full()
                .max_h(px(130.0))
                .overflow_y_scroll()
                .gap_1();
            for err in form.report.errors.iter().take(displayed) {
                err_list = err_list.child(
                    div()
                        .text_xs()
                        .text_color(err_color)
                        .child(format!("• {}", locale.format_import_error(err))),
                );
            }
            if remaining > 0 {
                err_list = err_list.child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(locale.import_errors_more(remaining)),
                );
            }
            v_flex()
                .w_full()
                .px_2()
                .py_2()
                .gap_1()
                .rounded(px(6.0))
                .border_1()
                .border_color(err_color.opacity(0.4))
                .bg(err_color.opacity(0.10))
                .child(
                    div()
                        .text_xs()
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(err_color)
                        .child(locale.import_validation_blocked(total_errors)),
                )
                .child(err_list)
                .into_any_element()
        };

        v_flex()
            .id("sheet-import-table")
            .w_full()
            .max_h(px(460.0))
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
                    .gap_2()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .min_w_0()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child(locale.sheet_import_title(&schema.display_name)),
                            )
                            .child(
                                div()
                                    .px_2()
                                    .py(px(2.0))
                                    .rounded(px(4.0))
                                    .bg(theme.secondary)
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .truncate()
                                    .child(summary_text),
                            ),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1()
                            .child(
                                Button::new("btn-import-choose-file")
                                    .xsmall()
                                    .outline()
                                    .disabled(submitting)
                                    .label(locale.import_choose_another_file())
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.trigger_import_file_picker(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("btn-close-import-sheet")
                                    .xsmall()
                                    .ghost()
                                    .label(locale.btn_close())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.close_sheet(cx);
                                    })),
                            ),
                    ),
            )
            .when(schema.tree_enabled, |el| {
                el.child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .child(
                            Checkbox::new("imp-restore-hierarchy")
                                .checked(restore_hierarchy)
                                .disabled(submitting)
                                .on_click(cx.listener(|this, next, _, cx| {
                                    this.set_import_restore_hierarchy(*next, cx);
                                })),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.foreground)
                                .child(locale.import_restore_hierarchy()),
                        ),
                )
            })
            .child(
                v_flex()
                    .w_full()
                    .gap_1()
                    .child(
                        div()
                            .w_full()
                            .text_xs()
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .text_color(theme.muted_foreground)
                            .child(locale.import_mapping_heading()),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .px_2()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .w(px(160.0))
                                    .flex_shrink_0()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(theme.muted_foreground)
                                    .child(locale.import_source_col()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(theme.muted_foreground)
                                    .child(locale.import_sample_value()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(theme.muted_foreground)
                                    .child(locale.import_target_col()),
                            ),
                    )
                    .child(mapping_rows),
            )
            .child(
                v_flex()
                    .w_full()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .text_color(theme.muted_foreground)
                            .child(locale.import_preview_heading(preview_count, total_rows)),
                    )
                    .child(
                        div()
                            .id("imp-preview-scroll")
                            .w_full()
                            .overflow_x_scroll()
                            .child(preview_table),
                    ),
            )
            .child(validation_box)
            .when_some(error_text, |el, msg| {
                el.child(div().text_xs().text_color(err_color).child(msg))
            })
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("btn-submit-import")
                            .small()
                            .primary()
                            .icon(IconName::Upload)
                            .loading(submitting)
                            .disabled(!can_commit)
                            .label(if submitting {
                                locale.btn_importing().to_string()
                            } else {
                                locale.btn_import_rows(total_rows)
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_import_table(window, cx);
                            })),
                    )
                    .child(
                        Button::new("btn-cancel-import")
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
}
