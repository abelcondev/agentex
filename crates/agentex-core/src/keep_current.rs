//! Keeping task branches and clean main checkouts current with main. When
//! the remote's default branch moves (a pull request merged), a clean main
//! checkout on the default branch is fast-forwarded (`--ff-only`, see
//! [`sync_main`]), and each idle task branch gets main merged in, so the
//! task's own pull request stays easy to merge. A merge never rewrites
//! history: no rebase, no force push. A conflict is undone at once, leaving
//! the worktree as it was, and goes to the task's own agent, which has the
//! context to resolve it.
//!
//! Only branches agentex made for a task (see [`crate::worktree::create`])
//! are touched, in their own linked worktree, and only when nothing is
//! uncommitted there and no merge or rebase is under way. Whether the task's
//! agent is running is the caller's to know: the app skips those.
//!
//! Merging ([`update`]) and pushing ([`push`]) are separate steps, so the
//! caller can give the worktree back before the network round trip.
//!
//! What happened is kept in the branch's git config, so the agent's next
//! turn, in either engine and in the app or the CLI, gets a reminder: see
//! [`take_reminder`].

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::prompt::REMINDER_TAG;
use crate::worktree::{
    FETCH_TIMEOUT, base_ref, git, git_for, git_ok, has_origin, head_of, is_main_checkout,
    is_merged, ref_exists, task_key,
};

/// The git config key that remembers the last update of a task branch:
/// `merged <base> <head>[ pushed]`, `conflict <base>[ told]`,
/// `broken <base>[ told]` (a merge that could not be undone), or
/// `failed <base>` (a merge git refused for another reason).
fn state_key(branch: &str) -> String {
    format!("branch.{branch}.agentex-main")
}

/// The files that conflicted, one value each.
fn files_key(branch: &str) -> String {
    format!("branch.{branch}.agentex-main-files")
}

/// Why a worktree was left alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Skip {
    /// The project's own checkout, a detached checkout, or a branch agentex
    /// didn't make for a task.
    NotTask,
    /// Uncommitted changes, untracked files included.
    Dirty,
    /// A merge, rebase, cherry-pick, revert or bisect is under way.
    InProgress,
    /// No `origin` with a default branch to follow.
    NoBase,
    /// The branch's work is already in main (squash-merged): nothing to keep
    /// current.
    Merged,
}

impl Skip {
    pub fn describe(self) -> &'static str {
        match self {
            Skip::NotTask => "not a task branch agentex made",
            Skip::Dirty => "it has uncommitted changes",
            Skip::InProgress => "a merge or rebase is under way there",
            Skip::NoBase => "origin has no main branch to follow",
            Skip::Merged => "its work is already in main",
        }
    }
}

/// What [`update`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The branch already has everything in main.
    Current,
    Updated {
        branch: String,
        /// What was merged in, e.g. `origin/main`.
        base: String,
        /// False for a fast-forward: the branch had no commits of its own.
        merge_commit: bool,
        /// The branch's commit before the merge: [`push`] pushes only while
        /// the remote branch is exactly there.
        from: String,
        /// The commit the merge made (main itself for a fast-forward): what
        /// [`push`] pushes, never the branch's later tip.
        merge: String,
    },
    /// Merging conflicts; the merge was undone.
    Conflict {
        branch: String,
        base: String,
        files: Vec<String>,
    },
    /// A merge failed and could not be undone: the worktree may be left
    /// mid-merge. The agent is told to look at it.
    Broken {
        branch: String,
        base: String,
        error: String,
    },
    /// git refused the merge for a reason other than a conflict (no
    /// identity, say); not tried again for the same main commit.
    Failed {
        branch: String,
        base: String,
        error: String,
    },
    Skipped(Skip),
}

/// How [`update`] goes about it.
#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    /// Fetch origin first (the app fetches once per repository instead).
    pub fetch: bool,
    /// Try again a merge that conflicted or failed with this same main
    /// commit.
    pub retry: bool,
}

/// What git leaves behind while one of these is under way.
const IN_PROGRESS: [&str; 7] = [
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "BISECT_LOG",
    "rebase-merge",
    "rebase-apply",
    "sequencer",
];

fn in_progress(path: &Path) -> bool {
    IN_PROGRESS.iter().any(|name| {
        git(
            path,
            &["rev-parse", "--path-format=absolute", "--git-path", name],
        )
        .is_ok_and(|p| Path::new(p.trim()).exists())
    })
}

/// `git status --porcelain` with untracked files; ignored files don't count.
fn status(path: &Path) -> Result<String, String> {
    git(path, &["status", "--porcelain", "--untracked-files=normal"])
}

/// Whether any tracked file has staged or unstaged changes.
fn tracked_dirty(path: &Path) -> Result<bool, String> {
    Ok(
        !git(path, &["status", "--porcelain", "--untracked-files=no"])?
            .trim()
            .is_empty(),
    )
}

/// A task worktree's folder and branch, or why it isn't one.
fn task_of(path: &Path) -> Result<Result<(PathBuf, String), Skip>, String> {
    let dirs = git(
        path,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-dir",
            "--git-common-dir",
        ],
    )
    .map_err(|_| format!("{} is not in a git repository", path.display()))?;
    let mut lines = dirs.lines();
    if lines.next() == lines.next() {
        // The project's own checkout is the user's.
        return Ok(Err(Skip::NotTask));
    }
    let top = PathBuf::from(git(path, &["rev-parse", "--show-toplevel"])?.trim());
    let Some(branch) = branch_of(&top) else {
        return Ok(Err(Skip::NotTask));
    };
    if !is_task(&top, &branch) {
        return Ok(Err(Skip::NotTask));
    }
    Ok(Ok((top, branch)))
}

