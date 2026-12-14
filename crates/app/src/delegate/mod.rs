mod column_popovers;

use std::collections::{HashMap, HashSet};

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex,
    input::{Input, InputState},
    menu::{DropdownMenu as _, PopupMenuItem},
    popover::Popover,
    table::{Column, ColumnSort, TableDelegate, TableState},
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Anchor, AnyElement, App, Context, Entity, Focusable as _, InteractiveElement as _, IntoElement,
    MouseButton, ParentElement as _, Pixels, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, WeakEntity, Window, div, px,
};
use teabloom_core::{
    CellValue, ColType, ColumnSchema, RefTableIndex, RowId, SortDirection, SortSpec, TableSchema,
    TableSnapshot,
};

use crate::i18n::current_locale;
use crate::theme;
use crate::workspace::WorkspaceView;

use column_popovers::{render_edit_col_popover, render_quick_add_col_popover};

pub struct ActiveEdit {
    pub row_id: RowId,
    pub col_name: String,
    pub original_value: CellValue,
    pub input: Option<Entity<InputState>>,
    pub _subscriptions: Vec<Subscription>,
}

pub struct ActiveHeaderEdit {
    pub col_name: String,
    pub original_display_name: String,
    pub input: Entity<InputState>,
    pub _subscriptions: Vec<Subscription>,
}

pub struct TreeGridDelegate {
    pub snapshot: TableSnapshot,
    pub ref_index: RefTableIndex,
    pub ref_schemas: HashMap<String, TableSchema>,
    pub active_edit: Option<ActiveEdit>,
    pub active_header_edit: Option<ActiveHeaderEdit>,
    pub selected_rows: HashSet<RowId>,
    hidden_columns: HashSet<String>,
    column_order: Vec<String>,
    visible_col_indices: Vec<usize>,
    read_only: bool,
    show_add_column: bool,
    workspace: WeakEntity<WorkspaceView>,
}

impl TreeGridDelegate {
    pub fn new(
        snapshot: TableSnapshot,
        ref_index: RefTableIndex,
        ref_schemas: HashMap<String, TableSchema>,
        workspace: WeakEntity<WorkspaceView>,
    ) -> Self {
        let mut delegate = Self {
            snapshot,
            ref_index,
            ref_schemas,
            active_edit: None,
            active_header_edit: None,
            selected_rows: HashSet::new(),
            hidden_columns: HashSet::new(),
            column_order: Vec::new(),
            visible_col_indices: Vec::new(),
            read_only: false,
            show_add_column: false,
            workspace,
        };
        delegate.rebuild_visible_columns();
        delegate
    }

    pub fn set_selected_rows(&mut self, rows: HashSet<RowId>) {
        self.selected_rows = rows;
    }

    pub fn set_snapshot(
        &mut self,
        snapshot: TableSnapshot,
        ref_index: RefTableIndex,
        ref_schemas: HashMap<String, TableSchema>,
    ) {
        self.active_edit = None;
        self.active_header_edit = None;
        self.snapshot = snapshot;
        self.ref_index = ref_index;
        self.ref_schemas = ref_schemas;
        self.rebuild_visible_columns();
    }

    pub fn set_view_projection(
        &mut self,
        hidden_columns: &[String],
        column_order: &[String],
        read_only: bool,
    ) {
        self.hidden_columns = hidden_columns.iter().cloned().collect();
        self.column_order = column_order.to_vec();
        self.read_only = read_only;
        self.rebuild_visible_columns();
    }

    pub fn set_read_only(&mut self, read_only: bool) {
        self.read_only = read_only;
        self.show_add_column = !read_only && !self.snapshot.schema.columns.is_empty();
    }

    pub fn rebuild_visible_columns(&mut self) {
        let cols = &self.snapshot.schema.columns;
        let mut indices = Vec::with_capacity(cols.len());
        let mut added = HashSet::with_capacity(cols.len());

        // First add explicitly ordered columns that exist and are not hidden.
        for name in &self.column_order {
            if self.hidden_columns.contains(name) {
                continue;
            }
            if let Some(pos) = cols.iter().position(|c| &c.name == name)
                && added.insert(pos)
            {
                indices.push(pos);
            }
        }
        // Then append remaining visible columns in schema order.
        for (pos, col) in cols.iter().enumerate() {
            if !self.hidden_columns.contains(&col.name) && added.insert(pos) {
                indices.push(pos);
            }
        }
        // Always keep at least the first column visible if the schema has any columns.
        if indices.is_empty() && !cols.is_empty() {
            indices.push(0);
        }

        self.visible_col_indices = indices;
        self.show_add_column = !self.read_only && !cols.is_empty();
    }

    pub fn has_selection_col(&self) -> bool {
        !self.snapshot.schema.columns.is_empty()
    }

    pub fn data_col_offset(&self) -> usize {
        usize::from(self.has_selection_col())
    }

    pub fn is_selection_col(&self, col_ix: usize) -> bool {
        self.has_selection_col() && col_ix == 0
    }

    pub fn is_primary_data_col(&self, col_ix: usize) -> bool {
        self.has_selection_col() && col_ix == self.data_col_offset()
    }

    pub fn visible_column(&self, col_ix: usize) -> Option<&ColumnSchema> {
        let data_ix = col_ix.checked_sub(self.data_col_offset())?;
        let &schema_ix = self.visible_col_indices.get(data_ix)?;
        self.snapshot.schema.columns.get(schema_ix)
    }

