use std::ops::Range;
use std::rc::Rc;

use gpui_kit::base::{DeferredPopover, GlobalState, POPUP_PRIORITY, actions::Cancel};
use gpui_kit::component::{
    ActiveTheme as _, Sizable as _, h_flex,
    input::{
        Enter, Escape, IndentInline, Input, InputEvent, InputState, MoveDown, MoveUp,
        ShowCompletions,
    },
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Anchor, App, Bounds, Context, Entity, EntityInputHandler as _, Focusable as _, FontWeight,
    InteractiveElement as _, IntoElement, MouseButton, MouseDownEvent, ParentElement as _, Pixels,
    Point, Render, ScrollHandle, Size, StatefulInteractiveElement as _, Styled as _, Subscription,
    Window, anchored, deferred, div, point, px,
};
use teabloom_core::{
    ColumnSchema, FormulaAutocompleteContext, FormulaCompletionItem, FormulaCompletionKind,
    formula_autocomplete_for_columns,
};

use crate::i18n::{Locale, current_locale};
use crate::theme;

const POPUP_GAP: f32 = 4.0;
const VIEWPORT_MARGIN: f32 = 8.0;
const POPUP_MIN_WIDTH: f32 = 260.0;
const POPUP_MAX_WIDTH: f32 = 380.0;
const POPUP_MAX_LIST_HEIGHT: f32 = 200.0;
const POPUP_ROW_HEIGHT: f32 = 28.0;
const POPUP_FOOTER_HEIGHT: f32 = 26.0;
const POPUP_MIN_HEIGHT: f32 = 72.0;

/// Pure edit plan produced when accepting a [`FormulaCompletionItem`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComputedCompletionEdit {
    /// UTF-8 byte range in the existing input text to replace.
    pub replace_range: Range<usize>,
    /// Text to substitute into `replace_range`.
    pub replacement: String,
    /// Expected UTF-8 byte cursor position immediately after applying the edit.
    pub next_cursor: usize,
}

/// Pure positioning result for the floating autocomplete popover.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AutocompletePopupLayout {
    pub anchor: Anchor,
    pub position: Point<Pixels>,
    pub width: Pixels,
    pub max_list_height: Pixels,
    pub flipped_above: bool,
}

fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

/// Compute the exact UTF-8 byte replacement range and text for accepting `item` at `cursor`.
///
/// For [`FormulaCompletionKind::SelectOption`], inspects the opening quote immediately before
/// `item.replace_start` and the first byte immediately after `cursor`:
/// - If the byte immediately after `cursor` is already the matching closing quote (`'` or `"`),
///   does not duplicate it and advances the cursor right past that closing quote.
/// - Otherwise appends the matching closing quote and places the cursor right after it.
pub fn compute_completion_edit(
    full_text: &str,
    cursor: usize,
    item: &FormulaCompletionItem,
) -> ComputedCompletionEdit {
    let cursor = floor_char_boundary(full_text, cursor);
    let replace_start = floor_char_boundary(full_text, item.replace_start.min(cursor));

    if item.kind == FormulaCompletionKind::SelectOption {
        let open_quote = replace_start
            .checked_sub(1)
            .and_then(|idx| full_text.as_bytes().get(idx).copied())
            .filter(|b| matches!(b, b'\'' | b'"'));

        if let Some(quote_byte) = open_quote {
            let quote_char = quote_byte as char;
            let has_closing_quote = full_text.as_bytes().get(cursor).copied() == Some(quote_byte);
            let replace_end = if has_closing_quote {
                // Consume the existing matching closing quote and rewrite `insert_text + quote`
                // atomically so the cursor lands right after the closing quote in one edit step.
                cursor + 1
            } else {
                cursor
            };
            let mut replacement = String::with_capacity(item.insert_text.len() + 1);
            replacement.push_str(&item.insert_text);
            replacement.push(quote_char);
            let next_cursor = replace_start + replacement.len();
            return ComputedCompletionEdit {
                replace_range: replace_start..replace_end,
                replacement,
                next_cursor,
            };
        }
    }

    let replacement = item.insert_text.clone();
    let next_cursor = replace_start + replacement.len();
    ComputedCompletionEdit {
        replace_range: replace_start..cursor,
        replacement,
        next_cursor,
    }
}

