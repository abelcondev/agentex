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

#[derive(Default)]
pub(crate) struct WorktreeMap(HashMap<PathBuf, LinkedWorktree>);

impl WorktreeMap {
    pub(crate) fn linked(&self, cwd: &Path) -> Option<LinkedWorktree> {
        let mut linked = self.0.get(&path_key(cwd))?.clone();
        linked.exists = cwd.is_dir();
        Some(linked)
    }

    /// Loads the persistent fallback, rechecks visible folders (including
    /// their current branch), and retains removed folders' last grouping.
    pub(crate) fn refresh(&mut self, folders: impl IntoIterator<Item = PathBuf>) {
        self.refresh_at(folders, Self::file());
    }

    fn refresh_at(&mut self, folders: impl IntoIterator<Item = PathBuf>, file: PathBuf) {
        if self.0.is_empty() {
            self.load(&file);
        }
        let mut changed = false;
        for cwd in folders {
            let key = path_key(&cwd);
            if let Some(current) = linked_worktree(&cwd) {
                if self.0.get(&key) != Some(&current) {
                    self.0.insert(key, current);
                    changed = true;
                }
            } else if cwd.is_dir() {
                // A folder that used to be linked may now be an ordinary
                // checkout. Misses are never cached permanently.
                changed |= self.0.remove(&key).is_some();
            }
        }
        if changed {
            self.save(&file);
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
        self.0 = saved
            .iter()
            .map(|(cwd, linked)| {
                let mut linked = linked.clone();
                linked.exists = cwd.is_dir();
                (path_key(cwd), linked)
            })
            .collect();
    }

    fn save(&self, path: &Path) {
        let Ok(text) = serde_json::to_string(&self.0) else {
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
        exists: cwd.is_dir(),
    })
}

#[derive(Default)]
pub(crate) struct GitSnapshot {
    pub(crate) current: String,
    pub(crate) dirty: bool,
    pub(crate) worktrees: Vec<Worktree>,
    pub(crate) branches: Vec<String>,
    pub(crate) error: Option<String>,
}

/// The small, frequently refreshed header state.
#[derive(Default)]
pub(crate) struct GitHeader {
    pub(crate) branch: String,
    pub(crate) dirty: bool,
}

pub(crate) struct Worktree {
    pub(crate) path: PathBuf,
    pub(crate) branch: Option<String>,
    pub(crate) current: bool,
}

fn git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .args(["--no-optional-locks", "-C"])
        .arg(cwd)
        .args(args)
        .output()
        .map_err(|e| e.to_string())?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

/// Runs read-only git with optional locks disabled. The channel bounds a
/// wedged filesystem or git process without blocking the UI executor.
fn git_timed(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    let cwd = cwd.to_path_buf();
    let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    std::thread::spawn(move || {
        let _ = tx.send(git(
            &cwd,
            &args.iter().map(String::as_str).collect::<Vec<_>>(),
        ));
    });
    rx.recv_timeout(Duration::from_secs(5))
        .map_err(|_| "git timed out after 5 seconds".to_string())?
}

pub(crate) fn header(cwd: &Path) -> Option<GitHeader> {
    let repo = repository(cwd)?;
    let dirty = git_timed(cwd, &["status", "--porcelain", "--untracked-files=no"])
        .map(|status| !status.trim().is_empty())
        .unwrap_or(false);
    Some(GitHeader {
        branch: repo.branch,
        dirty,
    })
}

/// All commands are read-only and run on a background executor.
pub(crate) fn snapshot(cwd: &Path) -> GitSnapshot {
    let Some(repo) = repository(cwd) else {
        return GitSnapshot::default();
    };
    let mut out = GitSnapshot {
        current: repo.branch,
        ..Default::default()
    };
    match git_timed(cwd, &["status", "--porcelain", "--untracked-files=no"]) {
        Ok(status) => out.dirty = !status.trim().is_empty(),
        Err(e) => out.error = Some(e),
    }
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
    out
}

#[cfg(test)]
mod tests {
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
        reloaded.refresh_at_for_test([], file);
        let linked = reloaded.linked(&wt).unwrap();
        assert_eq!(linked.branch, "fix-200");
        assert_eq!(path_key(&linked.main_cwd), path_key(&main));
        assert!(!linked.exists);
        fs::remove_dir_all(dir).unwrap();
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
