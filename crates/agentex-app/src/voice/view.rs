//! Voice over the composer: the orb with its controls and the live words,
//! what went wrong, and the composer's two buttons.

use gpui_kit::component::button::ButtonRounded;

use super::*;
use crate::icons::Lucide;

/// The orb's row: the orb, and a line under it for words or state. Its height
/// never changes, so nothing moves while it talks.
const ROW: f32 = orb::SIZE + 4. + 18.;

impl AgentexApp {
    /// The conversation's orb, or a note, over the composer.
    pub(crate) fn render_voice(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let note = self.render_voice_note(cx);
        // A question takes the room in a low window.
        let orb = (!self.tight(window)).then(|| self.render_orb(cx)).flatten();
        (note.is_some() || orb.is_some()).then(|| {
            v_flex()
                .flex_none()
                .w_full()
                .gap_2()
                .children(orb)
                .children(note)
                .into_any_element()
        })
    }

    fn render_orb(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let talk = self.voice.talk.as_ref()?;
        if !self.talking_here() || talk.minimized {
            return None;
        }
        let p = style::palette(cx);
        let stopped = talk.paused || talk.error.is_some();
        // At its side and not over it: the orb is what is looked at. They show
        // without the mouse too while there is something to do about it.
        let controls = h_flex()
            .absolute()
            .left(relative(0.5))
            .ml(px(orb::SIZE / 2. + 10.))
            .top_0()
            .h(px(orb::SIZE))
            .gap(px(2.))
            .when(!stopped, |d| {
                d.invisible().group_hover("voice", |s| s.visible())
            })
            .child(if stopped {
                control("voice-resume", Lucide::Play, "Go on listening")
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_talk_pause(cx)))
            } else {
                control("voice-pause", Lucide::Pause, "Pause")
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_talk_pause(cx)))
            })
            .child(
                control("voice-minimize", Lucide::Minimize2, "Minimize")
                    .on_click(cx.listener(|this, _, _, cx| this.minimize_talk(true, cx))),
            )
            .child(
                control("voice-close", Lucide::X, "End the conversation (⌃⇧V)")
                    .on_click(cx.listener(|this, _, _, cx| this.end_talk(cx))),
            );
        let (text, color): (SharedString, Hsla) = match &talk.error {
            Some(error) => (error.clone(), p.danger),
            None if !talk.words.is_empty() => (last_words(&talk.words), p.ink_2),
            None => (state_label(talk.look).into(), p.faint),
        };
        Some(
            v_flex()
                .group("voice")
                .debug_selector(|| "voice-orb".into())
                .relative()
                .flex_none()
                .w_full()
                .h(px(ROW))
                .items_center()
                .gap_1()
                .child(
                    div()
                        .id("orb")
                        .flex_none()
                        .size(px(orb::SIZE))
                        .rounded_full()
                        .cursor_pointer()
                        .child(talk.orb.clone())
                        .on_click(cx.listener(|this, _, _, cx| this.orb_clicked(cx))),
                )
                .child(
                    div()
                        .max_w_full()
                        .h(px(18.))
                        .px_2()
                        .truncate()
                        .type_style(style::LABEL)
                        .line_height(px(18.))
                        .text_color(color)
                        .child(text),
                )
                .child(controls)
                .into_any_element(),
        )
    }

    /// Why voice didn't do what was asked, until it is closed or used again.
    fn render_voice_note(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (chat, text) = self.voice.note.as_ref()?;
        if *chat != self.conv().session_id {
            return None;
        }
        let p = style::palette(cx);
        Some(
            h_flex()
                .debug_selector(|| "voice-note".into())
                .w_full()
                .px_2()
                .gap_2()
                .type_style(style::LABEL)
                .text_color(p.muted)
                .child(Icon::new(Lucide::Mic).small().flex_none())
                .child(div().flex_1().min_w_0().child(text.clone()))
                .child(
                    control("voice-note-close", Lucide::X, "Dismiss").on_click(cx.listener(
                        |this, _, _, cx| {
                            this.voice.note = None;
                            cx.notify();
                        },
                    )),
                )
                .into_any_element(),
        )
    }

    /// The composer's buttons: hold to dictate, and the conversation.
    pub(crate) fn render_voice_buttons(&self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let dictating = self.dictating();
        let finishing = self.voice.dictation.is_some() && !dictating;
        let here = self.talking_here();
        let talk = self.voice.talk.as_ref().filter(|_| here);
        // A plain element: a button acts when let go, and this is about being
        // held.
        let dictate = div()
            .id("dictate")
            .debug_selector(|| "dictate".into())
            .flex_none()
            .size(style::BUTTON_SM_HEIGHT)
            .flex()
            .items_center()
            .justify_center()
            .rounded(style::RADIUS_SM)
            .cursor_pointer()
            .text_color(if dictating { p.ember } else { p.muted })
            .when(dictating, |d| d.bg(p.ember_soft))
            .when(!dictating, |d| {
                d.hover(|d| d.bg(p.hover).text_color(p.ink))
                    .tooltip(|window, cx| Tooltip::new("Hold to dictate (⌃⇧D)").build(window, cx))
            })
            .when(finishing, |d| d.opacity(0.5))
            .child(Icon::new(Lucide::Mic).medium())
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    // The composer keeps the keys.
                    window.prevent_default();
                    this.start_dictation(window, cx)
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.finish_dictation(cx)),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.finish_dictation(cx)),
            );
        let minimized = talk.filter(|t| t.minimized);
        let (icon, tip): (_, SharedString) = match (talk, minimized) {
            (_, Some(t)) => (
                match t.look {
                    OrbLook::Paused | OrbLook::Failed => Lucide::Pause,
                    _ => Lucide::AudioLines,
                },
                format!("{} — show the voice conversation", state_label(t.look)).into(),
            ),
            (Some(_), None) => (
                Lucide::AudioLines,
                "End the voice conversation (⌃⇧V)".into(),
            ),
            (None, _) => (Lucide::AudioLines, "Talk to this chat (⌃⇧V)".into()),
        };
        let expand = minimized.is_some();
        let icon = Icon::new(icon).when(here, |icon| icon.text_color(p.ember));
        let conversation = sidebar::icon_button("talk", icon, tip)
            .size(style::BUTTON_SM_HEIGHT)
            .rounded(style::RADIUS_SM)
            .on_click(cx.listener(move |this, _, window, cx| {
                if expand {
                    this.minimize_talk(false, cx)
                } else {
                    this.toggle_talk(window, cx)
                }
            }));
        h_flex()
            .flex_none()
            .gap(px(2.))
            .child(dictate)
            .child(conversation)
    }
}

/// One of the round buttons by the orb.
fn control(id: &'static str, icon: Lucide, tip: &'static str) -> Button {
    Button::new(id)
        .debug_selector(move || id.into())
        .ghost()
        .icon(Icon::new(icon))
        .size(style::ROW_BUTTON)
        .rounded(ButtonRounded::Size(px(12.)))
        .tooltip(tip)
}

fn state_label(look: OrbLook) -> &'static str {
    match look {
        OrbLook::Starting => "Getting ready…",
        OrbLook::Listening => "Listening",
        OrbLook::Working => "Working",
        OrbLook::Speaking => "Speaking — click the orb to interrupt",
        OrbLook::Paused => "Paused",
        OrbLook::Failed => "Stopped",
    }
}

/// The end of what is being said, which is what is new: a line's worth.
fn last_words(words: &str) -> SharedString {
    const LINE: usize = 90;
    let extra = words.chars().count().saturating_sub(LINE);
    if extra == 0 {
        return words.to_string().into();
    }
    let tail: String = words.chars().skip(extra).collect();
    let whole = tail.split_once(' ').map_or(tail.as_str(), |(_, rest)| rest);
    format!("…{whole}").into()
}
