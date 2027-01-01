//! macOS-style Ctrl+Tab project switcher: quick-tap toggles the two most
//! recently used projects, holding Ctrl shows a centered floating panel with
//! horizontal cycling, and committing restores each project's last chat or
//! worktree (falling back to Project chat) without carrying drafts across
//! projects.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::*;
use crate::attention::Status;
use crate::sidebar::{Sections, folder_name, title_of};
use crate::style::{self, Palette, TypeExt};

/// How long Ctrl must remain held after the first Ctrl+Tab before the floating
/// panel appears. A quicker release commits immediately without flashing it.
pub(crate) const HOLD_DELAY: Duration = Duration::from_millis(140);
/// Entrance fade duration for the floating panel.
const PANEL_TRANSITION: Duration = Duration::from_millis(110);
/// Width of one project tile in the switcher row.
const TILE_WIDTH: Pixels = px(108.);
/// Size of one rounded project icon tile.
const ICON_SIZE: Pixels = px(64.);
/// Radius of the floating panel.
const PANEL_RADIUS: Pixels = px(22.);

/// Stable top-to-bottom icon gradients, chosen deterministically per project.
const ICON_GRADIENTS: &[(u32, u32)] = &[
    (0xf2672e, 0xc83e14), // Burnt orange
    (0x1f6bff, 0x0b43cc), // Royal blue
    (0x9b51f6, 0x6c24d6), // Vibrant purple
    (0x15b8b8, 0x0a7f8a), // Teal
    (0xd94b6b, 0x9e2545), // Crimson rose
    (0x22b573, 0x127a4d), // Emerald
    (0x5264f5, 0x3340c2), // Indigo
    (0xe09222, 0xb2660d), // Warm amber
];

/// Remembered destination within a project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ProjectDestination {
    /// The project's local chat (saved or fresh).
    ProjectChat,
    /// An unsaved "New worktree" draft in the project.
    NewWorktree,
    /// A specific chat or worktree session by id.
    Session(String),
}

/// A destination validated against the current workspace catalog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ResolvedDestination {
    ProjectChat,
    NewWorktree,
    Session { id: String, label: String },
}

impl ResolvedDestination {
    pub(crate) fn label(&self) -> &str {
        match self {
            ResolvedDestination::ProjectChat => "Project chat",
            ResolvedDestination::NewWorktree => "New worktree",
            ResolvedDestination::Session { label, .. } => label,
        }
    }
}

/// One project tile snapshotted when the switcher starts cycling.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SwitcherItem {
    pub(crate) project_key: PathBuf,
    pub(crate) project_cwd: PathBuf,
    pub(crate) name: String,
    pub(crate) initial: String,
    pub(crate) gradient_index: usize,
    pub(crate) destination: ResolvedDestination,
    pub(crate) working: bool,
    pub(crate) attention: bool,
}

/// Active cycling state while Ctrl is held.
struct ActiveSwitcher {
    items: Vec<SwitcherItem>,
    selected: usize,
    visible: bool,
    generation: u64,
    _hold_task: Option<Task<()>>,
}

/// Persistent MRU order, per-project last-chat memory, and active overlay state.
#[derive(Default)]
pub(crate) struct ProjectSwitcher {
    /// Canonical project keys, most recently used first.
    mru: Vec<PathBuf>,
    /// Display folder path remembered per project key (for unsaved projects
    /// that currently hold a stashed draft or live conversation).
    project_cwds: HashMap<PathBuf, PathBuf>,
    /// Last active destination remembered per project key.
    last_chat: HashMap<PathBuf, ProjectDestination>,
    /// Present from Ctrl+Tab until Ctrl release, Esc, click, or focus loss.
    active: Option<ActiveSwitcher>,
    /// Horizontal scroll handle for the project tile row.
    scroll: ScrollHandle,
    next_generation: u64,
}

