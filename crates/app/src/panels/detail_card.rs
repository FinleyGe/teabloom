use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

use chrono::Local;
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    dock::{BasePanel, BasePanelView, Panel, PanelEvent, panel_handle},
    h_flex,
    input::{Input, InputEvent, InputState},
    popover::Popover,
    spinner::Spinner,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Anchor, AnyElement, App, AppContext as _, Context, Entity, EntityInputHandler as _,
    EventEmitter, FocusHandle, Focusable, InteractiveElement as _, IntoElement, MouseButton,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    StyledImage as _, Subscription, Task, Window, div, px,
};
use teabloom_core::{ActorSource, CellValue, ChildDeletePolicy, ColType, RowAuditEntry, RowId};

use crate::date_picker::{
    DatePickerCallbacks, DatePickerState, format_iso_date, parse_iso_date,
    render_date_picker_popover,
};
use crate::delegate::{col_type_icon, format_formula_display, format_timestamp_local_full};
use crate::i18n::{Locale, current_locale};
use crate::markdown_editor::{
    DEFAULT_DEBOUNCE_MS, MarkdownEditorMode, MarkdownEditorOptions, TeabloomMarkdownEditor,
};
use crate::theme;
use crate::widgets::{WidgetFactory, WidgetHostContext};

use super::PANEL_DETAIL_CARD;

// ---------------------------------------------------------------------------
// 2. DetailCardPanel — linked detail inspector & inline editor for selected row
// ---------------------------------------------------------------------------

struct CachedFieldInput {
    input: Entity<InputState>,
    _sub: Subscription,
}

