//! Limits the harness enforces on subagents, and the resource signals the
//! model sees in reminders.
//!
//! The limits live here, not in the prompt: a call over a cap fails with a
//! tool error that names the limit, whatever the model was told. They come
//! from `[limits]` in the config file:
//!
//! ```toml
//! [limits]
//! max_concurrent_subagents = 4   # subagents running at once
//! max_spawn_depth = 2            # 0 turns subagents off
//! max_turn_tokens = 2000000      # optional: no new subagents past this
//! ```
//!
//! The signals (time spent on a long turn, context left before automatic
//! compaction) go in reminders added to the conversation, never in the
//! system prompt, which stays the same across sessions for the cache.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::message::Usage;

/// Subagents running at once by default.
pub const DEFAULT_MAX_CONCURRENT: usize = 4;
/// How deep subagents may nest by default: the main agent is depth 0, its
/// subagents depth 1, theirs depth 2.
pub const DEFAULT_MAX_DEPTH: usize = 2;

/// The caps on subagents (`[limits]` in the config file).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Limits {
    /// Subagents running at once, in the background or the foreground,
    /// workflow agents included; at least 1.
    pub max_concurrent_subagents: usize,
    /// The deepest a subagent may be; 0 turns subagents off.
    pub max_spawn_depth: usize,
    /// Tokens (prompt tokens not read from the cache, plus output) a turn
    /// may spend, its subagents' included, before no new subagent starts;
    /// a workflow run counts its own. `None`: no cap.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_turn_tokens: Option<u64>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_concurrent_subagents: DEFAULT_MAX_CONCURRENT,
            max_spawn_depth: DEFAULT_MAX_DEPTH,
            max_turn_tokens: None,
        }
    }
}

/// What a turn has spent of `usage`, as [`Limits::max_turn_tokens`] counts
/// it: cache reads are cheap and left out.
pub fn tokens(usage: &Usage) -> u64 {
    usage.input_tokens + usage.output_tokens
}

/// The tokens spent between `start` and `now`.
pub fn spent(start: &Usage, now: &Usage) -> u64 {
    tokens(now).saturating_sub(tokens(start))
}

impl Limits {
    /// The limits as the config file gave them, made sane.
    pub fn normalized(mut self) -> Self {
        self.max_concurrent_subagents = self.max_concurrent_subagents.max(1);
        self.max_turn_tokens = self.max_turn_tokens.filter(|&n| n > 0);
        self
    }

    /// Whether an agent at `depth` (the main agent is 0) may start a
    /// subagent.
    pub fn check_depth(&self, depth: usize) -> Result<(), String> {
        if depth < self.max_spawn_depth {
            return Ok(());
        }
        Err(if self.max_spawn_depth == 0 {
            "Subagent limit reached: subagents are turned off (max_spawn_depth = 0 in [limits] of the agentex config). Complete this task directly using your tools instead of spawning an agent; if the user wants subagents, ask them to raise max_spawn_depth.".to_string()
        } else {
            format!(
                "Subagent limit reached: a subagent here would be at depth {}, over max_spawn_depth = {} in [limits] of the agentex config. Complete this task directly using your tools instead of spawning another agent; if the user explicitly wants deeper nesting, ask them to raise max_spawn_depth.",
                depth + 1,
                self.max_spawn_depth
            )
        })
    }

    /// Whether another subagent may start while `running` run, `workflow`
    /// of them agents of workflow runs.
    pub fn check_concurrency(&self, running: usize, workflow: usize) -> Result<(), String> {
        let max = self.max_concurrent_subagents.max(1);
        if running < max {
            return Ok(());
        }
        let busy = match workflow {
            0 => String::new(),
            n if n >= running => " (a workflow run is using them)".to_string(),
            n => format!(" ({n} of them for a workflow run)"),
        };
        Err(format!(
            "Subagent limit reached: {running} subagent{} already running{busy}, and max_concurrent_subagents = {max} in [limits] of the agentex config. Do not retry right away: wait for a running agent to finish (its task-notification arrives on its own), or do this part directly yourself. If the user wants more at once, ask them to raise max_concurrent_subagents.",
            if running == 1 { " is" } else { "s are" }
        ))
    }

    /// Whether another subagent may start after `spent` tokens this turn
    /// (or this workflow run).
    pub fn check_spend(&self, spent: u64) -> Result<(), String> {
        match self.max_turn_tokens {
            Some(max) if spent >= max => Err(format!(
                "Subagent limit reached: this turn has spent {spent} tokens, at or over max_turn_tokens = {max} in [limits] of the agentex config, so no new subagent starts. Finish the work directly, or stop and tell the user what is left so they can decide whether to spend more."
            )),
            _ => Ok(()),
        }
    }

    /// Whether an agent at `depth`, with `running` subagents running
    /// (`workflow` of them for workflow runs) and `spent` tokens spent this
    /// turn, may start or resume one more: the first limit hit, as a tool
    /// error.
    pub fn check_spawn(
        &self,
        depth: usize,
        running: usize,
        workflow: usize,
        spent: u64,
    ) -> Result<(), String> {
        self.check_depth(depth)?;
        self.check_concurrency(running, workflow)?;
        self.check_spend(spent)
    }

