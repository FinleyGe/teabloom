use std::collections::BTreeMap;
use std::sync::Arc;

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    dock::{BasePanel, BasePanelView, Panel, PanelEvent, panel_handle, register_panel},
    h_flex,
    input::{Input, InputEvent, InputState},
    skeleton::Skeleton,
    spinner::Spinner,
    table::DataTable,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, EntityInputHandler as _, EventEmitter, FocusHandle,
    Focusable, InteractiveElement as _, IntoElement, MouseButton, ParentElement as _, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, hsla,
    px,
};
use teabloom_core::{CellValue, ChildDeletePolicy, ColType, RowId};

use crate::delegate::{badge_colors, format_formula_display};
use crate::widgets::{DockHostRegistry, WidgetFactory, WidgetHostContext};
use crate::workspace::{
    AddChildRow, AddSiblingRow, CancelEditCell, DeleteSelectedRow, IndentRow, LoadingPhase,
    MoveRowDown, MoveRowUp, OutdentRow, StartEditCell, ToggleExpandSelected,
};

pub const PANEL_TREE_GRID: &str = "TreeGridPanel";
pub const PANEL_DETAIL_CARD: &str = "DetailCardPanel";
pub const PANEL_SUMMARY_BAR: &str = "SummaryBarPanel";

// ---------------------------------------------------------------------------
// 1. TreeGridPanel — primary virtual-scrolled TreeGrid inside DockArea
// ---------------------------------------------------------------------------

pub struct TreeGridPanel {
    host: WidgetHostContext,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl TreeGridPanel {
    pub fn new(host: WidgetHostContext, cx: &mut Context<Self>) -> Self {
        let mut subscriptions = Vec::new();
        subscriptions.push(cx.observe(&host.table_state, |_, _, cx| {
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
}

impl EventEmitter<PanelEvent> for TreeGridPanel {}

impl Focusable for TreeGridPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for TreeGridPanel {
    fn panel_name(&self) -> &'static str {
        PANEL_TREE_GRID
    }

    fn closable(&self, _cx: &App) -> bool {
        false
    }
}

impl Panel for TreeGridPanel {
    fn title(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let snap = &self.host.table_state.read(cx).delegate().snapshot;
        format!(
            "{} ({}/{})",
            snap.schema.display_name,
            snap.visible_count(),
            snap.total_rows()
        )
    }

    fn tab_name(&self, cx: &App) -> Option<SharedString> {
        let snap = &self.host.table_state.read(cx).delegate().snapshot;
        Some(snap.schema.display_name.clone().into())
    }

    fn inner_padding(&self, _cx: &App) -> bool {
        false
    }
}

impl Render for TreeGridPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let (loading_phase, is_read_only) = self
            .host
            .workspace
            .upgrade()
            .map(|ws| {
                let ws = ws.read(cx);
                (ws.loading_phase().clone(), ws.is_read_only())
            })
            .unwrap_or((LoadingPhase::Idle, false));

        if loading_phase.is_blocking_grid() {
            let status_msg = loading_phase
                .status_text()
                .unwrap_or_else(|| "Loading table...".to_string());
            return render_grid_skeleton(&status_msg, &theme).into_any_element();
        }

        let ws_start = self.host.workspace.clone();
        let ws_cancel = self.host.workspace.clone();
        let ws_escape = self.host.workspace.clone();
        let ws_toggle = self.host.workspace.clone();
        let ws_add = self.host.workspace.clone();
        let ws_child = self.host.workspace.clone();
        let ws_del = self.host.workspace.clone();
        let ws_up = self.host.workspace.clone();
        let ws_down = self.host.workspace.clone();
        let ws_indent = self.host.workspace.clone();
        let ws_outdent = self.host.workspace.clone();

        v_flex()
            .key_context("TeabloomGrid")
            .track_focus(&self.focus_handle)
            .size_full()
            .on_action(move |_: &StartEditCell, window, cx| {
                let _ = ws_start.update(cx, |ws, cx| ws.handle_start_edit_cell(window, cx));
            })
            .on_action(move |_: &CancelEditCell, window, cx| {
                let _ = ws_cancel.update(cx, |ws, cx| ws.cancel_active_edit(window, cx));
            })
            .on_action(move |_: &gpui_kit::component::input::Escape, window, cx| {
                let _ = ws_escape.update(cx, |ws, cx| {
                    if ws.is_grid_editing(cx) {
                        ws.cancel_active_edit(window, cx);
                    }
                });
            })
            .on_action(move |_: &ToggleExpandSelected, window, cx| {
                let _ = ws_toggle.update(cx, |ws, cx| ws.handle_toggle_expand_selected(window, cx));
            })
            .on_action(move |_: &AddSiblingRow, window, cx| {
                let _ = ws_add.update(cx, |ws, cx| ws.add_row(false, window, cx));
            })
            .on_action(move |_: &AddChildRow, window, cx| {
                let _ = ws_child.update(cx, |ws, cx| ws.add_row(true, window, cx));
            })
            .on_action(move |_: &DeleteSelectedRow, window, cx| {
                let _ = ws_del.update(cx, |ws, cx| ws.handle_delete_selected_row(window, cx));
            })
            .on_action(move |_: &MoveRowUp, window, cx| {
                let _ = ws_up.update(cx, |ws, cx| ws.move_selected_row_vertical(-1, window, cx));
            })
            .on_action(move |_: &MoveRowDown, window, cx| {
                let _ = ws_down.update(cx, |ws, cx| ws.move_selected_row_vertical(1, window, cx));
            })
            .on_action(move |_: &IndentRow, window, cx| {
                let _ = ws_indent.update(cx, |ws, cx| ws.indent_selected_row(window, cx));
            })
            .on_action(move |_: &OutdentRow, window, cx| {
                let _ = ws_outdent.update(cx, |ws, cx| ws.outdent_selected_row(window, cx));
            })
            .when(loading_phase.is_busy(), |el| {
                let status_msg = loading_phase
                    .status_text()
                    .unwrap_or_else(|| "Syncing...".to_string());
                el.child(
                    h_flex()
                        .w_full()
                        .h(px(26.0))
                        .px_3()
                        .gap_2()
                        .items_center()
                        .justify_between()
                        .bg(hsla(210.0 / 360.0, 0.70, 0.50, 0.08))
                        .border_b_1()
                        .border_color(theme.border)
                        .child(
                            h_flex()
                                .items_center()
                                .gap_2()
                                .child(Spinner::new().xsmall().color(theme.primary))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.foreground)
                                        .child(status_msg),
                                ),
                        )
                        .when(is_read_only, |strip| {
                            strip.child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child("Cached preview · read-only until connected"),
                            )
                        }),
                )
            })
            .child(
                div().flex_1().min_h(px(0.0)).w_full().child(
                    DataTable::new(&self.host.table_state)
                        .small()
                        .stripe(true)
                        .bordered(true),
                ),
            )
            .into_any_element()
    }
}

