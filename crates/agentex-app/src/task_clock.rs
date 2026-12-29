//! One wake-up for the next visible duration change in the open panel.
//! Durations come from timestamps. A timer never advances a counter.
use super::*;
use std::time::Duration;

pub(super) fn compact(ms: u64) -> String {
    let s = ms / 1000;
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        _ => format!("{}h {}m", s / 3600, s % 3600 / 60),
    }
}

pub(super) fn exact(ms: u64) -> String {
    let s = ms / 1000;
    format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

fn until_change(ms: u64) -> u64 {
    let unit = if ms < 60_000 { 1000 } else { 60_000 };
    unit - ms % unit
}

pub(super) struct Clock {
    pub(super) visible: bool,
    wake: Option<(u64, Task<()>)>,
}

impl Clock {
    pub(super) fn new(visible: bool) -> Self {
        Self {
            visible,
            wake: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn deadline(&self) -> Option<u64> {
        self.wake.as_ref().map(|(at, _)| *at)
    }
}

impl AgentexApp {
    pub(super) fn sync_clock(&mut self, redraw: bool, cx: &mut Context<Self>) {
        let now = session::now_ms();
        let delay = if !self.clock.visible || self.settings.is_some() {
            None
        } else if self.activity.open {
            self.activity.running_times(now).map(until_change).min()
        } else if self.worktrees_card.model.open {
            self.worktrees_card
                .model
                .running_times(now)
                .map(until_change)
                .min()
        } else {
            None
        };
        let Some(delay) = delay else {
            self.clock.wake = None;
            return;
        };
        // If a stream update races a due timer, leave its wake queued.
        // Only the timer or a return to visibility should request a redraw.
        if !redraw && self.clock.wake.as_ref().is_some_and(|(at, _)| *at <= now) {
            return;
        }
        if redraw {
            if self.activity.open {
                self.refresh_task_models();
                self.activity_body.update(cx, |_, cx| cx.notify());
            } else {
                self.worktrees_card.redraw_times(cx);
            }
        }
        let deadline = now.saturating_add(delay);
        if self
            .clock
            .wake
            .as_ref()
            .is_some_and(|(at, _)| *at == deadline)
        {
            return;
        }
        let timer = cx.background_executor().timer(Duration::from_millis(delay));
        self.clock.wake = Some((
            deadline,
            cx.spawn(async move |app, cx| {
                timer.await;
                let _ = app.update(cx, |app, cx| {
                    app.clock.wake = None;
                    app.sync_clock(true, cx);
                });
            }),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::{compact, exact, until_change};

    #[test]
    fn next_change_follows_the_displayed_unit() {
        for (ms, label, delay) in [
            (0, "0s", 1000),
            (999, "0s", 1),
            (59_999, "59s", 1),
            (60_000, "1m", 60_000),
            (61_234, "1m", 58_766),
            (3_599_999, "59m", 1),
            (3_600_000, "1h 0m", 60_000),
            (3_901_234, "1h 5m", 58_766),
        ] {
            assert_eq!(compact(ms), label);
            assert_eq!(until_change(ms), delay);
            assert_eq!(compact(ms + delay - 1), label);
            assert_ne!(compact(ms + delay), label);
        }
        assert_eq!(exact(3_901_234), "1:05:01");
    }
}
