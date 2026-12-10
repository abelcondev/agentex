//! Live, read-only `/status`: git, GitHub and the session's background tasks.
//!
//! The front ends compute this themselves and never pass it to a model or
//! save it in a session. All subprocess I/O has a deadline and bounded output.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde::Deserialize;

use crate::git::{TIMEOUT_SECS, Worktree, git_timed, parse_worktrees};
use crate::tasks::TaskInfo;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusKind {
    Git,
    Worktree,
    PullRequest,
    Issue,
    Task,
    Note,
}

impl StatusKind {
    pub fn section(self) -> &'static str {
        match self {
            Self::Git => "Repository",
            Self::Worktree => "Worktrees",
            Self::PullRequest => "Open pull requests",
            Self::Issue => "Open issues",
            Self::Task => "Running tasks",
            Self::Note => "Note",
        }
    }
}

#[derive(Clone, Debug)]
pub struct StatusRow {
    pub kind: StatusKind,
    pub text: String,
    /// Additional detail shown on hover, never needed to read the row.
    pub detail: String,
}

#[derive(Clone, Debug)]
pub struct StatusReport {
    pub cwd: PathBuf,
    pub rows: Vec<StatusRow>,
    /// One note when GitHub cannot be read, or git cannot answer.
    pub note: Option<String>,
}

impl StatusReport {
    /// The exact compact text printed by the CLI.
    pub fn text(&self) -> String {
        let mut lines = vec![format!("/status {}", self.cwd.display())];
        let mut section = None;
        for row in &self.rows {
            if section != Some(row.kind.section()) {
                section = Some(row.kind.section());
                lines.push(format!("{}:", section.unwrap()));
            }
            lines.push(format!("  {}", row.text));
        }
        if let Some(note) = &self.note {
            lines.push(format!("Note: {note}"));
        }
        lines.join("\n")
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Git {
    root: PathBuf,
    branch: String,
    ahead: Option<u32>,
    behind: Option<u32>,
    changes: usize,
    remote: Option<String>,
    worktrees: Vec<Worktree>,
}

#[derive(Debug, Deserialize)]
struct PullRequest {
    number: u64,
    title: String,
    #[serde(rename = "isDraft")]
    draft: bool,
    #[serde(rename = "statusCheckRollup", default)]
    checks: Vec<Check>,
}

#[derive(Debug, Deserialize)]
struct Check {
    #[serde(rename = "conclusion")]
    conclusion: Option<String>,
    #[serde(rename = "state")]
    state: Option<String>,
    #[serde(rename = "status", default)]
    status: Option<String>,
}

impl PullRequest {
    fn ci(&self) -> &'static str {
        if self.checks.iter().any(|c| {
            matches!(
                c.conclusion.as_deref(),
                Some(
                    "FAILURE"
                        | "ERROR"
                        | "TIMED_OUT"
                        | "CANCELLED"
                        | "ACTION_REQUIRED"
                        | "STARTUP_FAILURE"
                        | "STALE"
                )
            )
        }) {
            "failing"
        } else if self.checks.iter().any(|c| {
            !matches!(
                c.conclusion.as_deref(),
                Some("SUCCESS" | "NEUTRAL" | "SKIPPED")
            ) || c.state.as_deref() == Some("PENDING")
                || matches!(
                    c.status.as_deref(),
                    Some("IN_PROGRESS" | "QUEUED" | "PENDING" | "WAITING" | "REQUESTED")
                )
        }) {
            "pending"
        } else if self.checks.is_empty() {
            "no checks"
        } else {
            "passing"
        }
    }
}

#[derive(Debug, Deserialize)]
struct IssuesAnswer {
    data: IssueData,
}

#[derive(Debug, Deserialize)]
struct IssueData {
    repository: RepositoryIssues,
}

#[derive(Debug, Deserialize)]
struct RepositoryIssues {
    issues: IssueNodes,
}

#[derive(Debug, Deserialize)]
struct IssueNodes {
    nodes: Vec<IssueNode>,
}

#[derive(Debug, Deserialize)]
struct IssueNode {
    number: u64,
    title: String,
    labels: LabelNodes,
}

#[derive(Debug, Deserialize)]
struct LabelNodes {
    nodes: Vec<Label>,
}

#[derive(Debug, Deserialize)]
struct Label {
    name: String,
}

impl IssueNode {
    fn group(&self) -> &'static str {
        for priority in ["P1", "P2", "P3"] {
            if self.labels.nodes.iter().any(|l| {
                l.name.eq_ignore_ascii_case(priority)
                    || l.name
                        .split([':', ' '])
                        .next()
                        .is_some_and(|p| p.eq_ignore_ascii_case(priority))
            }) {
                return priority;
            }
        }
        "Other"
    }
}