fn render_grid_skeleton(
    status_msg: &str,
    theme: &gpui_kit::component::theme::Theme,
) -> impl IntoElement {
    let header_widths = [px(70.0), px(220.0), px(120.0), px(110.0), px(130.0)];
    let row_patterns: [[f32; 5]; 10] = [
        [46.0, 190.0, 88.0, 74.0, 96.0],
        [46.0, 150.0, 96.0, 62.0, 110.0],
        [46.0, 210.0, 78.0, 84.0, 82.0],
        [46.0, 165.0, 92.0, 70.0, 102.0],
        [46.0, 200.0, 84.0, 66.0, 90.0],
        [46.0, 140.0, 104.0, 78.0, 88.0],
        [46.0, 185.0, 86.0, 68.0, 112.0],
        [46.0, 160.0, 94.0, 72.0, 86.0],
        [46.0, 205.0, 80.0, 64.0, 98.0],
        [46.0, 155.0, 90.0, 76.0, 92.0],
    ];

    let mut rows_col = v_flex().size_full().bg(theme.background).child(
        h_flex()
            .w_full()
            .h(px(32.0))
            .px_3()
            .gap_4()
            .items_center()
            .bg(theme.secondary.opacity(0.45))
            .border_b_1()
            .border_color(theme.border)
            .children(
                header_widths
                    .iter()
                    .map(|&w| Skeleton::new().w(w).h(px(12.0)).rounded(px(4.0))),
            ),
    );

    for (idx, widths) in row_patterns.iter().enumerate() {
        let mut row = h_flex()
            .w_full()
            .h(px(30.0))
            .px_3()
            .gap_4()
            .items_center()
            .border_b_1()
            .border_color(theme.border.opacity(0.6));
        if idx % 2 == 1 {
            row = row.bg(theme.secondary.opacity(0.2));
        }
        for &w in widths {
            row = row.child(
                Skeleton::new()
                    .secondary()
                    .w(px(w))
                    .h(px(11.0))
                    .rounded(px(4.0)),
            );
        }
        rows_col = rows_col.child(row);
    }

    div()
        .relative()
        .size_full()
        .overflow_hidden()
        .child(rows_col)
        .child(
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .bg(theme.background.opacity(0.45))
                .child(
                    h_flex()
                        .px_4()
                        .py_2()
                        .gap_3()
                        .items_center()
                        .rounded(px(8.0))
                        .bg(theme.background)
                        .border_1()
                        .border_color(theme.border)
                        .shadow_sm()
                        .child(Spinner::new().small().color(theme.primary))
                        .child(
                            div()
                                .text_sm()
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(theme.foreground)
                                .child(status_msg.to_string()),
                        ),
                ),
        )
}

pub struct TreeGridWidgetFactory;

impl WidgetFactory for TreeGridWidgetFactory {
    fn kind(&self) -> &'static str {
        PANEL_TREE_GRID
    }

    fn create_panel(
        &self,
        _widget_id: String,
        _config: serde_json::Value,
        ctx: WidgetHostContext,
        _window: &mut Window,
        cx: &mut App,
    ) -> Arc<dyn BasePanelView> {
        let panel = cx.new(|cx| TreeGridPanel::new(ctx, cx));
        panel_handle(panel)
    }
}

// ---------------------------------------------------------------------------
// 2. DetailCardPanel — linked detail inspector & inline editor for selected row
// ---------------------------------------------------------------------------

struct CachedFieldInput {
    input: Entity<InputState>,
    _sub: Subscription,
}

pub struct DetailCardPanel {
    host: WidgetHostContext,
    focus_handle: FocusHandle,
    /// Cache key: `(table_name, row_id, row_version, col_names_sig)` so `InputState` entities are
    /// never recreated during render, while schema DDL changes immediately refresh the card.
    cached_key: Option<(String, RowId, i64, String)>,
    field_inputs: BTreeMap<String, CachedFieldInput>,
    parent_picker_open: bool,
    _subscriptions: Vec<Subscription>,
}

