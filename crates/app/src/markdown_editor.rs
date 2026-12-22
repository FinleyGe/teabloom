//! Reusable WYSIWYG / Raw-Source Markdown editor component wrapping `zorite-editor`.
//!
//! Consumed by `DetailCardPanel` and the Markdown Focus Modal:
//! - Automatically tracks Teabloom Light / Dark theme via [`syntax_style_from_theme`]
//! - Resolves a real installed monospace font to avoid Linux `"monospace"` warnings
//! - Isolates keyboard focus (`key_context("Input")` + `zorite-editor`'s `"Editor"`)
//! - Guards CJK IME composition (`marked_text_range().is_some()`) with 300ms debounce + `flush`
//! - Validates `EditorEvent::OpenLink` through `teabloom_core::is_safe_url` before opening
//! - Supports one-click WYSIWYG ↔ Raw Source switching and `read_only` protection

#![allow(dead_code)]

use std::time::Duration;

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, EntityInputHandler as _, EventEmitter, FocusHandle,
    Focusable, Font, InteractiveElement as _, IntoElement, ParentElement as _, Pixels, Render,
    SharedString, Styled as _, Subscription, Task, UnderlineStyle, Window, div, hsla, px,
};
use zorite_editor::{EditorEvent, EditorState, LinkHoverStyle, SyntaxStyle};

/// Default debounce interval (in milliseconds) before committing edits via `on_change`.
pub const DEFAULT_DEBOUNCE_MS: u64 = 300;

/// Preferred system monospace fonts when `Theme::mono_font_family` is the generic
/// `"monospace"` alias or absent from the platform font database.
const PREFERRED_MONO_FONTS: &[&str] = &[
    "JetBrains Mono",
    "SF Mono",
    "Menlo",
    "DejaVu Sans Mono",
    "Liberation Mono",
    "Noto Sans Mono",
    "Fira Code",
    "Cascadia Mono",
    "Ubuntu Mono",
    "Consolas",
    "Courier New",
];

/// Display mode of [`TeabloomMarkdownEditor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MarkdownEditorMode {
    /// Live-preview WYSIWYG rendering (`EditorState::set_markdown_style`).
    #[default]
    Wysiwyg,
    /// Raw Markdown source without inline/block syntax hiding (`EditorState::clear_markdown_style`).
    RawSource,
}

/// Events emitted by [`TeabloomMarkdownEditor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkdownEditorEvent {
    /// Committed Markdown text after debounce or explicit `flush` (never emitted during
    /// active IME composition or in `read_only` mode).
    Changed(String),
    /// Emitted when the editor loses focus (after flushing any pending dirty edits).
    Blurred(String),
    /// Emitted when an `EditorEvent::OpenLink` URL fails `teabloom_core::is_safe_url`.
    OpenLinkRejected(String),
}

type ChangeCallback = Box<dyn Fn(&str, &mut Window, &mut App)>;
type BlurCallback = Box<dyn Fn(&str, &mut Window, &mut App)>;
type UrlOpenerFn = dyn Fn(&str, &mut App);
type UrlOpener = Box<UrlOpenerFn>;

/// Configuration options for constructing a [`TeabloomMarkdownEditor`].
#[derive(Debug, Clone)]
pub struct MarkdownEditorOptions {
    pub initial_text: String,
    pub placeholder: SharedString,
    pub mode: MarkdownEditorMode,
    pub read_only: bool,
    pub debounce_ms: u64,
    pub font_size: Pixels,
    pub min_height: Pixels,
}

impl Default for MarkdownEditorOptions {
    fn default() -> Self {
        Self {
            initial_text: String::new(),
            placeholder: SharedString::default(),
            mode: MarkdownEditorMode::Wysiwyg,
            read_only: false,
            debounce_ms: DEFAULT_DEBOUNCE_MS,
            font_size: px(13.5),
            min_height: px(96.0),
        }
    }
}

/// Pick a concrete monospace font family available on the host system, avoiding the generic
/// `"monospace"` alias that logs a missing-font `WARN` under Linux `font-kit`.
pub fn resolve_mono_font_family(
    theme_mono: &str,
    theme_ui: &str,
    available_fonts: &[String],
) -> SharedString {
    let trimmed_mono = theme_mono.trim();
    let is_generic_mono = trimmed_mono.is_empty() || trimmed_mono.eq_ignore_ascii_case("monospace");

    if !is_generic_mono
        && (available_fonts.is_empty()
            || available_fonts
                .iter()
                .any(|f| f.eq_ignore_ascii_case(trimmed_mono)))
    {
        return SharedString::from(trimmed_mono.to_string());
    }

    for candidate in PREFERRED_MONO_FONTS {
        if let Some(found) = available_fonts
            .iter()
            .find(|f| f.eq_ignore_ascii_case(candidate))
        {
            return SharedString::from(found.clone());
        }
    }

    let trimmed_ui = theme_ui.trim();
    if !trimmed_ui.is_empty()
        && (available_fonts.is_empty()
            || available_fonts
                .iter()
                .any(|f| f.eq_ignore_ascii_case(trimmed_ui)))
    {
        return SharedString::from(trimmed_ui.to_string());
    }

    SharedString::from("DejaVu Sans Mono")
}

