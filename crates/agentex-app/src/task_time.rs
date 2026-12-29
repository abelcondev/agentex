//! Wall time of the parent turn. Only closed intervals survive restart:
//! an open interval has no reliable end after an interruption.
use crate::{AgentEvent, Conversation, workspace::Workspace};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, path::PathBuf};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Run {
    total: Option<u64>,
    #[serde(skip)]
    since: Option<u64>,
    #[serde(skip)]
    pub(crate) activity: Option<&'static str>,
}

impl Run {
    fn transition(&mut self, active: bool, now: u64) -> bool {
        match (self.since, active) {
            (None, true) => self.since = Some(now),
            (Some(_), false) => {
                self.total = self.elapsed(now);
                self.since = None;
                return true;
            }
            _ => {}
        }
        false
    }

    pub(crate) fn elapsed(self, now: u64) -> Option<u64> {
        match self.since {
            Some(start) => Some(
                self.total
                    .unwrap_or_default()
                    .saturating_add(now.saturating_sub(start)),
            ),
            None => self.total,
        }
    }

    pub(crate) fn ticking(self) -> bool {
        self.since.is_some()
    }
}

pub(crate) struct Runs {
    path: PathBuf,
    by_id: HashMap<String, Run>,
    pub(crate) changed: bool,
}

impl Runs {
    pub(crate) fn load(dir: PathBuf) -> Self {
        let path = dir.join("task-times.json");
        let by_id = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self {
            path,
            by_id,
            changed: false,
        }
    }

    pub(crate) fn get(&self, id: &str) -> Run {
        self.by_id.get(id).copied().unwrap_or_default()
    }

    pub(crate) fn event(&mut self, c: &Conversation, event: &AgentEvent, workspace: &Workspace) {
        if !Self::linked(c, workspace) {
            return;
        }
        let activity = match event {
            AgentEvent::TurnStarted | AgentEvent::ToolResult { .. } => "Working",
            AgentEvent::ToolCall { name, .. } => match name.to_ascii_lowercase().as_str() {
                "bash" | "shell" | "exec_command" => "Running command",
                "edit" | "write" | "apply_patch" => "Editing",
                "read" => "Reading",
                "grep" | "glob" => "Searching",
                "agent" | "task" => "Delegating",
                _ => "Using tool",
            },
            AgentEvent::ThinkingDelta(_) => "Thinking",
            AgentEvent::TextDelta(_) => "Responding",
            AgentEvent::Retrying { .. } => "Retrying",
            _ => return,
        };
        if self.get(&c.session_id).activity != Some(activity) {
            let run = self.by_id.entry(c.session_id.clone()).or_default();
            run.activity = Some(activity);
            self.changed = true;
        }
    }

    fn linked(c: &Conversation, workspace: &Workspace) -> bool {
        workspace
            .worktrees()
            .info(&c.cwd)
            .is_some_and(|f| f.linked.is_some())
    }

    pub(crate) fn sync(&mut self, c: &Conversation, workspace: &Workspace) {
        let active = c.running && !c.stopping && !c.has_card();
        if self.get(&c.session_id).ticking() == active || (active && !Self::linked(c, workspace)) {
            return;
        }
        let run = self.by_id.entry(c.session_id.clone()).or_default();
        self.changed = true;
        if run.transition(active, crate::session::now_ms())
            && let Err(error) = self.save()
        {
            eprintln!("Could not save task times: {error}");
        }
    }

    fn save(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(self.path.parent().unwrap())?;
        let tmp = self
            .path
            .with_extension(format!("{}.tmp", std::process::id()));
        std::fs::write(&tmp, serde_json::to_vec(&self.by_id)?)?;
        std::fs::rename(tmp, &self.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simultaneous_runs_exclude_waits_and_idle_gaps() {
        let (mut a, mut b) = (Run::default(), Run::default());
        assert_eq!(a.elapsed(10), None);
        a.transition(true, 100);
        b.transition(true, 200);
        a.transition(true, 300);
        assert!(a.transition(false, 400));
        assert_eq!(a.elapsed(900), Some(300));
        assert_eq!(b.elapsed(900), Some(700));
        a.transition(true, 1000);
        a.transition(false, 1200);
        assert!(!a.transition(false, 1300));
        a.transition(true, 3000);
        assert_eq!(a.elapsed(3500), Some(1000));
    }

    #[test]
    fn reload_keeps_only_closed_intervals() {
        let dir = crate::app_state_dir();
        let mut runs = Runs::load(dir.clone());
        let run = runs.by_id.entry("task".into()).or_default();
        run.transition(true, 100);
        run.transition(false, 600);
        run.transition(true, 800);
        runs.save().unwrap();
        let restored = Runs::load(dir);
        assert_eq!(restored.get("task").elapsed(9000), Some(500));
        assert!(!restored.get("task").ticking());
        assert_eq!(restored.get("older").elapsed(9000), None);
    }
}