    /// The environment that gives a `claude` process the same caps on its
    /// own subagents.
    pub fn claude_env(&self) -> [(&'static str, String); 2] {
        [
            (
                "CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS",
                self.max_concurrent_subagents.max(1).to_string(),
            ),
            (
                "CLAUDE_CODE_MAX_SUBAGENT_SPAWN_DEPTH",
                self.max_spawn_depth.to_string(),
            ),
        ]
    }
}

// ---------------------------------------------------------------------------
// Resource signals
// ---------------------------------------------------------------------------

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
    fn defaults_and_normalizing() {
        let l = Limits::default();
        assert_eq!(l.max_concurrent_subagents, 4);
        assert_eq!(l.max_spawn_depth, 2);
        assert_eq!(l.max_turn_tokens, None);
        let l = Limits {
            max_concurrent_subagents: 0,
            max_spawn_depth: 0,
            max_turn_tokens: Some(0),
        }
        .normalized();
        assert_eq!(l.max_concurrent_subagents, 1);
        assert_eq!(l.max_spawn_depth, 0);
        assert_eq!(l.max_turn_tokens, None);
    }

    #[test]
    fn parses_from_toml_with_defaults() {
        let l: Limits = toml::from_str("max_turn_tokens = 500000").unwrap();
        assert_eq!(
            l,
            Limits {
                max_turn_tokens: Some(500_000),
                ..Limits::default()
            }
        );
        let l: Limits =
            toml::from_str("max_concurrent_subagents = 2\nmax_spawn_depth = 1").unwrap();
        assert_eq!(l.max_concurrent_subagents, 2);
        assert_eq!(l.max_spawn_depth, 1);
    }

    #[test]
    fn depth_cap() {
        let l = Limits::default();
        assert!(l.check_depth(0).is_ok());
        assert!(l.check_depth(1).is_ok());
        let e = l.check_depth(2).unwrap_err();
        assert!(e.contains("max_spawn_depth = 2"), "{e}");
        assert!(e.contains("depth 3"), "{e}");
        assert!(e.contains("directly"), "{e}");
        let off = Limits {
            max_spawn_depth: 0,
            ..Limits::default()
        };
        let e = off.check_depth(0).unwrap_err();
        assert!(e.contains("turned off"), "{e}");
    }

    #[test]
    fn concurrency_cap() {
        let l = Limits {
            max_concurrent_subagents: 2,
            ..Limits::default()
        };
        assert!(l.check_concurrency(0, 0).is_ok());
        assert!(l.check_concurrency(1, 0).is_ok());
        let e = l.check_concurrency(2, 0).unwrap_err();
        assert!(e.contains("2 subagents are already running"), "{e}");
        assert!(e.contains("max_concurrent_subagents = 2"), "{e}");
        assert!(e.contains("wait for a running agent"), "{e}");
        let one = Limits {
            max_concurrent_subagents: 1,
            ..Limits::default()
        };
        assert!(
            one.check_concurrency(1, 0)
                .unwrap_err()
                .contains("1 subagent is")
        );
        // Slots a workflow holds are named as such.
        let e = l.check_concurrency(2, 2).unwrap_err();
        assert!(e.contains("(a workflow run is using them)"), "{e}");
        let e = l.check_concurrency(2, 1).unwrap_err();
        assert!(e.contains("(1 of them for a workflow run)"), "{e}");
    }

    #[test]
    fn spend_cap() {
        assert!(Limits::default().check_spend(u64::MAX).is_ok());
        let l = Limits {
            max_turn_tokens: Some(1000),
            ..Limits::default()
        };
        assert!(l.check_spend(999).is_ok());
        let e = l.check_spend(1000).unwrap_err();
        assert!(e.contains("max_turn_tokens = 1000"), "{e}");
        let start = Usage {
            input_tokens: 100,
            output_tokens: 10,
            cache_read_tokens: 5000,
        };
        let now = Usage {
            input_tokens: 700,
            output_tokens: 410,
            cache_read_tokens: 90_000,
        };
        assert_eq!(spent(&start, &now), 1000);
    }

    #[test]
    fn spawn_checks_in_order() {
        let l = Limits {
            max_concurrent_subagents: 1,
            max_spawn_depth: 1,
            max_turn_tokens: Some(10),
        };
        assert!(l.check_spawn(0, 0, 0, 0).is_ok());
        assert!(
            l.check_spawn(1, 5, 0, 50)
                .unwrap_err()
                .contains("max_spawn_depth")
        );
        assert!(
            l.check_spawn(0, 1, 0, 50)
                .unwrap_err()
                .contains("max_concurrent_subagents")
        );
        assert!(
            l.check_spawn(0, 0, 0, 50)
                .unwrap_err()
                .contains("max_turn_tokens")
        );
    }

    #[test]
    fn claude_code_env() {
        let l = Limits {
            max_concurrent_subagents: 3,
            max_spawn_depth: 1,
            max_turn_tokens: None,
        };
        assert_eq!(
            l.claude_env(),
            [
                ("CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS", "3".to_string()),
                ("CLAUDE_CODE_MAX_SUBAGENT_SPAWN_DEPTH", "1".to_string()),
            ]
        );
    }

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
