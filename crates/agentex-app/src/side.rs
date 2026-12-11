//! The side pane on the right of the conversation, toggled from the
//! header or with ⌘J: Review (the files the session changed, with their
//! diffs), Files (the project tree and a preview), Tasks (background
//! shells, agents and workflow runs), Issues (the project's GitHub issues)
//! and Terminal (the user's shell).

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use agentex_core::checkpoint::{Before, FileSnapshot};
use agentex_core::model_name::{format_model_id, model_display_name};
use agentex_core::subagents;
use agentex_core::tasks::{TaskInfo, TaskKind};

use super::*;
use gpui_kit::component::spinner::Spinner;

use crate::icons::Lucide;
use crate::style::Palette;
use crate::{issues, terminal};

/// Width when the pane first opens, and the range it can be dragged in.
pub(crate) const SIDE_WIDTH: Pixels = px(420.);
const SIDE_MIN: f32 = 280.;
const SIDE_MAX: f32 = 1000.;
/// Files the tree lists at most.
const MAX_FILES: usize = 20_000;
/// Rows of the tree shown at most.
const MAX_TREE_ROWS: usize = 2_000;
/// Bytes of a file the preview shows.
const MAX_PREVIEW_BYTES: usize = 256 << 10;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SideTab {
    Tasks,
    Review,
    Files,
    Issues,
    Terminal,
}

impl SideTab {
    const ALL: [SideTab; 5] = [
        SideTab::Tasks,
        SideTab::Review,
        SideTab::Files,
        SideTab::Issues,
        SideTab::Terminal,
    ];

    fn icon(self) -> Lucide {
        match self {
            Self::Review => Lucide::GitCompare,
            Self::Files => Lucide::FolderClosed,
            Self::Tasks => Lucide::ListTodo,
            Self::Issues => Lucide::CircleDot,
            Self::Terminal => Lucide::Terminal,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Review => "Review",
            Self::Files => "Files",
            Self::Tasks => "Tasks",
            Self::Issues => "Issues",
            Self::Terminal => "Terminal",
        }
    }
}

/// Dragging the pane's left edge.
#[derive(Clone)]
pub(crate) struct SideResize;

/// A file the session changed.
pub(crate) struct Change {
    /// As the transcript shows it: relative to the project when inside it.
    pub(crate) path: String,
    pub(crate) diff: Option<DiffView>,
    /// Why there is no diff ("unchanged", "not kept: …").
    pub(crate) note: String,
}

pub(crate) struct SidePane {
    pub(crate) open: bool,
    pub(crate) tab: SideTab,
    pub(crate) width: Pixels,
    /// Fills the main panel, hiding the conversation.
    pub(crate) expanded: bool,
    pub(crate) changes: Vec<Change>,
    /// The session whose changed-file request is in flight; requests for the
    /// same session are coalesced, but a conversation switch must not block.
    changes_pending: Option<String>,
    /// Changed files whose diff is open.
    pub(crate) open_changes: HashSet<String>,
    /// The project's files, as children per folder ("" is the root).
    pub(crate) tree: BTreeMap<PathBuf, Vec<(String, bool)>>,
    /// The folder `tree` was read from, and whether files were left out.
    pub(crate) tree_root: Option<PathBuf>,
    pub(crate) tree_truncated: bool,
    pub(crate) open_dirs: HashSet<PathBuf>,
    /// The file shown in Files, relative to the project, and its view.
    pub(crate) preview: Option<(PathBuf, Entity<TextViewState>)>,
    pub(crate) tasks: Vec<TaskInfo>,
    /// Whether the older finished tasks are listed too.
    pub(crate) older_tasks: bool,
    /// Tasks whose output is open.
    pub(crate) open_tasks: HashSet<String>,
    /// The output of the tasks that are open, read when they change.
    pub(crate) task_outputs: std::collections::HashMap<String, String>,
    /// How each model of the list is named, by its id, worked out when the
    /// list changes: a row is drawn every frame and must not read anything.
    pub(crate) task_models: std::collections::HashMap<String, String>,
    /// Refreshes Tasks when the session says its tasks changed, while it
    /// shows.
    pub(crate) _poll: Option<Task<()>>,
    /// Reads the output of the open tasks now and then.
    pub(crate) _poll_output: Option<Task<()>>,
    /// Repaints the elapsed times while a task runs and Tasks shows.
    pub(crate) _tick: Option<Task<()>>,
    pub(crate) issues: issues::Issues,
    /// The shells, one per project; they keep running on other tabs.
    pub(crate) terminals: terminal::Terminals,
}

impl Default for SidePane {
    fn default() -> Self {
        Self {
            open: false,
            tab: SideTab::Tasks,
            width: SIDE_WIDTH,
            expanded: false,
            changes: Vec::new(),
            changes_pending: None,
            open_changes: HashSet::new(),
            tree: BTreeMap::new(),
            tree_root: None,
            tree_truncated: false,
            open_dirs: HashSet::new(),
            preview: None,
            tasks: Vec::new(),
            older_tasks: false,
            open_tasks: HashSet::new(),
            task_outputs: Default::default(),
            task_models: Default::default(),
            _poll: None,
            _poll_output: None,
            _tick: None,
            issues: Default::default(),
            terminals: Default::default(),
        }
    }
}

/// Children per folder of a sorted list of relative file paths: folders
/// first, then files, each by name.
pub(crate) fn build_tree(files: &[PathBuf]) -> BTreeMap<PathBuf, Vec<(String, bool)>> {
    let mut tree: BTreeMap<PathBuf, Vec<(String, bool)>> = BTreeMap::new();
    for file in files {
        let mut parent = PathBuf::new();
        let parts: Vec<_> = file.components().collect();
        for (i, part) in parts.iter().enumerate() {
            let name = part.as_os_str().to_string_lossy().to_string();
            let is_dir = i + 1 < parts.len();
            let children = tree.entry(parent.clone()).or_default();
            if !children.iter().any(|(n, d)| *n == name && *d == is_dir) {
                children.push((name.clone(), is_dir));
            }
            parent.push(&name);
        }
    }
    for children in tree.values_mut() {
        children.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    }
    tree
}

