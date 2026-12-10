//! Read-only git metadata used by the header and sidebar. No command here
//! changes the repository.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// A repository discovered by walking up from a task's folder.
pub(crate) struct Repository {
    pub(crate) root: PathBuf,
    pub(crate) common_dir: PathBuf,
    pub(crate) branch: String,
}

/// A linked worktree, resolved without running git.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LinkedWorktree {
    pub(crate) main_cwd: PathBuf,
    pub(crate) branch: String,
    pub(crate) exists: bool,
}

/// Canonicalize existing paths for identity; retain a lexical fallback for
/// removed folders and platforms where canonicalization fails.
pub(crate) fn path_key(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| {
        // /var and /private/var are the same folder on macOS. Canonicalize
        // the nearest surviving parent so removing a folder does not change
        // the identity of its persisted mapping.
        if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
            let parent = std::fs::canonicalize(parent).unwrap_or_else(|_| path_key(parent));
            parent.join(name)
        } else {
            normalize(path.to_path_buf())
        }
    })
}

/// The render-safe, precomputed metadata for one distinct session folder.
#[derive(Clone, Debug)]
pub(crate) struct FolderInfo {
    /// Canonical identity of the session's own folder.
    pub(crate) key: PathBuf,
    /// Canonical identity used to group linked worktrees with their project.
    pub(crate) project_key: PathBuf,
    /// The raw path to display and pass to project actions. Prefer the main
    /// project's raw spelling from sessions/current when one is available.
    pub(crate) project_cwd: PathBuf,
    pub(crate) linked: Option<LinkedWorktree>,
    /// Current branch discovered during refresh, including ordinary repos.
    pub(crate) branch: Option<String>,
}

/// Persistent canonical mappings plus a raw-cwd lookup table for rendering.
/// No method used by rendering touches the filesystem.
#[derive(Default)]
pub(crate) struct WorktreeMap {
    saved: HashMap<PathBuf, LinkedWorktree>,
    folders: HashMap<PathBuf, FolderInfo>,
}

impl FolderInfo {
    /// The same visibility rule used to build project rows. Both identities
    /// and hidden keys are precomputed; this performs no filesystem I/O.
    pub(crate) fn in_project(
        &self,
        project_key: &Path,
        hidden: &std::collections::HashSet<PathBuf>,
    ) -> bool {
        !hidden.contains(&self.key)
            && !hidden.contains(&self.project_key)
            && self.project_key == project_key
    }
}

impl WorktreeMap {
    pub(crate) fn linked(&self, cwd: &Path) -> Option<LinkedWorktree> {
        self.folders.get(cwd)?.linked.clone()
    }

    pub(crate) fn info(&self, cwd: &Path) -> Option<&FolderInfo> {
        self.folders.get(cwd)
    }

    /// Loads the persistent fallback and computes every distinct folder once.
    /// Rendering only consumes the resulting raw-path lookup table.
    pub(crate) fn refresh(&mut self, folders: impl IntoIterator<Item = PathBuf>) {
        self.refresh_at(folders, Self::file());
    }

