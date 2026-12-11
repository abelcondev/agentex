//! The left sidebar, as ZCode lays it out: window controls, New task, the
//! task list (projects, each with its sessions), and settings at the foot.

use std::path::{Path, PathBuf};
use std::rc::Rc;

use gpui_kit::component::{
    Icon, WindowExt,
    button::ButtonVariant,
    hover_card::HoverCard,
    menu::{ContextMenuExt, DropdownMenu, PopupMenu, PopupMenuItem},
    spinner::Spinner,
};

use super::*;
use crate::attention::Status;
use crate::icons::Lucide;
use crate::style::{self, Palette};

/// What a row's menu is built from: one builder, shared by its ⋯ button and by
/// right-clicking the row.
type RowMenu = Rc<dyn Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu>;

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

/// The mark for a task's state: an orange spinner while it works, a blue
/// dot when it ended unseen, else the state's icon.
pub(crate) fn status_mark(status: Status, p: &Palette) -> AnyElement {
    let mark = match status {
        Status::Working => Spinner::new().xsmall().color(p.warning).into_any_element(),
        Status::Done => div()
            .size(px(7.))
            .rounded_full()
            .bg(p.info)
            .into_any_element(),
        s => {
            let (icon, color) = s.icon(p);
            Icon::new(icon)
                .xsmall()
                .text_color(color)
                .into_any_element()
        }
    };
    h_flex()
        .size(px(14.))
        .flex_none()
        .justify_center()
        .child(mark)
        .into_any_element()
}

/// A project in the task list: a folder and its sessions, newest first.
pub(crate) struct Project<'a> {
    pub(crate) cwd: PathBuf,
    pub(crate) sessions: Vec<&'a SessionMeta>,
    /// The unsaved "New task" row's index in `sessions`, if any. It is only
    /// listed while the search filter is empty and it has no session menu.
    pub(crate) placeholder: Option<usize>,
}

/// Groups `sessions` by folder, the folder with the newest session first.
/// `current` is listed even without sessions, so a new project shows up.
/// Folders in `hidden` are left out: the task list shows no project for them.
/// `new_task` is the open conversation's unsaved placeholder row; it goes
/// first in its project and, like the current-folder fallback, is hidden
/// while a search filter is active or when its folder is hidden.
#[cfg(test)]
pub(crate) fn projects<'a>(
    sessions: &'a [SessionMeta],
    current: &Path,
    filter: &str,
    hidden: &[PathBuf],
    new_task: Option<&'a SessionMeta>,
) -> Vec<Project<'a>> {
    let mut worktrees = crate::worktree::WorktreeMap::default();
    let folders = sessions
        .iter()
        .map(|session| session.cwd.clone())
        .chain([current.to_path_buf()])
        .chain(new_task.map(|meta| meta.cwd.clone()));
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
    projects_with_worktrees(
        sessions, current, filter, &hidden, new_task, &worktrees, false,
    )
}

/// Sidebar grouping with linked worktrees filed under their main repository.
/// The mapping is filesystem-derived and cached by the app, not recomputed
/// during rendering.
pub(crate) fn projects_with_worktrees<'a>(
    sessions: &'a [SessionMeta],
    current: &Path,
    filter: &str,
    hidden: &std::collections::HashSet<PathBuf>,
    new_task: Option<&'a SessionMeta>,
    worktrees: &crate::worktree::WorktreeMap,
    include_hidden_current: bool,
) -> Vec<Project<'a>> {
    let info = |cwd: &Path| worktrees.info(cwd);
    let is_hidden = |cwd: &Path| {
        let Some(folder) = info(cwd) else {
            return false;
        };
        hidden.contains(&folder.key) || hidden.contains(&folder.project_key)
    };
    let current_info = info(current);
    let is_current = |cwd: &Path| match (info(cwd), current_info) {
        (Some(folder), Some(current)) => folder.key == current.key,
        _ => cwd == current,
    };
    let visible = |cwd: &Path| !is_hidden(cwd) || (include_hidden_current && is_current(cwd));
    let filter = filter.trim().to_lowercase();
    let mut out: Vec<Project<'a>> = Vec::new();
    if filter.is_empty()
        && let Some(meta) = new_task
        && !sessions.iter().any(|s| s.id == meta.id)
        && visible(&meta.cwd)
        && let Some(folder) = info(&meta.cwd)
    {
        out.push(Project {
            cwd: folder.project_cwd.clone(),
            sessions: vec![meta],
            placeholder: Some(0),
        });
    }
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
                placeholder: None,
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
                placeholder: None,
            },
        );
    }
    out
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

/// A small icon-only button in ZCode's muted style.
pub(crate) fn icon_button(
    id: impl Into<ElementId>,
    icon: impl Into<Icon>,
    tooltip: impl Into<SharedString>,
) -> Button {
    Button::new(id).ghost().small().icon(icon).tooltip(tooltip)
}

