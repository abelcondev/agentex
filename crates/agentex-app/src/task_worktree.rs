//! Tasks in their own worktree. "New worktree", picked in the home
//! composer (or by "New task in worktree"), makes a git worktree on a new
//! branch from origin/main when the first prompt is sent, and starts a
//! session there with that prompt. Deleting a worktree's chat shows what
//! removing the worktree would lose, asks, stops its agent, then removes it
//! (deleting the branch if agentex made it and it is merged) and the chat
//! with it. The git
//! work is `agentex_core::worktree`'s; it runs off the UI thread.

use std::path::{Path, PathBuf};

use agentex_core::worktree::{self as task_wt, EndCheck};
use gpui_kit::component::{Side, spinner::Spinner};

use super::*;
use crate::icons::Lucide;
use crate::style::{IconSize, Palette};

/// The home composer's "New worktree" choice, for the fresh task it was
/// picked in. The worktree is made when the first prompt is sent.
pub(crate) struct WorktreeDraft {
    /// The fresh task's session; any other conversation ignores the draft.
    session: String,
    /// The project the worktree is made from: its main checkout.
    project: PathBuf,
    /// What the branch would start from, when known (`origin/main`, `HEAD`).
    base: Option<String>,
    /// Making the worktree: the attempt's id, to tell it from a later one.
    creating: Option<u64>,
    /// What is being done, when it isn't just making the worktree: an empty
    /// origin is published first (see [`crate::publish`]).
    progress: Option<String>,
    /// Why the last attempt failed.
    error: Option<String>,
    /// An issue's branch, and the prompt it is for: used only when that
    /// prompt is the one sent, else the branch is made from the prompt.
    pub(crate) issue: Option<IssueDraft>,
}

#[derive(Clone)]
pub(crate) struct IssueDraft {
    number: u64,
    branch: String,
    prompt: String,
}

impl IssueDraft {
    pub(crate) fn new(number: u64, title: &str, prompt: &str) -> Self {
        Self {
            number,
            branch: issues::issue_branch(number, title),
            prompt: prompt.into(),
        }
    }
}

/// Replacing the Issues prompt drops both the branch and issue ownership.
fn draft_branch(issue: Option<&IssueDraft>, text: &str) -> (String, Option<u64>) {
    match issue {
        Some(issue) if issue.prompt.trim() == text.trim() => {
            (issue.branch.clone(), Some(issue.number))
        }
        _ => (task_wt::slug(text), None),
    }
}

impl AgentexApp {
    /// The project a new worktree task branches from: `project`, else the
    /// open conversation's, as its main checkout when it is a worktree.
    fn task_project(&self, project: Option<PathBuf>) -> PathBuf {
        project.unwrap_or_else(|| self.workspace.project_cwd(&self.conv().cwd))
    }

    /// The open conversation's "New worktree" choice, to name its branch.
    pub(crate) fn worktree_draft_mut(&mut self) -> Option<&mut WorktreeDraft> {
        let session = self.conversations.get(&self.active)?.session_id.as_str();
        self.worktree_draft
            .as_mut()
            .filter(|d| d.session == session)
    }

