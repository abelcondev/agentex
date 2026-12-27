//! The Activity tab and the project_status tool, in the real window, on
//! repositories made for the test. Their pull requests are put in the cache
//! by hand: no `gh` runs.
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use agentex_core::{AgentEvent, Decision, message::Usage, session};
use gpui_kit::{TestAppContext, VisualTestContext};
use tokio::sync::oneshot;

use super::{Fixture, folder};
use crate::attention::{Status, parse_prs};
use crate::project_activity::ProjectActivity;
use crate::side::SideTab;
use crate::worktree::fixtures::git;

pub(super) fn permission(tool: &str) -> (AgentEvent, oneshot::Receiver<Decision>) {
    let (reply, rx) = oneshot::channel();
    let ev = AgentEvent::PermissionRequest {
        tool: tool.into(),
        summary: "echo hi".into(),
        diff: None,
        allow_always: false,
        project_rules: vec![],
        reply,
    };
    (ev, rx)
}

/// A project with a saved local chat and a saved chat in a worktree per
/// branch.
pub(super) struct Project {
    pub(super) main: PathBuf,
    pub(super) local: String,
    pub(super) tasks: Vec<String>,
}

impl Project {
    pub(super) fn new(home: &Path, branches: &[&str]) -> Self {
        let dir = folder(home);
        let main = dir.join("app");
        std::fs::create_dir_all(&main).unwrap();
        git(&main, &["init", "-q", "-b", "main", "."]);
        git(&main, &["commit", "-q", "--allow-empty", "-m", "first"]);
        let tasks = branches
            .iter()
            .map(|branch| {
                let wt = dir.join(branch);
                let path = wt.to_str().unwrap();
                git(&main, &["worktree", "add", "-q", "-b", branch, path]);
                let id = Fixture::save(wt);
                let mut saved = session::Session::load(&id).unwrap();
                saved.title = format!("Work on {branch}");
                saved.save().unwrap();
                id
            })
            .collect();
        let local = Fixture::save(main.clone());
        Self { main, local, tasks }
    }
}

impl Fixture {
    /// Lists `projects` in the app, with a read of each one's pull requests
    /// under way that never ends, so no other starts.
    pub(super) fn list(&self, projects: &[&Project], cx: &mut VisualTestContext) {
        self.app.update(cx, |app, _| {
            for p in projects {
                let key = crate::worktree::path_key(&p.main);
                app.notifications.prs_mut().start(&key);
            }
        });
        self.app.update(cx, |app, cx| app.refresh_sessions(cx));
        self.draw(cx);
    }

    /// Opens chat `id` and starts a turn in it.
    pub(super) fn turn(&self, id: &str, cx: &mut VisualTestContext) -> u64 {
        self.go(id, cx);
        self.app.update(cx, |app, cx| {
            let token = app.conv().token;
            app.dispatch(token, AgentEvent::TurnStarted, cx);
            token
        })
    }

    fn show(&self, tab: SideTab, cx: &mut VisualTestContext) {
        self.app.update(cx, |app, cx| app.show_side_tab(tab, cx));
        self.settle(cx);
    }

    /// Draws past the drawer's opening animation, which moves the tab.
    fn settle(&self, cx: &mut VisualTestContext) {
        self.draw(cx);
        std::thread::sleep(Duration::from_millis(200));
        cx.executor().advance_clock(Duration::from_millis(200));
        self.draw(cx);
    }

    /// The tab's data, and how often it was checked, built and drawn.
    fn work(&self, cx: &mut VisualTestContext) -> (usize, usize, usize) {
        self.app.read_with(cx, |app, cx| {
            let tab = &app.activity_tab;
            (tab.checks, tab.builds, tab.renders(cx))
        })
    }

    fn shown(&self, cx: &mut VisualTestContext) -> ProjectActivity {
        self.app
            .read_with(cx, |app, _| app.activity_tab.data.as_ref().clone())
    }

    /// What project_status answers chat `token`.
    pub(super) fn ask(&self, token: u64, cx: &mut VisualTestContext) -> String {
        let (reply, mut rx) = oneshot::channel();
        self.app.update(cx, |app, cx| {
            app.dispatch(token, AgentEvent::ProjectStatus { reply }, cx)
        });
        rx.try_recv().expect("answered at once")
    }
}

fn titles(a: &ProjectActivity) -> Vec<&str> {
    a.tasks.iter().map(|t| t.title.as_str()).collect()
}

