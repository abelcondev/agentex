//! How the tasks of one project are going: what needs the user comes first,
//! then what is being worked on, then results. The Worktrees card over
//! Project chat's composer ([`crate::worktrees_card`]) and its
//! project_status tool read the same [`ProjectActivity`], built on demand
//! from what the app already knows (the states of [`crate::attention`] and
//! its cache of pull requests): nothing is fetched, no conversation is read,
//! and other projects stay out of it.
//!
//! The open Project chat's is kept ([`ActivityCache`]) and built again only
//! when what it is built from changed ([`AgentexApp::activity_key`]), so a
//! streamed token costs a comparison. Nothing in it moves with the clock:
//! times are fixed.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::Path;
use std::sync::Arc;

use super::*;
use crate::attention::{Pr, PrState, Status, TurnEnd};
use crate::sidebar::{folder_name, issue_number, title_of};

/// Tasks the tool lists at most; the card lists them all.
const MAX_LISTED: usize = 30;
/// Characters of a title or an error the tool gives at most.
const MAX_TITLE: usize = 80;
const MAX_ERROR: usize = 160;

/// What a task asks of the user, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Group {
    NeedsYou,
    Working,
    Results,
}

impl Group {
    const ALL: [Group; 3] = [Group::NeedsYou, Group::Working, Group::Results];

    pub(crate) fn of(status: Option<Status>) -> Self {
        match status {
            Some(s) if s.needs_user() => Group::NeedsYou,
            Some(Status::Working) => Group::Working,
            _ => Group::Results,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Group::NeedsYou => "Needs you",
            Group::Working => "Working",
            Group::Results => "Results",
        }
    }
}

/// The pull request of a task's branch, as last read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ActivityPr {
    pub(crate) number: u64,
    pub(crate) url: String,
    pub(crate) state: PrState,
    /// Its state in a few words, with its number.
    pub(crate) text: String,
}

