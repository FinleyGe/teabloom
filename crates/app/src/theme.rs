//! Teabloom visual theme: neutral graphite surfaces paired with a single botanical
//! deep tea-moss accent derived from the Teabloom app mark.

use gpui_kit::component::theme::{Theme, ThemeMode};
use gpui_kit::{App, Global, Hsla, Window, hsla, px};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemePreference {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemePreference {
    pub fn from_config_str(raw: Option<&str>) -> Self {
        match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("light") => Self::Light,
            Some("dark") => Self::Dark,
            _ => Self::System,
        }
    }

    pub fn as_config_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ThemeState {
    pub preference: ThemePreference,
}

impl Global for ThemeState {}

pub fn current_theme_preference(cx: &App) -> ThemePreference {
    cx.try_global::<ThemeState>()
        .map(|s| s.preference)
        .unwrap_or(ThemePreference::System)
}

/// Apply `pref` (`System` / `Light` / `Dark`) to `gpui-component`'s global `Theme`,
/// then overlay Teabloom's neutral graphite + Deep Tea Moss palette.
pub fn apply_theme_preference(pref: ThemePreference, window: Option<&mut Window>, cx: &mut App) {
    cx.set_global(ThemeState { preference: pref });
    match pref {
        ThemePreference::System => {
            Theme::sync_system_appearance(window, cx);
        }
        ThemePreference::Light => {
            Theme::change(ThemeMode::Light, window, cx);
        }
        ThemePreference::Dark => {
            Theme::change(ThemeMode::Dark, window, cx);
        }
    }
    apply_teabloom_theme(cx);
}
/// Deep tea-moss accent on light surfaces (> 6.2:1 contrast with white text and light backgrounds).
pub const TEA_MOSS_LIGHT: Hsla = Hsla {
    h: 158.0 / 360.0,
    s: 0.46,
    l: 0.28,
    a: 1.0,
};

/// Slightly brighter tea-moss for dark surfaces (live indicator, active border, formula highlight).
pub const TEA_MOSS_DARK: Hsla = Hsla {
    h: 156.0 / 360.0,
    s: 0.44,
    l: 0.48,
    a: 1.0,
};

/// Apply Teabloom's neutral graphite ramp + botanical tea-moss accent to the global GPUI theme.
pub fn apply_teabloom_theme(cx: &mut App) {
    Theme::update(cx, |theme| {
        let is_dark = theme.is_dark();

        // Crisp, restrained nested radii (controls 6px, sheets/cards 12px).
        theme.radius = px(6.0);
        theme.radius_lg = px(12.0);

        if is_dark {
            // Graphite dark ramp — calm neutral surfaces, never tinted green/blue.
            let deepest = hsla(240.0 / 360.0, 0.03, 0.06, 1.0); // #0f0f10
            let bg = hsla(240.0 / 360.0, 0.03, 0.08, 1.0); // #141415
            let surface = hsla(240.0 / 360.0, 0.03, 0.105, 1.0); // #1a1a1c
            let raised = hsla(240.0 / 360.0, 0.03, 0.145, 1.0); // #242426
            let raised_hover = hsla(240.0 / 360.0, 0.03, 0.18, 1.0);
            let fg = hsla(0.0, 0.0, 0.93, 1.0); // #ededed
            let muted_fg = hsla(240.0 / 360.0, 0.03, 0.56, 1.0); // #8c8c92
            let hairline = hsla(0.0, 0.0, 0.93, 0.09);

            theme.colors.background = bg;
            theme.colors.foreground = fg;
            theme.colors.muted = surface;
            theme.colors.muted_foreground = muted_fg;
            theme.colors.border = hairline;
            theme.colors.input = hsla(0.0, 0.0, 0.93, 0.14);

            theme.colors.sidebar = deepest;
            theme.colors.sidebar_foreground = fg;
            theme.colors.sidebar_border = hairline;
            theme.colors.sidebar_accent = raised;
            theme.colors.sidebar_accent_foreground = fg;
            theme.colors.sidebar_primary = TEA_MOSS_DARK;
            theme.colors.sidebar_primary_foreground = deepest;

            theme.colors.secondary = raised;
            theme.colors.secondary_foreground = fg;
            theme.colors.secondary_hover = raised_hover;
            theme.colors.secondary_active = hsla(240.0 / 360.0, 0.03, 0.21, 1.0);
            theme.colors.accent = raised;
            theme.colors.accent_foreground = fg;

            // Primary action on dark: crisp off-white with dark text; moss stays in ring/selection.
            theme.colors.primary = TEA_MOSS_DARK;
            theme.colors.primary_hover = hsla(156.0 / 360.0, 0.44, 0.54, 1.0);
            theme.colors.primary_active = hsla(156.0 / 360.0, 0.44, 0.42, 1.0);
            theme.colors.primary_foreground = deepest;

            theme.colors.button_primary = fg;
            theme.colors.button_primary_hover = hsla(0.0, 0.0, 0.85, 1.0);
            theme.colors.button_primary_active = hsla(0.0, 0.0, 0.78, 1.0);
            theme.colors.button_primary_foreground = deepest;

            theme.colors.ring = TEA_MOSS_DARK;
            theme.colors.caret = TEA_MOSS_DARK;
            theme.colors.selection = hsla(156.0 / 360.0, 0.42, 0.46, 0.24);
            theme.colors.link = TEA_MOSS_DARK;
            theme.colors.link_hover = hsla(156.0 / 360.0, 0.46, 0.58, 1.0);

            theme.colors.table = bg;
            theme.colors.table_even = bg;
            theme.colors.table_head = surface;
            theme.colors.table_head_foreground = muted_fg;
            theme.colors.table_row_border = hairline;
            theme.colors.table_hover = hsla(0.0, 0.0, 1.0, 0.035);
            theme.colors.table_active = hsla(156.0 / 360.0, 0.36, 0.46, 0.11);
            theme.colors.table_active_border = TEA_MOSS_DARK;

            theme.colors.tab_bar = deepest;
            theme.colors.tab = deepest;
            theme.colors.tab_foreground = muted_fg;
            theme.colors.tab_active = bg;
            theme.colors.tab_active_foreground = fg;

            theme.colors.popover = surface;
            theme.colors.popover_foreground = fg;
            theme.colors.title_bar = deepest;
            theme.colors.title_bar_border = hairline;
            theme.colors.status_bar = deepest;
            theme.colors.status_bar_border = hairline;

            theme.colors.danger = hsla(358.0 / 360.0, 0.72, 0.56, 1.0);
            theme.colors.danger_hover = hsla(358.0 / 360.0, 0.72, 0.50, 1.0);
            theme.colors.danger_active = hsla(358.0 / 360.0, 0.72, 0.44, 1.0);
            theme.colors.danger_foreground = hsla(0.0, 0.0, 0.98, 1.0);
        } else {
            // Graphite light ramp — paper-clean neutrals with hairline borders.
            let bg = hsla(0.0, 0.0, 1.0, 1.0); // #ffffff
            let sidebar = hsla(240.0 / 360.0, 0.05, 0.97, 1.0); // #f7f7f8
            let raised = hsla(240.0 / 360.0, 0.05, 0.945, 1.0); // #f0f0f2
            let raised_hover = hsla(240.0 / 360.0, 0.05, 0.91, 1.0);
            let fg = hsla(0.0, 0.0, 0.09, 1.0); // #171717
            let muted_fg = hsla(0.0, 0.0, 0.44, 1.0); // #707070 (> 4.8:1 on white)
            let hairline = hsla(0.0, 0.0, 0.09, 0.085);

            theme.colors.background = bg;
            theme.colors.foreground = fg;
            theme.colors.muted = sidebar;
            theme.colors.muted_foreground = muted_fg;
            theme.colors.border = hairline;
            theme.colors.input = hsla(0.0, 0.0, 0.09, 0.14);

            theme.colors.sidebar = sidebar;
            theme.colors.sidebar_foreground = fg;
            theme.colors.sidebar_border = hairline;
            theme.colors.sidebar_accent = raised;
            theme.colors.sidebar_accent_foreground = fg;
            theme.colors.sidebar_primary = TEA_MOSS_LIGHT;
            theme.colors.sidebar_primary_foreground = bg;

            theme.colors.secondary = raised;
            theme.colors.secondary_foreground = fg;
            theme.colors.secondary_hover = raised_hover;
            theme.colors.secondary_active = hsla(240.0 / 360.0, 0.05, 0.87, 1.0);
            theme.colors.accent = raised;
            theme.colors.accent_foreground = fg;

            // Single botanical deep tea-moss accent.
            theme.colors.primary = TEA_MOSS_LIGHT;
            theme.colors.primary_hover = hsla(158.0 / 360.0, 0.46, 0.23, 1.0);
            theme.colors.primary_active = hsla(158.0 / 360.0, 0.46, 0.19, 1.0);
            theme.colors.primary_foreground = hsla(0.0, 0.0, 0.99, 1.0);

            theme.colors.button_primary = TEA_MOSS_LIGHT;
            theme.colors.button_primary_hover = hsla(158.0 / 360.0, 0.46, 0.23, 1.0);
            theme.colors.button_primary_active = hsla(158.0 / 360.0, 0.46, 0.19, 1.0);
            theme.colors.button_primary_foreground = hsla(0.0, 0.0, 0.99, 1.0);

            theme.colors.ring = TEA_MOSS_LIGHT;
            theme.colors.caret = TEA_MOSS_LIGHT;
            theme.colors.selection = hsla(158.0 / 360.0, 0.42, 0.32, 0.16);
            theme.colors.link = TEA_MOSS_LIGHT;
            theme.colors.link_hover = hsla(158.0 / 360.0, 0.46, 0.22, 1.0);

            theme.colors.table = bg;
            theme.colors.table_even = bg;
            theme.colors.table_head = sidebar;
            theme.colors.table_head_foreground = muted_fg;
            theme.colors.table_row_border = hairline;
            theme.colors.table_hover = hsla(0.0, 0.0, 0.09, 0.03);
            theme.colors.table_active = hsla(158.0 / 360.0, 0.38, 0.32, 0.075);
            theme.colors.table_active_border = TEA_MOSS_LIGHT;

            theme.colors.tab_bar = sidebar;
            theme.colors.tab = sidebar;
            theme.colors.tab_foreground = muted_fg;
            theme.colors.tab_active = bg;
            theme.colors.tab_active_foreground = fg;

            theme.colors.popover = bg;
            theme.colors.popover_foreground = fg;
            theme.colors.title_bar = sidebar;
            theme.colors.title_bar_border = hairline;
            theme.colors.status_bar = sidebar;
            theme.colors.status_bar_border = hairline;

            theme.colors.danger = hsla(0.0, 0.68, 0.48, 1.0);
            theme.colors.danger_hover = hsla(0.0, 0.68, 0.42, 1.0);
            theme.colors.danger_active = hsla(0.0, 0.68, 0.36, 1.0);
            theme.colors.danger_foreground = hsla(0.0, 0.0, 0.99, 1.0);
        }
    });
}

/// Quiet, low-chroma status/select tag colors: `(dot_color, subtle_bg, text_color)`.
/// Avoids bright neon pills and loud colored borders across dense tables.
pub fn tag_colors(color_name: Option<&str>, is_dark: bool) -> (Hsla, Hsla, Hsla) {
    let dot = match color_name {
        Some("green") => {
            if is_dark {
                hsla(152.0 / 360.0, 0.52, 0.54, 1.0)
            } else {
                hsla(152.0 / 360.0, 0.58, 0.36, 1.0)
            }
        }
        Some("blue") => {
            if is_dark {
                hsla(212.0 / 360.0, 0.58, 0.60, 1.0)
            } else {
                hsla(212.0 / 360.0, 0.58, 0.44, 1.0)
            }
        }
        Some("amber") => {
            if is_dark {
                hsla(36.0 / 360.0, 0.72, 0.56, 1.0)
            } else {
                hsla(34.0 / 360.0, 0.76, 0.44, 1.0)
            }
        }
        Some("red") => {
            if is_dark {
                hsla(358.0 / 360.0, 0.68, 0.60, 1.0)
            } else {
                hsla(358.0 / 360.0, 0.66, 0.48, 1.0)
            }
        }
        Some("purple") => {
            if is_dark {
                hsla(266.0 / 360.0, 0.44, 0.64, 1.0)
            } else {
                hsla(266.0 / 360.0, 0.40, 0.48, 1.0)
            }
        }
        _ => {
            if is_dark {
                hsla(240.0 / 360.0, 0.06, 0.58, 1.0)
            } else {
                hsla(240.0 / 360.0, 0.06, 0.52, 1.0)
            }
        }
    };

    let (bg, fg) = if is_dark {
        (
            hsla(240.0 / 360.0, 0.04, 0.16, 1.0),
            hsla(0.0, 0.0, 0.88, 1.0),
        )
    } else {
        (
            hsla(240.0 / 360.0, 0.06, 0.955, 1.0),
            hsla(0.0, 0.0, 0.22, 1.0),
        )
    };
    (dot, bg, fg)
}

/// Live-sync accent color matching the active light/dark mode.
pub fn live_accent(is_dark: bool) -> Hsla {
    if is_dark {
        TEA_MOSS_DARK
    } else {
        TEA_MOSS_LIGHT
    }
}

/// Toned-down semantic warning/amber color.
pub fn warning_color(is_dark: bool) -> Hsla {
    if is_dark {
        hsla(36.0 / 360.0, 0.72, 0.58, 1.0)
    } else {
        hsla(34.0 / 360.0, 0.76, 0.38, 1.0)
    }
}

/// Toned-down semantic error/danger color.
pub fn error_color(is_dark: bool) -> Hsla {
    if is_dark {
        hsla(358.0 / 360.0, 0.72, 0.60, 1.0)
    } else {
        hsla(358.0 / 360.0, 0.68, 0.46, 1.0)
    }
}

/// Curated preset names for option badges and conditional style swatches.
pub const STYLE_COLOR_PRESETS: &[&str] = &[
    "slate", "green", "blue", "amber", "red", "purple", "teal", "pink",
];

/// Parse `#RGB` or `#RRGGBB` hex colors into `Hsla`.
pub fn parse_hex_color(raw: &str) -> Option<Hsla> {
    let hex = raw.trim().strip_prefix('#')?;
    let (r, g, b) = match hex.len() {
        3 => {
            let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
            let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
            let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
            (r, g, b)
        }
        6 => {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            (r, g, b)
        }
        _ => return None,
    };
    let rgba = gpui_kit::Rgba {
        r: f32::from(r) / 255.0,
        g: f32::from(g) / 255.0,
        b: f32::from(b) / 255.0,
        a: 1.0,
    };
    Some(rgba.into())
}

/// Resolve a named preset or `#RRGGBB` hex into a soft background tint suitable for cells/rows/pills.
pub fn resolve_style_bg(spec: &str, is_dark: bool) -> Option<Hsla> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(hex) = parse_hex_color(trimmed) {
        return Some(hex);
    }
    let (h, s) = match trimmed.to_ascii_lowercase().as_str() {
        "green" => (152.0 / 360.0, 0.46),
        "blue" => (212.0 / 360.0, 0.56),
        "amber" | "orange" => (36.0 / 360.0, 0.72),
        "red" => (358.0 / 360.0, 0.64),
        "purple" => (266.0 / 360.0, 0.44),
        "teal" => (174.0 / 360.0, 0.48),
        "pink" => (330.0 / 360.0, 0.56),
        "slate" | "gray" => (220.0 / 360.0, 0.10),
        _ => return None,
    };
    if is_dark {
        Some(hsla(h, s, 0.30, 0.28))
    } else {
        Some(hsla(h, s, 0.92, 1.0))
    }
}

