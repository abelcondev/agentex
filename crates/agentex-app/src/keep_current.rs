//! Keeping tasks current with main. Every few minutes the app asks each
//! repository with task worktrees whether origin's main moved (a cheap
//! `git ls-remote`, then a fetch only when it did), and merges main into
//! every task branch that is idle: nothing runs or waits there, nothing is
//! uncommitted. A branch with an open pull request is pushed too, so its
//! checks run on the merge. A conflict is undone at once and the task shows
//! as blocked ("conflicts with main") until its agent merges and resolves
//! it; the agent hears about either at its next turn, through
//! `agentex_core::keep_current`'s reminder, in both engines.
//!
//! On by default (`keep_tasks_current` in the config, Settings › Agents):
//! the merge never rewrites history and only touches branches agentex made
//! for a task. "Update from main" in a task's menu does the same at once,
//! with the setting on or off.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use agentex_core::keep_current::{self as keep, Options, Outcome, Skip};
use gpui_kit::component::WindowExt as _;

use super::*;

/// How often each repository's main is looked at.
pub(crate) const MAIN_EVERY: Duration = Duration::from_secs(180);

/// What the app knows of task branches and main.
#[derive(Default)]
pub(crate) struct MainSync {
    /// Per repository: when main was last looked at, and whether a look is
    /// under way.
    repos: HashMap<PathBuf, (Option<Instant>, bool)>,
    /// Task worktrees (by folder key) whose branch conflicts with main, and
    /// the conflicting files.
    conflicts: HashMap<PathBuf, Vec<String>>,
    /// Task worktrees whose branch agentex last brought up to date, and from
    /// what (`origin/main`).
    updated: HashMap<PathBuf, String>,
    /// Task worktrees being updated now.
    updating: HashSet<PathBuf>,
}

impl MainSync {
    fn due(&self, repo: &Path, now: Instant) -> bool {
        match self.repos.get(repo) {
            None | Some((None, false)) => true,
            Some((_, true)) => false,
            Some((Some(at), false)) => now.duration_since(*at) >= MAIN_EVERY,
        }
    }

    pub(crate) fn conflict(&self, key: &Path) -> Option<&[String]> {
        self.conflicts.get(key).map(Vec::as_slice)
    }

    pub(crate) fn updating(&self, key: &Path) -> bool {
        self.updating.contains(key)
    }

    /// Notes what an update found; returns whether the conflict flag changed.
    fn note(&mut self, key: &Path, outcome: &Outcome) -> bool {
        let had = self.conflicts.contains_key(key);
        match outcome {
            Outcome::Conflict { files, .. } => {
                self.updated.remove(key);
                self.conflicts.insert(key.to_path_buf(), files.clone());
            }
            Outcome::Updated { base, .. } => {
                self.conflicts.remove(key);
                self.updated.insert(key.to_path_buf(), base.clone());
            }
            Outcome::Current | Outcome::Skipped(Skip::Merged | Skip::NotTask) => {
                self.conflicts.remove(key);
            }
            // Dirty or mid-merge: whatever was known still holds.
            Outcome::Skipped(_) => {}
        }
        had != self.conflicts.contains_key(key)
    }
}

/// One task worktree to update: its folder key and path, and whether to push.
struct Job {
    key: PathBuf,
    cwd: PathBuf,
    push: bool,
}

