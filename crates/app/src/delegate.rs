use std::collections::{HashMap, HashSet};

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex,
    input::{Input, InputState},
    menu::{DropdownMenu as _, PopupMenuItem},
    popover::{Popover, PopoverState},
    table::{Column, ColumnSort, TableDelegate, TableState},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Anchor, AnyElement, App, Context, Entity, Focusable as _, FontWeight, InteractiveElement as _,
    IntoElement, MouseButton, ParentElement as _, Pixels, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, WeakEntity, Window, div, px,
};
use teabloom_core::{
    CellValue, ColType, ColumnSchema, RefTableIndex, RowId, SortDirection, SortSpec, TableSchema,
    TableSnapshot,
};

use crate::i18n::{Locale, current_locale};
use crate::sheets::{PHYSICAL_COL_TYPES, col_type_label};
use crate::theme;
use crate::workspace::WorkspaceView;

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

    pub fn visible_column(&self, col_ix: usize) -> Option<&ColumnSchema> {
        let &schema_ix = self.visible_col_indices.get(col_ix)?;
        self.snapshot.schema.columns.get(schema_ix)
    }

    pub fn is_add_column_slot(&self, col_ix: usize) -> bool {
        self.show_add_column && col_ix == self.visible_col_indices.len()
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
        self.visible_col_indices.len() + usize::from(self.show_add_column)
    }

    fn rows_count(&self, _cx: &App) -> usize {
        self.snapshot.visible_count()
    }

    fn column(&self, col_ix: usize, _cx: &App) -> Column {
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

        if col_ix == 0 {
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
        if col_ix == 0 && self.snapshot.is_tree_view() {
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
                div().w(px(18.0)).h(px(18.0)).flex_shrink_0().into_any_element()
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

fn render_quick_add_col_popover(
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
                            .child(Checkbox::new("qac-pop-stepper").checked(cur_stepper).on_click(
                                cx.listener(move |_state, next, _, cx| {
                                    let _ = ws_stepper.update(cx, |ws, cx| {
                                        ws.set_quick_add_col_stepper(*next, cx);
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

fn render_edit_col_popover(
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
