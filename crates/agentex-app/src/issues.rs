//! The side pane's Issues tab: the project's GitHub issues, read through
//! the user's own `gh` (so agentex keeps no GitHub token), 20 per page.
//! Where the repository has GitHub's issue statuses (Backlog, Todo, In
//! progress…) the tab shows them and filters by them; it leaves changing
//! them to the agent's workflow.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Instant;

mod cache;
#[cfg(test)]
mod starts;
use cache::{Cache, RepoKey, Request};

use gpui_kit::component::{Side, WindowExt as _, dialog::Dialog, progress::ProgressCircle};
use serde::Deserialize;

use super::*;
use crate::icons::Lucide;
use crate::style::{IconSize, Palette};
use crate::worktree::{IssueKey, TaskSource};

/// Issues per page.
pub(crate) const PAGE: usize = 20;

pub(crate) const NO_GH: &str = "The GitHub CLI (gh) isn't installed. Install it with `brew install gh`, \
     then sign in with `gh auth login` in the Terminal tab.";

pub(crate) const NOT_GITHUB: &str = "This folder isn't a GitHub repository.";

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub(crate) enum IssueState {
    #[default]
    Open,
    Closed,
}

impl IssueState {
    fn qualifier(self) -> &'static str {
        match self {
            Self::Open => "is:open",
            Self::Closed => "is:closed",
        }
    }
}

/// One of the repository's issue statuses.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub(crate) struct Status {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) category: Category,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Default)]
pub(crate) struct Category {
    /// backlog, planned, started, completed, not_planned or duplicate.
    pub(crate) key: String,
    /// OPEN or CLOSED.
    #[serde(default)]
    pub(crate) state: String,
}

impl Status {
    fn is_open(&self) -> bool {
        self.category.state != "CLOSED"
    }
}

/// An issue's status, as the search returns it.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub(crate) struct StatusRef {
    pub(crate) id: String,
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) category: Category,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub(crate) struct Label {
    pub(crate) name: String,
    /// Hex without '#', as GitHub stores it.
    #[serde(default)]
    pub(crate) color: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Default)]
