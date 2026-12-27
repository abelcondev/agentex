//! Task worktrees: a task gets its own git worktree, on a new branch from
//! the remote's default branch (`origin/main`), so several tasks can run at
//! once without touching each other or the user's checkout. Ending a task
//! removes its worktree after checking that nothing would be lost, and
//! deletes its branch only once that branch is merged.
//!
//! Unlike [`crate::git`], these commands change the repository; the app and
//! the CLI ask before ending a task.
//!
//! A worktree goes in `<root>/<project>-<branch>`, where `<root>` is
//! [`crate::config::worktrees_dir`] when set, else the folder that holds the
//! project (`~/src/app` makes `~/src/app-fix-login`).

use crate::git::run_timed_for;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// Fetching can take a while on a slow network; a checkout of a big tree too.
pub(crate) const FETCH_TIMEOUT: Duration = Duration::from_secs(60);
const GIT_TIMEOUT: Duration = Duration::from_secs(60);
/// The longest branch name made from a task's text, before a `-2` suffix.
const MAX_SLUG: usize = 40;
const MAX_WORDS: usize = 6;

pub(crate) fn git_for(cwd: &Path, args: &[&str], timeout: Duration) -> Result<String, String> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(cwd)
        .args(args)
        // Never wait on a password prompt nobody can see.
        .env("GIT_TERMINAL_PROMPT", "0");
    let out = run_timed_for(command, timeout).map_err(|e| format!("git {e}"))?;
    if out.success {
        Ok(out.stdout)
    } else {
        let err = out.stderr.trim();
        Err(if err.is_empty() {
            format!("git {} failed", args.first().unwrap_or(&""))
        } else {
            err.to_string()
        })
    }
}

pub(crate) fn git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    git_for(cwd, args, GIT_TIMEOUT)
}

pub(crate) fn git_ok(cwd: &Path, args: &[&str]) -> bool {
    git(cwd, args).is_ok()
}

/// A short branch name from a task's text: the first line with words in
/// it, lowercased, accents folded, at most six words and 40 characters,
/// joined by `-`. Links are left out. `task` when nothing is left.
pub fn slug(text: &str) -> String {
    for line in text.lines() {
        let words = words(line);
        if words.is_empty() {
            continue;
        }
        let mut out = String::new();
        for word in words.iter().take(MAX_WORDS) {
            let extra = if out.is_empty() { 0 } else { 1 };
            if !out.is_empty() && out.len() + extra + word.len() > MAX_SLUG {
                break;
            }
            if !out.is_empty() {
                out.push('-');
            }
            out.push_str(word);
        }
        out.truncate(MAX_SLUG);
        return out.trim_end_matches('-').to_string();
    }
    "task".into()
}

fn words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    for token in line.split_whitespace() {
        if token.contains("://") {
            continue;
        }
        let mut word = String::new();
        for c in token.chars() {
            let c = fold(c);
            if c.is_ascii_alphanumeric() {
                word.push(c.to_ascii_lowercase());
            } else if c == '\'' || c == '’' {
                // "don't" reads as one word.
            } else if !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
        }
        if !word.is_empty() {
            words.push(word);
        }
    }
    words
}

/// The plain letter of the accented Latin letters common in task text.
fn fold(c: char) -> char {
    match c {
        'á' | 'à' | 'ä' | 'â' | 'ã' | 'å' | 'Á' | 'À' | 'Ä' | 'Â' | 'Ã' | 'Å' => 'a',
        'é' | 'è' | 'ë' | 'ê' | 'É' | 'È' | 'Ë' | 'Ê' => 'e',
        'í' | 'ì' | 'ï' | 'î' | 'Í' | 'Ì' | 'Ï' | 'Î' => 'i',
        'ó' | 'ò' | 'ö' | 'ô' | 'õ' | 'Ó' | 'Ò' | 'Ö' | 'Ô' | 'Õ' => 'o',
        'ú' | 'ù' | 'ü' | 'û' | 'Ú' | 'Ù' | 'Ü' | 'Û' => 'u',
        'ñ' | 'Ñ' => 'n',
        'ç' | 'Ç' => 'c',
        other => other,
    }
}

/// `base`, or `base-2`, `base-3`… for the first one `taken` says is free.
pub fn unique(base: &str, taken: impl Fn(&str) -> bool) -> String {
    if !taken(base) {
        return base.to_string();
    }
    (2..)
        .map(|n| format!("{base}-{n}"))
        .find(|name| !taken(name))
        .expect("some suffix is free")
}

/// The repository a folder belongs to.
pub(crate) struct Repo {
    /// The git folder every worktree shares: the main checkout's `.git`, or
    /// a bare repository.
    pub(crate) git_dir: PathBuf,
    /// The checkout the repository was cloned to; None when it is bare.
    pub(crate) main: Option<PathBuf>,
}

impl Repo {
    pub(crate) fn of(cwd: &Path) -> Result<Self, String> {
        let common = git(
            cwd,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )
        .map_err(|_| format!("{} is not in a git repository", cwd.display()))?;
        let list = git(cwd, &["worktree", "list", "--porcelain"])?;
        // git lists the main worktree first, or the bare repository.
        let first = crate::git::parse_worktrees(&list).into_iter().next();
        Ok(Self {
            git_dir: PathBuf::from(common.trim()),
            main: first.filter(|w| !w.bare).map(|w| w.path),
        })
    }

    /// The main checkout, or the bare repository itself.
    pub(crate) fn home(&self) -> PathBuf {
        self.main.clone().unwrap_or_else(|| self.git_dir.clone())
    }

    /// The project's name: its main checkout's folder, or the bare
    /// repository's without `.git`.
    pub(crate) fn name(&self) -> String {
        let home = self.home();
        let name = home
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "project".into());
        match (self.main.is_none(), name.strip_suffix(".git")) {
            (true, Some(stem)) if !stem.is_empty() => stem.to_string(),
            _ => name,
        }
    }

    /// Runs git on the shared git folder: it works after the worktree is
    /// gone, and for bare repositories.
    pub(crate) fn git(&self, args: &[&str]) -> Result<String, String> {
        let dir = format!("--git-dir={}", self.git_dir.display());
        let mut all = vec![dir.as_str()];
        all.extend_from_slice(args);
        git(&self.git_dir, &all)
    }
}

/// The name of the project holding `cwd`: its main checkout's folder, also
/// from inside a linked worktree; outside git, the folder's own.
pub fn project_name(cwd: &Path) -> String {
    Repo::of(cwd).map(|r| r.name()).unwrap_or_else(|_| {
        cwd.file_name()
            .map_or_else(|| "project".into(), |n| n.to_string_lossy().into_owned())
    })
}