    fn refresh_at(&mut self, folders: impl IntoIterator<Item = PathBuf>, file: PathBuf) {
        let mut distinct = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for cwd in folders {
            if seen.insert(cwd.clone()) {
                distinct.push(cwd);
            }
        }
        if self.saved.is_empty() {
            self.load(&file);
        }
        let keyed: Vec<(PathBuf, PathBuf)> = distinct
            .iter()
            .map(|cwd| (cwd.clone(), path_key(cwd)))
            .collect();
        let keys: HashMap<PathBuf, PathBuf> = keyed.iter().cloned().collect();
        let mut changed = false;
        // Main checkouts seen in this refresh, for finding worktrees that were
        // removed before their mapping could be recorded.
        let mut mains: Vec<PathBuf> = Vec::new();
        for (cwd, key) in &keyed {
            let exists = cwd.is_dir();
            let current = exists
                .then(|| linked_worktree_with_exists(cwd, true))
                .flatten();
            if let Some(current) = &current {
                push_unique(&mut mains, current.main_cwd.clone());
                if self.saved.get(key) != Some(current) {
                    self.saved.insert(key.clone(), current.clone());
                    changed = true;
                }
            } else if exists {
                // A folder that used to be linked may now be an ordinary
                // checkout. Misses are never cached permanently.
                changed |= self.saved.remove(key).is_some();
                if let Some(main) = main_checkout_of(cwd) {
                    push_unique(&mut mains, main);
                }
            } else if let Some(saved) = self.saved.get_mut(key) {
                // Keep the grouping, but refresh the cached existence flag.
                changed |= saved.exists;
                saved.exists = false;
                // A mapping recorded through another linked worktree still
                // belongs to the project both of them came from.
                let main = main_checkout(&saved.main_cwd);
                changed |= main != saved.main_cwd;
                saved.main_cwd = main;
            }
        }
        // A folder removed before the map ever saw it leaves only git's
        // bookkeeping behind; use it so the task keeps its project.
        for (cwd, key) in &keyed {
            if cwd.is_dir() || self.saved.contains_key(key) {
                continue;
            }
            if let Some(recovered) = recover_removed_worktree(key, &mains) {
                self.saved.insert(key.clone(), recovered);
                changed = true;
            }
        }
        if changed {
            self.save(&file);
        }

        self.folders.clear();
        for (cwd, key) in keyed {
            let exists = cwd.is_dir();
            let linked = self.saved.get(&key).cloned();
            let (project_key, project_cwd) = match &linked {
                Some(linked) => {
                    let main_key = path_key(&linked.main_cwd);
                    let raw_main = distinct
                        .iter()
                        .find(|raw| keys.get(*raw) == Some(&main_key))
                        .cloned()
                        .unwrap_or_else(|| linked.main_cwd.clone());
                    (main_key, raw_main)
                }
                None => (key.clone(), cwd.clone()),
            };
            self.folders.insert(
                cwd.clone(),
                FolderInfo {
                    key,
                    project_key,
                    project_cwd,
                    branch: if exists {
                        linked
                            .as_ref()
                            .map(|w| w.branch.clone())
                            .or_else(|| repository(&cwd).map(|repo| repo.branch))
                    } else {
                        linked.as_ref().map(|w| w.branch.clone())
                    },
                    linked,
                },
            );
        }
    }

    #[cfg(test)]
    pub(crate) fn refresh_at_for_test(
        &mut self,
        folders: impl IntoIterator<Item = PathBuf>,
        file: PathBuf,
    ) {
        self.refresh_at(folders, file);
    }

    fn file() -> PathBuf {
        agentex_core::session::data_dir().join("worktrees.json")
    }

    fn load(&mut self, file: &Path) {
        let Ok(text) = std::fs::read_to_string(file) else {
            return;
        };
        let Ok(saved) = serde_json::from_str::<HashMap<PathBuf, LinkedWorktree>>(&text) else {
            return;
        };
        self.saved = saved
            .iter()
            .map(|(cwd, linked)| {
                let mut linked = linked.clone();
                linked.exists = cwd.is_dir();
                (path_key(cwd), linked)
            })
            .collect();
    }

    fn save(&self, path: &Path) {
        let Ok(text) = serde_json::to_string(&self.saved) else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, text).is_ok() {
                let _ = std::fs::rename(tmp, path);
            }
        }
    }
}

fn head_branch(git_dir: &Path) -> Option<String> {
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let head = head.trim();
    if let Some(name) = head.strip_prefix("ref: ") {
        return Some(
            name.strip_prefix("refs/heads/")
                .or_else(|| name.strip_prefix("refs/remotes/"))
                .unwrap_or(name)
                .to_string(),
        );
    }
    Some(head.chars().take(7).collect())
}

/// Resolves `.` and `..` lexically, without requiring the folder to exist.
fn normalize(path: PathBuf) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Finds the repository holding `cwd`, including linked worktrees and
/// subfolders. Reading a few small files is safe on the UI thread.
pub(crate) fn repository(cwd: &Path) -> Option<Repository> {
    let mut dir = Some(cwd);
    while let Some(d) = dir {
        let git = d.join(".git");
        let (git_dir, common_dir) = if git.is_dir() {
            (git.clone(), git)
        } else if git.is_file() {
            let text = std::fs::read_to_string(&git).ok()?;
            let path = text.strip_prefix("gitdir:")?.trim();
            let git_dir = normalize(d.join(path));
            let common = std::fs::read_to_string(git_dir.join("commondir")).ok();
            let common_dir = match common {
                Some(path) => normalize(git_dir.join(path.trim())),
                None => git_dir.clone(),
            };
            (git_dir, common_dir)
        } else {
            dir = d.parent();
            continue;
        };
        let branch = head_branch(&git_dir)?;
        return Some(Repository {
            root: d.to_path_buf(),
            common_dir,
            branch,
        });
    }
    None
}

