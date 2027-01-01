//! One scan and one history read at a time per window. A scan never holds
//! up navigation. Only the UI owns live conversations and drafts.
use super::*;
use std::collections::HashSet;
use std::time::Duration;

#[cfg(test)]
mod tests;

/// How much a refresh takes from the last one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Refresh {
    /// Read only what is seen to have changed: what going from chat to chat
    /// needs, as it changes nothing itself.
    Changed,
    /// Read everything again.
    Full,
}

/// A navigation reads everything again when nothing has for this long, for
/// a change that leaves no trace [`Refresh::Changed`] sees (a session file
/// overwritten in place). There is no timer.
const RECONCILE_AFTER: Duration = Duration::from_secs(5 * 60);

#[derive(Default)]
pub(super) struct SessionIo {
    // The scan owns the index until it returns. Only the worker accesses it.
    scanner: Option<Scanner>,
    /// What was asked for while a scan runs.
    dirty: Option<Refresh>,
    startup: bool,
    /// No scan has ended yet.
    first_scan: bool,
    prompt: Option<String>,
    latest: Option<String>,
    reading: bool,
    wanted: Option<String>,
    pub(super) activity_target: Option<subagents::LiveTask>,
    pub(super) notice: Option<String>,
}

impl SessionIo {
    pub(super) fn loading(&self) -> bool {
        self.wanted.is_some()
    }

    pub(super) fn startup(prompt: Option<String>, notice: Option<String>) -> Self {
        Self {
            startup: true,
            first_scan: true,
            scanner: Some(Scanner::default()),
            prompt,
            notice,
            ..Default::default()
        }
    }

    pub(super) fn cancel_open(&mut self) {
        self.startup = false;
        self.prompt = None;
        self.latest = None;
        self.wanted = None;
        self.activity_target = None;
        self.notice = None;
    }

    pub(super) fn forget(&mut self, id: &str) {
        if self.wanted.as_deref() == Some(id) {
            self.cancel_open();
        }
    }

    pub(super) fn resume_latest(&mut self, command: String) {
        self.latest = Some(command);
    }
}

/// What the last scan found, and what tells whether it still holds.
#[derive(Default)]
struct Scanner {
    index: session::SessionIndex,
    worktrees: Arc<worktree::WorktreeMap>,
    /// When everything was last read.
    full: Option<std::time::Instant>,
}

struct Snapshot {
    saved: Vec<SessionMeta>,
    worktrees: Arc<worktree::WorktreeMap>,
    hidden: HashSet<PathBuf>,
}

impl Scanner {
    fn snapshot(
        &mut self,
        refresh: Refresh,
        mut folders: Vec<PathBuf>,
        hidden: Vec<PathBuf>,
    ) -> Snapshot {
        let full =
            refresh == Refresh::Full || self.full.is_none_or(|at| at.elapsed() >= RECONCILE_AFTER);
        let saved = if full || !self.index.is_current() {
            self.scan()
        } else {
            self.index.sessions()
        };
        folders.extend(saved.iter().map(|m| m.cwd.clone()));
        if full || !self.worktrees.is_current(&folders) {
            self.map_worktrees(folders);
        }
        if full {
            self.full = Some(std::time::Instant::now());
        }
        let hidden = hidden.iter().map(|p| worktree::path_key(p)).collect();
        Snapshot {
            saved,
            worktrees: self.worktrees.clone(),
            hidden,
        }
    }

    fn scan(&mut self) -> Vec<SessionMeta> {
        #[cfg(test)]
        perf::INDEX_SCANS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.index.refresh()
    }

    fn map_worktrees(&mut self, folders: Vec<PathBuf>) {
        let mut worktrees = worktree::WorktreeMap::default();
        worktrees.refresh(folders.iter().cloned());
        // Project rows also show the branch for mains with only worktree tasks.
        let mains: HashSet<_> = folders
            .iter()
            .filter_map(|cwd| worktrees.info(cwd))
            .map(|f| f.project_cwd.clone())
            .filter(|main| worktrees.info(main).is_none())
            .collect();
        if !mains.is_empty() {
            worktrees.refresh(folders.into_iter().chain(mains));
        }
        self.worktrees = Arc::new(worktrees);
    }
}

impl AgentexApp {
    /// Reads the saved sessions and their worktrees again, after a change to
    /// them or when one has to be found.
    pub(crate) fn refresh_sessions(&mut self, cx: &mut Context<Self>) {
        self.refresh(Refresh::Full, cx);
    }

    /// After opening another chat: the list follows the chats now open, and
    /// the disk is read only where it changed.
    pub(crate) fn refresh_after_switch(&mut self, cx: &mut Context<Self>) {
        self.refresh(Refresh::Changed, cx);
    }

