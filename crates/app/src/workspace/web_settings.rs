#![cfg(target_family = "wasm")]

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, InteractiveElement as _, IntoElement, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, Window, div, px,
};

use crate::i18n::{I18n, LocalePreference, current_locale, current_preference};
use crate::sheets::{SettingsForm, SettingsSection};
use crate::theme::{self, ThemePreference};
use crate::web_platform::save_web_pref;

use super::{CloseSettings, OpenChangelog, ToggleCommandPalette, WorkspaceView};

impl WorkspaceView {
    pub fn open_settings_page(
        &mut self,
        _section: SettingsSection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_active_edit(window, cx);
        self.close_column_popovers(cx);
        self.command_palette = None;
        self.settings_page = Some(SettingsForm::new_web(SettingsSection::General));
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    pub fn open_new_workspace_editor(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {}

    pub fn toggle_settings_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings_page.is_some() {
            self.close_settings_page(window, cx);
        } else {
            self.open_settings_page(SettingsSection::General, window, cx);
        }
    }

    pub fn close_settings_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings_page.take().is_some() {
            self.focus_grid(window, cx);
            cx.notify();
        }
    }

    pub(super) fn set_locale_preference(
        &mut self,
        pref: LocalePreference,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        save_web_pref("locale", pref.as_config_str());
        cx.set_global(I18n::with_preference(pref));
        let placeholder = current_locale(cx).filter_placeholder();
        self.filter_input.update(cx, |state, cx| {
            state.set_placeholder(placeholder, window, cx);
        });
        cx.notify();
    }

    pub(super) fn set_theme_preference(
        &mut self,
        pref: ThemePreference,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        save_web_pref("theme", pref.as_config_str());
        theme::apply_theme_preference(pref, Some(window), cx);
        cx.notify();
    }

    pub fn toggle_dark_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = if cx.theme().is_dark() {
            ThemePreference::Light
        } else {
            ThemePreference::Dark
        };
        self.set_theme_preference(next, window, cx);
    }

    pub(super) fn render_settings_page(
        &self,
        _settings: &SettingsForm,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let locale = current_locale(cx);
        let theme_pref = theme::current_theme_preference(cx);
        let locale_pref = current_preference(cx);

        let theme_btn = |id: &'static str, label: &'static str, target: ThemePreference| {
            let active = theme_pref == target;
            Button::new(id)
                .small()
                .when(active, |b| b.primary())
                .when(!active, |b| b.outline())
                .label(label)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.set_theme_preference(target, window, cx);
                }))
        };

        let locale_btn = |id: &'static str, label: &'static str, target: LocalePreference| {
            let active = locale_pref == target;
            Button::new(id)
                .small()
                .when(active, |b| b.primary())
                .when(!active, |b| b.outline())
                .label(label)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.set_locale_preference(target, window, cx);
                }))
        };

        v_flex()
            .id("web-settings-page")
            .key_context("TeabloomSettings")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &CloseSettings, window, cx| {
                this.close_settings_page(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleCommandPalette, window, cx| {
                this.toggle_command_palette(window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenChangelog, window, cx| {
                this.open_changelog_modal(window, cx);
            }))
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(
                h_flex()
                    .w_full()
                    .h(px(48.0))
                    .px(px(20.0))
                    .border_b_1()
                    .border_color(theme.border)
                    .bg(theme.sidebar)
                    .items_center()
                    .justify_between()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Icon::new(IconName::Settings)
                                    .size(px(16.0))
                                    .text_color(theme.primary),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child(locale.menu_settings()),
                            ),
                    )
                    .child(
                        Button::new("web-settings-back")
                            .small()
                            .ghost()
                            .icon(Icon::new(IconName::ArrowLeft).size(px(14.0)))
                            .label(locale.settings_back_to_workspace())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.close_settings_page(window, cx);
                            })),
                    ),
            )
            .child(
                v_flex()
                    .id("web-settings-scroll")
                    .flex_1()
                    .overflow_y_scroll()
                    .p(px(28.0))
                    .gap(px(20.0))
                    .max_w(px(680.0))
                    .child(
                        v_flex()
                            .p(px(18.0))
                            .gap(px(14.0))
                            .rounded(px(8.0))
                            .border_1()
                            .border_color(theme.border)
                            .bg(theme.popover)
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child(locale.pick("Appearance", "外观主题")),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(theme_btn(
                                        "web-theme-system",
                                        locale.theme_follow_system(),
                                        ThemePreference::System,
                                    ))
                                    .child(theme_btn(
                                        "web-theme-light",
                                        locale.theme_light(),
                                        ThemePreference::Light,
                                    ))
                                    .child(theme_btn(
                                        "web-theme-dark",
                                        locale.theme_dark(),
                                        ThemePreference::Dark,
                                    )),
                            ),
                    )
                    .child(
                        v_flex()
                            .p(px(18.0))
                            .gap(px(14.0))
                            .rounded(px(8.0))
                            .border_1()
                            .border_color(theme.border)
                            .bg(theme.popover)
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child(locale.settings_language_heading()),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(locale_btn(
                                        "web-locale-system",
                                        locale.lang_follow_system(),
                                        LocalePreference::System,
                                    ))
                                    .child(locale_btn(
                                        "web-locale-en",
                                        "English",
                                        LocalePreference::En,
                                    ))
                                    .child(locale_btn(
                                        "web-locale-zh",
                                        "简体中文",
                                        LocalePreference::ZhCn,
                                    )),
                            ),
                    )
                    .child(
                        h_flex()
                            .p(px(18.0))
                            .rounded(px(8.0))
                            .border_1()
                            .border_color(theme.border)
                            .bg(theme.popover)
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(theme.muted_foreground)
                                    .child(format!(
                                        "Teabloom Web v{} · {}",
                                        env!("CARGO_PKG_VERSION"),
                                        locale.status_web_remote()
                                    )),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        Button::new("web-settings-changelog")
                                            .small()
                                            .outline()
                                            .label(locale.menu_changelog())
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.open_changelog_modal(window, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("web-settings-logout")
                                            .small()
                                            .outline()
                                            .label(locale.web_logout_btn())
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.web_logout(window, cx);
                                            })),
                                    ),
                            ),
                    ),
            )
            .into_any_element()
    }
}
