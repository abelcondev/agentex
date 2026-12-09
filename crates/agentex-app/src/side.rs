//! The side pane on the right of the conversation, toggled from the
//! header or with ⌘J: Review (the files the session changed, with their
//! diffs), Files (the project tree and a preview), Tasks (background
//! shells, agents and workflow runs), Issues (the project's GitHub issues)
//! and Terminal (the user's shell).

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use agentex_core::checkpoint::{Before, FileSnapshot};
use agentex_core::tasks::{TaskInfo, TaskKind};

use super::*;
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
    Review,
    Files,
    Tasks,
    Issues,
    Terminal,
}

impl SideTab {
    const ALL: [SideTab; 5] = [
        SideTab::Review,
        SideTab::Files,
        SideTab::Tasks,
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
    /// Tasks whose output is open.
    pub(crate) open_tasks: HashSet<String>,
    /// The output of the tasks that are open, read when they change.
    pub(crate) task_outputs: std::collections::HashMap<String, String>,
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
            tab: SideTab::Review,
            width: SIDE_WIDTH,
            expanded: false,
            changes: Vec::new(),
            open_changes: HashSet::new(),
            tree: BTreeMap::new(),
            tree_root: None,
            tree_truncated: false,
            open_dirs: HashSet::new(),
            preview: None,
            tasks: Vec::new(),
            open_tasks: HashSet::new(),
            task_outputs: Default::default(),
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

/// "Running · 12s", "exit 0 · 3m".
fn task_status(t: &TaskInfo) -> String {
    let secs = session::now_ms().saturating_sub(t.started_ms) / 1000;
    let age = if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else {
        format!("{}h", secs / 3600)
    };
    if t.running {
        format!("Running · {age}")
    } else {
        format!("{} · {age}", t.status)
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

    /// Asks the session for the files it changed and diffs each against
    /// what is on disk now. The answer comes when no turn is running.
    pub(crate) fn refresh_review(&mut self, cx: &mut Context<Self>) {
        let (reply, rx) = oneshot::channel();
        self.session.send(Command::Changes(reply));
        let session_id = self.session_id.clone();
        cx.spawn(async move |this, cx| {
            let Ok(files) = rx.await else { return };
            let _ = this.update(cx, |this, cx| {
                if this.session_id == session_id {
                    this.side.changes = changes(&files, &this.cwd, cx);
                    cx.notify();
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
    fn refresh_tasks(&mut self, cx: &mut Context<Self>) {
        let tasks = self.session.tasks();
        let changed = tasks != self.side.tasks;
        self.side.tasks = tasks;
        self.tick_tasks(cx);
        if self.refresh_task_outputs_quiet() || changed {
            cx.notify();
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
        // Room for every tab's name next to its icon.
        let wide = expanded || self.side.width >= px(560.);
        v_flex()
            .h_full()
            .min_w_0()
            .map(|pane| {
                if expanded {
                    pane.flex_1()
                } else {
                    pane.w(self.side.width).flex_none()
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
        let mono = cx.theme().mono_font_family.clone();
        div().id("tasks").size_full().overflow_y_scroll().child(
            v_flex()
                .p_3()
                .gap_1()
                .text_sm()
                .when(self.side.tasks.is_empty(), |list| {
                    list.child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child("No background shells, agents or workflows in this session"),
                    )
                })
                .children(self.side.tasks.iter().enumerate().map(|(i, t)| {
                    let open = self.side.open_tasks.contains(&t.id);
                    let (id, stop_id) = (t.id.clone(), t.id.clone());
                    // An agent of this session has a transcript to open.
                    let transcript =
                        t.kind == TaskKind::Agent && self.views.agents.contains_key(&t.id);
                    let icon = match t.kind {
                        TaskKind::Shell => Lucide::Terminal,
                        TaskKind::Agent => Lucide::Sparkles,
                        TaskKind::Workflow => Lucide::GitBranch,
                    };
                    // Under its agent's row, or says whose it is.
                    let nested = t
                        .parent
                        .as_ref()
                        .is_some_and(|q| self.side.tasks.iter().any(|o| o.id == q.id));
                    let owner = t
                        .parent
                        .as_ref()
                        .filter(|_| !nested)
                        .map(|q| format!(" · in \u{201c}{}\u{201d}", q.title))
                        .unwrap_or_default();
                    v_flex()
                        .gap_1()
                        .when(nested, |col| col.pl_6())
                        .child(
                            h_flex()
                                .id(("task", i))
                                .gap_2()
                                .px_2()
                                .py_1()
                                .rounded(px(8.))
                                .cursor_pointer()
                                .hover(|r| r.bg(p.hover))
                                .when(transcript, |row| {
                                    row.tooltip(|window, cx| {
                                        Tooltip::new("Open this agent").build(window, cx)
                                    })
                                })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    if transcript {
                                        return this.open_agent(&id, window, cx);
                                    }
                                    if !this.side.open_tasks.remove(&id) {
                                        this.side.open_tasks.insert(id.clone());
                                        this.side.task_outputs.extend(
                                            this.session
                                                .task_output(&id)
                                                .map(|out| (id.clone(), out)),
                                        );
                                    } else {
                                        this.side.task_outputs.remove(&id);
                                    }
                                    cx.notify();
                                }))
                                .child(Icon::new(icon).small().text_color(if t.running {
                                    p.text
                                } else {
                                    p.faint
                                }))
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .child(
                                            div()
                                                .truncate()
                                                .when(t.kind == TaskKind::Shell, |d| {
                                                    d.font_family(mono.clone()).text_xs()
                                                })
                                                .child(t.title.clone()),
                                        )
                                        .child(div().text_xs().text_color(p.faint).child(format!(
                                            "{} · {}{owner}",
                                            t.kind.label(),
                                            task_status(t)
                                        ))),
                                )
                                .when(t.running, |row| {
                                    row.child(
                                        Button::new(("stop-task", i))
                                            .ghost()
                                            .xsmall()
                                            .icon(Icon::new(IconName::Square).size_3())
                                            .tooltip("Stop")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.session.stop_task(&stop_id);
                                                this.refresh_tasks(cx);
                                            })),
                                    )
                                }),
                        )
                        .when(open && t.kind == TaskKind::Shell, |col| {
                            col.child(
                                div()
                                    .id(("task-output", i))
                                    .max_h(px(320.))
                                    .overflow_y_scroll()
                                    .px_3()
                                    .py_2()
                                    .rounded(px(8.))
                                    .bg(p.raised)
                                    .text_xs()
                                    .font_family(mono.clone())
                                    .text_color(p.muted)
                                    .child(match self.side.task_outputs.get(&t.id) {
                                        Some(out) if !out.is_empty() => {
                                            transcript::last_lines(out, 40)
                                        }
                                        _ => "(no output yet)".to_string(),
                                    }),
                            )
                        })
                })),
        )
    }
}

/// The changed files, diffed against what is on disk now.
fn changes(files: &[FileSnapshot], cwd: &Path, cx: &mut App) -> Vec<Change> {
    files
        .iter()
        .map(|f| {
            let path = tools::display_path(cwd, &f.path.to_string_lossy());
            let now = std::fs::read_to_string(&f.path).unwrap_or_default();
            let (diff, note) = match &f.before {
                Before::Unavailable(why) => (None, format!("not kept: {why}")),
                before => {
                    let old = match before {
                        Before::Content(c) => c.as_str(),
                        _ => "",
                    };
                    let patch = diff::unified(&path, old, &now);
                    match DiffView::new(&patch, true, cx) {
                        Some(d) => (Some(d), String::new()),
                        None => (None, "unchanged".into()),
                    }
                }
            };
            Change { path, diff, note }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};

    use super::{build_tree, fenced, visible_rows};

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