/// Build a [`SyntaxStyle`] synchronized with Teabloom's active Light / Dark theme palette
/// and a resolved system monospace font.
pub fn syntax_style_from_theme(cx: &App) -> SyntaxStyle {
    let theme = cx.theme();
    let is_dark = theme.is_dark();
    let available_fonts = cx.text_system().all_font_names();
    let mono_family = resolve_mono_font_family(
        theme.mono_font_family.as_ref(),
        theme.font_family.as_ref(),
        &available_fonts,
    );
    let mono = Font {
        family: mono_family,
        ..Default::default()
    };

    let (code_fg, code_bg, tag_fg, alert_note, alert_important, rule_color, mark_bg) = if is_dark {
        (
            hsla(156.0 / 360.0, 0.45, 0.72, 1.0),
            hsla(240.0 / 360.0, 0.04, 0.16, 1.0),
            hsla(212.0 / 360.0, 0.58, 0.68, 1.0),
            hsla(212.0 / 360.0, 0.62, 0.62, 1.0),
            hsla(266.0 / 360.0, 0.50, 0.66, 1.0),
            hsla(0.0, 0.0, 0.93, 0.18),
            hsla(46.0 / 360.0, 0.72, 0.44, 0.30),
        )
    } else {
        (
            hsla(158.0 / 360.0, 0.52, 0.24, 1.0),
            hsla(240.0 / 360.0, 0.06, 0.94, 1.0),
            hsla(212.0 / 360.0, 0.60, 0.38, 1.0),
            hsla(212.0 / 360.0, 0.62, 0.42, 1.0),
            hsla(266.0 / 360.0, 0.50, 0.45, 1.0),
            hsla(0.0, 0.0, 0.09, 0.16),
            hsla(48.0 / 360.0, 0.92, 0.78, 0.65),
        )
    };

    SyntaxStyle {
        marker: theme.muted_foreground.opacity(0.65),
        code: code_fg,
        code_bg,
        link: theme.link,
        tag: tag_fg,
        quote: theme.muted_foreground,
        alert_note,
        alert_tip: theme.primary,
        alert_important,
        alert_warning: crate::theme::warning_color(is_dark),
        alert_caution: crate::theme::error_color(is_dark),
        alert_icons: None,
        rule: rule_color,
        mark_bg,
        block_label: None,
        block_label_gen: 0,
        block_ref_count: None,
        popover_bg: theme.popover,
        popover_border: theme.border,
        popover_fg: theme.popover_foreground,
        popover_hover: theme.secondary_hover,
        popover_divider: theme.border,
        popover_danger: theme.danger,
        mono,
        property_icon: None,
    }
}

fn link_hover_style_from_theme(cx: &App) -> LinkHoverStyle {
    let theme = cx.theme();
    LinkHoverStyle {
        color: Some(theme.link_hover),
        underline: Some(UnderlineStyle {
            thickness: px(1.0),
            color: Some(theme.link_hover),
            wavy: false,
        }),
    }
}

/// Validate `raw_url` through `teabloom_core::is_safe_url` before opening externally.
/// Returns `true` if the URL was accepted and passed to the opener.
pub fn open_markdown_link_if_safe(
    raw_url: &str,
    custom_opener: Option<&UrlOpenerFn>,
    cx: &mut App,
) -> bool {
    let trimmed = raw_url.trim();
    if !teabloom_core::is_safe_url(trimmed) {
        tracing::warn!("Blocked unsafe markdown link URL: {trimmed}");
        return false;
    }
    if let Some(opener) = custom_opener {
        opener(trimmed, cx);
    } else {
        cx.open_url(trimmed);
    }
    true
}

