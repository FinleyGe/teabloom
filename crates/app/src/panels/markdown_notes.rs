use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    dock::{BasePanel, BasePanelView, Panel, PanelEvent, panel_handle},
    h_flex,
    input::{InputEvent, Textarea, TextareaState},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, EntityInputHandler as _, EventEmitter, FocusHandle,
    Focusable, InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px,
};
use teabloom_core::{
    MAX_MARKDOWN_NOTE_BYTES, MarkdownBlock, MarkdownInline, NotesScope, parse_markdown,
    truncate_markdown_bytes,
};

use crate::i18n::{Locale, current_locale};
use crate::theme;
use crate::widgets::{WidgetFactory, WidgetHostContext};
use crate::workspace::WidgetsSaveStatus;

use super::PANEL_MARKDOWN_NOTES;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NotesMode {
    Preview,
    Edit,
}

pub struct MarkdownNotesPanel {
    host: WidgetHostContext,
    focus_handle: FocusHandle,
    scope: NotesScope,
    scope_initialized: bool,
    mode: NotesMode,
    editor: Entity<TextareaState>,
    synced_key: Option<(NotesScope, String)>,
    synced_text: String,
    suppress_editor_sync: bool,
    hit_size_limit: bool,
    cached_locale: Locale,
    _subscriptions: Vec<Subscription>,
}

impl MarkdownNotesPanel {
    pub fn new(host: WidgetHostContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let locale = current_locale(cx);
        // Never call `ws.read(cx)` / `ws.update(cx)` here: panels can be constructed
        // synchronously inside an active `&mut WorkspaceView` update (e.g. `toggle_right_panel`
        // or `DockArea::load`), where reading `WorkspaceView` panics with a reentrant borrow.
        // `last_scope` is lazily synchronized on first render in `sync_from_workspace_if_needed`.

        let editor = cx.new(|cx| {
            TextareaState::new(window, cx)
                .soft_wrap(true)
                .rows(14)
                .placeholder(locale.notes_placeholder_workspace())
        });

        let mut subscriptions = Vec::new();
        subscriptions.push(cx.observe(&host.table_state, |_, _, cx| {
            cx.notify();
        }));
        if let Some(ws) = host.workspace.upgrade() {
            subscriptions.push(cx.observe(&ws, |_, _, cx| {
                cx.notify();
            }));
        }
        subscriptions.push(cx.subscribe_in(
            &editor,
            window,
            |this, state, event, window, cx| {
                if !matches!(event, InputEvent::Change) || this.suppress_editor_sync {
                    return;
                }
                // CJK IME composition guard: wait until composition commits before persisting.
                let is_composing =
                    state.update(cx, |s, cx| s.marked_text_range(window, cx).is_some());
                if is_composing {
                    return;
                }
                let raw = state.read(cx).value().to_string();
                let (clamped, truncated) = truncate_markdown_bytes(&raw, MAX_MARKDOWN_NOTE_BYTES);
                this.hit_size_limit = truncated;
                let final_text = if truncated {
                    let s = clamped.to_string();
                    this.suppress_editor_sync = true;
                    state.update(cx, |st, cx| st.set_value(s.clone(), window, cx));
                    this.suppress_editor_sync = false;
                    s
                } else {
                    raw
                };
                this.synced_text = final_text.clone();
                let scope = this.scope;
                let table = this.active_table_name(cx);
                if let Some(ws) = this.host.workspace.upgrade() {
                    ws.update(cx, |ws, cx| {
                        if !ws.is_read_only() {
                            ws.update_notes_config(
                                |notes| {
                                    notes.last_scope = scope;
                                    match scope {
                                        NotesScope::Workspace => {
                                            notes.workspace_note = final_text;
                                        }
                                        NotesScope::Table => {
                                            if !table.is_empty() {
                                                if final_text.is_empty() {
                                                    notes.table_notes.remove(&table);
                                                } else {
                                                    notes.table_notes.insert(table, final_text);
                                                }
                                            }
                                        }
                                    }
                                },
                                window,
                                cx,
                            );
                        }
                    });
                }
                cx.notify();
            },
        ));

        Self {
            host,
            focus_handle: cx.focus_handle(),
            scope: NotesScope::Table,
            scope_initialized: false,
            mode: NotesMode::Preview,
            editor,
            synced_key: None,
            synced_text: String::new(),
            suppress_editor_sync: false,
            hit_size_limit: false,
            cached_locale: locale,
            _subscriptions: subscriptions,
        }
    }