/// A short id of the repository holding `cwd`, the same in all its worktrees.
pub(crate) fn repo_id(cwd: &Path) -> String {
    use sha2::Digest;
    let args = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
    let dir = git(cwd, &args).unwrap_or_default();
    let hash = sha2::Sha256::digest(dir.trim().as_bytes());
    hash[..3].iter().map(|b| format!("{b:02x}")).collect()
}

/// Where a linked worktree notes the browser spaces its chats were given, in
/// its own git folder, which goes away with it; `None` in a main checkout.
fn spaces_file(cwd: &Path) -> Option<PathBuf> {
    let args = [
        "rev-parse",
        "--path-format=absolute",
        "--git-dir",
        "--git-common-dir",
    ];
    let dirs = git(cwd, &args).ok()?;
    let (own, common) = dirs.trim().split_once('\n')?;
    (own != common).then(|| Path::new(own).join("agentex-browser-spaces"))
}

/// Notes that a chat in `cwd` was given browser space `name`, for [`end`].
pub(crate) fn note_space(cwd: &Path, name: &str) {
    let Some(file) = spaces_file(cwd) else {
        return;
    };
    if noted_in(&file).iter().any(|n| n == name) {
        return;
    }
    let open = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(file);
    if let Ok(mut file) = open {
        let _ = std::io::Write::write_all(&mut file, format!("{name}\n").as_bytes());
    }
}

fn noted_in(file: &Path) -> Vec<String> {
    let text = std::fs::read_to_string(file).unwrap_or_default();
    text.lines().map(String::from).collect()
}

fn noted_spaces(cwd: &Path) -> Vec<String> {
    spaces_file(cwd).map_or_else(Vec::new, |file| noted_in(&file))
}

/// The checkout the repository holding `cwd` was cloned to (the bare
/// repository when there is none), also from inside a linked worktree.
pub fn main_checkout(cwd: &Path) -> Result<PathBuf, String> {
    Repo::of(cwd).map(|r| r.home())
}

pub(crate) fn has_origin(cwd: &Path) -> bool {
    git_ok(cwd, &["remote", "get-url", "origin"])
}

pub(crate) fn fetch(cwd: &Path) -> Result<(), String> {
    git_for(cwd, &["fetch", "--quiet", "origin"], FETCH_TIMEOUT).map(|_| ())
}

/// The remote's default branch as fetched (`origin/main`): what `origin/HEAD`
/// names, else `origin/main` or `origin/master`.
pub fn base_ref(cwd: &Path) -> Option<String> {
    if let Ok(name) = git(
        cwd,
        &[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
    ) {
        let name = name.trim();
        if !name.is_empty() && ref_exists(cwd, &format!("refs/remotes/{name}")) {
            return Some(name.to_string());
        }
    }
    ["main", "master"]
        .into_iter()
        .find(|b| ref_exists(cwd, &format!("refs/remotes/origin/{b}")))
        .map(|b| format!("origin/{b}"))
}

/// What a task made now in `cwd`'s repository would branch from, without
/// fetching: the remote's default branch, or `HEAD` without a remote. `None`
/// when the remote's isn't known: never fetched, or it is empty.
pub fn planned_base(cwd: &Path) -> Option<String> {
    if has_origin(cwd) {
        base_ref(cwd)
    } else {
        Some("HEAD".into())
    }
}

pub(crate) fn ref_exists(cwd: &Path, name: &str) -> bool {
    git_ok(cwd, &["show-ref", "--verify", "--quiet", name])
}

/// Whether any ref lives under `prefix/`: a branch `task` can't be made
/// while `task/x` exists, nor the other way round.
fn refs_under(cwd: &Path, prefix: &str) -> bool {
    git(cwd, &["for-each-ref", "--count=1", &format!("{prefix}/")])
        .is_ok_and(|out| !out.trim().is_empty())
}

/// Whether the branch name `b` is used, locally or on origin, or would
/// clash with a branch under `b/`.
pub(crate) fn branch_taken(cwd: &Path, b: &str) -> bool {
    ref_exists(cwd, &format!("refs/heads/{b}"))
        || ref_exists(cwd, &format!("refs/remotes/origin/{b}"))
        || refs_under(cwd, &format!("refs/heads/{b}"))
        || refs_under(cwd, &format!("refs/remotes/origin/{b}"))
}

/// The git config key that marks a branch agentex made for a task: only
/// those are deleted when their task ends.
pub(crate) fn task_key(branch: &str) -> String {
    format!("branch.{branch}.agentex-task")
}

/// Whether `cwd` is in a project's main checkout: the working tree of a
/// git repository that is not a linked worktree. `false` outside git and
/// for a bare repository.
pub fn is_main_checkout(cwd: &Path) -> bool {
    let Ok(out) = git(
        cwd,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--is-inside-work-tree",
            "--git-dir",
            "--git-common-dir",
        ],
    ) else {
        return false;
    };
    let mut lines = out.lines();
    lines.next() == Some("true") && lines.next() == lines.next()
}

/// Whether a session in `cwd` is its project's local chat: `cwd` is in a
/// main checkout ([`is_main_checkout`]) that has history. Until the first
/// commit there is nothing to make a worktree from, so the project is
/// still set up in place.
pub fn is_local_checkout(cwd: &Path) -> bool {
    is_main_checkout(cwd)
        && (git_ok(cwd, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])
            // An orphan branch of a repository that has others.
            || git(cwd, &["for-each-ref", "--count=1"]).is_ok_and(|out| !out.trim().is_empty()))
}

/// The branch of the task worktree holding `cwd`: a linked worktree whose
/// branch [`create`] marked as a task's. `None` for anything else (the
/// project's own checkout, a worktree the user made, a detached HEAD, no
/// git), so only sessions agentex started as tasks are treated as one.
pub fn task_branch(cwd: &Path) -> Option<String> {
    let dirs = git(
        cwd,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-dir",
            "--git-common-dir",
        ],
    )
    .ok()?;
    let mut lines = dirs.lines();
    if lines.next() == lines.next() {
        return None;
    }
    let branch = git(cwd, &["symbolic-ref", "--quiet", "--short", "HEAD"]).ok()?;
    let branch = branch.trim();
    // It goes into permission rules and commands: only plain names, which
    // [`slug`] makes, so it can't add words or flags to them.
    let plain = !branch.is_empty()
        && !branch.starts_with('-')
        && branch
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '-'));
    if !plain {
        return None;
    }
    let marked = git(cwd, &["config", "--get", &task_key(branch)]).ok()?;
    (marked.trim() == "true").then(|| branch.to_string())
}

