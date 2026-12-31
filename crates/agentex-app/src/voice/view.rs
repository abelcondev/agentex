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

    pub(crate) fn render_dictation(&self, cx: &mut Context<Self>) -> Option<Div> {
        let d = self.voice.dictation.as_ref()?;
        let p = style::palette(cx);
        let stop = div()
            .id("dictation-stop")
            .debug_selector(|| "dictation-stop".into())
            .size(style::BUTTON_SM_HEIGHT)
            .rounded_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(p.ember)
            .cursor_pointer()
            .hover(|s| s.opacity(0.85))
            .child(div().size(px(10.)).rounded(px(2.)).bg(p.on_primary))
            .tooltip(|window, cx| {
                Tooltip::new("Stop dictation and keep the text").build(window, cx)
            })
            .on_click(cx.listener(|this, _, _, cx| this.finish_dictation(cx)));
        Some(
            h_flex()
                .flex_none()
                .h(style::BUTTON_HEIGHT)
                .gap_2()
                .child(
                    h_flex()
                        .rounded_full()
                        .bg(p.ember_soft)
                        .pl_2()
                        .pr(px(2.))
                        .gap_2()
                        .h(style::BUTTON_HEIGHT)
                        .when(!d.finishing, |bar| bar.child(d.meter.clone()).child(stop))
                        .when(d.finishing, |bar| {
                            bar.child(
                                div()
                                    .pr_2()
                                    .type_style(style::LABEL)
                                    .text_color(p.ink)
                                    .child("Finishing…"),
                            )
                        }),
                )
                .child(
                    control(
                        "dictation-cancel",
                        Lucide::X,
                        "Cancel dictation and restore the previous draft",
                    )
                    .on_click(
                        cx.listener(|this, _, window, cx| this.discard_dictation(window, cx)),
                    ),
                ),
        )
    }

    pub(crate) fn render_voice_buttons(&self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let here = self.talking_here();
        let row = h_flex().flex_none().gap(px(2.));
        if let Some(talk) = self.voice.talk.as_ref().filter(|_| self.compact_voice()) {
            let tip = if talk.tight {
                "The orb returns when the request closes"
            } else {
                "Expand voice conversation"
            };
            return row.child(
                div()
                    .id("talk")
                    .debug_selector(|| "voice-capsule".into())
                    .flex()
                    .items_center()
                    .h(style::BUTTON_SM_HEIGHT)
                    .px_2()
                    .rounded_full()
                    .cursor_pointer()
                    .bg(p.ember_soft)
                    .hover(|s| s.bg(p.hover))
                    .child(talk.meter.clone())
                    .tooltip(move |window, cx| Tooltip::new(tip).build(window, cx))
                    .on_click(cx.listener(|this, _, _, cx| this.minimize_talk(false, cx))),
            );
        }
        let dictate = sidebar::icon_button(
            "dictate",
            Lucide::Mic,
            "Click to dictate, then click Stop. Or hold ⌃⇧D.",
        )
        .debug_selector(|| "dictate".into())
        .size(style::BUTTON_SM_HEIGHT)
        .rounded(style::RADIUS_SM)
        .on_click(cx.listener(|this, _, window, cx| this.start_dictation(window, cx)));
        let tip = if here {
            "End the voice conversation (⌃⇧V)"
        } else {
            "Talk to this chat (⌃⇧V)"
        };
        let icon = Icon::new(Lucide::AudioLines).when(here, |icon| icon.text_color(p.ember));
        row.child(dictate).child(
            sidebar::icon_button("talk", icon, tip)
                .size(style::BUTTON_SM_HEIGHT)
                .rounded(style::RADIUS_SM)
                .on_click(cx.listener(|this, _, window, cx| this.toggle_talk(window, cx))),
        )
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

pub(super) fn state_label(look: OrbLook) -> &'static str {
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