/// The main project and branch for a linked worktree. The caller caches this
/// so a folder removed later stays grouped where it was.
pub(crate) fn linked_worktree(cwd: &Path) -> Option<LinkedWorktree> {
    linked_worktree_with_exists(cwd, cwd.is_dir())
}

fn linked_worktree_with_exists(cwd: &Path, exists: bool) -> Option<LinkedWorktree> {
    let repo = repository(cwd)?;
    // A submodule and a --separate-git-dir checkout have a gitdir file but no
    // commondir. Bare repositories have no main working folder to group under.
    let git_file = std::fs::read_to_string(repo.root.join(".git")).ok()?;
    let git_dir = normalize(repo.root.join(git_file.strip_prefix("gitdir:")?.trim()));
    if !git_dir.join("commondir").is_file() {
        return None;
    }
    if git_dir.parent()?.parent()? != repo.common_dir {
        return None;
    }
    if git_dir.parent()?.file_name()? != "worktrees" {
        return None;
    }
    let main_cwd = if repo.common_dir.file_name().is_some_and(|n| n == ".git") {
        repo.common_dir.parent()?.to_path_buf()
    } else {
        return None;
    };
    Some(LinkedWorktree {
        main_cwd,
        branch: repo.branch,
        exists,
    })
}

/// The main checkout of an ordinary folder's repository, when it has linked
/// worktrees whose bookkeeping can be read.
fn main_checkout_of(cwd: &Path) -> Option<PathBuf> {
    let common = repository(cwd)?.common_dir;
    if common.file_name().and_then(|n| n.to_str()) != Some(".git")
        || !common.join("worktrees").is_dir()
    {
        return None;
    }
    common.parent().map(Path::to_path_buf)
}

/// Follows linked worktrees up to the checkout the repository was cloned to.
/// A mapping recorded through an intermediate worktree still groups with the
/// project both of them came from.
fn main_checkout(cwd: &Path) -> PathBuf {
    let mut main = cwd.to_path_buf();
    for _ in 0..8 {
        let Some(linked) = linked_worktree(&main) else {
            break;
        };
        if path_key(&linked.main_cwd) == path_key(&main) {
            break;
        }
        main = linked.main_cwd;
    }
    main
}

/// Finds git's record of a worktree removed before the map saw it:
/// `<main>/.git/worktrees/<name>/gitdir` names the folder it was checked out
/// to. Only main checkouts seen in this refresh are searched.
fn recover_removed_worktree(key: &Path, mains: &[PathBuf]) -> Option<LinkedWorktree> {
    for main in mains {
        let Ok(entries) = std::fs::read_dir(main.join(".git/worktrees")) else {
            continue;
        };
        for entry in entries.flatten() {
            let admin = entry.path();
            let Ok(text) = std::fs::read_to_string(admin.join("gitdir")) else {
                continue;
            };
            let raw = PathBuf::from(text.trim());
            let git_file = if raw.is_absolute() {
                normalize(raw)
            } else {
                normalize(admin.join(raw))
            };
            if git_file.file_name().and_then(|n| n.to_str()) != Some(".git") {
                continue;
            }
            let Some(root) = git_file.parent() else {
                continue;
            };
            if path_key(root) != key {
                continue;
            }
            return Some(LinkedWorktree {
                main_cwd: main.clone(),
                branch: head_branch(&admin).unwrap_or_default(),
                exists: false,
            });
        }
    }
    None
}

fn push_unique(list: &mut Vec<PathBuf>, value: PathBuf) {
    if !list.contains(&value) {
        list.push(value);
    }
}

#[derive(Default)]
pub(crate) struct GitSnapshot {
    pub(crate) current: String,
    pub(crate) dirty: Option<bool>,
    pub(crate) worktrees: Vec<Worktree>,
    pub(crate) branches: Vec<String>,
    pub(crate) error: Option<String>,
}