/// For tests: in the new folder `dir`, a repository `proj` with one commit
/// on `main`, and a linked worktree `proj-t` on branch `t` marked as a
/// task's, as [`create`] makes. Returns both folders.
#[cfg(test)]
pub(crate) fn task_fixture(dir: &Path) -> (PathBuf, PathBuf) {
    std::fs::create_dir_all(dir).unwrap();
    let dir = std::fs::canonicalize(dir).unwrap();
    let main = dir.join("proj");
    std::fs::create_dir_all(&main).unwrap();
    let wt = dir.join("proj-t");
    let wt_arg = wt.to_string_lossy().into_owned();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["commit", "-q", "--allow-empty", "-m", "first"],
        &["worktree", "add", "-q", "-b", "t", &wt_arg],
        &["config", &task_key("t"), "true"],
    ] {
        let out = Command::new("git")
            .arg("-C")
            .arg(&main)
            .args(["-c", "user.name=T", "-c", "user.email=t@example.com"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
    }
    (main, wt)
}

/// What [`create`] made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Created {
    /// The new worktree: the task's folder.
    pub path: PathBuf,
    pub branch: String,
    /// What the branch starts from, e.g. `origin/main`.
    pub base: String,
    /// Something the user should know, such as a fetch that failed.
    pub note: Option<String>,
}

/// Why [`create`] made nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CreateError {
    /// origin is empty: it needs its first branch, which only the user may
    /// have published (see [`crate::publish`]).
    EmptyOrigin,
    Failed(String),
}

impl std::fmt::Display for CreateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyOrigin => {
                f.write_str("origin is empty: it needs a main branch for worktrees to start from")
            }
            Self::Failed(e) => f.write_str(e),
        }
    }
}

impl From<String> for CreateError {
    fn from(e: String) -> Self {
        Self::Failed(e)
    }
}

/// Makes a worktree for a task described by `text`, in the repository
/// holding `cwd`: fetches origin, then adds a worktree on a new branch named
/// after the task (made unique) from the remote's default branch. `root`
/// overrides where it goes (see the module docs). The branch does not track
/// `origin/main`, so a later push makes a branch of its own; it is marked
/// as a task branch, which lets [`end`] delete it once merged.
///
/// With an origin that has no base branch as fetched, it is asked why: an
/// empty one is [`CreateError::EmptyOrigin`], and one that can't be read
/// fails, as nothing says what the task would be merged into.
pub fn create(cwd: &Path, text: &str, root: Option<&Path>) -> Result<Created, CreateError> {
    create_named(cwd, &slug(text), root)
}

/// [`create`] with the branch named `name` (made unique) rather than after
/// the task's text: an issue's worktree is named after the issue. `name`
/// must be a plain branch name, as [`slug`] makes.
pub fn create_named(cwd: &Path, name: &str, root: Option<&Path>) -> Result<Created, CreateError> {
    let repo = Repo::of(cwd)?;
    let mut note = None;
    let base = if has_origin(cwd) {
        let fetched = fetch(cwd);
        match (base_ref(cwd), fetched) {
            (Some(base), Ok(())) => base,
            (Some(base), Err(e)) => {
                note = Some(format!(
                    "Could not fetch origin ({e}); the branch starts from {base} as last fetched."
                ));
                base
            }
            (None, fetched) => {
                if crate::publish::origin_is_empty(cwd).map_err(|e| e.to_string())? {
                    return Err(CreateError::EmptyOrigin);
                }
                fetched?;
                // A main branch by another name, which older gits don't note.
                let _ = git_for(
                    cwd,
                    &["remote", "set-head", "origin", "--auto"],
                    FETCH_TIMEOUT,
                );
                base_ref(cwd).unwrap_or_else(|| {
                    note = Some("origin has no main branch; the branch starts from HEAD.".into());
                    "HEAD".into()
                })
            }
        }
    } else {
        note = Some("No origin remote; the branch starts from HEAD.".into());
        "HEAD".into()
    };
    let project = repo.name();
    let root =
        match root {
            Some(root) => root.to_path_buf(),
            None => repo.home().parent().map(Path::to_path_buf).ok_or_else(|| {
                "the project has no parent folder to put worktrees in".to_string()
            })?,
        };
    let folder = |branch: &str| root.join(format!("{project}-{branch}"));
    let branch = unique(name, |b| branch_taken(cwd, b) || folder(b).exists());
    let path = folder(&branch);
    std::fs::create_dir_all(&root).map_err(|e| format!("{}: {e}", root.display()))?;
    let path_arg = path.to_string_lossy().into_owned();
    git(
        cwd,
        &[
            "worktree",
            "add",
            "--quiet",
            "--no-track",
            "-b",
            &branch,
            &path_arg,
            &base,
        ],
    )?;
    if let Err(e) = git(cwd, &["config", &task_key(&branch), "true"]) {
        // Leave nothing half made behind: the worktree and branch just added.
        let _ = git(cwd, &["worktree", "remove", "--force", &path_arg]);
        let _ = git(cwd, &["branch", "-D", &branch]);
        return Err(e.into());
    }
    Ok(Created {
        path,
        branch,
        base,
        note,
    })
}

/// Undoes [`create`] for a task that never started: removes the fresh
/// worktree, and its branch if nothing was committed on it.
pub fn discard(made: &Created) -> Result<(), String> {
    let check = check_end(&made.path)?;
    end(&check, true).map(|_| ())
}

/// Records that the worktree in `path` belongs to the project in `main`, in
/// `worktrees.json` of the data folder, where the app keeps the same
/// mapping (path → main checkout and branch). The app learns it by itself
/// for folders it sees; this is for one the CLI makes or removes while the
/// app is not looking, so the task stays grouped under its project.
pub fn record(path: &Path, main: &Path, branch: &str) {
    record_at(
        &crate::session::data_dir().join("worktrees.json"),
        path,
        main,
        branch,
    );
}

fn record_at(file: &Path, path: &Path, main: &Path, branch: &str) {
    let mut map: serde_json::Map<String, serde_json::Value> = std::fs::read_to_string(file)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    let key = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let main = std::fs::canonicalize(main).unwrap_or_else(|_| main.to_path_buf());
    map.insert(
        key.to_string_lossy().into_owned(),
        serde_json::json!({
            "main_cwd": main,
            "branch": branch,
            "exists": path.is_dir(),
        }),
    );
    let Ok(text) = serde_json::to_string(&map) else {
        return;
    };
    if let Some(parent) = file.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = file.with_extension("json.tmp");
    if std::fs::write(&tmp, text).is_ok() {
        let _ = std::fs::rename(tmp, file);
    }
}

/// What ending a task would lose, as [`check_end`] found it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EndCheck {
    /// The worktree's own folder.
    pub path: PathBuf,
    /// The project's main checkout (the bare repository when there is none).
    pub main: PathBuf,
    /// The git folder every worktree shares, where git runs once the
    /// worktree is gone.
    pub git_dir: PathBuf,
    /// None for a detached checkout.
    pub branch: Option<String>,
    /// The commit checked out when this was checked: ending refuses if it
    /// moved since, and deletes the branch only while it points there.
    pub head: String,
    /// What the branch was compared with, e.g. `origin/main`.
    pub base: Option<String>,
    /// `git status --porcelain` when checked: ending refuses if it changed.
    pub status: String,
    /// Uncommitted changes, untracked files included.
    pub changes: usize,
    /// Files git ignores (build output, `.env.local`…), removed too.
    pub ignored: usize,
    /// Commits not pushed: on no remote branch, or without a remote, not in
    /// the base branch.
    pub unpushed: usize,
    /// Whether the branch's work is in `base`: merged, rebased, squashed,
    /// or no commits of its own.
    pub merged: bool,
    /// Whether agentex made the branch for a task (see [`create`]).
    pub task: bool,
}

