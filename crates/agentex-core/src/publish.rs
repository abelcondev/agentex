//! The first publication of a local project: its `origin` is empty, so there
//! is no `origin/main` for task worktrees ([`crate::worktree`]) to start from
//! and none for their pull requests to target.
//!
//! [`plan`] says what would be published and where, without changing
//! anything; the app and the CLI show it ([`Plan::lines`]) and call
//! [`publish`] only once the user approves. Only commits are published:
//! uncommitted and untracked files stay as they are, and neither the index
//! nor the files are touched. The remote is asked again right before the
//! push, and git creates the branch only if it still isn't there, so history
//! on the remote is never overwritten.

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::git::run_timed_for;
use crate::worktree::{self, FETCH_TIMEOUT, Repo, git, git_ok, ref_exists};

/// A first push sends the whole history, and runs the user's pre-push hooks.
const PUSH_TIMEOUT: Duration = Duration::from_secs(600);
/// The message of the empty commit made when the project has none.
const FIRST_COMMIT: &str = "Initial commit";
/// How many of the files left out are named.
const NAMED_FILES: usize = 3;

/// Why the remote could not be asked, or refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteError {
    /// It refused the user, or it isn't there: GitHub answers both the same.
    Access(String),
    /// It could not be reached.
    Network(String),
    Other(String),
}

impl RemoteError {
    /// Tells them apart by what git (run with `LC_ALL=C`) and ssh say.
    fn from_git(message: &str) -> Self {
        let text = message.to_lowercase();
        let has = |words: &[&str]| words.iter().any(|w| text.contains(w));
        // First: these also come with "unable to access" or "could not read
        // from remote repository", whatever the cause.
        let network = [
            "could not resolve",
            "couldn't resolve",
            "couldn't connect",
            "could not connect",
            "failed to connect",
            "unable to connect",
            "connection refused",
            "connection reset",
            "connection timed out",
            "connection closed",
            "operation timed out",
            "timed out after",
            "network is unreachable",
            "network is down",
            "no route to host",
        ];
        let access = [
            "authentication failed",
            "could not read username",
            "could not read password",
            "terminal prompts disabled",
            "invalid username or",
            "permission denied",
            "permission to",
            "access denied",
            "host key verification failed",
            "returned error: 401",
            "returned error: 403",
            "returned error: 404",
            "repository not found",
            "' not found",
            "does not appear to be a git repository",
            "does not exist",
        ];
        let message = redact(message.trim());
        if has(&network) {
            Self::Network(message)
        } else if has(&access) {
            Self::Access(message)
        } else {
            Self::Other(message)
        }
    }
}

impl fmt::Display for RemoteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Access(e) => write!(
                f,
                "origin refused access or doesn't exist. Check its address and that git can sign in to it, then try again. ({e})"
            ),
            Self::Network(e) => write!(
                f,
                "Could not reach origin. Check the connection, then try again. ({e})"
            ),
            Self::Other(e) => write!(f, "git could not use origin: {e}"),
        }
    }
}

/// `text` without the credentials of any http(s) address in it.
fn redact(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let (before, after) = rest.split_at(at + 3);
        out.push_str(before);
        let end = after
            .find(|c: char| c == '/' || c == '\'' || c == '"' || c.is_whitespace())
            .unwrap_or(after.len());
        let (host, tail) = after.split_at(end);
        let web = before.ends_with("http://") || before.ends_with("https://");
        out.push_str(match host.rfind('@') {
            Some(user) if web => &host[user + 1..],
            _ => host,
        });
        rest = tail;
    }
    out.push_str(rest);
    out
}

/// Runs a git command that talks to the remote.
fn remote_git(cwd: &Path, args: &[&str], timeout: Duration) -> Result<String, RemoteError> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(cwd)
        .args(args)
        // Never wait on a password prompt nobody can see.
        .env("GIT_TERMINAL_PROMPT", "0")
        // Its messages are read (see [`RemoteError::from_git`]).
        .env("LC_ALL", "C");
    match run_timed_for(command, timeout) {
        Ok(out) if out.success => Ok(out.stdout),
        Ok(out) => Err(RemoteError::from_git(&out.stderr)),
        Err(e) => Err(RemoteError::from_git(&e)),
    }
}