/// The small, frequently refreshed header state.
#[derive(Default)]
pub(crate) struct GitHeader {
    pub(crate) branch: String,
    pub(crate) dirty: Option<bool>,
}

pub(crate) struct Worktree {
    pub(crate) path: PathBuf,
    pub(crate) branch: Option<String>,
    pub(crate) current: bool,
}

fn git_timed(cwd: &Path, args: &[&str]) -> Result<String, String> {
    git_timed_with(cwd, args, Path::new("git"))
}

fn git_timed_with(cwd: &Path, args: &[&str], program: &Path) -> Result<String, String> {
    use std::os::unix::process::CommandExt;
    let mut command = Command::new(program);
    command
        .args(["--no-optional-locks", "-C"])
        .arg(cwd)
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .process_group(0);
    let mut child = command.spawn().map_err(|e| e.to_string())?;
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let out_thread = std::thread::spawn(move || drain_capped(stdout));
    let err_thread = std::thread::spawn(move || drain_capped(stderr));
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if std::time::Instant::now() >= deadline => {
                // Git children can inherit the pipes. Kill the whole process
                // group, but never wait for readers that may still be open.
                unsafe { libc::killpg(child.id() as i32, libc::SIGKILL) };
                let _ = child.kill();
                let _ = child.wait();
                drop(out_thread);
                drop(err_thread);
                return Err("git timed out after 5 seconds".to_string());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => {
                unsafe { libc::killpg(child.id() as i32, libc::SIGKILL) };
                let _ = child.kill();
                let _ = child.wait();
                drop(out_thread);
                drop(err_thread);
                return Err(e.to_string());
            }
        }
    };
    let stdout = out_thread.join().unwrap_or_default();
    let stderr = err_thread.join().unwrap_or_default();
    if status.success() {
        Ok(stdout)
    } else {
        Err(stderr.trim().to_string())
    }
}

/// Retains bounded output while continuing to drain the pipe. A full output
/// buffer must never block git or leave its reader threads stuck.
fn drain_capped(reader: impl std::io::Read + Send + 'static) -> String {
    let mut reader = reader;
    let mut text = String::new();
    let mut buffer = [0u8; 8192];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) if text.len() < 1024 * 1024 => {
                let remaining = 1024 * 1024 - text.len();
                let end = n.min(remaining);
                text.push_str(&String::from_utf8_lossy(&buffer[..end]));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    text
}

/// Computes the header and, when requested, the full menu snapshot with one
/// repository scan and one status invocation. All I/O runs off the UI thread.
pub(crate) fn git_state(cwd: &Path, full: bool) -> (Option<GitHeader>, Option<GitSnapshot>) {
    let Some(repo) = repository(cwd) else {
        return (None, full.then(GitSnapshot::default));
    };
    let mut header = GitHeader {
        branch: repo.branch.clone(),
        dirty: None,
    };
    // Any porcelain line means there is a tracked change. Readers keep
    // draining after retaining enough output to answer that question.
    let status = git_timed(cwd, &["status", "--porcelain", "--untracked-files=no"]);
    match &status {
        Ok(text) => header.dirty = Some(text.lines().next().is_some()),
        Err(e) => {
            if full {
                let out = GitSnapshot {
                    current: repo.branch,
                    dirty: None,
                    error: Some(e.clone()),
                    ..Default::default()
                };
                return (Some(header), Some(out));
            }
        }
    }
    let Ok(status) = status else {
        return (Some(header), None);
    };
    if !full {
        return (Some(header), None);
    }
    let mut out = GitSnapshot {
        current: repo.branch,
        dirty: Some(status.lines().next().is_some()),
        ..Default::default()
    };
    match git_timed(cwd, &["worktree", "list", "--porcelain"]) {
        Ok(text) => {
            let mut path: Option<PathBuf> = None;
            let mut branch = None;
            for line in text.lines().chain([""]) {
                if line.is_empty() {
                    if let Some(path) = path.take() {
                        out.worktrees.push(Worktree {
                            current: path_key(&path) == path_key(cwd)
                                || path_key(&path) == path_key(&repo.root),
                            path,
                            branch: branch.take(),
                        });
                    }
                } else if let Some(value) = line.strip_prefix("worktree ") {
                    path = Some(PathBuf::from(value));
                } else if let Some(value) = line.strip_prefix("branch refs/heads/") {
                    branch = Some(value.to_string());
                } else if line == "detached" {
                    branch = Some("(detached)".into());
                }
            }
        }
        Err(e) => out.error = Some(e),
    }
    match git_timed(cwd, &["branch", "--format=%(refname:short)"]) {
        Ok(text) => {
            out.branches = text
                .lines()
                .filter(|line| !line.starts_with('('))
                .map(str::to_string)
                .collect()
        }
        Err(e) => out.error = Some(e),
    }
    (Some(header), Some(out))
}

