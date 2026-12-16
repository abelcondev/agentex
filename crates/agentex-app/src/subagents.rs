//! The worktrees Claude Code's subagents code in (its Agent tool with
//! `isolation: "worktree"`): `<repo>/.claude/worktrees/agent-<id>`, on a
//! branch `worktree-agent-<id>`, where `<id>` is the subagent's task id in
//! Tasks. They have no chat of their own, so WORKTREES lists them from git's
//! records next to the session worktrees, with their task's state while a
//! live session has it. One left without a task, or a `worktree-agent-*`
//! branch left without its worktree, shows as stopped until deleted.
//!
//! Git's records are read off the UI thread every few seconds; drawing only
//! reads what that found.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use agentex_core::tasks::TaskInfo;
use agentex_core::worktree::{self as task_wt, BranchCheck, EndCheck};
use gpui_kit::component::{
    Icon,
    menu::{ContextMenuExt, DropdownMenu, PopupMenuItem},
};

use super::*;
use crate::icons::Lucide;
use crate::sidebar::{RowMenu, Sections, WorktreeGroup, folder_name};
use crate::style::{self, IconSize, Palette, TypeExt};

/// How a subagent's worktree folder is named, before its id.
const FOLDER_PREFIX: &str = "agent-";
/// How Claude Code names the branch it makes for one, before the id.
const BRANCH_PREFIX: &str = "worktree-agent-";
/// How often git's records are read again.
const SCAN_EVERY: std::time::Duration = std::time::Duration::from_secs(3);

/// A subagent's worktree, or the branch one left behind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SubagentWorktree {
    /// The subagent's task id.
    pub(crate) id: String,
    /// The project's main checkout, and its identity.
    pub(crate) project_cwd: PathBuf,
    pub(crate) project_key: PathBuf,
    /// The worktree's folder and its identity; `None` when only the branch
    /// is left.
    pub(crate) path: Option<(PathBuf, PathBuf)>,
    /// What the worktree has checked out (`None` detached), or the branch
    /// left behind.
    pub(crate) branch: Option<String>,
    /// When git last touched it, in Unix milliseconds.
    pub(crate) modified_ms: u64,
}

impl SubagentWorktree {
    /// The branch Claude Code made for it.
    pub(crate) fn scaffold(&self) -> String {
        format!("{BRANCH_PREFIX}{}", self.id)
    }

    /// Its folder's name, or the branch's when the folder is gone.
    pub(crate) fn name(&self) -> String {
        match &self.path {
            Some((path, _)) => folder_name(path),
            None => self.scaffold(),
        }
    }

    /// What deleting it is keyed by while it runs.
    fn busy_key(&self) -> PathBuf {
        match &self.path {
            Some((path, _)) => path.clone(),
            None => self.project_cwd.join(".git").join(self.scaffold()),
        }
    }
}

/// A live session's subagent task.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LiveTask {
    /// The session whose Tasks has it.
    pub(crate) session_id: String,
    pub(crate) info: TaskInfo,
}

/// Ids Claude Code makes are short and alphanumeric; anything else in a
/// folder or branch name is not one of its subagents.
fn subagent_id(name: &str, prefix: &str) -> Option<String> {
    let id = name.strip_prefix(prefix)?;
    (!id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric()))
        .then(|| id.to_string())
}

fn modified_ms(path: &Path) -> u64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as u64)
}

/// The branch a `HEAD` file names; `None` when detached or unreadable.
fn head_branch(head: &Path) -> Option<String> {
    let text = std::fs::read_to_string(head).ok()?;
    text.trim()
        .strip_prefix("ref: refs/heads/")
        .map(str::to_string)
}

/// The `worktree-agent-*` branches of the repository in `git_dir`, loose
/// and packed, with when each was last written.
fn scaffold_branches(git_dir: &Path) -> Vec<(String, u64)> {
    let mut out: Vec<(String, u64)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(git_dir.join("refs/heads")) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if subagent_id(&name, BRANCH_PREFIX).is_some() && entry.path().is_file() {
                out.push((name, modified_ms(&entry.path())));
            }
        }
    }
    let packed = git_dir.join("packed-refs");
    if let Ok(text) = std::fs::read_to_string(&packed) {
        let when = modified_ms(&packed);
        for line in text.lines() {
            let Some((_, name)) = line.split_once(' ') else {
                continue;
            };
            let Some(name) = name.strip_prefix("refs/heads/") else {
                continue;
            };
            if subagent_id(name, BRANCH_PREFIX).is_some() && !out.iter().any(|(b, _)| b == name) {
                out.push((name.to_string(), when));
            }
        }
    }
    out
}