/// Reusable WYSIWYG / Raw-Source Markdown editor entity for Teabloom.
pub struct TeabloomMarkdownEditor {
    editor: Entity<EditorState>,
    mode: MarkdownEditorMode,
    read_only: bool,
    last_committed_text: String,
    dirty: bool,
    debounce_ms: u64,
    debounce_seq: u64,
    debounce_task: Option<Task<()>>,
    font_size: Pixels,
    min_height: Pixels,
    last_applied_dark: Option<bool>,
    on_change: Option<ChangeCallback>,
    on_blur: Option<BlurCallback>,
    url_opener: Option<UrlOpener>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<MarkdownEditorEvent> for TeabloomMarkdownEditor {}

impl Focusable for TeabloomMarkdownEditor {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.read(cx).focus_handle(cx)
    }
}

impl TeabloomMarkdownEditor {
    pub fn new(
        options: MarkdownEditorOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial_text = options.initial_text;
        let placeholder = options.placeholder;
        let mode = options.mode;
        let is_dark = cx.theme().is_dark();
        let syntax_style = syntax_style_from_theme(cx);
        let link_hover = link_hover_style_from_theme(cx);

        let editor = cx.new(|cx| {
            let mut state = EditorState::new(window, cx)
                .with_text(initial_text.clone())
                .with_placeholder(placeholder);
            state.set_link_hover_style(link_hover, cx);
            if mode == MarkdownEditorMode::Wysiwyg {
                state.set_markdown_style(syntax_style, cx);
            }
            state
        });

        let focus_handle = editor.read(cx).focus_handle(cx);

        let editor_sub = cx.subscribe_in(&editor, window, Self::handle_editor_event);
        let blur_sub = cx.on_blur(&focus_handle, window, Self::handle_blur);

        Self {
            editor,
            mode,
            read_only: options.read_only,
            last_committed_text: initial_text,
            dirty: false,
            debounce_ms: options.debounce_ms,
            debounce_seq: 0,
            debounce_task: None,
            font_size: options.font_size,
            min_height: options.min_height,
            last_applied_dark: Some(is_dark),
            on_change: None,
            on_blur: None,
            url_opener: None,
            _subscriptions: vec![editor_sub, blur_sub],
        }
    }

