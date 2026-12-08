//! ZCode's palette and measures, in dark and light.

use gpui_kit::component::{ActiveTheme, theme::Theme};
use gpui_kit::{App, Hsla, Pixels, hsla, px, rgb};

/// Sidebar width when the app opens, and the range it can be dragged in.
pub const SIDEBAR_WIDTH: Pixels = px(264.);
pub const SIDEBAR_MIN: f32 = 200.;
pub const SIDEBAR_MAX: f32 = 420.;
/// Height of the top rows: the sidebar's controls and the session header.
pub const HEADER_HEIGHT: Pixels = px(48.);
/// Room the traffic lights take at the left of the top row.
pub const TRAFFIC_LIGHTS: Pixels = px(88.);
/// Gap between the window edge and the main panel.
pub const PANEL_INSET: Pixels = px(4.);
/// Widest the transcript and the composer get.
pub const CONTENT_WIDTH: Pixels = px(860.);

#[derive(Clone, Copy)]
pub struct Palette {
    /// Behind everything: the sidebar shows it.
    pub window: Hsla,
    /// The main panel (ZCode's `background`).
    pub panel: Hsla,
    /// Cards on the panel: the composer, prompts, menus (ZCode's `card`).
    pub raised: Hsla,
    /// The user's messages (ZCode's `user-message-bubble`).
    pub bubble: Hsla,
    /// A faint fill for boxes inside the transcript, like tool output.
    pub surface: Hsla,
    pub border: Hsla,
    /// A hovered or focused field's border, and the focus ring.
    pub border_hover: Hsla,
    /// A hovered row.
    pub hover: Hsla,
    /// The selected row.
    pub selected: Hsla,
    pub text: Hsla,
    /// Secondary text: verbs in tool rows, times (ZCode's `foreground-subtle`).
    pub muted: Hsla,
    /// Hints and section labels (ZCode's `foreground-subtlest`).
    pub faint: Hsla,
    /// The "Full access" mode, as ZCode shows it.
    pub warning: Hsla,
    /// A finished todo.
    pub success: Hsla,
    /// Errors and deny rules.
    pub danger: Hsla,
    /// A task that ended while the user looked elsewhere (ZCode's sky brand).
    pub info: Hsla,
    /// Primary buttons: white on dark, black on light.
    pub primary: Hsla,
    pub primary_text: Hsla,
}

fn white(a: f32) -> Hsla {
    hsla(0., 0., 1., a)
}

/// ZCode's light-theme ink, `#0d0d0d`, at alpha `a`.
fn ink(a: f32) -> Hsla {
    let mut c: Hsla = rgb(0x0d0d0d).into();
    c.a = a;
    c
}

fn with_alpha(color: u32, a: f32) -> Hsla {
    let mut c: Hsla = rgb(color).into();
    c.a = a;
    c
}

/// ZCode's `theme-zai-dark` and `theme-zai-light` tokens.
pub fn palette(cx: &App) -> Palette {
    palette_for(cx.theme().is_dark())
}

pub fn palette_for(dark: bool) -> Palette {
    if dark {
        Palette {
            window: rgb(0x262626).into(),
            panel: rgb(0x161616).into(),
            raised: rgb(0x2b2b2b).into(),
            bubble: white(0.08),
            surface: white(0.05),
            border: white(0.1),
            border_hover: white(0.15),
            hover: white(0.05),
            selected: white(0.1),
            text: rgb(0xf5f5f5).into(),
            muted: with_alpha(0xd4d4d4, 0.72),
            faint: with_alpha(0xd4d4d4, 0.48),
            warning: rgb(0xff8a30).into(),
            success: rgb(0x46bf72).into(),
            danger: rgb(0xff5c5c).into(),
            info: rgb(0x38bdf8).into(),
            primary: rgb(0xffffff).into(),
            primary_text: rgb(0x000000).into(),
        }
    } else {
        Palette {
            window: rgb(0xf0f0f0).into(),
            panel: rgb(0xf8f8f8).into(),
            raised: rgb(0xffffff).into(),
            bubble: ink(0.05),
            surface: ink(0.03),
            border: ink(0.1),
            border_hover: ink(0.15),
            hover: ink(0.04),
            selected: ink(0.06),
            text: rgb(0x171717).into(),
            muted: with_alpha(0x171717, 0.78),
            faint: with_alpha(0x171717, 0.55),
            warning: rgb(0xe07b00).into(),
            success: rgb(0x1e8a3e).into(),
            danger: rgb(0xe03131).into(),
            info: rgb(0x0ea5e9).into(),
            primary: rgb(0x000000).into(),
            primary_text: rgb(0xffffff).into(),
        }
    }
}

/// Gives the component library ZCode's colors and type scale, so inputs,
/// menus, buttons, switches and lists match the app's own surfaces. Run it
/// after every light/dark switch: switching reloads the library's colors.
pub fn apply_component_theme(cx: &mut App) {
    let p = palette(cx);
    let dark = cx.theme().is_dark();
    // The type scale stays on the 16px rem: `text_sm` is ZCode's 14px body.
    Theme::update(cx, |t| {
        let c = &mut t.colors;
        c.background = p.panel;
        c.foreground = p.text;
        c.border = p.border;
        c.input = p.border;
        c.ring = p.border_hover;
        c.caret = p.text;
        c.popover = p.raised;
        c.popover_foreground = p.text;
        c.muted = p.hover;
        c.muted_foreground = p.muted;
        c.accent = p.selected;
        c.accent_foreground = p.text;
        c.secondary = p.hover;
        c.secondary_hover = p.selected;
        c.secondary_active = p.selected;
        c.secondary_foreground = p.text;
        c.list_hover = p.hover;
        c.list_active = p.selected;
        c.list_active_border = gpui_kit::transparent_black();
        c.primary = p.primary;
        c.primary_foreground = p.primary_text;
        c.primary_hover = p.primary.opacity(0.9);
        c.primary_active = p.primary.opacity(0.8);
        c.button_primary = p.primary;
        c.button_primary_foreground = p.primary_text;
        c.button_primary_hover = p.primary.opacity(0.9);
        c.button_primary_active = p.primary.opacity(0.8);
        c.danger = p.danger;
        c.success = p.success;
        c.warning = p.warning;
        c.switch = if dark { white(0.2) } else { ink(0.15) };
        // Dims the window behind a dialog.
        c.overlay = hsla(0., 0., 0., if dark { 0.5 } else { 0.25 });
        c.selection = if dark {
            hsla(213. / 360., 0.9, 0.6, 0.35)
        } else {
            hsla(213. / 360., 0.9, 0.55, 0.25)
        };
    });
}

/// "now", "5m", "3h", "2d", "4w": ZCode's sidebar times.
pub fn short_ago(ms: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let secs = now.saturating_sub(ms) / 1000;
    match secs {
        0..60 => "now".into(),
        60..3600 => format!("{}m", secs / 60),
        3600..86_400 => format!("{}h", secs / 3600),
        86_400..604_800 => format!("{}d", secs / 86_400),
        _ => format!("{}w", secs / 604_800),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_ago_buckets() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        assert_eq!(short_ago(now), "now");
        assert_eq!(short_ago(now - 2 * 60_000), "2m");
        assert_eq!(short_ago(now - 23 * 3_600_000), "23h");
        assert_eq!(short_ago(now - 3 * 86_400_000), "3d");
        assert_eq!(short_ago(now - 15 * 86_400_000), "2w");
        // A clock that went back is "now", not a panic.
        assert_eq!(short_ago(now + 60_000), "now");
    }
}