pub fn collect(cwd: &Path, tasks: &[TaskInfo]) -> StatusReport {
    match git(cwd) {
        Ok(git) => report(cwd, git, tasks),
        Err(e) => StatusReport {
            cwd: cwd.to_path_buf(),
            rows: task_rows(tasks),
            note: Some(e),
        },
    }
}

fn report(cwd: &Path, git: Git, tasks: &[TaskInfo]) -> StatusReport {
    let mut rows = vec![StatusRow {
        kind: StatusKind::Git,
        text: format!(
            "{} · {} ahead, {} behind · {} uncommitted",
            git.branch,
            git.ahead.map_or_else(|| "?".into(), |n| n.to_string()),
            git.behind.map_or_else(|| "?".into(), |n| n.to_string()),
            git.changes
        ),
        detail: git.root.display().to_string(),
    }];
    for tree in &git.worktrees {
        rows.push(StatusRow {
            kind: StatusKind::Worktree,
            text: format!(
                "{} · {}",
                tree.path.display(),
                tree.branch.as_deref().unwrap_or("detached")
            ),
            detail: tree.path.display().to_string(),
        });
    }
    let mut note = None;
    match &git.remote {
        Some(repo) => match github(cwd, repo) {
            Ok(mut github_rows) => rows.append(&mut github_rows),
            Err(e) => note = Some(e),
        },
        None => note = Some("No GitHub remote; showing local status only.".into()),
    }
    rows.extend(task_rows(tasks));
    if !rows.iter().any(|r| r.kind == StatusKind::Task) {
        rows.push(StatusRow {
            kind: StatusKind::Task,
            text: "None running".into(),
            detail: String::new(),
        });
    }
    StatusReport {
        cwd: cwd.to_path_buf(),
        rows,
        note,
    }
}

fn task_rows(tasks: &[TaskInfo]) -> Vec<StatusRow> {
    tasks
        .iter()
        .filter(|t| t.running)
        .map(|t| StatusRow {
            kind: StatusKind::Task,
            text: format!("{} · {}", t.kind.label(), t.title),
            detail: if t.command.is_empty() {
                t.id.clone()
            } else {
                t.command.clone()
            },
        })
        .collect()
}

fn git(cwd: &Path) -> Result<Git, String> {
    let root = git_output(cwd, &["rev-parse", "--show-toplevel"])
        .map_err(|e| format!("Not a git repository ({e}); showing session tasks only."))?;
    // --porcelain=v1 --branch has one machine-readable record: branch,
    // upstream divergence and every changed path. Renames count once per
    // source line; untracked directories count as one entry, like git status.
    let porcelain = git_output(
        cwd,
        &[
            "status",
            "--porcelain=v1",
            "--branch",
            "--untracked-files=normal",
        ],
    )?;
    let parsed = parse_git_status(&porcelain);
    let remote = git_output(cwd, &["remote", "get-url", "origin"]).ok();
    let worktree_text = git_output(cwd, &["worktree", "list", "--porcelain"])?;
    Ok(Git {
        root: PathBuf::from(root.trim()),
        branch: parsed.branch,
        ahead: parsed.ahead,
        behind: parsed.behind,
        changes: parsed.changes,
        remote: remote.and_then(|s| github_repo(s.trim())),
        worktrees: parse_worktrees(&worktree_text),
    })
}

struct GitStatus {
    branch: String,
    ahead: Option<u32>,
    behind: Option<u32>,
    changes: usize,
    tracking: bool,
}

fn count_after(text: &str, label: &str) -> Option<u32> {
    let start = text.find(label)? + label.len();
    let tail = &text[start..];
    let digits = tail
        .trim_start()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>();
    digits.parse().ok()
}

fn parse_git_status(text: &str) -> GitStatus {
    let mut out = GitStatus {
        branch: "detached".into(),
        ahead: None,
        behind: None,
        changes: 0,
        tracking: false,
    };
    for line in text.lines() {
        if let Some(branch) = line.strip_prefix("## ") {
            if let Some((name, rest)) = branch.split_once("...") {
                out.branch = if name == "HEAD (no branch)" {
                    "detached".into()
                } else {
                    name.into()
                };
                out.tracking = true;
                out.ahead = count_after(rest, "ahead").or(Some(0));
                out.behind = count_after(rest, "behind").or(Some(0));
            } else {
                out.branch = if branch == "HEAD (no branch)" {
                    "detached".into()
                } else {
                    branch.into()
                };
                if branch != "HEAD (no branch)" && !branch.contains("...") {
                    out.ahead = Some(0);
                    out.behind = Some(0);
                }
            }
        } else if line.len() >= 3 && !line.starts_with("##") {
            out.changes += 1;
        }
    }
    out
}

