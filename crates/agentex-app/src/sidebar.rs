//! The left sidebar: window controls, the project switcher, New task in
//! worktree, then one project's local chat, worktrees and history, and
//! settings at the foot.

use std::path::{Path, PathBuf};
use std::rc::Rc;

use gpui_kit::component::{
    Icon, Side,
    menu::{ContextMenuExt, DropdownMenu, PopupMenu, PopupMenuItem},
    spinner::Spinner,
};

use super::*;
use crate::attention::{Pr, PrState, Status};
use crate::draft::DraftKey;
use crate::icons::Lucide;
use crate::style::{self, IconSize, Palette, TypeExt};

/// What a row's menu is built from: one builder, shared by its ⋯ button and by
/// right-clicking the row.
pub(crate) type RowMenu = Rc<dyn Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu>;

/// Dragging the sidebar's right edge.
#[derive(Clone)]
pub(crate) struct SidebarResize;

/// What a drag shows under the pointer: nothing.
pub(crate) struct NoDragImage;

impl Render for NoDragImage {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

/// A project or provider avatar: two mono letters on a hairline tile, never
/// a gradient avatar or a logo.
pub(crate) fn monogram(name: &str, size: Pixels, p: &Palette) -> Div {
    let letters: String = name
        .chars()
        .filter(|c| c.is_alphanumeric())
        .take(2)
        .collect::<String>()
        .to_uppercase();
    let small = size < px(24.);
    div()
        .size(size)
        .flex_none()
        .rounded(if small { px(5.) } else { style::RADIUS_SM })
        .bg(linear_gradient(
            180.,
            linear_color_stop(p.hairline_strong, 0.),
            linear_color_stop(p.hairline, 1.),
        ))
        .shadow(p.hairline_ring())
        .font_family(crate::fonts::mono())
        .text_size(px(if small { 9. } else { 10. }))
        .font_weight(FontWeight::MEDIUM)
        .text_color(p.ink)
        .flex()
        .items_center()
        .justify_center()
        .child(if letters.is_empty() {
            "?".into()
        } else {
            letters
        })
}

/// A 16px status mark around `mark`.
pub(crate) fn mark_box(mark: impl IntoElement) -> AnyElement {
    h_flex()
        .size(px(16.))
        .flex_none()
        .justify_center()
        .child(mark)
        .into_any_element()
}

/// How many times the "needs you" ring pings before the dot settles.
const NEEDS_PINGS: u32 = 3;

/// "Needs you": an ember dot in an `ember-soft` halo, with a ring that pings
/// out from it every two seconds, [`NEEDS_PINGS`] times.
pub(crate) fn needs_mark(p: &Palette) -> AnyElement {
    let (ember, soft) = (p.ember, p.ember_soft);
    let ring = move |spread: f32, alpha: f32| BoxShadow {
        color: ember.opacity(alpha),
        offset: point(px(0.), px(0.)),
        blur_radius: px(0.),
        spread_radius: px(spread),
        inset: false,
    };
    let halo = BoxShadow {
        color: soft,
        offset: point(px(0.), px(0.)),
        blur_radius: px(0.),
        spread_radius: px(3.),
        inset: false,
    };
    mark_box(
        div()
            .size(px(7.))
            .rounded_full()
            .bg(ember)
            .shadow(vec![halo.clone()])
            // Three pings, then a still dot: a repeating animation would
            // redraw the window every frame for as long as the row waits.
            .with_animation(
                "needs-ping",
                Animation::new(std::time::Duration::from_secs(2 * NEEDS_PINGS as u64)),
                move |dot, t| {
                    if t >= 1. {
                        return dot;
                    }
                    let t = ease_out_quint()((t * NEEDS_PINGS as f32).fract());
                    dot.shadow(vec![halo.clone(), ring(1. + 5. * t, 0.45 * (1. - t))])
                },
            ),
    )
}

/// "Working": a turning loader in `muted`.
pub(crate) fn working_mark(p: &Palette) -> AnyElement {
    mark_box(
        Spinner::new()
            .icon(Lucide::LoaderCircle)
            .medium()
            .color(p.muted),
    )
}

/// The mark for a task's state, one per state: a pinging ember dot when it
/// needs the user (or ended unseen), a turning loader while it works, else
/// the state's icon in its colour.
pub(crate) fn status_mark(status: Status, p: &Palette) -> AnyElement {
    match status {
        Status::Working => working_mark(p),
        Status::Question | Status::Plan | Status::Done => needs_mark(p),
        s => {
            let (icon, color) = s.icon(p);
            mark_box(Icon::new(icon).medium().text_color(color))
        }
    }
}

/// A project in the task list: a folder and its sessions, newest first.
#[cfg(test)]
pub(crate) struct Project<'a> {
    pub(crate) cwd: PathBuf,
    pub(crate) sessions: Vec<&'a SessionMeta>,
}

/// Groups `sessions` by folder, the folder with the newest session first.
/// `current` is listed even without sessions, so a new project shows up.
/// Folders in `hidden` are left out: the task list shows no project for them.
#[cfg(test)]
pub(crate) fn projects<'a>(
    sessions: &'a [SessionMeta],
    current: &Path,
    filter: &str,
    hidden: &[PathBuf],
) -> Vec<Project<'a>> {
    let mut worktrees = crate::worktree::WorktreeMap::default();
    let folders = sessions
        .iter()
        .map(|session| session.cwd.clone())
        .chain([current.to_path_buf()]);
    worktrees.refresh_at_for_test(
        folders,
        std::env::temp_dir()
            .join(format!("agentex-projects-test-{}", std::process::id()))
            .join("worktrees.json"),
    );
    let hidden = hidden
        .iter()
        .map(|cwd| crate::worktree::path_key(cwd))
        .collect();
    projects_with_worktrees(sessions, current, filter, &hidden, &worktrees)
}

/// Projects with linked worktrees filed under their main repository: what
/// the tests check the worktree map's grouping with. The mapping is
/// filesystem-derived and cached, not recomputed while rendering.
#[cfg(test)]
pub(crate) fn projects_with_worktrees<'a>(
    sessions: &'a [SessionMeta],
    current: &Path,
    filter: &str,
    hidden: &std::collections::HashSet<PathBuf>,
    worktrees: &crate::worktree::WorktreeMap,
) -> Vec<Project<'a>> {
    let info = |cwd: &Path| worktrees.info(cwd);
    let is_hidden = |cwd: &Path| {
        let Some(folder) = info(cwd) else {
            return false;
        };
        hidden.contains(&folder.key) || hidden.contains(&folder.project_key)
    };
    let current_info = info(current);
    let visible = |cwd: &Path| !is_hidden(cwd);
    let filter = filter.trim().to_lowercase();
    let mut out: Vec<Project<'a>> = Vec::new();
    for session in sessions {
        if !visible(&session.cwd) {
            continue;
        }
        if !filter.is_empty() && !session.title.to_lowercase().contains(&filter) {
            continue;
        }
        let Some(folder) = info(&session.cwd) else {
            continue;
        };
        match out.iter_mut().find(|p| {
            worktrees
                .info(&p.cwd)
                .is_some_and(|other| other.project_key == folder.project_key)
                || p.cwd == folder.project_cwd
        }) {
            Some(project) => project.sessions.push(session),
            None => out.push(Project {
                cwd: folder.project_cwd.clone(),
                sessions: vec![session],
            }),
        }
    }
    if filter.is_empty()
        && visible(current)
        && let Some(current) = current_info
        && !out.iter().any(|project| {
            worktrees
                .info(&project.cwd)
                .is_some_and(|folder| folder.project_key == current.project_key)
                || project.cwd == current.project_cwd
        })
    {
        out.insert(
            0,
            Project {
                cwd: current.project_cwd.clone(),
                sessions: Vec::new(),
            },
        );
    }
    out
}

/// A project in PROJECTS: its main checkout and its one local chat.
pub(crate) struct ProjectRow<'a> {
    pub(crate) cwd: PathBuf,
    pub(crate) key: PathBuf,
    /// The local chat: the newest session on the main checkout that was not
    /// moved to History. `None` until one is made.
    pub(crate) local: Option<&'a SessionMeta>,
    /// The local chat is the open, unsaved fresh one.
    pub(crate) fresh: bool,
}

/// A worktree's agent in WORKTREES.
pub(crate) struct WorktreeRow<'a> {
    pub(crate) meta: &'a SessionMeta,
    /// The open fresh task, before its worktree is made or its first prompt
    /// is sent.
    pub(crate) placeholder: bool,
}

/// The worktree agents of one project, newest first.
pub(crate) struct WorktreeGroup<'a> {
    pub(crate) key: PathBuf,
    pub(crate) rows: Vec<WorktreeRow<'a>>,
    /// Claude Code subagents' worktrees, which have no chat of their own.
    pub(crate) subagents: Vec<crate::subagents::SubagentRow<'a>>,
}

/// The sidebar's three sections.
#[derive(Default)]
pub(crate) struct Sections<'a> {
    pub(crate) projects: Vec<ProjectRow<'a>>,
    pub(crate) worktrees: Vec<WorktreeGroup<'a>>,
    /// Read-only conversations, newest first: older local chats, those moved
    /// here by `/clear`, and older agents of a worktree.
    pub(crate) history: Vec<&'a SessionMeta>,
}

/// The open conversation while it is a fresh, unsaved task.
#[derive(Clone, Copy)]
pub(crate) struct Fresh<'a> {
    pub(crate) meta: &'a SessionMeta,
    /// "New worktree" is picked for it: it becomes a worktree's agent.
    pub(crate) worktree: bool,
}

/// Splits the sessions into the sidebar's sections. Each project has one
/// local chat (the newest local session not in `archived`) and each worktree
/// on disk one agent (its newest session); every other session, those of a
/// removed worktree included, is History. The
/// fresh task, being the newest, takes its slot. `filter` narrows worktree
/// and history rows, by title or branch; projects always show. Folders in
/// `hidden` are left out, and `current` is listed even without sessions.
pub(crate) fn sections<'a>(
    sessions: &'a [SessionMeta],
    current: &Path,
    filter: &str,
    hidden: &std::collections::HashSet<PathBuf>,
    fresh: Option<Fresh<'a>>,
    archived: &std::collections::HashSet<String>,
    worktrees: &crate::worktree::WorktreeMap,
) -> Sections<'a> {
    let visible = |cwd: &Path| {
        worktrees
            .info(cwd)
            .filter(|folder| !hidden.contains(&folder.key) && !hidden.contains(&folder.project_key))
    };
    let filter = filter.trim().to_lowercase();
    let matches = |meta: &SessionMeta, branch: Option<&str>| {
        filter.is_empty()
            || meta.title.to_lowercase().contains(&filter)
            || branch.is_some_and(|b| b.to_lowercase().contains(&filter))
    };
    let mut ordered: Vec<&SessionMeta> = sessions.iter().collect();
    ordered.sort_by_key(|m| std::cmp::Reverse(m.updated_at));
    let fresh = fresh.filter(|f| !sessions.iter().any(|s| s.id == f.meta.id));
    let mut out = Sections::default();
    let mut taken_worktrees = std::collections::HashSet::new();
    let entries = fresh
        .map(|f| (f.meta, true, f.worktree))
        .into_iter()
        .chain(ordered.into_iter().map(|m| (m, false, false)));
    for (meta, is_fresh, draft) in entries {
        let Some(folder) = visible(&meta.cwd) else {
            continue;
        };
        if !out.projects.iter().any(|p| p.key == folder.project_key) {
            out.projects.push(ProjectRow {
                cwd: folder.project_cwd.clone(),
                key: folder.project_key.clone(),
                local: None,
                fresh: false,
            });
        }
        let branch = folder.linked.as_ref().map(|w| w.branch.as_str());
        let worktree_row = if draft {
            Some(WorktreeRow {
                meta,
                placeholder: true,
            })
        } else if archived.contains(&meta.id) {
            None
        } else if let Some(linked) = &folder.linked {
            // A removed worktree has nothing left to work in: its chats are
            // History, read-only.
            (linked.exists && taken_worktrees.insert(folder.key.clone())).then_some(WorktreeRow {
                meta,
                placeholder: is_fresh,
            })
        } else {
            let project = out
                .projects
                .iter_mut()
                .find(|p| p.key == folder.project_key)
                .expect("pushed above");
            if project.local.is_none() {
                project.local = Some(meta);
                project.fresh = is_fresh;
                continue;
            }
            None
        };
        match worktree_row {
            Some(row) => {
                if (row.placeholder && !filter.is_empty()) || !matches(meta, branch) {
                    continue;
                }
                match out
                    .worktrees
                    .iter_mut()
                    .find(|g| g.key == folder.project_key)
                {
                    Some(group) => group.rows.push(row),
                    None => out.worktrees.push(WorktreeGroup {
                        key: folder.project_key.clone(),
                        rows: vec![row],
                        subagents: Vec::new(),
                    }),
                }
            }
            // Never saved, it has nothing to look back at.
            None if !is_fresh && matches(meta, None) => out.history.push(meta),
            None => {}
        }
    }
    if let Some(folder) = visible(current)
        && !out.projects.iter().any(|p| p.key == folder.project_key)
    {
        out.projects.insert(
            0,
            ProjectRow {
                cwd: folder.project_cwd.clone(),
                key: folder.project_key.clone(),
                local: None,
                fresh: false,
            },
        );
    }
    out
}

