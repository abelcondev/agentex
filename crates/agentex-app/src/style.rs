//! The "Graphite + Ember" design system: colors, type, measures and depth,
//! in dark (Graphite) and light (Paper).
//!
//! Graphite surfaces stack from back to front (`canvas` → `panel` → `raised`
//! → `overlay`), with `sunken` for code and `bubble` for the user's words.
//! Text has four steps (`ink`, `ink_2`, `muted`, `faint`). Buttons are ink,
//! never colour. One hue, `ember`, means "the agent needs you" and draws the
//! focus ring; every other colour is spent on code, diffs and status marks.
//! Depth comes from shadows (a 1px ring plus a soft drop), not borders:
//! `hairline` is only for dividers.

use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::{AlertDialog, DialogEntrance, DialogFooter};
use gpui_kit::component::highlighter::HighlightTheme;
use gpui_kit::component::text::TextViewStyle;
use gpui_kit::component::{ActiveTheme, FocusableExt as _, Sizable, WindowExt as _, theme::Theme};
use gpui_kit::{
    App, BoxShadow, FontWeight, HighlightStyle, Hsla, InteractiveElement as _, ParentElement as _,
    Pixels, SharedString, StyleRefinement, Styled, Window, div, hsla, point, px, rgb,
};

/// Sidebar width when the app opens, and the range it can be dragged in.
pub const SIDEBAR_WIDTH: Pixels = px(268.);
pub const SIDEBAR_MIN: f32 = 200.;
pub const SIDEBAR_MAX: f32 = 420.;
/// Height of the top rows: the sidebar's controls and the session header.
pub const HEADER_HEIGHT: Pixels = px(48.);
/// Room the traffic lights take at the left of the top row.
pub const TRAFFIC_LIGHTS: Pixels = px(88.);
/// The side pane's icon rail, on the window's right edge.
pub const RAIL_WIDTH: Pixels = px(44.);
/// Gap between the window edge and the main panel (`space-1`).
pub const PANEL_INSET: Pixels = px(4.);
/// Widest the transcript and the composer get.
pub const CONTENT_WIDTH: Pixels = px(720.);
/// A sidebar row, a menu item.
pub const ROW_HEIGHT: Pixels = px(32.);
/// Buttons: default and small.
pub const BUTTON_HEIGHT: Pixels = px(30.);
pub const BUTTON_SM_HEIGHT: Pixels = px(26.);
/// A square ghost icon button in a rail or a header (radius `RADIUS_MD`).
pub const ICON_BUTTON: Pixels = px(28.);
/// A square ghost icon button inside a row (its ⋯ menu, a queued message's
/// actions).
pub const ROW_BUTTON: Pixels = px(24.);

/// Concentric corners: an inner radius is the outer one minus the padding.
pub const RADIUS_XS: Pixels = px(4.);
pub const RADIUS_SM: Pixels = px(6.);
pub const RADIUS_MD: Pixels = px(8.);
pub const RADIUS_LG: Pixels = px(10.);
pub const RADIUS_XL: Pixels = px(14.);

/// The interface face and the code face, bundled with the app.
pub const FONT_SANS: &str = "Geist";
pub const FONT_MONO: &str = "Geist Mono";

/// One step of the type scale: size, line height and weight.
#[derive(Clone, Copy)]
pub struct Type {
    pub size: Pixels,
    pub line: Pixels,
    pub weight: FontWeight,
}

const fn ty(size: f32, line: f32, weight: f32) -> Type {
    Type {
        size: px(size),
        line: px(line),
        weight: FontWeight(weight),
    }
}

