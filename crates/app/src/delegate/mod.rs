mod column_popovers;
mod subtree_highlight;

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;

use chrono::{DateTime, Local, Utc};
use subtree_highlight::{ActiveSubtreeBlock, compute_active_subtree_block};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex,
    input::{Input, InputState},
    menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem},
    popover::Popover,
    table::{Column, ColumnSort, TableDelegate, TableState},
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Anchor, AnyElement, App, AppContext as _, Bounds, Context, CursorStyle, DragMoveEvent, Entity,
    Focusable as _, FontWeight, InteractiveElement as _, IntoElement, MouseButton,
    ParentElement as _, Pixels, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, WeakEntity, Window, div, px,
};
use teabloom_core::{
    CellValue, ColType, ColumnSchema, DisplayRow, GroupAggValue, GroupHeaderRow,
    MAX_COLUMN_WIDTH_PX, MIN_COLUMN_WIDTH_PX, RefTableIndex, RowId, SelectOption, SortDirection,
    SortSpec, StyleTarget, TableSchema, TableSnapshot, build_default_row_values,
    clamp_column_width, display_url_text, is_safe_url, sanitize_column_widths,
};

use crate::date_picker::{
    DatePickerCallbacks, DatePickerState, render_date_picker_popover,
};
use crate::i18n::current_locale;
use crate::sheets::EditColumnTab;
use crate::theme;
use crate::workspace::{
    FillDragState, RowDragPayload, RowDropAnchor, RowDropBlockReason, RowDropPosition,
    RowDropPreview, RowDropTarget, WorkspaceView, count_batch_descendants, dedupe_drag_roots,
    is_pull_left_to_root,
};
use column_popovers::{render_edit_col_popover, render_quick_add_col_popover};

const ROW_SELECT_COL_WIDTH_PX: f32 = 34.0;
const ROW_HANDLE_WIDTH_WITH_NUMBERS_PX: f32 = 40.0;
const ROW_HANDLE_WIDTH_COMPACT_PX: f32 = 22.0;

/// Floating ghost preview rendered under the cursor while dragging one or more TreeGrid rows.
struct RowDragGhost {
    title: String,
    moved_count: usize,
    descendant_count: usize,
}

impl Render for RowDragGhost {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let locale = current_locale(cx);
        let moved = self.moved_count;
        let desc = self.descendant_count;
        h_flex()
            .max_w(px(280.0))
            .px_2p5()
            .py_1()
            .gap_1p5()
            .items_center()
            .rounded(px(6.0))
            .bg(theme.background)
            .border_1()
            .border_color(theme.primary)
            .shadow_md()
            .child(
                Icon::new(IconName::GripVertical)
                    .size(px(12.0))
                    .text_color(theme.muted_foreground),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.foreground)
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(self.title.clone()),
            )
            .when(moved > 1, |el| {
                el.child(
                    div()
                        .flex_shrink_0()
                        .px_1p5()
                        .py(px(1.0))
                        .rounded(px(4.0))
                        .bg(theme.primary.opacity(0.16))
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.primary)
                        .child(locale.row_drag_ghost_multi_rows(moved)),
                )
            })
            .when(desc > 0, |el| {
                el.child(
                    div()
                        .flex_shrink_0()
                        .px_1p5()
                        .py(px(1.0))
                        .rounded(px(4.0))
                        .bg(theme.primary.opacity(0.12))
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.primary)
                        .child(format!("+{desc}")),
                )
            })
    }
}

pub struct ActiveEdit {
    pub row_id: RowId,
    pub col_name: String,
    pub original_value: CellValue,
    pub input: Option<Entity<InputState>>,
    pub date_picker: Option<Entity<DatePickerState>>,
    pub _subscriptions: Vec<Subscription>,
}

pub struct ActiveHeaderEdit {
    pub col_name: String,
    pub original_display_name: String,
    pub input: Entity<InputState>,
    pub _subscriptions: Vec<Subscription>,
}
pub struct QuickAddRowDraft {
    pub values: BTreeMap<String, CellValue>,
    pub active_col: Option<String>,
    pub input: Option<Entity<InputState>>,
    pub date_picker: Option<Entity<DatePickerState>>,
    pub _subscriptions: Vec<Subscription>,
}

impl QuickAddRowDraft {
    pub fn new(values: BTreeMap<String, CellValue>) -> Self {
        Self {
            values,
            active_col: None,
            input: None,
            date_picker: None,
            _subscriptions: Vec::new(),
        }
    }
}

#[derive(Default)]
struct ResolvedStyle {
    bg: Option<gpui_kit::Hsla>,
    text: Option<gpui_kit::Hsla>,
    bold: bool,
    strikethrough: bool,
}