/// Compute window-coordinate anchor position and size for the completion popup using only
/// stable `InputState` bounds (`input_bounds()`, `text_bounds()`, `range_to_bounds()`).
///
/// Places the popup flush below the input by default; flips upward (`Anchor::BottomLeft`
/// above the input) when bottom space cannot fit the list and there is more space above.
pub fn compute_autocomplete_popup_layout(
    input_bounds: Bounds<Pixels>,
    text_bounds: Option<Bounds<Pixels>>,
    caret_bounds: Option<Bounds<Pixels>>,
    viewport: Size<Pixels>,
    item_count: usize,
) -> Option<AutocompletePopupLayout> {
    if item_count == 0 {
        return None;
    }

    let anchor_box = if input_bounds.size.width > px(0.0) && input_bounds.size.height > px(0.0) {
        input_bounds
    } else if let Some(tb) = text_bounds
        && tb.size.width > px(0.0)
        && tb.size.height > px(0.0)
    {
        tb
    } else {
        return None;
    };

    let vp_w = f32::from(viewport.width).max(POPUP_MIN_WIDTH + VIEWPORT_MARGIN * 2.0);
    let vp_h = f32::from(viewport.height).max(POPUP_MIN_HEIGHT + VIEWPORT_MARGIN * 2.0);
    let max_allowed_w = (vp_w - VIEWPORT_MARGIN * 2.0).max(160.0);

    let input_w = f32::from(anchor_box.size.width);
    let width_f = input_w
        .clamp(POPUP_MIN_WIDTH, POPUP_MAX_WIDTH)
        .min(max_allowed_w);

    let input_left = f32::from(anchor_box.origin.x);
    let input_right = f32::from(anchor_box.right());
    let desired_x = if input_w > POPUP_MAX_WIDTH {
        // Wide formula input (e.g. SummaryBarPanel): follow caret horizontally within the input.
        let caret_x = caret_bounds
            .map(|cb| f32::from(cb.origin.x))
            .unwrap_or(input_left);
        caret_x.clamp(input_left, (input_right - width_f).max(input_left))
    } else {
        input_left
    };
    let max_x = (vp_w - width_f - VIEWPORT_MARGIN).max(VIEWPORT_MARGIN);
    let x = desired_x.clamp(VIEWPORT_MARGIN, max_x);

    let est_list_h = ((item_count as f32) * POPUP_ROW_HEIGHT + 8.0).min(POPUP_MAX_LIST_HEIGHT);
    let est_total_h = est_list_h + POPUP_FOOTER_HEIGHT;

    let below_top = f32::from(anchor_box.bottom()) + POPUP_GAP;
    let above_bottom = f32::from(anchor_box.top()) - POPUP_GAP;
    let space_below = (vp_h - below_top - VIEWPORT_MARGIN).max(0.0);
    let space_above = (above_bottom - VIEWPORT_MARGIN).max(0.0);

    let flip_up = space_below < est_total_h && space_above > space_below;
    let (anchor, y, avail_h) = if flip_up {
        (Anchor::BottomLeft, above_bottom, space_above)
    } else {
        (Anchor::TopLeft, below_top, space_below)
    };

    let max_list_h =
        (avail_h - POPUP_FOOTER_HEIGHT).clamp(POPUP_MIN_HEIGHT, POPUP_MAX_LIST_HEIGHT);

    Some(AutocompletePopupLayout {
        anchor,
        position: point(px(x), px(y)),
        width: px(width_f),
        max_list_height: px(max_list_h),
        flipped_above: flip_up,
    })
}

fn is_input_composing(input: &Entity<InputState>, window: &mut Window, cx: &mut App) -> bool {
    if input.read(cx).is_composing() {
        return true;
    }
    input.update(cx, |state, cx| state.marked_text_range(window, cx).is_some())
}

type ColumnsProvider = Rc<dyn Fn(&App) -> Vec<ColumnSchema>>;

/// Reusable context-aware formula autocomplete view wrapping an existing `Entity<InputState>`.
///
/// Renders `Input::new(&input).small()` wrapped in action-capture handlers for `↑`/`↓`/`Enter`/
/// `Tab`/`Esc`/`Ctrl+Space` and mounts a deferred floating completion list anchored to the input
/// via stable `InputState` bounds APIs (`cursor`, `range_to_bounds`, `input_bounds`, `text_bounds`,
/// `is_composing`).
pub struct FormulaAutocompleteState {
    input: Entity<InputState>,
    context: FormulaAutocompleteContext,
    monospace: bool,
    open: bool,
    items: Vec<FormulaCompletionItem>,
    selected_idx: usize,
    scroll_handle: ScrollHandle,
    suppress_next_change: bool,
    dismissed_for_text: Option<(String, usize)>,
    deferred_popover: Option<DeferredPopover>,
    columns_provider: ColumnsProvider,
    _subscriptions: Vec<Subscription>,
}