/// Extracts owner/repo from HTTPS or SSH GitHub remotes. Other hosts stay out
/// of GitHub queries (including lookalikes).
fn github_repo(remote: &str) -> Option<String> {
    let path = remote
        .strip_prefix("https://github.com/")
        .or_else(|| remote.strip_prefix("http://github.com/"))
        .or_else(|| remote.strip_prefix("git@github.com:"))
        .or_else(|| remote.strip_prefix("ssh://git@github.com/"))?;
    let path = path.trim_end_matches('/').trim_end_matches(".git");
    let (owner, repo) = path.split_once('/')?;
    let repo = repo.trim_end_matches('/');
    if owner.is_empty() || repo.is_empty() || repo.contains('/') {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

fn github(cwd: &Path, repo: &str) -> Result<Vec<StatusRow>, String> {
    let prs: Vec<PullRequest> = serde_json::from_slice(&gh_output(
        cwd,
        &[
            "pr",
            "list",
            "--state",
            "open",
            "--limit",
            "100",
            "--json",
            "number,title,isDraft,statusCheckRollup",
        ],
    )?)
    .map_err(|e| format!("Could not read pull requests: {e}"))?;
    let (owner, name) = repo.split_once('/').expect("validated github repo");
    let query = "query($o:String!,$n:String!){repository(owner:$o,name:$n){issues(states:OPEN,first:100){nodes{number title labels(first:20){nodes{name}}}}}}".to_string();
    let issues: IssuesAnswer = serde_json::from_slice(&gh_output(
        cwd,
        &[
            "api",
            "graphql",
            "-f",
            &format!("query={query}"),
            "-f",
            &format!("o={owner}"),
            "-f",
            &format!("n={name}"),
        ],
    )?)
    .map_err(|e| format!("Could not read issues: {e}"))?;
    let mut rows = Vec::new();
    if prs.is_empty() {
        rows.push(StatusRow {
            kind: StatusKind::PullRequest,
            text: "None open".into(),
            detail: String::new(),
        });
    }
    for pr in prs {
        rows.push(StatusRow {
            kind: StatusKind::PullRequest,
            text: format!(
                "#{} · {} · {} · CI {}",
                pr.number,
                pr.title,
                if pr.draft { "draft" } else { "ready" },
                pr.ci()
            ),
            detail: format!("{repo}/pull/{}", pr.number),
        });
    }
    let mut groups: BTreeMap<&str, Vec<&IssueNode>> = BTreeMap::new();
    for issue in &issues.data.repository.issues.nodes {
        groups.entry(issue.group()).or_default().push(issue);
    }
    if groups.is_empty() {
        rows.push(StatusRow {
            kind: StatusKind::Issue,
            text: "None open".into(),
            detail: String::new(),
        });
    }
    for group in ["P1", "P2", "P3", "Other"] {
        if let Some(items) = groups.remove(group) {
            for issue in items {
                rows.push(StatusRow {
                    kind: StatusKind::Issue,
                    text: format!("{} #{} · {}", group, issue.number, issue.title),
                    detail: format!("{repo}/issues/{}", issue.number),
                });
            }
        }
    }
    Ok(rows)
}

fn gh_output(cwd: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let (out, err, ok) = run(Command::new("gh").args(args), cwd);
    if !ok {
        let message = format!("{out}\n{err}").to_lowercase();
        if message.contains("could not find executable") || message.contains("no such file") {
            return Err("GitHub CLI (gh) isn't installed; showing local status only.".into());
        }
        if message.contains("auth login")
            || message.contains("not logged in")
            || message.contains("token")
        {
            return Err(
                "GitHub CLI is not authenticated; run `gh auth login`; showing local status only."
                    .into(),
            );
        }
        return Err("GitHub is unavailable; showing local status only.".into());
    }
    Ok(out.into_bytes())
}

fn git_output(cwd: &Path, args: &[&str]) -> Result<String, String> {
    git_timed(cwd, args)
}

/// Runs one command with a process-group deadline and capped output. The PID
/// passed to killpg is always this child's own process group, never a pattern.
fn run(command: &mut Command, cwd: &Path) -> (String, String, bool) {
    use std::os::unix::process::CommandExt;
    command
        .current_dir(cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) => return (String::new(), e.to_string(), false),
    };
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let out_thread = std::thread::spawn(|| drain(stdout));
    let err_thread = std::thread::spawn(|| drain(stderr));
    let deadline = std::time::Instant::now() + Duration::from_secs(TIMEOUT_SECS);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if std::time::Instant::now() >= deadline => break None,
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => break None,
        }
    };
    if status.is_none() {
        unsafe { libc::killpg(child.id() as i32, libc::SIGKILL) };
        let _ = child.kill();
    }
    let success = child.wait().ok().is_some_and(|s| s.success());
    (
        out_thread.join().unwrap_or_default(),
        err_thread.join().unwrap_or_default(),
        success,
    )
}

