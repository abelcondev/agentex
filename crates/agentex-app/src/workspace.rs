//! Workspace state: saved sessions, optimistic titles, worktree grouping,
//! archived and hidden projects, in-flight deletions, and Back/Forward
//! navigation. GPUI scheduling, disk persistence, and sidebar rendering stay
//! in the shell (`AgentexApp`).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agentex_core::session::SessionMeta;

use crate::sidebar::{Fresh, Sections, sections};
use crate::titles::Titles;
use crate::worktree::{self, WorktreeMap};

/// What opening a project folder resolves to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ProjectTarget {
    /// The folder's chat is already the open conversation.
    Current,
    /// Open an existing saved session.
    Saved(String),
    /// Start a fresh task in the folder.
    NewTask,
}

/// Workspace state kept behind a focused interface, independent of GPUI.
#[derive(Default)]
pub(crate) struct Workspace {
    /// Every saved session, for the sidebar; re-read when one changes.
    sessions: Vec<SessionMeta>,
    titles: Titles,
    /// Sessions `/clear` moved to History, as saved.
    archived: HashSet<String>,
    /// Folders the task list leaves out, as saved; a folder comes back when
    /// it is opened or a task is made in it.
    hidden_folders: Vec<PathBuf>,
    /// Filesystem-derived linked-worktree grouping; no git per render.
    worktrees: Arc<WorktreeMap>,
    /// Canonical hidden-folder keys, computed with the worktree refresh.
    project_hidden: HashSet<PathBuf>,
    /// Tasks deleted while their agent still worked: a cancelled turn saves
    /// the session when it ends, so the file goes once it has, and the task
    /// stays out of the list meanwhile.
    deleting: HashSet<String>,
    /// Sessions to go back and forward to, most recent last.
    nav_back: Vec<String>,
    nav_forward: Vec<String>,
    /// Grows when the sessions, their titles or their folders may have
    /// changed.
    revision: u64,
}

impl Workspace {
    pub(crate) fn new(archived: HashSet<String>, hidden_folders: Vec<PathBuf>) -> Self {
        Self {
            archived,
            hidden_folders,
            ..Self::default()
        }
    }

    // ---- session catalog & titles ------------------------------------------

    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    pub(crate) fn sessions(&self) -> &[SessionMeta] {
        &self.sessions
    }

    pub(crate) fn session(&self, id: &str) -> Option<&SessionMeta> {
        self.sessions.iter().find(|m| m.id == id)
    }

    pub(crate) fn is_saved(&self, id: &str) -> bool {
        self.sessions.iter().any(|s| s.id == id)
    }

    pub(crate) fn title_revision(&self) -> u64 {
        self.titles.revision()
    }

    pub(crate) fn title_pending(&self, id: &str) -> bool {
        self.titles.pending(id)
    }

    pub(crate) fn begin_rename(&mut self, id: &str, title: &str) -> u64 {
        self.revision += 1;
        self.titles.begin(id, title, &mut self.sessions)
    }

    pub(crate) fn finish_rename(&mut self, id: &str, request: u64) -> bool {
        self.titles.finish(id, request)
    }

    pub(crate) fn invalidate_scans(&mut self) {
        self.titles.invalidate_scans();
    }

    /// Merges a scanned (or existing) session list with unsaved live tasks,
    /// filtering out sessions currently being deleted and applying optimistic
    /// titles for `revision`.
    pub(crate) fn merge_sessions(
        &mut self,
        revision: u64,
        mut list: Vec<SessionMeta>,
        live_unsaved: Vec<SessionMeta>,
    ) {
        self.revision += 1;
        list.retain(|m| !self.deleting.contains(&m.id));
        let mut merged = Vec::new();
        for meta in live_unsaved {
            if list.iter().all(|m| m.id != meta.id) {
                merged.push(meta);
            }
        }
        merged.append(&mut list);
        self.titles.apply(revision, merged, &mut self.sessions);
    }

    /// Refreshes the current session list in place with newly active unsaved
    /// tasks before a background scan finishes.
    pub(crate) fn merge_live(&mut self, live_unsaved: Vec<SessionMeta>) {
        let revision = self.titles.revision();
        let list = std::mem::take(&mut self.sessions);
        self.merge_sessions(revision, list, live_unsaved);
    }

