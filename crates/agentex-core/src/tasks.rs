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
    /// Always empty in lists: read a task's output, at most
    /// [`MAX_TASK_OUTPUT`] bytes, with [`crate::SessionHandle::task_output`].
    pub output: String,
    /// The subagent this task runs under (a Claude Code subagent's own
    /// background task); `None` for the session's own.
    pub parent: Option<TaskParent>,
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
            status: String::new(),
            started_ms: 0,
            output: String::new(),
            parent: parent.map(|p| TaskParent {
                id: p.into(),
                title: p.into(),
            }),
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
    fn tail_keeps_the_end_on_a_char_boundary() {
        assert_eq!(tail("hello", 10), "hello");
        assert_eq!(tail("hello", 2), "lo");
        // "é" is two bytes: a cut inside it moves past it.
        assert_eq!(tail("aé", 1), "");
        assert_eq!(tail("aéb", 2), "b");
    }
}