/// Real-git fixtures for tests that need worktrees on disk, shared by the
/// worktree and sidebar tests.
#[cfg(test)]
pub(crate) mod fixtures {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    /// Runs git in `cwd` with a fixed identity, panicking with stderr.
    pub(crate) fn git(cwd: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} in {}: {}",
            cwd.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// A real repository `main`, a linked worktree `a`, and `b` created from
    /// `a` — the shape of a worktree made inside another one.
    pub(crate) fn nested_worktrees(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "agentex-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let main = dir.join("agentex");
        let a = dir.join("agentex-worktrees-view");
        let b = dir.join("agentex-worktrees-nested");
        fs::create_dir_all(&main).unwrap();
        git(&main, &["init", "-q", "-b", "main", "."]);
        fs::write(main.join("README"), "fixture\n").unwrap();
        git(&main, &["add", "README"]);
        git(&main, &["commit", "-qm", "fixture"]);
        git(
            &main,
            &["worktree", "add", "-q", "-b", "qa-a", a.to_str().unwrap()],
        );
        git(
            &a,
            &["worktree", "add", "-q", "-b", "qa-b", b.to_str().unwrap()],
        );
        (main, a, b)
    }

    /// Removes the repository and every worktree under it.
    pub(crate) fn cleanup(main: &Path) {
        fs::remove_dir_all(main.parent().unwrap()).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::{cleanup, git, nested_worktrees};
    use super::*;
    use std::fs;

    #[test]
    fn detects_linked_worktree_from_git_file_and_commondir() {
        let dir = std::env::temp_dir().join(format!("agentex-git-test-{}", std::process::id()));
        let main = dir.join("main");
        let wt = dir.join("feature");
        fs::create_dir_all(main.join(".git/worktrees/feature")).unwrap();
        fs::create_dir_all(&wt).unwrap();
        fs::write(wt.join(".git"), "gitdir: ../main/.git/worktrees/feature\n").unwrap();
        fs::write(main.join(".git/worktrees/feature/commondir"), "../..\n").unwrap();
        fs::write(
            main.join(".git/worktrees/feature/HEAD"),
            "ref: refs/heads/fix-200\n",
        )
        .unwrap();
        let linked = linked_worktree(&wt).unwrap();
        assert_eq!(linked.main_cwd, main);
        assert_eq!(linked.branch, "fix-200");
        assert!(linked.exists);
        assert_eq!(repository(&wt).unwrap().root, wt);
        assert!(linked_worktree(&main).is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn plain_git_directory_and_missing_folder_are_not_linked() {
        let dir = std::env::temp_dir().join(format!("agentex-git-dir-test-{}", std::process::id()));
        fs::create_dir_all(dir.join(".git")).unwrap();
        fs::write(dir.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        assert!(linked_worktree(&dir).is_none());
        assert!(repository(&dir).is_some());
        assert!(repository(Path::new("/definitely-not-an-agentex-repo")).is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn submodule_and_separate_git_dir_are_not_linked_worktrees() {
        let dir = std::env::temp_dir().join(format!("agentex-layouts-{}", std::process::id()));
        for (name, target) in [("sub", "../modules/sub"), ("separate", "../separate.git")] {
            let cwd = dir.join(name);
            let git_dir = dir.join(target);
            fs::create_dir_all(&cwd).unwrap();
            fs::create_dir_all(&git_dir).unwrap();
            fs::write(cwd.join(".git"), format!("gitdir: {target}\n")).unwrap();
            fs::write(git_dir.join("HEAD"), "ref: refs/heads/topic\n").unwrap();
            assert!(linked_worktree(&cwd).is_none(), "{name}");
        }
        // Even a commondir outside <common>/worktrees/<name> is not linked.
        let common = dir.join("common");
        fs::create_dir_all(common.join("elsewhere")).unwrap();
        fs::write(common.join("elsewhere/commondir"), "../..\n").unwrap();
        fs::write(dir.join("separate/.git"), "gitdir: ../common/elsewhere\n").unwrap();
        assert!(linked_worktree(&dir.join("separate")).is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn bare_repository_worktree_has_no_main_folder() {
        let dir = std::env::temp_dir().join(format!("agentex-bare-{}", std::process::id()));
        let bare = dir.join("repo.git");
        let wt = dir.join("work");
        fs::create_dir_all(bare.join("worktrees/work")).unwrap();
        fs::create_dir_all(&wt).unwrap();
        fs::write(wt.join(".git"), "gitdir: ../repo.git/worktrees/work\n").unwrap();
        fs::write(bare.join("worktrees/work/commondir"), "../..\n").unwrap();
        fs::write(bare.join("worktrees/work/HEAD"), "ref: refs/heads/topic\n").unwrap();
        assert!(repository(&wt).is_some());
        assert!(linked_worktree(&wt).is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn repository_reads_head_from_parent_and_git_file() {
        let dir = std::env::temp_dir().join(format!("agentex-repository-{}", std::process::id()));
        let sub = dir.join("a/b");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join(".git/HEAD"), "ref: refs/heads/feature/x\n").unwrap();
        assert_eq!(repository(&sub).unwrap().branch, "feature/x");
        std::fs::write(dir.join(".git/HEAD"), "0123456789abcdef\n").unwrap();
        assert_eq!(repository(&dir).unwrap().branch, "0123456");
        let wt = dir.join("wt");
        std::fs::create_dir_all(dir.join("gitdirs/wt")).unwrap();
        std::fs::write(dir.join("gitdirs/wt/HEAD"), "ref: refs/heads/side\n").unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(
            wt.join(".git"),
            format!("gitdir: {}\n", dir.join("gitdirs/wt").display()),
        )
        .unwrap();
        assert_eq!(repository(&wt).unwrap().branch, "side");
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(repository(Path::new("/")).is_none());
    }

    #[test]
    fn persistent_mapping_survives_removed_worktree() {
        let dir = std::env::temp_dir().join(format!(
            "agentex-worktree-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let main = dir.join("main");
        let wt = dir.join("feature");
        fs::create_dir_all(main.join(".git/worktrees/feature")).unwrap();
        fs::create_dir_all(&wt).unwrap();
        fs::write(wt.join(".git"), "gitdir: ../main/.git/worktrees/feature\n").unwrap();
        fs::write(main.join(".git/worktrees/feature/commondir"), "../..\n").unwrap();
        fs::write(
            main.join(".git/worktrees/feature/HEAD"),
            "ref: refs/heads/fix-200\n",
        )
        .unwrap();
        let file = dir.join("worktrees.json");
        let mut map = WorktreeMap::default();
        map.refresh_at_for_test([wt.clone()], file.clone());
        assert!(file.is_file());
        fs::remove_dir_all(&wt).unwrap();
        let mut reloaded = WorktreeMap::default();
        reloaded.refresh_at_for_test([wt.clone()], file);
        let linked = reloaded.linked(&wt).unwrap();
        assert_eq!(linked.branch, "fix-200");
        assert_eq!(path_key(&linked.main_cwd), path_key(&main));
        assert!(!linked.exists);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn removed_worktree_created_from_a_linked_checkout_keeps_the_main_project() {
        let (main, a, b) = nested_worktrees("nested-removed");
        let file = main.parent().unwrap().join("worktrees.json");
        let mut map = WorktreeMap::default();
        map.refresh_at_for_test([main.clone(), a.clone(), b.clone()], file.clone());
        assert_eq!(path_key(&map.linked(&b).unwrap().main_cwd), path_key(&main));
        assert_eq!(
            path_key(&map.info(&a).unwrap().project_key),
            path_key(&main)
        );

        // B was made from A, but both belong to the project main holds.
        git(&a, &["worktree", "remove", "--force", b.to_str().unwrap()]);
        let mut reloaded = WorktreeMap::default();
        reloaded.refresh_at_for_test([main.clone(), a.clone(), b.clone()], file);
        let info = reloaded
            .info(&b)
            .expect("the removed worktree keeps its mapping");
        assert_eq!(info.project_key, path_key(&main));
        assert_eq!(path_key(&info.project_cwd), path_key(&main));
        assert_eq!(info.branch.as_deref(), Some("qa-b"));
        assert!(!info.linked.as_ref().unwrap().exists);
        cleanup(&main);
    }

    #[test]
    fn removed_worktree_without_a_mapping_is_recovered_from_git() {
        let (main, a, b) = nested_worktrees("nested-orphan");
        // Agents delete worktree folders with rm; git's bookkeeping survives.
        fs::remove_dir_all(&b).unwrap();
        let file = main.parent().unwrap().join("worktrees.json");
        let mut map = WorktreeMap::default();
        map.refresh_at_for_test([main.clone(), a.clone(), b.clone()], file);
        let info = map.info(&b).expect("a folder git still records");
        assert_eq!(info.project_key, path_key(&main));
        assert_eq!(info.branch.as_deref(), Some("qa-b"));
        assert!(!info.linked.as_ref().unwrap().exists);
        cleanup(&main);
    }

    #[test]
    fn a_mapping_through_a_linked_checkout_regroups_under_main() {
        let (main, a, b) = nested_worktrees("nested-mapping");
        git(&a, &["worktree", "remove", "--force", b.to_str().unwrap()]);
        // An older build recorded B through the checkout it was made from.
        let mut saved = HashMap::new();
        saved.insert(
            b.clone(),
            LinkedWorktree {
                main_cwd: a.clone(),
                branch: "qa-b".into(),
                exists: true,
            },
        );
        let file = main.parent().unwrap().join("worktrees.json");
        fs::write(&file, serde_json::to_string(&saved).unwrap()).unwrap();

        let mut map = WorktreeMap::default();
        map.refresh_at_for_test([main.clone(), a.clone(), b.clone()], file);
        let info = map.info(&b).unwrap();
        assert_eq!(info.project_key, path_key(&main));
        assert_eq!(path_key(&map.linked(&b).unwrap().main_cwd), path_key(&main));
        cleanup(&main);
    }

    #[test]
    fn head_reads_heads_and_remote_refs_without_packed_refs() {
        let dir = std::env::temp_dir().join(format!("agentex-head-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("HEAD"), "ref: refs/remotes/origin/main\n").unwrap();
        assert_eq!(head_branch(&dir).as_deref(), Some("origin/main"));
        fs::write(dir.join("HEAD"), "0123456789abcdef\n").unwrap();
        assert_eq!(head_branch(&dir).as_deref(), Some("0123456"));
        fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod process_tests {
    use super::*;

    fn fake_git(script: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "agentex-git-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let program = dir.join("git");
        std::fs::write(&program, script).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        program
    }

    #[test]
    fn git_reads_stdout_and_stderr_without_deadlocking() {
        let program = fake_git("#!/bin/sh\nprintf out\nprintf err >&2\nexit 1\n");
        assert_eq!(
            git_timed_with(Path::new("/"), &[], &program).unwrap_err(),
            "err"
        );
        let _ = std::fs::remove_dir_all(program.parent().unwrap());
    }

    #[test]
    fn git_drains_output_beyond_the_cap() {
        let program = fake_git("#!/bin/sh\nhead -c 2097152 /dev/zero | tr '\\0' x\n");
        let out = git_timed_with(Path::new("/"), &[], &program).unwrap();
        assert_eq!(out.len(), 1024 * 1024);
        let _ = std::fs::remove_dir_all(program.parent().unwrap());
    }

    #[test]
    fn git_timeout_kills_children_holding_pipes() {
        let program = fake_git("#!/bin/sh\n(sleep 30) &\nwait\n");
        let started = std::time::Instant::now();
        assert!(git_timed_with(Path::new("/"), &[], &program).is_err());
        assert!(started.elapsed() < Duration::from_secs(10));
        let _ = std::fs::remove_dir_all(program.parent().unwrap());
    }
}