/// Empty states only.
pub const DISPLAY: Type = ty(26., 32., 600.);
/// The chat header's title and task card titles.
pub const TITLE: Type = ty(14., 20., 600.);
/// Assistant and user messages.
pub const PROSE: Type = ty(14., 23., 400.);
/// Sidebar rows, buttons, menu items. The design asks for weight 450; the
/// bundled static Geist has 400 and 500, and GPUI would round 450 up to 500,
/// so rows use 400 and [`EMPHASIS`] keeps the step to a needs-you row.
pub const UI: Type = ty(13., 18., 400.);
/// A row that needs the user (the design's 550, one step above [`UI`]).
pub const EMPHASIS: FontWeight = FontWeight::MEDIUM;
/// Badges, chips, group labels.
pub const LABEL: Type = ty(12., 16., 500.);
/// Times, counts, hints under the composer.
pub const CAPTION: Type = ty(11.5, 16., 400.);
/// Code blocks and diffs.
pub const CODE: Type = ty(12.5, 20., 400.);
/// Branch names, paths, inline code (the design's 450, as in [`UI`]).
pub const CODE_INLINE: Type = ty(12., 16., 400.);

/// Sets an element's text to a step of the type scale.
pub trait TypeExt: gpui_kit::Styled + Sized {
    fn type_style(self, t: Type) -> Self {
        self.text_size(t.size)
            .line_height(t.line)
            .font_weight(t.weight)
    }
}

impl<T: gpui_kit::Styled> TypeExt for T {}

/// The design's icon sizes: Lucide at 16px (`medium`) in rows, rails,
/// headers, buttons and menus; 14px (`small`) inside small chips and inline
/// in captions. Nothing smaller: at 12px the 1.5 stroke reads thin and
/// blurry. Idle controls are `muted`, the active or selected one `ink`,
/// meta `faint`.
pub trait IconSize: Sizable + Sized {
    /// 16px: rows, rails, headers, buttons and menus.
    fn medium(self) -> Self {
        self.with_size(gpui_kit::component::Size::Medium)
    }
}

impl<T: Sizable> IconSize for T {}

#[derive(Clone, Copy)]
pub struct Palette {
    pub dark: bool,
    /// The window behind the main panel: the sidebar sits directly on it.
    pub canvas: Hsla,
    /// The main panel, inset from the window edge. Header and transcript.
    pub panel: Hsla,
    /// A step above the panel: the composer, task cards, the switcher.
    /// Always paired with [`Palette::raised_shadow`].
    pub raised: Hsla,
    /// The composer's stack: the outer panel its field is set into and the
    /// cards behind it, between `panel` and `raised`.
    pub stack: Hsla,
    /// Menus and popovers, with [`Palette::overlay_shadow`].
    pub overlay: Hsla,
    /// Code blocks, diffs and tool output inside the transcript.
    pub sunken: Hsla,
    /// The user's own messages. No border.
    pub bubble: Hsla,
    /// A hovered row or ghost button, over any surface.
    pub hover: Hsla,
    /// The selected row, a pressed ghost button.
    pub selected: Hsla,
    /// The only divider: under the header, above the sidebar foot, in code.
    pub hairline: Hsla,
    /// A hovered control's ring, the composer's ring while typing.
    pub hairline_strong: Hsla,
    /// Titles and the user's words.
    pub ink: Hsla,
    /// Assistant prose and unselected row titles.
    pub ink_2: Hsla,
    /// Secondary text: verbs in tool rows, chip labels, header crumbs.
    pub muted: Hsla,
    /// Hints, times, counts, placeholders, group labels.
    pub faint: Hsla,
    /// The one primary button per view and the send button.
    pub primary: Hsla,
    pub on_primary: Hsla,
    /// The one hue: "the agent needs you", and the focus ring. Never a fill.
    pub ember: Hsla,
    /// Behind ember text in a status badge.
    pub ember_soft: Hsla,
    /// In review, checks passing, added lines.
    pub success: Hsla,
    /// Behind an added line; the diff view tints its lines from `success`
    /// itself, so this is kept for the token set's sake.
    #[allow(dead_code)]
    pub success_soft: Hsla,
    /// Merged worktrees: the merge icon only.
    pub merged: Hsla,
    /// Failed checks, errors, removed lines, destructive labels.
    pub danger: Hsla,
    pub syn_keyword: Hsla,
    pub syn_function: Hsla,
    pub syn_type: Hsla,
    pub syn_string: Hsla,
    pub syn_comment: Hsla,
}

fn hex(c: u32) -> Hsla {
    rgb(c).into()
}

/// `rgba(r, g, b, a)` as CSS writes it.
fn rgba(c: u32, a: f32) -> Hsla {
    let mut h = hex(c);
    h.a = a;
    h
}