#[gpui_kit::test]
fn the_tab_and_the_tool_agree_and_stay_in_their_project(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let a = Project::new(&t.home, &["login-12", "cache-13", "docs-14"]);
    let b = Project::new(&t.home, &["secret-99"]);
    t.list(&[&a, &b], cx);
    let other = t.turn(&b.tasks[0], cx);
    let login = t.turn(&a.tasks[0], cx);
    t.turn(&a.tasks[1], cx);
    let local = t.turn(&a.local, cx);
    t.show(SideTab::Activity, cx);

    let (ask, _answer) = permission("bash");
    let (ask_other, _other_answer) = permission("write");
    t.app.update(cx, |app, cx| {
        app.dispatch(login, ask, cx);
        app.dispatch(other, ask_other, cx);
    });
    t.draw(cx);

    let shown = t.shown(cx);
    // What waits comes first, then what works, then the rest. The local
    // chat, which only works, isn't a task of its own.
    assert_eq!(
        titles(&shown),
        ["Work on login-12", "Work on cache-13", "Work on docs-14"]
    );
    let first = &shown.tasks[0];
    assert_eq!(first.status, Some(Status::Question));
    assert_eq!(first.what.as_deref(), Some("Permission to use bash"));
    assert_eq!(
        (first.issue, first.branch.as_deref()),
        (Some(12), Some("login-12"))
    );
    assert!(first.model.is_some());
    assert_eq!(shown.meta().as_deref(), Some("1 need you"));

    // The tool says the same, whichever chat is open.
    let answer = t.ask(local, cx);
    assert_eq!(answer, shown.summary());
    t.go(&b.local, cx);
    assert_eq!(t.ask(local, cx), answer);
    assert!(answer.contains("Permission to use bash") && !answer.contains("secret"));

    // The tab followed to the other project, and shows only its own.
    let shown = t.shown(cx);
    assert_eq!(titles(&shown), ["Work on secret-99"]);
    assert_eq!(
        shown.tasks[0].what.as_deref(),
        Some("Permission to use write")
    );
}

#[gpui_kit::test]
fn streaming_never_builds_or_draws_the_tab(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let a = Project::new(&t.home, &["login-12", "cache-13"]);
    t.list(&[&a], cx);
    let parked = t.turn(&a.tasks[0], cx);
    let open = t.turn(&a.tasks[1], cx);
    t.show(SideTab::Activity, cx);
    let (checks, builds, renders) = t.work(cx);
    assert!(builds > 0 && renders > 0);

    for i in 0..50 {
        for token in [open, parked] {
            t.app.update(cx, |app, cx| {
                app.dispatch(token, AgentEvent::TextDelta("token ".into()), cx);
                let usage = Usage {
                    output_tokens: i,
                    ..Usage::default()
                };
                app.dispatch(token, AgentEvent::Usage(usage), cx);
                app.dispatch(token, AgentEvent::ContextTokens(i), cx);
            });
            cx.run_until_parked();
        }
    }
    let after = t.work(cx);
    assert!(after.0 > checks, "the app was notified");
    assert_eq!((after.1, after.2), (builds, renders));

    // A burst of events in one update is one build and one frame.
    let mut answers = Vec::new();
    t.app.update(cx, |app, cx| {
        for token in [open, parked, open, parked] {
            let (ask, rx) = permission("bash");
            answers.push(rx);
            app.dispatch(token, ask, cx);
        }
    });
    cx.run_until_parked();
    let after = t.work(cx);
    assert_eq!((after.1, after.2), (builds + 1, renders + 1));
    assert_eq!(t.shown(cx).meta().as_deref(), Some("2 need you"));

    // Built again, but the same to the eye: not drawn.
    t.app.update(cx, |app, cx| app.refresh_sessions(cx));
    t.draw(cx);
    let after = t.work(cx);
    assert!(after.1 > builds + 1);
    assert_eq!(after.2, renders + 1);

    // Nor does it follow the clock.
    let before = t.work(cx);
    for _ in 0..10 {
        cx.executor().advance_clock(Duration::from_secs(60));
        t.draw(cx);
    }
    assert_eq!(t.work(cx).2, before.2);
}

#[gpui_kit::test]
fn hidden_it_does_nothing_and_opens_up_to_date(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let a = Project::new(&t.home, &["login-12"]);
    t.list(&[&a], cx);
    let token = t.turn(&a.tasks[0], cx);
    // Closed, or on another tab.
    t.show(SideTab::Notifications, cx);
    let (ask, _answer) = permission("bash");
    t.app.update(cx, |app, cx| {
        app.dispatch(token, AgentEvent::TextDelta("hi".into()), cx);
        app.dispatch(token, ask, cx);
    });
    t.draw(cx);
    assert_eq!(t.work(cx), (0, 0, 0));

    t.show(SideTab::Activity, cx);
    assert_eq!(t.shown(cx).tasks[0].status, Some(Status::Question));

    // Behind Settings too.
    t.app
        .update_in(cx, |app, window, cx| app.toggle_settings(window, cx));
    t.draw(cx);
    let hidden = t.work(cx);
    t.app.update(cx, |app, cx| {
        app.conv_mut().pending.clear();
        app.dispatch(token, AgentEvent::TurnEnded, cx);
    });
    t.draw(cx);
    assert_eq!(t.work(cx), hidden);
    t.app
        .update_in(cx, |app, window, cx| app.toggle_settings(window, cx));
    t.settle(cx);
    assert_eq!(t.shown(cx).tasks[0].what.as_deref(), Some("Finished"));
}