struct CachedMarkdownEditor {
    table_name: String,
    row_id: RowId,
    col_name: String,
    editor: Entity<TeabloomMarkdownEditor>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum DetailTab {
    #[default]
    Fields,
    History,
}

pub struct DetailCardPanel {
    host: WidgetHostContext,
    focus_handle: FocusHandle,
    /// Cache key: `(table_name, row_id, row_version, col_names_sig, locale)` so `InputState`
    /// entities are never recreated during render, while schema DDL or language changes refresh.
    cached_key: Option<(String, RowId, i64, String, Locale)>,
    /// Separate cache key for Markdown WYSIWYG editors: `(table_name, row_id, md_col_sig, locale)`.
    /// Deliberately excludes `row_version` so our own debounced commit ACKs never recreate the
    /// editor or drop cursor/focus.
    markdown_cache_key: Option<(String, RowId, String, Locale)>,
    field_inputs: BTreeMap<String, CachedFieldInput>,
    markdown_editors: BTreeMap<String, CachedMarkdownEditor>,
    select_search_inputs: BTreeMap<String, CachedFieldInput>,
    date_pickers: BTreeMap<String, Entity<DatePickerState>>,
    open_select_col: Option<String>,
    open_date_col: Option<String>,
    parent_picker_open: bool,
    active_tab: DetailTab,
    history_key: Option<(String, RowId, i64, bool)>,
    history_loading: bool,
    history_connected: bool,
    history_error: Option<String>,
    history_entries: Vec<RowAuditEntry>,
    _history_task: Option<Task<()>>,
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
            markdown_cache_key: None,
            field_inputs: BTreeMap::new(),
            markdown_editors: BTreeMap::new(),
            select_search_inputs: BTreeMap::new(),
            date_pickers: BTreeMap::new(),
            open_select_col: None,
            open_date_col: None,
            parent_picker_open: false,
            active_tab: DetailTab::Fields,
            history_key: None,
            history_loading: false,
            history_connected: true,
            history_error: None,
            history_entries: Vec::new(),
            _history_task: None,
            _subscriptions: subscriptions,
        }
    }

    /// Flush all dirty Markdown editors and return `(table_name, row_id, col_name, text)` commits
    /// without touching `WorkspaceView` (safe to call from inside `&mut WorkspaceView`).
    pub fn take_dirty_markdown_commits(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<(String, RowId, String, String)> {
        let mut commits = Vec::new();
        for cached in self.markdown_editors.values() {
            if let Some(text) = cached
                .editor
                .update(cx, |ed, cx| ed.flush_returning_text(window, cx))
            {
                commits.push((
                    cached.table_name.clone(),
                    cached.row_id,
                    cached.col_name.clone(),
                    text,
                ));
            }
        }
        commits
    }

    /// Flush all dirty Markdown editors directly to `WorkspaceView` (only call when
    /// `WorkspaceView` is NOT currently mutably borrowed, e.g. from `DetailCardPanel::render`
    /// or tab switches).
    pub fn flush_dirty_markdown_editors(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let commits = self.take_dirty_markdown_commits(window, cx);
        if commits.is_empty() {
            return;
        }
        if let Some(ws) = self.host.workspace.upgrade() {
            ws.update(cx, |ws, cx| {
                for (table_name, row_id, col_name, text) in commits {
                    ws.commit_cell_value_for_table(
                        table_name,
                        row_id,
                        col_name,
                        CellValue::Text(text),
                        window,
                        cx,
                    );
                }
            });
        }
    }

    /// Sync an external update (e.g. from the Markdown Focus Modal or Undo/Redo) into the matching
    /// cached `DetailCardPanel` editor, cancelling any pending debounce to prevent stale overwrite.
    pub fn sync_markdown_editor_from_external(
        &mut self,
        table_name: &str,
        row_id: RowId,
        col_name: &str,
        text: &str,
        cx: &mut Context<Self>,
    ) {
        if let Some(cached) = self.markdown_editors.get(col_name)
            && cached.table_name == table_name
            && cached.row_id == row_id
        {
            let text_owned = text.to_string();
            cached.editor.update(cx, |ed, cx| {
                ed.set_text(text_owned, cx);
            });
            cx.notify();
        }
    }

    #[cfg(test)]
    pub(crate) fn markdown_editor_for_col(&self, col_name: &str) -> Option<Entity<TeabloomMarkdownEditor>> {
        self.markdown_editors.get(col_name).map(|c| c.editor.clone())
    }

    fn reload_history(
        &mut self,
        table_name: String,
        row_id: RowId,
        row_version: i64,
        is_pg_connected: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let expected_key = (table_name.clone(), row_id, row_version, is_pg_connected);
        self.history_key = Some(expected_key.clone());
        self.history_error = None;

        let rx_opt = self.host.workspace.upgrade().and_then(|ws| {
            ws.read(cx)
                .fetch_row_history(table_name.clone(), row_id, 50)
        });

        let Some(rx) = rx_opt else {
            self.history_connected = false;
            self.history_loading = false;
            self.history_entries.clear();
            self._history_task = None;
            return;
        };

        self.history_connected = true;
        self.history_loading = true;
        let task = cx.spawn_in(window, async move |weak, cx| {
            let res = rx.await;
            let _ = weak.update(cx, |this, cx| {
                if this.history_key.as_ref() != Some(&expected_key) {
                    return;
                }
                this.history_loading = false;
                match res {
                    Ok(Ok(entries)) => {
                        this.history_entries = entries;
                        this.history_error = None;
                    }
                    Ok(Err(err)) => {
                        this.history_error = Some(err);
                    }
                    Err(_) => {}
                }
                cx.notify();
            });
        });
        self._history_task = Some(task);
    }

    fn sync_history_if_needed(
        &mut self,
        table_name: &str,
        row_id: RowId,
        row_version: i64,
        is_pg_connected: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_tab != DetailTab::History {
            return;
        }
        let target_key = (table_name.to_string(), row_id, row_version, is_pg_connected);
        if self.history_key.as_ref() != Some(&target_key) {
            self.reload_history(
                table_name.to_string(),
                row_id,
                row_version,
                is_pg_connected,
                window,
                cx,
            );
        }
    }

    fn render_history_view(
        &self,
        table_name: String,
        row_id: RowId,
        is_read_only: bool,
        locale: Locale,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let is_dark = theme.is_dark();
        let mono_font = theme.mono_font_family.clone();

        if self.history_loading {
            return h_flex()
                .w_full()
                .py_6()
                .items_center()
                .justify_center()
                .gap_2()
                .child(Spinner::new().xsmall().color(theme.primary))
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(locale.history_loading()),
                )
                .into_any_element();
        }

        if !self.history_connected {
            return div()
                .w_full()
                .p_3()
                .rounded(px(6.0))
                .border_1()
                .border_color(theme.border)
                .bg(theme.sidebar.opacity(0.4))
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(locale.history_requires_pg())
                .into_any_element();
        }

        if let Some(ref err) = self.history_error {
            return div()
                .w_full()
                .p_3()
                .rounded(px(6.0))
                .border_1()
                .border_color(theme.danger.opacity(0.4))
                .bg(theme.danger.opacity(0.08))
                .text_xs()
                .text_color(theme.danger)
                .child(err.clone())
                .into_any_element();
        }

        if self.history_entries.is_empty() {
            return div()
                .w_full()
                .py_6()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(locale.history_empty())
                .into_any_element();
        }

        let rolling_back_id = self
            .host
            .workspace
            .upgrade()
            .and_then(|ws| ws.read(cx).rolling_back_audit_id());

        let mut list = v_flex().w_full().gap_2();
        for entry in &self.history_entries {
            let audit_id = entry.id;
            let is_rolling_back_this = rolling_back_id == Some(audit_id);
            let any_rollback_in_flight = rolling_back_id.is_some();
            let ws_rb = self.host.workspace.clone();
            let tbl_rb = table_name.clone();

            let (badge_bg, badge_fg) = match entry.actor_source {
                ActorSource::Mcp => {
                    let (c, _, _) = theme::tag_colors(Some("purple"), is_dark);
                    (c.opacity(0.16), c)
                }
                ActorSource::Desktop => {
                    let c = theme::live_accent(is_dark);
                    (c.opacity(0.14), c)
                }
                ActorSource::Rollback => {
                    let c = theme::warning_color(is_dark);
                    (c.opacity(0.16), c)
                }
                ActorSource::External => (theme.secondary, theme.muted_foreground),
            };

            let ts_label = entry
                .created_at
                .with_timezone(&Local)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string();
            let batch_tag = entry
                .batch_id
                .as_deref()
                .map(|b| b.chars().take(8).collect::<String>());

            let mut diffs = v_flex().w_full().gap(px(3.0));
            for field in entry.changed_fields.iter().take(8) {
                let before_str = format_audit_json_val(
                    entry.before_data.as_ref().and_then(|m| m.get(field)),
                );
                let after_str = format_audit_json_val(
                    entry.after_data.as_ref().and_then(|m| m.get(field)),
                );
                diffs = diffs.child(
                    h_flex()
                        .w_full()
                        .gap_1()
                        .items_baseline()
                        .text_xs()
                        .child(
                            div()
                                .flex_shrink_0()
                                .font_family(mono_font.clone())
                                .text_color(theme.muted_foreground)
                                .child(format!("{field}:")),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .text_ellipsis()
                                .text_color(theme.foreground)
                                .child(if entry.before_data.is_some() {
                                    format!("{before_str} → {after_str}")
                                } else {
                                    after_str
                                }),
                        ),
                );
            }
            if entry.changed_fields.len() > 8 {
                diffs = diffs.child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(locale.history_more_fields(entry.changed_fields.len() - 8)),
                );
            }

            let actor_detail = entry
                .actor_detail
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);

            list = list.child(
                v_flex()
                    .w_full()
                    .p_2()
                    .gap_2()
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.sidebar.opacity(0.35))
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .items_center()
                                    .gap_1()
                                    .overflow_hidden()
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .px(px(6.0))
                                            .py(px(1.0))
                                            .rounded(px(4.0))
                                            .bg(badge_bg)
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(badge_fg)
                                            .child(locale.history_actor_label(entry.actor_source)),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(theme.foreground)
                                            .child(locale.history_op_label(&entry.op)),
                                    )
                                    .when_some(batch_tag, |el, tag| {
                                        el.child(
                                            div()
                                                .flex_shrink_0()
                                                .px(px(4.0))
                                                .py(px(1.0))
                                                .rounded(px(4.0))
                                                .bg(theme.secondary)
                                                .font_family(mono_font.clone())
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child(format!("#{tag}")),
                                        )
                                    })
                                    .when_some(actor_detail, |el, detail| {
                                        el.child(
                                            div()
                                                .min_w_0()
                                                .overflow_hidden()
                                                .text_ellipsis()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child(detail),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_xs()
                                    .font_family(mono_font.clone())
                                    .text_color(theme.muted_foreground)
                                    .child(ts_label),
                            ),
                    )
                    .when(!entry.changed_fields.is_empty(), |el| el.child(diffs))
                    .when(
                        entry.op != teabloom_core::AUDIT_OP_TRIGGER_WARNING,
                        |el| {
                            el.child(
                                h_flex()
                                    .w_full()
                                    .justify_end()
                                    .child(
                                        Button::new(("detail-rollback", audit_id as usize))
                                            .xsmall()
                                            .outline()
                                            .icon(IconName::Undo2)
                                            .disabled(is_read_only || any_rollback_in_flight)
                                            .label(if is_rolling_back_this {
                                                locale.history_rollback_running()
                                            } else {
                                                locale.history_rollback_btn()
                                            })
                                            .on_click(move |_, window, cx| {
                                                let _ = ws_rb.update(cx, |ws, cx| {
                                                    ws.rollback_row_to_audit(
                                                        tbl_rb.clone(),
                                                        row_id,
                                                        audit_id,
                                                        window,
                                                        cx,
                                                    );
                                                });
                                            }),
                                    ),
                            )
                        },
                    ),
            );
        }

        list.into_any_element()
    }

    fn sync_markdown_editors_if_needed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let locale = current_locale(cx);
        let selected_row_id = self.host.selection.read(cx).active_row_id();
        let is_read_only = self
            .host
            .workspace
            .upgrade()
            .map(|ws| ws.read(cx).is_read_only())
            .unwrap_or(false);

        let next_md_key = {
            let table = self.host.table_state.read(cx);
            let snap = &table.delegate().snapshot;
            let md_sig = snap
                .schema
                .columns
                .iter()
                .filter(|c| !c.is_virtual() && c.col_type == ColType::Text && c.options.markdown)
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>()
                .join(",");
            selected_row_id.and_then(|rid| {
                snap.row(rid)
                    .map(|_| (snap.schema.name.clone(), rid, md_sig, locale))
            })
        };

        if self.markdown_cache_key == next_md_key {
            // Same (table, row, markdown schema, locale): keep existing editors alive to preserve
            // cursor/focus, but sync `read_only` and any external updates (Undo/Redo, Focus Modal,
            // realtime) when the editor is not actively dirty.
            if let Some((_, row_id, _, _)) = &next_md_key {
                let row_id = *row_id;
                let latest_texts: Vec<(String, String)> = {
                    let table = self.host.table_state.read(cx);
                    let snap = &table.delegate().snapshot;
                    let Some(row) = snap.row(row_id) else {
                        return;
                    };
                    self.markdown_editors
                        .keys()
                        .map(|col_name| (col_name.clone(), row.get(col_name).display_string()))
                        .collect()
                };
                for (col_name, snap_text) in latest_texts {
                    if let Some(cached) = self.markdown_editors.get(&col_name) {
                        cached.editor.update(cx, |ed, cx| {
                            if ed.is_read_only() != is_read_only {
                                ed.set_read_only(is_read_only, cx);
                            }
                            if !ed.is_dirty() && ed.last_committed_text() != snap_text {
                                ed.set_text(snap_text, cx);
                            }
                        });
                    }
                }
            }
            return;
        }

        // Row, table, markdown column set, or locale changed: flush dirty editors to their
        // original bound `(table_name, row_id, col_name)` BEFORE clearing so no draft is lost
        // and no text can bleed into the newly selected row.
        self.flush_dirty_markdown_editors(window, cx);
        self.markdown_cache_key = next_md_key.clone();
        self.markdown_editors.clear();

        let Some((table_name, row_id, _, _)) = next_md_key else {
            return;
        };

        let md_cols_and_vals: Vec<(String, String)> = {
            let table = self.host.table_state.read(cx);
            let snap = &table.delegate().snapshot;
            let Some(row) = snap.row(row_id) else {
                return;
            };
            snap.schema
                .columns
                .iter()
                .filter(|c| !c.is_virtual() && c.col_type == ColType::Text && c.options.markdown)
                .map(|c| (c.name.clone(), row.get(&c.name).display_string()))
                .collect()
        };

        for (col_name, initial_text) in md_cols_and_vals {
            let ws_cb = self.host.workspace.clone();
            let bound_table = table_name.clone();
            let bound_col = col_name.clone();
            let placeholder: SharedString = locale.markdown_editor_placeholder().into();

            let editor = cx.new(|cx| {
                TeabloomMarkdownEditor::new(
                    MarkdownEditorOptions {
                        initial_text,
                        placeholder,
                        mode: MarkdownEditorMode::Wysiwyg,
                        read_only: is_read_only,
                        debounce_ms: DEFAULT_DEBOUNCE_MS,
                        font_size: px(13.0),
                        min_height: px(96.0),
                    },
                    window,
                    cx,
                )
                .on_change(move |text, window, cx| {
                    let next_text = text.to_string();
                    let _ = ws_cb.update(cx, |ws, cx| {
                        if !ws.is_read_only() {
                            ws.commit_cell_value_for_table(
                                bound_table.clone(),
                                row_id,
                                bound_col.clone(),
                                CellValue::Text(next_text),
                                window,
                                cx,
                            );
                        }
                    });
                })
            });

            self.markdown_editors.insert(
                col_name.clone(),
                CachedMarkdownEditor {
                    table_name: table_name.clone(),
                    row_id,
                    col_name,
                    editor,
                },
            );
        }
    }

    fn sync_inputs_if_needed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_markdown_editors_if_needed(window, cx);

        let locale = current_locale(cx);
        let selected_row_id = self.host.selection.read(cx).active_row_id();
        let next_key = {
            let table = self.host.table_state.read(cx);
            let snap = &table.delegate().snapshot;
            let col_sig = snap
                .schema
                .columns
                .iter()
                .map(|c| format!("{}:{}:{}", c.name, c.col_type.as_str(), c.options.markdown as u8))
                .collect::<Vec<_>>()
                .join(",");
            selected_row_id.and_then(|rid| {
                snap.row(rid).map(|row| {
                    (
                        snap.schema.name.clone(),
                        rid,
                        row.row_version,
                        col_sig,
                        locale,
                    )
                })
            })
        };

        if self.cached_key == next_key {
            return;
        }
        let row_changed =
            self.cached_key.as_ref().map(|k| (&k.0, k.1)) != next_key.as_ref().map(|k| (&k.0, k.1));
        if row_changed {
            self.parent_picker_open = false;
            self.open_select_col = None;
            self.open_date_col = None;
        }
        self.cached_key = next_key.clone();
        self.field_inputs.clear();
        self.select_search_inputs.clear();
        self.date_pickers.clear();
        let Some((_, row_id, _, _, _)) = next_key else {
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
                    !c.is_virtual()
                        && !(c.col_type == ColType::Text && c.options.markdown)
                        && !matches!(
                            c.col_type,
                            ColType::Boolean
                                | ColType::SingleSelect
                                | ColType::MultiSelect
                                | ColType::Attachment
                                | ColType::Reference
                                | ColType::Formula
                                | ColType::CreatedAt
                                | ColType::UpdatedAt
                        )
                })
                .map(|c| (c.name.clone(), c.col_type, row.get(&c.name).clone()))
                .collect()
        };

        for (col_name, col_type, initial_val) in columns_and_vals {
            let initial_text = initial_val.display_string();
            let placeholder = match col_type {
                ColType::Date => "YYYY-MM-DD",
                ColType::Url => locale.url_placeholder(),
                ColType::MultiSelect => locale.pick("tag1, tag2", "标签1, 标签2"),
                ColType::Integer => locale.col_type_label(ColType::Integer),
                ColType::Number => locale.col_type_label(ColType::Number),
                _ => locale.empty_value(),
            };

            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value(initial_text.clone())
                    .placeholder(placeholder)
            });

            let date_picker_opt = if col_type == ColType::Date {
                let init_date = parse_iso_date(&initial_text);
                let picker = cx.new(|cx| DatePickerState::new(init_date, cx));
                self.date_pickers.insert(col_name.clone(), picker.clone());
                Some(picker)
            } else {
                None
            };

            let ws = self.host.workspace.clone();
            let table_state = self.host.table_state.clone();
            let col_for_cb = col_name.clone();
            let picker_for_sub = date_picker_opt.clone();
            let sub = cx.subscribe_in(&input, window, move |_this, state, event, window, cx| {
                if matches!(event, InputEvent::Change)
                    && let Some(picker) = &picker_for_sub
                {
                    let is_composing =
                        state.update(cx, |s, cx| s.marked_text_range(window, cx).is_some());
                    if !is_composing {
                        let raw = state.read(cx).value().to_string();
                        picker.update(cx, |p, cx| p.sync_from_text(&raw, cx));
                    }
                    return;
                }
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

            self.field_inputs
                .insert(col_name, CachedFieldInput { input, _sub: sub });
        }

        let select_cols: Vec<(String, bool)> = {
            let table = self.host.table_state.read(cx);
            table
                .delegate()
                .snapshot
                .schema
                .columns
                .iter()
                .filter(|c| {
                    !c.is_formula
                        && matches!(c.col_type, ColType::SingleSelect | ColType::MultiSelect)
                })
                .map(|c| (c.name.clone(), c.col_type == ColType::MultiSelect))
                .collect()
        };
        for (col_name, is_multi) in select_cols {
            let ph = locale.ph_search_or_create_option();
            let input = cx.new(|cx| InputState::new(window, cx).placeholder(ph));
            let ws = self.host.workspace.clone();
            let col_for_cb = col_name.clone();
            let sub = cx.subscribe_in(&input, window, move |this, state, event, window, cx| {
                match event {
                    InputEvent::Change => cx.notify(),
                    InputEvent::PressEnter { .. } => {
                        let is_composing =
                            state.update(cx, |s, cx| s.marked_text_range(window, cx).is_some());
                        if is_composing {
                            return;
                        }
                        let q = state.read(cx).value().trim().to_string();
                        if !q.is_empty() {
                            let _ = ws.update(cx, |ws, cx| {
                                ws.create_and_select_option(
                                    row_id,
                                    col_for_cb.clone(),
                                    q,
                                    is_multi,
                                    window,
                                    cx,
                                );
                            });
                            state.update(cx, |s, cx| s.set_value("", window, cx));
                            if !is_multi {
                                this.open_select_col = None;
                            }
                            cx.notify();
                        }
                    }
                    _ => {}
                }
            });
            self.select_search_inputs
                .insert(col_name, CachedFieldInput { input, _sub: sub });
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
        let locale = current_locale(cx);
        locale.panel_detail_title(self.host.selection.read(cx).active_row_id())
    }

    fn tab_name(&self, cx: &App) -> Option<SharedString> {
        Some(current_locale(cx).panel_detail_tab().into())
    }

    fn inner_padding(&self, _cx: &App) -> bool {
        false
    }
}

