//! Tasks in their own worktree. "New worktree", picked in the home
//! composer (or by "New task in worktree"), makes a git worktree on a new
//! branch from origin/main when the first prompt is sent, and starts a
//! session there with that prompt. "End task" shows what removing the worktree would lose,
//! asks, then removes it and deletes the branch if agentex made it and it
//! is merged. The git
//! work is `agentex_core::worktree`'s; it runs off the UI thread.

use std::path::{Path, PathBuf};

use agentex_core::worktree::{self as task_wt, EndCheck};
use gpui_kit::component::{Side, WindowExt as _, button::ButtonVariant, spinner::Spinner};

use super::*;
use crate::icons::Lucide;
use crate::style::Palette;

/// The home composer's "New worktree" choice, for the fresh task it was
/// picked in. The worktree is made when the first prompt is sent.
pub(crate) struct WorktreeDraft {
    /// The fresh task's session; any other conversation ignores the draft.
    session: String,
    /// The project the worktree is made from: its main checkout.
    project: PathBuf,
    /// What the branch would start from, once known (`origin/main`, `HEAD`).
    base: Option<String>,
    /// Making the worktree: the attempt's id, to tell it from a later one.
    creating: Option<u64>,
    /// Why the last attempt failed.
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

    /// The open conversation's "New worktree" choice, if it has one.
    pub(crate) fn worktree_draft(&self) -> Option<&WorktreeDraft> {
        self.worktree_draft
            .as_ref()
            .filter(|d| d.session == self.session_id)
    }

    /// Whether the open conversation's worktree is being made.
    pub(crate) fn creating_worktree(&self) -> bool {
        self.worktree_draft().is_some_and(|d| d.creating.is_some())
    }