#[gpui_kit::test]
fn opening_and_asking_read_nothing_from_github(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let a = Project::new(&t.home, &["login-12", "cache-13"]);
    let empty = Project::new(&t.home, &[]);
    t.list(&[&a, &empty], cx);
    let key = crate::worktree::path_key(&a.main);
    let reads = |cx: &mut VisualTestContext| {
        t.app
            .read_with(cx, |app, _| app.notifications.prs().reads())
    };
    let before = reads(cx);
    t.go(&a.local, cx);
    let local = t.app.read_with(cx, |app, _| app.conv().token);

    // Nothing read yet: said, not taken for "no pull requests".
    t.show(SideTab::Activity, cx);
    assert!(t.shown(cx).github().starts_with("GitHub not read yet"));

    // A read lands: green checks are not leave to merge.
    let prs = |state: &str| {
        parse_prs(
            format!(
                r#"[{{"number":5,"state":"OPEN","headRefName":"login-12","url":"https://github.com/o/r/pull/5",
                 "statusCheckRollup":[{{"status":"COMPLETED","conclusion":"{state}"}}]}}]"#
            )
            .as_bytes(),
        )
        .unwrap()
    };
    let started = Instant::now();
    t.app.update(cx, |app, cx| {
        let cache = app.notifications.prs_mut();
        cache.note_read(&key, None, 1_766_750_000_000);
        cache.finish(&key, Ok(prs("SUCCESS")), started);
        cache.start(&key);
        cx.notify();
    });
    t.draw(cx);
    let shown = t.shown(cx);
    assert_eq!(shown.tasks[0].status, Some(Status::PrReady));
    let pr = shown.tasks[0].pr.as_ref().unwrap();
    assert_eq!(pr.text, "PR #5: checks green, merge still needs approval");
    assert_eq!(pr.url, "https://github.com/o/r/pull/5");
    let good = shown.github();
    assert!(good.starts_with("GitHub read "), "{good}");

    // Offline: what was read stays, marked as possibly out of date.
    t.app.update(cx, |app, cx| {
        let offline = "error connecting to api.github.com".to_string();
        let cache = app.notifications.prs_mut();
        cache.note_read(&key, Some(&offline), 1_766_760_000_000);
        cache.finish(&key, Err(offline), Instant::now());
        cache.start(&key);
        // And a turn ran on the branch since.
        cache.mark_stale(&key, "login-12", Instant::now());
        cx.notify();
    });
    t.draw(cx);
    let shown = t.shown(cx);
    let line = shown.github();
    assert!(line.contains("api.github.com") && line.contains("out of date"));
    assert!(line.contains(good.strip_prefix("GitHub read ").unwrap()));
    let task = shown.tasks.iter().find(|t| t.issue == Some(12)).unwrap();
    assert_eq!(
        task.pr.as_ref().unwrap().text,
        "PR #5: not read since the last turn"
    );
    assert_eq!(t.ask(local, cx), shown.summary());

    // A project without tasks.
    t.go(&empty.local, cx);
    let shown = t.shown(cx);
    assert!(shown.tasks.is_empty() && shown.meta().is_none());
    assert!(shown.summary().contains("No tasks"));

    // Each test put its own reads under way; the tab and the tool, none.
    assert_eq!(reads(cx), before + 2);
}

#[gpui_kit::test]
fn read_questions_yield_to_merged_pr_and_leave_activity_intact(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let p = Project::new(&t.home, &["feature"]);
    let key = crate::worktree::path_key(&p.main);
    t.list(&[&p], cx);
    let id = &p.tasks[0];
    let task = t.turn(id, cx);
    let local = t.turn(&p.local, cx);
    t.app.update(cx, |app, cx| {
        app.dispatch(task, AgentEvent::TextDelta("Merge this?".into()), cx);
        app.dispatch(task, AgentEvent::TurnEnded, cx);
        assert_eq!(app.notifications.unread(id), Some(Status::Question));
        assert!(app.with_all_sections(false, |all| app.project_has_unread(all, &key)));
    });
    t.go(id, cx);
    t.go(&p.local, cx);
    t.app.update(cx, |app, _| {
        for _ in 0..2 {
            let prs =
                parse_prs(br#"[{"number":5,"state":"MERGED","headRefName":"feature"}]"#).unwrap();
            app.notifications
                .prs_mut()
                .finish(&key, Ok(prs), Instant::now());
            app.note_status(id, false, false);
            let cwd = &app.workspace.session(id).unwrap().cwd;
            assert_eq!(app.sidebar_status(id, cwd), Some(Status::Merged));
            assert!(!app.with_all_sections(false, |all| app.project_has_unread(all, &key)));
        }
    });
    t.show(SideTab::Activity, cx);
    assert_eq!(t.shown(cx).tasks[0].status, Some(Status::Question));

    t.go(id, cx);
    let (request, _reply) = permission("bash");
    t.app.update(cx, |app, cx| {
        app.dispatch(local, request, cx);
        assert_eq!(
            app.sidebar_status(&p.local, &p.main),
            Some(Status::Question)
        );
        assert!(app.with_all_sections(false, |all| app.project_has_unread(all, &key)));
    });
    t.go(&p.local, cx);
    t.go(id, cx);
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.sidebar_status(&p.local, &p.main), None);
        assert!(!app.with_all_sections(false, |all| app.project_has_unread(all, &key)));
        assert_eq!(app.status(&p.local), Some(Status::Question));
    });
}