/// The refs `remote` (a name or an address) has, as (commit, name); none
/// when it is empty.
fn refs_of(cwd: &Path, remote: &str) -> Result<Vec<(String, String)>, RemoteError> {
    let out = remote_git(cwd, &["ls-remote", "--quiet", "--", remote], FETCH_TIMEOUT)?;
    Ok(out
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .map(|(commit, name)| (commit.to_string(), name.to_string()))
        .collect())
}

/// Whether origin has no refs at all. An error is not an answer: it says
/// whether origin refused or could not be reached.
pub fn origin_is_empty(cwd: &Path) -> Result<bool, RemoteError> {
    refs_of(cwd, "origin").map(|refs| refs.is_empty())
}

/// The first publication of a project, for the user to approve.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    /// The project's main checkout (or its bare repository).
    pub project: PathBuf,
    /// Where it goes: origin's push address, without credentials.
    pub url: String,
    /// The branch published, under the same name.
    pub branch: String,
    /// The commit published; `None` when the project has none and no files
    /// either: an empty first commit is made.
    pub commit: Option<String>,
    /// The commit's subject.
    pub subject: String,
    /// How many commits the branch has.
    pub commits: usize,
    /// How many files the commit has.
    pub files: usize,
    /// Tracked files with changes not committed: left out.
    pub uncommitted: Vec<String>,
    /// Files and folders git doesn't track: left out.
    pub untracked: Vec<String>,
    /// The project's other local branches: left out.
    pub other_branches: Vec<String>,
}

impl Plan {
    /// What the user approves, a paragraph each.
    pub fn lines(&self) -> Vec<String> {
        let mut lines = vec![
            format!(
                "origin is empty, so worktrees have no branch to start from. Publishing {} gives them one.",
                self.branch
            ),
            format!("Where: {}", self.url),
        ];
        lines.push(match &self.commit {
            Some(commit) => format!(
                "What: the branch {}, with its whole history: {} up to {} “{}”, {}. Anyone who can see that repository can read it.",
                self.branch,
                count(self.commits, "commit", "commits"),
                short(commit),
                self.subject,
                count(self.files, "file", "files"),
            ),
            None => format!(
                "What: the branch {} with a new, empty commit “{FIRST_COMMIT}”, as nothing is committed here yet.",
                self.branch
            ),
        });
        let mut left = Vec::new();
        for (names, one, many) in [
            (
                &self.uncommitted,
                "file with uncommitted changes",
                "files with uncommitted changes",
            ),
            (
                &self.untracked,
                "untracked file or folder",
                "untracked files or folders",
            ),
            (&self.other_branches, "other branch", "other branches"),
        ] {
            if !names.is_empty() {
                left.push(named(names, one, many));
            }
        }
        if !left.is_empty() {
            lines.push(format!(
                "Not published, and left as is: {}.",
                left.join("; ")
            ));
        }
        lines
    }
}

fn short(commit: &str) -> &str {
    commit.get(..7).unwrap_or(commit)
}

fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// How many `names` there are, and the first of them.
fn named(names: &[String], one: &str, many: &str) -> String {
    let first = names[..names.len().min(NAMED_FILES)].join(", ");
    let more = if names.len() > NAMED_FILES {
        ", …"
    } else {
        ""
    };
    format!("{} ({first}{more})", count(names.len(), one, many))
}

/// The address origin pushes to, as git resolves it.
fn push_address(cwd: &Path) -> Result<String, String> {
    let out = git(cwd, &["remote", "get-url", "--push", "--all", "origin"])?;
    match out.lines().collect::<Vec<_>>().as_slice() {
        [one] => Ok(one.to_string()),
        many => Err(format!(
            "origin pushes to {} addresses, so publishing it is left to you: push its first branch yourself, then try again.",
            many.len()
        )),
    }
}

/// The refs of the repository origin pushes to, which may have another
/// address than the one it fetches from; both are asked then.
fn published_refs(cwd: &Path) -> Result<Vec<(String, String)>, String> {
    let mut refs = refs_of(cwd, "origin").map_err(|e| e.to_string())?;
    let push = push_address(cwd)?;
    if git(cwd, &["remote", "get-url", "origin"])?.trim() != push {
        for r in refs_of(cwd, &push).map_err(|e| e.to_string())? {
            if !refs.contains(&r) {
                refs.push(r);
            }
        }
    }
    Ok(refs)
}

