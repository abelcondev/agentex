//! Which tasks need the user. Every task has one state, derived from what
//! the app already knows about it: its cards (permission, question, plan),
//! whether it runs, how its last turn ended, and its branch's pull request,
//! read through the user's own `gh` like the Issues tab.
//!
//! The sidebar shows the state on each row and lists the tasks that need
//! the user first; the bell gets a notice when a task the user isn't
//! looking at starts needing them. Both engines go through here: they send
//! the same events.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Deserialize;

use super::*;
use crate::icons::Lucide;
use crate::style::Palette;

/// How old a repository's pull requests may get before they are read again.
const PR_MAX_AGE: Duration = Duration::from_secs(180);
/// After a turn ends in a task, its repository's pull requests are read
/// again if they are older than this: the agent may have pushed or opened one.
const PR_AFTER_TURN: Duration = Duration::from_secs(20);
/// How often the app looks for stale pull requests.
pub(crate) const PR_TICK: Duration = Duration::from_secs(60);
/// Pull requests read per repository, newest first.
const PR_LIMIT: &str = "60";

/// A task's state. The order is urgency: a collapsed project shows its most
/// urgent, and the tasks needing the user are listed in this order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Status {
    /// A permission or question card waits, or the last turn ended asking
    /// the user something.
    Question,
    /// A plan waits for approval.
    Plan,
    /// The last turn failed (an error, or the checks still failing after
    /// their last round), or the branch's pull request has failing checks.
    Blocked,
    /// The branch's pull request is open with every check green.
    PrReady,
    Working,
    /// The last turn ended, and the user hasn't seen it.
    Done,
    /// The branch's pull request was merged.
    Merged,
}

impl Status {
    /// The short label, for tooltips and the hover card.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Status::Question => "Has a question",
            Status::Plan => "Plan to approve",
            Status::Blocked => "Blocked",
            Status::PrReady => "PR ready to merge",
            Status::Working => "Working",
            Status::Done => "Finished",
            Status::Merged => "Merged",
        }
    }

    /// Whether the task waits on the user.
    pub(crate) fn needs_user(self) -> bool {
        matches!(
            self,
            Status::Question | Status::Plan | Status::Blocked | Status::PrReady
        )
    }

    /// The sound a notice for it plays.
    pub(crate) fn cue(self) -> notify::Cue {
        match self {
            Status::Done | Status::Merged | Status::Working => notify::Cue::Done,
            Status::Blocked => notify::Cue::Failed,
            _ => notify::Cue::Attention,
        }
    }

    /// Its icon and color. Working and Done have marks of their own in the
    /// sidebar (a spinner, a dot); these are for the bell.
    pub(crate) fn icon(self, p: &Palette) -> (Lucide, Hsla) {
        match self {
            Status::Question => (Lucide::MessageCircleQuestionMark, p.warning),
            Status::Plan => (Lucide::ClipboardList, p.warning),
            Status::Blocked => (Lucide::CircleAlert, p.danger),
            Status::PrReady => (Lucide::GitPullRequest, p.success),
            Status::Working => (Lucide::CircleDashed, p.warning),
            Status::Done => (Lucide::CircleCheck, p.info),
            Status::Merged => (Lucide::GitMerge, rgb(issues::DONE).into()),
        }
    }
}

/// A card waiting in a live conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Card {
    Permission,
    Question,
    Plan,
}

/// How a task's last turn ended, kept until its next turn starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TurnEnd {
    Done,
    Failed,
    /// Its last words ask the user something.
    Question,
}

/// What the state is derived from.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Signals {
    pub(crate) running: bool,
    pub(crate) card: Option<Card>,
    pub(crate) turn_end: Option<TurnEnd>,
    /// A finished turn the user hasn't seen.
    pub(crate) unread: bool,
    pub(crate) pr: Option<PrState>,
}

/// The task's state; `None` is idle.
pub(crate) fn derive(s: Signals) -> Option<Status> {
    match s.card {
        Some(Card::Permission | Card::Question) => return Some(Status::Question),
        Some(Card::Plan) => return Some(Status::Plan),
        None => {}
    }
    if s.running {
        return Some(Status::Working);
    }
    match s.turn_end {
        Some(TurnEnd::Failed) => return Some(Status::Blocked),
        Some(TurnEnd::Question) => return Some(Status::Question),
        _ => {}
    }
    match s.pr {
        Some(PrState::Failing) => return Some(Status::Blocked),
        Some(PrState::Ready) => return Some(Status::PrReady),
        Some(PrState::Merged) => return Some(Status::Merged),
        _ => {}
    }
    s.unread.then_some(Status::Done)
}

