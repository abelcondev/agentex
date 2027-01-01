//! The side pane on the right of the conversation: Files (the project tree
//! and a preview), Terminal (the user's shell), Issues (the project's GitHub
//! issues) and Notifications. An icon rail on the window's right edge, shown
//! whether the pane is open or not, picks the tab; the open tab's key, the
//! pane's close button and ⌘J close it.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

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
    Issues,
    Notifications,
}

impl SideTab {
    /// The rail's groups, top to bottom, a hairline between them: the
    /// project's own files and shell, then the work around it.
    /// Notifications is pinned to the rail's foot.
    const RAIL: [&[SideTab]; 2] = [&[SideTab::Files, SideTab::Terminal], &[SideTab::Issues]];

    fn icon(self) -> Lucide {
        match self {
            Self::Files => Lucide::FolderClosed,
            Self::Issues => Lucide::CircleDot,
            Self::Terminal => Lucide::Terminal,
            Self::Notifications => Lucide::Bell,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Files => "Files",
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
        // The other tabs show the open project.
        if self.no_project() && tab != SideTab::Notifications {
            self.side.open = false;
            cx.notify();
            return;
        }
        self.side.open = true;
        self.side.tab = tab;
        match tab {
            SideTab::Files => self.load_tree(false, cx),
            SideTab::Issues => self.load_issues(false, cx),
            SideTab::Terminal => {
                let cwd = self.conv().cwd.clone();
                self.side.terminals.get(&cwd, cx);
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
            let id = self.conv().session_id.clone();
            self.notifications.mark_open_read(&id, false);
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
    /// permission or question card first (its Enter/Esc/y/n answer
    /// it), else the composer.
    pub(crate) fn focus_home(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.conv().has_card() {
            window.focus(&self.permission_focus, cx);
        } else if self.no_project() {
            window.focus(&self.root_focus, cx);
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
        if self.no_project() {
            // No composer and no card; the drawer only if it still shows.
            let gone = input_focused
                || self.permission_focus.is_focused(window)
                || (!self.side.open && self.side_focus.contains_focused(window, cx));
            if nowhere || gone {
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

    /// Reads the project's files, unless they were read for this folder
    /// (or `again`).
    pub(crate) fn load_tree(&mut self, again: bool, cx: &mut Context<Self>) {
        if !again && self.side.tree_root.as_deref() == Some(self.conv().cwd.as_path()) {
            return;
        }
        let root = self.conv().cwd.clone();
        let task = cx
            .background_executor()
            .spawn(async move { tools::project_files(&root, MAX_FILES) });
        let root = self.conv().cwd.clone();
        cx.spawn(async move |this, cx| {
            let (files, more) = task.await;
            let tree = build_tree(&files);
            let _ = this.update(cx, |this, cx| {
                if this.conv().cwd == root {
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

    /// Shows `path` (absolute, or relative to the project) in Files.
    pub(crate) fn open_file(&mut self, path: &Path, window: &mut Window, cx: &mut Context<Self>) {
        let abs = self.conv().cwd.join(path);
        if images::is_image_path(path) {
            self.open_image_file(abs, window, cx);
            return;
        }
        let rel = abs
            .strip_prefix(&self.conv().cwd)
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
        let view = cx.new(|cx| crate::prose::view(&text, cx));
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
        if self.no_project() {
            return;
        }
        if self.side.tab != SideTab::Terminal || !self.side.open {
            self.show_side_tab(SideTab::Terminal, cx);
        }
        let cwd = self.conv().cwd.clone();
        let term = self.side.terminals.get(&cwd, cx);
        let focus = term.read(cx).focus_handle().clone();
        window.focus(&focus, cx);
    }

    pub(crate) fn resize_side(&mut self, x: Pixels, window: &Window, cx: &mut Context<Self>) {
        let right = window.viewport_size().width - style::RAIL_WIDTH;
        let width = f32::from(right - x).clamp(SIDE_MIN, SIDE_MAX);
        self.side.width = px(width);
        cx.notify();
    }

    /// What the header says next to the open tab's title: how many files or issues there are, which folder the shell is in.
    fn side_meta(&self) -> Option<String> {
        match self.side.tab {
            SideTab::Files => (self.side.tree_root.as_deref() == Some(self.conv().cwd.as_path()))
                .then(|| {
                    let n = self.side.tree_files;
                    let more = if self.side.tree_truncated { "+" } else { "" };
                    format!("{n}{more} {}", if n == 1 { "file" } else { "files" })
                }),
            SideTab::Terminal => Some(sidebar::folder_name(&self.conv().cwd)),
            SideTab::Issues => self.side.issues.meta(),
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
            SideTab::Issues => self.render_issues(&p, window, cx).into_any_element(),
            SideTab::Terminal => {
                let cwd = self.conv().cwd.clone();
                self.side.terminals.get(&cwd, cx).into_any_element()
            }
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
                match esc_in_drawer(this.conv().running) {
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
                let off = self.no_project() && t != SideTab::Notifications;
                keys.push(rail_button(t, shown == Some(t), off, None, &p, cx));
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
            .child(rail_button(
                bell,
                shown == Some(bell),
                false,
                bell_dot,
                &p,
                cx,
            ))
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
        let loading = self.side.tree_root.as_deref() != Some(self.conv().cwd.as_path());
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
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    if is_dir {
                                        if !this.side.open_dirs.remove(&path) {
                                            this.side.open_dirs.insert(path.clone());
                                        }
                                        cx.notify();
                                    } else {
                                        this.open_file(&path, window, cx);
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
}

/// A tab's key in the rail: a 28px ghost icon button, `selected` with an
/// ink icon while its tab shows, and a small dot in `dot`'s colour: muted
/// for unread notifications, ember when a task needs you. `off` is a tab that
/// needs an open project while there is none.
fn rail_button(
    tab: SideTab,
    active: bool,
    off: bool,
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
        .text_color(if active { p.ink } else { p.muted })
        .when(off, |b| b.opacity(0.4))
        .when(!off, |b| b.cursor_pointer())
        .when(active, |b| b.bg(p.selected))
        .when(!active && !off, |b| {
            b.hover(|b| b.bg(p.hover).text_color(p.ink))
        })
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
        .when(!off, |b| {
            b.on_click(cx.listener(move |this, _, window, cx| this.pick_side_tab(tab, window, cx)))
        })
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};

    use super::{
        DrawerFit, EscInDrawer, SideTab, build_tree, covered_width, drawer_fit,
        drawer_under_traffic_lights, esc_in_drawer, fenced, visible_rows,
    };
    use crate::composer::ICONS_ONLY_MIN;

    #[gpui_kit::test]
    fn file_clicks_resolve_in_the_chat_folder(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::component::{Root, WindowExt as _};
        let (fixture, cx) = crate::draft::tests::Fixture::open(cx);
        cx.update(|window, cx| {
            window.replace_root(cx, |window, cx| Root::new(fixture.app.clone(), window, cx));
        });
        fixture.app.update_in(cx, |app, window, cx| {
            let cwd = app.conv().cwd.clone();
            let image = cwd.join("sample.png");
            assert!(crate::transcript::file_image(&image, 120, 80).is_none());
            std::fs::write(&image, b"not an image").unwrap();
            assert!(crate::transcript::file_image(&image, 120, 80).is_none());
            image::RgbaImage::new(2, 2).save(&image).unwrap();
            assert!(crate::transcript::file_image(&image, 120, 80).is_some());
            app.open_file(Path::new("sample.png"), window, cx);
            assert!(!app.side.open);
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert!(window.has_active_dialog(cx));
            window.close_dialog(cx);
        });
        fixture.app.update_in(cx, |app, window, cx| {
            std::fs::write(app.conv().cwd.join("notes.txt"), "text").unwrap();
            app.open_file(Path::new("notes.txt"), window, cx);
            assert!(app.side.open && app.side.tab == SideTab::Files);
            assert_eq!(app.side.preview.as_ref().unwrap().0, Path::new("notes.txt"));
        });
    }

    #[test]
    fn the_rail_has_the_panes_tabs_and_no_activity() {
        let labels: Vec<&str> = SideTab::RAIL
            .iter()
            .flat_map(|group| group.iter())
            .chain([&SideTab::Notifications])
            .map(|tab| tab.label())
            .collect();
        assert_eq!(labels, ["Files", "Terminal", "Issues", "Notifications"]);
    }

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
}