pub struct TreeGridDelegate {
    pub snapshot: TableSnapshot,
    pub ref_index: RefTableIndex,
    pub ref_schemas: HashMap<String, TableSchema>,
    pub active_edit: Option<ActiveEdit>,
    pub active_header_edit: Option<ActiveHeaderEdit>,
    pub quick_add_draft: Option<QuickAddRowDraft>,
    pub active_cell: Option<(RowId, String)>,
    pub fill_drag: Option<FillDragState>,
    pub hovered_row_id: Option<RowId>,
    pub row_drop_preview: Option<RowDropPreview>,
    pub focused_row_id: Option<RowId>,
    pub selected_rows: HashSet<RowId>,
    selection_revision: u64,
    subtree_block_cache_key: (u64, u64),
    active_subtree_block: Option<ActiveSubtreeBlock>,
    hidden_columns: HashSet<String>,
    column_order: Vec<String>,
    visible_col_indices: Vec<usize>,
    show_row_numbers: bool,
    freeze_first_column: bool,
    column_widths: BTreeMap<String, f32>,
    read_only: bool,
    view_locked: bool,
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
            quick_add_draft: None,
            active_cell: None,
            fill_drag: None,
            hovered_row_id: None,
            row_drop_preview: None,
            focused_row_id: None,
            selected_rows: HashSet::new(),
            selection_revision: 0,
            subtree_block_cache_key: (u64::MAX, u64::MAX),
            active_subtree_block: None,
            hidden_columns: HashSet::new(),
            column_order: Vec::new(),
            visible_col_indices: Vec::new(),
            show_row_numbers: true,
            freeze_first_column: true,
            column_widths: BTreeMap::new(),
            read_only: false,
            view_locked: false,
            show_add_column: false,
            workspace,
        };
        delegate.rebuild_visible_columns();
        delegate
    }

    pub fn set_focused_row_id(&mut self, row_id: Option<RowId>) -> bool {
        if self.focused_row_id != row_id {
            self.focused_row_id = row_id;
            self.selection_revision = self.selection_revision.wrapping_add(1);
            true
        } else {
            false
        }
    }

    pub fn set_selected_rows(&mut self, rows: HashSet<RowId>) -> bool {
        if self.selected_rows != rows {
            self.selected_rows = rows;
            self.selection_revision = self.selection_revision.wrapping_add(1);
            true
        } else {
            false
        }
    }

    fn active_subtree_block(&mut self) -> Option<ActiveSubtreeBlock> {
        let key = (self.snapshot.display_revision, self.selection_revision);
        if self.subtree_block_cache_key != key {
            self.active_subtree_block = compute_active_subtree_block(
                &self.snapshot,
                self.focused_row_id,
                &self.selected_rows,
            );
            self.subtree_block_cache_key = key;
        }
        self.active_subtree_block
    }

    pub fn set_snapshot(
        &mut self,
        snapshot: TableSnapshot,
        ref_index: RefTableIndex,
        ref_schemas: HashMap<String, TableSchema>,
    ) {
        self.active_edit = None;
        self.active_header_edit = None;
        self.quick_add_draft = None;
        self.fill_drag = None;
        self.hovered_row_id = None;
        self.row_drop_preview = None;
        self.focused_row_id = None;
        self.selection_revision = self.selection_revision.wrapping_add(1);
        self.subtree_block_cache_key = (u64::MAX, u64::MAX);
        self.active_subtree_block = None;
        self.snapshot = snapshot;
        self.ref_index = ref_index;
        self.ref_schemas = ref_schemas;
        self.rebuild_visible_columns();
    }

    #[allow(clippy::too_many_arguments)]
    pub fn set_view_projection(
        &mut self,
        hidden_columns: &[String],
        column_order: &[String],
        show_row_numbers: bool,
        freeze_first_column: bool,
        column_widths: &BTreeMap<String, f32>,
        read_only: bool,
        view_locked: bool,
    ) {
        self.hidden_columns = hidden_columns.iter().cloned().collect();
        self.column_order = column_order.to_vec();
        self.show_row_numbers = show_row_numbers;
        self.freeze_first_column = freeze_first_column;
        self.column_widths = sanitize_column_widths(column_widths);
        self.read_only = read_only;
        self.view_locked = view_locked;
        self.rebuild_visible_columns();
    }

    pub fn set_column_widths(&mut self, column_widths: &BTreeMap<String, f32>) {
        self.column_widths = sanitize_column_widths(column_widths);
    }

    pub fn prune_dropped_column(&mut self, col_name: &str) {
        self.hidden_columns.remove(col_name);
        self.column_order.retain(|n| n != col_name);
        self.column_widths.remove(col_name);
    }

    pub fn resolved_column_width(&self, col: &ColumnSchema) -> f32 {
        self.column_widths
            .get(&col.name)
            .copied()
            .and_then(clamp_column_width)
            .or_else(|| clamp_column_width(col.width_px))
            .unwrap_or(160.0)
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

    /// The row-handle / row-number gutter column is ALWAYS present when the table has columns
    /// (AC-D1: decoupling drag handle availability from `show_row_numbers`).
    /// When `show_row_numbers == false`, it collapses into a compact 22px drag-handle strip.
    pub fn has_row_num_col(&self) -> bool {
        !self.snapshot.schema.columns.is_empty()
    }

    pub fn row_handle_col_width_px(&self) -> f32 {
        if !self.has_row_num_col() {
            0.0
        } else if self.show_row_numbers {
            ROW_HANDLE_WIDTH_WITH_NUMBERS_PX
        } else {
            ROW_HANDLE_WIDTH_COMPACT_PX
        }
    }

    pub fn gutter_width_px(&self) -> f32 {
        let select_w = if self.has_selection_col() {
            ROW_SELECT_COL_WIDTH_PX
        } else {
            0.0
        };
        select_w + self.row_handle_col_width_px()
    }

    pub fn data_col_offset(&self) -> usize {
        usize::from(self.has_selection_col()) + usize::from(self.has_row_num_col())
    }

    pub fn is_selection_col(&self, col_ix: usize) -> bool {
        self.has_selection_col() && col_ix == 0
    }

    pub fn is_row_num_col(&self, col_ix: usize) -> bool {
        self.has_row_num_col() && col_ix == usize::from(self.has_selection_col())
    }

    pub fn is_gutter_col(&self, col_ix: usize) -> bool {
        self.is_selection_col(col_ix) || self.is_row_num_col(col_ix)
    }

    pub fn is_primary_data_col(&self, col_ix: usize) -> bool {
        !self.visible_col_indices.is_empty() && col_ix == self.data_col_offset()
    }

    pub fn show_quick_add_row(&self) -> bool {
        !self.read_only && !self.snapshot.schema.columns.is_empty()
    }

    pub fn is_quick_add_row(&self, row_ix: usize) -> bool {
        self.show_quick_add_row() && row_ix == self.snapshot.display_count()
    }

    pub fn visible_column(&self, col_ix: usize) -> Option<&ColumnSchema> {
        let data_ix = col_ix.checked_sub(self.data_col_offset())?;
        let &schema_ix = self.visible_col_indices.get(data_ix)?;
        self.snapshot.schema.columns.get(schema_ix)
    }

    /// Physical names of all currently visible columns in their displayed left-to-right order.
    pub fn visible_column_names(&self) -> Vec<String> {
        self.visible_col_indices
            .iter()
            .filter_map(|&idx| self.snapshot.schema.columns.get(idx).map(|c| c.name.clone()))
            .collect()
    }

    pub fn is_add_column_slot(&self, col_ix: usize) -> bool {
        self.show_add_column && col_ix == self.data_col_offset() + self.visible_col_indices.len()
    }

    pub fn is_column_movable(&self, col_ix: usize) -> bool {
        if self.view_locked
            || self.read_only
            || self.is_gutter_col(col_ix)
            || self.is_primary_data_col(col_ix)
            || self.is_add_column_slot(col_ix)
        {
            return false;
        }
        self.visible_column(col_ix).is_some()
    }

    pub fn is_editing_cell(&self, row_id: RowId, col_name: &str) -> bool {
        self.active_edit
            .as_ref()
            .is_some_and(|e| e.row_id == row_id && e.col_name == col_name)
    }

    pub fn is_editing(&self) -> bool {
        self.active_edit.is_some()
            || self.active_header_edit.is_some()
            || self.quick_add_draft.is_some()
    }

    #[allow(dead_code)]
    pub fn active_inline_input(&self) -> Option<&Entity<InputState>> {
        self.active_edit.as_ref().and_then(|e| e.input.as_ref())
    }

    #[allow(dead_code)]
    pub fn quick_add_input(&self) -> Option<&Entity<InputState>> {
        self.quick_add_draft.as_ref().and_then(|e| e.input.as_ref())
    }

    #[allow(dead_code)]
    pub fn header_rename_input(&self) -> Option<&Entity<InputState>> {
        self.active_header_edit.as_ref().map(|e| &e.input)
    }

    pub fn can_drag_rows(&self) -> bool {
        !self.read_only && !self.is_editing() && self.fill_drag.is_none()
    }

    /// Build the drag payload for grabbing `row_id`'s handle.
    /// When `row_id` belongs to a multi-row selection, drags the entire ancestor-deduplicated
    /// batch in preserved visible order (AC-D4); otherwise drags just `[row_id]`.
    pub(crate) fn build_row_drag_payload(&self, row_id: RowId) -> RowDragPayload {
        let dragged_row_ids = if self.selected_rows.contains(&row_id) && self.selected_rows.len() > 1
        {
            let mut ordered = Vec::with_capacity(self.selected_rows.len());
            let mut seen = HashSet::with_capacity(self.selected_rows.len());
            for vis in &self.snapshot.tree.visible_rows {
                if self.selected_rows.contains(&vis.row_id) && seen.insert(vis.row_id) {
                    ordered.push(vis.row_id);
                }
            }
            let mut hidden: Vec<RowId> = self
                .selected_rows
                .iter()
                .copied()
                .filter(|id| !seen.contains(id) && self.snapshot.rows.contains_key(id))
                .collect();
            hidden.sort_unstable();
            ordered.extend(hidden);
            let roots = dedupe_drag_roots(&self.snapshot, &ordered);
            if roots.is_empty() { vec![row_id] } else { roots }
        } else {
            vec![row_id]
        };
        let title_row_id = dragged_row_ids.first().copied().unwrap_or(row_id);
        let descendant_count = count_batch_descendants(&self.snapshot, &dragged_row_ids);
        RowDragPayload {
            dragged_row_ids,
            title: self.row_drag_title(title_row_id),
            descendant_count,
        }
    }

    fn row_drag_title(&self, row_id: RowId) -> String {
        let raw = self
            .snapshot
            .schema
            .primary_column()
            .map(|col| {
                let val = self.snapshot.cell_value(row_id, col);
                if col.col_type == ColType::Reference {
                    val.as_row_id()
                        .map(|id| self.reference_display_label(col, id))
                        .unwrap_or_default()
                } else {
                    val.display_string()
                }
            })
            .unwrap_or_default();
        if raw.trim().is_empty() {
            format!("#{row_id}")
        } else {
            raw
        }
    }

    fn resolve_row_style(&self, row_id: RowId, is_dark: bool) -> ResolvedStyle {
        let mut resolved = ResolvedStyle::default();
        for col in &self.snapshot.schema.columns {
            if col.options.style_rules.is_empty() {
                continue;
            }
            let val = self.snapshot.cell_value(row_id, col);
            for rule in &col.options.style_rules {
                if rule.target == StyleTarget::Row && rule.matches(val) {
                    if resolved.bg.is_none()
                        && let Some(spec) = rule.bg_color.as_deref()
                    {
                        resolved.bg = theme::resolve_style_bg(spec, is_dark);
                    }
                    if resolved.text.is_none()
                        && let Some(spec) = rule.text_color.as_deref()
                    {
                        resolved.text = theme::resolve_style_text(spec, is_dark);
                    }
                    resolved.bold |= rule.bold;
                    resolved.strikethrough |= rule.strikethrough;
                }
            }
        }
        resolved
    }

    fn resolve_cell_style(
        &self,
        row_id: RowId,
        col: &ColumnSchema,
        value: &CellValue,
        is_dark: bool,
    ) -> ResolvedStyle {
        let mut resolved = self.resolve_row_style(row_id, is_dark);
        let mut cell_bg = None;
        let mut cell_text = None;
        for rule in &col.options.style_rules {
            if rule.target == StyleTarget::Cell && rule.matches(value) {
                if cell_bg.is_none()
                    && let Some(spec) = rule.bg_color.as_deref()
                {
                    cell_bg = theme::resolve_style_bg(spec, is_dark);
                }
                if cell_text.is_none()
                    && let Some(spec) = rule.text_color.as_deref()
                {
                    cell_text = theme::resolve_style_text(spec, is_dark);
                }
                resolved.bold |= rule.bold;
                resolved.strikethrough |= rule.strikethrough;
            }
        }
        resolved.bg = cell_bg;
        if cell_text.is_some() {
            resolved.text = cell_text;
        }
        resolved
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
                    .id(("cell-chk-wrap", (row_id as usize) * 131 + col.id as usize))
                    .w_full()
                    .h_full()
                    .items_center()
                    .justify_center()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(|_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        Checkbox::new(("cell-chk", (row_id as usize) * 131 + col.id as usize))
                            .checked(checked)
                            .on_click(move |next_checked, window, cx| {
                                cx.stop_propagation();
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
                let opt = col.options.choices.iter().find(|c| c.value == text);
                let (dot, bg, fg) = theme::resolve_option_colors(opt, is_dark);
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
                    let opt = col.options.choices.iter().find(|c| &c.value == tag);
                    let (dot, bg, fg) = theme::resolve_option_colors(opt, is_dark);
                    row = row.child(
                        h_flex()
                            .items_center()
                            .gap(px(4.0))
                            .px(px(6.0))
                            .py(px(1.0))
                            .rounded(px(4.0))
                            .bg(bg)
                            .text_color(fg)
                            .text_xs()
                            .line_height(px(15.0))
                            .child(div().w(px(5.0)).h(px(5.0)).rounded_full().bg(dot))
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
            ColType::Attachment => {
                let items = match value {
                    CellValue::Attachments(v) => v.as_slice(),
                    _ => &[],
                };
                if items.is_empty() {
                    return div()
                        .text_xs()
                        .text_color(theme.muted_foreground.opacity(0.5))
                        .child("—")
                        .into_any_element();
                }
                let ws_opt = self.workspace.upgrade();
                let mut row = h_flex().w_full().items_center().gap(px(4.0)).overflow_hidden();
                for item in items.iter().take(3) {
                    let cached_path = if item.is_previewable_image() {
                        ws_opt
                            .as_ref()
                            .and_then(|ws| ws.read(cx).cached_thumbnail_path(&item.sha256))
                    } else {
                        None
                    };
                    if let Some(path) = cached_path {
                        row = row.child(
                            gpui_kit::StyledImage::object_fit(
                                gpui_kit::img(path)
                                    .w(px(18.0))
                                    .h(px(18.0))
                                    .flex_shrink_0()
                                    .rounded(px(3.0)),
                                gpui_kit::ObjectFit::Cover,
                            ),
                        );
                    } else {
                        row = row.child(
                            div()
                                .w(px(18.0))
                                .h(px(18.0))
                                .flex_shrink_0()
                                .rounded(px(3.0))
                                .bg(theme.secondary)
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    Icon::new(if item.is_previewable_image() {
                                        IconName::Image
                                    } else {
                                        IconName::Paperclip
                                    })
                                    .size(px(11.0))
                                    .text_color(theme.muted_foreground),
                                ),
                        );
                    }
                }
                if let Some(first) = items.first() {
                    let text_color = if is_context_ancestor {
                        theme.muted_foreground
                    } else {
                        theme.foreground
                    };
                    row = row.child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_xs()
                            .text_color(text_color)
                            .child(first.filename.clone()),
                    );
                }
                if items.len() > 3 {
                    row = row.child(
                        div()
                            .px(px(4.0))
                            .py(px(1.0))
                            .flex_shrink_0()
                            .rounded(px(4.0))
                            .bg(theme.secondary)
                            .text_size(px(10.0))
                            .text_color(theme.muted_foreground)
                            .child(format!("+{}", items.len() - 3)),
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
            ColType::Url => {
                let raw = match value {
                    CellValue::Text(s) => s.trim(),
                    _ => "",
                };
                if raw.is_empty() {
                    return div()
                        .text_xs()
                        .text_color(theme.muted_foreground.opacity(0.5))
                        .child("—")
                        .into_any_element();
                }
                if is_safe_url(raw) {
                    let full_url = raw.to_string();
                    let label = display_url_text(raw).to_string();
                    let tip_url = full_url.clone();
                    let open_url = full_url.clone();
                    let link_color = if is_context_ancestor {
                        theme.primary.opacity(0.7)
                    } else {
                        theme.primary
                    };
                    h_flex()
                        .w_full()
                        .items_center()
                        .gap(px(4.0))
                        .overflow_hidden()
                        .child(
                            h_flex()
                                .id(("cell-url-link", (row_id as usize) * 131 + col.id as usize))
                                .max_w_full()
                                .items_center()
                                .gap(px(4.0))
                                .overflow_hidden()
                                .cursor_pointer()
                                .text_sm()
                                .text_color(link_color)
                                .hover(|s| s.underline())
                                .tooltip(move |window, cx| {
                                    Tooltip::new(tip_url.clone()).build(window, cx)
                                })
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation();
                                })
                                .on_click(move |_, _, cx| {
                                    cx.stop_propagation();
                                    if is_safe_url(&open_url) {
                                        cx.open_url(&open_url);
                                    }
                                })
                                .child(
                                    div()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_ellipsis()
                                        .child(label),
                                )
                                .child(
                                    Icon::new(IconName::ExternalLink)
                                        .size(px(11.0))
                                        .flex_shrink_0()
                                        .text_color(link_color.opacity(0.8)),
                                ),
                        )
                        .into_any_element()
                } else {
                    // Legacy dirty text converted to URL: safely degrade to non-clickable plain text.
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
                        .child(raw.to_string())
                        .into_any_element()
                }
            }
            ColType::CreatedAt | ColType::UpdatedAt => {
                let CellValue::Timestamp(dt) = value else {
                    return div()
                        .text_xs()
                        .text_color(theme.muted_foreground.opacity(0.5))
                        .child("—")
                        .into_any_element();
                };
                let short_text = format_timestamp_local_short(dt);
                let full_tip = format_timestamp_local_full(dt);
                div()
                    .id(("cell-ts", (row_id as usize) * 131 + col.id as usize))
                    .w_full()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .tooltip(move |window, cx| Tooltip::new(full_tip.clone()).build(window, cx))
                    .child(short_text)
                    .into_any_element()
            }
            ColType::Text if col.options.markdown => {
                let raw = value.display_string();
                let preview = teabloom_core::strip_markdown_preview(&raw, 160);
                let locale = current_locale(cx);
                let tip = locale.markdown_expand_tooltip();
                let color = if is_context_ancestor || preview.is_empty() {
                    theme.muted_foreground
                } else {
                    theme.foreground
                };
                let ws_expand = self.workspace.clone();
                let col_expand = col.name.clone();
                let hover_bg = theme.secondary;
                h_flex()
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .justify_between()
                    .gap(px(4.0))
                    .overflow_hidden()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_sm()
                            .text_color(color)
                            .child(preview),
                    )
                    .child(
                        div()
                            .id(("cell-md-expand", (row_id as usize) * 131 + col.id as usize))
                            .flex()
                            .flex_shrink_0()
                            .items_center()
                            .justify_center()
                            .w(px(20.0))
                            .h(px(20.0))
                            .rounded(px(4.0))
                            .cursor_pointer()
                            .text_color(theme.muted_foreground.opacity(0.8))
                            .hover(move |s| s.bg(hover_bg))
                            .tooltip(move |window, cx| Tooltip::new(tip).build(window, cx))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .on_click(move |_, window, cx| {
                                cx.stop_propagation();
                                let _ = ws_expand.update(cx, |ws, cx| {
                                    ws.open_markdown_focus_modal(
                                        row_id,
                                        col_expand.clone(),
                                        window,
                                        cx,
                                    );
                                });
                            })
                            .child(Icon::new(IconName::Maximize2).size(px(11.0))),
                    )
                    .into_any_element()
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
        if matches!(col.col_type, ColType::SingleSelect | ColType::MultiSelect)
            && let Some(search_input) = &edit.input
        {
            let is_multi = col.col_type == ColType::MultiSelect;
            return self.render_select_dropdown_popover(
                ("cell-select-popover", (edit.row_id as usize) * 31 + col.id as usize),
                col,
                &edit.original_value,
                search_input.clone(),
                is_multi,
                Some(edit.row_id),
                cx,
            );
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

        if col.col_type == ColType::Date
            && let (Some(input), Some(picker)) = (&edit.input, &edit.date_picker)
        {
            let row_id = edit.row_id;
            let col_name = edit.col_name.clone();
            let ws_select = self.workspace.clone();
            let ws_clear = self.workspace.clone();
            let ws_close = self.workspace.clone();
            let col_select = col_name.clone();
            let col_clear = col_name;
            let picker_for_key = picker.clone();
            let input_focus = input.focus_handle(cx);

            let callbacks = DatePickerCallbacks {
                on_select: Rc::new(move |date, window, cx| {
                    let _ = ws_select.update(cx, |ws, cx| {
                        ws.commit_cell_value(
                            row_id,
                            col_select.clone(),
                            CellValue::Date(date),
                            window,
                            cx,
                        );
                    });
                }),
                on_clear: Rc::new(move |window, cx| {
                    let _ = ws_clear.update(cx, |ws, cx| {
                        ws.commit_cell_value(
                            row_id,
                            col_clear.clone(),
                            CellValue::Null,
                            window,
                            cx,
                        );
                    });
                }),
                on_open_change: Rc::new(move |open, window, cx| {
                    if !open {
                        let _ = ws_close.update(cx, |ws, cx| {
                            ws.commit_or_cancel_active_date_edit(window, cx);
                        });
                    }
                }),
            };

            let pop_id = ("cell-date-popover", (row_id as usize) * 31 + col.id as usize);
            let trig_id = ("cell-date-trigger", (row_id as usize) * 31 + col.id as usize);

            return h_flex()
                .w_full()
                .items_center()
                .gap(px(2.0))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_key_down(move |ev: &gpui_kit::KeyDownEvent, window, cx| {
                    let key = ev.keystroke.key.as_str();
                    if matches!(key, "down" | "up" | "pageup" | "pagedown") {
                        cx.stop_propagation();
                        let h = picker_for_key.focus_handle(cx);
                        window.focus(&h, cx);
                        picker_for_key.update(cx, |s, cx| {
                            match key {
                                "down" => s.model.move_focus_days(7),
                                "up" => s.model.move_focus_days(-7),
                                "pageup" => {
                                    if ev.keystroke.modifiers.shift {
                                        s.model.prev_year();
                                    } else {
                                        s.model.prev_month();
                                    }
                                }
                                "pagedown" => {
                                    if ev.keystroke.modifiers.shift {
                                        s.model.next_year();
                                    } else {
                                        s.model.next_month();
                                    }
                                }
                                _ => {}
                            }
                            cx.notify();
                        });
                    }
                })
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(Input::new(input).small().appearance(false).w_full()),
                )
                .child(render_date_picker_popover(
                    pop_id,
                    trig_id,
                    picker.clone(),
                    true,
                    false,
                    Anchor::TopLeft,
                    Some(input_focus),
                    callbacks,
                    cx,
                ))
                .into_any_element();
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

    #[allow(clippy::too_many_arguments)]
    fn render_select_dropdown_popover(
        &self,
        popover_id: (&'static str, usize),
        col: &ColumnSchema,
        current_value: &CellValue,
        search_input: Entity<InputState>,
        is_multi: bool,
        row_id_opt: Option<RowId>,
        cx: &mut Context<TableState<Self>>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let is_dark = theme.is_dark();
        let locale = current_locale(cx);
        let col_name = col.name.clone();
        let choices = col.options.choices.clone();
        let current_single = current_value.display_string();
        let current_multi: Vec<String> = match current_value {
            CellValue::MultiSelect(v) => v.clone(),
            _ => Vec::new(),
        };
        let focus_handle = search_input.focus_handle(cx);
        let ws_close = self.workspace.clone();
        let ws_content = self.workspace.clone();
        let trigger_text = if current_single.is_empty() {
            locale.ph_search_or_create_option().to_string()
        } else {
            current_single.clone()
        };
        let search_for_content = search_input.clone();

        Popover::new(popover_id)
            .anchor(Anchor::TopLeft)
            .w(px(244.0))
            .open(true)
            .track_focus(&focus_handle)
            .on_open_change(move |open, window, cx| {
                if !*open {
                    let _ = ws_close.update(cx, |ws, cx| {
                        if row_id_opt.is_some() {
                            ws.cancel_active_edit(window, cx);
                        }
                    });
                }
            })
            .trigger(
                Button::new(("sel-dd-trigger", popover_id.1))
                    .xsmall()
                    .outline()
                    .w_full()
                    .label(trigger_text),
            )
            .content(move |state, _window, cx| {
                let theme = cx.theme().clone();
                let locale = current_locale(cx);
                let query = search_for_content.read(cx).value().trim().to_string();
                let q_lower = query.to_lowercase();
                let filtered: Vec<_> = choices
                    .iter()
                    .filter(|opt| {
                        q_lower.is_empty() || opt.value.to_lowercase().contains(&q_lower)
                    })
                    .cloned()
                    .collect();
                let exact_exists = !query.is_empty()
                    && choices
                        .iter()
                        .any(|opt| opt.value.eq_ignore_ascii_case(&query));

                let mut list = v_flex().w_full().gap(px(2.0)).max_h(px(200.0));
                for (idx, opt) in filtered.iter().enumerate() {
                    let is_selected = if is_multi {
                        current_multi.iter().any(|v| v == &opt.value)
                    } else {
                        current_single == opt.value
                    };
                    let (dot, bg, fg) = theme::resolve_option_colors(Some(opt), is_dark);
                    let val_str = opt.value.clone();
                    let col_c = col_name.clone();
                    let ws_pick = ws_content.clone();
                    list = list.child(
                        h_flex()
                            .id(("sel-dd-opt", idx))
                            .w_full()
                            .px(px(6.0))
                            .py(px(4.0))
                            .rounded(px(5.0))
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .cursor_pointer()
                            .bg(if is_selected {
                                theme.secondary
                            } else {
                                gpui_kit::transparent_black()
                            })
                            .hover(|s| s.bg(theme.secondary))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .on_click(cx.listener(move |pop_state, _, window, cx| {
                                cx.stop_propagation();
                                let _ = ws_pick.update(cx, |ws, cx| {
                                    if let Some(rid) = row_id_opt {
                                        if is_multi {
                                            ws.toggle_multi_select_option(
                                                rid,
                                                col_c.clone(),
                                                val_str.clone(),
                                                window,
                                                cx,
                                            );
                                        } else {
                                            ws.commit_cell_value(
                                                rid,
                                                col_c.clone(),
                                                CellValue::Text(val_str.clone()),
                                                window,
                                                cx,
                                            );
                                        }
                                    } else if is_multi {
                                        ws.toggle_quick_add_draft_multi_option(
                                            col_c.clone(),
                                            val_str.clone(),
                                            window,
                                            cx,
                                        );
                                    } else {
                                        ws.set_quick_add_draft_value(
                                            col_c.clone(),
                                            CellValue::Text(val_str.clone()),
                                            true,
                                            window,
                                            cx,
                                        );
                                    }
                                });
                                if !is_multi {
                                    pop_state.dismiss(window, cx);
                                }
                                cx.notify();
                            }))
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .px(px(7.0))
                                    .py(px(1.0))
                                    .rounded(px(4.0))
                                    .bg(bg)
                                    .text_color(fg)
                                    .text_xs()
                                    .child(div().w(px(6.0)).h(px(6.0)).rounded_full().bg(dot))
                                    .child(opt.value.clone()),
                            )
                            .when(is_selected, |el| {
                                el.child(
                                    Icon::new(IconName::Check)
                                        .size(px(12.0))
                                        .text_color(theme.primary),
                                )
                            }),
                    );
                }

                if filtered.is_empty() && query.is_empty() {
                    list = list.child(
                        div()
                            .px_2()
                            .py_1()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(locale.select_no_options_hint()),
                    );
                }

                let create_row = if !query.is_empty() && !exact_exists {
                    let q_create = query.clone();
                    let col_c = col_name.clone();
                    let ws_create = ws_content.clone();
                    Some(
                        h_flex()
                            .id("sel-dd-create-opt")
                            .w_full()
                            .px(px(6.0))
                            .py(px(5.0))
                            .rounded(px(5.0))
                            .items_center()
                            .gap(px(6.0))
                            .cursor_pointer()
                            .bg(theme.primary.opacity(0.08))
                            .hover(|s| s.bg(theme.primary.opacity(0.15)))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .on_click(cx.listener(move |pop_state, _, window, cx| {
                                cx.stop_propagation();
                                let _ = ws_create.update(cx, |ws, cx| {
                                    if let Some(rid) = row_id_opt {
                                        ws.create_and_select_option(
                                            rid,
                                            col_c.clone(),
                                            q_create.clone(),
                                            is_multi,
                                            window,
                                            cx,
                                        );
                                    } else {
                                        ws.create_and_select_option_for_draft(
                                            col_c.clone(),
                                            q_create.clone(),
                                            is_multi,
                                            window,
                                            cx,
                                        );
                                    }
                                });
                                if !is_multi {
                                    pop_state.dismiss(window, cx);
                                }
                                cx.notify();
                            }))
                            .child(
                                Icon::new(IconName::Plus)
                                    .size(px(12.0))
                                    .text_color(theme.primary),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_xs()
                                    .text_color(theme.primary)
                                    .child(locale.select_create_option(&query)),
                            ),
                    )
                } else {
                    None
                };

                let ws_clear = ws_content.clone();
                let col_clear = col_name.clone();
                let _ = state;

                v_flex()
                    .w_full()
                    .gap(px(6.0))
                    .on_action(cx.listener(
                        |pop_state, _: &gpui_kit::component::input::Escape, window, cx| {
                            pop_state.dismiss(window, cx);
                        },
                    ))
                    .child(Input::new(&search_for_content).xsmall())
                    .child(list)
                    .children(create_row)
                    .child(
                        h_flex()
                            .w_full()
                            .pt(px(4.0))
                            .border_t_1()
                            .border_color(theme.border)
                            .items_center()
                            .justify_between()
                            .child(
                                Button::new("sel-dd-clear")
                                    .xsmall()
                                    .ghost()
                                    .label(locale.btn_clear_selection())
                                    .on_click(cx.listener(move |pop_state, _, window, cx| {
                                        let _ = ws_clear.update(cx, |ws, cx| {
                                            if let Some(rid) = row_id_opt {
                                                ws.commit_cell_value(
                                                    rid,
                                                    col_clear.clone(),
                                                    CellValue::Null,
                                                    window,
                                                    cx,
                                                );
                                            } else {
                                                ws.set_quick_add_draft_value(
                                                    col_clear.clone(),
                                                    CellValue::Null,
                                                    true,
                                                    window,
                                                    cx,
                                                );
                                            }
                                        });
                                        pop_state.dismiss(window, cx);
                                    })),
                            )
                            .when(is_multi, |el| {
                                el.child(
                                    Button::new("sel-dd-done")
                                        .xsmall()
                                        .primary()
                                        .label(locale.btn_done())
                                        .on_click(cx.listener(|pop_state, _, window, cx| {
                                            pop_state.dismiss(window, cx);
                                        })),
                                )
                            }),
                    )
                    .into_any_element()
            })
            .into_any_element()
    }

    fn render_quick_add_row_td(
        &self,
        col_ix: usize,
        cx: &mut Context<TableState<Self>>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let is_dark = theme.is_dark();
        let locale = current_locale(cx);
        let ws = self.workspace.clone();
        let is_draft_active = self.quick_add_draft.is_some();

        if self.is_selection_col(col_ix) {
            if is_draft_active {
                return h_flex()
                    .id("qa-row-commit-btn")
                    .w_full()
                    .h_full()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        let _ = ws.update(cx, |ws, cx| ws.commit_quick_add_row(window, cx));
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_center()
                            .w(px(18.0))
                            .h(px(18.0))
                            .rounded(px(4.0))
                            .bg(theme.primary)
                            .child(
                                Icon::new(IconName::Check)
                                    .size(px(11.0))
                                    .text_color(theme.primary_foreground),
                            ),
                    )
                    .into_any_element();
            }
            return h_flex()
                .id("qa-row-start-btn")
                .w_full()
                .h_full()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    let _ = ws.update(cx, |ws, cx| ws.begin_quick_add_row_edit(None, window, cx));
                })
                .child(
                    Icon::new(IconName::Plus)
                        .size(px(13.0))
                        .text_color(theme.muted_foreground),
                )
                .into_any_element();
        }

        if self.is_row_num_col(col_ix) {
            return h_flex()
                .w_full()
                .h_full()
                .items_center()
                .justify_end()
                .pr(px(8.0))
                .text_xs()
                .text_color(theme.muted_foreground.opacity(0.6))
                .when(self.show_row_numbers, |el| el.child("+"))
                .into_any_element();
        }

        if self.is_add_column_slot(col_ix) {
            return div().into_any_element();
        }

        let Some(col) = self.visible_column(col_ix).cloned() else {
            return div().into_any_element();
        };

        if col.is_formula || col.col_type == ColType::Formula {
            return div()
                .w_full()
                .text_right()
                .text_xs()
                .text_color(theme.muted_foreground.opacity(0.4))
                .child("fx")
                .into_any_element();
        }

        if let Some(draft) = &self.quick_add_draft {
            let cur_val = draft
                .values
                .get(&col.name)
                .cloned()
                .unwrap_or(CellValue::Null);
            if draft.active_col.as_deref() == Some(col.name.as_str())
                && let Some(inp) = &draft.input
            {
                if matches!(col.col_type, ColType::SingleSelect | ColType::MultiSelect) {
                    return self.render_select_dropdown_popover(
                        ("qa-select-popover", col.id as usize),
                        &col,
                        &cur_val,
                        inp.clone(),
                        col.col_type == ColType::MultiSelect,
                        None,
                        cx,
                    );
                }
                if col.col_type == ColType::Date
                    && let Some(picker) = &draft.date_picker
                {
                    let col_select = col.name.clone();
                    let col_clear = col.name.clone();
                    let ws_sel = ws.clone();
                    let ws_clr = ws.clone();
                    let ws_close = ws.clone();
                    let inp_focus = inp.focus_handle(cx);
                    let callbacks = DatePickerCallbacks {
                        on_select: Rc::new(move |date, window, cx| {
                            let _ = ws_sel.update(cx, |ws, cx| {
                                ws.set_quick_add_draft_value(
                                    col_select.clone(),
                                    CellValue::Date(date),
                                    true,
                                    window,
                                    cx,
                                );
                            });
                        }),
                        on_clear: Rc::new(move |window, cx| {
                            let _ = ws_clr.update(cx, |ws, cx| {
                                ws.set_quick_add_draft_value(
                                    col_clear.clone(),
                                    CellValue::Null,
                                    true,
                                    window,
                                    cx,
                                );
                            });
                        }),
                        on_open_change: Rc::new(move |open, _, cx| {
                            if !open {
                                let _ = ws_close.update(cx, |ws, cx| {
                                    ws.close_quick_add_active_date_picker(cx);
                                });
                            }
                        }),
                    };
                    return h_flex()
                        .w_full()
                        .items_center()
                        .gap(px(2.0))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(Input::new(inp).small().appearance(false).w_full()),
                        )
                        .child(render_date_picker_popover(
                            ("qa-date-popover", col.id as usize),
                            ("qa-date-trigger", col.id as usize),
                            picker.clone(),
                            true,
                            false,
                            Anchor::TopLeft,
                            Some(inp_focus),
                            callbacks,
                            cx,
                        ))
                        .into_any_element();
                }
                return div()
                    .w_full()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(Input::new(inp).small().appearance(false).w_full())
                    .into_any_element();
            }

            let col_click = col.name.clone();
            let ws_cell = ws.clone();
            let display = match col.col_type {
                ColType::Boolean => {
                    let checked = matches!(cur_val, CellValue::Boolean(true));
                    h_flex()
                        .w_full()
                        .h_full()
                        .items_center()
                        .justify_center()
                        .child(render_selection_box(checked, false, &theme))
                        .into_any_element()
                }
                ColType::SingleSelect => {
                    let text = cur_val.display_string();
                    if text.is_empty() {
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground.opacity(0.6))
                            .child("—")
                            .into_any_element()
                    } else {
                        let opt = col.options.choices.iter().find(|c| c.value == text);
                        let (dot, bg, fg) = theme::resolve_option_colors(opt, is_dark);
                        h_flex()
                            .items_center()
                            .gap(px(5.0))
                            .px(px(7.0))
                            .py(px(1.0))
                            .rounded(px(4.0))
                            .bg(bg)
                            .text_color(fg)
                            .text_xs()
                            .child(div().w(px(5.0)).h(px(5.0)).rounded_full().bg(dot))
                            .child(text)
                            .into_any_element()
                    }
                }
                _ => {
                    let text = cur_val.display_string();
                    div()
                        .w_full()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_xs()
                        .text_color(if text.is_empty() {
                            theme.muted_foreground.opacity(0.6)
                        } else {
                            theme.foreground
                        })
                        .child(if text.is_empty() && self.is_primary_data_col(col_ix) {
                            locale.ph_quick_add_row().to_string()
                        } else {
                            text
                        })
                        .into_any_element()
                }
            };

            return h_flex()
                .id(("qa-draft-cell", col.id as usize))
                .w_full()
                .h_full()
                .items_center()
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    let _ = ws_cell.update(cx, |ws, cx| {
                        ws.begin_quick_add_row_edit(Some(col_click.clone()), window, cx);
                    });
                })
                .child(display)
                .into_any_element();
        }

        let col_click = col.name.clone();
        let ws_cell = ws;
        let defaults = build_default_row_values(&self.snapshot.schema, None);
        let preview_text = if self.is_primary_data_col(col_ix) {
            defaults
                .get(&col.name)
                .map(CellValue::display_string)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| locale.quick_add_row_placeholder().to_string())
        } else {
            defaults
                .get(&col.name)
                .map(CellValue::display_string)
                .unwrap_or_default()
        };

        h_flex()
            .id(("qa-idle-cell", col.id as usize))
            .w_full()
            .h_full()
            .items_center()
            .cursor_pointer()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                let _ = ws_cell.update(cx, |ws, cx| {
                    ws.begin_quick_add_row_edit(Some(col_click.clone()), window, cx);
                });
            })
            .child(
                div()
                    .w_full()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_xs()
                    .text_color(theme.muted_foreground.opacity(if self.is_primary_data_col(col_ix) {
                        0.75
                    } else {
                        0.45
                    }))
                    .child(preview_text),
            )
            .into_any_element()
    }

    fn render_group_header_td(
        &self,
        row_ix: usize,
        col_ix: usize,
        header: &GroupHeaderRow,
        cx: &mut Context<TableState<Self>>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let locale = current_locale(cx);
        let is_dark = theme.is_dark();
        let ws = self.workspace.clone();
        let key_click = header.key.clone();

        let make_clickable = move |id_prefix: &'static str| {
            let ws_c = ws.clone();
            let k_c = key_click.clone();
            h_flex()
                .id((id_prefix, row_ix * 256 + col_ix))
                .w_full()
                .h_full()
                .items_center()
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    let _ = ws_c.update(cx, |ws, cx| {
                        ws.toggle_group_collapsed(k_c.clone(), cx);
                    });
                })
        };

        if self.is_selection_col(col_ix) {
            let chevron = if header.collapsed {
                IconName::ChevronRight
            } else {
                IconName::ChevronDown
            };
            return make_clickable("grp-hdr-toggle")
                .justify_center()
                .child(
                    Icon::new(chevron)
                        .size(px(14.0))
                        .text_color(theme.muted_foreground),
                )
                .into_any_element();
        }

        if self.is_row_num_col(col_ix) || self.is_add_column_slot(col_ix) {
            return make_clickable("grp-hdr-spacer").into_any_element();
        }

        let Some(col) = self.visible_column(col_ix) else {
            return make_clickable("grp-hdr-empty").into_any_element();
        };

        let agg_el = header.aggregates.get(&col.name).map(|agg| {
            let formatted = format_group_agg(agg, locale, col.options.unit.as_deref());
            let is_empty = matches!(agg, GroupAggValue::Empty);
            div()
                .flex_shrink_0()
                .font_family(theme.mono_font_family.clone())
                .text_xs()
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .text_color(if is_empty {
                    theme.muted_foreground.opacity(0.6)
                } else {
                    theme.foreground.opacity(0.85)
                })
                .child(formatted)
        });

        if self.is_primary_data_col(col_ix) {
            let badge_el = if header.key.is_some() {
                let opt = SelectOption {
                    value: header.label.clone(),
                    color: header.color.clone(),
                    bg_color: header.bg_color.clone(),
                    text_color: header.text_color.clone(),
                };
                let (dot, bg, fg) = theme::resolve_option_colors(Some(&opt), is_dark);
                h_flex()
                    .items_center()
                    .gap(px(5.0))
                    .px(px(7.0))
                    .py(px(1.5))
                    .rounded(px(999.0))
                    .bg(bg)
                    .child(div().size(px(6.0)).rounded(px(999.0)).bg(dot))
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(fg)
                            .child(header.label.clone()),
                    )
                    .into_any_element()
            } else {
                h_flex()
                    .items_center()
                    .px(px(7.0))
                    .py(px(1.5))
                    .rounded(px(999.0))
                    .bg(theme.muted.opacity(0.75))
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .text_color(theme.muted_foreground)
                            .child(locale.group_uncategorized()),
                    )
                    .into_any_element()
            };

            let count_badge = div()
                .px(px(6.0))
                .py(px(1.0))
                .rounded(px(999.0))
                .bg(theme.background.opacity(0.7))
                .font_family(theme.mono_font_family.clone())
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(crate::i18n::format_usize(header.row_count));

            return make_clickable("grp-hdr-primary")
                .justify_between()
                .gap_2()
                .overflow_hidden()
                .child(
                    h_flex()
                        .min_w_0()
                        .items_center()
                        .gap(px(6.0))
                        .overflow_hidden()
                        .child(badge_el)
                        .child(count_badge),
                )
                .children(agg_el)
                .into_any_element();
        }

        let align_right = col.col_type.is_numeric() || col.is_formula;
        make_clickable("grp-hdr-agg")
            .when(align_right, |el| el.justify_end())
            .overflow_hidden()
            .children(agg_el)
            .into_any_element()
    }

    fn build_column_menu(
        &self,
        menu: PopupMenu,
        col_name: String,
        is_primary: bool,
        cx: &App,
    ) -> PopupMenu {
        let locale = current_locale(cx);
        let read_only = self.read_only;
        let view_locked = self.view_locked;
        let can_hide = !view_locked && self.visible_col_indices.len() > 1;
        let can_delete = !read_only && self.snapshot.schema.columns.len() > 1;
        let has_custom_width = self.column_widths.contains_key(&col_name);
        let ws = self.workspace.clone();
        let ws_rename = ws.clone();
        let col_rename = col_name.clone();
        let ws_edit = ws.clone();
        let col_edit = col_name.clone();
        let ws_styles = ws.clone();
        let col_styles = col_name.clone();
        let ws_filter = ws.clone();
        let col_filter = col_name.clone();
        let ws_asc = ws.clone();
        let col_asc = col_name.clone();
        let ws_desc = ws.clone();
        let col_desc = col_name.clone();
        let ws_clear = ws.clone();
        let ws_freeze = ws.clone();
        let ws_reset_width = ws.clone();
        let col_reset_width = col_name.clone();
        let ws_hide = ws.clone();
        let col_hide = col_name.clone();
        let ws_del = ws.clone();
        let col_del = col_name;
        let is_frozen = self.freeze_first_column;

        let mut menu = menu
            .item(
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
            .item(
                PopupMenuItem::new(locale.col_menu_styles())
                    .icon(IconName::SlidersHorizontal)
                    .disabled(read_only)
                    .on_click(move |_, window, cx| {
                        let _ = ws_styles.update(cx, |ws, cx| {
                            ws.open_edit_column_tab(
                                col_styles.clone(),
                                EditColumnTab::Styles,
                                window,
                                cx,
                            );
                        });
                    }),
            )
            .separator()
            .item(
                PopupMenuItem::new(locale.col_menu_filter_by())
                    .icon(IconName::SlidersHorizontal)
                    .disabled(view_locked)
                    .on_click(move |_, window, cx| {
                        let _ = ws_filter.update(cx, |ws, cx| {
                            ws.open_filter_for_column(col_filter.clone(), window, cx);
                        });
                    }),
            )
            .item(
                PopupMenuItem::new(locale.col_menu_sort_asc())
                    .icon(IconName::SortAscending)
                    .disabled(view_locked)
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
                    .disabled(view_locked)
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
            .item(
                PopupMenuItem::new(locale.col_menu_clear_sort())
                    .disabled(view_locked)
                    .on_click(move |_, window, cx| {
                        let _ = ws_clear.update(cx, |ws, cx| {
                            ws.set_view_sort(None, window, cx);
                        });
                    }),
            )
            .separator();

        if is_primary {
            let freeze_label = if is_frozen {
                locale.col_menu_unfreeze_first_column()
            } else {
                locale.col_menu_freeze_first_column()
            };
            menu = menu.item(
                PopupMenuItem::new(freeze_label)
                    .icon(IconName::PanelLeft)
                    .disabled(view_locked)
                    .on_click(move |_, window, cx| {
                        let _ = ws_freeze.update(cx, |ws, cx| {
                            ws.toggle_freeze_first_column(window, cx);
                        });
                    }),
            );
        }

        menu.item(
            PopupMenuItem::new(locale.col_menu_reset_width())
                .icon(IconName::RefreshCw)
                .disabled(!has_custom_width || view_locked)
                .on_click(move |_, window, cx| {
                    let _ = ws_reset_width.update(cx, |ws, cx| {
                        ws.reset_column_width(col_reset_width.clone(), window, cx);
                    });
                }),
        )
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
    }

    #[allow(clippy::too_many_arguments)]
    fn append_row_menu_items(
        &self,
        menu: PopupMenu,
        row_id: RowId,
        has_children: bool,
        is_expanded: bool,
        is_tree: bool,
        read_only: bool,
        in_multi: bool,
        is_row_selected: bool,
        target_count: usize,
        include_move_and_select: bool,
        cx: &App,
    ) -> PopupMenu {
        let locale = current_locale(cx);
        let ws = self.workspace.clone();
        let ws_copy = ws.clone();
        let ws_paste_new = ws.clone();
        let ws_dup = ws.clone();
        let ws_batch = ws.clone();
        let ws_sib = ws.clone();
        let ws_child = ws.clone();
        let ws_up = ws.clone();
        let ws_down = ws.clone();
        let ws_indent = ws.clone();
        let ws_outdent = ws.clone();
        let ws_fold = ws.clone();
        let ws_sel = ws.clone();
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
            .when(include_move_and_select, |m| {
                m.item(
                    PopupMenuItem::new(locale.ctx_paste_as_new_rows())
                        .icon(IconName::ClipboardPaste)
                        .disabled(read_only)
                        .on_click(move |_, window, cx| {
                            let _ = ws_paste_new.update(cx, |ws, cx| {
                                ws.paste_as_new_rows(None, window, cx);
                            });
                        }),
                )
            })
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
            m = m.separator();
            if include_move_and_select {
                m = m
                    .item(
                        PopupMenuItem::new(locale.ctx_move_up())
                            .icon(IconName::ArrowUp)
                            .disabled(read_only)
                            .on_click(move |_, window, cx| {
                                let _ = ws_up.update(cx, |ws, cx| {
                                    if !in_multi {
                                        ws.select_row_by_id(row_id, cx);
                                    }
                                    ws.move_selected_row_vertical(-1, window, cx);
                                });
                            }),
                    )
                    .item(
                        PopupMenuItem::new(locale.ctx_move_down())
                            .icon(IconName::ArrowDown)
                            .disabled(read_only)
                            .on_click(move |_, window, cx| {
                                let _ = ws_down.update(cx, |ws, cx| {
                                    if !in_multi {
                                        ws.select_row_by_id(row_id, cx);
                                    }
                                    ws.move_selected_row_vertical(1, window, cx);
                                });
                            }),
                    );
            }
            m = m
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
            if include_move_and_select && has_children {
                m = m.item(
                    PopupMenuItem::new(if is_expanded {
                        locale.ctx_collapse_node()
                    } else {
                        locale.ctx_expand_node()
                    })
                    .icon(if is_expanded {
                        IconName::FoldVertical
                    } else {
                        IconName::UnfoldVertical
                    })
                    .on_click(move |_, window, cx| {
                        let _ = ws_fold.update(cx, |ws, cx| {
                            ws.select_row_by_id(row_id, cx);
                            ws.handle_toggle_expand_selected(window, cx);
                        });
                    }),
                );
            }
        }

        if include_move_and_select {
            m = m.separator().item(
                PopupMenuItem::new(if is_row_selected {
                    locale.ctx_deselect_row()
                } else {
                    locale.ctx_select_row()
                })
                .icon(IconName::ListChecks)
                .on_click(move |_, _, cx| {
                    let _ = ws_sel.update(cx, |ws, cx| {
                        ws.toggle_row_selection_by_id(row_id, false, cx);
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
}

impl TableDelegate for TreeGridDelegate {
    fn columns_count(&self, _cx: &App) -> usize {
        self.data_col_offset() + self.visible_col_indices.len() + usize::from(self.show_add_column)
    }

    fn rows_count(&self, _cx: &App) -> usize {
        self.snapshot.display_count() + usize::from(self.show_quick_add_row())
    }

    fn column(&self, col_ix: usize, _cx: &App) -> Column {
        if self.is_selection_col(col_ix) {
            let mut c = Column::new("__select__", "")
                .width(px(ROW_SELECT_COL_WIDTH_PX))
                .min_width(px(ROW_SELECT_COL_WIDTH_PX))
                .max_width(px(ROW_SELECT_COL_WIDTH_PX))
                .p_0()
                .selectable(false)
                .resizable(false)
                .movable(false);
            if self.freeze_first_column {
                c = c.fixed_left();
            }
            return c;
        }
        if self.is_row_num_col(col_ix) {
            let w = self.row_handle_col_width_px();
            let label = if self.show_row_numbers { "#" } else { "" };
            let mut c = Column::new("__row_num__", label)
                .width(px(w))
                .min_width(px(w))
                .max_width(px(w))
                .p_0()
                .selectable(false)
                .resizable(false)
                .movable(false);
            if self.freeze_first_column {
                c = c.fixed_left();
            }
            return c;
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

        let resolved_width = self.resolved_column_width(col);
        let can_move = self.is_column_movable(col_ix);
        let mut c = Column::new(col.name.clone(), col.display_name.clone())
            .width(px(resolved_width))
            .min_width(px(MIN_COLUMN_WIDTH_PX))
            .max_width(px(MAX_COLUMN_WIDTH_PX))
            .resizable(!self.view_locked)
            .movable(can_move);

        if self.freeze_first_column && self.is_primary_data_col(col_ix) {
            c = c.fixed_left();
        }
        if col.col_type.is_numeric() || col.is_formula {
            c = c.text_right();
        } else if col.col_type == ColType::Boolean {
            c = c.text_center();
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
            let ws_ctx = ws.clone();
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
                .context_menu(move |menu, _, cx| {
                    let locale = current_locale(cx);
                    let ws_all = ws_ctx.clone();
                    let ws_clr = ws_ctx.clone();
                    menu.item(
                        PopupMenuItem::new(locale.menu_select_all())
                            .icon(IconName::ListChecks)
                            .on_click(move |_, _, cx| {
                                let _ = ws_all.update(cx, |ws, cx| ws.select_all_visible_rows(cx));
                            }),
                    )
                    .item(
                        PopupMenuItem::new(locale.btn_clear_selection()).on_click(move |_, _, cx| {
                            let _ = ws_clr.update(cx, |ws, cx| {
                                ws.clear_multi_selection(cx);
                            });
                        }),
                    )
                })
                .child(render_selection_box(all_selected, some_selected, theme))
                .into_any_element();
        }
        if self.is_row_num_col(col_ix) {
            let ws_rn = self.workspace.clone();
            let show_nums = self.show_row_numbers;
            return h_flex()
                .id("grid-hdr-row-num")
                .w_full()
                .h_full()
                .items_center()
                .when(show_nums, |el| el.justify_end().pr(px(8.0)))
                .when(!show_nums, |el| el.justify_center())
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .context_menu(move |menu, _, cx| {
                    let locale = current_locale(cx);
                    let ws_t = ws_rn.clone();
                    menu.item(
                        PopupMenuItem::new(if show_nums {
                            locale.ctx_hide_row_numbers()
                        } else {
                            locale.ctx_show_row_numbers()
                        })
                        .icon(if show_nums {
                            IconName::EyeOff
                        } else {
                            IconName::Eye
                        })
                        .on_click(move |_, window, cx| {
                            let _ = ws_t.update(cx, |ws, cx| ws.toggle_row_numbers(window, cx));
                        }),
                    )
                })
                .when(show_nums, |el| el.child("#"))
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
                .on_click(move |event, window, cx| {
                    if event.click_count() == 2 && !read_only {
                        cx.stop_propagation();
                        let _ = ws_dbl.update(cx, |ws, cx| {
                            ws.begin_edit_column_header(col_dbl.clone(), window, cx);
                        });
                    }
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

        let edit_popover_anchor = if is_edit_popover_open {
            let ws_close = ws.clone();
            let ws_content = ws.clone();
            Some(
                Popover::new(("col-edit-popover", col.id as usize))
                    .anchor(Anchor::TopRight)
                    .w(px(372.0))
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
                    .into_any_element(),
            )
        } else {
            None
        };

        let total_sorts = self.snapshot.sorts.len();
        let active_sort_match = self
            .snapshot
            .sorts
            .iter()
            .enumerate()
            .find(|(_, s)| s.column_name == col.name && s.direction != SortDirection::None)
            .map(|(idx, s)| (idx + 1, s.direction));

        let sort_indicator = active_sort_match.map(|(rank, dir)| {
            let sort_icon = match dir {
                SortDirection::Ascending => IconName::ArrowUp,
                SortDirection::Descending => IconName::ArrowDown,
                SortDirection::None => IconName::ArrowDownUp,
            };
            let is_multi = total_sorts >= 2;
            let accent = theme::live_accent(is_dark);
            h_flex()
                .id(("col-hdr-sort-ind", col.id as usize))
                .flex_shrink_0()
                .items_center()
                .justify_center()
                .gap(px(1.0))
                .px(px(3.0))
                .rounded(px(3.0))
                .child(Icon::new(sort_icon).size(px(12.0)).text_color(accent))
                .when(is_multi, |el| {
                    el.child(
                        div()
                            .text_size(px(10.0))
                            .line_height(px(12.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(accent)
                            .child(format!("{rank}")),
                    )
                })
                .into_any_element()
        });

        let col_ctx_name = col.name.clone();
        let is_primary = self.is_primary_data_col(col_ix);
        let table_ent = cx.entity();
        h_flex()
            .id(("col-hdr-wrap", col.id as usize))
            .w_full()
            .h_full()
            .items_center()
            .justify_between()
            .gap(px(4.0))
            .overflow_hidden()
            .context_menu(move |menu, _, cx| {
                table_ent.read(cx).delegate().build_column_menu(
                    menu,
                    col_ctx_name.clone(),
                    is_primary,
                    cx,
                )
            })
            .child(title_slot)
            .when(!is_editing_header, |row| {
                row.children(sort_indicator).children(edit_popover_anchor)
            })
            .into_any_element()
    }

    fn render_header(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        let mut header = div().id("header").relative();
        let can_root_drop = self.can_drag_rows() && !self.snapshot.is_grouped();
        if can_root_drop {
            let ws_move = self.workspace.clone();
            let ws_drop = self.workspace.clone();
            header = header
                .on_drag_move::<RowDragPayload>(
                    move |e: &DragMoveEvent<RowDragPayload>, window, cx| {
                        if e.bounds.contains(&e.event.position) {
                            let ids = e.drag(cx).dragged_row_ids.clone();
                            let _ = ws_move.update(cx, |ws, cx| {
                                ws.update_row_drag_root_zone(&ids, true, window, cx);
                            });
                        } else {
                            let _ = ws_move.update(cx, |ws, cx| {
                                ws.clear_row_drag_target_if(RowDropAnchor::TopRoot, cx);
                            });
                        }
                    },
                )
                .on_drop::<RowDragPayload>(move |payload, window, cx| {
                    let ids = payload.dragged_row_ids.clone();
                    let _ = ws_drop.update(cx, |ws, cx| {
                        ws.commit_row_drag_drop(
                            ids,
                            RowDropAnchor::TopRoot,
                            None,
                            false,
                            window,
                            cx,
                        );
                    });
                });
        }

        if cx.has_active_drag()
            && let Some(preview) = self
                .row_drop_preview
                .filter(|p| p.anchor() == RowDropAnchor::TopRoot)
        {
            let primary = cx.theme().primary;
            let is_dark = cx.theme().is_dark();
            let locale = current_locale(cx);
            let indent_px = self.gutter_width_px()
                + if self.snapshot.is_tree_view() {
                    8.0
                } else {
                    0.0
                };
            match preview {
                RowDropPreview::Allowed(target) => {
                    header = header.child(render_drop_insertion_line(
                        indent_px,
                        false,
                        target.promotes_to_root,
                        primary,
                        cx.theme().primary_foreground,
                        locale,
                    ));
                }
                RowDropPreview::Blocked { reason, .. } => {
                    let danger = theme::error_color(is_dark);
                    header = header
                        .bg(danger.opacity(0.08))
                        .child(render_drop_badge_right(
                            blocked_reason_label(reason, locale),
                            danger,
                            cx.theme().background,
                        ));
                }
            }
        }

        header
    }

    fn render_tr(
        &mut self,
        row_ix: usize,
        _window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        let mut row = div().id(("row", row_ix)).relative();
        let can_drag = self.can_drag_rows();
        let is_grouped = self.snapshot.is_grouped();

        // Quick-add row and empty filler rows below the last data row act as the bottom root drop zone (AC-D2).
        let is_bottom_root_slot =
            self.is_quick_add_row(row_ix) || self.snapshot.display_row(row_ix).is_none();
        if is_bottom_root_slot {
            if self.is_quick_add_row(row_ix) && self.quick_add_draft.is_some() {
                row = row.bg(cx.theme().primary.opacity(0.06));
            }
            if can_drag && !is_grouped {
                let ws_move = self.workspace.clone();
                let ws_drop = self.workspace.clone();
                row = row
                    .on_drag_move::<RowDragPayload>(
                        move |e: &DragMoveEvent<RowDragPayload>, window, cx| {
                            if e.bounds.contains(&e.event.position) {
                                let ids = e.drag(cx).dragged_row_ids.clone();
                                let _ = ws_move.update(cx, |ws, cx| {
                                    ws.update_row_drag_root_zone(&ids, false, window, cx);
                                });
                            } else {
                                let _ = ws_move.update(cx, |ws, cx| {
                                    ws.clear_row_drag_target_if(RowDropAnchor::BottomRoot, cx);
                                });
                            }
                        },
                    )
                    .on_drop::<RowDragPayload>(move |payload, window, cx| {
                        let ids = payload.dragged_row_ids.clone();
                        let _ = ws_drop.update(cx, |ws, cx| {
                            ws.commit_row_drag_drop(
                                ids,
                                RowDropAnchor::BottomRoot,
                                None,
                                false,
                                window,
                                cx,
                            );
                        });
                    });

                // Render the bottom root insertion indicator cleanly on the first row directly below data rows.
                let is_first_bottom_row = row_ix == self.snapshot.display_count();
                if is_first_bottom_row
                    && cx.has_active_drag()
                    && let Some(preview) = self
                        .row_drop_preview
                        .filter(|p| p.anchor() == RowDropAnchor::BottomRoot)
                {
                    let primary = cx.theme().primary;
                    let is_dark = cx.theme().is_dark();
                    let locale = current_locale(cx);
                    let indent_px = self.gutter_width_px()
                        + if self.snapshot.is_tree_view() {
                            8.0
                        } else {
                            0.0
                        };
                    match preview {
                        RowDropPreview::Allowed(target) => {
                            row = row.child(render_drop_insertion_line(
                                indent_px,
                                true,
                                target.promotes_to_root,
                                primary,
                                cx.theme().primary_foreground,
                                locale,
                            ));
                        }
                        RowDropPreview::Blocked { reason, .. } => {
                            let danger = theme::error_color(is_dark);
                            row = row
                                .bg(danger.opacity(0.08))
                                .child(render_drop_badge_right(
                                    blocked_reason_label(reason, locale),
                                    danger,
                                    cx.theme().background,
                                ));
                        }
                    }
                }
            }
            return row;
        }

        match self.snapshot.display_row(row_ix) {
            Some(DisplayRow::GroupHeader(_)) => row
                .bg(cx.theme().secondary.opacity(0.65))
                .border_b_1()
                .border_color(cx.theme().border.opacity(0.65)),
            Some(DisplayRow::Data(vis)) => {
                let row_id = vis.row_id;
                let is_tree = self.snapshot.is_tree_view();
                let gutter_px = self.gutter_width_px();
                let drop_preview = if cx.has_active_drag() {
                    self.row_drop_preview
                        .filter(|p| p.anchor() == RowDropAnchor::Row(row_id))
                } else {
                    None
                };

                row = row.on_hover(cx.listener(
                    move |table, hovered: &bool, _window, cx| {
                        let d = table.delegate_mut();
                        if *hovered {
                            if d.hovered_row_id != Some(row_id) {
                                d.hovered_row_id = Some(row_id);
                                cx.notify();
                            }
                        } else if d.hovered_row_id == Some(row_id) {
                            d.hovered_row_id = None;
                            cx.notify();
                        }
                    },
                ));

                if self.fill_drag.is_some() {
                    let ws_move = self.workspace.clone();
                    row = row.on_mouse_move(move |_, _, cx| {
                        let _ = ws_move.update(cx, |ws, cx| ws.update_fill_drag(row_ix, cx));
                    });
                }

                if can_drag {
                    let ws_drag_move = self.workspace.clone();
                    let ws_drop = self.workspace.clone();
                    // Capture exact painted row bounds so `on_drop` can always compute exact
                    // fallback drop geometry even on fast drags / WASM pointermove coalescing.
                    let row_bounds = Rc::new(Cell::new(Bounds::<Pixels>::default()));
                    let bounds_prepaint = row_bounds.clone();
                    let bounds_drop = row_bounds;
                    row = row
                        .child(
                            gpui_kit::canvas(
                                move |bounds, _, _| {
                                    bounds_prepaint.set(bounds);
                                },
                                |_, _, _, _| {},
                            )
                            .absolute()
                            .top_0()
                            .left_0()
                            .size_full(),
                        )
                        .on_drag_move::<RowDragPayload>(
                            move |e: &DragMoveEvent<RowDragPayload>, window, cx| {
                                if e.bounds.contains(&e.event.position)
                                    && e.bounds.size.height > px(0.0)
                                {
                                    let y_ratio = ((e.event.position.y - e.bounds.origin.y)
                                        / e.bounds.size.height)
                                        .clamp(0.0, 1.0);
                                    let x_in_row = f32::from(e.event.position.x - e.bounds.origin.x);
                                    let pull_left = is_pull_left_to_root(x_in_row, gutter_px);
                                    let dragged_ids = e.drag(cx).dragged_row_ids.clone();
                                    let _ = ws_drag_move.update(cx, |ws, cx| {
                                        ws.update_row_drag_target(
                                            &dragged_ids,
                                            row_id,
                                            y_ratio,
                                            pull_left,
                                            window,
                                            cx,
                                        );
                                    });
                                } else {
                                    let _ = ws_drag_move.update(cx, |ws, cx| {
                                        ws.clear_row_drag_target_if(RowDropAnchor::Row(row_id), cx);
                                    });
                                }
                            },
                        )
                        .on_drop::<RowDragPayload>(move |payload, window, cx| {
                            let b = bounds_drop.get();
                            let pos = window.mouse_position();
                            let fallback_y_ratio = (b.size.height > px(0.0))
                                .then(|| ((pos.y - b.origin.y) / b.size.height).clamp(0.0, 1.0));
                            let fallback_pull_left = b.size.width > px(0.0)
                                && is_pull_left_to_root(
                                    f32::from(pos.x - b.origin.x),
                                    gutter_px,
                                );
                            let dragged_ids = payload.dragged_row_ids.clone();
                            let _ = ws_drop.update(cx, |ws, cx| {
                                ws.commit_row_drag_drop(
                                    dragged_ids,
                                    RowDropAnchor::Row(row_id),
                                    fallback_y_ratio,
                                    fallback_pull_left,
                                    window,
                                    cx,
                                );
                            });
                        });
                }

                let is_dark = cx.theme().is_dark();
                let primary = cx.theme().primary;
                let primary_fg = cx.theme().primary_foreground;
                let locale = current_locale(cx);
                let subtree_block = self.active_subtree_block();
                let in_subtree_block = subtree_block.is_some_and(|b| b.contains(row_ix));
                let is_block_root = subtree_block.is_some_and(|b| b.is_root(row_ix));
                let is_block_end = subtree_block.is_some_and(|b| b.is_end(row_ix));
                let is_direct_parent = subtree_block.is_some_and(|b| b.is_direct_parent(row_ix));
                let in_direct_subblock =
                    subtree_block.is_some_and(|b| b.in_direct_parent_subblock(row_ix));

                let block_bg = if in_subtree_block {
                    let alpha = if is_dark {
                        if is_block_root || is_direct_parent {
                            0.082
                        } else if in_direct_subblock {
                            0.062
                        } else {
                            0.046
                        }
                    } else if is_block_root || is_direct_parent {
                        0.058
                    } else if in_direct_subblock {
                        0.044
                    } else {
                        0.032
                    };
                    Some(primary.opacity(alpha))
                } else {
                    None
                };

                let suppress_subtree_rail = matches!(
                    drop_preview,
                    Some(
                        RowDropPreview::Allowed(RowDropTarget {
                            position: RowDropPosition::Into,
                            ..
                        }) | RowDropPreview::Blocked { .. }
                    )
                );

                match drop_preview {
                    Some(RowDropPreview::Allowed(target)) => match target.position {
                        RowDropPosition::Into => {
                            row = row
                                .bg(primary.opacity(0.11))
                                .border_1()
                                .border_color(primary)
                                .child(render_drop_badge_right(
                                    locale.row_drag_badge_set_as_child(),
                                    primary,
                                    primary_fg,
                                ));
                        }
                        RowDropPosition::Before | RowDropPosition::After => {
                            if self.selected_rows.contains(&row_id) {
                                row = row.bg(primary.opacity(0.11));
                            } else {
                                let row_style = self.resolve_row_style(row_id, is_dark);
                                if let Some(bg) = row_style.bg.or(block_bg) {
                                    row = row.bg(bg);
                                }
                            }
                            let indent_px = gutter_px
                                + if is_tree {
                                    (target.indicator_depth as f32) * 18.0 + 8.0
                                } else {
                                    0.0
                                };
                            let is_before = target.position == RowDropPosition::Before;
                            row = row.child(render_drop_insertion_line(
                                indent_px,
                                is_before,
                                target.promotes_to_root,
                                primary,
                                primary_fg,
                                locale,
                            ));
                        }
                    },
                    Some(RowDropPreview::Blocked { reason, .. }) => {
                        let danger = theme::error_color(is_dark);
                        row = row
                            .bg(danger.opacity(0.08))
                            .border_1()
                            .border_color(danger.opacity(0.75))
                            .child(render_drop_badge_right(
                                blocked_reason_label(reason, locale),
                                danger,
                                cx.theme().background,
                            ));
                    }
                    None => {
                        if self.selected_rows.contains(&row_id) {
                            row = row.bg(primary.opacity(0.11));
                        } else {
                            let row_style = self.resolve_row_style(row_id, is_dark);
                            if let Some(bg) = row_style.bg.or(block_bg) {
                                row = row.bg(bg);
                            }
                        }
                    }
                }

                // Continuous left accent rail + subtle top/bottom hairlines delineating the active parent block.
                if in_subtree_block && !suppress_subtree_rail {
                    let rail_alpha = if is_block_root || is_direct_parent {
                        if is_dark { 0.78 } else { 0.72 }
                    } else if in_direct_subblock {
                        if is_dark { 0.56 } else { 0.52 }
                    } else if is_dark {
                        0.44
                    } else {
                        0.40
                    };
                    let boundary_alpha = if is_dark { 0.28 } else { 0.22 };
                    row = row.child(
                        div()
                            .absolute()
                            .left_0()
                            .top_0()
                            .bottom_0()
                            .w(px(3.0))
                            .bg(primary.opacity(rail_alpha)),
                    );
                    if is_block_root {
                        row = row.child(
                            div()
                                .absolute()
                                .left(px(3.0))
                                .right_0()
                                .top_0()
                                .h(px(1.0))
                                .bg(primary.opacity(boundary_alpha)),
                        );
                    }
                    if is_block_end {
                        row = row.child(
                            div()
                                .absolute()
                                .left(px(3.0))
                                .right_0()
                                .bottom_0()
                                .h(px(1.0))
                                .bg(primary.opacity(boundary_alpha)),
                        );
                    }
                }
                row
            }
            None => row,
        }
    }
    fn context_menu(
        &mut self,
        row_ix: usize,
        menu: gpui_kit::component::menu::PopupMenu,
        _window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> gpui_kit::component::menu::PopupMenu {
        let Some(visible) = self.snapshot.data_row_at(row_ix).cloned() else {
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
        let ws_paste_new = ws.clone();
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
                PopupMenuItem::new(locale.ctx_paste_as_new_rows())
                    .icon(IconName::ClipboardPaste)
                    .disabled(read_only)
                    .on_click(move |_, window, cx| {
                        let _ = ws_paste_new.update(cx, |ws, cx| {
                            ws.paste_as_new_rows(None, window, cx);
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
        _col_ix: usize,
        _sort: ColumnSort,
        _window: &mut Window,
        _cx: &mut Context<TableState<Self>>,
    ) {
        // Header left-click sorting is intentionally disabled to prevent accidental triggers;
        // sorting is controlled via the column header context menu and toolbar Sort panel.
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        if self.is_quick_add_row(row_ix) {
            return self.render_quick_add_row_td(col_ix, cx);
        }
        if let Some(DisplayRow::GroupHeader(header)) = self.snapshot.display_row(row_ix).cloned() {
            return self.render_group_header_td(row_ix, col_ix, &header, cx);
        }
        if self.is_selection_col(col_ix) {
            let Some(visible) = self.snapshot.data_row_at(row_ix).cloned() else {
                return div().into_any_element();
            };
            let row_id = visible.row_id;
            let checked = self.selected_rows.contains(&row_id);
            let theme = cx.theme();
            let ws = self.workspace.clone();
            let table_ent = cx.entity();
            let is_tree = self.snapshot.is_tree_view();
            let read_only = self.read_only;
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
                .context_menu(move |menu, _, cx| {
                    let d = table_ent.read(cx).delegate();
                    let is_sel = d.selected_rows.contains(&row_id);
                    let in_multi = is_sel && d.selected_rows.len() > 1;
                    let count = if in_multi { d.selected_rows.len() } else { 1 };
                    d.append_row_menu_items(
                        menu,
                        row_id,
                        visible.has_children,
                        visible.is_expanded,
                        is_tree,
                        read_only,
                        in_multi,
                        is_sel,
                        count,
                        true,
                        cx,
                    )
                })
                .child(render_selection_box(checked, false, theme))
                .into_any_element();
        }
        if self.is_row_num_col(col_ix) {
            let Some(visible) = self.snapshot.data_row_at(row_ix).cloned() else {
                return div().into_any_element();
            };
            let row_id = visible.row_id;
            let show_nums = self.show_row_numbers;
            let data_num = if self.snapshot.is_grouped() {
                self.snapshot
                    .tree
                    .visible_rows
                    .iter()
                    .position(|v| v.row_id == row_id)
                    .map(|i| i + 1)
                    .unwrap_or(row_ix + 1)
            } else {
                row_ix + 1
            };
            let table_ent = cx.entity();
            let is_tree = self.snapshot.is_tree_view();
            let read_only = self.read_only;
            let can_drag = self.can_drag_rows();
            let show_grip = can_drag && self.hovered_row_id == Some(row_id);
            let drag_payload = can_drag.then(|| self.build_row_drag_payload(row_id));
            return h_flex()
                .id(("row-num-cell", row_id as usize))
                .w_full()
                .h_full()
                .items_center()
                .when(show_grip || !show_nums, |el| el.justify_center())
                .when(!show_grip && show_nums, |el| el.justify_end().pr(px(8.0)))
                .when(can_drag, |el| {
                    el.cursor(CursorStyle::OpenHand)
                        // Stop Left MouseDown from bubbling to `TableState`'s cell/row `on_click`
                        // while still allowing this element's own `on_drag` to record pending_mouse_down.
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                })
                .font_family(cx.theme().mono_font_family.clone())
                .text_xs()
                .text_color(cx.theme().muted_foreground.opacity(0.8))
                .when_some(drag_payload, |el, payload| {
                    el.on_drag(payload, |payload, _pos, window, cx| {
                        cx.set_active_drag_cursor_style(CursorStyle::ClosedHand, window);
                        cx.new(|_| RowDragGhost {
                            title: payload.title.clone(),
                            moved_count: payload.dragged_row_ids.len(),
                            descendant_count: payload.descendant_count,
                        })
                    })
                })
                .context_menu(move |menu, _, cx| {
                    let d = table_ent.read(cx).delegate();
                    let is_sel = d.selected_rows.contains(&row_id);
                    let in_multi = is_sel && d.selected_rows.len() > 1;
                    let count = if in_multi { d.selected_rows.len() } else { 1 };
                    d.append_row_menu_items(
                        menu,
                        row_id,
                        visible.has_children,
                        visible.is_expanded,
                        is_tree,
                        read_only,
                        in_multi,
                        is_sel,
                        count,
                        true,
                        cx,
                    )
                })
                .when(show_grip, |el| {
                    el.child(
                        Icon::new(IconName::GripVertical)
                            .size(px(13.0))
                            .text_color(cx.theme().muted_foreground),
                    )
                })
                .when(!show_grip && show_nums, |el| {
                    el.child(div().child(format!("{data_num}")))
                })
                .into_any_element();
        }
        if self.is_add_column_slot(col_ix) {
            return div().into_any_element();
        }
        let Some(visible) = self.snapshot.data_row_at(row_ix).cloned() else {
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
        let is_dark = cx.theme().is_dark();
        let cell_style = if is_editing {
            ResolvedStyle::default()
        } else {
            self.resolve_cell_style(visible.row_id, &col, &value, is_dark)
        };

        let content: AnyElement = if is_editing {
            if let Some(edit) = &self.active_edit {
                self.render_inline_editor(edit, &col, cx)
            } else {
                div().into_any_element()
            }
        } else {
            let inner = self.render_cell_display(
                visible.row_id,
                &col,
                &value,
                visible.is_context_ancestor,
                cx,
            );
            if cell_style.text.is_some() || cell_style.bold || cell_style.strikethrough {
                div()
                    .w_full()
                    .when_some(cell_style.text, |el, fg| el.text_color(fg))
                    .when(cell_style.bold, |el| el.font_weight(gpui_kit::FontWeight::SEMIBOLD))
                    .when(cell_style.strikethrough, |el| el.line_through())
                    .child(inner)
                    .into_any_element()
            } else {
                inner
            }
        };

        let cell_menu_table = cx.entity();
        let cell_ws = self.workspace.clone();
        let cell_row_id = visible.row_id;
        let cell_col_name = col.name.clone();
        let cell_col_title = col.display_name.clone();
        let cell_is_formula = col.is_formula || col.col_type == ColType::Formula;
        let cell_is_virtual = col.is_virtual();
        let cell_is_url = col.col_type == ColType::Url;
        let cell_safe_url = if cell_is_url {
            match &value {
                CellValue::Text(s) if is_safe_url(s.trim()) => Some(s.trim().to_string()),
                _ => None,
            }
        } else {
            None
        };
        let cell_read_only = self.read_only;
        let cell_is_tree = self.snapshot.is_tree_view();
        let cell_has_children = visible.has_children;
        let cell_is_expanded = visible.is_expanded;
        let cell_display_text = if col.col_type == ColType::Reference {
            value
                .as_row_id()
                .map(|id| self.reference_display_label(&col, id))
                .unwrap_or_default()
        } else if cell_is_formula {
            format_formula_display(&value, col.options.unit.as_deref())
        } else {
            value.display_string()
        };
        let cell_is_empty = value.is_null() || cell_display_text.is_empty();
        let cell_id = ("grid-data-cell", (cell_row_id as usize) * 131 + col.id as usize);

        let attach_cell_ctx = move |menu: PopupMenu, _window: &mut Window, cx: &mut Context<PopupMenu>| {
            let locale = current_locale(cx);
            let ws_edit = cell_ws.clone();
            let ws_copy = cell_ws.clone();
            let ws_paste = cell_ws.clone();
            let ws_paste_new = cell_ws.clone();
            let ws_clear = cell_ws.clone();
            let ws_filter = cell_ws.clone();
            let ws_style = cell_ws.clone();
            let text_copy = cell_display_text.clone();
            let text_filter = cell_display_text.clone();
            let col_clear = cell_col_name.clone();
            let col_style = cell_col_name.clone();

            let mut m = menu;
            if let Some(ref safe_url) = cell_safe_url {
                let open_target = safe_url.clone();
                m = m.item(
                    PopupMenuItem::new(locale.ctx_open_link())
                        .icon(IconName::ExternalLink)
                        .on_click(move |_, _, cx| {
                            if is_safe_url(&open_target) {
                                cx.open_url(&open_target);
                            }
                        }),
                );
            }
            m = m
                .item(
                    PopupMenuItem::new(if cell_is_url {
                        locale.ctx_edit_link()
                    } else {
                        locale.ctx_edit_cell()
                    })
                    .icon(IconName::Pencil)
                    .disabled(cell_read_only || cell_is_virtual)
                    .on_click(move |_, window, cx| {
                        let _ = ws_edit.update(cx, |ws, cx| {
                            ws.begin_edit_at(row_ix, col_ix, window, cx);
                        });
                    }),
                )
                .item(
                    PopupMenuItem::new(if cell_is_url {
                        locale.ctx_copy_link()
                    } else {
                        locale.ctx_copy_cell()
                    })
                    .icon(IconName::Copy)
                    .disabled(cell_is_empty)
                    .on_click(move |_, _, cx| {
                        let _ = ws_copy.update(cx, |ws, cx| {
                            ws.copy_text_to_clipboard(text_copy.clone(), cx);
                        });
                    }),
                )
                .item(
                    PopupMenuItem::new(locale.ctx_paste())
                        .icon(IconName::ClipboardPaste)
                        .disabled(cell_read_only)
                        .on_click(move |_, window, cx| {
                            let _ = ws_paste.update(cx, |ws, cx| {
                                ws.paste_at_cell(row_ix, col_ix, window, cx);
                            });
                        }),
                )
                .item(
                    PopupMenuItem::new(locale.ctx_paste_as_new_rows())
                        .icon(IconName::ClipboardPaste)
                        .disabled(cell_read_only)
                        .on_click(move |_, window, cx| {
                            let _ = ws_paste_new.update(cx, |ws, cx| {
                                ws.paste_as_new_rows(Some(col_ix), window, cx);
                            });
                        }),
                )
                .item(
                    PopupMenuItem::new(locale.ctx_clear_cell())
                        .icon(IconName::Close)
                        .disabled(cell_read_only || cell_is_virtual || cell_is_empty)
                        .on_click(move |_, window, cx| {
                            let _ = ws_clear.update(cx, |ws, cx| {
                                ws.commit_cell_value(
                                    cell_row_id,
                                    col_clear.clone(),
                                    CellValue::Null,
                                    window,
                                    cx,
                                );
                            });
                        }),
                );

            if !cell_is_empty {
                let filter_label = locale.ctx_filter_by_value(&text_filter);
                m = m.item(
                    PopupMenuItem::new(filter_label)
                        .icon(IconName::Search)
                        .on_click(move |_, window, cx| {
                            let _ = ws_filter.update(cx, |ws, cx| {
                                ws.set_filter_query(text_filter.clone(), window, cx);
                            });
                        }),
                );
            }

            let ws_fill_down = cell_ws.clone();
            let ws_fill_sel = cell_ws.clone();
            let col_fill_sel = cell_col_name.clone();

            let d = cell_menu_table.read(cx).delegate();
            let is_sel = d.selected_rows.contains(&cell_row_id);
            let in_multi = is_sel && d.selected_rows.len() > 1;
            let count = if in_multi { d.selected_rows.len() } else { 1 };

            if !cell_read_only && !cell_is_formula {
                m = m.item(
                    PopupMenuItem::new(locale.ctx_fill_down())
                        .icon(IconName::ArrowDown)
                        .on_click(move |_, window, cx| {
                            let _ = ws_fill_down.update(cx, |ws, cx| {
                                ws.fill_down_to_bottom(row_ix, col_ix, false, window, cx);
                            });
                        }),
                );
                if d.selected_rows.len() > 1 {
                    let sel_cnt = d.selected_rows.len();
                    m = m.item(
                        PopupMenuItem::new(locale.ctx_fill_selected_rows(sel_cnt))
                            .icon(IconName::ListChecks)
                            .on_click(move |_, window, cx| {
                                let _ = ws_fill_sel.update(cx, |ws, cx| {
                                    ws.fill_selected_rows_from_cell(
                                        cell_row_id,
                                        col_fill_sel.clone(),
                                        window,
                                        cx,
                                    );
                                });
                            }),
                    );
                }
            }

            m = m
                .item(
                    PopupMenuItem::new(locale.ctx_style_column(&cell_col_title))
                        .icon(IconName::SlidersHorizontal)
                        .disabled(cell_read_only)
                        .on_click(move |_, window, cx| {
                            let _ = ws_style.update(cx, |ws, cx| {
                                ws.open_edit_column_tab(
                                    col_style.clone(),
                                    EditColumnTab::Styles,
                                    window,
                                    cx,
                                );
                            });
                        }),
                )
                .separator();
            d.append_row_menu_items(
                m,
                cell_row_id,
                cell_has_children,
                cell_is_expanded,
                cell_is_tree,
                cell_read_only,
                in_multi,
                is_sel,
                count,
                false,
                cx,
            )
        };

        let is_active_cell = !is_editing
            && !self.read_only
            && !cell_is_formula
            && self.fill_drag.is_none()
            && self
                .active_cell
                .as_ref()
                .is_some_and(|(rid, cn)| *rid == visible.row_id && cn == &col.name);

        let fill_preview_edge: Option<(bool, bool, bool)> = self.fill_drag.as_ref().and_then(|d| {
            if !d.is_in_range(row_ix, col_ix) {
                return None;
            }
            let (start, end) = d.range();
            Some((d.is_target_cell(row_ix, col_ix), row_ix == start, row_ix == end))
        });

        let cell_pad = gpui_kit::component::Size::Small.table_cell_padding();
        let fill_handle_el = if is_active_cell {
            let ws_drag = self.workspace.clone();
            let theme = cx.theme();
            Some(
                div()
                    .id(("fill-handle", (visible.row_id as usize) * 131 + col.id as usize))
                    .absolute()
                    .right(-cell_pad.right - px(1.0))
                    .bottom(-cell_pad.bottom - px(1.0))
                    .w(px(12.0))
                    .h(px(12.0))
                    .flex()
                    .items_end()
                    .justify_end()
                    .cursor(gpui_kit::CursorStyle::Crosshair)
                    .on_mouse_down(MouseButton::Left, move |event, window, cx| {
                        cx.stop_propagation();
                        let is_dbl = event.click_count >= 2;
                        let series = event.modifiers.alt;
                        let _ = ws_drag.update(cx, |ws, cx| {
                            if is_dbl {
                                ws.fill_down_to_bottom(row_ix, col_ix, series, window, cx);
                            } else {
                                ws.start_fill_drag(row_ix, col_ix, cx);
                            }
                        });
                    })
                    .on_click(|_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        div()
                            .w(px(7.0))
                            .h(px(7.0))
                            .rounded(px(1.0))
                            .bg(theme.primary)
                            .border_1()
                            .border_color(theme.background),
                    ),
            )
        } else {
            None
        };

        let fill_overlay = fill_preview_edge.map(|(is_target, is_top, is_bottom)| {
            let accent = cx.theme().primary;
            div()
                .absolute()
                .left(-cell_pad.left)
                .right(-cell_pad.right)
                .top(-cell_pad.top - px(0.5))
                .bottom(-cell_pad.bottom - px(0.5))
                .when(is_target, |el| el.bg(accent.opacity(0.12)))
                .border_l_2()
                .border_r_2()
                .when(is_top, |el| el.border_t_2())
                .when(is_bottom, |el| el.border_b_2())
                .border_color(accent)
        });
        if self.is_primary_data_col(col_ix) && self.snapshot.is_tree_view() {
            let indent = px((visible.depth as f32) * 18.0);
            let row_id = visible.row_id;
            let subtree_block = self.active_subtree_block();
            let in_subtree_block = subtree_block.is_some_and(|b| b.contains(row_ix));
            let is_block_parent = subtree_block
                .is_some_and(|b| b.is_root(row_ix) || b.is_direct_parent(row_ix));
            let in_direct_subblock =
                subtree_block.is_some_and(|b| b.in_direct_parent_subblock(row_ix));
            let primary_accent = cx.theme().primary;
            let chevron_color = if is_block_parent {
                primary_accent.opacity(if is_dark { 0.90 } else { 0.85 })
            } else {
                cx.theme().muted_foreground
            };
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
                    .child(Icon::new(icon).size(px(13.0)).text_color(chevron_color))
                    .into_any_element()
            } else {
                div()
                    .w(px(18.0))
                    .h(px(18.0))
                    .flex_shrink_0()
                    .into_any_element()
            };

            // Subtle vertical tree connector guides inside the active parent block.
            let tree_guides: Vec<_> = if in_subtree_block && visible.depth > 0 {
                (0..visible.depth)
                    .map(|level| {
                        let is_emphasized = level == 0
                            || (in_direct_subblock && level == visible.depth.saturating_sub(1));
                        let guide_alpha = if is_emphasized {
                            if is_dark { 0.44 } else { 0.36 }
                        } else if is_dark {
                            0.24
                        } else {
                            0.20
                        };
                        div()
                            .absolute()
                            .left(px((level as f32) * 18.0 + 8.5))
                            .top(-cell_pad.top)
                            .bottom(-cell_pad.bottom)
                            .w(px(1.0))
                            .bg(primary_accent.opacity(guide_alpha))
                    })
                    .collect()
            } else {
                Vec::new()
            };

            let show_quick_add_child = !self.read_only
                && !self.snapshot.is_grouped()
                && !self.is_editing()
                && self.fill_drag.is_none()
                && self.row_drop_preview.is_none()
                && !cx.has_active_drag()
                && self.hovered_row_id == Some(row_id);

            let quick_add_child_el = show_quick_add_child.then(|| {
                let ws_add_child = self.workspace.clone();
                let tooltip = current_locale(cx).tooltip_add_child_item();
                div()
                    .id(("quick-add-child-wrap", row_id as usize))
                    .flex_shrink_0()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(|_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        Button::new(("quick-add-child", row_id as usize))
                            .ghost()
                            .xsmall()
                            .w(px(20.0))
                            .h(px(20.0))
                            .p_0()
                            .icon(
                                Icon::new(IconName::Plus)
                                    .size(px(12.0))
                                    .text_color(cx.theme().muted_foreground),
                            )
                            .tooltip(tooltip)
                            .on_click(move |_, window, cx| {
                                cx.stop_propagation();
                                let _ = ws_add_child.update(cx, |ws, cx| {
                                    ws.quick_add_child_row(row_id, window, cx);
                                });
                            }),
                    )
            });

            let mut container = h_flex()
                .id(cell_id)
                .relative()
                .w_full()
                .h_full()
                .items_center()
                .gap_1()
                .pl(indent)
                .when_some(cell_style.bg, |el, bg| el.bg(bg).rounded(px(3.0)).px(px(4.0)))
                .children(tree_guides)
                .child(chevron_el)
                .child(div().flex_1().min_w_0().child(content))
                .children(quick_add_child_el)
                .children(fill_overlay)
                .children(fill_handle_el);

            if visible.is_context_ancestor && !is_editing {
                container = container.opacity(0.5);
            }

            return container.context_menu(attach_cell_ctx).into_any_element();
        }

        let mut cell = h_flex()
            .id(cell_id)
            .relative()
            .w_full()
            .h_full()
            .items_center()
            .when_some(cell_style.bg, |el, bg| el.bg(bg).rounded(px(3.0)).px(px(4.0)))
            .child(content)
            .children(fill_overlay)
            .children(fill_handle_el);
        if visible.is_context_ancestor && !is_editing {
            cell = cell.opacity(0.5);
        }
        cell.context_menu(attach_cell_ctx).into_any_element()
    }

    fn cell_label(&self, row_ix: usize, col_ix: usize, _cx: &App) -> Option<SharedString> {
        let visible = self.snapshot.data_row_at(row_ix)?;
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
        let is_primary = self.is_primary_data_col(col_ix);
        let width = estimate_fit_column_content_width_px(
            &self.snapshot,
            &self.ref_index,
            &self.ref_schemas,
            col,
            is_primary,
        );
        Some(px(width))
    }

    fn move_column(
        &mut self,
        col_ix: usize,
        to_ix: usize,
        window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) {
        let table_ent = cx.entity().downgrade();
        if self.view_locked || self.read_only {
            window.defer(cx, move |_window, cx| {
                let _ = table_ent.update(cx, |table, cx| {
                    table.refresh(cx);
                });
            });
            return;
        }

        let schema_names: Vec<String> = self
            .snapshot
            .schema
            .columns
            .iter()
            .map(|c| c.name.clone())
            .collect();
        let Some(plan) = compute_column_move_plan(
            &schema_names,
            &self.column_order,
            &self.hidden_columns,
            self.data_col_offset(),
            col_ix,
            to_ix,
        ) else {
            // Invalid or clamped-to-same-position move: TableState::move_column
            // will still mutate `col_groups` right after this callback returns,
            // so defer a refresh to immediately restore `col_groups` from delegate.
            window.defer(cx, move |_window, cx| {
                let _ = table_ent.update(cx, |table, cx| {
                    table.refresh(cx);
                });
            });
            return;
        };

        self.column_order = plan.next_column_order.clone();
        self.rebuild_visible_columns();

        let ws = self.workspace.clone();
        let needs_table_refresh = plan.clamped_to_ix != to_ix;
        let next_order = plan.next_column_order;
        window.defer(cx, move |window, cx| {
            if ws
                .update(cx, |ws, cx| {
                    ws.apply_reordered_column_order(next_order, window, cx);
                })
                .is_err()
                && needs_table_refresh
            {
                let _ = table_ent.update(cx, |table, cx| {
                    table.refresh(cx);
                });
            }
        });
    }
}

/// Result of computing a column reorder from `TableDelegate::move_column`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ColumnMovePlan {
    /// Updated full `ViewConfig.column_order` containing all schema columns in
    /// their new order (preserving hidden columns' relative positions).
    pub next_column_order: Vec<String>,
    /// The clamped destination `TableDelegate` column index actually applied.
    pub clamped_to_ix: usize,
}

/// Pure function mapping a `TableDelegate::move_column(col_ix, to_ix)` request
/// into an updated `ViewConfig.column_order` while enforcing fixed-column safety:
/// - Gutter columns (`__select__`, `#`), the primary data column (`data_col_offset`),
///   and the trailing `+` column (`>= data_col_offset + visible.len()`) cannot be moved.
/// - `to_ix` is clamped to `[data_col_offset + 1, data_col_offset + visible.len() - 1]`
///   so the primary column stays pinned first and `+` stays pinned last.
/// - Hidden columns retain their relative positions inside `column_order`.
/// - Newly-added schema columns missing from `current_column_order` are appended
///   in schema order; stale or duplicate names are pruned.
/// - Returns `None` when the move is invalid or a no-op after clamping.
pub(crate) fn compute_column_move_plan(
    schema_col_names: &[String],
    current_column_order: &[String],
    hidden_columns: &HashSet<String>,
    data_col_offset: usize,
    col_ix: usize,
    to_ix: usize,
) -> Option<ColumnMovePlan> {
    if schema_col_names.len() <= 2 {
        return None;
    }

    let schema_set: HashSet<&str> = schema_col_names.iter().map(String::as_str).collect();
    let mut full_order: Vec<String> = Vec::with_capacity(schema_col_names.len());
    let mut seen: HashSet<&str> = HashSet::with_capacity(schema_col_names.len());
    for name in current_column_order {
        let s = name.as_str();
        if schema_set.contains(s) && seen.insert(s) {
            full_order.push(name.clone());
        }
    }
    for name in schema_col_names {
        if seen.insert(name.as_str()) {
            full_order.push(name.clone());
        }
    }

    let mut visible: Vec<String> = full_order
        .iter()
        .filter(|name| !hidden_columns.contains(*name))
        .cloned()
        .collect();
    if visible.is_empty() && !schema_col_names.is_empty() {
        visible.push(schema_col_names[0].clone());
    }
    if visible.len() <= 2 {
        return None;
    }

    let data_from = col_ix.checked_sub(data_col_offset)?;
    if data_from == 0 || data_from >= visible.len() {
        return None;
    }

    let min_to_ix = data_col_offset + 1;
    let max_to_ix = data_col_offset + visible.len() - 1;
    let clamped_to_ix = to_ix.clamp(min_to_ix, max_to_ix);
    let data_to = clamped_to_ix - data_col_offset;
    if data_from == data_to {
        return None;
    }

    let moved_name = visible[data_from].clone();
    let target_name = visible[data_to].clone();
    let full_from = full_order.iter().position(|n| n == &moved_name)?;
    full_order.remove(full_from);
    let target_pos = full_order.iter().position(|n| n == &target_name)?;
    let insert_pos = if data_from < data_to {
        target_pos + 1
    } else {
        target_pos
    };
    full_order.insert(insert_pos, moved_name);

    Some(ColumnMovePlan {
        next_column_order: full_order,
        clamped_to_ix,
    })
}

const FIT_COLUMN_MAX_SAMPLE_ROWS: usize = 500;

/// Fast, deterministic logical-pixel width estimate for single-line text (ASCII + CJK aware).
fn estimate_text_width_px(text: &str, font_px: f32) -> f32 {
    text.chars()
        .map(|ch| {
            if ch.is_ascii() {
                match ch {
                    'i' | 'l' | 'I' | '!' | '|' | '.' | ',' | ':' | ';' | '\'' | ' ' => {
                        font_px * 0.32
                    }
                    'm' | 'w' | 'M' | 'W' => font_px * 0.82,
                    _ if ch.is_ascii_uppercase() => font_px * 0.66,
                    _ => font_px * 0.56,
                }
            } else {
                // CJK ideographs, emoji, and full-width symbols.
                font_px * 1.02
            }
        })
        .sum()
}

/// Measure the desired inner content width (excluding `TableState` cell padding) for `col`,
/// sampling header + up to `FIT_COLUMN_MAX_SAMPLE_ROWS` visible rows, clamped to `[64, 960]`.
pub(crate) fn estimate_fit_column_content_width_px(
    snapshot: &TableSnapshot,
    ref_index: &RefTableIndex,
    ref_schemas: &HashMap<String, TableSchema>,
    col: &ColumnSchema,
    is_primary: bool,
) -> f32 {
    // Header: type icon (12px) + gap (6px) + label + sort/popover margin (28px).
    let mut best = estimate_text_width_px(&col.display_name, 12.5) + 46.0;
    let is_tree = snapshot.is_tree_view();

    for vis in snapshot
        .tree
        .visible_rows
        .iter()
        .take(FIT_COLUMN_MAX_SAMPLE_ROWS)
    {
        let val = snapshot.cell_value(vis.row_id, col);
        let mut cell_w = match col.col_type {
            ColType::Boolean => 28.0,
            ColType::SingleSelect => {
                let s = val.display_string();
                if s.is_empty() {
                    0.0
                } else {
                    estimate_text_width_px(&s, 12.0) + 22.0
                }
            }
            ColType::MultiSelect => {
                if let CellValue::MultiSelect(items) = val {
                    if items.is_empty() {
                        0.0
                    } else {
                        let pills: f32 = items
                            .iter()
                            .map(|s| estimate_text_width_px(s, 12.0) + 18.0)
                            .sum();
                        let gaps = (items.len().saturating_sub(1) as f32) * 4.0;
                        pills + gaps
                    }
                } else {
                    0.0
                }
            }
            ColType::Reference => {
                let label = val
                    .as_row_id()
                    .map(|id| resolve_ref_label(col, id, ref_index, ref_schemas))
                    .unwrap_or_default();
                if label.is_empty() {
                    0.0
                } else {
                    estimate_text_width_px(&label, 12.5) + 26.0
                }
            }
            ColType::Formula => {
                let s = format_formula_display(val, col.options.unit.as_deref());
                estimate_text_width_px(&s, 13.0) + 8.0
            }
            ColType::Number | ColType::Integer => {
                let s = if col.is_formula {
                    format_formula_display(val, col.options.unit.as_deref())
                } else {
                    val.display_string()
                };
                let stepper_extra = if col.options.stepper && !col.is_formula {
                    48.0
                } else {
                    0.0
                };
                estimate_text_width_px(&s, 13.0) + stepper_extra + 8.0
            }
            ColType::Url => match val {
                CellValue::Text(raw) if !raw.trim().is_empty() => {
                    let label = display_url_text(raw);
                    let icon_extra = if is_safe_url(raw) { 20.0 } else { 0.0 };
                    estimate_text_width_px(label, 13.0) + icon_extra + 8.0
                }
                _ => 0.0,
            },
            ColType::Attachment => match val {
                CellValue::Attachments(items) if !items.is_empty() => {
                    let icons_w = (items.len().min(3) as f32) * 22.0;
                    let first_w = items
                        .first()
                        .map(|a| estimate_text_width_px(&a.filename, 12.0))
                        .unwrap_or(0.0);
                    let extra_w = if items.len() > 3 { 28.0 } else { 0.0 };
                    (icons_w + first_w + extra_w + 12.0).min(360.0)
                }
                _ => 0.0,
            },
            ColType::CreatedAt | ColType::UpdatedAt => match val {
                CellValue::Timestamp(ts) => {
                    let s = format_timestamp_local_short(ts);
                    estimate_text_width_px(&s, 12.5) + 10.0
                }
                _ => 0.0,
            },
            ColType::Text | ColType::Date => {
                let s = if col.is_formula {
                    format_formula_display(val, col.options.unit.as_deref())
                } else {
                    val.display_string()
                };
                estimate_text_width_px(&s, 13.0) + 8.0
            }
        };

        if is_primary && is_tree {
            // Tree indentation (depth * 18px) + chevron (22px) + hover quick-add `+` button (26px).
            cell_w += (vis.depth as f32) * 18.0 + 48.0;
        }
        if cell_w > best {
            best = cell_w;
        }
    }

    // Reserve a modest breathing margin and clamp within valid logical bounds.
    // (`gpui-component` adds cell horizontal padding and clamps again to `[64, 960]`.)
    best.ceil().clamp(MIN_COLUMN_WIDTH_PX, MAX_COLUMN_WIDTH_PX)
}

fn resolve_ref_label(
    col: &ColumnSchema,
    row_id: RowId,
    ref_index: &RefTableIndex,
    ref_schemas: &HashMap<String, TableSchema>,
) -> String {
    let Some(ref_table) = col.options.ref_table.as_deref() else {
        return format!("#{row_id}");
    };
    let Some(target_row) = ref_index
        .tables
        .get(ref_table)
        .and_then(|rows| rows.get(&row_id))
    else {
        return format!("#{row_id}");
    };
    if let Some(display_col) = col.options.ref_display_col.as_deref()
        && let Some(val) = target_row.get(display_col)
    {
        let s = val.display_string();
        if !s.is_empty() {
            return s;
        }
    }
    if let Some(target_schema) = ref_schemas.get(ref_table)
        && let Some(primary) = target_schema.primary_column()
        && let Some(val) = target_row.get(&primary.name)
    {
        let s = val.display_string();
        if !s.is_empty() {
            return s;
        }
    }
    format!("#{row_id}")
}

pub fn format_group_agg(
    val: &GroupAggValue,
    locale: crate::i18n::Locale,
    unit: Option<&str>,
) -> String {
    let unit_suffix = unit
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(|u| format!(" {u}"))
        .unwrap_or_default();
    match val {
        GroupAggValue::Empty => "—".to_string(),
        GroupAggValue::Count(n) => {
            format!(
                "{} {}",
                locale.group_agg_prefix_count(),
                crate::i18n::format_usize(*n)
            )
        }
        GroupAggValue::Sum(v) => format!("Σ {}{}", format_agg_number(*v), unit_suffix),
        GroupAggValue::Avg(v) => format!(
            "{} {}{}",
            locale.group_agg_prefix_avg(),
            format_agg_number(*v),
            unit_suffix
        ),
    }
}

fn format_agg_number(v: f64) -> String {
    if !v.is_finite() {
        return "—".to_string();
    }
    if (v - v.round()).abs() < 1e-9 && v.abs() < 1e15 {
        let i = v.round() as i64;
        if i < 0 {
            format!("-{}", crate::i18n::format_usize(i.unsigned_abs() as usize))
        } else {
            crate::i18n::format_usize(i as usize)
        }
    } else {
        let s = format!("{v:.2}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

pub fn format_timestamp_local_short(dt: &DateTime<Utc>) -> String {
    dt.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string()
}

pub fn format_timestamp_local_full(dt: &DateTime<Utc>) -> String {
    let local = dt.with_timezone(&Local);
    format!(
        "{} (UTC{})",
        local.format("%Y-%m-%d %H:%M:%S"),
        local.format("%:z")
    )
}

pub fn icon_for_col_type(col_type: ColType, is_formula: bool) -> IconName {
    if is_formula || col_type == ColType::Formula {
        return IconName::SquareFunction;
    }
    match col_type {
        ColType::Text => IconName::Type,
        ColType::Url => IconName::Link2,
        ColType::Integer | ColType::Number => IconName::Hash,
        ColType::Boolean => IconName::SquareCheck,
        ColType::Date => IconName::Calendar,
        ColType::CreatedAt | ColType::UpdatedAt => IconName::Clock,
        ColType::SingleSelect => IconName::CircleDot,
        ColType::MultiSelect => IconName::Tags,
        ColType::Attachment => IconName::Paperclip,
        ColType::Reference => IconName::ArrowUpRight,
        ColType::Formula => IconName::SquareFunction,
    }
}

pub fn col_type_icon(col: &ColumnSchema) -> IconName {
    if !col.is_formula && col.col_type == ColType::Text && col.options.markdown {
        return IconName::FileText;
    }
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

fn blocked_reason_label(
    reason: RowDropBlockReason,
    locale: crate::i18n::Locale,
) -> &'static str {
    match reason {
        RowDropBlockReason::SelfOrDescendant => locale.row_drag_badge_blocked_cycle(),
        RowDropBlockReason::CrossGroup => locale.row_drag_badge_blocked_cross_group(),
        RowDropBlockReason::SortActiveSameParent => locale.row_drag_badge_blocked_sort(),
    }
}

fn render_drop_badge_right(
    label: &'static str,
    bg: gpui_kit::Hsla,
    fg: gpui_kit::Hsla,
) -> impl IntoElement {
    div()
        .absolute()
        .right(px(10.0))
        .top_0()
        .bottom_0()
        .flex()
        .items_center()
        .child(
            div()
                .px(px(6.0))
                .py(px(1.0))
                .rounded(px(4.0))
                .bg(bg)
                .text_color(fg)
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .child(label),
        )
}

fn render_drop_insertion_line(
    indent_px: f32,
    is_top_edge: bool,
    promotes_to_root: bool,
    primary: gpui_kit::Hsla,
    primary_fg: gpui_kit::Hsla,
    locale: crate::i18n::Locale,
) -> impl IntoElement {
    div()
        .absolute()
        .left(px(indent_px))
        .right_0()
        .h(px(2.0))
        .bg(primary)
        .when(is_top_edge, |el| el.top_0())
        .when(!is_top_edge, |el| el.bottom_0())
        .child(
            div()
                .absolute()
                .left(px(-3.0))
                .top(px(-2.0))
                .w(px(6.0))
                .h(px(6.0))
                .rounded_full()
                .bg(primary),
        )
        .when(promotes_to_root, |el| {
            el.child(
                div()
                    .absolute()
                    .right(px(10.0))
                    .top(px(-8.0))
                    .px(px(6.0))
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .bg(primary)
                    .text_color(primary_fg)
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .child(locale.row_drag_badge_top_level()),
            )
        })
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

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};
    use teabloom_core::{ColumnOptions, RowData};

    #[test]
    fn estimate_fit_column_accounts_for_tree_indent_cjk_and_clamps() {
        let now = Utc::now();
        let schema = TableSchema {
            id: 1,
            name: "t".into(),
            display_name: "T".into(),
            tree_enabled: true,
            primary_col_id: Some(1),
            columns: vec![
                ColumnSchema {
                    id: 1,
                    table_id: 1,
                    name: "title".into(),
                    display_name: "Title".into(),
                    col_type: ColType::Text,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 0,
                    options: ColumnOptions::default(),
                    width_px: 160.0,
                    position: 0,
                },
                ColumnSchema {
                    id: 2,
                    table_id: 1,
                    name: "notes".into(),
                    display_name: "N".into(),
                    col_type: ColType::Text,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 0,
                    options: ColumnOptions::default(),
                    width_px: 160.0,
                    position: 1,
                },
            ],
        };
        let rows = vec![
            RowData {
                id: 1,
                parent_id: None,
                sort_order: 1.0,
                row_version: 1,
                values: BTreeMap::from([
                    ("title".into(), CellValue::Text("Root".into())),
                    ("notes".into(), CellValue::Text("x".into())),
                ]),
                created_at: now,
                updated_at: now,
            },
            RowData {
                id: 2,
                parent_id: Some(1),
                sort_order: 1.0,
                row_version: 1,
                values: BTreeMap::from([
                    ("title".into(), CellValue::Text("子任务冻结首列测算".into())),
                    ("notes".into(), CellValue::Text("a".repeat(500))),
                ]),
                created_at: now,
                updated_at: now,
            },
        ];
        let mut snap = TableSnapshot::new(schema.clone(), rows);
        snap.expand_all();

        let refs = RefTableIndex::default();
        let ref_schemas = HashMap::new();
        let primary_w = estimate_fit_column_content_width_px(
            &snap,
            &refs,
            &ref_schemas,
            &schema.columns[0],
            true,
        );
        let non_primary_w = estimate_fit_column_content_width_px(
            &snap,
            &refs,
            &ref_schemas,
            &schema.columns[0],
            false,
        );
        assert!(primary_w > non_primary_w);
        assert!((MIN_COLUMN_WIDTH_PX..=MAX_COLUMN_WIDTH_PX).contains(&primary_w));

        let long_w = estimate_fit_column_content_width_px(
            &snap,
            &refs,
            &ref_schemas,
            &schema.columns[1],
            false,
        );
        assert_eq!(long_w, MAX_COLUMN_WIDTH_PX);
    }

    #[test]
    fn local_timestamp_formatters_match_expected_layouts() {
        let dt = Utc.with_ymd_and_hms(2026, 12, 16, 8, 5, 9).unwrap();
        let short = format_timestamp_local_short(&dt);
        let full = format_timestamp_local_full(&dt);
        // YYYY-MM-DD HH:mm -> 16 chars
        assert_eq!(short.len(), 16, "unexpected short format: {short}");
        assert_eq!(&short[4..5], "-");
        assert_eq!(&short[7..8], "-");
        assert_eq!(&short[10..11], " ");
        assert_eq!(&short[13..14], ":");
        // YYYY-MM-DD HH:mm:ss (UTC+XX:XX)
        assert!(full.starts_with(&short), "full `{full}` should start with `{short}`");
        assert!(full.contains(" (UTC"), "full `{full}` should include UTC offset");
        assert!(full.ends_with(')'), "full `{full}` should close offset paren");
    }

    #[test]
    fn column_move_plan_drag_left_and_right_from_empty_order() {
        let schema: Vec<String> = ["title", "status", "priority", "hours"]
            .into_iter()
            .map(String::from)
            .collect();
        let hidden = HashSet::new();
        let offset = 2; // __select__ (0), # (1); data starts at 2: title=2, status=3, priority=4, hours=5

        // Drag status (3) right to hours (5) -> [title, priority, hours, status]
        let plan = compute_column_move_plan(&schema, &[], &hidden, offset, 3, 5).unwrap();
        assert_eq!(plan.clamped_to_ix, 5);
        assert_eq!(
            plan.next_column_order,
            vec!["title", "priority", "hours", "status"]
        );

        // Drag hours (5) left to status (3) -> [title, hours, status, priority]
        let plan = compute_column_move_plan(&schema, &[], &hidden, offset, 5, 3).unwrap();
        assert_eq!(plan.clamped_to_ix, 3);
        assert_eq!(
            plan.next_column_order,
            vec!["title", "hours", "status", "priority"]
        );

        // Drag back to same position -> silent No-op
        assert!(compute_column_move_plan(&schema, &[], &hidden, offset, 4, 4).is_none());
    }

    #[test]
    fn column_move_plan_preserves_hidden_columns_relative_positions() {
        let schema: Vec<String> = ["title", "a", "h1", "b", "h2", "c"]
            .into_iter()
            .map(String::from)
            .collect();
        let hidden: HashSet<String> = ["h1", "h2"].into_iter().map(String::from).collect();
        let offset = 2; // visible: title=2, a=3, b=4, c=5

        // Drag a (3) right to b (4) -> visible [title, b, a, c], full [title, h1, b, a, h2, c]
        let right = compute_column_move_plan(&schema, &[], &hidden, offset, 3, 4).unwrap();
        assert_eq!(right.clamped_to_ix, 4);
        assert_eq!(
            right.next_column_order,
            vec!["title", "h1", "b", "a", "h2", "c"]
        );

        // Drag c (5) left to a (3) -> visible [title, c, a, b], full [title, c, a, h1, b, h2]
        let left = compute_column_move_plan(&schema, &[], &hidden, offset, 5, 3).unwrap();
        assert_eq!(left.clamped_to_ix, 3);
        assert_eq!(
            left.next_column_order,
            vec!["title", "c", "a", "h1", "b", "h2"]
        );
    }

    #[test]
    fn column_move_plan_clamps_fixed_boundaries_and_rejects_fixed_sources() {
        let schema: Vec<String> = ["title", "status", "priority", "hours"]
            .into_iter()
            .map(String::from)
            .collect();
        let hidden = HashSet::new();
        let offset = 2; // select=0, #=1, title=2, status=3, priority=4, hours=5, +=6

        // Source is selection, row-num, primary, or '+' -> rejected
        assert!(compute_column_move_plan(&schema, &[], &hidden, offset, 0, 4).is_none());
        assert!(compute_column_move_plan(&schema, &[], &hidden, offset, 1, 4).is_none());
        assert!(compute_column_move_plan(&schema, &[], &hidden, offset, 2, 4).is_none());
        assert!(compute_column_move_plan(&schema, &[], &hidden, offset, 6, 4).is_none());

        // Dragging hours (5) onto primary (2) or gutter (0) clamps to first non-primary (3)
        let clamped_left = compute_column_move_plan(&schema, &[], &hidden, offset, 5, 0).unwrap();
        assert_eq!(clamped_left.clamped_to_ix, 3);
        assert_eq!(
            clamped_left.next_column_order,
            vec!["title", "hours", "status", "priority"]
        );

        // Dragging status (3) onto primary (2) clamps to 3 == col_ix -> silent No-op
        assert!(compute_column_move_plan(&schema, &[], &hidden, offset, 3, 2).is_none());

        // Dragging status (3) onto '+' (6) clamps to last data col (5)
        let clamped_right = compute_column_move_plan(&schema, &[], &hidden, offset, 3, 6).unwrap();
        assert_eq!(clamped_right.clamped_to_ix, 5);
        assert_eq!(
            clamped_right.next_column_order,
            vec!["title", "priority", "hours", "status"]
        );

        // Dragging hours (5) onto '+' (6) clamps to 5 == col_ix -> silent No-op
        assert!(compute_column_move_plan(&schema, &[], &hidden, offset, 5, 6).is_none());
    }

    #[test]
    fn column_move_plan_handles_newly_added_columns_and_prunes_stale_entries() {
        let schema: Vec<String> = ["title", "status", "priority", "hours", "notes"]
            .into_iter()
            .map(String::from)
            .collect();
        // Existing order misses newly added "notes", has a stale "deleted_col", and duplicates "hours".
        let existing: Vec<String> = ["title", "deleted_col", "hours", "hours", "priority"]
            .into_iter()
            .map(String::from)
            .collect();
        let hidden = HashSet::new();
        let offset = 1; // row numbers hidden -> select=0, title=1, hours=2, priority=3, status=4, notes=5

        // Drag newly added "notes" (5) left to "hours" (2)
        let plan = compute_column_move_plan(&schema, &existing, &hidden, offset, 5, 2).unwrap();
        assert_eq!(plan.clamped_to_ix, 2);
        assert_eq!(
            plan.next_column_order,
            vec!["title", "notes", "hours", "priority", "status"]
        );
    }

    #[test]
    fn column_move_plan_noop_when_two_or_fewer_visible_columns() {
        let schema: Vec<String> = ["title", "status", "hidden_col"]
            .into_iter()
            .map(String::from)
            .collect();
        let hidden: HashSet<String> = ["hidden_col"].into_iter().map(String::from).collect();
        assert!(compute_column_move_plan(&schema, &[], &hidden, 2, 3, 2).is_none());
    }

    #[test]
    fn delegate_is_column_movable_respects_fixed_locked_and_read_only() {
        let schema = TableSchema {
            id: 1,
            name: "tasks".into(),
            display_name: "Tasks".into(),
            tree_enabled: true,
            primary_col_id: Some(1),
            columns: vec![
                ColumnSchema {
                    id: 1,
                    table_id: 1,
                    name: "title".into(),
                    display_name: "Title".into(),
                    col_type: ColType::Text,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 0,
                    options: ColumnOptions::default(),
                    width_px: 180.0,
                    position: 0,
                },
                ColumnSchema {
                    id: 2,
                    table_id: 1,
                    name: "status".into(),
                    display_name: "Status".into(),
                    col_type: ColType::Text,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 0,
                    options: ColumnOptions::default(),
                    width_px: 140.0,
                    position: 1,
                },
                ColumnSchema {
                    id: 3,
                    table_id: 1,
                    name: "hours".into(),
                    display_name: "Hours".into(),
                    col_type: ColType::Number,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 0,
                    options: ColumnOptions::default(),
                    width_px: 120.0,
                    position: 2,
                },
            ],
        };
        let snap = TableSnapshot::new(schema, Vec::new());
        let mut delegate = TreeGridDelegate::new(
            snap,
            RefTableIndex::default(),
            HashMap::new(),
            WeakEntity::new_invalid(),
        );
        // Columns: 0=__select__, 1=#, 2=title (primary), 3=status, 4=hours, 5=+
        assert!(!delegate.is_column_movable(0));
        assert!(!delegate.is_column_movable(1));
        assert!(!delegate.is_column_movable(2));
        assert!(delegate.is_column_movable(3));
        assert!(delegate.is_column_movable(4));
        assert!(!delegate.is_column_movable(5));

        // Locking view disables all column movement immediately
        delegate.set_view_projection(&[], &[], true, true, &BTreeMap::new(), false, true);
        assert!(!delegate.is_column_movable(3));
        assert!(!delegate.is_column_movable(4));

        // Unlocking restores movability; read-only disables it
        delegate.set_view_projection(&[], &[], true, true, &BTreeMap::new(), true, false);
        assert!(!delegate.is_column_movable(3));
        assert!(!delegate.is_column_movable(4));

        // Writable & unlocked restores movability
        delegate.set_read_only(false);
        assert!(delegate.is_column_movable(3));
        assert!(delegate.is_column_movable(4));
    }

    #[test]
    fn delegate_keeps_compact_drag_handle_when_row_numbers_hidden_and_allows_grouped_drag() {
        let now = Utc::now();
        let schema = TableSchema {
            id: 1,
            name: "tasks".into(),
            display_name: "Tasks".into(),
            tree_enabled: true,
            primary_col_id: Some(1),
            columns: vec![
                ColumnSchema {
                    id: 1,
                    table_id: 1,
                    name: "title".into(),
                    display_name: "Title".into(),
                    col_type: ColType::Text,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 0,
                    options: ColumnOptions::default(),
                    width_px: 180.0,
                    position: 0,
                },
                ColumnSchema {
                    id: 2,
                    table_id: 1,
                    name: "status".into(),
                    display_name: "Status".into(),
                    col_type: ColType::SingleSelect,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 0,
                    options: ColumnOptions::default(),
                    width_px: 140.0,
                    position: 1,
                },
            ],
        };
        let rows = vec![
            RowData {
                id: 1,
                parent_id: None,
                sort_order: 1000.0,
                row_version: 1,
                values: BTreeMap::from([
                    ("title".into(), CellValue::Text("Root A".into())),
                    ("status".into(), CellValue::Text("Todo".into())),
                ]),
                created_at: now,
                updated_at: now,
            },
            RowData {
                id: 2,
                parent_id: Some(1),
                sort_order: 1000.0,
                row_version: 1,
                values: BTreeMap::from([
                    ("title".into(), CellValue::Text("Child A1".into())),
                    ("status".into(), CellValue::Text("Todo".into())),
                ]),
                created_at: now,
                updated_at: now,
            },
            RowData {
                id: 3,
                parent_id: None,
                sort_order: 2000.0,
                row_version: 1,
                values: BTreeMap::from([
                    ("title".into(), CellValue::Text("Root B".into())),
                    ("status".into(), CellValue::Text("Todo".into())),
                ]),
                created_at: now,
                updated_at: now,
            },
        ];
        let mut snap = TableSnapshot::new(schema, rows);
        snap.expand_all();
        let mut delegate = TreeGridDelegate::new(
            snap,
            RefTableIndex::default(),
            HashMap::new(),
            WeakEntity::new_invalid(),
        );

        // AC-D1: Hiding row numbers shrinks gutter handle to 22px instead of removing it.
        delegate.set_view_projection(&[], &[], false, true, &BTreeMap::new(), false, false);
        assert!(delegate.has_row_num_col());
        assert_eq!(delegate.row_handle_col_width_px(), 22.0);
        assert_eq!(delegate.data_col_offset(), 2);
        assert!(delegate.can_drag_rows());

        // AC-D4: Multi-select payload deduplicates parent + child and preserves relative order.
        delegate.set_selected_rows(HashSet::from([1, 2, 3]));
        let payload = delegate.build_row_drag_payload(2);
        assert_eq!(payload.dragged_row_ids, vec![1, 3]);
        assert_eq!(payload.descendant_count, 1);

        // Dragging an unselected row drags only that single row.
        delegate.set_selected_rows(HashSet::from([1, 2]));
        let single_payload = delegate.build_row_drag_payload(3);
        assert_eq!(single_payload.dragged_row_ids, vec![3]);
        assert_eq!(single_payload.descendant_count, 0);

        // AC-D3 / CTO 2: Grouped mode keeps row dragging enabled.
        delegate.snapshot.set_group_by(Some(teabloom_core::GroupByConfig {
            column: "status".to_string(),
            aggregations: BTreeMap::new(),
        }));
        assert!(delegate.snapshot.is_grouped());
        assert!(delegate.can_drag_rows());
    }
}