struct Labels {
    #[serde(default)]
    nodes: Vec<Label>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Issue {
    #[serde(default)]
    pub(crate) id: String,
    pub(crate) number: u64,
    pub(crate) title: String,
    #[serde(default)]
    labels: Labels,
    #[serde(default)]
    pub(crate) updated_at: String,
    #[serde(default)]
    pub(crate) url: String,
    /// OPEN or CLOSED.
    #[serde(default)]
    pub(crate) state: String,
    #[serde(default)]
    pub(crate) state_reason: Option<String>,
    #[serde(default)]
    pub(crate) status: Option<StatusRef>,
}

impl Issue {
    pub(crate) fn labels(&self) -> &[Label] {
        &self.labels.nodes
    }
}

#[derive(Deserialize)]
struct Author {
    #[serde(default)]
    login: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Comment {
    author: Option<Author>,
    #[serde(default)]
    body: String,
    #[serde(default)]
    created_at: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Detail {
    #[serde(default)]
    body: String,
    author: Option<Author>,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    comments: Vec<Comment>,
}

/// The issue shown in the dialog: its text for the composer and the
/// rendered view.
pub(crate) struct Opened {
    pub(crate) number: u64,
    pub(crate) issue: Issue,
    /// None while loading.
    pub(crate) body: Option<String>,
    pub(crate) comments: usize,
    pub(crate) view: Option<Entity<TextViewState>>,
}

/// One page of the search.
#[derive(Debug, PartialEq)]
pub(crate) struct Page {
    pub(crate) issues: Vec<Issue>,
    pub(crate) total: usize,
    /// Where the next page starts, when there is one.
    pub(crate) next: Option<String>,
}

#[cfg(test)]
pub(crate) type MockGh = Arc<dyn Fn(&Path, &[String]) -> Result<Vec<u8>, String> + Send + Sync>;

#[derive(Default)]
pub(crate) struct Issues {
    cache: Cache,
    #[cfg(test)]
    pub(crate) mock_gh: Option<MockGh>,
    pub(crate) opened: Option<Opened>,
    /// The model and effort picked next to "Work on it in a worktree" for
    /// the opened issue; `None`, the model last used.
    pub(crate) worktree_model: Option<ProviderConfig>,
}

impl Issues {
    pub(crate) fn meta(&self) -> Option<String> {
        let project = self.cache.current();
        let total = project.entry()?.page.as_ref()?.total;
        let state = match project.query.state {
            IssueState::Open => "open",
            IssueState::Closed => "closed",
        };
        Some(format!("{total} {state}"))
    }
}

struct Fetched {
    repo: String,
    statuses: Option<Vec<Status>>,
    page: Page,
}

/// Only successful writes we can recognize in the agent's tool results.
/// External changes are picked up by refresh or the next stale read.
pub(crate) fn changed_issues(item: &Item) -> bool {
    let Item::Tool {
        name,
        summary,
        output: Some((_, false)),
        ..
    } = item
    else {
        return false;
    };
    name == "bash"
        && summary.split([';', '&', '|', '\n']).any(|command| {
            let mut words = command.split_whitespace();
            if words.next() != Some("gh") {
                return false;
            }
            match (words.next(), words.next()) {
                (Some("issue"), Some(action)) => matches!(
                    action,
                    "create"
                        | "close"
                        | "reopen"
                        | "edit"
                        | "delete"
                        | "transfer"
                        | "comment"
                        | "lock"
                        | "unlock"
                        | "pin"
                        | "unpin"
                ),
                (Some("pr"), Some("merge")) => true,
                (Some("api"), Some("graphql")) => {
                    command.contains("mutation") && command.contains("Issue")
                }
                _ => false,
            }
        })
}

/// GitHub search terms for the tab's filters.
pub(crate) fn search_query(
    repo: &str,
    state: IssueState,
    status: Option<&str>,
    label: Option<&str>,
    search: &str,
) -> String {
    let mut q = format!("repo:{repo} is:issue {}", state.qualifier());
    if let Some(status) = status {
        q.push_str(&format!(" status:\"{status}\""));
    }
    if let Some(label) = label {
        q.push_str(&format!(" label:\"{label}\""));
    }
    q.push_str(" sort:created-desc");
    if !search.trim().is_empty() {
        q.push(' ');
        q.push_str(search.trim());
    }
    q
}

/// The GraphQL query for a page; `status` asks for the issue statuses,
/// which repositories without them don't know.
fn page_query(status: bool) -> String {
    let status = if status {
        "status { id name category { key state } }"
    } else {
        ""
    };
    format!(
        "query($q: String!, $first: Int!, $after: String) {{ \
           search(query: $q, type: ISSUE, first: $first, after: $after) {{ \
             issueCount pageInfo {{ endCursor hasNextPage }} \
             nodes {{ ... on Issue {{ id number title url updatedAt state stateReason {status} \
               labels(first: 10) {{ nodes {{ name color }} }} }} }} }} }}"
    )
}

pub(crate) fn parse_page(json: &[u8]) -> Result<Page, String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct PageInfo {
        end_cursor: Option<String>,
        has_next_page: bool,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Search {
        issue_count: usize,
        page_info: PageInfo,
        nodes: Vec<serde_json::Value>,
    }
    #[derive(Deserialize)]
    struct Data {
        search: Search,
    }
    #[derive(Deserialize)]
    struct Answer {
        data: Data,
    }
    let a: Answer = serde_json::from_slice(json).map_err(unreadable)?;
    let s = a.data.search;
    Ok(Page {
        // Pull requests come back as empty objects; skip them.
        issues: s
            .nodes
            .into_iter()
            .filter_map(|n| serde_json::from_value(n).ok())
            .collect(),
        total: s.issue_count,
        next: s.page_info.end_cursor.filter(|_| s.page_info.has_next_page),
    })
}

pub(crate) fn parse_statuses(json: &[u8]) -> Result<Vec<Status>, String> {
    let v: serde_json::Value = serde_json::from_slice(json).map_err(unreadable)?;
    let nodes = v
        .pointer("/data/repository/planningStatuses/nodes")
        .cloned()
        .unwrap_or_default();
    Ok(serde_json::from_value(nodes).unwrap_or_default())
}

fn unreadable(e: serde_json::Error) -> String {
    format!("Could not read gh's answer: {e}")
}

/// Reads the repository (once), its statuses (once) and a page.
fn fetch(
    req: &Request,
    mut gh: impl FnMut(&[String]) -> Result<Vec<u8>, String>,
) -> Result<Fetched, String> {
    let repo = match &req.repo {
        Some(repo) => repo.clone(),
        None => {
            let out = gh(&args(&[
                "repo",
                "view",
                "--json",
                "nameWithOwner",
                "-q",
                ".nameWithOwner",
            ]))?;
            String::from_utf8_lossy(&out).trim().to_string()
        }
    };
    let (owner, name) = repo.split_once('/').unwrap_or((&repo, ""));
    let statuses = if req.statuses {
        // Repositories (or GitHub servers) without statuses fail this.
        let result = gh(&args(&[
            "api",
            "graphql",
            "-f",
            "query=query($o: String!, $n: String!) { repository(owner: $o, name: $n) { \
                 planningStatuses(first: 50) { nodes { id name category { key state } } } } }",
            "-f",
            &format!("o={owner}"),
            "-f",
            &format!("n={name}"),
        ]))
        .and_then(|out| parse_statuses(&out));
        // A failed refresh must not turn a filtered query into an
        // unfiltered one for a repository known to support statuses.
        Some(if req.with_status {
            result?
        } else {
            result.unwrap_or_default()
        })
    } else {
        None
    };
    let with_status = match &statuses {
        Some(s) => !s.is_empty(),
        None => req.with_status,
    };
    let q = search_query(
        &repo,
        req.query.state,
        req.query.status.as_deref().filter(|_| with_status),
        req.query.label.as_deref(),
        &req.query.search,
    );
    let mut a = args(&["api", "graphql", "-F", &format!("first={PAGE}")]);
    a.extend(["-f".into(), format!("query={}", page_query(with_status))]);
    a.extend(["-f".into(), format!("q={q}")]);
    if let Some(after) = &req.query.after {
        a.extend(["-f".into(), format!("after={after}")]);
    }
    let page = parse_page(&gh(&a)?)?;
    Ok(Fetched {
        repo,
        statuses,
        page,
    })
}

pub(crate) fn args(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

/// How an issue's state draws.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Mark {
    Open,
    Backlog,
    Planned,
    /// How far along, 0–100.
    Started(f32),
    Done,
    NotPlanned,
}

/// The mark for a status, among the repository's `statuses` (the
/// started ones fill more the later they come).
pub(crate) fn status_mark(key: &str, id: &str, statuses: &[Status]) -> Mark {
    match key {
        "backlog" => Mark::Backlog,
        "planned" => Mark::Planned,
        "started" => {
            let started: Vec<_> = statuses
                .iter()
                .filter(|s| s.category.key == "started")
                .collect();
            let i = started.iter().position(|s| s.id == id).unwrap_or(0);
            Mark::Started(if started.len() > 1 {
                50. + 40. * i as f32 / (started.len() - 1) as f32
            } else {
                60.
            })
        }
        "completed" => Mark::Done,
        "not_planned" | "duplicate" => Mark::NotPlanned,
        _ => Mark::Open,
    }
}

pub(crate) fn issue_mark(issue: &Issue, statuses: &[Status]) -> Mark {
    if let Some(s) = &issue.status {
        return status_mark(&s.category.key, &s.id, statuses);
    }
    match (issue.state.as_str(), issue.state_reason.as_deref()) {
        ("CLOSED", Some("NOT_PLANNED" | "DUPLICATE")) => Mark::NotPlanned,
        ("CLOSED", _) => Mark::Done,
        _ => Mark::Open,
    }
}

/// The color a mark draws in: green while open, purple when done, gray
/// when closed otherwise.
fn mark_color(mark: Mark, cx: &App) -> Hsla {
    match mark {
        Mark::Done => style::palette(cx).merged,
        Mark::NotPlanned => style::palette(cx).muted,
        _ => cx.theme().success,
    }
}

fn render_mark(mark: Mark, cx: &App) -> AnyElement {
    let p = style::palette(cx);
    let green = mark_color(Mark::Open, cx);
    let icon = |name: Lucide, color: Hsla| Icon::new(name).medium().text_color(color);
    match mark {
        Mark::Open | Mark::Backlog => icon(
            if mark == Mark::Open {
                Lucide::CircleDot
            } else {
                Lucide::CircleDashed
            },
            green,
        )
        .into_any_element(),
        Mark::Planned => icon(Lucide::Circle, green).into_any_element(),
        Mark::Started(v) => div()
            .size(px(14.))
            .flex()
            .items_center()
            .justify_center()
            .child(
                ProgressCircle::new(SharedString::from(format!("mark-{v}")))
                    .value(v)
                    .size(px(13.))
                    .color(green),
            )
            .into_any_element(),
        Mark::Done => icon(Lucide::CircleCheck, p.merged).into_any_element(),
        Mark::NotPlanned => icon(Lucide::CircleSlash, p.muted).into_any_element(),
    }
}

/// How long one `gh` may take before it is killed.
const GH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// Output kept from one `gh`: an issue with a long thread is big JSON.
const GH_OUTPUT_CAP: usize = 16 * 1024 * 1024;

/// Runs `gh` in `cwd`, killed after [`GH_TIMEOUT`]; the error is what to
/// show the user.
pub(crate) fn gh(cwd: &Path, args: &[String]) -> Result<Vec<u8>, String> {
    gh_with(Path::new("gh"), cwd, args, GH_TIMEOUT)
}

/// [`gh`] with its program and deadline, for tests.
fn gh_with(
    program: &Path,
    cwd: &Path,
    args: &[String],
    timeout: std::time::Duration,
) -> Result<Vec<u8>, String> {
    let mut command = std::process::Command::new(program);
    command
        .args(args)
        .current_dir(cwd)
        .env("GH_PROMPT_DISABLED", "1")
        .env("NO_COLOR", "1");
    match agentex_core::git::run_timed_capped(command, timeout, GH_OUTPUT_CAP) {
        Err(e) if e.contains("os error 2") && cwd.is_dir() => Err(NO_GH.into()),
        Err(e) => Err(format!("Could not run gh: {e}")),
        Ok(o) if !o.success => Err(gh_error(&o.stderr)),
        Ok(o) => Ok(o.stdout.into_bytes()),
    }
}

/// What to show for a failed `gh`: its message, or a hint for the usual causes.
pub(crate) fn gh_error(stderr: &str) -> String {
    let text = stderr.trim();
    let lower = text.to_lowercase();
    if lower.contains("gh auth login") || lower.contains("not logged") {
        "gh isn't signed in. Run `gh auth login` in the Terminal tab, then refresh.".into()
    } else if lower.contains("no git remote") || lower.contains("not a git repository") {
        NOT_GITHUB.into()
    } else if text.is_empty() {
        "gh failed without saying why.".into()
    } else {
        text.lines()
            .filter(|l| !l.trim().is_empty())
            .take(3)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// The issue's body and comments as one markdown text, and how many
/// comments it has.
fn detail_markdown(json: &[u8]) -> Result<(String, String, usize), String> {
    let d: Detail =
        serde_json::from_slice(json).map_err(|e| format!("Could not read gh's answer: {e}"))?;
    let who = |a: &Option<Author>| {
        a.as_ref()
            .map(|a| a.login.clone())
            .filter(|l| !l.is_empty())
            .unwrap_or_else(|| "ghost".into())
    };
    let body = d.body.trim().to_string();
    let mut md = format!("**{}** · {}\n\n", who(&d.author), day(&d.created_at));
    md.push_str(if body.is_empty() {
        "*No description.*"
    } else {
        &body
    });
    for c in &d.comments {
        md.push_str(&format!(
            "\n\n---\n\n**{}** · {}\n\n{}",
            who(&c.author),
            day(&c.created_at),
            c.body.trim()
        ));
    }
    Ok((md, body, d.comments.len()))
}

/// "Dec 7, 2026" from an RFC 3339 time.
fn day(at: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(at)
        .map(|t| t.format("%b %-d, %Y").to_string())
        .unwrap_or_default()
}

/// "5m", "3h", "2d", or the day when older than a month.
pub(crate) fn age(at: &str, now: chrono::DateTime<chrono::Utc>) -> String {
    let Ok(t) = chrono::DateTime::parse_from_rfc3339(at) else {
        return String::new();
    };
    let secs = (now - t.with_timezone(&chrono::Utc)).num_seconds().max(0);
    match secs {
        s if s < 3600 => format!("{}m", (s / 60).max(1)),
        s if s < 86_400 => format!("{}h", s / 3600),
        s if s < 30 * 86_400 => format!("{}d", s / 86_400),
        _ => day(at),
    }
}

/// A label's GitHub color.
pub(crate) fn label_color(hex: &str) -> Option<Hsla> {
    let hex = hex.trim_start_matches('#');
    (hex.len() == 6)
        .then(|| u32::from_str_radix(hex, 16).ok())
        .flatten()
        .map(|c| rgb(c).into())
}

/// What "Work on this" puts in the composer, and the first prompt of an
/// issue's worktree.
pub(crate) fn work_prompt(number: u64, title: &str, body: Option<&str>, comments: usize) -> String {
    let mut text = format!("Work on GitHub issue #{number}: {title}");
    match body.filter(|b| !b.is_empty()) {
        Some(body) => text.push_str(&format!("\n\n{body}")),
        None => text.push_str(&format!("\n\nRead it with `gh issue view {number}`.")),
    }
    if comments > 0 {
        text.push_str(&format!(
            "\n\nIt has {comments} comment{}: `gh issue view {number} --comments`.",
            if comments == 1 { "" } else { "s" },
        ));
    }
    text
}

/// The branch an issue's worktree gets: its title's slug, then its number
/// (`fix-the-login-bug-287`). Git may append a collision counter.
pub(crate) fn issue_branch(number: u64, title: &str) -> String {
    let name = if title.split_whitespace().next().is_some() {
        agentex_core::worktree::slug(title)
    } else {
        "issue".into()
    };
    format!("{name}-{number}")
}

/// Older worktrees have no marker. Accept the Issues pane's exact heading
/// or a branch suffix, never a free-form #reference. A second numeric
/// suffix could be a collision counter, so do not guess in that case.
fn legacy_issue(title: &str, branch: &str) -> Option<u64> {
    if let Some((number, _)) = title
        .strip_prefix("Work on GitHub issue #")
        .and_then(|s| s.split_once(": "))
    {
        return number.parse().ok();
    }
    let (name, number) = branch.rsplit_once('-')?;
    if name.rsplit('-').next()?.parse::<u64>().is_ok()
        || number.len() > 6
        || !number.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    number.parse().ok()
}

impl TaskSource {
    fn issue_number(&self, project: &Path, title: &str, branch: &str) -> Option<u64> {
        match self {
            Self::Issue(key) => (key.project == project).then_some(key.number),
            Self::Prompt => None,
            Self::Legacy => legacy_issue(title, branch),
        }
    }
}

/// Explicit ownership outranks an older worktree, regardless of recency.
/// A marked worktree never falls back to its title or branch.
fn worktree_for<'a, T>(
    rows: impl IntoIterator<Item = (T, &'a str, &'a str, &'a TaskSource)>,
    project: &Path,
    number: u64,
) -> Option<T> {
    let mut legacy = None;
    for (row, title, branch, source) in rows {
        if source.issue_number(project, title, branch) != Some(number) {
            continue;
        }
        if matches!(source, TaskSource::Issue(_)) {
            return Some(row);
        }
        legacy.get_or_insert(row);
    }
    legacy
}

/// The icon and label of "Work on this" when it works on the issue in a
/// worktree: opening the issue's `existing` one, or making one.
pub(crate) fn work_button(existing: bool) -> (Lucide, &'static str) {
    if existing {
        (Lucide::FolderGit, "Open its worktree")
    } else {
        (Lucide::GitBranch, "Work on it in a worktree")
    }
}

/// Whether a chat is the project's local chat, which doesn't change files,
/// as its agent decides it (`Agent::local_read_only`): it runs on the
/// project's `main_checkout` (not a linked worktree, not outside git), and
/// the user doesn't allow edits there (`local_edits`).
pub(crate) fn local_read_only(main_checkout: bool, local_edits: bool) -> bool {
    main_checkout && !local_edits
}

/// What "Work on this" does with an issue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorkOn {
    /// Puts the issue in the composer, for the open chat's agent.
    Composer,
    /// Opens the project's worktree for the issue.
    OpenWorktree,
    /// Makes a worktree for the issue, with the issue as its first prompt.
    MakeWorktree,
}

/// What "Work on this" does: in the local chat, which can't do the work,
/// open the issue's `existing` worktree, else make one; elsewhere, fill the
/// composer.
pub(crate) fn work_on(local_read_only: bool, existing: bool) -> WorkOn {
    match (local_read_only, existing) {
        (false, _) => WorkOn::Composer,
        (true, true) => WorkOn::OpenWorktree,
        (true, false) => WorkOn::MakeWorktree,
    }
}

impl AgentexApp {
    /// The project the open chat belongs to: its main checkout, and that
    /// checkout's identity.
    pub(crate) fn chat_project(&self) -> (PathBuf, PathBuf) {
        self.chat_project_for(&self.conv().cwd)
    }

    /// The project `cwd` belongs to: its main checkout, and that checkout's
    /// identity.
    pub(crate) fn chat_project_for(&self, cwd: &Path) -> (PathBuf, PathBuf) {
        match self.workspace.worktrees().info(cwd) {
            Some(f) => (f.project_cwd.clone(), f.project_key.clone()),
            None => (cwd.to_path_buf(), crate::worktree::path_key(cwd)),
        }
    }

    /// The same issue shown in the sidebar and project activity.
    pub(crate) fn task_issue(&self, meta: &SessionMeta) -> Option<u64> {
        let folder = self.workspace.worktrees().info(&meta.cwd)?;
        let linked = folder.linked.as_ref()?;
        linked
            .source
            .issue_number(&folder.project_key, &meta.title, &linked.branch)
    }

    /// The agent of the project's worktree for issue `number`, if it has
    /// one still on disk.
    pub(crate) fn issue_worktree(&self, project_key: &Path, number: u64) -> Option<String> {
        self.issue_worktree_at(project_key, number)
            .map(|(id, ..)| id)
    }

    /// [`Self::issue_worktree`]'s agent, with its folder and branch.
    pub(crate) fn issue_worktree_at(
        &self,
        project_key: &Path,
        number: u64,
    ) -> Option<(String, PathBuf, String)> {
        self.with_all_sections(false, |s| {
            let rows = s
                .worktrees
                .iter()
                .filter(|g| g.key == project_key)
                .flat_map(|g| &g.rows)
                .filter(|r| !r.placeholder)
                .filter_map(|r| {
                    let linked = self
                        .workspace
                        .worktrees()
                        .info(&r.meta.cwd)?
                        .linked
                        .as_ref()?;
                    linked.exists.then_some((
                        (r.meta, &linked.branch),
                        r.meta.title.as_str(),
                        linked.branch.as_str(),
                        &linked.source,
                    ))
                });
            let (meta, branch) = worktree_for(rows, project_key, number)?;
            Some((meta.id.clone(), meta.cwd.clone(), branch.clone()))
        })
    }

    /// Opens the chat of the project's worktree for issue `number`, if it
    /// has one; whether it did.
    pub(crate) fn open_issue_worktree(&mut self, number: u64, cx: &mut Context<Self>) -> bool {
        let (_, key) = self.chat_project();
        match self.issue_worktree(&key, number) {
            Some(id) => {
                self.open_from_list(&id, cx);
                true
            }
            None => false,
        }
    }

    /// Makes a task worktree in `project` on issue `number`'s branch (named
    /// after its `title`) and starts its agent on `provider` with `prompt`;
    /// opens the issue's worktree instead when one was made meanwhile.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn make_issue_worktree(
        &mut self,
        project: PathBuf,
        number: u64,
        title: &str,
        prompt: String,
        provider: ProviderConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = IssueKey {
            project: self.workspace.project_key(&project),
            number,
        };
        if self.open_issue_worktree(number, cx) || self.join_issue_start(&key, cx) {
            return;
        }
        self.new_worktree_task(Some(project), window, cx);
        // What was being written there waits: this prompt is another's.
        self.stash_draft(cx);
        // The fresh chat runs on it, and so does its worktree's.
        self.conv_mut().provider = provider.clone();
        self.conv().session.send(Command::SetProvider(provider));
        if let Some(draft) = self.worktree_draft_mut() {
            draft.issue = Some(task_worktree::IssueDraft::new(number, title, &prompt));
        }
        // In the composer, as when sent from it: a failure leaves it there.
        let text = prompt.clone();
        self.set_composer(text, window, cx);
        self.create_task_worktree(prompt, window, cx);
    }

    /// What "Work on this" does with issue `number` in the open chat.
    fn work_on_for(&self, number: u64) -> WorkOn {
        let local = self.local_read_only();
        let existing = local && {
            let (_, key) = self.chat_project();
            self.issue_worktree(&key, number).is_some()
        };
        work_on(local, existing)
    }

    pub(crate) fn invalidate_issues(&mut self, cwd: &Path, cx: &mut Context<Self>) {
        if self.side.issues.cache.invalidate(&RepoKey::new(cwd)) {
            self.load_issues(false, cx);
        }
    }

    fn issues_visible(&self) -> bool {
        self.side.open && self.side.tab == side::SideTab::Issues && self.settings.is_none()
    }

    /// On a tab or chat switch reuse even an in-flight read. Only the
    /// refresh button bypasses the age check and re-reads statuses.
    pub(crate) fn load_issues(&mut self, refresh: bool, cx: &mut Context<Self>) {
        if !self.issues_visible() {
            return;
        }
        let dir = self.conv().cwd.clone();
        let is = &mut self.side.issues;
        if is.cache.select(RepoKey::new(&dir)) {
            is.opened = None;
            is.worktree_model = None;
            cx.notify();
        }
        let Some(req) = is.cache.start(refresh, Instant::now()) else {
            return;
        };
        #[cfg(test)]
        let gh = is
            .mock_gh
            .clone()
            .expect("Issues tests must supply a fake gh");
        let task = cx.background_executor().spawn(async move {
            let result = fetch(&req, |args| gh(&dir, args));
            (req, result)
        });
        cx.spawn(async move |this, cx| {
            let (req, result) = task.await;
            let _ = this.update(cx, |this, cx| {
                let is = &mut this.side.issues;
                if !is.cache.finish(req, result, Instant::now()) {
                    return;
                }
                if let Some(o) = &mut is.opened
                    && let Some(page) = is.cache.current().entry().and_then(|e| e.page.as_ref())
                    && let Some(i) = page.issues.iter().find(|i| i.number == o.number)
                {
                    o.issue = i.clone();
                }
                if this.issues_visible() {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn refilter_issues(&mut self, cx: &mut Context<Self>) {
        self.side.issues.opened = None;
        self.side.issues.cache.current_mut().first();
        self.load_issues(false, cx);
        cx.notify();
    }

    fn go_to_issue_page(&mut self, next: bool, cx: &mut Context<Self>) {
        self.side.issues.opened = None;
        self.side.issues.cache.current_mut().turn(next);
        self.load_issues(false, cx);
        cx.notify();
    }

    /// The model and effort a worktree made from the opened issue starts
    /// on: the ones picked in its dialog, else the model last used.
    fn issue_worktree_model(&self) -> ProviderConfig {
        self.side.issues.worktree_model.clone().unwrap_or_else(|| {
            self.worktree_provider(None, None)
                .unwrap_or_else(|_| self.conv().provider.clone())
        })
    }

    /// Picks the model (`provider/model`) or effort a worktree made from
    /// the opened issue starts on, as the composer's picker does for its
    /// chat, but for that chat alone: nothing is saved. Another model keeps
    /// the effort, as there.
    fn pick_issue_worktree_model(
        &mut self,
        model: Option<&str>,
        effort: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let current = self.issue_worktree_model();
        let config = Config::load().unwrap_or_else(|_| self.config.clone());
        if let Ok(mut p) = agentex_core::start_worktree::choose(&config, &current, model, effort) {
            if effort.is_none() {
                p = p.with_effort_of(&current);
            }
            self.side.issues.worktree_model = Some(p);
            cx.notify();
        }
    }

    /// Shows `issue` in a dialog, reading its body and comments.
    fn open_issue(&mut self, issue: Issue, window: &mut Window, cx: &mut Context<Self>) {
        let number = issue.number;
        // Each issue starts from the model last used.
        self.side.issues.worktree_model = None;
        self.side.issues.opened = Some(Opened {
            number,
            issue,
            body: None,
            comments: 0,
            view: None,
        });
        let args: Vec<String> = [
            "issue",
            "view",
            &number.to_string(),
            "--json",
            "body,author,createdAt,comments",
        ]
        .map(String::from)
        .to_vec();
        let dir = self.conv().cwd.clone();
        let key = self.side.issues.cache.active.clone();
        #[cfg(test)]
        let gh = self
            .side
            .issues
            .mock_gh
            .clone()
            .expect("Issues tests must supply a fake gh");
        let task = cx
            .background_executor()
            .spawn(async move { gh(&dir, &args).and_then(|out| detail_markdown(&out)) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.side.issues.cache.active != key {
                    return;
                }
                let Some(o) = this
                    .side
                    .issues
                    .opened
                    .as_mut()
                    .filter(|o| o.number == number)
                else {
                    return;
                };
                let md = match result {
                    Ok((md, body, comments)) => {
                        o.body = Some(body);
                        o.comments = comments;
                        md
                    }
                    Err(e) => {
                        o.body = Some(String::new());
                        e
                    }
                };
                o.view = Some(cx.new(|cx| TextViewState::markdown(&md, cx)));
                cx.notify();
            });
        })
        .detach();
        let this = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, window, cx| {
            this.update(cx, |this, cx| this.issue_dialog(dialog, window, cx))
                .unwrap_or_else(|_| Dialog::new(cx))
        });
        cx.notify();
    }

    /// Puts the issue in the composer, ready to send; in the local chat,
    /// works on it in a worktree instead ([`work_on`]).
    fn work_on_issue(&mut self, issue: &Issue, window: &mut Window, cx: &mut Context<Self>) {
        // The open chat's worktree is being made: its prompt is set.
        if self.creating_worktree()
            || self.side.issues.cache.active.as_ref() != Some(&RepoKey::new(&self.conv().cwd))
        {
            return;
        }
        let opened = self
            .side
            .issues
            .opened
            .as_ref()
            .filter(|o| o.number == issue.number);
        let text = work_prompt(
            issue.number,
            &issue.title,
            opened.and_then(|o| o.body.as_deref()),
            opened.map_or(0, |o| o.comments),
        );
        window.close_dialog(cx);
        if self.side.expanded {
            self.side.expanded = false;
        }
        match self.work_on_for(issue.number) {
            WorkOn::Composer => {
                // A fresh chat set to make a worktree: its branch is the
                // issue's if this prompt is sent, so "Work on this" finds it.
                if let Some(draft) = self.worktree_draft_mut() {
                    draft.issue = Some(task_worktree::IssueDraft::new(
                        issue.number,
                        &issue.title,
                        &text,
                    ));
                }
                self.input.update(cx, |s, cx| {
                    s.set_value(text, window, cx);
                    s.focus(window, cx);
                })
            }
            WorkOn::OpenWorktree => {
                self.open_issue_worktree(issue.number, cx);
            }
            WorkOn::MakeWorktree => {
                let (project, _) = self.chat_project();
                let provider = self.issue_worktree_model();
                self.make_issue_worktree(
                    project,
                    issue.number,
                    &issue.title,
                    text,
                    provider,
                    window,
                    cx,
                );
            }
        }
        cx.notify();
    }

    fn issue_search_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some((input, _)) = &self.side.issues.cache.current().search_input {
            return input.clone();
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Search issues"));
        let sub = cx.subscribe_in(&input, window, |this, input, ev: &InputEvent, _, cx| {
            let project = this.side.issues.cache.current_mut();
            if project
                .search_input
                .as_ref()
                .is_none_or(|(active, _)| active != input)
            {
                return;
            }
            let value = input.read(cx).value().trim().to_string();
            let apply = match ev {
                InputEvent::PressEnter { .. } => true,
                // Cleared: show everything again.
                InputEvent::Change => value.is_empty() && !project.query.search.is_empty(),
                _ => false,
            };
            if apply && value != project.query.search {
                project.query.search = value;
                this.refilter_issues(cx);
            }
        });
        self.side.issues.cache.current_mut().search_input = Some((input.clone(), sub));
        input
    }

    /// The filter for statuses of the open (or closed) issues.
    fn render_status_filter(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let is = self.side.issues.cache.current();
        let state = is.query.state;
        let statuses: Vec<Status> = is
            .statuses()
            .iter()
            .filter(|s| s.is_open() == (state == IssueState::Open))
            .cloned()
            .collect();
        if statuses.is_empty() {
            return None;
        }
        let current = is.query.status.clone();
        let all = statuses.clone();
        let label = current.clone().unwrap_or_else(|| "All statuses".into());
        let this = cx.entity().downgrade();
        Some(
            Button::new("issue-status-filter")
                .ghost()
                .small()
                .label(label)
                .dropdown_caret(true)
                .dropdown_menu(move |menu, _, _| {
                    let mut menu = menu.check_side(Side::Right).min_w(px(200.));
                    let pick = |name: Option<String>| {
                        let this = this.clone();
                        move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                            let _ = this.update(cx, |this, cx| {
                                let query = &mut this.side.issues.cache.current_mut().query;
                                if query.status != name {
                                    query.status = name.clone();
                                    this.refilter_issues(cx);
                                }
                            });
                        }
                    };
                    menu = menu.item(
                        PopupMenuItem::new("All statuses")
                            .checked(current.is_none())
                            .on_click(pick(None)),
                    );
                    for s in &statuses {
                        let mark = status_mark(&s.category.key, &s.id, &all);
                        let name = s.name.clone();
                        menu = menu.item(
                            PopupMenuItem::element(move |_, cx| status_item(mark, &name, cx))
                                .checked(current.as_deref() == Some(s.name.as_str()))
                                .on_click(pick(Some(s.name.clone()))),
                        );
                    }
                    menu
                }),
        )
    }

    pub(crate) fn render_issues(
        &mut self,
        p: &Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let search = self.issue_search_input(window, cx);
        let status_filter = self.render_status_filter(cx);
        let is = self.side.issues.cache.current();
        let now = chrono::Utc::now();
        let state = is.query.state;
        let statuses = is.statuses().to_vec();
        let entry = is.entry();
        let data = entry.and_then(|e| e.page.as_ref());
        let error = entry.and_then(|e| e.error.as_ref());
        let loading = data.is_none() && error.is_none();
        let page = is.page();
        let has_next = data.is_some_and(|p| p.next.is_some());
        let first = page * PAGE + 1;
        let list = data.map_or(&[][..], |p| p.issues.as_slice());
        let shown = list.len();

        let state_button = |s: IssueState, label: &'static str, cx: &mut Context<Self>| {
            Button::new(("issue-state", s as usize))
                .ghost()
                .small()
                .label(label)
                .when(s == state, |b| b.bg(p.selected))
                .on_click(cx.listener(move |this, _, _, cx| {
                    let is = this.side.issues.cache.current_mut();
                    if is.query.state != s {
                        is.query.state = s;
                        is.query.status = None;
                        this.refilter_issues(cx);
                    }
                }))
        };

        let header = v_flex()
            .gap_2()
            .child(
                h_flex()
                    .gap_1()
                    .child(state_button(IssueState::Open, "Open", cx))
                    .child(state_button(IssueState::Closed, "Closed", cx))
                    .children(status_filter)
                    .child(div().flex_1())
                    .when(loading, |row| {
                        row.child(div().px_1().text_xs().text_color(p.faint).child("Loading…"))
                    })
                    .child(
                        sidebar::icon_button("issues-refresh", IconName::RefreshCw, "Refresh")
                            .on_click(cx.listener(|this, _, _, cx| this.load_issues(true, cx))),
                    ),
            )
            .child(
                Input::new(&search)
                    .h(px(36.))
                    .cleanable(true)
                    .prefix(Icon::new(IconName::Search).small().text_color(p.faint)),
            )
            .when_some(is.query.label.clone(), |col, label| {
                col.child(
                    h_flex()
                        .gap_1()
                        .text_xs()
                        .text_color(p.muted)
                        .child("Label")
                        .child(
                            Button::new("issue-label-clear")
                                .ghost()
                                .xsmall()
                                .child(crate::composer::chip_body(
                                    IconName::Close,
                                    Some(label.into()),
                                ))
                                .tooltip("Show every label")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.side.issues.cache.current_mut().query.label = None;
                                    this.refilter_issues(cx);
                                })),
                        ),
                )
            });

        let rows: Vec<AnyElement> = list
            .iter()
            .enumerate()
            .map(|(i, issue)| {
                let open = issue.clone();
                let chips = issue.labels().iter().enumerate().map(|(j, l)| {
                    let name = l.name.clone();
                    h_flex()
                        .id(SharedString::from(format!("issue-label-{i}-{j}")))
                        .gap_1()
                        .px_1p5()
                        .rounded_full()
                        .shadow(p.hairline_ring())
                        .cursor_pointer()
                        .hover(|c| c.bg(p.hover))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            let query = &mut this.side.issues.cache.current_mut().query;
                            if query.label.as_deref() != Some(&name) {
                                query.label = Some(name.clone());
                                this.refilter_issues(cx);
                            }
                        }))
                        .child(
                            div()
                                .size(px(7.))
                                .rounded_full()
                                .bg(label_color(&l.color).unwrap_or(p.faint)),
                        )
                        .child(l.name.clone())
                });
                let meta = MetaView(issue.clone(), issue_mark(issue, &statuses), now);
                let head = h_flex()
                    .id(("issue", i))
                    .items_start()
                    .gap_2()
                    .px_2()
                    .py_1p5()
                    .rounded(px(8.))
                    .cursor_pointer()
                    .hover(|r| r.bg(p.hover))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_issue(open.clone(), window, cx)
                    }))
                    .child(
                        div()
                            .pt(px(3.))
                            .child(MarkView(issue_mark(issue, &statuses))),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(div().child(issue.title.clone()))
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .gap_1()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child(meta)
                                    .children(chips),
                            ),
                    );
                head.into_any_element()
            })
            .collect();

        let empty_note = if let Some(e) = error {
            let message = match entry.and_then(|e| e.fetched) {
                Some(at) => format!(
                    "Showing cached issues ({}m old). {e}",
                    at.elapsed().as_secs() / 60
                ),
                None => e.clone(),
            };
            Some(
                h_flex()
                    .items_start()
                    .gap_2()
                    .p_2()
                    .text_xs()
                    .text_color(p.muted)
                    .child(
                        Icon::new(IconName::CircleAlert)
                            .small()
                            .text_color(p.danger),
                    )
                    .child(div().flex_1().child(message)),
            )
        } else if list.is_empty() && !loading {
            Some(h_flex().p_2().text_xs().text_color(p.muted).child(
                if is.query.search.is_empty()
                    && is.query.label.is_none()
                    && is.query.status.is_none()
                {
                    match state {
                        IssueState::Open => "No open issues",
                        IssueState::Closed => "No closed issues",
                    }
                } else {
                    "No issues match"
                },
            ))
        } else {
            None
        };

        let pager = (shown > 0 || page > 0).then(|| {
            h_flex()
                .pt_2()
                .gap_1()
                .text_xs()
                .text_color(p.faint)
                .when_some(data.filter(|_| shown > 0), |row, data| {
                    row.child(format!("{first}–{} of {}", first + shown - 1, data.total))
                })
                .child(div().flex_1())
                .when(page > 0 || has_next, |row| {
                    row.child(
                        Button::new("issues-prev")
                            .ghost()
                            .small()
                            .icon(IconName::ChevronLeft)
                            .label("Previous")
                            .disabled(page == 0 || loading)
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.go_to_issue_page(false, cx)),
                            ),
                    )
                    .child(
                        Button::new("issues-next")
                            .ghost()
                            .small()
                            .label("Next")
                            .child(Icon::new(IconName::ChevronRight).small())
                            .disabled(!has_next || loading)
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.go_to_issue_page(true, cx)),
                            ),
                    )
                })
        });

        div().id("issues").size_full().overflow_y_scroll().child(
            v_flex()
                .p_3()
                .gap_0p5()
                .text_sm()
                .child(div().pb_2().child(header))
                .children(empty_note)
                .children(rows)
                .children(pager),
        )
    }
}

