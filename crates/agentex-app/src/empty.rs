//! No project open: what shows on a first launch and once the last project
//! is removed, and removing projects from the sidebar with Undo.
//!
//! The app always has an open conversation. Without a project it is a
//! placeholder that runs in an empty folder of the app's own and takes no
//! prompt; opening any chat drops it, which is what ends this state.

use std::path::{Path, PathBuf};

use gpui_kit::component::{WindowExt, notification::Notification};

use super::*;

/// Identifies the "Project removed" toasts, one per project.
struct ProjectRemoved;

/// The placeholder's folder, made if it isn't there: what Settings looks up
/// (a CLI's own MCP servers) runs in it.
pub(crate) fn placeholder_dir() -> PathBuf {
    let dir = launch::no_project_dir();
    if let Err(e) = std::fs::create_dir_all(&dir) {
        eprintln!("could not make {}: {e}", dir.display());
    }
    dir
}

impl AgentexApp {
    /// Whether no project is open.
    pub(crate) fn no_project(&self) -> bool {
        self.conv().is_placeholder()
    }

    /// Goes to the empty state, also at the next launch.
    fn close_project(&mut self, cx: &mut Context<Self>) {
        self.folders.forget_last();
        self.reset(Some(placeholder_dir()), cx);
    }

    /// A project was opened: the placeholder goes, and the next launch opens
    /// on that project.
    pub(crate) fn leave_placeholder(&mut self, token: u64) {
        let Some(old) = self.conversations.remove(&token) else {
            return;
        };
        old.session.cancel();
        self.folders
            .remember(&self.workspace.project_cwd(&self.conv().cwd));
        // What the launch had to say was not seen yet.
        let notices = old
            .items
            .into_iter()
            .filter(|i| matches!(i, Item::Notice(_)));
        self.conv_mut().items.extend(notices);
    }

    /// Takes a project out of the sidebar, leaving its files, tasks and
    /// history as they are, and offers to undo it. It also comes back when it
    /// is opened or a task is made in it. The open project gives way to the
    /// next one listed, or to the empty state.
    pub(crate) fn remove_project(
        &mut self,
        cwd: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = self.project_key(cwd);
        let open = key == self.project_key(&self.conv().cwd);
        if open && !self.session_io.loading() {
            // Undo goes back to the chat that is open now.
            self.record_active_project();
        }
        if self.workspace.needs_hide(cwd) {
            let hidden = self.folders.hide(cwd);
            self.workspace.record_hidden(hidden, cwd);
        }
        self.refresh_sessions(cx);
        if open {
            match self.workspace.next_visible_project(&self.conv().cwd, &key) {
                Some(next) => {
                    self.return_to_project(self.project_key(&next), next, window, cx);
                }
                None => self.close_project(cx),
            }
        }
        self.offer_undo(key, cwd.to_path_buf(), open, window, cx);
        cx.notify();
    }

    /// Says that a project was removed, for a few seconds, with Undo.
    fn offer_undo(
        &self,
        key: PathBuf,
        cwd: PathBuf,
        was_open: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let app = cx.entity().downgrade();
        let id = SharedString::from(key.to_string_lossy().into_owned());
        let toast = Notification::new()
            .id1::<ProjectRemoved>(id)
            .message("Project removed from Agentex")
            .action(move |_, _, cx| {
                let (app, key, cwd) = (app.clone(), key.clone(), cwd.clone());
                Button::new("undo-remove-project")
                    .outline()
                    .label("Undo")
                    .debug_selector(|| "undo-remove-project".into())
                    .on_click(cx.listener(move |toast, _, window, cx| {
                        let _ = app.update(cx, |app, cx| {
                            app.undo_remove_project(key.clone(), cwd.clone(), was_open, window, cx)
                        });
                        toast.dismiss(window, cx);
                    }))
            })
            // An action keeps a toast up until it is closed.
            .autohide(true);
        window.push_notification(toast, cx);
    }

    /// Puts a removed project back, and opens it if it was the open one.
    pub(crate) fn undo_remove_project(
        &mut self,
        key: PathBuf,
        cwd: PathBuf,
        was_open: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if was_open {
            self.return_to_project(key, cwd, window, cx);
        } else {
            self.unhide_project(&cwd, cx);
        }
        cx.notify();
    }

    /// The main panel without a project: an invitation to open a folder.
    pub(crate) fn render_empty(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = style::palette(cx);
        // A chat that couldn't be read, or broken rules: there is no
        // transcript to say it in.
        let error = self.conv().items.iter().rev().find_map(|i| match i {
            Item::Error(e) => Some(e.to_string()),
            _ => None,
        });
        v_flex()
            .id("no-projects")
            .debug_selector(|| "no-projects".into())
            .flex_1()
            .min_h_0()
            .w_full()
            .items_center()
            .justify_center()
            .px_6()
            // Level with the window, not with what the header leaves.
            .pb(style::HEADER_HEIGHT)
            .child(
                Icon::new(IconName::FolderOpen)
                    .size(px(28.))
                    .text_color(p.faint),
            )
            .child(
                div()
                    .pt_4()
                    .type_style(style::DISPLAY)
                    .text_color(p.ink)
                    .child("No projects open"),
            )
            .child(
                div()
                    .pt_2()
                    .type_style(style::PROSE)
                    .text_color(p.muted)
                    .text_center()
                    .child("Open a folder to start working in it."),
            )
            .child(
                div().pt_5().child(
                    Button::new("empty-open-folder")
                        .primary()
                        .h(style::BUTTON_HEIGHT)
                        .px_4()
                        .rounded(style::RADIUS_MD)
                        .icon(IconName::FolderOpen)
                        .label("Open folder")
                        .on_click(cx.listener(|this, _, window, cx| this.open_folder(window, cx))),
                ),
            )
            .children(error.map(|e| {
                div()
                    .debug_selector(|| "no-projects-error".into())
                    .pt_5()
                    .max_w(px(480.))
                    .type_style(style::UI)
                    .text_color(p.danger)
                    .text_center()
                    .child(e)
            }))
            .into_any_element()
    }
}
