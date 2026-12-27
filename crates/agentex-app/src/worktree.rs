//! Git metadata used by the header, sidebar and task worktrees.

use agentex_core::session::FileStamp;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// A repository discovered by walking up from a task's folder.
pub(crate) struct Repository {
    pub(crate) root: PathBuf,
    pub(crate) git_dir: PathBuf,
    pub(crate) common_dir: PathBuf,
    pub(crate) branch: String,
}

/// The canonical main checkout scopes issue numbers, just like the sidebar.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) struct IssueKey {
    pub(crate) project: PathBuf,
    pub(crate) number: u64,
}

/// Local to the worktree's git admin directory. Survives chat and branch
/// renames, and goes away with the worktree even if its path is reused.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum TaskSource {
    #[default]
    Legacy,
    Prompt,
    Issue(IssueKey),
}

const SOURCE_FILE: &str = "agentex-task.json";

impl TaskSource {
    pub(crate) fn record(&self, cwd: &Path) -> std::io::Result<()> {
        let (dir, _) = git_dirs(&cwd.join(".git"))
            .filter(|(dir, common)| dir.parent() == Some(common.join("worktrees").as_path()))
            .ok_or_else(|| std::io::Error::other("missing worktree admin directory"))?;
        let mut file = std::fs::File::create_new(dir.join(SOURCE_FILE))?;
        serde_json::to_writer(&mut file, self)?;
        Ok(())
    }

    fn read(dir: &Path) -> Self {
        match std::fs::read(dir.join(SOURCE_FILE)) {
            Ok(data) => serde_json::from_slice(&data).unwrap_or(Self::Prompt),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::Legacy,
            // An unreadable marker is no reason to guess from a title.
            Err(_) => Self::Prompt,
        }
    }
}

/// A linked worktree, resolved without running git.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LinkedWorktree {
    pub(crate) main_cwd: PathBuf,
    #[serde(default)]
    pub(crate) source: TaskSource,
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
#[derive(Clone, Default)]
pub(crate) struct WorktreeMap {
    saved: HashMap<PathBuf, LinkedWorktree>,
    /// Mappings this map dropped, so a save does not bring them back from
    /// the file.
    dropped: std::collections::HashSet<PathBuf>,
    folders: HashMap<PathBuf, FolderInfo>,
    /// Everything on disk `folders` was read from.
    seen: HashMap<PathBuf, Seen>,
}

/// A path a [`WorktreeMap`] was read from, as it was right before.
#[derive(Clone)]
struct Seen {
    stamp: Option<FileStamp>,
    /// Whether what is in it counts, or only that it is there: a project's
    /// folder and its `.git` change all the time.
    contents: bool,
}

impl Seen {
    fn unchanged(&self, path: &Path) -> bool {
        match (&self.stamp, FileStamp::for_path(path)) {
            (Some(old), Some(new)) if self.contents => *old == new,
            (Some(old), Some(new)) => old.same_file(&new),
            (old, new) => old.is_none() && new.is_none(),
        }
    }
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
    /// Make a just-created task visible to another request in the same
    /// event loop turn, before the background session scan can finish.
    pub(crate) fn add_task(&mut self, made: &agentex_core::worktree::Created, issue: &IssueKey) {
        self.folders.insert(
            made.path.clone(),
            FolderInfo {
                key: path_key(&made.path),
                project_key: issue.project.clone(),
                project_cwd: issue.project.clone(),
                branch: Some(made.branch.clone()),
                linked: Some(LinkedWorktree {
                    main_cwd: issue.project.clone(),
                    source: TaskSource::Issue(issue.clone()),
                    branch: made.branch.clone(),
                    exists: true,
                }),
            },
        );
    }

    pub(crate) fn linked(&self, cwd: &Path) -> Option<LinkedWorktree> {
        self.folders.get(cwd)?.linked.clone()
    }

    pub(crate) fn info(&self, cwd: &Path) -> Option<&FolderInfo> {
        self.folders.get(cwd)
    }

    /// Loads the persistent fallback and computes every distinct folder once.
    /// Rendering only consumes the resulting raw-path lookup table.
    pub(crate) fn refresh(&mut self, folders: impl IntoIterator<Item = PathBuf>) {
        #[cfg(test)]
        crate::perf::MAP_REBUILDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.refresh_at(folders, Self::file());
    }

