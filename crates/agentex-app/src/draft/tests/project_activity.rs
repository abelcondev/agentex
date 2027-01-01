//! The Worktrees card and the project_status tool, in the real window, on
//! repositories made for the test. Their pull requests are put in the cache
//! by hand: no `gh` runs.
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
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
use crate::worktrees_card::State;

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

    /// What the card says of task `id`, and whether it is new.
    fn row(&self, id: &str, cx: &mut VisualTestContext) -> Option<(State, bool)> {
        self.app.read_with(cx, |app, _| {
            let mut rows = app.worktrees_card.model.rows.iter();
            rows.find(|r| r.id == id).map(|r| (r.state, r.new))
        })
    }

    /// The counts in the card's header.
    fn counts(&self, cx: &mut VisualTestContext) -> Vec<String> {
        self.app.read_with(cx, |app, _| {
            let counts = app.worktrees_card.model.counts();
            counts.into_iter().map(|(_, text)| text).collect()
        })
    }

    fn unread(&self, id: &str, cx: &mut VisualTestContext) -> bool {
        self.app
            .read_with(cx, |app, _| app.notifications.unread(id).is_some())
    }

    fn click(&self, selector: &'static str, cx: &mut VisualTestContext) {
        let at = bounds(selector, cx).center();
        cx.simulate_click(at, Modifiers::none());
        self.draw(cx);
    }

    /// Puts a good read of `main`'s pull requests in the cache.
    pub(super) fn read_prs(&self, main: &Path, prs: &str, cx: &mut VisualTestContext) {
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
    let [login_id, cache_id, docs_id] = &a.tasks[..] else {
        panic!("three tasks")
    };
    assert_eq!(t.row(login_id, cx), Some((State::Permission, true)));
    assert_eq!(t.row(cache_id, cx), Some((State::Working, false)));
    assert_eq!(t.row(docs_id, cx), None, "idle, with no pull request");
    assert_eq!(t.counts(cx), ["1 new", "1 working"]);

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
fn streaming_redraws_only_on_activity_changes(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let a = Project::new(&t.home, &["login-12", "cache-13"]);
    t.list(&[&a], cx);
    let parked = t.turn(&a.tasks[0], cx);
    let task = t.turn(&a.tasks[1], cx);
    let open = t.turn(&a.local, cx);
    t.click("worktrees-header", cx);
    // The first text changes the activity. Further text and usage only
    // change what the tooltip will read on hover.
    t.app.update(cx, |app, cx| {
        for token in [parked, task] {
            app.dispatch(token, AgentEvent::TextDelta("running tests".into()), cx);
        }
    });
    t.draw(cx);
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.runs.get(&a.tasks[0]).activity, Some("Responding"));
    });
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

    t.app.update(cx, |app, cx| {
        let usage = Usage {
            input_tokens: 55,
            output_tokens: 50,
            cache_read_tokens: 12,
        };
        for _ in 0..2 {
            app.dispatch(task, AgentEvent::Usage(usage), cx);
        }
        assert!(
            app.task_usage(&a.tasks[1])
                .ends_with("55 input · 50 output · 12 cache reads")
        );
        assert!(app.task_usage(&a.tasks[0]).contains("49 output"));
    });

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
    assert_eq!(t.counts(cx), ["2 new"]);

    // Built again, but the same to the eye: not drawn.
    t.app.update(cx, |app, cx| app.refresh_sessions(cx));
    t.draw(cx);
    let after = t.work(cx);
    assert!(after.1 > builds + 1);
    assert_eq!(after.2, renders + 1);

    // Nor does it follow the clock with nothing at work.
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
fn seeing_a_task_clears_it_in_the_card_and_the_sidebar(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let a = Project::new(&t.home, &["done-1", "asks-2", "fails-3", "card-4"]);
    t.list(&[&a], cx);
    let tokens: Vec<u64> = a.tasks.iter().map(|id| t.turn(id, cx)).collect();
    t.go(&a.local, cx);
    assert_eq!(t.counts(cx), ["4 working"]);

    let ask = |t: &Fixture, token: u64, cx: &mut VisualTestContext| {
        t.app.update(cx, |app, cx| {
            app.dispatch(token, AgentEvent::TextDelta("Go on?".into()), cx)
        });
        t.end(token, cx);
    };
    ask(&t, tokens[1], cx);
    t.app.update(cx, |app, cx| {
        app.dispatch(tokens[2], AgentEvent::Error("no".into()), cx)
    });
    t.end(tokens[2], cx);
    let (request, _reply) = permission("bash");
    t.app
        .update(cx, |app, cx| app.dispatch(tokens[3], request, cx));
    t.end(tokens[0], cx);
    let news = [
        (State::Finished, true),
        (State::Question, true),
        (State::Failed, true),
        (State::Permission, true),
    ];
    for (id, says) in a.tasks.iter().zip(news) {
        assert_eq!(t.row(id, cx), Some(says));
        assert!(t.unread(id, cx));
    }
    assert_eq!(t.counts(cx), ["4 new"]);

    // Opened from its row, each is seen in both places.
    t.click("worktrees-header", cx);
    for id in &a.tasks {
        t.app
            .update_in(cx, |app, window, cx| app.open_from_side(id, window, cx));
        t.draw(cx);
        t.go(&a.local, cx);
        assert!(!t.unread(id, cx));
        assert!(t.row(id, cx).is_none_or(|(_, new)| !new));
    }
    let seen = [
        None,
        Some((State::Waiting, false)),
        None,
        Some((State::Waiting, false)),
    ];
    let holds = |t: &Fixture, cx: &mut VisualTestContext| {
        for (id, says) in a.tasks.iter().zip(seen) {
            assert_eq!(t.row(id, cx), says);
        }
        assert!(t.counts(cx).is_empty());
    };
    holds(&t, cx);
    // Reading the same again brings nothing back.
    for _ in 0..2 {
        t.app.update(cx, |app, cx| app.refresh_sessions(cx));
        t.read_prs(&a.main, "[]", cx);
        holds(&t, cx);
    }
    // The tool still says it all.
    let local = t.app.read_with(cx, |app, _| app.conv().token);
    let answer = t.ask(local, cx);
    assert!(answer.contains("Needs the user (3)") && answer.contains("Results (1)"));

    // Another question does, and so does another result.
    let (done, asks) = (t.turn(&a.tasks[0], cx), t.turn(&a.tasks[1], cx));
    t.go(&a.local, cx);
    ask(&t, asks, cx);
    t.end(done, cx);
    assert_eq!(t.row(&a.tasks[1], cx), Some((State::Question, true)));
    assert_eq!(t.row(&a.tasks[0], cx), Some((State::Finished, true)));
    assert_eq!(t.counts(cx), ["2 new"]);

    // In a window the user isn't in, nothing is seen.
    t.app
        .update(cx, |app, _| app.notifications.set_window_active(false));
    t.go(&a.tasks[0], cx);
    t.go(&a.local, cx);
    assert_eq!(t.row(&a.tasks[0], cx), Some((State::Finished, true)));
    assert!(t.unread(&a.tasks[0], cx));
}