fn branch_of(path: &Path) -> Option<String> {
    git(path, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .ok()
        .map(|b| b.trim().to_string())
        .filter(|b| !b.is_empty())
}

fn is_task(path: &Path, branch: &str) -> bool {
    git(path, &["config", "--get", &task_key(branch)]).is_ok_and(|v| v.trim() == "true")
}

fn rev(path: &Path, name: &str) -> Result<String, String> {
    git(path, &["rev-parse", "--verify", "--quiet", name]).map(|s| s.trim().to_string())
}

fn ancestor(path: &Path, a: &str, b: &str) -> bool {
    git_ok(path, &["merge-base", "--is-ancestor", a, b])
}

/// [`is_merged`] for a branch tip and a main tip, remembered: it writes a
/// loose object each time it looks for a squash merge.
fn merged_cached(path: &Path, head: &str, base: &str) -> bool {
    static CACHE: Mutex<Option<HashMap<(String, String), bool>>> = Mutex::new(None);
    let key = (head.to_string(), base.to_string());
    if let Some(hit) = CACHE
        .lock()
        .ok()
        .and_then(|c| c.as_ref().and_then(|m| m.get(&key).copied()))
    {
        return hit;
    }
    let merged = is_merged(path, base);
    if let Ok(mut c) = CACHE.lock() {
        let map = c.get_or_insert_with(HashMap::new);
        if map.len() > 512 {
            map.clear();
        }
        map.insert(key, merged);
    }
    merged
}

/// The commit `refs/heads/<name>` points at on origin now, asked of the
/// remote; `None` when it has no such branch.
fn remote_tip(dir: &Path, name: &str) -> Result<Option<String>, String> {
    let out = git_for(
        dir,
        &[
            "ls-remote",
            "--quiet",
            "origin",
            &format!("refs/heads/{name}"),
        ],
        FETCH_TIMEOUT,
    )?;
    Ok(out
        .split_whitespace()
        .next()
        .filter(|s| !s.is_empty())
        .map(String::from))
}

/// Fetches origin in `dir`'s repository when its default branch moved there
/// since the last fetch, asking the remote first (`git ls-remote`, cheaper
/// than a fetch). Returns whether it fetched.
pub fn fetch_if_moved(dir: &Path) -> Result<bool, String> {
    if !has_origin(dir) {
        return Ok(false);
    }
    let Some(base) = base_ref(dir) else {
        crate::worktree::fetch(dir)?;
        return Ok(true);
    };
    let name = base.strip_prefix("origin/").unwrap_or(&base);
    // No such branch on the remote (any more): nothing to follow, and
    // fetching every time would not change that.
    let Some(remote) = remote_tip(dir, name)? else {
        return Ok(false);
    };
    if rev(dir, &base).is_ok_and(|local| local == remote) {
        return Ok(false);
    }
    crate::worktree::fetch(dir)?;
    Ok(true)
}

/// git with no hooks and no signing: a hook (post-merge, say) or a
/// passphrase prompt nobody sees could outlast the timeout.
fn quiet_git(path: &Path, args: &[&str]) -> Result<String, String> {
    let mut all = vec![
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "commit.gpgsign=false",
    ];
    all.extend_from_slice(args);
    git(path, &all)
}

/// Brings the task branch checked out in `path` up to date with the remote's
/// default branch (as last fetched, unless [`Options::fetch`]): a
/// fast-forward when it has no commits of its own, else a merge commit. On
/// a conflict the merge is undone and the conflict remembered: it is not
/// tried again for the same main commit unless [`Options::retry`].
pub fn update(path: &Path, opts: Options) -> Result<Outcome, String> {
    let (path, branch) = match task_of(path)? {
        Ok(task) => task,
        Err(skip) => return Ok(Outcome::Skipped(skip)),
    };
    let remembered = state(&path, &branch);
    if in_progress(&path) {
        // A merge agentex couldn't undo is still there: say so again.
        if let Some(State::Broken { base, .. }) = remembered {
            return Ok(Outcome::Broken {
                branch,
                base: base_ref(&path).unwrap_or(base),
                error: "the worktree is still mid-merge".into(),
            });
        }
        return Ok(Outcome::Skipped(Skip::InProgress));
    }
    if matches!(remembered, Some(State::Broken { .. })) {
        // No merge under way any more: whoever looked at it finished or
        // undid it (changes left behind are theirs).
        clear_state(&path, &branch);
    }
    if !status(&path)?.trim().is_empty() {
        return Ok(Outcome::Skipped(Skip::Dirty));
    }
    if !has_origin(&path) {
        return Ok(Outcome::Skipped(Skip::NoBase));
    }
    if opts.fetch {
        crate::worktree::fetch(&path)?;
    }
    let Some(base) = base_ref(&path) else {
        return Ok(Outcome::Skipped(Skip::NoBase));
    };
    let base_sha = rev(&path, &base)?;
    let head = head_of(&path)?;
    if ancestor(&path, &base_sha, &head) {
        clear_trouble(&path, &branch);
        return Ok(Outcome::Current);
    }
    match state(&path, &branch) {
        Some(State::Conflict { base: at, .. }) if at == base_sha && !opts.retry => {
            return Ok(Outcome::Conflict {
                files: conflict_files(&path, &branch),
                branch,
                base,
            });
        }
        Some(State::Failed { base: at }) if at == base_sha && !opts.retry => {
            return Ok(Outcome::Failed {
                branch,
                base,
                error: "it failed before for this main commit".into(),
            });
        }
        _ => {}
    }
    let fast_forward = ancestor(&path, &head, &base_sha);
    if !fast_forward && merged_cached(&path, &head, &base_sha) {
        return Ok(Outcome::Skipped(Skip::Merged));
    }
    let message = format!("Merge {base} into {branch}");
    let merged = if fast_forward {
        quiet_git(&path, &["merge", "--ff-only", "--quiet", &base_sha])
    } else {
        // No hooks: this commit only joins what was already checked on
        // each side, and the agent is told to run the checks.
        quiet_git(
            &path,
            &[
                "merge",
                "--no-edit",
                "--no-verify",
                "--quiet",
                "-m",
                &message,
                &base_sha,
            ],
        )
    };
    if let Err(e) = merged {
        let undo = Undo {
            path: &path,
            branch: &branch,
            base: &base,
            base_sha: &base_sha,
            head: &head,
        };
        return undo.run(e, |p| {
            if git(p, &["merge", "--abort"]).is_err() {
                let _ = git(p, &["reset", "--merge"]);
            }
        });
    }
    let new_head = head_of(&path)?;
    let _ = git(&path, &["config", "--unset-all", &files_key(&branch)]);
    git(
        &path,
        &[
            "config",
            &state_key(&branch),
            &format!("merged {base_sha} {new_head}"),
        ],
    )?;
    Ok(Outcome::Updated {
        branch,
        base,
        merge_commit: !fast_forward,
        from: head,
        merge: new_head,
    })
}

/// A failed merge to undo.
struct Undo<'a> {
    path: &'a Path,
    branch: &'a str,
    base: &'a str,
    base_sha: &'a str,
    head: &'a str,
}