/// The tree's rows with `open` folders expanded: (path, name, depth, is_dir).
pub(crate) fn visible_rows(
    tree: &BTreeMap<PathBuf, Vec<(String, bool)>>,
    open: &HashSet<PathBuf>,
    max: usize,
) -> Vec<(PathBuf, String, usize, bool)> {
    fn walk(
        tree: &BTreeMap<PathBuf, Vec<(String, bool)>>,
        open: &HashSet<PathBuf>,
        dir: &Path,
        depth: usize,
        max: usize,
        out: &mut Vec<(PathBuf, String, usize, bool)>,
    ) {
        for (name, is_dir) in tree.get(dir).into_iter().flatten() {
            if out.len() >= max {
                return;
            }
            let path = dir.join(name);
            out.push((path.clone(), name.clone(), depth, *is_dir));
            if *is_dir && open.contains(&path) {
                walk(tree, open, &path, depth + 1, max, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(tree, open, Path::new(""), 0, max, &mut out);
    out
}

/// A fenced block showing `text` with the syntax of `path`'s extension.
pub(crate) fn fenced(path: &Path, text: &str) -> String {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let lang = match ext {
        "rs" => "rust",
        "py" => "python",
        "js" | "mjs" | "cjs" => "javascript",
        "ts" | "mts" => "typescript",
        "sh" | "bash" | "zsh" => "bash",
        "md" => "markdown",
        "yml" => "yaml",
        "h" => "c",
        "hpp" | "cc" => "cpp",
        e => e,
    };
    // Longer than any run of backticks in the text, so it can't close early.
    let mut longest = 0;
    let mut run = 0;
    for c in text.chars() {
        run = if c == '`' { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    let fence = "`".repeat((longest + 1).max(3));
    format!("{fence}{lang}\n{text}\n{fence}")
}

/// "45s", "3m", "2h 5m".
fn span(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        _ => format!("{}h {}m", secs / 3600, secs % 3600 / 60),
    }
}

/// How long a task has run, or ran: "3m". A finished one whose end is
/// unknown says how long ago it started.
fn task_time(t: &TaskInfo) -> String {
    let now = session::now_ms();
    if t.running {
        span(now.saturating_sub(t.started_ms) / 1000)
    } else if t.ended_ms >= t.started_ms && t.ended_ms > 0 {
        span((t.ended_ms - t.started_ms) / 1000)
    } else {
        format!("{} ago", style::short_ago(t.started_ms))
    }
}

/// Finished tasks (roots) listed before the rest are folded away.
const DONE_SHOWN: usize = 5;

/// A row of the Tasks list and the rows nested under it, as indexes into
/// the task list.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Group {
    pub(crate) root: usize,
    /// The rows under it, in the order they show, with how deep they sit: 1
    /// under the root, 2 under those, and so on.
    pub(crate) children: Vec<(usize, usize)>,
    /// For a task listed on its own because the agent that started it ended
    /// first: that agent, whose name the row shows it comes from.
    pub(crate) from: Option<usize>,
}

/// The tasks `i` started directly, as indexes.
fn children_of(tasks: &[TaskInfo], i: usize) -> Vec<usize> {
    let id = &tasks[i].id;
    tasks
        .iter()
        .enumerate()
        .filter(|(j, c)| *j != i && c.parent.as_ref().is_some_and(|p| &p.id == id))
        .map(|(j, _)| j)
        .collect()
}

/// A row for `root` and what it started: a task that still runs stays under
/// it, and one it left running after ending gets a row of its own.
fn group_of(
    tasks: &[TaskInfo],
    root: usize,
    from: Option<usize>,
    running: &mut Vec<Group>,
) -> Group {
    let mut children = Vec::new();
    nest_children(tasks, root, 1, tasks[root].running, &mut children, running);
    Group {
        root,
        children,
        from,
    }
}

/// Adds what `i` started to `rows` while `i` runs; a task that runs under an
/// agent that ended goes to `running` on its own, saying where it comes from.
fn nest_children(
    tasks: &[TaskInfo],
    i: usize,
    depth: usize,
    runs: bool,
    rows: &mut Vec<(usize, usize)>,
    running: &mut Vec<Group>,
) {
    for c in children_of(tasks, i) {
        if runs {
            rows.push((c, depth));
            nest_children(tasks, c, depth + 1, tasks[c].running, rows, running);
        } else if tasks[c].running {
            let group = group_of(tasks, c, Some(i), running);
            running.push(group);
        } else {
            rows.push((c, depth));
            nest_children(tasks, c, depth + 1, false, rows, running);
        }
    }
}

/// The list in three groups, Running first, then Failed and Done (newest end
/// first). A root is an agent, or a task whose agent isn't listed. A root
/// that runs is Running; one that ended goes to Failed or Done with what
/// ended with it, and what it left running is listed on its own, marked with
/// the agent it comes from.
pub(crate) fn task_groups(tasks: &[TaskInfo]) -> (Vec<Group>, Vec<Group>, Vec<Group>) {
    let listed = |t: &TaskInfo| {
        t.parent
            .as_ref()
            .is_some_and(|p| tasks.iter().any(|o| o.id == p.id))
    };
    let mut running = Vec::new();
    let mut failed = Vec::new();
    let mut done = Vec::new();
    for (i, t) in tasks.iter().enumerate().filter(|(_, t)| !listed(t)) {
        let group = group_of(tasks, i, None, &mut running);
        if t.running {
            running.push(group);
        } else if std::iter::once(group.root)
            .chain(group.children.iter().map(|&(i, _)| i))
            .any(|i| tasks[i].failed())
        {
            failed.push(group);
        } else {
            done.push(group);
        }
    }
    let ended = |g: &Group| {
        let t = &tasks[g.root];
        t.ended_ms.max(t.started_ms)
    };
    failed.sort_by_key(|g| std::cmp::Reverse(ended(g)));
    done.sort_by_key(|g| std::cmp::Reverse(ended(g)));
    (running, failed, done)
}

fn grouped_task_count(groups: &[Group]) -> usize {
    groups.iter().map(|g| 1 + g.children.len()).sum()
}

/// The name of the agent a row comes from, when it is listed on its own
/// because that agent ended: the first line of its title.
fn from_title<'a>(tasks: &'a [TaskInfo], g: &Group) -> Option<&'a str> {
    let agent = &tasks[g.from?];
    let title = if agent.title.is_empty() {
        agent.kind.label()
    } else {
        agent.title.lines().next().unwrap_or("")
    };
    Some(title)
}

/// One status indicator: the kind icon tinted by outcome, or a spinner while
/// the task runs.
fn task_icon(t: &TaskInfo, p: &Palette) -> AnyElement {
    let mark = if t.running {
        Spinner::new().xsmall().color(p.warning).into_any_element()
    } else {
        let icon = match t.kind {
            TaskKind::Shell => Lucide::Terminal,
            TaskKind::Agent => Lucide::Sparkles,
            TaskKind::Workflow => Lucide::GitBranch,
        };
        let color = if t.failed() {
            p.danger
        } else if t.stopped() {
            p.faint
        } else {
            p.success
        };
        Icon::new(icon).small().text_color(color).into_any_element()
    };
    h_flex()
        .size(px(14.))
        .flex_none()
        .justify_center()
        .child(mark)
        .into_any_element()
}

/// Starts a changed-file request unless this session already has one. Only the
/// newest request is tracked: a stale reply must never clear another
/// conversation's pending request.
fn begin_changes_request(pending: &mut Option<String>, session_id: &str) -> bool {
    if pending.as_deref() == Some(session_id) {
        return false;
    }
    *pending = Some(session_id.to_string());
    true
}

/// Clears a request's pending state, but only if no newer request replaced it.
fn finish_changes_request(pending: &mut Option<String>, session_id: &str) {
    if pending.as_deref() == Some(session_id) {
        *pending = None;
    }
}

impl AgentexApp {
    pub(crate) fn toggle_side(&mut self, cx: &mut Context<Self>) {
        self.side.open = !self.side.open;
        if self.side.open {
            self.show_side_tab(self.side.tab, cx);
        } else {
            self.side._poll = None;
            self.side._poll_output = None;
            self.side._tick = None;
        }
        cx.notify();
    }

    /// Opens the pane on `tab`, loading what it shows.
    pub(crate) fn show_side_tab(&mut self, tab: SideTab, cx: &mut Context<Self>) {
        self.side.open = true;
        self.side.tab = tab;
        self.side._poll = None;
        self.side._poll_output = None;
        self.side._tick = None;
        // Review's count shows on every tab.
        if tab != SideTab::Review && self.side.changes.is_empty() {
            self.refresh_review(cx);
        }
        match tab {
            SideTab::Review => self.refresh_review(cx),
            SideTab::Files => self.load_tree(false, cx),
            SideTab::Tasks => self.watch_tasks(cx),
            SideTab::Issues => self.load_issues(false, cx),
            SideTab::Terminal => {
                self.side.terminals.get(&self.cwd, cx);
            }
        }
        cx.notify();
    }

    /// Asks the session for the files it changed. Only a visible Review tab
    /// reads and diffs them; every other tab needs just the paths for its badge.
    pub(crate) fn refresh_review(&mut self, cx: &mut Context<Self>) {
        let session_id = self.session_id.clone();
        if !begin_changes_request(&mut self.side.changes_pending, &session_id) {
            return;
        }
        let with_diffs = self.side.open && self.side.tab == SideTab::Review;
        let cwd = self.cwd.clone();
        let (reply, rx) = oneshot::channel();
        self.session.send(Command::Changes(reply));
        cx.spawn(async move |this, cx| {
            let files = rx.await;
            let computed = files.ok().map(|files| {
                cx.background_executor()
                    .spawn(async move { changes(&files, &cwd, with_diffs) })
            });
            let computed = match computed {
                Some(task) => Some(task.await),
                None => None,
            };
            let _ = this.update(cx, |this, cx| {
                finish_changes_request(&mut this.side.changes_pending, &session_id);
                if this.session_id != session_id {
                    // The old session's answer may be the event that frees a
                    // visible Review for the current one to load.
                    if this.side.changes_pending.is_none()
                        && this.side.open
                        && this.side.tab == SideTab::Review
                    {
                        this.refresh_review(cx);
                    }
                    return;
                }
                let Some(computed) = computed else { return };
                // Review may have been hidden while the patches were computed.
                // Keep only their paths then, rather than building unused views.
                let build_diffs = with_diffs && this.side.open && this.side.tab == SideTab::Review;
                this.side.changes = computed
                    .into_iter()
                    .map(|change| {
                        if !build_diffs {
                            return Change {
                                path: change.path,
                                diff: None,
                                note: String::new(),
                            };
                        }
                        let diff = change
                            .patch
                            .as_deref()
                            .and_then(|patch| DiffView::new(patch, true, cx));
                        let note = if diff.is_some() {
                            String::new()
                        } else if change.note.is_empty() {
                            "unchanged".into()
                        } else {
                            change.note
                        };
                        Change {
                            path: change.path,
                            diff,
                            note,
                        }
                    })
                    .collect();
                cx.notify();
                // A tab switch during a paths-only refresh still needs diffs.
                if this.side.open && this.side.tab == SideTab::Review && !build_diffs {
                    this.refresh_review(cx);
                }
            });
        })
        .detach();
    }

    /// Reads the project's files, unless they were read for this folder
    /// (or `again`).
    pub(crate) fn load_tree(&mut self, again: bool, cx: &mut Context<Self>) {
        if !again && self.side.tree_root.as_deref() == Some(self.cwd.as_path()) {
            return;
        }
        let root = self.cwd.clone();
        let task = cx
            .background_executor()
            .spawn(async move { tools::project_files(&root, MAX_FILES) });
        let root = self.cwd.clone();
        cx.spawn(async move |this, cx| {
            let (files, more) = task.await;
            let tree = build_tree(&files);
            let _ = this.update(cx, |this, cx| {
                if this.cwd == root {
                    this.side.tree = tree;
                    this.side.tree_truncated = more;
                    this.side.tree_root = Some(root);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Keeps Tasks current while it shows: the list is read again when the
    /// session says its tasks changed (a burst counts once), not on a timer.
    /// New output only matters for the tasks that are open, and is read at
    /// most once a second.
    fn watch_tasks(&mut self, cx: &mut Context<Self>) {
        let mut changes = self.session.tasks_changes();
        let mut output = self.session.tasks_output_changes();
        self.refresh_tasks(cx);
        self.side._poll = Some(cx.spawn(async move |this, cx| {
            while changes.changed().await.is_ok() {
                // Let a burst of changes gather, and take them all.
                cx.background_executor()
                    .timer(Duration::from_millis(150))
                    .await;
                changes.borrow_and_update();
                if this.update(cx, |this, cx| this.refresh_tasks(cx)).is_err() {
                    break;
                }
            }
        }));
        self.side._poll_output = Some(cx.spawn(async move |this, cx| {
            while output.changed().await.is_ok() {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                output.borrow_and_update();
                let alive = this.update(cx, |this, cx| {
                    if !this.side.open_tasks.is_empty() {
                        this.refresh_task_outputs(cx);
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        }));
    }

    /// Reads the task list, and the output of the open tasks; redraws only
    /// if something is different.
    ///
    /// `AGENTEX_DEBUG_TASKS=1` prints what each read sees, with the session
    /// it belongs to: what the panel gets, against what the session holds.
    fn refresh_tasks(&mut self, cx: &mut Context<Self>) {
        let tasks = self.session.tasks();
        if std::env::var_os("AGENTEX_DEBUG_TASKS").is_some() {
            let list: Vec<String> = tasks
                .iter()
                .map(|t| {
                    format!(
                        "{} {:?} running={} parent={:?}{}",
                        t.id,
                        t.kind,
                        t.running,
                        t.parent.as_ref().map(|p| p.id.as_str()),
                        if t.model.is_empty() {
                            String::new()
                        } else {
                            format!(" model={}", t.model)
                        }
                    )
                })
                .collect();
            agentex_core::debug_tasks!(
                "session {} lists {}: {}",
                self.session_id,
                tasks.len(),
                list.join("; ")
            );
        }
        let changed = tasks != self.side.tasks;
        self.name_task_models(&tasks);
        self.side.tasks = tasks;
        self.tick_tasks(cx);
        if self.refresh_task_outputs_quiet() || changed {
            cx.notify();
        }
    }

    /// Works out how the models of the list's tasks are named, again from
    /// scratch: the provider or the catalog they are named with may have
    /// changed since the list was read.
    fn refresh_task_models(&mut self) {
        let tasks = std::mem::take(&mut self.side.tasks);
        self.name_task_models(&tasks);
        self.side.tasks = tasks;
    }

    /// Works out how the models the list shows are named. Done with the list,
    /// not while a row is drawn: naming one may read a catalog.
    fn name_task_models(&mut self, tasks: &[TaskInfo]) {
        let mut names = std::collections::HashMap::new();
        for t in tasks {
            if t.model.is_empty() || names.contains_key(&t.model) {
                continue;
            }
            let name = model_display_name(&self.provider, &t.model);
            names.insert(t.model.clone(), name);
        }
        if names != self.side.task_models {
            self.side.task_models = names;
        }
    }

    fn refresh_task_outputs(&mut self, cx: &mut Context<Self>) {
        if self.refresh_task_outputs_quiet() {
            cx.notify();
        }
    }

    /// Reads the output of the open tasks; whether any changed.
    fn refresh_task_outputs_quiet(&mut self) -> bool {
        let outputs: std::collections::HashMap<String, String> = self
            .side
            .open_tasks
            .iter()
            .filter_map(|id| Some((id.clone(), self.session.task_output(id)?)))
            .collect();
        let changed = outputs != self.side.task_outputs;
        self.side.task_outputs = outputs;
        changed
    }

    /// While a task runs and Tasks shows, repaints each second so its
    /// time moves; stops when none does.
    fn tick_tasks(&mut self, cx: &mut Context<Self>) {
        let shows = self.side.open && self.side.tab == SideTab::Tasks;
        let running = self.side.tasks.iter().any(|t| t.running);
        if !(shows && running) {
            self.side._tick = None;
            return;
        }
        if self.side._tick.is_some() {
            return;
        }
        self.side._tick = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let go = this.update(cx, |this, cx| {
                    // A provider or model catalog change renames what a row
                    // shows, without the list itself changing.
                    this.refresh_task_models();
                    let go = this.side.tasks.iter().any(|t| t.running);
                    if go {
                        cx.notify();
                    }
                    go
                });
                if !go.unwrap_or(false) {
                    break;
                }
            }
        }));
    }

    /// Shows `path` (absolute, or relative to the project) in Files.
    pub(crate) fn open_file(&mut self, path: &Path, cx: &mut Context<Self>) {
        let abs = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.cwd.join(path)
        };
        let rel = abs
            .strip_prefix(&self.cwd)
            .map(Path::to_path_buf)
            .unwrap_or_else(|_| abs.clone());
        let text = match std::fs::read(&abs) {
            Ok(bytes) => {
                let cut = bytes.len().min(MAX_PREVIEW_BYTES);
                let mut text = String::from_utf8_lossy(&bytes[..cut]).to_string();
                if bytes.len() > cut {
                    text.push_str("\n… (rest not shown)");
                }
                fenced(&abs, &text)
            }
            Err(e) => format!("Could not read {}: {e}", abs.display()),
        };
        // Its folders open, so the tree shows where it is.
        let mut dir = rel.parent();
        while let Some(d) = dir.filter(|d| !d.as_os_str().is_empty()) {
            self.side.open_dirs.insert(d.to_path_buf());
            dir = d.parent();
        }
        let view = cx.new(|cx| TextViewState::markdown(&text, cx));
        self.side.preview = Some((rel, view));
        self.show_side_tab(SideTab::Files, cx);
    }

    /// Ctrl+`: opens Terminal, or closes the pane when it shows.
    pub(crate) fn toggle_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.side.open && self.side.tab == SideTab::Terminal {
            self.toggle_side(cx);
        } else {
            self.focus_terminal(window, cx);
        }
    }

    /// Opens Terminal and types into it.
    pub(crate) fn focus_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.side.tab != SideTab::Terminal || !self.side.open {
            self.show_side_tab(SideTab::Terminal, cx);
        }
        let term = self.side.terminals.get(&self.cwd, cx);
        let focus = term.read(cx).focus_handle().clone();
        window.focus(&focus, cx);
    }

    pub(crate) fn resize_side(&mut self, x: Pixels, window: &Window, cx: &mut Context<Self>) {
        let right = window.viewport_size().width - style::PANEL_INSET;
        let width = f32::from(right - x).clamp(SIDE_MIN, SIDE_MAX);
        self.side.width = px(width);
        cx.notify();
    }

    /// The pane: its tab bar, then the tab.
    pub(crate) fn render_side(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        width: Option<Pixels>,
    ) -> impl IntoElement {
        let p = style::palette(cx);
        let tab = self.side.tab;
        let body = match tab {
            SideTab::Review => self.render_review(&p, cx).into_any_element(),
            SideTab::Files => self.render_files(&p, cx).into_any_element(),
            SideTab::Tasks => self.render_tasks(&p, cx).into_any_element(),
            SideTab::Issues => self.render_issues(&p, window, cx).into_any_element(),
            SideTab::Terminal => self.side.terminals.get(&self.cwd, cx).into_any_element(),
        };
        let expanded = self.side.expanded;
        let width = width.unwrap_or(self.side.width);
        // Room for every tab's name next to its icon.
        let wide = expanded || width >= px(560.);
        v_flex()
            .h_full()
            .min_w_0()
            .map(|pane| {
                if expanded {
                    pane.flex_1()
                } else {
                    pane.w(width).flex_none()
                }
            })
            .border_l_1()
            .border_color(p.border)
            .child(
                h_flex()
                    .h(px(40.))
                    .flex_none()
                    .px_2()
                    .gap_1()
                    .border_b_1()
                    .border_color(p.border)
                    .children(SideTab::ALL.map(|t| {
                        let count = match t {
                            SideTab::Review => self.side.changes.len(),
                            SideTab::Tasks => self.side.tasks.iter().filter(|t| t.running).count(),
                            SideTab::Files | SideTab::Issues | SideTab::Terminal => 0,
                        };
                        Button::new(("side-tab", t as usize))
                            .ghost()
                            .small()
                            .icon(t.icon())
                            .map(|b| {
                                // Narrow: only the open tab says its name.
                                let name = t == tab || wide;
                                match (name, count) {
                                    (true, 0) => b.label(t.label()),
                                    (true, n) => b.label(format!("{} {n}", t.label())),
                                    (false, 0) => b,
                                    (false, n) => b.label(n.to_string()),
                                }
                            })
                            .when(t != tab && !wide, |b| b.tooltip(t.label()))
                            .when(t == tab, |b| b.bg(p.selected))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.show_side_tab(t, cx);
                                if t == SideTab::Terminal {
                                    this.focus_terminal(window, cx);
                                }
                            }))
                    }))
                    .child(div().flex_1())
                    .child(
                        sidebar::icon_button(
                            "side-expand",
                            if expanded {
                                IconName::Minimize
                            } else {
                                IconName::Maximize
                            },
                            if expanded { "Restore" } else { "Expand" },
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.side.expanded = !this.side.expanded;
                            cx.notify();
                        })),
                    )
                    .child(
                        sidebar::icon_button("side-close", IconName::Close, "Close (⌘J)")
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_side(cx))),
                    ),
            )
            .child(div().flex_1().min_h_0().child(body))
    }

    fn render_review(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let empty = self.side.changes.is_empty();
        let (added, removed) = self
            .side
            .changes
            .iter()
            .fold((0, 0), |(a, r), c| match &c.diff {
                Some(d) => (a + d.added, r + d.removed),
                None => (a, r),
            });
        div().id("review").size_full().overflow_y_scroll().child(
            v_flex()
                .p_3()
                .gap_1()
                .text_sm()
                .child(
                    h_flex()
                        .pb_1()
                        .gap_2()
                        .text_xs()
                        .text_color(p.muted)
                        .child(if empty {
                            "No files changed in this session yet".to_string()
                        } else {
                            format!(
                                "{} file{} changed",
                                self.side.changes.len(),
                                if self.side.changes.len() == 1 {
                                    ""
                                } else {
                                    "s"
                                }
                            )
                        })
                        .when(!empty, |row| {
                            row.child(
                                div()
                                    .text_color(cx.theme().success)
                                    .child(format!("+{added}")),
                            )
                            .child(
                                div()
                                    .text_color(cx.theme().danger)
                                    .child(format!("−{removed}")),
                            )
                        })
                        .child(div().flex_1())
                        .child(
                            sidebar::icon_button("review-refresh", IconName::RefreshCw, "Refresh")
                                .on_click(cx.listener(|this, _, _, cx| this.refresh_review(cx))),
                        ),
                )
                .children(self.side.changes.iter().enumerate().map(|(i, c)| {
                    let open = self.side.open_changes.contains(&c.path);
                    let key = c.path.clone();
                    let file = c.path.clone();
                    v_flex()
                        .gap_1()
                        .child(
                            h_flex()
                                .id(("change", i))
                                .gap_2()
                                .px_2()
                                .py_1()
                                .rounded(px(8.))
                                .cursor_pointer()
                                .hover(|r| r.bg(p.hover))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if !this.side.open_changes.remove(&key) {
                                        this.side.open_changes.insert(key.clone());
                                    }
                                    cx.notify();
                                }))
                                .child(
                                    Icon::new(if open {
                                        IconName::ChevronDown
                                    } else {
                                        IconName::ChevronRight
                                    })
                                    .xsmall()
                                    .text_color(p.faint),
                                )
                                .child(div().flex_1().min_w_0().truncate().child(c.path.clone()))
                                .map(|row| match &c.diff {
                                    Some(d) => row
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(cx.theme().success)
                                                .child(format!("+{}", d.added)),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(cx.theme().danger)
                                                .child(format!("−{}", d.removed)),
                                        ),
                                    None => row.child(
                                        div().text_xs().text_color(p.faint).child(c.note.clone()),
                                    ),
                                })
                                .child(
                                    Button::new(("open-change", i))
                                        .ghost()
                                        .xsmall()
                                        .icon(Lucide::FileCode)
                                        .tooltip("Open in Files")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.open_file(Path::new(&file), cx)
                                        })),
                                ),
                        )
                        .when_some(c.diff.as_ref().filter(|_| open), |col, d| {
                            col.child(d.render(cx))
                        })
                })),
        )
    }

    fn render_files(&self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        if let Some((path, view)) = &self.side.preview {
            return v_flex()
                .size_full()
                .child(
                    h_flex()
                        .flex_none()
                        .px_2()
                        .py_1()
                        .gap_1()
                        .border_b_1()
                        .border_color(p.border)
                        .child(
                            sidebar::icon_button(
                                "preview-back",
                                IconName::ArrowLeft,
                                "Back to files",
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.side.preview = None;
                                cx.notify();
                            })),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_sm()
                                .child(path.display().to_string()),
                        ),
                )
                .child(
                    div()
                        .id("file-preview")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .px_3()
                        .child(TextView::new(view).selectable(true)),
                )
                .into_any_element();
        }
        let rows = visible_rows(&self.side.tree, &self.side.open_dirs, MAX_TREE_ROWS);
        let loading = self.side.tree_root.as_deref() != Some(self.cwd.as_path());
        div()
            .id("files")
            .size_full()
            .overflow_y_scroll()
            .child(
                v_flex()
                    .p_2()
                    .text_sm()
                    .when(loading, |list| {
                        list.child(div().p_2().text_xs().text_color(p.muted).child("Loading…"))
                    })
                    .children(rows.into_iter().enumerate().map(
                        |(i, (path, name, depth, is_dir))| {
                            let open = is_dir && self.side.open_dirs.contains(&path);
                            let icon = if !is_dir {
                                IconName::File
                            } else if open {
                                IconName::FolderOpen
                            } else {
                                IconName::Folder
                            };
                            h_flex()
                                .id(("file-row", i))
                                .gap_1p5()
                                .py_0p5()
                                .pr_2()
                                .pl(px(8. + 14. * depth as f32))
                                .rounded(px(6.))
                                .cursor_pointer()
                                .hover(|r| r.bg(p.hover))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if is_dir {
                                        if !this.side.open_dirs.remove(&path) {
                                            this.side.open_dirs.insert(path.clone());
                                        }
                                        cx.notify();
                                    } else {
                                        this.open_file(&path, cx);
                                    }
                                }))
                                .child(Icon::new(icon).small().text_color(p.muted))
                                .child(div().min_w_0().truncate().child(name))
                        },
                    ))
                    .when(self.side.tree_truncated, |list| {
                        list.child(
                            div()
                                .p_2()
                                .text_xs()
                                .text_color(p.faint)
                                .child(format!("Only the first {MAX_FILES} files are listed")),
                        )
                    }),
            )
            .into_any_element()
    }

    fn render_tasks(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let tasks = &self.side.tasks;
        if tasks.is_empty() {
            return div()
                .id("tasks")
                .size_full()
                .child(
                    v_flex()
                        .size_full()
                        .items_center()
                        .justify_center()
                        .gap_2()
                        .px_6()
                        .text_center()
                        .child(Icon::new(Lucide::ListTodo).size_6().text_color(p.faint))
                        .child(div().text_sm().child("Nothing is running"))
                        .child(div().text_xs().text_color(p.faint).child(
                            "Agents and subagents, background shells and workflow runs \
                             show up here while they work, with the shells an agent \
                             started nested under it. Finished ones stay for a while.",
                        )),
                )
                .into_any_element();
        }
        let (running, failed, done) = task_groups(tasks);
        let hidden = done.len().saturating_sub(DONE_SHOWN);
        let shown_done = if self.side.older_tasks {
            done.len()
        } else {
            done.len().min(DONE_SHOWN)
        };
        let header = |label: &str, n: usize| {
            h_flex()
                .h(px(28.))
                .px_2()
                .gap_1p5()
                .text_xs()
                .text_color(p.faint)
                .child(label.to_string())
                .child(n.to_string())
        };
        let mut list = v_flex().p_2().gap_0p5().text_sm();
        let mut row_ix = 0;
        let mut sections = 0;
        if !running.is_empty() {
            list = list.child(header("Running", grouped_task_count(&running)));
            sections += 1;
            for g in &running {
                list = list.child(self.task_row(
                    &tasks[g.root],
                    0,
                    row_ix,
                    from_title(tasks, g),
                    p,
                    cx,
                ));
                row_ix += 1;
                for &(i, depth) in &g.children {
                    list = list.child(self.task_row(&tasks[i], depth, row_ix, None, p, cx));
                    row_ix += 1;
                }
            }
        }
        if !failed.is_empty() {
            list = list.child(
                header("Failed", grouped_task_count(&failed)).when(sections > 0, |h| h.mt_2()),
            );
            sections += 1;
            for g in &failed {
                list = list.child(self.task_row(&tasks[g.root], 0, row_ix, None, p, cx));
                row_ix += 1;
                for &(i, depth) in &g.children {
                    list = list.child(self.task_row(&tasks[i], depth, row_ix, None, p, cx));
                    row_ix += 1;
                }
            }
        }
        if !done.is_empty() {
            let shown = &done[..shown_done];
            list = list
                .child(header("Done", grouped_task_count(shown)).when(sections > 0, |h| h.mt_2()));
            for g in shown {
                list = list.child(self.task_row(&tasks[g.root], 0, row_ix, None, p, cx));
                row_ix += 1;
                for &(i, depth) in &g.children {
                    list = list.child(self.task_row(&tasks[i], depth, row_ix, None, p, cx));
                    row_ix += 1;
                }
            }
            if hidden > 0 {
                let label = if self.side.older_tasks {
                    "Hide older".to_string()
                } else {
                    format!("Show {hidden} older")
                };
                list = list.child(
                    h_flex()
                        .id("older-tasks")
                        .h(px(28.))
                        .px_2()
                        .gap_1p5()
                        .rounded_lg()
                        .cursor_pointer()
                        .text_xs()
                        .text_color(p.faint)
                        .hover(|r| r.bg(p.hover).text_color(p.muted))
                        .child(
                            Icon::new(if self.side.older_tasks {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            })
                            .xsmall(),
                        )
                        .child(label)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.side.older_tasks = !this.side.older_tasks;
                            cx.notify();
                        })),
                );
            }
        }
        div()
            .id("tasks")
            .size_full()
            .overflow_y_scroll()
            .child(list)
            .into_any_element()
    }

    /// One task: its status/kind icon and title, a line saying what it is, and
    /// how long it ran; a running one has a Stop. `depth` 1 sits under the
    /// agent above it.
    fn task_row(
        &self,
        t: &TaskInfo,
        depth: usize,
        ix: usize,
        from: Option<&str>,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mono = cx.theme().mono_font_family.clone();
        let open = self.side.open_tasks.contains(&t.id);
        let (id, stop_id) = (t.id.clone(), t.id.clone());
        // An agent of this session has a transcript to open; any other task
        // opens its output here.
        let transcript = t.kind == TaskKind::Agent && self.views.agents.contains_key(&t.id);
        let expands = !transcript && matches!(t.kind, TaskKind::Agent | TaskKind::Shell);
        // The line under the title: a shell's command, an agent's role, type
        // and model, and where a row listed on its own comes from.
        let detail: Option<(String, bool)> = match t.kind {
            TaskKind::Shell => {
                let mut bits = Vec::new();
                if let Some(from) = from {
                    bits.push(format!("from {from}"));
                }
                if !t.command.is_empty() {
                    bits.push(t.command.clone());
                }
                // Monospace reads as a command only when it is one.
                (!bits.is_empty()).then(|| (bits.join(" · "), from.is_none()))
            }
            TaskKind::Agent => {
                let mut bits = Vec::new();
                if let Some(from) = from {
                    bits.push(format!("from {from}"));
                }
                if !t.agent_type.is_empty() {
                    bits.push(subagents::role_label(&t.agent_type));
                }
                if !t.model.is_empty() {
                    bits.push(
                        self.side
                            .task_models
                            .get(&t.model)
                            .cloned()
                            .unwrap_or_else(|| format_model_id(&t.model)),
                    );
                }
                // An agent in a worktree of its own: the branch its work is on.
                if !t.branch.is_empty() {
                    bits.push(t.branch.clone());
                }
                (!bits.is_empty()).then(|| (bits.join(" · "), false))
            }
            TaskKind::Workflow => Some(("Workflow".into(), false)),
        };
        let (label, tone) = if t.running {
            (task_time(t), p.faint)
        } else if t.failed() {
            let what = if t.status.starts_with("exit") {
                t.status.clone()
            } else {
                "Failed".into()
            };
            (format!("{what} · {}", task_time(t)), p.danger)
        } else if t.stopped() {
            (format!("Stopped · {}", task_time(t)), p.faint)
        } else {
            (task_time(t), p.faint)
        };
        let shell_title = t.kind == TaskKind::Shell && t.command.is_empty();
        let title = if t.title.is_empty() {
            t.kind.label().to_string()
        } else {
            t.title.lines().next().unwrap_or("").to_string()
        };
        let row = h_flex()
            .id(("task", ix))
            .h(px(48.))
            .py_2()
            .pl(px(8. + 18. * depth as f32))
            .pr_1()
            .gap_2()
            .rounded_lg()
            .cursor_pointer()
            .hover(|r| r.bg(p.hover))
            .when(open, |r| r.bg(p.hover))
            .when(transcript, |row| {
                row.tooltip(|window, cx| Tooltip::new("Open this agent").build(window, cx))
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                if transcript {
                    return this.open_agent(&id, window, cx);
                }
                if !expands {
                    return;
                }
                if !this.side.open_tasks.remove(&id) {
                    this.side.open_tasks.insert(id.clone());
                    this.side
                        .task_outputs
                        .extend(this.session.task_output(&id).map(|out| (id.clone(), out)));
                } else {
                    this.side.task_outputs.remove(&id);
                }
                cx.notify();
            }))
            .child(task_icon(t, p))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .truncate()
                            .when(shell_title, |d| d.font_family(mono.clone()).text_xs())
                            .when(!t.running, |d| d.text_color(p.muted))
                            .child(title),
                    )
                    .when_some(detail, |col, (text, code)| {
                        col.child(
                            div()
                                .truncate()
                                .text_xs()
                                .text_color(p.faint)
                                .when(code, |d| d.font_family(mono.clone()))
                                .child(text),
                        )
                    }),
            )
            .child(div().flex_none().text_xs().text_color(tone).child(label))
            .when(t.running, |row| {
                row.child(
                    Button::new(("stop-task", ix))
                        .ghost()
                        .xsmall()
                        .child(div().size(px(10.)).rounded(px(2.)).bg(p.muted))
                        .tooltip("Stop")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.session.stop_task(&stop_id);
                            this.refresh_tasks(cx);
                        })),
                )
            });
        v_flex()
            .gap_1()
            .child(row)
            .when(open && expands, |col| {
                let out = self.side.task_outputs.get(&t.id);
                let text = match out {
                    Some(out) if !out.trim().is_empty() => transcript::last_lines(out, 40),
                    // Nothing yet is only true while it runs.
                    _ if t.running => "Waiting for output…".to_string(),
                    _ => "No output".to_string(),
                };
                let empty = out.is_none_or(|o| o.trim().is_empty());
                col.child(
                    div().pl(px(8. + 18. * (depth + 1) as f32)).child(
                        div()
                            .id(("task-output", ix))
                            .max_h(px(320.))
                            .overflow_y_scroll()
                            .px_3()
                            .py_2()
                            .rounded_lg()
                            .bg(p.surface)
                            .text_xs()
                            .font_family(mono)
                            .text_color(if empty { p.faint } else { p.muted })
                            .child(text),
                    ),
                )
            })
            .into_any_element()
    }
}