impl DetailCardPanel {
    pub fn new(host: WidgetHostContext, cx: &mut Context<Self>) -> Self {
        let mut subscriptions = Vec::new();
        subscriptions.push(cx.subscribe(&host.selection, |_, _, _, cx| {
            cx.notify();
        }));
        subscriptions.push(cx.observe(&host.table_state, |_, _, cx| {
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
            cached_key: None,
            field_inputs: BTreeMap::new(),
            parent_picker_open: false,
            _subscriptions: subscriptions,
        }
    }

    fn sync_inputs_if_needed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let selected_row_id = self.host.selection.read(cx).active_row_id();
        let next_key = {
            let table = self.host.table_state.read(cx);
            let snap = &table.delegate().snapshot;
            let col_sig = snap
                .schema
                .columns
                .iter()
                .map(|c| format!("{}:{}", c.name, c.col_type.as_str()))
                .collect::<Vec<_>>()
                .join(",");
            selected_row_id.and_then(|rid| {
                snap.row(rid)
                    .map(|row| (snap.schema.name.clone(), rid, row.row_version, col_sig))
            })
        };

        if self.cached_key == next_key {
            return;
        }
        let row_changed = self.cached_key.as_ref().map(|k| (&k.0, k.1))
            != next_key.as_ref().map(|k| (&k.0, k.1));
        if row_changed {
            self.parent_picker_open = false;
        }
        self.cached_key = next_key.clone();
        self.field_inputs.clear();

        let Some((_, row_id, _, _)) = next_key else {
            return;
        };

        let columns_and_vals: Vec<(String, ColType, CellValue)> = {
            let table = self.host.table_state.read(cx);
            let snap = &table.delegate().snapshot;
            let Some(row) = snap.row(row_id) else {
                return;
            };
            snap.schema
                .columns
                .iter()
                .filter(|c| {
                    !c.is_formula
                        && !matches!(
                            c.col_type,
                            ColType::Boolean
                                | ColType::SingleSelect
                                | ColType::Reference
                                | ColType::Formula
                        )
                })
                .map(|c| (c.name.clone(), c.col_type, row.get(&c.name).clone()))
                .collect()
        };

        for (col_name, col_type, initial_val) in columns_and_vals {
            let initial_text = initial_val.display_string();
            let placeholder = match col_type {
                ColType::Date => "YYYY-MM-DD",
                ColType::MultiSelect => "tag1, tag2",
                ColType::Integer => "integer",
                ColType::Number => "number",
                _ => "empty",
            };

            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value(initial_text)
                    .placeholder(placeholder)
            });

            let ws = self.host.workspace.clone();
            let table_state = self.host.table_state.clone();
            let col_for_cb = col_name.clone();
            let sub = cx.subscribe_in(&input, window, move |_this, state, event, window, cx| {
                let should_commit = match event {
                    InputEvent::PressEnter { .. } => {
                        let is_composing =
                            state.update(cx, |s, cx| s.marked_text_range(window, cx).is_some());
                        !is_composing
                    }
                    InputEvent::Blur => true,
                    _ => false,
                };
                if !should_commit {
                    return;
                }
                if ws
                    .upgrade()
                    .map(|w| w.read(cx).is_read_only())
                    .unwrap_or(false)
                {
                    return;
                }

                let raw = state.read(cx).value().to_string();
                let parse_info = {
                    let table = table_state.read(cx);
                    let snap = &table.delegate().snapshot;
                    let col = snap.schema.column_by_name(&col_for_cb).cloned();
                    let orig = snap.row(row_id).map(|r| r.get(&col_for_cb).clone());
                    col.zip(orig)
                };
                let Some((col, orig)) = parse_info else {
                    return;
                };

                match CellValue::parse_from_input(&col.name, col.col_type, &raw, &col.options) {
                    Ok(parsed) => {
                        if parsed != orig {
                            let _ = ws.update(cx, |ws, cx| {
                                ws.commit_cell_value(
                                    row_id,
                                    col_for_cb.clone(),
                                    parsed,
                                    window,
                                    cx,
                                );
                            });
                        }
                    }
                    Err(err) => {
                        let _ = ws.update(cx, |ws, cx| {
                            ws.set_warning_banner(err.to_string(), cx);
                        });
                    }
                }
            });

            self.field_inputs.insert(
                col_name,
                CachedFieldInput {
                    input,
                    _sub: sub,
                },
            );
        }
    }
}

impl EventEmitter<PanelEvent> for DetailCardPanel {}

impl Focusable for DetailCardPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for DetailCardPanel {
    fn panel_name(&self) -> &'static str {
        PANEL_DETAIL_CARD
    }
}

impl Panel for DetailCardPanel {
    fn title(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        match self.host.selection.read(cx).active_row_id() {
            Some(rid) => format!("Record Detail (#{rid})"),
            None => "Record Detail".to_string(),
        }
    }

    fn tab_name(&self, _cx: &App) -> Option<SharedString> {
        Some("Detail".into())
    }

    fn inner_padding(&self, _cx: &App) -> bool {
        false
    }
}