/// Deterministic FNV-1a hash so project icon colors stay stable across runs.
fn stable_hash(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Stable gradient index for a project key.
pub(crate) fn project_gradient_index(key: &Path) -> usize {
    let hash = stable_hash(key.to_string_lossy().as_bytes());
    (hash as usize) % ICON_GRADIENTS.len()
}

/// Stable single-character uppercase initial for a project name.
pub(crate) fn project_initial(name: &str) -> String {
    name.chars()
        .find(|c| c.is_alphanumeric())
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "?".into())
}

impl ProjectSwitcher {
    pub(crate) fn is_active(&self) -> bool {
        self.active.is_some()
    }

    #[cfg(test)]
    pub(crate) fn is_visible(&self) -> bool {
        self.active.as_ref().is_some_and(|s| s.visible)
    }

    #[cfg(test)]
    pub(crate) fn selected_index(&self) -> Option<usize> {
        self.active.as_ref().map(|s| s.selected)
    }

    #[cfg(test)]
    pub(crate) fn items(&self) -> Option<&[SwitcherItem]> {
        self.active.as_ref().map(|s| s.items.as_slice())
    }

    #[cfg(test)]
    pub(crate) fn mru(&self) -> &[PathBuf] {
        &self.mru
    }

    /// Moves `project_key` to the front of MRU order.
    pub(crate) fn touch_project(&mut self, project_key: PathBuf) {
        if self.mru.first() == Some(&project_key) {
            return;
        }
        self.mru.retain(|k| k != &project_key);
        self.mru.insert(0, project_key);
    }

    /// Remembers `destination` as the last chat for `project_key`.
    pub(crate) fn remember_destination(
        &mut self,
        project_key: PathBuf,
        destination: ProjectDestination,
    ) {
        self.last_chat.insert(project_key, destination);
    }

    /// Drops a deleted session id from per-project memory so it falls back cleanly.
    pub(crate) fn forget_session(&mut self, id: &str) {
        self.last_chat
            .retain(|_, dest| !matches!(dest, ProjectDestination::Session(s) if s == id));
    }

    /// Orders `projects` with MRU entries first, followed by any unvisited
    /// projects in their existing catalog order.
    fn order_projects<T>(&self, mut projects: Vec<T>, key_of: impl Fn(&T) -> &Path) -> Vec<T> {
        let mut ordered = Vec::with_capacity(projects.len());
        for key in &self.mru {
            if let Some(pos) = projects
                .iter()
                .position(|item| key_of(item) == key.as_path())
            {
                ordered.push(projects.remove(pos));
            }
        }
        ordered.extend(projects);
        ordered
    }

    /// Cancels an active switcher session without committing.
    pub(crate) fn cancel(&mut self) -> bool {
        self.active.take().is_some()
    }

    /// Steps selection forward or backward while keeping the snapshotted order stable.
    fn step(&mut self, delta: isize) -> bool {
        let Some(active) = &mut self.active else {
            return false;
        };
        let len = active.items.len();
        if len == 0 {
            return false;
        }
        active.selected = (active.selected as isize + delta).rem_euclid(len as isize) as usize;
        active.visible = true;
        active._hold_task = None;
        self.scroll.scroll_to_item(active.selected);
        true
    }

    /// Reveals the floating panel if the same switcher session is still active.
    fn reveal(&mut self, generation: u64) -> bool {
        let Some(active) = &mut self.active else {
            return false;
        };
        if active.generation != generation {
            return false;
        }
        active.visible = true;
        active._hold_task = None;
        self.scroll.scroll_to_item(active.selected);
        true
    }

    /// Takes the currently selected item and closes the switcher.
    fn take_selected(&mut self) -> Option<SwitcherItem> {
        let active = self.active.take()?;
        active.items.into_iter().nth(active.selected)
    }

    /// Takes the item at `index` (e.g. from a mouse click) and closes the switcher.
    fn take_at(&mut self, index: usize) -> Option<SwitcherItem> {
        let active = self.active.take()?;
        active.items.into_iter().nth(index)
    }
}