impl Render for DetailCardPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_inputs_if_needed(window, cx);
        #[cfg(target_family = "wasm")]
        {
            for cached in self
                .field_inputs
                .values()
                .chain(self.select_search_inputs.values())
            {
                if crate::web_platform::sync_ime_from_input_state(&cached.input, window, cx) {
                    break;
                }
            }
        }

        let theme = cx.theme().clone();
        let is_dark = theme.is_dark();
        let locale = current_locale(cx);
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
                        .child(locale.no_row_selected()),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground.opacity(0.75))
                        .child(locale.no_row_selected_hint()),
                )
                .into_any_element();
        };

        let snapshot_info = {
            let table = self.host.table_state.read(cx);
            let delegate = table.delegate();
            let snap = &delegate.snapshot;
            let Some(row) = snap.row(row_id).cloned() else {
                return div()
                    .size_full()
                    .p_4()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(locale.row_removed())
                    .into_any_element();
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
                snap.schema.name.clone(),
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
            table_name,
            tree_enabled,
            row_version,
            current_parent_id,
            parent_label,
            child_count,
            parent_candidates,
            cols_with_data,
        ) = snapshot_info;
        let (is_read_only, is_pg_connected) = self
            .host
            .workspace
            .upgrade()
            .map(|ws| {
                let ws_ref = ws.read(cx);
                (ws_ref.is_read_only(), ws_ref.is_pg_connected())
            })
            .unwrap_or((false, false));
        self.sync_history_if_needed(&table_name, row_id, row_version, is_pg_connected, window, cx);
        let ws_add_child = self.host.workspace.clone();
        let ws_del = self.host.workspace.clone();

        let mut fields_col = v_flex().w_full().gap_3();

        for (col, val, ref_choices) in cols_with_data {
            let col_name = col.name.clone();
            let is_formula = col.is_formula || col.col_type == ColType::Formula;
            let is_markdown_text = !is_formula && col.col_type == ColType::Text && col.options.markdown;
            let ws_expand_md = self.host.workspace.clone();
            let col_expand_md = col.name.clone();
            let label_row = h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    h_flex()
                        .min_w_0()
                        .flex_1()
                        .items_center()
                        .gap(px(6.0))
                        .child(Icon::new(col_type_icon(&col)).size(px(12.0)).text_color(
                            if is_formula {
                                theme::live_accent(is_dark)
                            } else {
                                theme.muted_foreground
                            },
                        ))
                        .child(
                            div()
                                .min_w_0()
                                .overflow_hidden()
                                .text_ellipsis()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(theme.muted_foreground)
                                .child(col.display_name.clone()),
                        ),
                )
                .child(if is_markdown_text {
                    Button::new(("detail-md-expand", col.id as usize))
                        .xsmall()
                        .ghost()
                        .icon(Icon::new(IconName::Maximize2).size(px(11.0)))
                        .label(locale.markdown_expand_btn())
                        .tooltip(locale.markdown_expand_tooltip())
                        .on_click(move |_, window, cx| {
                            let _ = ws_expand_md.update(cx, |ws, cx| {
                                ws.open_markdown_focus_modal(
                                    row_id,
                                    col_expand_md.clone(),
                                    window,
                                    cx,
                                );
                            });
                        })
                        .into_any_element()
                } else {
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(theme.muted_foreground.opacity(0.65))
                        .child(locale.col_type_label(if is_formula {
                            ColType::Formula
                        } else {
                            col.col_type
                        }))
                        .into_any_element()
                });

            let editor_el = if is_formula {
                match &val {
                    CellValue::Error(err) => {
                        let err_fg = theme::error_color(is_dark);
                        v_flex()
                            .w_full()
                            .p_2()
                            .gap_1()
                            .rounded(px(6.0))
                            .border_1()
                            .border_color(err_fg.opacity(0.35))
                            .bg(err_fg.opacity(0.08))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(err_fg)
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
                        let formatted = format_formula_display(&val, col.options.unit.as_deref());
                        v_flex()
                            .w_full()
                            .px_2()
                            .py(px(6.0))
                            .gap_1()
                            .rounded(px(6.0))
                            .bg(theme.muted)
                            .border_1()
                            .border_color(theme.border)
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(theme::live_accent(is_dark))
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
                                .on_click(
                                    move |next_checked, window, cx| {
                                        let _ = ws.update(cx, |ws, cx| {
                                            ws.commit_cell_value(
                                                row_id,
                                                col_name.clone(),
                                                CellValue::Boolean(*next_checked),
                                                window,
                                                cx,
                                            );
                                        });
                                    },
                                ),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.foreground)
                                    .child(if checked {
                                        locale.checkbox_checked()
                                    } else {
                                        locale.checkbox_unchecked()
                                    }),
                            )
                            .into_any_element()
                    }
                    ColType::SingleSelect | ColType::MultiSelect => {
                        let is_multi = col.col_type == ColType::MultiSelect;
                        let current_single = val.display_string();
                        let current_multi: Vec<String> = match &val {
                            CellValue::MultiSelect(v) => v.clone(),
                            _ => Vec::new(),
                        };
                        let is_open = self.open_select_col.as_deref() == Some(col.name.as_str());
                        let search_inp = self
                            .select_search_inputs
                            .get(&col.name)
                            .map(|c| c.input.clone());
                        let focus_h = search_inp.as_ref().map(|i| i.focus_handle(cx));

                        let trigger_inner: AnyElement = if is_multi {
                            if current_multi.is_empty() {
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(locale.ph_search_or_create_option())
                                    .into_any_element()
                            } else {
                                let mut row = h_flex().flex_wrap().gap_1();
                                for tag in &current_multi {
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
                                            .child(div().w(px(5.0)).h(px(5.0)).rounded_full().bg(dot))
                                            .child(tag.clone()),
                                    );
                                }
                                row.into_any_element()
                            }
                        } else if current_single.is_empty() {
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(locale.ph_search_or_create_option())
                                .into_any_element()
                        } else {
                            let opt = col.options.choices.iter().find(|c| c.value == current_single);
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
                                .child(div().w(px(6.0)).h(px(6.0)).rounded_full().bg(dot))
                                .child(current_single.clone())
                                .into_any_element()
                        };

                        match search_inp.filter(|_| !is_read_only) {
                            None => h_flex()
                                .w_full()
                                .min_h(px(28.0))
                                .px_2()
                                .py_1()
                                .rounded(px(6.0))
                                .border_1()
                                .border_color(theme.border)
                                .opacity(0.65)
                                .child(trigger_inner)
                                .into_any_element(),
                            Some(search_inp) => {
                            let col_for_open = col_name.clone();
                            let col_for_content = col_name.clone();
                            let choices = col.options.choices.clone();
                            let ws_content = self.host.workspace.clone();
                            let panel_weak = cx.entity().downgrade();
                            let panel_weak_content = panel_weak.clone();

                            Popover::new(("detail-sel-pop", col.id as usize))
                                .anchor(Anchor::TopLeft)
                                .w(px(260.0))
                                .open(is_open)
                                .when_some(focus_h, |p, h| p.track_focus(&h))
                                .on_open_change(move |open, _, cx| {
                                    let _ = panel_weak.update(cx, |panel, cx| {
                                        if *open {
                                            panel.open_select_col = Some(col_for_open.clone());
                                        } else if panel.open_select_col.as_deref()
                                            == Some(col_for_open.as_str())
                                        {
                                            panel.open_select_col = None;
                                        }
                                        cx.notify();
                                    });
                                })
                                .trigger(
                                    Button::new(("detail-sel-trigger", col.id as usize))
                                        .small()
                                        .outline()
                                        .w_full()
                                        .child(
                                            h_flex()
                                                .w_full()
                                                .items_center()
                                                .justify_between()
                                                .gap_2()
                                                .child(div().flex_1().min_w_0().child(trigger_inner))
                                                .child(
                                                    Icon::new(IconName::ChevronDown)
                                                        .size(px(12.0))
                                                        .text_color(theme.muted_foreground),
                                                ),
                                        ),
                                )
                                .content(move |_state, _window, cx| {
                                    let theme = cx.theme().clone();
                                    let locale = current_locale(cx);
                                    let query = search_inp.read(cx).value().trim().to_string();
                                    let q_lower = query.to_lowercase();
                                    let filtered: Vec<_> = choices
                                        .iter()
                                        .filter(|opt| {
                                            q_lower.is_empty()
                                                || opt.value.to_lowercase().contains(&q_lower)
                                        })
                                        .cloned()
                                        .collect();
                                    let exact_exists = !query.is_empty()
                                        && choices
                                            .iter()
                                            .any(|opt| opt.value.eq_ignore_ascii_case(&query));

                                    let mut list = v_flex().w_full().gap(px(2.0)).max_h(px(200.0));
                                    for (idx, opt) in filtered.iter().enumerate() {
                                        let is_sel = if is_multi {
                                            current_multi.iter().any(|v| v == &opt.value)
                                        } else {
                                            current_single == opt.value
                                        };
                                        let (dot, bg, fg) =
                                            theme::resolve_option_colors(Some(opt), is_dark);
                                        let val_str = opt.value.clone();
                                        let col_c = col_for_content.clone();
                                        let ws_p = ws_content.clone();
                                        let pw = panel_weak_content.clone();
                                        list = list.child(
                                            h_flex()
                                                .id(("detail-dd-opt", idx))
                                                .w_full()
                                                .px(px(6.0))
                                                .py(px(4.0))
                                                .rounded(px(5.0))
                                                .items_center()
                                                .justify_between()
                                                .cursor_pointer()
                                                .bg(if is_sel {
                                                    theme.secondary
                                                } else {
                                                    gpui_kit::transparent_black()
                                                })
                                                .hover(|s| s.bg(theme.secondary))
                                                .on_click(cx.listener(move |pop, _, window, cx| {
                                                    let _ = ws_p.update(cx, |ws, cx| {
                                                        if is_multi {
                                                            ws.toggle_multi_select_option(
                                                                row_id,
                                                                col_c.clone(),
                                                                val_str.clone(),
                                                                window,
                                                                cx,
                                                            );
                                                        } else {
                                                            ws.commit_cell_value(
                                                                row_id,
                                                                col_c.clone(),
                                                                CellValue::Text(val_str.clone()),
                                                                window,
                                                                cx,
                                                            );
                                                        }
                                                    });
                                                    if !is_multi {
                                                        let _ = pw.update(cx, |p, cx| {
                                                            p.open_select_col = None;
                                                            cx.notify();
                                                        });
                                                        pop.dismiss(window, cx);
                                                    }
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
                                                        .child(
                                                            div()
                                                                .w(px(6.0))
                                                                .h(px(6.0))
                                                                .rounded_full()
                                                                .bg(dot),
                                                        )
                                                        .child(opt.value.clone()),
                                                )
                                                .when(is_sel, |el| {
                                                    el.child(
                                                        Icon::new(IconName::Check)
                                                            .size(px(12.0))
                                                            .text_color(theme.primary),
                                                    )
                                                }),
                                        );
                                    }

                                    let create_row = if !query.is_empty() && !exact_exists {
                                        let q_c = query.clone();
                                        let col_c = col_for_content.clone();
                                        let ws_c = ws_content.clone();
                                        let pw = panel_weak_content.clone();
                                        let inp_c = search_inp.clone();
                                        Some(
                                            h_flex()
                                                .id("detail-dd-create")
                                                .w_full()
                                                .px(px(6.0))
                                                .py(px(5.0))
                                                .rounded(px(5.0))
                                                .items_center()
                                                .gap(px(6.0))
                                                .cursor_pointer()
                                                .bg(theme.primary.opacity(0.08))
                                                .hover(|s| s.bg(theme.primary.opacity(0.15)))
                                                .on_click(cx.listener(move |pop, _, window, cx| {
                                                    let _ = ws_c.update(cx, |ws, cx| {
                                                        ws.create_and_select_option(
                                                            row_id,
                                                            col_c.clone(),
                                                            q_c.clone(),
                                                            is_multi,
                                                            window,
                                                            cx,
                                                        );
                                                    });
                                                    inp_c.update(cx, |s, cx| {
                                                        s.set_value("", window, cx);
                                                    });
                                                    if !is_multi {
                                                        let _ = pw.update(cx, |p, cx| {
                                                            p.open_select_col = None;
                                                            cx.notify();
                                                        });
                                                        pop.dismiss(window, cx);
                                                    }
                                                }))
                                                .child(
                                                    Icon::new(IconName::Plus)
                                                        .size(px(12.0))
                                                        .text_color(theme.primary),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(theme.primary)
                                                        .child(locale.select_create_option(&query)),
                                                ),
                                        )
                                    } else {
                                        None
                                    };

                                    let ws_clr = ws_content.clone();
                                    let col_clr = col_for_content.clone();
                                    let pw_clr = panel_weak_content.clone();

                                    v_flex()
                                        .w_full()
                                        .gap(px(6.0))
                                        .child(Input::new(&search_inp).xsmall())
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
                                                    Button::new("detail-dd-clear")
                                                        .xsmall()
                                                        .ghost()
                                                        .label(locale.btn_clear())
                                                        .on_click(cx.listener(
                                                            move |pop, _, window, cx| {
                                                                let _ = ws_clr.update(cx, |ws, cx| {
                                                                    ws.commit_cell_value(
                                                                        row_id,
                                                                        col_clr.clone(),
                                                                        CellValue::Null,
                                                                        window,
                                                                        cx,
                                                                    );
                                                                });
                                                                let _ = pw_clr.update(cx, |p, cx| {
                                                                    p.open_select_col = None;
                                                                    cx.notify();
                                                                });
                                                                pop.dismiss(window, cx);
                                                            },
                                                        )),
                                                )
                                                .when(is_multi, |el| {
                                                    let pw_done = panel_weak_content.clone();
                                                    el.child(
                                                        Button::new("detail-dd-done")
                                                            .xsmall()
                                                            .primary()
                                                            .label(locale.btn_done())
                                                            .on_click(cx.listener(
                                                                move |pop, _, window, cx| {
                                                                    let _ = pw_done.update(
                                                                        cx,
                                                                        |p, cx| {
                                                                            p.open_select_col =
                                                                                None;
                                                                            cx.notify();
                                                                        },
                                                                    );
                                                                    pop.dismiss(window, cx);
                                                                },
                                                            )),
                                                    )
                                                }),
                                        )
                                        .into_any_element()
                                })
                                .into_any_element()
                            }
                        }
                    }
                    ColType::Reference => {
                        let current_id = val.as_row_id();
                        let mut pills = h_flex().flex_wrap().gap_1();
                        if ref_choices.is_empty() {
                            pills = pills.child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(locale.no_target_rows()),
                            );
                        } else {
                            for (idx, (target_id, label)) in ref_choices.into_iter().enumerate() {
                                let is_curr = current_id == Some(target_id);
                                let ws = self.host.workspace.clone();
                                let col_c = col_name.clone();
                                pills = pills.child(
                                    h_flex()
                                        .id(("detail-ref", (col.id as usize) * 41 + idx))
                                        .items_center()
                                        .gap(px(4.0))
                                        .px_2()
                                        .py(px(2.0))
                                        .rounded(px(4.0))
                                        .border_1()
                                        .border_color(if is_curr {
                                            theme.ring
                                        } else {
                                            theme.border
                                        })
                                        .bg(theme.secondary)
                                        .text_color(theme.foreground)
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
                                        .child(
                                            Icon::new(IconName::ArrowUpRight)
                                                .size(px(11.0))
                                                .text_color(theme.muted_foreground),
                                        )
                                        .child(label),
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
                                    .child(locale.btn_clear()),
                            );
                        }
                        pills.into_any_element()
                    }
                    ColType::Date => {
                        if let (Some(cached), Some(picker)) = (
                            self.field_inputs.get(&col.name),
                            self.date_pickers.get(&col.name),
                        ) {
                            let is_open = !is_read_only
                                && self.open_date_col.as_deref() == Some(col.name.as_str());
                            let ws_select = self.host.workspace.clone();
                            let ws_clear = self.host.workspace.clone();
                            let input_select = cached.input.clone();
                            let input_clear = cached.input.clone();
                            let input_open = cached.input.clone();
                            let picker_open = picker.clone();
                            let col_select = col.name.clone();
                            let col_clear = col.name.clone();
                            let col_open = col.name.clone();
                            let panel_weak_sel = cx.entity().downgrade();
                            let panel_weak_clr = panel_weak_sel.clone();
                            let panel_weak_open = panel_weak_sel.clone();

                            let callbacks = DatePickerCallbacks {
                                on_select: Rc::new(move |date, window, cx| {
                                    let formatted = format_iso_date(date);
                                    input_select.update(cx, |inp, cx| {
                                        inp.set_value(&formatted, window, cx);
                                    });
                                    let _ = ws_select.update(cx, |ws, cx| {
                                        ws.commit_cell_value(
                                            row_id,
                                            col_select.clone(),
                                            CellValue::Date(date),
                                            window,
                                            cx,
                                        );
                                    });
                                    let _ = panel_weak_sel.update(cx, |panel, cx| {
                                        panel.open_date_col = None;
                                        cx.notify();
                                    });
                                }),
                                on_clear: Rc::new(move |window, cx| {
                                    input_clear.update(cx, |inp, cx| {
                                        inp.set_value("", window, cx);
                                    });
                                    let _ = ws_clear.update(cx, |ws, cx| {
                                        ws.commit_cell_value(
                                            row_id,
                                            col_clear.clone(),
                                            CellValue::Null,
                                            window,
                                            cx,
                                        );
                                    });
                                    let _ = panel_weak_clr.update(cx, |panel, cx| {
                                        panel.open_date_col = None;
                                        cx.notify();
                                    });
                                }),
                                on_open_change: Rc::new(move |open, _, cx| {
                                    if open {
                                        let raw = input_open.read(cx).value().to_string();
                                        picker_open.update(cx, |p, cx| p.reset_to_text(&raw, cx));
                                    }
                                    let _ = panel_weak_open.update(cx, |panel, cx| {
                                        if open {
                                            panel.open_date_col = Some(col_open.clone());
                                            panel.open_select_col = None;
                                        } else if panel.open_date_col.as_deref()
                                            == Some(col_open.as_str())
                                        {
                                            panel.open_date_col = None;
                                        }
                                        cx.notify();
                                    });
                                }),
                            };

                            h_flex()
                                .w_full()
                                .items_center()
                                .gap_1()
                                .child(
                                    div().flex_1().min_w_0().child(
                                        Input::new(&cached.input)
                                            .small()
                                            .w_full()
                                            .disabled(is_read_only),
                                    ),
                                )
                                .child(render_date_picker_popover(
                                    ("detail-date-pop", col.id as usize),
                                    ("detail-date-trigger", col.id as usize),
                                    picker.clone(),
                                    is_open,
                                    is_read_only,
                                    Anchor::TopRight,
                                    None,
                                    callbacks,
                                    cx,
                                ))
                                .into_any_element()
                        } else {
                            div()
                                .text_sm()
                                .text_color(theme.foreground)
                                .child(val.display_string())
                                .into_any_element()
                        }
                    }
                    ColType::CreatedAt | ColType::UpdatedAt => {
                        let formatted = match &val {
                            CellValue::Timestamp(dt) => format_timestamp_local_full(dt),
                            _ => "—".to_string(),
                        };
                        div()
                            .w_full()
                            .px_2()
                            .py(px(6.0))
                            .rounded(px(6.0))
                            .bg(theme.muted)
                            .border_1()
                            .border_color(theme.border)
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(formatted)
                            .into_any_element()
                    }
                    ColType::Attachment => {
                        let items = val.as_attachments().to_vec();
                        let (storage_configured, can_upload, thumb_paths) = self
                            .host
                            .workspace
                            .upgrade()
                            .map(|ws| {
                                let ws_ref = ws.read(cx);
                                let paths: Vec<Option<std::path::PathBuf>> = items
                                    .iter()
                                    .map(|it| {
                                        if it.is_previewable_image() {
                                            ws_ref.cached_thumbnail_path(&it.sha256)
                                        } else {
                                            None
                                        }
                                    })
                                    .collect();
                                (
                                    ws_ref.is_storage_configured(),
                                    ws_ref.can_upload_attachments(),
                                    paths,
                                )
                            })
                            .unwrap_or_else(|| (false, false, vec![None; items.len()]));

                        // Schedule non-blocking background thumbnail hydration for uncached previewable images.
                        if storage_configured {
                            let missing_items: Vec<teabloom_core::AttachmentItem> = items
                                .iter()
                                .zip(thumb_paths.iter())
                                .filter(|(it, path)| it.is_previewable_image() && path.is_none())
                                .map(|(it, _)| it.clone())
                                .collect();
                            if !missing_items.is_empty() {
                                let ws_bg = self.host.workspace.clone();
                                window.defer(cx, move |window, cx| {
                                    let _ = ws_bg.update(cx, |ws, cx| {
                                        for item in &missing_items {
                                            ws.ensure_thumbnail_cached(item, window, cx);
                                        }
                                    });
                                });
                            }
                        }

                        let ws_upload = self.host.workspace.clone();
                        let ws_settings = self.host.workspace.clone();
                        let col_for_upload = col.name.clone();
                        let upload_allowed = !is_read_only && can_upload;

                        let mut container = v_flex().w_full().gap(px(6.0));

                        if items.is_empty() {
                            container = container.child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(locale.attachment_empty()),
                            );
                        } else {
                            for (idx, (item, cached_path)) in
                                items.iter().zip(thumb_paths).enumerate()
                            {
                                let ws_preview = self.host.workspace.clone();
                                let ws_dl = self.host.workspace.clone();
                                let ws_rm = self.host.workspace.clone();
                                let item_preview = item.clone();
                                let item_dl = item.clone();
                                let att_id_rm = item.id.clone();
                                let col_rm = col.name.clone();
                                let is_previewable = item.is_previewable_image();
                                let is_svg = item
                                    .content_type
                                    .to_ascii_lowercase()
                                    .starts_with("image/svg");
                                let format_size = |bytes: u64| -> String {
                                    if bytes >= 1024 * 1024 {
                                        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
                                    } else if bytes >= 1024 {
                                        format!("{:.1} KB", bytes as f64 / 1024.0)
                                    } else {
                                        format!("{bytes} B")
                                    }
                                };
                                let meta_text = match (item.width, item.height) {
                                    (Some(w), Some(h)) => format!(
                                        "{}×{} · {}",
                                        w,
                                        h,
                                        format_size(item.size_bytes)
                                    ),
                                    _ => format_size(item.size_bytes),
                                };

                                let thumb: AnyElement = if let Some(path) = cached_path {
                                    gpui_kit::img(path)
                                        .w(px(32.0))
                                        .h(px(32.0))
                                        .flex_shrink_0()
                                        .rounded(px(4.0))
                                        .object_fit(gpui_kit::ObjectFit::Cover)
                                        .into_any_element()
                                } else {
                                    div()
                                        .w(px(32.0))
                                        .h(px(32.0))
                                        .flex_shrink_0()
                                        .rounded(px(4.0))
                                        .bg(theme.secondary)
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .child(
                                            Icon::new(if is_previewable {
                                                IconName::Image
                                            } else {
                                                IconName::Paperclip
                                            })
                                            .size(px(14.0))
                                            .text_color(theme.muted_foreground),
                                        )
                                        .into_any_element()
                                };

                                container = container.child(
                                    h_flex()
                                        .w_full()
                                        .px(px(8.0))
                                        .py(px(6.0))
                                        .rounded(px(6.0))
                                        .border_1()
                                        .border_color(theme.border)
                                        .bg(theme.secondary.opacity(0.28))
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(thumb)
                                        .child(
                                            v_flex()
                                                .flex_1()
                                                .min_w_0()
                                                .gap(px(1.0))
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                        .text_color(theme.foreground)
                                                        .truncate()
                                                        .child(item.filename.clone()),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(10.0))
                                                        .text_color(theme.muted_foreground)
                                                        .truncate()
                                                        .child(meta_text),
                                                ),
                                        )
                                        .when(is_previewable && storage_configured, |el| {
                                            el.child(
                                                Button::new((
                                                    "detail-att-preview",
                                                    (col.id as usize) * 64 + idx,
                                                ))
                                                .ghost()
                                                .xsmall()
                                                .icon(
                                                    Icon::new(IconName::Eye)
                                                        .size(px(12.0))
                                                        .text_color(theme.primary),
                                                )
                                                .tooltip(locale.attachment_preview_btn())
                                                .on_click(move |_, window, cx| {
                                                    let _ = ws_preview.update(cx, |ws, cx| {
                                                        ws.open_attachment_preview(
                                                            item_preview.clone(),
                                                            window,
                                                            cx,
                                                        );
                                                    });
                                                }),
                                            )
                                        })
                                        .when(is_svg, |el| {
                                            el.child(
                                                div()
                                                    .text_size(px(10.0))
                                                    .text_color(theme.muted_foreground)
                                                    .child("SVG"),
                                            )
                                        })
                                        .when(storage_configured, |el| {
                                            el.child(
                                                Button::new((
                                                    "detail-att-download",
                                                    (col.id as usize) * 64 + idx,
                                                ))
                                                .ghost()
                                                .xsmall()
                                                .icon(
                                                    Icon::new(IconName::Download)
                                                        .size(px(12.0))
                                                        .text_color(theme.muted_foreground),
                                                )
                                                .tooltip(if is_svg {
                                                    locale.attachment_svg_no_inline_hint()
                                                } else {
                                                    locale.attachment_download_btn()
                                                })
                                                .on_click(move |_, window, cx| {
                                                    let _ = ws_dl.update(cx, |ws, cx| {
                                                        ws.download_attachment_to_disk(
                                                            item_dl.clone(),
                                                            window,
                                                            cx,
                                                        );
                                                    });
                                                }),
                                            )
                                        })
                                        .when(!is_read_only, |el| {
                                            el.child(
                                                Button::new((
                                                    "detail-att-remove",
                                                    (col.id as usize) * 64 + idx,
                                                ))
                                                .ghost()
                                                .xsmall()
                                                .icon(
                                                    Icon::new(IconName::Trash)
                                                        .size(px(12.0))
                                                        .text_color(theme.muted_foreground),
                                                )
                                                .tooltip(locale.attachment_remove_btn())
                                                .on_click(move |_, window, cx| {
                                                    let _ = ws_rm.update(cx, |ws, cx| {
                                                        ws.remove_attachment_reference(
                                                            row_id,
                                                            col_rm.clone(),
                                                            att_id_rm.clone(),
                                                            window,
                                                            cx,
                                                        );
                                                    });
                                                }),
                                            )
                                        }),
                                );
                            }
                        }

                        container = container.child(
                            h_flex()
                                .items_center()
                                .gap(px(6.0))
                                .pt(px(2.0))
                                .child(
                                    Button::new(("detail-att-upload", col.id as usize))
                                        .outline()
                                        .xsmall()
                                        .disabled(!upload_allowed)
                                        .icon(Icon::new(IconName::Upload).size(px(12.0)))
                                        .label(locale.attachment_upload_btn())
                                        .on_click(move |_, window, cx| {
                                            let _ = ws_upload.update(cx, |ws, cx| {
                                                ws.pick_and_upload_attachments(
                                                    row_id,
                                                    col_for_upload.clone(),
                                                    window,
                                                    cx,
                                                );
                                            });
                                        }),
                                )
                                .when(!storage_configured, |el| {
                                    el.child(
                                        Button::new(("detail-att-config-s3", col.id as usize))
                                            .ghost()
                                            .xsmall()
                                            .label(locale.attachment_open_settings_btn())
                                            .on_click(move |_, window, cx| {
                                                let _ = ws_settings.update(cx, |ws, cx| {
                                                    ws.open_storage_settings(window, cx);
                                                });
                                            }),
                                    )
                                }),
                        );

                        if !upload_allowed {
                            let hint = if !storage_configured {
                                locale.attachment_unconfigured_hint()
                            } else {
                                locale.attachment_demo_or_readonly_hint()
                            };
                            container = container.child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(theme.muted_foreground)
                                    .child(hint),
                            );
                        }

                        container.into_any_element()
                    }
                    ColType::Url => {
                        let safe_url = match &val {
                            CellValue::Text(s) if teabloom_core::is_safe_url(s.trim()) => {
                                Some(s.trim().to_string())
                            }
                            _ => None,
                        };
                        let input_el: AnyElement = if let Some(cached) = self.field_inputs.get(&col.name) {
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
                        };
                        let ws_copy = self.host.workspace.clone();
                        h_flex()
                            .w_full()
                            .items_center()
                            .gap_1()
                            .child(div().flex_1().min_w_0().child(input_el))
                            .when_some(safe_url, |el, url_str| {
                                let open_u = url_str.clone();
                                let copy_u = url_str.clone();
                                el.child(
                                    Button::new(("detail-url-open", col.id as usize))
                                        .ghost()
                                        .xsmall()
                                        .icon(
                                            Icon::new(IconName::ExternalLink)
                                                .size(px(12.0))
                                                .text_color(theme.primary),
                                        )
                                        .tooltip(locale.ctx_open_link())
                                        .on_click(move |_, _, cx| {
                                            if teabloom_core::is_safe_url(&open_u) {
                                                cx.open_url(&open_u);
                                            }
                                        }),
                                )
                                .child(
                                    Button::new(("detail-url-copy", col.id as usize))
                                        .ghost()
                                        .xsmall()
                                        .icon(
                                            Icon::new(IconName::Copy)
                                                .size(px(12.0))
                                                .text_color(theme.muted_foreground),
                                        )
                                        .tooltip(locale.ctx_copy_link())
                                        .on_click(move |_, _, cx| {
                                            let _ = ws_copy.update(cx, |ws, cx| {
                                                ws.copy_text_to_clipboard(copy_u.clone(), cx);
                                            });
                                        }),
                                )
                            })
                            .into_any_element()
                    }
                    ColType::Text if col.options.markdown => {
                        if let Some(cached) = self.markdown_editors.get(&col.name) {
                            div()
                                .id(("detail-md-box", col.id as usize))
                                .w_full()
                                .min_h(px(108.0))
                                .max_h(px(320.0))
                                .overflow_y_scroll()
                                .rounded(px(6.0))
                                .border_1()
                                .border_color(theme.border)
                                .bg(if is_read_only {
                                    theme.sidebar.opacity(0.45)
                                } else {
                                    theme.background
                                })
                                .px_2()
                                .py(px(6.0))
                                .child(cached.editor.clone())
                                .into_any_element()
                        } else {
                            div()
                                .text_sm()
                                .text_color(theme.foreground)
                                .child(val.display_string())
                                .into_any_element()
                        }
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

            fields_col =
                fields_col.child(v_flex().w_full().gap_1().child(label_row).child(editor_el));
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
                                            .child(locale.status_row_selected(row_id)),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(format!("v{row_version}")),
                                    )
                                    .when(is_read_only, |el| {
                                        let warn = theme::warning_color(is_dark);
                                        el.child(
                                            div()
                                                .px(px(6.0))
                                                .py(px(1.0))
                                                .rounded(px(4.0))
                                                .bg(warn.opacity(0.12))
                                                .text_xs()
                                                .text_color(warn)
                                                .child(locale.read_only_badge()),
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
                                                .ghost()
                                                .icon(IconName::CornerDownRight)
                                                .label(locale.btn_add_child())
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
                                            .ghost()
                                            .icon(IconName::Trash)
                                            .tooltip(locale.btn_delete())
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
                                        .flex_1()
                                        .min_w_0()
                                        .gap_3()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .overflow_hidden()
                                        .child(
                                            div()
                                                .overflow_hidden()
                                                .whitespace_nowrap()
                                                .text_ellipsis()
                                                .child(
                                                    locale.detail_parent_label(
                                                        parent_label.as_deref(),
                                                    ),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .child(locale.detail_children_label(child_count)),
                                        ),
                                )
                                .child(
                                    Button::new("detail-toggle-parent-picker")
                                        .xsmall()
                                        .ghost()
                                        .disabled(is_read_only)
                                        .label(if picker_open {
                                            locale.btn_close()
                                        } else {
                                            locale.move_parent()
                                        })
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
                                        .icon(IconName::ArrowUp)
                                        .tooltip(locale.pick("Move up (Opt+Up)", "上移 (Opt+↑)"))
                                        .disabled(is_read_only)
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
                                        .icon(IconName::ArrowDown)
                                        .tooltip(
                                            locale.pick("Move down (Opt+Down)", "下移 (Opt+↓)"),
                                        )
                                        .disabled(is_read_only)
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
                                        .icon(IconName::ListIndentIncrease)
                                        .tooltip(locale.pick("Indent (Cmd+])", "增加缩进 (Cmd+])"))
                                        .disabled(is_read_only)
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
                                        .icon(IconName::ListIndentDecrease)
                                        .tooltip(locale.pick("Outdent (Cmd+[)", "减少缩进 (Cmd+[)"))
                                        .disabled(is_read_only)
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
                                .bg(theme.muted)
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(theme.muted_foreground)
                                        .child(locale.select_new_parent()),
                                )
                                .child(
                                    div()
                                        .id("detail-parent-opt-root")
                                        .px_2()
                                        .py(px(4.0))
                                        .rounded(px(4.0))
                                        .text_xs()
                                        .cursor_pointer()
                                        .bg(if current_parent_id.is_none() {
                                            theme.primary.opacity(0.14)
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
                                        .child(locale.root_top_level()),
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
                                                ws.reparent_row(row_id, Some(cand_id), window, cx);
                                            });
                                            cx.notify();
                                        }))
                                        .child(format!("{indent_prefix}#{cand_id} {cand_label}")),
                                );
                            }
                            col_el.child(list)
                        })
                    })
                    .child({
                        let is_fields = self.active_tab == DetailTab::Fields;
                        let is_history = self.active_tab == DetailTab::History;
                        let tbl_refresh = table_name.clone();
                        let tbl_switch = table_name.clone();

                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_1()
                                    .p(px(2.0))
                                    .rounded(px(6.0))
                                    .bg(theme.sidebar)
                                    .child(
                                        div()
                                            .id("detail-tab-fields")
                                            .px(px(10.0))
                                            .py(px(3.0))
                                            .rounded(px(4.0))
                                            .text_xs()
                                            .cursor_pointer()
                                            .when(is_fields, |el| {
                                                el.bg(theme.background)
                                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                    .text_color(theme.foreground)
                                            })
                                            .when(!is_fields, |el| {
                                                el.text_color(theme.muted_foreground)
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if this.active_tab != DetailTab::Fields {
                                                    this.active_tab = DetailTab::Fields;
                                                    cx.notify();
                                                }
                                            }))
                                            .child(locale.detail_tab_fields()),
                                    )
                                    .child(
                                        div()
                                            .id("detail-tab-history")
                                            .px(px(10.0))
                                            .py(px(3.0))
                                            .rounded(px(4.0))
                                            .text_xs()
                                            .cursor_pointer()
                                            .when(is_history, |el| {
                                                el.bg(theme.background)
                                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                    .text_color(theme.foreground)
                                            })
                                            .when(!is_history, |el| {
                                                el.text_color(theme.muted_foreground)
                                            })
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                if this.active_tab != DetailTab::History {
                                                    this.flush_dirty_markdown_editors(window, cx);
                                                    this.active_tab = DetailTab::History;
                                                    this.sync_history_if_needed(
                                                        &tbl_switch,
                                                        row_id,
                                                        row_version,
                                                        is_pg_connected,
                                                        window,
                                                        cx,
                                                    );
                                                    cx.notify();
                                                }
                                            }))
                                            .child(locale.detail_tab_history()),
                                    ),
                            )
                            .when(is_history, |el| {
                                el.child(
                                    Button::new("detail-history-refresh")
                                        .xsmall()
                                        .ghost()
                                        .icon(IconName::RefreshCw)
                                        .disabled(self.history_loading)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.reload_history(
                                                tbl_refresh.clone(),
                                                row_id,
                                                row_version,
                                                is_pg_connected,
                                                window,
                                                cx,
                                            );
                                            cx.notify();
                                        })),
                                )
                            })
                    }),
            )
            .child(if self.active_tab == DetailTab::History {
                self.render_history_view(table_name, row_id, is_read_only, locale, cx)
            } else {
                fields_col.into_any_element()
            })
            .into_any_element()
    }
}

fn format_audit_json_val(val: Option<&serde_json::Value>) -> String {
    match val {
        None | Some(serde_json::Value::Null) => "∅".to_string(),
        Some(serde_json::Value::Bool(b)) => {
            if *b {
                "true".to_string()
            } else {
                "false".to_string()
            }
        }
        Some(serde_json::Value::Number(n)) => n.to_string(),
        Some(serde_json::Value::String(s)) => {
            if s.chars().count() > 48 {
                let prefix: String = s.chars().take(48).collect();
                format!("{prefix}…")
            } else {
                s.clone()
            }
        }
        Some(serde_json::Value::Array(arr)) => {
            let items: Vec<String> = arr
                .iter()
                .map(|v| match v {
                    serde_json::Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .collect();
            let joined = items.join(", ");
            if joined.chars().count() > 48 {
                let prefix: String = joined.chars().take(48).collect();
                format!("[{prefix}…]")
            } else {
                format!("[{joined}]")
            }
        }
        Some(other) => {
            let raw = other.to_string();
            if raw.chars().count() > 48 {
                let prefix: String = raw.chars().take(48).collect();
                format!("{prefix}…")
            } else {
                raw
            }
        }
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