    pub(crate) fn apply_snapshot(
        &mut self,
        revision: u64,
        saved: Vec<SessionMeta>,
        worktrees: impl Into<Arc<WorktreeMap>>,
        hidden: HashSet<PathBuf>,
        live_unsaved: Vec<SessionMeta>,
    ) {
        self.worktrees = worktrees.into();
        self.project_hidden = hidden;
        self.merge_sessions(revision, saved, live_unsaved);
    }

    pub(crate) fn mark_deleting(&mut self, id: String) {
        self.deleting.insert(id);
    }

    pub(crate) fn finish_deleting(&mut self, id: &str) {
        self.deleting.remove(id);
    }

    pub(crate) fn is_deleting(&self, id: &str) -> bool {
        self.deleting.contains(id)
    }

    // ---- worktrees & project identity --------------------------------------

    pub(crate) fn add_issue_task(
        &mut self,
        made: &agentex_core::worktree::Created,
        issue: &worktree::IssueKey,
    ) {
        Arc::make_mut(&mut self.worktrees).add_task(made, issue);
        self.revision += 1;
    }

    pub(crate) fn worktrees(&self) -> &WorktreeMap {
        &self.worktrees
    }

    /// Canonical folder identity from the cached worktree map, falling back to
    /// [`worktree::path_key`] when the folder isn't mapped yet.
    pub(crate) fn folder_key(&self, cwd: &Path) -> PathBuf {
        self.worktrees
            .info(cwd)
            .map_or_else(|| worktree::path_key(cwd), |f| f.key.clone())
    }

    /// Cached folder key without touching the filesystem (for render-time checks).
    pub(crate) fn cached_folder_key(&self, cwd: &Path) -> PathBuf {
        self.worktrees
            .info(cwd)
            .map_or_else(|| cwd.to_path_buf(), |f| f.key.clone())
    }

    pub(crate) fn project_key(&self, project: &Path) -> PathBuf {
        self.worktrees
            .info(project)
            .map(|folder| folder.project_key.clone())
            .unwrap_or_else(|| worktree::path_key(project))
    }

    pub(crate) fn project_cwd(&self, cwd: &Path) -> PathBuf {
        self.worktrees
            .info(cwd)
            .map_or_else(|| cwd.to_path_buf(), |f| f.project_cwd.clone())
    }

    pub(crate) fn in_project(&self, cwd: &Path, project_key: &Path) -> bool {
        self.worktrees
            .info(cwd)
            .is_some_and(|folder| folder.in_project(project_key, &self.project_hidden))
    }

    // ---- archived, hidden folders & sections -------------------------------

    pub(crate) fn archived(&self) -> &HashSet<String> {
        &self.archived
    }

    pub(crate) fn set_archived(&mut self, archived: HashSet<String>) {
        self.revision += 1;
        self.archived = archived;
    }

    pub(crate) fn hidden_folders(&self) -> &[PathBuf] {
        &self.hidden_folders
    }

    pub(crate) fn project_hidden(&self) -> &HashSet<PathBuf> {
        &self.project_hidden
    }