impl Render for DetailCardPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_inputs_if_needed(window, cx);

        let theme = cx.theme().clone();
        let selected_row_id = self.host.selection.read(cx).active_row_id();

        let Some(row_id) = selected_row_id else {
            return v_flex()
                .size_full()
                .p_4()
                .items_center()
                .justify_center()
                .gap_2()
                .bg(theme.background)
                .child(
                    div()
                        .text_sm()
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(theme.muted_foreground)
                        .child("No row selected"),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground.opacity(0.75))
                        .child("Click any row in the TreeGrid to inspect and edit its fields."),
                )
                .into_any_element();
        };

        let snapshot_info = {
            let table = self.host.table_state.read(cx);
            let delegate = table.delegate();
            let snap = &delegate.snapshot;
            let Some(row) = snap.row(row_id).cloned() else {
                return div().size_full().p_4().child("Row removed").into_any_element();
            };

            let primary_name = snap
                .schema
                .primary_column()
                .map(|c| c.name.as_str())
                .unwrap_or("title");
            let parent_label = row.parent_id.map(|pid| {
                let text = snap
                    .row(pid)
                    .map(|p| p.get(primary_name).display_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("#{pid}"));
                format!("#{pid} {text}")
            });
            let child_count = snap
                .tree
                .children_by_parent
                .get(&Some(row_id))
                .map(|c| c.len())
                .unwrap_or(0);

            let parent_candidates: Vec<(RowId, String, u16)> =
                if snap.schema.tree_enabled && self.parent_picker_open {
                    snap.tree
                        .visible_rows
                        .iter()
                        .filter(|vr| {
                            vr.row_id != row_id && !snap.would_create_cycle(row_id, Some(vr.row_id))
                        })
                        .take(30)
                        .map(|vr| {
                            let label = snap
                                .row(vr.row_id)
                                .map(|r| r.get(primary_name).display_string())
                                .filter(|s| !s.is_empty())
                                .unwrap_or_else(|| format!("#{}", vr.row_id));
                            (vr.row_id, label, vr.depth)
                        })
                        .collect()
                } else {
                    Vec::new()
                };

            let cols_with_data: Vec<_> = snap
                .schema
                .columns
                .iter()
                .map(|col| {
                    let val = snap.cell_value(row_id, col).clone();
                    let ref_choices = if col.col_type == ColType::Reference {
                        delegate.reference_choices(col)
                    } else {
                        Vec::new()
                    };
                    (col.clone(), val, ref_choices)
                })
                .collect();

            (
                snap.schema.tree_enabled,
                row.row_version,
                row.parent_id,
                parent_label,
                child_count,
                parent_candidates,
                cols_with_data,
            )
        };

        let (
            tree_enabled,
            row_version,
            current_parent_id,
            parent_label,
            child_count,
            parent_candidates,
            cols_with_data,
        ) = snapshot_info;
        let is_read_only = self
            .host
            .workspace
            .upgrade()
            .map(|ws| ws.read(cx).is_read_only())
            .unwrap_or(false);
        let ws_add_child = self.host.workspace.clone();
        let ws_del = self.host.workspace.clone();

        let mut fields_col = v_flex().w_full().gap_3();

        for (col, val, ref_choices) in cols_with_data {
            let col_name = col.name.clone();
            let label_row = h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_xs()
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(theme.muted_foreground)
                        .child(if col.is_formula {
                            format!("ƒ {}", col.display_name)
                        } else if col.col_type == ColType::Reference {
                            format!("↗ {}", col.display_name)
                        } else {
                            col.display_name.clone()
                        }),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground.opacity(0.65))
                        .child(col.col_type.as_str().to_string()),
                );

            let editor_el = if col.is_formula || col.col_type == ColType::Formula {
                match &val {
                    CellValue::Error(err) => {
                        let (bg, fg, border) = badge_colors(Some("red"));
                        v_flex()
                            .w_full()
                            .p_2()
                            .gap_1()
                            .rounded(px(6.0))
                            .border_1()
                            .border_color(border)
                            .bg(bg)
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(fg)
                                    .child(err.badge().to_string()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.foreground)
                                    .child(err.detail().to_string()),
                            )
                            .into_any_element()
                    }
                    _ => {
                        let formatted =
                            format_formula_display(&val, col.options.unit.as_deref());
                        v_flex()
                            .w_full()
                            .px_2()
                            .py(px(5.0))
                            .gap_1()
                            .rounded(px(6.0))
                            .bg(theme.secondary.opacity(0.5))
                            .border_1()
                            .border_color(theme.border)
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(hsla(215.0 / 360.0, 0.70, 0.42, 1.0))
                                    .child(if formatted.is_empty() {
                                        "—".to_string()
                                    } else {
                                        formatted
                                    }),
                            )
                            .when_some(col.formula_expr.clone(), |el, expr| {
                                el.child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(format!("= {expr}")),
                                )
                            })
                            .into_any_element()
                    }
                }
            } else {
                match col.col_type {
                    ColType::Boolean => {
                        let checked = matches!(val, CellValue::Boolean(true));
                        let ws = self.host.workspace.clone();
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Checkbox::new((
                                    "detail-chk",
                                    (row_id as usize) * 97 + col.id as usize,
                                ))
                                .checked(checked)
                                .disabled(is_read_only)
                                .on_click(move |next_checked, window, cx| {
                                    let _ = ws.update(cx, |ws, cx| {
                                        ws.commit_cell_value(
                                            row_id,
                                            col_name.clone(),
                                            CellValue::Boolean(*next_checked),
                                            window,
                                            cx,
                                        );
                                    });
                                }),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.foreground)
                                    .child(if checked { "Checked" } else { "Unchecked" }),
                            )
                            .into_any_element()
                    }
                    ColType::SingleSelect => {
                        let current = val.display_string();
                        let mut pills = h_flex().flex_wrap().gap_1();
                        for (idx, opt) in col.options.choices.iter().enumerate() {
                            let val_str = opt.value.clone();
                            let is_curr = val_str == current;
                            let (bg, fg, border) = badge_colors(opt.color.as_deref());
                            let ws = self.host.workspace.clone();
                            let col_c = col_name.clone();
                            pills = pills.child(
                                div()
                                    .id(("detail-opt", (col.id as usize) * 31 + idx))
                                    .px_2()
                                    .py(px(2.0))
                                    .rounded(px(4.0))
                                    .border_1()
                                    .border_color(if is_curr { theme.primary } else { border })
                                    .bg(bg)
                                    .text_color(fg)
                                    .text_xs()
                                    .when(is_read_only, |el| el.opacity(0.65))
                                    .when(!is_read_only, |el| {
                                        el.cursor_pointer().on_mouse_down(
                                            MouseButton::Left,
                                            move |_, window, cx| {
                                                let _ = ws.update(cx, |ws, cx| {
                                                    ws.commit_cell_value(
                                                        row_id,
                                                        col_c.clone(),
                                                        CellValue::Text(val_str.clone()),
                                                        window,
                                                        cx,
                                                    );
                                                });
                                            },
                                        )
                                    })
                                    .child(opt.value.clone()),
                            );
                        }
                        pills.into_any_element()
                    }
                    ColType::Reference => {
                        let current_id = val.as_row_id();
                        let (bg, fg, border) = badge_colors(Some("purple"));
                        let mut pills = h_flex().flex_wrap().gap_1();
                        for (idx, (target_id, label)) in ref_choices.into_iter().enumerate() {
                            let is_curr = current_id == Some(target_id);
                            let ws = self.host.workspace.clone();
                            let col_c = col_name.clone();
                            pills = pills.child(
                                div()
                                    .id(("detail-ref", (col.id as usize) * 41 + idx))
                                    .px_2()
                                    .py(px(2.0))
                                    .rounded(px(4.0))
                                    .border_1()
                                    .border_color(if is_curr { theme.primary } else { border })
                                    .bg(bg)
                                    .text_color(fg)
                                    .text_xs()
                                    .when(is_read_only, |el| el.opacity(0.65))
                                    .when(!is_read_only, |el| {
                                        el.cursor_pointer().on_mouse_down(
                                            MouseButton::Left,
                                            move |_, window, cx| {
                                                let _ = ws.update(cx, |ws, cx| {
                                                    ws.commit_cell_value(
                                                        row_id,
                                                        col_c.clone(),
                                                        CellValue::Integer(target_id),
                                                        window,
                                                        cx,
                                                    );
                                                });
                                            },
                                        )
                                    })
                                    .child(format!("↗ {label}")),
                            );
                        }
                        let ws_clear = self.host.workspace.clone();
                        let col_clear = col_name.clone();
                        pills = pills.child(
                            div()
                                .id(("detail-ref-clear", col.id as usize))
                                .px_2()
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .border_1()
                                .border_color(theme.border)
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .when(is_read_only, |el| el.opacity(0.5))
                                .when(!is_read_only, |el| {
                                    el.cursor_pointer().on_mouse_down(
                                        MouseButton::Left,
                                        move |_, window, cx| {
                                            let _ = ws_clear.update(cx, |ws, cx| {
                                                ws.commit_cell_value(
                                                    row_id,
                                                    col_clear.clone(),
                                                    CellValue::Null,
                                                    window,
                                                    cx,
                                                );
                                            });
                                        },
                                    )
                                })
                                .child("Clear"),
                        );
                        pills.into_any_element()
                    }
                    _ => {
                        if let Some(cached) = self.field_inputs.get(&col.name) {
                            Input::new(&cached.input)
                                .small()
                                .w_full()
                                .disabled(is_read_only)
                                .into_any_element()
                        } else {
                            div()
                                .text_sm()
                                .text_color(theme.foreground)
                                .child(val.display_string())
                                .into_any_element()
                        }
                    }
                }
            };

            fields_col = fields_col.child(v_flex().w_full().gap_1().child(label_row).child(editor_el));
        }

        v_flex()
            .id("detail-card-scroll")
            .track_focus(&self.focus_handle)
            .size_full()
            .overflow_y_scroll()
            .p_3()
            .gap_3()
            .bg(theme.background)
            .child(
                // Header metadata + quick row actions
                v_flex()
                    .w_full()
                    .pb_2()
                    .gap_2()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(theme.foreground)
                                            .child(format!("Row #{row_id}")),
                                    )
                                    .child(
                                        div()
                                            .px(px(6.0))
                                            .py(px(1.0))
                                            .rounded(px(4.0))
                                            .bg(theme.secondary)
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(format!("v{row_version}")),
                                    )
                                    .when(is_read_only, |el| {
                                        el.child(
                                            div()
                                                .px(px(6.0))
                                                .py(px(1.0))
                                                .rounded(px(4.0))
                                                .bg(hsla(38.0 / 360.0, 0.85, 0.50, 0.14))
                                                .text_xs()
                                                .text_color(hsla(32.0 / 360.0, 0.80, 0.35, 1.0))
                                                .child("Read-only"),
                                        )
                                    }),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_1()
                                    .when(tree_enabled, |el| {
                                        el.child(
                                            Button::new("detail-add-child")
                                                .xsmall()
                                                .outline()
                                                .label("+ Child")
                                                .disabled(is_read_only)
                                                .on_click(move |_, window, cx| {
                                                    let _ = ws_add_child.update(cx, |ws, cx| {
                                                        ws.add_row(true, window, cx);
                                                    });
                                                }),
                                        )
                                    })
                                    .child(
                                        Button::new("detail-del-row")
                                            .xsmall()
                                            .danger()
                                            .label("Delete")
                                            .disabled(is_read_only)
                                            .on_click(move |_, window, cx| {
                                                let _ = ws_del.update(cx, |ws, cx| {
                                                    ws.delete_row_with_policy(
                                                        row_id,
                                                        ChildDeletePolicy::Reject,
                                                        window,
                                                        cx,
                                                    );
                                                });
                                            }),
                                    ),
                            ),
                    )
                    .when(tree_enabled, |el| {
                        let ws_up = self.host.workspace.clone();
                        let ws_down = self.host.workspace.clone();
                        let ws_indent = self.host.workspace.clone();
                        let ws_outdent = self.host.workspace.clone();
                        let ws_reparent_root = self.host.workspace.clone();
                        let picker_open = self.parent_picker_open;

                        el.child(
                            h_flex()
                                .w_full()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    h_flex()
                                        .gap_3()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(format!(
                                            "Parent: {}",
                                            parent_label.as_deref().unwrap_or("Root")
                                        ))
                                        .child(format!("Children: {child_count}")),
                                )
                                .child(
                                    Button::new("detail-toggle-parent-picker")
                                        .xsmall()
                                        .ghost()
                                        .disabled(is_read_only)
                                        .label(if picker_open { "Close" } else { "Move Parent" })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.parent_picker_open = !this.parent_picker_open;
                                            cx.notify();
                                        })),
                                ),
                        )
                        .child(
                            h_flex()
                                .items_center()
                                .gap_1()
                                .child(
                                    Button::new("detail-move-up")
                                        .xsmall()
                                        .outline()
                                        .disabled(is_read_only)
                                        .label("↑ Up")
                                        .on_click(move |_, window, cx| {
                                            let _ = ws_up.update(cx, |ws, cx| {
                                                ws.move_selected_row_vertical(-1, window, cx);
                                            });
                                        }),
                                )
                                .child(
                                    Button::new("detail-move-down")
                                        .xsmall()
                                        .outline()
                                        .disabled(is_read_only)
                                        .label("↓ Down")
                                        .on_click(move |_, window, cx| {
                                            let _ = ws_down.update(cx, |ws, cx| {
                                                ws.move_selected_row_vertical(1, window, cx);
                                            });
                                        }),
                                )
                                .child(
                                    Button::new("detail-indent")
                                        .xsmall()
                                        .outline()
                                        .disabled(is_read_only)
                                        .label("→ Indent")
                                        .on_click(move |_, window, cx| {
                                            let _ = ws_indent.update(cx, |ws, cx| {
                                                ws.indent_selected_row(window, cx);
                                            });
                                        }),
                                )
                                .child(
                                    Button::new("detail-outdent")
                                        .xsmall()
                                        .outline()
                                        .disabled(is_read_only)
                                        .label("← Outdent")
                                        .on_click(move |_, window, cx| {
                                            let _ = ws_outdent.update(cx, |ws, cx| {
                                                ws.outdent_selected_row(window, cx);
                                            });
                                        }),
                                ),
                        )
                        .when(picker_open && !is_read_only, |col_el| {
                            let mut list = v_flex()
                                .w_full()
                                .p_2()
                                .gap_1()
                                .rounded(px(6.0))
                                .border_1()
                                .border_color(theme.border)
                                .bg(theme.secondary.opacity(0.4))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(theme.muted_foreground)
                                        .child("Select new parent (descendants excluded):"),
                                )
                                .child(
                                    div()
                                        .id("detail-parent-opt-root")
                                        .px_2()
                                        .py(px(3.0))
                                        .rounded(px(4.0))
                                        .text_xs()
                                        .cursor_pointer()
                                        .bg(if current_parent_id.is_none() {
                                            theme.primary.opacity(0.15)
                                        } else {
                                            gpui_kit::transparent_black()
                                        })
                                        .hover(|s| s.bg(theme.secondary))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.parent_picker_open = false;
                                            let _ = ws_reparent_root.update(cx, |ws, cx| {
                                                ws.reparent_row(row_id, None, window, cx);
                                            });
                                            cx.notify();
                                        }))
                                        .child("Root (Top Level)"),
                                );

                            for (cand_id, cand_label, depth) in parent_candidates {
                                let ws_rep = self.host.workspace.clone();
                                let is_curr = current_parent_id == Some(cand_id);
                                let indent_prefix = "  ".repeat(depth as usize);
                                list = list.child(
                                    div()
                                        .id(("detail-parent-opt", cand_id as usize))
                                        .px_2()
                                        .py(px(3.0))
                                        .rounded(px(4.0))
                                        .text_xs()
                                        .cursor_pointer()
                                        .bg(if is_curr {
                                            theme.primary.opacity(0.15)
                                        } else {
                                            gpui_kit::transparent_black()
                                        })
                                        .hover(|s| s.bg(theme.secondary))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.parent_picker_open = false;
                                            let _ = ws_rep.update(cx, |ws, cx| {
                                                ws.reparent_row(
                                                    row_id,
                                                    Some(cand_id),
                                                    window,
                                                    cx,
                                                );
                                            });
                                            cx.notify();
                                        }))
                                        .child(format!("{indent_prefix}#{cand_id} {cand_label}")),
                                );
                            }
                            col_el.child(list)
                        })
                    }),
            )
            .child(fields_col)
            .into_any_element()
    }
}