    /// Whether a refresh for `folders` would find what this map has, at the
    /// cost of a few `stat`s per folder: nothing is listed, read or resolved.
    /// A folder it doesn't know needs a refresh.
    pub(crate) fn is_current<'a>(&self, folders: impl IntoIterator<Item = &'a PathBuf>) -> bool {
        folders
            .into_iter()
            .all(|cwd| self.folders.contains_key(cwd))
            && self.seen.iter().all(|(path, seen)| seen.unchanged(path))
    }

    /// Notes the state of `path` before it is read, so a change made while
    /// the map is built shows as one.
    fn see(&mut self, path: PathBuf, contents: bool) {
        self.seen.entry(path).or_insert_with_key(|path| Seen {
            stamp: FileStamp::for_path(path),
            contents,
        });
    }

    /// Notes what [`repository`], [`linked_worktree`], [`main_checkout_of`]
    /// and [`recover_removed_worktree`] read for `cwd`.
    fn see_folder(&mut self, cwd: &Path) {
        self.see(cwd.to_path_buf(), false);
        if !cwd.is_dir() {
            return;
        }
        for dir in cwd.ancestors() {
            let git = dir.join(".git");
            let file = git.is_file();
            self.see(git.clone(), file);
            if !file && !git.is_dir() {
                continue;
            }
            // Read after its stamp, like all the rest.
            if let Some((git_dir, common_dir)) = git_dirs(&git) {
                self.see(git_dir.join("HEAD"), true);
                if file {
                    self.see(git_dir.join("commondir"), true);
                    self.see(git_dir.join(SOURCE_FILE), true);
                }
                self.see(common_dir.join("worktrees"), true);
            }
            return;
        }
    }

    fn refresh_at(&mut self, folders: impl IntoIterator<Item = PathBuf>, file: PathBuf) {
        let mut distinct = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for cwd in folders {
            if seen.insert(cwd.clone()) {
                distinct.push(cwd);
            }
        }
        self.see(file.clone(), true);
        for cwd in &distinct {
            self.see_folder(cwd);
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
                if self.saved.remove(key).is_some() {
                    self.dropped.insert(key.clone());
                    changed = true;
                }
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
        self.saved = Self::read(file);
    }

    /// The mappings in `file`, keyed by canonical identity.
    fn read(file: &Path) -> HashMap<PathBuf, LinkedWorktree> {
        let Ok(text) = std::fs::read_to_string(file) else {
            return HashMap::new();
        };
        let Ok(saved) = serde_json::from_str::<HashMap<PathBuf, LinkedWorktree>>(&text) else {
            return HashMap::new();
        };
        saved
            .iter()
            .map(|(cwd, linked)| {
                let mut linked = linked.clone();
                linked.exists = cwd.is_dir();
                (path_key(cwd), linked)
            })
            .collect()
    }

    /// Writes the mappings, keeping those another process (the CLI, another
    /// window) added to the file since it was read.
    fn save(&mut self, path: &Path) {
        for (key, linked) in Self::read(path) {
            if !self.dropped.contains(&key) {
                self.saved.entry(key).or_insert(linked);
            }
        }
        let Ok(text) = serde_json::to_string(&self.saved) else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, text).is_ok() {
                let ours = FileStamp::for_path(&tmp);
                let _ = std::fs::rename(tmp, path);
                // What this wrote is no news to it, unless another process
                // already replaced it.
                let now = FileStamp::for_path(path);
                if let (Some(ours), Some(now), Some(seen)) = (ours, now, self.seen.get_mut(path))
                    && ours.same_file(&now)
                {
                    seen.stamp = Some(now);
                }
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

/// The git folder and the one every worktree shares, for an existing `.git`
/// folder or file.
fn git_dirs(git: &Path) -> Option<(PathBuf, PathBuf)> {
    if git.is_dir() {
        return Some((git.to_path_buf(), git.to_path_buf()));
    }
    let text = std::fs::read_to_string(git).ok()?;
    let path = text.strip_prefix("gitdir:")?.trim();
    let git_dir = normalize(git.parent()?.join(path));
    let common_dir = match std::fs::read_to_string(git_dir.join("commondir")) {
        Ok(path) => normalize(git_dir.join(path.trim())),
        Err(_) => git_dir.clone(),
    };
    Some((git_dir, common_dir))
}

/// Finds the repository holding `cwd`, including linked worktrees and
/// subfolders. Reading a few small files is safe on the UI thread.
pub(crate) fn repository(cwd: &Path) -> Option<Repository> {
    let mut dir = Some(cwd);
    while let Some(d) = dir {
        let git = d.join(".git");
        if !git.is_dir() && !git.is_file() {
            dir = d.parent();
            continue;
        }
        let (git_dir, common_dir) = git_dirs(&git)?;
        let branch = head_branch(&git_dir)?;
        return Some(Repository {
            root: d.to_path_buf(),
            git_dir,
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
        source: TaskSource::read(&git_dir),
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
                source: TaskSource::read(&admin),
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
    /// Commits `origin/<default>` has that `HEAD` doesn't, as last fetched;
    /// only for a project's main checkout.
    pub(crate) behind: Option<u32>,
}

pub(crate) struct Worktree {
    pub(crate) path: PathBuf,
    pub(crate) branch: Option<String>,
    pub(crate) current: bool,
}

fn git_timed(cwd: &Path, args: &[&str]) -> Result<String, String> {
    agentex_core::git::git_timed(cwd, args)
}

#[cfg(test)]
fn git_timed_with(cwd: &Path, args: &[&str], program: &Path) -> Result<String, String> {
    agentex_core::git::git_timed_with(cwd, args, program)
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
        behind: agentex_core::keep_current::main_behind(cwd),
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
            out.worktrees = agentex_core::git::parse_worktrees(&text)
                .into_iter()
                .map(|tree| Worktree {
                    current: path_key(&tree.path) == path_key(cwd)
                        || path_key(&tree.path) == path_key(&repo.root),
                    path: tree.path,
                    branch: Some(if tree.bare {
                        "bare".into()
                    } else {
                        tree.branch.unwrap_or_else(|| "(detached)".into())
                    }),
                })
                .collect();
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
        nested_worktrees_at(&dir)
    }

    pub(crate) fn nested_worktrees_at(dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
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
    fn saving_keeps_mappings_another_process_added() {
        let (main, a, b) = nested_worktrees("merge-save");
        let file = main.parent().unwrap().join("worktrees.json");
        let mut map = WorktreeMap::default();
        map.refresh_at_for_test([main.clone(), a.clone()], file.clone());
        // The CLI records B while the app runs, then the app saves again.
        let mut other = WorktreeMap::default();
        other.refresh_at_for_test([b.clone()], file.clone());
        git(&a, &["worktree", "remove", "--force", a.to_str().unwrap()]);
        map.refresh_at_for_test([main.clone(), a.clone()], file.clone());
        let saved: HashMap<PathBuf, LinkedWorktree> =
            serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert!(
            saved.keys().any(|k| path_key(k) == path_key(&b)),
            "{saved:?}"
        );
        assert!(saved.keys().any(|k| path_key(k) == path_key(&a)));
        cleanup(&main);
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
    fn is_current_until_git_or_a_folder_changes() {
        let (main, a, b) = nested_worktrees("current");
        let root = main.parent().unwrap().to_path_buf();
        let plain = root.join("plain");
        fs::create_dir(&plain).unwrap();
        let file = root.join("worktrees.json");
        let folders = [main.clone(), a.clone(), b.clone(), plain.clone()];
        let mut map = WorktreeMap::default();
        assert!(!map.is_current(&folders));
        let refresh = |map: &mut WorktreeMap| {
            *map = WorktreeMap::default();
            map.refresh_at_for_test(folders.clone(), file.clone());
            assert!(map.is_current(&folders));
        };
        refresh(&mut map);
        // Fewer folders need nothing new; another one does.
        assert!(map.is_current(&folders[..1]));
        assert!(!map.is_current([&root]));

        // Work in a checkout is not a change to its grouping or branch.
        fs::write(a.join("new.txt"), "x").unwrap();
        git(&a, &["add", "new.txt"]);
        git(&a, &["commit", "-qm", "work"]);
        assert!(map.is_current(&folders));

        let branch = |map: &WorktreeMap, cwd: &Path| map.info(cwd).unwrap().branch.clone();
        for change in [
            &(|| git(&a, &["checkout", "-qb", "other"])) as &dyn Fn(),
            &|| git(&main, &["checkout", "-qb", "topic"]),
            // A folder that wasn't in any repository.
            &|| git(&plain, &["init", "-q", "-b", "fresh", "."]),
            &|| {
                git(
                    &main,
                    &["worktree", "remove", "--force", b.to_str().unwrap()],
                )
            },
            &|| {
                let b = b.to_str().unwrap();
                git(&main, &["worktree", "add", "-q", "-b", "again", b])
            },
            // Another process records a mapping.
            &|| fs::write(&file, "{}").unwrap(),
        ] {
            change();
            assert!(!map.is_current(&folders));
            refresh(&mut map);
        }
        assert_eq!(branch(&map, &a).as_deref(), Some("other"));
        assert_eq!(branch(&map, &main).as_deref(), Some("topic"));
        assert_eq!(branch(&map, &plain).as_deref(), Some("fresh"));
        assert_eq!(branch(&map, &b).as_deref(), Some("again"));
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
                source: Default::default(),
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
    use std::time::Duration;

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
        let program = fake_git("#!/bin/sh\nprintf err >&2\nexit 1\n");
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
    fn git_disables_optional_locks() {
        let program = fake_git(
            "#!/bin/sh\n[ \"$1\" = --no-optional-locks ] || { echo missing >&2; exit 2; }\nprintf ok\n",
        );
        assert_eq!(
            git_timed_with(Path::new("/"), &["status"], &program).unwrap(),
            "ok"
        );
        let _ = std::fs::remove_dir_all(program.parent().unwrap());
    }

    #[test]
    fn git_timeout_kills_children_holding_pipes() {
        let program = fake_git("#!/bin/sh\n(sleep 30) &\nwait\n");
        let started = std::time::Instant::now();
        assert!(
            git_timed_with(Path::new("/"), &[], &program)
                .unwrap_err()
                .starts_with("git timed out after 5 seconds")
        );
        assert!(started.elapsed() < Duration::from_secs(10));
        let _ = std::fs::remove_dir_all(program.parent().unwrap());
    }
}