    pub fn is_add_column_slot(&self, col_ix: usize) -> bool {
        self.show_add_column && col_ix == self.data_col_offset() + self.visible_col_indices.len()
    }

    pub fn is_editing_cell(&self, row_id: RowId, col_name: &str) -> bool {
        self.active_edit
            .as_ref()
            .is_some_and(|e| e.row_id == row_id && e.col_name == col_name)
    }

    pub fn is_editing(&self) -> bool {
        self.active_edit.is_some() || self.active_header_edit.is_some()
    }

    /// Resolve a `ColType::Reference` row ID to its display label using `RefTableIndex`.
    pub fn reference_display_label(&self, col: &ColumnSchema, target_id: RowId) -> String {
        self.ref_index
            .display_label_for(col, target_id, Some(&self.ref_schemas))
            .unwrap_or_else(|| format!("#{target_id}"))
    }

    /// Return sorted `(row_id, display_label)` options for a `ColType::Reference` column.
    pub fn reference_choices(&self, col: &ColumnSchema) -> Vec<(RowId, String)> {
        let Some(ref_table) = col.options.ref_table.as_deref() else {
            return Vec::new();
        };
        let Some(rows_map) = self.ref_index.tables.get(ref_table) else {
            return Vec::new();
        };
        let mut items: Vec<(RowId, String)> = rows_map
            .keys()
            .copied()
            .map(|id| (id, self.reference_display_label(col, id)))
            .collect();
        items.sort_by_key(|(id, _)| *id);
        items
    }

