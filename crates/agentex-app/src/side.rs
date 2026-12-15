//! The side pane on the right of the conversation: Files (the project tree
//! and a preview), Terminal (the user's shell), Tasks (background shells,
//! agents and workflow runs), Issues (the project's GitHub issues) and
//! Notifications. An icon rail on the window's right edge, shown whether
//! the pane is open or not, picks the tab; the open tab's key, the pane's
//! close button and ⌘J close it.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use agentex_core::model_name::{format_model_id, model_display_name};
use agentex_core::tasks::{TaskInfo, TaskKind};

use super::*;

use crate::icons::Lucide;
use crate::style::{IconSize, Palette, TypeExt};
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
    Files,
    Terminal,
    Tasks,
    Issues,
    Notifications,
}

impl SideTab {
    /// The rail's groups, top to bottom, a hairline between them: the
    /// project's own files and shell, then the work around it.
    /// Notifications is pinned to the rail's foot.
    const RAIL: [&[SideTab]; 2] = [
        &[SideTab::Files, SideTab::Terminal],
        &[SideTab::Tasks, SideTab::Issues],
    ];

    fn icon(self) -> Lucide {
        match self {
            Self::Files => Lucide::FolderClosed,
            Self::Tasks => Lucide::ListTodo,
            Self::Issues => Lucide::CircleDot,
            Self::Terminal => Lucide::Terminal,
            Self::Notifications => Lucide::Bell,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Files => "Files",
            Self::Tasks => "Tasks",
            Self::Issues => "Issues",
            Self::Terminal => "Terminal",
            Self::Notifications => "Notifications",
        }
    }
}

/// Dragging the pane's left edge.
#[derive(Clone)]
pub(crate) struct SideResize;

/// The drawer's key context: Esc in it closes it.
pub(crate) const SIDE_CONTEXT: &str = "SidePane";

/// What Esc does while the drawer has the keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EscInDrawer {
    /// Stops the running turn, as Esc does anywhere else in the app.
    Stop,
    Close,
}

/// A running turn comes first: Esc stops it, and the drawer stays.
pub(crate) fn esc_in_drawer(running: bool) -> EscInDrawer {
    if running {
        EscInDrawer::Stop
    } else {
        EscInDrawer::Close
    }
}

/// Narrowest the drawer gets beside the conversation.
const DRAWER_MIN: f32 = 180.;

/// Where the drawer sits in a main panel `panel` wide.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum DrawerFit {
    /// `pane` wide at the panel's right; the conversation and its composer
    /// lay out in the `conversation` left of it, uncovered.
    Beside { pane: f32, conversation: f32 },
    /// Over the whole panel: expanded, or no room left for the composer
    /// beside it.
    Over,
}

/// The drawer `requested` wide, narrowed only as far as the conversation
/// beside it needs for the composer with icons only
/// ([`composer::ICONS_ONLY_MIN`]): the drawer keeps its width before the
/// composer keeps its labels. When even its narrowest leaves less, it
/// covers the panel rather than part of the composer.
pub(crate) fn drawer_fit(panel: f32, requested: f32, expanded: bool) -> DrawerFit {
    if expanded {
        return DrawerFit::Over;
    }
    if panel - DRAWER_MIN < composer::ICONS_ONLY_MIN {
        return DrawerFit::Over;
    }
    let pane = requested.clamp(DRAWER_MIN, panel - composer::ICONS_ONLY_MIN);
    DrawerFit::Beside {
        pane,
        conversation: panel - pane,
    }
}

/// How much of the main panel's right side the drawer covers, which the
/// chat's header and conversation leave free: the drawer's width beside
/// them; nothing when it covers the whole panel (they are hidden) or is
/// closed.
pub(crate) fn covered_width(fit: Option<DrawerFit>) -> f32 {
    match fit {
        Some(DrawerFit::Beside { pane, .. }) => pane,
        _ => 0.,
    }
}

/// Whether the drawer's header must clear the window's traffic lights: it
/// reaches the window's left edge when it covers the whole panel and the
/// sidebar is closed.
pub(crate) fn drawer_under_traffic_lights(over: bool, sidebar_open: bool) -> bool {
    over && !sidebar_open
}

/// Whether one of `tasks` runs.
pub(crate) fn any_running(tasks: &[TaskInfo]) -> bool {
    tasks.iter().any(|t| t.running)
}