/// Resolve a named preset or `#RRGGBB` hex into a high-contrast foreground text color.
pub fn resolve_style_text(spec: &str, is_dark: bool) -> Option<Hsla> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(hex) = parse_hex_color(trimmed) {
        return Some(hex);
    }
    let (h, s, l_light, l_dark) = match trimmed.to_ascii_lowercase().as_str() {
        "green" => (154.0 / 360.0, 0.56, 0.28, 0.62),
        "blue" => (214.0 / 360.0, 0.62, 0.38, 0.68),
        "amber" | "orange" => (32.0 / 360.0, 0.78, 0.36, 0.66),
        "red" => (356.0 / 360.0, 0.68, 0.42, 0.68),
        "purple" => (266.0 / 360.0, 0.48, 0.42, 0.72),
        "teal" => (174.0 / 360.0, 0.56, 0.30, 0.62),
        "pink" => (330.0 / 360.0, 0.62, 0.40, 0.70),
        "slate" | "gray" => (220.0 / 360.0, 0.10, 0.42, 0.66),
        _ => return None,
    };
    Some(hsla(h, s, if is_dark { l_dark } else { l_light }, 1.0))
}

/// Resolve `(dot, bg, fg)` for a `SelectOption`, honoring custom `bg_color` / `text_color` overrides.
pub fn resolve_option_colors(
    opt: Option<&teabloom_core::SelectOption>,
    is_dark: bool,
) -> (Hsla, Hsla, Hsla) {
    let base_color = opt.and_then(|o| o.color.as_deref());
    let (mut dot, mut bg, mut fg) = tag_colors(base_color, is_dark);
    if let Some(opt) = opt {
        if let Some(bg_spec) = opt.bg_color.as_deref()
            && let Some(resolved_bg) = resolve_style_bg(bg_spec, is_dark)
        {
            bg = resolved_bg;
        }
        if let Some(fg_spec) = opt.text_color.as_deref()
            && let Some(resolved_fg) = resolve_style_text(fg_spec, is_dark)
        {
            fg = resolved_fg;
            dot = resolved_fg;
        }
    }
    (dot, bg, fg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_hex_color_accepts_3_and_6_digit_hex() {
        assert!(parse_hex_color("#fff").is_some());
        assert!(parse_hex_color("#1a2b3c").is_some());
        assert!(parse_hex_color("invalid").is_none());
    }
}
