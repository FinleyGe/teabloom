use std::ops::Range;

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontStyle, FontWeight, HighlightStyle, InteractiveElement as _,
    IntoElement, KeyDownEvent, MouseButton, ParentElement as _, StatefulInteractiveElement as _,
    Styled as _, StyledText, Window, div, hsla, px,
};
use teabloom_core::{
    ChangelogCategory, ChangelogRelease, GITHUB_RELEASES_URL, MarkdownInline,
    embedded_changelog_releases, is_safe_url,
};

fn current_app_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

use crate::i18n::{Locale, current_locale};
use crate::theme;

use super::{CloseSettings, OpenChangelog, ToggleCommandPalette, WorkspaceView};

pub(super) struct ChangelogModalState {
    pub(super) focus_handle: gpui_kit::FocusHandle,
    pub(super) previous_focus: Option<gpui_kit::FocusHandle>,
    pub(super) releases: Vec<ChangelogRelease>,
}

fn category_label(category: ChangelogCategory, heading: &str, locale: Locale) -> String {
    match category {
        ChangelogCategory::Added => locale.changelog_category_added().to_string(),
        ChangelogCategory::Changed => locale.changelog_category_changed().to_string(),
        ChangelogCategory::Fixed => locale.changelog_category_fixed().to_string(),
        ChangelogCategory::Deprecated => locale.changelog_category_deprecated().to_string(),
        ChangelogCategory::Removed => locale.changelog_category_removed().to_string(),
        ChangelogCategory::Security => locale.changelog_category_security().to_string(),
        ChangelogCategory::Other => {
            if heading.trim().is_empty() {
                locale.changelog_category_other().to_string()
            } else {
                heading.trim().to_string()
            }
        }
    }
}

fn category_accent(
    category: ChangelogCategory,
    is_dark: bool,
    theme: &gpui_kit::component::theme::Theme,
) -> gpui_kit::Hsla {
    match category {
        ChangelogCategory::Added => theme::live_accent(is_dark),
        ChangelogCategory::Changed => theme::warning_color(is_dark),
        ChangelogCategory::Fixed => theme.primary,
        ChangelogCategory::Deprecated => theme::warning_color(is_dark),
        ChangelogCategory::Removed | ChangelogCategory::Security => theme::error_color(is_dark),
        ChangelogCategory::Other => theme.muted_foreground,
    }
}

fn render_changelog_inlines(
    inlines: &[MarkdownInline],
    theme: &gpui_kit::component::theme::Theme,
) -> StyledText {
    let mut text = String::new();
    let mut highlights: Vec<(Range<usize>, HighlightStyle)> = Vec::new();
    let code_bg = theme.secondary;

    for span in inlines {
        let start = text.len();
        match span {
            MarkdownInline::Text(s) => {
                text.push_str(s);
            }
            MarkdownInline::Bold(s) => {
                text.push_str(s);
                let end = text.len();
                if end > start {
                    highlights.push((
                        start..end,
                        HighlightStyle {
                            font_weight: Some(FontWeight::SEMIBOLD),
                            color: Some(theme.foreground),
                            ..Default::default()
                        },
                    ));
                }
            }
            MarkdownInline::Italic(s) => {
                text.push_str(s);
                let end = text.len();
                if end > start {
                    highlights.push((
                        start..end,
                        HighlightStyle {
                            font_style: Some(FontStyle::Italic),
                            ..Default::default()
                        },
                    ));
                }
            }
            MarkdownInline::Code(s) => {
                text.push(' ');
                text.push_str(s);
                text.push(' ');
                let end = text.len();
                if end > start {
                    highlights.push((
                        start..end,
                        HighlightStyle {
                            color: Some(theme.foreground),
                            background_color: Some(code_bg),
                            font_weight: Some(FontWeight::MEDIUM),
                            ..Default::default()
                        },
                    ));
                }
            }
        }
    }

    StyledText::new(text).with_highlights(highlights)
}