/// The sessions `/clear` moved to History, one id per line.
fn archived_file() -> PathBuf {
    agentex_core::session::data_dir().join("history-sessions")
}

/// The ids saved in `file`; a missing or unreadable file holds none.
fn read_archived(file: &Path) -> std::collections::HashSet<String> {
    std::fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(String::from)
        .collect()
}

/// Adds (`add`) or removes `id` in `file`; the set as it is now.
fn write_archived(file: &Path, id: &str, add: bool) -> std::collections::HashSet<String> {
    let mut ids = read_archived(file);
    let changed = if add {
        ids.insert(id.to_string())
    } else {
        ids.remove(id)
    };
    if changed {
        let mut list: Vec<&String> = ids.iter().collect();
        list.sort();
        let text: String = list.iter().map(|id| format!("{id}\n")).collect();
        let saved = file
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|_| std::fs::write(file, text));
        if let Err(e) = saved {
            eprintln!("could not save the history list: {e}");
        }
    }
    ids
}

/// The sessions moved to History.
pub(crate) fn archived_sessions() -> std::collections::HashSet<String> {
    read_archived(&archived_file())
}

/// A PR or issue number a task names: `#123` in its title, else a branch
/// ending in `-123`.
pub(crate) fn issue_number(title: &str, branch: &str) -> Option<u64> {
    let from_title = title.split('#').skip(1).find_map(|rest| {
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        digits.parse().ok()
    });
    from_title.or_else(|| {
        let (_, tail) = branch.rsplit_once('-')?;
        (!tail.is_empty() && tail.len() <= 6 && tail.chars().all(|c| c.is_ascii_digit()))
            .then(|| tail.parse().ok())
            .flatten()
    })
}

/// The folder's name, or its whole path when it has none (`/`).
pub(crate) fn folder_name(cwd: &Path) -> String {
    cwd.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| cwd.display().to_string())
}

/// A session's title as listed: "New task" until it has one.
pub(crate) fn title_of(meta: &SessionMeta) -> String {
    if meta.title.trim().is_empty() {
        "New task".into()
    } else {
        meta.title.clone()
    }
}

/// A ghost icon button for rails and headers: 28px square, `radius-md`, a
/// 16px `muted` icon (the button's medium size draws it at 16px).
pub(crate) fn icon_button(
    id: impl Into<ElementId>,
    icon: impl Into<Icon>,
    tooltip: impl Into<SharedString>,
) -> Button {
    Button::new(id)
        .ghost()
        .icon(icon)
        .tooltip(tooltip)
        .rounded(style::RADIUS_MD)
        .w(style::ICON_BUTTON)
        .h(style::ICON_BUTTON)
}

/// A ghost icon button inside a row: 24px square, `radius-sm`, a 16px
/// `muted` icon.
pub(crate) fn row_icon_button(id: impl Into<ElementId>, icon: impl Into<Icon>) -> Button {
    Button::new(id)
        .ghost()
        .icon(icon)
        .rounded(style::RADIUS_SM)
        .w(style::ROW_BUTTON)
        .h(style::ROW_BUTTON)
}

impl AgentexApp {
    pub(super) fn merge_sessions(&mut self, revision: u64, mut list: Vec<SessionMeta>) {
        // Deleted while its agent still worked: it is gone, though its file
        // is not yet.
        list.retain(|m| !self.deleting.contains(&m.id));
        // A task on its first turn isn't saved yet: list it anyway, so it
        // can be gone back to while it works.
        let live = self
            .conversations()
            .filter(|c| c.token != self.active || c.running)
            .map(|c| (&c.session_id, &c.cwd, &c.provider, &c.items));
        let mut unsaved = Vec::new();
        for (id, cwd, provider, items) in live {
            if list.iter().all(|m| m.id != *id) {
                let title = items
                    .iter()
                    .find_map(|i| match i {
                        Item::User { text, .. } => Some(text.to_string()),
                        _ => None,
                    })
                    .unwrap_or_default();
                let now = session::now_ms();
                unsaved.push(SessionMeta {
                    id: id.clone(),
                    cwd: cwd.clone(),
                    title: title.split_whitespace().collect::<Vec<_>>().join(" "),
                    provider: provider.name.clone(),
                    model: provider.model.clone(),
                    created_at: now,
                    updated_at: now,
                });
            }
        }
        unsaved.append(&mut list);
        self.titles.apply(revision, unsaved, &mut self.sessions);
    }

    /// Whether any conversation in `cwd`, open or parked, works or waits
    /// on the user. Folders compare by their precomputed identity: no
    /// filesystem access while rendering.
    pub(crate) fn folder_busy(&self, cwd: &Path) -> bool {
        let key = |dir: &Path| {
            self.worktrees
                .info(dir)
                .map_or_else(|| dir.to_path_buf(), |f| f.key.clone())
        };
        let target = key(cwd);
        self.conversations()
            .any(|c| c.busy() && key(&c.cwd) == target)
    }