    fn render_cell_display(
        &self,
        row_id: RowId,
        col: &ColumnSchema,
        value: &CellValue,
        is_context_ancestor: bool,
        cx: &mut Context<TableState<Self>>,
    ) -> AnyElement {
        let theme = cx.theme();
        let is_dark = theme.is_dark();
        let workspace = self.workspace.clone();
        let col_name = col.name.clone();

        // Any formula error renders as a compact quiet error badge.
        if let CellValue::Error(err) = value {
            let err_fg = theme::error_color(is_dark);
            return div()
                .px(px(6.0))
                .py(px(1.0))
                .rounded(px(4.0))
                .bg(err_fg.opacity(0.11))
                .text_color(err_fg)
                .text_xs()
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .child(err.badge().to_string())
                .into_any_element();
        }

        if col.is_formula || col.col_type == ColType::Formula {
            let formatted = format_formula_display(value, col.options.unit.as_deref());
            if formatted.is_empty() {
                return div()
                    .w_full()
                    .text_right()
                    .text_xs()
                    .text_color(theme.muted_foreground.opacity(0.5))
                    .child("—")
                    .into_any_element();
            }
            let is_numeric = matches!(value, CellValue::Integer(_) | CellValue::Number(_));
            let color = if is_context_ancestor {
                theme.muted_foreground
            } else {
                theme::live_accent(is_dark)
            };
            let mut el = div()
                .w_full()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_sm()
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .text_color(color);
            if is_numeric {
                el = el.text_right();
            }
            return el.child(formatted).into_any_element();
        }

        match col.col_type {
            ColType::Boolean => {
                let checked = matches!(value, CellValue::Boolean(true));
                h_flex()
                    .w_full()
                    .h_full()
                    .items_center()
                    .justify_center()
                    .child(
                        Checkbox::new(("cell-chk", (row_id as usize) * 131 + col.id as usize))
                            .checked(checked)
                            .on_click(move |next_checked, window, cx| {
                                let next_val = CellValue::Boolean(*next_checked);
                                let _ = workspace.update(cx, |ws, cx| {
                                    ws.commit_cell_value(
                                        row_id,
                                        col_name.clone(),
                                        next_val,
                                        window,
                                        cx,
                                    );
                                });
                            }),
                    )
                    .into_any_element()
            }
            ColType::Reference => {
                let Some(target_id) = value.as_row_id() else {
                    return div()
                        .text_xs()
                        .text_color(theme.muted_foreground.opacity(0.5))
                        .child("—")
                        .into_any_element();
                };
                let label = self.reference_display_label(col, target_id);
                h_flex()
                    .items_center()
                    .gap(px(4.0))
                    .px(px(6.0))
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .bg(theme.secondary)
                    .text_color(theme.foreground)
                    .text_xs()
                    .line_height(px(16.0))
                    .overflow_hidden()
                    .child(
                        Icon::new(IconName::ArrowUpRight)
                            .size(px(11.0))
                            .text_color(theme.muted_foreground),
                    )
                    .child(
                        div()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(label),
                    )
                    .into_any_element()
            }
            ColType::SingleSelect => {
                let text = value.display_string();
                if text.is_empty() {
                    return div()
                        .text_xs()
                        .text_color(theme.muted_foreground.opacity(0.5))
                        .child("—")
                        .into_any_element();
                }
                let color_name = col
                    .options
                    .choices
                    .iter()
                    .find(|c| c.value == text)
                    .and_then(|c| c.color.as_deref());
                let (dot, bg, fg) = theme::tag_colors(color_name, is_dark);
                h_flex()
                    .items_center()
                    .gap(px(6.0))
                    .px(px(8.0))
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .bg(bg)
                    .text_color(fg)
                    .text_xs()
                    .line_height(px(16.0))
                    .child(div().w(px(6.0)).h(px(6.0)).rounded_full().bg(dot))
                    .child(text)
                    .into_any_element()
            }
            ColType::MultiSelect => {
                let items = match value {
                    CellValue::MultiSelect(v) => v.as_slice(),
                    _ => &[],
                };
                if items.is_empty() {
                    return div()
                        .text_xs()
                        .text_color(theme.muted_foreground.opacity(0.5))
                        .child("—")
                        .into_any_element();
                }
                let mut row = h_flex().gap_1().overflow_hidden();
                for tag in items.iter().take(4) {
                    row = row.child(
                        div()
                            .px(px(6.0))
                            .py(px(1.0))
                            .rounded(px(4.0))
                            .bg(theme.secondary)
                            .text_color(theme.secondary_foreground)
                            .text_xs()
                            .line_height(px(15.0))
                            .child(tag.clone()),
                    );
                }
                if items.len() > 4 {
                    row = row.child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!("+{}", items.len() - 4)),
                    );
                }
                row.into_any_element()
            }
            ColType::Integer | ColType::Number => {
                let text = value.display_string();
                let is_stepper = col.options.stepper || col.name == "qty";
                let base_color = if is_context_ancestor {
                    theme.muted_foreground
                } else {
                    theme.foreground
                };

                if is_stepper {
                    let ws_dec = self.workspace.clone();
                    let ws_inc = self.workspace.clone();
                    let col_dec = col.name.clone();
                    let col_inc = col.name.clone();
                    h_flex()
                        .w_full()
                        .justify_end()
                        .items_center()
                        .gap_1()
                        .child(
                            div()
                                .id(("qty-dec", row_id as usize))
                                .px(px(4.0))
                                .rounded(px(3.0))
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .hover(|s| s.bg(theme.secondary).text_color(theme.foreground))
                                .cursor_pointer()
                                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                                    cx.stop_propagation();
                                    let _ = ws_dec.update(cx, |ws, cx| {
                                        ws.adjust_numeric_cell(
                                            row_id,
                                            col_dec.clone(),
                                            -1.0,
                                            Some(0.0),
                                            window,
                                            cx,
                                        );
                                    });
                                })
                                .child("−"),
                        )
                        .child(
                            div()
                                .min_w(px(32.0))
                                .text_right()
                                .text_sm()
                                .text_color(base_color)
                                .child(if text.is_empty() {
                                    "0".to_string()
                                } else {
                                    text
                                }),
                        )
                        .child(
                            div()
                                .id(("qty-inc", row_id as usize))
                                .px(px(4.0))
                                .rounded(px(3.0))
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .hover(|s| s.bg(theme.secondary).text_color(theme.foreground))
                                .cursor_pointer()
                                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                                    cx.stop_propagation();
                                    let _ = ws_inc.update(cx, |ws, cx| {
                                        ws.adjust_numeric_cell(
                                            row_id,
                                            col_inc.clone(),
                                            1.0,
                                            Some(0.0),
                                            window,
                                            cx,
                                        );
                                    });
                                })
                                .child("+"),
                        )
                        .into_any_element()
                } else {
                    div()
                        .w_full()
                        .text_right()
                        .text_sm()
                        .text_color(base_color)
                        .child(text)
                        .into_any_element()
                }
            }
            ColType::Date | ColType::Text | ColType::Formula => {
                let text = value.display_string();
                let color = if is_context_ancestor {
                    theme.muted_foreground
                } else {
                    theme.foreground
                };
                div()
                    .w_full()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_sm()
                    .text_color(color)
                    .child(text)
                    .into_any_element()
            }
        }
    }

    fn render_inline_editor(
        &self,
        edit: &ActiveEdit,
        col: &ColumnSchema,
        cx: &mut Context<TableState<Self>>,
    ) -> AnyElement {
        if col.col_type == ColType::SingleSelect && !col.options.choices.is_empty() {
            let row_id = edit.row_id;
            let col_name = edit.col_name.clone();
            let current = edit.original_value.display_string();
            let is_dark = cx.theme().is_dark();
            let ring = cx.theme().ring;
            let border_base = cx.theme().border;
            let mut bar = h_flex().w_full().items_center().gap_1().overflow_hidden();
            for (idx, opt) in col.options.choices.iter().enumerate() {
                let val_str = opt.value.clone();
                let is_curr = val_str == current;
                let (dot, bg, fg) = theme::tag_colors(opt.color.as_deref(), is_dark);
                let ws = self.workspace.clone();
                let col_c = col_name.clone();
                bar = bar.child(
                    h_flex()
                        .id(("choice-pick", (row_id as usize) * 31 + idx))
                        .items_center()
                        .gap(px(4.0))
                        .px(px(6.0))
                        .py(px(1.0))
                        .rounded(px(4.0))
                        .border_1()
                        .border_color(if is_curr { ring } else { border_base })
                        .bg(bg)
                        .text_color(fg)
                        .text_xs()
                        .cursor_pointer()
                        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                            cx.stop_propagation();
                            let next = CellValue::Text(val_str.clone());
                            let _ = ws.update(cx, |ws, cx| {
                                ws.commit_cell_value(row_id, col_c.clone(), next, window, cx);
                            });
                        })
                        .child(div().w(px(6.0)).h(px(6.0)).rounded_full().bg(dot))
                        .child(opt.value.clone()),
                );
            }
            return bar.into_any_element();
        }

        // Reference picker pills for compact referenced tables when `edit.input` is None.
        if col.col_type == ColType::Reference && edit.input.is_none() {
            let row_id = edit.row_id;
            let col_name = edit.col_name.clone();
            let current_id = edit.original_value.as_row_id();
            let choices = self.reference_choices(col);
            let theme = cx.theme();
            let mut bar = h_flex().w_full().items_center().gap_1().overflow_hidden();

            for (idx, (target_id, label)) in choices.into_iter().take(6).enumerate() {
                let is_curr = current_id == Some(target_id);
                let ws = self.workspace.clone();
                let col_c = col_name.clone();
                bar = bar.child(
                    div()
                        .id(("ref-pick", (row_id as usize) * 37 + idx))
                        .px(px(6.0))
                        .py(px(1.0))
                        .rounded(px(4.0))
                        .border_1()
                        .border_color(if is_curr { theme.ring } else { theme.border })
                        .bg(theme.secondary)
                        .text_color(theme.foreground)
                        .text_xs()
                        .cursor_pointer()
                        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                            cx.stop_propagation();
                            let _ = ws.update(cx, |ws, cx| {
                                ws.commit_cell_value(
                                    row_id,
                                    col_c.clone(),
                                    CellValue::Integer(target_id),
                                    window,
                                    cx,
                                );
                            });
                        })
                        .child(label),
                );
            }

            let ws_clear = self.workspace.clone();
            let col_clear = col_name;
            bar = bar.child(
                div()
                    .id(("ref-clear", row_id as usize))
                    .px(px(6.0))
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .border_1()
                    .border_color(cx.theme().border)
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                        cx.stop_propagation();
                        let _ = ws_clear.update(cx, |ws, cx| {
                            ws.commit_cell_value(
                                row_id,
                                col_clear.clone(),
                                CellValue::Null,
                                window,
                                cx,
                            );
                        });
                    })
                    .child("×"),
            );
            return bar.into_any_element();
        }

        if let Some(input) = &edit.input {
            return div()
                .w_full()
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .child(Input::new(input).small().appearance(false).w_full())
                .into_any_element();
        }

        div().into_any_element()
    }
}