impl AgentexApp {
    /// Re-reads the saved sessions.
    pub(crate) fn refresh_sessions(&mut self) {
        let mut list = session::list(None);
        // Deleted while its agent still worked: it is gone, though its file
        // is not yet.
        list.retain(|m| !self.deleting.contains(&m.id));
        // A task on its first turn isn't saved yet: list it anyway, so it
        // can be gone back to while it works.
        let open =
            self.running
                .then_some((&self.session_id, &self.cwd, &self.provider, &self.items));
        let parked = self
            .parked
            .iter()
            .map(|c| (&c.session_id, &c.cwd, &c.provider, &c.items));
        let mut unsaved = Vec::new();
        for (id, cwd, provider, items) in open.into_iter().chain(parked) {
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
        self.sessions = unsaved;
        self.worktrees.refresh(
            self.sessions
                .iter()
                .map(|s| s.cwd.clone())
                .chain([self.cwd.clone()]),
        );
        self.project_hidden = self
            .hidden_folders
            .iter()
            .map(|cwd| crate::worktree::path_key(cwd))
            .collect();
        // A row that left the list can't still hold its card or menu shut.
        let keep =
            |id: &String| id == &self.session_id || self.sessions.iter().any(|s| &s.id == id);
        let hover_off = self.hover_off.take().filter(keep);
        let menu_open = self.menu_open.take().filter(keep);
        self.hover_off = hover_off;
        self.menu_open = menu_open;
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
        let open_busy = self.running
            || !self.pending.is_empty()
            || self.questions.is_some()
            || self.plan.is_some()
            || self.session.background_busy();
        (open_busy && key(&self.cwd) == target)
            || self
                .parked
                .iter()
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
    fn is_empty_new_task(&self) -> bool {
        !self.running
            && self.pending.is_empty()
            && self.questions.is_none()
            && self.plan.is_none()
            && !self.items.iter().any(|i| matches!(i, Item::User { .. }))
            && !self.sessions.iter().any(|s| s.id == self.session_id)
    }

    /// The sidebar row for the open fresh task, until its first prompt is
    /// sent and it becomes a real (unsaved, then saved) session row.
    fn new_task_placeholder(&self) -> Option<SessionMeta> {
        self.is_empty_new_task().then(|| SessionMeta {
            id: self.session_id.clone(),
            cwd: self.cwd.clone(),
            title: String::new(),
            provider: self.provider.name.clone(),
            model: self.provider.model.clone(),
            created_at: session::now_ms(),
            updated_at: session::now_ms(),
        })
    }

    /// Opens a session from the sidebar, remembering the current one for Back.
    pub(crate) fn go_to_session(&mut self, id: &str, cx: &mut Context<Self>) {
        if id == self.session_id {
            return;
        }
        if self.is_saved(&self.session_id) {
            self.nav_back.push(self.session_id.clone());
        }
        self.nav_forward.clear();
        self.open_session(id, cx);
    }

    /// Opens a session picked in the sidebar or the bell, closing Settings.
    pub(crate) fn open_from_list(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.settings.take().is_some() {
            self.inbox.mark_read(&self.session_id);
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
        let target = cwd.clone().unwrap_or_else(|| self.cwd.clone());
        // An unsaved fresh task is not worth another empty row: keep it and
        // make sure its project is visible.
        if self.is_empty_new_task() && target == self.cwd {
            self.collapsed_projects.remove(&target);
            self.unhide_project(&target, cx);
            if self.settings.take().is_some() {
                self.inbox.mark_read(&self.session_id);
            }
            self.input.update(cx, |s, cx| s.focus(window, cx));
            cx.notify();
            return;
        }
        if self.is_saved(&self.session_id) {
            self.nav_back.push(self.session_id.clone());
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
                if self.is_saved(&self.session_id) {
                    self.nav_forward.push(self.session_id.clone());
                }
                self.open_session(&id, cx);
                return;
            }
        }
    }

    pub(crate) fn go_forward(&mut self, cx: &mut Context<Self>) {
        while let Some(id) = self.nav_forward.pop() {
            if self.is_saved(&id) {
                if self.is_saved(&self.session_id) {
                    self.nav_back.push(self.session_id.clone());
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
            if let Err(e) = self.rename_session(&id, &title) {
                self.items
                    .push(Item::Error(format!("could not rename the task: {e:#}")));
            }
            self.refresh_sessions();
        }
        cx.notify();
    }

    fn rename_session(&mut self, id: &str, title: &str) -> anyhow::Result<()> {
        if id == self.session_id {
            self.session.send(Command::Rename(title.to_string()));
            // The agent saves it; show it now.
            if let Some(m) = self.sessions.iter_mut().find(|s| s.id == id) {
                m.title = title.to_string();
            }
            return Ok(());
        }
        if let Some(c) = self.parked(id) {
            c.session.send(Command::Rename(title.to_string()));
            if let Some(m) = self.sessions.iter_mut().find(|s| s.id == id) {
                m.title = title.to_string();
            }
            return Ok(());
        }
        let mut saved = Session::load(id)?;
        saved.custom_title = Some(title.to_string());
        saved.title = title.to_string();
        saved.save()
    }

    /// Deletes a saved session; the open one is replaced by a new task.
    pub(crate) fn delete_session(&mut self, id: &str, cx: &mut Context<Self>) {
        if (self.running && id == self.session_id) || self.parked(id).is_some_and(|c| c.running) {
            return;
        }
        // Waiting on a card, or with background work: that ends too. Its
        // file goes once the session loop has ended, so it can't save itself
        // again (see `remove_when_idle`).
        if let Some(at) = self.parked.iter().position(|c| c.session_id == id) {
            let session = self.parked.remove(at).session;
            self.remove_when_idle(session, id.to_string(), cx);
        } else if id == self.session_id {
            // What it was doing ends, and a new task takes its place.
            let old_session = self.session.clone();
            self.session.close();
            self.reset(None, cx);
            let parked = self
                .parked
                .iter()
                .position(|c| c.session_id == id)
                .map(|at| self.parked.remove(at).session);
            self.remove_when_idle(parked.unwrap_or(old_session), id.to_string(), cx);
        } else if let Err(e) = session::remove(id) {
            self.items
                .push(Item::Error(format!("could not delete the task: {e:#}")));
        }
        self.nav_back.retain(|s| s != id);
        self.nav_forward.retain(|s| s != id);
        self.inbox.forget(id);
        self.refresh_sessions();
        cx.notify();
    }

    /// Takes a folder out of the task list: its tasks and files stay, and it
    /// comes back when it is opened or a task is made in it.
    pub(crate) fn hide_project(&mut self, cwd: &Path, cx: &mut Context<Self>) {
        if !self
            .hidden_folders
            .iter()
            .any(|d| crate::worktree::path_key(d) == crate::worktree::path_key(cwd))
        {
            self.hidden_folders = launch::hide_folder(cwd);
        }
        self.collapsed_projects.remove(cwd);
        self.refresh_sessions();
        cx.notify();
    }

    /// Puts a folder back in the task list, if it was taken out.
    pub(crate) fn unhide_project(&mut self, cwd: &Path, cx: &mut Context<Self>) {
        let mut targets = vec![cwd.to_path_buf()];
        // A new worktree may have no cached folder yet at startup. This is an
        // event handler, not rendering, so resolve its mapping directly.
        if let Some(linked) = self
            .worktrees
            .linked(cwd)
            .or_else(|| crate::worktree::linked_worktree(cwd))
        {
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
            self.refresh_sessions();
        }
        cx.notify();
    }

    fn project_key(&self, project: &Path) -> PathBuf {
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
        let mark = self.dialog_top.next();
        window.open_alert_dialog(cx, move |alert, _, _| {
            mark.mark();
            let (this, target) = (this.clone(), target.clone());
            alert
                .title(format!("Delete all tasks in {name}?"))
                .description(format!(
                    "This deletes {count} {} in this folder, the open one and any still working \
                     included. The folder and its files stay. This can't be undone.",
                    if count == 1 { "task" } else { "tasks" }
                ))
                .show_cancel(true)
                .ok_text("Delete all")
                .ok_variant(ButtonVariant::Danger)
                .on_ok(move |_, _, cx| {
                    let _ = this.update(cx, |this, cx| this.delete_project_tasks(&target, cx));
                    true
                })
        });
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
        for c in &self.parked {
            if self.in_project(&c.cwd, &project_key) && !ids.contains(&c.session_id) {
                ids.push(c.session_id.clone());
            }
        }
        // The open conversation goes last when it belongs to this visible
        // project; what replaces it is a new task.
        let open_id = self.session_id.clone();
        let open = self.in_project(&self.cwd, &project_key);
        let mut failures = Vec::new();
        for id in &ids {
            if *id == open_id {
                continue;
            }
            match self.parked.iter().position(|c| c.session_id == *id) {
                // Waiting on a card, working, or with background work: that
                // ends too.
                Some(at) => {
                    let c = self.parked.remove(at);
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
            let old_session = self.session.clone();
            self.session.close();
            self.reset(None, cx);
            // A closed session saves nothing more, but its loop may still
            // be ending: its file goes once it has.
            let parked = self
                .parked
                .iter()
                .position(|c| c.session_id == open_id)
                .map(|at| self.parked.remove(at).session);
            self.remove_when_idle(parked.unwrap_or(old_session), open_id.clone(), cx);
            self.forget_task(&open_id);
        }
        // `reset` above replaces the open conversation's items; report the
        // failures on the new conversation instead of losing them.
        if !failures.is_empty() {
            self.items.push(Item::Error(failures.join("\n")));
        }
        self.refresh_sessions();
        cx.notify();
    }

    /// Drops what remembers a task: Back and Forward, its bell entry, the
    /// transcripts of its agents, and a rename in progress.
    fn forget_task(&mut self, id: &str) {
        self.nav_back.retain(|s| s != id);
        self.nav_forward.retain(|s| s != id);
        self.inbox.forget(id);
        self.forget_attention(id);
        self.saved_views.retain(|(saved, _)| saved != id);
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
            let idle =
                tokio::time::timeout(std::time::Duration::from_secs(30), session.idle()).await;
            if idle.is_err() {
                eprintln!("session {id} did not go idle within 30s; deleting its file anyway");
            }
            // Ending the session loop ends its background agents too.
            drop(session);
            let _ = session::remove(&id);
            let _ = this.update(cx, |this, cx| {
                this.deleting.remove(&id);
                this.refresh_sessions();
                cx.notify();
            });
        })
        .detach();
    }

    /// Opens a session and forks it: the copy goes on, the original stays.
    pub(crate) fn fork_session(&mut self, id: &str, cx: &mut Context<Self>) {
        if id != self.session_id {
            self.go_to_session(id, cx);
        }
        if self.running || id != self.session_id {
            return;
        }
        // The copy is a task in this folder: it comes back to the list if it
        // was removed from it.
        let cwd = self.cwd.clone();
        self.unhide_project(&cwd, cx);
        self.session.send(Command::Fork(None));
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
        let projects = projects_with_worktrees(
            &self.sessions,
            &self.cwd,
            &filter,
            &self.project_hidden,
            placeholder.as_ref(),
            &self.worktrees,
            false,
        );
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
            .child(
                v_flex()
                    .px_2()
                    .pb_3()
                    .border_b_1()
                    .border_color(p.border)
                    .child(
                        nav_row("new-task", Lucide::CirclePlus, "New task", &p)
                            .child(div().text_xs().text_color(p.faint).child("⌘N"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.new_task_in(None, window, cx)
                            })),
                    )
                    .child(
                        nav_row(
                            "new-worktree-task",
                            Lucide::GitBranch,
                            "New task in worktree",
                            &p,
                        )
                        .child(div().text_xs().text_color(p.faint).child("⇧⌘N"))
                        .on_click(
                            cx.listener(|this, _, window, cx| {
                                this.open_task_form(None, window, cx)
                            }),
                        ),
                    )
                    .child(
                        nav_row("open-folder", IconName::FolderOpen, "Open folder", &p)
                            .child(div().text_xs().text_color(p.faint).child("⌘O"))
                            .on_click(cx.listener(|this, _, _, cx| this.open_folder(cx))),
                    ),
            )
            .child(
                h_flex()
                    .px_4()
                    .pt_3()
                    .pb_1()
                    .text_sm()
                    .text_color(p.muted)
                    .child(div().flex_1().child("Task list"))
                    .child(
                        icon_button("search-tasks", IconName::Search, "Search tasks")
                            .xsmall()
                            .on_click(
                                cx.listener(|this, _, window, cx| this.toggle_search(window, cx)),
                            ),
                    ),
            )
            .children(self.sidebar_search.as_ref().map(|s| {
                div()
                    .px_3()
                    .pb_1()
                    .child(Input::new(s).small().cleanable(true))
            }))
            .child(
                div()
                    .id("task-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_2()
                    .pb_2()
                    .children(self.render_needs_you(&p, cx))
                    .child(
                        div()
                            .px_2()
                            .pt_2()
                            .pb_1()
                            .text_sm()
                            .text_color(p.faint)
                            .child("Projects"),
                    )
                    .when(projects.is_empty(), |d| {
                        d.child(
                            div()
                                .px_2()
                                .py_1()
                                .text_sm()
                                .text_color(p.faint)
                                .child("No matching tasks"),
                        )
                    })
                    .children(
                        projects
                            .iter()
                            .enumerate()
                            .map(|(ix, project)| self.render_project(ix, project, &p, window, cx)),
                    ),
            )
            .child(
                v_flex()
                    .px_2()
                    .py_2()
                    .border_t_1()
                    .border_color(p.border)
                    .children(self.render_update_row(&p, cx))
                    .child(
                        nav_row("settings", IconName::Settings, "Settings", &p)
                            .when(self.settings.is_some(), |r| r.bg(p.selected))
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

    /// The tasks that need the user, first in the list: one row each, its
    /// state's icon and title; what it waits on shows on hover.
    fn render_needs_you(&self, p: &Palette, cx: &mut Context<Self>) -> Option<Div> {
        let tasks = self.needing.clone();
        if tasks.is_empty() {
            return None;
        }
        let rows = tasks.into_iter().filter_map(|(id, status)| {
            let title = match self.sessions.iter().find(|m| m.id == id) {
                Some(meta) => title_of(meta),
                None if id == self.session_id => "New task".to_string(),
                None => return None,
            };
            let detail = self.status_detail(&id, status);
            let project = self.cwd_project_name(&id);
            let selected = id == self.session_id && self.settings.is_none();
            let open = id.clone();
            Some(
                h_flex()
                    .id(SharedString::from(format!("needs-you-{id}")))
                    .h(px(32.))
                    .px_2()
                    .gap_2()
                    .rounded_lg()
                    .cursor_pointer()
                    .when(selected, |d| d.bg(p.selected))
                    .when(!selected, |d| d.hover(|d| d.bg(p.hover)))
                    .child(status_mark(status, p))
                    .child(div().flex_1().min_w_0().truncate().text_sm().child(title))
                    .tooltip(move |window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(format!("{detail} · {project}"))
                            .build(window, cx)
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_from_list(&open, cx);
                        this.inbox.mark_read(&open);
                        cx.notify();
                    })),
            )
        });
        Some(
            v_flex()
                .pb_1()
                .child(
                    div()
                        .px_2()
                        .pt_2()
                        .pb_1()
                        .text_sm()
                        .text_color(p.faint)
                        .child("Needs you"),
                )
                .children(rows),
        )
    }

    /// The project a task belongs to, by name.
    fn cwd_project_name(&self, id: &str) -> String {
        let cwd = if id == self.session_id {
            Some(self.cwd.as_path())
        } else {
            self.sessions
                .iter()
                .find(|m| m.id == id)
                .map(|m| m.cwd.as_path())
        };
        cwd.map(|c| {
            self.worktrees
                .info(c)
                .map_or_else(|| folder_name(c), |f| folder_name(&f.project_cwd))
        })
        .unwrap_or_default()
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
                .h(px(34.))
                .px_2()
                .gap_2()
                .rounded_lg()
                .cursor_pointer()
                .hover(|d| d.bg(p.hover))
                .child(Icon::new(Lucide::CircleArrowUp).small().text_color(color))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_sm()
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

    fn render_project(
        &self,
        ix: usize,
        project: &Project<'_>,
        p: &Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let collapsed = self.collapsed_projects.contains(&project.cwd);
        let group = SharedString::from(format!("project-{ix}"));
        let toggle_cwd = project.cwd.clone();
        let new_cwd = project.cwd.clone();
        // One menu, opened from the ⋯ button or by right-clicking the row.
        let this = cx.entity().downgrade();
        let menu_cwd = project.cwd.clone();
        let has_tasks = !project.sessions.is_empty();
        let menu: RowMenu = Rc::new(move |menu, _, _| {
            let (hide, delete, task) = (this.clone(), this.clone(), this.clone());
            let (a, b, c) = (menu_cwd.clone(), menu_cwd.clone(), menu_cwd.clone());
            menu.item(
                PopupMenuItem::new("New task in worktree…")
                    .icon(Lucide::GitBranch)
                    .on_click(move |_, window, cx| {
                        let _ = task.update(cx, |this, cx| {
                            this.open_task_form(Some(c.clone()), window, cx)
                        });
                    }),
            )
            .item(
                PopupMenuItem::new("Remove from list")
                    .icon(Lucide::EyeOff)
                    .on_click(move |_, _, cx| {
                        let _ = hide.update(cx, |this, cx| this.hide_project(&a, cx));
                    }),
            )
            .separator()
            .item(
                PopupMenuItem::new("Delete all tasks…")
                    .icon(Lucide::Trash)
                    .danger()
                    .disabled(!has_tasks)
                    .on_click(move |_, window, cx| {
                        let _ = delete
                            .update(cx, |this, cx| this.confirm_delete_project(&b, window, cx));
                    }),
            )
        });
        let (button_menu, row_menu) = (menu.clone(), menu);
        let row = h_flex()
            .id(("project", ix))
            .group(group.clone())
            .h(px(32.))
            .px_2()
            .gap_2()
            .rounded_lg()
            .cursor_pointer()
            .text_color(p.muted)
            .hover(|d| d.bg(p.hover))
            .child(
                Icon::new(if collapsed {
                    IconName::Folder
                } else {
                    IconName::FolderOpen
                })
                .small(),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(folder_name(&project.cwd)),
            )
            .children(
                collapsed
                    .then(|| {
                        project
                            .sessions
                            .iter()
                            .filter_map(|m| self.status_at(&m.id, Some(&m.cwd)))
                            .min()
                    })
                    .flatten()
                    .map(|s| status_mark(s, p)),
            )
            .child(
                div()
                    .invisible()
                    .group_hover(group.clone(), |s| s.visible())
                    .child(
                        icon_button(("project-new", ix), IconName::Plus, "New task")
                            .xsmall()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.new_task_in(Some(new_cwd.clone()), window, cx)
                            })),
                    ),
            )
            .child(
                div().invisible().group_hover(group, |s| s.visible()).child(
                    Button::new(("project-menu", ix))
                        .ghost()
                        .xsmall()
                        .icon(IconName::Ellipsis)
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .dropdown_menu(move |menu, window, cx| button_menu(menu, window, cx)),
                ),
            )
            .tooltip({
                let path = project.cwd.display().to_string();
                move |window, cx| {
                    gpui_kit::component::tooltip::Tooltip::new(path.clone()).build(window, cx)
                }
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                if !this.collapsed_projects.remove(&toggle_cwd) {
                    this.collapsed_projects.insert(toggle_cwd.clone());
                }
                cx.notify();
            }));
        v_flex()
            .child(row.context_menu(move |menu, window, cx| row_menu(menu, window, cx)))
            .when(!collapsed, |col| {
                col.children(project.sessions.iter().enumerate().map(|(ix, m)| {
                    self.render_session_row(m, Some(ix) == project.placeholder, p, window, cx)
                }))
            })
            .into_any_element()
    }

    fn render_session_row(
        &self,
        meta: &SessionMeta,
        placeholder: bool,
        p: &Palette,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // Rename, Fork and Delete read the same from ⋯ and from a
        // right-click; the unsaved new task has neither, since there is
        // nothing to rename, fork or delete until its first prompt is sent.
        let renaming = self.is_renaming(&meta.id);
        // A task in a worktree on disk can be ended, once nothing works in
        // that folder and no End task for it is under way.
        let end = self.can_end_task(&meta.cwd).then(|| {
            let busy = self.folder_busy(&meta.cwd)
                || self.ending_task(&meta.cwd)
                || self.updating_from_main(&meta.cwd);
            (meta.cwd.clone(), busy)
        });
        let menu =
            (!placeholder && !renaming).then(|| Self::session_menu(cx, meta.id.clone(), end));
        let row = self.render_session_row_body(meta, menu.clone(), p, cx);
        // The same tree every frame, with the same ids: the card, the ⋯ menu
        // and the right-click menu keep their state across renders, so a
        // menu that opens stays open and a card that closes stays closed.
        let card = self
            .session_hover_card(meta, self.card_hidden(&meta.id))
            .trigger(row);
        // The right-click menu wraps the row from outside the card: a menu
        // inside the trigger would go down with the card's own re-render.
        let host = div()
            .id(SharedString::from(format!("session-context-{}", meta.id)))
            .w_full()
            .child(card);
        match menu {
            Some(builder) => host
                .context_menu(move |menu, window, cx| builder(menu, window, cx))
                .into_any_element(),
            None => host.into_any_element(),
        }
    }

    /// Whether this task's title is being edited in place.
    fn is_renaming(&self, id: &str) -> bool {
        self.renaming
            .as_ref()
            .is_some_and(|(renaming, _)| renaming == id)
    }

    /// Whether the row's hover card must stay away: a rename owns the row,
    /// the ⋯ button was entered, or the row's menu is open.
    fn card_hidden(&self, id: &str) -> bool {
        self.is_renaming(id)
            || self.hover_off.as_deref() == Some(id)
            || self.menu_open.as_deref() == Some(id)
    }

    /// Closes the row's hover card and keeps it closed until the pointer
    /// leaves the row.
    fn suppress_hover(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.hover_off.as_deref() != Some(id) {
            self.hover_off = Some(id.to_string());
            cx.notify();
        }
    }

    /// The row's menu opened or closed: no card over the row or its menu.
    fn menu_change(&mut self, id: &str, open: bool, cx: &mut Context<Self>) {
        let next = open.then(|| id.to_string());
        if self.menu_open != next {
            self.menu_open = next;
            cx.notify();
        }
    }

    /// The pointer left a row, so its hover card may open there again.
    fn hover_left(&mut self, id: &str, cx: &mut Context<Self>) {
        let mut changed = false;
        if self.hover_off.as_deref() == Some(id) {
            self.hover_off = None;
            changed = true;
        }
        // A menu only counts while its row is hovered. The ⋯ menu reports
        // its own close; the right-click menu has no close event, and while
        // it is open the pointer is on it rather than on the row.
        if self.menu_open.as_deref() == Some(id) {
            self.menu_open = None;
            changed = true;
        }
        if changed {
            cx.notify();
        }
    }

    /// Rename, Fork, Update from main and End task (for a worktree task) and
    /// Delete for a saved
    /// task: the ⋯ button's menu and the menu a right-click on the row opens
    /// are the same one.
    fn session_menu(cx: &mut Context<Self>, id: String, end: Option<(PathBuf, bool)>) -> RowMenu {
        let this = cx.entity().downgrade();
        Rc::new(move |menu, _, _| {
            let (rename, fork, delete) = (this.clone(), this.clone(), this.clone());
            let (a, b, c) = (id.clone(), id.clone(), id.clone());
            let ending = this.clone();
            let updating = this.clone();
            let end = end.clone();
            menu.item(PopupMenuItem::new("Rename").icon(Lucide::Pencil).on_click(
                move |_, window, cx| {
                    let _ = rename.update(cx, |this, cx| this.start_rename(a.clone(), window, cx));
                },
            ))
            .item(
                PopupMenuItem::new("Fork")
                    .icon(Lucide::GitFork)
                    .on_click(move |_, _, cx| {
                        let _ = fork.update(cx, |this, cx| this.fork_session(&b, cx));
                    }),
            )
            .when_some(end, |menu, (cwd, busy)| {
                // Merges origin's main into the task's branch now.
                let update_cwd = cwd.clone();
                menu.item(
                    PopupMenuItem::new("Update from main")
                        .icon(Lucide::GitMerge)
                        .disabled(busy)
                        .on_click(move |_, window, cx| {
                            let _ = updating.update(cx, |this, cx| {
                                this.update_from_main(update_cwd.clone(), window, cx)
                            });
                        }),
                )
                // Removes the worktree, after showing what that loses.
                .item(
                    PopupMenuItem::new("End task…")
                        .icon(Lucide::CircleCheck)
                        .disabled(busy)
                        .on_click(move |_, window, cx| {
                            let _ = ending.update(cx, |this, cx| {
                                this.confirm_end_task(cwd.clone(), window, cx)
                            });
                        }),
                )
            })
            .separator()
            .item(
                PopupMenuItem::new("Delete")
                    .icon(Lucide::Trash)
                    .danger()
                    .on_click(move |_, _, cx| {
                        let _ = delete.update(cx, |this, cx| this.delete_session(&c, cx));
                    }),
            )
        })
    }

    fn render_session_row_body(
        &self,
        meta: &SessionMeta,
        menu: Option<RowMenu>,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = meta.id.clone();
        let hover_id = meta.id.clone();
        let hover_right = meta.id.clone();
        let selected = meta.id == self.session_id && self.settings.is_none();
        let status = self.status_at(&meta.id, Some(&meta.cwd));
        let unread = self.inbox.unread(&meta.id).is_some();
        let group = SharedString::from(format!("session-{}", meta.id));
        if let Some((_, input)) = self.renaming.as_ref().filter(|(r, _)| *r == meta.id) {
            let hover_rename = meta.id.clone();
            return div()
                .id(SharedString::from(format!("session-rename-{}", meta.id)))
                .pl(px(28.))
                .pr_1()
                .py_0p5()
                .on_hover(cx.listener(move |this, hovering: &bool, _, cx| {
                    if !*hovering {
                        this.hover_left(&hover_rename, cx);
                    }
                }))
                .child(Input::new(input).small())
                .into_any_element();
        }
        let row = h_flex()
            .id(SharedString::from(format!("session-{}", meta.id)))
            .group(group.clone())
            .h(px(32.))
            .pl(px(28.))
            .pr_1()
            .gap_1()
            .rounded_lg()
            .cursor_pointer()
            .when(selected, |d| d.bg(p.selected))
            .when(!selected, |d| d.hover(|d| d.bg(p.hover)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .when(unread, |d| d.font_weight(FontWeight::SEMIBOLD))
                    .child(title_of(meta)),
            )
            .when(self.worktrees.linked(&meta.cwd).is_some(), |row| {
                row.child(
                    Icon::new(Lucide::GitBranch)
                        .xsmall()
                        .text_color(p.faint)
                        .when(
                            self.worktrees.linked(&meta.cwd).is_some_and(|w| !w.exists),
                            |d| d.opacity(0.4),
                        ),
                )
            })
            .child(
                h_flex()
                    .flex_none()
                    .text_xs()
                    .text_color(p.faint)
                    .group_hover(group.clone(), |s| s.invisible())
                    .map(|d| match status {
                        Some(s) => d.child(
                            div()
                                .id(SharedString::from(format!("status-{}", meta.id)))
                                .child(status_mark(s, p))
                                .tooltip(move |window, cx| {
                                    gpui_kit::component::tooltip::Tooltip::new(s.label())
                                        .build(window, cx)
                                }),
                        ),
                        None => d.child(style::short_ago(meta.updated_at)),
                    }),
            );
        // The ⋯ menu, and the same one on the row's right-click (added by
        // `render_session_row`, outside the hover card's trigger).
        let row = if let Some(button_menu) = menu {
            let hover_menu = meta.id.clone();
            let menu_row = meta.id.clone();
            let hover_button = meta.id.clone();
            row.child(
                div()
                    .id(SharedString::from(format!("session-menu-slot-{}", meta.id)))
                    .absolute()
                    .right_1()
                    .invisible()
                    .group_hover(group, |s| s.visible())
                    .on_hover(cx.listener(move |this, hovering: &bool, _, cx| {
                        if *hovering {
                            this.suppress_hover(&hover_menu, cx);
                        }
                    }))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.suppress_hover(&hover_button, cx);
                        }),
                    )
                    .child(
                        Button::new(SharedString::from(format!("session-menu-{}", meta.id)))
                            .ghost()
                            .xsmall()
                            .icon(IconName::Ellipsis)
                            .on_click(|_, _, cx| cx.stop_propagation())
                            .dropdown_menu(move |menu, window, cx| button_menu(menu, window, cx))
                            .on_open_change(cx.listener(move |this, open: &bool, _, cx| {
                                this.menu_change(&menu_row, *open, cx);
                            })),
                    ),
            )
        } else {
            row
        };
        let row = row
            .w_full()
            .relative()
            .on_hover(cx.listener(move |this, hovering: &bool, _, cx| {
                if !*hovering {
                    this.hover_left(&hover_id, cx);
                }
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, _, _, cx| {
                    // The menu opens on this press; either way the card goes
                    // and stays away until the pointer leaves the row.
                    this.suppress_hover(&hover_right, cx);
                    this.menu_change(&hover_right, true, cx);
                }),
            )
            .on_click(cx.listener(move |this, ev: &ClickEvent, _, cx| {
                // A right-click opens the menu on this row; it must not also
                // switch to the task.
                if ev.standard_click() {
                    this.open_from_list(&id, cx);
                }
            }));
        row.into_any_element()
    }

    fn session_hover_card(&self, meta: &SessionMeta, hidden: bool) -> HoverCard {
        let folder = self.worktrees.info(&meta.cwd);
        let linked = folder.and_then(|f| f.linked.clone());
        let title = title_of(meta).to_string();
        let project =
            folder.map_or_else(|| folder_name(&meta.cwd), |f| folder_name(&f.project_cwd));
        let branch = linked
            .as_ref()
            .map(|w| w.branch.clone())
            .or_else(|| folder.and_then(|f| f.branch.clone()));
        let removed = linked.as_ref().is_some_and(|w| !w.exists);
        let path = linked.map(|_| middle_truncate(&meta.cwd.display().to_string(), 58));
        let model = (!meta.model.is_empty()).then(|| meta.model.clone());
        // The task's state, or else its pull request's.
        let state = match self.status_at(&meta.id, Some(&meta.cwd)) {
            Some(s) => Some((Some(s), self.status_detail(&meta.id, s))),
            None => self
                .pr_for(&meta.cwd)
                .map(|pr| (None, pr.describe()))
                .or_else(|| self.main_note(&meta.cwd).map(|n| (None, n))),
        };
        HoverCard::new(SharedString::from(format!("session-hover-{}", meta.id)))
            .anchor(Anchor::LeftCenter)
            .open_delay(std::time::Duration::from_millis(500))
            .close_delay(std::time::Duration::from_millis(120))
            // The card brings its own surface: the popover's padding, fill
            // and ring would draw a second frame around it.
            .appearance(false)
            .trigger_style(div().w_full().style().clone())
            .content(move |_, _, cx| {
                // Nothing to show while the row owns its hover, but the card
                // stays mounted so its trigger keeps its state.
                if hidden {
                    return div().into_any_element();
                }
                SessionCardData {
                    title: title.clone(),
                    project: project.clone(),
                    branch: branch.clone(),
                    removed,
                    path: path.clone(),
                    model: model.clone(),
                    state: state.clone(),
                }
                .render(style::palette(cx))
                .into_any_element()
            })
    }
}

/// Shortens a path around its middle without touching the filesystem.
fn middle_truncate(path: &str, max: usize) -> String {
    if path.chars().count() <= max {
        return path.to_string();
    }
    let keep = (max.saturating_sub(1)) / 2;
    let start: String = path.chars().take(keep).collect();
    let end: String = path.chars().rev().take(keep).collect();
    format!("{start}…{}", end.chars().rev().collect::<String>())
}

/// Read-only task details. Every value was captured during sidebar refresh.
#[derive(Clone)]
struct SessionCardData {
    title: String,
    project: String,
    branch: Option<String>,
    removed: bool,
    path: Option<String>,
    model: Option<String>,
    /// The state's icon (none: a pull request's line) and words.
    state: Option<(Option<Status>, String)>,
}

impl SessionCardData {
    fn render(self, p: Palette) -> gpui::Stateful<gpui::Div> {
        let icon_row = |icon: Lucide, text: String, faint: bool| {
            h_flex()
                .gap_1p5()
                .text_xs()
                .text_color(if faint { p.faint } else { p.muted })
                .child(Icon::new(icon).xsmall().text_color(p.faint).flex_none())
                .child(div().min_w_0().truncate().child(text))
        };
        // Small and content-fitted: a long title wraps, nothing else grows.
        let mut card = v_flex()
            .max_w(px(320.))
            .gap_1p5()
            .p(px(10.))
            .bg(p.raised)
            .border_1()
            .border_color(p.border)
            .rounded_lg()
            .shadow_md()
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.text)
                    .child(self.title),
            );
        if let Some((status, text)) = self.state {
            let (icon, color) = match status {
                Some(s) => s.icon(&p),
                None => (Lucide::GitPullRequest, p.muted),
            };
            card = card.child(
                h_flex()
                    .gap_1p5()
                    .text_xs()
                    .text_color(p.text)
                    .child(Icon::new(icon).xsmall().text_color(color).flex_none())
                    .child(div().min_w_0().child(text)),
            );
        }
        card = card.child(icon_row(Lucide::Folder, self.project, false));
        if let Some(branch) = self.branch {
            let mut line = h_flex()
                .gap_1p5()
                .text_xs()
                .text_color(p.muted)
                .child(
                    Icon::new(Lucide::GitBranch)
                        .xsmall()
                        .text_color(p.faint)
                        .flex_none(),
                )
                .child(div().min_w_0().truncate().child(branch));
            if self.removed {
                line = line.child(
                    div()
                        .flex_none()
                        .text_color(p.faint)
                        .child("· worktree removed"),
                );
            }
            card = card.child(line);
        }
        if let Some(path) = self.path {
            card = card.child(
                div()
                    .pl(px(18.))
                    .text_xs()
                    .text_color(p.faint)
                    .truncate()
                    .child(path),
            );
        }
        if let Some(model) = self.model {
            card = card.child(icon_row(Lucide::Cpu, model, true));
        }
        card.id("session-hover-card")
    }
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
        .h(px(34.))
        .px_2()
        .gap_2()
        .rounded_lg()
        .cursor_pointer()
        .hover(|d| d.bg(p.hover))
        .child(Icon::new(icon).small().text_color(p.muted))
        .child(div().flex_1().text_sm().child(label))
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use agentex_core::session::SessionMeta;

    use super::{folder_name, middle_truncate, projects, projects_with_worktrees, title_of};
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
    fn projects_group_sessions_by_folder_in_order() {
        let sessions = [
            meta("a", "/w/one", "fix login"),
            meta("b", "/w/two", "add docs"),
            meta("c", "/w/one", "refactor"),
        ];
        let got = projects(&sessions, Path::new("/w/one"), "", &[], None);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].cwd, Path::new("/w/one"));
        let ids: Vec<_> = got[0].sessions.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["a", "c"]);
        assert_eq!(got[1].sessions[0].id, "b");
    }

    #[test]
    fn the_current_folder_is_listed_without_sessions() {
        let sessions = [meta("a", "/w/one", "x")];
        let got = projects(&sessions, Path::new("/w/new"), "", &[], None);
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
        let got = projects(&sessions, Path::new("/w/new"), "login", &[], None);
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
        let got = projects(&sessions, Path::new("/w/new"), "", &hidden, None);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].cwd, Path::new("/w/new"));
        assert_eq!(got[1].cwd, Path::new("/w/two"));
        // Searching doesn't bring a hidden folder back either.
        let got = projects(&sessions, Path::new("/w/one"), "login", &hidden, None);
        assert!(got.is_empty());
    }

    #[test]
    fn hiding_the_current_folder_leaves_it_out() {
        let sessions = [meta("a", "/w/one", "x")];
        let hidden = [PathBuf::from("/w/one")];
        let got = projects(&sessions, Path::new("/w/one"), "", &hidden, None);
        assert!(got.is_empty());
    }

    #[test]
    fn hover_paths_are_middle_truncated() {
        assert_eq!(middle_truncate("/short/path", 20), "/short/path");
        assert_eq!(middle_truncate("/abcdefghij/klmnopqrst", 11), "/abcd…pqrst");
    }

    #[test]
    fn untitled_sessions_read_new_task() {
        assert_eq!(title_of(&meta("a", "/", "  ")), "New task");
        assert_eq!(folder_name(Path::new("/w/one")), "one");
        assert_eq!(folder_name(Path::new("/")), "/");
    }

    #[test]
    fn a_new_task_row_goes_first_in_its_project() {
        let sessions = [
            meta("a", "/w/one", "fix login"),
            meta("b", "/w/two", "add docs"),
        ];
        let new_task = meta("new", "/w/one", "");
        let got = projects(&sessions, Path::new("/w/one"), "", &[], Some(&new_task));
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].cwd, Path::new("/w/one"));
        assert_eq!(got[0].placeholder, Some(0));
        let ids: Vec<_> = got[0].sessions.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["new", "a"]);
        assert_eq!(got[1].cwd, Path::new("/w/two"));
        assert_eq!(got[1].placeholder, None);
    }

    #[test]
    fn a_new_task_row_is_hidden_while_searching() {
        let sessions = [meta("a", "/w/one", "fix login")];
        let new_task = meta("new", "/w/one", "");
        let got = projects(
            &sessions,
            Path::new("/w/one"),
            "login",
            &[],
            Some(&new_task),
        );
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].sessions[0].id, "a");
        assert_eq!(got[0].placeholder, None);
    }

    #[test]
    fn a_new_task_row_is_hidden_in_a_hidden_folder() {
        let new_task = meta("new", "/w/one", "");
        let hidden = [PathBuf::from("/w/one")];
        let got = projects(&[], Path::new("/w/one"), "", &hidden, Some(&new_task));
        assert!(got.is_empty());
    }

    #[test]
    fn a_new_task_row_fills_the_current_project() {
        let new_task = meta("new", "/w/new", "");
        let got = projects(&[], Path::new("/w/new"), "", &[], Some(&new_task));
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].cwd, Path::new("/w/new"));
        assert_eq!(got[0].sessions.len(), 1);
        assert_eq!(got[0].placeholder, Some(0));
    }

    #[test]
    fn a_saved_session_is_not_duplicated_by_the_placeholder() {
        let sessions = [meta("new", "/w/one", "a saved one")];
        let new_task = meta("new", "/w/one", "");
        let got = projects(&sessions, Path::new("/w/one"), "", &[], Some(&new_task));
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].sessions.len(), 1);
        assert_eq!(got[0].sessions[0].id, "new");
        assert_eq!(got[0].placeholder, None);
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
        let got =
            projects_with_worktrees(&sessions, &main, "", &Default::default(), None, &map, false);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].cwd, main);
        assert_eq!(got[0].sessions.len(), 2);
        assert_eq!(got[0].sessions[1].id, "b");
        assert_eq!(map.linked(&wt).unwrap().branch, "fix-200");

        // Removing the folder keeps its cached grouping, but marks it gone.
        std::fs::remove_dir_all(&wt).unwrap();
        // Rendering consumes the cached value; only refresh stats the folder.
        assert!(map.linked(&wt).unwrap().exists);
        let got =
            projects_with_worktrees(&sessions, &main, "", &Default::default(), None, &map, false);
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
        let got =
            projects_with_worktrees(&sessions, &main, "", &Default::default(), None, &map, false);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].sessions.len(), 2);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn worktree_grouping_respects_hidden_folders_and_new_task() {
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
        let got = projects_with_worktrees(
            &[],
            &main,
            "",
            &Default::default(),
            Some(&new_task),
            &map,
            false,
        );
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].cwd, main);
        assert_eq!(got[0].placeholder, Some(0));
        assert!(
            projects_with_worktrees(
                &[],
                &main,
                "",
                &[crate::worktree::path_key(&main)].into_iter().collect(),
                Some(&new_task),
                &map,
                false,
            )
            .is_empty()
        );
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
        let got =
            projects_with_worktrees(&sessions, &live, "", &Default::default(), None, &map, false);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].sessions.len(), 2);

        // B was created from A; removing it must not split it off from main.
        git(
            &live,
            &["worktree", "remove", "--force", gone.to_str().unwrap()],
        );
        let mut fresh = WorktreeMap::default();
        fresh.refresh_at_for_test([live.clone(), gone.clone()], file);
        let got = projects_with_worktrees(
            &sessions,
            &live,
            "",
            &Default::default(),
            None,
            &fresh,
            false,
        );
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
}