    fn active_table_name(&self, cx: &App) -> String {
        self.host
            .table_state
            .read(cx)
            .delegate()
            .snapshot
            .schema
            .name
            .clone()
    }

    fn sync_from_workspace_if_needed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let locale = current_locale(cx);
        let table = self.active_table_name(cx);
        let (stored_text, is_read_only) = self
            .host
            .workspace
            .upgrade()
            .map(|ws| {
                let ws_ref = ws.read(cx);
                if !self.scope_initialized {
                    self.scope = ws_ref.widgets_config().notes.last_scope;
                    self.scope_initialized = true;
                }
                (
                    ws_ref
                        .widgets_config()
                        .note_for(self.scope, &table)
                        .to_string(),
                    ws_ref.is_read_only(),
                )
            })
            .unwrap_or_default();
        let key = (self.scope, table.clone());

        let key_changed = self.synced_key.as_ref() != Some(&key);
        let external_updated = !key_changed
            && stored_text != self.synced_text
            && !self.editor.focus_handle(cx).is_focused(window);

        if key_changed || external_updated {
            self.synced_key = Some(key);
            self.synced_text = stored_text.clone();
            self.hit_size_limit = stored_text.len() >= MAX_MARKDOWN_NOTE_BYTES;
            self.suppress_editor_sync = true;
            self.editor.update(cx, |s, cx| {
                s.set_value(stored_text.clone(), window, cx);
            });
            self.suppress_editor_sync = false;

            if key_changed {
                // Default mode: non-empty -> Preview, empty -> Edit (unless read-only).
                self.mode = if stored_text.trim().is_empty() && !is_read_only {
                    NotesMode::Edit
                } else {
                    NotesMode::Preview
                };
            }
        }

        if key_changed || self.cached_locale != locale {
            self.cached_locale = locale;
            let placeholder = match self.scope {
                NotesScope::Workspace => locale.notes_placeholder_workspace().to_string(),
                NotesScope::Table => locale.notes_placeholder_table(&table),
            };
            self.editor.update(cx, |s, cx| {
                s.set_placeholder(placeholder, window, cx);
            });
        }
    }

    #[cfg(test)]
    pub(crate) fn scope(&self) -> NotesScope {
        self.scope
    }

    #[cfg(test)]
    pub(crate) fn set_scope_for_test(
        &mut self,
        scope: NotesScope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_scope(scope, window, cx);
    }

    #[cfg(test)]
    pub(crate) fn editor_for_test(&self) -> Entity<TextareaState> {
        self.editor.clone()
    }

    #[cfg(test)]
    pub(crate) fn set_preview_mode_for_test(&mut self, preview: bool, cx: &mut Context<Self>) {
        self.mode = if preview {
            NotesMode::Preview
        } else {
            NotesMode::Edit
        };
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn is_preview_for_test(&self) -> bool {
        self.mode == NotesMode::Preview
    }

    #[cfg(test)]
    pub(crate) fn synced_text_for_test(&self) -> &str {
        &self.synced_text
    }

    fn set_scope(&mut self, scope: NotesScope, window: &mut Window, cx: &mut Context<Self>) {
        self.scope_initialized = true;
        if self.scope == scope {
            return;
        }
        self.scope = scope;
        if let Some(ws) = self.host.workspace.upgrade() {
            ws.update(cx, |ws, cx| {
                if !ws.is_read_only() {
                    ws.update_notes_config(
                        |notes| {
                            notes.last_scope = scope;
                        },
                        window,
                        cx,
                    );
                }
            });
        }
        self.sync_from_workspace_if_needed(window, cx);
        cx.notify();
    }
}

