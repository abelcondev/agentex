//! Keeping tasks current with main. Every few minutes the app asks each
//! repository with task worktrees whether origin's main moved (a cheap
//! `git ls-remote`, then a fetch only when it did), and merges main into
//! every task branch that is idle: nothing runs or waits there, nothing is
//! uncommitted. A branch with an open pull request is pushed too, when the
//! merge is the only commit origin doesn't have, so its checks run on it.
//! A conflict is undone at once and the task shows as blocked ("conflicts
//! with main") until its agent merges and resolves it; the agent hears
//! about either at its next turn, through `agentex_core::keep_current`'s
//! reminder, in both engines.
//!
//! The worktrees of a repository are updated one at a time, and whether one
//! is idle is checked on the UI thread right before its merge; while it
//! runs, a prompt to that task waits ([`MainSync::blocks_submit`]). The
//! push happens after the worktree is given back.
//!
//! On by default (`keep_tasks_current = false` in config.toml turns it off):
//! the merge never rewrites history and only touches branches agentex made
//! for a task. "Update from main" in a task's menu does the same at once,
//! with the setting on or off.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use agentex_core::keep_current::{
    self as keep, MainOutcome, MainSkip, NotPushed, Options, Outcome, Skip, Trouble,
};

use super::*;

/// How often each repository's main is looked at.
pub(crate) const MAIN_EVERY: Duration = Duration::from_secs(180);

/// What the app knows of task branches and main.
#[derive(Default)]
pub(crate) struct MainSync {
    /// Per repository: when main was last looked at, and whether a look or
    /// an update (automatic or asked for) is under way there.
    repos: HashMap<PathBuf, (Option<Instant>, bool)>,
    /// Task worktrees (by folder key) blocked by main: a conflict, or a
    /// merge that could not be undone.
    trouble: HashMap<PathBuf, Trouble>,
    /// The task worktree being merged into now, if any per repository.
    updating: HashSet<PathBuf>,
    /// Blocked task worktrees whose turn just ended, being read again: not
    /// shown as blocked meanwhile, so a conflict the agent just resolved
    /// doesn't ring as "Blocked".
    rechecking: HashSet<PathBuf>,
    /// Per repository: why its main checkout was last left as it was, by
    /// the automatic pass or the Sync button. Gone once it is current.
    held: HashMap<PathBuf, MainHeld>,
    /// Repositories whose automatic sync waited for the local chat's turn:
    /// tried again when it ends, not at the next tick.
    waiting: HashSet<PathBuf>,
    /// Grows when what [`Self::trouble`] says may have changed.
    revision: u64,
}

/// Why a project's main checkout wasn't brought up to `origin/<default>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MainHeld {
    /// [`keep::sync_main`] left it alone.
    Skipped(MainSkip),
    /// The local chat was working there.
    Busy,
    /// Git failed (offline, or an untracked file in the way).
    Failed(String),
}

impl MainHeld {
    /// One short line for the local chat's header.
    pub(crate) fn describe(&self, branch: &str) -> String {
        match self {
            MainHeld::Skipped(MainSkip::Diverged) => {
                format!("{branch} has diverged from origin; can't fast-forward")
            }
            MainHeld::Skipped(MainSkip::NotDefaultBranch) => {
                format!("{branch} isn't the default branch")
            }
            MainHeld::Skipped(skip) => {
                let line = skip.describe();
                let mut c = line.chars();
                c.next()
                    .map(|f| f.to_uppercase().chain(c).collect())
                    .unwrap_or_default()
            }
            MainHeld::Busy => "Waiting for Project chat's turn to end".into(),
            MainHeld::Failed(e) => {
                let first = e.lines().find(|l| !l.trim().is_empty()).unwrap_or(e);
                format!("Couldn't sync: {}", first.trim())
            }
        }
    }
}

impl MainSync {
    fn due(&self, repo: &Path, now: Instant) -> bool {
        match self.repos.get(repo) {
            None | Some((None, false)) => true,
            Some((_, true)) => false,
            Some((Some(at), false)) => now.duration_since(*at) >= MAIN_EVERY,
        }
    }

    fn repo_busy(&self, repo: &Path) -> bool {
        self.repos.get(repo).is_some_and(|r| r.1)
    }

    fn set_busy(&mut self, repo: &Path) {
        self.repos.entry(repo.to_path_buf()).or_default().1 = true;
    }

    fn set_done(&mut self, repo: &Path) {
        self.repos
            .insert(repo.to_path_buf(), (Some(Instant::now()), false));
    }

    /// Marks `repo` as due for an immediate main check on the next
    /// [`AgentexApp::refresh_main`] pass (e.g. after a PR merges there).
    pub(crate) fn mark_due(&mut self, repo: &Path) {
        if let Some((at, _)) = self.repos.get_mut(repo) {
            *at = None;
        }
    }