    pub(crate) fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.sidebar_open = !self.sidebar_open;
        cx.notify();
    }

    /// Whether the session is saved, so it can be gone back to.
    pub(crate) fn is_saved(&self, id: &str) -> bool {
        self.sessions.iter().any(|s| s.id == id)
    }

    /// Whether the open conversation is a fresh, unsaved task: no prompt sent
    /// yet and nothing listed for its session id.
    pub(crate) fn is_empty_new_task(&self) -> bool {
        !self.conv().running
            && self.conv().pending.is_empty()
            && self.conv().questions.is_none()
            && self.conv().plan.is_none()
            && !self
                .conv()
                .items
                .iter()
                .any(|i| matches!(i, Item::User { .. }))
            && !self.sessions.iter().any(|s| s.id == self.conv().session_id)
    }

    /// The sidebar row for the open fresh task, until its first prompt is
    /// sent and it becomes a real (unsaved, then saved) session row.
    fn new_task_placeholder(&self) -> Option<SessionMeta> {
        self.is_empty_new_task().then(|| SessionMeta {
            id: self.conv().session_id.clone(),
            cwd: self.conv().cwd.clone(),
            title: String::new(),
            provider: self.conv().provider.name.clone(),
            model: self.conv().provider.model.clone(),
            created_at: session::now_ms(),
            updated_at: session::now_ms(),
        })
    }

    /// The open conversation as the sidebar's fresh task, if it is one.
    fn fresh<'a>(&self, placeholder: Option<&'a SessionMeta>) -> Option<Fresh<'a>> {
        placeholder.map(|meta| Fresh {
            meta,
            worktree: self.worktree_draft().is_some(),
        })
    }

    /// Runs `f` on the sections with every project in and no filter; with
    /// `with_fresh`, the open fresh task takes its slot.
    pub(crate) fn with_all_sections<R>(
        &self,
        with_fresh: bool,
        f: impl FnOnce(&Sections<'_>) -> R,
    ) -> R {
        let placeholder = if with_fresh {
            self.new_task_placeholder()
        } else {
            None
        };
        let all = sections(
            &self.sessions,
            &self.conv().cwd,
            "",
            &Default::default(),
            self.fresh(placeholder.as_ref()),
            &self.archived,
            &self.worktrees,
        );
        f(&all)
    }

    /// Whether a session is in History, so it opens read-only.
    pub(crate) fn in_history(&self, id: &str) -> bool {
        self.with_all_sections(true, |s| s.history.iter().any(|m| m.id == id))
    }

    /// Whether the open conversation is one from History: it can be read,
    /// not continued.
    pub(crate) fn read_only(&self) -> bool {
        self.settings.is_none() && self.in_history(&self.conv().session_id)
    }

    /// The chat a folder opens: a project's local chat, or a worktree's
    /// agent. `key` is the folder's canonical identity.
    pub(crate) fn chat_of(&self, key: &Path, with_fresh: bool) -> Option<String> {
        self.with_all_sections(with_fresh, |s| {
            s.projects
                .iter()
                .find(|p| p.key == key)
                .and_then(|p| p.local)
                .or_else(|| {
                    s.worktrees
                        .iter()
                        .flat_map(|g| &g.rows)
                        .find(|r| {
                            self.worktrees
                                .info(&r.meta.cwd)
                                .is_some_and(|f| f.linked.is_some() && f.key == key)
                        })
                        .map(|r| r.meta)
                })
                .map(|m| m.id.clone())
        })
    }

    /// Opens a folder's one chat (a project's local chat, a worktree's
    /// agent), making it when there is none yet.
    pub(crate) fn open_project(
        &mut self,
        cwd: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = self
            .worktrees
            .info(&cwd)
            .map_or_else(|| crate::worktree::path_key(&cwd), |f| f.key.clone());
        match self.chat_of(&key, true) {
            Some(id) if id == self.conv().session_id => {
                self.session_io.cancel_open();
                if self.settings.take().is_some() {
                    let cur = self.conv().session_id.clone();
                    self.inbox.mark_read(&cur);
                }
                self.unhide_project(&cwd, cx);
                self.input.update(cx, |s, cx| s.focus(window, cx));
                cx.notify();
            }
            Some(id) if self.is_saved(&id) => self.open_from_list(&id, cx),
            _ => self.new_task_in(Some(cwd), window, cx),
        }
    }

    /// The open conversation's project's local chat (⌘N, the header's back
    /// link from a worktree).
    pub(crate) fn open_local_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let project = self
            .worktrees
            .info(&self.conv().cwd)
            .map_or_else(|| self.conv().cwd.clone(), |f| f.project_cwd.clone());
        self.open_project(project, window, cx);
    }

    /// `/clear` and `/new`: the open conversation goes to History and a
    /// fresh one takes its place, in the same project row or worktree.
    pub(crate) fn clear_to_history(&mut self, cx: &mut Context<Self>) {
        if self.is_saved(&self.conv().session_id) {
            self.archived = write_archived(&archived_file(), &self.conv().session_id, true);
        }
        self.reset(None, cx);
    }

    /// Opens a session from the sidebar, remembering the current one for Back.
    pub(crate) fn go_to_session(&mut self, id: &str, cx: &mut Context<Self>) {
        if id == self.conv().session_id {
            self.session_io.cancel_open();
            return;
        }
        if self.is_saved(&self.conv().session_id)
            && self.nav_back.last() != Some(&self.conv().session_id)
        {
            let cur = self.conv().session_id.clone();
            self.nav_back.push(cur);
        }
        self.nav_forward.clear();
        self.open_session(id, cx);
    }

    /// Opens a session picked in the sidebar or the bell, closing Settings.
    pub(crate) fn open_from_list(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.settings.take().is_some() {
            let cur = self.conv().session_id.clone();
            self.inbox.mark_read(&cur);
            cx.notify();
        }
        self.go_to_session(id, cx)
    }

    /// A new session in `cwd`, remembering the current one for Back.
    pub(crate) fn new_task_in(
        &mut self,
        cwd: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = cwd.clone().unwrap_or_else(|| self.conv().cwd.clone());
        // An unsaved fresh task is not worth another empty row: keep it and
        // make sure its project is visible.
        if self.is_empty_new_task() && target == self.conv().cwd {
            // A plain new task works here: back to "Local".
            self.go_to_fresh(false, cx);
            self.unhide_project(&target, cx);
            if self.settings.take().is_some() {
                let cur = self.conv().session_id.clone();
                self.inbox.mark_read(&cur);
            }
            self.input.update(cx, |s, cx| s.focus(window, cx));
            cx.notify();
            return;
        }
        if self.is_saved(&self.conv().session_id) {
            let cur = self.conv().session_id.clone();
            self.nav_back.push(cur);
            self.nav_forward.clear();
        }
        if let Some(cwd) = &cwd {
            launch::remember_folder(cwd);
        }
        self.reset(cwd, cx);
    }

    pub(crate) fn go_back(&mut self, cx: &mut Context<Self>) {
        while let Some(id) = self.nav_back.pop() {
            if self.is_saved(&id) {
                if self.is_saved(&self.conv().session_id) {
                    let cur = self.conv().session_id.clone();
                    self.nav_forward.push(cur);
                }
                self.open_session(&id, cx);
                return;
            }
        }
    }

    pub(crate) fn go_forward(&mut self, cx: &mut Context<Self>) {
        while let Some(id) = self.nav_forward.pop() {
            if self.is_saved(&id) {
                if self.is_saved(&self.conv().session_id) {
                    let cur = self.conv().session_id.clone();
                    self.nav_back.push(cur);
                }
                self.open_session(&id, cx);
                return;
            }
        }
    }

    /// Starts renaming a session in place.
    pub(crate) fn start_rename(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let current = self
            .sessions
            .iter()
            .find(|s| s.id == id)
            .map(|s| s.title.clone())
            .unwrap_or_default();
        let input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("Task name");
            s.set_value(current, window, cx);
            s
        });
        input.update(cx, |s, cx| s.focus(window, cx));
        let sub = cx.subscribe_in(&input, window, |this, _, ev: &InputEvent, window, cx| {
            if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                this.finish_rename(true, window, cx)
            }
        });
        self._subscriptions.push(sub);
        self.renaming = Some((id, input));
        cx.notify();
    }

    /// Saves (or, with `save` false, drops) the name being typed.
    pub(crate) fn finish_rename(
        &mut self,
        save: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((id, input)) = self.renaming.take() else {
            return;
        };
        // The field goes away; keys go back to the composer.
        if input.read(cx).focus_handle(cx).is_focused(window) {
            self.input.update(cx, |s, cx| s.focus(window, cx));
        }
        let title = input.read(cx).value().trim().to_string();
        if save && !title.is_empty() {
            if let Err(e) = self.rename_session(&id, &title, cx) {
                self.conv_mut()
                    .items
                    .push(Item::Error(format!("could not rename the task: {e:#}")));
            }
            self.refresh_sessions(cx);
        }
        cx.notify();
    }

    fn rename_session(
        &mut self,
        id: &str,
        title: &str,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let (session, token) = if let Some(c) = self.conversation(id) {
            (&c.session, c.token)
        } else {
            let mut saved = Session::load(id)?;
            saved.custom_title = Some(title.to_string());
            saved.title = title.to_string();
            saved.save()?;
            self.titles.invalidate_scans();
            return Ok(());
        };
        let (reply, result) = oneshot::channel();
        session.send(Command::Rename {
            id: id.into(),
            title: title.into(),
            reply,
        });
        let request = self.titles.begin(id, title, &mut self.sessions);
        let id = id.to_string();
        cx.spawn(async move |this, cx| {
            let result = result
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("session closed")));
            let _ = this.update(cx, |this, cx| {
                if this.titles.finish(&id, request) {
                    if let Err(e) = result {
                        this.dispatch(
                            token,
                            AgentEvent::Error(format!("could not rename the task: {e:#}")),
                            cx,
                        );
                    }
                    this.reclaim_idle_conversations(cx);
                    this.refresh_sessions(cx);
                    cx.notify();
                }
            });
        })
        .detach();
        Ok(())
    }

    /// Deletes a saved session; the open one is replaced by a new task.
    pub(crate) fn delete_session(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.conversation(id).is_some_and(|c| c.running) {
            return;
        }
        self.remove_session(id, None, cx);
    }

    /// Deletes a session, also one still working: its turn ends. The open
    /// one is replaced by a new task in `replace_in` (else its own folder).
    pub(crate) fn remove_session(
        &mut self,
        id: &str,
        replace_in: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        // Waiting on a card, or with background work: that ends too. Its
        // file goes once the session loop has ended, so it can't save itself
        // again (see `remove_when_idle`).
        if let Some(token) = self
            .conversations
            .values()
            .find(|c| c.token != self.active && c.session_id == id)
            .map(|c| c.token)
        {
            let session = self.conversations.remove(&token).unwrap().session;
            self.remove_when_idle(session, id.to_string(), cx);
        } else if id == self.conv().session_id {
            // What it was doing ends, and a new task takes its place.
            let old_token = self.active;
            let old_session = self.conv().session.clone();
            self.conv().session.close();
            self.reset(replace_in, cx);
            let session = self
                .conversations
                .remove(&old_token)
                .map(|c| c.session)
                .unwrap_or(old_session);
            self.remove_when_idle(session, id.to_string(), cx);
        } else if let Err(e) = session::remove(id) {
            self.conv_mut()
                .items
                .push(Item::Error(format!("could not delete the task: {e:#}")));
        }
        self.session_io.forget(id);
        self.sessions.retain(|s| s.id != id);
        self.nav_back.retain(|s| s != id);
        self.nav_forward.retain(|s| s != id);
        self.inbox.forget(id);
        self.drafts.remove(&DraftKey::Chat(id.to_string()));
        if self.archived.contains(id) {
            self.archived = write_archived(&archived_file(), id, false);
        }
        self.refresh_sessions(cx);
        cx.notify();
    }

    /// Takes a folder out of the task list: its tasks and files stay, and it
    /// comes back when it is opened or a task is made in it.
    /// The open project, taken out, gives the sidebar to the next one listed.
    pub(crate) fn hide_project(&mut self, cwd: &Path, window: &mut Window, cx: &mut Context<Self>) {
        if !self
            .hidden_folders
            .iter()
            .any(|d| crate::worktree::path_key(d) == crate::worktree::path_key(cwd))
        {
            self.hidden_folders = launch::hide_folder(cwd);
            self.project_hidden.insert(crate::worktree::path_key(cwd));
        }
        self.refresh_sessions(cx);
        let key = self.project_key(cwd);
        if key == self.project_key(&self.conv().cwd) {
            let next = sections(
                &self.sessions,
                &self.conv().cwd,
                "",
                &self.project_hidden,
                None,
                &self.archived,
                &self.worktrees,
            )
            .projects
            .into_iter()
            .find(|p| p.key != key)
            .map(|p| p.cwd);
            if let Some(next) = next {
                self.pick_project(next, window, cx);
            }
        }
        cx.notify();
    }

    /// Puts a folder back in the task list, if it was taken out.
    pub(crate) fn unhide_project(&mut self, cwd: &Path, cx: &mut Context<Self>) {
        if self.hidden_folders.is_empty() {
            return;
        }
        let mut targets = vec![cwd.to_path_buf()];
        // Startup and saved chats already have both identities from the
        // worker. Only a newly created folder may be missing from the map.
        if let Some(info) = self.worktrees.info(cwd) {
            if !self.project_hidden.contains(&info.key)
                && !self.project_hidden.contains(&info.project_key)
            {
                return;
            }
            if let Some(linked) = &info.linked {
                targets.push(linked.main_cwd.clone());
            }
        } else if let Some(linked) = crate::worktree::linked_worktree(cwd) {
            targets.push(linked.main_cwd);
        }
        let mut changed = false;
        for target in targets {
            if let Some(hidden) = self
                .hidden_folders
                .iter()
                .find(|d| crate::worktree::path_key(d) == crate::worktree::path_key(&target))
                .cloned()
            {
                self.hidden_folders = launch::unhide_folder(&hidden);
                changed = true;
            }
        }
        if changed {
            self.refresh_sessions(cx);
        }
        cx.notify();
    }

    pub(crate) fn project_key(&self, project: &Path) -> PathBuf {
        self.worktrees
            .info(project)
            .map(|folder| folder.project_key.clone())
            .unwrap_or_else(|| crate::worktree::path_key(project))
    }

    fn in_project(&self, cwd: &Path, project_key: &Path) -> bool {
        self.worktrees
            .info(cwd)
            .is_some_and(|folder| folder.in_project(project_key, &self.project_hidden))
    }

    /// Asks before deleting every task in `cwd`.
    pub(crate) fn confirm_delete_project(
        &mut self,
        cwd: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let project_key = self.project_key(cwd);
        let tasks = self
            .sessions
            .iter()
            .filter(|s| self.in_project(&s.cwd, &project_key))
            .count();
        if tasks == 0 {
            return;
        }
        let this = cx.entity().downgrade();
        let target = cwd.to_path_buf();
        let (name, count) = (folder_name(cwd), tasks);
        style::open_confirm_danger(
            window,
            cx,
            format!("Delete all tasks in {name}?"),
            format!(
                "This deletes {count} {} in this folder, the open one and any still working \
                 included. The folder and its files stay. This can't be undone.",
                if count == 1 { "task" } else { "tasks" }
            ),
            "Delete all",
            move |_, cx| {
                let _ = this.update(cx, |this, cx| this.delete_project_tasks(&target, cx));
            },
        );
    }

    /// Deletes every task in `cwd`, the open and the parked ones included;
    /// the folder and its files stay.
    pub(crate) fn delete_project_tasks(&mut self, cwd: &Path, cx: &mut Context<Self>) {
        let project_key = self.project_key(cwd);
        let mut ids: Vec<String> = self
            .sessions
            .iter()
            .filter(|s| self.in_project(&s.cwd, &project_key))
            .map(|s| s.id.clone())
            .collect();
        // A conversation left working here is a task too, saved or not: it
        // would save itself again when it ends.
        for c in self.conversations() {
            if c.token != self.active
                && self.in_project(&c.cwd, &project_key)
                && !ids.contains(&c.session_id)
            {
                ids.push(c.session_id.clone());
            }
        }
        // The open conversation goes last when it belongs to this visible
        // project; what replaces it is a new task.
        let open_id = self.conv().session_id.clone();
        let open = self.in_project(&self.conv().cwd, &project_key);
        let mut failures = Vec::new();
        for id in &ids {
            if *id == open_id {
                continue;
            }
            match self
                .conversations
                .values()
                .find(|c| c.token != self.active && c.session_id == *id)
                .map(|c| c.token)
            {
                // Waiting on a card, working, or with background work: that
                // ends too.
                Some(token) => {
                    let c = self.conversations.remove(&token).unwrap();
                    self.remove_when_idle(c.session, id.clone(), cx);
                }
                None => {
                    if let Err(e) = session::remove(id) {
                        failures.push(format!("could not delete the task: {e:#}"));
                    }
                }
            }
            self.forget_task(id);
        }
        if open {
            // What it was doing ends, and a new task takes its place.
            let old_token = self.active;
            let old_session = self.conv().session.clone();
            self.conv().session.close();
            self.reset(None, cx);
            // A closed session saves nothing more, but its loop may still
            // be ending: its file goes once it has.
            let session = self
                .conversations
                .remove(&old_token)
                .map(|c| c.session)
                .unwrap_or(old_session);
            self.remove_when_idle(session, open_id.clone(), cx);
            self.forget_task(&open_id);
        }
        // `reset` above replaces the open conversation's items; report the
        // failures on the new conversation instead of losing them.
        if !failures.is_empty() {
            self.conv_mut().items.push(Item::Error(failures.join("\n")));
        }
        self.refresh_sessions(cx);
        cx.notify();
    }

    /// Drops what remembers a task: Back and Forward, its bell entry, its
    /// draft, the transcripts of its agents, and a rename in progress.
    fn forget_task(&mut self, id: &str) {
        self.session_io.forget(id);
        self.sessions.retain(|s| s.id != id);
        self.nav_back.retain(|s| s != id);
        self.nav_forward.retain(|s| s != id);
        self.inbox.forget(id);
        self.drafts.remove(&DraftKey::Chat(id.to_string()));
        self.forget_attention(id);
        if self
            .renaming
            .as_ref()
            .is_some_and(|(renaming, _)| renaming == id)
        {
            self.renaming = None;
        }
    }

    /// Closes a session and deletes its file once its loop has ended. A
    /// closed session saves nothing again (not even a turn that ends after
    /// the cancellation), so one removal, after the loop is done, is enough.
    /// The loop also removes the id it holds then, which is how a fork that
    /// changed it is cleaned up; `id` is the one the app knew it by.
    fn remove_when_idle(&mut self, session: SessionHandle, id: String, cx: &mut Context<Self>) {
        self.deleting.insert(id.clone());
        session.close();
        cx.spawn(async move |this, cx| {
            // This runs on gpui's executor, not inside a tokio runtime:
            // `tokio::time` panics here (and aborts the app), so the 30s
            // limit is gpui's timer.
            let limit = cx
                .background_executor()
                .timer(std::time::Duration::from_secs(30));
            let timed_out = {
                let idle = std::pin::pin!(session.idle());
                matches!(
                    futures::future::select(idle, limit).await,
                    futures::future::Either::Right(_)
                )
            };
            if timed_out {
                eprintln!("session {id} did not go idle within 30s; deleting its file anyway");
            }
            // Ending the session loop ends its background agents too.
            drop(session);
            let _ = session::remove(&id);
            let _ = this.update(cx, |this, cx| {
                this.deleting.remove(&id);
                this.refresh_sessions(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Opens a session and forks it: the copy goes on, the original stays.
    pub(crate) fn fork_session(&mut self, id: &str, cx: &mut Context<Self>) {
        if id != self.conv().session_id {
            self.go_to_session(id, cx);
        }
        if self.conv().running || id != self.conv().session_id {
            return;
        }
        // The copy is a task in this folder: it comes back to the list if it
        // was removed from it.
        let cwd = self.conv().cwd.clone();
        self.unhide_project(&cwd, cx);
        self.conv().session.send(Command::Fork(None));
    }

    /// Mouse handlers that move the window from an empty part of a top row.
    pub(crate) fn drag_area(&self, el: Stateful<Div>, cx: &mut Context<Self>) -> Stateful<Div> {
        el.on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, window, _| {
                // A button took the press: it is a click, not a drag.
                this.window_drag = !window.default_prevented();
            }),
        )
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(|this, _, _, _| this.window_drag = false),
        )
        .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, window, _| {
            if ev.pressed_button != Some(MouseButton::Left) {
                this.window_drag = false;
            } else if std::mem::take(&mut this.window_drag) {
                window.start_window_move();
            }
        }))
        .on_click(|ev, window, _| {
            if ev.click_count() == 2 && !window.default_prevented() {
                window.titlebar_double_click();
            }
        })
    }

    pub(crate) fn render_sidebar(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let p = style::palette(cx);
        let filter = self
            .sidebar_search
            .as_ref()
            .map(|s| s.read(cx).value().to_string())
            .unwrap_or_default();
        let placeholder = self.new_task_placeholder();
        let fresh = self.fresh(placeholder.as_ref());
        // The sidebar shows one project: the open conversation's. It shows
        // even when it was removed from the list.
        let active = self.project_key(&self.conv().cwd);
        let mut hidden = self.project_hidden.clone();
        hidden.remove(&active);
        if let Some(folder) = self.worktrees.info(&self.conv().cwd) {
            hidden.remove(&folder.key);
        }
        let all = sections(
            &self.sessions,
            &self.conv().cwd,
            "",
            &hidden,
            fresh,
            &self.archived,
            &self.worktrees,
        );
        let switcher = self.render_switcher(&all, &active, &p, cx);
        let mut sections = sections(
            &self.sessions,
            &self.conv().cwd,
            &filter,
            &hidden,
            fresh,
            &self.archived,
            &self.worktrees,
        );
        crate::subagents::add_rows(
            &mut sections,
            &self.subagent_worktrees,
            &self.subagent_tasks,
            &filter,
            &hidden,
            &self.worktrees,
        );
        sections.projects.retain(|p| p.key == active);
        sections.worktrees.retain(|g| g.key == active);
        sections.history.retain(|m| {
            self.worktrees
                .info(&m.cwd)
                .is_some_and(|f| f.project_key == active)
        });
        let controls = self.drag_area(
            h_flex()
                .id("sidebar-controls")
                .h(style::HEADER_HEIGHT)
                .flex_none()
                .pl(style::TRAFFIC_LIGHTS)
                .pr_2()
                .gap_1(),
            cx,
        );
        let searching = !filter.trim().is_empty();
        let history_open = self.history_open || (searching && !sections.history.is_empty());
        v_flex()
            .relative()
            .w(self.sidebar_width)
            .h_full()
            .flex_none()
            .child(
                controls
                    .child(
                        icon_button("toggle-sidebar", IconName::PanelLeft, "Toggle sidebar (⌘B)")
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_sidebar(cx))),
                    )
                    .child(
                        icon_button("back", IconName::ArrowLeft, "Go back (⌘[)")
                            .disabled(self.nav_back.is_empty())
                            .on_click(cx.listener(|this, _, _, cx| this.go_back(cx))),
                    )
                    .child(
                        icon_button("forward", IconName::ArrowRight, "Go forward (⌘])")
                            .disabled(self.nav_forward.is_empty())
                            .on_click(cx.listener(|this, _, _, cx| this.go_forward(cx))),
                    ),
            )
            .child(div().px_2().pb(px(6.)).child(switcher))
            .child(
                v_flex().px_2().pb_1().gap_px().child(
                    nav_row(
                        "new-worktree-task",
                        IconName::Plus,
                        "New task in worktree",
                        &p,
                    )
                    .child(kbd("⇧⌘N", &p))
                    .on_click(
                        cx.listener(|this, _, window, cx| this.new_worktree_task(None, window, cx)),
                    ),
                ),
            )
            .child(
                div()
                    .id("task-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_2()
                    .pb_2()
                    .flex()
                    .flex_col()
                    .gap_px()
                    .children(
                        sections
                            .projects
                            .iter()
                            .enumerate()
                            .map(|(ix, project)| self.render_project(ix, project, &p, cx)),
                    )
                    .child(
                        section_header("Worktrees", &p).pr_0p5().child(
                            icon_button("search-tasks", IconName::Search, "Search worktrees")
                                .size(style::ROW_BUTTON)
                                .rounded(style::RADIUS_SM)
                                .text_color(p.faint)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.toggle_search(window, cx)
                                })),
                        ),
                    )
                    .children(self.sidebar_search.as_ref().map(|s| {
                        div()
                            .px_1()
                            .pb_1()
                            .child(Input::new(s).small().cleanable(true))
                    }))
                    .when(sections.worktrees.is_empty(), |d| {
                        d.child(
                            div()
                                .px_2()
                                .py_1()
                                .type_style(style::UI)
                                .text_color(p.faint)
                                .child(if searching {
                                    "No matching worktrees"
                                } else {
                                    "No worktrees"
                                }),
                        )
                    })
                    .children({
                        let mut rows = Vec::new();
                        for group in &sections.worktrees {
                            for row in &group.rows {
                                rows.push(self.render_worktree_row(row, &p, window, cx));
                            }
                            for row in &group.subagents {
                                rows.push(self.render_subagent_row(row, &p, cx).into_any_element());
                            }
                        }
                        rows
                    })
                    .child(self.render_history_header(history_open, sections.history.len(), &p, cx))
                    .when(history_open, |d| {
                        d.children(
                            sections
                                .history
                                .iter()
                                .map(|meta| self.render_history_row(meta, &p, cx)),
                        )
                    }),
            )
            .child(
                v_flex()
                    .mx_2()
                    .pt_2()
                    .pb_3()
                    .border_t_1()
                    .border_color(p.hairline)
                    .children(self.render_update_row(&p, cx))
                    .child(
                        nav_row("settings", IconName::Settings, "Settings", &p)
                            .text_color(p.muted)
                            .when(self.settings.is_some(), |r| {
                                r.bg(p.selected).text_color(p.ink)
                            })
                            .on_click(
                                cx.listener(|this, _, window, cx| this.toggle_settings(window, cx)),
                            ),
                    ),
            )
            .child(
                // The drag handle on the right edge.
                div()
                    .id("sidebar-resize")
                    .absolute()
                    .top_0()
                    .right(px(-3.))
                    .w(px(6.))
                    .h_full()
                    .cursor_col_resize()
                    .on_drag(SidebarResize, |_, _, _, cx| cx.new(|_| NoDragImage)),
            )
    }

    /// Whether a task in the project `key` needs the user, or ended unseen:
    /// its local chat or one of its worktrees' agents.
    fn project_needs_you(&self, all: &Sections<'_>, key: &Path) -> bool {
        let needs = |meta: &SessionMeta| {
            self.status_at(&meta.id, Some(&meta.cwd))
                .is_some_and(|s| s.needs_user() || s == Status::Done)
        };
        all.projects
            .iter()
            .filter(|p| p.key == key)
            .filter_map(|p| p.local)
            .chain(
                all.worktrees
                    .iter()
                    .filter(|g| g.key == key)
                    .flat_map(|g| g.rows.iter().map(|r| r.meta)),
            )
            .any(needs)
    }

    /// The project switcher on top of the sidebar: a `raised` key with the
    /// open project's monogram, name, branch and worktree count. It opens a
    /// menu of the projects, then Open folder.
    fn render_switcher(
        &self,
        all: &Sections<'_>,
        active: &Path,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let project_cwd = all
            .projects
            .iter()
            .find(|row| row.key == active)
            .map(|row| row.cwd.clone())
            .unwrap_or_else(|| {
                self.worktrees
                    .info(&self.conv().cwd)
                    .map_or_else(|| self.conv().cwd.clone(), |f| f.project_cwd.clone())
            });
        let name = folder_name(&project_cwd);
        let branch = self
            .worktrees
            .info(&project_cwd)
            .and_then(|f| f.branch.clone())
            .filter(|b| !b.is_empty());
        let worktrees = all
            .worktrees
            .iter()
            .filter(|g| g.key == active)
            .map(|g| g.rows.iter().filter(|r| !r.placeholder).count())
            .sum::<usize>();
        let plural = |n: usize| format!("{n} {}", if n == 1 { "worktree" } else { "worktrees" });
        // Outside git there is no branch and nothing to say under the name.
        let caption = match (&branch, worktrees) {
            (Some(b), 0) => Some(b.clone()),
            (Some(b), n) => Some(format!("{b} · {}", plural(n))),
            (None, 0) => None,
            (None, n) => Some(plural(n)),
        };
        let others_need_you = all
            .projects
            .iter()
            .filter(|row| row.key != active)
            .any(|row| self.project_needs_you(all, &row.key));
        // The menu's projects: monogram, name, whether one needs the user.
        let projects: Vec<(PathBuf, String, bool, bool)> = all
            .projects
            .iter()
            .map(|row| {
                let current = row.key == active;
                let needs = !current && self.project_needs_you(all, &row.key);
                (row.cwd.clone(), folder_name(&row.cwd), current, needs)
            })
            .collect();
        let this = cx.entity().downgrade();
        let key = h_flex()
            .w_full()
            .gap(px(10.))
            .child(monogram(&name, px(24.), p))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .items_start()
                    .child(
                        div()
                            .w_full()
                            .truncate()
                            .type_style(style::UI)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.ink)
                            .text_left()
                            .child(name.clone()),
                    )
                    .children(caption.map(|caption| {
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .gap_1()
                            .type_style(style::CAPTION)
                            .text_color(p.faint)
                            .child(Icon::new(Lucide::GitBranch).small().flex_none())
                            .child(div().min_w_0().truncate().child(caption))
                    })),
            )
            .when(others_need_you, |d| d.child(needs_mark(p)))
            .child(
                Icon::new(IconName::ChevronsUpDown)
                    .small()
                    .flex_none()
                    .text_color(p.faint),
            );
        div()
            .w_full()
            .rounded(style::RADIUS_LG)
            .bg(p.raised)
            .shadow(p.raised_shadow())
            .child(
                Button::new("project-switcher")
                    .ghost()
                    .w_full()
                    .h(px(46.))
                    .px(px(8.))
                    .rounded(style::RADIUS_LG)
                    .child(key)
                    .tooltip(project_cwd.display().to_string())
                    .dropdown_menu(move |menu, _, cx| {
                        let p = style::palette(cx);
                        let mut menu = menu.check_side(Side::Right).min_w(px(248.));
                        for (cwd, name, current, needs) in &projects {
                            let (this, cwd) = (this.clone(), cwd.clone());
                            let (name, needs) = (name.clone(), *needs);
                            menu = menu.item(
                                PopupMenuItem::element(move |_, _| {
                                    h_flex()
                                        .w_full()
                                        .gap(px(10.))
                                        .child(monogram(&name, px(20.), &p))
                                        .child(
                                            div().flex_1().min_w_0().truncate().child(name.clone()),
                                        )
                                        .when(needs, |d| d.child(needs_mark(&p)))
                                })
                                .checked(*current)
                                .on_click(move |_, window, cx| {
                                    let _ = this.update(cx, |this, cx| {
                                        this.pick_project(cwd.clone(), window, cx)
                                    });
                                }),
                            );
                        }
                        let this = this.clone();
                        menu.separator().item(
                            PopupMenuItem::element(move |_, _| {
                                h_flex()
                                    .w_full()
                                    .gap(px(10.))
                                    .child(
                                        h_flex().size(px(20.)).flex_none().justify_center().child(
                                            Icon::new(IconName::FolderOpen)
                                                .medium()
                                                .text_color(p.muted),
                                        ),
                                    )
                                    .child(div().flex_1().child("Open folder"))
                                    .child(kbd("⌘O", &p))
                            })
                            .on_click(move |_, window, cx| {
                                let _ = this.update(cx, |this, cx| this.open_folder(window, cx));
                            }),
                        )
                    }),
            )
            .into_any_element()
    }

    /// Switches the sidebar to a project picked in the switcher and opens
    /// its local chat; the app opens on it next time. The home screen's
    /// composer works on the switcher's project, so a fresh "New task in
    /// worktree" carries over: it becomes one in the picked project.
    pub(crate) fn pick_project(
        &mut self,
        cwd: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        launch::remember_folder(&cwd);
        self.unhide_project(&cwd, cx);
        if self.is_empty_new_task() && self.worktree_draft().is_some() && !self.creating_worktree()
        {
            if self.project_key(&self.conv().cwd) != self.project_key(&cwd) {
                // What is typed moves with it.
                let moved = self.take_draft(cx);
                self.new_worktree_task(Some(cwd), window, cx);
                if !moved.is_empty() {
                    self.stash_draft(cx);
                    self.show_draft(moved);
                }
                return;
            }
            // The draft already works on it: just back to its composer.
            if self.settings.take().is_some() {
                let cur = self.conv().session_id.clone();
                self.inbox.mark_read(&cur);
            }
            // As after any switch: a drawer over the whole panel would hide it.
            self.reveal_conversation = true;
            self.focus_home(window, cx);
            cx.notify();
            return;
        }
        self.open_project(cwd, window, cx);
    }

    /// In place of the composer for a conversation from History: it can't
    /// be continued, and the project's local chat is a click away.
    pub(crate) fn render_history_note(
        &self,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.read_only() {
            return None;
        }
        Some(
            h_flex()
                .id("history-note")
                .w_full()
                .px_4()
                .py_3()
                .gap_2()
                .rounded(px(24.))
                .border_1()
                .border_color(p.hairline)
                .text_sm()
                .text_color(p.muted)
                .child(Icon::new(Lucide::Archive).medium().flex_none())
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child("From History: read only. Continue in the project's local chat."),
                )
                .child(
                    Button::new("history-open-local")
                        .ghost()
                        .small()
                        .icon(crate::task_worktree::checkout_icon(false))
                        .label("Local chat")
                        .on_click(
                            cx.listener(|this, _, window, cx| this.open_local_chat(window, cx)),
                        ),
                )
                .into_any_element(),
        )
    }

    /// HISTORY's header: collapsed by default, a click opens it.
    fn render_history_header(
        &self,
        open: bool,
        count: usize,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        h_flex()
            .id("history-header")
            .mt_4()
            .h(px(28.))
            .pl(px(8.))
            .pr(px(10.))
            .gap(px(6.))
            .rounded(style::RADIUS_SM)
            .cursor_pointer()
            .type_style(style::CAPTION)
            .font_weight(FontWeight::MEDIUM)
            .text_color(p.faint)
            .hover(|d| d.text_color(p.muted))
            .child(
                Icon::new(if open {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                })
                .small(),
            )
            .child(div().flex_1().child("History"))
            .when(count > 0, |d| d.child(div().child(count.to_string())))
            .on_click(cx.listener(|this, _, _, cx| {
                this.history_open = !this.history_open;
                cx.notify();
            }))
    }

    /// Offers a newer release found by the updater: download it, then
    /// restart to install it.
    fn render_update_row(&self, p: &Palette, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        let updater = self.updater.read(cx);
        let release = updater.offered()?;
        let (label, color) = match &updater.state {
            update::State::Downloading { got, .. } => (
                format!(
                    "Downloading {}… {}",
                    release.version,
                    update::megabytes(got.load(std::sync::atomic::Ordering::Relaxed))
                ),
                p.muted,
            ),
            update::State::Ready { .. } => ("Restart to update".to_string(), p.success),
            update::State::Failed { .. } => ("Update failed".to_string(), p.danger),
            _ => (format!("Update to {}", release.version), p.success),
        };
        Some(
            h_flex()
                .id("update")
                .w_full()
                .h(style::ROW_HEIGHT)
                .pl(px(8.))
                .pr(px(10.))
                .gap_2()
                .rounded(style::RADIUS_SM)
                .type_style(style::UI)
                .cursor_pointer()
                .hover(|d| d.bg(p.hover))
                .child(Icon::new(Lucide::CircleArrowUp).medium().text_color(color))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(color)
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .child(label),
                )
                .on_click(cx.listener(|this, _, window, cx| this.update_clicked(window, cx))),
        )
    }

    fn toggle_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.sidebar_search.take().is_none() {
            let input = cx.new(|cx| InputState::new(window, cx).placeholder("Search tasks"));
            input.update(cx, |s, cx| s.focus(window, cx));
            let sub = cx.subscribe(&input, |_, _, _: &InputEvent, cx| cx.notify());
            self._subscriptions.push(sub);
            self.sidebar_search = Some(input);
        }
        cx.notify();
    }

    /// The project's local chat: read-only (an eye) unless the project lets
    /// it edit, and when it was last used; the branch shows in the switcher.
    /// A click opens the chat, making it if there is none.
    fn render_project(
        &self,
        ix: usize,
        project: &ProjectRow<'_>,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let group = SharedString::from(format!("project-{ix}"));
        let local = project.local;
        let selected =
            self.settings.is_none() && local.is_some_and(|meta| meta.id == self.conv().session_id);
        let status = local.and_then(|meta| self.status_at(&meta.id, Some(&meta.cwd)));
        let unread = local.is_some_and(|meta| self.inbox.unread(&meta.id).is_some());
        // A git checkout's local chat doesn't edit unless the project lets it.
        let git = self
            .worktrees
            .info(&project.cwd)
            .is_some_and(|f| f.branch.as_deref().is_some_and(|b| !b.is_empty()));
        let no_edits = git && !self.local_edits_allowed_in(&project.cwd);
        let time = local
            .filter(|_| !project.fresh)
            .map(|meta| style::short_ago(meta.updated_at));
        // One menu, opened from the ⋯ button or by right-clicking the row.
        let this = cx.entity().downgrade();
        let menu_cwd = project.cwd.clone();
        let has_tasks = self.sessions.iter().any(|s| {
            self.worktrees
                .info(&s.cwd)
                .is_some_and(|f| f.project_key == project.key)
        });
        let menu: RowMenu = Rc::new(move |menu, _, _| {
            let (hide, delete, task) = (this.clone(), this.clone(), this.clone());
            let (a, b, c) = (menu_cwd.clone(), menu_cwd.clone(), menu_cwd.clone());
            menu.item(
                PopupMenuItem::new("New task in worktree")
                    .icon(Icon::new(Lucide::CirclePlus).medium())
                    .on_click(move |_, window, cx| {
                        let _ = task.update(cx, |this, cx| {
                            this.new_worktree_task(Some(c.clone()), window, cx)
                        });
                    }),
            )
            .item(
                PopupMenuItem::new("Remove from list")
                    .icon(Icon::new(Lucide::EyeOff).medium())
                    .on_click(move |_, window, cx| {
                        let _ = hide.update(cx, |this, cx| this.hide_project(&a, window, cx));
                    }),
            )
            .separator()
            .item(
                PopupMenuItem::new("Delete all tasks…")
                    .icon(Icon::new(Lucide::Trash).medium())
                    .danger()
                    .disabled(!has_tasks)
                    .on_click(move |_, window, cx| {
                        let _ = delete
                            .update(cx, |this, cx| this.confirm_delete_project(&b, window, cx));
                    }),
            )
        });
        let (button_menu, row_menu) = (menu.clone(), menu);
        let open_cwd = project.cwd.clone();
        let row = h_flex()
            .id(("project", ix))
            .group(group.clone())
            .relative()
            .w_full()
            .h(style::ROW_HEIGHT)
            .pl(px(8.))
            .pr(px(10.))
            .gap_2()
            .rounded(style::RADIUS_SM)
            .cursor_pointer()
            .type_style(style::UI)
            .text_color(p.ink_2)
            .when(selected, |d| d.bg(p.selected).text_color(p.ink))
            .when(!selected, |d| d.hover(|d| d.bg(p.hover)))
            .child(mark_box(
                Icon::new(crate::task_worktree::checkout_icon(false))
                    .medium()
                    .text_color(p.muted),
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .when(unread, |d| d.text_color(p.ink).font_weight(style::EMPHASIS))
                    .child("Local chat"),
            )
            .children(status.map(|s| status_mark(s, p)))
            .child(
                h_flex()
                    .flex_none()
                    .gap_2()
                    .type_style(style::CAPTION)
                    .text_color(p.faint)
                    .group_hover(group.clone(), |s| s.invisible())
                    .children(time),
            )
            .child(
                div()
                    .id(("project-menu-slot", ix))
                    .absolute()
                    .right_1()
                    .invisible()
                    .group_hover(group, |s| s.visible())
                    .child(
                        row_icon_button(("project-menu", ix), IconName::Ellipsis)
                            .on_click(|_, _, cx| cx.stop_propagation())
                            .dropdown_menu(move |menu, window, cx| button_menu(menu, window, cx)),
                    ),
            )
            .tooltip({
                let path = format!(
                    "{}\n{}",
                    if no_edits {
                        "Local chat: code changes go to worktrees"
                    } else {
                        "Local chat: edits this checkout"
                    },
                    project.cwd.display()
                );
                move |window, cx| {
                    gpui_kit::component::tooltip::Tooltip::new(path.clone()).build(window, cx)
                }
            })
            .on_click(cx.listener(move |this, ev: &ClickEvent, window, cx| {
                if ev.standard_click() {
                    this.open_project(open_cwd.clone(), window, cx);
                }
            }));
        div()
            .id(("project-context", ix))
            .w_full()
            .child(row)
            .context_menu(move |menu, window, cx| row_menu(menu, window, cx))
            .into_any_element()
    }

    /// A worktree's agent: its state, its branch, its PR or issue and when
    /// it last worked.
    fn render_worktree_row(
        &self,
        row: &WorktreeRow<'_>,
        p: &Palette,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let meta = row.meta;
        if let Some((_, input)) = self.renaming.as_ref().filter(|(r, _)| *r == meta.id) {
            return div()
                .id(SharedString::from(format!("session-rename-{}", meta.id)))
                .pl(px(20.))
                .pr_1()
                .py_0p5()
                .child(Input::new(input).small())
                .into_any_element();
        }
        let id = meta.id.clone();
        let selected = meta.id == self.conv().session_id && self.settings.is_none();
        let status = self.status_at(&meta.id, Some(&meta.cwd));
        let pr = self.pr_for(&meta.cwd);
        let unread = self.inbox.unread(&meta.id).is_some();
        let linked = self.worktrees.linked(&meta.cwd);
        let branch = linked
            .as_ref()
            .map(|w| w.branch.clone())
            .filter(|b| !b.is_empty());
        let label = if row.placeholder && linked.is_none() {
            "New worktree".to_string()
        } else {
            branch.clone().unwrap_or_else(|| folder_name(&meta.cwd))
        };
        let number = match pr {
            Some(pr) => Some((Lucide::GitPullRequest, pr.number)),
            None => issue_number(&meta.title, branch.as_deref().unwrap_or(""))
                .map(|n| (Lucide::CircleDot, n)),
        };
        let group = SharedString::from(format!("session-{}", meta.id));
        // A worktree on disk: Update from main waits until nothing works
        // there; Delete (which stops its agent) only for git work under way.
        let ending = self.ending_task(&meta.cwd);
        let end = self.can_end_task(&meta.cwd).then(|| {
            let git_busy = ending || self.updating_from_main(&meta.cwd);
            WorktreeMenu {
                cwd: meta.cwd.clone(),
                update_off: git_busy || self.folder_busy(&meta.cwd),
                delete_off: git_busy,
            }
        });
        let menu = (!row.placeholder).then(|| Self::session_menu(cx, meta.id.clone(), end));
        let mark = if ending {
            working_mark(p)
        } else {
            worktree_mark(status, pr.map(|pr| pr.state), p)
        };
        let needs = !ending && status.is_some_and(|s| s.needs_user());
        let state = if ending {
            "Deleting…".to_string()
        } else {
            match status {
                Some(s) => self.status_detail(&meta.id, s),
                None if pr.is_some_and(|pr| pr.state == PrState::Open) => {
                    pr.map(Pr::describe).unwrap_or_default()
                }
                None => "Stopped".to_string(),
            }
        };
        let tip = format!("{} · {state}", title_of(meta));
        let body = h_flex()
            .id(SharedString::from(format!("session-{}", meta.id)))
            .group(group.clone())
            .relative()
            .w_full()
            .h(style::ROW_HEIGHT)
            .pl(px(8.))
            .pr(px(10.))
            .gap_2()
            .rounded(style::RADIUS_SM)
            .cursor_pointer()
            .type_style(style::UI)
            .text_color(p.ink_2)
            .when(selected, |d| d.bg(p.selected).text_color(p.ink))
            .when(!selected, |d| d.hover(|d| d.bg(p.hover)))
            .child(mark)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .when(unread || needs, |d| {
                        d.text_color(p.ink).font_weight(style::EMPHASIS)
                    })
                    .child(label),
            )
            .child(
                h_flex()
                    .flex_none()
                    .gap_2()
                    .type_style(style::CAPTION)
                    .text_color(p.faint)
                    .group_hover(group.clone(), |s| s.invisible())
                    .children(number.map(|(icon, n)| {
                        h_flex()
                            .gap_0p5()
                            .child(Icon::new(icon).small())
                            .child(format!("#{n}"))
                    }))
                    .when(!row.placeholder, |d| {
                        d.child(style::short_ago(meta.updated_at))
                    }),
            )
            .tooltip(move |window, cx| {
                gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
            });
        let body = match menu.clone() {
            Some(button_menu) => body.child(
                div()
                    .id(SharedString::from(format!("session-menu-slot-{}", meta.id)))
                    .absolute()
                    .right_1()
                    .invisible()
                    .group_hover(group, |s| s.visible())
                    .child(
                        row_icon_button(
                            SharedString::from(format!("session-menu-{}", meta.id)),
                            IconName::Ellipsis,
                        )
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .dropdown_menu(move |menu, window, cx| button_menu(menu, window, cx)),
                    ),
            ),
            None => body,
        };
        let body = body.on_click(cx.listener(move |this, ev: &ClickEvent, _, cx| {
            // A right-click opens the menu on this row; it must not also
            // switch to the task.
            if ev.standard_click() {
                this.open_from_list(&id, cx);
            }
        }));
        // The same tree every frame, with the same ids: the ⋯ menu and the
        // right-click menu keep their state across renders.
        let host = div()
            .id(SharedString::from(format!("session-context-{}", meta.id)))
            .w_full()
            .child(body);
        match menu {
            Some(builder) => host
                .context_menu(move |menu, window, cx| builder(menu, window, cx))
                .into_any_element(),
            None => host.into_any_element(),
        }
    }

    /// A conversation in History: its title and when it last changed. It
    /// opens read-only; its only action is Delete.
    fn render_history_row(
        &self,
        meta: &SessionMeta,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = meta.id.clone();
        let selected = meta.id == self.conv().session_id && self.settings.is_none();
        let group = SharedString::from(format!("history-{}", meta.id));
        let this = cx.entity().downgrade();
        let delete_id = meta.id.clone();
        let menu: RowMenu = Rc::new(move |menu, _, _| {
            let (this, id) = (this.clone(), delete_id.clone());
            menu.item(
                PopupMenuItem::new("Delete")
                    .icon(Icon::new(Lucide::Trash).medium())
                    .danger()
                    .on_click(move |_, _, cx| {
                        let _ = this.update(cx, |this, cx| this.delete_session(&id, cx));
                    }),
            )
        });
        let (button_menu, row_menu) = (menu.clone(), menu);
        let tip = format!(
            "{} · {}",
            folder_name(
                &self
                    .worktrees
                    .info(&meta.cwd)
                    .map_or_else(|| meta.cwd.clone(), |f| f.project_cwd.clone())
            ),
            meta.cwd.display()
        );
        let row = h_flex()
            .id(SharedString::from(format!("history-row-{}", meta.id)))
            .group(group.clone())
            .relative()
            .w_full()
            .h(style::ROW_HEIGHT)
            .pl(px(30.))
            .pr(px(10.))
            .gap_2()
            .rounded(style::RADIUS_SM)
            .cursor_pointer()
            .type_style(style::UI)
            .text_color(p.faint)
            .when(selected, |d| d.bg(p.selected))
            .when(!selected, |d| d.hover(|d| d.bg(p.hover)))
            .child(div().flex_1().min_w_0().truncate().child(title_of(meta)))
            .child(
                div()
                    .flex_none()
                    .type_style(style::CAPTION)
                    .text_color(p.faint)
                    .group_hover(group.clone(), |s| s.invisible())
                    .child(style::short_ago(meta.updated_at)),
            )
            .child(
                div()
                    .id(SharedString::from(format!("history-menu-slot-{}", meta.id)))
                    .absolute()
                    .right_1()
                    .invisible()
                    .group_hover(group, |s| s.visible())
                    .child(
                        row_icon_button(
                            SharedString::from(format!("history-menu-{}", meta.id)),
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
                if ev.standard_click() {
                    this.open_from_list(&id, cx);
                }
            }));
        div()
            .id(SharedString::from(format!("history-context-{}", meta.id)))
            .w_full()
            .child(row)
            .context_menu(move |menu, window, cx| row_menu(menu, window, cx))
            .into_any_element()
    }

    /// Rename, Fork, then for a worktree on disk Update from main, and
    /// Delete: the ⋯ button's menu and the menu a right-click on the row
    /// opens are the same one. Deleting a worktree's chat removes the
    /// worktree too, after the dialog that says what that loses; Delete is
    /// all there is to ending a worktree, since both are the same thing.
    fn session_menu(cx: &mut Context<Self>, id: String, worktree: Option<WorktreeMenu>) -> RowMenu {
        let this = cx.entity().downgrade();
        Rc::new(move |menu, _, _| {
            let (rename, fork, delete) = (this.clone(), this.clone(), this.clone());
            let (a, b, c) = (id.clone(), id.clone(), id.clone());
            let updating = this.clone();
            let worktree = worktree.clone();
            let delete_off = worktree.as_ref().is_some_and(|w| w.delete_off);
            let delete_in = worktree.as_ref().map(|w| w.cwd.clone());
            menu.item(
                PopupMenuItem::new("Rename")
                    .icon(Icon::new(Lucide::Pencil).medium())
                    .on_click(move |_, window, cx| {
                        let _ =
                            rename.update(cx, |this, cx| this.start_rename(a.clone(), window, cx));
                    }),
            )
            .item(
                PopupMenuItem::new("Fork")
                    .icon(Icon::new(Lucide::GitFork).medium())
                    .on_click(move |_, _, cx| {
                        let _ = fork.update(cx, |this, cx| this.fork_session(&b, cx));
                    }),
            )
            .when_some(worktree, |menu, w| {
                // Merges origin's main into the task's branch now.
                menu.item(
                    PopupMenuItem::new("Update from main")
                        .icon(Icon::new(Lucide::GitMerge).medium())
                        .disabled(w.update_off)
                        .on_click(move |_, window, cx| {
                            let _ = updating.update(cx, |this, cx| {
                                this.update_from_main(w.cwd.clone(), window, cx)
                            });
                        }),
                )
            })
            .separator()
            .item(
                PopupMenuItem::new(if delete_in.is_some() {
                    "Delete…"
                } else {
                    "Delete"
                })
                .icon(Icon::new(Lucide::Trash).medium())
                .danger()
                .disabled(delete_off)
                .on_click(move |_, window, cx| {
                    let _ = delete.update(cx, |this, cx| match delete_in.clone() {
                        Some(cwd) => this.confirm_end_task(cwd, c.clone(), window, cx),
                        None => this.delete_session(&c, cx),
                    });
                }),
            )
        })
    }
}