pub(crate) struct SidePane {
    pub(crate) open: bool,
    pub(crate) tab: SideTab,
    pub(crate) width: Pixels,
    /// Fills the main panel, hiding the conversation.
    pub(crate) expanded: bool,
    /// The project's files, as children per folder ("" is the root).
    pub(crate) tree: BTreeMap<PathBuf, Vec<(String, bool)>>,
    /// The folder `tree` was read from, and whether files were left out.
    pub(crate) tree_root: Option<PathBuf>,
    pub(crate) tree_truncated: bool,
    /// Files in `tree`, for the header.
    pub(crate) tree_files: usize,
    pub(crate) open_dirs: HashSet<PathBuf>,
    /// The file shown in Files, relative to the project, and its view.
    pub(crate) preview: Option<(PathBuf, Entity<TextViewState>)>,
    pub(crate) tasks: Vec<TaskInfo>,
    /// Whether one of the open session's tasks runs, for the rail's dot:
    /// kept current whatever tab shows (see `watch_running_tasks`), unlike
    /// `tasks`, which is read only while Tasks shows.
    pub(crate) tasks_running: bool,
    /// Keeps `tasks_running` current: waits on the open session's task
    /// changes, without reading any output.
    pub(crate) _running_watch: Option<Task<()>>,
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
            tab: SideTab::Files,
            width: SIDE_WIDTH,
            expanded: false,
            tree: BTreeMap::new(),
            tree_root: None,
            tree_truncated: false,
            tree_files: 0,
            open_dirs: HashSet::new(),
            preview: None,
            tasks: Vec::new(),
            tasks_running: false,
            _running_watch: None,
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
        return crate::sidebar::working_mark(p);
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

impl AgentexApp {
    pub(crate) fn toggle_side(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.side.open {
            self.close_side(window, cx);
        } else {
            self.show_side_tab(self.side.tab, cx);
            // Over the whole panel it hides the composer: take the keys, so
            // typing can't go to a prompt nobody sees.
            if self.drawer_fit(window) == Some(DrawerFit::Over) {
                window.focus(&self.side_focus, cx);
            }
        }
    }

    /// Closes the pane, however it is closed (Esc, its X, its rail key,
    /// ⌘J, Ctrl+`).
    pub(crate) fn close_side(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.release_side_focus(window, cx);
        self.side.open = false;
        self.side._poll = None;
        self.side._poll_output = None;
        self.side._tick = None;
        cx.notify();
    }

    /// Before the pane goes from the screen (closed, or hidden by
    /// Settings): if it had the keys, they go back to the composer, not
    /// nowhere (an unmounted pane would leave ⌘J, ⌘B and typing dead).
    pub(crate) fn release_side_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.side_focus.contains_focused(window, cx) {
            self.focus_home(window, cx);
        }
    }

    /// Opens the pane on `tab`, loading what it shows.
    pub(crate) fn show_side_tab(&mut self, tab: SideTab, cx: &mut Context<Self>) {
        self.side.open = true;
        self.side.tab = tab;
        self.side._poll = None;
        self.side._poll_output = None;
        self.side._tick = None;
        match tab {
            SideTab::Files => self.load_tree(false, cx),
            SideTab::Tasks => self.watch_tasks(cx),
            SideTab::Issues => self.load_issues(false, cx),
            SideTab::Terminal => {
                self.side.terminals.get(&self.cwd, cx);
            }
            SideTab::Notifications => {}
        }
        cx.notify();
    }

    /// A click on a rail key: the open tab's key closes the pane, any other
    /// opens the pane on its tab (leaving Settings, which hides the pane).
    pub(crate) fn pick_side_tab(
        &mut self,
        tab: SideTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.settings.take().is_some() {
            self.inbox.mark_read(&self.session_id);
        } else if self.side.open && self.side.tab == tab {
            self.close_side(window, cx);
            return;
        }
        // Asked before the tab changes: the shell, once off screen, still
        // counts as inside the drawer until the next frame.
        let from_terminal = self.terminal_focused(window, cx);
        self.show_side_tab(tab, cx);
        if tab == SideTab::Terminal {
            self.focus_terminal(window, cx);
        } else if from_terminal || !self.side_focus.contains_focused(window, cx) {
            // Settings or the shell may have held the keys; leaving them
            // must not leave the keys on a view that is gone.
            window.focus(&self.side_focus, cx);
        }
    }

