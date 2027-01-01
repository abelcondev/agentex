//! Which tasks need the user. Every task has one state, derived from what
//! the app already knows about it: its cards (permission, question),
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

use agentex_core::keep_current::Trouble;
use serde::Deserialize;

use super::*;
use crate::icons::Lucide;
use crate::style::Palette;

/// How old a repository's pull requests may get before they are read again.
const PR_MAX_AGE: Duration = Duration::from_secs(180);
/// The same when every task branch there has a merged or closed pull
/// request: slower, only to notice a new one opened from the same branch.
/// A turn in a task makes its repository due at once anyway.
const PR_SETTLED_AGE: Duration = Duration::from_secs(900);
/// Longest a finished turn's notice waits for its pull request's re-read.
pub(crate) const HOLD_MAX: Duration = Duration::from_secs(60);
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
            Status::Blocked => "Blocked",
            Status::PrReady => "PR ready to merge",
            Status::Working => "Working",
            Status::Done => "Finished",
            Status::Merged => "Merged",
        }
    }

    /// Whether the task waits on the user.
    pub(crate) fn needs_user(self) -> bool {
        matches!(self, Status::Question | Status::Blocked | Status::PrReady)
    }

    /// The sound a notice for it plays.
    pub(crate) fn cue(self) -> notify::Cue {
        match self {
            Status::Done | Status::Merged | Status::Working => notify::Cue::Done,
            Status::Blocked => notify::Cue::Failed,
            _ => notify::Cue::Attention,
        }
    }

    /// Its icon and color. Ember is for what waits on the user; Working,
    /// Question and Done have marks of their own in the sidebar (a
    /// loader, an ember dot); these icons are for the bell.
    pub(crate) fn icon(self, p: &Palette) -> (Lucide, Hsla) {
        match self {
            Status::Question => (Lucide::MessageCircleQuestionMark, p.ember),
            Status::Blocked => (Lucide::X, p.danger),
            Status::PrReady => (Lucide::GitPullRequest, p.success),
            Status::Working => (Lucide::LoaderCircle, p.muted),
            Status::Done => (Lucide::CircleCheck, p.muted),
            Status::Merged => (Lucide::GitMerge, p.merged),
        }
    }
}

/// A card waiting in a live conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Card {
    Permission,
    Question,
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
    /// The latest unseen notice, independent of any pending decision.
    pub(crate) unread: Option<Status>,
    pub(crate) pr: Option<PrState>,
    /// The task's branch conflicts with main, or a merge from main couldn't
    /// be undone there (see [`crate::keep_current`]).
    pub(crate) main_conflict: bool,
}

/// The task's state; `None` is idle.
pub(crate) fn derive(s: Signals) -> Option<Status> {
    if matches!(s.card, Some(Card::Permission | Card::Question)) {
        return Some(Status::Question);
    }
    if s.running {
        return Some(Status::Working);
    }
    match s.turn_end {
        Some(TurnEnd::Failed) => return Some(Status::Blocked),
        Some(TurnEnd::Question) => return Some(Status::Question),
        _ => {}
    }
    if s.main_conflict {
        return Some(Status::Blocked);
    }
    match s.pr {
        Some(PrState::Failing) => return Some(Status::Blocked),
        Some(PrState::Ready) => return Some(Status::PrReady),
        Some(PrState::Merged) => return Some(Status::Merged),
        _ => {}
    }
    s.unread.filter(|s| *s == Status::Done)
}