/// A worktree row's git actions, for its menu.
#[derive(Clone)]
struct WorktreeMenu {
    cwd: PathBuf,
    /// Update from main waits: something works there, or git is busy.
    update_off: bool,
    /// Delete waits: the worktree is being removed or updated.
    delete_off: bool,
}

/// A group label: sentence case in `faint`, `space-4` above it.
fn section_header(label: &'static str, p: &Palette) -> Div {
    h_flex()
        .mt_4()
        .h(px(28.))
        .pl(px(8.))
        .pr(px(10.))
        .gap(px(6.))
        .type_style(style::CAPTION)
        .font_weight(FontWeight::MEDIUM)
        .text_color(p.faint)
        .child(div().flex_1().child(label))
}

/// A keyboard shortcut: mono, faint, in a hairline ring.
pub(crate) fn kbd(keys: &'static str, p: &Palette) -> Div {
    div()
        .flex_none()
        .px(px(5.))
        .rounded(style::RADIUS_XS)
        .shadow(p.hairline_ring())
        .font_family(crate::fonts::mono())
        .text_size(px(11.))
        .line_height(px(16.))
        .text_color(p.faint)
        .child(keys)
}

/// A worktree agent's state: working, needing the user, done with its PR
/// open, or stopped.
fn worktree_mark(status: Option<Status>, pr: Option<PrState>, p: &Palette) -> AnyElement {
    if let Some(s) = status {
        return status_mark(s, p);
    }
    // In review: the PR icon in success. Stopped: a pause in faint.
    let (icon, color) = if pr == Some(PrState::Open) {
        (Lucide::GitPullRequest, p.success)
    } else {
        (Lucide::Pause, p.faint)
    };
    mark_box(Icon::new(icon).medium().text_color(color))
}