pub struct DetailCardWidgetFactory;

impl WidgetFactory for DetailCardWidgetFactory {
    fn kind(&self) -> &'static str {
        PANEL_DETAIL_CARD
    }

    fn create_panel(
        &self,
        _widget_id: String,
        _config: serde_json::Value,
        ctx: WidgetHostContext,
        _window: &mut Window,
        cx: &mut App,
    ) -> Arc<dyn BasePanelView> {
        let panel = cx.new(|cx| DetailCardPanel::new(ctx, cx));
        panel_handle(panel)
    }
}

// ---------------------------------------------------------------------------
// 3. SummaryBarPanel — Table/Tree Metrics + Interactive QuickJS Formula Editor
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum FormulaFeedback {
    DryRunOk {
        samples: Vec<(RowId, String)>,
    },
    Saved(String),
    Error(String),
}

pub struct SummaryBarPanel {
    host: WidgetHostContext,
    focus_handle: FocusHandle,
    col_name_input: Entity<InputState>,
    display_name_input: Entity<InputState>,
    unit_input: Entity<InputState>,
    expr_input: Entity<InputState>,
    feedback: Option<FormulaFeedback>,
    _subscriptions: Vec<Subscription>,
}

impl SummaryBarPanel {
    pub fn new(host: WidgetHostContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let col_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("e.g. margin_pct"));
        let display_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("e.g. Margin"));
        let unit_input = cx.new(|cx| InputState::new(window, cx).placeholder("%, ¥, $ (opt)"));
        let expr_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("e.g. round((row.qty || 0) * (row.unit_price || 0), 2)")
        });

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
            col_name_input,
            display_name_input,
            unit_input,
            expr_input,
            feedback: None,
            _subscriptions: subscriptions,
        }
    }

    fn load_formula_into_inputs(
        &mut self,
        name: String,
        display_name: String,
        unit: String,
        expr: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.col_name_input
            .update(cx, |s, cx| s.set_value(name, window, cx));
        self.display_name_input
            .update(cx, |s, cx| s.set_value(display_name, window, cx));
        self.unit_input
            .update(cx, |s, cx| s.set_value(unit, window, cx));
        self.expr_input
            .update(cx, |s, cx| s.set_value(expr, window, cx));
        self.feedback = None;
        cx.notify();
    }

    fn read_form(&self, cx: &App) -> (String, String, Option<String>, String) {
        let name = self.col_name_input.read(cx).value().trim().to_string();
        let display_name = self.display_name_input.read(cx).value().trim().to_string();
        let unit_raw = self.unit_input.read(cx).value().trim().to_string();
        let unit = if unit_raw.is_empty() {
            None
        } else {
            Some(unit_raw)
        };
        let expr = self.expr_input.read(cx).value().trim().to_string();
        (name, display_name, unit, expr)
    }

    fn on_dry_run(&mut self, cx: &mut Context<Self>) {
        let (name, display_name, unit, expr) = self.read_form(cx);
        if name.is_empty() || expr.is_empty() {
            self.feedback = Some(FormulaFeedback::Error(
                "Enter both Column Name and JS Formula Expression.".to_string(),
            ));
            cx.notify();
            return;
        }
        let disp = if display_name.is_empty() {
            name.clone()
        } else {
            display_name
        };

        let res = self.host.workspace.update(cx, |ws, cx| {
            ws.dry_run_formula(&name, &disp, &expr, unit.clone(), cx)
        });
        match res {
            Ok(Ok(samples)) => {
                let formatted = samples
                    .into_iter()
                    .map(|(rid, val)| {
                        let txt = match &val {
                            CellValue::Error(e) => format!("{} ({})", e.badge(), e.detail()),
                            _ => format_formula_display(&val, unit.as_deref()),
                        };
                        (rid, txt)
                    })
                    .collect();
                self.feedback = Some(FormulaFeedback::DryRunOk { samples: formatted });
            }
            Ok(Err(err)) => {
                self.feedback = Some(FormulaFeedback::Error(err.to_string()));
            }
            Err(_) => {
                self.feedback = Some(FormulaFeedback::Error("Workspace unavailable".to_string()));
            }
        }
        cx.notify();
    }

    fn on_save_formula(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (name, display_name, unit, expr) = self.read_form(cx);
        if name.is_empty() || expr.is_empty() {
            self.feedback = Some(FormulaFeedback::Error(
                "Enter both Column Name and JS Formula Expression.".to_string(),
            ));
            cx.notify();
            return;
        }
        let disp = if display_name.is_empty() {
            name.clone()
        } else {
            display_name
        };

        let res = self.host.workspace.update(cx, |ws, cx| {
            ws.save_formula_column(name.clone(), disp, expr, unit, window, cx)
        });
        match res {
            Ok(Ok(())) => {
                self.feedback = Some(FormulaFeedback::Saved(format!(
                    "Validated and saving formula column `{name}`..."
                )));
            }
            Ok(Err(err)) => {
                self.feedback = Some(FormulaFeedback::Error(err.to_string()));
            }
            Err(_) => {
                self.feedback = Some(FormulaFeedback::Error("Workspace unavailable".to_string()));
            }
        }
        cx.notify();
    }

    fn on_delete_formula(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.col_name_input.read(cx).value().trim().to_string();
        if name.is_empty() {
            return;
        }
        let res = self.host.workspace.update(cx, |ws, cx| {
            ws.drop_column(name.clone(), window, cx)
        });
        match res {
            Ok(Ok(())) => {
                self.load_formula_into_inputs(
                    String::new(),
                    String::new(),
                    String::new(),
                    String::new(),
                    window,
                    cx,
                );
                self.feedback = Some(FormulaFeedback::Saved(format!(
                    "Removed formula column `{name}`."
                )));
            }
            Ok(Err(err)) => {
                self.feedback = Some(FormulaFeedback::Error(err.to_string()));
            }
            Err(_) => {
                self.feedback = Some(FormulaFeedback::Error("Workspace unavailable".to_string()));
            }
        }
        cx.notify();
    }
}