    /// Attach a callback invoked whenever committed Markdown text changes (debounced or flushed).
    pub fn on_change(
        mut self,
        handler: impl Fn(&str, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_change = Some(Box::new(handler));
        self
    }

    /// Attach a callback invoked when the editor loses focus (after flushing any dirty text).
    pub fn on_blur(
        mut self,
        handler: impl Fn(&str, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_blur = Some(Box::new(handler));
        self
    }

    /// Override the URL opener (primarily for tests); `teabloom_core::is_safe_url` still runs first.
    pub fn with_url_opener(mut self, opener: impl Fn(&str, &mut App) + 'static) -> Self {
        self.url_opener = Some(Box::new(opener));
        self
    }

    /// Access the underlying `zorite_editor::EditorState` entity.
    pub fn editor(&self) -> &Entity<EditorState> {
        &self.editor
    }

    /// Current raw Markdown text in the editor buffer.
    pub fn text(&self, cx: &App) -> String {
        self.editor.read(cx).text().to_string()
    }

    /// Last text committed to the host (or loaded via `new` / `set_text`).
    pub fn last_committed_text(&self) -> &str {
        &self.last_committed_text
    }

    /// Whether the buffer currently has uncommitted user edits.
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Current display mode (`Wysiwyg` or `RawSource`).
    pub fn mode(&self) -> MarkdownEditorMode {
        self.mode
    }

    /// Whether editing is currently disabled (offline / read-only guard).
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Programmatically replace the buffer content (resets dirty state and cancels pending debounce).
    pub fn set_text(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        let text = text.into();
        self.debounce_task = None;
        self.dirty = false;
        self.last_committed_text = text.clone();
        self.editor.update(cx, |ed, cx| {
            ed.set_text(text, cx);
        });
        cx.notify();
    }

    /// Switch between WYSIWYG live-preview and raw Markdown source.
    pub fn set_mode(&mut self, mode: MarkdownEditorMode, cx: &mut Context<Self>) {
        if self.mode == mode {
            return;
        }
        self.mode = mode;
        self.apply_theme_style(cx);
        cx.notify();
    }

    /// Toggle between WYSIWYG and RawSource and return the new mode.
    pub fn toggle_mode(&mut self, cx: &mut Context<Self>) -> MarkdownEditorMode {
        let next = match self.mode {
            MarkdownEditorMode::Wysiwyg => MarkdownEditorMode::RawSource,
            MarkdownEditorMode::RawSource => MarkdownEditorMode::Wysiwyg,
        };
        self.set_mode(next, cx);
        next
    }

    /// Update the `read_only` guard (offline / read-only mode).
    pub fn set_read_only(&mut self, read_only: bool, cx: &mut Context<Self>) {
        if self.read_only == read_only {
            return;
        }
        self.read_only = read_only;
        if read_only {
            self.debounce_task = None;
            self.dirty = false;
        }
        cx.notify();
    }

    /// Update minimum editor height.
    pub fn set_min_height(&mut self, min_height: Pixels, cx: &mut Context<Self>) {
        self.min_height = min_height;
        cx.notify();
    }

    /// Update base font size.
    pub fn set_font_size(&mut self, font_size: Pixels, cx: &mut Context<Self>) {
        self.font_size = font_size;
        cx.notify();
    }

    /// Focus the underlying editor.
    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_handle(cx).focus(window, cx);
    }

    /// Flush any pending dirty edits immediately (e.g. before switching rows, tables, or closing
    /// a modal). Skips commit if IME composition is currently active or if `read_only` is enabled.
    /// Returns `true` if a change was committed.
    pub fn flush(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.debounce_task = None;
        if self.read_only {
            self.dirty = false;
            return false;
        }
        let is_composing = self
            .editor
            .update(cx, |ed, cx| ed.marked_text_range(window, cx).is_some());
        if is_composing {
            return false;
        }
        let current = self.editor.read(cx).text().to_string();
        if current == self.last_committed_text {
            self.dirty = false;
            return false;
        }
        self.last_committed_text = current.clone();
        self.dirty = false;
        if let Some(handler) = self.on_change.as_ref() {
            handler(&current, window, cx);
        }
        cx.emit(MarkdownEditorEvent::Changed(current));
        true
    }

    /// Flush any pending dirty edits without invoking `on_change` (returns `Some(committed_text)`
    /// when a dirty edit was committed). Useful when the host (`WorkspaceView`) is already
    /// mutably borrowed and will commit the returned text directly without re-entrant `update()`.
    pub fn flush_returning_text(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        self.debounce_task = None;
        if self.read_only {
            self.dirty = false;
            return None;
        }
        let is_composing = self
            .editor
            .update(cx, |ed, cx| ed.marked_text_range(window, cx).is_some());
        if is_composing {
            return None;
        }
        let current = self.editor.read(cx).text().to_string();
        if current == self.last_committed_text {
            self.dirty = false;
            return None;
        }
        self.last_committed_text = current.clone();
        self.dirty = false;
        Some(current)
    }

    /// Window-less flush for callers switching rows/tables outside a window callback.
    /// Returns `Some(committed_text)` when dirty edits were flushed.
    pub fn flush_if_dirty(&mut self, cx: &mut Context<Self>) -> Option<String> {
        self.debounce_task = None;
        if self.read_only {
            self.dirty = false;
            return None;
        }
        let current = self.editor.read(cx).text().to_string();
        if !self.dirty || current == self.last_committed_text {
            self.dirty = false;
            return None;
        }
        self.last_committed_text = current.clone();
        self.dirty = false;
        cx.emit(MarkdownEditorEvent::Changed(current.clone()));
        Some(current)
    }

    fn apply_theme_style(&mut self, cx: &mut Context<Self>) {
        let is_dark = cx.theme().is_dark();
        let syntax_style = syntax_style_from_theme(cx);
        let link_hover = link_hover_style_from_theme(cx);
        self.last_applied_dark = Some(is_dark);

        let mode = self.mode;
        self.editor.update(cx, |ed, cx| {
            ed.set_link_hover_style(link_hover, cx);
            match mode {
                MarkdownEditorMode::Wysiwyg => ed.set_markdown_style(syntax_style, cx),
                MarkdownEditorMode::RawSource => ed.clear_markdown_style(cx),
            }
        });
    }

    fn handle_editor_event(
        &mut self,
        editor: &Entity<EditorState>,
        event: &EditorEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            EditorEvent::Changed => {
                if self.read_only {
                    let saved = self.last_committed_text.clone();
                    editor.update(cx, |ed, cx| {
                        ed.set_text(saved, cx);
                    });
                    self.dirty = false;
                    self.debounce_task = None;
                    return;
                }

                let is_composing = editor.update(cx, |ed, cx| {
                    ed.marked_text_range(window, cx).is_some()
                });
                if is_composing {
                    return;
                }

                let current = editor.read(cx).text().to_string();
                if current == self.last_committed_text {
                    self.dirty = false;
                    self.debounce_task = None;
                    return;
                }

                self.dirty = true;
                self.debounce_seq = self.debounce_seq.wrapping_add(1);
                let seq = self.debounce_seq;
                let delay = Duration::from_millis(self.debounce_ms);

                if delay.is_zero() {
                    self.flush(window, cx);
                    return;
                }

                self.debounce_task = Some(cx.spawn_in(window, async move |this, cx| {
                    cx.background_executor().timer(delay).await;
                    let _ = this.update_in(cx, |this, window, cx| {
                        if this.debounce_seq == seq {
                            this.flush(window, cx);
                        }
                    });
                }));
            }
            EditorEvent::OpenLink(url) => {
                let opened = open_markdown_link_if_safe(
                    url.as_ref(),
                    self.url_opener.as_deref(),
                    cx,
                );
                if !opened {
                    cx.emit(MarkdownEditorEvent::OpenLinkRejected(
                        url.trim().to_string(),
                    ));
                }
            }
            _ => {}
        }
    }