    /// "New task in worktree" (⇧⌘N, the sidebar): a new chat in `project`
    /// (else the open one's), with "New worktree" picked in its composer.
    pub(crate) fn new_worktree_task(
        &mut self,
        project: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let project = self.task_project(project);
        // Already making one here: keep at it.
        if !(self.creating_worktree() && self.cwd == project) {
            self.new_task_in(Some(project), window, cx);
            self.set_worktree_mode(true, cx);
        }
        self.input.update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    /// Picks "New worktree" (`on`) or "Local" for the open fresh task.
    /// Leaving "New worktree" while the worktree is being made drops it.
    pub(crate) fn set_worktree_mode(&mut self, on: bool, cx: &mut Context<Self>) {
        if !on {
            self.worktree_draft = None;
            cx.notify();
            return;
        }
        if self.worktree_draft().is_some() {
            return;
        }
        let project = self.task_project(None);
        self.worktree_draft = Some(WorktreeDraft {
            session: self.session_id.clone(),
            project: project.clone(),
            base: None,
            creating: None,
            error: None,
        });
        // Said in the strip: no claim of origin/main where it falls back.
        let session = self.session_id.clone();
        let base = cx
            .background_executor()
            .spawn(async move { task_wt::planned_base(&project) });
        cx.spawn(async move |this, cx| {
            let base = base.await;
            let _ = this.update(cx, |this, cx| {
                if let Some(d) = this
                    .worktree_draft
                    .as_mut()
                    .filter(|d| d.session == session)
                {
                    d.base = Some(base);
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// Sent in "New worktree" mode: makes the worktree off the UI thread,
    /// then opens a session in it and sends `text` there. The text stays in
    /// the composer until then, and after a failure. Left meanwhile (another
    /// chat, "Local", ⌘N), the worktree made is removed again.
    pub(crate) fn create_task_worktree(
        &mut self,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.next_token += 1;
        let id = self.next_token;
        let session = self.session_id.clone();
        let Some(draft) = self
            .worktree_draft
            .as_mut()
            .filter(|d| d.session == session && d.creating.is_none())
        else {
            return;
        };
        if text.is_empty() {
            draft.error = Some("Describe the task: its branch is named after it.".into());
            cx.notify();
            return;
        }
        draft.creating = Some(id);
        draft.error = None;
        let project = draft.project.clone();
        let task_text = text.clone();
        let made = cx.background_executor().spawn(async move {
            let root = agentex_core::config::worktrees_dir();
            task_wt::create(&project, &task_text, root.as_deref())
        });
        cx.spawn_in(window, async move |this, cx| {
            let made = made.await;
            let _ = this.update_in(cx, |this, window, cx| {
                // Still wanted only while its chat is open and still waits.
                let ours = this
                    .worktree_draft
                    .as_ref()
                    .is_some_and(|d| d.creating == Some(id));
                let wanted = ours && this.worktree_draft().is_some();
                match made {
                    Ok(made) if wanted => {
                        this.worktree_draft = None;
                        this.start_in_worktree(made, text, window, cx);
                    }
                    Ok(made) => {
                        if ours {
                            this.worktree_draft = None;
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
                    Err(e) => {
                        if let Some(d) = this
                            .worktree_draft
                            .as_mut()
                            .filter(|d| d.creating == Some(id))
                        {
                            d.creating = None;
                            d.error = wanted.then_some(e);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// The "Local / New worktree" select in the home composer's strip and,
    /// in "New worktree" mode, the branch the task gets.
    pub(crate) fn render_worktree_select(&self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let draft = self.worktree_draft();
        let this = cx.entity().downgrade();
        let on = draft.is_some();
        let select = Button::new("worktree-mode")
            .ghost()
            .small()
            .icon(if on {
                Lucide::FolderGit2
            } else {
                Lucide::Folder
            })
            .label(if on { "New worktree" } else { "Local" })
            .dropdown_caret(true)
            .disabled(self.creating_worktree())
            .tooltip(if on {
                "Work in a new worktree on its own branch"
            } else {
                "Work in this folder"
            })
            .dropdown_menu(move |menu, _, _| {
                let mut menu = menu.check_side(Side::Right).min_w(px(200.));
                for (value, label, icon) in [
                    (false, "Local", Lucide::Folder),
                    (true, "New worktree", Lucide::FolderGit2),
                ] {
                    let this = this.clone();
                    menu = menu.item(
                        PopupMenuItem::new(label)
                            .icon(icon)
                            .checked(value == on)
                            .on_click(move |_, _, cx| {
                                let _ =
                                    this.update(cx, |this, cx| this.set_worktree_mode(value, cx));
                            }),
                    );
                }
                menu
            });
        let branch = match draft {
            Some(d) => Some(match &d.base {
                Some(base) => format!("new branch from {base}"),
                None => "new branch".to_string(),
            }),
            None => self
                .git_header
                .as_ref()
                .and_then(|(cwd, h)| (cwd == &self.cwd).then(|| h.branch.clone())),
        };
        h_flex()
            .gap_2()
            .child(select)
            .children(branch.map(|branch| {
                h_flex()
                    .gap_1p5()
                    .px_2()
                    .text_sm()
                    .text_color(p.muted)
                    .child(Icon::new(Lucide::GitBranch).small())
                    .child(div().max_w(px(260.)).truncate().child(branch))
            }))
            .into_any_element()
    }

    /// Over the home composer: the worktree being made, or why it wasn't.
    pub(crate) fn render_worktree_status(&self, p: &Palette) -> Option<AnyElement> {
        let draft = self.worktree_draft()?;
        let row = h_flex().gap_2().px_3().text_sm();
        if draft.creating.is_some() {
            return Some(
                row.text_color(p.muted)
                    .child(Spinner::new().xsmall())
                    .child(format!(
                        "Creating worktree for {}…",
                        sidebar::folder_name(&draft.project)
                    ))
                    .into_any_element(),
            );
        }
        let error = draft.error.clone()?;
        Some(
            row.items_start()
                .text_color(p.danger)
                .child(Icon::new(Lucide::CircleAlert).small())
                .child(div().flex_1().child(error))
                .into_any_element(),
        )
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
                match check {
                    Ok(check) => Self::end_task_dialog(check, cx.entity().downgrade(), window, cx),
                    Err(e) => window.open_alert_dialog(cx, move |alert, _, _| {
                        alert.title("Can't end this task").description(e.clone())
                    }),
                }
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