impl FormulaAutocompleteState {
    pub fn new(
        input: Entity<InputState>,
        context: FormulaAutocompleteContext,
        columns_provider: impl Fn(&App) -> Vec<ColumnSchema> + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let sub = cx.subscribe_in(&input, window, |this, _state, event, window, cx| {
            match event {
                InputEvent::Change => {
                    this.handle_input_change(window, cx);
                }
                InputEvent::Blur => {
                    if this.open {
                        this.close(cx);
                    }
                }
                InputEvent::Focus | InputEvent::PressEnter { .. } => {}
            }
        });

        Self {
            input,
            context,
            monospace: true,
            open: false,
            items: Vec::new(),
            selected_idx: 0,
            scroll_handle: ScrollHandle::new(),
            suppress_next_change: false,
            dismissed_for_text: None,
            deferred_popover: None,
            columns_provider: Rc::new(columns_provider),
            _subscriptions: vec![sub],
        }
    }

    pub fn set_columns_provider(
        &mut self,
        provider: impl Fn(&App) -> Vec<ColumnSchema> + 'static,
    ) {
        self.columns_provider = Rc::new(provider);
    }

    pub fn is_open(&self) -> bool {
        self.open && !self.items.is_empty()
    }

    /// Suppresses automatic popup opening on the next programmatic `InputEvent::Change`
    /// (for example when a preset or cheat-sheet chip updates the input value).
    pub fn suppress_next_change(&mut self) {
        self.suppress_next_change = true;
    }

    pub fn close(&mut self, cx: &mut Context<Self>) {
        if self.open || !self.items.is_empty() || self.deferred_popover.is_some() {
            self.open = false;
            self.items.clear();
            self.selected_idx = 0;
            self.deferred_popover = None;
            cx.notify();
        }
    }

    /// Close the popup while retaining the nested `DeferredPopover` token for two deferred ticks
    /// so an enclosing `Popover` (`QuickAddColumnPopover` / `EditColumnPopover`) observes
    /// `has_nested_popup() == true` during its `on_mouse_down_out` check and stays open.
    fn close_preserving_outer_popover(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let retained = self.deferred_popover.take();
        self.open = false;
        self.items.clear();
        self.selected_idx = 0;
        if let Some(token) = retained {
            window.defer(cx, move |window, cx| {
                window.defer(cx, move |_, _| {
                    drop(token);
                });
            });
        }
        cx.notify();
    }

    fn handle_input_change(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.suppress_next_change {
            self.suppress_next_change = false;
            if self.open {
                self.close(cx);
            }
            return;
        }
        self.refresh_candidates(false, window, cx);
    }

