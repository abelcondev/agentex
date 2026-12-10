//! Live, read-only `/status`: git, GitHub and the session's background tasks.
//!
//! The front ends compute this themselves and never pass it to a model or
//! save it in a session. All subprocess I/O has a deadline and bounded output.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Deserialize;

use std::collections::BTreeMap;

use crate::git::{ProcessOutput, Worktree, git_timed, parse_worktrees, run_timed};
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

pub const LIST_LIMIT: usize = 100;
const ISSUE_LIMIT: usize = 500;

#[derive(Clone, Debug)]
pub struct WorktreeAgent {
    pub cwd: PathBuf,
    pub label: String,
    pub tasks: Vec<String>,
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

#[derive(Clone, Debug, PartialEq, Eq)]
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

impl Check {
    fn outcome(&self) -> Option<&str> {
        self.conclusion.as_deref().or(self.state.as_deref())
    }
}

impl PullRequest {
    fn ci(&self) -> &'static str {
        if self.checks.is_empty() {
            return "no checks";
        }
        if self.checks.iter().any(|c| {
            matches!(
                c.outcome(),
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
            !matches!(c.outcome(), Some("SUCCESS" | "NEUTRAL" | "SKIPPED"))
                || matches!(
                    c.status.as_deref(),
                    Some("IN_PROGRESS" | "QUEUED" | "PENDING" | "WAITING" | "REQUESTED")
                )
        }) {
            "pending"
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
    #[serde(rename = "pageInfo", default)]
    page: PageInfo,
}

#[derive(Debug, Default, Deserialize)]
struct PageInfo {
    #[serde(rename = "hasNextPage", default)]
    next: bool,
    #[serde(rename = "endCursor", default)]
    end_cursor: Option<String>,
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
    collect_with_agents(cwd, tasks, &[])
}

pub fn collect_with_agents(
    cwd: &Path,
    tasks: &[TaskInfo],
    agents: &[WorktreeAgent],
) -> StatusReport {
    match git(cwd) {
        Ok(git) => report(cwd, git, tasks, agents),
        Err(e) => StatusReport {
            cwd: cwd.to_path_buf(),
            rows: task_rows(tasks),
            note: Some(e),
        },
    }
}

fn report(cwd: &Path, git: Git, tasks: &[TaskInfo], agents: &[WorktreeAgent]) -> StatusReport {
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
        let mut fields = vec![
            short_worktree_path(&tree.path, &git),
            if tree.bare {
                "bare".into()
            } else {
                tree.branch.as_deref().unwrap_or("detached").to_string()
            },
        ];
        let agents_text = worktree_agents_text(agents, &tree.path);
        if !agents_text.is_empty() {
            fields.push(agents_text);
        }
        rows.push(StatusRow {
            kind: StatusKind::Worktree,
            text: fields.join(" · "),
            detail: format!(
                "{}\n{}",
                tree.path.display(),
                worktree_agent_detail(agents, &tree.path)
            ),
        });
    }
    let mut note = None;
    match &git.remote {
        Some(repo) => match github(cwd, repo) {
            Ok((mut github_rows, errors)) => {
                rows.append(&mut github_rows);
                if !errors.is_empty() {
                    note = Some(errors.join("; "));
                }
            }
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
        if let Some(header) = line.strip_prefix("## ") {
            let header = header.strip_prefix("No commits yet on ").unwrap_or(header);
            if let Some((name, rest)) = header.split_once("...") {
                out.branch = if name == "HEAD (no branch)" {
                    "detached".into()
                } else {
                    name.into()
                };
                out.tracking = true;
                out.ahead = count_after(rest, "ahead").or(Some(0));
                out.behind = count_after(rest, "behind").or(Some(0));
                if rest.contains("[gone]") {
                    out.branch.push_str(" (upstream gone)");
                }
            } else if header == "HEAD (no branch)" {
                out.branch = "detached".into();
            } else {
                out.branch = header.into();
                out.ahead = Some(0);
                out.behind = Some(0);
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

fn github(cwd: &Path, repo: &str) -> Result<(Vec<StatusRow>, Vec<String>), String> {
    let mut errors = Vec::new();
    let prs = match gh_output(
        cwd,
        &[
            "pr",
            "list",
            "--state",
            "open",
            "--repo",
            repo,
            "--limit",
            &(LIST_LIMIT + 1).to_string(),
            "--json",
            "number,title,isDraft,statusCheckRollup",
        ],
    ) {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(prs) => Some(prs),
            Err(e) => {
                errors.push(format!("pull requests: {e}"));
                None
            }
        },
        Err(e) => {
            errors.push(e);
            None
        }
    };
    let issues = github_issues(cwd, repo, &mut errors);
    github_rows(repo, prs, issues, errors)
}

fn github_issues(cwd: &Path, repo: &str, errors: &mut Vec<String>) -> Option<IssuesAnswer> {
    let (owner, name) = repo.split_once('/').expect("validated github repo");
    let query = "query($o:String!,$n:String!,$c:String){repository(owner:$o,name:$n){issues(states:OPEN,first:100,after:$c){nodes{number title labels(first:20){nodes{name}}} pageInfo{hasNextPage endCursor}}}}".to_string();
    let mut nodes = Vec::new();
    let mut cursor = String::new();
    let mut next = true;
    for _ in 0..(ISSUE_LIMIT / LIST_LIMIT) {
        if !next {
            break;
        }
        let bytes = match gh_output(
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
                "-F",
                &format!("c={cursor}"),
            ],
        ) {
            Ok(bytes) => bytes,
            Err(e) => {
                errors.push(e);
                return None;
            }
        };
        let page: IssuesAnswer = match serde_json::from_slice(&bytes) {
            Ok(page) => page,
            Err(e) => {
                errors.push(format!("Could not read issues: {e}"));
                return None;
            }
        };
        let connection = page.data.repository.issues;
        nodes.extend(connection.nodes);
        next = connection.page.next;
        if next {
            let Some(end_cursor) = connection.page.end_cursor else {
                break;
            };
            cursor = end_cursor;
        }
    }
    Some(IssuesAnswer {
        data: IssueData {
            repository: RepositoryIssues {
                issues: IssueNodes {
                    nodes,
                    page: PageInfo {
                        next,
                        end_cursor: None,
                    },
                },
            },
        },
    })
}

fn github_rows(
    repo: &str,
    prs: Option<Vec<PullRequest>>,
    issues: Option<IssuesAnswer>,
    errors: Vec<String>,
) -> Result<(Vec<StatusRow>, Vec<String>), String> {
    let mut rows = Vec::new();
    if let Some(prs) = prs {
        if prs.is_empty() {
            rows.push(StatusRow {
                kind: StatusKind::PullRequest,
                text: "None open".into(),
                detail: String::new(),
            });
        }
        for pr in prs.iter().take(LIST_LIMIT) {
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
        if prs.len() > LIST_LIMIT {
            rows.push(StatusRow {
                kind: StatusKind::PullRequest,
                text: "+more".into(),
                detail: String::new(),
            });
        }
    }
    if let Some(issues) = issues {
        let nodes = issues.data.repository.issues.nodes;
        if nodes.is_empty() {
            rows.push(StatusRow {
                kind: StatusKind::Issue,
                text: "None open".into(),
                detail: String::new(),
            });
        }
        let mut groups: BTreeMap<&str, Vec<&IssueNode>> = BTreeMap::new();
        for issue in &nodes {
            groups.entry(issue.group()).or_default().push(issue);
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
        if issues.data.repository.issues.page.next {
            rows.push(StatusRow {
                kind: StatusKind::Issue,
                text: format!("+more (first {ISSUE_LIMIT} only)"),
                detail: String::new(),
            });
        }
    }
    let mut unique_errors = Vec::new();
    for error in errors {
        if !unique_errors.contains(&error) {
            unique_errors.push(error);
        }
    }
    Ok((rows, unique_errors))
}

fn short_worktree_path(path: &Path, git: &Git) -> String {
    let parent = git.root.parent().unwrap_or(&git.root);
    if let Ok(rest) = path.strip_prefix(parent) {
        return rest.display().to_string();
    }
    if let Some(home) = std::env::var("HOME").ok().filter(|h| !h.is_empty())
        && let Ok(rest) = path.strip_prefix(home)
    {
        return format!("~/{}", rest.display());
    }
    path.display().to_string()
}

fn worktree_agents_text(agents: &[WorktreeAgent], path: &Path) -> String {
    agents
        .iter()
        .filter(|a| paths_match(&a.cwd, path))
        .map(|a| a.label.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

fn worktree_agent_detail(agents: &[WorktreeAgent], path: &Path) -> String {
    let mut lines = Vec::new();
    for agent in agents.iter().filter(|a| paths_match(&a.cwd, path)) {
        lines.push(if agent.tasks.is_empty() {
            format!("{} · idle", agent.label)
        } else {
            format!("{} · {}", agent.label, agent.tasks.join(", "))
        });
    }
    if lines.is_empty() {
        "No agentex conversation".into()
    } else {
        lines.join("\n")
    }
}

pub fn paths_match(a: &Path, b: &Path) -> bool {
    fn key(path: &Path) -> PathBuf {
        if let Ok(path) = path.canonicalize() {
            return path;
        }
        if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
            return key(parent).join(name);
        }
        path.to_path_buf()
    }
    key(a) == key(b)
}

fn gh_output(cwd: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let out = run_timed({
        let mut command = Command::new("gh");
        command
            .args(args)
            .env("GH_PROMPT_DISABLED", "1")
            .current_dir(cwd);
        command
    })
    .map_err(|error| {
        gh_error(&ProcessOutput {
            stdout: String::new(),
            stderr: error,
            success: false,
        })
    })?;
    if out.success {
        return Ok(out.stdout.into_bytes());
    }
    Err(gh_error(&out))
}

pub fn gh_error(out: &ProcessOutput) -> String {
    let message = format!("{}\n{}", out.stdout, out.stderr);
    let lower = message.to_lowercase();
    if lower.contains("could not find executable") || lower.contains("no such file") {
        "GitHub CLI (gh) isn't installed; showing local status only.".into()
    } else if lower.contains("auth login")
        || lower.contains("not logged in")
        || lower.contains("token")
    {
        "GitHub CLI is not authenticated; run `gh auth login`; showing local status only.".into()
    } else {
        let cause = out.stderr.trim().lines().next().unwrap_or("unknown error");
        format!("GitHub is unavailable ({cause}); showing local status only.")
    }
}

fn git_output(cwd: &Path, args: &[&str]) -> Result<String, String> {
    git_timed(cwd, args)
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
        assert_eq!(
            parse_git_status("## No commits yet on feature\n").branch,
            "feature"
        );
        let gone = parse_git_status("## main...origin/main [gone]\n");
        assert_eq!(gone.branch, "main (upstream gone)");
        let detached = parse_git_status("## HEAD (no branch)\n");
        assert_eq!(detached.branch, "detached");
        assert_eq!(detached.ahead, None);
    }

    #[test]
    fn worktree_porcelain_parses_detached_and_branches() {
        let trees = parse_worktrees(
            "worktree /repo\nHEAD a\nbranch refs/heads/main\n\nworktree /tmp/wt\nHEAD b\ndetached\n\nworktree /bare.git\nbare\n",
        );
        assert_eq!(
            trees,
            vec![
                crate::git::Worktree {
                    path: "/repo".into(),
                    branch: Some("main".into()),
                    bare: false,
                },
                Worktree {
                    path: "/tmp/wt".into(),
                    branch: None,
                    bare: false,
                },
                Worktree {
                    path: "/bare.git".into(),
                    branch: None,
                    bare: true,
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
          {"number":5,"title":"Legacy failing","isDraft":false,"statusCheckRollup":[{"__typename":"StatusContext","state":"FAILURE"}]},
          {"number":6,"title":"Legacy pending","isDraft":false,"statusCheckRollup":[{"__typename":"StatusContext","state":"PENDING"}]},
          {"number":4,"title":"No checks","isDraft":false,"statusCheckRollup":[]}
        ]"#).unwrap();
        assert_eq!(
            prs.iter().map(PullRequest::ci).collect::<Vec<_>>(),
            [
                "passing",
                "pending",
                "failing",
                "failing",
                "pending",
                "no checks"
            ]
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
                    bare: false,
                }],
            },
            &[],
            &[],
        );
        assert!(report.note.as_deref().unwrap().contains("No GitHub remote"));
        assert!(report.text().contains("None running"));
    }
    #[test]
    fn github_errors_preserve_partial_results_and_causes() {
        let prs = serde_json::from_str(
            r#"[{"number":1,"title":"Kept","isDraft":false,"statusCheckRollup":[]}]"#,
        )
        .unwrap();
        let (rows, errors) =
            github_rows("o/r", Some(prs), None, vec!["GraphQL error".into()]).unwrap();
        assert!(rows.iter().any(|r| r.text.contains("Kept")));
        assert!(errors[0].contains("GraphQL error"));
        let (_rows, errors) =
            github_rows("o/r", None, None, vec!["timed out after 5 seconds".into()]).unwrap();
        assert!(errors[0].contains("timed out"));
    }

    #[test]
    fn github_lists_mark_overflow() {
        let prs = (1..=LIST_LIMIT + 1)
            .map(|n| PullRequest {
                number: n as u64,
                title: "x".into(),
                draft: false,
                checks: vec![],
            })
            .collect();
        let issues: IssuesAnswer = serde_json::from_str(
            r#"{"data":{"repository":{"issues":{"nodes":[],"pageInfo":{"hasNextPage":true}}}}}"#,
        )
        .unwrap();
        let (rows, _) = github_rows("o/r", Some(prs), Some(issues), vec![]).unwrap();
        assert!(
            rows.iter()
                .any(|r| r.kind == StatusKind::PullRequest && r.text == "+more")
        );
        assert!(
            rows.iter()
                .any(|r| r.kind == StatusKind::Issue && r.text.contains("first 500 only"))
        );
    }

    #[test]
    fn worktrees_show_agents_and_short_paths() {
        let git = Git {
            root: "/repo/main".into(),
            branch: "main".into(),
            ahead: None,
            behind: None,
            changes: 0,
            remote: None,
            worktrees: vec![Worktree {
                path: "/repo/wt".into(),
                branch: None,
                bare: false,
            }],
        };
        let agents = vec![WorktreeAgent {
            cwd: "/repo/wt".into(),
            label: "Fix status".into(),
            tasks: vec!["reviewer: review".into()],
        }];
        let with_agent = report(Path::new("/repo/main"), git.clone(), &[], &agents);
        let row = with_agent
            .rows
            .iter()
            .find(|r| r.kind == StatusKind::Worktree)
            .unwrap();
        assert_eq!(row.text, "wt · detached · Fix status");
        assert!(row.detail.contains("/repo/wt") && row.detail.contains("reviewer: review"));
        let without_agent = report(Path::new("/repo/main"), git, &[], &[]);
        assert_eq!(
            without_agent
                .rows
                .iter()
                .find(|r| r.kind == StatusKind::Worktree)
                .unwrap()
                .text,
            "wt · detached"
        );
    }

    #[test]
    fn canonical_paths_match_through_symlinks() {
        let base =
            std::env::temp_dir().join(format!("agentex-status-paths-{}", std::process::id()));
        let real = base.join("real");
        let link = base.join("link");
        std::fs::create_dir_all(&real).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(&real, &link).unwrap();
            assert!(paths_match(&real, &link));
        }
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn github_failures_do_not_invent_empty_lists_and_deduplicate_notes() {
        let (rows, errors) = github_rows(
            "o/r",
            None,
            None,
            vec!["not installed".into(), "not installed".into()],
        )
        .unwrap();
        assert!(rows.is_empty());
        assert_eq!(errors, vec!["not installed"]);

        let (rows, errors) = github_rows("o/r", Some(Vec::new()), None, vec![]).unwrap();
        assert!(
            rows.iter()
                .any(|r| r.kind == StatusKind::PullRequest && r.text == "None open")
        );
        assert!(errors.is_empty());

        let issues: IssuesAnswer = serde_json::from_str(
            r#"{"data":{"repository":{"issues":{"nodes":[{"number":7,"title":"Bug","labels":{"nodes":[{"name":"P1"}]}}],"pageInfo":{"hasNextPage":false}}}}}"#,
        )
        .unwrap();
        let (rows, _) = github_rows("o/r", None, Some(issues), vec![]).unwrap();
        assert!(!rows.iter().any(|r| r.kind == StatusKind::PullRequest));
        assert!(
            rows.iter()
                .any(|r| r.kind == StatusKind::Issue && r.text.contains("P1 #7"))
        );
    }

    #[test]
    fn missing_github_cli_has_actionable_error() {
        let error = gh_error(&ProcessOutput {
            stdout: String::new(),
            stderr: "No such file or directory".into(),
            success: false,
        });
        assert!(error.contains("isn't installed"));
    }
}
