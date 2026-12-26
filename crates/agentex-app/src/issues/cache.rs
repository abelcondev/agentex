//! The selection belongs to a repository. A response belongs to one
//! search and cursor there, even if another chat is visible when it arrives.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::{Fetched, IssueState, Page, Status};
use crate::{Entity, InputState, Subscription, worktree};

const MAX_AGE: Duration = Duration::from_secs(5 * 60);
const MAX_PAGES: usize = 32;

/// Let gh resolve the repository (including forks and its default remote).
/// Notice local configuration changes without spawning gh on every switch.
/// Keep only a fingerprint since remote URLs can contain credentials.
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub(super) struct RepoKey {
    project: PathBuf,
    config: u64,
}

impl RepoKey {
    pub(super) fn new(cwd: &Path) -> Self {
        let mut hash = DefaultHasher::new();
        let project = if let Some(repo) = worktree::repository(cwd) {
            let common = worktree::path_key(&repo.common_dir);
            for path in [common.join("config"), repo.git_dir.join("config.worktree")] {
                // Ignore unrelated changes such as setting a branch's upstream.
                // gh still decides which of these remotes is the default.
                let Ok(config) = std::fs::read(path) else {
                    continue;
                };
                let mut relevant = false;
                for line in String::from_utf8_lossy(&config).lines().map(str::trim) {
                    if let Some(header) = line.strip_prefix('[') {
                        let section = header
                            .split([' ', '\t', '.', ']'])
                            .next()
                            .unwrap_or_default();
                        relevant = matches!(
                            section.to_ascii_lowercase().as_str(),
                            "remote" | "url" | "include" | "includeif" | "extensions"
                        );
                        if section.eq_ignore_ascii_case("includeif") {
                            repo.git_dir.hash(&mut hash);
                            repo.branch.hash(&mut hash);
                        }
                    }
                    if relevant {
                        line.hash(&mut hash);
                    }
                }
            }
            common
        } else {
            worktree::path_key(cwd)
        };
        std::env::var_os("GH_REPO").hash(&mut hash);
        Self {
            project,
            config: hash.finish(),
        }
    }
}

#[derive(Clone, Default, Hash, PartialEq, Eq)]
pub(super) struct Query {
    pub(super) state: IssueState,
    pub(super) status: Option<String>,
    pub(super) label: Option<String>,
    pub(super) search: String,
    pub(super) after: Option<String>,
}

#[derive(Default)]
pub(super) struct Entry {
    pub(super) page: Option<Page>,
    pub(super) error: Option<String>,
    pub(super) fetched: Option<Instant>,
    pending: bool,
    invalid: bool,
}

#[derive(Default)]
pub(super) struct Project {
    pub(super) query: Query,
    pub(super) search_input: Option<(Entity<InputState>, Subscription)>,
    previous: Vec<Option<String>>,
    repo: Option<String>,
    statuses: Option<Vec<Status>>,
    pages: HashMap<Query, Entry>,
    generation: u64,
}

impl Project {
    pub(super) fn entry(&self) -> Option<&Entry> {
        self.pages.get(&self.query)
    }

    pub(super) fn statuses(&self) -> &[Status] {
        self.statuses.as_deref().unwrap_or_default()
    }

    pub(super) fn page(&self) -> usize {
        self.previous.len()
    }

    pub(super) fn first(&mut self) {
        self.previous.clear();
        self.query.after = None;
    }

    pub(super) fn turn(&mut self, next: bool) {
        if next {
            if let Some(cursor) = self
                .entry()
                .and_then(|e| e.page.as_ref())
                .and_then(|p| p.next.clone())
            {
                self.previous.push(self.query.after.replace(cursor));
            }
        } else if let Some(after) = self.previous.pop() {
            self.query.after = after;
        }
    }

    fn invalidate(&mut self) {
        self.generation += 1;
        for entry in self.pages.values_mut() {
            entry.pending = false;
            entry.invalid = true;
        }
    }
}

pub(super) struct Request {
    key: RepoKey,
    generation: u64,
    pub(super) query: Query,
    pub(super) repo: Option<String>,
    pub(super) statuses: bool,
    pub(super) with_status: bool,
}

#[derive(Default)]
pub(super) struct Cache {
    pub(super) active: Option<RepoKey>,
    projects: HashMap<RepoKey, Project>,
}