    pub fn refresh_candidates(
        &mut self,
        allow_empty_input: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // AC-F5: strictly suppress during IME composition.
        if is_input_composing(&self.input, window, cx) {
            self.close(cx);
            return;
        }

        let focused = self.input.read(cx).focus_handle(cx).is_focused(window);
        if !focused && !allow_empty_input {
            self.close(cx);
            return;
        }

        let (full_text, cursor) = {
            let state = self.input.read(cx);
            let val = state.value().to_string();
            let cur = floor_char_boundary(&val, state.cursor());
            (val, cur)
        };

        if !allow_empty_input
            && self
                .dismissed_for_text
                .as_ref()
                .is_some_and(|(t, c)| *t == full_text && *c == cursor)
        {
            return;
        }
        self.dismissed_for_text = None;

        let before_cursor = &full_text[..cursor];
        if !allow_empty_input && before_cursor.trim().is_empty() {
            self.close(cx);
            return;
        }

        let columns = (self.columns_provider)(cx);
        let candidates = formula_autocomplete_for_columns(&columns, self.context, before_cursor);
        if candidates.is_empty() {
            self.close(cx);
            return;
        }

        let prev_key = self
            .items
            .get(self.selected_idx)
            .map(|i| (i.kind, i.insert_text.clone()));
        self.items = candidates;
        self.selected_idx = prev_key
            .and_then(|(k, ins)| {
                self.items
                    .iter()
                    .position(|i| i.kind == k && i.insert_text == ins)
            })
            .unwrap_or(0);
        self.open = true;
        if self.deferred_popover.is_none() {
            self.deferred_popover = Some(GlobalState::register_deferred_popover(cx));
        }
        cx.notify();
    }

    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let len = self.items.len();
        if len == 0 {
            return;
        }
        let next = (self.selected_idx as isize + delta).rem_euclid(len as isize) as usize;
        self.selected_idx = next;
        self.scroll_handle.scroll_to_item(next);
        cx.notify();
    }

    fn dismiss_via_escape(&mut self, cx: &mut Context<Self>) {
        let state = self.input.read(cx);
        let full_text = state.value().to_string();
        let cursor = floor_char_boundary(&full_text, state.cursor());
        self.dismissed_for_text = Some((full_text, cursor));
        self.close(cx);
    }

    fn accept_index(&mut self, idx: usize, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(item) = self.items.get(idx).cloned() else {
            return false;
        };
        let (full_text, cursor) = {
            let state = self.input.read(cx);
            let val = state.value().to_string();
            let cur = floor_char_boundary(&val, state.cursor());
            (val, cur)
        };
        let edit = compute_completion_edit(&full_text, cursor, &item);

        // Suppress synthetic re-open on the `InputEvent::Change` emitted by `replace()`,
        // while still allowing outer subscribers (e.g. live formula preview) to react.
        self.suppress_next_change = true;
        self.close_preserving_outer_popover(window, cx);

        self.input.update(cx, |input, cx| {
            input.set_selected_range(edit.replace_range, cx);
            input.replace(edit.replacement, window, cx);
            input.focus(window, cx);
        });
        true
    }

    fn accept_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.accept_index(self.selected_idx, window, cx)
    }

    fn render_popup(&self, window: &Window, cx: &mut Context<Self>) -> Option<gpui_kit::AnyElement> {
        if !self.is_open() {
            return None;
        }
        let state = self.input.read(cx);
        // Double safeguard against IME composition during render.
        if state.is_composing() {
            return None;
        }

        let input_bounds = state.input_bounds();
        let text_bounds = state.text_bounds();
        let cursor = state.cursor();
        let anchor_offset = self
            .items
            .first()
            .map(|i| i.replace_start.min(cursor))
            .unwrap_or(cursor);
        let caret_bounds = state
            .range_to_bounds(&(anchor_offset..anchor_offset))
            .or_else(|| state.range_to_bounds(&(cursor..cursor)));
        let viewport = window.viewport_size();

        let layout = compute_autocomplete_popup_layout(
            input_bounds,
            text_bounds,
            caret_bounds,
            viewport,
            self.items.len(),
        )?;

        let theme = cx.theme().clone();
        let is_dark = theme.is_dark();
        let locale = current_locale(cx);
        let selected_idx = self.selected_idx.min(self.items.len().saturating_sub(1));

        let mut list = v_flex()
            .id(("formula-ac-list", self.input.entity_id()))
            .w_full()
            .max_h(layout.max_list_height)
            .overflow_y_scroll()
            .track_scroll(&self.scroll_handle)
            .p(px(4.0))
            .gap(px(1.0));

        for (idx, item) in self.items.iter().enumerate() {
            let is_sel = idx == selected_idx;
            let (badge_text, badge_bg, badge_fg) = kind_badge_style(item.kind, is_dark, &theme);
            let use_mono = matches!(
                item.kind,
                FormulaCompletionKind::Function | FormulaCompletionKind::Variable
            );
            list = list.child(
                h_flex()
                    .id(("formula-ac-item", idx))
                    .w_full()
                    .h(px(POPUP_ROW_HEIGHT))
                    .px(px(7.0))
                    .gap(px(6.0))
                    .items_center()
                    .justify_between()
                    .rounded(px(4.0))
                    .cursor_pointer()
                    .bg(if is_sel {
                        theme.primary.opacity(0.14)
                    } else {
                        theme.popover
                    })
                    .hover(|s| {
                        s.bg(if is_sel {
                            theme.primary.opacity(0.18)
                        } else {
                            theme.secondary
                        })
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.accept_index(idx, window, cx);
                        }),
                    )
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .px(px(4.0))
                                    .py(px(1.0))
                                    .rounded(px(3.0))
                                    .bg(badge_bg)
                                    .text_size(px(9.5))
                                    .line_height(px(12.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .font_family(theme.mono_font_family.clone())
                                    .text_color(badge_fg)
                                    .child(badge_text),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .when(use_mono, |el| {
                                        el.font_family(theme.mono_font_family.clone())
                                    })
                                    .font_weight(if is_sel {
                                        FontWeight::MEDIUM
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .text_color(theme.foreground)
                                    .child(item.label.clone()),
                            ),
                    )
                    .when_some(item.detail.clone(), |el, detail| {
                        el.child(
                            div()
                                .flex_shrink_0()
                                .max_w(px(110.0))
                                .truncate()
                                .text_size(px(10.5))
                                .font_family(theme.mono_font_family.clone())
                                .text_color(theme.muted_foreground)
                                .child(detail),
                        )
                    }),
            );
        }

        let active_desc = self
            .items
            .get(selected_idx)
            .and_then(|item| match locale {
                Locale::En => item.desc_en.as_deref().or(item.desc_zh.as_deref()),
                Locale::ZhCn => item.desc_zh.as_deref().or(item.desc_en.as_deref()),
            })
            .unwrap_or("");

        let footer = h_flex()
            .w_full()
            .h(px(POPUP_FOOTER_HEIGHT))
            .px(px(8.0))
            .gap(px(8.0))
            .items_center()
            .justify_between()
            .border_t_1()
            .border_color(theme.border.opacity(0.6))
            .bg(theme.secondary.opacity(0.5))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(10.5))
                    .text_color(theme.muted_foreground)
                    .child(active_desc.to_string()),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(px(10.0))
                    .font_family(theme.mono_font_family.clone())
                    .text_color(theme.muted_foreground)
                    .child("↑↓ · ↵/Tab · Esc"),
            );

        let popup_card = v_flex()
            .id(("formula-ac-popup", self.input.entity_id()))
            .occlude()
            .w(layout.width)
            .rounded(px(6.0))
            .border_1()
            .border_color(theme.border)
            .bg(theme.popover)
            .shadow_lg()
            .overflow_hidden()
            // Prevent clicking the popup from blurring the formula input.
            .capture_any_mouse_down(|_, window, _| window.prevent_default())
            .on_mouse_down_out(cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                let ib = this.input.read(cx).input_bounds();
                if !ib.contains(&event.position) {
                    this.close(cx);
                }
            }))
            .child(list)
            .child(footer);

        Some(
            deferred(
                anchored()
                    .anchor(layout.anchor)
                    .position(layout.position)
                    .snap_to_window_with_margin(px(VIEWPORT_MARGIN))
                    .child(popup_card),
            )
            .with_priority(POPUP_PRIORITY + 10)
            .into_any_element(),
        )
    }
}

