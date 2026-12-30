use std::collections::HashSet;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    dock::{BasePanel, BasePanelView, Panel, PanelEvent, panel_handle},
    h_flex,
    input::{InputEvent, InputState},
    skeleton::Skeleton,
    spinner::Spinner,
    table::DataTable,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, EntityInputHandler as _, EventEmitter, FocusHandle,
    Focusable, InteractiveElement as _, IntoElement, ParentElement as _, Render, ScrollHandle,
    SharedString, Styled as _, Subscription, WeakEntity, Window, div, px,
};
use teabloom_core::{
    GanttViewConfig, KanbanLaneKey, KanbanViewConfig, ViewType, build_default_row_values,
    build_gantt_board,
};

use crate::i18n::{Locale, current_locale};
use crate::widgets::{WidgetFactory, WidgetHostContext};
use crate::workspace::{
    AddChildRow, AddSiblingRow, CancelEditCell, CollapseAllRows, CopySelection, DeleteSelectedRow,
    DuplicateSelectedRows, ExpandAllRows, ExtendSelectionDown, ExtendSelectionUp, IndentRow,
    LoadingPhase, MoveRowDown, MoveRowUp, OutdentRow, PasteSelection, SelectAllRows, StartEditCell,
    ToggleExpandSelected, ToggleRowSelection, WorkspaceView,
};

use super::PANEL_TREE_GRID;
use super::gantt::{GanttPanelState, GanttRenderContext, finish_gantt_drag, render_gantt_view};
use super::kanban::{KanbanRenderContext, render_kanban_board};

// ---------------------------------------------------------------------------
// 1. TreeGridPanel — primary virtual-scrolled TreeGrid / Kanban inside DockArea
// ---------------------------------------------------------------------------

struct KanbanQuickAddState {
    lane_key: KanbanLaneKey,
    input: Entity<InputState>,
    _subscription: Subscription,
}

pub struct TreeGridPanel {
    host: WidgetHostContext,
    focus_handle: FocusHandle,
    kanban_scroll_handle: ScrollHandle,
    kanban_quick_add: Option<KanbanQuickAddState>,
    collapsed_kanban_lanes: HashSet<KanbanLaneKey>,
    kanban_collapse_scope: Option<(String, i64)>,
    pub(crate) gantt_state: GanttPanelState,
    _subscriptions: Vec<Subscription>,
}

impl TreeGridPanel {
    pub fn new(host: WidgetHostContext, cx: &mut Context<Self>) -> Self {
        let mut subscriptions = Vec::new();
        subscriptions.push(cx.observe(&host.table_state, |_, _, cx| {
            cx.notify();
        }));
        subscriptions.push(cx.observe(&host.selection, |_, _, cx| {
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
            kanban_scroll_handle: ScrollHandle::new(),
            kanban_quick_add: None,
            collapsed_kanban_lanes: HashSet::new(),
            kanban_collapse_scope: None,
            gantt_state: GanttPanelState::new(),
            _subscriptions: subscriptions,
        }
    }

    pub(crate) fn start_kanban_quick_add(
        &mut self,
        lane_key: KanbanLaneKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.collapsed_kanban_lanes.remove(&lane_key);
        let placeholder = current_locale(cx).kanban_add_card_placeholder();
        let input = cx.new(|cx| {
            let s = InputState::new(window, cx).placeholder(placeholder);
            s.focus(window, cx);
            s
        });
        let sub = cx.subscribe_in(&input, window, |this, state, event, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                let is_composing =
                    state.update(cx, |s, cx| s.marked_text_range(window, cx).is_some());
                if is_composing {
                    return;
                }
                this.commit_kanban_quick_add(window, cx);
            }
        });
        self.kanban_quick_add = Some(KanbanQuickAddState {
            lane_key,
            input,
            _subscription: sub,
        });
        cx.notify();
    }

    pub(crate) fn toggle_kanban_lane_collapsed(
        &mut self,
        lane_key: KanbanLaneKey,
        cx: &mut Context<Self>,
    ) {
        if self.collapsed_kanban_lanes.contains(&lane_key) {
            self.collapsed_kanban_lanes.remove(&lane_key);
        } else {
            if self
                .kanban_quick_add
                .as_ref()
                .is_some_and(|qa| qa.lane_key == lane_key)
            {
                self.kanban_quick_add = None;
            }
            self.collapsed_kanban_lanes.insert(lane_key);
        }
        cx.notify();
    }