/// The subagent worktrees of the project whose main checkout is `main`,
/// and the `worktree-agent-*` branches left without one, newest first.
/// Reads git's files only; runs no git.
pub(crate) fn scan(main: &Path) -> Vec<SubagentWorktree> {
    let git_dir = main.join(".git");
    if !git_dir.is_dir() {
        return Vec::new();
    }
    let project_key = crate::worktree::path_key(main);
    let mut out = Vec::new();
    // Every branch some worktree has checked out: such a branch is not left
    // behind, whatever its name.
    let mut checked_out = HashSet::new();
    if let Ok(entries) = std::fs::read_dir(git_dir.join("worktrees")) {
        for entry in entries.flatten() {
            let admin = entry.path();
            let branch = head_branch(&admin.join("HEAD"));
            if let Some(b) = &branch {
                checked_out.insert(b.clone());
            }
            let Ok(text) = std::fs::read_to_string(admin.join("gitdir")) else {
                continue;
            };
            let git_file = PathBuf::from(text.trim());
            let git_file = if git_file.is_absolute() {
                git_file
            } else {
                admin.join(git_file)
            };
            let Some(root) = git_file.parent() else {
                continue;
            };
            let in_claude_worktrees = root
                .parent()
                .is_some_and(|p| p.ends_with(".claude/worktrees"));
            let Some(id) = root
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| subagent_id(n, FOLDER_PREFIX))
            else {
                continue;
            };
            if !in_claude_worktrees || !root.is_dir() {
                continue;
            }
            out.push(SubagentWorktree {
                id,
                project_cwd: main.to_path_buf(),
                project_key: project_key.clone(),
                path: Some((root.to_path_buf(), crate::worktree::path_key(root))),
                branch,
                modified_ms: modified_ms(&admin),
            });
        }
    }
    if let Some(b) = head_branch(&git_dir.join("HEAD")) {
        checked_out.insert(b);
    }
    for (branch, when) in scaffold_branches(&git_dir) {
        let Some(id) = subagent_id(&branch, BRANCH_PREFIX) else {
            continue;
        };
        if checked_out.contains(&branch) || out.iter().any(|w| w.id == id) {
            continue;
        }
        out.push(SubagentWorktree {
            id,
            project_cwd: main.to_path_buf(),
            project_key: project_key.clone(),
            path: None,
            branch: Some(branch),
            modified_ms: when,
        });
    }
    out.sort_by(|a, b| b.modified_ms.cmp(&a.modified_ms).then(a.id.cmp(&b.id)));
    out
}

/// A subagent's row in WORKTREES.
pub(crate) struct SubagentRow<'a> {
    pub(crate) wt: &'a SubagentWorktree,
    /// Its task, while a live session has it.
    pub(crate) task: Option<&'a LiveTask>,
}

impl SubagentRow<'_> {
    /// The task's description, else the branch, else the folder's name.
    pub(crate) fn title(&self) -> String {
        self.task
            .map(|t| t.info.title.trim().to_string())
            .filter(|t| !t.is_empty())
            .or_else(|| self.wt.branch.clone())
            .unwrap_or_else(|| self.wt.name())
    }

    pub(crate) fn state(&self) -> SubagentState {
        match self.task {
            Some(t) if t.info.running => SubagentState::Working,
            Some(t) if t.info.failed() => SubagentState::Failed,
            Some(t) if !t.info.stopped() => SubagentState::Done,
            _ => SubagentState::Stopped,
        }
    }
}

/// Where a subagent is at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SubagentState {
    Working,
    Done,
    Failed,
    /// It was stopped, or no live session has its task (left over).
    Stopped,
}

impl SubagentState {
    fn label(self) -> &'static str {
        match self {
            Self::Working => "Working",
            Self::Done => "Done",
            Self::Failed => "Failed",
            Self::Stopped => "Stopped",
        }
    }
}

/// Adds the subagent worktrees to WORKTREES, under their project: those of
/// hidden projects and those a session already lists are left out, and
/// `filter` matches their title or branch.
pub(crate) fn add_rows<'a>(
    sections: &mut Sections<'a>,
    subagents: &'a [SubagentWorktree],
    live: &'a HashMap<String, LiveTask>,
    filter: &str,
    hidden: &HashSet<PathBuf>,
    worktrees: &crate::worktree::WorktreeMap,
) {
    let filter = filter.trim().to_lowercase();
    let listed: HashSet<PathBuf> = sections
        .worktrees
        .iter()
        .flat_map(|g| g.rows.iter())
        .filter_map(|r| worktrees.info(&r.meta.cwd).map(|f| f.key.clone()))
        .collect();
    for wt in subagents {
        if hidden.contains(&wt.project_key)
            || wt
                .path
                .as_ref()
                .is_some_and(|(_, key)| listed.contains(key))
        {
            continue;
        }
        let row = SubagentRow {
            wt,
            task: live.get(&wt.id),
        };
        let matches = filter.is_empty()
            || row.title().to_lowercase().contains(&filter)
            || wt
                .branch
                .as_deref()
                .is_some_and(|b| b.to_lowercase().contains(&filter));
        if !matches {
            continue;
        }
        match sections
            .worktrees
            .iter_mut()
            .find(|g| g.key == wt.project_key)
        {
            Some(group) => group.subagents.push(row),
            None => sections.worktrees.push(WorktreeGroup {
                key: wt.project_key.clone(),
                rows: Vec::new(),
                subagents: vec![row],
            }),
        }
    }
}