impl Cache {
    pub(super) fn select(&mut self, key: RepoKey) -> bool {
        if self.active.as_ref() == Some(&key) {
            return false;
        }
        self.projects.entry(key.clone()).or_default();
        self.active = Some(key);
        true
    }

    pub(super) fn current(&self) -> &Project {
        &self.projects[self.active.as_ref().expect("Issues tab loaded")]
    }

    pub(super) fn current_mut(&mut self) -> &mut Project {
        self.projects
            .get_mut(self.active.as_ref().expect("Issues tab loaded"))
            .unwrap()
    }

    pub(super) fn invalidate(&mut self, key: &RepoKey) -> bool {
        if let Some(project) = self.projects.get_mut(key) {
            project.invalidate();
        }
        self.active.as_ref() == Some(key)
    }

    pub(super) fn start(&mut self, refresh: bool, now: Instant) -> Option<Request> {
        let key = self.active.clone()?;
        let project = self.current_mut();
        if let Some(entry) = project.entry() {
            let fresh = !entry.invalid
                && entry
                    .fetched
                    .is_some_and(|t| now.duration_since(t) <= MAX_AGE);
            if entry.pending || (fresh && !refresh) {
                return None;
            }
        }
        if refresh {
            project.invalidate();
        }
        project
            .pages
            .entry(project.query.clone())
            .or_default()
            .pending = true;
        Some(Request {
            key,
            generation: project.generation,
            query: project.query.clone(),
            repo: project.repo.clone(),
            statuses: refresh || project.statuses.is_none(),
            with_status: !project.statuses().is_empty(),
        })
    }

