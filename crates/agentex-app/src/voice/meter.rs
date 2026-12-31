//! Compact voice activity. Only this small view redraws on audio frames.
use super::{AgentexApp, BEAT, Instant, Listening, OrbLook, view};
use crate::icons::Lucide;
use crate::style::{self, TypeExt};
use gpui_kit::component::{Icon, Sizable, h_flex};
use gpui_kit::{
    Context, IntoElement, ParentElement, Render, Styled, Task, WeakEntity, Window, div, px,
};

pub(super) struct Meter {
    app: WeakEntity<AgentexApp>,
    look: OrbLook,
    since: Instant,
    recording: bool,
    level: f32,
    frames: Option<Task<()>>,
}

impl Meter {
    #[cfg(test)]
    pub(super) fn moving(&self) -> bool {
        self.frames.is_some()
    }

    pub(super) fn new(app: WeakEntity<AgentexApp>, recording: bool) -> Self {
        Self {
            app,
            recording,
            since: Instant::now(),
            look: OrbLook::Starting,
            level: 0.,
            frames: None,
        }
    }

    pub(super) fn show(&mut self, look: OrbLook, visible: bool, cx: &mut Context<Self>) {
        if self.look != look {
            self.look = look;
            self.level = 0.;
            cx.notify();
        }
        if !visible || matches!(look, OrbLook::Paused | OrbLook::Failed) {
            self.frames = None;
        } else if self.frames.is_none() {
            self.frames = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(BEAT).await;
                    if this
                        .update(cx, |meter, cx| {
                            let level = meter
                                .app
                                .read_with(cx, |app, _| {
                                    if meter.recording {
                                        app.voice
                                            .dictation
                                            .as_ref()
                                            .and_then(|d| d.session.as_ref())
                                            .map_or(0., Listening::level)
                                    } else {
                                        app.voice_level()
                                    }
                                })
                                .unwrap_or(0.);
                            meter.level += (level - meter.level)
                                * if level > meter.level { 0.7 } else { 0.25 };
                            cx.notify();
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            }));
        }
    }
}

fn clock(seconds: u64) -> String {
    format!("{:02}:{:02}", seconds / 60, seconds % 60)
}

fn heights(look: OrbLook, time: f32, level: f32) -> [f32; 9] {
    let output = look == OrbLook::Speaking;
    let speed = if output { 8. } else { 3. };
    let amplitude = if output { 5. } else { 2.5 };
    std::array::from_fn(|i| {
        let x = i as f32 - 4.;
        let phase = time * speed + x * if output { -1.2 } else { 0.8 };
        3. + (amplitude + 10. * level.clamp(0., 1.))
            * (1. - x.abs() * 0.14)
            * (0.55 + 0.45 * phase.sin())
    })
}

impl Render for Meter {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = style::palette(cx);
        let elapsed = self.since.elapsed();
        let time = elapsed.as_secs_f32();
        let mut signal = h_flex()
            .w(px(34.))
            .h(px(18.))
            .justify_center()
            .gap(px(2.))
            .text_color(p.ember);
        match self.look {
            OrbLook::Starting | OrbLook::Working => {
                for i in 0..3 {
                    let pulse = (time * 5. - i as f32 * 1.3).sin();
                    signal = signal.child(
                        div()
                            .size(px(4.))
                            .rounded_full()
                            .bg(p.ember)
                            .opacity(0.65 + 0.35 * pulse),
                    );
                }
            }
            OrbLook::Listening | OrbLook::Speaking => {
                for height in heights(self.look, time, self.level) {
                    signal = signal.child(div().w(px(2.)).h(px(height)).rounded_full().bg(p.ember));
                }
            }
            OrbLook::Paused | OrbLook::Failed => {
                signal = signal.child(
                    Icon::new(if self.look == OrbLook::Paused {
                        Lucide::Pause
                    } else {
                        Lucide::Mic
                    })
                    .small(),
                );
            }
        }
        let label = if self.recording {
            clock(elapsed.as_secs())
        } else {
            match self.look {
                OrbLook::Starting => "Starting",
                OrbLook::Working => "Thinking",
                OrbLook::Speaking => "Speaking",
                _ => view::state_label(self.look),
            }
            .to_owned()
        };
        h_flex()
            .flex_none()
            .gap_1()
            .type_style(style::LABEL)
            .text_color(p.ink)
            .child(signal)
            .child(label)
    }
}

#[test]
fn motion_and_elapsed_time() {
    assert_eq!(clock(7), "00:07");
    assert_eq!(clock(125), "02:05");
    assert_eq!(clock(6001), "100:01");
    let quiet = heights(OrbLook::Listening, 0., 0.);
    assert_ne!(quiet, heights(OrbLook::Listening, 0.5, 0.));
    for state in [OrbLook::Listening, OrbLook::Speaking] {
        assert!(
            heights(state, 1., 1.).iter().sum::<f32>() > heights(state, 1., 0.).iter().sum::<f32>()
        );
    }
    assert_ne!(quiet, heights(OrbLook::Speaking, 0., 0.));
}