impl EventEmitter<PanelEvent> for MarkdownNotesPanel {}

impl Focusable for MarkdownNotesPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for MarkdownNotesPanel {
    fn panel_name(&self) -> &'static str {
        PANEL_MARKDOWN_NOTES
    }
}

impl Panel for MarkdownNotesPanel {
    fn title(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        current_locale(cx).panel_notes_title()
    }

    fn tab_name(&self, cx: &App) -> Option<SharedString> {
        Some(current_locale(cx).panel_notes_title().into())
    }

    fn inner_padding(&self, _cx: &App) -> bool {
        false
    }
}

impl Render for MarkdownNotesPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_from_workspace_if_needed(window, cx);

        let theme = cx.theme().clone();
        let is_dark = theme.is_dark();
        let locale = current_locale(cx);

        let (is_read_only, save_status) = self
            .host
            .workspace
            .upgrade()
            .map(|ws| {
                let r = ws.read(cx);
                (r.is_read_only(), r.widgets_save_status())
            })
            .unwrap_or((false, WidgetsSaveStatus::Idle));

        let byte_len = self.synced_text.len();
        let status_label = if is_read_only {
            Some((locale.notes_status_read_only(), theme::warning_color(is_dark)))
        } else {
            match save_status {
                WidgetsSaveStatus::Saving => Some((locale.notes_status_saving(), theme.muted_foreground)),
                WidgetsSaveStatus::Saved => Some((locale.notes_status_saved(), theme::live_accent(is_dark))),
                WidgetsSaveStatus::ReadOnly => Some((locale.notes_status_read_only(), theme::warning_color(is_dark))),
                WidgetsSaveStatus::Idle => None,
            }
        };

        let is_table_scope = self.scope == NotesScope::Table;
        let is_preview = self.mode == NotesMode::Preview;
        let blocks = if is_preview {
            parse_markdown(&self.synced_text)
        } else {
            Vec::new()
        };

        v_flex()
            .id("markdown-notes-panel-root")
            .size_full()
            .bg(theme.background)
            .overflow_hidden()
            // Top bar: Scope + Mode + Status
            .child(
                v_flex()
                    .w_full()
                    .px_3()
                    .py_2()
                    .gap_2()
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
                                    .gap(px(2.0))
                                    .p(px(2.0))
                                    .rounded(px(6.0))
                                    .bg(theme.muted)
                                    .child(
                                        Button::new("notes-scope-table")
                                            .xsmall()
                                            .compact()
                                            .ghost()
                                            .selected(is_table_scope)
                                            .toggled(is_table_scope)
                                            .label(locale.notes_scope_table())
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.set_scope(NotesScope::Table, window, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("notes-scope-workspace")
                                            .xsmall()
                                            .compact()
                                            .ghost()
                                            .selected(!is_table_scope)
                                            .toggled(!is_table_scope)
                                            .label(locale.notes_scope_workspace())
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.set_scope(NotesScope::Workspace, window, cx);
                                            })),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap(px(2.0))
                                    .p(px(2.0))
                                    .rounded(px(6.0))
                                    .bg(theme.muted)
                                    .child(
                                        Button::new("notes-mode-preview")
                                            .xsmall()
                                            .compact()
                                            .ghost()
                                            .selected(is_preview)
                                            .toggled(is_preview)
                                            .icon(IconName::Eye)
                                            .label(locale.notes_mode_preview())
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.mode = NotesMode::Preview;
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new("notes-mode-edit")
                                            .xsmall()
                                            .compact()
                                            .ghost()
                                            .selected(!is_preview)
                                            .toggled(!is_preview)
                                            .icon(IconName::Pencil)
                                            .label(locale.notes_mode_edit())
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.mode = NotesMode::Edit;
                                                let ed = this.editor.clone();
                                                window.defer(cx, move |window, cx| {
                                                    ed.update(cx, |s, cx| s.focus(window, cx));
                                                });
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(match status_label {
                                Some((txt, color)) => div()
                                    .text_xs()
                                    .text_color(color)
                                    .child(txt)
                                    .into_any_element(),
                                None => div().into_any_element(),
                            })
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(if self.hit_size_limit {
                                        theme::warning_color(is_dark)
                                    } else {
                                        theme.muted_foreground
                                    })
                                    .child(format!(
                                        "{:.1} / {} KB",
                                        byte_len as f64 / 1024.0,
                                        MAX_MARKDOWN_NOTE_BYTES / 1024
                                    )),
                            ),
                    ),
            )
            // Read-only or size limit banner
            .when(is_read_only, |el| {
                let warn = theme::warning_color(is_dark);
                el.child(
                    div()
                        .w_full()
                        .px_3()
                        .py_1p5()
                        .bg(warn.opacity(0.10))
                        .border_b_1()
                        .border_color(warn.opacity(0.25))
                        .text_xs()
                        .text_color(warn)
                        .child(locale.notes_read_only_hint()),
                )
            })
            .when(self.hit_size_limit && !is_read_only, |el| {
                let warn = theme::warning_color(is_dark);
                el.child(
                    div()
                        .w_full()
                        .px_3()
                        .py_1p5()
                        .bg(warn.opacity(0.10))
                        .border_b_1()
                        .border_color(warn.opacity(0.25))
                        .text_xs()
                        .text_color(warn)
                        .child(locale.notes_size_limit_banner()),
                )
            })
            // Body: Preview or Edit
            .child(if is_preview {
                v_flex()
                    .id("markdown-notes-preview-scroll")
                    .flex_1()
                    .w_full()
                    .overflow_y_scroll()
                    .p_3()
                    .gap_2()
                    .when(blocks.is_empty(), |el| {
                        el.child(
                            div()
                                .w_full()
                                .py_8()
                                .flex()
                                .flex_col()
                                .items_center()
                                .gap_2()
                                .child(
                                    Icon::new(IconName::NotebookPen)
                                        .size(px(22.0))
                                        .text_color(theme.muted_foreground.opacity(0.6)),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(locale.notes_empty_preview()),
                                ),
                        )
                    })
                    .children(blocks.into_iter().map(|block| {
                        render_markdown_block(block, is_dark, &theme)
                    }))
                    .into_any_element()
            } else {
                v_flex()
                    .flex_1()
                    .w_full()
                    .p_3()
                    .child(
                        Textarea::new(&self.editor)
                            .w_full()
                            .flex_1()
                            .disabled(is_read_only),
                    )
                    .into_any_element()
            })
    }
}