    pub(crate) fn sections<'a>(
        &'a self,
        current_cwd: &'a Path,
        query: &str,
        include_hidden: bool,
        fresh: Option<Fresh<'a>>,
    ) -> Sections<'a> {
        static EMPTY: std::sync::LazyLock<HashSet<PathBuf>> =
            std::sync::LazyLock::new(HashSet::new);
        let hidden = if include_hidden {
            &*EMPTY
        } else {
            &self.project_hidden
        };
        sections(
            &self.sessions,
            current_cwd,
            query,
            hidden,
            fresh,
            &self.archived,
            &self.worktrees,
        )
    }

    pub(crate) fn in_history(
        &self,
        id: &str,
        current_cwd: &Path,
        fresh: Option<Fresh<'_>>,
    ) -> bool {
        self.sections(current_cwd, "", true, fresh)
            .history
            .iter()
            .any(|m| m.id == id)
    }

    /// The chat a folder opens: a project's local chat, or a worktree's agent.
    /// `key` is the folder's canonical identity.
    pub(crate) fn chat_of(
        &self,
        key: &Path,
        current_cwd: &Path,
        fresh: Option<Fresh<'_>>,
    ) -> Option<String> {
        let s = self.sections(current_cwd, "", true, fresh);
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
    }

    /// Resolves what opening `cwd` should do relative to the open conversation.
    pub(crate) fn resolve_project_open(
        &self,
        cwd: &Path,
        current_id: &str,
        current_cwd: &Path,
        fresh: Option<Fresh<'_>>,
    ) -> ProjectTarget {
        let key = self.folder_key(cwd);
        match self.chat_of(&key, current_cwd, fresh) {
            Some(id) if id == current_id => ProjectTarget::Current,
            Some(id) if self.is_saved(&id) => ProjectTarget::Saved(id),
            _ => ProjectTarget::NewTask,
        }
    }

    /// The next visible project, still on disk, to focus after hiding
    /// `excluding_key`.
    pub(crate) fn next_visible_project(
        &self,
        current_cwd: &Path,
        excluding_key: &Path,
    ) -> Option<PathBuf> {
        self.sections(current_cwd, "", false, None)
            .projects
            .into_iter()
            .find(|p| p.key != excluding_key && p.cwd.is_dir())
            .map(|p| p.cwd)
    }

    pub(crate) fn needs_hide(&self, cwd: &Path) -> bool {
        let target = worktree::path_key(cwd);
        !self
            .hidden_folders
            .iter()
            .any(|d| worktree::path_key(d) == target)
    }

    pub(crate) fn record_hidden(&mut self, hidden_folders: Vec<PathBuf>, cwd: &Path) {
        self.hidden_folders = hidden_folders;
        self.project_hidden.insert(worktree::path_key(cwd));
    }

    /// Returns the stored `hidden_folders` entries that should be unhidden
    /// when `cwd` (or its linked main repository) is opened.
    pub(crate) fn unhide_targets(&self, cwd: &Path) -> Vec<PathBuf> {
        if self.hidden_folders.is_empty() {
            return Vec::new();
        }
        let mut candidates = vec![cwd.to_path_buf()];
        if let Some(info) = self.worktrees.info(cwd) {
            if !self.project_hidden.contains(&info.key)
                && !self.project_hidden.contains(&info.project_key)
            {
                return Vec::new();
            }
            if let Some(linked) = &info.linked {
                candidates.push(linked.main_cwd.clone());
            }
        } else if let Some(linked) = worktree::linked_worktree(cwd) {
            candidates.push(linked.main_cwd);
        }
        let mut out = Vec::new();
        for candidate in candidates {
            let key = worktree::path_key(&candidate);
            if let Some(hidden) = self
                .hidden_folders
                .iter()
                .find(|d| worktree::path_key(d) == key)
                .cloned()
                && !out.contains(&hidden)
            {
                out.push(hidden);
            }
        }
        out
    }

    pub(crate) fn set_hidden_folders(&mut self, hidden_folders: Vec<PathBuf>) {
        self.project_hidden = hidden_folders
            .iter()
            .map(|d| worktree::path_key(d))
            .collect();
        self.hidden_folders = hidden_folders;
    }

    // ---- Back / Forward navigation -----------------------------------------

    pub(crate) fn can_go_back(&self) -> bool {
        !self.nav_back.is_empty()
    }

    pub(crate) fn can_go_forward(&self) -> bool {
        !self.nav_forward.is_empty()
    }

    /// Records navigating away from `current_id` to another saved session.
    pub(crate) fn record_visit(&mut self, current_id: &str) {
        if self.is_saved(current_id) && self.nav_back.last().map(String::as_str) != Some(current_id)
        {
            self.nav_back.push(current_id.to_string());
        }
        self.nav_forward.clear();
    }

    /// Records navigating away from `current_id` to a new task.
    pub(crate) fn record_new_task_visit(&mut self, current_id: &str) {
        if self.is_saved(current_id) {
            self.nav_back.push(current_id.to_string());
            self.nav_forward.clear();
        }
    }

    /// Pops the most recent saved session from Back history, pushing
    /// `current_id` to Forward if saved.
    pub(crate) fn pop_back(&mut self, current_id: &str) -> Option<String> {
        while let Some(id) = self.nav_back.pop() {
            if self.is_saved(&id) {
                if self.is_saved(current_id) {
                    self.nav_forward.push(current_id.to_string());
                }
                return Some(id);
            }
        }
        None
    }

    /// Pops the next saved session from Forward history, pushing `current_id`
    /// to Back if saved.
    pub(crate) fn pop_forward(&mut self, current_id: &str) -> Option<String> {
        while let Some(id) = self.nav_forward.pop() {
            if self.is_saved(&id) {
                if self.is_saved(current_id) {
                    self.nav_back.push(current_id.to_string());
                }
                return Some(id);
            }
        }
        None
    }

    /// Drops a deleted session from the catalog and navigation stacks.
    pub(crate) fn forget_task(&mut self, id: &str) {
        self.revision += 1;
        self.sessions.retain(|s| s.id != id);
        self.nav_back.retain(|s| s != id);
        self.nav_forward.retain(|s| s != id);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::PathBuf;

    use agentex_core::session::SessionMeta;

    use super::{ProjectTarget, Workspace};
    use crate::worktree::WorktreeMap;

    fn meta(id: &str, cwd: &str, updated_at: u64) -> SessionMeta {
        SessionMeta {
            id: id.into(),
            cwd: PathBuf::from(cwd),
            title: id.into(),
            provider: "claude".into(),
            model: "sonnet".into(),
            usage: Default::default(),
            created_at: updated_at,
            updated_at,
        }
    }

    fn workspace_with(sessions: Vec<SessionMeta>, folders: &[&str]) -> Workspace {
        let mut wt = WorktreeMap::default();
        wt.refresh(folders.iter().map(PathBuf::from));
        let mut ws = Workspace::default();
        ws.apply_snapshot(0, sessions, wt, HashSet::new(), Vec::new());
        ws
    }

    #[test]
    fn project_switching_resolves_current_saved_and_new_task() {
        let ws = workspace_with(
            vec![meta("a1", "/proj/a", 10), meta("b1", "/proj/b", 20)],
            &["/proj/a", "/proj/b", "/proj/c"],
        );
        let cwd_a = PathBuf::from("/proj/a");
        let cwd_b = PathBuf::from("/proj/b");
        let cwd_c = PathBuf::from("/proj/c");

        assert_eq!(
            ws.resolve_project_open(&cwd_a, "a1", &cwd_a, None),
            ProjectTarget::Current
        );
        assert_eq!(
            ws.resolve_project_open(&cwd_b, "a1", &cwd_a, None),
            ProjectTarget::Saved("b1".into())
        );
        assert_eq!(
            ws.resolve_project_open(&cwd_c, "a1", &cwd_a, None),
            ProjectTarget::NewTask
        );
    }

    #[test]
    fn hiding_and_unhiding_projects_picks_next_visible_project() {
        let root = std::env::temp_dir().join(format!(
            "agentex-next-project-{}",
            agentex_core::session::new_id()
        ));
        let (cwd_a, cwd_b) = (root.join("a"), root.join("b"));
        std::fs::create_dir_all(&cwd_a).unwrap();
        std::fs::create_dir_all(&cwd_b).unwrap();
        let (a, b) = (cwd_a.to_str().unwrap(), cwd_b.to_str().unwrap());
        let mut ws = workspace_with(vec![meta("a1", a, 10), meta("b1", b, 20)], &[a, b]);

        assert!(ws.needs_hide(&cwd_a));
        ws.record_hidden(vec![cwd_a.clone()], &cwd_a);
        assert!(!ws.needs_hide(&cwd_a));

        let key_a = ws.project_key(&cwd_a);
        assert_eq!(ws.next_visible_project(&cwd_a, &key_a), Some(cwd_b.clone()));
        assert_eq!(ws.unhide_targets(&cwd_a), vec![cwd_a.clone()]);
        // Gone from disk, it is not one to go to.
        std::fs::remove_dir(&cwd_b).unwrap();
        assert_eq!(ws.next_visible_project(&cwd_a, &key_a), None);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn back_and_forward_navigation_skips_deleted_sessions() {
        let mut ws = workspace_with(
            vec![
                meta("a", "/proj/a", 10),
                meta("b", "/proj/b", 20),
                meta("c", "/proj/c", 30),
            ],
            &["/proj/a", "/proj/b", "/proj/c"],
        );

        ws.record_visit("a");
        ws.record_visit("b");
        assert!(ws.can_go_back());
        assert!(!ws.can_go_forward());

        // Deleting `b` removes it from Back so popping lands on `a`.
        ws.forget_task("b");
        assert_eq!(ws.pop_back("c"), Some("a".into()));
        assert!(ws.can_go_forward());
        assert_eq!(ws.pop_forward("a"), Some("c".into()));
    }

    #[test]
    fn merge_sessions_filters_deleting_and_keeps_live_unsaved() {
        let mut ws = Workspace::default();
        ws.mark_deleting("gone".into());
        ws.merge_sessions(
            0,
            vec![meta("gone", "/proj/a", 10), meta("kept", "/proj/a", 20)],
            vec![meta("live", "/proj/a", 30)],
        );
        let ids: Vec<_> = ws.sessions().iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["live", "kept"]);

        ws.finish_deleting("gone");
        assert!(!ws.is_deleting("gone"));
    }
}
