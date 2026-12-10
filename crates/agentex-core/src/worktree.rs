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
const FETCH_TIMEOUT: Duration = Duration::from_secs(60);
const GIT_TIMEOUT: Duration = Duration::from_secs(60);
/// The longest branch name made from a task's text, before a `-2` suffix.
const MAX_SLUG: usize = 40;
const MAX_WORDS: usize = 6;

fn git_for(cwd: &Path, args: &[&str], timeout: Duration) -> Result<String, String> {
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

fn git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    git_for(cwd, args, GIT_TIMEOUT)
}

fn git_ok(cwd: &Path, args: &[&str]) -> bool {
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

/// The checkout the repository holding `cwd` was cloned to, also from
/// inside one of its linked worktrees.
pub fn main_checkout(cwd: &Path) -> Result<PathBuf, String> {
    let common = git(
        cwd,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .map_err(|_| format!("{} is not in a git repository", cwd.display()))?;
    let common = PathBuf::from(common.trim());
    if common.file_name().is_some_and(|n| n == ".git")
        && let Some(main) = common.parent()
    {
        return Ok(main.to_path_buf());
    }
    // A checkout whose git folder lives elsewhere (--separate-git-dir).
    let top = git(cwd, &["rev-parse", "--show-toplevel"])
        .map_err(|_| "a bare repository has no checkout to branch from".to_string())?;
    Ok(PathBuf::from(top.trim()))
}

fn has_origin(main: &Path) -> bool {
    git_ok(main, &["remote", "get-url", "origin"])
}

fn fetch(main: &Path) -> Result<(), String> {
    git_for(main, &["fetch", "--quiet", "origin"], FETCH_TIMEOUT).map(|_| ())
}

/// The remote's default branch as fetched (`origin/main`): what `origin/HEAD`
/// names, else `origin/main` or `origin/master`.
pub fn base_ref(main: &Path) -> Option<String> {
    if let Ok(name) = git(
        main,
        &[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
    ) {
        let name = name.trim();
        if !name.is_empty() && ref_exists(main, &format!("refs/remotes/{name}")) {
            return Some(name.to_string());
        }
    }
    ["main", "master"]
        .into_iter()
        .find(|b| ref_exists(main, &format!("refs/remotes/origin/{b}")))
        .map(|b| format!("origin/{b}"))
}

fn ref_exists(cwd: &Path, name: &str) -> bool {
    git_ok(cwd, &["show-ref", "--verify", "--quiet", name])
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

/// Makes a worktree for a task described by `text`, in the repository
/// holding `cwd`: fetches origin, then adds a worktree on a new branch named
/// after the task (made unique) from the remote's default branch. `root`
/// overrides where it goes (see the module docs). The branch does not track
/// `origin/main`, so a later push makes a branch of its own.
pub fn create(cwd: &Path, text: &str, root: Option<&Path>) -> Result<Created, String> {
    let main = main_checkout(cwd)?;
    let mut note = None;
    let base = if has_origin(&main) {
        let fetched = fetch(&main);
        match (base_ref(&main), fetched) {
            (Some(base), Ok(())) => base,
            (Some(base), Err(e)) => {
                note = Some(format!(
                    "Could not fetch origin ({e}); the branch starts from {base} as last fetched."
                ));
                base
            }
            (None, _) => {
                note = Some("origin has no main branch; the branch starts from HEAD.".into());
                "HEAD".into()
            }
        }
    } else {
        note = Some("No origin remote; the branch starts from HEAD.".into());
        "HEAD".into()
    };
    let project = main
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "project".into());
    let root = match root {
        Some(root) => root.to_path_buf(),
        None => main
            .parent()
            .map(Path::to_path_buf)
            .ok_or("the project has no parent folder to put worktrees in")?,
    };
    let folder = |branch: &str| root.join(format!("{project}-{branch}"));
    let branch = unique(&slug(text), |b| {
        ref_exists(&main, &format!("refs/heads/{b}"))
            || ref_exists(&main, &format!("refs/remotes/origin/{b}"))
            || folder(b).exists()
    });
    let path = folder(&branch);
    std::fs::create_dir_all(&root).map_err(|e| format!("{}: {e}", root.display()))?;
    let path_arg = path.to_string_lossy().into_owned();
    git(
        &main,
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
    Ok(Created {
        path,
        branch,
        base,
        note,
    })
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
    /// The checkout it was made from, where git commands run once it is gone.
    pub main: PathBuf,
    /// None for a detached checkout.
    pub branch: Option<String>,
    /// What the branch was compared with, e.g. `origin/main`.
    pub base: Option<String>,
    /// Uncommitted changes, untracked files included.
    pub changes: usize,
    /// Commits on no remote branch.
    pub unpushed: usize,
    /// Whether the branch's work is in `base`: merged, rebased, squashed,
    /// or no commits of its own.
    pub merged: bool,
}

impl EndCheck {
    /// What would be lost, one line each; empty when nothing would.
    pub fn risks(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.changes > 0 {
            out.push(plural(self.changes, "uncommitted change"));
        }
        if !self.merged && self.unpushed > 0 {
            out.push(format!(
                "{} not pushed or merged",
                plural(self.unpushed, "commit")
            ));
        }
        out
    }

    pub fn safe(&self) -> bool {
        self.risks().is_empty()
    }

    /// The branch deleted when the task ends: only a merged one.
    pub fn branch_to_delete(&self) -> Option<&str> {
        self.branch.as_deref().filter(|_| self.merged)
    }
}

fn plural(n: usize, what: &str) -> String {
    if n == 1 {
        format!("1 {what}")
    } else {
        format!("{n} {what}s")
    }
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
    let main = main_checkout(&path)?;
    let branch = git(&path, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .ok()
        .map(|b| b.trim().to_string())
        .filter(|b| !b.is_empty());
    if has_origin(&main) {
        // Offline, the last fetch still answers.
        let _ = fetch(&main);
    }
    let base = base_ref(&main).or_else(|| {
        // No remote: the main checkout's branch is where work lands.
        git(&main, &["symbolic-ref", "--quiet", "--short", "HEAD"])
            .ok()
            .map(|b| b.trim().to_string())
            .filter(|b| !b.is_empty() && branch.as_deref() != Some(b))
    });
    let changes = git(
        &path,
        &["status", "--porcelain", "--untracked-files=normal"],
    )?
    .lines()
    .count();
    let unpushed = git(
        &path,
        &["rev-list", "--count", "HEAD", "--not", "--remotes"],
    )?
    .trim()
    .parse()
    .unwrap_or(0);
    let merged = base.as_deref().is_some_and(|base| is_merged(&path, base));
    Ok(EndCheck {
        path,
        main,
        branch,
        base,
        changes,
        unpushed,
        merged,
    })
}

/// Whether HEAD's work is already in `base`: HEAD is an ancestor of it, or
/// every commit has an equal one there, or the whole branch as one commit
/// does (a squash merge).
fn is_merged(path: &Path, base: &str) -> bool {
    if git_ok(path, &["merge-base", "--is-ancestor", "HEAD", base]) {
        return true;
    }
    let cherry_clean = |head: &str| {
        git(path, &["cherry", base, head])
            .is_ok_and(|out| out.lines().all(|l| l.starts_with('-')) && !out.trim().is_empty())
    };
    if cherry_clean("HEAD") {
        return true;
    }
    // The branch squashed into one commit on its merge base, compared by
    // patch with what the base has gained since.
    let Ok(fork) = git(path, &["merge-base", base, "HEAD"]) else {
        return false;
    };
    let Ok(squashed) = git(
        path,
        &[
            "-c",
            "user.name=agentex",
            "-c",
            "user.email=agentex@localhost",
            "commit-tree",
            "--no-gpg-sign",
            "HEAD^{tree}",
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

/// What [`end`] did with the branch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ended {
    /// Deleted because it was merged.
    pub deleted_branch: Option<String>,
    /// Kept because it was not merged (it may still be pushed).
    pub kept_branch: Option<String>,
}

/// Removes the worktree `check` describes and deletes its branch when merged.
/// With risks it refuses unless `force`, which discards them.
pub fn end(check: &EndCheck, force: bool) -> Result<Ended, String> {
    if !force && !check.safe() {
        return Err(format!(
            "{} has {}",
            check.path.display(),
            check.risks().join(" and ")
        ));
    }
    let path = check.path.to_string_lossy().into_owned();
    let mut args = vec!["worktree", "remove"];
    if force {
        args.push("--force");
    }
    args.push(&path);
    git(&check.main, &args)?;
    let mut out = Ended {
        deleted_branch: None,
        kept_branch: None,
    };
    if let Some(branch) = check.branch_to_delete() {
        // -D: a squash-merged branch is merged, though git can't tell.
        git(&check.main, &["branch", "-D", branch])?;
        out.deleted_branch = Some(branch.to_string());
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
    fn unpushed_commits_are_a_risk_and_an_unmerged_branch_is_kept() {
        let f = Fixture::new("unpushed");
        let c = f.create("Feature");
        commit(&c.path, "feature.txt", "feature\n");
        let check = check_end(&c.path).unwrap();
        assert_eq!(check.unpushed, 1);
        assert!(!check.merged);
        assert_eq!(
            check.risks(),
            vec!["1 commit not pushed or merged".to_string()]
        );
        assert!(end(&check, false).is_err());
        assert!(c.path.is_dir());

        // Pushed but not merged: safe to remove, but the branch stays.
        run(&c.path, &["push", "-q", "origin", "feature"]);
        let check = check_end(&c.path).unwrap();
        assert!(check.safe(), "{:?}", check.risks());
        assert!(!check.merged);
        assert_eq!(check.branch_to_delete(), None);
        let ended = end(&check, false).unwrap();
        assert_eq!(ended.kept_branch.as_deref(), Some("feature"));
        assert!(!c.path.exists());
        assert!(ref_exists(&f.proj, "refs/heads/feature"));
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
}