/// Once seen, a decision yields its sidebar slot to the underlying branch
/// state; the Worktrees card goes on listing it as waiting for an answer. A turn paused on a card isn't working.
pub(crate) fn sidebar_mark(mut s: Signals) -> Option<Status> {
    if s.unread.is_none() {
        if s.card.take().is_some() {
            s.running = false;
        }
        if s.turn_end == Some(TurnEnd::Question) {
            s.turn_end = None;
        }
    }
    derive(s)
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
    /// Its page on GitHub; empty when `gh` didn't say.
    pub(crate) url: String,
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
    pub(crate) fn settled(&self) -> bool {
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
    url: String,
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
                url: r.url,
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
        "number,state,headRefName,isDraft,mergeable,statusCheckRollup,url",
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
    /// Reads started, for the tests.
    #[cfg(test)]
    reads: usize,
}

#[derive(Default)]
struct Repo {
    /// When the last read that finished started, good or not.
    read_at: Option<Instant>,
    /// Whether a read is under way.
    loading: bool,
    /// Whether a read ever succeeded.
    read_ok: bool,
    /// When the last good read started, in milliseconds since the epoch.
    ok_at: Option<u64>,
    /// Why the last read failed, if it did.
    error: Option<String>,
    prs: HashMap<String, Pr>,
    /// Branches a turn ran on, and when it last ended: their
    /// pull request is unknown until a good read that started later lands.
    stale: HashMap<String, Instant>,
}

impl PrCache {
    /// The branch's pull request, unless a turn ran there since it was read.
    pub(crate) fn get(&self, repo: &Path, branch: &str) -> Option<&Pr> {
        let r = self.repos.get(repo)?;
        if r.stale.contains_key(branch) {
            return None;
        }
        r.prs.get(branch)
    }

    /// Whether a pull request of the branch was read, even if a turn ran
    /// there since.
    pub(crate) fn had_pr(&self, repo: &Path, branch: &str) -> bool {
        self.last_known(repo, branch).is_some()
    }

    /// The branch's pull request as last read, even if a turn ran there
    /// since ([`Self::is_stale`]).
    pub(crate) fn last_known(&self, repo: &Path, branch: &str) -> Option<&Pr> {
        self.repos.get(repo)?.prs.get(branch)
    }

    /// When `repo` was last read well, in milliseconds since the epoch, and
    /// why its last read failed, if it did.
    pub(crate) fn last_read(&self, repo: &Path) -> (Option<u64>, Option<&str>) {
        self.repos
            .get(repo)
            .map_or((None, None), |r| (r.ok_at, r.error.as_deref()))
    }

    /// Notes how a read that started at `at` (milliseconds since the epoch)
    /// ended, for [`Self::last_read`].
    pub(crate) fn note_read(&mut self, repo: &Path, error: Option<&String>, at: u64) {
        let r = self.repos.entry(repo.to_path_buf()).or_default();
        r.error = error.cloned();
        if error.is_none() {
            r.ok_at = Some(at);
        }
    }

    /// Whether a turn ran on the branch since its pull request was read.
    pub(crate) fn is_stale(&self, repo: &Path, branch: &str) -> bool {
        self.repos
            .get(repo)
            .is_some_and(|r| r.stale.contains_key(branch))
    }

    /// Whether the branch's pull request was read and won't change.
    pub(crate) fn settled(&self, repo: &Path, branch: &str) -> bool {
        self.get(repo, branch).is_some_and(Pr::settled)
    }

    /// A turn ended on `branch` at `at`: the agent may have pushed or opened
    /// a pull request.
    pub(crate) fn mark_stale(&mut self, repo: &Path, branch: &str, at: Instant) {
        let r = self.repos.entry(repo.to_path_buf()).or_default();
        r.stale.insert(branch.to_string(), at);
    }

    /// Whether `repo` should be read now: never read, a turn ran there since
    /// the last read started, or that read is older than `max_age`.
    pub(crate) fn due(&self, repo: &Path, max_age: Duration, now: Instant) -> bool {
        let Some(r) = self.repos.get(repo) else {
            return true;
        };
        if r.loading {
            return false;
        }
        let Some(at) = r.read_at else {
            return true;
        };
        r.stale.values().any(|t| *t > at) || now.duration_since(at) >= max_age
    }

    #[cfg(test)]
    pub(crate) fn reads(&self) -> usize {
        self.reads
    }

    pub(crate) fn start(&mut self, repo: &Path) {
        #[cfg(test)]
        {
            self.reads += 1;
        }
        self.repos.entry(repo.to_path_buf()).or_default().loading = true;
    }

    /// Stores a read that started at `started`. Returns whether what it
    /// found should only be noted, not notified: it failed, or it is the
    /// repository's first good read.
    pub(crate) fn finish(
        &mut self,
        repo: &Path,
        read: Result<HashMap<String, Pr>, String>,
        started: Instant,
    ) -> bool {
        let r = self.repos.entry(repo.to_path_buf()).or_default();
        r.loading = false;
        r.read_at = Some(started);
        let Ok(prs) = read else {
            return true;
        };
        let first = !r.read_ok;
        r.read_ok = true;
        r.prs = prs;
        r.stale.retain(|_, t| *t > started);
        first
    }
}

/// A task's branch: the repository it belongs to, where to run `gh`, and
/// the branch name. Only tasks in a linked worktree have one.
pub(crate) struct TaskBranch {
    pub(crate) repo: PathBuf,
    pub(crate) dir: PathBuf,
    pub(crate) branch: String,
}

impl AgentexApp {
    pub(crate) fn task_branch(&self, cwd: &Path) -> Option<TaskBranch> {
        let info = self.workspace.worktrees().info(cwd)?;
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
        self.notifications.pr(&t.repo, &t.branch)
    }

    fn cwd_of(&self, id: &str) -> Option<&Path> {
        self.conversation(id)
            .map(|c| c.cwd.as_path())
            .or_else(|| self.workspace.session(id).map(|m| m.cwd.as_path()))
    }

    /// The card a live conversation waits on, and whether it runs.
    fn live(&self, id: &str) -> (bool, Option<Card>) {
        let Some(c) = self.conversation(id) else {
            return (false, None);
        };
        let card = if !c.pending.is_empty() {
            Some(Card::Permission)
        } else {
            c.questions.is_some().then_some(Card::Question)
        };
        (c.running, card)
    }

    /// A task's state: see [`derive`].
    pub(crate) fn status(&self, id: &str) -> Option<Status> {
        self.status_at(id, self.cwd_of(id))
    }

    /// [`Self::status`] for a task whose folder is known.
    pub(crate) fn status_at(&self, id: &str, cwd: Option<&Path>) -> Option<Status> {
        derive(self.signals(id, cwd))
    }

    pub(crate) fn signals(&self, id: &str, cwd: Option<&Path>) -> Signals {
        let (running, card) = self.live(id);
        Signals {
            running,
            card,
            turn_end: self.notifications.turn_end(id),
            unread: self.notifications.unread(id),
            pr: cwd.and_then(|c| self.pr_for(c)).map(|p| p.state),
            main_conflict: cwd.is_some_and(|c| self.main_trouble(c).is_some()),
        }
    }

    pub(crate) fn sidebar_status(&self, id: &str, cwd: &Path) -> Option<Status> {
        sidebar_mark(self.signals(id, Some(cwd)))
    }

    /// What the task waits on, in a few words, for the hover card and the
    /// bell.
    pub(crate) fn status_detail(&self, id: &str, status: Status) -> String {
        let pr = || self.cwd_of(id).and_then(|c| self.pr_for(c));
        match status {
            Status::Question => self
                .waiting_on(id)
                .unwrap_or_else(|| "Asks you a question".into()),
            Status::Blocked => match self.notifications.turn_end(id) {
                Some(TurnEnd::Failed) => "Blocked: the last turn failed".into(),
                _ => match self.cwd_of(id).and_then(|c| self.main_trouble(c)) {
                    Some(Trouble::Conflict(files)) if files.is_empty() => {
                        "Blocked: conflicts with main".into()
                    }
                    Some(Trouble::Conflict(files)) => {
                        format!("Blocked: conflicts with main in {}", files.join(", "))
                    }
                    Some(Trouble::Broken) => "Blocked: a merge from main couldn't be undone".into(),
                    None => pr().map_or_else(|| "Blocked".into(), Pr::describe),
                },
            },
            Status::PrReady | Status::Merged => {
                pr().map_or_else(|| status.label().into(), Pr::describe)
            }
            Status::Working | Status::Done => status.label().into(),
        }
    }

    /// What a live conversation's card asks, if one waits.
    pub(crate) fn waiting_on(&self, id: &str) -> Option<String> {
        let c = self.conversation(id)?;
        if let Some(p) = c.pending.front() {
            let tool = if p.tool.is_empty() { "a tool" } else { &p.tool };
            return Some(format!("Permission to use {tool}"));
        }
        c.questions.is_some().then(|| "Asks you a question".into())
    }

    /// Every task the app knows, saved or live, once.
    fn task_ids(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        self.conversations()
            .map(|c| c.session_id.as_str())
            .chain(self.workspace.sessions().iter().map(|m| m.id.as_str()))
            .filter(|id| seen.insert(*id))
            .map(String::from)
            .collect()
    }

    /// The tasks that need the user, most urgent first, then newest. The
    /// render computes it once per frame into `notifications.needing`.
    pub(crate) fn needing_user(&self) -> Vec<(String, Status)> {
        let mut seen = HashSet::new();
        // Live conversations first: their folder and, unsaved, no date.
        let tasks = self
            .conversations()
            .map(|c| (c.session_id.as_str(), c.cwd.as_path(), u64::MAX))
            .chain(
                self.workspace
                    .sessions()
                    .iter()
                    .map(|m| (m.id.as_str(), m.cwd.as_path(), m.updated_at)),
            );
        let mut updated: HashMap<&str, u64> = HashMap::new();
        let mut out: Vec<(String, Status)> = Vec::new();
        for (id, cwd, at) in tasks {
            let e = updated.entry(id).or_insert(at);
            if at != u64::MAX {
                *e = at;
            }
            if !seen.insert(id) || self.workspace.is_deleting(id) {
                continue;
            }
            if let Some(s) = self.status_at(id, Some(cwd)).filter(|s| s.needs_user()) {
                out.push((id.to_string(), s));
            }
        }
        out.sort_by_key(|(id, s)| (*s, std::cmp::Reverse(updated[id.as_str()])));
        out
    }

    /// Notes the task's state; when it starts needing the user and they
    /// don't see it, the bell gets a notice and a sound plays. `quiet`
    /// only notes it, for states found rather than reached (the first good
    /// read of a repository's pull requests).
    pub(crate) fn note_status(&mut self, id: &str, open: bool, quiet: bool) {
        let now = self.status(id);
        let cwd = self.cwd_of(id);
        let conflict = cwd.is_some_and(|c| self.main_trouble(c).is_some());
        let pr_waits = cwd
            .and_then(|c| self.pr_for(c))
            .is_some_and(|pr| !matches!(pr.state, PrState::Ready | PrState::Failing));
        self.notifications.branch_changed(id, conflict, pr_waits);
        let goes_on = self.sound_waits(id, now, conflict);
        self.notifications.note_status(
            id,
            now,
            open,
            self.settings.is_some(),
            quiet,
            goes_on,
            &self.config.sounds,
            session::now_ms(),
        );
    }

    /// Whether the sound of task `id` reaching `now` waits for the task to be
    /// over. A card never waits. Nor does news of its branch (its pull
    /// request, a conflict with main) between turns: what runs may be a
    /// server that never ends. The same news after each turn that work
    /// starts is not news.
    fn sound_waits(&mut self, id: &str, now: Option<Status>, conflict: bool) -> bool {
        let (_, card) = self.live(id);
        if card.is_some() || !self.goes_on(id) {
            return false;
        }
        let in_turn = self
            .conversation(id)
            .is_some_and(|c| c.running || c.settling);
        let of_turn = matches!(
            self.notifications.turn_end(id),
            Some(TurnEnd::Failed | TurnEnd::Question)
        );
        in_turn || of_turn || !self.notifications.branch_news(id, now, conflict)
    }

    /// Whether task `id` isn't over though its turn is: its session may have
    /// another to run, or work in the background may start one.
    pub(crate) fn goes_on(&self, id: &str) -> bool {
        self.conversation(id).is_some_and(|c| {
            c.running || c.settling || c.session.has_running_tasks() || c.session.background_busy()
        })
    }

    /// Chat `token` has no turn left to run. Its notice sounds now, unless
    /// work in the background goes on and nothing is asked: then once that
    /// ends, with the turn it starts or, without one, when the session says
    /// again that it settled.
    pub(crate) fn sound_settled(&mut self, token: u64, cx: &mut Context<Self>) {
        let Some(conv) = self.conversations.get_mut(&token) else {
            return;
        };
        conv.settling = false;
        if conv.running {
            return;
        }
        let id = conv.session_id.clone();
        let goes_on = self.goes_on(&id);
        if goes_on {
            self.watch_task_background(token, cx);
        } else {
            self.notifications.forget_branch_news(&id);
        }
        let status = self.status(&id);
        if !goes_on || status == Some(Status::Question) {
            self.notifications
                .sound_settled(&id, status, &self.config.sounds);
        }
    }

    /// A turn ended or started in conversation `token`.
    /// After a turn its branch's pull request is unknown until read again:
    /// the agent may have pushed or opened one.
    pub(crate) fn note_turn(&mut self, token: u64, started: bool) {
        let Some((id, cwd, turn_failed, asks)) = self.conversations.get(&token).map(|c| {
            (
                c.session_id.clone(),
                c.cwd.clone(),
                c.turn_failed,
                !started && turn_asks(&c.items),
            )
        }) else {
            return;
        };
        if started {
            self.notifications.record_turn_started(&id);
            return;
        }
        let branch = self.task_branch(&cwd);
        let end = if turn_failed {
            TurnEnd::Failed
        } else if asks {
            TurnEnd::Question
        } else {
            TurnEnd::Done
        };
        self.notifications.record_turn_ended(
            id,
            end,
            branch
                .as_ref()
                .map(|t| (t.repo.as_path(), t.branch.as_str())),
            Instant::now(),
        );
    }

    /// Schedules the deadline that releases a held "finished" notice after
    /// [`HOLD_MAX`] if its branch's pull request hasn't been re-read yet.
    pub(crate) fn spawn_hold_release(&mut self, id: String, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(HOLD_MAX).await;
            let _ = this.update(cx, |this, cx| {
                this.release_held(&id, true);
                cx.notify();
            });
        })
        .detach();
    }

    /// Sends a held "finished" notice once its branch's pull request was read
    /// again (or, with `force`, after [`HOLD_MAX`]), unless the task now needs
    /// the user ([`Self::note_status`] told them), works again, or was seen.
    fn release_held(&mut self, id: &str, force: bool) {
        let open = id == self.conv().session_id;
        let status = self.status(id);
        let branch = self.cwd_of(id).and_then(|c| self.task_branch(c));
        self.notifications.release_held(
            id,
            status,
            open,
            self.settings.is_some(),
            branch
                .as_ref()
                .map(|t| (t.repo.as_path(), t.branch.as_str())),
            force,
            self.goes_on(id),
            &self.config.sounds,
            Instant::now(),
            session::now_ms(),
        );
    }

    /// Reads the pull requests of repositories with task branches when due:
    /// a turn ran on one since the last read, or the last read is older than
    /// [`PR_MAX_AGE`] ([`PR_SETTLED_AGE`] when every task branch there has a
    /// merged or closed pull request).
    pub(crate) fn refresh_prs(&mut self, cx: &mut Context<Self>) {
        let now = Instant::now();
        // Each repository: where to run gh, and whether all is settled.
        let mut repos: HashMap<PathBuf, (PathBuf, bool)> = HashMap::new();
        let cwds = self
            .workspace
            .sessions()
            .iter()
            .map(|m| m.cwd.clone())
            .chain(self.conversations().map(|c| c.cwd.clone()));
        for cwd in cwds {
            let Some(t) = self.task_branch(&cwd) else {
                continue;
            };
            let settled = self.notifications.prs().settled(&t.repo, &t.branch);
            let e = repos.entry(t.repo).or_insert((t.dir, true));
            e.1 &= settled;
        }
        for (repo, (dir, settled)) in repos {
            let max_age = if settled { PR_SETTLED_AGE } else { PR_MAX_AGE };
            if !dir.is_dir() || !self.notifications.prs().due(&repo, max_age, now) {
                continue;
            }
            self.notifications.prs_mut().start(&repo);
            let (started, started_ms) = (Instant::now(), session::now_ms());
            let task = cx
                .background_executor()
                .spawn(async move { fetch_prs(&dir) });
            cx.spawn(async move |this, cx| {
                let read = task.await;
                let _ = this.update(cx, |this, cx| {
                    let newly_merged = read.as_ref().is_ok_and(|prs| {
                        prs.iter().any(|(branch, pr)| {
                            pr.state == PrState::Merged
                                && this
                                    .notifications
                                    .prs()
                                    .get(&repo, branch)
                                    .map(|old| old.state)
                                    != Some(PrState::Merged)
                        })
                    });
                    let prs = this.notifications.prs_mut();
                    prs.note_read(&repo, read.as_ref().err(), started_ms);
                    let quiet = prs.finish(&repo, read, started);
                    for id in this.task_ids() {
                        let open = id == this.conv().session_id;
                        this.note_status(&id, open, quiet);
                    }
                    for id in this.notifications.held_ids() {
                        this.release_held(&id, false);
                    }
                    // A turn that ended while this read ran needs another.
                    this.refresh_prs(cx);
                    if newly_merged && !quiet {
                        this.main_sync.mark_due(&repo);
                        this.refresh_main(cx);
                    }
                    cx.notify();
                });
            })
            .detach();
        }
    }

    /// Reads stale pull requests every [`PR_TICK`], for as long as the app
    /// runs, and keeps task branches current with main (see
    /// [`crate::keep_current`]) on the same tick.
    pub(crate) fn watch_prs(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                let tick = this.update(cx, |this, cx| {
                    this.refresh_prs(cx);
                    this.refresh_main(cx);
                });
                if tick.is_err() {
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
    use super::sidebar_mark;
    use std::path::Path;
    use std::time::{Duration, Instant};

    use super::{
        Card, PR_MAX_AGE, PR_SETTLED_AGE, PrCache, PrState, Signals, Status, TurnEnd, asks_user,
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
            unread: Some(Status::Done),
            pr: pr(PrState::Ready),
            main_conflict: true,
        };
        assert_eq!(derive(s(Some(Card::Permission))), Some(Status::Question));
        assert_eq!(derive(s(Some(Card::Question))), Some(Status::Question));
        assert_eq!(derive(s(None)), Some(Status::Working));
    }

    #[test]
    fn read_questions_reveal_the_branch_without_changing_activity() {
        let mut s = Signals {
            turn_end: Some(TurnEnd::Question),
            pr: Some(PrState::Merged),
            ..Signals::default()
        };
        s.unread = Some(Status::Question);
        assert_eq!(sidebar_mark(s), Some(Status::Question));
        s.unread = None;
        assert_eq!(sidebar_mark(s), Some(Status::Merged));
        assert_eq!(derive(s), Some(Status::Question));
        s.pr = Some(PrState::Failing);
        assert_eq!(sidebar_mark(s), Some(Status::Blocked));
        s.running = true;
        assert_eq!(sidebar_mark(s), Some(Status::Working));
        s.card = Some(Card::Question);
        assert_eq!(sidebar_mark(s), Some(Status::Blocked));
        assert_eq!(derive(s), Some(Status::Question));
    }

    #[test]
    fn an_idle_task_reads_its_last_turn_then_its_pr() {
        let s = |turn_end, pr, unread: bool| Signals {
            running: false,
            card: None,
            turn_end,
            unread: unread.then_some(Status::Done),
            pr,
            main_conflict: false,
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
    fn a_conflict_with_main_blocks_an_idle_task() {
        let s = |running, turn_end, pr| Signals {
            running,
            turn_end,
            pr,
            main_conflict: true,
            ..Signals::default()
        };
        assert_eq!(
            derive(s(false, None, pr(PrState::Ready))),
            Some(Status::Blocked)
        );
        assert_eq!(
            derive(s(false, Some(TurnEnd::Done), None)),
            Some(Status::Blocked)
        );
        // A question still comes first, and a running agent is working on it.
        assert_eq!(
            derive(s(false, Some(TurnEnd::Question), None)),
            Some(Status::Question)
        );
        assert_eq!(derive(s(true, None, None)), Some(Status::Working));
    }

    #[test]
    fn needing_the_user_is_the_three_waiting_states() {
        let needs: Vec<Status> = [
            Status::Question,
            Status::Blocked,
            Status::PrReady,
            Status::Working,
            Status::Done,
            Status::Merged,
        ]
        .into_iter()
        .filter(|s| s.needs_user())
        .collect();
        assert_eq!(needs, [Status::Question, Status::Blocked, Status::PrReady]);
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
          {"number":5,"state":"OPEN","headRefName":"ready","url":"https://github.com/o/r/pull/5","isDraft":false,"mergeable":"MERGEABLE",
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
        assert_eq!(prs["ready"].url, "https://github.com/o/r/pull/5");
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
        cache.finish(repo, Ok(prs), t0);
        assert!(!cache.due(repo, PR_MAX_AGE, t0 + PR_MAX_AGE / 2));
        assert!(cache.due(repo, PR_MAX_AGE, t0 + PR_MAX_AGE));
        assert!(!cache.due(repo, PR_SETTLED_AGE, t0 + PR_MAX_AGE));
        cache.start(repo);
        assert!(cache.finish(repo, Err("offline".into()), t0 + PR_MAX_AGE));
        assert_eq!(cache.get(repo, "b").map(|p| p.state), Some(PrState::Merged));
        assert!(!cache.due(repo, PR_MAX_AGE, t0 + PR_MAX_AGE));
    }

    #[test]
    fn after_a_turn_the_branch_pr_is_unknown_until_a_later_read_lands() {
        let repo = Path::new("/r");
        let ready = || {
            parse_prs(br#"[{"number":1,"state":"OPEN","headRefName":"b","statusCheckRollup":[{"status":"COMPLETED","conclusion":"SUCCESS"}]}]"#).unwrap()
        };
        let failing = || {
            parse_prs(br#"[{"number":1,"state":"OPEN","headRefName":"b","statusCheckRollup":[{"status":"COMPLETED","conclusion":"FAILURE"}]}]"#).unwrap()
        };
        let t0 = Instant::now();
        let mut cache = PrCache::default();
        cache.start(repo);
        cache.finish(repo, Ok(failing()), t0);
        assert_eq!(
            cache.get(repo, "b").map(|p| p.state),
            Some(PrState::Failing)
        );
        // A read starts, then the turn ends (the agent pushed a fix).
        let read_started = t0 + Duration::from_secs(1);
        cache.start(repo);
        let turn_end = t0 + Duration::from_secs(2);
        cache.mark_stale(repo, "b", turn_end);
        assert_eq!(
            cache.get(repo, "b"),
            None,
            "no stale Failing after the turn"
        );
        // That read lands: it started before the turn ended, so it says nothing.
        assert!(!cache.finish(repo, Ok(failing()), read_started));
        assert_eq!(cache.get(repo, "b"), None);
        assert!(cache.due(repo, PR_MAX_AGE, turn_end), "read again at once");
        // A failed read doesn't clear it either.
        cache.start(repo);
        assert!(cache.finish(repo, Err("offline".into()), turn_end));
        assert_eq!(cache.get(repo, "b"), None);
        // A good read that started after the turn ended does.
        cache.start(repo);
        assert!(!cache.finish(repo, Ok(ready()), turn_end + Duration::from_secs(1)));
        assert_eq!(cache.get(repo, "b").map(|p| p.state), Some(PrState::Ready));
        // The derived state followed: no PR while unknown, then ready.
        let idle = |pr| Signals {
            pr,
            ..Signals::default()
        };
        assert_eq!(derive(idle(None)), None);
        assert_eq!(
            derive(idle(cache.get(repo, "b").map(|p| p.state))),
            Some(Status::PrReady)
        );
    }

    #[test]
    fn a_branch_keeps_having_a_pr_while_it_is_read_again() {
        // What holds a finished turn's notice: the branch had a PR, and it is
        // stale until the read after the turn lands.
        let repo = Path::new("/r");
        let t0 = Instant::now();
        let mut cache = PrCache::default();
        assert!(!cache.had_pr(repo, "b"));
        cache.start(repo);
        let prs = parse_prs(br#"[{"number":1,"state":"OPEN","headRefName":"b"}]"#).unwrap();
        cache.finish(repo, Ok(prs.clone()), t0);
        let end = t0 + Duration::from_secs(1);
        cache.mark_stale(repo, "b", end);
        assert!(cache.had_pr(repo, "b") && cache.is_stale(repo, "b"));
        assert!(!cache.had_pr(repo, "other"));
        cache.start(repo);
        cache.finish(repo, Ok(prs), end + Duration::from_secs(1));
        assert!(!cache.is_stale(repo, "b"));
    }

    #[test]
    fn a_failed_read_keeps_the_time_of_the_last_good_one() {
        let repo = Path::new("/r");
        let mut cache = PrCache::default();
        assert_eq!(cache.last_read(repo), (None, None));
        let offline = "offline".to_string();
        cache.note_read(repo, Some(&offline), 5);
        assert_eq!(cache.last_read(repo), (None, Some("offline")));
        cache.note_read(repo, None, 10);
        assert_eq!(cache.last_read(repo), (Some(10), None));
        cache.note_read(repo, Some(&offline), 20);
        assert_eq!(cache.last_read(repo), (Some(10), Some("offline")));
        assert_eq!(cache.last_read(Path::new("/other")), (None, None));
    }

    #[test]
    fn only_the_first_good_read_is_quiet() {
        let repo = Path::new("/r");
        let prs = || parse_prs(br#"[{"number":1,"state":"MERGED","headRefName":"b"}]"#).unwrap();
        let t0 = Instant::now();
        let mut cache = PrCache::default();
        cache.start(repo);
        assert!(cache.finish(repo, Err("gh isn't signed in".into()), t0));
        cache.start(repo);
        assert!(
            cache.finish(repo, Ok(prs()), t0 + PR_MAX_AGE),
            "the first good read only notes what it finds, even after a failure"
        );
        cache.start(repo);
        assert!(!cache.finish(repo, Ok(prs()), t0 + PR_MAX_AGE * 2));
        cache.start(repo);
        assert!(cache.finish(repo, Err("offline".into()), t0 + PR_MAX_AGE * 3));
        cache.start(repo);
        assert!(!cache.finish(repo, Ok(prs()), t0 + PR_MAX_AGE * 4));
    }
}
