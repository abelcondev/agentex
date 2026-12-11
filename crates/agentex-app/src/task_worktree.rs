//! Tasks in their own worktree. "New task in worktree" takes the task's
//! text (a pasted ticket or a prompt), makes a git worktree on a new branch
//! from origin/main for it, and starts a session there with the text as its
//! first prompt. "End task" shows what removing the worktree would lose,
//! asks, then removes it and deletes the branch if agentex made it and it
//! is merged. The git
//! work is `agentex_core::worktree`'s; it runs off the UI thread.

use std::path::{Path, PathBuf};

use agentex_core::worktree::{self as task_wt, EndCheck};
use gpui_kit::component::{WindowExt as _, button::ButtonVariant, dialog::Dialog};

use super::*;
use crate::icons::Lucide;

/// Which of the app's dialogs is on top. The window builds its open dialogs
/// every frame, bottom to top, so the last builder to mark itself is the top
/// one. Every dialog the app opens marks itself first thing in its builder
/// (see [`DialogTop::next`]); this lets a dialog be closed from an async
/// result only while it is the top one, since `close_dialog` closes the top.
#[derive(Clone, Default)]
pub(crate) struct DialogTop {
    top: std::rc::Rc<std::cell::Cell<u64>>,
    next: std::rc::Rc<std::cell::Cell<u64>>,
}

/// One dialog's mark; call [`DialogMark::mark`] in its builder.
#[derive(Clone)]
pub(crate) struct DialogMark {
    top: std::rc::Rc<std::cell::Cell<u64>>,
    id: u64,
}

impl DialogTop {
    /// A mark for a dialog about to open.
    pub(crate) fn next(&self) -> DialogMark {
        self.next.set(self.next.get() + 1);
        DialogMark {
            top: self.top.clone(),
            id: self.next.get(),
        }
    }
}

impl DialogMark {
    pub(crate) fn mark(&self) {
        self.top.set(self.id);
    }

    /// Whether this dialog was the top one in the last frame.
    fn on_top(&self) -> bool {
        self.top.get() == self.id
    }
}

/// The "New task in worktree" dialog's state.
pub(crate) struct TaskForm {
    /// Tells this form from one opened after it was cancelled.
    id: u64,
    input: Entity<TextareaState>,
    /// What the branch would start from, once known (`origin/main`, `HEAD`).
    base: Option<String>,
    /// The project the worktree is made from.
    project: PathBuf,
    /// Making the worktree: fetching, then checking out.
    busy: bool,
    /// Dismissed while busy: the worktree made meanwhile is removed again.
    cancelled: bool,
    error: Option<String>,
    /// The form's dialog, to close it only while it is on top.
    dialog: DialogMark,
    /// Cleared when the dialog closes by itself (Esc, overlay, ✕, Cancel).
    open: std::rc::Rc<std::cell::Cell<bool>>,
}

/// The form `id`, if it is still the open one.
fn form_mut(form: &mut Option<TaskForm>, id: u64) -> Option<&mut TaskForm> {
    form.as_mut().filter(|f| f.id == id)
}

impl AgentexApp {
    /// The project a new worktree task branches from: `project`, else the
    /// open conversation's, as its main checkout when it is a worktree.
    fn task_project(&self, project: Option<PathBuf>) -> PathBuf {
        project.unwrap_or_else(|| {
            self.worktrees
                .info(&self.cwd)
                .map_or_else(|| self.cwd.clone(), |f| f.project_cwd.clone())
        })
    }