    /// Whether one of the shells has the keys.
    pub(crate) fn terminal_focused(&self, window: &Window, cx: &App) -> bool {
        self.side.terminals.any_focused(window, cx)
    }

    /// Each frame: a shell that has the keys while Terminal is not on the
    /// screen (another tab opened it from elsewhere, e.g. a file link)
    /// hands them to the drawer, or to the composer when the drawer is
    /// gone, so Esc and typing still land somewhere.
    pub(crate) fn keep_keys_off_hidden_terminal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let shows = self.side.open && self.settings.is_none();
        if (shows && self.side.tab == SideTab::Terminal) || !self.terminal_focused(window, cx) {
            return;
        }
        if shows {
            window.focus(&self.side_focus, cx);
        } else if self.settings.is_some() {
            window.focus(&self.root_focus, cx);
        } else {
            self.focus_home(window, cx);
        }
    }

    /// Where the keys go back to when what held them leaves: a waiting
    /// permission, question or plan card first (its Enter/Esc/y/n answer
    /// it), else the composer.
    pub(crate) fn focus_home(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.pending.is_empty() || self.questions.is_some() || self.plan.is_some() {
            window.focus(&self.permission_focus, cx);
        } else {
            self.input.update(cx, |s, cx| s.focus(window, cx));
        }
    }

    /// Run every frame: the keys always sit on something the user can see.
    /// Settings open: the window holds them unless Settings has them. A
    /// drawer over the whole panel takes them from the composer it hides.
    /// Otherwise keys left on the window (Settings just closed by any path,
    /// or a click on something that takes no keys) or nowhere go home
    /// ([`Self::focus_home`]).
    pub(crate) fn keep_keys_on_screen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input_focused = self.input.read(cx).focus_handle(cx).is_focused(window);
        let nowhere = window.focused(cx).is_none();
        if self.settings.is_some() {
            if nowhere || input_focused || self.side_focus.contains_focused(window, cx) {
                window.focus(&self.root_focus, cx);
            }
            return;
        }
        if self.drawer_fit(window) == Some(DrawerFit::Over) {
            if self.permission_focus.is_focused(window) {
                // A card holding the keys must be seen.
                self.close_side(window, cx);
            } else if nowhere || input_focused || self.root_focus.is_focused(window) {
                window.focus(&self.side_focus, cx);
            }
            return;
        }
        if nowhere || self.root_focus.is_focused(window) {
            self.focus_home(window, cx);
        }
    }

    /// Keeps the rail's running-tasks dot current whatever tab shows: waits
    /// on the open session's task changes (a burst counts once) and asks
    /// only whether one runs. Started again for each conversation opened.
    pub(crate) fn watch_running_tasks(&mut self, cx: &mut Context<Self>) {
        let session = self.session.clone();
        let id = self.session_id.clone();
        let mut changes = session.tasks_changes();
        self.side.tasks_running = any_running(&session.tasks());
        self.side._running_watch = Some(cx.spawn(async move |this, cx| {
            while changes.changed().await.is_ok() {
                cx.background_executor()
                    .timer(Duration::from_millis(150))
                    .await;
                changes.borrow_and_update();
                let running = any_running(&session.tasks());
                let alive = this.update(cx, |this, cx| {
                    if this.session_id == id && this.side.tasks_running != running {
                        this.side.tasks_running = running;
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        }));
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
                    this.side.tree_files = files.len();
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
        self.side.tasks_running = any_running(&tasks);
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
            self.close_side(window, cx);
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
        let right = window.viewport_size().width - style::RAIL_WIDTH;
        let width = f32::from(right - x).clamp(SIDE_MIN, SIDE_MAX);
        self.side.width = px(width);
        cx.notify();
    }

    /// What the header says next to the open tab's title: how many tasks
    /// run, how many files or issues there are, which folder the shell is in.
    fn side_meta(&self) -> Option<String> {
        match self.side.tab {
            SideTab::Files => {
                (self.side.tree_root.as_deref() == Some(self.cwd.as_path())).then(|| {
                    let n = self.side.tree_files;
                    let more = if self.side.tree_truncated { "+" } else { "" };
                    format!("{n}{more} {}", if n == 1 { "file" } else { "files" })
                })
            }
            SideTab::Terminal => Some(sidebar::folder_name(&self.cwd)),
            SideTab::Tasks => {
                let n = self.side.tasks.iter().filter(|t| t.running).count();
                (n > 0).then(|| format!("{n} running"))
            }
            SideTab::Issues => {
                let is = &self.side.issues;
                (!is.loading && is.error.is_none() && is.repo.is_some()).then(|| {
                    let state = match is.state {
                        issues::IssueState::Open => "open",
                        issues::IssueState::Closed => "closed",
                    };
                    format!("{} {state}", is.total)
                })
            }
            SideTab::Notifications => {
                let (waiting, unread) = self.notification_counts();
                if waiting > 0 {
                    Some(format!("{waiting} need you"))
                } else {
                    (unread > 0).then(|| format!("{unread} unread"))
                }
            }
        }
    }

    /// The pane: a drawer over the main panel, from its right edge, with a
    /// header (the open tab's title) and the tab; `width` wide, or over the
    /// whole panel when `None`. The conversation lays out beside it; a
    /// click outside leaves it open. The rail that picks the tab is
    /// [`Self::render_rail`], outside the main panel.
    pub(crate) fn render_side(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        width: Option<Pixels>,
    ) -> impl IntoElement {
        let p = style::palette(cx);
        let tab = self.side.tab;
        let body = match tab {
            SideTab::Files => self.render_files(&p, cx).into_any_element(),
            SideTab::Tasks => self.render_tasks(&p, cx).into_any_element(),
            SideTab::Issues => self.render_issues(&p, window, cx).into_any_element(),
            SideTab::Terminal => self.side.terminals.get(&self.cwd, cx).into_any_element(),
            SideTab::Notifications => self.render_notifications(&p, cx),
        };
        let expanded = self.side.expanded;
        let slide = width.unwrap_or(self.side.width);
        let clear_lights = drawer_under_traffic_lights(width.is_none(), self.sidebar_open);
        // As tall as the chat's header beside it, so their lines meet.
        let header = h_flex()
            .h(style::HEADER_HEIGHT)
            .flex_none()
            .pl_3()
            .when(clear_lights, |h| h.pl(style::TRAFFIC_LIGHTS))
            .pr_2()
            .gap_2()
            .border_b_1()
            .border_color(p.hairline)
            .child(
                div()
                    .id("side-title")
                    .flex_none()
                    .type_style(style::TITLE)
                    .text_color(p.ink)
                    .child(tab.label())
                    .tooltip(move |window, cx| {
                        Tooltip::new(if expanded {
                            "Double-click to restore"
                        } else {
                            "Double-click to expand"
                        })
                        .build(window, cx)
                    })
                    // Fills the main panel, or gives the conversation back.
                    .on_click(cx.listener(|this, ev: &ClickEvent, _, cx| {
                        if ev.click_count() == 2 {
                            this.side.expanded = !this.side.expanded;
                            cx.notify();
                        }
                    })),
            )
            .children(self.side_meta().map(|meta| {
                div()
                    .min_w_0()
                    .truncate()
                    .type_style(style::CAPTION)
                    .text_color(p.faint)
                    .child(meta)
            }))
            .child(div().flex_1())
            .child(
                sidebar::icon_button("side-close", IconName::Close, "Close (⌘J)")
                    .on_click(cx.listener(|this, _, window, cx| this.close_side(window, cx))),
            );
        let focus = self.side_focus.clone();
        v_flex()
            .id("side-drawer")
            .key_context(SIDE_CONTEXT)
            .track_focus(&focus)
            .on_action(cx.listener(|this, _: &CloseSidePane, window, cx| {
                match esc_in_drawer(this.running) {
                    // On to the app's Esc binding, as before the drawer.
                    EscInDrawer::Stop => cx.propagate(),
                    EscInDrawer::Close => this.close_side(window, cx),
                }
            }))
            // A click inside takes the keys (so Esc closes it), unless a
            // field or the shell in it just took them.
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    if !this.side_focus.contains_focused(window, cx) {
                        window.focus(&this.side_focus, cx);
                    }
                }),
            )
            .occlude()
            .absolute()
            .top_0()
            .bottom_0()
            .right_0()
            .map(|d| match width {
                Some(width) => d.w(width),
                None => d.left_0(),
            })
            // All four: the panel's radius doesn't clip it.
            .rounded(style::RADIUS_LG)
            .bg(p.overlay)
            .shadow(p.overlay_shadow())
            .child(header)
            .child(div().flex_1().min_h_0().child(body))
            .when(width.is_some(), |d| {
                // Its left edge drags its width.
                d.child(
                    div()
                        .id("side-resize")
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left(px(-3.))
                        .w(px(6.))
                        .cursor_col_resize()
                        .on_drag(SideResize, |_, _, _, cx| cx.new(|_| sidebar::NoDragImage)),
                )
            })
            // Slides in from the right as it opens; closing is instant.
            .with_animation(
                "side-drawer-in",
                Animation::new(Duration::from_millis(150)).with_easing(ease_out_quint()),
                move |d, t| d.right(-(slide * (1. - t))),
            )
    }

    /// The icon rail on the window's right edge, on the canvas beside the
    /// main panel, shown whether the pane is open or not: the tabs in
    /// their groups, Notifications pinned to the foot. A key is `selected`
    /// with an ink icon only while its tab shows.
    pub(crate) fn render_rail(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = style::palette(cx);
        let shown = (self.side.open && self.settings.is_none()).then_some(self.side.tab);
        let running = self.side.tasks_running;
        let (waiting, unread) = self.notification_counts();
        let mut keys = Vec::new();
        for (group, tabs) in SideTab::RAIL.iter().enumerate() {
            if group > 0 {
                keys.push(
                    div()
                        .w(px(16.))
                        .h(px(1.))
                        .my_1()
                        .bg(p.hairline)
                        .into_any_element(),
                );
            }
            for &t in *tabs {
                let dot = (t == SideTab::Tasks && running).then_some(p.muted);
                keys.push(rail_button(t, shown == Some(t), dot, &p, cx));
            }
        }
        // Needs you: a still ember dot; else unread notices: a muted one.
        let bell_dot = if waiting > 0 {
            Some(p.ember)
        } else {
            (unread > 0).then_some(p.muted)
        };
        let bell = SideTab::Notifications;
        v_flex()
            .w(style::RAIL_WIDTH)
            .h_full()
            .flex_none()
            .items_center()
            // The first key lines up with the header's buttons.
            .pt(style::PANEL_INSET + (style::HEADER_HEIGHT - style::ICON_BUTTON) / 2.)
            .pb(style::PANEL_INSET + px(10.))
            .gap_1()
            .children(keys)
            .child(div().flex_1())
            .child(rail_button(bell, shown == Some(bell), bell_dot, &p, cx))
            .into_any_element()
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
                        .border_color(p.hairline)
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
                                .child(Icon::new(icon).medium().text_color(p.muted))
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
                            "Background shells, and Claude Code's subagents and workflow \
                             runs, show up here while they work, with the shells an agent \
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
                            .small(),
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
        // An agent or a shell opens its output here.
        let expands = matches!(t.kind, TaskKind::Agent | TaskKind::Shell);
        // The line under the title: a shell's command, an agent's type and
        // model, and where a row listed on its own comes from.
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
                    bits.push(t.agent_type.clone());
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
            .on_click(cx.listener(move |this, _, _, cx| {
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
                            .bg(p.sunken)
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

/// A tab's key in the rail: a 28px ghost icon button, `selected` with an
/// ink icon while its tab shows, and a small dot in `dot`'s colour: muted
/// while something runs there or is unread, ember when a task needs you.
fn rail_button(
    tab: SideTab,
    active: bool,
    dot: Option<Hsla>,
    p: &Palette,
    cx: &mut Context<AgentexApp>,
) -> AnyElement {
    let name = tab.label();
    div()
        .id(("side-tab", tab as usize))
        .relative()
        .size(px(28.))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded(style::RADIUS_MD)
        .cursor_pointer()
        .text_color(if active { p.ink } else { p.muted })
        .when(active, |b| b.bg(p.selected))
        .when(!active, |b| b.hover(|b| b.bg(p.hover).text_color(p.ink)))
        .child(Icon::new(tab.icon()).medium())
        .when_some(dot, |b, color| {
            b.child(
                div()
                    .absolute()
                    .top(px(4.))
                    .right(px(4.))
                    .size(px(6.))
                    .rounded_full()
                    .bg(color),
            )
        })
        .tooltip(move |window, cx| Tooltip::new(name).build(window, cx))
        .on_click(cx.listener(move |this, _, window, cx| this.pick_side_tab(tab, window, cx)))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};

    use agentex_core::tasks::{TaskInfo, TaskKind, TaskParent};

    use super::{
        DrawerFit, EscInDrawer, any_running, build_tree, covered_width, drawer_fit,
        drawer_under_traffic_lights, esc_in_drawer, fenced, task_groups, visible_rows,
    };
    use crate::composer::ICONS_ONLY_MIN;

    #[test]
    fn esc_in_the_drawer_stops_a_running_turn_before_closing() {
        assert_eq!(esc_in_drawer(true), EscInDrawer::Stop);
        assert_eq!(esc_in_drawer(false), EscInDrawer::Close);
    }

    #[test]
    fn a_wide_panel_keeps_the_requested_drawer_width() {
        assert_eq!(
            drawer_fit(1000., 420., false),
            DrawerFit::Beside {
                pane: 420.,
                conversation: 580.
            }
        );
    }

    #[test]
    fn the_drawer_never_covers_the_composer() {
        // From the 720px window minimum with a wide sidebar to a wide window.
        for panel in (200..=1400).step_by(10).map(|w| w as f32) {
            for requested in [180., 280., 420., 700., 1000.] {
                match drawer_fit(panel, requested, false) {
                    DrawerFit::Beside { pane, conversation } => {
                        assert!((pane + conversation - panel).abs() < 0.01);
                        assert!(pane >= 180., "{panel}/{requested}: {pane}");
                        assert!(pane <= requested.max(180.), "{panel}/{requested}: {pane}");
                        assert!(
                            conversation >= ICONS_ONLY_MIN,
                            "{panel}/{requested}: {conversation}"
                        );
                        // It keeps its width while the composer fits with icons.
                        if panel - requested >= ICONS_ONLY_MIN {
                            assert!(pane >= requested.max(180.) - 0.01, "{panel}/{requested}");
                        }
                    }
                    DrawerFit::Over => {
                        assert!(panel - 180. < ICONS_ONLY_MIN, "{panel}/{requested}")
                    }
                }
            }
        }
    }

    #[test]
    fn a_narrow_panel_gives_the_composer_icons_then_the_whole_panel() {
        // A 1000px window with the sidebar open: 1000 - 268 - 44.
        assert_eq!(
            drawer_fit(688., 420., false),
            DrawerFit::Beside {
                pane: 408.,
                conversation: 280.
            }
        );
        assert_eq!(
            drawer_fit(560., 420., false),
            DrawerFit::Beside {
                pane: 280.,
                conversation: 280.
            }
        );
        assert_eq!(drawer_fit(400., 420., false), DrawerFit::Over);
        assert_eq!(drawer_fit(1400., 420., true), DrawerFit::Over);
    }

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

    #[test]
    fn the_header_leaves_room_for_the_drawer_beside_it() {
        // Beside the conversation, the header and the conversation keep
        // clear of the drawer's width.
        let fit = drawer_fit(1000., 300., false);
        assert_eq!(covered_width(Some(fit)), 300.);
        // Over the whole panel they are hidden; closed, nothing is covered.
        assert_eq!(covered_width(Some(drawer_fit(1000., 300., true))), 0.);
        assert_eq!(covered_width(None), 0.);
    }

    #[test]
    fn a_full_panel_drawer_clears_the_traffic_lights_without_the_sidebar() {
        assert!(drawer_under_traffic_lights(true, false));
        assert!(!drawer_under_traffic_lights(true, true));
        assert!(!drawer_under_traffic_lights(false, false));
        assert!(!drawer_under_traffic_lights(false, true));
    }

    #[test]
    fn the_rail_dot_follows_any_running_task() {
        assert!(!any_running(&[]));
        let done = task("a", TaskKind::Shell, false, None);
        assert!(!any_running(std::slice::from_ref(&done)));
        let child = task("b", TaskKind::Agent, true, Some("a"));
        assert!(any_running(&[done, child]));
    }
}