impl AgentexApp {
    /// The open issue's dialog: title and labels, the body and comments,
    /// and its status and actions at the bottom.
    fn issue_dialog(&mut self, dialog: Dialog, _: &mut Window, cx: &mut Context<Self>) -> Dialog {
        let Some(o) = &self.side.issues.opened else {
            return dialog;
        };
        let p = style::palette(cx);
        let issue = o.issue.clone();
        let statuses = self.side.issues.cache.current().statuses().to_vec();
        let body = match &o.view {
            Some(view) => TextView::new(view).selectable(true).into_any_element(),
            None => div()
                .py_4()
                .text_sm()
                .text_color(p.faint)
                .child("Loading…")
                .into_any_element(),
        };
        let chips = issue.labels().iter().map(|l| {
            h_flex()
                .gap_1()
                .px_1p5()
                .rounded_full()
                .shadow(p.hairline_ring())
                .child(
                    div()
                        .size(px(7.))
                        .rounded_full()
                        .bg(label_color(&l.color).unwrap_or(p.faint)),
                )
                .child(l.name.clone())
        });
        let title = v_flex()
            .gap_1p5()
            .pb_3()
            .border_b_1()
            .border_color(p.hairline)
            .child(
                h_flex()
                    .items_start()
                    .gap_2()
                    .child(
                        div()
                            .pt(px(5.))
                            .child(MarkView(issue_mark(&issue, &statuses))),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_lg()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(issue.title.clone()),
                    )
                    // The dialog's own close button would take the focus
                    // (and its ring) when it opens; this one doesn't.
                    .child(
                        sidebar::icon_button("issue-close", IconName::Close, "Close (Esc)")
                            .tab_stop(false)
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    ),
            )
            .child(
                h_flex()
                    .pl(px(22.))
                    .flex_wrap()
                    .gap_1()
                    .text_xs()
                    .font_weight(FontWeight::NORMAL)
                    .text_color(p.muted)
                    .child(MetaView(
                        issue.clone(),
                        issue_mark(&issue, &statuses),
                        chrono::Utc::now(),
                    ))
                    .children(chips),
            );
        let url = issue.url.clone();
        let work = issue.clone();
        let action = self.work_on_for(issue.number);
        let (work_icon, work_label) = match action {
            WorkOn::Composer => (Lucide::Sparkles, "Work on this"),
            action => work_button(action == WorkOn::OpenWorktree),
        };
        let creating = self.creating_worktree();
        // The status only shows: the agent moves it as it works.
        let mark = issue_mark(&issue, &statuses);
        let color = mark_color(mark, cx);
        let status = issue.status.as_ref().map(|s| {
            h_flex()
                .h(px(36.))
                .px_3()
                .gap_2()
                .rounded(px(8.))
                .border_1()
                .border_color(color.opacity(0.35))
                .bg(color.opacity(0.08))
                .text_sm()
                .text_color(color)
                .child(MarkView(mark))
                .child(s.name.clone())
        });
        // Making a worktree: the model and effort it starts on, as the
        // composer picks them.
        let model = (action == WorkOn::MakeWorktree).then(|| {
            let current = self.issue_worktree_model();
            let label = composer::model_label(&current);
            let config = Config::load().unwrap_or_else(|_| self.config.clone());
            let choices = composer::model_choices(&config, &current);
            let efforts = current.efforts();
            let current_effort = current.effort.clone();
            let this = cx.entity().downgrade();
            let on_model: composer::PickModel = {
                let this = this.clone();
                Rc::new(move |target, cx| {
                    let _ = this.update(cx, |this, cx| {
                        this.pick_issue_worktree_model(Some(&target), None, cx)
                    });
                })
            };
            let on_effort: composer::PickEffort = Rc::new(move |level, cx| {
                let _ = this.update(cx, |this, cx| {
                    this.pick_issue_worktree_model(None, Some(level), cx)
                });
            });
            Button::new("issue-model")
                .ghost()
                .tab_stop(false)
                .h(px(36.))
                .px_3()
                .icon(Lucide::Brain)
                .label(label.clone())
                .dropdown_caret(true)
                .disabled(creating)
                .tooltip(format!(
                    "{label} — The worktree chat's model and reasoning effort"
                ))
                .dropdown_menu_with_anchor(Anchor::BottomRight, move |menu, _, cx| {
                    composer::model_menu(
                        menu,
                        &choices,
                        efforts,
                        current_effort.as_deref(),
                        &on_model,
                        &on_effort,
                        cx,
                    )
                })
        });
        let footer = h_flex()
            .w_full()
            .gap_2()
            .children(status)
            .child(div().flex_1())
            .child(
                Button::new("issue-web")
                    .ghost()
                    .tab_stop(false)
                    .h(px(36.))
                    .px_3()
                    .icon(IconName::ExternalLink)
                    .label("Open on GitHub")
                    .on_click(move |_, _, cx| cx.open_url(&url)),
            )
            .children(model)
            .child(
                Button::new("issue-work")
                    .primary()
                    .tab_stop(false)
                    .h(px(36.))
                    .px_4()
                    .icon(work_icon)
                    .label(work_label)
                    .loading(creating)
                    .disabled(creating)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.work_on_issue(&work, window, cx)
                    })),
            );
        dialog
            .width(px(760.))
            .close_button(false)
            .title(title)
            .child(div().text_sm().child(body))
            .footer(footer)
    }
}