impl EventEmitter<PanelEvent> for SummaryBarPanel {}

impl Focusable for SummaryBarPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for SummaryBarPanel {
    fn panel_name(&self) -> &'static str {
        PANEL_SUMMARY_BAR
    }
}

impl Panel for SummaryBarPanel {
    fn title(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        "Summary & Formulas"
    }

    fn tab_name(&self, _cx: &App) -> Option<SharedString> {
        Some("Formulas".into())
    }

    fn inner_padding(&self, _cx: &App) -> bool {
        false
    }
}

impl Render for SummaryBarPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let is_read_only = self
            .host
            .workspace
            .upgrade()
            .map(|ws| ws.read(cx).is_read_only())
            .unwrap_or(false);

        // Compute lightweight summary statistics + list existing formula columns.
        let (total_rows, visible_rows, root_count, formula_cols, rollup_metrics) = {
            let table = self.host.table_state.read(cx);
            let snap = &table.delegate().snapshot;
            let total = snap.total_rows();
            let visible = snap.visible_count();
            let roots = snap
                .tree
                .children_by_parent
                .get(&None)
                .cloned()
                .unwrap_or_default();
            let fcols: Vec<(String, String, String, String)> = snap
                .schema
                .columns
                .iter()
                .filter(|c| c.is_formula)
                .map(|c| {
                    (
                        c.name.clone(),
                        c.display_name.clone(),
                        c.options.unit.clone().unwrap_or_default(),
                        c.formula_expr.clone().unwrap_or_default(),
                    )
                })
                .collect();

            // Summarize up to 3 numeric/formula columns across top-level roots (or all visible rows).
            let mut metrics: Vec<(String, String)> = Vec::new();
            for col in &snap.schema.columns {
                if metrics.len() >= 3 {
                    break;
                }
                if !(col.is_formula || col.col_type.is_numeric()) {
                    continue;
                }
                let ids: Vec<RowId> = if col.is_formula && snap.schema.tree_enabled && !roots.is_empty() {
                    roots.clone()
                } else {
                    snap.tree.visible_rows.iter().map(|v| v.row_id).collect()
                };
                let mut sum = 0.0f64;
                let mut count = 0usize;
                let mut errors = 0usize;
                for rid in ids {
                    match snap.cell_value(rid, col) {
                        CellValue::Integer(i) => {
                            sum += *i as f64;
                            count += 1;
                        }
                        CellValue::Number(f) => {
                            sum += *f;
                            count += 1;
                        }
                        CellValue::Error(_) => {
                            errors += 1;
                        }
                        _ => {}
                    }
                }
                if errors > 0 {
                    metrics.push((col.display_name.clone(), format!("{errors} err")));
                } else if count > 0 {
                    let is_pct = col.options.unit.as_deref() == Some("%");
                    let val = if is_pct { sum / count as f64 } else { sum };
                    let num_cell = if (val.fract()).abs() < 1e-6 {
                        CellValue::Integer(val.round() as i64)
                    } else {
                        CellValue::Number((val * 100.0).round() / 100.0)
                    };
                    let label = if is_pct {
                        format!("Avg {}", format_formula_display(&num_cell, col.options.unit.as_deref()))
                    } else {
                        format_formula_display(&num_cell, col.options.unit.as_deref())
                    };
                    metrics.push((col.display_name.clone(), label));
                }
            }

            (total, visible, roots.len(), fcols, metrics)
        };

        let editing_col_name = self.col_name_input.read(cx).value().trim().to_string();
        let can_delete_formula = !editing_col_name.is_empty()
            && formula_cols.iter().any(|(n, _, _, _)| n == &editing_col_name);

        let mut formula_pills = h_flex().flex_wrap().gap_1();
        for (idx, (name, disp, unit, expr)) in formula_cols.iter().enumerate() {
            let n = name.clone();
            let d = disp.clone();
            let u = unit.clone();
            let e = expr.clone();
            let (bg, fg, border) = badge_colors(Some("blue"));
            formula_pills = formula_pills.child(
                div()
                    .id(("formula-chip", idx))
                    .px_2()
                    .py(px(2.0))
                    .rounded(px(4.0))
                    .border_1()
                    .border_color(border)
                    .bg(bg)
                    .text_color(fg)
                    .text_xs()
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.load_formula_into_inputs(
                            n.clone(),
                            d.clone(),
                            u.clone(),
                            e.clone(),
                            window,
                            cx,
                        );
                    }))
                    .child(format!("ƒ {name}")),
            );
        }
        formula_pills = formula_pills.child(
            div()
                .id("formula-chip-new")
                .px_2()
                .py(px(2.0))
                .rounded(px(4.0))
                .border_1()
                .border_color(theme.border)
                .text_xs()
                .text_color(theme.muted_foreground)
                .cursor_pointer()
                .on_click(cx.listener(|this, _, window, cx| {
                    this.load_formula_into_inputs(
                        String::new(),
                        String::new(),
                        String::new(),
                        String::new(),
                        window,
                        cx,
                    );
                }))
                .child("+ New"),
        );

        v_flex()
            .id("summary-bar-scroll")
            .track_focus(&self.focus_handle)
            .size_full()
            .overflow_y_scroll()
            .p_3()
            .gap_3()
            .bg(theme.background)
            .child(
                // Compact metric tiles
                h_flex()
                    .flex_wrap()
                    .gap_2()
                    .child(metric_tile("Visible / Total", format!("{visible_rows} / {total_rows}"), &theme))
                    .child(metric_tile("Top Roots", root_count.to_string(), &theme))
                    .children(
                        rollup_metrics
                            .into_iter()
                            .map(|(k, v)| metric_tile(k, v, &theme)),
                    ),
            )
            .child(
                // QuickJS Formula Editor & Sandbox Tester
                v_flex()
                    .w_full()
                    .pt_2()
                    .gap_2()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .child("QuickJS Formula Studio"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child("row / children / parent / ref()"),
                            ),
                    )
                    .child(formula_pills)
                    .child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child("Column ID"),
                                    )
                                    .child(Input::new(&self.col_name_input).small()),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child("Title"),
                                    )
                                    .child(Input::new(&self.display_name_input).small()),
                            )
                            .child(
                                v_flex()
                                    .w(px(68.0))
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child("Unit"),
                                    )
                                    .child(Input::new(&self.unit_input).small()),
                            ),
                    )
                    .child(
                        v_flex()
                            .w_full()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child("JavaScript Expression (50ms / 32MB sandbox)"),
                            )
                            .child(Input::new(&self.expr_input).small()),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .gap_2()
                            .child(
                                Button::new("btn-formula-dry-run")
                                    .small()
                                    .outline()
                                    .label("Dry-Run Test")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.on_dry_run(cx);
                                    })),
                            )
                            .child(
                                Button::new("btn-formula-save")
                                    .small()
                                    .primary()
                                    .label("Save Formula")
                                    .disabled(is_read_only)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.on_save_formula(window, cx);
                                    })),
                            )
                            .when(can_delete_formula, |el| {
                                el.child(
                                    Button::new("btn-formula-delete")
                                        .small()
                                        .danger()
                                        .label("Delete")
                                        .disabled(is_read_only)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.on_delete_formula(window, cx);
                                        })),
                                )
                            })
                            .when(is_read_only, |el| {
                                el.child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child("Read-only (dry-run still works)"),
                                )
                            }),
                    )
                    .when_some(self.feedback.clone(), |el, fb| {
                        el.child(render_formula_feedback(&fb, &theme))
                    }),
            )
    }
}