    fn refresh(&mut self, refresh: Refresh, cx: &mut Context<Self>) {
        // First turns must be selectable even before the worker starts.
        let live = self.live_unsaved_sessions();
        self.workspace.merge_live(live);
        let Some(scanner) = self.session_io.scanner.take() else {
            self.session_io.dirty = self.session_io.dirty.max(Some(refresh));
            return;
        };
        self.scan_sessions(scanner, refresh, cx);
    }

    fn scan_sessions(&mut self, mut scanner: Scanner, refresh: Refresh, cx: &mut Context<Self>) {
        let revision = self.workspace.title_revision();
        let folders = self
            .conversations()
            .filter(|c| !c.is_placeholder())
            .map(|c| c.cwd.clone())
            .collect();
        let hidden = self.workspace.hidden_folders().to_vec();
        let task = cx.background_executor().spawn(async move {
            let snapshot = scanner.snapshot(refresh, folders, hidden);
            (scanner, snapshot)
        });
        cx.spawn(async move |this, cx| {
            let (scanner, snapshot) = task.await;
            let _ = this.update(cx, |app, cx| {
                // A save, rename, deletion or switch overtook this scan.
                if let Some(refresh) = app.session_io.dirty.take() {
                    app.scan_sessions(scanner, refresh, cx);
                    return;
                }
                app.session_io.scanner = Some(scanner);
                app.apply_snapshot(revision, snapshot, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn apply_snapshot(&mut self, revision: u64, snapshot: Snapshot, cx: &mut Context<Self>) {
        // Leave a draft alone if it changed during /continue.
        let command = self.session_io.latest.take();
        let target = command
            .filter(|command| {
                self.composer_content(cx).text().trim() == command
                    && self.conv().attachments.is_empty()
            })
            .map(|_| {
                snapshot
                    .saved
                    .iter()
                    .find(|m| {
                        m.cwd == self.conv().cwd
                            && m.id != self.conv().session_id
                            && !self.workspace.is_deleting(&m.id)
                    })
                    .map(|m| m.id.clone())
            });
        let live = self.live_unsaved_sessions();
        self.workspace.apply_snapshot(
            revision,
            snapshot.saved,
            snapshot.worktrees,
            snapshot.hidden,
            live,
        );
        self.record_active_project();
        if std::mem::take(&mut self.session_io.first_scan) {
            self.continue_after_launch(cx);
        }
        if std::mem::take(&mut self.session_io.startup) {
            let cwd = self.conv().cwd.clone();
            self.unhide_project(&cwd, cx);
            if let Some(info) = self.workspace.worktrees().info(&cwd)
                && let Some(id) = self.chat_of(&info.key, false)
            {
                self.request_history(&id, cx);
            } else {
                // Already shown in the initial conversation; don't leak it into a later open.
                self.session_io.notice = None;
            }
        } else if let Some(target) = target {
            if let Some(id) = target {
                self.conv_mut().restore_input = Some("".into());
                self.open_session(&id, cx);
            } else {
                let notice = format!("No other saved sessions for {}.", self.conv().cwd.display());
                self.conv_mut().items.push(Item::Notice(notice));
                self.scroll_to_bottom();
            }
        }
    }

    pub(super) fn request_history(&mut self, id: &str, cx: &mut Context<Self>) {
        self.session_io.wanted = Some(id.to_owned());
        if self.session_io.reading {
            return;
        }
        self.session_io.reading = true;
        let revision = self.workspace.title_revision();
        let id = id.to_owned();
        let task = cx.background_executor().spawn(async move {
            #[cfg(test)]
            perf::HISTORY_READS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let result = Session::load(&id);
            (id, result)
        });
        cx.spawn(async move |this, cx| {
            let (id, result) = task.await;
            let _ = this.update(cx, |app, cx| {
                app.session_io.reading = false;
                let Some(wanted) = app.session_io.wanted.take() else {
                    return;
                };
                // An inactive rename can replace the file during this read.
                if wanted != id || revision != app.workspace.title_revision() {
                    app.request_history(&wanted, cx);
                    return;
                }
                let notice = app.session_io.notice.take();
                let prompt = app.session_io.prompt.take();
                let target = app.session_io.activity_target.take();
                app.install_history(result, cx);
                if let Some(task) = target
                    && task.session_id == app.conv().session_id
                {
                    app.show_activity(Some(task.info), cx);
                }
                app.session_io.prompt = prompt;
                if let Some(text) = notice
                    && !app
                        .conv()
                        .items
                        .iter()
                        .any(|i| matches!(i, Item::Notice(existing) if existing == &text))
                {
                    app.conv_mut().items.push(Item::Notice(text));
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn finish_launch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.session_io.startup
            && self.session_io.wanted.is_none()
            && let Some(prompt) = self.session_io.prompt.take()
        {
            cx.defer_in(window, move |app, window, cx| {
                app.set_composer(prompt, window, cx);
                app.submit(window, cx);
            });
        }
    }
}