/// "#142 · In review · 3m", the status in its mark's color.
#[derive(IntoElement)]
struct MetaView(Issue, Mark, chrono::DateTime<chrono::Utc>);

impl RenderOnce for MetaView {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let MetaView(issue, mark, now) = self;
        h_flex()
            .gap_1()
            .child(format!("#{}", issue.number))
            .when_some(issue.status, |row, s| {
                row.child("·")
                    .child(div().text_color(mark_color(mark, cx)).child(s.name))
            })
            .child("·")
            .child(age(&issue.updated_at, now))
    }
}

/// A status in a menu: its mark and name.
fn status_item(mark: Mark, name: &str, cx: &App) -> AnyElement {
    h_flex()
        .gap_2()
        .child(render_mark(mark, cx))
        .child(name.to_string())
        .into_any_element()
}

/// A [`Mark`] as an element, for places without a `cx` at hand.
#[derive(IntoElement)]
struct MarkView(Mark);

impl RenderOnce for MarkView {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        render_mark(self.0, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Category, Issue, IssueKey, IssueState, Mark, Status, StatusRef, TaskSource, WorkOn, age,
        detail_markdown, gh_error, issue_branch, issue_mark, label_color, legacy_issue,
        local_read_only, page_query, parse_page, parse_statuses, search_query, status_mark,
        work_on, work_prompt, worktree_for,
    };
    use std::path::Path;