    pub(crate) fn trouble(&self, key: &Path) -> Option<&Trouble> {
        if self.rechecking.contains(key) {
            return None;
        }
        self.trouble.get(key)
    }

    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    /// Hides `key`'s trouble while it is read again.
    fn set_rechecking(&mut self, key: &Path, on: bool) {
        self.revision += 1;
        if on {
            self.rechecking.insert(key.to_path_buf());
        } else {
            self.rechecking.remove(key);
        }
    }

    pub(crate) fn updating(&self, key: &Path) -> bool {
        self.updating.contains(key)
    }

    #[cfg(test)]
    pub(crate) fn set_updating(&mut self, key: &Path, on: bool) {
        if on {
            self.updating.insert(key.to_path_buf());
        } else {
            self.updating.remove(key);
        }
    }

    /// Why `repo`'s main checkout was last left behind, if it was.
    pub(crate) fn held(&self, repo: &Path) -> Option<&MainHeld> {
        self.held.get(repo)
    }

    /// Notes what a sync of `repo`'s main checkout found.
    fn note_main(&mut self, repo: &Path, out: &Result<MainOutcome, String>) {
        let held = match out {
            Ok(MainOutcome::Updated { .. } | MainOutcome::Current) => None,
            Ok(MainOutcome::Skipped(skip)) => Some(MainHeld::Skipped(*skip)),
            Err(e) => Some(MainHeld::Failed(e.clone())),
        };
        self.waiting.remove(repo);
        match held {
            Some(h) => self.held.insert(repo.to_path_buf(), h),
            None => self.held.remove(repo),
        };
    }

    /// The automatic sync found the local chat working: say so, and try
    /// again when its turn ends.
    fn note_busy(&mut self, repo: &Path) {
        self.held.insert(repo.to_path_buf(), MainHeld::Busy);
        self.waiting.insert(repo.to_path_buf());
    }

    /// Why a prompt to the task in worktree `key` can't be sent now.
    pub(crate) fn blocks_submit(&self, key: &Path) -> Option<&'static str> {
        self.updating(key).then_some(
            "Merging main into this task's branch; send again in a moment, once it's done.",
        )
    }

    /// Notes what an update found; returns whether the blocked flag changed.
    fn note(&mut self, key: &Path, outcome: &Outcome) -> bool {
        self.revision += 1;
        let had = self.trouble.get(key).cloned();
        match outcome {
            Outcome::Conflict { files, .. } => {
                self.trouble
                    .insert(key.to_path_buf(), Trouble::Conflict(files.clone()));
            }
            Outcome::Broken { .. } => {
                self.trouble.insert(key.to_path_buf(), Trouble::Broken);
            }
            Outcome::Updated { .. }
            | Outcome::Current
            | Outcome::Skipped(Skip::Merged | Skip::NotTask) => {
                self.trouble.remove(key);
            }
            // Dirty, mid-merge or a refused merge: whatever was known holds.
            Outcome::Failed { .. } | Outcome::Skipped(_) => {}
        }
        had.as_ref() != self.trouble.get(key)
    }

    /// Sets what a read of the worktree's state found; returns whether the
    /// blocked flag changed.
    fn set_trouble(&mut self, key: &Path, found: Option<Trouble>) -> bool {
        self.revision += 1;
        match found {
            Some(t) => self.trouble.insert(key.to_path_buf(), t.clone()) != Some(t),
            None => self.trouble.remove(key).is_some(),
        }
    }
}

/// A line about an update for the task's transcript, or `None` when there
/// is nothing to say.
fn describe(outcome: &Result<Outcome, String>, manual: bool) -> Option<String> {
    match outcome {
        Ok(Outcome::Updated {
            branch,
            base,
            merge_commit,
            ..
        }) => {
            let how = if *merge_commit {
                format!("Merged {base} into {branch}")
            } else {
                format!("Brought {branch} up to {base} (fast-forward)")
            };
            Some(format!(
                "{how}. The agent is told at its next turn to run the checks."
            ))
        }
        Ok(Outcome::Conflict {
            branch,
            base,
            files,
        }) => {
            let files = if files.is_empty() {
                String::new()
            } else {
                format!(" ({})", files.join(", "))
            };
            Some(format!(
                "{branch} conflicts with {base}{files}. The merge was undone; the agent is asked to merge and resolve it at its next turn."
            ))
        }
        Ok(Outcome::Broken {
            branch,
            base,
            error,
        }) => Some(format!(
            "Merging {base} into {branch} failed ({error}) and couldn't be undone: the worktree may be mid-merge. The task is blocked; its agent is asked to look at it at its next turn."
        )),
        Ok(Outcome::Failed {
            branch,
            base,
            error,
        }) => manual.then(|| format!("Couldn't merge {base} into {branch}: {error}")),
        Ok(Outcome::Current) => manual.then(|| "Already up to date with main.".into()),
        Ok(Outcome::Skipped(skip)) => {
            manual.then(|| format!("Not updated from main: {}.", skip.describe()))
        }
        Err(e) => manual.then(|| format!("Couldn't update from main: {e}")),
    }
}