    pub(crate) fn expand_kanban_lane(
        &mut self,
        lane_key: &KanbanLaneKey,
        cx: &mut Context<Self>,
    ) {
        if self.collapsed_kanban_lanes.remove(lane_key) {
            cx.notify();
        }
    }

    pub(crate) fn expand_all_kanban_lanes(&mut self, cx: &mut Context<Self>) {
        if !self.collapsed_kanban_lanes.is_empty() {
            self.collapsed_kanban_lanes.clear();
            cx.notify();
        }
    }

    pub(crate) fn cancel_kanban_quick_add(&mut self, cx: &mut Context<Self>) {
        if self.kanban_quick_add.take().is_some() {
            cx.notify();
        }
    }

    pub(crate) fn commit_kanban_quick_add(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(qa) = self.kanban_quick_add.take() else {
            return;
        };
        let title = qa.input.read(cx).value().trim().to_string();
        if title.is_empty() {
            cx.notify();
            return;
        }
        let Some(ws) = self.host.workspace.upgrade() else {
            cx.notify();
            return;
        };
        let group_col_name = ws
            .read(cx)
            .active_view()
            .and_then(|v| v.config.kanban.as_ref())
            .map(|k| k.group_by_column.clone())
            .unwrap_or_default();
        let schema = self
            .host
            .table_state
            .read(cx)
            .delegate()
            .snapshot
            .schema
            .clone();
        let mut values = build_default_row_values(&schema, Some(&title));
        if !group_col_name.is_empty() {
            values.insert(group_col_name, qa.lane_key.target_cell_value());
        }
        ws.update(cx, |ws, cx| {
            ws.create_row_with_values(values, None, window, cx);
        });
        cx.notify();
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
        let locale = current_locale(cx);
        let active_view = self
            .host
            .workspace
            .upgrade()
            .and_then(|ws| ws.read(cx).active_view().map(|v| v.name.clone()));
        match active_view {
            Some(name) if name != "Default" => name,
            _ => locale.panel_grid_tab().to_string(),
        }
    }

    fn tab_name(&self, cx: &App) -> Option<SharedString> {
        Some(current_locale(cx).panel_grid_tab().into())
    }

    fn inner_padding(&self, _cx: &App) -> bool {
        false
    }

    fn title_bar(&self, _cx: &App) -> bool {
        false
    }
}