/// A line about an update for the task's transcript, or `None` when there
/// is nothing to say.
fn describe(outcome: &Result<Outcome, String>, manual: bool) -> Option<String> {
    match outcome {
        Ok(Outcome::Updated {
            branch,
            base,
            merge_commit,
            pushed,
        }) => {
            let how = if *merge_commit {
                format!("Merged {base} into {branch}")
            } else {
                format!("Brought {branch} up to {base} (fast-forward)")
            };
            let push = match pushed {
                Some(Ok(())) => " and pushed it".to_string(),
                Some(Err(e)) => format!("; pushing it failed ({e})"),
                None => String::new(),
            };
            Some(format!(
                "{how}{push}. The agent is told at its next turn to run the checks."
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
        Ok(Outcome::Current) => manual.then(|| "Already up to date with main.".into()),
        Ok(Outcome::Skipped(skip)) => {
            manual.then(|| format!("Not updated from main: {}.", skip.describe()))
        }
        Err(e) => manual.then(|| format!("Couldn't update from main: {e}")),
    }
}

impl AgentexApp {
    /// Whether the task in `cwd` conflicts with main, as last found.
    pub(crate) fn main_conflict(&self, cwd: &Path) -> Option<&[String]> {
        let key = &self.worktrees.info(cwd)?.key;
        self.main_sync.conflict(key)
    }

    /// What the hover card says of a task's branch and main when nothing
    /// else is to say.
    pub(crate) fn main_note(&self, cwd: &Path) -> Option<String> {
        let key = &self.worktrees.info(cwd)?.key;
        let base = self.main_sync.updated.get(key)?;
        Some(format!("{base} merged in by agentex"))
    }

    /// Whether "Update from main" is running for the task in `cwd`.
    pub(crate) fn updating_from_main(&self, cwd: &Path) -> bool {
        self.worktrees
            .info(cwd)
            .is_some_and(|f| self.main_sync.updating(&f.key))
    }

    /// Every task worktree on disk the app knows, by repository: where to
    /// run git for the repository, and each worktree's key and folder.
    fn task_worktrees(&self) -> HashMap<PathBuf, (PathBuf, Vec<(PathBuf, PathBuf)>)> {
        let mut out: HashMap<PathBuf, (PathBuf, Vec<(PathBuf, PathBuf)>)> = HashMap::new();
        let mut seen = HashSet::new();
        let cwds = std::iter::once(self.cwd.clone())
            .chain(self.parked.iter().map(|c| c.cwd.clone()))
            .chain(self.sessions.iter().map(|m| m.cwd.clone()));
        for cwd in cwds {
            let Some(info) = self.worktrees.info(&cwd) else {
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
    /// there and no End task or update is under way.
    fn idle_task(&self, key: &Path, cwd: &Path) -> bool {
        !self.folder_busy(cwd) && !self.ending.contains(cwd) && !self.main_sync.updating(key)
    }

    /// Looks at main in each repository with task worktrees when due (every
    /// [`MAIN_EVERY`]), then updates the idle ones. Off with the setting.
    pub(crate) fn refresh_main(&mut self, cx: &mut Context<Self>) {
        if !self.config.keep_tasks_current {
            return;
        }
        let now = Instant::now();
        for (repo, (dir, _)) in self.task_worktrees() {
            if !dir.is_dir() || !self.main_sync.due(&repo, now) {
                continue;
            }
            self.main_sync.repos.entry(repo.clone()).or_default().1 = true;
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
                    // Who is idle is decided now, after the fetch, so the
                    // window for a turn to start under the merge is short.
                    let jobs: Vec<Job> = this
                        .task_worktrees()
                        .remove(&repo)
                        .map(|(_, tasks)| tasks)
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|(key, cwd)| this.idle_task(key, cwd))
                        .map(|(key, cwd)| Job {
                            push: this.has_open_pr(&cwd),
                            key,
                            cwd,
                        })
                        .collect();
                    let work = this.start_updates(jobs, Options::default(), cx);
                    cx.spawn(async move |this, cx| {
                        let done = work.await;
                        let _ =
                            this.update(cx, |this, cx| this.finish_updates(repo, done, None, cx));
                    })
                    .detach();
                });
            })
            .detach();
        }
    }

    /// Updates `jobs` one after another off the UI thread (they share the
    /// repository's config); [`Self::finish_updates`] notes the outcomes.
    fn start_updates(
        &mut self,
        jobs: Vec<Job>,
        opts: Options,
        cx: &mut Context<Self>,
    ) -> Task<Vec<(Job, Result<Outcome, String>)>> {
        for job in &jobs {
            self.main_sync.updating.insert(job.key.clone());
        }
        cx.notify();
        cx.background_executor().spawn(async move {
            jobs.into_iter()
                .map(|job| {
                    let opts = Options {
                        push: job.push,
                        ..opts
                    };
                    let out = keep::update(&job.cwd, opts);
                    (job, out)
                })
                .collect()
        })
    }

    /// Notes what [`Self::start_updates`] did in `repo`. With `window`, the
    /// user asked: they hear how it went even when nothing happened.
    fn finish_updates(
        &mut self,
        repo: PathBuf,
        done: Vec<(Job, Result<Outcome, String>)>,
        mut window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        self.main_sync
            .repos
            .insert(repo, (Some(Instant::now()), false));
        for (job, out) in done {
            self.apply_update(&job, out, window.as_deref_mut(), cx);
        }
        cx.notify();
    }

    fn apply_update(
        &mut self,
        job: &Job,
        out: Result<Outcome, String>,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        self.main_sync.updating.remove(&job.key);
        let manual = window.is_some();
        if let Err(e) = &out
            && !manual
        {
            eprintln!("updating {} from main: {e}", job.cwd.display());
        }
        let flag_changed = out.as_ref().is_ok_and(|o| self.main_sync.note(&job.key, o));
        if let Ok(Outcome::Updated {
            branch,
            pushed: Some(Ok(())),
            ..
        }) = &out
            && let Some(info) = self.worktrees.info(&job.cwd)
        {
            // The pull request's head moved: read it again.
            let repo = info.project_key.clone();
            self.prs.mark_stale(&repo, branch, Instant::now());
            self.refresh_prs(cx);
        }
        let open = self
            .worktrees
            .info(&self.cwd)
            .is_some_and(|f| f.key == job.key);
        match (describe(&out, manual), window) {
            (Some(line), _) if open => self.items.push(Item::Notice(line)),
            (Some(line), Some(window)) => {
                let mark = self.dialog_top.next();
                let title = format!("Update from main · {}", sidebar::folder_name(&job.cwd));
                window.open_alert_dialog(cx, move |alert, _, _| {
                    mark.mark();
                    alert.title(title.clone()).description(line.clone())
                });
            }
            _ => {}
        }
        if flag_changed {
            for id in self.task_ids_in(&job.key) {
                let open = id == self.session_id;
                self.note_status(&id, open, false);
            }
        }
    }

    /// The tasks whose folder is the worktree `key`.
    fn task_ids_in(&self, key: &Path) -> Vec<String> {
        let mut seen = HashSet::new();
        std::iter::once((self.session_id.as_str(), self.cwd.as_path()))
            .chain(
                self.parked
                    .iter()
                    .map(|c| (c.session_id.as_str(), c.cwd.as_path())),
            )
            .chain(
                self.sessions
                    .iter()
                    .map(|m| (m.id.as_str(), m.cwd.as_path())),
            )
            .filter(|(id, cwd)| {
                seen.insert(*id) && self.worktrees.info(cwd).is_some_and(|f| f.key == key)
            })
            .map(|(id, _)| id.to_string())
            .collect()
    }

    /// "Update from main" for the task in `cwd`: fetches, then merges main
    /// in now, setting or no setting, and says how it went.
    pub(crate) fn update_from_main(
        &mut self,
        cwd: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(info) = self.worktrees.info(&cwd) else {
            return;
        };
        let (key, repo) = (info.key.clone(), info.project_key.clone());
        if !self.idle_task(&key, &cwd) {
            return;
        }
        let job = Job {
            push: self.has_open_pr(&cwd),
            key,
            cwd,
        };
        let opts = Options {
            fetch: true,
            retry: true,
            ..Options::default()
        };
        let work = self.start_updates(vec![job], opts, cx);
        cx.spawn_in(window, async move |this, cx| {
            let done = work.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.finish_updates(repo, done, Some(window), cx)
            });
        })
        .detach();
    }

    /// After a turn in a task worktree that conflicted with main: whether
    /// the agent resolved it, without fetching.
    pub(crate) fn recheck_main_conflict(&mut self, cx: &mut Context<Self>) {
        let Some(info) = self.worktrees.info(&self.cwd) else {
            return;
        };
        if self.main_sync.conflict(&info.key).is_none() {
            return;
        }
        let key = info.key.clone();
        let cwd = self.cwd.clone();
        cx.spawn(async move |this, cx| {
            let dir = cwd.clone();
            let still = cx
                .background_executor()
                .spawn(async move { keep::conflict(&dir) })
                .await;
            let _ = this.update(cx, |this, cx| {
                let changed = match still {
                    Some(files) => {
                        this.main_sync.conflicts.insert(key.clone(), files);
                        false
                    }
                    None => this.main_sync.conflicts.remove(&key).is_some(),
                };
                if changed {
                    for id in this.task_ids_in(&key) {
                        let open = id == this.session_id;
                        this.note_status(&id, open, false);
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Instant;

    use agentex_core::keep_current::{Outcome, Skip};

    use super::{MAIN_EVERY, MainSync, describe};

    fn conflict() -> Outcome {
        Outcome::Conflict {
            branch: "b".into(),
            base: "origin/main".into(),
            files: vec!["a.rs".into()],
        }
    }

    fn updated() -> Outcome {
        Outcome::Updated {
            branch: "b".into(),
            base: "origin/main".into(),
            merge_commit: true,
            pushed: None,
        }
    }

    #[test]
    fn a_conflict_holds_until_the_branch_is_current() {
        let key = Path::new("/wt");
        let mut s = MainSync::default();
        assert!(s.note(key, &conflict()));
        assert_eq!(s.conflict(key), Some(&["a.rs".to_string()][..]));
        // Dirty or mid-merge says nothing new.
        assert!(!s.note(key, &Outcome::Skipped(Skip::Dirty)));
        assert!(!s.note(key, &Outcome::Skipped(Skip::InProgress)));
        assert!(s.conflict(key).is_some());
        assert!(s.note(key, &Outcome::Current));
        assert!(s.conflict(key).is_none());
        assert!(!s.note(key, &updated()));
        assert_eq!(s.updated.get(key).map(String::as_str), Some("origin/main"));
        s.note(key, &conflict());
        assert!(s.note(key, &updated()));
        assert!(s.conflict(key).is_none());
    }

    #[test]
    fn main_is_looked_at_sparingly() {
        let repo = Path::new("/r");
        let t0 = Instant::now();
        let mut s = MainSync::default();
        assert!(s.due(repo, t0));
        s.repos.insert(repo.into(), (None, true));
        assert!(!s.due(repo, t0), "one look at a time");
        s.repos.insert(repo.into(), (Some(t0), false));
        assert!(!s.due(repo, t0 + MAIN_EVERY / 2));
        assert!(s.due(repo, t0 + MAIN_EVERY));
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
    }
}