/// A line about pushing the merge, or `None` when there is nothing to say.
fn describe_push(
    branch: &str,
    pushed: &Result<Result<(), NotPushed>, String>,
    manual: bool,
) -> Option<String> {
    match pushed {
        Ok(Ok(())) => Some(format!(
            "Pushed the merge to origin/{branch}, so the pull request's checks run on it."
        )),
        Ok(Err(NotPushed::Gone)) => manual
            .then(|| format!("Not pushed: origin/{branch} no longer exists, and isn't recreated.")),
        Ok(Err(NotPushed::Rewritten)) => Some(format!(
            "Not pushed: {branch} was rewritten since the merge; the agent pushes its own work."
        )),
        Ok(Err(NotPushed::Elsewhere)) => Some(format!(
            "Not pushed: origin/{branch} isn't where the merge started (commits not pushed yet, or the remote moved); the agent pushes its own work."
        )),
        Err(e) => Some(format!("Pushing the merge to origin/{branch} failed: {e}")),
    }
}

/// An alert to open in the window that asked: its title and text.
type Alert = (String, String);

impl AgentexApp {
    /// What blocks the task in `cwd`, as last found.
    pub(crate) fn main_trouble(&self, cwd: &Path) -> Option<&Trouble> {
        let key = &self.workspace.worktrees().info(cwd)?.key;
        self.main_sync.trouble(key)
    }

    /// Whether main is being merged into the task in `cwd`.
    pub(crate) fn updating_from_main(&self, cwd: &Path) -> bool {
        self.workspace
            .worktrees()
            .info(cwd)
            .is_some_and(|f| self.main_sync.updating(&f.key))
    }