fn drain(reader: impl std::io::Read + Send + 'static) -> String {
    let mut reader = reader;
    let mut text = String::new();
    let mut buffer = [0u8; 8192];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) if text.len() < 1024 * 1024 => {
                let end = n.min(1024 * 1024 - text.len());
                text.push_str(&String::from_utf8_lossy(&buffer[..end]));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_status_parses_divergence_and_changes() {
        let git = parse_git_status(
            "## feature/x...origin/feature/x [ahead 2, behind 1]\n M tracked\n?? new\nR  old -> renamed\n",
        );
        assert_eq!(git.branch, "feature/x");
        assert_eq!(git.ahead, Some(2));
        assert_eq!(git.behind, Some(1));
        assert_eq!(git.changes, 3);
        let clean = parse_git_status("## main\n");
        assert_eq!(
            (clean.ahead, clean.behind, clean.changes),
            (Some(0), Some(0), 0)
        );
        let detached = parse_git_status("## HEAD (no branch)\n");
        assert_eq!(detached.branch, "detached");
        assert_eq!(detached.ahead, None);
    }

    #[test]
    fn worktree_porcelain_parses_detached_and_branches() {
        let trees = parse_worktrees(
            "worktree /repo\nHEAD a\nbranch refs/heads/main\n\nworktree /tmp/wt\nHEAD b\ndetached\n",
        );
        assert_eq!(
            trees,
            vec![
                crate::git::Worktree {
                    path: "/repo".into(),
                    branch: Some("main".into())
                },
                Worktree {
                    path: "/tmp/wt".into(),
                    branch: None
                }
            ]
        );
    }

    #[test]
    fn github_remotes_reject_non_github_hosts() {
        for remote in [
            "https://github.com/o/r.git",
            "git@github.com:o/r",
            "ssh://git@github.com/o/r.git",
        ] {
            assert_eq!(github_repo(remote).as_deref(), Some("o/r"));
        }
        for remote in [
            "https://gitlab.com/o/r",
            "https://github.com.evil/o/r",
            "git@github.com:o/r/extra",
            "/local/repo",
        ] {
            assert_eq!(github_repo(remote), None);
        }
    }

    #[test]
    fn pull_requests_parse_and_summarize_ci() {
        let prs: Vec<PullRequest> = serde_json::from_str(r#"[
          {"number":1,"title":"Ready","isDraft":false,"statusCheckRollup":[{"status":"COMPLETED","conclusion":"SUCCESS","state":null}]},
          {"number":2,"title":"Draft","isDraft":true,"statusCheckRollup":[{"status":"IN_PROGRESS","conclusion":null,"state":null}]},
          {"number":3,"title":"Broken","isDraft":false,"statusCheckRollup":[{"status":"COMPLETED","conclusion":"FAILURE","state":null}]},
          {"number":4,"title":"No checks","isDraft":false,"statusCheckRollup":[]}
        ]"#).unwrap();
        assert_eq!(
            prs.iter().map(PullRequest::ci).collect::<Vec<_>>(),
            ["passing", "pending", "failing", "no checks"]
        );
        assert!(!prs[0].draft && prs[1].draft);
    }

    #[test]
    fn issues_group_by_priority_then_other() {
        let answer: IssuesAnswer = serde_json::from_str(
            r#"{"data":{"repository":{"issues":{"nodes":[
          {"number":1,"title":"Urgent","labels":{"nodes":[{"name":"bug"},{"name":"P1"}]}},
          {"number":2,"title":"Normal","labels":{"nodes":[{"name":"p2: later"}]}},
          {"number":3,"title":"Misc","labels":{"nodes":[]}}
        ]}}}}"#,
        )
        .unwrap();
        let nodes = &answer.data.repository.issues.nodes;
        assert_eq!(
            nodes.iter().map(IssueNode::group).collect::<Vec<_>>(),
            ["P1", "P2", "Other"]
        );
    }

    #[test]
    fn no_tasks_and_no_github_remote_degrade_locally() {
        let report = report(
            Path::new("/repo"),
            Git {
                root: "/repo".into(),
                branch: "main".into(),
                ahead: Some(0),
                behind: Some(0),
                changes: 0,
                remote: None,
                worktrees: vec![crate::git::Worktree {
                    path: "/repo".into(),
                    branch: Some("main".into()),
                }],
            },
            &[],
        );
        assert!(report.note.as_deref().unwrap().contains("No GitHub remote"));
        assert!(report.text().contains("None running"));
    }
}