impl Render for TreeGridPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let locale = current_locale(cx);
        let (
            loading_phase,
            is_read_only,
            active_view_opt,
            active_table_name,
            has_no_tables,
            has_blocking_overlay,
        ) = self
            .host
            .workspace
            .upgrade()
            .map(|ws| {
                let ws = ws.read(cx);
                (
                    ws.loading_phase().clone(),
                    ws.is_read_only(),
                    ws.active_view().cloned(),
                    ws.active_table_name().to_string(),
                    ws.has_no_tables(),
                    ws.has_blocking_overlay(),
                )
            })
            .unwrap_or((LoadingPhase::Idle, false, None, String::new(), false, false));

        if loading_phase.is_blocking_grid() {
            let status_msg = loading_phase
                .status_text(locale)
                .unwrap_or_else(|| locale.loading_table_fallback().to_string());
            return render_grid_skeleton(&status_msg, &theme).into_any_element();
        }

        if has_no_tables && active_table_name.is_empty() {
            return render_empty_tables_state(
                self.host.workspace.clone(),
                is_read_only,
                locale,
                &theme,
            )
            .into_any_element();
        }

        let is_kanban = active_view_opt
            .as_ref()
            .is_some_and(|v| v.view_type == ViewType::Kanban);
        let is_gantt = active_view_opt
            .as_ref()
            .is_some_and(|v| v.view_type == ViewType::Gantt);
        if !is_kanban && self.kanban_quick_add.is_some() {
            self.kanban_quick_add = None;
        }
        if !is_gantt && self.gantt_state.drag.is_some() {
            self.gantt_state.cancel_drag();
        }
        let next_collapse_scope = active_view_opt
            .as_ref()
            .filter(|v| v.view_type == ViewType::Kanban)
            .map(|v| (active_table_name.clone(), v.id));
        if self.kanban_collapse_scope != next_collapse_scope {
            self.collapsed_kanban_lanes.clear();
            self.kanban_collapse_scope = next_collapse_scope;
        }

        // Auto-scroll Gantt horizontally to Today once when entering a Gantt view or changing scale.
        if is_gantt
            && let Some(view) = active_view_opt.as_ref()
        {
            let gantt_cfg = view.config.gantt.clone().unwrap_or_default();
            let scope = (active_table_name.clone(), view.id, gantt_cfg.scale);
            if self.gantt_state.auto_scrolled_scope.as_ref() != Some(&scope) {
                self.gantt_state.auto_scrolled_scope = Some(scope);
                let today = chrono::Local::now().date_naive();
                let snap = &self.host.table_state.read(cx).delegate().snapshot;
                if let teabloom_core::GanttBoardState::Ready {
                    timeline_start,
                    scale,
                    ..
                } = build_gantt_board(snap, &gantt_cfg, today)
                {
                    self.gantt_state
                        .scroll_horizontal_to_date(today, timeline_start, scale);
                }
            }
        }

        let panel_escape = cx.entity().downgrade();
        let panel_cancel = cx.entity().downgrade();
        let panel_gantt_move = cx.entity().downgrade();
        let panel_gantt_up = cx.entity().downgrade();
        let ws_gantt_up = self.host.workspace.clone();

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
        let ws_select_all = self.host.workspace.clone();
        let ws_ext_up = self.host.workspace.clone();
        let ws_ext_down = self.host.workspace.clone();
        let ws_toggle_sel = self.host.workspace.clone();
        let ws_copy = self.host.workspace.clone();
        let ws_paste = self.host.workspace.clone();
        let ws_dup = self.host.workspace.clone();
        let ws_expand_all = self.host.workspace.clone();
        let ws_collapse_all = self.host.workspace.clone();
        let ws_fill_up = self.host.workspace.clone();

        v_flex()
            .key_context("TeabloomGrid")
            .track_focus(&self.focus_handle)
            .size_full()
            .on_mouse_move(move |event, _window, cx| {
                let mouse_x: f32 = event.position.x.into();
                let _ = panel_gantt_move.update(cx, |p, cx| {
                    if p.gantt_state.update_drag_mouse_x(mouse_x) {
                        cx.notify();
                    }
                });
            })
            .on_mouse_up(gpui_kit::MouseButton::Left, move |event, window, cx| {
                let _ = panel_gantt_up.update(cx, |p, cx| {
                    if let Some(drag) = p.gantt_state.drag.take() {
                        finish_gantt_drag(drag, &ws_gantt_up, window, cx);
                        cx.notify();
                    }
                });
                let series = event.modifiers.alt;
                let ws_defer = ws_fill_up.clone();
                let _ = ws_fill_up.update(cx, |ws, cx| {
                    if ws.has_active_fill_drag(cx) {
                        ws.finish_fill_drag(series, window, cx);
                    }
                    if !cx.has_active_drag() {
                        ws.clear_row_drag_target(cx);
                    } else {
                        window.defer(cx, move |_window, cx| {
                            if !cx.has_active_drag() {
                                let _ = ws_defer.update(cx, |ws, cx| {
                                    ws.clear_row_drag_target(cx);
                                });
                            }
                        });
                    }
                });
            })
            .on_action(move |_: &StartEditCell, window, cx| {
                let _ = ws_start.update(cx, |ws, cx| ws.handle_start_edit_cell(window, cx));
            })
            .on_action(move |_: &CancelEditCell, window, cx| {
                let _ = panel_cancel.update(cx, |p, cx| {
                    p.cancel_kanban_quick_add(cx);
                    if p.gantt_state.cancel_drag() {
                        cx.notify();
                    }
                });
                let _ = ws_cancel.update(cx, |ws, cx| ws.handle_grid_escape(window, cx));
            })
            .on_action(move |_: &gpui_kit::component::input::Escape, window, cx| {
                let _ = panel_escape.update(cx, |p, cx| {
                    p.cancel_kanban_quick_add(cx);
                    if p.gantt_state.cancel_drag() {
                        cx.notify();
                    }
                });
                let _ = ws_escape.update(cx, |ws, cx| ws.handle_grid_escape(window, cx));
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
            .on_action(move |_: &SelectAllRows, _window, cx| {
                let _ = ws_select_all.update(cx, |ws, cx| ws.select_all_visible_rows(cx));
            })
            .on_action(move |_: &ExtendSelectionUp, _window, cx| {
                let _ = ws_ext_up.update(cx, |ws, cx| ws.extend_selection_vertical(-1, cx));
            })
            .on_action(move |_: &ExtendSelectionDown, _window, cx| {
                let _ = ws_ext_down.update(cx, |ws, cx| ws.extend_selection_vertical(1, cx));
            })
            .on_action(move |_: &ToggleRowSelection, _window, cx| {
                let _ = ws_toggle_sel.update(cx, |ws, cx| ws.toggle_current_row_selection(cx));
            })
            .on_action(move |_: &CopySelection, _window, cx| {
                let _ = ws_copy.update(cx, |ws, cx| ws.copy_selection_to_clipboard(cx));
            })
            .on_action(move |_: &PasteSelection, window, cx| {
                let _ = ws_paste.update(cx, |ws, cx| ws.paste_from_clipboard(window, cx));
            })
            .on_action(move |_: &DuplicateSelectedRows, window, cx| {
                let _ = ws_dup.update(cx, |ws, cx| ws.duplicate_selected_rows(window, cx));
            })
            .on_action(move |_: &ExpandAllRows, _window, cx| {
                let _ = ws_expand_all.update(cx, |ws, cx| ws.expand_all_rows(cx));
            })
            .on_action(move |_: &CollapseAllRows, _window, cx| {
                let _ = ws_collapse_all.update(cx, |ws, cx| ws.collapse_all_rows(cx));
            })
            .when(loading_phase.is_busy(), |el| {
                let status_msg = loading_phase
                    .status_text(locale)
                    .unwrap_or_else(|| locale.status_syncing().to_string());
                el.child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .h(px(28.0))
                        .px_3()
                        .gap_2()
                        .items_center()
                        .justify_between()
                        .bg(theme.muted)
                        .border_b_1()
                        .border_color(theme.border)
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .items_center()
                                .gap_2()
                                .child(Spinner::new().xsmall().color(theme.primary))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_xs()
                                        .text_color(theme.foreground)
                                        .child(status_msg),
                                ),
                        )
                        .when(is_read_only, |strip| {
                            strip.child(
                                div()
                                    .flex_shrink_0()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(locale.pick(
                                        "Cached preview · read-only until connected",
                                        "缓存预览 · 连接就绪前只读",
                                    )),
                            )
                        }),
                )
            })
            .child(div().flex_1().min_w_0().min_h(px(0.0)).w_full().child(if is_kanban {
                let view = active_view_opt.as_ref().expect("checked is_kanban");
                let kanban_cfg = view
                    .config
                    .kanban
                    .clone()
                    .unwrap_or_else(KanbanViewConfig::default);
                let selected_row_id = self.host.selection.read(cx).active_row_id();
                let active_filter_non_empty = !view.config.filter_query.trim().is_empty();
                let panel_weak = cx.entity().downgrade();
                let table_state = self.host.table_state.clone();
                let delegate = table_state.read(cx).delegate();
                let qa_lane = self.kanban_quick_add.as_ref().map(|q| &q.lane_key);
                let qa_input = self.kanban_quick_add.as_ref().map(|q| &q.input);
                let suppress_context_menu =
                    has_blocking_overlay || cx.has_active_drag() || self.kanban_quick_add.is_some();
                let kb_ctx = KanbanRenderContext {
                    ws_weak: self.host.workspace.clone(),
                    panel_weak,
                    board_scroll_handle: &self.kanban_scroll_handle,
                    delegate,
                    config: &kanban_cfg,
                    hidden_columns: &view.config.hidden_columns,
                    selected_row_id,
                    is_read_only,
                    is_view_locked: view.config.locked,
                    active_filter_non_empty,
                    quick_add_lane: qa_lane,
                    quick_add_input: qa_input,
                    collapsed_lanes: &self.collapsed_kanban_lanes,
                    suppress_context_menu,
                };
                render_kanban_board(&kb_ctx, cx)
            } else if is_gantt {
                let view = active_view_opt.as_ref().expect("checked is_gantt");
                let gantt_cfg = view
                    .config
                    .gantt
                    .clone()
                    .unwrap_or_else(GanttViewConfig::default);
                let selected_row_id = self.host.selection.read(cx).active_row_id();
                let panel_weak = cx.entity().downgrade();
                let table_state = self.host.table_state.clone();
                let delegate = table_state.read(cx).delegate();
                let gantt_ctx = GanttRenderContext {
                    ws_weak: self.host.workspace.clone(),
                    panel_weak,
                    state: &self.gantt_state,
                    delegate,
                    config: &gantt_cfg,
                    selected_row_id,
                    is_read_only,
                    is_view_locked: view.config.locked,
                };
                render_gantt_view(&gantt_ctx, cx)
            } else {
                DataTable::new(&self.host.table_state)
                    .small()
                    .stripe(true)
                    .bordered(true)
                    .into_any_element()
            }))
            .into_any_element()
    }
}