impl EndCheck {
    /// What would be lost for good, one line each; empty when nothing would.
    /// Unmerged commits on a branch are not: the branch is kept.
    pub fn risks(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.changes > 0 {
            out.push(plural(self.changes, "uncommitted change"));
        }
        if self.branch.is_none() && !self.merged && self.unpushed > 0 {
            out.push(format!("{} on no branch", plural(self.unpushed, "commit")));
        }
        out
    }

    pub fn safe(&self) -> bool {
        self.risks().is_empty()
    }

    /// Whether ending after `newer` (a check made later, e.g. once the
    /// worktree's agent was stopped) loses only what this one said would
    /// be lost: the same risks, ignored files only if there were some, the
    /// same branch deleted or kept with no more unpushed commits. A user who
    /// agreed to this check has then agreed to `newer` too.
    pub fn covers(&self, newer: &EndCheck) -> bool {
        self.path == newer.path
            && self.branch == newer.branch
            && self.risks() == newer.risks()
            && (self.ignored > 0 || newer.ignored == 0)
            && self.branch_to_delete() == newer.branch_to_delete()
            && newer.unpushed <= self.unpushed
    }

    /// The branch deleted when the task ends: one agentex made for a task,
    /// whose work is merged, and never the base branch itself.
    pub fn branch_to_delete(&self) -> Option<&str> {
        let base_name = self
            .base
            .as_deref()
            .map(|b| b.strip_prefix("origin/").unwrap_or(b));
        self.branch
            .as_deref()
            .filter(|b| self.merged && self.task && Some(*b) != base_name)
    }
}

fn plural(n: usize, what: &str) -> String {
    if n == 1 {
        format!("1 {what}")
    } else {
        format!("{n} {what}s")
    }
}

/// `git status --porcelain` with untracked files, and the ignored ones.
fn status_of(path: &Path) -> Result<(String, usize), String> {
    let all = git(
        path,
        &[
            "status",
            "--porcelain",
            "--untracked-files=normal",
            "--ignored",
        ],
    )?;
    let (ignored, status): (Vec<&str>, Vec<&str>) = all.lines().partition(|l| l.starts_with("!!"));
    Ok((status.join("\n"), ignored.len()))
}

pub(crate) fn head_of(path: &Path) -> Result<String, String> {
    git(path, &["rev-parse", "HEAD"]).map(|s| s.trim().to_string())
}

/// Looks at the linked worktree in `path` before it is removed: changes,
/// commits not pushed, and whether its branch is merged into the remote's
/// default branch (fetched first, so a merge on the remote counts).
pub fn check_end(path: &Path) -> Result<EndCheck, String> {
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
        return Err(format!(
            "{} is the project's own checkout, not a task worktree",
            path.display()
        ));
    }
    let top = git(path, &["rev-parse", "--show-toplevel"])?;
    let path = PathBuf::from(top.trim());
    let repo = Repo::of(&path)?;
    let branch = git(&path, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .ok()
        .map(|b| b.trim().to_string())
        .filter(|b| !b.is_empty());
    let task = branch.as_deref().is_some_and(|b| {
        git(&path, &["config", "--get", &task_key(b)]).is_ok_and(|v| v.trim() == "true")
    });
    let origin = has_origin(&path);
    if origin {
        // Offline, the last fetch still answers.
        let _ = fetch(&path);
    }
    let base = base_ref(&path).or_else(|| {
        // No remote: the main checkout's branch is where work lands.
        let main = repo.main.as_ref()?;
        git(main, &["symbolic-ref", "--quiet", "--short", "HEAD"])
            .ok()
            .map(|b| b.trim().to_string())
            .filter(|b| !b.is_empty() && branch.as_deref() != Some(b))
    });
    let head = head_of(&path)?;
    let (status, ignored) = status_of(&path)?;
    let changes = status.lines().count();
    let range;
    let count_args: Vec<&str> = match &base {
        Some(b) if !origin => {
            range = format!("{b}..HEAD");
            vec!["rev-list", "--count", &range]
        }
        _ if origin => vec!["rev-list", "--count", "HEAD", "--not", "--remotes"],
        _ => vec!["rev-list", "--count", "HEAD"],
    };
    let unpushed = git(&path, &count_args)?.trim().parse().unwrap_or(0);
    let merged = base.as_deref().is_some_and(|base| is_merged(&path, base));
    Ok(EndCheck {
        path,
        main: repo.home(),
        git_dir: repo.git_dir,
        branch,
        head,
        base,
        status,
        changes,
        ignored,
        unpushed,
        merged,
        task,
    })
}

/// Whether HEAD's work is already in `base`: HEAD is an ancestor of it, or
/// every commit has an equal one there, or the whole branch as one commit
/// does (a squash merge).
pub(crate) fn is_merged(path: &Path, base: &str) -> bool {
    is_merged_rev(path, base, "HEAD")
}

/// [`is_merged`] for any commit `rev`, not only HEAD.
fn is_merged_rev(path: &Path, base: &str, rev: &str) -> bool {
    if git_ok(path, &["merge-base", "--is-ancestor", rev, base]) {
        return true;
    }
    let cherry_clean = |head: &str| {
        git(path, &["cherry", base, head])
            .is_ok_and(|out| out.lines().all(|l| l.starts_with('-')) && !out.trim().is_empty())
    };
    if cherry_clean(rev) {
        return true;
    }
    // The branch squashed into one commit on its merge base, compared by
    // patch with what the base has gained since.
    let Ok(fork) = git(path, &["merge-base", base, rev]) else {
        return false;
    };
    let tree = format!("{rev}^{{tree}}");
    let Ok(squashed) = git(
        path,
        &[
            "-c",
            "user.name=agentex",
            "-c",
            "user.email=agentex@localhost",
            "commit-tree",
            "--no-gpg-sign",
            &tree,
            "-p",
            fork.trim(),
            "-m",
            "squash check",
        ],
    ) else {
        return false;
    };
    cherry_clean(squashed.trim())
}

