//! Tasks in their own worktree. "New task in worktree" takes the task's
//! text (a pasted ticket or a prompt), makes a git worktree on a new branch
//! from origin/main for it, and starts a session there with the text as its
//! first prompt. "End task" shows what removing the worktree would lose,
//! asks, then removes it and deletes the branch if it is merged. The git
//! work is `agentex_core::worktree`'s; it runs off the UI thread.

use std::path::{Path, PathBuf};

use agentex_core::worktree::{self as task_wt, EndCheck};
use gpui_kit::component::{WindowExt as _, button::ButtonVariant, dialog::Dialog};

use super::*;
use crate::icons::Lucide;

/// The "New task in worktree" dialog's state.
pub(crate) struct TaskForm {
    input: Entity<TextareaState>,
    /// The project the worktree is made from.
    project: PathBuf,
    /// Making the worktree: fetching, then checking out.
    busy: bool,
    error: Option<String>,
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
        if self.task_form.as_ref().is_some_and(|f| f.busy) {
            return;
        }
        let project = self.task_project(project);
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
        self.task_form = Some(TaskForm {
            input,
            project,
            busy: false,
            error: None,
        });
        let this = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, window, cx| {
            this.update(cx, |this, cx| this.task_dialog(dialog, window, cx))
                .unwrap_or_else(|_| Dialog::new(cx))
        });
        cx.notify();
    }

    fn task_dialog(&mut self, dialog: Dialog, _: &mut Window, cx: &mut Context<Self>) -> Dialog {
        let Some(form) = &self.task_form else {
            return dialog;
        };
        let p = style::palette(cx);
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
                    .child(format!(
                        "{} · a new branch from origin/main",
                        sidebar::folder_name(&form.project)
                    )),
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
                    .on_click(cx.listener(|this, _, window, cx| {
                        if !this.task_form.as_ref().is_some_and(|f| f.busy) {
                            this.task_form = None;
                        }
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

    /// Makes the worktree, then opens a session in it and sends the text.
    fn start_task(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = self.task_form.as_mut().filter(|f| !f.busy) else {
            return;
        };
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
            let _ = this.update_in(cx, |this, window, cx| match made {
                Ok(made) => {
                    this.task_form = None;
                    window.close_dialog(cx);
                    this.start_in_worktree(made, text, window, cx);
                }
                Err(e) => {
                    match this.task_form.as_mut() {
                        Some(form) => {
                            form.busy = false;
                            form.error = Some(e);
                        }
                        None => this.items.push(Item::Error(e)),
                    }
                    cx.notify();
                }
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

    /// Looks at what ending the task in `cwd` would lose, then asks.
    pub(crate) fn confirm_end_task(
        &mut self,
        cwd: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let check = cx
            .background_executor()
            .spawn(async move { task_wt::check_end(&cwd) });
        cx.spawn_in(window, async move |this, cx| {
            let check = check.await;
            let _ = this.update_in(cx, |_, window, cx| match check {
                Ok(check) => Self::end_task_dialog(check, cx.entity().downgrade(), window, cx),
                Err(e) => window.open_alert_dialog(cx, move |alert, _, _| {
                    alert.title("Can't end this task").description(e.clone())
                }),
            });
        })
        .detach();
    }

    fn end_task_dialog(check: EndCheck, this: WeakEntity<Self>, window: &mut Window, cx: &mut App) {
        let risks = check.risks();
        let mut lines = vec![format!(
            "Removes the worktree {}.",
            sidebar::folder_name(&check.path)
        )];
        match (&check.branch, check.merged) {
            (Some(b), true) => lines.push(format!(
                "Deletes the branch {b}: its work is in {}.",
                check.base.as_deref().unwrap_or("the main branch")
            )),
            (Some(b), false) => lines.push(format!("Keeps the branch {b}: it is not merged.")),
            (None, _) => {}
        }
        if !risks.is_empty() {
            lines.push(format!(
                "This discards {}. It can't be undone.",
                risks.join(" and ")
            ));
        }
        let description = lines.join("\n\n");
        let force = !risks.is_empty();
        window.open_alert_dialog(cx, move |alert, _, _| {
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
        let ended = cx
            .background_executor()
            .spawn(async move { task_wt::end(&check, force).map(|e| (check.path, e)) });
        cx.spawn_in(window, async move |this, cx| {
            let ended = ended.await;
            let _ = this.update_in(cx, |this, window, cx| {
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
                    Err(e) => window.open_alert_dialog(cx, move |alert, _, _| {
                        alert.title("Couldn't end the task").description(e.clone())
                    }),
                }
                this.refresh_sessions();
                cx.notify();
            });
        })
        .detach();
    }
}