fn render_empty_tables_state(
    ws_weak: WeakEntity<WorkspaceView>,
    is_read_only: bool,
    locale: Locale,
    theme: &gpui_kit::component::theme::Theme,
) -> impl IntoElement {
    let ws_new = ws_weak.clone();
    let ws_tpl = ws_weak;
    div()
        .id("empty-tables-state")
        .size_full()
        .bg(theme.background)
        .flex()
        .items_center()
        .justify_center()
        .p_6()
        .child(
            v_flex()
                .w_full()
                .max_w(px(420.0))
                .p_6()
                .gap_4()
                .items_center()
                .rounded(px(12.0))
                .bg(theme.sidebar)
                .border_1()
                .border_color(theme.border)
                .child(
                    div()
                        .w(px(44.0))
                        .h(px(44.0))
                        .rounded(px(10.0))
                        .bg(theme.muted)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            Icon::new(IconName::Table2)
                                .size(px(22.0))
                                .text_color(theme.muted_foreground),
                        ),
                )
                .child(
                    v_flex()
                        .w_full()
                        .gap_1()
                        .items_center()
                        .child(
                            div()
                                .text_base()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .child(locale.empty_tables_title()),
                        )
                        .child(
                            div()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .text_center()
                                .child(locale.empty_tables_desc()),
                        ),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .justify_center()
                        .flex_wrap()
                        .child(
                            Button::new("btn-empty-state-new-table")
                                .small()
                                .primary()
                                .disabled(is_read_only)
                                .icon(IconName::Plus)
                                .label(locale.empty_tables_btn_new())
                                .on_click(move |_, window, cx| {
                                    let _ = ws_new.update(cx, |ws, cx| {
                                        ws.open_create_table_sheet(window, cx);
                                    });
                                }),
                        )
                        .child(
                            Button::new("btn-empty-state-templates")
                                .small()
                                .outline()
                                .disabled(is_read_only)
                                .icon(IconName::Leaf)
                                .label(locale.empty_tables_btn_templates())
                                .on_click(move |_, window, cx| {
                                    let _ = ws_tpl.update(cx, |ws, cx| {
                                        ws.open_welcome_screen(window, cx);
                                    });
                                }),
                        ),
                ),
        )
}