impl AgentexApp {
    /// Records the currently open project in MRU order and remembers its active
    /// chat (skipping read-only History chats so a live destination is kept).
    pub(crate) fn record_active_project(&mut self) {
        if self.no_project() {
            return;
        }
        let project_key = self.workspace.project_key(&self.conv().cwd);
        let project_cwd = self.workspace.project_cwd(&self.conv().cwd);
        self.project_switcher.touch_project(project_key.clone());
        self.project_switcher
            .project_cwds
            .insert(project_key.clone(), project_cwd);
        if self.is_empty_new_task() {
            let dest = if self.worktree_draft().is_some() {
                ProjectDestination::NewWorktree
            } else {
                ProjectDestination::ProjectChat
            };
            self.project_switcher
                .remember_destination(project_key, dest);
        } else if !self.read_only() {
            let id = self.conv().session_id.clone();
            self.project_switcher
                .remember_destination(project_key, ProjectDestination::Session(id));
        }
    }

    /// Resolves what chat switching to `project_key` will open, plus its label.
    fn resolve_project_destination(
        &self,
        all: &Sections<'_>,
        project_key: &Path,
    ) -> ResolvedDestination {
        let Some(remembered) = self.project_switcher.last_chat.get(project_key) else {
            return ResolvedDestination::ProjectChat;
        };
        match remembered {
            ProjectDestination::ProjectChat => ResolvedDestination::ProjectChat,
            ProjectDestination::NewWorktree => ResolvedDestination::NewWorktree,
            ProjectDestination::Session(id) => {
                // Local chat for this project?
                if all
                    .projects
                    .iter()
                    .find(|p| p.key == project_key)
                    .and_then(|p| p.local)
                    .is_some_and(|m| m.id == *id)
                {
                    return ResolvedDestination::ProjectChat;
                }
                // Active worktree row for this project?
                if let Some(row) = all
                    .worktrees
                    .iter()
                    .filter(|g| g.key == project_key)
                    .flat_map(|g| &g.rows)
                    .find(|r| !r.placeholder && r.meta.id == *id)
                {
                    return ResolvedDestination::Session {
                        id: id.clone(),
                        label: title_of(row.meta),
                    };
                }
                // Live/parked conversation belonging to this project (not in History)?
                if let Some(conv) = self.conversations().find(|c| c.session_id == *id)
                    && self.workspace.project_key(&conv.cwd) == project_key
                    && !self.workspace.archived().contains(id)
                {
                    let is_local = self
                        .workspace
                        .worktrees()
                        .info(&conv.cwd)
                        .is_none_or(|f| f.linked.is_none());
                    if is_local {
                        return ResolvedDestination::ProjectChat;
                    }
                    let label = self
                        .workspace
                        .session(id)
                        .map(title_of)
                        .unwrap_or_else(|| folder_name(&conv.cwd));
                    return ResolvedDestination::Session {
                        id: id.clone(),
                        label,
                    };
                }
                // Missing, deleted, removed worktree, or moved to History -> fall back.
                ResolvedDestination::ProjectChat
            }
        }
    }

    /// Activity (green) and attention (amber) indicators for `project_key`.
    fn project_indicators(&self, all: &Sections<'_>, project_key: &Path) -> (bool, bool) {
        let mut working = false;
        let mut attention = self.project_has_unread(all, project_key);
        let metas = all
            .projects
            .iter()
            .filter(|p| p.key == project_key)
            .filter_map(|p| p.local)
            .chain(
                all.worktrees
                    .iter()
                    .filter(|g| g.key == project_key)
                    .flat_map(|g| g.rows.iter().filter(|r| !r.placeholder).map(|r| r.meta)),
            );
        for meta in metas {
            if let Some(status) = self.status_at(&meta.id, Some(&meta.cwd)) {
                if status == Status::Working {
                    working = true;
                }
                if status.needs_user() {
                    attention = true;
                }
            }
        }
        for conv in self.conversations() {
            if self.workspace.project_key(&conv.cwd) == project_key {
                if conv.busy() || conv.session.working() {
                    working = true;
                }
                if conv.has_card() {
                    attention = true;
                }
            }
        }
        (working, attention)
    }