fn white(a: f32) -> Hsla {
    hsla(0., 0., 1., a)
}

fn black(a: f32) -> Hsla {
    hsla(0., 0., 0., a)
}

pub fn palette(cx: &App) -> Palette {
    palette_for(cx.theme().is_dark())
}

/// The tokens of `tokens.json`, Graphite (dark) or Paper (light).
pub fn palette_for(dark: bool) -> Palette {
    if dark {
        Palette {
            dark,
            canvas: hex(0x09090a),
            panel: hex(0x111112),
            raised: hex(0x18181a),
            stack: hex(0x141416),
            overlay: hex(0x1c1c1f),
            sunken: hex(0x0c0c0d),
            bubble: hex(0x1f1f22),
            hover: white(0.045),
            selected: white(0.075),
            hairline: white(0.07),
            hairline_strong: white(0.12),
            ink: hex(0xededef),
            ink_2: hex(0xc6c6ca),
            muted: hex(0x9d9da3),
            faint: hex(0x7b7b81),
            primary: hex(0xededef),
            on_primary: hex(0x0b0b0c),
            ember: hex(0xff7a3d),
            ember_soft: rgba(0xff7a3d, 0.14),
            success: hex(0x4cc38a),
            success_soft: rgba(0x4cc38a, 0.10),
            merged: hex(0xa48bfa),
            danger: hex(0xff6369),
            syn_keyword: hex(0xc4a7ff),
            syn_function: hex(0x7cc4ff),
            syn_type: hex(0xf5c27a),
            syn_string: hex(0x9be58f),
            syn_comment: hex(0x7b7b81),
        }
    } else {
        Palette {
            dark,
            canvas: hex(0xf3f3f2),
            panel: hex(0xffffff),
            raised: hex(0xffffff),
            stack: hex(0xf6f6f5),
            overlay: hex(0xffffff),
            sunken: hex(0xf7f7f6),
            bubble: hex(0xefefed),
            hover: black(0.04),
            selected: black(0.06),
            hairline: black(0.08),
            hairline_strong: black(0.14),
            ink: hex(0x111113),
            ink_2: hex(0x38383c),
            muted: hex(0x5c5c62),
            faint: hex(0x727278),
            primary: hex(0x111113),
            on_primary: hex(0xfafafa),
            ember: hex(0xc2410c),
            ember_soft: rgba(0xc2410c, 0.09),
            success: hex(0x18794e),
            success_soft: rgba(0x18794e, 0.08),
            merged: hex(0x6e56cf),
            danger: hex(0xcd2b31),
            syn_keyword: hex(0x7c3aed),
            syn_function: hex(0x1d6ac9),
            syn_type: hex(0x9a5b00),
            syn_string: hex(0x237a3a),
            syn_comment: hex(0x727278),
        }
    }
}

/// A CSS `box-shadow` layer. GPUI's blur radius is the gaussian's standard
/// deviation while CSS's is twice that, so CSS blurs are halved here.
fn layer(y: f32, css_blur: f32, spread: f32, color: Hsla) -> BoxShadow {
    BoxShadow {
        color,
        offset: point(px(0.), px(y)),
        blur_radius: px(css_blur / 2.),
        spread_radius: px(spread),
        inset: false,
    }
}

fn inset(y: f32, spread: f32, color: Hsla) -> BoxShadow {
    BoxShadow {
        inset: true,
        ..layer(y, 0., spread, color)
    }
}

impl Palette {
    /// `shadow-raised`: the composer, cards, the project switcher.
    pub fn raised_shadow(&self) -> Vec<BoxShadow> {
        if self.dark {
            vec![
                inset(1., 0., white(0.05)),
                layer(0., 0., 1., white(0.06)),
                layer(2., 6., 0., black(0.35)),
            ]
        } else {
            vec![
                layer(0., 0., 1., black(0.07)),
                layer(1., 2., 0., black(0.04)),
                layer(4., 14., 0., black(0.04)),
            ]
        }
    }