fn metric_tile(
    label: impl Into<SharedString>,
    value: impl Into<SharedString>,
    theme: &gpui_kit::component::theme::Theme,
) -> impl IntoElement {
    v_flex()
        .px_2()
        .py(px(5.0))
        .rounded(px(6.0))
        .border_1()
        .border_color(theme.border)
        .bg(theme.secondary.opacity(0.45))
        .min_w(px(92.0))
        .child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(label.into()),
        )
        .child(
            div()
                .text_sm()
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .child(value.into()),
        )
}

fn render_formula_feedback(
    feedback: &FormulaFeedback,
    theme: &gpui_kit::component::theme::Theme,
) -> impl IntoElement {
    match feedback {
        FormulaFeedback::DryRunOk { samples } => {
            let (bg, fg, border) = badge_colors(Some("green"));
            v_flex()
                .w_full()
                .p_2()
                .gap_1()
                .rounded(px(6.0))
                .border_1()
                .border_color(border)
                .bg(bg)
                .child(
                    div()
                        .text_xs()
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(fg)
                        .child("Dry-run passed (sample rows):"),
                )
                .children(samples.iter().map(|(rid, txt)| {
                    div()
                        .text_xs()
                        .text_color(theme.foreground)
                        .child(format!("Row #{rid} => {txt}"))
                }))
                .into_any_element()
        }
        FormulaFeedback::Saved(msg) => {
            let (bg, fg, border) = badge_colors(Some("blue"));
            div()
                .w_full()
                .p_2()
                .rounded(px(6.0))
                .border_1()
                .border_color(border)
                .bg(bg)
                .text_xs()
                .text_color(fg)
                .child(msg.clone())
                .into_any_element()
        }
        FormulaFeedback::Error(msg) => {
            let (bg, fg, border) = badge_colors(Some("red"));
            div()
                .w_full()
                .p_2()
                .rounded(px(6.0))
                .border_1()
                .border_color(border)
                .bg(bg)
                .text_xs()
                .text_color(fg)
                .child(msg.clone())
                .into_any_element()
        }
    }
}