    /// Snapshots visible projects in MRU order for a new switcher session.
    fn build_switcher_items(&self) -> Vec<SwitcherItem> {
        self.with_all_sections(false, |all| {
            let mut raw: Vec<(PathBuf, PathBuf)> = all
                .projects
                .iter()
                .filter(|row| !self.workspace.project_hidden().contains(&row.key))
                .map(|row| (row.key.clone(), row.cwd.clone()))
                .collect();
            // Keep unsaved MRU projects reachable when they still hold a stashed
            // draft or a live conversation (and aren't hidden).
            for key in &self.project_switcher.mru {
                if raw.iter().any(|(k, _)| k == key)
                    || self.workspace.project_hidden().contains(key)
                {
                    continue;
                }
                let has_unsaved_state = self
                    .drafts
                    .contains_key(&draft::DraftKey::Local(key.clone()))
                    || self
                        .drafts
                        .contains_key(&draft::DraftKey::NewWorktree(key.clone()))
                    || self
                        .conversations()
                        .any(|c| self.workspace.project_key(&c.cwd) == *key);
                if has_unsaved_state
                    && let Some(cwd) = self.project_switcher.project_cwds.get(key)
                    && cwd.is_dir()
                {
                    raw.push((key.clone(), cwd.clone()));
                }
            }
            let ordered = self
                .project_switcher
                .order_projects(raw, |(key, _)| key.as_path());
            ordered
                .into_iter()
                .map(|(project_key, project_cwd)| {
                    let name = folder_name(&project_cwd);
                    let initial = project_initial(&name);
                    let gradient_index = project_gradient_index(&project_key);
                    let destination = self.resolve_project_destination(all, &project_key);
                    let (working, attention) = self.project_indicators(all, &project_key);
                    SwitcherItem {
                        project_key,
                        project_cwd,
                        name,
                        initial,
                        gradient_index,
                        destination,
                        working,
                        attention,
                    }
                })
                .collect()
        })
    }