#[gpui_kit::test]
fn an_open_pr_stays_until_merged_or_closed(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let a = Project::new(&t.home, &["asks-1", "ready-2", "red-3", "gone-4"]);
    t.list(&[&a], cx);
    let token = t.turn(&a.tasks[0], cx);
    t.go(&a.local, cx);
    t.app.update(cx, |app, cx| {
        app.dispatch(token, AgentEvent::TextDelta("Merge this?".into()), cx)
    });
    t.end(token, cx);
    let prs = |states: [&str; 4]| {
        let one = |(i, state): (usize, &str)| {
            let branch = ["asks-1", "ready-2", "red-3", "gone-4"][i];
            let (state, checks) = match state {
                "FAILURE" | "SUCCESS" => ("OPEN", state),
                state => (state, "SUCCESS"),
            };
            format!(
                r#"{{"number":{},"state":"{state}","headRefName":"{branch}",
                 "url":"https://github.com/o/r/pull/{0}",
                 "statusCheckRollup":[{{"status":"COMPLETED","conclusion":"{checks}"}}]}}"#,
                470 + i
            )
        };
        let all: Vec<String> = states.into_iter().enumerate().map(one).collect();
        format!("[{}]", all.join(","))
    };
    let open = prs(["SUCCESS", "SUCCESS", "FAILURE", "MERGED"]);
    t.read_prs(&a.main, &open, cx);
    // Its question is unseen; then the pull request speaks for it.
    assert_eq!(t.row(&a.tasks[0], cx), Some((State::Question, true)));
    t.go(&a.tasks[0], cx);
    t.go(&a.local, cx);
    let ready = Some((State::Ready, false));
    let check = |t: &Fixture, cx: &mut VisualTestContext| {
        assert_eq!(t.row(&a.tasks[0], cx), ready);
        assert_eq!(t.row(&a.tasks[1], cx), ready);
        assert_eq!(t.row(&a.tasks[2], cx), Some((State::ChecksFail, false)));
        assert_eq!(t.row(&a.tasks[3], cx), None);
        assert_eq!(t.counts(cx), ["2 ready to merge"]);
    };
    check(&t, cx);

    // After a restart nothing is remembered as unread, and nothing is found
    // to be new.
    t.app.update(cx, |app, cx| {
        app.notifications = Default::default();
        cx.notify();
    });
    let key = crate::worktree::path_key(&a.main);
    t.app
        .update(cx, |app, _| app.notifications.prs_mut().start(&key));
    t.read_prs(&a.main, &open, cx);
    t.app.update(cx, |app, cx| {
        for id in &a.tasks {
            app.note_status(id, false, true);
        }
        cx.notify();
    });
    t.draw(cx);
    check(&t, cx);

    // A click on the number opens the pull request, not the chat.
    t.click("worktrees-header", cx);
    let keys = |cx: &mut VisualTestContext| {
        t.app.update_in(cx, |app, window, cx| {
            app.input.read(cx).focus_handle(cx).is_focused(window)
        })
    };
    t.app.update_in(cx, |app, window, cx| {
        app.input.update(cx, |input, cx| input.focus(window, cx))
    });
    let selector = format!("worktree-pr-{}", a.tasks[1]);
    t.click(selector.leak(), cx);
    assert!(keys(cx), "the keys stay in the prompt");
    assert_eq!(
        cx.opened_url().as_deref(),
        Some("https://github.com/o/r/pull/471")
    );
    assert_eq!(
        t.app.read_with(cx, |app, _| app.conv().session_id.clone()),
        a.local
    );

    // A project without a GitHub remote isn't a failure: no line shows.
    assert!(cx.debug_bounds("worktrees-github").is_none());
    for not_github in [
        crate::issues::gh_error("no git remotes found\n"),
        crate::issues::gh_error("not a git repository"),
    ] {
        t.app.update(cx, |app, cx| {
            app.notifications
                .prs_mut()
                .note_read(&key, Some(&not_github), session::now_ms());
            cx.notify();
        });
        t.draw(cx);
        assert!(
            cx.debug_bounds("worktrees-github").is_none(),
            "no message for {not_github:?}"
        );
        t.app.read_with(cx, |app, _| {
            assert!(app.worktrees_card.model.github_failed.is_none());
        });
    }

    // Real GitHub failures (offline, signed out, missing gh): one line says so,
    // and the rest stands.
    for failure in [
        "offline".to_string(),
        crate::issues::gh_error("To get started with GitHub CLI, please run: gh auth login"),
        crate::issues::NO_GH.to_string(),
    ] {
        t.app.update(cx, |app, cx| {
            app.notifications
                .prs_mut()
                .note_read(&key, Some(&failure), session::now_ms());
            cx.notify();
        });
        t.draw(cx);
        bounds("worktrees-github", cx);
        t.app.read_with(cx, |app, _| {
            assert!(app.worktrees_card.model.github_failed.is_some());
        });
    }
    check(&t, cx);

    // Merged and closed, they leave, and the open card with them.
    t.read_prs(&a.main, &prs(["MERGED", "CLOSED", "MERGED", "MERGED"]), cx);
    assert!(cx.debug_bounds("worktrees-header").is_none());
    assert!(t.app.read_with(cx, |app, _| !app.card_open()));
    // What comes later finds it closed.
    t.read_prs(&a.main, &open, cx);
    bounds("worktrees-header", cx);
    assert!(cx.debug_bounds("worktrees-list").is_none());
}