/// What deleting a subagent's worktree takes along, as the dialog says it.
#[derive(Clone)]
struct Removal {
    wt: SubagentWorktree,
    /// The worktree, when there is one.
    worktree: Option<EndCheck>,
    /// The scaffold branch, when it is not the one checked out (the
    /// subagent switched to a branch of its own, or the folder is gone).
    scaffold: Option<BranchCheck>,
}

impl Removal {
    /// What is lost for good.
    fn risks(&self) -> Vec<String> {
        let mut out = self
            .worktree
            .as_ref()
            .map(EndCheck::risks)
            .unwrap_or_default();
        // A branch left without its worktree is deleted: its commits go too.
        if self.worktree.is_none()
            && let Some(b) = &self.scaffold
        {
            out.extend(b.risks());
        }
        out
    }

    /// Whether the scaffold branch goes along.
    fn deletes_scaffold(&self, force: bool) -> bool {
        self.scaffold
            .as_ref()
            .is_some_and(|b| b.risks().is_empty() || (force && self.worktree.is_none()))
    }

    /// The dialog's paragraphs.
    fn lines(&self, force: bool) -> Vec<String> {
        let mut lines = Vec::new();
        match &self.worktree {
            Some(check) => {
                lines.push(format!(
                    "Removes the subagent's worktree {}. It has no chat of its own.",
                    self.wt.name()
                ));
                if check.ignored > 0 {
                    lines.push(
                        "Files git ignores there (build output and such) are deleted with it."
                            .into(),
                    );
                }
                match (&check.branch, check.branch_to_delete()) {
                    (Some(b), Some(_)) => lines.push(format!(
                        "Deletes the branch {b}: its work is in {}.",
                        check.base.as_deref().unwrap_or("the main branch")
                    )),
                    (Some(b), None) if !check.merged && check.unpushed > 0 => lines.push(format!(
                        "Keeps the branch {b}, with {} not pushed.",
                        commits(check.unpushed)
                    )),
                    (Some(b), None) => lines.push(format!("Keeps the branch {b}.")),
                    (None, _) => {}
                }
            }
            None => lines.push(format!(
                "Deletes the branch {}, left by a subagent whose worktree is gone.",
                self.wt.scaffold()
            )),
        }
        if self.worktree.is_some()
            && let Some(b) = &self.scaffold
        {
            lines.push(if self.deletes_scaffold(force) {
                format!(
                    "Deletes the branch {}: it has no work of its own.",
                    b.branch
                )
            } else {
                format!(
                    "Keeps the branch {}, with {} not pushed.",
                    b.branch,
                    commits(b.unpushed)
                )
            });
        }
        let risks = self.risks();
        if !risks.is_empty() {
            lines.push(format!("This discards {} for good.", risks.join(" and ")));
        }
        lines
    }
}

fn commits(n: usize) -> String {
    if n == 1 {
        "1 commit".into()
    } else {
        format!("{n} commits")
    }
}

/// Title and description for the immediate subagent delete confirmation,
/// before running git checks.
fn initial_confirm_copy(wt: &SubagentWorktree) -> (&'static str, String) {
    if wt.path.is_some() {
        (
            "Delete this worktree?",
            format!(
                "Removes the subagent's worktree {}. It has no chat of its own.",
                wt.name()
            ),
        )
    } else {
        (
            "Delete this branch?",
            format!(
                "Deletes the branch {}, left by a subagent whose worktree is gone.",
                wt.scaffold()
            ),
        )
    }
}

/// Looks at what deleting `wt` would lose: its worktree, and the scaffold
/// branch unless that is the one checked out there.
fn check_removal(wt: SubagentWorktree) -> Result<Removal, String> {
    let worktree = match &wt.path {
        Some((path, _)) => {
            let mut check = task_wt::check_end(path)?;
            // Claude Code made the branch for the subagent: like a task's,
            // it goes once its work is merged.
            check.task |= check.branch.as_deref() == Some(wt.scaffold().as_str());
            Some(check)
        }
        None => None,
    };
    let scaffold_out = worktree
        .as_ref()
        .is_none_or(|c| c.branch.as_deref() != Some(wt.scaffold().as_str()));
    let scaffold = if scaffold_out {
        match task_wt::check_branch(&wt.project_cwd, &wt.scaffold()) {
            Ok(b) => Some(b),
            Err(e) if worktree.is_none() => return Err(e),
            Err(_) => None,
        }
    } else {
        None
    };
    Ok(Removal {
        wt,
        worktree,
        scaffold,
    })
}

