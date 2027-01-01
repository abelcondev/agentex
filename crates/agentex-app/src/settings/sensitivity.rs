use super::*;
use agentex_voice_input::meter::{Ambient, Reading};
use futures::StreamExt;

#[derive(Default)]
pub(super) struct Check {
    task: Option<Task<()>>,
    reading: Option<Reading>,
    failed: bool,
}

impl SettingsView {
    fn check_mic(&mut self, cx: &mut Context<Self>) {
        let stop = self.check.task.is_some();
        self.check = Check::default();
        cx.notify();
        if stop {
            return;
        }
        let Ok(mut meter) = (self.start_meter)() else {
            self.check.failed = true;
            return;
        };
        self.check.task = Some(cx.spawn(async move |this, cx| {
            while let Some(reading) = meter.readings.next().await {
                if this
                    .update(cx, |this, cx| {
                        this.check.reading = Some(reading);
                        cx.notify();
                    })
                    .is_err()
                {
                    return;
                }
            }
            let _ = this.update(cx, |this, cx| {
                this.check.failed = this
                    .check
                    .reading
                    .is_none_or(|r| matches!(r.ambient, Ambient::Sampling));
                this.check.task = None;
                cx.notify();
            });
        }));
    }

    fn threshold(&mut self, db: i32, cx: &mut Context<Self>) {
        self.set_voice(
            config::Voice {
                least_level_db: db,
                ..self.voice.clone()
            },
            cx,
        );
    }

    pub(super) fn sensitivity(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let db = self.voice.least_level();
        let active = self.check.task.is_some();
        let reading = self.check.reading;
        let label = if active { "Stop" } else { "Test mic" };
        let hint = match reading.map(|r| r.ambient) {
            _ if self.check.failed => {
                "Mic unavailable. Check permissions or set the limit manually.".to_string()
            }
            Some(Ambient::Sampling) => "Stay quiet while measuring room noise…".into(),
            Some(Ambient::Unreliable) => "No reliable sample. Limit unchanged.".into(),
            Some(Ambient::Suggest(_)) if !active => {
                "Test finished. Adjust the limit or test again.".into()
            }
            Some(Ambient::Suggest(_)) => "Speak normally. Keep your voice above the mark.".into(),
            None if active => "Waiting for microphone access…".into(),
            None => "Higher limits ignore quieter voices. Pause audio and stay quiet for the test."
                .into(),
        };
        let owner = cx.entity().downgrade();
        let menu = Button::new("voice-threshold")
            .small()
            .outline()
            .label(format!("{db} dBFS"))
            .accessibility_label(format!("Minimum conversation level, {db} dBFS"))
            .dropdown_caret(true)
            .dropdown_menu(move |menu, _, _| {
                let mut menu = menu;
                let default = config::Voice::default().least_level();
                for level in (-55..=-25).step_by(5) {
                    let owner = owner.clone();
                    let suffix = if level == default { " (default)" } else { "" };
                    menu = menu.item(
                        PopupMenuItem::new(format!("{level} dBFS{suffix}"))
                            .checked(db == level)
                            .on_click(move |_, _, cx| {
                                let _ = owner.update(cx, |this, cx| this.threshold(level, cx));
                            }),
                    );
                }
                menu
            });
        let position = |value: f32| relative(((value + 75.) / 65.).clamp(0., 1.));
        let mut detail = v_flex()
            .flex_1()
            .min_w_0()
            .gap_1()
            .child(div().text_sm().child("Microphone sensitivity"))
            .child(div().text_xs().text_color(p.muted).child(hint));
        if active && let Some(r) = reading {
            detail = detail.child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .debug_selector(|| "level-meter".into())
                            .relative()
                            .flex_1()
                            .h(px(6.))
                            .bg(p.hairline)
                            .child(div().h_full().w(position(r.db)).bg(p.success))
                            .child(
                                div()
                                    .absolute()
                                    .left(position(db as f32))
                                    .top(px(-3.))
                                    .w(px(2.))
                                    .h(px(12.))
                                    .bg(p.ink),
                            ),
                    )
                    .child(div().text_xs().child(format!("{:.0} dBFS", r.db))),
            );
        }
        let mut controls = v_flex().gap_1().child(
            h_flex()
                .gap_1()
                .child(
                    div().debug_selector(|| "test-microphone".into()).child(
                        Button::new("test-mic")
                            .small()
                            .outline()
                            .label(label)
                            .accessibility_label(if active {
                                "Stop microphone test"
                            } else {
                                "Test microphone and measure room noise"
                            })
                            .on_click(cx.listener(|this, _, _, cx| this.check_mic(cx))),
                    ),
                )
                .child(menu),
        );
        if let Some(Reading {
            ambient: Ambient::Suggest(value),
            ..
        }) = reading
            && db != value
        {
            controls = controls.child(
                Button::new("apply-level")
                    .small()
                    .outline()
                    .label(format!("Use {value} dBFS"))
                    .on_click(cx.listener(move |this, _, _, cx| this.threshold(value, cx))),
            );
        }
        row("voice-sensitivity", 3, p)
            .debug_selector(|| "voice-sensitivity".into())
            .child(detail)
            .child(controls)
    }
}