/// Whether a reply ends by asking the user something: its last line ends
/// with a question mark, past closing markdown and brackets.
pub(crate) fn asks_user(text: &str) -> bool {
    let Some(last) = text.lines().rev().find(|l| !l.trim().is_empty()) else {
        return false;
    };
    let last = last.trim_end_matches(|c: char| c.is_whitespace() || "*_`)]\"'»".contains(c));
    last.ends_with('?') || last.ends_with('？')
}

/// Whether the last turn in `items` ended with a reply that asks the user
/// something: its last text comes after its last tool call.
pub(crate) fn turn_asks(items: &[Item]) -> bool {
    for item in items.iter().rev() {
        match item {
            Item::Assistant { text, .. } => return asks_user(text),
            Item::User { .. } | Item::Tool { .. } => return false,
            _ => {}
        }
    }
    false
}

// ---- pull requests ---------------------------------------------------------

/// A pull request's state, as far as the user is concerned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PrState {
    /// Open, not a draft, no conflicts, every check that ran is green.
    Ready,
    /// Open, with a failing check.
    Failing,
    /// Open, waiting: checks running or missing, a draft, or conflicts.
    Open,
    Merged,
    Closed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Pr {
    pub(crate) number: u64,
    pub(crate) state: PrState,
    /// Why an open one isn't ready, for the hover card.
    pub(crate) waiting: Option<&'static str>,
}

impl Pr {
    /// One line for the hover card and the bell.
    pub(crate) fn describe(&self) -> String {
        let n = self.number;
        match self.state {
            PrState::Ready => format!("PR #{n} ready to merge"),
            PrState::Failing => format!("PR #{n}: checks fail"),
            PrState::Open => match self.waiting {
                Some(why) => format!("PR #{n} open, {why}"),
                None => format!("PR #{n} open"),
            },
            PrState::Merged => format!("PR #{n} merged"),
            PrState::Closed => format!("PR #{n} closed"),
        }
    }