/// A branch with no worktree, looked at before it is deleted: what a
/// Claude Code subagent's `worktree-agent-*` branch leaves once its worktree
/// is gone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchCheck {
    /// The project's main checkout, where git runs.
    pub main: PathBuf,
    pub branch: String,
    /// The commit the branch pointed at when checked: deleting refuses if
    /// it moved since.
    pub head: String,
    /// What the branch was compared with, e.g. `origin/main`.
    pub base: Option<String>,
    /// Commits on no remote branch (without a remote, not in `base`).
    pub unpushed: usize,
    /// Whether the branch's work is in `base` (see [`is_merged`]).
    pub merged: bool,
}

impl BranchCheck {
    /// What deleting the branch loses for good; empty when nothing.
    pub fn risks(&self) -> Vec<String> {
        if self.merged || self.unpushed == 0 {
            Vec::new()
        } else {
            vec![format!("{} not pushed", plural(self.unpushed, "commit"))]
        }
    }
}

/// Looks at `branch` of the repository in `main` before deleting it.
/// Refuses a branch some worktree has checked out.
pub fn check_branch(main: &Path, branch: &str) -> Result<BranchCheck, String> {
    let name = format!("refs/heads/{branch}");
    let head = git(main, &["rev-parse", "--verify", "--quiet", &name])
        .map_err(|_| format!("There is no branch {branch}"))?
        .trim()
        .to_string();
    let list = git(main, &["worktree", "list", "--porcelain"])?;
    if list
        .lines()
        .any(|l| l.strip_prefix("branch ") == Some(&name))
    {
        return Err(format!("The branch {branch} is checked out in a worktree"));
    }
    let origin = has_origin(main);
    if origin {
        // Offline, the last fetch still answers.
        let _ = fetch(main);
    }
    let base = base_ref(main).or_else(|| {
        git(main, &["symbolic-ref", "--quiet", "--short", "HEAD"])
            .ok()
            .map(|b| b.trim().to_string())
            .filter(|b| !b.is_empty() && b != branch)
    });
    let range;
    let count_args: Vec<&str> = match &base {
        Some(b) if !origin => {
            range = format!("{b}..{head}");
            vec!["rev-list", "--count", &range]
        }
        _ if origin => vec!["rev-list", "--count", &head, "--not", "--remotes"],
        _ => vec!["rev-list", "--count", &head],
    };
    let unpushed = git(main, &count_args)?.trim().parse().unwrap_or(0);
    let merged = base
        .as_deref()
        .is_some_and(|base| is_merged_rev(main, base, &head));
    Ok(BranchCheck {
        main: main.to_path_buf(),
        branch: branch.to_string(),
        head,
        base,
        unpushed,
        merged,
    })
}

/// Deletes the branch `check` describes, only while it still points where
/// it was checked. With risks it refuses unless `force`.
pub fn delete_branch(check: &BranchCheck, force: bool) -> Result<(), String> {
    if !force && !check.risks().is_empty() {
        return Err(format!(
            "The branch {} has {}",
            check.branch,
            check.risks().join(" and ")
        ));
    }
    let name = format!("refs/heads/{}", check.branch);
    git(&check.main, &["update-ref", "-d", &name, &check.head]).map_err(|_| {
        format!(
            "The branch {} changed since it was checked; check it again",
            check.branch
        )
    })?;
    let _ = git(
        &check.main,
        &[
            "config",
            "--remove-section",
            &format!("branch.{}", check.branch),
        ],
    );
    Ok(())
}

/// What [`end`] did with the branch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ended {
    /// Deleted because it was a merged task branch.
    pub deleted_branch: Option<String>,
    /// Kept: not merged, or not a branch agentex made.
    pub kept_branch: Option<String>,
}