impl Undo<'_> {
    /// Undoes the merge with `abort`, and tells a conflict from any other
    /// failure, and both from a merge that could not be undone.
    fn run(&self, error: String, abort: impl FnOnce(&Path)) -> Result<Outcome, String> {
        let (path, branch) = (self.path, self.branch);
        let mut files = Vec::new();
        let mid_merge = git_ok(path, &["rev-parse", "--verify", "--quiet", "MERGE_HEAD"]);
        if mid_merge {
            files = git(path, &["diff", "--name-only", "--diff-filter=U"])
                .map(|out| out.lines().map(String::from).collect())
                .unwrap_or_default();
        }
        abort(path);
        let restored = head_of(path).is_ok_and(|h| h == self.head)
            && status(path).is_ok_and(|s| s.trim().is_empty())
            && !in_progress(path);
        let set = |value: String| git(path, &["config", &state_key(branch), &value]);
        if !restored {
            set(format!("broken {}", self.base_sha))?;
            return Ok(Outcome::Broken {
                branch: branch.to_string(),
                base: self.base.to_string(),
                error,
            });
        }
        if files.is_empty() {
            set(format!("failed {}", self.base_sha))?;
            return Ok(Outcome::Failed {
                branch: branch.to_string(),
                base: self.base.to_string(),
                error,
            });
        }
        let _ = git(path, &["config", "--unset-all", &files_key(branch)]);
        for f in &files {
            git(path, &["config", "--add", &files_key(branch), f])?;
        }
        set(format!("conflict {}", self.base_sha))?;
        Ok(Outcome::Conflict {
            branch: branch.to_string(),
            base: self.base.to_string(),
            files,
        })
    }
}

/// Why [`push`] didn't push.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NotPushed {
    /// origin has no such branch (any more): it isn't recreated.
    Gone,
    /// origin's branch isn't where the merge started from: pushing would
    /// send commits nobody pushed yet, or the remote moved.
    Elsewhere,
    /// The local branch no longer has the merge (reset or rewritten since):
    /// the agent's own history wins.
    Rewritten,
}

/// Pushes the merge [`update`] made (`from` and `merge` are its
/// [`Outcome::Updated`] fields) to the branch's own remote branch, only
/// while that is exactly at `from`, so the merge is the only new commit.
/// It pushes the merge commit itself, not the branch's tip (a commit made
/// since stays the agent's to push), as a plain push: it can only
/// fast-forward `from`, never rewrite the remote. Asks the remote, not the
/// last fetch.
pub fn push(
    path: &Path,
    branch: &str,
    from: &str,
    merge: &str,
) -> Result<Result<(), NotPushed>, String> {
    if !ancestor(path, merge, &format!("refs/heads/{branch}")) {
        return Ok(Err(NotPushed::Rewritten));
    }
    match remote_tip(path, branch)? {
        None => return Ok(Err(NotPushed::Gone)),
        Some(tip) if tip != from => return Ok(Err(NotPushed::Elsewhere)),
        Some(_) => {}
    }
    let refspec = format!("{merge}:refs/heads/{branch}");
    git_for(
        path,
        &["push", "--quiet", "origin", &refspec],
        FETCH_TIMEOUT,
    )?;
    // The agent's reminder says it was pushed.
    if let Some(State::Merged { base, head, .. }) = state(path, branch) {
        let _ = git(
            path,
            &[
                "config",
                &state_key(branch),
                &format!("merged {base} {head} pushed"),
            ],
        );
    }
    Ok(Ok(()))
}

/// The last update remembered for the branch.
#[derive(Clone, Debug, PartialEq, Eq)]
enum State {
    Merged {
        base: String,
        head: String,
        pushed: bool,
    },
    Conflict {
        base: String,
        told: bool,
    },
    Broken {
        base: String,
        told: bool,
    },
    Failed {
        base: String,
    },
}

fn parse_state(value: &str) -> Option<State> {
    let mut words = value.split_whitespace();
    match words.next()? {
        "merged" => Some(State::Merged {
            base: words.next()?.to_string(),
            head: words.next()?.to_string(),
            pushed: words.next() == Some("pushed"),
        }),
        "conflict" => Some(State::Conflict {
            base: words.next()?.to_string(),
            told: words.next() == Some("told"),
        }),
        "broken" => Some(State::Broken {
            base: words.next()?.to_string(),
            told: words.next() == Some("told"),
        }),
        "failed" => Some(State::Failed {
            base: words.next()?.to_string(),
        }),
        _ => None,
    }
}

fn state(path: &Path, branch: &str) -> Option<State> {
    git(path, &["config", "--get", &state_key(branch)])
        .ok()
        .and_then(|v| parse_state(&v))
}

fn conflict_files(path: &Path, branch: &str) -> Vec<String> {
    git(path, &["config", "--get-all", &files_key(branch)])
        .map(|out| out.lines().map(String::from).collect())
        .unwrap_or_default()
}

fn clear_state(path: &Path, branch: &str) {
    let _ = git(path, &["config", "--unset-all", &state_key(branch)]);
    let _ = git(path, &["config", "--unset-all", &files_key(branch)]);
}

/// Forgets a conflict or failure once the branch has main.
fn clear_trouble(path: &Path, branch: &str) {
    if matches!(
        state(path, branch),
        Some(State::Conflict { .. } | State::Failed { .. })
    ) {
        clear_state(path, branch);
    }
}

/// What blocks a task branch, as last found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Trouble {
    /// It conflicts with main in these files.
    Conflict(Vec<String>),
    /// A merge from main could not be undone there.
    Broken,
}

/// Whether the task branch checked out in `path` is blocked by main, as
/// last found: `None` when it isn't (or isn't a task). Reads only.
pub fn trouble(path: &Path) -> Option<Trouble> {
    let branch = branch_of(path)?;
    match state(path, &branch)? {
        State::Conflict { base, .. } if !ancestor(path, &base, "HEAD") => {
            Some(Trouble::Conflict(conflict_files(path, &branch)))
        }
        State::Broken { .. } if in_progress(path) => Some(Trouble::Broken),
        _ => None,
    }
}

fn short(sha: &str) -> &str {
    sha.get(..8).unwrap_or(sha)
}