impl ActivityPr {
    /// `stale`: a turn ran on the branch since it was read.
    fn new(pr: &Pr, stale: bool) -> Self {
        let n = pr.number;
        Self {
            number: n,
            url: pr.url.clone(),
            state: pr.state,
            text: if stale {
                format!("PR #{n}: not read since the last turn")
            } else if pr.state == PrState::Ready {
                // Green checks are a fact; merging is a decision.
                format!("PR #{n}: checks green, merge still needs approval")
            } else {
                pr.describe()
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ActivityTask {
    pub(crate) session_id: String,
    pub(crate) title: String,
    pub(crate) status: Option<Status>,
    /// What it waits on or how it ended; `None` when `pr` says it.
    pub(crate) what: Option<String>,
    /// Its model, and effort if known.
    pub(crate) model: Option<String>,
    pub(crate) branch: Option<String>,
    pub(crate) issue: Option<u64>,
    pub(crate) pr: Option<ActivityPr>,
    /// The last follow-up the local chat sent it, for the tool only: its id
    /// and where it is.
    pub(crate) follow_up: Option<String>,
}

impl ActivityTask {
    /// The line under its title.
    pub(crate) fn line(&self) -> &str {
        match (&self.what, &self.pr) {
            (Some(what), _) => what,
            (None, Some(pr)) => &pr.text,
            (None, None) => "Stopped",
        }
    }
}

/// How the tasks of one project are going.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ProjectActivity {
    /// The project's folder name.
    pub(crate) project: String,
    /// By [`Group`], then urgency, then newest first.
    pub(crate) tasks: Vec<ActivityTask>,
    /// When GitHub was last read well, in milliseconds since the epoch.
    pub(crate) read_at: Option<u64>,
    /// Why the last read failed, if it did.
    pub(crate) read_error: Option<String>,
}

/// `text` on one line, `max` characters at most.
pub(crate) fn short(text: &str, max: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= max {
        return line;
    }
    let cut: String = line.chars().take(max.saturating_sub(1)).collect();
    format!("{}…", cut.trim_end())
}

/// A fixed local time, "Dec 26, 14:32": it never needs redrawing.
fn fixed_time(ms: u64) -> String {
    use chrono::TimeZone as _;
    chrono::Local
        .timestamp_millis_opt(ms as i64)
        .single()
        .map(|t| t.format("%b %-d, %H:%M").to_string())
        .unwrap_or_default()
}

impl ProjectActivity {
    pub(crate) fn group(&self, group: Group) -> impl Iterator<Item = &ActivityTask> {
        self.tasks
            .iter()
            .filter(move |t| Group::of(t.status) == group)
    }

    /// How fresh the pull requests are, without hiding a failed read.
    pub(crate) fn github(&self) -> String {
        let error = self
            .read_error
            .as_deref()
            .map(|e| short(e, MAX_ERROR).trim_end_matches('.').to_string());
        match (self.read_at.map(fixed_time), error) {
            (Some(at), None) => format!("GitHub read {at}"),
            (Some(at), Some(e)) => format!(
                "Couldn't read GitHub: {e}. Pull requests are from {at} and may be out of date."
            ),
            (None, Some(e)) => format!("Couldn't read GitHub: {e}. Pull requests are unknown."),
            (None, None) => "GitHub not read yet; pull requests are unknown.".into(),
        }
    }

    /// The project_status tool's answer.
    pub(crate) fn summary(&self) -> String {
        if self.tasks.is_empty() {
            return format!(
                "Project: {}\nNo tasks in worktrees, and nothing waits on the user.",
                self.project
            );
        }
        let mut out = format!("Project: {}\n{}\n", self.project, self.github());
        let mut left = MAX_LISTED;
        for group in Group::ALL {
            let count = self.group(group).count();
            if count == 0 {
                continue;
            }
            let label = match group {
                // The model reads this, not the user.
                Group::NeedsYou => "Needs the user",
                g => g.label(),
            };
            out.push_str(&format!("\n{label} ({count}):\n"));
            for t in self.group(group).take(left) {
                let mut facts = vec![t.line().to_string()];
                if let (Some(_), Some(pr)) = (&t.what, &t.pr) {
                    facts.push(pr.text.clone());
                }
                facts.extend(t.issue.map(|n| format!("issue #{n}")));
                facts.extend(t.branch.as_ref().map(|b| format!("branch {b}")));
                facts.extend(t.model.clone());
                facts.extend(t.follow_up.clone());
                facts.push(format!("task {}", t.session_id));
                out.push_str(&format!(
                    "- {}: {}\n",
                    short(&t.title, MAX_TITLE),
                    facts.join("; ")
                ));
            }
            left = left.saturating_sub(count);
        }
        let more = self.tasks.len().saturating_sub(MAX_LISTED);
        if more > 0 {
            out.push_str(&format!("\n{more} more in the app's Worktrees card.\n"));
        }
        out.truncate(out.trim_end().len());
        out
    }
}

/// The open Project chat's activity, as last read.
#[derive(Default)]
pub(crate) struct ActivityCache {
    data: Arc<ProjectActivity>,
    /// The [`AgentexApp::activity_key`] `data` was built at; `None` while
    /// another kind of chat is open, so coming back builds it again.
    key: Option<u64>,
    /// Keys computed and times `data` was built, for the tests.
    #[cfg(test)]
    pub(crate) checks: usize,
    #[cfg(test)]
    pub(crate) builds: usize,
}

impl AgentexApp {
    /// How the tasks of the project `cwd` is in are going: its worktrees'
    /// agents, and its local chat when it waits on the user.
    pub(crate) fn project_activity(&self, cwd: &Path) -> ProjectActivity {
        let (project, key) = self.chat_project_for(cwd);
        let mut tasks: Vec<(u64, ActivityTask)> = self.with_all_sections(false, |s| {
            let local = s
                .projects
                .iter()
                .filter(|p| p.key == key)
                .filter_map(|p| p.local)
                .filter(|m| {
                    self.status_at(&m.id, Some(&m.cwd))
                        .is_some_and(Status::needs_user)
                });
            s.worktrees
                .iter()
                .filter(|g| g.key == key)
                .flat_map(|g| &g.rows)
                .filter(|r| !r.placeholder)
                .map(|r| r.meta)
                .chain(local)
                .map(|m| (m.updated_at, self.activity_task(m)))
                .collect()
        });
        tasks.sort_by_key(|(at, t)| {
            let group = Group::of(t.status);
            let urgency = t.status.filter(|_| group == Group::NeedsYou);
            (group, urgency, std::cmp::Reverse(*at))
        });
        let (read_at, read_error) = self.notifications.prs().last_read(&key);
        ProjectActivity {
            project: folder_name(&project),
            tasks: tasks.into_iter().map(|(_, t)| t).collect(),
            read_at,
            read_error: read_error.map(String::from),
        }
    }

    fn activity_task(&self, meta: &SessionMeta) -> ActivityTask {
        let id = meta.id.as_str();
        let status = self.status_at(id, Some(&meta.cwd));
        let task = self.task_branch(&meta.cwd);
        let prs = self.notifications.prs();
        let known = task
            .as_ref()
            .and_then(|t| prs.last_known(&t.repo, &t.branch));
        let stale = task
            .as_ref()
            .is_some_and(|t| prs.is_stale(&t.repo, &t.branch));
        let what = match status {
            // The pull request's own line says it, when it is why.
            Some(s) => Some(self.status_detail(id, s))
                .filter(|d| stale || known.is_none_or(|pr| pr.describe() != *d)),
            None if self.notifications.turn_end(id) == Some(TurnEnd::Done) => {
                Some(Status::Done.label().into())
            }
            None => None,
        };
        let branch = task.as_ref().map(|t| t.branch.clone());
        let (model, effort) = self.session_model(id);
        ActivityTask {
            session_id: meta.id.clone(),
            title: title_of(meta),
            status,
            what,
            model: model.map(|m| match effort {
                Some(e) => format!("{m} · {e}"),
                None => m,
            }),
            issue: issue_number(&meta.title, branch.as_deref().unwrap_or("")),
            branch,
            pr: known.map(|pr| ActivityPr::new(pr, stale)),
            follow_up: self
                .follow_ups
                .last_to(id)
                .map(|r| format!("last follow-up {}: {}", r.id, r.state.label())),
        }
    }

    /// Changes whenever something [`Self::project_activity`] reads may have.
    /// Cheap, as it runs at every notification of the app in Project chat:
    /// revisions, and a few fields of each live conversation. What
    /// streams (text, tool calls, usage) isn't in it.
    fn activity_key(&self) -> u64 {
        let mut h = DefaultHasher::new();
        self.conv().cwd.hash(&mut h);
        self.workspace.revision().hash(&mut h);
        self.notifications.revision().hash(&mut h);
        self.main_sync.revision().hash(&mut h);
        self.follow_ups.revision().hash(&mut h);
        for c in self.conversations() {
            c.session_id.hash(&mut h);
            c.running.hash(&mut h);
            c.pending.front().map(|p| &p.tool).hash(&mut h);
            (c.questions.is_some(), c.plan.is_some()).hash(&mut h);
            let p = &c.provider;
            (&p.name, &p.model, &p.effort).hash(&mut h);
        }
        h.finish()
    }

    /// Reads the open Project chat's activity again if what it is built from
    /// changed; whether it did. In any other chat it costs a comparison.
    pub(crate) fn sync_project_activity(&mut self) -> bool {
        if self.settings.is_some() || !self.in_project_chat() {
            return self.activity_cache.key.take().is_some();
        }
        let key = self.activity_key();
        #[cfg(test)]
        {
            self.activity_cache.checks += 1;
        }
        if self.activity_cache.key == Some(key) {
            return false;
        }
        let data = self.project_activity(&self.conv().cwd);
        let cache = &mut self.activity_cache;
        cache.key = Some(key);
        #[cfg(test)]
        {
            cache.builds += 1;
        }
        if *cache.data != data {
            cache.data = Arc::new(data);
        }
        true
    }

    /// The open Project chat's activity, as last read.
    pub(crate) fn current_activity(&self) -> Option<&ProjectActivity> {
        let cache = &self.activity_cache;
        cache.key.map(|_| cache.data.as_ref())
    }

    /// The activity of the project `cwd` is in, for project_status: what
    /// the open chat's cards show if it is that one and nothing changed
    /// since, else read now.
    pub(crate) fn activity_for(&self, cwd: &Path) -> Arc<ProjectActivity> {
        let cache = &self.activity_cache;
        if self.conv().cwd == cwd && cache.key == Some(self.activity_key()) {
            return cache.data.clone();
        }
        Arc::new(self.project_activity(cwd))
    }

    /// Opens a task picked in the Worktrees card or in the side pane.
    pub(crate) fn open_from_side(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.open_from_list(id, cx);
        self.notifications.mark_open_read(id, false);
        // A drawer over the whole panel would hide the task it opened;
        // beside it, the keys go to that task's composer.
        if self.drawer_fit(window) == Some(side::DrawerFit::Over) {
            self.close_side(window, cx);
        } else {
            self.focus_home(window, cx);
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    // Not `*`: it would bring GPUI's own `test` attribute.
    use super::{ActivityPr, ActivityTask, MAX_LISTED, PrState, ProjectActivity, Status};

    fn task(n: usize, status: Option<Status>) -> ActivityTask {
        ActivityTask {
            session_id: format!("s{n}"),
            title: format!("Task {n}"),
            status,
            what: status.map(|s| s.label().to_string()),
            model: Some("Opus 5.6 · high".into()),
            branch: Some(format!("task-{n}")),
            issue: Some(n as u64),
            pr: None,
            follow_up: None,
        }
    }

    #[test]
    fn the_summary_is_grouped_and_says_what_is_known() {
        let mut waiting = task(1, Some(Status::Question));
        waiting.title = "Fix\nlogin".into();
        waiting.follow_up = Some("last follow-up fu-1: Queued".into());
        let mut merged = task(3, Some(Status::Merged));
        merged.what = None;
        merged.pr = Some(ActivityPr {
            number: 9,
            url: String::new(),
            state: PrState::Merged,
            text: "PR #9 merged".into(),
        });
        let a = ProjectActivity {
            project: "demo".into(),
            tasks: vec![waiting, task(2, Some(Status::Working)), merged],
            read_at: None,
            read_error: Some("gh isn't signed in.".into()),
        };
        assert_eq!(
            a.summary(),
            "Project: demo\n\
             Couldn't read GitHub: gh isn't signed in. Pull requests are unknown.\n\n\
             Needs the user (1):\n\
             - Fix login: Has a question; issue #1; branch task-1; Opus 5.6 · high; last follow-up fu-1: Queued; task s1\n\n\
             Working (1):\n\
             - Task 2: Working; issue #2; branch task-2; Opus 5.6 · high; task s2\n\n\
             Results (1):\n\
             - Task 3: PR #9 merged; issue #3; branch task-3; Opus 5.6 · high; task s3"
        );
    }

    #[test]
    fn a_long_summary_keeps_the_most_urgent() {
        let mut tasks = vec![task(0, Some(Status::Blocked))];
        tasks.extend((1..=40).map(|n| task(n, None)));
        tasks[0].title = "x".repeat(500);
        let text = ProjectActivity {
            tasks,
            ..Default::default()
        }
        .summary();
        assert_eq!(text.matches("\n- ").count(), MAX_LISTED);
        assert!(text.contains("Needs the user (1)") && text.contains("Results (40)"));
        assert!(text.ends_with("11 more in the app's Worktrees card."));
        assert!(text.len() < 4000, "{}", text.len());
    }
}