/// Removes the worktree `check` describes and deletes its branch when
/// [`EndCheck::branch_to_delete`] says so. Refuses when the worktree changed
/// since the check (a new commit, a new change), and with risks unless
/// `force`, which discards them. The browser spaces its chats left are closed.
pub fn end(check: &EndCheck, force: bool) -> Result<Ended, String> {
    let changed = || {
        format!(
            "{} changed since it was checked; check it again",
            check.path.display()
        )
    };
    if head_of(&check.path).map_err(|_| changed())? != check.head
        || status_of(&check.path).map_err(|_| changed())?.0 != check.status
    {
        return Err(changed());
    }
    if !force && !check.safe() {
        return Err(format!(
            "{} has {}",
            check.path.display(),
            check.risks().join(" and ")
        ));
    }
    let repo = Repo {
        git_dir: check.git_dir.clone(),
        main: None,
    };
    let path = check.path.to_string_lossy().into_owned();
    let mut args = vec!["worktree", "remove"];
    // Without force, git's own check refuses a worktree with changes.
    if force {
        args.push("--force");
    }
    args.push(&path);
    let spaces = noted_spaces(&check.path);
    repo.git(&args)?;
    crate::browser::close_spaces(&spaces);
    let mut out = Ended {
        deleted_branch: None,
        kept_branch: None,
    };
    if let Some(branch) = check.branch_to_delete() {
        // Only while it still points where it was checked: a commit made
        // since (from another worktree) keeps the branch.
        let name = format!("refs/heads/{branch}");
        match repo.git(&["update-ref", "-d", &name, &check.head]) {
            Ok(_) => {
                let _ = repo.git(&["config", "--remove-section", &format!("branch.{branch}")]);
                out.deleted_branch = Some(branch.to_string());
            }
            Err(_) => out.kept_branch = Some(branch.to_string()),
        }
    } else {
        out.kept_branch = check.branch.clone();
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn a_worktree_notes_each_browser_space_once_and_forgets_them_with_it() {
        let dir = std::env::temp_dir().join(format!("agentex-spaces-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (main, wt) = task_fixture(&dir);
        for name in ["p/a", "p/b", "p/a"] {
            note_space(&wt, name);
            note_space(&main, name);
        }
        assert_eq!(noted_spaces(&wt), ["p/a", "p/b"]);
        assert!(noted_spaces(&main).is_empty());
        assert_eq!(git(&wt, &["status", "--porcelain"]).unwrap(), "");
        let file = spaces_file(&wt).unwrap();
        end(&check_end(&wt).unwrap(), true).unwrap();
        assert!(!file.exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_a_repositorys_own_checkout_is_its_main_one() {
        let dir = std::env::temp_dir().join(format!("agentex-main-co-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (main, wt) = task_fixture(&dir);
        assert!(is_main_checkout(&main));
        let sub = main.join("src");
        std::fs::create_dir_all(&sub).unwrap();
        assert!(is_main_checkout(&sub));
        assert!(!is_main_checkout(&wt));
        let plain = dir.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        assert!(!is_main_checkout(&plain));
        assert!(!is_main_checkout(&main.join(".git")));
        // A local chat's checkout has history too.
        assert!(is_local_checkout(&main) && is_local_checkout(&sub));
        assert!(!is_local_checkout(&wt) && !is_local_checkout(&plain));
        git(&plain, &["init", "-q", "-b", "main"]).unwrap();
        assert!(is_main_checkout(&plain) && !is_local_checkout(&plain));
        // An orphan branch has no commit, but its repository does.
        git(&main, &["checkout", "-q", "--orphan", "empty"]).unwrap();
        assert!(is_local_checkout(&main));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn slug_takes_the_first_line_with_words() {
        assert_eq!(
            slug("Fix the login bug\n\nMore details"),
            "fix-the-login-bug"
        );
        assert_eq!(
            slug("\n## #233: Task = chat + own worktree!"),
            "233-task-chat-own-worktree"
        );
        assert_eq!(
            slug("Añadir menú de configuración"),
            "anadir-menu-de-configuracion"
        );
        assert_eq!(
            slug("Don't crash on empty input"),
            "dont-crash-on-empty-input"
        );
        assert_eq!(
            slug("https://github.com/o/r/issues/1\nRetry failed uploads"),
            "retry-failed-uploads"
        );
        assert_eq!(slug("   \n!!! ???"), "task");
        assert_eq!(slug("ENG-142 Retry uploads"), "eng-142-retry-uploads");
    }

    #[test]
    fn slug_is_short_and_a_valid_branch_name() {
        let long = slug("one two three four five six seven eight nine ten");
        assert_eq!(long, "one-two-three-four-five-six");
        let wide = slug("internationalization localization accessibility performance");
        assert!(wide.len() <= MAX_SLUG, "{wide}");
        assert_eq!(wide, "internationalization-localization");
        let huge = slug(&"x".repeat(100));
        assert_eq!(huge.len(), MAX_SLUG);
        for s in [long, wide, huge] {
            assert!(!s.starts_with('-') && !s.ends_with('-') && !s.contains("--"));
            assert!(
                s.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
            );
        }
    }

    #[test]
    fn unique_adds_the_first_free_suffix() {
        assert_eq!(unique("fix", |_| false), "fix");
        let taken = ["fix", "fix-2", "fix-3"];
        assert_eq!(unique("fix", |n| taken.contains(&n)), "fix-4");
    }

    /// A bare `origin`, a clone `proj` with one commit on main, and the
    /// folder worktrees go in.
    struct Fixture {
        dir: PathBuf,
        proj: PathBuf,
        root: PathBuf,
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "agentex-taskwt-{name}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            let dir = {
                fs::create_dir_all(&dir).unwrap();
                fs::canonicalize(&dir).unwrap()
            };
            let origin = dir.join("origin.git");
            run(&dir, &["init", "-q", "--bare", "-b", "main", "origin.git"]);
            let seed = dir.join("seed");
            fs::create_dir_all(&seed).unwrap();
            run(&seed, &["init", "-q", "-b", "main", "."]);
            fs::write(seed.join("README"), "one\n").unwrap();
            run(&seed, &["add", "README"]);
            run(&seed, &["commit", "-qm", "first"]);
            run(&seed, &["push", "-q", origin.to_str().unwrap(), "main"]);
            run(&dir, &["clone", "-q", origin.to_str().unwrap(), "proj"]);
            Self {
                proj: dir.join("proj"),
                root: dir.join("wts"),
                dir,
            }
        }

        fn create(&self, text: &str) -> Created {
            create(&self.proj, text, Some(&self.root)).unwrap()
        }

        /// A commit on main in origin, made from the clone.
        fn land_on_main(&self, file: &str, text: &str) {
            fs::write(self.proj.join(file), text).unwrap();
            run(&self.proj, &["add", file]);
            run(&self.proj, &["commit", "-qm", file]);
            run(&self.proj, &["push", "-q", "origin", "main"]);
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn run(cwd: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
            .args(["-c", "commit.gpgsign=false"])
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

    #[test]
    fn creates_a_worktree_from_origin_main_with_a_unique_branch() {
        let f = Fixture::new("create");
        // Something lands on origin after the clone: the fetch picks it up.
        let other = f.dir.join("other");
        run(&f.dir, &["clone", "-q", "origin.git", "other"]);
        commit(&other, "NEW", "new\n");
        run(&other, &["push", "-q", "origin", "main"]);

        let a = f.create("Fix the login bug\nsteps…");
        assert_eq!(a.branch, "fix-the-login-bug");
        assert_eq!(a.base, "origin/main");
        assert_eq!(a.path, f.root.join("proj-fix-the-login-bug"));
        assert!(a.note.is_none(), "{:?}", a.note);
        assert!(
            a.path.join("NEW").is_file(),
            "branches from the fetched main"
        );
        let head = run(&a.path, &["rev-parse", "HEAD"]);
        assert_eq!(head, run(&f.proj, &["rev-parse", "origin/main"]));
        // No upstream: a push makes the task's own branch.
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&a.path)
                .args(["rev-parse", "--abbrev-ref", "@{upstream}"])
                .output()
                .unwrap()
                .stdout
                .is_empty()
        );

        // The same task again, and once more from inside a worktree.
        let b = f.create("Fix the login bug");
        assert_eq!(b.branch, "fix-the-login-bug-2");
        let c = create(&a.path, "Fix the login bug", Some(&f.root)).unwrap();
        assert_eq!(c.branch, "fix-the-login-bug-3");
        assert_eq!(main_checkout(&c.path).unwrap(), f.proj);

        // A folder in the way counts as taken too.
        fs::create_dir_all(f.root.join("proj-docs")).unwrap();
        assert_eq!(f.create("Docs").branch, "docs-2");
    }

    #[test]
    fn a_branch_on_the_remote_is_taken() {
        let f = Fixture::new("remote-taken");
        run(&f.proj, &["push", "-q", "origin", "main:refs/heads/retry"]);
        run(&f.proj, &["fetch", "-q", "origin"]);
        assert_eq!(f.create("Retry").branch, "retry-2");
    }

    #[test]
    fn without_a_remote_the_branch_starts_from_head() {
        let f = Fixture::new("no-remote");
        run(&f.proj, &["remote", "remove", "origin"]);
        let c = f.create("Local only");
        assert_eq!(c.base, "HEAD");
        assert!(c.note.is_some());
        assert!(c.path.join("README").is_file());
    }

    #[test]
    fn a_fresh_task_ends_cleanly_and_deletes_its_branch() {
        let f = Fixture::new("fresh");
        let c = f.create("Nothing done");
        let check = check_end(&c.path).unwrap();
        assert_eq!(check.main, f.proj);
        assert_eq!(check.branch.as_deref(), Some("nothing-done"));
        assert!(check.safe(), "{:?}", check.risks());
        assert!(check.merged);
        let ended = end(&check, false).unwrap();
        assert_eq!(ended.deleted_branch.as_deref(), Some("nothing-done"));
        assert!(!c.path.exists());
        assert!(!ref_exists(&f.proj, "refs/heads/nothing-done"));
    }

    #[test]
    fn uncommitted_changes_refuse_unless_forced() {
        let f = Fixture::new("dirty");
        let c = f.create("Dirty");
        fs::write(c.path.join("untracked.txt"), "work\n").unwrap();
        fs::write(c.path.join("README"), "changed\n").unwrap();
        let check = check_end(&c.path).unwrap();
        assert_eq!(check.changes, 2);
        assert_eq!(check.risks(), vec!["2 uncommitted changes".to_string()]);
        let err = end(&check, false).unwrap_err();
        assert!(err.contains("uncommitted"), "{err}");
        assert!(c.path.join("untracked.txt").is_file(), "nothing removed");
        // Forced: the worktree goes; a fresh branch has nothing to lose.
        end(&check, true).unwrap();
        assert!(!c.path.exists());
    }

    #[test]
    fn unmerged_commits_keep_the_branch_and_are_not_a_risk() {
        let f = Fixture::new("unpushed");
        let c = f.create("Feature");
        commit(&c.path, "feature.txt", "feature\n");
        let check = check_end(&c.path).unwrap();
        assert_eq!(check.unpushed, 1);
        assert!(!check.merged);
        // The branch stays, so its commits are not lost.
        assert!(check.safe(), "{:?}", check.risks());
        assert_eq!(check.branch_to_delete(), None);
        let ended = end(&check, false).unwrap();
        assert_eq!(ended.kept_branch.as_deref(), Some("feature"));
        assert!(!c.path.exists());
        assert!(ref_exists(&f.proj, "refs/heads/feature"));
    }

    #[test]
    fn commits_on_no_branch_are_a_risk() {
        let f = Fixture::new("detached");
        let c = f.create("Detached");
        run(&c.path, &["checkout", "-q", "--detach"]);
        commit(&c.path, "loose.txt", "loose\n");
        let check = check_end(&c.path).unwrap();
        assert_eq!(check.branch, None);
        assert_eq!(check.risks(), vec!["1 commit on no branch".to_string()]);
        assert!(end(&check, false).is_err());
        assert!(c.path.is_dir());
    }

    #[test]
    fn a_later_check_is_covered_only_when_it_loses_no_more() {
        let f = Fixture::new("covers");
        let c = f.create("Covers");
        let first = check_end(&c.path).unwrap();
        assert!(first.covers(&check_end(&c.path).unwrap()));
        // A new commit: the branch is no longer merged, so it is kept.
        commit(&c.path, "late.txt", "late\n");
        let committed = check_end(&c.path).unwrap();
        assert!(!first.covers(&committed));
        // A new uncommitted change is a new risk.
        fs::write(c.path.join("new.txt"), "x\n").unwrap();
        let dirty = check_end(&c.path).unwrap();
        assert!(!committed.covers(&dirty));
        // Files git ignores, where there were none, are deleted too.
        let mut none = first.clone();
        none.ignored = 0;
        let mut some = first.clone();
        some.ignored = 2;
        assert!(!none.covers(&some));
        assert!(some.covers(&none));
    }

    #[test]
    fn a_stale_check_refuses_and_never_deletes_new_commits() {
        let f = Fixture::new("stale");
        let c = f.create("Stale");
        let check = check_end(&c.path).unwrap();
        assert!(check.merged && check.branch_to_delete().is_some());
        // Something commits while the confirmation is open.
        commit(&c.path, "late.txt", "late\n");
        let err = end(&check, true).unwrap_err();
        assert!(err.contains("changed since"), "{err}");
        assert!(c.path.is_dir());
        assert!(ref_exists(&f.proj, "refs/heads/stale"));
        // A new change counts too, even when forced.
        let check = check_end(&c.path).unwrap();
        fs::write(c.path.join("new.txt"), "x\n").unwrap();
        assert!(end(&check, true).unwrap_err().contains("changed since"));
    }

    #[test]
    fn only_task_branches_are_deleted_and_never_the_base() {
        let f = Fixture::new("not-task");
        // A worktree the user made by hand: removed, its branch kept.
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
                "origin/main",
            ],
        );
        let check = check_end(&manual).unwrap();
        assert!(check.merged && !check.task);
        assert_eq!(check.branch_to_delete(), None);
        assert_eq!(
            end(&check, false).unwrap().kept_branch.as_deref(),
            Some("manual")
        );
        assert!(ref_exists(&f.proj, "refs/heads/manual"));

        // Even marked as a task, the base branch itself is never deleted.
        run(&f.proj, &["checkout", "-q", "-b", "elsewhere"]);
        let wt = f.dir.join("main-wt");
        run(
            &f.proj,
            &["worktree", "add", "-q", wt.to_str().unwrap(), "main"],
        );
        run(&f.proj, &["config", "branch.main.agentex-task", "true"]);
        let check = check_end(&wt).unwrap();
        assert!(check.merged && check.task);
        assert_eq!(check.branch_to_delete(), None);
        end(&check, false).unwrap();
        assert!(ref_exists(&f.proj, "refs/heads/main"));
    }

    #[test]
    fn only_a_marked_linked_worktree_is_a_task() {
        let f = Fixture::new("is-task");
        let c = f.create("Fix login");
        assert_eq!(task_branch(&c.path).as_deref(), Some(c.branch.as_str()));
        // The project's own checkout, even on a marked branch.
        run(&f.proj, &["config", "branch.main.agentex-task", "true"]);
        assert_eq!(task_branch(&f.proj), None);
        // A worktree the user made.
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
            ],
        );
        assert_eq!(task_branch(&manual), None);
        assert_eq!(task_branch(&f.dir), None, "not a repository");
        // A marked branch whose name could add words to a rule.
        let odd = f.dir.join("odd");
        run(
            &f.proj,
            &["worktree", "add", "-q", "-b", "a+b", odd.to_str().unwrap()],
        );
        run(&f.proj, &["config", "branch.a+b.agentex-task", "true"]);
        assert_eq!(task_branch(&odd), None);
    }

    #[test]
    fn without_a_remote_only_commits_past_the_base_are_unpushed() {
        let f = Fixture::new("local-count");
        commit(&f.proj, "second.txt", "2\n");
        run(&f.proj, &["remote", "remove", "origin"]);
        let c = f.create("Local work");
        commit(&c.path, "work.txt", "w\n");
        let check = check_end(&c.path).unwrap();
        assert_eq!(check.base.as_deref(), Some("main"));
        assert_eq!(check.unpushed, 1, "not the whole history");
        assert!(!check.merged);
    }

    #[test]
    fn a_slug_clashing_with_slash_branches_is_taken() {
        let f = Fixture::new("slash");
        run(&f.proj, &["branch", "retry/x"]);
        assert_eq!(f.create("Retry").branch, "retry-2");
        run(&f.proj, &["push", "-q", "origin", "main:refs/heads/docs/y"]);
        assert_eq!(f.create("Docs").branch, "docs-2");
    }

    #[test]
    fn a_bare_repository_layout_works() {
        let f = Fixture::new("bare");
        run(
            &f.dir,
            &["clone", "-q", "--bare", "origin.git", "proj2.git"],
        );
        let bare = f.dir.join("proj2.git");
        run(
            &bare,
            &[
                "config",
                "remote.origin.fetch",
                "+refs/heads/*:refs/remotes/origin/*",
            ],
        );
        run(&bare, &["fetch", "-q", "origin"]);
        let work = f.dir.join("work");
        run(
            &bare,
            &["worktree", "add", "-q", work.to_str().unwrap(), "main"],
        );
        let c = create(&work, "Bare task", Some(&f.root)).unwrap();
        assert_eq!(c.path, f.root.join("proj2-bare-task"));
        assert_eq!(main_checkout(&c.path).unwrap(), bare);
        let check = check_end(&c.path).unwrap();
        assert!(check.task && check.merged);
        assert_eq!(
            end(&check, false).unwrap().deleted_branch.as_deref(),
            Some("bare-task")
        );
        assert!(!c.path.exists());
        assert!(!ref_exists(&bare, "refs/heads/bare-task"));
    }

    #[test]
    fn discard_removes_a_fresh_task() {
        let f = Fixture::new("discard");
        let c = f.create("Never started");
        discard(&c).unwrap();
        assert!(!c.path.exists());
        assert!(!ref_exists(&f.proj, "refs/heads/never-started"));
    }

    #[test]
    fn ignored_files_are_counted_and_do_not_block() {
        let f = Fixture::new("ignored");
        let c = f.create("Ignored");
        fs::write(c.path.join(".gitignore"), ".env.local\n").unwrap();
        run(&c.path, &["add", ".gitignore"]);
        run(&c.path, &["commit", "-qm", "ignore"]);
        run(&c.path, &["push", "-q", "origin", "HEAD:main"]);
        fs::write(c.path.join(".env.local"), "SECRET=1\n").unwrap();
        let check = check_end(&c.path).unwrap();
        assert_eq!((check.changes, check.ignored), (0, 1));
        assert!(check.safe());
        // git removes a worktree with only ignored files without --force.
        end(&check, false).unwrap();
        assert!(!c.path.exists());
        assert!(
            !run(&f.proj, &["worktree", "list"]).contains("proj-ignored"),
            "git no longer lists it"
        );
    }

    #[test]
    fn a_failed_task_marker_leaves_nothing_behind() {
        let f = Fixture::new("marker-fails");
        // A config file git can't write: the lock file is in the way.
        fs::write(f.proj.join(".git/config.lock"), "").unwrap();
        let err = create(&f.proj, "Half made", Some(&f.root))
            .unwrap_err()
            .to_string();
        assert!(err.contains("lock"), "{err}");
        fs::remove_file(f.proj.join(".git/config.lock")).unwrap();
        assert!(!f.root.join("proj-half-made").exists());
        assert!(!ref_exists(&f.proj, "refs/heads/half-made"));
        assert!(!run(&f.proj, &["worktree", "list"]).contains("half-made"));
    }

    #[test]
    fn merged_branches_are_deleted_even_when_squashed() {
        let f = Fixture::new("merged");
        // Merged as is (fast-forward).
        let a = f.create("Plain merge");
        commit(&a.path, "a.txt", "a\n");
        run(&a.path, &["push", "-q", "origin", "HEAD:main"]);
        let check = check_end(&a.path).unwrap();
        assert!(check.merged && check.safe(), "{check:?}");
        assert_eq!(
            end(&check, false).unwrap().deleted_branch.as_deref(),
            Some("plain-merge")
        );

        // Squashed into one commit on main, after main moved on.
        let b = f.create("Squash me");
        commit(&b.path, "b1.txt", "b1\n");
        commit(&b.path, "b2.txt", "b2\n");
        run(&f.proj, &["pull", "-q", "--ff-only"]);
        f.land_on_main("other.txt", "other\n");
        run(&f.proj, &["merge", "-q", "--squash", "squash-me"]);
        run(&f.proj, &["commit", "-qm", "Squash me (#1)"]);
        run(&f.proj, &["push", "-q", "origin", "main"]);
        let check = check_end(&b.path).unwrap();
        assert_eq!(check.unpushed, 2);
        assert!(check.merged, "{check:?}");
        assert!(check.safe());
        end(&check, false).unwrap();
        assert!(!ref_exists(&f.proj, "refs/heads/squash-me"));
    }

    #[test]
    fn record_adds_to_the_mapping_and_keeps_the_rest() {
        let f = Fixture::new("record");
        let file = f.dir.join("data/worktrees.json");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(
            &file,
            r#"{"/old":{"main_cwd":"/m","branch":"b","exists":false}}"#,
        )
        .unwrap();
        let c = f.create("Recorded");
        record_at(&file, &c.path, &f.proj, &c.branch);
        let map: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(map["/old"]["branch"], "b");
        let entry = &map[c.path.to_str().unwrap()];
        assert_eq!(entry["main_cwd"], f.proj.to_str().unwrap());
        assert_eq!(entry["branch"], "recorded");
        assert_eq!(entry["exists"], true);
    }

    #[test]
    fn the_main_checkout_is_not_a_task() {
        let f = Fixture::new("main");
        let err = check_end(&f.proj).unwrap_err();
        assert!(err.contains("own checkout"), "{err}");
    }

    #[test]
    fn a_leftover_branch_is_deleted_only_when_its_work_is_safe() {
        let f = Fixture::new("leftover");
        // A subagent's branch with nothing of its own: merged, deleted.
        run(&f.proj, &["branch", "worktree-agent-a1"]);
        let check = check_branch(&f.proj, "worktree-agent-a1").unwrap();
        assert!(check.merged && check.risks().is_empty(), "{check:?}");
        delete_branch(&check, false).unwrap();
        assert!(!ref_exists(&f.proj, "refs/heads/worktree-agent-a1"));

        // With a commit nowhere else: deleting it loses that commit.
        let c = f.create("Agent work");
        commit(&c.path, "work.txt", "work\n");
        let branch = c.branch.clone();
        // Checked out in a worktree: refused.
        let err = check_branch(&f.proj, &branch).unwrap_err();
        assert!(err.contains("checked out"), "{err}");
        end(&check_end(&c.path).unwrap(), false).unwrap();
        let check = check_branch(&f.proj, &branch).unwrap();
        assert_eq!(check.risks(), vec!["1 commit not pushed".to_string()]);
        assert!(delete_branch(&check, false).is_err());
        assert!(ref_exists(&f.proj, &format!("refs/heads/{branch}")));
        delete_branch(&check, true).unwrap();
        assert!(!ref_exists(&f.proj, &format!("refs/heads/{branch}")));
        assert!(check_branch(&f.proj, &branch).is_err());
    }
}