    /// Whether it can still change.
    fn settled(&self) -> bool {
        matches!(self.state, PrState::Merged | PrState::Closed)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPr {
    number: u64,
    state: String,
    head_ref_name: String,
    #[serde(default)]
    is_draft: bool,
    #[serde(default)]
    mergeable: String,
    #[serde(default)]
    status_check_rollup: Vec<RawCheck>,
}

/// A check run or a commit status, as `gh` returns them in one list.
#[derive(Deserialize)]
struct RawCheck {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    conclusion: Option<String>,
    /// For commit statuses.
    #[serde(default)]
    state: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Check {
    Pass,
    Skipped,
    Pending,
    Fail,
}

impl RawCheck {
    fn check(&self) -> Check {
        if let Some(state) = &self.state {
            return match state.as_str() {
                "SUCCESS" => Check::Pass,
                "PENDING" | "EXPECTED" => Check::Pending,
                _ => Check::Fail,
            };
        }
        if self.status.as_deref().is_some_and(|s| s != "COMPLETED") {
            return Check::Pending;
        }
        match self.conclusion.as_deref().unwrap_or("") {
            "SUCCESS" | "NEUTRAL" => Check::Pass,
            "SKIPPED" => Check::Skipped,
            "" => Check::Pending,
            _ => Check::Fail,
        }
    }
}

/// Reads `gh pr list --json` output: each branch's newest pull request.
pub(crate) fn parse_prs(json: &[u8]) -> Result<HashMap<String, Pr>, String> {
    let raw: Vec<RawPr> =
        serde_json::from_slice(json).map_err(|e| format!("gh's answer is unreadable: {e}"))?;
    let mut out = HashMap::new();
    for r in raw {
        if out.contains_key(&r.head_ref_name) {
            continue;
        }
        let checks: Vec<Check> = r.status_check_rollup.iter().map(RawCheck::check).collect();
        let worst = checks
            .iter()
            .copied()
            .filter(|c| *c != Check::Skipped)
            .max();
        let (state, waiting) = match r.state.as_str() {
            "MERGED" => (PrState::Merged, None),
            "CLOSED" => (PrState::Closed, None),
            _ if worst == Some(Check::Fail) => (PrState::Failing, None),
            _ if r.is_draft => (PrState::Open, Some("a draft")),
            _ if r.mergeable == "CONFLICTING" => (PrState::Open, Some("with conflicts")),
            _ if worst == Some(Check::Pending) => (PrState::Open, Some("checks running")),
            _ if worst == Some(Check::Pass) => (PrState::Ready, None),
            _ => (PrState::Open, Some("no checks yet")),
        };
        out.insert(
            r.head_ref_name,
            Pr {
                number: r.number,
                state,
                waiting,
            },
        );
    }
    Ok(out)
}

fn fetch_prs(dir: &Path) -> Result<HashMap<String, Pr>, String> {
    let args: Vec<String> = [
        "pr",
        "list",
        "--state",
        "all",
        "--limit",
        PR_LIMIT,
        "--json",
        "number,state,headRefName,isDraft,mergeable,statusCheckRollup",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    parse_prs(&issues::gh(dir, &args)?)
}

/// The pull requests of each repository with task branches, read now and
/// then. A failed read keeps what was known and waits like a good one.
#[derive(Default)]
pub(crate) struct PrCache {
    repos: HashMap<PathBuf, Repo>,
}

#[derive(Default)]
struct Repo {
    read_at: Option<Instant>,
    loading: bool,
    prs: HashMap<String, Pr>,
}

impl PrCache {
    pub(crate) fn get(&self, repo: &Path, branch: &str) -> Option<&Pr> {
        self.repos.get(repo)?.prs.get(branch)
    }

    /// Whether `repo` should be read now, given the oldest read wanted.
    fn due(&self, repo: &Path, max_age: Duration, now: Instant) -> bool {
        self.repos.get(repo).is_none_or(|r| {
            !r.loading && r.read_at.is_none_or(|at| now.duration_since(at) >= max_age)
        })
    }

    fn start(&mut self, repo: &Path) {
        self.repos.entry(repo.to_path_buf()).or_default().loading = true;
    }

    /// Stores a read; returns whether it was the repository's first.
    fn finish(
        &mut self,
        repo: &Path,
        read: Result<HashMap<String, Pr>, String>,
        now: Instant,
    ) -> bool {
        let r = self.repos.entry(repo.to_path_buf()).or_default();
        let first = r.read_at.is_none();
        r.loading = false;
        r.read_at = Some(now);
        if let Ok(prs) = read {
            r.prs = prs;
        }
        first
    }
}

/// A task's branch: the repository it belongs to, where to run `gh`, and
/// the branch name. Only tasks in a linked worktree have one.
struct TaskBranch {
    repo: PathBuf,
    dir: PathBuf,
    branch: String,
}

impl AgentexApp {
    fn task_branch(&self, cwd: &Path) -> Option<TaskBranch> {
        let info = self.worktrees.info(cwd)?;
        let linked = info.linked.as_ref()?;
        (!linked.branch.is_empty()).then(|| TaskBranch {
            repo: info.project_key.clone(),
            dir: info.project_cwd.clone(),
            branch: linked.branch.clone(),
        })
    }

    /// The pull request of the task's branch, if one was read.
    pub(crate) fn pr_for(&self, cwd: &Path) -> Option<&Pr> {
        let t = self.task_branch(cwd)?;
        self.prs.get(&t.repo, &t.branch)
    }

    fn cwd_of(&self, id: &str) -> Option<&Path> {
        if id == self.session_id {
            return Some(&self.cwd);
        }
        self.sessions
            .iter()
            .find(|m| m.id == id)
            .map(|m| m.cwd.as_path())
            .or_else(|| self.parked(id).map(|c| c.cwd.as_path()))
    }

    /// The card a live conversation waits on, and whether it runs.
    fn live(&self, id: &str) -> (bool, Option<Card>) {
        let card = |pending: bool, questions: bool, plan: bool| {
            if pending {
                Some(Card::Permission)
            } else if questions {
                Some(Card::Question)
            } else {
                plan.then_some(Card::Plan)
            }
        };
        if id == self.session_id {
            return (
                self.running,
                card(
                    !self.pending.is_empty(),
                    self.questions.is_some(),
                    self.plan.is_some(),
                ),
            );
        }
        match self.parked(id) {
            Some(c) => (
                c.running,
                card(
                    !c.pending.is_empty(),
                    c.questions.is_some(),
                    c.plan.is_some(),
                ),
            ),
            None => (false, None),
        }
    }

    /// A task's state: see [`derive`].
    pub(crate) fn status(&self, id: &str) -> Option<Status> {
        let (running, card) = self.live(id);
        derive(Signals {
            running,
            card,
            turn_end: self.turn_ends.get(id).copied(),
            unread: self.inbox.unread(id) == Some(Status::Done),
            pr: self
                .cwd_of(id)
                .and_then(|c| self.pr_for(c))
                .map(|p| p.state),
        })
    }

    /// What the task waits on, in a few words, for the hover card and the
    /// bell.
    pub(crate) fn status_detail(&self, id: &str, status: Status) -> String {
        let pr = || self.cwd_of(id).and_then(|c| self.pr_for(c));
        match status {
            Status::Question | Status::Plan => self
                .waiting_on(id)
                .unwrap_or_else(|| "Asks you a question".into()),
            Status::Blocked => match self.turn_ends.get(id) {
                Some(TurnEnd::Failed) => "Blocked: the last turn failed".into(),
                _ => pr().map_or_else(|| "Blocked".into(), Pr::describe),
            },
            Status::PrReady | Status::Merged => {
                pr().map_or_else(|| status.label().into(), Pr::describe)
            }
            Status::Working | Status::Done => status.label().into(),
        }
    }

    /// What a live conversation's card asks, if one waits.
    pub(crate) fn waiting_on(&self, id: &str) -> Option<String> {
        let (pending, questions, plan) = if id == self.session_id {
            (&self.pending, self.questions.is_some(), self.plan.is_some())
        } else {
            let c = self.parked(id)?;
            (&c.pending, c.questions.is_some(), c.plan.is_some())
        };
        if let Some(p) = pending.front() {
            let tool = if p.tool.is_empty() { "a tool" } else { &p.tool };
            return Some(format!("Permission to use {tool}"));
        }
        if questions {
            return Some("Asks you a question".into());
        }
        plan.then(|| "Plan ready for your approval".into())
    }

    /// Every task the app knows, saved or live, once.
    fn task_ids(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        std::iter::once(self.session_id.as_str())
            .chain(self.parked.iter().map(|c| c.session_id.as_str()))
            .chain(self.sessions.iter().map(|m| m.id.as_str()))
            .filter(|id| seen.insert(*id))
            .map(String::from)
            .collect()
    }

    /// The tasks that need the user, most urgent first, then newest.
    pub(crate) fn needing_user(&self) -> Vec<(String, Status)> {
        let mut out: Vec<(String, Status)> = self
            .task_ids()
            .into_iter()
            .filter(|id| !self.deleting.contains(id))
            .filter_map(|id| {
                let s = self.status(&id).filter(|s| s.needs_user())?;
                Some((id, s))
            })
            .collect();
        let updated = |id: &str| {
            self.sessions
                .iter()
                .find(|m| m.id == id)
                .map_or(u64::MAX, |m| m.updated_at)
        };
        out.sort_by_key(|(id, s)| (*s, std::cmp::Reverse(updated(id))));
        out
    }

    /// Notes the task's state; when it starts needing the user and they
    /// don't see it, the bell gets a notice and a sound plays. `quiet`
    /// only notes it, for states found rather than reached (the first read
    /// of a repository's pull requests).
    pub(crate) fn note_status(&mut self, id: &str, open: bool, quiet: bool) {
        let now = self.status(id);
        let before = self.attention.insert(id.to_string(), now).flatten();
        if now == before || quiet {
            return;
        }
        if let Some(s) = now.filter(|s| s.needs_user())
            && !self.seen(open)
        {
            self.inbox.push(id, s, session::now_ms());
            self.sounds.play(&self.config.sounds, s.cue());
        }
    }

    /// A turn ended or started in the open (or swapped-in) conversation.
    pub(crate) fn note_turn(&mut self, started: bool) {
        if started {
            self.turn_ends.remove(&self.session_id);
            return;
        }
        let end = if self.turn_failed {
            TurnEnd::Failed
        } else if turn_asks(&self.items) {
            TurnEnd::Question
        } else {
            TurnEnd::Done
        };
        self.turn_ends.insert(self.session_id.clone(), end);
    }

    /// Drops what the attention state remembers of a deleted task.
    pub(crate) fn forget_attention(&mut self, id: &str) {
        self.turn_ends.remove(id);
        self.attention.remove(id);
    }

    /// Reads the pull requests of repositories with task branches that may
    /// still change: those older than [`PR_MAX_AGE`], or, for `after_turn`
    /// (a task's folder), its repository if older than [`PR_AFTER_TURN`].
    pub(crate) fn refresh_prs(&mut self, after_turn: Option<&Path>, cx: &mut Context<Self>) {
        let now = Instant::now();
        let urgent = after_turn
            .and_then(|cwd| self.task_branch(cwd))
            .map(|t| t.repo);
        let mut repos: HashMap<PathBuf, PathBuf> = HashMap::new();
        let cwds = self
            .sessions
            .iter()
            .map(|m| m.cwd.clone())
            .chain([self.cwd.clone()]);
        for cwd in cwds {
            let Some(t) = self.task_branch(&cwd) else {
                continue;
            };
            if self.prs.get(&t.repo, &t.branch).is_some_and(Pr::settled) {
                continue;
            }
            repos.entry(t.repo).or_insert(t.dir);
        }
        for (repo, dir) in repos {
            let max_age = if urgent.as_ref() == Some(&repo) {
                PR_AFTER_TURN
            } else {
                PR_MAX_AGE
            };
            if !dir.is_dir() || !self.prs.due(&repo, max_age, now) {
                continue;
            }
            self.prs.start(&repo);
            let task = cx
                .background_executor()
                .spawn(async move { fetch_prs(&dir) });
            cx.spawn(async move |this, cx| {
                let read = task.await;
                let _ = this.update(cx, |this, cx| {
                    let first = this.prs.finish(&repo, read, Instant::now());
                    for id in this.task_ids() {
                        let open = id == this.session_id;
                        this.note_status(&id, open, first);
                    }
                    cx.notify();
                });
            })
            .detach();
        }
    }

    /// Reads stale pull requests every [`PR_TICK`], for as long as the app runs.
    pub(crate) fn watch_prs(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                if this
                    .update(cx, |this, cx| this.refresh_prs(None, cx))
                    .is_err()
                {
                    break;
                }
                cx.background_executor().timer(PR_TICK).await;
            }
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::{Duration, Instant};

    use super::{
        Card, PR_AFTER_TURN, PR_MAX_AGE, PrCache, PrState, Signals, Status, TurnEnd, asks_user,
        derive, parse_prs,
    };

    fn pr(state: PrState) -> Option<PrState> {
        Some(state)
    }

    #[test]
    fn cards_come_first_then_work() {
        let s = |card| Signals {
            running: true,
            card,
            turn_end: Some(TurnEnd::Failed),
            unread: true,
            pr: pr(PrState::Ready),
        };
        assert_eq!(derive(s(Some(Card::Permission))), Some(Status::Question));
        assert_eq!(derive(s(Some(Card::Question))), Some(Status::Question));
        assert_eq!(derive(s(Some(Card::Plan))), Some(Status::Plan));
        assert_eq!(derive(s(None)), Some(Status::Working));
    }

    #[test]
    fn an_idle_task_reads_its_last_turn_then_its_pr() {
        let s = |turn_end, pr, unread| Signals {
            running: false,
            card: None,
            turn_end,
            unread,
            pr,
        };
        let failed = Some(TurnEnd::Failed);
        let asked = Some(TurnEnd::Question);
        let done = Some(TurnEnd::Done);
        assert_eq!(
            derive(s(failed, pr(PrState::Ready), false)),
            Some(Status::Blocked)
        );
        assert_eq!(
            derive(s(asked, pr(PrState::Ready), false)),
            Some(Status::Question)
        );
        assert_eq!(
            derive(s(done, pr(PrState::Ready), true)),
            Some(Status::PrReady)
        );
        assert_eq!(
            derive(s(done, pr(PrState::Failing), false)),
            Some(Status::Blocked)
        );
        assert_eq!(
            derive(s(None, pr(PrState::Merged), true)),
            Some(Status::Merged)
        );
        assert_eq!(derive(s(done, pr(PrState::Open), true)), Some(Status::Done));
        assert_eq!(derive(s(done, pr(PrState::Closed), false)), None);
        assert_eq!(derive(s(None, None, false)), None);
    }

    #[test]
    fn needing_the_user_is_the_four_waiting_states() {
        let needs: Vec<Status> = [
            Status::Question,
            Status::Plan,
            Status::Blocked,
            Status::PrReady,
            Status::Working,
            Status::Done,
            Status::Merged,
        ]
        .into_iter()
        .filter(|s| s.needs_user())
        .collect();
        assert_eq!(
            needs,
            [
                Status::Question,
                Status::Plan,
                Status::Blocked,
                Status::PrReady
            ]
        );
        assert!(Status::Question < Status::PrReady && Status::PrReady < Status::Working);
    }

    #[test]
    fn a_reply_asks_when_its_last_line_ends_in_a_question_mark() {
        assert!(asks_user("Done.\n\nShould I also update the docs?"));
        assert!(asks_user("Which one do you want: **A or B?**\n"));
        assert!(asks_user("¿Lo subo? (sí/no?)"));
        assert!(!asks_user("Is it fixed? Yes.\nAll tests pass."));
        assert!(!asks_user("Fixed the bug."));
        assert!(!asks_user("   \n"));
    }

    #[test]
    fn prs_read_their_checks() {
        let json = br#"[
          {"number":5,"state":"OPEN","headRefName":"ready","isDraft":false,"mergeable":"MERGEABLE",
           "statusCheckRollup":[
             {"__typename":"CheckRun","name":"core","status":"COMPLETED","conclusion":"SUCCESS"},
             {"__typename":"CheckRun","name":"app","status":"COMPLETED","conclusion":"SKIPPED"},
             {"__typename":"StatusContext","context":"app (local)","state":"SUCCESS"}]},
          {"number":4,"state":"OPEN","headRefName":"running","isDraft":false,"mergeable":"MERGEABLE",
           "statusCheckRollup":[
             {"__typename":"CheckRun","name":"core","status":"IN_PROGRESS","conclusion":""},
             {"__typename":"StatusContext","context":"app (local)","state":"SUCCESS"}]},
          {"number":3,"state":"OPEN","headRefName":"red","isDraft":false,"mergeable":"MERGEABLE",
           "statusCheckRollup":[
             {"__typename":"CheckRun","name":"core","status":"COMPLETED","conclusion":"FAILURE"},
             {"__typename":"CheckRun","name":"x","status":"IN_PROGRESS","conclusion":""}]},
          {"number":2,"state":"MERGED","headRefName":"done","statusCheckRollup":[]},
          {"number":1,"state":"OPEN","headRefName":"done","statusCheckRollup":[]},
          {"number":7,"state":"OPEN","headRefName":"draft","isDraft":true,
           "statusCheckRollup":[{"name":"core","status":"COMPLETED","conclusion":"SUCCESS"}]},
          {"number":8,"state":"OPEN","headRefName":"bare","statusCheckRollup":[]},
          {"number":9,"state":"OPEN","headRefName":"conflict","mergeable":"CONFLICTING",
           "statusCheckRollup":[{"name":"core","status":"COMPLETED","conclusion":"SUCCESS"}]}
        ]"#;
        let prs = parse_prs(json).unwrap();
        let state = |b: &str| prs[b].state;
        assert_eq!(state("ready"), PrState::Ready);
        assert_eq!(state("running"), PrState::Open);
        assert_eq!(state("red"), PrState::Failing);
        // The newest pull request of a branch wins.
        assert_eq!(prs["done"].number, 2);
        assert_eq!(state("done"), PrState::Merged);
        assert_eq!(state("draft"), PrState::Open);
        assert_eq!(state("bare"), PrState::Open);
        assert_eq!(state("conflict"), PrState::Open);
        assert_eq!(prs["running"].describe(), "PR #4 open, checks running");
        assert_eq!(prs["ready"].describe(), "PR #5 ready to merge");
        assert!(parse_prs(b"not json").is_err());
    }

    #[test]
    fn the_cache_reads_sparingly_and_keeps_old_prs_on_errors() {
        let repo = Path::new("/r");
        let t0 = Instant::now();
        let mut cache = PrCache::default();
        assert!(cache.due(repo, PR_MAX_AGE, t0));
        cache.start(repo);
        assert!(!cache.due(repo, Duration::ZERO, t0), "one read at a time");
        let prs = parse_prs(br#"[{"number":1,"state":"MERGED","headRefName":"b"}]"#).unwrap();
        assert!(cache.finish(repo, Ok(prs), t0));
        assert!(!cache.due(repo, PR_MAX_AGE, t0 + PR_AFTER_TURN));
        assert!(cache.due(repo, PR_AFTER_TURN, t0 + PR_AFTER_TURN));
        assert!(cache.due(repo, PR_MAX_AGE, t0 + PR_MAX_AGE));
        cache.start(repo);
        assert!(!cache.finish(repo, Err("offline".into()), t0 + PR_MAX_AGE));
        assert_eq!(cache.get(repo, "b").map(|p| p.state), Some(PrState::Merged));
        assert!(!cache.due(repo, PR_MAX_AGE, t0 + PR_MAX_AGE));
    }
}