/// Removes what `removal` describes; what it did, for a notice.
fn remove(removal: &Removal, force: bool) -> Result<String, String> {
    if removal.worktree.is_none() && !removal.deletes_scaffold(force) {
        return Err(format!(
            "The branch {} has {}",
            removal.wt.scaffold(),
            removal.risks().join(" and ")
        ));
    }
    let mut done = Vec::new();
    if let Some(check) = &removal.worktree {
        let ended = task_wt::end(check, force)?;
        done.push(format!("Deleted the worktree {}", removal.wt.name()));
        if let Some(b) = ended.deleted_branch {
            done.push(format!("the branch {b}"));
        }
    }
    if removal.deletes_scaffold(force)
        && let Some(b) = &removal.scaffold
    {
        task_wt::delete_branch(b, force)?;
        done.push(if removal.worktree.is_some() {
            format!("the branch {}", b.branch)
        } else {
            format!("Deleted the branch {}", b.branch)
        });
    }
    Ok(format!("{}.", done.join(" and ")))
}

impl AgentexApp {
    /// Reads the subagents' worktrees and tasks again every few seconds:
    /// they come and go while a turn runs, with nothing else to say so.
    pub(crate) fn watch_subagents(&mut self, cx: &mut Context<Self>) {
        self.subagent_watch = Some(cx.spawn(async move |this, cx| {
            loop {
                let mains = this.update(cx, |this, cx| {
                    this.refresh_live_subagents(cx);
                    this.subagent_mains()
                });
                let Ok(mains) = mains else {
                    break;
                };
                let found = cx
                    .background_executor()
                    .spawn(async move { mains.iter().flat_map(|m| scan(m)).collect::<Vec<_>>() })
                    .await;
                let alive = this.update(cx, |this, cx| {
                    if found != this.subagent_worktrees {
                        this.subagent_worktrees = found;
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
                cx.background_executor().timer(SCAN_EVERY).await;
            }
        }));
    }

    /// The main checkouts of the projects the sidebar lists.
    fn subagent_mains(&self) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = Vec::new();
        let mut keys = HashSet::new();
        for cwd in self.sessions.iter().map(|s| &s.cwd).chain([&self.cwd]) {
            if let Some(f) = self.worktrees.info(cwd)
                && keys.insert(f.project_key.clone())
            {
                out.push(f.project_cwd.clone());
            }
        }
        out
    }

    /// The subagent tasks of the open conversation and the parked ones.
    fn refresh_live_subagents(&mut self, cx: &mut Context<Self>) {
        let mut live = HashMap::new();
        let open = [(&self.session_id, &self.session)];
        let parked = self.parked.iter().map(|c| (&c.session_id, &c.session));
        for (id, session) in open.into_iter().chain(parked) {
            for info in session.tasks() {
                if info.kind == agentex_core::tasks::TaskKind::Agent {
                    live.insert(
                        info.id.clone(),
                        LiveTask {
                            session_id: id.clone(),
                            info,
                        },
                    );
                }
            }
        }
        if live != self.subagent_tasks {
            self.subagent_tasks = live;
            cx.notify();
        }
    }

    /// Opens the chat a subagent belongs to, on its task in Tasks.
    fn open_subagent(&mut self, task: LiveTask, cx: &mut Context<Self>) {
        self.open_from_list(&task.session_id, cx);
        if task.session_id != self.session_id {
            return;
        }
        if !task.info.running {
            self.side.older_tasks = true;
        }
        self.side.open_tasks.insert(task.info.id.clone());
        self.show_side_tab(side::SideTab::Tasks, cx);
    }

    /// Delete on a subagent's row: asks immediately, then checks what would be
    /// lost (fetching first) and removes it — or asks again to confirm
    /// discarding risky work.
    fn confirm_remove_subagent(
        &mut self,
        wt: SubagentWorktree,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = wt.busy_key();
        if self.ending.contains(&key) {
            return;
        }
        let (title, description) = initial_confirm_copy(&wt);
        let this = cx.entity().downgrade();
        style::open_confirm_danger(
            window,
            cx,
            title,
            description,
            "Delete",
            move |window, cx| {
                let wt = wt.clone();
                let _ = this.update(cx, |this, cx| this.begin_remove_subagent(wt, window, cx));
            },
        );
    }

    fn begin_remove_subagent(
        &mut self,
        wt: SubagentWorktree,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = wt.busy_key();
        if !self.ending.insert(key.clone()) {
            return;
        }
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let check = cx
                .background_executor()
                .spawn(async move { check_removal(wt) })
                .await;
            let removal = match check {
                Ok(removal) if removal.risks().is_empty() => removal,
                other => {
                    let _ = this.update_in(cx, |this, window, cx| {
                        this.ending.remove(&key);
                        cx.notify();
                        match other {
                            Ok(removal) => Self::remove_subagent_dialog(
                                removal,
                                cx.entity().downgrade(),
                                window,
                                cx,
                            ),
                            Err(e) => style::open_alert(window, cx, "Couldn't delete it", e),
                        }
                    });
                    return;
                }
            };
            let done = cx
                .background_executor()
                .spawn(async move { remove(&removal, false).map(|n| (n, removal.wt)) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.ending.remove(&key);
                match done {
                    Ok((notice, wt)) => {
                        this.subagent_worktrees.retain(|w| *w != wt);
                        this.items.push(Item::Notice(notice));
                    }
                    Err(e) => style::open_alert(window, cx, "Couldn't delete it", e),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn remove_subagent_dialog(
        removal: Removal,
        this: WeakEntity<Self>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let force = !removal.risks().is_empty();
        let description = removal.lines(force).join("\n\n");
        let title = match (&removal.worktree, force) {
            (Some(_), true) => "Delete the worktree and discard its work?",
            (Some(_), false) => "Delete this worktree?",
            (None, true) => "Delete the branch and discard its work?",
            (None, false) => "Delete this branch?",
        };
        let ok_text = if force {
            "Discard and delete"
        } else {
            "Delete"
        };
        style::open_confirm_danger(
            window,
            cx,
            title,
            description,
            ok_text,
            move |window, cx| {
                let removal = removal.clone();
                let _ = this.update(cx, |this, cx| {
                    this.remove_subagent(removal, force, window, cx)
                });
            },
        );
    }

    fn remove_subagent(
        &mut self,
        removal: Removal,
        force: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = removal.wt.busy_key();
        if !self.ending.insert(key.clone()) {
            return;
        }
        cx.notify();
        let done = cx
            .background_executor()
            .spawn(async move { remove(&removal, force).map(|n| (n, removal.wt)) });
        cx.spawn_in(window, async move |this, cx| {
            let done = done.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.ending.remove(&key);
                match done {
                    Ok((notice, wt)) => {
                        this.subagent_worktrees.retain(|w| *w != wt);
                        this.items.push(Item::Notice(notice));
                    }
                    Err(e) => style::open_alert(window, cx, "Couldn't delete it", e),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// A subagent's worktree: its state, its task's description, the
    /// subagent mark and when it last changed. It opens its chat on Tasks.
    pub(crate) fn render_subagent_row(
        &self,
        row: &SubagentRow<'_>,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let wt = row.wt.clone();
        let state = row.state();
        let title = row.title();
        let group = SharedString::from(format!("subagent-{}", wt.id));
        let removing = self.ending.contains(&wt.busy_key());
        let selected = row.task.is_some_and(|t| {
            t.session_id == self.session_id
                && self.side.open
                && self.side.tab == side::SideTab::Tasks
                && self.side.open_tasks.contains(&t.info.id)
        }) && self.settings.is_none();
        let when = row
            .task
            .map(|t| t.info.ended_ms.max(t.info.started_ms))
            .filter(|ms| *ms > 0)
            .unwrap_or(wt.modified_ms);
        let state_label = if removing {
            "Deleting…"
        } else {
            state.label()
        };
        let mut tip = format!("{title} · Subagent · {state_label}");
        match (&wt.path, &wt.branch) {
            (Some((path, _)), _) => tip.push_str(&format!(" · {}", path.display())),
            (None, Some(b)) => tip.push_str(&format!(" · branch {b}, no worktree")),
            (None, None) => {}
        }
        // Deleting a worktree a subagent still codes in would pull it out
        // from under it: stop it in Tasks first.
        let delete_off = removing || state == SubagentState::Working;
        let this = cx.entity().downgrade();
        let menu_wt = wt.clone();
        let menu: RowMenu = Rc::new(move |menu, _, _| {
            let (this, wt) = (this.clone(), menu_wt.clone());
            menu.item(
                PopupMenuItem::new("Delete…")
                    .icon(Icon::new(Lucide::Trash).medium())
                    .danger()
                    .disabled(delete_off)
                    .on_click(move |_, window, cx| {
                        let wt = wt.clone();
                        let _ = this
                            .update(cx, |this, cx| this.confirm_remove_subagent(wt, window, cx));
                    }),
            )
        });
        let (button_menu, row_menu) = (menu.clone(), menu);
        let task = row.task.cloned();
        let body = h_flex()
            .id(SharedString::from(format!("subagent-row-{}", wt.id)))
            .group(group.clone())
            .relative()
            .w_full()
            .h(style::ROW_HEIGHT)
            .pl(px(8.))
            .pr(px(10.))
            .gap_2()
            .rounded(style::RADIUS_SM)
            .type_style(style::UI)
            .text_color(p.ink_2)
            .when(task.is_some(), |d| d.cursor_pointer())
            .when(selected, |d| d.bg(p.selected).text_color(p.ink))
            .when(!selected, |d| d.hover(|d| d.bg(p.hover)))
            .child(if removing {
                crate::sidebar::working_mark(p)
            } else {
                subagent_mark(state, p)
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .when(state == SubagentState::Stopped, |d| d.text_color(p.faint))
                    .child(title),
            )
            .child(
                h_flex()
                    .flex_none()
                    .gap_2()
                    .type_style(style::CAPTION)
                    .text_color(p.faint)
                    .group_hover(group.clone(), |s| s.invisible())
                    .child(Icon::new(Lucide::Sparkles).small())
                    .when(when > 0, |d| d.child(style::short_ago(when))),
            )
            .child(
                div()
                    .id(SharedString::from(format!("subagent-menu-slot-{}", wt.id)))
                    .absolute()
                    .right_1()
                    .invisible()
                    .group_hover(group, |s| s.visible())
                    .child(
                        sidebar::row_icon_button(
                            SharedString::from(format!("subagent-menu-{}", wt.id)),
                            IconName::Ellipsis,
                        )
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .dropdown_menu(move |menu, window, cx| button_menu(menu, window, cx)),
                    ),
            )
            .tooltip(move |window, cx| {
                gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
            })
            .on_click(cx.listener(move |this, ev: &ClickEvent, _, cx| {
                if ev.standard_click()
                    && let Some(task) = task.clone()
                {
                    this.open_subagent(task, cx);
                }
            }));
        div()
            .id(SharedString::from(format!("subagent-context-{}", wt.id)))
            .w_full()
            .child(body)
            .context_menu(move |menu, window, cx| row_menu(menu, window, cx))
            .into_any_element()
    }
}

/// A subagent's state: a spinner while it works, else an icon.
fn subagent_mark(state: SubagentState, p: &Palette) -> AnyElement {
    let (icon, color) = match state {
        SubagentState::Working => return crate::sidebar::working_mark(p),
        SubagentState::Done => (Lucide::CircleCheck, p.success),
        SubagentState::Failed => (Lucide::X, p.danger),
        _ => (Lucide::Pause, p.faint),
    };
    crate::sidebar::mark_box(Icon::new(icon).medium().text_color(color))
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::path::{Path, PathBuf};

    use super::{
        LiveTask, SubagentRow, SubagentState, SubagentWorktree, add_rows, check_removal,
        initial_confirm_copy, remove, scan,
    };
    use crate::sidebar::{WorktreeRow, sections};
    use crate::worktree::fixtures::git;
    use agentex_core::session::SessionMeta;
    use agentex_core::tasks::TaskInfo;

    fn temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "agentex-subagents-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::canonicalize(dir).unwrap()
    }

    /// A repository `main` with one commit, a session worktree `wt`, and a
    /// subagent worktree `.claude/worktrees/agent-a1` on its own branch.
    fn repo(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let dir = temp(tag);
        let main = dir.join("main");
        std::fs::create_dir_all(&main).unwrap();
        git(&main, &["init", "-q", "-b", "main"]);
        git(
            &main,
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "one",
            ],
        );
        let wt = dir.join("main-feature");
        git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature",
                wt.to_str().unwrap(),
            ],
        );
        let agent = main.join(".claude/worktrees/agent-a1");
        git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "worktree-agent-a1",
                agent.to_str().unwrap(),
            ],
        );
        (main, wt, agent)
    }

    fn task(id: &str, session: &str, running: bool, status: &str) -> LiveTask {
        LiveTask {
            session_id: session.into(),
            info: TaskInfo {
                id: id.into(),
                kind: agentex_core::tasks::TaskKind::Agent,
                title: "Fix the login".into(),
                running,
                status: status.into(),
                ..Default::default()
            },
        }
    }

    fn meta(id: &str, cwd: &Path) -> SessionMeta {
        SessionMeta {
            id: id.into(),
            cwd: cwd.to_path_buf(),
            title: "session task".into(),
            provider: String::new(),
            model: String::new(),
            created_at: 1,
            updated_at: 1,
        }
    }

    fn map(sessions: &[SessionMeta], main: &Path, tag: &str) -> crate::worktree::WorktreeMap {
        let mut map = crate::worktree::WorktreeMap::default();
        map.refresh_at_for_test(
            sessions
                .iter()
                .map(|s| s.cwd.clone())
                .chain([main.to_path_buf()]),
            temp(tag).join("worktrees.json"),
        );
        map
    }

    #[test]
    fn finds_subagent_worktrees_and_leftover_branches_only() {
        let (main, _wt, agent) = repo("scan");
        // A branch left behind by an earlier subagent, and one that is not
        // a subagent's at all.
        git(&main, &["branch", "worktree-agent-b2"]);
        git(&main, &["branch", "worktree-agent-not/one"]);
        git(&main, &["branch", "other"]);
        let found = scan(&main);
        let ids: Vec<_> = found.iter().map(|w| w.id.as_str()).collect();
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(ids.contains(&"a1") && ids.contains(&"b2"), "{ids:?}");
        let a1 = found.iter().find(|w| w.id == "a1").unwrap();
        assert_eq!(
            a1.path.as_ref().map(|(p, _)| p.clone()),
            Some(agent.clone())
        );
        assert_eq!(a1.branch.as_deref(), Some("worktree-agent-a1"));
        let b2 = found.iter().find(|w| w.id == "b2").unwrap();
        assert!(b2.path.is_none());
        assert_eq!(b2.name(), "worktree-agent-b2");

        // The subagent switched to a branch of its own: its scaffold branch
        // stays behind, the worktree is still listed once.
        git(&agent, &["switch", "-q", "-c", "fix-login"]);
        let found = scan(&main);
        let a1: Vec<_> = found.iter().filter(|w| w.id == "a1").collect();
        assert_eq!(a1.len(), 1, "{found:?}");
        assert_eq!(a1[0].branch.as_deref(), Some("fix-login"));

        // Packed branches count too.
        git(&main, &["pack-refs", "--all"]);
        assert_eq!(scan(&main).len(), 2);
        let _ = std::fs::remove_dir_all(main.parent().unwrap());
    }

    #[test]
    fn subagent_rows_go_under_their_project_next_to_session_worktrees() {
        let (main, wt, _agent) = repo("rows");
        git(&main, &["branch", "worktree-agent-b2"]);
        let sessions = [meta("s1", &wt)];
        let map = map(&sessions, &main, "rows-map");
        let found = scan(&main);
        let live: HashMap<String, LiveTask> =
            [("a1".to_string(), task("a1", "s0", true, ""))].into();
        let none = HashSet::new();
        let mut got = sections(&sessions, &main, "", &none, None, &HashSet::new(), &map);
        add_rows(&mut got, &found, &live, "", &none, &map);
        assert_eq!(got.worktrees.len(), 1);
        let group = &got.worktrees[0];
        assert_eq!(group.rows.len(), 1);
        assert_eq!(group.rows[0].meta.id, "s1");
        let rows: Vec<_> = group
            .subagents
            .iter()
            .map(|r| (r.wt.id.as_str(), r.title(), r.state()))
            .collect();
        assert!(
            rows.contains(&("a1", "Fix the login".to_string(), SubagentState::Working)),
            "{rows:?}"
        );
        // Left over, with no task: stopped, titled by its branch.
        assert!(
            rows.contains(&(
                "b2",
                "worktree-agent-b2".to_string(),
                SubagentState::Stopped
            )),
            "{rows:?}"
        );

        // Search narrows them by title or branch.
        let mut got = sections(
            &sessions,
            &main,
            "login",
            &none,
            None,
            &HashSet::new(),
            &map,
        );
        add_rows(&mut got, &found, &live, "login", &none, &map);
        let ids: Vec<_> = got.worktrees[0]
            .subagents
            .iter()
            .map(|r| r.wt.id.as_str())
            .collect();
        assert_eq!(ids, ["a1"]);

        // A hidden project shows none.
        let hidden: HashSet<PathBuf> = [crate::worktree::path_key(&main)].into();
        let mut got = sections(&sessions, &main, "", &hidden, None, &HashSet::new(), &map);
        add_rows(&mut got, &found, &live, "", &hidden, &map);
        assert!(got.worktrees.is_empty());
        let _ = std::fs::remove_dir_all(main.parent().unwrap());
    }

    #[test]
    fn a_worktree_with_a_chat_is_listed_as_its_session() {
        let (main, _wt, agent) = repo("taken");
        let sessions = [meta("opened", &agent)];
        let map = map(&sessions, &main, "taken-map");
        let found = scan(&main);
        let none = HashSet::new();
        let mut got = sections(&sessions, &main, "", &none, None, &HashSet::new(), &map);
        let live = HashMap::new();
        add_rows(&mut got, &found, &live, "", &none, &map);
        let group = &got.worktrees[0];
        assert!(matches!(group.rows.as_slice(), [WorktreeRow { meta, .. }] if meta.id == "opened"));
        assert!(group.subagents.is_empty());
        let _ = std::fs::remove_dir_all(main.parent().unwrap());
    }

    #[test]
    fn task_states_read_as_working_done_failed_or_stopped() {
        let wt = SubagentWorktree {
            id: "a1".into(),
            project_cwd: "/p".into(),
            project_key: "/p".into(),
            path: None,
            branch: None,
            modified_ms: 0,
        };
        let state = |t: Option<LiveTask>| {
            SubagentRow {
                wt: &wt,
                task: t.as_ref(),
            }
            .state()
        };
        assert_eq!(
            state(Some(task("a1", "s", true, ""))),
            SubagentState::Working
        );
        assert_eq!(
            state(Some(task("a1", "s", false, "completed"))),
            SubagentState::Done
        );
        assert_eq!(
            state(Some(task("a1", "s", false, "failed"))),
            SubagentState::Failed
        );
        assert_eq!(
            state(Some(task("a1", "s", false, "killed"))),
            SubagentState::Stopped
        );
        assert_eq!(state(None), SubagentState::Stopped);
    }

    #[test]
    fn immediate_subagent_delete_copy_matches_worktree_or_branch() {
        let wt_dir = SubagentWorktree {
            id: "a1".into(),
            project_cwd: "/p".into(),
            project_key: "/p".into(),
            path: Some((
                PathBuf::from("/p/.claude/worktrees/agent-a1"),
                PathBuf::from("/p/.claude/worktrees/agent-a1"),
            )),
            branch: Some("worktree-agent-a1".into()),
            modified_ms: 0,
        };
        assert_eq!(
            initial_confirm_copy(&wt_dir),
            (
                "Delete this worktree?",
                "Removes the subagent's worktree agent-a1. It has no chat of its own.".into(),
            )
        );

        let branch_only = SubagentWorktree {
            path: None,
            ..wt_dir
        };
        assert_eq!(
            initial_confirm_copy(&branch_only),
            (
                "Delete this branch?",
                "Deletes the branch worktree-agent-a1, left by a subagent whose worktree is gone."
                    .into(),
            )
        );
    }

    #[test]
    fn dirty_subagent_worktree_requires_discard_confirmation() {
        let (main, _wt, agent) = repo("dirty-subagent");
        std::fs::write(agent.join("uncommitted.txt"), "wip\n").unwrap();
        let wt = scan(&main).into_iter().find(|w| w.id == "a1").unwrap();
        let removal = check_removal(wt).unwrap();
        assert_eq!(removal.risks(), ["1 uncommitted change"]);
        // Non-forced removal refuses so dirty work is never silently discarded.
        assert!(remove(&removal, false).is_err());
        assert!(agent.exists());
        // Explicit discard removes the worktree.
        remove(&removal, true).unwrap();
        assert!(!agent.exists());
        let _ = std::fs::remove_dir_all(main.parent().unwrap());
    }

    #[test]
    fn deleting_removes_the_worktree_and_its_branch() {
        let (main, _wt, agent) = repo("delete");
        let wt = scan(&main).into_iter().find(|w| w.id == "a1").unwrap();
        let removal = check_removal(wt).unwrap();
        assert!(removal.risks().is_empty());
        let lines = removal.lines(false).join("\n");
        assert!(
            lines.contains("Deletes the branch worktree-agent-a1"),
            "{lines}"
        );
        remove(&removal, false).unwrap();
        assert!(!agent.exists());
        assert!(scan(&main).is_empty());

        // A branch left behind with a commit of its own: deleting it
        // discards that commit, and says so.
        let agent = main.join(".claude/worktrees/agent-c3");
        git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "worktree-agent-c3",
                agent.to_str().unwrap(),
            ],
        );
        std::fs::write(agent.join("work.txt"), "work\n").unwrap();
        git(&agent, &["add", "work.txt"]);
        git(
            &agent,
            &["-c", "commit.gpgsign=false", "commit", "-q", "-m", "work"],
        );
        git(&main, &["worktree", "remove", agent.to_str().unwrap()]);
        let wt = scan(&main).into_iter().find(|w| w.id == "c3").unwrap();
        assert!(wt.path.is_none());
        let removal = check_removal(wt).unwrap();
        assert_eq!(removal.risks(), ["1 commit not pushed"]);
        assert!(remove(&removal, false).is_err());
        remove(&removal, true).unwrap();
        assert!(scan(&main).is_empty());
        let _ = std::fs::remove_dir_all(main.parent().unwrap());
    }
}