fn render_inline_spans(
    inlines: Vec<MarkdownInline>,
    theme: &gpui_kit::component::theme::Theme,
    muted: bool,
) -> impl IntoElement {
    let base_fg = if muted {
        theme.muted_foreground
    } else {
        theme.foreground
    };
    let mono = theme.mono_font_family.clone();

    h_flex()
        .flex_wrap()
        .items_center()
        .gap(px(2.0))
        .children(inlines.into_iter().map(move |span| match span {
            MarkdownInline::Text(t) => div()
                .text_xs()
                .text_color(base_fg)
                .child(t)
                .into_any_element(),
            MarkdownInline::Bold(t) => div()
                .text_xs()
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_color(base_fg)
                .child(t)
                .into_any_element(),
            MarkdownInline::Italic(t) => div()
                .text_xs()
                .italic()
                .text_color(base_fg)
                .child(t)
                .into_any_element(),
            MarkdownInline::Code(c) => div()
                .px_1()
                .rounded(px(4.0))
                .bg(theme.muted)
                .border_1()
                .border_color(theme.border)
                .font_family(mono.clone())
                .text_xs()
                .text_color(theme.foreground)
                .child(c)
                .into_any_element(),
        }))
}

fn render_markdown_block(
    block: MarkdownBlock,
    is_dark: bool,
    theme: &gpui_kit::component::theme::Theme,
) -> gpui_kit::AnyElement {
    match block {
        MarkdownBlock::Heading { level, inlines } => {
            let text_joined: String = inlines
                .into_iter()
                .map(|i| match i {
                    MarkdownInline::Text(s)
                    | MarkdownInline::Bold(s)
                    | MarkdownInline::Italic(s)
                    | MarkdownInline::Code(s) => s,
                })
                .collect();
            let el = div()
                .w_full()
                .pt_1()
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_color(theme.foreground);
            match level {
                1 => el
                    .text_base()
                    .pb_1()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(text_joined)
                    .into_any_element(),
                2 => el.text_sm().child(text_joined).into_any_element(),
                _ => el
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(text_joined)
                    .into_any_element(),
            }
        }
        MarkdownBlock::Paragraph(inlines) => div()
            .w_full()
            .child(render_inline_spans(inlines, theme, false))
            .into_any_element(),
        MarkdownBlock::BulletItem(inlines) => h_flex()
            .w_full()
            .items_start()
            .gap_2()
            .pl_1()
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .flex_shrink_0()
                    .child("•"),
            )
            .child(div().flex_1().child(render_inline_spans(inlines, theme, false)))
            .into_any_element(),
        MarkdownBlock::OrderedItem { number, inlines } => h_flex()
            .w_full()
            .items_start()
            .gap_1p5()
            .pl_1()
            .child(
                div()
                    .text_xs()
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(theme.muted_foreground)
                    .flex_shrink_0()
                    .child(format!("{number}.")),
            )
            .child(div().flex_1().child(render_inline_spans(inlines, theme, false)))
            .into_any_element(),
        MarkdownBlock::TaskItem { checked, inlines } => {
            let accent = theme::live_accent(is_dark);
            h_flex()
                .w_full()
                .items_start()
                .gap_2()
                .pl_1()
                .child(if checked {
                    Icon::new(IconName::SquareCheck)
                        .size(px(13.0))
                        .text_color(accent)
                        .into_any_element()
                } else {
                    div()
                        .mt(px(2.0))
                        .w(px(12.0))
                        .h(px(12.0))
                        .rounded(px(3.0))
                        .border_1()
                        .border_color(theme.muted_foreground.opacity(0.6))
                        .flex_shrink_0()
                        .into_any_element()
                })
                .child(div().flex_1().child(render_inline_spans(inlines, theme, checked)))
                .into_any_element()
        }
        MarkdownBlock::Blockquote(inlines) => div()
            .w_full()
            .pl_2p5()
            .py_1()
            .border_l_2()
            .border_color(theme::live_accent(is_dark).opacity(0.6))
            .bg(theme.muted.opacity(0.6))
            .rounded_r(px(4.0))
            .child(render_inline_spans(inlines, theme, true))
            .into_any_element(),
        MarkdownBlock::HorizontalRule => div()
            .w_full()
            .my_1()
            .h(px(1.0))
            .bg(theme.border)
            .into_any_element(),
        MarkdownBlock::CodeBlock { lang, code } => v_flex()
            .w_full()
            .p_2()
            .gap_1()
            .rounded(px(6.0))
            .bg(theme.muted)
            .border_1()
            .border_color(theme.border)
            .when_some(lang, |el, l| {
                el.child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(l),
                )
            })
            .child(
                div()
                    .w_full()
                    .font_family(theme.mono_font_family.clone())
                    .text_xs()
                    .text_color(theme.foreground)
                    .child(code),
            )
            .into_any_element(),
    }
}

pub struct MarkdownNotesWidgetFactory;

impl WidgetFactory for MarkdownNotesWidgetFactory {
    fn kind(&self) -> &'static str {
        PANEL_MARKDOWN_NOTES
    }

    fn create_panel(
        &self,
        _widget_id: String,
        _config: serde_json::Value,
        ctx: WidgetHostContext,
        window: &mut Window,
        cx: &mut App,
    ) -> Arc<dyn BasePanelView> {
        let panel = cx.new(|cx| MarkdownNotesPanel::new(ctx, window, cx));
        panel_handle(panel)
    }
}