    /// Starts the switcher on the first Ctrl+Tab / Ctrl+Shift+Tab, or cycles if
    /// already active. Previewing never switches projects or marks chats read.
    pub(crate) fn trigger_project_switcher(&mut self, reverse: bool, cx: &mut Context<Self>) {
        if self.project_switcher.is_active() {
            let delta = if reverse { -1 } else { 1 };
            if self.project_switcher.step(delta) {
                cx.notify();
            }
            return;
        }
        // Make sure the currently open project and its chat are up to date
        // before snapshotting, unless an async session switch is already in
        // flight (in which case MRU was already updated for the pending target).
        if !self.session_io.loading() {
            self.record_active_project();
        }
        let items = self.build_switcher_items();
        if items.is_empty() {
            return;
        }
        // Without an open project the first is already another one.
        let selected = if items.len() == 1 || (self.no_project() && !reverse) {
            0
        } else if reverse {
            items.len() - 1
        } else {
            1
        };
        self.project_switcher.next_generation =
            self.project_switcher.next_generation.wrapping_add(1);
        let generation = self.project_switcher.next_generation;
        let hold_task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(HOLD_DELAY).await;
            let _ = this.update(cx, |this, cx| {
                if this.project_switcher.reveal(generation) {
                    cx.notify();
                }
            });
        });
        self.project_switcher.active = Some(ActiveSwitcher {
            items,
            selected,
            visible: false,
            generation,
            _hold_task: Some(hold_task),
        });
        self.project_switcher.scroll.scroll_to_item(selected);
        cx.notify();
    }

    /// Cancels the switcher without switching projects or marking chats read.
    pub(crate) fn cancel_project_switcher(&mut self, cx: &mut Context<Self>) {
        if self.project_switcher.cancel() {
            cx.notify();
        }
    }

    /// Commits `item`, switching to its project and restoring its destination
    /// without transferring drafts from the project being left.
    fn commit_switcher_item(
        &mut self,
        item: SwitcherItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Save the outgoing project's current destination before leaving,
        // unless an async switch is already in flight.
        if !self.session_io.loading() {
            self.record_active_project();
        }
        let current_project_key = self.workspace.project_key(&self.conv().cwd);
        if item.project_key == current_project_key {
            self.session_io.cancel_open();
            self.project_switcher.touch_project(item.project_key);
            cx.notify();
            return;
        }
        self.return_to_project(item.project_key, item.project_cwd, window, cx);
    }

    /// Opens a project on the chat it was left on, with its own draft.
    pub(crate) fn return_to_project(
        &mut self,
        project_key: PathBuf,
        project_cwd: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.folders.remember(&project_cwd);
        self.unhide_project(&project_cwd, cx);
        // Update MRU immediately so rapid consecutive Ctrl+Tabs toggle cleanly
        // even while an async session load is in flight.
        self.project_switcher.touch_project(project_key.clone());

        // Resolved against current state: something may have changed since it
        // was left, or while previewing.
        let destination = self.with_all_sections(false, |all| {
            self.resolve_project_destination(all, &project_key)
        });
        match destination {
            ResolvedDestination::Session { id, .. } => {
                self.open_from_list(&id, cx);
                self.focus_home(window, cx);
            }
            ResolvedDestination::NewWorktree => {
                // Always stashes the outgoing project's draft under its own key
                // and restores the target project's NewWorktree draft.
                self.new_worktree_task(Some(project_cwd), window, cx);
            }
            ResolvedDestination::ProjectChat => {
                // Unlike `pick_project`, `open_project` never carries an empty
                // NewWorktree draft over to the destination project.
                self.open_project(project_cwd, window, cx);
                self.focus_home(window, cx);
            }
        }
        cx.notify();
    }

    /// Commits the currently highlighted project in the switcher.
    pub(crate) fn commit_project_switcher(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(item) = self.project_switcher.take_selected() {
            self.commit_switcher_item(item, window, cx);
        }
    }

    /// Capture-phase key handler on the window root so Ctrl+Tab and switcher
    /// navigation work consistently regardless of whether the composer,
    /// integrated terminal, settings, or a card has focus.
    pub(crate) fn capture_project_switcher_key(
        &mut self,
        ev: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ks = &ev.keystroke;
        let ctrl_only = ks.modifiers.control && !ks.modifiers.platform && !ks.modifiers.alt;

        if ctrl_only && ks.key == "tab" {
            self.trigger_project_switcher(ks.modifiers.shift, cx);
            cx.stop_propagation();
            return;
        }

        if !self.project_switcher.is_active() {
            return;
        }

        match ks.key.as_str() {
            "escape" => {
                self.cancel_project_switcher(cx);
                cx.stop_propagation();
            }
            "right" => {
                if self.project_switcher.step(1) {
                    cx.notify();
                }
                cx.stop_propagation();
            }
            "left" => {
                if self.project_switcher.step(-1) {
                    cx.notify();
                }
                cx.stop_propagation();
            }
            "enter" => {
                self.commit_project_switcher(window, cx);
                cx.stop_propagation();
            }
            _ if !ks.modifiers.control => {
                // Fallback if a Ctrl release event was missed: cancel safely
                // rather than leaving the overlay stuck open.
                self.cancel_project_switcher(cx);
            }
            _ if !ks.modifiers.platform => {
                // Swallow stray Ctrl+<key> presses while the switcher is active
                // so they don't leak into the composer or terminal.
                cx.stop_propagation();
            }
            _ => {}
        }
    }

    /// Commits when Ctrl is released while the switcher is active.
    pub(crate) fn on_project_switcher_modifiers_changed(
        &mut self,
        ev: &ModifiersChangedEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.project_switcher.is_active() && !ev.modifiers.control {
            self.commit_project_switcher(window, cx);
        }
    }

    /// Renders the centered floating Graphite panel while held open.
    pub(crate) fn render_project_switcher(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let active = self.project_switcher.active.as_ref()?;
        if !active.visible || active.items.is_empty() {
            return None;
        }
        let p = style::palette(cx);
        let selected_item = active.items.get(active.selected)?;
        let max_panel_width = (window.viewport_size().width - px(64.))
            .max(px(280.))
            .min(px(760.));

        let panel_bg = if p.dark {
            let mut c: Hsla = rgb(0x1b1b1f).into();
            c.a = 0.92;
            c
        } else {
            let mut c: Hsla = rgb(0xf8f8f7).into();
            c.a = 0.94;
            c
        };
        let panel_border = if p.dark {
            hsla(0., 0., 1., 0.14)
        } else {
            hsla(0., 0., 0., 0.10)
        };
        let panel_shadow = if p.dark {
            vec![
                BoxShadow {
                    color: hsla(0., 0., 1., 0.06),
                    offset: point(px(0.), px(1.)),
                    blur_radius: px(0.),
                    spread_radius: px(0.),
                    inset: true,
                },
                BoxShadow {
                    color: hsla(0., 0., 0., 0.55),
                    offset: point(px(0.), px(16.)),
                    blur_radius: px(24.),
                    spread_radius: px(0.),
                    inset: false,
                },
            ]
        } else {
            vec![BoxShadow {
                color: hsla(0., 0., 0., 0.18),
                offset: point(px(0.), px(14.)),
                blur_radius: px(20.),
                spread_radius: px(0.),
                inset: false,
            }]
        };
        let backdrop_bg = if p.dark {
            hsla(0., 0., 0., 0.22)
        } else {
            hsla(0., 0., 0., 0.08)
        };
        let dot_ring = if p.dark {
            rgb(0x1b1b1f).into()
        } else {
            rgb(0xf8f8f7).into()
        };

        let row = h_flex()
            .id("project-switcher-row")
            .max_w_full()
            .overflow_x_scroll()
            .track_scroll(&self.project_switcher.scroll)
            .gap(px(10.))
            .px(px(2.))
            .py(px(2.))
            .children(active.items.iter().enumerate().map(|(ix, item)| {
                self.render_switcher_tile(ix, item, ix == active.selected, dot_ring, &p, cx)
            }));

        let preview = h_flex()
            .id("project-switcher-preview")
            .w_full()
            .justify_center()
            .items_center()
            .gap(px(6.))
            .px(px(8.))
            .type_style(style::UI)
            .child(
                div()
                    .flex_none()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.ink_2)
                    .child(item_short(&selected_item.name, 28)),
            )
            .child(div().flex_none().text_color(p.faint).child("/"))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(p.muted)
                    .child(selected_item.destination.label().to_string()),
            );

        let generation = active.generation;
        let panel = v_flex()
            .id(("project-switcher-panel", generation))
            .max_w(max_panel_width)
            .px(px(20.))
            .pt(px(18.))
            .pb(px(14.))
            .gap(px(12.))
            .items_center()
            .rounded(PANEL_RADIUS)
            .bg(panel_bg)
            .border_1()
            .border_color(panel_border)
            .shadow(panel_shadow)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(row)
            .child(preview)
            .with_animation(
                ("project-switcher-enter", generation),
                Animation::new(PANEL_TRANSITION).with_easing(ease_out_quint()),
                |el, delta| el.opacity(delta),
            );

        Some(
            deferred(
                div()
                    .id("project-switcher-overlay")
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(backdrop_bg)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| this.cancel_project_switcher(cx)),
                    )
                    .child(panel),
            )
            .with_priority(10)
            .into_any_element(),
        )
    }

    fn render_switcher_tile(
        &self,
        ix: usize,
        item: &SwitcherItem,
        selected: bool,
        dot_ring: Hsla,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let (top_hex, bottom_hex) = ICON_GRADIENTS[item.gradient_index % ICON_GRADIENTS.len()];
        let top: Hsla = rgb(top_hex).into();
        let bottom: Hsla = rgb(bottom_hex).into();
        let activity_color: Hsla = if p.dark {
            rgb(0x30d158).into()
        } else {
            p.success
        };
        let attention_color: Hsla = if p.dark {
            rgb(0xffb800).into()
        } else {
            rgb(0xd97706).into()
        };

        let icon = div()
            .relative()
            .size(ICON_SIZE)
            .flex_none()
            .rounded(px(16.))
            .bg(linear_gradient(
                180.,
                linear_color_stop(top, 0.),
                linear_color_stop(bottom, 1.),
            ))
            .shadow(vec![
                BoxShadow {
                    color: hsla(0., 0., 1., 0.18),
                    offset: point(px(0.), px(1.)),
                    blur_radius: px(0.),
                    spread_radius: px(0.),
                    inset: true,
                },
                BoxShadow {
                    color: hsla(0., 0., 0., 0.30),
                    offset: point(px(0.), px(4.)),
                    blur_radius: px(6.),
                    spread_radius: px(0.),
                    inset: false,
                },
            ])
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .text_size(px(30.))
                    .line_height(px(32.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(gpui_kit::white())
                    .child(item.initial.clone()),
            )
            .when(item.working || item.attention, |d| {
                d.child(
                    h_flex()
                        .absolute()
                        .top(px(-4.))
                        .right(px(-4.))
                        .gap(px(2.))
                        .when(item.working, |dots| {
                            dots.child(
                                div()
                                    .size(px(12.))
                                    .rounded_full()
                                    .bg(activity_color)
                                    .border_2()
                                    .border_color(dot_ring),
                            )
                        })
                        .when(item.attention, |dots| {
                            dots.child(
                                div()
                                    .size(px(12.))
                                    .rounded_full()
                                    .bg(attention_color)
                                    .border_2()
                                    .border_color(dot_ring),
                            )
                        }),
                )
            });

        let selected_bg = p.ember.opacity(if p.dark { 0.12 } else { 0.09 });
        let border_color = if selected {
            p.ember
        } else {
            gpui_kit::transparent_black()
        };

        v_flex()
            .id(("project-switcher-tile", ix))
            .w(TILE_WIDTH)
            .flex_none()
            .items_center()
            .px(px(8.))
            .py(px(10.))
            .gap(px(8.))
            .rounded(px(16.))
            .border_2()
            .border_color(border_color)
            .when(selected, |d| d.bg(selected_bg))
            .when(!selected, |d| d.hover(|d| d.bg(p.hover)))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, window, cx| {
                if let Some(item) = this.project_switcher.take_at(ix) {
                    this.commit_switcher_item(item, window, cx);
                }
            }))
            .child(icon)
            .child(
                div()
                    .w_full()
                    .truncate()
                    .text_center()
                    .type_style(style::UI)
                    .font_weight(if selected {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(if selected { p.ink } else { p.ink_2 })
                    .child(item.name.clone()),
            )
    }
}