impl TableDelegate for TreeGridDelegate {
    fn columns_count(&self, _cx: &App) -> usize {
        self.data_col_offset() + self.visible_col_indices.len() + usize::from(self.show_add_column)
    }

    fn rows_count(&self, _cx: &App) -> usize {
        self.snapshot.visible_count()
    }

    fn column(&self, col_ix: usize, _cx: &App) -> Column {
        if self.is_selection_col(col_ix) {
            return Column::new("__select__", "")
                .width(px(34.0))
                .min_width(px(34.0))
                .max_width(px(34.0))
                .resizable(false)
                .movable(false)
                .fixed_left();
        }
        if self.is_add_column_slot(col_ix) {
            return Column::new("__add_column__", "+")
                .width(px(44.0))
                .min_width(px(44.0))
                .max_width(px(44.0))
                .resizable(false)
                .movable(false);
        }
        let Some(col) = self.visible_column(col_ix) else {
            return Column::new("unknown", "");
        };

        let is_editing_header = self
            .active_header_edit
            .as_ref()
            .is_some_and(|e| e.col_name == col.name);

        let mut c = Column::new(col.name.clone(), col.display_name.clone())
            .width(col.width_px)
            .min_width(px(64.0))
            .resizable(true)
            .movable(false);

        if !is_editing_header {
            c = c.sortable();
        }

        if self.is_primary_data_col(col_ix) {
            c = c.fixed_left();
        }
        if col.col_type.is_numeric() || col.is_formula {
            c = c.text_right();
        } else if col.col_type == ColType::Boolean {
            c = c.text_center();
        }

        if let Some(sort) = &self.snapshot.sort
            && sort.column_name == col.name
        {
            match sort.direction {
                SortDirection::Ascending => c = c.ascending(),
                SortDirection::Descending => c = c.descending(),
                SortDirection::None => {}
            }
        }

        c
    }

