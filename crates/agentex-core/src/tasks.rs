//! What runs in the background of a session, for a UI to list and stop:
//! shells started with `run_in_background`, background subagents and
//! workflow runs, and the background tasks of Claude Code itself. See [`crate::SessionHandle::tasks`].

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskKind {
    Shell,
    Agent,
    Workflow,
}

impl TaskKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Shell => "Shell",
            Self::Agent => "Agent",
            Self::Workflow => "Workflow",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskInfo {
    pub id: String,
    pub kind: TaskKind,
    /// The command, the agent's description or the workflow's name.
    pub title: String,
    pub running: bool,
    /// How it ended ("exit 0", "killed", "completed"…); empty while running.
    pub status: String,
    /// Unix milliseconds.
    pub started_ms: u64,
    /// The latest output (shells only; Claude Code's once they end), at most [`MAX_TASK_OUTPUT`] bytes.
    pub output: String,
}

/// Output a [`TaskInfo`] carries, from the end.
pub const MAX_TASK_OUTPUT: usize = 64 << 10;

/// The last `max` bytes of `s`, cut at a character boundary.
pub(crate) fn tail(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut cut = s.len() - max;
    while !s.is_char_boundary(cut) {
        cut += 1;
    }
    &s[cut..]
}

#[cfg(test)]
mod tests {
    use super::tail;

    #[test]
    fn tail_keeps_the_end_on_a_char_boundary() {
        assert_eq!(tail("hello", 10), "hello");
        assert_eq!(tail("hello", 2), "lo");
        // "é" is two bytes: a cut inside it moves past it.
        assert_eq!(tail("aé", 1), "");
        assert_eq!(tail("aéb", 2), "b");
    }
}