impl WorkspaceView {
    pub fn open_changelog_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Always close command palette when opening changelog.
        // If the palette was open, window.focused(cx) still points to the destroyed
        // CommandPaletteState::input FocusHandle — do not capture that dangling handle.
        let closed_palette = self.command_palette.take().is_some();

        if let Some(modal) = &self.changelog_modal {
            modal.focus_handle.focus(window, cx);
            cx.notify();
            return;
        }

        let previous_focus = if closed_palette {
            None
        } else {
            window.focused(cx)
        };
        let focus_handle = cx.focus_handle();
        let releases = embedded_changelog_releases();
        focus_handle.focus(window, cx);

        self.changelog_modal = Some(ChangelogModalState {
            focus_handle,
            previous_focus,
            releases,
        });
        cx.notify();
    }

    pub fn close_changelog_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(modal) = self.changelog_modal.take() else {
            return;
        };

        if let Some(prev) = modal.previous_focus {
            prev.focus(window, cx);
        } else if self.settings_page.is_some() {
            self.focus_handle.focus(window, cx);
        } else {
            self.focus_grid(window, cx);
        }
        cx.notify();
    }

    pub(super) fn render_changelog_modal(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let modal = self.changelog_modal.as_ref()?;
        let locale = current_locale(cx);
        let theme = cx.theme().clone();
        let is_dark = theme.is_dark();
        let backdrop_bg = if is_dark {
            hsla(0.0, 0.0, 0.0, 0.58)
        } else {
            hsla(0.0, 0.0, 0.0, 0.30)
        };
        let mono_font = theme.mono_font_family.clone();
        let cur_ver = current_app_version();

        let mut body_content = v_flex()
            .id("changelog-modal-body")
            .flex_1()
            .min_h_0()
            .w_full()
            .p_5()
            .gap_5()
            .overflow_y_scroll();

        if modal.releases.is_empty() {
            body_content = body_content.child(
                div()
                    .w_full()
                    .py_8()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(locale.changelog_empty()),
            );
        } else {
            for (rel_idx, release) in modal.releases.iter().enumerate() {
                let heading_text = if release.is_unreleased {
                    locale.changelog_unreleased().to_string()
                } else {
                    format!("v{}", release.version)
                };

                let mut release_card = v_flex()
                    .id(("changelog-release", rel_idx))
                    .w_full()
                    .p_4()
                    .gap_3()
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.sidebar.opacity(if is_dark { 0.55 } else { 0.45 }))
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .pb_2()
                            .border_b_1()
                            .border_color(theme.border)
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_base()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.foreground)
                                            .child(heading_text),
                                    )
                                    .when(release.is_unreleased, |el| {
                                        el.child(
                                            div()
                                                .px(px(7.0))
                                                .py(px(1.5))
                                                .rounded(px(999.0))
                                                .bg(theme.primary.opacity(if is_dark {
                                                    0.20
                                                } else {
                                                    0.12
                                                }))
                                                .text_xs()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(theme.primary)
                                                .child(locale.changelog_unreleased_badge()),
                                        )
                                    }),
                            )
                            .when_some(release.date.clone(), |el, date| {
                                el.child(
                                    div()
                                        .text_xs()
                                        .font_family(mono_font.clone())
                                        .text_color(theme.muted_foreground)
                                        .child(date),
                                )
                            }),
                    );

                for section in &release.sections {
                    let accent = category_accent(section.category, is_dark, &theme);
                    let badge_bg = accent.opacity(if is_dark { 0.18 } else { 0.12 });
                    let badge_label = category_label(section.category, &section.heading, locale);

                    let mut section_el = v_flex().w_full().gap_2().child(
                        h_flex().items_center().child(
                            div()
                                .px(px(8.0))
                                .py(px(2.0))
                                .rounded(px(999.0))
                                .bg(badge_bg)
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(accent)
                                .child(badge_label),
                        ),
                    );

                    let mut list_el = v_flex().w_full().gap(px(6.0));
                    for item in &section.items {
                        list_el = list_el.child(
                            h_flex()
                                .w_full()
                                .items_start()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .pt(px(2.0))
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child("•"),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_sm()
                                        .text_color(theme.foreground)
                                        .child(render_changelog_inlines(item, &theme)),
                                ),
                        );
                    }

                    section_el = section_el.child(list_el);
                    release_card = release_card.child(section_el);
                }

                body_content = body_content.child(release_card);
            }
        }

        Some(
            div()
                .id("changelog-modal-backdrop")
                .key_context("TeabloomChangelogModal")
                .track_focus(&modal.focus_handle)
                .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" {
                        this.close_changelog_modal(window, cx);
                        cx.stop_propagation();
                        return;
                    }
                    // Allow QuitApp (Cmd/Ctrl+Q) through, block everything else from leaking to
                    // underlying workspace/grid/settings shortcuts.
                    let is_quit = event.keystroke.key == "q"
                        && (event.keystroke.modifiers.platform
                            || event.keystroke.modifiers.control);
                    if !is_quit {
                        cx.stop_propagation();
                    }
                }))
                .on_action(cx.listener(|_, _: &CloseSettings, _, cx| {
                    cx.stop_propagation();
                }))
                .on_action(cx.listener(|_, _: &ToggleCommandPalette, _, cx| {
                    cx.stop_propagation();
                }))
                .on_action(cx.listener(|_, _: &OpenChangelog, _, cx| {
                    cx.stop_propagation();
                }))
                .absolute()
                .inset_0()
                .flex()
                .justify_center()
                .items_center()
                .p_4()
                .bg(backdrop_bg)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| {
                        cx.stop_propagation();
                        this.close_changelog_modal(window, cx);
                    }),
                )
                .child(
                    v_flex()
                        .id("changelog-modal-card")
                        .w(px(680.0))
                        .max_w_full()
                        .max_h(px(720.0))
                        .rounded(px(12.0))
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.background)
                        .shadow_lg()
                        .overflow_hidden()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        // Fixed header
                        .child(
                            h_flex()
                                .flex_shrink_0()
                                .w_full()
                                .px_5()
                                .py_4()
                                .items_center()
                                .justify_between()
                                .border_b_1()
                                .border_color(theme.border)
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_2()
                                        .min_w_0()
                                        .child(
                                            Icon::new(IconName::FileText)
                                                .size(px(16.0))
                                                .text_color(theme.primary),
                                        )
                                        .child(
                                            div()
                                                .text_base()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(theme.foreground)
                                                .child(locale.changelog_title()),
                                        )
                                        .child(
                                            div()
                                                .px(px(6.0))
                                                .py(px(1.5))
                                                .rounded(px(4.0))
                                                .bg(theme.secondary)
                                                .text_xs()
                                                .font_family(mono_font)
                                                .text_color(theme.muted_foreground)
                                                .child(format!("v{cur_ver}")),
                                        ),
                                )
                                .child(
                                    Button::new("btn-close-changelog-modal")
                                        .xsmall()
                                        .ghost()
                                        .icon(IconName::Close)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.close_changelog_modal(window, cx);
                                        })),
                                ),
                        )
                        // Scrollable body
                        .child(body_content)
                        // Fixed footer
                        .child(
                            h_flex()
                                .flex_shrink_0()
                                .w_full()
                                .px_5()
                                .py_3()
                                .items_center()
                                .justify_between()
                                .border_t_1()
                                .border_color(theme.border)
                                .bg(theme.sidebar)
                                .child(
                                    Button::new("btn-changelog-github-releases")
                                        .small()
                                        .ghost()
                                        .icon(IconName::ArrowUpRight)
                                        .label(locale.changelog_github_releases())
                                        .on_click(cx.listener(|_, _, _, cx| {
                                            if is_safe_url(GITHUB_RELEASES_URL) {
                                                cx.open_url(GITHUB_RELEASES_URL);
                                            }
                                        })),
                                )
                                .child(
                                    Button::new("btn-changelog-close-footer")
                                        .small()
                                        .outline()
                                        .label(locale.btn_close())
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.close_changelog_modal(window, cx);
                                        })),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }
}