/// A row in the sidebar's top section: icon, label, and what follows.
fn nav_row(
    id: &'static str,
    icon: impl Into<Icon>,
    label: &'static str,
    p: &Palette,
) -> Stateful<Div> {
    h_flex()
        .id(id)
        .w_full()
        .h(style::ROW_HEIGHT)
        .pl(px(8.))
        .pr(px(10.))
        .gap_2()
        .rounded(style::RADIUS_SM)
        .cursor_pointer()
        .type_style(style::UI)
        .text_color(p.ink_2)
        .hover(|d| d.bg(p.hover))
        .child(Icon::new(icon).medium().text_color(p.muted))
        .child(div().flex_1().truncate().child(label))
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use agentex_core::session::SessionMeta;

    use std::collections::HashSet;

    use super::{
        Fresh, folder_name, issue_number, projects, projects_with_worktrees, read_archived,
        sections, title_of, write_archived,
    };
    use crate::worktree::WorktreeMap;
    use crate::worktree::fixtures::{cleanup, git, nested_worktrees};

    fn meta(id: &str, cwd: &str, title: &str) -> SessionMeta {
        SessionMeta {
            id: id.into(),
            cwd: cwd.into(),
            title: title.into(),
            provider: "p".into(),
            model: "m".into(),
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn delayed_renames_survive_switches_and_stale_scans() {
        let mut titles = crate::titles::Titles::default();
        let scan = |a, b| vec![meta("a", "/", a), meta("b", "/", b)];
        let mut rows = scan("old a", "old b");
        let a = titles.begin("a", "new a", &mut rows);
        assert!(titles.pending("a")); // switching to b must park a
        let b = titles.begin("b", "new b", &mut rows);
        let delayed = titles.revision();
        titles.apply(delayed, scan("old a", "old b"), &mut rows);
        assert_eq!(rows[0].title, "new a");
        assert_eq!(rows[1].title, "new b");

        assert!(titles.finish("a", a));
        titles.apply(titles.revision(), scan("new a", "old b"), &mut rows);
        titles.apply(delayed, scan("old a", "old b"), &mut rows);
        assert_eq!(rows[0].title, "new a");
        assert_eq!(rows[1].title, "new b");
        // b failed. Its next scan restores the persisted title.
        assert!(titles.finish("b", b));
        titles.apply(titles.revision(), scan("new a", "old b"), &mut rows);
        assert_eq!(rows[1].title, "old b");
    }

    #[test]
    fn successive_renames_only_release_the_latest_request() {
        let mut titles = crate::titles::Titles::default();
        let scan = |name| vec![meta("id", "/", name)];
        let mut rows = scan("original");
        let first = titles.begin("id", "first", &mut rows);
        let second = titles.begin("id", "second", &mut rows);
        assert!(!titles.finish("id", first));
        titles.apply(titles.revision(), scan("first"), &mut rows);
        assert_eq!(rows[0].title, "second");
        assert!(titles.finish("id", second));
        titles.apply(titles.revision(), scan("first"), &mut rows);
        assert_eq!(rows[0].title, "first");
        assert!(!titles.pending("id"));

        // A synchronous rename of the now inactive session also invalidates
        // a scan started before the write.
        let delayed = titles.revision();
        titles.invalidate_scans();
        titles.apply(titles.revision(), scan("inactive"), &mut rows);
        titles.apply(delayed, scan("first"), &mut rows);
        assert_eq!(rows[0].title, "inactive");
    }

    #[test]
    fn projects_group_sessions_by_folder_in_order() {
        let sessions = [
            meta("a", "/w/one", "fix login"),
            meta("b", "/w/two", "add docs"),
            meta("c", "/w/one", "refactor"),
        ];
        let got = projects(&sessions, Path::new("/w/one"), "", &[]);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].cwd, Path::new("/w/one"));
        let ids: Vec<_> = got[0].sessions.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["a", "c"]);
        assert_eq!(got[1].sessions[0].id, "b");
    }

    #[test]
    fn the_current_folder_is_listed_without_sessions() {
        let sessions = [meta("a", "/w/one", "x")];
        let got = projects(&sessions, Path::new("/w/new"), "", &[]);
        assert_eq!(got[0].cwd, Path::new("/w/new"));
        assert!(got[0].sessions.is_empty());
        assert_eq!(got.len(), 2);
    }

    #[test]
    fn search_filters_titles_and_hides_empty_projects() {
        let sessions = [
            meta("a", "/w/one", "Fix Login"),
            meta("b", "/w/two", "docs"),
        ];
        let got = projects(&sessions, Path::new("/w/new"), "login", &[]);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].sessions[0].id, "a");
    }

    #[test]
    fn hidden_folders_are_left_out() {
        let sessions = [
            meta("a", "/w/one", "fix login"),
            meta("b", "/w/two", "add docs"),
        ];
        let hidden = [PathBuf::from("/w/one")];
        let got = projects(&sessions, Path::new("/w/new"), "", &hidden);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].cwd, Path::new("/w/new"));
        assert_eq!(got[1].cwd, Path::new("/w/two"));
        // Searching doesn't bring a hidden folder back either.
        let got = projects(&sessions, Path::new("/w/one"), "login", &hidden);
        assert!(got.is_empty());
    }

    #[test]
    fn hiding_the_current_folder_leaves_it_out() {
        let sessions = [meta("a", "/w/one", "x")];
        let hidden = [PathBuf::from("/w/one")];
        let got = projects(&sessions, Path::new("/w/one"), "", &hidden);
        assert!(got.is_empty());
    }

    #[test]
    fn untitled_sessions_read_new_task() {
        assert_eq!(title_of(&meta("a", "/", "  ")), "New task");
        assert_eq!(folder_name(Path::new("/w/one")), "one");
        assert_eq!(folder_name(Path::new("/")), "/");
    }

    fn worktree_map(main: &str, wt: &str) -> WorktreeMap {
        let mut map = WorktreeMap::default();
        map.refresh_at_for_test(
            [PathBuf::from(main), PathBuf::from(wt)],
            std::env::temp_dir()
                .join(format!("agentex-sidebar-cache-{}", std::process::id()))
                .join("worktrees.json"),
        );
        map
    }

    #[test]
    fn worktree_sessions_group_under_the_main_project() {
        let dir = std::env::temp_dir().join(format!("agentex-sidebar-test-{}", std::process::id()));
        let main = dir.join("main");
        let wt = dir.join("feature");
        std::fs::create_dir_all(main.join(".git/worktrees/feature")).unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join(".git"), "gitdir: ../main/.git/worktrees/feature\n").unwrap();
        std::fs::write(main.join(".git/worktrees/feature/commondir"), "../..\n").unwrap();
        std::fs::write(
            main.join(".git/worktrees/feature/HEAD"),
            "ref: refs/heads/fix-200\n",
        )
        .unwrap();
        let sessions = [
            meta("a", main.to_str().unwrap(), "main task"),
            meta("b", wt.to_str().unwrap(), "worktree task"),
        ];
        let mut map = worktree_map(main.to_str().unwrap(), wt.to_str().unwrap());
        let got = projects_with_worktrees(&sessions, &main, "", &Default::default(), &map);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].cwd, main);
        assert_eq!(got[0].sessions.len(), 2);
        assert_eq!(got[0].sessions[1].id, "b");
        assert_eq!(map.linked(&wt).unwrap().branch, "fix-200");

        // Removing the folder keeps its cached grouping, but marks it gone.
        std::fs::remove_dir_all(&wt).unwrap();
        // Rendering consumes the cached value; only refresh stats the folder.
        assert!(map.linked(&wt).unwrap().exists);
        let got = projects_with_worktrees(&sessions, &main, "", &Default::default(), &map);
        assert_eq!(got.len(), 1);
        map.refresh_at_for_test(
            [main.clone(), wt.clone()],
            std::env::temp_dir()
                .join(format!("agentex-sidebar-cache-{}", std::process::id()))
                .join("worktrees.json"),
        );
        assert_eq!(
            crate::worktree::path_key(&map.linked(&wt).unwrap().main_cwd),
            crate::worktree::path_key(&main)
        );
        assert!(!map.linked(&wt).unwrap().exists);
        let got = projects_with_worktrees(&sessions, &main, "", &Default::default(), &map);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].sessions.len(), 2);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn worktree_sections_respect_hidden_folders_and_the_fresh_task() {
        let dir =
            std::env::temp_dir().join(format!("agentex-sidebar-hidden-{}", std::process::id()));
        let main = dir.join("main");
        let wt = dir.join("feature");
        std::fs::create_dir_all(main.join(".git/worktrees/feature")).unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join(".git"), "gitdir: ../main/.git/worktrees/feature\n").unwrap();
        std::fs::write(main.join(".git/worktrees/feature/commondir"), "../..\n").unwrap();
        std::fs::write(
            main.join(".git/worktrees/feature/HEAD"),
            "ref: refs/heads/side\n",
        )
        .unwrap();
        let map = worktree_map(main.to_str().unwrap(), wt.to_str().unwrap());
        let new_task = meta("new", wt.to_str().unwrap(), "");
        let fresh = Some(Fresh {
            meta: &new_task,
            worktree: false,
        });
        let none = Default::default();
        let got = sections(&[], &main, "", &none, fresh, &none_ids(), &map);
        assert_eq!(got.projects.len(), 1);
        assert_eq!(got.projects[0].cwd, main);
        assert!(got.projects[0].local.is_none());
        assert_eq!(got.worktrees.len(), 1);
        assert!(got.worktrees[0].rows[0].placeholder);
        let hidden = [crate::worktree::path_key(&main)].into_iter().collect();
        let got = sections(&[], &main, "", &hidden, fresh, &none_ids(), &map);
        assert!(got.projects.is_empty() && got.worktrees.is_empty());
        let project_key = crate::worktree::path_key(&main);
        assert!(
            map.info(&wt)
                .unwrap()
                .in_project(&project_key, &Default::default())
        );
        let hidden_worktree = [crate::worktree::path_key(&wt)].into_iter().collect();
        assert!(
            !map.info(&wt)
                .unwrap()
                .in_project(&project_key, &hidden_worktree)
        );
        let hidden_main = [project_key].into_iter().collect();
        assert!(
            !map.info(&wt)
                .unwrap()
                .in_project(&crate::worktree::path_key(&main), &hidden_main)
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn removed_nested_worktree_session_groups_under_main() {
        let (main, live, gone) = nested_worktrees("sidebar-nested");
        let sessions = [
            meta("live", live.to_str().unwrap(), "in the live worktree"),
            meta("gone", gone.to_str().unwrap(), "in a worktree made from it"),
        ];
        let file = main.parent().unwrap().join("worktrees.json");
        let mut map = WorktreeMap::default();
        map.refresh_at_for_test([live.clone(), gone.clone()], file.clone());
        let got = projects_with_worktrees(&sessions, &live, "", &Default::default(), &map);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].sessions.len(), 2);

        // B was created from A; removing it must not split it off from main.
        git(
            &live,
            &["worktree", "remove", "--force", gone.to_str().unwrap()],
        );
        let mut fresh = WorktreeMap::default();
        fresh.refresh_at_for_test([live.clone(), gone.clone()], file);
        let got = projects_with_worktrees(&sessions, &live, "", &Default::default(), &fresh);
        assert_eq!(got.len(), 1);
        assert_eq!(
            crate::worktree::path_key(&got[0].cwd),
            crate::worktree::path_key(&main)
        );
        let ids: Vec<_> = got[0].sessions.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["live", "gone"]);
        assert!(!fresh.linked(&gone).unwrap().exists);
        cleanup(&main);
    }

    fn none_ids() -> HashSet<String> {
        HashSet::new()
    }

    fn at(id: &str, cwd: &str, title: &str, updated_at: u64) -> SessionMeta {
        SessionMeta {
            updated_at,
            ..meta(id, cwd, title)
        }
    }

    fn map_of(sessions: &[SessionMeta], current: &Path, tag: &str) -> WorktreeMap {
        let mut map = WorktreeMap::default();
        map.refresh_at_for_test(
            sessions
                .iter()
                .map(|s| s.cwd.clone())
                .chain([current.to_path_buf()]),
            std::env::temp_dir()
                .join(format!("agentex-sections-{tag}-{}", std::process::id()))
                .join("worktrees.json"),
        );
        map
    }

    /// A main checkout with linked worktrees `names`, without running git.
    fn fake_repo(tag: &str, names: &[&str]) -> (PathBuf, Vec<PathBuf>) {
        let dir =
            std::env::temp_dir().join(format!("agentex-sections-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let main = dir.join("main");
        std::fs::create_dir_all(main.join(".git")).unwrap();
        std::fs::write(main.join(".git/HEAD"), "ref: refs/heads/develop\n").unwrap();
        let mut out = Vec::new();
        for name in names {
            let admin = main.join(".git/worktrees").join(name);
            let wt = dir.join(name);
            std::fs::create_dir_all(&admin).unwrap();
            std::fs::create_dir_all(&wt).unwrap();
            std::fs::write(
                wt.join(".git"),
                format!("gitdir: ../main/.git/worktrees/{name}\n"),
            )
            .unwrap();
            std::fs::write(admin.join("commondir"), "../..\n").unwrap();
            std::fs::write(admin.join("HEAD"), format!("ref: refs/heads/{name}\n")).unwrap();
            out.push(wt);
        }
        (main, out)
    }

    #[test]
    fn each_project_has_one_local_chat_and_the_rest_is_history() {
        let sessions = [
            at("old", "/w/one", "older chat", 10),
            at("two", "/w/two", "other project", 20),
            at("new", "/w/one", "newest chat", 30),
            at("cleared", "/w/one", "cleared #12", 40),
        ];
        let map = map_of(&sessions, Path::new("/w/three"), "local");
        let archived: HashSet<String> = ["cleared".to_string()].into();
        let got = sections(
            &sessions,
            Path::new("/w/three"),
            "",
            &Default::default(),
            None,
            &archived,
            &map,
        );
        let projects: Vec<_> = got
            .projects
            .iter()
            .map(|p| (p.cwd.clone(), p.local.map(|m| m.id.as_str())))
            .collect();
        assert_eq!(
            projects,
            [
                (PathBuf::from("/w/three"), None),
                (PathBuf::from("/w/one"), Some("new")),
                (PathBuf::from("/w/two"), Some("two")),
            ]
        );
        assert!(got.worktrees.is_empty());
        let history: Vec<_> = got.history.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(history, ["cleared", "old"]);
        // Searching narrows History, never the projects.
        let got = sections(
            &sessions,
            Path::new("/w/three"),
            "older",
            &Default::default(),
            None,
            &archived,
            &map,
        );
        assert_eq!(got.projects.len(), 3);
        assert_eq!(got.history.len(), 1);
        assert_eq!(got.history[0].id, "old");
    }

    #[test]
    fn the_fresh_task_takes_the_local_slot_unless_it_goes_to_a_worktree() {
        let sessions = [at("saved", "/w/one", "the chat", 10)];
        let map = map_of(&sessions, Path::new("/w/one"), "fresh");
        let fresh_meta = at("fresh", "/w/one", "", 99);
        let none = Default::default();
        // After /clear: the fresh chat is the project's, the old one History.
        let got = sections(
            &sessions,
            Path::new("/w/one"),
            "",
            &none,
            Some(Fresh {
                meta: &fresh_meta,
                worktree: false,
            }),
            &none_ids(),
            &map,
        );
        assert_eq!(got.projects[0].local.unwrap().id, "fresh");
        assert!(got.projects[0].fresh);
        assert_eq!(got.history[0].id, "saved");
        // "New task in worktree": a placeholder row, the local chat stays.
        let got = sections(
            &sessions,
            Path::new("/w/one"),
            "",
            &none,
            Some(Fresh {
                meta: &fresh_meta,
                worktree: true,
            }),
            &none_ids(),
            &map,
        );
        assert_eq!(got.projects[0].local.unwrap().id, "saved");
        assert!(!got.projects[0].fresh);
        assert!(got.history.is_empty());
        assert_eq!(got.worktrees[0].rows.len(), 1);
        assert!(got.worktrees[0].rows[0].placeholder);
        // A fresh task is never listed while searching.
        let got = sections(
            &sessions,
            Path::new("/w/one"),
            "x",
            &none,
            Some(Fresh {
                meta: &fresh_meta,
                worktree: true,
            }),
            &none_ids(),
            &map,
        );
        assert!(got.worktrees.is_empty());
    }

    #[test]
    fn worktrees_group_by_project_with_one_agent_each() {
        let (main, wts) = fake_repo("worktrees", &["fix-login", "docs-286"]);
        let (login, docs) = (wts[0].to_str().unwrap(), wts[1].to_str().unwrap());
        let sessions = [
            at("local", main.to_str().unwrap(), "plan", 5),
            at("login-old", login, "first try", 10),
            at("docs", docs, "write docs", 20),
            at("login", login, "fix the login", 30),
        ];
        let map = map_of(&sessions, &main, "worktrees-map");
        let none = Default::default();
        let got = sections(&sessions, &main, "", &none, None, &none_ids(), &map);
        assert_eq!(got.projects.len(), 1);
        assert_eq!(got.projects[0].local.unwrap().id, "local");
        assert_eq!(
            map.info(&got.projects[0].cwd).unwrap().branch.as_deref(),
            Some("develop")
        );
        assert_eq!(got.worktrees.len(), 1);
        assert_eq!(got.worktrees[0].key, map.info(&main).unwrap().project_key);
        let rows: Vec<_> = got.worktrees[0]
            .rows
            .iter()
            .map(|r| r.meta.id.as_str())
            .collect();
        assert_eq!(rows, ["login", "docs"]);
        let history: Vec<_> = got.history.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(history, ["login-old"]);
        // The search matches branches as well as titles.
        let got = sections(&sessions, &main, "DOCS-2", &none, None, &none_ids(), &map);
        assert_eq!(got.worktrees[0].rows.len(), 1);
        assert_eq!(got.worktrees[0].rows[0].meta.id, "docs");
        // A project with only worktree tasks still has its row.
        let only = &sessions[1..];
        let got = sections(only, &wts[0], "", &none, None, &none_ids(), &map);
        assert_eq!(got.projects.len(), 1);
        assert!(got.projects[0].local.is_none());
        std::fs::remove_dir_all(main.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_removed_worktrees_chats_go_to_history() {
        let (main, wts) = fake_repo("removed", &["done-288", "live"]);
        let (done, live) = (wts[0].to_str().unwrap(), wts[1].to_str().unwrap());
        let sessions = [
            at("done-old", done, "first try", 10),
            at("live", live, "keep going", 20),
            at("done", done, "finish #288", 30),
        ];
        let mut map = map_of(&sessions, &main, "removed-map");
        std::fs::remove_dir_all(&wts[0]).unwrap();
        map.refresh_at_for_test(
            [main.clone(), wts[0].clone(), wts[1].clone()],
            std::env::temp_dir()
                .join(format!(
                    "agentex-sections-removed-map-{}",
                    std::process::id()
                ))
                .join("worktrees.json"),
        );
        assert!(!map.linked(&wts[0]).unwrap().exists);
        let none = Default::default();
        let got = sections(&sessions, &main, "", &none, None, &none_ids(), &map);
        let rows: Vec<_> = got
            .worktrees
            .iter()
            .flat_map(|g| &g.rows)
            .map(|r| r.meta.id.as_str())
            .collect();
        assert_eq!(rows, ["live"]);
        // Never the project's local chat either: they stay readable in History.
        assert!(got.projects[0].local.is_none());
        let history: Vec<_> = got.history.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(history, ["done", "done-old"]);
        std::fs::remove_dir_all(main.parent().unwrap()).unwrap();
    }

    #[test]
    fn cleared_sessions_are_saved_and_read_back() {
        let file = std::env::temp_dir()
            .join(format!("agentex-history-{}", std::process::id()))
            .join("history-sessions");
        let _ = std::fs::remove_file(&file);
        assert!(read_archived(&file).is_empty());
        assert_eq!(write_archived(&file, "a", true).len(), 1);
        assert_eq!(write_archived(&file, "b", true).len(), 2);
        let ids = write_archived(&file, "a", false);
        assert_eq!(ids, HashSet::from(["b".to_string()]));
        assert_eq!(read_archived(&file), ids);
        std::fs::remove_dir_all(file.parent().unwrap()).unwrap();
    }

    #[test]
    fn issue_numbers_come_from_titles_or_branches() {
        assert_eq!(issue_number("Implement #286 in the app", ""), Some(286));
        assert_eq!(issue_number("no number", "ataca-276"), Some(276));
        assert_eq!(issue_number("no number", "fix-mode-switch"), None);
        assert_eq!(issue_number("a # sign", "v2"), None);
    }
}
