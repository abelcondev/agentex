//! Read-only git metadata used by the header and sidebar. No command here
//! changes the repository.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

/// A repository discovered by walking up from a task's folder.
pub(crate) struct Repository {
    pub(crate) root: PathBuf,
    pub(crate) common_dir: PathBuf,
    pub(crate) branch: String,
}

/// A linked worktree, resolved without running git.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LinkedWorktree {
    pub(crate) main_cwd: PathBuf,
    pub(crate) branch: String,
    pub(crate) exists: bool,
}

/// Filesystem-derived worktree information, cached by the app per cwd.
#[derive(Default)]
pub(crate) struct WorktreeMap(HashMap<PathBuf, Option<LinkedWorktree>>);

impl WorktreeMap {
    pub(crate) fn linked(&self, cwd: &Path) -> Option<LinkedWorktree> {
        let mut linked = self.0.get(cwd)?.clone()?;
        // The mapping stays cached if the folder disappears, but its row
        // should say so. This is one metadata check, never a git command.
        linked.exists = cwd.is_dir();
        Some(linked)
    }

    /// Refreshes only folders not seen before. A removed folder keeps its
    /// last known grouping for the lifetime of the app.
    pub(crate) fn refresh(&mut self, folders: impl IntoIterator<Item = PathBuf>) {
        for cwd in folders {
            if !self.0.contains_key(&cwd) {
                self.0.insert(cwd.clone(), linked_worktree(&cwd));
            }
        }
    }
}

fn head_branch(git_dir: &Path) -> Option<String> {
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let head = head.trim();
    if let Some(branch) = head.strip_prefix("ref: refs/heads/") {
        return Some(branch.to_string());
    }
    // Packed refs are common after a fetch in a non-checked-out branch.
    if let Some(name) = head.strip_prefix("ref: ") {
        let name = name.trim();
        if let Ok(packed) = std::fs::read_to_string(git_dir.join("packed-refs")) {
            for line in packed.lines() {
                let mut fields = line.split_whitespace();
                if let (Some(oid), Some(packed_name)) = (fields.next(), fields.next())
                    && oid == head
                    && packed_name == name
                {
                    return packed_name.strip_prefix("refs/heads/").map(str::to_string);
                }
            }
        }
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
    if repo.common_dir == repo.root.join(".git") {
        return None;
    }
    let main_cwd = repo.common_dir.parent()?.to_path_buf();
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

pub(crate) struct Worktree {
    pub(crate) path: PathBuf,
    pub(crate) branch: Option<String>,
    pub(crate) current: bool,
}

fn git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .args(["-C"])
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

/// All commands are read-only and run on a background executor.
pub(crate) fn snapshot(cwd: &Path) -> GitSnapshot {
    let Some(repo) = repository(cwd) else {
        return GitSnapshot::default();
    };
    let mut out = GitSnapshot {
        current: repo.branch,
        ..Default::default()
    };
    match git(cwd, &["status", "--porcelain", "--untracked-files=no"]) {
        Ok(status) => out.dirty = !status.trim().is_empty(),
        Err(e) => out.error = Some(e),
    }
    match git(cwd, &["worktree", "list", "--porcelain"]) {
        Ok(text) => {
            let mut path = None;
            let mut branch = None;
            for line in text.lines().chain([""]) {
                if line.is_empty() {
                    if let Some(path) = path.take() {
                        out.worktrees.push(Worktree {
                            current: path == cwd || path == repo.root,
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
    match git(cwd, &["branch", "--format=%(refname:short)"]) {
        Ok(text) => out.branches = text.lines().map(str::to_string).collect(),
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
}