    /// `shadow-raised` with its ring lifted to `hairline-strong`: the
    /// composer while it has the keys.
    pub fn raised_focus_shadow(&self) -> Vec<BoxShadow> {
        if self.dark {
            vec![
                inset(1., 0., white(0.05)),
                layer(0., 0., 1., self.hairline_strong),
                layer(2., 10., 0., black(0.3)),
            ]
        } else {
            vec![
                layer(0., 0., 1., self.hairline_strong),
                layer(1., 2., 0., black(0.04)),
                layer(4., 14., 0., black(0.04)),
            ]
        }
    }

    /// `shadow-overlay`: menus and popovers.
    pub fn overlay_shadow(&self) -> Vec<BoxShadow> {
        if self.dark {
            vec![
                inset(1., 0., white(0.06)),
                layer(0., 0., 1., white(0.08)),
                layer(16., 40., 0., black(0.55)),
            ]
        } else {
            vec![
                layer(0., 0., 1., black(0.08)),
                layer(12., 32., 0., black(0.12)),
            ]
        }
    }

    /// `shadow-control`: ring buttons and inputs, a ring drawn inside.
    pub fn control_shadow(&self) -> Vec<BoxShadow> {
        if self.dark {
            vec![inset(0., 1., white(0.09)), inset(1., 0., white(0.04))]
        } else {
            vec![inset(0., 1., black(0.12)), layer(1., 1., 0., black(0.04))]
        }
    }

    /// `shadow-primary`: the sheen that makes an ink fill read as a key.
    pub fn primary_shadow(&self) -> Vec<BoxShadow> {
        if self.dark {
            vec![
                inset(1., 0., white(0.6)),
                inset(-1., 0., black(0.12)),
                layer(1., 2., 0., black(0.5)),
            ]
        } else {
            vec![
                inset(1., 0., white(0.14)),
                layer(0., 0., 1., hex(0x111113)),
                layer(1., 2., 0., black(0.25)),
            ]
        }
    }

    /// A hairline ring drawn inside: code blocks, inline code, badges, kbd.
    pub fn hairline_ring(&self) -> Vec<BoxShadow> {
        vec![inset(0., 1., self.hairline)]
    }

    /// Fill of the composer's send button while there is nothing to send:
    /// a soft neutral circle instead of a faded primary fill.
    pub fn disabled_send_bg(&self) -> Hsla {
        if self.dark { white(0.09) } else { black(0.09) }
    }
}

/// The code highlighter's colors: the `syn-*` tokens, comments in italic.
fn highlight_theme(p: &Palette) -> Option<Arc<HighlightTheme>> {
    let c = |h: Hsla| serde_json::to_value(h).ok();
    let color = |h: Hsla| serde_json::json!({ "color": c(h) });
    let json = serde_json::json!({
        "name": if p.dark { "Graphite" } else { "Paper" },
        "appearance": if p.dark { "dark" } else { "light" },
        "style": {
            "editor.background": c(p.sunken),
            "editor.foreground": c(p.ink_2),
            "editor.line_number": c(p.faint),
            "editor.active_line_number": c(p.muted),
            "syntax": {
                "keyword": color(p.syn_keyword),
                "preproc": color(p.syn_keyword),
                "boolean": color(p.syn_type),
                "function": color(p.syn_function),
                "constructor": color(p.syn_function),
                "type": color(p.syn_type),
                "constant": color(p.syn_type),
                "enum": color(p.syn_type),
                "variant": color(p.syn_type),
                "string": color(p.syn_string),
                "string.escape": color(p.syn_string),
                "string.regex": color(p.syn_string),
                "string.special": color(p.syn_string),
                "string.special.symbol": color(p.syn_string),
                "number": color(p.syn_string),
                "comment": { "color": c(p.syn_comment), "font_style": "italic" },
                "comment.doc": { "color": c(p.syn_comment), "font_style": "italic" },
                "tag": color(p.syn_keyword),
                "attribute": color(p.syn_function),
                "property": color(p.ink_2),
                "variable": color(p.ink_2),
                "variable.special": color(p.syn_keyword),
                "operator": color(p.muted),
                "punctuation": color(p.muted),
                "punctuation.bracket": color(p.muted),
                "punctuation.delimiter": color(p.muted),
                "title": { "color": c(p.ink), "font_weight": 600 },
                "emphasis.strong": { "color": c(p.ink), "font_weight": 600 },
                "text.literal": color(p.syn_string),
                "link_text": color(p.ink),
                "link_uri": color(p.muted),
            },
        },
    });
    serde_json::from_value(json).ok().map(Arc::new)
}