    fn render_th(
        &mut self,
        col_ix: usize,
        _window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        if self.is_selection_col(col_ix) {
            let theme = cx.theme();
            let total_vis = self.snapshot.visible_count();
            let selected_vis = self
                .snapshot
                .tree
                .visible_rows
                .iter()
                .filter(|v| self.selected_rows.contains(&v.row_id))
                .count();
            let all_selected = total_vis > 0 && selected_vis == total_vis;
            let some_selected = selected_vis > 0 && selected_vis < total_vis;
            let ws = self.workspace.clone();
            return h_flex()
                .id("grid-hdr-select-all")
                .w_full()
                .h_full()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    let _ = ws.update(cx, |ws, cx| {
                        ws.toggle_select_all_visible(cx);
                    });
                })
                .child(render_selection_box(all_selected, some_selected, theme))
                .into_any_element();
        }

        if self.is_add_column_slot(col_ix) {
            let (is_open, focus_handle) = self
                .workspace
                .upgrade()
                .and_then(|ws| {
                    ws.read(cx)
                        .quick_add_col_popover()
                        .map(|f| (true, Some(f.display_name_input.focus_handle(cx))))
                })
                .unwrap_or((false, None));

            let ws_open = self.workspace.clone();
            let ws_content = self.workspace.clone();

            return h_flex()
                .w_full()
                .h_full()
                .items_center()
                .justify_center()
                .child(
                    Popover::new("grid-add-col-popover")
                        .anchor(Anchor::TopRight)
                        .w(px(304.0))
                        .open(is_open)
                        .when_some(focus_handle, |p, h| p.track_focus(&h))
                        .on_open_change(move |open, window, cx| {
                            let _ = ws_open.update(cx, |ws, cx| {
                                if *open {
                                    ws.open_quick_add_column(window, cx);
                                } else {
                                    ws.close_quick_add_column(cx);
                                }
                            });
                        })
                        .trigger(
                            Button::new("grid-hdr-add-col")
                                .xsmall()
                                .ghost()
                                .icon(IconName::Plus),
                        )
                        .content(move |_state, _window, cx| {
                            render_quick_add_col_popover(&ws_content, cx)
                        }),
                )
                .into_any_element();
        }

        let Some(col) = self.visible_column(col_ix).cloned() else {
            return div().into_any_element();
        };

        let theme = cx.theme();
        let is_dark = theme.is_dark();
        let col_name = col.name.clone();
        let is_formula = col.is_formula || col.col_type == ColType::Formula;
        let icon_name = col_type_icon(&col);
        let read_only = self.read_only;
        let can_hide = self.visible_col_indices.len() > 1;
        let can_delete = !read_only && self.snapshot.schema.columns.len() > 1;
        let ws = self.workspace.clone();

        let editing_header_input = self
            .active_header_edit
            .as_ref()
            .filter(|e| e.col_name == col.name)
            .map(|e| e.input.clone());

        let edit_popover_focus = self.workspace.upgrade().and_then(|ws_ent| {
            ws_ent
                .read(cx)
                .edit_col_popover()
                .filter(|f| f.col_name == col.name)
                .map(|f| f.display_name_input.focus_handle(cx))
        });
        let is_edit_popover_open = edit_popover_focus.is_some();

        let ws_dbl = ws.clone();
        let col_dbl = col_name.clone();
        let icon_color = if is_formula {
            theme::live_accent(is_dark)
        } else {
            theme.muted_foreground
        };

        let is_editing_header = editing_header_input.is_some();

        let title_slot = if let Some(input) = editing_header_input {
            h_flex()
                .id(("col-hdr-edit", col.id as usize))
                .flex_1()
                .min_w_0()
                .items_center()
                .gap(px(5.0))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(|_, _, cx| {
                    cx.stop_propagation();
                })
                .child(Icon::new(icon_name).size(px(12.0)).text_color(icon_color))
                .child(div().flex_1().min_w_0().child(Input::new(&input).xsmall()))
                .into_any_element()
        } else {
            h_flex()
                .id(("col-hdr-title", col.id as usize))
                .flex_1()
                .min_w_0()
                .h_full()
                .items_center()
                .gap(px(6.0))
                .overflow_hidden()
                .when(!read_only, |el| {
                    el.on_click(move |event, window, cx| {
                        if event.click_count() == 2 {
                            cx.stop_propagation();
                            let _ = ws_dbl.update(cx, |ws, cx| {
                                ws.begin_edit_column_header(col_dbl.clone(), window, cx);
                            });
                        }
                    })
                })
                .child(Icon::new(icon_name).size(px(12.0)).text_color(icon_color))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(col.display_name.clone()),
                )
                .into_any_element()
        };

        let right_control = if is_edit_popover_open {
            let ws_close = ws.clone();
            let ws_content = ws.clone();
            Popover::new(("col-edit-popover", col.id as usize))
                .anchor(Anchor::TopRight)
                .w(px(312.0))
                .open(true)
                .when_some(edit_popover_focus, |p, h| p.track_focus(&h))
                .on_open_change(move |open, _, cx| {
                    if !*open {
                        let _ = ws_close.update(cx, |ws, cx| ws.close_edit_column(cx));
                    }
                })
                .trigger(
                    Button::new(("col-hdr-menu-active", col.id as usize))
                        .xsmall()
                        .ghost()
                        .icon(IconName::Ellipsis),
                )
                .content(move |_state, _window, cx| {
                    render_edit_col_popover(&ws_content, can_delete, cx)
                })
                .into_any_element()
        } else {
            Button::new(("col-hdr-menu", col.id as usize))
                .xsmall()
                .ghost()
                .icon(IconName::Ellipsis)
                .dropdown_menu(move |menu, _window, cx| {
                    let locale = current_locale(cx);
                    let ws_rename = ws.clone();
                    let col_rename = col_name.clone();
                    let ws_edit = ws.clone();
                    let col_edit = col_name.clone();
                    let ws_asc = ws.clone();
                    let col_asc = col_name.clone();
                    let ws_desc = ws.clone();
                    let col_desc = col_name.clone();
                    let ws_clear = ws.clone();
                    let ws_hide = ws.clone();
                    let col_hide = col_name.clone();
                    let ws_del = ws.clone();
                    let col_del = col_name.clone();

                    menu.item(
                        PopupMenuItem::new(locale.pick("Rename", "重命名"))
                            .icon(IconName::Type)
                            .disabled(read_only)
                            .on_click(move |_, window, cx| {
                                let _ = ws_rename.update(cx, |ws, cx| {
                                    ws.begin_edit_column_header(col_rename.clone(), window, cx);
                                });
                            }),
                    )
                    .item(
                        PopupMenuItem::new(locale.col_menu_edit())
                            .icon(IconName::Settings2)
                            .disabled(read_only)
                            .on_click(move |_, window, cx| {
                                let _ = ws_edit.update(cx, |ws, cx| {
                                    ws.open_edit_column(col_edit.clone(), window, cx);
                                });
                            }),
                    )
                    .separator()
                    .item(
                        PopupMenuItem::new(locale.col_menu_sort_asc())
                            .icon(IconName::SortAscending)
                            .on_click(move |_, window, cx| {
                                let _ = ws_asc.update(cx, |ws, cx| {
                                    ws.set_view_sort(
                                        Some(SortSpec {
                                            column_name: col_asc.clone(),
                                            direction: SortDirection::Ascending,
                                        }),
                                        window,
                                        cx,
                                    );
                                });
                            }),
                    )
                    .item(
                        PopupMenuItem::new(locale.col_menu_sort_desc())
                            .icon(IconName::SortDescending)
                            .on_click(move |_, window, cx| {
                                let _ = ws_desc.update(cx, |ws, cx| {
                                    ws.set_view_sort(
                                        Some(SortSpec {
                                            column_name: col_desc.clone(),
                                            direction: SortDirection::Descending,
                                        }),
                                        window,
                                        cx,
                                    );
                                });
                            }),
                    )
                    .item(PopupMenuItem::new(locale.col_menu_clear_sort()).on_click(
                        move |_, window, cx| {
                            let _ = ws_clear.update(cx, |ws, cx| {
                                ws.set_view_sort(None, window, cx);
                            });
                        },
                    ))
                    .separator()
                    .item(
                        PopupMenuItem::new(locale.col_menu_hide())
                            .icon(IconName::EyeOff)
                            .disabled(!can_hide)
                            .on_click(move |_, window, cx| {
                                let _ = ws_hide.update(cx, |ws, cx| {
                                    ws.toggle_column_visibility(col_hide.clone(), window, cx);
                                });
                            }),
                    )
                    .separator()
                    .item(
                        PopupMenuItem::new(locale.col_menu_delete())
                            .icon(IconName::Trash)
                            .disabled(!can_delete)
                            .on_click(move |_, window, cx| {
                                let _ = ws_del.update(cx, |ws, cx| {
                                    ws.drop_column_from_grid(col_del.clone(), window, cx);
                                });
                            }),
                    )
                })
                .into_any_element()
        };

        h_flex()
            .w_full()
            .h_full()
            .items_center()
            .justify_between()
            .gap(px(4.0))
            .overflow_hidden()
            .child(title_slot)
            .when(!is_editing_header, |row| row.child(right_control))
            .into_any_element()
    }

    fn render_tr(
        &mut self,
        row_ix: usize,
        _window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        let is_multi_selected = self
            .snapshot
            .visible_row(row_ix)
            .is_some_and(|v| self.selected_rows.contains(&v.row_id));
        let mut row = div().id(("row", row_ix));
        if is_multi_selected {
            row = row.bg(cx.theme().primary.opacity(0.11));
        }
        row
    }

    fn context_menu(
        &mut self,
        row_ix: usize,
        menu: gpui_kit::component::menu::PopupMenu,
        _window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> gpui_kit::component::menu::PopupMenu {
        let Some(visible) = self.snapshot.visible_row(row_ix).cloned() else {
            return menu;
        };
        let row_id = visible.row_id;
        let locale = current_locale(cx);
        let is_tree = self.snapshot.is_tree_view();
        let read_only = self.read_only;
        let in_multi = self.selected_rows.contains(&row_id) && self.selected_rows.len() > 1;
        let target_count = if in_multi {
            self.selected_rows.len()
        } else {
            1
        };
        let ws = self.workspace.clone();

        let ws_copy = ws.clone();
        let ws_dup = ws.clone();
        let ws_batch = ws.clone();
        let ws_sib = ws.clone();
        let ws_child = ws.clone();
        let ws_indent = ws.clone();
        let ws_outdent = ws.clone();
        let ws_del = ws.clone();

        let mut m = menu
            .item(
                PopupMenuItem::new(if in_multi {
                    locale.ctx_copy_rows(target_count)
                } else {
                    locale.ctx_copy_row().to_string()
                })
                .icon(IconName::Copy)
                .on_click(move |_, _, cx| {
                    let _ = ws_copy.update(cx, |ws, cx| {
                        if in_multi {
                            ws.copy_selection_to_clipboard(cx);
                        } else {
                            ws.copy_rows_to_clipboard(&[row_id], cx);
                        }
                    });
                }),
            )
            .item(
                PopupMenuItem::new(if in_multi {
                    locale.ctx_duplicate_rows(target_count)
                } else {
                    locale.ctx_duplicate_row().to_string()
                })
                .icon(IconName::CopyPlus)
                .disabled(read_only)
                .on_click(move |_, window, cx| {
                    let _ = ws_dup.update(cx, |ws, cx| {
                        if in_multi {
                            ws.duplicate_selected_rows(window, cx);
                        } else {
                            ws.duplicate_rows(&[row_id], window, cx);
                        }
                    });
                }),
            );

        if in_multi {
            m = m.item(
                PopupMenuItem::new(locale.batch_edit_label())
                    .icon(IconName::Pencil)
                    .disabled(read_only)
                    .on_click(move |_, window, cx| {
                        let _ = ws_batch.update(cx, |ws, cx| {
                            ws.open_batch_edit_popover(window, cx);
                        });
                    }),
            );
        } else {
            m = m
                .separator()
                .item(
                    PopupMenuItem::new(locale.menu_new_sibling_row())
                        .icon(IconName::Plus)
                        .disabled(read_only)
                        .on_click(move |_, window, cx| {
                            let _ = ws_sib.update(cx, |ws, cx| {
                                ws.select_row_by_id(row_id, cx);
                                ws.add_row(false, window, cx);
                            });
                        }),
                )
                .when(is_tree, |m| {
                    m.item(
                        PopupMenuItem::new(locale.menu_new_child_row())
                            .icon(IconName::CornerDownRight)
                            .disabled(read_only)
                            .on_click(move |_, window, cx| {
                                let _ = ws_child.update(cx, |ws, cx| {
                                    ws.select_row_by_id(row_id, cx);
                                    ws.add_row(true, window, cx);
                                });
                            }),
                    )
                });
        }

        if is_tree {
            m = m
                .separator()
                .item(
                    PopupMenuItem::new(locale.ctx_indent())
                        .icon(IconName::ListIndentIncrease)
                        .disabled(read_only)
                        .on_click(move |_, window, cx| {
                            let _ = ws_indent.update(cx, |ws, cx| {
                                if !in_multi {
                                    ws.select_row_by_id(row_id, cx);
                                }
                                ws.indent_selected_row(window, cx);
                            });
                        }),
                )
                .item(
                    PopupMenuItem::new(locale.ctx_outdent())
                        .icon(IconName::ListIndentDecrease)
                        .disabled(read_only)
                        .on_click(move |_, window, cx| {
                            let _ = ws_outdent.update(cx, |ws, cx| {
                                if !in_multi {
                                    ws.select_row_by_id(row_id, cx);
                                }
                                ws.outdent_selected_row(window, cx);
                            });
                        }),
                );
        }

        m.separator().item(
            PopupMenuItem::new(if in_multi {
                locale.ctx_delete_rows(target_count)
            } else {
                locale.ctx_delete_row().to_string()
            })
            .icon(IconName::Trash)
            .disabled(read_only)
            .on_click(move |_, window, cx| {
                let _ = ws_del.update(cx, |ws, cx| {
                    if in_multi {
                        ws.handle_delete_selected_row(window, cx);
                    } else {
                        ws.delete_row_with_policy(
                            row_id,
                            teabloom_core::ChildDeletePolicy::Reject,
                            window,
                            cx,
                        );
                    }
                });
            }),
        )
    }

    fn perform_sort(
        &mut self,
        col_ix: usize,
        sort: ColumnSort,
        window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) {
        let Some(col) = self.visible_column(col_ix) else {
            return;
        };
        let direction = match sort {
            ColumnSort::Ascending => SortDirection::Ascending,
            ColumnSort::Descending => SortDirection::Descending,
            ColumnSort::Default => SortDirection::None,
        };
        let spec = if direction == SortDirection::None {
            None
        } else {
            Some(SortSpec {
                column_name: col.name.clone(),
                direction,
            })
        };
        self.snapshot.set_sort(spec.clone());
        let ws = self.workspace.clone();
        cx.defer_in(window, move |_, window, cx| {
            let _ = ws.update(cx, |ws, cx| ws.on_grid_sort_changed(spec, window, cx));
        });
        cx.notify();
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        if self.is_selection_col(col_ix) {
            let Some(visible) = self.snapshot.visible_row(row_ix) else {
                return div().into_any_element();
            };
            let row_id = visible.row_id;
            let checked = self.selected_rows.contains(&row_id);
            let theme = cx.theme();
            let ws = self.workspace.clone();
            return h_flex()
                .id(("row-select-cell", row_id as usize))
                .w_full()
                .h_full()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(move |event, _, cx| {
                    cx.stop_propagation();
                    let is_shift = event.modifiers().shift;
                    let _ = ws.update(cx, |ws, cx| {
                        if is_shift {
                            ws.select_row_range_to_id(row_id, cx);
                        } else {
                            ws.toggle_row_selection_by_id(row_id, false, cx);
                        }
                    });
                })
                .child(render_selection_box(checked, false, theme))
                .into_any_element();
        }
        if self.is_add_column_slot(col_ix) {
            return div().into_any_element();
        }
        let Some(visible) = self.snapshot.visible_row(row_ix).cloned() else {
            return div().into_any_element();
        };
        let Some(col) = self.visible_column(col_ix).cloned() else {
            return div().into_any_element();
        };
        if !self.snapshot.rows.contains_key(&visible.row_id) {
            return div().into_any_element();
        }

        // Read via `snapshot.cell_value` so QuickJS computed formula cells resolve properly.
        let value = self.snapshot.cell_value(visible.row_id, &col).clone();
        let is_editing = self.is_editing_cell(visible.row_id, &col.name);

        let content: AnyElement = if is_editing {
            if let Some(edit) = &self.active_edit {
                self.render_inline_editor(edit, &col, cx)
            } else {
                div().into_any_element()
            }
        } else {
            self.render_cell_display(
                visible.row_id,
                &col,
                &value,
                visible.is_context_ancestor,
                cx,
            )
        };

        // Column 0 renders tree indentation + fold/unfold chevron when tree mode is enabled.
        if self.is_primary_data_col(col_ix) && self.snapshot.is_tree_view() {
            let indent = px((visible.depth as f32) * 18.0);
            let row_id = visible.row_id;
            let chevron_el: AnyElement = if visible.has_children {
                let icon = if visible.is_expanded {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                };
                div()
                    .id(("tree-toggle", row_id as usize))
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(px(18.0))
                    .h(px(18.0))
                    .rounded(px(4.0))
                    .cursor_pointer()
                    .hover(|s| s.bg(cx.theme().secondary))
                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(cx.listener(move |table, _, _, cx| {
                        cx.stop_propagation();
                        table.delegate_mut().snapshot.toggle_expand(row_id);
                        table.refresh(cx);
                    }))
                    .child(
                        Icon::new(icon)
                            .size(px(13.0))
                            .text_color(cx.theme().muted_foreground),
                    )
                    .into_any_element()
            } else {
                div()
                    .w(px(18.0))
                    .h(px(18.0))
                    .flex_shrink_0()
                    .into_any_element()
            };

            let mut container = h_flex()
                .w_full()
                .h_full()
                .items_center()
                .gap_1()
                .pl(indent)
                .child(chevron_el)
                .child(div().flex_1().min_w_0().child(content));

            if visible.is_context_ancestor && !is_editing {
                container = container.opacity(0.5);
            }

            return container.into_any_element();
        }

        let mut cell = h_flex().w_full().h_full().items_center().child(content);
        if visible.is_context_ancestor && !is_editing {
            cell = cell.opacity(0.5);
        }
        cell.into_any_element()
    }

    fn cell_label(&self, row_ix: usize, col_ix: usize, _cx: &App) -> Option<SharedString> {
        let visible = self.snapshot.visible_row(row_ix)?;
        let col = self.visible_column(col_ix)?;
        let val = self.snapshot.cell_value(visible.row_id, col);
        let text = if col.col_type == ColType::Reference {
            val.as_row_id()
                .map(|id| self.reference_display_label(col, id))
                .unwrap_or_default()
        } else if col.is_formula || col.col_type == ColType::Formula {
            format_formula_display(val, col.options.unit.as_deref())
        } else {
            val.display_string()
        };
        if text.is_empty() {
            None
        } else {
            Some(text.into())
        }
    }

    fn fit_column(
        &mut self,
        col_ix: usize,
        _window: &mut Window,
        _cx: &mut Context<TableState<Self>>,
    ) -> Option<Pixels> {
        let col = self.visible_column(col_ix)?;
        Some(px(col.width_px.max(100.0)))
    }
}