    /// Opens the dialog that asks for the task's text.
    pub(crate) fn open_task_form(
        &mut self,
        project: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .task_form
            .as_ref()
            .is_some_and(|f| f.busy && !f.cancelled)
        {
            return;
        }
        let project = self.task_project(project);
        self.next_token += 1;
        let id = self.next_token;
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(6, 14)
                .placeholder("Paste the ticket, or describe the task")
        });
        let sub = cx.subscribe_in(
            &input,
            window,
            |this, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::PressEnter {
                    secondary: true, ..
                } => this.start_task(window, cx),
                InputEvent::Change => cx.notify(),
                _ => {}
            },
        );
        self._subscriptions.push(sub);
        input.update(cx, |s, cx| s.focus(window, cx));
        let mark = self.dialog_top.next();
        let open = std::rc::Rc::new(std::cell::Cell::new(true));
        // Said in the dialog: no claim of origin/main where it falls back.
        let dir = project.clone();
        let base = cx
            .background_executor()
            .spawn(async move { task_wt::planned_base(&dir) });
        cx.spawn(async move |this, cx| {
            let base = base.await;
            let _ = this.update(cx, |this, cx| {
                if let Some(form) = form_mut(&mut this.task_form, id) {
                    form.base = Some(base);
                    cx.notify();
                }
            });
        })
        .detach();
        self.task_form = Some(TaskForm {
            id,
            input,
            base: None,
            project,
            busy: false,
            cancelled: false,
            error: None,
            dialog: mark.clone(),
            open: open.clone(),
        });
        let this = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, window, cx| {
            mark.mark();
            let (closed, open) = (this.clone(), open.clone());
            this.update(cx, |this, cx| this.task_dialog(dialog, window, cx))
                .unwrap_or_else(|_| Dialog::new(cx))
                // Esc, the overlay or the close button.
                .on_close(move |_, _, cx| {
                    open.set(false);
                    let _ = closed.update(cx, |this, _| this.cancel_task_form(id));
                })
        });
        cx.notify();
    }

    fn task_dialog(&mut self, dialog: Dialog, _: &mut Window, cx: &mut Context<Self>) -> Dialog {
        let Some(form) = &self.task_form else {
            return dialog;
        };
        let p = style::palette(cx);
        let id = form.id;
        let empty = form.input.read(cx).value().trim().is_empty();
        let title = v_flex()
            .gap_1()
            .child(
                div()
                    .text_lg()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("New task in a worktree"),
            )
            .child(
                h_flex()
                    .gap_1()
                    .text_xs()
                    .font_weight(FontWeight::NORMAL)
                    .text_color(p.muted)
                    .child(Icon::new(Lucide::GitBranch).xsmall())
                    .child(match &form.base {
                        Some(base) => format!(
                            "{} · a new branch from {base}",
                            sidebar::folder_name(&form.project)
                        ),
                        None => format!("{} · a new branch", sidebar::folder_name(&form.project)),
                    }),
            );
        let body = v_flex()
            .gap_2()
            .child(
                div()
                    .rounded(px(8.))
                    .border_1()
                    .border_color(p.border)
                    .px_2()
                    .py_1()
                    .text_sm()
                    .child(Textarea::new(&form.input).appearance(false)),
            )
            .children(
                form.error
                    .clone()
                    .map(|e| div().text_xs().text_color(p.danger).child(e)),
            );
        let footer = h_flex()
            .w_full()
            .gap_2()
            .child(div().flex_1().text_xs().text_color(p.faint).child("⌘↵"))
            .child(
                Button::new("task-cancel")
                    .ghost()
                    .tab_stop(false)
                    .label("Cancel")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if let Some(form) = form_mut(&mut this.task_form, id) {
                            form.open.set(false);
                        }
                        this.cancel_task_form(id);
                        // Clicked, so this dialog is the top one.
                        window.close_dialog(cx);
                    })),
            )
            .child(
                Button::new("task-start")
                    .primary()
                    .tab_stop(false)
                    .icon(Lucide::GitBranch)
                    .label(if form.busy {
                        "Creating worktree…"
                    } else {
                        "Start task"
                    })
                    .loading(form.busy)
                    .disabled(empty || form.busy)
                    .on_click(cx.listener(|this, _, window, cx| this.start_task(window, cx))),
            );
        dialog
            .width(px(620.))
            .title(title)
            .child(body)
            .footer(footer)
    }

    /// Closes the form's dialog, now if it is on top, else once the dialog
    /// over it (an End task confirmation, say) has gone: `close_dialog`
    /// closes whichever is on top.
    fn close_form_dialog(
        dialog: DialogMark,
        open: std::rc::Rc<std::cell::Cell<bool>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if dialog.on_top() {
            open.set(false);
            window.close_dialog(cx);
            return;
        }
        cx.spawn_in(window, async move |_, cx| {
            while open.get() {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(150))
                    .await;
                if open.get() && dialog.on_top() {
                    open.set(false);
                    let _ = cx.update(|window, cx| window.close_dialog(cx));
                }
            }
        })
        .detach();
    }

    /// The form's dialog was dismissed. While the worktree is being made it
    /// is marked cancelled, so the result is removed instead of started.
    fn cancel_task_form(&mut self, id: u64) {
        match form_mut(&mut self.task_form, id) {
            Some(form) if form.busy => form.cancelled = true,
            Some(_) => self.task_form = None,
            None => {}
        }
    }

    /// Makes the worktree, then opens a session in it and sends the text.
    fn start_task(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = self.task_form.as_mut().filter(|f| !f.busy && !f.cancelled) else {
            return;
        };
        let id = form.id;
        let text = form.input.read(cx).value().trim().to_string();
        if text.is_empty() {
            return;
        }
        form.busy = true;
        form.error = None;
        let project = form.project.clone();
        let task_text = text.clone();
        let made = cx.background_executor().spawn(async move {
            let root = agentex_core::config::worktrees_dir();
            task_wt::create(&project, &task_text, root.as_deref())
        });
        cx.spawn_in(window, async move |this, cx| {
            let made = made.await;
            let _ = this.update_in(cx, |this, window, cx| {
                // Still wanted only while this form is open and not cancelled;
                // then its dialog is the one to close.
                let wanted = this
                    .task_form
                    .as_ref()
                    .is_some_and(|f| f.id == id && !f.cancelled);
                match made {
                    Ok(made) if wanted => {
                        if let Some(form) = this.task_form.take() {
                            Self::close_form_dialog(form.dialog, form.open, window, cx);
                        }
                        this.start_in_worktree(made, text, window, cx);
                    }
                    Ok(made) => {
                        if form_mut(&mut this.task_form, id).is_some() {
                            this.task_form = None;
                        }
                        // Nothing ran in it yet: take it away again.
                        cx.background_executor()
                            .spawn(async move {
                                if let Err(e) = task_wt::discard(&made) {
                                    eprintln!("could not remove a cancelled task's worktree: {e}");
                                }
                            })
                            .detach();
                    }
                    Err(e) if wanted => {
                        if let Some(form) = form_mut(&mut this.task_form, id) {
                            form.busy = false;
                            form.error = Some(e);
                        }
                    }
                    Err(_) => {
                        if form_mut(&mut this.task_form, id).is_some() {
                            this.task_form = None;
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn start_in_worktree(
        &mut self,
        made: task_wt::Created,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // As `new_task_in`, but the worktree is not remembered as the folder
        // to open next time: it goes when the task ends.
        if self.is_saved(&self.session_id) {
            self.nav_back.push(self.session_id.clone());
            self.nav_forward.clear();
        }
        self.reset(Some(made.path.clone()), cx);
        let mut notice = format!(
            "Working in {} on the new branch {}, from {}.",
            sidebar::folder_name(&made.path),
            made.branch,
            made.base
        );
        if let Some(note) = made.note {
            notice = format!("{notice} {note}");
        }
        self.items.push(Item::Notice(notice));
        self.input.update(cx, |s, cx| s.set_value(text, window, cx));
        self.submit(window, cx);
    }

    /// Whether `cwd` is a task worktree that can be ended: a linked worktree
    /// still on disk.
    pub(crate) fn can_end_task(&self, cwd: &Path) -> bool {
        self.worktrees.linked(cwd).is_some_and(|w| w.exists)
    }

    /// Whether ending the task in `cwd` is being checked or done.
    pub(crate) fn ending_task(&self, cwd: &Path) -> bool {
        self.ending.contains(cwd)
    }

    /// Looks at what ending the task in `cwd` would lose (fetching first,
    /// which takes a moment), then asks.
    pub(crate) fn confirm_end_task(
        &mut self,
        cwd: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.ending.insert(cwd.clone()) {
            return;
        }
        cx.notify();
        let dir = cwd.clone();
        let check = cx
            .background_executor()
            .spawn(async move { task_wt::check_end(&dir) });
        cx.spawn_in(window, async move |this, cx| {
            let check = check.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.ending.remove(&cwd);
                cx.notify();
                let mark = this.dialog_top.next();
                match check {
                    Ok(check) => {
                        Self::end_task_dialog(check, mark, cx.entity().downgrade(), window, cx)
                    }
                    Err(e) => window.open_alert_dialog(cx, move |alert, _, _| {
                        mark.mark();
                        alert.title("Can't end this task").description(e.clone())
                    }),
                }
            });
        })
        .detach();
    }

    fn end_task_dialog(
        check: EndCheck,
        mark: DialogMark,
        this: WeakEntity<Self>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let risks = check.risks();
        let mut lines = vec![format!(
            "Removes the worktree {}.",
            sidebar::folder_name(&check.path)
        )];
        if check.ignored > 0 {
            lines.push("Files git ignores there (such as .env.local) are deleted with it.".into());
        }
        match (&check.branch, check.branch_to_delete()) {
            (Some(b), Some(_)) => lines.push(format!(
                "Deletes the branch {b}: its work is in {}.",
                check.base.as_deref().unwrap_or("the main branch")
            )),
            (Some(b), None) if !check.merged && check.unpushed > 0 => lines.push(format!(
                "Keeps the branch {b}, with {} not pushed.",
                if check.unpushed == 1 {
                    "1 commit".to_string()
                } else {
                    format!("{} commits", check.unpushed)
                }
            )),
            (Some(b), None) => lines.push(format!("Keeps the branch {b}.")),
            (None, _) => {}
        }
        if !risks.is_empty() {
            lines.push(format!("This discards {} for good.", risks.join(" and ")));
        }
        let description = lines.join("\n\n");
        let force = !risks.is_empty();
        window.open_alert_dialog(cx, move |alert, _, _| {
            mark.mark();
            let (this, check) = (this.clone(), check.clone());
            alert
                .title(if force {
                    "End the task and discard its work?"
                } else {
                    "End this task?"
                })
                .description(description.clone())
                .show_cancel(true)
                .ok_text(if force { "Discard and end" } else { "End task" })
                .ok_variant(if force {
                    ButtonVariant::Danger
                } else {
                    ButtonVariant::Primary
                })
                .on_ok(move |_, window, cx| {
                    let check = check.clone();
                    let _ = this.update(cx, |this, cx| this.end_task(check, force, window, cx));
                    true
                })
        });
    }

    /// Removes the worktree; the task's session stays in the list, its
    /// branch mark faded like any removed worktree's.
    fn end_task(
        &mut self,
        check: EndCheck,
        force: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cwd = check.path.clone();
        if !self.ending.insert(cwd.clone()) {
            return;
        }
        let ended = cx
            .background_executor()
            .spawn(async move { task_wt::end(&check, force).map(|e| (check.path, e)) });
        cx.spawn_in(window, async move |this, cx| {
            let ended = ended.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.ending.remove(&cwd);
                match ended {
                    Ok((path, ended)) => {
                        if worktree::path_key(&this.cwd) == worktree::path_key(&path) {
                            let branch = match (ended.deleted_branch, ended.kept_branch) {
                                (Some(b), _) => {
                                    format!(" The branch {b} is deleted: its work is merged.")
                                }
                                (None, Some(b)) => format!(" The branch {b} is kept."),
                                _ => String::new(),
                            };
                            this.items.push(Item::Notice(format!(
                                "Task ended: removed the worktree {}.{branch}",
                                sidebar::folder_name(&path)
                            )));
                        }
                    }
                    Err(e) => {
                        let mark = this.dialog_top.next();
                        window.open_alert_dialog(cx, move |alert, _, _| {
                            mark.mark();
                            alert.title("Couldn't end the task").description(e.clone())
                        })
                    }
                }
                this.refresh_sessions();
                cx.notify();
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::DialogTop;

    #[test]
    fn the_last_dialog_built_is_on_top() {
        let top = DialogTop::default();
        let (form, alert) = (top.next(), top.next());
        // A frame builds the form, then an alert opened over it.
        form.mark();
        alert.mark();
        assert!(alert.on_top() && !form.on_top());
        // The alert closed: the next frame builds only the form.
        form.mark();
        assert!(form.on_top());
    }
}