/// Markdown in the design's terms: code blocks on `sunken` with a hairline
/// ring and `radius-md`, inline code on `sunken`.
pub fn text_view_style(p: &Palette) -> TextViewStyle {
    let mut block = StyleRefinement::default()
        .bg(p.sunken)
        .border_color(p.hairline)
        .rounded(RADIUS_MD);
    block.text.font_family = Some(crate::fonts::mono().into());
    TextViewStyle::default()
        .code_block(block)
        .inline_code(HighlightStyle {
            background_color: Some(p.sunken),
            color: Some(p.ink),
            ..Default::default()
        })
}

/// Gives the component library the design system's colors, fonts and
/// corners, so inputs, menus, buttons, switches and lists match the app's own
/// surfaces. Run it after every light/dark switch: switching reloads the
/// library's colors.
pub fn apply_component_theme(cx: &mut App) {
    let p = palette(cx);
    // The type scale stays on the 16px rem; text sizes are set where used.
    Theme::update(cx, |t| {
        t.font_family = crate::fonts::sans().into();
        t.mono_font_family = crate::fonts::mono().into();
        t.mono_font_size = CODE.size;
        t.radius = RADIUS_MD;
        t.radius_lg = RADIUS_LG;
        // Toasts stay clear of the rail.
        t.notification.margins.right = RAIL_WIDTH + px(12.);
        if let Some(h) = highlight_theme(&p) {
            t.highlight_theme = h;
        }
        let c = &mut t.colors;
        c.background = p.panel;
        c.foreground = p.ink;
        c.border = p.hairline;
        // Inputs: `shadow-control`'s ring.
        c.input = if p.dark { white(0.09) } else { black(0.12) };
        c.ring = p.ember;
        c.caret = p.ink;
        c.popover = p.overlay;
        c.popover_foreground = p.ink_2;
        c.muted = p.hover;
        c.muted_foreground = p.muted;
        c.accent = p.hover;
        c.accent_foreground = p.ink;
        c.secondary = p.hover;
        c.secondary_hover = p.selected;
        c.secondary_active = p.selected;
        // Ghost buttons: a `muted` label.
        c.secondary_foreground = p.muted;
        c.button = gpui_kit::transparent_black();
        c.button_hover = p.hover;
        c.button_active = p.selected;
        c.button_foreground = p.ink;
        c.list_hover = p.hover;
        c.list_active = p.selected;
        c.list_active_border = gpui_kit::transparent_black();
        c.primary = p.primary;
        c.primary_foreground = p.on_primary;
        c.primary_hover = p.primary.opacity(0.92);
        c.primary_active = p.primary.opacity(0.85);
        c.button_primary = p.primary;
        c.button_primary_foreground = p.on_primary;
        c.button_primary_hover = p.primary.opacity(0.92);
        c.button_primary_active = p.primary.opacity(0.85);
        c.danger = p.danger;
        // Filled destructive buttons: solid crimson with crisp white text in
        // both looks, instead of gpui-component's default 20%-alpha wash.
        let danger_btn = if p.dark { hex(0xd9383e) } else { p.danger };
        let danger_btn_hover = if p.dark { hex(0xc92f35) } else { hex(0xb8242a) };
        let danger_btn_active = if p.dark { hex(0xb8282e) } else { hex(0xa31f24) };
        let on_danger = hex(0xffffff);
        c.danger_foreground = on_danger;
        c.danger_hover = danger_btn_hover;
        c.danger_active = danger_btn_active;
        c.button_danger = danger_btn;
        c.button_danger_foreground = on_danger;
        c.button_danger_hover = danger_btn_hover;
        c.button_danger_active = danger_btn_active;
        c.success = p.success;
        // Library warnings and infos are attention: ember, never sky blue.
        c.warning = p.ember;
        c.info = p.muted;
        c.link = p.ink;
        c.link_hover = p.ink;
        c.link_active = p.ink_2;
        c.switch = if p.dark { white(0.16) } else { black(0.14) };
        // The thumb stays dark on dark: on an ink track it must not vanish.
        c.switch_thumb = p.panel;
        c.scrollbar = gpui_kit::transparent_black();
        c.scrollbar_thumb = if p.dark { white(0.14) } else { black(0.16) };
        c.scrollbar_thumb_hover = if p.dark { white(0.22) } else { black(0.24) };
        c.tab_bar = p.panel;
        c.tab = gpui_kit::transparent_black();
        c.tab_active = p.selected;
        c.tab_active_foreground = p.ink;
        c.tab_foreground = p.muted;
        c.sidebar = p.canvas;
        c.sidebar_border = p.hairline;
        c.title_bar = p.canvas;
        c.title_bar_border = p.hairline;
        // Dims the window behind a dialog.
        c.overlay = black(if p.dark { 0.5 } else { 0.25 });
        // Selected text: a neutral wash, so colour stays on code and status.
        c.selection = if p.dark { white(0.18) } else { black(0.12) };
    });
}