    fn issue(n: u64) -> Issue {
        Issue {
            id: format!("I_{n}"),
            number: n,
            title: format!("Issue {n}"),
            labels: Default::default(),
            updated_at: String::new(),
            url: String::new(),
            state: "OPEN".into(),
            state_reason: None,
            status: None,
        }
    }

    fn status(id: &str, name: &str, key: &str, state: &str) -> Status {
        Status {
            id: id.into(),
            name: name.into(),
            category: Category {
                key: key.into(),
                state: state.into(),
            },
        }
    }

    #[test]
    fn search_query_carries_the_filters() {
        assert_eq!(
            search_query("o/r", IssueState::Open, None, None, "  "),
            "repo:o/r is:issue is:open sort:created-desc"
        );
        assert_eq!(
            search_query(
                "o/r",
                IssueState::Closed,
                Some("Not planned"),
                Some("P1"),
                " crash "
            ),
            "repo:o/r is:issue is:closed status:\"Not planned\" label:\"P1\" sort:created-desc crash"
        );
    }

    #[test]
    fn only_asks_for_statuses_where_they_exist() {
        assert!(page_query(true).contains("status { id name"));
        assert!(!page_query(false).contains("status"));
    }

    #[test]
    fn parses_a_page_and_its_cursor() {
        let json = br#"{"data":{"search":{"issueCount":65,
            "pageInfo":{"endCursor":"Y3Vy","hasNextPage":true},
            "nodes":[{"id":"I_1","number":142,"title":"Tab","url":"u","updatedAt":"2026-12-07T20:54:08Z",
              "state":"OPEN","stateReason":null,
              "status":{"id":"IS_kgAI","name":"In review","category":{"key":"started","state":"OPEN"}},
              "labels":{"nodes":[{"name":"P2","color":"fbca04"}]}},{}]}}}"#;
        let page = parse_page(json).unwrap();
        assert_eq!(page.total, 65);
        assert_eq!(page.next.as_deref(), Some("Y3Vy"));
        assert_eq!(page.issues.len(), 1, "pull requests come back empty");
        let i = &page.issues[0];
        assert_eq!(i.labels()[0].name, "P2");
        assert!(label_color(&i.labels()[0].color).is_some());
        assert!(label_color("zz").is_none());
        assert_eq!(i.status.as_ref().unwrap().name, "In review");

        let last = br#"{"data":{"search":{"issueCount":1,
            "pageInfo":{"endCursor":"Y3Vy","hasNextPage":false},"nodes":[]}}}"#;
        assert_eq!(parse_page(last).unwrap().next, None);
    }

    #[test]
    fn parses_statuses_or_none() {
        let json = br#"{"data":{"repository":{"planningStatuses":{"nodes":[
            {"id":"a","name":"Backlog","category":{"key":"backlog","state":"OPEN"}},
            {"id":"b","name":"Done","category":{"key":"completed","state":"CLOSED"}}]}}}}"#;
        let s = parse_statuses(json).unwrap();
        assert_eq!(s.len(), 2);
        assert!(s[0].is_open() && !s[1].is_open());
        assert!(
            parse_statuses(br#"{"data":{"repository":null}}"#)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn marks_follow_github() {
        let all = [
            status("p", "In progress", "started", "OPEN"),
            status("r", "In review", "started", "OPEN"),
        ];
        assert_eq!(status_mark("started", "p", &all), Mark::Started(50.));
        assert_eq!(status_mark("started", "r", &all), Mark::Started(90.));
        assert_eq!(status_mark("backlog", "x", &all), Mark::Backlog);
        assert_eq!(status_mark("duplicate", "x", &all), Mark::NotPlanned);

        let mut i = issue(1);
        assert_eq!(issue_mark(&i, &[]), Mark::Open);
        i.state = "CLOSED".into();
        assert_eq!(issue_mark(&i, &[]), Mark::Done);
        i.state_reason = Some("NOT_PLANNED".into());
        assert_eq!(issue_mark(&i, &[]), Mark::NotPlanned);
        i.status = Some(StatusRef {
            id: "r".into(),
            name: "In review".into(),
            category: Category {
                key: "started".into(),
                state: "OPEN".into(),
            },
        });
        assert_eq!(issue_mark(&i, &all), Mark::Started(90.));
    }

    #[test]
    fn detail_joins_body_and_comments() {
        let json = br#"{"body":"Steps\n","author":{"login":"ana"},"createdAt":"2026-12-01T10:00:00Z",
            "comments":[{"author":{"login":"bo"},"body":"Same here","createdAt":"2026-12-02T10:00:00Z"}]}"#;
        let (md, body, comments) = detail_markdown(json).unwrap();
        assert_eq!(body, "Steps");
        assert_eq!(comments, 1);
        assert!(md.starts_with("**ana** · Dec 1, 2026\n\nSteps"));
        assert!(md.ends_with("**bo** · Dec 2, 2026\n\nSame here"));
    }

    #[test]
    fn ages_read_like_github() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-07T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert_eq!(age("2026-12-07T11:59:50Z", now), "1m");
        assert_eq!(age("2026-12-07T09:00:00Z", now), "3h");
        assert_eq!(age("2026-12-05T12:00:00Z", now), "2d");
        assert_eq!(age("2026-10-01T12:00:00Z", now), "Oct 1, 2026");
        assert_eq!(age("junk", now), "");
    }

    #[test]
    fn a_hanging_gh_is_killed_at_its_deadline() {
        let dir = std::env::temp_dir();
        let args = ["-c".to_string(), "sleep 10".to_string()];
        let started = std::time::Instant::now();
        let err = super::gh_with(
            std::path::Path::new("sh"),
            &dir,
            &args,
            std::time::Duration::from_millis(300),
        )
        .unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        let ok = ["-c".to_string(), "printf ok".to_string()];
        let out = super::gh_with(
            std::path::Path::new("sh"),
            &dir,
            &ok,
            std::time::Duration::from_secs(5),
        );
        assert_eq!(out.unwrap(), b"ok");
        let missing = super::gh_with(
            std::path::Path::new("/nonexistent/gh"),
            &dir,
            &[],
            std::time::Duration::from_secs(5),
        );
        assert_eq!(missing.unwrap_err(), super::NO_GH);
    }

    #[test]
    fn gh_errors_point_at_the_fix() {
        assert!(
            gh_error("To get started with GitHub CLI, please run:  gh auth login")
                .contains("Terminal")
        );
        assert_eq!(
            gh_error("no git remotes found\n"),
            "This folder isn't a GitHub repository."
        );
        assert_eq!(gh_error("HTTP 502\n\nretry\nx\ny"), "HTTP 502\nretry\nx");
    }

    #[test]
    fn work_on_this_uses_a_worktree_from_the_local_chat() {
        // The local chat: the project's main checkout, edits not allowed.
        let local = local_read_only(true, false);
        assert!(local);
        assert_eq!(work_on(local, false), WorkOn::MakeWorktree);
        assert_eq!(work_on(local, true), WorkOn::OpenWorktree);
        // A worktree's chat (or a folder outside git) does the work: the
        // issue goes in its composer.
        let worktree = local_read_only(false, false);
        assert_eq!(work_on(worktree, false), WorkOn::Composer);
        assert_eq!(work_on(worktree, true), WorkOn::Composer);
        // So does the local chat when the project allows edits there.
        assert_eq!(
            work_on(local_read_only(true, true), false),
            WorkOn::Composer
        );
    }

    #[test]
    fn work_prompt_carries_the_issue() {
        let i = issue(7);
        assert_eq!(
            work_prompt(i.number, &i.title, Some("Fix it"), 2),
            "Work on GitHub issue #7: Issue 7\n\nFix it\n\nIt has 2 comments: `gh issue view 7 --comments`."
        );
        assert_eq!(
            work_prompt(i.number, &i.title, None, 0),
            "Work on GitHub issue #7: Issue 7\n\nRead it with `gh issue view 7`."
        );
    }

    #[test]
    fn the_branch_is_named_after_the_issue() {
        assert_eq!(
            issue_branch(287, "Work on an issue in a worktree from the local chat"),
            "work-on-an-issue-in-a-287"
        );
        assert_eq!(issue_branch(9, "  "), "issue-9");
        // Old worktrees only had the branch and title.
        assert_eq!(legacy_issue("", &issue_branch(287, "Fix it")), Some(287));
    }

    #[test]
    fn a_dependency_does_not_own_the_chat() {
        let project = Path::new("repo");
        let source = TaskSource::Issue(IssueKey {
            project: project.to_owned(),
            number: 41,
        });
        let rows = [("first", "Depends on #42", "implement-search-41", &source)];
        assert_eq!(worktree_for(rows, project, 42), None);
        assert_eq!(worktree_for(rows, project, 41), Some("first"));
        assert_eq!(worktree_for(rows, Path::new("other"), 41), None);
        let rows = [
            ("legacy", "Something", "fix-it-41", &TaskSource::Legacy),
            (
                "first",
                "Work on GitHub issue #42: renamed",
                "other-42",
                &source,
            ),
            (
                "ordinary",
                "Depends on #42",
                "depends-on-42",
                &TaskSource::Prompt,
            ),
        ];
        assert_eq!(worktree_for(rows, project, 41), Some("first"));
        assert_eq!(worktree_for(rows, project, 42), None);
    }

    #[test]
    fn legacy_worktrees_use_only_the_heading_or_an_unambiguous_suffix() {
        assert_eq!(
            legacy_issue("Depends on #42", "implement-search-41"),
            Some(41)
        );
        assert_eq!(legacy_issue("Depends on #42", "custom"), None);
        assert_eq!(
            legacy_issue("Work on GitHub issue #5: x", "custom"),
            Some(5)
        );
        assert_eq!(
            legacy_issue("Work on GitHub issue #287: Fix #42", "fix-it-287-2"),
            Some(287)
        );
        assert_eq!(legacy_issue("Something", "fix-it-287-2"), None);
        assert_eq!(legacy_issue("Something", "fix-it-287"), Some(287));
        assert_eq!(legacy_issue("v2 release", "release-2x"), None);
    }
}