/// The reminder for the next prompt in `cwd`, when its task branch was
/// updated from main since the agent's last turn, or conflicts with main
/// (or a merge from main went wrong there) and the agent wasn't told yet.
/// Each is given once: a merge's is forgotten, a conflict's kept until the
/// branch has that main commit.
pub fn take_reminder(cwd: &Path) -> Option<String> {
    let branch = branch_of(cwd)?;
    let state = state(cwd, &branch)?;
    let base = base_ref(cwd).unwrap_or_else(|| "origin/main".into());
    let mark_told = |kind: &str, at: &str| {
        let _ = git(
            cwd,
            &["config", &state_key(&branch), &format!("{kind} {at} told")],
        );
    };
    match state {
        State::Merged {
            base: at,
            head,
            pushed,
        } => {
            clear_state(cwd, &branch);
            let pushed = if pushed {
                " and pushed it, so the pull request's checks run on the merge"
            } else {
                ""
            };
            Some(format!(
                "{REMINDER_TAG}\nSince your last turn, agentex merged {base} ({}) into this branch ({branch}, now at {}){pushed}. Your work is unchanged, but code from main came in with it: before going on, run the project's checks (build, tests, linters) and fix anything the combination broke. Don't rebase or force-push this branch; merge main into it when it needs updating again.\n</system-reminder>",
                short(&at),
                short(&head),
            ))
        }
        State::Conflict { base: at, told } => {
            if ancestor(cwd, &at, "HEAD") {
                clear_state(cwd, &branch);
                return None;
            }
            if told {
                return None;
            }
            mark_told("conflict", &at);
            let files = conflict_files(cwd, &branch);
            let list = if files.is_empty() {
                String::new()
            } else {
                format!(" Conflicting files: {}.", files.join(", "))
            };
            Some(format!(
                "{REMINDER_TAG}\nmain moved: {base} is now at {}, and merging it into this branch ({branch}) conflicts.{list} agentex undid its merge attempt, so the worktree is as you left it. Before going on with anything else: fetch origin, merge {base} into this branch (`git merge {base}`; don't rebase or force-push, the branch may be pushed), resolve the conflicts keeping the intent of both sides, run the project's checks, and commit the merge (push it if the branch has a pull request). If a conflict needs a decision only the user can make, stop and ask.\n</system-reminder>",
                short(&at),
            ))
        }
        State::Broken { base: at, told } => {
            if told {
                return None;
            }
            mark_told("broken", &at);
            Some(format!(
                "{REMINDER_TAG}\nagentex tried to merge {base} ({}) into this branch ({branch}) while you were idle; the merge failed and agentex could not undo it, so the worktree may be mid-merge, with conflict markers in files. Before anything else, look at `git status`: either finish the merge (resolve the conflicts, run the project's checks, commit) or undo it with `git merge --abort`, keeping your own work. Don't rebase or force-push.\n</system-reminder>",
                short(&at),
            ))
        }
        State::Failed { .. } => None,
    }
}

/// Why a project's main checkout was left alone by [`sync_main`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MainSkip {
    /// Not a git repository's main checkout (a linked worktree, bare repo, or
    /// outside git).
    NotMain,
    /// Detached `HEAD`, or checked out on a branch other than origin's default
    /// branch.
    NotDefaultBranch,
    /// Uncommitted changes to tracked files.
    Dirty,
    /// A merge, rebase, cherry-pick, revert or bisect is under way.
    InProgress,
    /// No `origin` with a default branch to follow.
    NoBase,
    /// The local default branch diverged from `origin/<default>` and cannot be
    /// fast-forwarded.
    Diverged,
}

impl MainSkip {
    /// Why, in a few words, for the local chat's header.
    pub fn describe(self) -> &'static str {
        match self {
            MainSkip::NotMain => "not the project's main checkout",
            MainSkip::NotDefaultBranch => "not on the default branch",
            MainSkip::Dirty => "uncommitted changes in tracked files",
            MainSkip::InProgress => "a merge or rebase is under way",
            MainSkip::NoBase => "origin has no default branch to follow",
            MainSkip::Diverged => "diverged from origin; can't fast-forward",
        }
    }
}

/// How many commits `origin/<default>` has that the main checkout's `HEAD`
/// doesn't, as last fetched (no network). `None` outside a main checkout or
/// without an origin default branch.
pub fn main_behind(path: &Path) -> Option<u32> {
    if !is_main_checkout(path) {
        return None;
    }
    let base = base_ref(path)?;
    let range = format!("HEAD..{base}");
    git(path, &["rev-list", "--count", &range])
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// What [`sync_main`] did on a project's main checkout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MainOutcome {
    /// Already has everything in `origin/<default>` (equal or ahead).
    Current,
    /// Fast-forwarded the default branch to `origin/<default>`.
    Updated {
        branch: String,
        /// What was fast-forwarded to, e.g. `origin/main`.
        base: String,
        /// Previous `HEAD` commit, or `None` when the branch was unborn.
        from: Option<String>,
        /// New `HEAD` commit.
        to: String,
    },
    Skipped(MainSkip),
}

/// Fast-forwards (`--ff-only`) a project's main checkout to
/// `origin/<default-branch>` (as last fetched, unless `fetch` is true) when it
/// is safe to do so:
/// - `path` is inside the repository's main checkout,
/// - `HEAD` is on the default branch (not detached, not a feature branch),
/// - no merge, rebase, cherry-pick, revert or bisect is under way,
/// - there are no uncommitted changes to tracked files,
/// - the branch can be fast-forwarded cleanly (including from an unborn
///   branch on a newly initialized repo) without diverging or forcing.
pub fn sync_main(path: &Path, fetch: bool) -> Result<MainOutcome, String> {
    if !is_main_checkout(path) {
        return Ok(MainOutcome::Skipped(MainSkip::NotMain));
    }
    let top = PathBuf::from(git(path, &["rev-parse", "--show-toplevel"])?.trim());
    let Some(branch) = branch_of(&top) else {
        return Ok(MainOutcome::Skipped(MainSkip::NotDefaultBranch));
    };
    if in_progress(&top) {
        return Ok(MainOutcome::Skipped(MainSkip::InProgress));
    }
    if tracked_dirty(&top)? {
        return Ok(MainOutcome::Skipped(MainSkip::Dirty));
    }
    if !has_origin(&top) {
        return Ok(MainOutcome::Skipped(MainSkip::NoBase));
    }
    if fetch {
        crate::worktree::fetch(&top)?;
    }
    let Some(base) = base_ref(&top) else {
        return Ok(MainOutcome::Skipped(MainSkip::NoBase));
    };
    let default_branch = base.strip_prefix("origin/").unwrap_or(&base);
    if branch != default_branch {
        return Ok(MainOutcome::Skipped(MainSkip::NotDefaultBranch));
    }
    let base_sha = rev(&top, &base)?;
    let branch_ref = format!("refs/heads/{branch}");
    let head = if ref_exists(&top, &branch_ref) {
        Some(rev(&top, "HEAD")?)
    } else {
        None
    };
    if let Some(ref head) = head {
        if head == &base_sha || ancestor(&top, &base_sha, head) {
            return Ok(MainOutcome::Current);
        }
        if !ancestor(&top, head, &base_sha) {
            return Ok(MainOutcome::Skipped(MainSkip::Diverged));
        }
    }
    quiet_git(&top, &["merge", "--ff-only", "--quiet", &base_sha])?;
    let to = head_of(&top)?;
    Ok(MainOutcome::Updated {
        branch,
        base,
        from: head,
        to,
    })
}

