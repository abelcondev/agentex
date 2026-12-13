//! Worktree isolation for subagents: the `agent` tool's
//! `isolation: "worktree"` runs the subagent in a git worktree of its own,
//! on a new branch from the parent's current HEAD, so its edits can't
//! collide with the parent's or another agent's.
//!
//! When a run ends, a worktree with nothing in it (no commits past the base,
//! no uncommitted changes, still on its branch) is removed with its branch.
//! Anything else is kept, and the parent is told the folder and branch to
//! review and merge: git's own checks refuse to remove a worktree with
//! changes, and the branch is deleted only while it still points at the
//! base, so no work is lost.
//!
//! These are not task worktrees (see [`crate::worktree`]): their branch is
//! not marked as a task's, so task rules, the definition of done and
//! keep-current don't apply. Their changes stay out of the parent's tree, so
//! the parent's project checks neither see nor wait for them; they reach the
//! parent when it merges or cherry-picks the branch, and its checks run on
//! that change like on any other.

use std::path::{Path, PathBuf};

use crate::worktree::{Repo, branch_taken, git, slug, unique};

/// The prefix of an isolated subagent's branch, before the description.
pub(crate) const BRANCH_PREFIX: &str = "agent-";

/// A subagent's own worktree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Isolated {
    /// The worktree's top folder.
    pub path: PathBuf,
    /// Where the subagent works: the parent's folder within the worktree
    /// (the top, unless the parent works in a subfolder of the repository).
    pub cwd: PathBuf,
    pub branch: String,
    /// The commit it started from: the parent's HEAD.
    pub base: String,
    /// The git folder every worktree shares, where git runs once the
    /// worktree is gone.
    pub git_dir: PathBuf,
    /// Removed at the end of a run with no changes; made again if the agent
    /// is continued.
    pub removed: bool,
}

/// What [`Isolated::settle`] found and did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Settled {
    /// It made no changes: the worktree and branch are gone.
    Removed,
    /// Kept, with what is in it.
    Kept {
        /// The branch checked out there now (normally the agent's own).
        branch: Option<String>,
        /// Commits past the base.
        commits: usize,
        /// Uncommitted changes, untracked files included.
        changes: usize,
        /// Why a worktree without changes was kept, if it was.
        why: Option<String>,
    },
}

/// Makes a worktree for a subagent described by `description`, from the
/// repository holding `cwd`: a new branch `agent-<slug>` (made unique) from
/// `cwd`'s HEAD, in `<root>/<project>-<branch>`, where `root` defaults to
/// the folder that holds the project, as for task worktrees. Only committed
/// work is in it: uncommitted changes in `cwd` stay there.
pub fn create(cwd: &Path, description: &str, root: Option<&Path>) -> Result<Isolated, String> {
    let repo = Repo::of(cwd).map_err(|_| {
        format!(
            "isolation \"worktree\" needs a git repository, and {} is not in one; run the agent without isolation",
            cwd.display()
        )
    })?;
    let base = git(cwd, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])
        .map(|s| s.trim().to_string())
        .ok()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            "isolation \"worktree\" branches from HEAD, and this repository has no commit yet"
                .to_string()
        })?;
    // The parent's place within the repository, kept in the worktree.
    let prefix = git(cwd, &["rev-parse", "--show-prefix"]).unwrap_or_default();
    let project = repo.name();
    let root = match root {
        Some(root) => root.to_path_buf(),
        None => repo
            .home()
            .parent()
            .map(Path::to_path_buf)
            .ok_or("the project has no parent folder to put worktrees in")?,
    };
    let folder = |branch: &str| root.join(format!("{project}-{branch}"));
    let name = format!("{BRANCH_PREFIX}{}", slug(description));
    let branch = unique(&name, |b| branch_taken(cwd, b) || folder(b).exists());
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
    let prefix = prefix.trim();
    let sub = path.join(prefix);
    Ok(Isolated {
        cwd: if prefix.is_empty() || !sub.is_dir() {
            path.clone()
        } else {
            sub
        },
        path,
        branch,
        base,
        git_dir: repo.git_dir,
        removed: false,
    })
}

impl Isolated {
    fn repo(&self) -> Repo {
        Repo {
            git_dir: self.git_dir.clone(),
            main: None,
        }
    }

