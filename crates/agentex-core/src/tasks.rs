//! What runs in the background of a session, for a UI to list and stop:
//! shells started with `run_in_background`, and the background tasks of
//! Claude Code and Codex (including read-only subagent activity).
//! See [`crate::SessionHandle::tasks`].
//!
//! With `AGENTEX_DEBUG_TASKS` set, [`debug_tasks!`] prints what a run and a
//! Tasks list see, for when a list does not show everything a session has.

/// Prints, with `AGENTEX_DEBUG_TASKS` set, a line about the task list: a
/// run starting or ending, a message, what a list holds.
#[macro_export]
macro_rules! debug_tasks {
    ($($t:tt)*) => {
        if ::std::env::var_os("AGENTEX_DEBUG_TASKS").is_some() {
            eprintln!("agentex tasks: {}", format_args!($($t)*));
        }
    };
}

/// Opens what the model is told when a background task ends.
pub(crate) const NOTIFICATION: &str = "<task-notification>";

/// Whether a user text block is a task notification.
pub fn is_notification(text: &str) -> bool {
    text.starts_with(NOTIFICATION)
}

/// `s` for a value inside a notification's tags.
pub(crate) fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TaskKind {
    #[default]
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

#[derive(Clone, Debug, Default, PartialEq, Eq)]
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
    /// Unix milliseconds it ended at; 0 while it runs or when unknown.
    pub ended_ms: u64,
    /// Always empty in lists: read a task's output, at most
    /// [`MAX_TASK_OUTPUT`] bytes, with [`crate::SessionHandle::task_output`].
    pub output: String,
    /// The subagent this task runs under (a Claude Code subagent's own
    /// background task); `None` for the session's own.
    pub parent: Option<TaskParent>,
    /// A shell's raw command when `title` is its description; empty when the
    /// title already is the command.
    pub command: String,
    /// An agent's type (`reviewer`, `general-purpose`…); empty if unknown.
    pub agent_type: String,
    /// The model an agent runs on; empty if unknown.
    pub model: String,
}

impl TaskInfo {
    /// Whether [`crate::SessionHandle::stop_task`] can stop this task.
    /// Codex subagents are observable but have no per-agent stop RPC.
    pub fn can_stop(&self) -> bool {
        self.running && !self.id.starts_with("codex:agent:")
    }

    /// Whether it ended badly: a failed agent, a shell that exited non-zero.
    pub fn failed(&self) -> bool {
        if self.running {
            return false;
        }
        let s = self.status.as_str();
        let signal = s
            .strip_prefix("signal ")
            .is_some_and(|n| n.trim().parse::<u32>().is_ok());
        signal
            || s.starts_with("fail")
            || s.starts_with("error")
            || s.strip_prefix("exit ")
                .is_some_and(|c| c.trim() != "0" && c.trim() != "code 0")
    }

    /// Whether the user stopped it.
    pub fn stopped(&self) -> bool {
        !self.running
            && !self.failed()
            && ["stopped", "killed", "was stopped", "cancel"]
                .iter()
                .any(|w| self.status.starts_with(w))
    }
}

/// The agent a task belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskParent {
    pub id: String,
    /// The agent's description.
    pub title: String,
}

/// Puts each task that has a parent in the list right after it, after the
/// parent's earlier children; tasks whose parent isn't listed stay where
/// they are. `tasks` is in start order.
pub fn nest(tasks: Vec<TaskInfo>) -> Vec<TaskInfo> {
    let listed = |t: &TaskInfo| {
        t.parent
            .as_ref()
            .is_some_and(|p| tasks.iter().any(|o| o.id == p.id))
    };
    let (children, mut out): (Vec<_>, Vec<_>) = tasks.iter().cloned().partition(listed);
    for child in children {
        let parent = child.parent.as_ref().map(|p| p.id.clone());
        let at = out
            .iter()
            .rposition(|t| t.parent.as_ref().map(|p| &p.id) == parent.as_ref())
            .or_else(|| out.iter().position(|t| Some(&t.id) == parent.as_ref()))
            .map_or(out.len(), |i| i + 1);
        out.insert(at, child);
    }
    out
}

/// Two counters. The first goes up whenever the task list changes: a task
/// starts, ends, is stopped or is forgotten. The second goes up when a shell
/// has new output, which a UI needs only for the tasks it shows open. The
/// shells, the subagents and the Claude Code engines of a session each bump
/// their end of one signal; see [`crate::SessionHandle::tasks_changes`].
#[derive(Clone)]
pub(crate) struct Signal {
    list: std::sync::Arc<tokio::sync::watch::Sender<u64>>,
    output: std::sync::Arc<tokio::sync::watch::Sender<u64>>,
}

impl Default for Signal {
    fn default() -> Self {
        Self {
            list: std::sync::Arc::new(tokio::sync::watch::channel(0).0),
            output: std::sync::Arc::new(tokio::sync::watch::channel(0).0),
        }
    }
}

impl Signal {
    /// The list changed.
    pub(crate) fn bump(&self) {
        self.list.send_modify(|n| *n += 1);
    }

    /// Only output changed.
    pub(crate) fn bump_output(&self) {
        self.output.send_modify(|n| *n += 1);
    }

    pub(crate) fn subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
        self.list.subscribe()
    }

    pub(crate) fn subscribe_output(&self) -> tokio::sync::watch::Receiver<u64> {
        self.output.subscribe()
    }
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
    use super::*;

    fn task(id: &str, parent: Option<&str>) -> TaskInfo {
        TaskInfo {
            id: id.into(),
            kind: TaskKind::Shell,
            title: id.into(),
            running: true,
            parent: parent.map(|p| TaskParent {
                id: p.into(),
                title: p.into(),
            }),
            ..TaskInfo::default()
        }
    }

    #[test]
    fn nest_puts_children_under_their_parent() {
        let tasks = vec![
            task("a1", None),
            task("sh1", Some("a1")),
            task("b", None),
            task("sh2", Some("a1")),
            task("orphan", Some("gone")),
            task("sh3", Some("b")),
        ];
        let ids: Vec<_> = nest(tasks).into_iter().map(|t| t.id).collect();
        // The orphan keeps its place relative to the roots.
        assert_eq!(ids, ["a1", "sh1", "sh2", "b", "sh3", "orphan"]);
    }

    #[test]
    fn failed_and_stopped_read_the_status() {
        let ended = |status: &str| TaskInfo {
            running: false,
            status: status.into(),
            ..TaskInfo::default()
        };
        assert!(ended("failed").failed() && ended("exit 2").failed());
        assert!(ended("signal 15").failed() && !ended("signal 15").stopped());
        assert!(ended("failed (killed by a signal)").failed());
        assert!(!ended("failed (killed by a signal)").stopped());
        assert!(!ended("exit 0").failed() && !ended("completed").failed());
        assert!(ended("killed").stopped() && ended("was stopped").stopped());
        assert!(!task("a", None).failed() && !task("a", None).stopped());
    }

    #[test]
    fn tail_keeps_the_end_on_a_char_boundary() {
        assert_eq!(tail("hello", 10), "hello");
        assert_eq!(tail("hello", 2), "lo");
        // "é" is two bytes: a cut inside it moves past it.
        assert_eq!(tail("aé", 1), "");
        assert_eq!(tail("aéb", 2), "b");
    }
}