fn kind_badge_style(
    kind: FormulaCompletionKind,
    is_dark: bool,
    theme: &gpui_kit::component::theme::Theme,
) -> (&'static str, gpui_kit::Hsla, gpui_kit::Hsla) {
    match kind {
        FormulaCompletionKind::Column => ("col", theme.primary.opacity(0.14), theme.primary),
        FormulaCompletionKind::Variable => {
            let fg = theme::live_accent(is_dark);
            ("var", fg.opacity(0.14), fg)
        }
        FormulaCompletionKind::Function => {
            let fg = theme::warning_color(is_dark);
            ("fn", fg.opacity(0.15), fg)
        }
        FormulaCompletionKind::SelectOption => {
            let fg = theme::live_accent(is_dark);
            ("opt", fg.opacity(0.16), fg)
        }
    }
}

impl Render for FormulaAutocompleteState {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let popup = self.render_popup(window, cx);

        div()
            .w_full()
            .when(self.monospace, |el| {
                el.font_family(theme.mono_font_family.clone())
            })
            .capture_action(cx.listener(|this, _: &MoveDown, window, cx| {
                if !this.is_open() || is_input_composing(&this.input, window, cx) {
                    return;
                }
                this.move_selection(1, cx);
                cx.stop_propagation();
            }))
            .capture_action(cx.listener(|this, _: &MoveUp, window, cx| {
                if !this.is_open() || is_input_composing(&this.input, window, cx) {
                    return;
                }
                this.move_selection(-1, cx);
                cx.stop_propagation();
            }))
            .capture_action(cx.listener(|this, action: &Enter, window, cx| {
                if action.secondary || action.shift {
                    return;
                }
                if !this.is_open() || is_input_composing(&this.input, window, cx) {
                    return;
                }
                this.accept_selected(window, cx);
                cx.stop_propagation();
            }))
            .capture_action(cx.listener(|this, _: &IndentInline, window, cx| {
                if !this.is_open() || is_input_composing(&this.input, window, cx) {
                    return;
                }
                this.accept_selected(window, cx);
                cx.stop_propagation();
            }))
            .capture_action(cx.listener(|this, _: &Escape, window, cx| {
                if !this.is_open() || is_input_composing(&this.input, window, cx) {
                    return;
                }
                this.dismiss_via_escape(cx);
                cx.stop_propagation();
            }))
            .capture_action(cx.listener(|this, _: &Cancel, window, cx| {
                if !this.is_open() || is_input_composing(&this.input, window, cx) {
                    return;
                }
                this.dismiss_via_escape(cx);
                cx.stop_propagation();
            }))
            .capture_action(cx.listener(|this, _: &ShowCompletions, window, cx| {
                if is_input_composing(&this.input, window, cx) {
                    return;
                }
                this.refresh_candidates(true, window, cx);
                if this.is_open() {
                    cx.stop_propagation();
                }
            }))
            .child(Input::new(&self.input).small())
            .children(popup)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{point, px, size};

    fn apply_edit(text: &str, edit: &ComputedCompletionEdit) -> (String, usize) {
        let mut out = String::new();
        out.push_str(&text[..edit.replace_range.start]);
        out.push_str(&edit.replacement);
        out.push_str(&text[edit.replace_range.end..]);
        (out, edit.next_cursor)
    }