/// [`take_reminder`] off the async runtime's threads.
pub async fn take_reminder_async(cwd: &Path) -> Option<String> {
    let cwd = cwd.to_path_buf();
    tokio::task::spawn_blocking(move || take_reminder(&cwd))
        .await
        .ok()
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worktree::{Created, create};
    use std::fs;
    use std::process::Command;

    /// A bare `origin`, a clone `proj`, and a second clone `other` that
    /// lands work on main the way a merged pull request would.
    struct Fixture {
        dir: PathBuf,
        proj: PathBuf,
        other: PathBuf,
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "agentex-keep-{name}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir_all(&dir).unwrap();
            let dir = fs::canonicalize(&dir).unwrap();
            run(&dir, &["init", "-q", "--bare", "-b", "main", "origin.git"]);
            run(&dir, &["clone", "-q", "origin.git", "proj"]);
            let proj = dir.join("proj");
            identity(&proj);
            commit(&proj, "README", "one\ntwo\nthree\n");
            run(&proj, &["push", "-q", "origin", "HEAD:main"]);
            run(&dir, &["clone", "-q", "origin.git", "other"]);
            let other = dir.join("other");
            identity(&other);
            Self { dir, proj, other }
        }

        fn task(&self, text: &str) -> Created {
            create(&self.proj, text, Some(&self.dir.join("wts"))).unwrap()
        }

        /// Lands a commit on origin's main and fetches it into `proj`.
        fn land(&self, file: &str, text: &str) {
            run(&self.other, &["pull", "-q", "--ff-only", "origin", "main"]);
            // A message of its own: the same change made in a task in the
            // same second would otherwise be the very same commit.
            fs::write(self.other.join(file), text).unwrap();
            run(&self.other, &["add", file]);
            run(&self.other, &["commit", "-qm", &format!("{file} (#1)")]);
            run(&self.other, &["push", "-q", "origin", "HEAD:main"]);
            run(&self.proj, &["fetch", "-q", "origin"]);
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn identity(repo: &Path) {
        run(repo, &["config", "user.name", "Test"]);
        run(repo, &["config", "user.email", "test@example.com"]);
        run(repo, &["config", "commit.gpgsign", "false"]);
    }

    fn run(cwd: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn commit(cwd: &Path, file: &str, text: &str) {
        fs::write(cwd.join(file), text).unwrap();
        run(cwd, &["add", file]);
        run(cwd, &["commit", "-qm", file]);
    }

    fn head(cwd: &Path) -> String {
        run(cwd, &["rev-parse", "HEAD"]).trim().to_string()
    }

    #[test]
    fn a_clean_merge_updates_the_branch_and_reminds_once() {
        let f = Fixture::new("clean");
        let t = f.task("Feature");
        commit(&t.path, "feature.txt", "feature\n");
        let before = head(&t.path);
        f.land("main.txt", "from main\n");

        let out = update(&t.path, Options::default()).unwrap();
        assert_eq!(
            out,
            Outcome::Updated {
                branch: "feature".into(),
                base: "origin/main".into(),
                merge_commit: true,
                from: before.clone(),
                merge: head(&t.path),
            }
        );
        // A merge commit on top of the old head: history kept, main in.
        assert!(t.path.join("main.txt").is_file());
        let parents = run(&t.path, &["rev-list", "--parents", "-n1", "HEAD"]);
        assert!(parents.contains(&before), "{parents}");
        assert!(ancestor(&t.path, "origin/main", "HEAD"));
        assert_eq!(
            update(&t.path, Options::default()).unwrap(),
            Outcome::Current
        );

        let r = take_reminder(&t.path).expect("a reminder");
        assert!(r.starts_with(REMINDER_TAG));
        assert!(
            r.contains("merged origin/main") && r.contains("checks"),
            "{r}"
        );
        assert_eq!(take_reminder(&t.path), None, "only once");
    }

    #[test]
    fn a_branch_without_commits_fast_forwards() {
        let f = Fixture::new("ff");
        let t = f.task("Fresh");
        f.land("main.txt", "from main\n");
        let out = update(&t.path, Options::default()).unwrap();
        assert!(matches!(
            out,
            Outcome::Updated {
                merge_commit: false,
                ..
            }
        ));
        assert_eq!(
            head(&t.path),
            run(&f.proj, &["rev-parse", "origin/main"]).trim()
        );
    }

    #[test]
    fn a_conflict_is_undone_flagged_and_handed_to_the_agent() {
        let f = Fixture::new("conflict");
        let t = f.task("Edit readme");
        commit(&t.path, "README", "one\nTASK\nthree\n");
        let before = head(&t.path);
        f.land("README", "one\nMAIN\nthree\n");

        let out = update(&t.path, Options::default()).unwrap();
        assert_eq!(
            out,
            Outcome::Conflict {
                branch: "edit-readme".into(),
                base: "origin/main".into(),
                files: vec!["README".into()],
            }
        );
        // The worktree is exactly as it was.
        assert_eq!(head(&t.path), before);
        assert_eq!(run(&t.path, &["status", "--porcelain"]), "");
        assert!(!in_progress(&t.path));
        assert_eq!(
            fs::read_to_string(t.path.join("README")).unwrap(),
            "one\nTASK\nthree\n"
        );
        assert_eq!(
            trouble(&t.path),
            Some(Trouble::Conflict(vec!["README".to_string()]))
        );

        // Not tried again for the same main commit; still a conflict.
        assert!(matches!(
            update(&t.path, Options::default()).unwrap(),
            Outcome::Conflict { .. }
        ));
        assert!(matches!(
            update(
                &t.path,
                Options {
                    retry: true,
                    ..Options::default()
                }
            )
            .unwrap(),
            Outcome::Conflict { .. }
        ));
        assert_eq!(head(&t.path), before);

        // The agent is told once, with the files.
        let r = take_reminder(&t.path).expect("a reminder");
        assert!(r.contains("conflicts") && r.contains("README"), "{r}");
        assert!(r.contains("don't rebase"), "{r}");
        assert_eq!(take_reminder(&t.path), None);
        assert!(trouble(&t.path).is_some(), "still flagged until resolved");

        // The agent resolves it: the flag goes.
        let merge = Command::new("git")
            .arg("-C")
            .arg(&t.path)
            .args(["merge", "-q", "origin/main"])
            .output()
            .unwrap();
        assert!(!merge.status.success());
        fs::write(t.path.join("README"), "one\nBOTH\nthree\n").unwrap();
        run(&t.path, &["add", "README"]);
        run(&t.path, &["commit", "-q", "--no-edit"]);
        assert_eq!(trouble(&t.path), None);
        assert_eq!(
            update(&t.path, Options::default()).unwrap(),
            Outcome::Current
        );
        assert_eq!(take_reminder(&t.path), None);
    }

    #[test]
    fn dirty_or_busy_worktrees_are_left_alone() {
        let f = Fixture::new("dirty");
        let t = f.task("Dirty");
        commit(&t.path, "feature.txt", "feature\n");
        f.land("main.txt", "from main\n");
        let before = head(&t.path);

        fs::write(t.path.join("scratch.txt"), "wip\n").unwrap();
        assert_eq!(
            update(&t.path, Options::default()).unwrap(),
            Outcome::Skipped(Skip::Dirty)
        );
        fs::remove_file(t.path.join("scratch.txt")).unwrap();
        fs::write(t.path.join("feature.txt"), "changed\n").unwrap();
        assert_eq!(
            update(&t.path, Options::default()).unwrap(),
            Outcome::Skipped(Skip::Dirty)
        );
        run(&t.path, &["checkout", "--", "feature.txt"]);

        // Ignored files don't count.
        fs::write(t.path.join(".git-ignored-by-exclude"), "x").unwrap();
        let exclude = run(&t.path, &["rev-parse", "--git-path", "info/exclude"]);
        let exclude = t.path.join(exclude.trim());
        fs::create_dir_all(exclude.parent().unwrap()).unwrap();
        fs::write(&exclude, ".git-ignored-by-exclude\n").unwrap();

        // A rebase the agent left half done.
        let marker = run(
            &t.path,
            &[
                "rev-parse",
                "--path-format=absolute",
                "--git-path",
                "rebase-merge",
            ],
        );
        fs::create_dir_all(marker.trim()).unwrap();
        assert_eq!(
            update(&t.path, Options::default()).unwrap(),
            Outcome::Skipped(Skip::InProgress)
        );
        fs::remove_dir_all(marker.trim()).unwrap();
        assert_eq!(head(&t.path), before, "nothing touched");

        assert!(matches!(
            update(&t.path, Options::default()).unwrap(),
            Outcome::Updated { .. }
        ));
    }

    #[test]
    fn the_main_checkout_and_other_worktrees_are_never_touched() {
        let f = Fixture::new("not-task");
        f.land("main.txt", "from main\n");
        // The user's own checkout, behind origin/main.
        let main_head = head(&f.proj);
        assert_eq!(
            update(&f.proj, Options::default()).unwrap(),
            Outcome::Skipped(Skip::NotTask)
        );
        assert_eq!(head(&f.proj), main_head);

        // A worktree the user made by hand.
        let manual = f.dir.join("manual");
        run(
            &f.proj,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "manual",
                manual.to_str().unwrap(),
                "main",
            ],
        );
        commit(&manual, "m.txt", "m\n");
        let manual_head = head(&manual);
        assert_eq!(
            update(&manual, Options::default()).unwrap(),
            Outcome::Skipped(Skip::NotTask)
        );
        assert_eq!(head(&manual), manual_head);

        // A task worktree checked out detached.
        let t = f.task("Detached");
        run(&t.path, &["checkout", "-q", "--detach"]);
        assert_eq!(
            update(&t.path, Options::default()).unwrap(),
            Outcome::Skipped(Skip::NotTask)
        );
        assert_eq!(take_reminder(&f.proj), None);
    }

    #[test]
    fn a_squash_merged_branch_is_left_alone() {
        let f = Fixture::new("squashed");
        let t = f.task("Squash me");
        commit(&t.path, "s.txt", "s\n");
        // Main gets the same change as one commit of its own.
        f.land("s.txt", "s\n");
        f.land("later.txt", "later\n");
        assert_eq!(
            update(&t.path, Options::default()).unwrap(),
            Outcome::Skipped(Skip::Merged)
        );
    }

    /// [`push`] for an update that merged.
    fn push_update(path: &Path, branch: &str, out: &Outcome) -> Result<(), NotPushed> {
        match out {
            Outcome::Updated { from, merge, .. } => push(path, branch, from, merge).unwrap(),
            other => panic!("not updated: {other:?}"),
        }
    }

    fn remote(f: &Fixture, branch: &str) -> String {
        run(
            &f.proj,
            &["ls-remote", "origin", &format!("refs/heads/{branch}")],
        )
    }

    #[test]
    fn only_the_merge_is_pushed_and_never_forced() {
        let f = Fixture::new("push");
        let t = f.task("Pushed");
        commit(&t.path, "p.txt", "p\n");
        run(&t.path, &["push", "-q", "origin", "pushed"]);
        f.land("main.txt", "from main\n");
        let out = update(&t.path, Options::default()).unwrap();
        assert_eq!(push_update(&t.path, "pushed", &out), Ok(()));
        assert!(remote(&f, "pushed").starts_with(&head(&t.path)));
        assert!(take_reminder(&t.path).unwrap().contains("pushed it"));

        // Someone pushed to the branch meanwhile: not pushed, not forced.
        run(&f.other, &["fetch", "-q", "origin"]);
        run(
            &f.other,
            &["checkout", "-q", "-b", "pushed", "origin/pushed"],
        );
        commit(&f.other, "theirs.txt", "theirs\n");
        run(&f.other, &["push", "-q", "origin", "pushed"]);
        run(&f.other, &["checkout", "-q", "main"]);
        let theirs = remote(&f, "pushed");
        f.land("main2.txt", "more\n");
        let out = update(&t.path, Options::default()).unwrap();
        assert_eq!(
            push_update(&t.path, "pushed", &out),
            Err(NotPushed::Elsewhere)
        );
        assert_eq!(remote(&f, "pushed"), theirs);
    }

    #[test]
    fn commits_the_agent_has_not_pushed_are_not_pushed_for_it() {
        let f = Fixture::new("unpushed");
        let t = f.task("Half pushed");
        commit(&t.path, "a.txt", "a\n");
        run(&t.path, &["push", "-q", "origin", "half-pushed"]);
        let pushed = remote(&f, "half-pushed");
        // A commit the agent made and kept local.
        commit(&t.path, "b.txt", "b\n");
        f.land("main.txt", "from main\n");
        let out = update(&t.path, Options::default()).unwrap();
        assert_eq!(
            push_update(&t.path, "half-pushed", &out),
            Err(NotPushed::Elsewhere)
        );
        assert_eq!(remote(&f, "half-pushed"), pushed, "nothing sent");
        assert!(!take_reminder(&t.path).unwrap().contains("pushed it"));
    }

    #[test]
    fn only_the_merge_commit_is_pushed_never_what_came_after() {
        let f = Fixture::new("after");
        let t = f.task("After");
        commit(&t.path, "a.txt", "a\n");
        run(&t.path, &["push", "-q", "origin", "after"]);
        f.land("main.txt", "from main\n");
        let out = update(&t.path, Options::default()).unwrap();
        let merge = head(&t.path);
        // The agent commits between the merge and the push.
        commit(&t.path, "later.txt", "later\n");
        assert_eq!(push_update(&t.path, "after", &out), Ok(()));
        assert!(
            remote(&f, "after").starts_with(&merge),
            "the merge, not the tip"
        );
        assert_ne!(merge, head(&t.path));
    }

    #[test]
    fn a_rewritten_local_branch_cannot_rewrite_the_remote() {
        let f = Fixture::new("rewritten");
        let t = f.task("Rewritten");
        commit(&t.path, "a.txt", "a\n");
        run(&t.path, &["push", "-q", "origin", "rewritten"]);
        let pushed = remote(&f, "rewritten");
        f.land("main.txt", "from main\n");
        let out = update(&t.path, Options::default()).unwrap();
        // The agent resets and rewrites its branch before the push.
        run(&t.path, &["reset", "-q", "--hard", "HEAD~1"]);
        run(&t.path, &["commit", "-q", "--amend", "-m", "amended"]);
        assert_eq!(
            push_update(&t.path, "rewritten", &out),
            Err(NotPushed::Rewritten)
        );
        assert_eq!(remote(&f, "rewritten"), pushed, "remote untouched");
    }

    #[test]
    fn a_remote_branch_that_is_gone_is_not_recreated() {
        let f = Fixture::new("gone");
        let t = f.task("Gone");
        commit(&t.path, "g.txt", "g\n");
        run(&t.path, &["push", "-q", "origin", "gone"]);
        // The pull request merged and its branch was deleted on origin; the
        // local origin/gone is stale.
        run(&f.other, &["push", "-q", "origin", ":refs/heads/gone"]);
        f.land("main.txt", "from main\n");
        let out = update(&t.path, Options::default()).unwrap();
        assert_eq!(push_update(&t.path, "gone", &out), Err(NotPushed::Gone));
        assert_eq!(remote(&f, "gone"), "");
    }

    #[test]
    fn a_merge_that_cannot_be_undone_is_flagged_for_the_agent() {
        let f = Fixture::new("broken");
        let t = f.task("Broken");
        commit(&t.path, "README", "one\nTASK\nthree\n");
        let head = head(&t.path);
        f.land("README", "one\nMAIN\nthree\n");
        let base_sha = rev(&t.path, "origin/main").unwrap();
        // A merge left mid-way, and an undo that does nothing.
        let merge = Command::new("git")
            .arg("-C")
            .arg(&t.path)
            .args(["merge", "-q", "origin/main"])
            .output()
            .unwrap();
        assert!(!merge.status.success());
        let undo = Undo {
            path: &t.path,
            branch: "broken",
            base: "origin/main",
            base_sha: &base_sha,
            head: &head,
        };
        let out = undo.run("CONFLICT".into(), |_| {}).unwrap();
        assert!(matches!(out, Outcome::Broken { .. }), "{out:?}");
        assert_eq!(trouble(&t.path), Some(Trouble::Broken));
        // Found again on the next pass (after a restart, say).
        assert!(matches!(
            update(&t.path, Options::default()).unwrap(),
            Outcome::Broken { .. }
        ));
        let r = take_reminder(&t.path).expect("a reminder");
        assert!(
            r.contains("could not undo") && r.contains("git merge --abort"),
            "{r}"
        );
        assert_eq!(take_reminder(&t.path), None, "once");
        // The agent undoes it, leaving work of its own uncommitted: no
        // merge under way, so no longer blocked; the change is its own.
        run(&t.path, &["merge", "--abort"]);
        fs::write(t.path.join("notes.txt"), "wip\n").unwrap();
        assert_eq!(trouble(&t.path), None);
        assert_eq!(
            update(&t.path, Options::default()).unwrap(),
            Outcome::Skipped(Skip::Dirty)
        );
        assert_eq!(state(&t.path, "broken"), None, "cleared");
        fs::remove_file(t.path.join("notes.txt")).unwrap();
        assert!(matches!(
            update(&t.path, Options::default()).unwrap(),
            Outcome::Conflict { .. }
        ));
    }

    #[test]
    fn a_failed_merge_is_not_retried_for_the_same_main() {
        let f = Fixture::new("failed");
        let t = f.task("Failing");
        commit(&t.path, "x.txt", "x\n");
        let head = head(&t.path);
        f.land("main.txt", "from main\n");
        let base_sha = rev(&t.path, "origin/main").unwrap();
        let undo = Undo {
            path: &t.path,
            branch: "failing",
            base: "origin/main",
            base_sha: &base_sha,
            head: &head,
        };
        let out = undo.run("no identity".into(), |_| {}).unwrap();
        assert!(matches!(out, Outcome::Failed { .. }), "{out:?}");
        assert!(matches!(
            update(&t.path, Options::default()).unwrap(),
            Outcome::Failed { .. }
        ));
        assert_eq!(take_reminder(&t.path), None);
        let retry = Options {
            retry: true,
            ..Options::default()
        };
        assert!(matches!(
            update(&t.path, retry).unwrap(),
            Outcome::Updated { .. }
        ));
    }

    #[test]
    fn fetch_if_moved_asks_the_remote_first() {
        let f = Fixture::new("moved");
        assert!(!fetch_if_moved(&f.proj).unwrap());
        run(&f.other, &["pull", "-q", "--ff-only", "origin", "main"]);
        commit(&f.other, "n.txt", "n\n");
        run(&f.other, &["push", "-q", "origin", "HEAD:main"]);
        assert!(fetch_if_moved(&f.proj).unwrap());
        assert_eq!(
            run(&f.proj, &["rev-parse", "origin/main"]),
            run(&f.other, &["rev-parse", "HEAD"])
        );
        assert!(!fetch_if_moved(&f.proj).unwrap());
    }

    #[test]
    fn states_parse() {
        assert_eq!(
            parse_state("merged abc def pushed"),
            Some(State::Merged {
                base: "abc".into(),
                head: "def".into(),
                pushed: true
            })
        );
        assert_eq!(
            parse_state("conflict abc"),
            Some(State::Conflict {
                base: "abc".into(),
                told: false
            })
        );
        assert_eq!(parse_state("nonsense"), None);
        assert_eq!(parse_state("merged"), None);
    }

    #[test]
    fn main_behind_counts_what_the_last_fetch_brought() {
        let f = Fixture::new("main-behind");
        assert_eq!(main_behind(&f.proj), Some(0));
        f.land("a.txt", "a\n");
        f.land("b.txt", "b\n");
        assert_eq!(main_behind(&f.proj), Some(2));
        // Only the main checkout: a task worktree has no count.
        let t = f.task("Some task");
        assert_eq!(main_behind(&t.path), None);
        assert!(matches!(
            sync_main(&f.proj, false).unwrap(),
            MainOutcome::Updated { .. }
        ));
        assert_eq!(main_behind(&f.proj), Some(0));
        // Ahead only: nothing to bring in.
        commit(&f.proj, "local.txt", "local\n");
        assert_eq!(main_behind(&f.proj), Some(0));
    }

    #[test]
    fn sync_main_fast_forwards_clean_main_checkout() {
        let f = Fixture::new("sync-main-clean");
        let before = head(&f.proj);
        assert_eq!(sync_main(&f.proj, false).unwrap(), MainOutcome::Current);

        f.land("new.txt", "from origin\n");
        let origin_tip = rev(&f.proj, "origin/main").unwrap();
        // Untracked files that don't collide don't block a clean fast-forward.
        fs::write(f.proj.join("local-note.txt"), "keep me\n").unwrap();

        let out = sync_main(&f.proj, false).unwrap();
        assert_eq!(
            out,
            MainOutcome::Updated {
                branch: "main".into(),
                base: "origin/main".into(),
                from: Some(before),
                to: origin_tip.clone(),
            }
        );
        assert_eq!(head(&f.proj), origin_tip);
        assert_eq!(
            fs::read_to_string(f.proj.join("new.txt")).unwrap(),
            "from origin\n"
        );
        assert_eq!(
            fs::read_to_string(f.proj.join("local-note.txt")).unwrap(),
            "keep me\n"
        );
        assert_eq!(sync_main(&f.proj, false).unwrap(), MainOutcome::Current);
    }

    #[test]
    fn sync_main_fast_forwards_unborn_default_branch() {
        let f = Fixture::new("sync-main-unborn");
        let fresh = f.dir.join("fresh");
        run(&f.dir, &["init", "-q", "-b", "main", "fresh"]);
        run(&fresh, &["remote", "add", "origin", "../origin.git"]);
        assert!(fetch_if_moved(&fresh).unwrap());

        let origin_tip = rev(&fresh, "origin/main").unwrap();
        let out = sync_main(&fresh, false).unwrap();
        assert_eq!(
            out,
            MainOutcome::Updated {
                branch: "main".into(),
                base: "origin/main".into(),
                from: None,
                to: origin_tip.clone(),
            }
        );
        assert_eq!(head(&fresh), origin_tip);
        assert_eq!(
            fs::read_to_string(fresh.join("README")).unwrap(),
            "one\ntwo\nthree\n"
        );
    }

    #[test]
    fn sync_main_skips_dirty_tracked_changes() {
        let f = Fixture::new("sync-main-dirty");
        let before = head(&f.proj);
        f.land("other.txt", "from origin\n");

        // Unstaged modification to a tracked file.
        fs::write(f.proj.join("README"), "edited\n").unwrap();
        assert_eq!(
            sync_main(&f.proj, false).unwrap(),
            MainOutcome::Skipped(MainSkip::Dirty)
        );
        assert_eq!(head(&f.proj), before);

        // Staged modification to a tracked file.
        run(&f.proj, &["add", "README"]);
        assert_eq!(
            sync_main(&f.proj, false).unwrap(),
            MainOutcome::Skipped(MainSkip::Dirty)
        );
        assert_eq!(head(&f.proj), before);

        // Once clean again, fast-forward succeeds.
        run(&f.proj, &["reset", "-q", "--hard", "HEAD"]);
        assert!(matches!(
            sync_main(&f.proj, false).unwrap(),
            MainOutcome::Updated { .. }
        ));
    }

    #[test]
    fn sync_main_skips_feature_branch_and_detached_head() {
        let f = Fixture::new("sync-main-branch");
        let before = head(&f.proj);
        f.land("other.txt", "from origin\n");

        run(&f.proj, &["checkout", "-q", "-b", "feature"]);
        assert_eq!(
            sync_main(&f.proj, false).unwrap(),
            MainOutcome::Skipped(MainSkip::NotDefaultBranch)
        );
        assert_eq!(head(&f.proj), before);

        run(&f.proj, &["checkout", "-q", "--detach", "HEAD"]);
        assert_eq!(
            sync_main(&f.proj, false).unwrap(),
            MainOutcome::Skipped(MainSkip::NotDefaultBranch)
        );
        assert_eq!(head(&f.proj), before);
    }

    #[test]
    fn sync_main_skips_diverged_and_preserves_ahead() {
        let f = Fixture::new("sync-main-diverged");
        commit(&f.proj, "local.txt", "local commit\n");
        let local_head = head(&f.proj);

        // Ahead of origin/main: already has everything in origin/main.
        assert_eq!(sync_main(&f.proj, false).unwrap(), MainOutcome::Current);
        assert_eq!(head(&f.proj), local_head);

        // Now origin/main advances too: diverged, must not merge or force.
        f.land("remote.txt", "remote commit\n");
        assert_eq!(
            sync_main(&f.proj, false).unwrap(),
            MainOutcome::Skipped(MainSkip::Diverged)
        );
        assert_eq!(head(&f.proj), local_head);
    }

    #[test]
    fn sync_main_skips_linked_worktree_and_in_progress_merge() {
        let f = Fixture::new("sync-main-guards");
        let t = f.task("Some task");
        f.land("other.txt", "from origin\n");

        assert_eq!(
            sync_main(&t.path, false).unwrap(),
            MainOutcome::Skipped(MainSkip::NotMain)
        );

        let before = head(&f.proj);
        let merge_head = PathBuf::from(
            git(
                &f.proj,
                &[
                    "rev-parse",
                    "--path-format=absolute",
                    "--git-path",
                    "MERGE_HEAD",
                ],
            )
            .unwrap()
            .trim(),
        );
        fs::write(&merge_head, format!("{before}\n")).unwrap();
        assert_eq!(
            sync_main(&f.proj, false).unwrap(),
            MainOutcome::Skipped(MainSkip::InProgress)
        );
        assert_eq!(head(&f.proj), before);
        fs::remove_file(&merge_head).unwrap();
    }

    #[test]
    fn sync_main_does_not_overwrite_conflicting_untracked_file() {
        let f = Fixture::new("sync-main-untracked-clash");
        let before = head(&f.proj);
        f.land("clash.txt", "from origin\n");
        fs::write(f.proj.join("clash.txt"), "local untracked\n").unwrap();

        assert!(sync_main(&f.proj, false).is_err());
        assert_eq!(head(&f.proj), before);
        assert_eq!(
            fs::read_to_string(f.proj.join("clash.txt")).unwrap(),
            "local untracked\n"
        );
    }
}