fn item_short(name: &str, max: usize) -> String {
    if name.chars().count() <= max {
        return name.to_string();
    }
    let cut: String = name.chars().take(max.saturating_sub(1)).collect();
    format!("{cut}…")
}

#[cfg(test)]
mod tests {
    // Not `*`: it would bring GPUI's own `test` attribute.
    use std::path::PathBuf;

    use super::{ICON_GRADIENTS, ProjectSwitcher, project_gradient_index, project_initial};

    #[test]
    fn initials_and_gradient_indices_are_stable() {
        assert_eq!(project_initial("agentex"), "A");
        assert_eq!(project_initial("  _ego"), "E");
        assert_eq!(project_initial("123-lab"), "1");
        assert_eq!(project_initial("---"), "?");

        let key = PathBuf::from("/tmp/agentex");
        let idx = project_gradient_index(&key);
        assert_eq!(idx, project_gradient_index(&key));
        assert!(idx < ICON_GRADIENTS.len());
    }

    #[test]
    fn mru_order_puts_recent_projects_first_and_keeps_unvisited_order() {
        let mut switcher = ProjectSwitcher::default();
        let a = PathBuf::from("/proj/a");
        let b = PathBuf::from("/proj/b");
        let c = PathBuf::from("/proj/c");
        let d = PathBuf::from("/proj/d");

        switcher.touch_project(a.clone());
        switcher.touch_project(c.clone());
        assert_eq!(switcher.mru(), &[c.clone(), a.clone()]);

        let ordered = switcher
            .order_projects(vec![a.clone(), b.clone(), c.clone(), d.clone()], |p| {
                p.as_path()
            });
        assert_eq!(ordered, vec![c, a, b, d]);
    }
}