/// A changed path and, when Review was visible, its patch computed off the UI
/// thread. `DiffView`s are GPUI objects and are built from these afterwards.
struct ComputedChange {
    path: String,
    patch: Option<String>,
    note: String,
}

/// The changed files, diffed against what is on disk now only when `with_diffs`.
fn changes(files: &[FileSnapshot], cwd: &Path, with_diffs: bool) -> Vec<ComputedChange> {
    files
        .iter()
        .map(|f| {
            let path = tools::display_path(cwd, &f.path.to_string_lossy());
            if !with_diffs {
                return ComputedChange {
                    path,
                    patch: None,
                    note: String::new(),
                };
            }
            let (patch, note) = match &f.before {
                Before::Unavailable(why) => (None, format!("not kept: {why}")),
                before => {
                    let now = std::fs::read_to_string(&f.path).unwrap_or_default();
                    let old = match before {
                        Before::Content(c) => c.as_str(),
                        _ => "",
                    };
                    (Some(diff::unified(&path, old, &now)), String::new())
                }
            };
            ComputedChange { path, patch, note }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};

    use agentex_core::tasks::{TaskInfo, TaskKind, TaskParent};

    use super::{build_tree, fenced, task_groups, visible_rows};

    fn task(id: &str, kind: TaskKind, running: bool, parent: Option<&str>) -> TaskInfo {
        TaskInfo {
            id: id.into(),
            kind,
            running,
            started_ms: 1000,
            ended_ms: if running { 0 } else { 2000 },
            parent: parent.map(|p| TaskParent {
                id: p.into(),
                title: p.into(),
            }),
            ..TaskInfo::default()
        }
    }

    #[test]
    fn changes_requests_are_per_session_and_stale_replies_do_not_clear_newer_ones() {
        let mut pending = None;
        assert!(super::begin_changes_request(&mut pending, "one"));
        assert!(!super::begin_changes_request(&mut pending, "one"));
        assert_eq!(pending.as_deref(), Some("one"));

        // Switching conversations does not wait for the old session's turn.
        assert!(super::begin_changes_request(&mut pending, "two"));
        assert_eq!(pending.as_deref(), Some("two"));
        super::finish_changes_request(&mut pending, "one");
        assert_eq!(pending.as_deref(), Some("two"));

        // Either a reply or a dropped reply channel releases its own request.
        super::finish_changes_request(&mut pending, "two");
        assert_eq!(pending, None);
        assert!(super::begin_changes_request(&mut pending, "two"));
    }

    /// The rows a group draws: its root and its children, by index.
    fn rows(gs: &[super::Group]) -> Vec<(usize, Vec<usize>)> {
        gs.iter()
            .map(|g| (g.root, g.children.iter().map(|&(i, _)| i).collect()))
            .collect()
    }

    #[test]
    fn groups_put_running_first_and_children_under_their_agent() {
        let mut old = task("old", TaskKind::Agent, false, None);
        old.ended_ms = 3000;
        let tasks = vec![
            task("done-shell", TaskKind::Shell, false, None),
            old,
            task("ag", TaskKind::Agent, true, None),
            task("sh", TaskKind::Shell, true, Some("ag")),
            // The agent ended, its shell goes on.
            task("fin", TaskKind::Agent, false, None),
            task("fin-sh", TaskKind::Shell, true, Some("fin")),
            task("orphan", TaskKind::Shell, false, Some("gone")),
        ];
        let (running, failed, done) = task_groups(&tasks);
        assert_eq!(rows(&running), [(2, vec![3]), (5, vec![])]);
        assert!(failed.is_empty());
        // Newest end first; the ended agent is Done with its real status,
        // and the shell it left running is Running on its own.
        assert_eq!(
            rows(&done),
            [(1, vec![]), (0, vec![]), (4, vec![]), (6, vec![])]
        );
        assert_eq!(running[1].from, Some(4));
        assert_eq!(running[0].from, None);
        // The rows a header counts are the rows it draws.
        assert_eq!(super::grouped_task_count(&running), 3);
        assert_eq!(super::grouped_task_count(&done), 4);
    }

    #[test]
    fn an_agents_own_running_work_stays_under_it_with_its_depth() {
        let tasks = vec![
            task("ag", TaskKind::Agent, true, None),
            task("sh", TaskKind::Shell, true, Some("ag")),
            task("inner", TaskKind::Shell, true, Some("sh")),
            task("done", TaskKind::Shell, false, Some("ag")),
        ];
        let (running, failed, done) = task_groups(&tasks);
        assert!(failed.is_empty() && done.is_empty());
        // A shell of a shell sits one deeper, and the ended one stays under
        // the agent that started it.
        assert_eq!(rows(&running), [(0, vec![1, 2, 3])]);
        assert_eq!(running[0].children, [(1, 1), (2, 2), (3, 1)]);
    }

    #[test]
    fn a_running_shell_of_an_ended_agent_is_listed_on_its_own() {
        let mut agent = task("ag", TaskKind::Agent, false, None);
        agent.title = "Look at the logs".into();
        let tasks = vec![
            agent,
            task("sh", TaskKind::Shell, true, Some("ag")),
            task("other", TaskKind::Shell, true, Some("ag")),
        ];
        let (running, failed, done) = task_groups(&tasks);
        assert!(failed.is_empty());
        // Both go on their own: neither is under an agent that runs.
        assert_eq!(rows(&running), [(1, vec![]), (2, vec![])]);
        assert_eq!(
            super::from_title(&tasks, &running[0]),
            Some("Look at the logs")
        );
        assert_eq!(running[1].from, Some(0));
        // The agent itself is done, not running with work it left behind.
        assert_eq!(rows(&done), [(0, vec![])]);
    }

    #[test]
    fn failed_groups_are_separate_from_done() {
        let mut failed = task("failed", TaskKind::Shell, false, None);
        failed.status = "exit 1".into();
        let mut failed_agent = task("agent", TaskKind::Agent, false, None);
        failed_agent.ended_ms = 4000;
        let mut failed_child = task("child", TaskKind::Shell, false, Some("agent"));
        failed_child.status = "exit 2".into();
        let tasks = vec![
            task("done", TaskKind::Workflow, false, None),
            failed,
            failed_agent,
            failed_child,
        ];
        let (running, failed, done) = task_groups(&tasks);
        assert!(running.is_empty());
        assert_eq!(failed.iter().map(|g| g.root).collect::<Vec<_>>(), [2, 1]);
        assert_eq!(failed[0].children, [(3, 1)]);
        assert_eq!(done.iter().map(|g| g.root).collect::<Vec<_>>(), [0]);
        assert_eq!(super::grouped_task_count(&failed), 3);
        assert_eq!(super::grouped_task_count(&done), 1);
    }

    #[test]
    fn tree_lists_folders_first_and_opens_on_demand() {
        let files: Vec<PathBuf> = ["README.md", "src/main.rs", "src/ui/a.rs", "Cargo.toml"]
            .iter()
            .map(PathBuf::from)
            .collect();
        let tree = build_tree(&files);
        let names = |open: &HashSet<PathBuf>| -> Vec<(String, usize)> {
            visible_rows(&tree, open, 100)
                .into_iter()
                .map(|(_, n, d, _)| (n, d))
                .collect()
        };
        let closed = names(&HashSet::new());
        assert_eq!(
            closed,
            [
                ("src".into(), 0),
                ("Cargo.toml".into(), 0),
                ("README.md".into(), 0)
            ]
        );
        let open: HashSet<PathBuf> = [PathBuf::from("src"), PathBuf::from("src/ui")].into();
        assert_eq!(
            names(&open),
            [
                ("src".into(), 0),
                ("ui".into(), 1),
                ("a.rs".into(), 2),
                ("main.rs".into(), 1),
                ("Cargo.toml".into(), 0),
                ("README.md".into(), 0)
            ]
        );
        assert_eq!(visible_rows(&tree, &open, 2).len(), 2);
    }

    #[test]
    fn fences_outlast_backticks_in_the_text() {
        assert_eq!(
            fenced(Path::new("a.rs"), "fn x() {}"),
            "```rust\nfn x() {}\n```"
        );
        assert_eq!(
            fenced(Path::new("README.md"), "```sh\nls\n```"),
            "````markdown\n```sh\nls\n```\n````"
        );
    }
}
