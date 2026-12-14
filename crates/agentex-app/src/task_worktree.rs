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
    /// The branch's name, when not made from the first prompt (an issue's).
    pub(crate) branch: Option<String>,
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

    /// The open conversation's "New worktree" choice, to name its branch.
    pub(crate) fn worktree_draft_mut(&mut self) -> Option<&mut WorktreeDraft> {
        let session = &self.session_id;
        self.worktree_draft
            .as_mut()
            .filter(|d| &d.session == session)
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
            branch: None,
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
        let name = draft.branch.clone().unwrap_or_else(|| task_wt::slug(&text));
        let made = cx.background_executor().spawn(async move {
            let root = agentex_core::config::worktrees_dir();
            task_wt::create_named(&project, &name, root.as_deref())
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

    /// The composer's checkout chip: where the chat works, as an icon
    /// (`FolderGit` for a worktree, `Monitor` for the project folder
    /// itself) and the branch. On a fresh chat (`pick`) its menu picks
    /// local or a new worktree; afterwards it shows the full branch and path
    /// and offers to open or copy the folder. It never switches branches.
    pub(crate) fn render_checkout_chip(
        &self,
        pick: bool,
        narrow: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let draft = self.worktree_draft().filter(|_| pick);
        let linked = self.worktrees.linked(&self.cwd);
        let worktree = draft.is_some() || linked.is_some();
        let branch = match (draft, &linked) {
            (Some(_), _) => Some("new branch".to_string()),
            (None, Some(w)) => Some(w.branch.clone()),
            // The live header, else the branch the last refresh saw.
            (None, None) => self
                .git_header
                .as_ref()
                .and_then(|(cwd, h)| (cwd == &self.cwd).then(|| h.branch.clone()))
                .or_else(|| {
                    self.worktrees
                        .info(&self.cwd)
                        .and_then(|f| f.branch.clone())
                }),
        }
        .filter(|b| !b.is_empty());
        let icon = checkout_icon(worktree);
        let path = self.cwd.display().to_string();
        // The project's local chat: a git checkout that is not a worktree,
        // where sessions don't change files unless the project allows it.
        let no_edits = !worktree && branch.is_some() && !self.local_edits_allowed();
        let tooltip = match (draft, &branch) {
            (Some(d), _) => format!(
                "A new branch from {}, in its own folder",
                d.base.as_deref().unwrap_or("the main branch")
            ),
            (None, Some(b)) if no_edits => {
                format!("{b}\n{path}\nLocal checkout: no edits. Code in a worktree.")
            }
            (None, Some(b)) => format!("{b}\n{path}"),
            (None, None) => path.clone(),
        };
        let mut chip = Button::new("checkout-chip")
            .ghost()
            .small()
            .icon(icon)
            .tooltip(tooltip);
        if !narrow && let Some(b) = &branch {
            chip = chip.label(short_branch(b, CHIP_BRANCH_CHARS));
        }
        if no_edits {
            chip = chip.child(Icon::new(Lucide::PencilOff).xsmall());
        }
        let this = cx.entity().downgrade();
        let chip = if pick {
            let on = draft.is_some();
            chip.dropdown_caret(!narrow)
                .disabled(self.creating_worktree())
                .dropdown_menu_with_anchor(Anchor::BottomLeft, move |menu, _, _| {
                    let mut menu = menu.check_side(Side::Right).min_w(px(200.));
                    for (value, label) in [(false, "Local"), (true, "New worktree")] {
                        let this = this.clone();
                        menu = menu.item(
                            PopupMenuItem::new(label)
                                .icon(checkout_icon(value))
                                .checked(value == on)
                                .on_click(move |_, _, cx| {
                                    let _ = this
                                        .update(cx, |this, cx| this.set_worktree_mode(value, cx));
                                }),
                        );
                    }
                    menu
                })
        } else {
            let dir = self.cwd.clone();
            // A worktree removed since: nothing to open there.
            let gone = linked.as_ref().is_some_and(|w| !w.exists);
            chip.dropdown_menu_with_anchor(Anchor::BottomLeft, move |menu, _, cx| {
                let faint = style::palette(cx).muted;
                let mut menu = menu.min_w(px(260.)).max_w(px(420.));
                if let Some(b) = branch.clone() {
                    menu = menu.item(
                        PopupMenuItem::element(move |_, _| div().text_sm().child(b.clone()))
                            .icon(Lucide::GitBranch)
                            .disabled(true),
                    );
                }
                let shown = path.clone();
                let (open, copy) = (dir.clone(), path.clone());
                menu.item(
                    PopupMenuItem::element(move |_, _| {
                        div().text_xs().text_color(faint).child(shown.clone())
                    })
                    .icon(icon)
                    .disabled(true),
                )
                .separator()
                .item(
                    PopupMenuItem::new("Open folder")
                        .icon(Lucide::FolderOpen)
                        .disabled(gone)
                        .on_click(move |_, _, cx| cx.open_with_system(&open)),
                )
                .item(PopupMenuItem::new("Copy path").icon(Lucide::Copy).on_click(
                    move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(copy.clone())),
                ))
            })
        };
        chip.into_any_element()
    }

    /// Whether the open folder's settings let a session on the project's
    /// main checkout change files (`local_edits`); read once per folder.
    fn local_edits_allowed(&self) -> bool {
        *self
            .local_edits
            .borrow_mut()
            .entry(self.cwd.clone())
            .or_insert_with(|| {
                agentex_core::Permissions::load(&self.cwd).is_ok_and(|p| p.local_edits)
            })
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

/// How many characters of a branch the composer chip shows.
const CHIP_BRANCH_CHARS: usize = 28;

/// Where a chat works, as an icon: its own worktree, or the project folder.
pub(crate) fn checkout_icon(worktree: bool) -> Lucide {
    if worktree {
        Lucide::FolderGit
    } else {
        Lucide::Monitor
    }
}

/// `branch` cut to `max` characters, ending in "…" when cut.
fn short_branch(branch: &str, max: usize) -> String {
    if branch.chars().count() <= max {
        return branch.to_string();
    }
    let kept: String = branch.chars().take(max.saturating_sub(1)).collect();
    format!("{kept}…")
}

#[cfg(test)]
mod tests {
    use super::{checkout_icon, short_branch};
    use crate::icons::Lucide;

    #[test]
    fn long_branches_are_cut_with_an_ellipsis() {
        assert_eq!(short_branch("main", 28), "main");
        assert_eq!(short_branch("abcdef", 6), "abcdef");
        assert_eq!(short_branch("abcdefg", 6), "abcde…");
        assert_eq!(short_branch("ñandú-ñandú", 5).chars().count(), 5);
    }

    #[test]
    fn worktrees_and_local_folders_have_their_own_icons() {
        assert!(matches!(checkout_icon(true), Lucide::FolderGit));
        assert!(matches!(checkout_icon(false), Lucide::Monitor));
    }
}