    #[test]
    fn select_option_completion_closes_or_jumps_matching_quote() {
        let item_dq = FormulaCompletionItem {
            kind: FormulaCompletionKind::SelectOption,
            label: "Done".into(),
            insert_text: "Done".into(),
            replace_start: 15,
            detail: Some("status".into()),
            desc_en: None,
            desc_zh: None,
        };

        // 1. No closing quote after cursor -> appends closing `"`
        let text_open = r#"row.status == "Do"#;
        let edit = compute_completion_edit(text_open, text_open.len(), &item_dq);
        let (out, next_cur) = apply_edit(text_open, &edit);
        assert_eq!(out, r#"row.status == "Done""#);
        assert_eq!(next_cur, out.len());

        // 2. Existing matching closing quote right after cursor -> does NOT duplicate, jumps past `"`
        let text_closed = r#"row.status == "Do""#;
        let edit2 = compute_completion_edit(text_closed, 17, &item_dq);
        let (out2, next_cur2) = apply_edit(text_closed, &edit2);
        assert_eq!(out2, r#"row.status == "Done""#);
        assert_eq!(next_cur2, out2.len());

        // 3. Existing matching closing quote followed by more code -> jumps right past closing `"`
        let text_mid = r#"row.status == "Do" && row.x"#;
        let edit3 = compute_completion_edit(text_mid, 17, &item_dq);
        let (out3, next_cur3) = apply_edit(text_mid, &edit3);
        assert_eq!(out3, r#"row.status == "Done" && row.x"#);
        assert_eq!(&out3[next_cur3..], " && row.x");

        // 4. Single quote without closing quote in `.includes('Ur)` -> appends `'` before `)`
        let item_sq = FormulaCompletionItem {
            kind: FormulaCompletionKind::SelectOption,
            label: "Urgent".into(),
            insert_text: "Urgent".into(),
            replace_start: 19,
            detail: Some("tags".into()),
            desc_en: None,
            desc_zh: None,
        };
        let text_inc = "row.tags.includes('Ur)";
        let edit4 = compute_completion_edit(text_inc, 21, &item_sq);
        let (out4, next_cur4) = apply_edit(text_inc, &edit4);
        assert_eq!(out4, "row.tags.includes('Urgent')");
        assert_eq!(&out4[next_cur4..], ")");

        // 5. Single quote WITH existing closing quote in `.includes('Ur')` -> jumps past `'`
        let text_inc_closed = "row.tags.includes('Ur')";
        let edit5 = compute_completion_edit(text_inc_closed, 21, &item_sq);
        let (out5, next_cur5) = apply_edit(text_inc_closed, &edit5);
        assert_eq!(out5, "row.tags.includes('Urgent')");
        assert_eq!(&out5[next_cur5..], ")");

        // 6. Non-matching quote after cursor (`'` after opening `"`) -> still appends matching `"`
        let text_mismatch = r#"row.status == "Do'"#;
        let edit6 = compute_completion_edit(text_mismatch, 17, &item_dq);
        let (out6, _) = apply_edit(text_mismatch, &edit6);
        assert_eq!(out6, r#"row.status == "Done"'"#);
    }

    #[test]
    fn column_and_function_completion_edit_handles_cjk_utf8_offsets() {
        let before = "if (row.完日";
        let item = FormulaCompletionItem {
            kind: FormulaCompletionKind::Column,
            label: "完成日期 (finish_date)".into(),
            insert_text: "row.finish_date".into(),
            replace_start: 4,
            detail: Some("date".into()),
            desc_en: None,
            desc_zh: None,
        };
        let full = format!("{before})");
        let edit = compute_completion_edit(&full, before.len(), &item);
        let (out, next_cur) = apply_edit(&full, &edit);
        assert_eq!(out, "if (row.finish_date)");
        assert_eq!(&out[next_cur..], ")");
    }

    #[test]
    fn popup_layout_places_below_and_flips_above_when_bottom_space_is_tight() {
        let viewport = size(px(1200.0), px(700.0));

        // Near top -> places below input
        let top_input = Bounds::new(point(px(100.0), px(120.0)), size(px(320.0), px(28.0)));
        let layout_below = compute_autocomplete_popup_layout(top_input, None, None, viewport, 5)
            .expect("layout below");
        assert!(!layout_below.flipped_above);
        assert_eq!(layout_below.anchor, Anchor::TopLeft);
        assert_eq!(layout_below.position.y, px(120.0 + 28.0 + POPUP_GAP));
        assert_eq!(layout_below.position.x, px(100.0));
        assert_eq!(layout_below.width, px(320.0));

        // Near bottom -> flips above input
        let bottom_input = Bounds::new(point(px(100.0), px(620.0)), size(px(320.0), px(28.0)));
        let layout_above = compute_autocomplete_popup_layout(bottom_input, None, None, viewport, 6)
            .expect("layout above");
        assert!(layout_above.flipped_above);
        assert_eq!(layout_above.anchor, Anchor::BottomLeft);
        assert_eq!(layout_above.position.y, px(620.0 - POPUP_GAP));

        // Wide input -> follows caret horizontally within input bounds
        let wide_input = Bounds::new(point(px(50.0), px(120.0)), size(px(640.0), px(28.0)));
        let caret = Bounds::new(point(px(260.0), px(124.0)), size(px(2.0), px(18.0)));
        let layout_wide =
            compute_autocomplete_popup_layout(wide_input, None, Some(caret), viewport, 4)
                .expect("layout wide");
        assert_eq!(layout_wide.width, px(POPUP_MAX_WIDTH));
        assert_eq!(layout_wide.position.x, px(260.0));

        // Empty input bounds falls back to text_bounds; empty candidates returns None
        let zero_bounds = Bounds::default();
        let tb = Bounds::new(point(px(40.0), px(80.0)), size(px(200.0), px(24.0)));
        assert!(compute_autocomplete_popup_layout(zero_bounds, Some(tb), None, viewport, 3).is_some());
        assert!(compute_autocomplete_popup_layout(zero_bounds, None, None, viewport, 3).is_none());
        assert!(compute_autocomplete_popup_layout(top_input, None, None, viewport, 0).is_none());
    }

    #[gpui_kit::test]
    fn formula_autocomplete_gpui_keyboard_ime_and_quote_closure(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::cell::Cell;
        use std::rc::Rc;
        use gpui_kit::{AppContext as _, EntityInputHandler as _};
        use teabloom_core::{ColType, ColumnOptions, SelectOption};

        cx.update(|cx| {
            gpui_kit::init(cx);
        });

        let sample_columns = vec![
            ColumnSchema {
                id: 1,
                table_id: 1,
                name: "status".into(),
                display_name: "状态".into(),
                col_type: ColType::SingleSelect,
                is_formula: false,
                formula_expr: None,
                formula_version: 0,
                options: ColumnOptions {
                    choices: vec![
                        SelectOption::new("Todo", None),
                        SelectOption::new("Done", None),
                    ],
                    ..Default::default()
                },
                width_px: 120.0,
                position: 0,
            },
            ColumnSchema {
                id: 2,
                table_id: 1,
                name: "finish_date".into(),
                display_name: "完成日期".into(),
                col_type: ColType::Date,
                is_formula: false,
                formula_expr: None,
                formula_version: 0,
                options: ColumnOptions::default(),
                width_px: 120.0,
                position: 1,
            },
            ColumnSchema {
                id: 3,
                table_id: 1,
                name: "tags".into(),
                display_name: "标签".into(),
                col_type: ColType::MultiSelect,
                is_formula: false,
                formula_expr: None,
                formula_version: 0,
                options: ColumnOptions {
                    choices: vec![
                        SelectOption::new("Urgent", None),
                        SelectOption::new("Bug", None),
                    ],
                    ..Default::default()
                },
                width_px: 120.0,
                position: 2,
            },
        ];

        struct HostView {
            input: Entity<InputState>,
            ac: Entity<FormulaAutocompleteState>,
            outer_escape_count: Rc<Cell<usize>>,
            _sub: Subscription,
        }

        impl Render for HostView {
            fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let outer_esc = self.outer_escape_count.clone();
                div()
                    .w(px(400.0))
                    .h(px(300.0))
                    .on_action(cx.listener(move |_this, _: &Escape, _window, _cx| {
                        outer_esc.set(outer_esc.get() + 1);
                    }))
                    .child(self.ac.clone())
            }
        }

        let outer_enter_count = Rc::new(Cell::new(0usize));
        let outer_escape_count = Rc::new(Cell::new(0usize));
        let enter_c = outer_enter_count.clone();
        let esc_c = outer_escape_count.clone();

        let (view, cx) = cx.add_window_view(move |window, cx| {
            let input = cx.new(|cx| InputState::new(window, cx));
            let cols = sample_columns.clone();
            let ac = cx.new(|cx| {
                FormulaAutocompleteState::new(
                    input.clone(),
                    FormulaAutocompleteContext::Trigger,
                    move |_| cols.clone(),
                    window,
                    cx,
                )
            });
            let enter_sub_c = enter_c.clone();
            let sub = cx.subscribe_in(&input, window, move |_this, _st, ev, _win, _cx| {
                if matches!(ev, InputEvent::PressEnter { .. }) {
                    enter_sub_c.set(enter_sub_c.get() + 1);
                }
            });
            HostView {
                input,
                ac,
                outer_escape_count: esc_c,
                _sub: sub,
            }
        });

        let (input, ac) = view.read_with(cx, |v, _| (v.input.clone(), v.ac.clone()));

        // Focus the input and render a frame
        cx.update(|window, cx| {
            input.update(cx, |s, cx| s.focus(window, cx));
        });
        cx.run_until_parked();

        // 1. Typing `row.` opens autocomplete with 3 physical columns
        cx.update(|window, cx| {
            input.update(cx, |s, cx| s.insert("row.", window, cx));
        });
        cx.run_until_parked();
        ac.read_with(cx, |s, _| {
            assert!(s.is_open(), "autocomplete should open on `row.`");
            assert_eq!(s.items.len(), 3);
            assert_eq!(s.selected_idx, 0);
        });

        // 2. AC-F4: Down moves selection; Enter accepts WITHOUT triggering outer PressEnter
        cx.simulate_keystrokes("down");
        cx.run_until_parked();
        ac.read_with(cx, |s, _| {
            assert_eq!(s.selected_idx, 1);
        });
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(
            input.read_with(cx, |s, _| s.value().to_string()),
            "row.finish_date"
        );
        assert_eq!(
            outer_enter_count.get(),
            0,
            "Enter while autocomplete is open must NOT fire outer PressEnter / save"
        );
        ac.read_with(cx, |s, _| assert!(!s.is_open()));

        // 3. AC-F4: Esc closes autocomplete ONLY and does NOT bubble to outer popover/dialog
        cx.update(|window, cx| {
            input.update(cx, |s, cx| s.replace_all("row.", window, cx));
        });
        cx.run_until_parked();
        ac.read_with(cx, |s, _| assert!(s.is_open()));
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        ac.read_with(cx, |s, _| assert!(!s.is_open()));
        assert_eq!(
            outer_escape_count.get(),
            0,
            "First Esc must only close autocomplete, not outer popover"
        );
        // Second Esc (autocomplete already closed) bubbles to outer container!
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(
            outer_escape_count.get(),
            1,
            "Second Esc should bubble to outer popover"
        );

        // 4. AC-F4: Tab accepts SelectOption and closes right quote when missing
        cx.update(|window, cx| {
            input.update(cx, |s, cx| s.replace_all(r#"row.status == "Do"#, window, cx));
        });
        cx.run_until_parked();
        ac.read_with(cx, |s, _| {
            assert!(s.is_open());
            assert_eq!(s.items[0].label, "Done");
        });
        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        assert_eq!(
            input.read_with(cx, |s, _| s.value().to_string()),
            r#"row.status == "Done""#
        );

        // 5. CTO requirement: SelectOption with existing closing quote does NOT duplicate quote & jumps past it
        cx.update(|window, cx| {
            input.update(cx, |s, cx| {
                s.set_value(r#"row.status == "Do""#, window, cx);
                s.set_selected_range(17..17, cx);
            });
            ac.update(cx, |s, cx| s.refresh_candidates(false, window, cx));
        });
        cx.run_until_parked();
        ac.read_with(cx, |s, _| assert!(s.is_open()));
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        input.read_with(cx, |s, _| {
            assert_eq!(s.value().as_ref(), r#"row.status == "Done""#);
            assert_eq!(s.cursor(), r#"row.status == "Done""#.len());
        });

        // 6. No match auto-hides
        cx.update(|window, cx| {
            input.update(cx, |s, cx| s.replace_all("row.no_such_col", window, cx));
        });
        cx.run_until_parked();
        ac.read_with(cx, |s, _| assert!(!s.is_open()));

        // 7. AC-F5: IME composition suppresses autocomplete completely
        cx.update(|window, cx| {
            input.update(cx, |s, cx| {
                s.replace_all("row.", window, cx);
                s.replace_and_mark_text_in_range(None, "zh", None, window, cx);
            });
        });
        cx.run_until_parked();
        input.read_with(cx, |s, _| assert!(s.is_composing()));
        ac.read_with(cx, |s, _| {
            assert!(!s.is_open(), "autocomplete must never open during IME composition");
        });

        // 8. Cursor-position snippet insert (replaces at cursor, not appended to end)
        cx.update(|window, cx| {
            input.update(cx, |s, cx| {
                s.set_value("row.status === 'Done' ?  : null", window, cx);
                s.set_selected_range(24..24, cx);
                s.replace("today()", window, cx);
            });
        });
        cx.run_until_parked();
        assert_eq!(
            input.read_with(cx, |s, _| s.value().to_string()),
            "row.status === 'Done' ? today() : null"
        );
    }
}