    /// Whether `path` (absolute) lies inside the worktree, symlinks
    /// resolved: the agent's file tools may change it.
    pub fn contains(&self, path: &Path) -> bool {
        use crate::permissions::{normalize, real_path};
        real_path(&normalize(path)).starts_with(real_path(&normalize(&self.path)))
    }

    /// Makes the worktree again after [`Self::settle`] removed it, from the
    /// same base, for a run that continues the agent. Its branch was deleted
    /// with it, so a branch or folder of that name now belongs to someone
    /// else (another agent may have been given the name): then it gets a new
    /// unique name and folder, which the result reports, unless `same_place`
    /// (a Claude Code agent, whose session is kept by folder): then it fails
    /// saying why.
    pub fn ensure(&mut self, same_place: bool) -> Result<(), String> {
        if !self.removed {
            return Ok(());
        }
        let repo = self.repo();
        let parent = self
            .path
            .parent()
            .map(Path::to_path_buf)
            .ok_or("the agent's worktree has no parent folder")?;
        // `<project>-` from `<project>-<branch>`.
        let stem = self
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(self.branch.as_str()))
            .unwrap_or_default()
            .to_string();
        let folder = |b: &str| parent.join(format!("{stem}{b}"));
        let taken = |b: &str| {
            repo.git(&[
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{b}"),
            ])
            .is_ok()
                || repo
                    .git(&["for-each-ref", "--count=1", &format!("refs/heads/{b}/")])
                    .is_ok_and(|s| !s.trim().is_empty())
                || folder(b).exists()
        };
        if same_place && taken(&self.branch) {
            return Err(format!(
                "its worktree was removed when it finished without changes, and its branch or folder {} is now someone else's, so it can't resume there; start a new agent instead",
                self.branch
            ));
        }
        let branch = unique(&self.branch, taken);
        let path = folder(&branch);
        let path_arg = path.to_string_lossy().into_owned();
        // --force only reaches a stale entry for this missing folder: the
        // branch is new.
        repo.git(&[
            "worktree",
            "add",
            "--quiet",
            "--force",
            "--no-track",
            "-b",
            &branch,
            &path_arg,
            &self.base,
        ])
        .map_err(|e| format!("could not make the agent's worktree again: {e}"))?;
        let sub = self
            .cwd
            .strip_prefix(&self.path)
            .map(|rel| path.join(rel))
            .unwrap_or_else(|_| path.clone());
        self.cwd = if sub.is_dir() { sub } else { path.clone() };
        self.path = path;
        self.branch = branch;
        self.removed = false;
        Ok(())
    }

    /// At the end of a run: removes the worktree and its branch when the
    /// agent made no changes, unless `busy` (something still runs in it)
    /// says why to keep it. Otherwise reports what is kept.
    pub fn settle(&mut self, busy: Option<&str>) -> Settled {
        if self.removed {
            return Settled::Removed;
        }
        let keep = |branch: Option<String>, commits, changes, why: Option<String>| Settled::Kept {
            branch,
            commits,
            changes,
            why,
        };
        if !self.path.is_dir() {
            return keep(
                Some(self.branch.clone()),
                0,
                0,
                Some("its folder is gone".into()),
            );
        }
        let status = git(
            &self.path,
            &["status", "--porcelain", "--untracked-files=normal"],
        );
        let head = git(&self.path, &["rev-parse", "HEAD"]).map(|s| s.trim().to_string());
        let (Ok(status), Ok(head)) = (status, head) else {
            return keep(
                Some(self.branch.clone()),
                0,
                0,
                Some("git could not read it".into()),
            );
        };
        let changes = status.lines().filter(|l| !l.trim().is_empty()).count();
        let on = git(&self.path, &["symbolic-ref", "--quiet", "--short", "HEAD"])
            .ok()
            .map(|b| b.trim().to_string())
            .filter(|b| !b.is_empty());
        let range = format!("{}..HEAD", self.base);
        let commits = git(&self.path, &["rev-list", "--count", &range])
            .ok()
            .and_then(|n| n.trim().parse().ok())
            .unwrap_or(0);
        let tip = git(
            &self.path,
            &["rev-parse", "--verify", "--quiet", &self.branch],
        )
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
        let clean = changes == 0
            && head == self.base
            && tip == self.base
            && on.as_deref() == Some(self.branch.as_str());
        if !clean {
            return keep(on, commits, changes, None);
        }
        if let Some(why) = busy {
            return keep(on, 0, 0, Some(why.to_string()));
        }
        let repo = self.repo();
        let path = self.path.to_string_lossy().into_owned();
        // Without --force: git refuses a worktree that has changes after all.
        if let Err(e) = repo.git(&["worktree", "remove", &path]) {
            return keep(on, 0, 0, Some(format!("git would not remove it: {e}")));
        }
        self.removed = true;
        // Only while it still points at the base.
        let name = format!("refs/heads/{}", self.branch);
        let _ = repo.git(&["update-ref", "-d", &name, &self.base]);
        Settled::Removed
    }

    /// What the parent is told about the worktree after a run.
    pub fn note(&self, settled: &Settled) -> String {
        let base = &self.base[..self.base.len().min(10)];
        match settled {
            Settled::Removed => format!(
                "[worktree: the agent changed nothing, so its worktree and branch {} were removed]",
                self.branch
            ),
            Settled::Kept {
                branch,
                commits,
                changes,
                why,
            } => {
                let path = self.path.display();
                let branch = branch.as_deref().unwrap_or("(detached HEAD)");
                if let Some(why) = why
                    && *commits == 0
                    && *changes == 0
                {
                    return format!(
                        "[worktree: kept at {path} on branch {branch} with no changes, because {why}; remove it with git worktree remove {path} once you no longer need it]"
                    );
                }
                let mut what = Vec::new();
                if *commits > 0 {
                    what.push(plural(*commits, "commit"));
                }
                if *changes > 0 {
                    what.push(plural(*changes, "uncommitted change"));
                }
                let commit_first = if *changes > 0 {
                    " (commit the uncommitted changes there first)"
                } else {
                    ""
                };
                format!(
                    "[worktree: the agent's changes are kept at {path} on branch {branch}: {} since {base}. They are not in your working tree, and your project checks have not run on them. Review them with git -C {path} diff {base}, then merge or cherry-pick the branch{commit_first}; your checks run on that change as on any other. Remove the worktree with git worktree remove {path} when done.]",
                    what.join(" and ")
                )
            }
        }
    }
}

