//! ZCode's palette and measures, in dark and light.

use gpui_kit::component::ActiveTheme;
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
    /// The main panel.
    pub panel: Hsla,
    /// Cards on the panel: the composer, user messages.
    pub raised: Hsla,
    pub border: Hsla,
    /// A hovered row.
    pub hover: Hsla,
    /// The selected row.
    pub selected: Hsla,
    pub text: Hsla,
    /// Secondary text: verbs in tool rows, times.
    pub muted: Hsla,
    /// Hints and section labels.
    pub faint: Hsla,
    /// The "Full access" mode, as ZCode shows it.
    pub warning: Hsla,
    /// A finished todo.
    pub success: Hsla,
    /// Errors and deny rules.
    pub danger: Hsla,
}

fn white(a: f32) -> Hsla {
    hsla(0., 0., 1., a)
}

fn black(a: f32) -> Hsla {
    hsla(0., 0., 0., a)
}

pub fn palette(cx: &App) -> Palette {
    if cx.theme().is_dark() {
        Palette {
            window: rgb(0x262626).into(),
            panel: rgb(0x161616).into(),
            raised: rgb(0x2b2b2b).into(),
            border: white(0.1),
            hover: white(0.06),
            selected: white(0.1),
            text: rgb(0xf5f5f5).into(),
            muted: white(0.6),
            faint: white(0.35),
            warning: rgb(0xf59e0b).into(),
            success: rgb(0x22c55e).into(),
            danger: rgb(0xef4444).into(),
        }
    } else {
        Palette {
            window: rgb(0xebebeb).into(),
            panel: rgb(0xffffff).into(),
            raised: rgb(0xf4f4f4).into(),
            border: black(0.1),
            hover: black(0.04),
            selected: black(0.07),
            text: rgb(0x171717).into(),
            muted: black(0.6),
            faint: black(0.4),
            warning: rgb(0xd97706).into(),
            success: rgb(0x16a34a).into(),
            danger: rgb(0xdc2626).into(),
        }
    }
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