    fn handle_blur(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.flush(window, cx);
        let current = self.editor.read(cx).text().to_string();
        if let Some(handler) = self.on_blur.as_ref() {
            handler(&current, window, cx);
        }
        cx.emit(MarkdownEditorEvent::Blurred(current));
    }
}

impl Render for TeabloomMarkdownEditor {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().is_dark();
        if self.last_applied_dark != Some(is_dark) {
            self.apply_theme_style(cx);
        }

        let theme = cx.theme();
        let fg = theme.foreground;
        let font_family = theme.font_family.clone();

        let mut container = div()
            .key_context("Input")
            .w_full()
            .min_h(self.min_height)
            .text_size(self.font_size)
            .text_color(fg)
            .font_family(font_family);

        if self.read_only {
            container = container.cursor_default();
        }

        #[cfg(target_family = "wasm")]
        {
            let editor_for_ime = self.editor.clone();
            container = container.on_children_prepainted(move |children_bounds, window, cx| {
                if let Some(&child_bounds) = children_bounds.first()
                    && editor_for_ime.read(cx).focus_handle(cx).is_focused(window)
                {
                    let caret_bounds = editor_for_ime.update(cx, |ed, cx| {
                        use gpui_kit::EntityInputHandler as _;
                        let sel = ed.selected_text_range(false, window, cx)?;
                        ed.bounds_for_range(sel.range, child_bounds, window, cx)
                    });
                    crate::web_platform::sync_ime_from_bounds(caret_bounds.or(Some(child_bounds)));
                }
            });
        }

        container.child(self.editor.clone())
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use gpui_kit::{KeyBinding, Render, TestAppContext, Window, actions, div};

    use super::*;
    use crate::theme::{ThemePreference, apply_theme_preference};

    actions!(markdown_editor_test, [HostUndo, HostToggleSidebar]);

    #[test]
    fn resolve_mono_font_family_avoids_generic_monospace_when_real_fonts_exist() {
        let fonts = vec![
            "Noto Sans".to_string(),
            "DejaVu Sans Mono".to_string(),
            "Liberation Mono".to_string(),
        ];
        assert_eq!(
            resolve_mono_font_family("monospace", "Noto Sans", &fonts).as_ref(),
            "DejaVu Sans Mono"
        );
        assert_eq!(
            resolve_mono_font_family("", "Noto Sans", &fonts).as_ref(),
            "DejaVu Sans Mono"
        );
        assert_eq!(
            resolve_mono_font_family("JetBrains Mono", "Noto Sans", &fonts).as_ref(),
            "DejaVu Sans Mono"
        );
        assert_eq!(
            resolve_mono_font_family("Liberation Mono", "Noto Sans", &fonts).as_ref(),
            "Liberation Mono"
        );
    }