fn render_grid_skeleton(
    status_msg: &str,
    theme: &gpui_kit::component::theme::Theme,
) -> impl IntoElement {
    let header_widths = [px(72.0), px(220.0), px(120.0), px(112.0), px(128.0)];
    let row_patterns: [[f32; 5]; 10] = [
        [48.0, 192.0, 88.0, 72.0, 96.0],
        [48.0, 152.0, 96.0, 64.0, 112.0],
        [48.0, 208.0, 80.0, 84.0, 84.0],
        [48.0, 164.0, 92.0, 72.0, 104.0],
        [48.0, 200.0, 84.0, 68.0, 92.0],
        [48.0, 144.0, 104.0, 80.0, 88.0],
        [48.0, 184.0, 88.0, 68.0, 112.0],
        [48.0, 160.0, 96.0, 72.0, 88.0],
        [48.0, 204.0, 80.0, 64.0, 96.0],
        [48.0, 156.0, 92.0, 76.0, 92.0],
    ];

    let mut rows_col = v_flex().size_full().bg(theme.background).child(
        h_flex()
            .w_full()
            .h(px(32.0))
            .px_3()
            .gap_4()
            .items_center()
            .bg(theme.muted)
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
            .h(px(32.0))
            .px_3()
            .gap_4()
            .items_center()
            .border_b_1()
            .border_color(theme.border.opacity(0.6));
        if idx % 2 == 1 {
            row = row.bg(theme.muted.opacity(0.45));
        }
        for &w in widths {
            row = row.child(
                Skeleton::new()
                    .secondary()
                    .w(px(w))
                    .h(px(12.0))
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
