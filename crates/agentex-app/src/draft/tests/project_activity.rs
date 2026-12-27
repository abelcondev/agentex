//! The Worktrees card and the project_status tool, in the real window, on
//! repositories made for the test. Their pull requests are put in the cache
//! by hand: no `gh` runs.
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use agentex_core::tasks::{TaskInfo, TaskKind};
use agentex_core::{AgentEvent, Decision, message::Usage, session};
use gpui_kit::{
    Bounds, Focusable as _, Modifiers, Pixels, TestAppContext, VisualTestContext, px, size,
};
use tokio::sync::oneshot;

use super::{Fixture, folder};
use crate::Item;
use crate::attention::{Status, parse_prs};
use crate::project_activity::ProjectActivity;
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

    /// Ends chat `token`'s turn, saved first as its agent does.
    pub(super) fn end(&self, token: u64, cx: &mut VisualTestContext) {
        let id = self
            .app
            .read_with(cx, |app, _| app.conversations[&token].session_id.clone());
        let mut saved = session::Session::load(&id).unwrap();
        saved.updated_at = session::now_ms() + 1;
        saved.save().unwrap();
        self.app.update(cx, |app, cx| app.refresh_sessions(cx));
        self.app
            .update(cx, |app, cx| app.dispatch(token, AgentEvent::TurnEnded, cx));
        self.draw(cx);
    }

    /// How often the activity was checked and built, and the card drawn.
    fn work(&self, cx: &mut VisualTestContext) -> (usize, usize, usize) {
        self.app.read_with(cx, |app, cx| {
            let cache = &app.activity_cache;
            (cache.checks, cache.builds, app.worktrees_card.renders(cx))
        })
    }

    /// What the open Project chat's card is made from.
    fn shown(&self, cx: &mut VisualTestContext) -> ProjectActivity {
        self.app.read_with(cx, |app, _| {
            app.current_activity().expect("in Project chat").clone()
        })
    }

    /// The titles under each of the card's sections: waiting, working,
    /// results and older ones.
    fn sections(&self, cx: &mut VisualTestContext) -> [Vec<String>; 4] {
        self.app.read_with(cx, |app, _| {
            let m = &app.worktrees_card.model;
            [&m.waiting, &m.working, &m.results, &m.older]
                .map(|tasks| tasks.iter().map(|t| t.title.clone()).collect())
        })
    }

    fn click(&self, selector: &'static str, cx: &mut VisualTestContext) {
        let at = bounds(selector, cx).center();
        cx.simulate_click(at, Modifiers::none());
        self.draw(cx);
    }

    /// Puts a good read of `main`'s pull requests in the cache.
    fn read_prs(&self, main: &Path, prs: &str, cx: &mut VisualTestContext) {
        let key = crate::worktree::path_key(main);
        let prs = parse_prs(prs.as_bytes()).unwrap();
        self.app.update(cx, |app, cx| {
            let cache = app.notifications.prs_mut();
            cache.note_read(&key, None, session::now_ms());
            cache.finish(&key, Ok(prs), Instant::now());
            cache.start(&key);
            cx.notify();
        });
        self.draw(cx);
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

fn bounds(selector: &'static str, cx: &mut VisualTestContext) -> Bounds<Pixels> {
    cx.debug_bounds(selector)
        .unwrap_or_else(|| panic!("{selector} shows"))
}

fn titles(a: &ProjectActivity) -> Vec<&str> {
    a.tasks.iter().map(|t| t.title.as_str()).collect()
}

#[gpui_kit::test]
fn the_card_and_the_tool_agree_and_stay_in_their_project(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let a = Project::new(&t.home, &["login-12", "cache-13", "docs-14"]);
    let b = Project::new(&t.home, &["secret-99"]);
    t.list(&[&a, &b], cx);
    let other = t.turn(&b.tasks[0], cx);
    let login = t.turn(&a.tasks[0], cx);
    t.turn(&a.tasks[1], cx);
    let local = t.turn(&a.local, cx);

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
    assert_eq!(
        t.sections(cx),
        [
            vec!["Work on login-12".to_string()],
            vec!["Work on cache-13".into()],
            vec!["Work on docs-14".into()],
            vec![],
        ]
    );

    // The tool says the same, whichever chat is open.
    let answer = t.ask(local, cx);
    assert_eq!(answer, shown.summary());
    t.go(&b.local, cx);
    assert_eq!(t.ask(local, cx), answer);
    assert!(answer.contains("Permission to use bash") && !answer.contains("secret"));

    // The card followed to the other project, and shows only its own.
    let shown = t.shown(cx);
    assert_eq!(titles(&shown), ["Work on secret-99"]);
    assert_eq!(
        shown.tasks[0].what.as_deref(),
        Some("Permission to use write")
    );
}

#[gpui_kit::test]
fn streaming_never_builds_or_draws_the_card(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let a = Project::new(&t.home, &["login-12", "cache-13"]);
    t.list(&[&a], cx);
    let parked = t.turn(&a.tasks[0], cx);
    let task = t.turn(&a.tasks[1], cx);
    let open = t.turn(&a.local, cx);
    t.click("worktrees-header", cx);
    let (checks, builds, renders) = t.work(cx);
    assert!(builds > 0 && renders > 0);

    for i in 0..50 {
        for token in [open, parked, task] {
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
        for token in [task, parked, task, parked] {
            let (ask, rx) = permission("bash");
            answers.push(rx);
            app.dispatch(token, ask, cx);
        }
    });
    cx.run_until_parked();
    let after = t.work(cx);
    assert_eq!((after.1, after.2), (builds + 1, renders + 1));
    assert_eq!(t.sections(cx)[0].len(), 2);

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
fn elsewhere_it_does_nothing_and_comes_back_up_to_date(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let a = Project::new(&t.home, &["login-12"]);
    t.list(&[&a], cx);
    let token = t.turn(&a.tasks[0], cx);
    let before = t.work(cx);
    let (ask, _answer) = permission("bash");
    t.app.update(cx, |app, cx| {
        app.dispatch(token, AgentEvent::TextDelta("hi".into()), cx);
        app.dispatch(token, ask, cx);
    });
    t.draw(cx);
    // In a worktree's own chat: no card, nothing read.
    assert_eq!(t.work(cx).1, before.1);
    assert!(cx.debug_bounds("worktrees-header").is_none());
    assert!(cx.debug_bounds("context-strip").is_some());

    // In Project chat, whatever the side pane does.
    t.go(&a.local, cx);
    assert!(t.app.read_with(cx, |app, _| !app.side.open));
    assert_eq!(t.shown(cx).tasks[0].status, Some(Status::Question));
    bounds("worktrees-header", cx);

    // Settings covers it.
    t.app
        .update_in(cx, |app, window, cx| app.toggle_settings(window, cx));
    t.draw(cx);
    let hidden = t.work(cx);
    t.app.update(cx, |app, cx| {
        app.conversations.get_mut(&token).unwrap().pending.clear();
        app.dispatch(token, AgentEvent::TurnEnded, cx);
    });
    t.draw(cx);
    assert_eq!(t.work(cx), hidden);
    t.app
        .update_in(cx, |app, window, cx| app.toggle_settings(window, cx));
    t.draw(cx);
    assert_eq!(t.shown(cx).tasks[0].what.as_deref(), Some("Finished"));
}

#[gpui_kit::test]
fn results_stay_until_seen_or_dismissed_and_decisions_stay_anyway(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let a = Project::new(&t.home, &["done-1", "asks-2", "merged-3"]);
    t.list(&[&a], cx);
    let (done, asks) = (t.turn(&a.tasks[0], cx), t.turn(&a.tasks[1], cx));
    t.go(&a.local, cx);
    let none = Vec::<String>::new();
    assert_eq!(t.sections(cx)[1].len(), 2);

    t.app.update(cx, |app, cx| {
        app.dispatch(asks, AgentEvent::TextDelta("Merge this?".into()), cx)
    });
    t.end(asks, cx);
    t.end(done, cx);
    t.read_prs(
        &a.main,
        r#"[{"number":7,"state":"MERGED","headRefName":"merged-3"}]"#,
        cx,
    );
    let [waiting, working, mut results, older] = t.sections(cx);
    results.sort();
    assert_eq!(waiting, ["Work on asks-2"]);
    assert_eq!(results, ["Work on done-1", "Work on merged-3"]);
    assert_eq!((&working, &older), (&none, &none));
    // A finished turn, a question and a merge each say so.
    let status = |id: &str, a: &ProjectActivity| {
        let task = a.tasks.iter().find(|t| t.session_id == id).unwrap();
        (task.status, task.line().to_string())
    };
    let shown = t.shown(cx);
    assert_eq!(
        status(&a.tasks[0], &shown),
        (Some(Status::Done), "Finished".into())
    );
    assert_eq!(
        status(&a.tasks[2], &shown),
        (Some(Status::Merged), "PR #7 merged".into())
    );

    // Seen in their own chats: the result is folded, the question waits.
    t.go(&a.tasks[0], cx);
    t.go(&a.tasks[1], cx);
    t.go(&a.local, cx);
    let [waiting, _, results, older] = t.sections(cx);
    assert_eq!(waiting, ["Work on asks-2"]);
    assert_eq!(results, ["Work on merged-3"]);
    assert_eq!(older, ["Work on done-1"]);

    // Dismissed from the card, which has no such thing for a question.
    t.click("worktrees-header", cx);
    assert!(cx.debug_bounds("older-results").is_some());
    t.app.update(cx, |app, cx| app.dismiss_results(None, cx));
    t.draw(cx);
    let [waiting, _, results, older] = t.sections(cx);
    assert_eq!((waiting.len(), results.len(), older.len()), (1, 0, 2));

    // The same reads again bring nothing back; another turn does.
    t.app.update(cx, |app, cx| app.refresh_sessions(cx));
    t.draw(cx);
    assert_eq!(t.sections(cx)[2], none);
    // The tool still says it all.
    let local = t.app.read_with(cx, |app, _| app.conv().token);
    assert!(t.ask(local, cx).contains("Results (2)"));
    let mut saved = session::Session::load(&a.tasks[0]).unwrap();
    saved.updated_at = session::now_ms() + 1;
    saved.save().unwrap();
    t.app.update(cx, |app, cx| app.refresh_sessions(cx));
    t.draw(cx);
    assert_eq!(t.sections(cx)[2], ["Work on done-1"]);
}

#[gpui_kit::test]
fn with_nothing_new_only_the_base_shows_and_history_is_a_click_away(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let a = Project::new(&t.home, &["old-1"]);
    t.list(&[&a], cx);
    t.go(&a.tasks[0], cx);
    t.go(&a.local, cx);
    assert!(cx.debug_bounds("worktrees-header").is_none());
    assert!(cx.debug_bounds("background-header").is_none());
    bounds("context-strip", cx);
    t.app
        .update(cx, |app, cx| app.open_worktrees_card(true, cx));
    t.draw(cx);
    bounds("worktrees-list", cx);
    // Closed, it goes; so it does with another chat.
    t.click("worktrees-header", cx);
    assert!(cx.debug_bounds("worktrees-header").is_none());
    t.app
        .update(cx, |app, cx| app.open_worktrees_card(true, cx));
    t.go(&a.tasks[0], cx);
    t.go(&a.local, cx);
    assert!(cx.debug_bounds("worktrees-header").is_none());
}

#[gpui_kit::test]
fn one_card_opens_at_a_time_and_the_prompt_keeps_its_place_and_keys(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let branches: Vec<String> = (1..=12).map(|n| format!("task-{n}")).collect();
    let branches: Vec<&str> = branches.iter().map(String::as_str).collect();
    let a = Project::new(&t.home, &branches);
    t.list(&[&a], cx);
    cx.update(|_, cx| crate::bind_keys(cx));
    t.go(&a.local, cx);
    // On the home screen, in a chat, and in a narrow window with the drawer.
    for (home, width, height, side) in [
        (true, 1180., 780., false),
        (false, 1180., 780., false),
        (true, 720., 480., false),
        (false, 720., 480., true),
    ] {
        cx.simulate_resize(size(px(width), px(height)));
        t.app.update_in(cx, |app, window, cx| {
            app.side.open = side;
            app.sidebar_open = !side;
            app.conv_mut().items = match home {
                true => vec![],
                false => vec![Item::Notice("hello".into())],
            };
            app.activity.tasks = vec![TaskInfo {
                id: "sh".into(),
                title: "Build".into(),
                kind: TaskKind::Shell,
                running: true,
                ..Default::default()
            }];
            app.input.update(cx, |input, cx| input.focus(window, cx));
            cx.notify();
        });
        t.draw(cx);
        let base = bounds("composer-base", cx);
        let focused = |cx: &mut VisualTestContext| {
            t.app.update_in(cx, |app, window, cx| {
                app.input.read(cx).focus_handle(cx).is_focused(window)
            })
        };
        let order = |cx: &mut VisualTestContext| {
            let (w, b) = (
                bounds("worktrees-header", cx),
                bounds("background-header", cx),
            );
            // Whole headers, one under the other, none under the base.
            assert!(w.bottom() <= b.top() && b.bottom() <= base.top() + px(1.));
            assert_eq!((w.size.height, b.size.height), (px(36.), px(36.)));
            assert!(w.top() >= px(0.), "{w:?}");
            assert_eq!(bounds("composer-base", cx), base);
            assert!(w.left() >= base.left() && w.right() <= base.right());
        };
        order(cx);
        assert!(focused(cx), "{home} {width}");

        t.click("worktrees-header", cx);
        assert!(focused(cx), "the keys stay in the prompt: {home} {width}");
        let list = bounds("worktrees-list", cx);
        assert!(list.size.height <= crate::composer_stack::max_body(px(height)));
        assert!(list.size.height >= px(40.), "{list:?}");
        order(cx);

        t.click("background-header", cx);
        assert!(focused(cx));
        assert!(cx.debug_bounds("worktrees-list").is_none());
        bounds("activity-list", cx);
        order(cx);

        t.click("worktrees-header", cx);
        assert!(cx.debug_bounds("activity-list").is_none());
        bounds("worktrees-list", cx);
        // Esc in the prompt closes the open card.
        cx.simulate_keystrokes("escape");
        t.draw(cx);
        assert!(cx.debug_bounds("worktrees-list").is_none());
        assert!(focused(cx));
        order(cx);
    }
}

#[gpui_kit::test]
fn in_a_low_window_the_cards_make_way_for_what_the_chat_asks(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let a = Project::new(&t.home, &["task-1"]);
    t.list(&[&a], cx);
    t.go(&a.local, cx);
    let token = t.turn(&a.local, cx);
    cx.simulate_resize(size(px(720.), px(480.)));
    t.draw(cx);
    assert!(cx.debug_bounds("worktrees-header").is_some());

    let (request, _reply) = permission("bash");
    t.app.update(cx, |app, cx| app.dispatch(token, request, cx));
    t.draw(cx);
    assert!(cx.debug_bounds("worktrees-header").is_none());
    let base = bounds("composer-base", cx);
    assert!(
        base.bottom() <= px(480.),
        "the prompt stays whole: {base:?}"
    );

    // With room for both, both show.
    cx.simulate_resize(size(px(1180.), px(780.)));
    t.draw(cx);
    let header = bounds("worktrees-header", cx);
    assert!(header.bottom() <= bounds("composer-base", cx).top() + px(1.));
    assert!(bounds("composer-base", cx).bottom() <= px(780.));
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
    t.click("worktrees-header", cx);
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
    assert!(shown.tasks.is_empty());
    assert!(cx.debug_bounds("worktrees-header").is_none());
    assert!(shown.summary().contains("No tasks"));

    // Each test put its own reads under way; the card and the tool, none.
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
    // Read, it yields its mark in the sidebar and goes on waiting here.
    t.app.update(cx, |_, cx| cx.notify());
    t.draw(cx);
    assert_eq!(t.shown(cx).tasks[0].status, Some(Status::Question));
    t.app.read_with(cx, |app, _| {
        let card = &app.worktrees_card.model;
        assert_eq!(card.waiting.len(), 1);
        assert_eq!(card.waiting[0].session_id, *id);
        assert!(card.results.is_empty() && card.older.is_empty());
    });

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