/// The commit of local branch `name`.
fn commit_of(cwd: &Path, name: &str) -> Option<String> {
    let rev = format!("refs/heads/{name}^{{commit}}");
    git(cwd, &["rev-parse", "--verify", "--quiet", &rev])
        .ok()
        .map(|c| c.trim().to_string())
}

/// The files with uncommitted changes, and the untracked ones. Paths come
/// NUL-separated, so none is quoted.
fn local_changes(cwd: &Path) -> Result<(Vec<String>, Vec<String>), String> {
    let out = git(
        cwd,
        &["status", "--porcelain", "-z", "--untracked-files=normal"],
    )?;
    let (mut changed, mut untracked) = (Vec::new(), Vec::new());
    let mut entries = out.split('\0');
    while let Some(entry) = entries.next() {
        let (Some(state), Some(path)) = (entry.get(..2), entry.get(3..)) else {
            continue;
        };
        if state == "??" {
            untracked.push(path.to_string());
            continue;
        }
        if state.contains(['R', 'C']) {
            // The name it had comes next.
            entries.next();
        }
        changed.push(path.to_string());
    }
    Ok((changed, untracked))
}

/// What the first publication of the project holding `cwd` would be. Reads
/// only. An error says why there is nothing to approve.
///
/// The branch is the local `main` or `master`, else the one checked out in
/// the project's main checkout: the first branch a host gets becomes its
/// default one, which a feature branch shouldn't.
pub fn plan(cwd: &Path) -> Result<Plan, String> {
    let project = Repo::of(cwd)?.home();
    if !published_refs(&project)?.is_empty() {
        return Err(NOT_EMPTY.into());
    }
    let url = redact(&push_address(&project)?);
    let checked_out = git(&project, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .ok()
        .map(|b| b.trim().to_string());
    let mut branches: Vec<String> = git(
        &project,
        &["for-each-ref", "--format=%(refname:lstrip=2)", "refs/heads"],
    )?
    .lines()
    .map(String::from)
    .collect();
    let branch = ["main", "master"]
        .into_iter()
        .find(|b| branches.iter().any(|x| x == b))
        .map(String::from)
        .or(checked_out)
        .ok_or("No branch is checked out in the project: check out the one to publish as its main branch, then try again.")?;
    let commit = commit_of(&project, &branch);
    if commit.is_none() && !branches.is_empty() {
        return Err(format!(
            "The branch {branch} has no commits yet: check out the one to publish as the main branch ({}), then try again.",
            branches.join(", ")
        ));
    }
    branches.retain(|b| *b != branch);
    let (uncommitted, untracked) = if git(&project, &["rev-parse", "--is-inside-work-tree"])
        .is_ok_and(|o| o.trim() == "true")
    {
        local_changes(&project)?
    } else {
        Default::default()
    };
    let (mut subject, mut commits, mut files) = (FIRST_COMMIT.to_string(), 1, 0);
    match &commit {
        Some(commit) => {
            subject = git(&project, &["log", "-1", "--format=%s", commit])?
                .trim()
                .to_string();
            commits = git(&project, &["rev-list", "--count", commit])?
                .trim()
                .parse()
                .unwrap_or(0);
            files = git(&project, &["ls-tree", "-r", "-z", "--name-only", commit])?
                .split('\0')
                .filter(|f| !f.is_empty())
                .count();
        }
        // Which files the first commit takes is the user's choice, and a
        // base without them is of no use to a worktree.
        None => {
            let names: Vec<String> = uncommitted.iter().chain(&untracked).cloned().collect();
            if !names.is_empty() {
                return Err(format!(
                    "origin is empty and nothing is committed in this project yet. Commit the files to publish first (it has {}), which its local chat can do, then try again.",
                    named(&names, "file or folder", "files or folders")
                ));
            }
        }
    }
    Ok(Plan {
        project,
        url,
        branch,
        commit,
        subject,
        commits,
        files,
        uncommitted,
        untracked,
        other_branches: branches,
    })
}

const NOT_EMPTY: &str = "origin is no longer empty: someone published to it. Nothing was published from here; try again to start from what it has now.";

/// Publishes what `plan` says, as the user approved it, and checks that
/// origin's base branch is there to start worktrees from; the base
/// (`origin/main`). The commit is the one approved, even if the branch moved
/// since. If nothing was published, nothing changed here either.
pub fn publish(plan: &Plan) -> Result<String, String> {
    let cwd = plan.project.as_path();
    if redact(&push_address(cwd)?) != plan.url {
        return Err(
            "origin's address changed since this was approved. Nothing was published; try again."
                .into(),
        );
    }
    let name = format!("refs/heads/{}", plan.branch);
    let commit = match &plan.commit {
        Some(commit) => commit.clone(),
        None => first_commit(cwd, &name)?,
    };
    let there = |refs: &[(String, String)]| refs.iter().any(|(c, n)| *c == commit && *n == name);
    let refs = published_refs(cwd)?;
    if !refs.is_empty() && !there(&refs) {
        return Err(NOT_EMPTY.into());
    }
    if refs.is_empty() {
        // The lease on an empty value lets git only create the branch: one
        // that appeared since is refused, whatever its history. Tags and
        // submodules, which the user's config may push along, weren't shown.
        let lease = format!("--force-with-lease={name}:");
        let refspec = format!("{commit}:{name}");
        let pushed = remote_git(
            cwd,
            &[
                "push",
                "--quiet",
                "--no-follow-tags",
                "--recurse-submodules=no",
                &lease,
                "origin",
                &refspec,
            ],
            PUSH_TIMEOUT,
        );
        if let Err(e) = pushed {
            // It may have arrived all the same (the connection dropped after).
            match published_refs(cwd) {
                Ok(refs) if there(&refs) => {}
                Ok(refs) if !refs.is_empty() => return Err(NOT_EMPTY.into()),
                Ok(_) => return Err(format!("Nothing was published. {e}")),
                Err(_) => {
                    return Err(format!(
                        "The push failed, and whether anything was published could not be checked; try again. {e}"
                    ));
                }
            }
        }
    }
    if plan.commit.is_none() {
        // The branch had no commit: only made if it still has none.
        git(cwd, &["update-ref", &name, &commit, ""]).map_err(|e| {
            format!(
                "Published {}, but the branch here got a commit of its own meanwhile ({e}).",
                plan.branch
            )
        })?;
    }
    verify_base(plan, &commit)
}

/// An empty commit for an empty project, on no branch yet; `name` is the one
/// it is for. The index stays as it is.
fn first_commit(cwd: &Path, name: &str) -> Result<String, String> {
    if ref_exists(cwd, name) {
        return Err(
            "The project got its first commit since this was approved. Nothing was published; try again."
                .into(),
        );
    }
    let tree = git(cwd, &["hash-object", "-w", "-t", "tree", "/dev/null"])?;
    git(cwd, &["commit-tree", tree.trim(), "-m", FIRST_COMMIT]).map(|c| c.trim().to_string())
}

/// Fetches origin and makes sure the published branch is its base now.
fn verify_base(plan: &Plan, commit: &str) -> Result<String, String> {
    let cwd = plan.project.as_path();
    let but = |e: String| format!("Published {}, but {e}", plan.branch);
    remote_git(cwd, &["fetch", "--quiet", "origin"], FETCH_TIMEOUT)
        .map_err(|e| but(format!("it could not be fetched back. {e}")))?;
    let base = format!("origin/{}", plan.branch);
    if !git_ok(
        cwd,
        &[
            "merge-base",
            "--is-ancestor",
            commit,
            &format!("refs/remotes/{base}"),
        ],
    ) {
        return Err(but(format!(
            "{base} is not there after fetching: check remote.origin.fetch in the project's git config."
        )));
    }
    // `main` and `master` are found by name; another only through this.
    if worktree::base_ref(cwd).as_deref() != Some(&base) {
        git(cwd, &["remote", "set-head", "origin", &plan.branch]).map_err(but)?;
    }
    // As `push -u` would, unless the user set another.
    let upstream = format!("branch.{}.merge", plan.branch);
    if !git_ok(cwd, &["config", "--get", &upstream]) {
        let _ = git(
            cwd,
            &[
                "branch",
                "--quiet",
                "--set-upstream-to",
                &base,
                &plan.branch,
            ],
        );
    }
    match worktree::base_ref(cwd) {
        Some(found) if found == base => Ok(base),
        _ => Err(but(format!("{base} is not origin's main branch."))),
    }
}

#[cfg(test)]
mod tests;