fn styled_alert(
    alert: AlertDialog,
    title: SharedString,
    description: SharedString,
    p: &Palette,
) -> AlertDialog {
    alert
        .width(px(420.))
        .centered()
        .entrance(DialogEntrance::None)
        .p(px(20.))
        .bg(p.overlay)
        .border_color(p.hairline_strong)
        .rounded(RADIUS_XL)
        .title(title)
        .description(
            div()
                .pt_1()
                .text_size(UI.size)
                .line_height(px(20.))
                .text_color(p.muted)
                .child(description),
        )
}

fn alert_button(id: &'static str, label: impl Into<SharedString>) -> Button {
    Button::new(id)
        .label(label)
        .focus_ring(false)
        .h(BUTTON_HEIGHT)
        .px_3()
        .rounded(RADIUS_MD)
        .text_size(UI.size)
        .font_weight(FontWeight::MEDIUM)
}

/// Opens an informational or error alert dialog styled in the app's design system.
pub fn open_alert(
    window: &mut Window,
    cx: &mut App,
    title: impl Into<SharedString>,
    description: impl Into<SharedString>,
) {
    let title: SharedString = title.into();
    let description: SharedString = description.into();
    window.open_alert_dialog(cx, move |alert, _, cx| {
        let p = palette(cx);
        styled_alert(alert, title.clone(), description.clone(), &p).footer(
            DialogFooter::new().pt_1().child(
                alert_button("ok", "OK")
                    .primary()
                    .px_4()
                    .shadow(p.primary_shadow())
                    .on_click(|_, window, cx| window.close_dialog(cx)),
            ),
        )
    });
}