    /// The open conversation's "New worktree" choice, if it has one.
    pub(crate) fn worktree_draft(&self) -> Option<&WorktreeDraft> {
        self.worktree_draft
            .as_ref()
            .filter(|d| d.session == self.conv().session_id)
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
        if project.is_none() && self.no_project() {
            return;
        }
        let project = self.task_project(project);
        // Already making one here: keep at it.
        if !(self.creating_worktree() && self.conv().cwd == project) {
            self.new_task_in(Some(project), window, cx);
            self.go_to_fresh(true, cx);
        }
        self.input.update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    /// Picks "New worktree" (`on`) or "Project chat" for the open fresh task.
    /// Leaving "New worktree" while the worktree is being made drops it.
    pub(crate) fn set_worktree_mode(&mut self, on: bool, cx: &mut Context<Self>) {
        self.session_io.cancel_open();
        if !on {
            self.worktree_draft = None;
            self.record_active_project();
            cx.notify();
            return;
        }
        if self.worktree_draft().is_some() {
            return;
        }
        let project = self.task_project(None);
        self.worktree_draft = Some(WorktreeDraft {
            session: self.conv().session_id.clone(),
            project: project.clone(),
            base: None,
            creating: None,
            progress: None,
            error: None,
            issue: None,
        });
        self.record_active_project();
        // Said in the strip: no claim of origin/main where it falls back.
        let session = self.conv().session_id.clone();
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
                    d.base = base;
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
    /// chat, "Project chat", ⌘N), the worktree made is removed again.
    pub(crate) fn create_task_worktree(
        &mut self,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.next_token += 1;
        let id = self.next_token;
        let session = self.conv().session_id.clone();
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
        let project = draft.project.clone();
        let (name, number) = draft_branch(draft.issue.as_ref(), &text);
        let issue = number.map(|number| worktree::IssueKey {
            project: self.workspace.project_key(&project),
            number,
        });
        if let Some(key) = &issue {
            if self.open_issue_worktree(key.number, cx) || self.join_issue_start(key, cx) {
                return;
            }
            self.issue_starts.insert(key.clone(), Vec::new());
        }
        let draft = self.worktree_draft_mut().unwrap();
        draft.creating = Some(id);
        draft.progress = None;
        draft.error = None;
        let handle = window.window_handle();
        cx.spawn_in(window, async move |this, cx| {
            let chat = this.clone();
            let progress = move |text: String, cx: &mut AsyncApp| {
                chat.update(cx, |this, cx| {
                    let wanted = this
                        .worktree_draft()
                        .is_some_and(|d| d.creating == Some(id));
                    if wanted && let Some(d) = this.worktree_draft.as_mut() {
                        d.progress = Some(text);
                        cx.notify();
                    }
                    wanted
                })
                .unwrap_or(false)
            };
            let made = crate::publish::make_worktree(
                project,
                name,
                issue.clone(),
                Some(handle),
                progress,
                cx,
            )
            .await;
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
                        if let Some(key) = &issue {
                            this.workspace.add_issue_task(&made, key);
                        }
                        this.start_in_worktree(made, text, window, cx);
                        if let Some(key) = &issue {
                            this.finish_issue_start(key, Ok(()));
                        }
                    }
                    Ok(made) => {
                        if let Some(key) = &issue {
                            this.finish_issue_start(
                                key,
                                Err("Worktree creation cancelled.".into()),
                            );
                        }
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
                        if let Some(key) = &issue {
                            this.finish_issue_start(key, Err(e.clone()));
                        }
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
        let linked = self.workspace.worktrees().linked(&self.conv().cwd);
        let worktree = draft.is_some() || linked.is_some();
        let branch = match (draft, &linked) {
            (Some(_), _) => Some("new branch".to_string()),
            (None, Some(w)) => Some(w.branch.clone()),
            // The live header, else the branch the last refresh saw.
            (None, None) => self
                .git_header
                .as_ref()
                .and_then(|(cwd, h)| (cwd == &self.conv().cwd).then(|| h.branch.clone()))
                .or_else(|| {
                    self.workspace
                        .worktrees()
                        .info(&self.conv().cwd)
                        .and_then(|f| f.branch.clone())
                }),
        }
        .filter(|b| !b.is_empty());
        let icon = checkout_icon(worktree);
        let path = self.conv().cwd.display().to_string();
        // The project's local chat, where sessions don't change files unless
        // the project allows it.
        let no_edits = !worktree && self.local_read_only();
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
        // That it is protected shows at the strip's other end.
        let chip_icon = if pick || branch.is_none() {
            icon
        } else {
            Lucide::GitBranch
        };
        let mut chip = crate::composer::chip(Button::new("checkout-chip"))
            .font_family(crate::fonts::mono())
            .font_weight(style::CODE_INLINE.weight)
            .text_size(px(11.5))
            .tooltip(tooltip);
        let label: Option<SharedString> = match &branch {
            Some(b) if !narrow => Some(short_branch(b, CHIP_BRANCH_CHARS).into()),
            // Outside git the picker still says what it picks.
            None if pick && !narrow => Some("Project chat".into()),
            _ => None,
        };
        chip = match label {
            Some(label) => chip.child(crate::composer::chip_body(chip_icon, Some(label))),
            None => {
                crate::composer::icon_chip(chip.child(crate::composer::chip_body(chip_icon, None)))
            }
        };
        let this = cx.entity().downgrade();
        let chip = if pick {
            let on = draft.is_some();
            chip.dropdown_caret(!narrow)
                .disabled(self.creating_worktree())
                .dropdown_menu_with_anchor(Anchor::BottomLeft, move |menu, _, _| {
                    let mut menu = menu.check_side(Side::Right).min_w(px(200.));
                    for (value, label) in [(false, "Project chat"), (true, "New worktree")] {
                        let this = this.clone();
                        menu = menu.item(
                            PopupMenuItem::new(label)
                                .icon(Icon::new(checkout_icon(value)).medium())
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
            let dir = self.conv().cwd.clone();
            // A worktree removed since: nothing to open there.
            let gone = linked.as_ref().is_some_and(|w| !w.exists);
            chip.dropdown_menu_with_anchor(Anchor::BottomLeft, move |menu, _, cx| {
                let faint = style::palette(cx).muted;
                let mut menu = menu.min_w(px(260.)).max_w(px(420.));
                if let Some(b) = branch.clone() {
                    menu = menu.item(
                        PopupMenuItem::element(move |_, _| div().text_sm().child(b.clone()))
                            .icon(Icon::new(Lucide::GitBranch).medium())
                            .disabled(true),
                    );
                }
                let shown = path.clone();
                let (open, copy) = (dir.clone(), path.clone());
                menu.item(
                    PopupMenuItem::element(move |_, _| {
                        div().text_xs().text_color(faint).child(shown.clone())
                    })
                    .icon(Icon::new(icon).medium())
                    .disabled(true),
                )
                .separator()
                .item(
                    PopupMenuItem::new("Open folder")
                        .icon(Icon::new(Lucide::FolderOpen).medium())
                        .disabled(gone)
                        .on_click(move |_, _, cx| cx.open_with_system(&open)),
                )
                .item(
                    PopupMenuItem::new("Copy path")
                        .icon(Icon::new(Lucide::Copy).medium())
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()))
                        }),
                )
            })
        };
        chip.into_any_element()
    }

    /// Whether the open chat is the project's local chat, which doesn't
    /// change files, as its agent decides it ([`issues::local_read_only`]);
    /// a fresh chat set to make a worktree is not.
    pub(crate) fn local_read_only(&self) -> bool {
        self.worktree_draft().is_none()
            && issues::local_read_only(self.main_checkout(), self.local_edits_allowed())
    }

    /// Whether the open folder is its project's main checkout (not a linked
    /// worktree, not outside git, not before the first commit); read once
    /// per folder, and again by [`Self::refresh_git_header`] until it is.
    pub(crate) fn main_checkout(&self) -> bool {
        *self
            .main_checkout
            .borrow_mut()
            .entry(self.conv().cwd.clone())
            .or_insert_with(|| agentex_core::worktree::is_local_checkout(&self.conv().cwd))
    }

    /// Whether the user lets a session on the open folder's project's main
    /// checkout change files (`local_edits` in the user's config file);
    /// read once per folder.
    fn local_edits_allowed(&self) -> bool {
        self.local_edits_allowed_in(&self.conv().cwd)
    }

    /// The same for the project checked out at `cwd`.
    pub(crate) fn local_edits_allowed_in(&self, cwd: &Path) -> bool {
        *self
            .local_edits
            .borrow_mut()
            .entry(cwd.to_path_buf())
            .or_insert_with(|| {
                let user = agentex_core::permissions::user_file();
                agentex_core::permissions::local_edits_allowed(&user, cwd).unwrap_or(false)
            })
    }

    /// Over the home composer: the worktree being made, or why it wasn't.
    pub(crate) fn render_worktree_status(&self, p: &Palette) -> Option<AnyElement> {
        let draft = self.worktree_draft()?;
        let row = h_flex().gap_2().px_3().text_sm();
        if draft.creating.is_some() {
            return Some(
                row.text_color(p.muted)
                    .child(Spinner::new().small())
                    .child(draft.progress.clone().unwrap_or_else(|| {
                        format!(
                            "Creating worktree for {}…",
                            sidebar::folder_name(&draft.project)
                        )
                    }))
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
        let cur = self.conv().session_id.clone();
        self.workspace.record_new_task_visit(&cur);
        // On the model the fresh chat's composer showed: the Issues pane may
        // have picked it for this chat alone.
        let provider = self.conv().provider.clone();
        // The prompt leaves with its images: the fresh chat keeps no draft.
        let images = self.take_draft(cx).images;
        self.reset_on(Some(made.path.clone()), Some(provider), cx);
        let mut notice = format!(
            "Working in {} on the new branch {}, from {}.",
            sidebar::folder_name(&made.path),
            made.branch,
            made.base
        );
        if let Some(note) = made.note {
            notice = format!("{notice} {note}");
        }
        self.conv_mut().items.push(Item::Notice(notice));
        self.set_composer(text, window, cx);
        self.conv_mut().attachments = images;
        self.submit(window, cx);
    }

    /// Whether `cwd` is a task worktree that can be ended: a linked worktree
    /// still on disk.
    pub(crate) fn can_end_task(&self, cwd: &Path) -> bool {
        self.workspace
            .worktrees()
            .linked(cwd)
            .is_some_and(|w| w.exists)
    }

    /// Whether ending the task in `cwd` is being checked or done.
    pub(crate) fn ending_task(&self, cwd: &Path) -> bool {
        self.ending.contains(cwd)
    }

    /// Delete on a worktree's row: asks immediately, then stops its agent,
    /// checks what removing the worktree in `cwd` would lose (fetching first),
    /// and removes it — or asks again to confirm discarding risky work.
    pub(crate) fn confirm_end_task(
        &mut self,
        cwd: PathBuf,
        chat: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.ending.contains(&cwd) {
            return;
        }
        let ending = self.ending_of(cwd, chat);
        Self::confirm_end_task_dialog(ending, cx.entity().downgrade(), window, cx);
    }

    fn confirm_end_task_dialog(
        ending: Ending,
        this: WeakEntity<Self>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let description = confirm_end_task_lines(&ending).join("\n\n");
        style::open_confirm_danger(
            window,
            cx,
            "Delete this worktree?",
            description,
            "Delete",
            move |window, cx| {
                let ending = ending.clone();
                let _ = this.update(cx, |this, cx| this.begin_end_task(ending, window, cx));
            },
        );
    }

    /// Runs after the user confirms Delete: stops the worktree's agents, runs
    /// `check_end` off the UI thread, and either deletes directly (when safe)
    /// or prompts for explicit discard confirmation if work would be lost.
    fn begin_end_task(&mut self, ending: Ending, window: &mut Window, cx: &mut Context<Self>) {
        let cwd = ending.cwd.clone();
        if !self.ending.insert(cwd.clone()) {
            return;
        }
        cx.notify();
        let stopped = self.stop_agents_in(&cwd);
        cx.spawn_in(window, async move |this, cx| {
            if !stopped.is_empty() {
                // This runs on gpui's executor: its timer, never
                // `tokio::time` (see `remove_when_idle`).
                let limit = cx
                    .background_executor()
                    .timer(std::time::Duration::from_secs(30));
                let idle = futures::future::join_all(stopped.iter().map(|s| s.idle()));
                futures::future::select(std::pin::pin!(idle), limit).await;
                drop(stopped);
            }
            let dir = cwd.clone();
            let check = cx
                .background_executor()
                .spawn(async move { task_wt::check_end(&dir) })
                .await;
            let check = match check {
                Ok(check) if check.safe() => check,
                other => {
                    let _ = this.update_in(cx, |this, window, cx| {
                        this.ending.remove(&cwd);
                        cx.notify();
                        match other {
                            Ok(check) => {
                                let ending = this.ending_of(cwd.clone(), ending.chat.clone());
                                Self::end_task_dialog(
                                    check,
                                    ending,
                                    cx.entity().downgrade(),
                                    window,
                                    cx,
                                )
                            }
                            Err(e) => {
                                style::open_alert(window, cx, "Couldn't delete the worktree", e)
                            }
                        }
                    });
                    return;
                }
            };
            let ended = cx
                .background_executor()
                .spawn(async move { task_wt::end(&check, false).map(|e| (check, e)) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.ending.remove(&cwd);
                match ended {
                    Ok((check, ended)) => this.after_end(&check, ended, &ending, cx),
                    Err(e) => style::open_alert(window, cx, "Couldn't delete the worktree", e),
                }
                this.refresh_sessions(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// What deleting `chat`, the agent of the worktree `cwd`, takes along.
    fn ending_of(&self, cwd: PathBuf, chat: String) -> Ending {
        let key = self.folder_key(&cwd);
        let older = self
            .workspace
            .sessions()
            .iter()
            .filter(|s| s.id != chat && self.folder_key(&s.cwd) == key)
            .count();
        Ending {
            busy: self.folder_busy(&cwd),
            older,
            cwd,
            chat,
        }
    }

    /// A folder's identity, as the worktree map knows it.
    fn folder_key(&self, cwd: &Path) -> PathBuf {
        self.workspace.folder_key(cwd)
    }

    fn end_task_dialog(
        check: EndCheck,
        ending: Ending,
        this: WeakEntity<Self>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let force = !check.risks().is_empty();
        let description = end_task_lines(&check, &ending).join("\n\n");
        let title = if force {
            "Delete the worktree and discard its work?"
        } else {
            "Delete this worktree?"
        };
        let ok_text = if force {
            "Discard and delete"
        } else {
            "Delete"
        };
        style::open_confirm_danger(
            window,
            cx,
            title,
            description,
            ok_text,
            move |window, cx| {
                let (check, ending) = (check.clone(), ending.clone());
                let _ = this.update(cx, |this, cx| {
                    this.end_task(check, ending, force, window, cx)
                });
            },
        );
    }

    /// Cancels the turns of every conversation in `cwd` that works or waits
    /// on the user, open or parked, and hands back their sessions to wait
    /// for. Nothing is closed: if the worktree can't go, its chat stays.
    fn stop_agents_in(&mut self, cwd: &Path) -> Vec<SessionHandle> {
        let key = self.folder_key(cwd);
        let mut stopped = Vec::new();
        let mut ids = Vec::new();
        for c in self.conversations() {
            if c.busy() && self.folder_key(&c.cwd) == key {
                c.session.cancel();
                stopped.push(c.session.clone());
                ids.push(c.session_id.clone());
            }
        }
        // Should the worktree stay, so does the user's stop.
        for id in ids {
            self.follow_ups.hold(&id);
        }
        stopped
    }

    /// Stops the worktree's agents, removes the worktree, then deletes its
    /// chat. Should the worktree stay (git refused, or it changed while the
    /// agent stopped), the chat stays too, and why shows.
    fn end_task(
        &mut self,
        check: EndCheck,
        ending: Ending,
        force: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cwd = ending.cwd.clone();
        if !self.ending.insert(cwd.clone()) {
            return;
        }
        cx.notify();
        let stopped = self.stop_agents_in(&cwd);
        cx.spawn_in(window, async move |this, cx| {
            let check = if stopped.is_empty() {
                check
            } else {
                // This runs on gpui's executor: its timer, never
                // `tokio::time` (see `remove_when_idle`).
                let limit = cx
                    .background_executor()
                    .timer(std::time::Duration::from_secs(30));
                let idle = futures::future::join_all(stopped.iter().map(|s| s.idle()));
                futures::future::select(std::pin::pin!(idle), limit).await;
                drop(stopped);
                // What the agent did up to its stop counts: check again.
                let dir = check.path.clone();
                let again = cx
                    .background_executor()
                    .spawn(async move { task_wt::check_end(&dir) })
                    .await;
                match again {
                    Ok(newer) if check.covers(&newer) => newer,
                    again => {
                        let _ = this.update_in(cx, |this, window, cx| {
                            this.ending.remove(&cwd);
                            cx.notify();
                            match again {
                                // It now loses more than was agreed to: ask
                                // again, about what is there now.
                                Ok(newer) => {
                                    let ending = this.ending_of(cwd.clone(), ending.chat.clone());
                                    Self::end_task_dialog(
                                        newer,
                                        ending,
                                        cx.entity().downgrade(),
                                        window,
                                        cx,
                                    )
                                }
                                Err(e) => {
                                    style::open_alert(window, cx, "Couldn't delete the worktree", e)
                                }
                            }
                        });
                        return;
                    }
                }
            };
            let ended = cx
                .background_executor()
                .spawn(async move { task_wt::end(&check, force).map(|e| (check, e)) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.ending.remove(&cwd);
                match ended {
                    Ok((check, ended)) => this.after_end(&check, ended, &ending, cx),
                    Err(e) => style::open_alert(window, cx, "Couldn't delete the worktree", e),
                }
                this.refresh_sessions(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// The worktree is gone: its chat goes too. Open, it gives way to the
    /// project's local chat, which says what happened to the branch.
    fn after_end(
        &mut self,
        check: &EndCheck,
        ended: task_wt::Ended,
        ending: &Ending,
        cx: &mut Context<Self>,
    ) {
        let project = self
            .workspace
            .worktrees()
            .info(&ending.cwd)
            .map_or_else(|| check.main.clone(), |f| f.project_cwd.clone());
        let open = self.conv().session_id == ending.chat;
        self.remove_session(&ending.chat, Some(project.clone()), cx);
        if !open {
            return;
        }
        let key = self.project_key(&project);
        if let Some(local) = self
            .chat_of(&key, false)
            .filter(|id| self.is_saved(id) && *id != self.conv().session_id)
        {
            self.go_to_session(&local, cx);
        }
        let branch = match (ended.deleted_branch, ended.kept_branch) {
            (Some(b), _) => format!(" The branch {b} is deleted: its work is merged."),
            (None, Some(b)) => format!(" The branch {b} is kept."),
            _ => String::new(),
        };
        let notice = format!(
            "Deleted the worktree {} and its chat.{branch}",
            sidebar::folder_name(&check.path)
        );
        if self.session_io.loading() {
            self.session_io.notice = Some(notice);
        } else {
            self.conv_mut().items.push(Item::Notice(notice));
        }
    }
}

/// Deleting a worktree's chat: the worktree, the chat, and what the dialog
/// says about them.
#[derive(Clone)]
struct Ending {
    /// The worktree's folder, as its sidebar row knows it.
    cwd: PathBuf,
    /// The worktree's agent, deleted with it.
    chat: String,
    /// Whether an agent there works or waits on the user: it is stopped.
    busy: bool,
    /// The worktree's other sessions: they stay in History, read-only.
    older: usize,
}

/// The initial delete confirmation dialog's paragraphs, shown immediately
/// before running git checks.
fn confirm_end_task_lines(ending: &Ending) -> Vec<String> {
    let mut lines = vec![format!(
        "Removes the worktree {} and deletes its chat.",
        sidebar::folder_name(&ending.cwd)
    )];
    if ending.busy {
        lines.push("Its agent is stopped first.".into());
    }
    match ending.older {
        0 => {}
        1 => lines.push("Its older chat stays in History, read-only.".into()),
        n => lines.push(format!("Its {n} older chats stay in History, read-only.")),
    }
    lines
}

/// The delete dialog's paragraphs: what goes, what stays, what is lost.
fn end_task_lines(check: &EndCheck, ending: &Ending) -> Vec<String> {
    let mut lines = vec![format!(
        "Removes the worktree {} and deletes its chat.",
        sidebar::folder_name(&check.path)
    )];
    if ending.busy {
        lines.push("Its agent is stopped first.".into());
    }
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
    match ending.older {
        0 => {}
        1 => lines.push("Its older chat stays in History, read-only.".into()),
        n => lines.push(format!("Its {n} older chats stay in History, read-only.")),
    }
    let risks = check.risks();
    if !risks.is_empty() {
        lines.push(format!("This discards {} for good.", risks.join(" and ")));
    }
    lines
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
    use super::{
        Ending, checkout_icon, confirm_end_task_lines, draft_branch, end_task_lines, short_branch,
    };
    use crate::icons::Lucide;
    use agentex_core::worktree::EndCheck;
    use std::path::PathBuf;

    fn check() -> EndCheck {
        EndCheck {
            path: PathBuf::from("/w/fix-288"),
            main: PathBuf::from("/w/main"),
            git_dir: PathBuf::from("/w/main/.git"),
            branch: Some("fix-288".into()),
            head: "abc".into(),
            base: Some("origin/main".into()),
            status: String::new(),
            changes: 0,
            ignored: 0,
            unpushed: 0,
            merged: true,
            task: true,
        }
    }

    fn ending(busy: bool, older: usize) -> Ending {
        Ending {
            cwd: PathBuf::from("/w/fix-288"),
            chat: "chat".into(),
            busy,
            older,
        }
    }

    #[test]
    fn immediate_delete_dialog_describes_worktree_agent_and_older_chats() {
        assert_eq!(
            confirm_end_task_lines(&ending(false, 0)),
            ["Removes the worktree fix-288 and deletes its chat."]
        );
        assert_eq!(
            confirm_end_task_lines(&ending(true, 1)),
            [
                "Removes the worktree fix-288 and deletes its chat.",
                "Its agent is stopped first.",
                "Its older chat stays in History, read-only.",
            ]
        );
        assert_eq!(
            confirm_end_task_lines(&ending(false, 3)),
            [
                "Removes the worktree fix-288 and deletes its chat.",
                "Its 3 older chats stay in History, read-only.",
            ]
        );
    }

    #[test]
    fn post_confirm_check_gates_discard_prompt_on_risks() {
        // Clean merged worktree: safe, deletes directly after single Delete click.
        assert!(check().safe());

        // Clean worktree with unmerged commits on a named branch: branch is kept,
        // so nothing is lost and no discard confirmation is needed.
        let mut unmerged_branch = check();
        unmerged_branch.merged = false;
        unmerged_branch.unpushed = 2;
        assert!(unmerged_branch.safe());

        // Uncommitted changes: not safe, prompts for explicit discard confirmation.
        let mut dirty = check();
        dirty.changes = 1;
        assert!(!dirty.safe());

        // Detached HEAD with unpushed commits: not safe, prompts for discard.
        let mut detached = check();
        detached.branch = None;
        detached.merged = false;
        detached.unpushed = 1;
        assert!(!detached.safe());
    }

    #[test]
    fn the_delete_dialog_says_what_goes_and_what_stays() {
        let lines = end_task_lines(&check(), &ending(false, 0));
        assert_eq!(
            lines,
            [
                "Removes the worktree fix-288 and deletes its chat.",
                "Deletes the branch fix-288: its work is in origin/main.",
            ]
        );
        let mut risky = check();
        risky.merged = false;
        risky.unpushed = 2;
        risky.changes = 1;
        risky.ignored = 3;
        let lines = end_task_lines(&risky, &ending(true, 2));
        assert_eq!(
            lines,
            [
                "Removes the worktree fix-288 and deletes its chat.",
                "Its agent is stopped first.",
                "Files git ignores there (such as .env.local) are deleted with it.",
                "Keeps the branch fix-288, with 2 commits not pushed.",
                "Its 2 older chats stay in History, read-only.",
                "This discards 1 uncommitted change for good.",
            ]
        );
        let lines = end_task_lines(&check(), &ending(false, 1));
        assert_eq!(lines[2], "Its older chat stays in History, read-only.");
    }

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

    #[test]
    fn the_issue_branch_is_used_only_for_the_issue_prompt() {
        let issue = super::IssueDraft::new(287, "Fix it", "Work on GitHub issue #287: Fix it");
        assert_eq!(
            draft_branch(Some(&issue), "Work on GitHub issue #287: Fix it"),
            ("fix-it-287".into(), Some(287))
        );
        // The composer's text was replaced: the branch is the new task's.
        let other = draft_branch(Some(&issue), "Rename the sidebar");
        assert_eq!(other.1, None);
        assert_eq!(other, draft_branch(None, "Rename the sidebar"));
    }
}
