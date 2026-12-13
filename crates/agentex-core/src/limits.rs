//! The resource signals the model sees in reminders: time spent on a long
//! turn, and context left before automatic compaction. They go in reminders
//! added to the conversation, never in the system prompt, which stays the
//! same across sessions for the cache.

use std::time::Duration;

/// A section of the session context: the model learns once that the history
/// is compacted on its own, so it doesn't cut a long task short to save
/// context.
pub const COMPACTION_NOTE: &str = "\n\n\
Context: when this conversation nears the context window, its older part is compacted automatically into a summary and the work goes on. \
Don't stop early, skip steps or rush to finish to save context; work until the task is done.";

/// How often a long turn is told how long it has run.
pub const ELAPSED_EVERY: Duration = Duration::from_secs(10 * 60);

fn reminder(text: &str) -> String {
    format!(
        "{}\n{text}\n</system-reminder>",
        crate::prompt::REMINDER_TAG
    )
}

/// Tells a long turn how long it has run, every [`ELAPSED_EVERY`].
#[derive(Debug)]
pub struct Clock {
    /// When the next reminder is due.
    next: Duration,
}

impl Default for Clock {
    fn default() -> Self {
        Self {
            next: ELAPSED_EVERY,
        }
    }
}

impl Clock {
    /// The reminder due after `elapsed` of the turn, if one is: one at a
    /// time, however many periods went by since the last.
    pub fn due(&mut self, elapsed: Duration) -> Option<String> {
        if elapsed < self.next {
            return None;
        }
        let periods = elapsed.as_secs() / ELAPSED_EVERY.as_secs();
        self.next = ELAPSED_EVERY * (periods as u32 + 1);
        Some(elapsed_reminder(elapsed))
    }
}

/// The reminder that a turn has run for `elapsed`.
pub fn elapsed_reminder(elapsed: Duration) -> String {
    let minutes = elapsed.as_secs() / 60;
    reminder(&format!(
        "This turn has been running for {minutes} minutes. This is information, not a deadline: keep working until the task is done, and if the user hasn't heard from you in a while, a one-line update on where things stand helps."
    ))
}

/// The share of the context left before automatic compaction at which the
/// model is told, from the most to the least: each fires once as it is
/// crossed, and again after a compaction frees the context.
pub const CONTEXT_LEFT: [u64; 3] = [50, 25, 10];

/// The context reminder due after a request of `used` prompt tokens, when
/// compaction starts past `limit` tokens of a `window`-token window.
/// `reported` is how many of [`CONTEXT_LEFT`] the model was told about; it
/// goes down when compaction frees the context.
pub fn context_signal(used: u64, limit: u64, window: u64, reported: &mut usize) -> Option<String> {
    if used == 0 || limit == 0 {
        return None;
    }
    let left = 100u64.saturating_sub(used.saturating_mul(100) / limit);
    let level = CONTEXT_LEFT.iter().filter(|&&t| left <= t).count();
    if level <= *reported {
        *reported = level;
        return None;
    }
    *reported = level;
    Some(reminder(&format!(
        "Context: {} of the {}-token window used; about {left}% left before older history is compacted automatically (at about {} tokens). Compaction keeps the work going, so there is no need to stop or cut corners; keep tool output lean where you can.",
        thousands(used),
        thousands(window),
        thousands(limit)
    )))
}

/// `n` as `123k` for large counts.
fn thousands(n: u64) -> String {
    if n >= 10_000 {
        format!("{}k", n / 1000)
    } else {
        n.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elapsed_reminders_every_ten_minutes() {
        let mut c = Clock::default();
        let min = |m: u64| Duration::from_secs(m * 60);
        assert_eq!(c.due(min(0)), None);
        assert_eq!(c.due(min(9)), None);
        let r = c.due(min(10)).unwrap();
        assert!(r.starts_with(crate::prompt::REMINDER_TAG));
        assert!(r.contains("running for 10 minutes"), "{r}");
        assert_eq!(c.due(min(11)), None);
        assert_eq!(c.due(min(19)), None);
        assert!(c.due(min(20)).unwrap().contains("20 minutes"));
        // A long step past several periods: one reminder, then the next
        // period after it.
        assert!(c.due(min(47)).unwrap().contains("47 minutes"));
        assert_eq!(c.due(min(49)), None);
        assert!(c.due(min(50)).is_some());
    }

    #[test]
    fn context_reminders_fire_once_per_threshold() {
        let (limit, window) = (100_000, 128_000);
        let mut reported = 0;
        // Under half the way to compaction: nothing.
        assert_eq!(context_signal(0, limit, window, &mut reported), None);
        assert_eq!(context_signal(40_000, limit, window, &mut reported), None);
        // 50% left.
        let r = context_signal(50_000, limit, window, &mut reported).unwrap();
        assert!(r.starts_with(crate::prompt::REMINDER_TAG));
        assert!(r.contains("50k of the 128k-token window"), "{r}");
        assert!(r.contains("about 50% left"), "{r}");
        assert!(r.contains("compacted automatically"), "{r}");
        assert_eq!(reported, 1);
        assert_eq!(context_signal(60_000, limit, window, &mut reported), None);
        // Straight past 25% and 10%: one reminder.
        let r = context_signal(92_000, limit, window, &mut reported).unwrap();
        assert!(r.contains("about 8% left"), "{r}");
        assert_eq!(reported, 3);
        assert_eq!(context_signal(95_000, limit, window, &mut reported), None);
        // Compaction frees the context: the thresholds fire again.
        assert_eq!(context_signal(20_000, limit, window, &mut reported), None);
        assert_eq!(reported, 0);
        assert!(context_signal(76_000, limit, window, &mut reported).is_some());
        assert_eq!(reported, 2);
    }

    #[test]
    fn compaction_note_is_a_context_section() {
        assert!(COMPACTION_NOTE.starts_with("\n\n"));
        assert!(COMPACTION_NOTE.contains("compacted automatically"));
    }
}