/// Opens a destructive confirmation dialog with `Cancel` and a solid danger
/// action button, without a default focus ring on `Cancel`.
pub fn open_confirm_danger(
    window: &mut Window,
    cx: &mut App,
    title: impl Into<SharedString>,
    description: impl Into<SharedString>,
    ok_text: impl Into<SharedString>,
    on_ok: impl Fn(&mut Window, &mut App) + 'static,
) {
    let title: SharedString = title.into();
    let description: SharedString = description.into();
    let ok_text: SharedString = ok_text.into();
    let on_ok = Rc::new(on_ok);
    window.open_alert_dialog(cx, move |alert, _, cx| {
        let p = palette(cx);
        let on_ok_btn = on_ok.clone();
        let on_ok_action = on_ok.clone();
        styled_alert(alert, title.clone(), description.clone(), &p)
            .on_ok(move |_, window, cx| {
                on_ok_action(window, cx);
                true
            })
            .footer(
                DialogFooter::new()
                    .pt_1()
                    .gap_2()
                    .child(
                        alert_button("cancel", "Cancel")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(alert_button("ok", ok_text.clone()).danger().on_click(
                        move |_, window, cx| {
                            on_ok_btn(window, cx);
                            window.close_dialog(cx);
                        },
                    )),
            )
    });
}

/// Opens a dialog that asks to approve something, with `Cancel` and a
/// primary button. Only a press of that button is a yes: the dialog can come
/// up while the user types, so Enter doesn't answer it. `answer` hears yes
/// or no, and is dropped with the dialog.
pub fn open_approval(
    window: &mut Window,
    cx: &mut App,
    title: impl Into<SharedString>,
    description: impl Into<SharedString>,
    ok_text: impl Into<SharedString>,
    answer: impl Fn(bool) + 'static,
) {
    let title: SharedString = title.into();
    let description: SharedString = description.into();
    let ok_text: SharedString = ok_text.into();
    let answer = Rc::new(answer);
    window.open_alert_dialog(cx, move |alert, _, cx| {
        let p = palette(cx);
        let (yes, no, escape) = (answer.clone(), answer.clone(), answer.clone());
        styled_alert(alert, title.clone(), description.clone(), &p)
            .on_ok(|_, _, _| false)
            .on_cancel(move |_, _, _| {
                escape(false);
                true
            })
            .footer(
                DialogFooter::new()
                    .pt_1()
                    .gap_2()
                    .child(
                        alert_button("cancel", "Cancel")
                            .debug_selector(|| "dialog-cancel".into())
                            .on_click(move |_, window, cx| {
                                no(false);
                                window.close_dialog(cx);
                            }),
                    )
                    .child(
                        alert_button("ok", ok_text.clone())
                            .debug_selector(|| "dialog-ok".into())
                            .primary()
                            .shadow(p.primary_shadow())
                            .on_click(move |_, window, cx| {
                                yes(true);
                                window.close_dialog(cx);
                            }),
                    ),
            )
    });
}

/// "now", "5m", "3h", "2d", "4w": short relative times.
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

    #[test]
    fn highlight_theme_parses_in_both_looks() {
        for dark in [true, false] {
            let p = palette_for(dark);
            let theme = highlight_theme(&p).expect("highlight theme parses");
            assert!(theme.keyword.is_some() && theme.comment.is_some());
        }
    }

    #[test]
    fn disabled_send_bg_is_soft_neutral_in_both_looks() {
        for dark in [true, false] {
            let p = palette_for(dark);
            let bg = p.disabled_send_bg();
            assert_eq!(bg.s, 0.0, "disabled send fill should be neutral");
            assert!(
                bg.a > 0.0 && bg.a < 0.2,
                "disabled send fill should be soft"
            );
        }
    }

    #[gpui_kit::test]
    fn danger_button_theme_is_opaque_with_white_text(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::component::theme::ThemeMode;
        cx.update(|cx| {
            gpui_kit::init(cx);
            for mode in [ThemeMode::Light, ThemeMode::Dark] {
                Theme::change(mode, None, cx);
                apply_component_theme(cx);
                let colors = cx.theme().colors;
                assert_eq!(
                    colors.button_danger.a, 1.0,
                    "danger button background should be solid in {mode:?}"
                );
                assert_eq!(
                    colors.button_danger_foreground,
                    hex(0xffffff),
                    "danger button foreground should be white in {mode:?}"
                );
            }
        });
    }

    #[gpui_kit::test]
    fn alert_dialogs_open_without_slide_down_entrance(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::component::Root;
        use gpui_kit::{AppContext as _, Context, IntoElement, Render};

        struct Host;
        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full()
            }
        }

        cx.update(gpui_kit::init);
        let (_, cx) = cx.add_window_view(|window, cx| {
            let host = cx.new(|_| Host);
            Root::new(host, window, cx)
        });
        cx.update(|window, cx| {
            open_confirm_danger(window, cx, "Delete?", "Body", "Delete", |_, _| {});
            assert!(window.has_active_dialog(cx));
        });
        cx.refresh().unwrap();
        // With DialogEntrance::None, closing settles immediately without a
        // reverse slide-down animation.
        cx.simulate_keystrokes("escape");
        cx.update(|window, cx| {
            assert!(!window.has_active_dialog(cx));
            open_alert(window, cx, "Notice", "Done");
            assert!(window.has_active_dialog(cx));
        });
        cx.refresh().unwrap();
        cx.simulate_keystrokes("escape");
        cx.update(|window, cx| assert!(!window.has_active_dialog(cx)));
    }
}