pub fn icon_for_col_type(col_type: ColType, is_formula: bool) -> IconName {
    if is_formula || col_type == ColType::Formula {
        return IconName::SquareFunction;
    }
    match col_type {
        ColType::Text => IconName::Type,
        ColType::Integer | ColType::Number => IconName::Hash,
        ColType::Boolean => IconName::SquareCheck,
        ColType::Date => IconName::Calendar,
        ColType::SingleSelect => IconName::CircleDot,
        ColType::MultiSelect => IconName::Tags,
        ColType::Reference => IconName::ArrowUpRight,
        ColType::Formula => IconName::SquareFunction,
    }
}

pub fn col_type_icon(col: &ColumnSchema) -> IconName {
    icon_for_col_type(col.col_type, col.is_formula)
}

pub fn format_formula_display(value: &CellValue, unit: Option<&str>) -> String {
    if let CellValue::Error(err) = value {
        return err.badge().to_string();
    }
    let raw = value.display_string();
    if raw.is_empty() {
        return String::new();
    }
    match unit {
        Some("%") => format!("{raw}%"),
        Some("¥") => format!("¥{raw}"),
        Some("$") => format!("${raw}"),
        Some(u) if !u.is_empty() => format!("{raw} {u}"),
        _ => raw,
    }
}

fn render_selection_box(
    checked: bool,
    indeterminate: bool,
    theme: &gpui_kit::component::theme::Theme,
) -> impl IntoElement {
    let active = checked || indeterminate;
    div()
        .flex()
        .items_center()
        .justify_center()
        .w(px(14.0))
        .h(px(14.0))
        .rounded(px(3.5))
        .border_1()
        .border_color(if active {
            theme.primary
        } else {
            theme.muted_foreground.opacity(0.42)
        })
        .bg(if active {
            theme.primary
        } else {
            gpui_kit::transparent_black()
        })
        .when(checked, |el| {
            el.child(
                Icon::new(IconName::Check)
                    .size(px(10.0))
                    .text_color(theme.primary_foreground),
            )
        })
        .when(indeterminate && !checked, |el| {
            el.child(
                div()
                    .w(px(7.0))
                    .h(px(1.5))
                    .rounded(px(1.0))
                    .bg(theme.primary_foreground),
            )
        })
}