fn plural(n: usize, what: &str) -> String {
    if n == 1 {
        format!("1 {what}")
    } else {
        format!("{n} {what}s")
    }
}

/// Whether a tool call's `isolation` asks for a worktree: `"worktree"`, or
/// nothing (absent or empty) for none. Shared by the `agent` tool and
/// `create_session`.
pub(crate) fn requested(input: &serde_json::Value) -> anyhow::Result<bool> {
    use serde_json::Value;
    Ok(match &input["isolation"] {
        Value::Null => false,
        Value::String(s) if s.trim().is_empty() => false,
        Value::String(s) if s.trim() == "worktree" => true,
        other => anyhow::bail!("Unknown isolation: {other}. The only isolation is \"worktree\"."),
    })
}

/// [`create`] off the async runtime's threads.
pub(crate) async fn create_async(
    cwd: PathBuf,
    description: String,
    root: Option<PathBuf>,
) -> Result<Isolated, String> {
    tokio::task::spawn_blocking(move || create(&cwd, &description, root.as_deref()))
        .await
        .map_err(|e| format!("could not make the agent's worktree: {e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;

    struct Dir(PathBuf);

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn temp(name: &str) -> Dir {
        let dir = std::env::temp_dir().join(format!(
            "agentex-iso-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        Dir(fs::canonicalize(&dir).unwrap())
    }

    fn run(cwd: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(["-c", "user.name=T", "-c", "user.email=t@example.com"])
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

    /// A repository `proj` with one commit on main, on a feature branch with
    /// a second commit (so HEAD is not main), and the folder for worktrees.
    fn repo(dir: &Path) -> (PathBuf, PathBuf) {
        let proj = dir.join("proj");
        fs::create_dir_all(proj.join("sub")).unwrap();
        run(&proj, &["init", "-q", "-b", "main"]);
        fs::write(proj.join("README"), "one\n").unwrap();
        fs::write(proj.join(".gitignore"), "target/\n").unwrap();
        fs::write(proj.join("sub/x.txt"), "x\n").unwrap();
        run(&proj, &["add", "."]);
        run(&proj, &["commit", "-qm", "first"]);
        run(&proj, &["checkout", "-qb", "feature"]);
        fs::write(proj.join("feature.txt"), "f\n").unwrap();
        run(&proj, &["add", "."]);
        run(&proj, &["commit", "-qm", "feature"]);
        (proj, dir.join("wts"))
    }

    fn exists(cwd: &Path, branch: &str) -> bool {
        crate::worktree::ref_exists(cwd, &format!("refs/heads/{branch}"))
    }

    #[test]
    fn branches_from_the_parents_head_without_the_task_marker() {
        let d = temp("create");
        let (proj, root) = repo(&d.0);
        // Uncommitted work in the parent stays there.
        fs::write(proj.join("wip.txt"), "wip\n").unwrap();
        let iso = create(&proj, "Fix the login bug", Some(&root)).unwrap();
        assert_eq!(iso.branch, "agent-fix-the-login-bug");
        assert_eq!(iso.path, root.join("proj-agent-fix-the-login-bug"));
        assert_eq!(iso.cwd, iso.path);
        assert_eq!(iso.base, run(&proj, &["rev-parse", "HEAD"]).trim());
        assert!(
            iso.path.join("feature.txt").is_file(),
            "from HEAD, not main"
        );
        assert!(!iso.path.join("wip.txt").exists());
        // Not a task: no marker, so task rules and keep-current skip it.
        assert_eq!(crate::worktree::task_branch(&iso.path), None);
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&proj)
                .args(["config", "--get", &crate::worktree::task_key(&iso.branch)])
                .output()
                .unwrap()
                .stdout
                .is_empty()
        );
        // Unique: the same description again, and from a subfolder, which
        // the agent works in too.
        let again = create(&proj.join("sub"), "Fix the login bug", Some(&root)).unwrap();
        assert_eq!(again.branch, "agent-fix-the-login-bug-2");
        assert_eq!(again.cwd, again.path.join("sub"));
    }

    #[test]
    fn a_clean_agent_leaves_nothing_behind() {
        let d = temp("clean");
        let (proj, root) = repo(&d.0);
        let mut iso = create(&proj, "Look around", Some(&root)).unwrap();
        // Build output git ignores does not count as a change.
        fs::create_dir_all(iso.path.join("target")).unwrap();
        fs::write(iso.path.join("target/out"), "bin").unwrap();
        assert_eq!(iso.settle(None), Settled::Removed);
        assert!(iso.removed);
        assert!(!iso.path.exists());
        assert!(!exists(&proj, &iso.branch));
        assert!(!run(&proj, &["worktree", "list"]).contains("agent-look-around"));
        assert!(iso.note(&Settled::Removed).contains("removed"));
        // Continued later: made again where it was, from the same base.
        iso.ensure(false).unwrap();
        assert!(iso.path.join("feature.txt").is_file());
        assert_eq!(run(&iso.path, &["rev-parse", "HEAD"]).trim(), iso.base);
        assert_eq!(iso.settle(None), Settled::Removed);
    }

    #[test]
    fn a_name_taken_meanwhile_gets_a_new_one_when_continued() {
        let d = temp("taken");
        let (proj, root) = repo(&d.0);
        let mut iso = create(&proj.join("sub"), "Look around", Some(&root)).unwrap();
        assert_eq!(iso.settle(None), Settled::Removed);
        // Another agent gets the name, and makes a commit on it.
        let mut other = create(&proj, "Look around", Some(&root)).unwrap();
        assert_eq!(other.branch, iso.branch);
        fs::write(other.path.join("theirs.txt"), "t\n").unwrap();
        run(&other.path, &["add", "theirs.txt"]);
        run(&other.path, &["commit", "-qm", "theirs"]);
        // A Claude Code agent can only resume where it was: it says why.
        let mut same = iso.clone();
        let err = same.ensure(true).unwrap_err();
        assert!(err.contains("start a new agent"), "{err}");
        assert!(same.removed);
        // Others move to a new name and folder, from their own base.
        iso.ensure(false).unwrap();
        assert_eq!(iso.branch, "agent-look-around-2");
        assert_eq!(iso.path, root.join("proj-agent-look-around-2"));
        assert_eq!(iso.cwd, iso.path.join("sub"));
        assert_eq!(run(&iso.path, &["rev-parse", "HEAD"]).trim(), iso.base);
        assert!(!iso.path.join("theirs.txt").exists());
        // The other agent's work is untouched.
        assert!(other.path.join("theirs.txt").is_file());
        assert!(matches!(
            other.settle(None),
            Settled::Kept { commits: 1, .. }
        ));
    }

    #[test]
    fn contains_only_the_worktree() {
        let d = temp("contains");
        let (proj, root) = repo(&d.0);
        let iso = create(&proj, "Edit", Some(&root)).unwrap();
        assert!(iso.contains(&iso.path.join("README")));
        assert!(iso.contains(&iso.path.join("new/dir/file.rs")));
        assert!(!iso.contains(&proj.join("README")));
        assert!(!iso.contains(&iso.path.join("../proj/README")));
        // A link inside that points out is outside.
        std::os::unix::fs::symlink(&proj, iso.path.join("out")).unwrap();
        assert!(!iso.contains(&iso.path.join("out/README")));
    }

    #[test]
    fn a_changed_agent_is_kept_and_reported() {
        let d = temp("changed");
        let (proj, root) = repo(&d.0);
        let mut iso = create(&proj, "Add a feature", Some(&root)).unwrap();
        fs::write(iso.path.join("new.txt"), "new\n").unwrap();
        run(&iso.path, &["add", "new.txt"]);
        run(&iso.path, &["commit", "-qm", "new"]);
        fs::write(iso.path.join("README"), "edited\n").unwrap();
        let settled = iso.settle(None);
        assert_eq!(
            settled,
            Settled::Kept {
                branch: Some("agent-add-a-feature".into()),
                commits: 1,
                changes: 1,
                why: None,
            }
        );
        assert!(iso.path.join("new.txt").is_file());
        assert!(exists(&proj, "agent-add-a-feature"));
        let note = iso.note(&settled);
        assert!(note.contains(&iso.path.display().to_string()), "{note}");
        assert!(note.contains("agent-add-a-feature"), "{note}");
        assert!(note.contains("1 commit and 1 uncommitted change"), "{note}");
        assert!(note.contains("merge or cherry-pick"), "{note}");

        // Only uncommitted changes (an untracked file) keep it too.
        let mut iso = create(&proj, "Draft", Some(&root)).unwrap();
        fs::write(iso.path.join("draft.txt"), "d\n").unwrap();
        assert!(matches!(
            iso.settle(None),
            Settled::Kept {
                commits: 0,
                changes: 1,
                ..
            }
        ));
        assert!(iso.path.join("draft.txt").is_file());
    }

    #[test]
    fn work_moved_off_its_branch_is_kept() {
        let d = temp("moved");
        let (proj, root) = repo(&d.0);
        let mut iso = create(&proj, "Wander", Some(&root)).unwrap();
        run(&iso.path, &["checkout", "-q", "--detach"]);
        fs::write(iso.path.join("loose.txt"), "l\n").unwrap();
        run(&iso.path, &["add", "loose.txt"]);
        run(&iso.path, &["commit", "-qm", "loose"]);
        let settled = iso.settle(None);
        assert!(matches!(
            settled,
            Settled::Kept {
                branch: None,
                commits: 1,
                ..
            }
        ));
        assert!(iso.path.is_dir());
        assert!(iso.note(&settled).contains("detached"));
    }

    #[test]
    fn a_busy_clean_worktree_is_kept() {
        let d = temp("busy");
        let (proj, root) = repo(&d.0);
        let mut iso = create(&proj, "Serve", Some(&root)).unwrap();
        let settled = iso.settle(Some("a background shell still runs in it"));
        assert!(iso.path.is_dir());
        assert!(iso.note(&settled).contains("background shell"));
    }

    #[test]
    fn outside_git_it_says_so() {
        let d = temp("nogit");
        let err = create(&d.0, "Anything", None).unwrap_err();
        assert!(err.contains("needs a git repository"), "{err}");
        assert!(err.contains("without isolation"), "{err}");
    }
}