pub struct SummaryBarWidgetFactory;

impl WidgetFactory for SummaryBarWidgetFactory {
    fn kind(&self) -> &'static str {
        PANEL_SUMMARY_BAR
    }

    fn create_panel(
        &self,
        _widget_id: String,
        _config: serde_json::Value,
        ctx: WidgetHostContext,
        window: &mut Window,
        cx: &mut App,
    ) -> Arc<dyn BasePanelView> {
        let panel = cx.new(|cx| SummaryBarPanel::new(ctx, window, cx));
        panel_handle(panel)
    }
}

// ---------------------------------------------------------------------------
// Global Panel Registration for DockArea::load deserialization
// ---------------------------------------------------------------------------

/// Register all built-in Teabloom dockable panels once at startup (`main.rs`).
pub fn register_builtin_panels(cx: &mut App) {
    let factories: Vec<Arc<dyn WidgetFactory>> = vec![
        Arc::new(TreeGridWidgetFactory),
        Arc::new(DetailCardWidgetFactory),
        Arc::new(SummaryBarWidgetFactory),
    ];

    for factory in factories {
        let kind = factory.kind();
        let factory_ref = factory.clone();
        register_panel(cx, kind, move |build_ctx, window, cx| {
            let dock_id = build_ctx.dock_area().entity_id();
            let host = DockHostRegistry::lookup(dock_id, cx)
                .expect("DockHostRegistry must contain WidgetHostContext before DockArea::load");
            factory_ref.create_panel(
                kind.to_string(),
                serde_json::Value::Null,
                host,
                window,
                cx,
            )
        });
    }
}