    /// Why a prompt to the open task can't be sent now.
    pub(crate) fn submit_blocked_by_main(&self) -> Option<&'static str> {
        let key = &self.workspace.worktrees().info(&self.conv().cwd)?.key;
        self.main_sync.blocks_submit(key)
    }

    /// Every visible git project repository on disk the app knows: its
    /// canonical key and main checkout folder.
    fn project_repos(&self) -> HashMap<PathBuf, PathBuf> {
        let mut out = HashMap::new();
        let cwds = self
            .conversations()
            .map(|c| c.cwd.clone())
            .chain(self.workspace.sessions().iter().map(|m| m.cwd.clone()));
        for cwd in cwds {
            let Some(info) = self.workspace.worktrees().info(&cwd) else {
                continue;
            };
            if self.workspace.project_hidden().contains(&info.project_key) {
                continue;
            }
            if info.linked.is_none()
                && info.branch.is_none()
                && !info.project_cwd.join(".git").exists()
            {
                continue;
            }
            out.entry(info.project_key.clone())
                .or_insert_with(|| info.project_cwd.clone());
        }
        out
    }

    /// Every task worktree on disk the app knows, by repository: where to
    /// run git for the repository, and each worktree's key and folder.
    fn task_worktrees(&self) -> HashMap<PathBuf, (PathBuf, Vec<(PathBuf, PathBuf)>)> {
        let mut out: HashMap<PathBuf, (PathBuf, Vec<(PathBuf, PathBuf)>)> = HashMap::new();
        let mut seen = HashSet::new();
        let cwds = self
            .conversations()
            .map(|c| c.cwd.clone())
            .chain(self.workspace.sessions().iter().map(|m| m.cwd.clone()));
        for cwd in cwds {
            let Some(info) = self.workspace.worktrees().info(&cwd) else {
                continue;
            };
            if !info.linked.as_ref().is_some_and(|l| l.exists) || !seen.insert(info.key.clone()) {
                continue;
            }
            out.entry(info.project_key.clone())
                .or_insert_with(|| (info.project_cwd.clone(), Vec::new()))
                .1
                .push((info.key.clone(), cwd));
        }
        out
    }

    /// Whether the task's branch has a pull request that is still open: then
    /// an update is pushed, so the pull request's checks run on it.
    fn has_open_pr(&self, cwd: &Path) -> bool {
        self.pr_for(cwd).is_some_and(|p| {
            matches!(
                p.state,
                attention::PrState::Open | attention::PrState::Ready | attention::PrState::Failing
            )
        })
    }

    /// Whether the task in `cwd` may be updated now: nothing works or waits
    /// there and no Delete or update is under way.
    fn idle_task(&self, key: &Path, cwd: &Path) -> bool {
        !self.folder_busy(cwd) && !self.ending.contains(cwd) && !self.main_sync.updating(key)
    }

    /// Restates the tasks in worktree `key` after its blocked flag changed.
    fn restate_worktree(&mut self, key: &Path) {
        for id in self.task_ids_in(key) {
            let open = id == self.conv().session_id;
            self.note_status(&id, open, false);
        }
    }

    /// Looks at main in each visible repository when due (every [`MAIN_EVERY`]),
    /// fast-forwards a clean idle main checkout on the default branch, then
    /// updates idle task worktrees. The setting off, it only reads whether
    /// flagged tasks are still blocked.
    pub(crate) fn refresh_main(&mut self, cx: &mut Context<Self>) {
        self.recheck_main_trouble(cx);
        if !self.config.keep_tasks_current {
            return;
        }
        let now = Instant::now();
        for (repo, dir) in self.project_repos() {
            if !dir.is_dir() || !self.main_sync.due(&repo, now) {
                continue;
            }
            self.main_sync.set_busy(&repo);
            let fetch_dir = dir.clone();
            let fetched = cx
                .background_executor()
                .spawn(async move { keep::fetch_if_moved(&fetch_dir) });
            cx.spawn(async move |this, cx| {
                let fetched = fetched.await;
                let _ = this.update(cx, |this, cx| {
                    if let Err(e) = &fetched {
                        // Offline: the last fetch still answers.
                        eprintln!("keeping tasks current: {e}");
                    }
                    this.sync_main_then_tasks(repo, dir, cx);
                });
            })
            .detach();
        }
    }

    /// Fast-forwards `repo`'s main checkout (`dir`) when idle, then drains
    /// its idle task worktrees.
    fn sync_main_then_tasks(&mut self, repo: PathBuf, dir: PathBuf, cx: &mut Context<Self>) {
        // An update started outside this pass (the Sync button) is its own.
        let refresh = self.local_chat_open(&repo);
        if !self.idle_task(&repo, &dir) {
            if self.folder_busy(&dir) || self.ending.contains(&dir) {
                self.main_sync.note_busy(&repo);
            }
            if refresh {
                // The fetch may have moved origin: the behind count with it.
                self.refresh_git_header(cx);
            }
            let queue = self.task_queue(&repo);
            self.next_update(repo, queue, Options::default(), None, cx);
            return;
        }
        self.main_sync.updating.insert(repo.clone());
        cx.notify();
        let sync_dir = dir.clone();
        let synced = cx
            .background_executor()
            .spawn(async move { keep::sync_main(&sync_dir, false) });
        cx.spawn(async move |this, cx| {
            let out = synced.await;
            let _ = this.update(cx, |this, cx| {
                this.main_sync.updating.remove(&repo);
                if let Err(e) = &out {
                    eprintln!("syncing main checkout {}: {e}", dir.display());
                }
                this.main_sync.note_main(&repo, &out);
                if this.local_chat_open(&repo) {
                    // Updated or not, the fetch may have moved origin.
                    this.refresh_git_header(cx);
                }
                let queue = this.task_queue(&repo);
                this.next_update(repo, queue, Options::default(), None, cx);
            });
        })
        .detach();
    }

    fn task_queue(&self, repo: &Path) -> VecDeque<(PathBuf, PathBuf)> {
        self.task_worktrees()
            .remove(repo)
            .map(|(_, tasks)| tasks)
            .unwrap_or_default()
            .into()
    }

    /// Updates the first idle worktree of `queue`, checked now on the UI
    /// thread, then goes on with the rest; the repository is free again once
    /// the queue is empty. `manual` is the window that asked, to answer in.
    fn next_update(
        &mut self,
        repo: PathBuf,
        mut queue: VecDeque<(PathBuf, PathBuf)>,
        opts: Options,
        manual: Option<AnyWindowHandle>,
        cx: &mut Context<Self>,
    ) {
        let job = loop {
            match queue.pop_front() {
                Some((key, cwd)) if self.idle_task(&key, &cwd) => break Some((key, cwd)),
                Some(_) => continue,
                None => break None,
            }
        };
        let Some((key, cwd)) = job else {
            self.main_sync.set_done(&repo);
            // The local chat's turn may have ended while tasks were updated.
            self.retry_main_sync(&repo, cx);
            cx.notify();
            return;
        };
        self.main_sync.updating.insert(key.clone());
        cx.notify();
        let dir = cwd.clone();
        let work = cx
            .background_executor()
            .spawn(async move { keep::update(&dir, opts) });
        cx.spawn(async move |this, cx| {
            let out = work.await;
            // The worktree is given back before any push.
            let Ok((alert, push)) = this.update(cx, |this, cx| {
                this.main_sync.updating.remove(&key);
                this.release_follow_ups(&key);
                let alert = this.apply_update(&key, &cwd, &out, manual.is_some(), cx);
                let push = match &out {
                    Ok(Outcome::Updated {
                        branch,
                        from,
                        merge,
                        ..
                    }) if this.has_open_pr(&cwd) => {
                        Some((branch.clone(), from.clone(), merge.clone()))
                    }
                    _ => None,
                };
                (alert, push)
            }) else {
                return;
            };
            open_alert(manual, alert, cx);
            if let Some((branch, from, merge)) = push {
                let dir = cwd.clone();
                let b = branch.clone();
                let pushed = cx
                    .background_executor()
                    .spawn(async move { keep::push(&dir, &b, &from, &merge) })
                    .await;
                let alert = this
                    .update(cx, |this, cx| {
                        this.apply_push(&key, &cwd, &branch, &pushed, manual.is_some(), cx)
                    })
                    .ok()
                    .flatten();
                open_alert(manual, alert, cx);
            }
            let _ = this.update(cx, |this, cx| {
                this.next_update(repo, queue, opts, manual, cx)
            });
        })
        .detach();
    }

    /// Notes an update's outcome; returns the alert for the user who asked
    /// when the task isn't the open one (it gets a transcript line then).
    fn apply_update(
        &mut self,
        key: &Path,
        cwd: &Path,
        out: &Result<Outcome, String>,
        manual: bool,
        cx: &mut Context<Self>,
    ) -> Option<Alert> {
        match out {
            Err(e) if !manual => eprintln!("updating {} from main: {e}", cwd.display()),
            Ok(Outcome::Failed { error, .. }) if !manual => {
                eprintln!("updating {} from main: {error}", cwd.display())
            }
            _ => {}
        }
        let changed = out.as_ref().is_ok_and(|o| self.main_sync.note(key, o));
        if changed {
            self.restate_worktree(key);
        }
        cx.notify();
        self.say(key, cwd, describe(out, manual), manual)
    }

    fn apply_push(
        &mut self,
        key: &Path,
        cwd: &Path,
        branch: &str,
        pushed: &Result<Result<(), NotPushed>, String>,
        manual: bool,
        cx: &mut Context<Self>,
    ) -> Option<Alert> {
        if matches!(pushed, Ok(Ok(())))
            && let Some(info) = self.workspace.worktrees().info(cwd)
        {
            // The pull request's head moved: read it again.
            let repo = info.project_key.clone();
            self.notifications
                .prs_mut()
                .mark_stale(&repo, branch, Instant::now());
            self.refresh_prs(cx);
        }
        if let Err(e) = pushed {
            eprintln!("pushing {branch} after merging main: {e}");
        }
        cx.notify();
        self.say(key, cwd, describe_push(branch, pushed, manual), manual)
    }

    /// A line in the open task's transcript, or else an alert when the user
    /// asked.
    fn say(&mut self, key: &Path, cwd: &Path, line: Option<String>, manual: bool) -> Option<Alert> {
        let line = line?;
        let open = self
            .workspace
            .worktrees()
            .info(&self.conv().cwd)
            .is_some_and(|f| f.key == key);
        if open {
            self.conv_mut().items.push(Item::Notice(line));
            return None;
        }
        manual.then(|| {
            (
                format!("Update from main · {}", sidebar::folder_name(cwd)),
                line,
            )
        })
    }

    /// The tasks whose folder is the worktree `key`.
    fn task_ids_in(&self, key: &Path) -> Vec<String> {
        let mut seen = HashSet::new();
        self.conversations()
            .map(|c| (c.session_id.as_str(), c.cwd.as_path()))
            .chain(
                self.workspace
                    .sessions()
                    .iter()
                    .map(|m| (m.id.as_str(), m.cwd.as_path())),
            )
            .filter(|(id, cwd)| {
                seen.insert(*id)
                    && self
                        .workspace
                        .worktrees()
                        .info(cwd)
                        .is_some_and(|f| f.key == key)
            })
            .map(|(id, _)| id.to_string())
            .collect()
    }

    /// "Update from main" for the task in `cwd`: fetches, then merges main
    /// in now, setting or no setting, and says how it went. Waits for no
    /// automatic pass: while one runs in the project, it says so.
    pub(crate) fn update_from_main(
        &mut self,
        cwd: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(info) = self.workspace.worktrees().info(&cwd) else {
            return;
        };
        let (key, repo) = (info.key.clone(), info.project_key.clone());
        if !self.idle_task(&key, &cwd) {
            return;
        }
        if self.main_sync.repo_busy(&repo) {
            style::open_alert(
                window,
                cx,
                "Update from main",
                "agentex is updating this project's tasks from main right now; try again in a moment.",
            );
            return;
        }
        self.main_sync.set_busy(&repo);
        let opts = Options {
            fetch: true,
            retry: true,
        };
        let queue = VecDeque::from([(key, cwd)]);
        self.next_update(repo, queue, opts, Some(window.window_handle()), cx);
    }

    /// Whether the open conversation is the local chat of `repo`.
    fn local_chat_open(&self, repo: &Path) -> bool {
        self.workspace
            .worktrees()
            .info(&self.conv().cwd)
            .is_some_and(|f| f.key == repo)
    }

    /// Why the open local chat's main checkout was left behind, if it was.
    pub(crate) fn main_held(&self) -> Option<&MainHeld> {
        let info = self.workspace.worktrees().info(&self.conv().cwd)?;
        self.main_sync.held(&info.key)
    }

    /// Whether the open local chat's main checkout is being synced.
    pub(crate) fn syncing_main(&self) -> bool {
        self.workspace
            .worktrees()
            .info(&self.conv().cwd)
            .is_some_and(|f| f.linked.is_none() && self.main_sync.updating(&f.key))
    }

    /// The Sync button in the local chat's header: fetches and fast-forwards
    /// the main checkout now (`--ff-only`; never forced, stashed or rebased),
    /// setting or no setting. A skip shows in the header.
    pub(crate) fn sync_main_now(&mut self, cx: &mut Context<Self>) {
        let Some(info) = self.workspace.worktrees().info(&self.conv().cwd) else {
            return;
        };
        if info.linked.is_some() || self.main_sync.updating(&info.key) {
            return;
        }
        let (repo, dir) = (info.key.clone(), info.project_cwd.clone());
        self.main_sync.updating.insert(repo.clone());
        cx.notify();
        let sync_dir = dir.clone();
        let synced = cx
            .background_executor()
            .spawn(async move { keep::sync_main(&sync_dir, true) });
        cx.spawn(async move |this, cx| {
            let out = synced.await;
            let _ = this.update(cx, |this, cx| {
                this.main_sync.updating.remove(&repo);
                this.main_sync.note_main(&repo, &out);
                if this.local_chat_open(&repo) {
                    if let Ok(MainOutcome::Updated { branch, base, .. }) = &out {
                        this.conv_mut()
                            .items
                            .push(Item::Notice(format!("Fast-forwarded {branch} to {base}.")));
                    }
                    this.refresh_git_header(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// After a turn ends in `token`'s conversation: if the automatic sync of
    /// its project's main checkout waited for it, try again now.
    pub(crate) fn retry_main_sync_after_turn(&mut self, token: u64, cx: &mut Context<Self>) {
        let Some(cwd) = self.conversations.get(&token).map(|c| c.cwd.clone()) else {
            return;
        };
        let Some(repo) = self
            .workspace
            .worktrees()
            .info(&cwd)
            .map(|f| f.project_key.clone())
        else {
            return;
        };
        self.retry_main_sync(&repo, cx);
    }

    /// Runs the automatic pass for `repo` again when its sync waited for the
    /// local chat and nothing works there any more.
    fn retry_main_sync(&mut self, repo: &Path, cx: &mut Context<Self>) {
        if !self.main_sync.waiting.contains(repo)
            || !self.config.keep_tasks_current
            || self.main_sync.repo_busy(repo)
        {
            return;
        }
        let Some(dir) = self.project_repos().remove(repo) else {
            return;
        };
        if self.folder_busy(&dir) || self.ending.contains(&dir) {
            return;
        }
        self.main_sync.waiting.remove(repo);
        self.main_sync.mark_due(repo);
        self.refresh_main(cx);
    }

    /// Reads, off the UI thread, whether each task flagged as blocked by
    /// main still is: its agent (or the user) may have resolved it, in a
    /// parked conversation or outside the app.
    fn recheck_main_trouble(&mut self, cx: &mut Context<Self>) {
        let flagged: Vec<(PathBuf, PathBuf)> = self
            .task_worktrees()
            .into_values()
            .flat_map(|(_, tasks)| tasks)
            .filter(|(key, _)| {
                self.main_sync.trouble.contains_key(key) && !self.main_sync.updating(key)
            })
            .collect();
        if flagged.is_empty() {
            return;
        }
        let read = cx.background_executor().spawn(async move {
            flagged
                .into_iter()
                .map(|(key, cwd)| {
                    let found = keep::trouble(&cwd);
                    (key, found)
                })
                .collect::<Vec<_>>()
        });
        cx.spawn(async move |this, cx| {
            let found = read.await;
            let _ = this.update(cx, |this, cx| {
                for (key, t) in found {
                    if this.main_sync.updating(&key) {
                        continue;
                    }
                    if this.main_sync.set_trouble(&key, t) {
                        this.restate_worktree(&key);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// After a turn in a task worktree that main blocked: whether the agent
    /// resolved it, read off the UI thread. Until the read lands the task
    /// isn't shown as blocked, so the turn's own restate rings no stale
    /// "Blocked"; it is restated once the read is in.
    pub(crate) fn recheck_main_trouble_after_turn(&mut self, token: u64, cx: &mut Context<Self>) {
        let Some(cwd) = self.conversations.get(&token).map(|c| c.cwd.clone()) else {
            return;
        };
        let Some(key) = self.workspace.worktrees().info(&cwd).map(|f| f.key.clone()) else {
            return;
        };
        if self.main_sync.trouble(&key).is_none() || self.main_sync.updating(&key) {
            return;
        }
        self.main_sync.set_rechecking(&key, true);
        let read = cx
            .background_executor()
            .spawn(async move { keep::trouble(&cwd) });
        cx.spawn(async move |this, cx| {
            let found = read.await;
            let _ = this.update(cx, |this, cx| {
                this.main_sync.set_rechecking(&key, false);
                this.main_sync.set_trouble(&key, found);
                // Shown or not, it was hidden meanwhile: restate.
                this.restate_worktree(&key);
                cx.notify();
            });
        })
        .detach();
    }
}

/// Opens `alert` in the window that asked, if any.
fn open_alert(window: Option<AnyWindowHandle>, alert: Option<Alert>, cx: &mut AsyncApp) {
    let (Some(window), Some((title, line))) = (window, alert) else {
        return;
    };
    let _ = cx.update_window(window, |_, window, cx| {
        style::open_alert(window, cx, title, line);
    });
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Instant;

    use agentex_core::keep_current::{MainOutcome, MainSkip, NotPushed, Outcome, Skip, Trouble};

    use super::{MAIN_EVERY, MainHeld, MainSync, describe, describe_push};

    fn conflict() -> Outcome {
        Outcome::Conflict {
            branch: "b".into(),
            base: "origin/main".into(),
            files: vec!["a.rs".into()],
        }
    }

    fn broken() -> Outcome {
        Outcome::Broken {
            branch: "b".into(),
            base: "origin/main".into(),
            error: "CONFLICT".into(),
        }
    }

    fn updated() -> Outcome {
        Outcome::Updated {
            branch: "b".into(),
            base: "origin/main".into(),
            merge_commit: true,
            from: "abc".into(),
            merge: "def".into(),
        }
    }

    #[test]
    fn a_conflict_holds_until_the_branch_is_current() {
        let key = Path::new("/wt");
        let mut s = MainSync::default();
        assert!(s.note(key, &conflict()));
        assert_eq!(
            s.trouble(key),
            Some(&Trouble::Conflict(vec!["a.rs".into()]))
        );
        // Dirty, mid-merge or refused says nothing new.
        assert!(!s.note(key, &Outcome::Skipped(Skip::Dirty)));
        assert!(!s.note(key, &Outcome::Skipped(Skip::InProgress)));
        assert!(s.trouble(key).is_some());
        assert!(s.note(key, &Outcome::Current));
        assert!(s.trouble(key).is_none());
        assert!(!s.note(key, &updated()));
        s.note(key, &conflict());
        assert!(s.note(key, &updated()));
        assert!(s.trouble(key).is_none());
        // A read that finds it resolved clears it too.
        s.note(key, &conflict());
        assert!(s.set_trouble(key, None));
        assert!(!s.set_trouble(key, None));
    }

    #[test]
    fn a_merge_that_could_not_be_undone_blocks_and_always_speaks() {
        let key = Path::new("/wt");
        let mut s = MainSync::default();
        assert!(s.note(key, &broken()));
        assert_eq!(s.trouble(key), Some(&Trouble::Broken));
        // Said in automatic mode too, not only when asked.
        let line = describe(&Ok(broken()), false).unwrap();
        assert!(line.contains("couldn't be undone"), "{line}");
        // Still mid-merge on the next pass: still blocked.
        assert!(!s.note(key, &broken()));
        assert!(!s.note(key, &Outcome::Skipped(Skip::InProgress)));
        assert!(s.note(key, &Outcome::Current));
    }

    #[test]
    fn a_blocked_task_is_not_shown_blocked_while_read_again() {
        let key = Path::new("/wt");
        let mut s = MainSync::default();
        s.note(key, &conflict());
        s.rechecking.insert(key.into());
        assert_eq!(s.trouble(key), None);
        s.rechecking.remove(key);
        assert!(s.trouble(key).is_some());
    }

    #[test]
    fn a_prompt_waits_while_its_worktree_is_merged_into() {
        let (key, other) = (Path::new("/wt"), Path::new("/other"));
        let mut s = MainSync::default();
        assert_eq!(s.blocks_submit(key), None);
        s.updating.insert(key.into());
        assert!(s.blocks_submit(key).is_some());
        assert_eq!(s.blocks_submit(other), None, "only that task");
        s.updating.remove(key);
        assert_eq!(s.blocks_submit(key), None);
    }

    #[test]
    fn main_is_looked_at_sparingly_and_one_update_at_a_time() {
        let repo = Path::new("/r");
        let t0 = Instant::now();
        let mut s = MainSync::default();
        assert!(s.due(repo, t0));
        s.set_busy(repo);
        assert!(!s.due(repo, t0), "one look at a time");
        assert!(s.repo_busy(repo), "an Update from main waits too");
        s.repos.insert(repo.into(), (Some(t0), false));
        assert!(!s.repo_busy(repo));
        assert!(!s.due(repo, t0 + MAIN_EVERY / 2));
        assert!(s.due(repo, t0 + MAIN_EVERY));
        // Marking due forces an immediate check once idle, not while busy.
        s.repos.insert(repo.into(), (Some(t0), false));
        assert!(!s.due(repo, t0 + MAIN_EVERY / 2));
        s.mark_due(repo);
        assert!(s.due(repo, t0 + MAIN_EVERY / 2));
        s.set_busy(repo);
        s.mark_due(repo);
        assert!(!s.due(repo, t0 + MAIN_EVERY / 2));
    }

    #[test]
    fn automatic_updates_only_speak_when_something_happened() {
        assert!(
            describe(&Ok(updated()), false)
                .unwrap()
                .contains("Merged origin/main into b")
        );
        assert!(describe(&Ok(conflict()), false).unwrap().contains("a.rs"));
        assert_eq!(describe(&Ok(Outcome::Current), false), None);
        assert_eq!(describe(&Ok(Outcome::Skipped(Skip::Dirty)), false), None);
        assert_eq!(describe(&Err("offline".into()), false), None);
        assert!(
            describe(&Ok(Outcome::Skipped(Skip::Dirty)), true)
                .unwrap()
                .contains("uncommitted")
        );
        assert!(
            describe(&Err("offline".into()), true)
                .unwrap()
                .contains("offline")
        );
        assert!(describe_push("b", &Ok(Ok(())), false).is_some());
        assert_eq!(describe_push("b", &Ok(Err(NotPushed::Gone)), false), None);
        assert!(
            describe_push("b", &Ok(Err(NotPushed::Elsewhere)), false)
                .unwrap()
                .contains("not pushed yet")
        );
    }

    #[test]
    fn why_main_was_left_behind_is_kept_until_it_is_current() {
        let repo = Path::new("/r");
        let mut s = MainSync::default();
        assert_eq!(s.held(repo), None);
        s.note_main(repo, &Ok(MainOutcome::Skipped(MainSkip::Dirty)));
        assert_eq!(s.held(repo), Some(&MainHeld::Skipped(MainSkip::Dirty)));
        s.note_main(repo, &Err("offline".into()));
        assert_eq!(s.held(repo), Some(&MainHeld::Failed("offline".into())));
        s.note_main(repo, &Ok(MainOutcome::Current));
        assert_eq!(s.held(repo), None);
        s.note_main(repo, &Ok(MainOutcome::Skipped(MainSkip::Diverged)));
        s.note_main(
            repo,
            &Ok(MainOutcome::Updated {
                branch: "main".into(),
                base: "origin/main".into(),
                from: None,
                to: "abc".into(),
            }),
        );
        assert_eq!(s.held(repo), None);
        assert_eq!(s.held(Path::new("/other")), None);
    }

    #[test]
    fn a_sync_skipped_for_a_busy_local_chat_waits_for_its_turn() {
        let repo = Path::new("/r");
        let mut s = MainSync::default();
        s.note_busy(repo);
        assert_eq!(s.held(repo), Some(&MainHeld::Busy));
        assert!(s.waiting.contains(repo));
        // Any sync that runs answers it, the retry or the Sync button.
        s.note_main(repo, &Ok(MainOutcome::Skipped(MainSkip::InProgress)));
        assert!(!s.waiting.contains(repo));
        assert_eq!(s.held(repo), Some(&MainHeld::Skipped(MainSkip::InProgress)));
    }

    #[test]
    fn the_header_says_why_in_one_short_line() {
        let line = |h: MainHeld| h.describe("main");
        assert_eq!(
            line(MainHeld::Skipped(MainSkip::Dirty)),
            "Uncommitted changes in tracked files"
        );
        assert_eq!(
            line(MainHeld::Skipped(MainSkip::Diverged)),
            "main has diverged from origin; can't fast-forward"
        );
        assert_eq!(
            MainHeld::Skipped(MainSkip::NotDefaultBranch).describe("feature"),
            "feature isn't the default branch"
        );
        assert_eq!(
            line(MainHeld::Skipped(MainSkip::InProgress)),
            "A merge or rebase is under way"
        );
        assert!(line(MainHeld::Busy).contains("turn"));
        assert_eq!(
            line(MainHeld::Failed("\nfatal: unable to access\nmore".into())),
            "Couldn't sync: fatal: unable to access"
        );
    }
}