    /// Returns whether anything visible changed. A successful revalidation
    /// with identical rows only advances the timestamp.
    pub(super) fn finish(
        &mut self,
        req: Request,
        result: Result<Fetched, String>,
        now: Instant,
    ) -> bool {
        let project = self.projects.get_mut(&req.key).unwrap();
        if req.generation != project.generation {
            return false;
        }
        let visible = self.active.as_ref() == Some(&req.key) && project.query == req.query;
        let entry = project.pages.get_mut(&req.query).unwrap();
        entry.pending = false;
        let changed = match result {
            Ok(f) => {
                project.repo = Some(f.repo);
                let mut changed = entry.error.take().is_some();
                if f.statuses.is_some() && f.statuses != project.statuses {
                    project.statuses = f.statuses;
                    changed = true;
                }
                if entry.page.as_ref() != Some(&f.page) {
                    entry.page = Some(f.page);
                    changed = true;
                }
                entry.invalid = false;
                entry.fetched = Some(now);
                changed
            }
            Err(error) => {
                entry.error = Some(error);
                true
            }
        };
        if project.pages.len() > MAX_PAGES
            && let Some(old) = project
                .pages
                .iter()
                .filter(|(q, e)| **q != project.query && !e.pending)
                .min_by_key(|(_, e)| e.fetched)
                .map(|(q, _)| q.clone())
        {
            project.pages.remove(&old);
        }
        visible && changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AgentEvent;
    use crate::issues::{WorkOn, fetch};
    use crate::worktree::fixtures::{cleanup, git, nested_worktrees};
    use gpui_kit::TestAppContext;
    use std::sync::Arc;

    #[derive(Default)]
    struct FakeGh {
        calls: Vec<String>,
        offline: bool,
    }

    impl FakeGh {
        fn run(&mut self, args: &[String]) -> Result<Vec<u8>, String> {
            let cmd = args.join(" ");
            self.calls.push(cmd.clone());
            if self.offline {
                return Err("offline".into());
            }
            if cmd.starts_with("repo view") {
                return Ok(b"org/repo\n".to_vec());
            }
            if cmd.contains("planningStatuses") {
                return Ok(br#"{"data":{"repository":{"planningStatuses":{"nodes":[
                    {"id":"1","name":"Todo","category":{"key":"planned","state":"OPEN"}}
                ]}}}}"#
                    .to_vec());
            }
            assert!(cmd.contains("q=repo:org/repo is:issue"));
            let number = if cmd.contains("after=cursor") { 2 } else { 1 };
            Ok(serde_json::json!({"data":{"search":{
                "issueCount":21, "pageInfo":{"endCursor":"cursor","hasNextPage":number == 1},
                "nodes":[{"number":number, "title":"Test"}]
            }}})
            .to_string()
            .into_bytes())
        }

        fn complete(&mut self, cache: &mut Cache, req: Request, now: Instant) -> bool {
            let result = fetch(&req, |args| self.run(args));
            cache.finish(req, result, now)
        }
    }

    fn key(project: &str) -> RepoKey {
        RepoKey {
            project: project.into(),
            config: 0,
        }
    }

    #[test]
    fn one_search_across_worktrees_until_the_remote_changes() {
        let (local, a, b) = nested_worktrees("issues");
        git(
            &local,
            &["remote", "add", "origin", "https://github.com/org/repo.git"],
        );
        let mut cache = Cache::default();
        let mut gh = FakeGh::default();
        let now = Instant::now();
        cache.select(RepoKey::new(&local));
        let req = cache.start(false, now).unwrap();
        for dir in [&a, &b] {
            assert!(!cache.select(RepoKey::new(dir)));
            assert!(cache.start(false, now).is_none());
        }
        assert!(gh.complete(&mut cache, req, now));
        git(&a, &["config", "branch.qa-a.remote", "origin"]);
        for dir in [&local, &a, &b, &local] {
            assert!(!cache.select(RepoKey::new(dir)));
            assert!(cache.start(false, now).is_none());
        }
        assert_eq!(gh.calls.len(), 3, "repo, statuses and one page");
        git(
            &a,
            &[
                "remote",
                "set-url",
                "origin",
                "https://github.com/org/other.git",
            ],
        );
        assert!(cache.select(RepoKey::new(&local)));
        assert!(cache.current().entry().is_none());
        let req = cache.start(false, now).unwrap();
        assert!(req.repo.is_none());
        assert!(gh.complete(&mut cache, req, now));
        assert_eq!(gh.calls.len(), 6);
        git(&local, &["config", "extensions.worktreeConfig", "true"]);
        git(
            &b,
            &["config", "--worktree", "remote.origin.gh-resolved", "base"],
        );
        assert_ne!(RepoKey::new(&a), RepoKey::new(&b));
        cleanup(&local);
    }

    #[test]
    fn late_replies_stay_with_their_project_filters_and_cursor() {
        let mut cache = Cache::default();
        let mut gh = FakeGh::default();
        let now = Instant::now();
        cache.select(key("one"));
        let first = cache.start(false, now).unwrap();
        gh.complete(&mut cache, first, now);
        cache.current_mut().query = Query {
            label: Some("bug".into()),
            status: Some("Todo".into()),
            search: "needle".into(),
            ..Default::default()
        };
        let filtered = cache.start(false, now).unwrap();
        gh.complete(&mut cache, filtered, now);
        assert!(gh.calls[3].contains("status:\"Todo\" label:\"bug\" sort:created-desc needle"));
        cache.current_mut().turn(true);
        let second = cache.start(false, now).unwrap();
        cache.select(key("two"));
        assert!(cache.current().query.search.is_empty());
        let other = cache.start(false, now).unwrap();
        cache.select(key("one"));
        assert_eq!(cache.current().query.search, "needle");
        assert_eq!(cache.current().page(), 1);
        assert!(cache.start(false, now).is_none());
        assert!(!gh.complete(&mut cache, other, now));
        assert!(cache.current().entry().unwrap().page.is_none());
        cache.current_mut().turn(false);
        assert!(cache.start(false, now).is_none());
        assert!(!gh.complete(&mut cache, second, now));
        let number = |cache: &Cache| {
            let page = cache.current().entry().unwrap().page.as_ref().unwrap();
            page.issues[0].number
        };
        assert_eq!(number(&cache), 1);
        cache.current_mut().turn(true);
        assert_eq!(number(&cache), 2);
        cache.current_mut().first();
        cache.current_mut().query = Query {
            state: IssueState::Closed,
            ..Default::default()
        };
        let closed = cache.start(false, now).unwrap();
        cache.current_mut().query = Query::default();
        assert!(cache.start(false, now).is_none());
        assert!(!gh.complete(&mut cache, closed, now));
        assert!(gh.calls[8].contains("is:closed"));
        cache.select(key("two"));
        assert!(cache.start(false, now).is_none());
        assert!(!cache.invalidate(&key("one")));
        assert!(cache.start(false, now).is_none());
        assert_eq!(gh.calls.len(), 9);
    }

    #[test]
    fn revalidate_silently_keep_on_failure_and_ignore_pre_mutation_replies() {
        let mut cache = Cache::default();
        let mut gh = FakeGh::default();
        let now = Instant::now();
        cache.select(key("one"));
        let req = cache.start(false, now).unwrap();
        assert!(gh.complete(&mut cache, req, now));
        assert!(cache.start(false, now + MAX_AGE).is_none());
        let stale = now + MAX_AGE + Duration::from_secs(1);
        let req = cache.start(false, stale).unwrap();
        assert!(cache.current().entry().unwrap().page.is_some());
        assert!(cache.start(false, stale).is_none());
        assert!(!gh.complete(&mut cache, req, stale));
        assert!(cache.start(false, stale).is_none());
        assert_eq!(gh.calls.len(), 4);
        let later = stale + MAX_AGE + Duration::from_secs(1);
        gh.offline = true;
        let req = cache.start(false, later).unwrap();
        assert!(gh.complete(&mut cache, req, later));
        let entry = cache.current().entry().unwrap();
        assert_eq!(entry.error.as_deref(), Some("offline"));
        assert_eq!(entry.fetched, Some(stale));
        assert_eq!(entry.page.as_ref().unwrap().total, 21);
        gh.offline = false;
        let retry = cache.start(true, later).unwrap();
        assert!(gh.complete(&mut cache, retry, later));
        assert_eq!(gh.calls.len(), 7, "manual refresh also loads statuses");
        assert!(cache.current().entry().unwrap().error.is_none());
        let old = cache.start(true, later).unwrap();
        assert!(cache.invalidate(&key("one")));
        let new = cache.start(false, later).unwrap();
        assert!(!cache.finish(old, Err("obsolete".into()), later));
        assert!(cache.start(false, later).is_none());
        assert!(!gh.complete(&mut cache, new, later));
        assert_eq!(gh.calls.len(), 8);
    }

    #[gpui_kit::test]
    fn visible_navigation_uses_active_chat_and_hidden_writes_wait(cx: &mut TestAppContext) {
        use crate::draft::tests::Fixture;
        use crate::side::SideTab;
        use std::sync::Mutex;
        let (local, a, b) = nested_worktrees("issues-pane");
        let (t, cx) = Fixture::open(cx);
        let fake = Arc::new(Mutex::new(FakeGh::default()));
        let calls = fake.clone();
        t.app.update(cx, |app, cx| {
            app.side.issues.mock_gh =
                Some(Arc::new(move |_, args| calls.lock().unwrap().run(args)));
            app.conv_mut().cwd = local.clone();
            app.show_side_tab(SideTab::Issues, cx);
        });
        t.draw(cx);
        for dir in [&a, &b, &local] {
            t.app.update(cx, |app, cx| {
                app.conv_mut().cwd = dir.clone();
                app.after_switch(cx);
                assert_eq!(app.side.issues.meta().as_deref(), Some("21 open"));
                let action = if dir == &local {
                    WorkOn::MakeWorktree
                } else {
                    WorkOn::Composer
                };
                assert_eq!(app.work_on_for(1), action);
            });
            t.draw(cx);
        }
        assert_eq!(fake.lock().unwrap().calls.len(), 3);
        t.app.update_in(cx, |app, window, cx| {
            app.close_side(window, cx);
            app.conv_mut().cwd = a.clone();
            app.after_switch(cx);
            let summary = "gh issue close 1";
            app.dispatch(
                app.active,
                AgentEvent::ToolCall {
                    id: "tool".into(),
                    name: "bash".into(),
                    summary: summary.into(),
                    input: serde_json::json!({"command":summary}),
                    diff: None,
                },
                cx,
            );
            app.dispatch(
                app.active,
                AgentEvent::ToolResult {
                    id: "tool".into(),
                    content: "ok".into(),
                    is_error: false,
                    full_output: None,
                    total_lines: None,
                },
                cx,
            );
        });
        t.draw(cx);
        assert_eq!(fake.lock().unwrap().calls.len(), 3);
        t.app
            .update(cx, |app, cx| app.show_side_tab(SideTab::Issues, cx));
        t.draw(cx);
        assert_eq!(fake.lock().unwrap().calls.len(), 4);
        cleanup(&local);
    }
}