#[gpui_kit::test]
fn rows_have_their_issues_title_once_read(cx: &mut TestAppContext) {
    use crate::worktree::{IssueKey, TaskSource, path_key};
    let (t, cx) = Fixture::open(cx);
    let a = Project::new(&t.home, &["one", "two", "export-csv-3", "other-4", "five"]);
    let key = |number| {
        TaskSource::Issue(IssueKey {
            project: path_key(&a.main),
            number,
        })
    };
    let cwd = |i: usize| session::Session::load(&a.tasks[i]).unwrap().cwd;
    key(1).record(&cwd(0)).unwrap();
    key(2).record(&cwd(1)).unwrap();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let log = asked.clone();
    t.app.update(cx, |app, _| {
        app.side.issues.mock_gh = Some(Arc::new(move |_, args| {
            log.lock().unwrap().push(args[2].clone());
            match args[2].as_str() {
                "1" => Ok(br#"{"title":"Add  export"}"#.to_vec()),
                "3" => Ok(br#"{"title":"Export CSV"}"#.to_vec()),
                // The branch only looks like issue 4's.
                "4" => Ok(br#"{"title":"Something else"}"#.to_vec()),
                _ => Err("no such issue".into()),
            }
        }));
    });
    t.list(&[&a], cx);
    for id in &a.tasks {
        t.turn(id, cx);
    }
    t.go(&a.local, cx);
    t.draw(cx);
    let titles = |t: &Fixture, cx: &mut VisualTestContext| {
        t.app.read_with(cx, |app, _| {
            let rows = &app.worktrees_card.model.rows;
            let title = |id: &String| rows.iter().find(|r| r.id == *id).unwrap().title.clone();
            a.tasks.iter().map(title).collect::<Vec<_>>()
        })
    };
    let expected = [
        "Add export",
        "Work on two",
        "Export CSV",
        "Work on other-4",
        "Work on five",
    ];
    assert_eq!(titles(&t, cx), expected);
    // Each once, the one that failed too.
    t.app.update(cx, |app, cx| app.refresh_sessions(cx));
    t.draw(cx);
    t.click("worktrees-header", cx);
    let mut asked = asked.lock().unwrap().clone();
    asked.sort();
    assert_eq!(asked, ["1", "2", "3", "4"]);
    // The tool goes on naming tasks by their chats.
    let local = t.app.read_with(cx, |app, _| app.conv().token);
    assert!(t.ask(local, cx).contains("Work on one"));
}

#[gpui_kit::test]
fn long_titles_leave_the_state_and_the_pr_in_their_columns(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let a = Project::new(&t.home, &["long", "short"]);
    let mut saved = session::Session::load(&a.tasks[0]).unwrap();
    saved.title = "A title that goes on and on ".repeat(12);
    saved.usage.output_tokens = 123;
    saved.save().unwrap();
    t.list(&[&a], cx);
    t.turn(&a.tasks[0], cx);
    t.go(&a.local, cx);
    t.read_prs(
        &a.main,
        r#"[{"number":1470,"state":"OPEN","headRefName":"long"},
            {"number":9,"state":"OPEN","headRefName":"short"}]"#,
        cx,
    );
    t.click("worktrees-header", cx);
    t.app.read_with(cx, |app, _| {
        assert!(app.task_usage(&a.tasks[0]).contains("123 output"));
        assert!(app.task_usage(&a.tasks[1]).contains("unavailable"));
    });
    for (width, sidebar) in [(1180., true), (720., false), (720., true)] {
        cx.simulate_resize(size(px(width), px(780.)));
        t.app.update(cx, |app, cx| {
            app.sidebar_open = sidebar;
            cx.notify();
        });
        t.draw(cx);
        let mut at =
            |what: &str, i: usize| bounds(format!("worktree-{what}-{}", a.tasks[i]).leak(), cx);
        let (row, state, pr) = (at("task", 0), at("state", 0), at("pr", 0));
        assert_eq!(row.size.height, px(36.));
        assert!(row.left() < state.left(), "{width}");
        assert!(state.right() < pr.left() && pr.right() < row.right());
        assert_eq!(state.right(), at("state", 1).right());
        assert_eq!(pr.right(), at("pr", 1).right());
    }
}

/// Only a working task in an open card asks for frames, and the transcript
/// isn't drawn for them.
#[gpui_kit::test]
fn the_working_mark_turns_only_while_it_shows(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let a = Project::new(&t.home, &["works-1", "works-2"]);
    t.list(&[&a], cx);
    let tokens = [t.turn(&a.tasks[0], cx), t.turn(&a.tasks[1], cx)];
    t.go(&a.local, cx);
    // The sidebar has working marks of its own.
    t.app.update(cx, |app, cx| {
        app.sidebar_open = false;
        app.conv_mut().items = vec![Item::Notice("hello".into())];
        cx.notify();
    });
    t.draw(cx);
    // Times the card and the transcript were drawn.
    let drawn = |cx: &mut VisualTestContext| {
        t.app.read_with(cx, |app, cx| {
            let transcript = app.transcript_view.read(cx).renders;
            (app.worktrees_card.renders(cx), transcript)
        })
    };
    let turn = |n: usize, cx: &mut VisualTestContext| -> usize {
        let next = |_| {
            let asked = cx.update(|window, cx| window.simulate_next_frame(cx));
            cx.run_until_parked();
            asked
        };
        (0..n).map(next).sum()
    };
    // Whether ten frames were asked for, and what they drew.
    let frames = |cx: &mut VisualTestContext| {
        // What was asked for before the last change.
        turn(2, cx);
        let before = drawn(cx);
        let asked = turn(10, cx);
        let after = drawn(cx);
        (asked > 0, after.0 - before.0, after.1 - before.1)
    };
    assert_eq!(frames(cx), (false, 0, 0), "closed");
    t.click("worktrees-header", cx);
    assert_eq!(frames(cx), (true, 10, 0), "it turns");

    cx.simulate_visibility_change(gpui_kit::WindowVisibility::Hidden);
    assert!(t.app.read_with(cx, |app, _| app.clock.deadline().is_none()));
    cx.simulate_visibility_change(gpui_kit::WindowVisibility::Visible);
    cx.run_until_parked();
    assert!(t.app.read_with(cx, |app, _| app.clock.deadline().is_some()));
    // The time worked is written again without frames too.
    let before = drawn(cx);
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    let after = drawn(cx);
    assert!(after.0 > before.0 && after.1 == before.1);

    // What changes in the conversation is still drawn.
    t.app.update(cx, |app, cx| {
        let token = app.conv().token;
        app.dispatch(token, AgentEvent::TextDelta("hi".into()), cx);
    });
    cx.run_until_parked();
    assert!(drawn(cx).1 > after.1);

    // Open with nothing at work.
    for token in tokens {
        t.end(token, cx);
    }
    bounds("worktrees-list", cx);
    assert_eq!(frames(cx), (false, 0, 0), "nothing works");
    assert!(t.app.read_with(cx, |app, _| app.clock.deadline().is_none()));
}

#[gpui_kit::test]
fn with_nothing_to_list_only_the_base_shows(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let a = Project::new(&t.home, &["old-1"]);
    t.list(&[&a], cx);
    t.go(&a.local, cx);
    assert!(cx.debug_bounds("worktrees-header").is_none());
    assert!(cx.debug_bounds("background-header").is_none());
    bounds("context-strip", cx);
    t.app.update(cx, |app, cx| app.open_worktrees_card(cx));
    t.draw(cx);
    assert!(cx.debug_bounds("worktrees-header").is_none());
    assert!(t.app.read_with(cx, |app, _| !app.card_open()));
}

#[gpui_kit::test]
fn one_card_opens_at_a_time_and_the_prompt_keeps_its_place_and_keys(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let branches: Vec<String> = (1..=12).map(|n| format!("task-{n}")).collect();
    let branches: Vec<&str> = branches.iter().map(String::as_str).collect();
    let a = Project::new(&t.home, &branches);
    t.list(&[&a], cx);
    cx.update(|_, cx| crate::bind_keys(cx));
    // Its tasks have pull requests open: the card lists them.
    let prs: Vec<String> = branches
        .iter()
        .map(|b| format!(r#"{{"number":1,"state":"OPEN","headRefName":"{b}"}}"#))
        .collect();
    t.read_prs(&a.main, &format!("[{}]", prs.join(",")), cx);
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
    t.turn(&a.tasks[0], cx);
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
    // Read, it yields its mark in the sidebar, and still waits for the tool.
    t.app.update(cx, |_, cx| cx.notify());
    t.draw(cx);
    assert_eq!(t.shown(cx).tasks[0].status, Some(Status::Question));
    t.app.read_with(cx, |app, _| {
        assert!(!app.worktrees_card.model.shows(), "merged, it left");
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
