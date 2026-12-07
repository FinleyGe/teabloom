use std::collections::HashMap;

use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _,
    checkbox::Checkbox,
    h_flex,
    input::{Input, InputState},
    table::{Column, ColumnSort, TableDelegate, TableState},
};
use gpui_kit::{
    AnyElement, App, Context, Entity, InteractiveElement as _, IntoElement, MouseButton,
    ParentElement as _, Pixels, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, WeakEntity, Window, div, hsla, px,
};
use teabloom_core::{
    CellValue, ColType, ColumnSchema, RefTableIndex, RowId, SortDirection, SortSpec, TableSchema,
    TableSnapshot,
};

use crate::workspace::WorkspaceView;

pub struct ActiveEdit {
    pub row_id: RowId,
    pub col_name: String,
    pub original_value: CellValue,
    pub input: Option<Entity<InputState>>,
    pub _subscriptions: Vec<Subscription>,
}

pub struct TreeGridDelegate {
    pub snapshot: TableSnapshot,
    pub ref_index: RefTableIndex,
    pub ref_schemas: HashMap<String, TableSchema>,
    pub active_edit: Option<ActiveEdit>,
    workspace: WeakEntity<WorkspaceView>,
}

impl TreeGridDelegate {
    pub fn new(
        snapshot: TableSnapshot,
        ref_index: RefTableIndex,
        ref_schemas: HashMap<String, TableSchema>,
        workspace: WeakEntity<WorkspaceView>,
    ) -> Self {
        Self {
            snapshot,
            ref_index,
            ref_schemas,
            active_edit: None,
            workspace,
        }
    }

    pub fn set_snapshot(
        &mut self,
        snapshot: TableSnapshot,
        ref_index: RefTableIndex,
        ref_schemas: HashMap<String, TableSchema>,
    ) {
        self.active_edit = None;
        self.snapshot = snapshot;
        self.ref_index = ref_index;
        self.ref_schemas = ref_schemas;
    }

    pub fn is_editing_cell(&self, row_id: RowId, col_name: &str) -> bool {
        self.active_edit
            .as_ref()
            .is_some_and(|e| e.row_id == row_id && e.col_name == col_name)
    }

    pub fn is_editing(&self) -> bool {
        self.active_edit.is_some()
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
        let workspace = self.workspace.clone();
        let col_name = col.name.clone();

        // Any formula error renders as a compact red error badge.
        if let CellValue::Error(err) = value {
            let (bg, fg, border) = badge_colors(Some("red"));
            return div()
                .px(px(6.0))
                .py(px(1.0))
                .rounded(px(4.0))
                .border_1()
                .border_color(border)
                .bg(bg)
                .text_color(fg)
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
                hsla(215.0 / 360.0, 0.70, 0.42, 1.0)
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
                let (bg, fg, border) = badge_colors(Some("purple"));
                div()
                    .px(px(6.0))
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .border_1()
                    .border_color(border)
                    .bg(bg)
                    .text_color(fg)
                    .text_xs()
                    .line_height(px(16.0))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(format!("↗ {label}"))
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
                let (bg, fg, border) = badge_colors(color_name);
                div()
                    .px_2()
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .border_1()
                    .border_color(border)
                    .bg(bg)
                    .text_color(fg)
                    .text_xs()
                    .line_height(px(16.0))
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
            let mut bar = h_flex().w_full().items_center().gap_1().overflow_hidden();
            for (idx, opt) in col.options.choices.iter().enumerate() {
                let val_str = opt.value.clone();
                let is_curr = val_str == current;
                let (bg, fg, border) = badge_colors(opt.color.as_deref());
                let ws = self.workspace.clone();
                let col_c = col_name.clone();
                bar = bar.child(
                    div()
                        .id(("choice-pick", (row_id as usize) * 31 + idx))
                        .px(px(6.0))
                        .py(px(1.0))
                        .rounded(px(4.0))
                        .border_1()
                        .border_color(if is_curr {
                            cx.theme().primary
                        } else {
                            border
                        })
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
            let mut bar = h_flex().w_full().items_center().gap_1().overflow_hidden();
            let (bg, fg, border) = badge_colors(Some("purple"));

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
                        .border_color(if is_curr {
                            cx.theme().primary
                        } else {
                            border
                        })
                        .bg(bg)
                        .text_color(fg)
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
                    .px(px(5.0))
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
        self.snapshot.schema.columns.len()
    }

    fn rows_count(&self, _cx: &App) -> usize {
        self.snapshot.visible_count()
    }

    fn column(&self, col_ix: usize, _cx: &App) -> Column {
        let Some(col) = self.snapshot.schema.columns.get(col_ix) else {
            return Column::new("unknown", "");
        };

        let title = if col.is_formula || col.col_type == ColType::Formula {
            format!("ƒ {}", col.display_name)
        } else if col.col_type == ColType::Reference {
            format!("↗ {}", col.display_name)
        } else {
            col.display_name.clone()
        };

        let mut c = Column::new(col.name.clone(), title)
            .width(col.width_px)
            .min_width(px(64.0))
            .sortable()
            .resizable(true)
            .movable(false);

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

    fn perform_sort(
        &mut self,
        col_ix: usize,
        sort: ColumnSort,
        _window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) {
        let Some(col) = self.snapshot.schema.columns.get(col_ix) else {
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
        self.snapshot.set_sort(spec);
        cx.notify();
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let Some(visible) = self.snapshot.visible_row(row_ix).cloned() else {
            return div().into_any_element();
        };
        let Some(col) = self.snapshot.schema.columns.get(col_ix).cloned() else {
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
        if col_ix == 0 && self.snapshot.schema.tree_enabled {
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
        let col = self.snapshot.schema.columns.get(col_ix)?;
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
        let col = self.snapshot.schema.columns.get(col_ix)?;
        Some(px(col.width_px.max(100.0)))
    }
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

pub fn badge_colors(color_name: Option<&str>) -> (gpui_kit::Hsla, gpui_kit::Hsla, gpui_kit::Hsla) {
    match color_name {
        Some("green") => (
            hsla(142.0 / 360.0, 0.65, 0.45, 0.14),
            hsla(142.0 / 360.0, 0.70, 0.32, 1.0),
            hsla(142.0 / 360.0, 0.55, 0.45, 0.35),
        ),
        Some("blue") => (
            hsla(215.0 / 360.0, 0.80, 0.55, 0.14),
            hsla(215.0 / 360.0, 0.75, 0.42, 1.0),
            hsla(215.0 / 360.0, 0.70, 0.55, 0.35),
        ),
        Some("amber") => (
            hsla(38.0 / 360.0, 0.90, 0.50, 0.16),
            hsla(32.0 / 360.0, 0.85, 0.35, 1.0),
            hsla(38.0 / 360.0, 0.80, 0.50, 0.38),
        ),
        Some("red") => (
            hsla(0.0, 0.80, 0.55, 0.14),
            hsla(0.0, 0.72, 0.42, 1.0),
            hsla(0.0, 0.70, 0.55, 0.35),
        ),
        Some("purple") => (
            hsla(270.0 / 360.0, 0.70, 0.58, 0.14),
            hsla(270.0 / 360.0, 0.65, 0.42, 1.0),
            hsla(270.0 / 360.0, 0.60, 0.58, 0.35),
        ),
        _ => (
            hsla(215.0 / 360.0, 0.16, 0.50, 0.12),
            hsla(215.0 / 360.0, 0.18, 0.38, 1.0),
            hsla(215.0 / 360.0, 0.16, 0.50, 0.30),
        ),
    }
}