    #[gpui_kit::test]
    fn syntax_style_adapts_to_light_and_dark_themes(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            apply_theme_preference(ThemePreference::Light, None, cx);
        });
        let light_style = cx.update(|cx| syntax_style_from_theme(cx));

        cx.update(|cx| {
            apply_theme_preference(ThemePreference::Dark, None, cx);
        });
        let dark_style = cx.update(|cx| syntax_style_from_theme(cx));

        assert_ne!(light_style.code_bg, dark_style.code_bg);
        assert_ne!(light_style.code, dark_style.code);
        assert_ne!(light_style.popover_bg, dark_style.popover_bg);
        assert_ne!(light_style.popover_fg, dark_style.popover_fg);
        assert!(!light_style.mono.family.is_empty());
        assert!(!dark_style.mono.family.is_empty());
        assert!(light_style.alert_icons.is_none());
        assert!(dark_style.alert_icons.is_none());
    }

    #[gpui_kit::test]
    fn ime_composition_defers_commit_until_commit_or_cancel(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            zorite_editor::bind_keys(cx);
        });

        let commits: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let commits_cb = commits.clone();

        let window_handle = cx.add_window(move |window, cx| {
            TeabloomMarkdownEditor::new(
                MarkdownEditorOptions {
                    initial_text: "前缀😀".to_string(),
                    debounce_ms: 0,
                    ..Default::default()
                },
                window,
                cx,
            )
            .on_change(move |text, _window, _cx| {
                commits_cb.borrow_mut().push(text.to_string());
            })
        });

        let editor = window_handle
            .read_with(cx, |md_ed, _| md_ed.editor().clone())
            .expect("editor handle");

        // 1) Start CJK IME composition at end of "前缀😀" (UTF-16 offset 4).
        window_handle
            .update(cx, |_, window, cx| {
                editor.update(cx, |ed, cx| {
                    ed.replace_and_mark_text_in_range(
                        Some(4..4),
                        "ni",
                        Some(2..2),
                        window,
                        cx,
                    );
                    assert!(ed.marked_text_range(window, cx).is_some());
                });
            })
            .expect("window update should succeed");
        cx.run_until_parked();
        assert!(
            commits.borrow().is_empty(),
            "IME preedit must NOT trigger commit"
        );
        window_handle
            .read_with(cx, |md_ed, _| assert!(!md_ed.is_dirty()))
            .unwrap();

        // 2) Update preedit to "ni'hao" — still composing, must still skip commit.
        window_handle
            .update(cx, |_, window, cx| {
                editor.update(cx, |ed, cx| {
                    ed.replace_and_mark_text_in_range(None, "ni'hao", Some(6..6), window, cx);
                    assert!(ed.marked_text_range(window, cx).is_some());
                });
            })
            .expect("window update should succeed");
        cx.run_until_parked();
        assert!(commits.borrow().is_empty());

        // 3) Commit final Chinese characters "你好世界".
        window_handle
            .update(cx, |_, window, cx| {
                editor.update(cx, |ed, cx| {
                    ed.replace_text_in_range(None, "你好世界", window, cx);
                    assert!(ed.marked_text_range(window, cx).is_none());
                });
            })
            .expect("window update should succeed");
        cx.run_until_parked();
        assert_eq!(commits.borrow().as_slice(), &["前缀😀你好世界"]);
        window_handle
            .read_with(cx, |md_ed, cx| {
                assert_eq!(md_ed.text(cx), "前缀😀你好世界");
            })
            .unwrap();

        // 4) Start another composition and cancel it (empty replacement) — no extra commit.
        let before_cancel = commits.borrow().len();
        window_handle
            .update(cx, |_, window, cx| {
                editor.update(cx, |ed, cx| {
                    ed.replace_and_mark_text_in_range(None, "ce", Some(2..2), window, cx);
                    assert!(ed.marked_text_range(window, cx).is_some());
                });
            })
            .expect("window update should succeed");
        cx.run_until_parked();
        assert_eq!(commits.borrow().len(), before_cancel);

        window_handle
            .update(cx, |_, window, cx| {
                editor.update(cx, |ed, cx| {
                    ed.replace_text_in_range(None, "", window, cx);
                    assert!(ed.marked_text_range(window, cx).is_none());
                });
            })
            .expect("window update should succeed");
        cx.run_until_parked();
        assert_eq!(
            commits.borrow().len(),
            before_cancel,
            "cancelling IME composition back to last committed text must not emit a duplicate commit"
        );
        window_handle
            .read_with(cx, |md_ed, cx| {
                assert_eq!(md_ed.text(cx), "前缀😀你好世界");
            })
            .unwrap();
    }

    #[gpui_kit::test]
    fn read_only_guard_reverts_edits_and_blocks_callbacks(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            zorite_editor::bind_keys(cx);
        });

        let commits: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let commits_cb = commits.clone();

        let window_handle = cx.add_window(move |window, cx| {
            TeabloomMarkdownEditor::new(
                MarkdownEditorOptions {
                    initial_text: "# ReadOnly Doc".to_string(),
                    read_only: true,
                    debounce_ms: 0,
                    ..Default::default()
                },
                window,
                cx,
            )
            .on_change(move |text, _window, _cx| {
                commits_cb.borrow_mut().push(text.to_string());
            })
        });

        let editor = window_handle
            .read_with(cx, |md_ed, _| {
                assert!(md_ed.is_read_only());
                md_ed.editor().clone()
            })
            .expect("editor handle");

        window_handle
            .update(cx, |_, window, cx| {
                editor.update(cx, |ed, cx| {
                    ed.replace_text_in_range(Some(0..0), "HACK ", window, cx);
                });
            })
            .expect("window update should succeed");
        cx.run_until_parked();

        window_handle
            .update(cx, |md_ed, window, cx| {
                assert_eq!(md_ed.text(cx), "# ReadOnly Doc");
                assert!(!md_ed.is_dirty());
                assert!(commits.borrow().is_empty());
                assert!(!md_ed.flush(window, cx));
            })
            .expect("window update should succeed");
    }

    #[gpui_kit::test]
    fn open_link_enforces_is_safe_url_whitelist(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            zorite_editor::bind_keys(cx);
        });

        let opened: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let opened_cb = opened.clone();

        let window_handle = cx.add_window(move |window, cx| {
            TeabloomMarkdownEditor::new(MarkdownEditorOptions::default(), window, cx)
                .with_url_opener(move |url, _cx| {
                    opened_cb.borrow_mut().push(url.to_string());
                })
        });

        let editor = window_handle
            .read_with(cx, |md_ed, _| md_ed.editor().clone())
            .expect("editor handle");

        window_handle
            .update(cx, |_, _window, cx| {
                for bad in [
                    "javascript:alert(1)",
                    "file:///etc/passwd",
                    "data:text/html,<h1>x</h1>",
                    "vbscript:msgbox(1)",
                ] {
                    editor.update(cx, |_, cx| {
                        cx.emit(EditorEvent::OpenLink(SharedString::from(bad)));
                    });
                }
            })
            .expect("window update should succeed");
        cx.run_until_parked();
        assert!(
            opened.borrow().is_empty(),
            "unsafe URL schemes must be blocked"
        );

        window_handle
            .update(cx, |_, _window, cx| {
                for good in [
                    "https://example.com/docs?q=1",
                    "http://localhost:8080/health",
                    "mailto:team@example.com",
                ] {
                    editor.update(cx, |_, cx| {
                        cx.emit(EditorEvent::OpenLink(SharedString::from(good)));
                    });
                }
            })
            .expect("window update should succeed");
        cx.run_until_parked();
        assert_eq!(
            opened.borrow().as_slice(),
            &[
                "https://example.com/docs?q=1",
                "http://localhost:8080/health",
                "mailto:team@example.com",
            ]
        );
    }

    #[gpui_kit::test]
    fn mode_toggle_switches_between_wysiwyg_and_raw_source(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            zorite_editor::bind_keys(cx);
        });

        let window_handle = cx.add_window(|window, cx| {
            TeabloomMarkdownEditor::new(
                MarkdownEditorOptions {
                    initial_text: "# Title\n\n**bold**".to_string(),
                    ..Default::default()
                },
                window,
                cx,
            )
        });

        window_handle
            .update(cx, |md_ed, _window, cx| {
                assert_eq!(md_ed.mode(), MarkdownEditorMode::Wysiwyg);
                assert_eq!(md_ed.toggle_mode(cx), MarkdownEditorMode::RawSource);
                assert_eq!(md_ed.mode(), MarkdownEditorMode::RawSource);
                assert_eq!(md_ed.text(cx), "# Title\n\n**bold**");
                assert_eq!(md_ed.toggle_mode(cx), MarkdownEditorMode::Wysiwyg);
                assert_eq!(md_ed.mode(), MarkdownEditorMode::Wysiwyg);
                assert_eq!(md_ed.text(cx), "# Title\n\n**bold**");
            })
            .expect("window update should succeed");
    }

    struct FocusIsolationHost {
        md_editor: Entity<TeabloomMarkdownEditor>,
        host_undo_count: Rc<RefCell<usize>>,
        host_sidebar_count: Rc<RefCell<usize>>,
    }

    impl Render for FocusIsolationHost {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let undo_count = self.host_undo_count.clone();
            let sidebar_count = self.host_sidebar_count.clone();
            div()
                .key_context("TeabloomWorkspace")
                .on_action(cx.listener(move |_, _: &HostUndo, _, _| {
                    *undo_count.borrow_mut() += 1;
                }))
                .on_action(cx.listener(move |_, _: &HostToggleSidebar, _, _| {
                    *sidebar_count.borrow_mut() += 1;
                }))
                .child(self.md_editor.clone())
        }
    }

    #[gpui_kit::test]
    fn ctrl_z_and_ctrl_b_stay_isolated_inside_markdown_editor(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            zorite_editor::bind_keys(cx);
            cx.bind_keys([
                KeyBinding::new(
                    "ctrl-z",
                    HostUndo,
                    Some("TeabloomWorkspace && !Input && !Editor"),
                ),
                KeyBinding::new(
                    "cmd-z",
                    HostUndo,
                    Some("TeabloomWorkspace && !Input && !Editor"),
                ),
                KeyBinding::new(
                    "ctrl-b",
                    HostToggleSidebar,
                    Some("TeabloomWorkspace && !Input && !Editor"),
                ),
                KeyBinding::new(
                    "cmd-b",
                    HostToggleSidebar,
                    Some("TeabloomWorkspace && !Input && !Editor"),
                ),
            ]);
        });

        let host_undo_count = Rc::new(RefCell::new(0usize));
        let host_sidebar_count = Rc::new(RefCell::new(0usize));
        let undo_ref = host_undo_count.clone();
        let sidebar_ref = host_sidebar_count.clone();

        let window_handle = cx.add_window(move |window, cx| {
            let md_editor = cx.new(|cx| {
                TeabloomMarkdownEditor::new(
                    MarkdownEditorOptions {
                        initial_text: "hello".to_string(),
                        debounce_ms: 0,
                        ..Default::default()
                    },
                    window,
                    cx,
                )
            });
            FocusIsolationHost {
                md_editor,
                host_undo_count: undo_ref,
                host_sidebar_count: sidebar_ref,
            }
        });

        cx.run_until_parked();

        // Focus editor, type " world", then press Ctrl+Z (must undo editor text, NOT fire HostUndo)
        // and Ctrl+B (must NOT fire HostToggleSidebar).
        window_handle
            .update(cx, |host, window, cx| {
                host.md_editor.update(cx, |md_ed, cx| {
                    md_ed.focus(window, cx);
                });
                let editor = host.md_editor.read(cx).editor().clone();
                editor.update(cx, |ed, cx| {
                    ed.replace_text_in_range(Some(5..5), " world", window, cx);
                });
                assert_eq!(host.md_editor.read(cx).text(cx), "hello world");
            })
            .expect("window update should succeed");

        cx.simulate_keystrokes(window_handle.into(), "ctrl-z");
        cx.run_until_parked();

        window_handle
            .update(cx, |host, _window, cx| {
                assert_eq!(
                    host.md_editor.read(cx).text(cx),
                    "hello",
                    "Ctrl+Z should undo inside zorite-editor"
                );
                assert_eq!(
                    *host_undo_count.borrow(),
                    0,
                    "HostUndo must not fire while markdown editor is focused"
                );
            })
            .expect("window update should succeed");

        cx.simulate_keystrokes(window_handle.into(), "ctrl-b");
        cx.run_until_parked();

        assert_eq!(
            *host_sidebar_count.borrow(),
            0,
            "HostToggleSidebar must not fire while markdown editor is focused"
        );
    }

    #[gpui_kit::test]
    fn debounce_and_explicit_flush_prevent_lost_edits(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            zorite_editor::bind_keys(cx);
        });

        let commits: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let commits_cb = commits.clone();

        let window_handle = cx.add_window(move |window, cx| {
            TeabloomMarkdownEditor::new(
                MarkdownEditorOptions {
                    initial_text: "initial".to_string(),
                    debounce_ms: DEFAULT_DEBOUNCE_MS,
                    ..Default::default()
                },
                window,
                cx,
            )
            .on_change(move |text, _window, _cx| {
                commits_cb.borrow_mut().push(text.to_string());
            })
        });

        let editor = window_handle
            .read_with(cx, |md_ed, _| md_ed.editor().clone())
            .expect("editor handle");

        window_handle
            .update(cx, |_, window, cx| {
                editor.update(cx, |ed, cx| {
                    ed.replace_text_in_range(Some(7..7), " draft", window, cx);
                });
            })
            .expect("window update should succeed");
        cx.run_until_parked();

        window_handle
            .update(cx, |md_ed, window, cx| {
                // Within debounce window: marked dirty, not yet committed.
                assert!(md_ed.is_dirty());
                assert!(commits.borrow().is_empty());

                // Explicit flush commits immediately and clears dirty flag.
                assert!(md_ed.flush(window, cx));
                assert!(!md_ed.is_dirty());
                assert_eq!(commits.borrow().as_slice(), &["initial draft"]);

                // Second flush with no further edits is a no-op.
                assert!(!md_ed.flush(window, cx));
                assert_eq!(commits.borrow().len(), 1);
            })
            .expect("window update should succeed");

        window_handle
            .update(cx, |_, window, cx| {
                editor.update(cx, |ed, cx| {
                    ed.replace_text_in_range(Some(13..13), " v2", window, cx);
                });
            })
            .expect("window update should succeed");
        cx.run_until_parked();

        window_handle
            .update(cx, |md_ed, _window, cx| {
                assert!(md_ed.is_dirty());
                assert_eq!(
                    md_ed.flush_if_dirty(cx).as_deref(),
                    Some("initial draft v2")
                );
                assert!(!md_ed.is_dirty());
            })
            .expect("window update should succeed");
    }
}
