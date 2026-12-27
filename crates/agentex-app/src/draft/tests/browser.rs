//! The Browser tab in the real window. A fake `ego-browser` stands for ego
//! lite: see `fake_ego.py`.
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use agentex_core::browser::watch::{Cli, Status};
use agentex_core::{AgentEvent, session};
use gpui_kit::{Modifiers, TestAppContext, VisualTestContext, px, size};
use serde_json::{Value, json};

use super::Fixture;
use crate::AgentexApp;
use crate::worktree::fixtures;

const FAKE: &str = include_str!("../../../../agentex-core/tests/fixtures/fake_ego.py");
/// A small JPEG, in base64.
const JPEG: &str = include_str!("fixtures/page.jpg.b64");

struct Ego {
    dir: PathBuf,
}

impl Drop for Ego {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn live(shown: &str, pages: &[&str]) -> Value {
    let page = |id: &&str| json!({ "id": id, "title": format!("Page {id}"), "url": "http://l/" });
    let pages: Vec<Value> = pages.iter().map(page).collect();
    json!({ "head": { "state": "live", "shown": shown, "pages": pages } })
}

fn frames(page: &str, times: usize) -> Value {
    json!({ "head": { "frame": page }, "body": JPEG.trim(), "times": times })
}

impl Ego {
    /// The user's browser, ready in `t`'s app.
    fn install(t: &Fixture, cx: &mut VisualTestContext) -> Self {
        let dir = PathBuf::from(format!("/tmp/agentex-ego-{}", session::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cli = dir.join("ego-browser");
        std::fs::write(&cli, FAKE).unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        cx.simulate_resize(size(px(1200.), px(800.)));
        t.app.update(cx, |app, cx| {
            app.side.browser.fake = Some(Cli::at(cli, None));
            app.find_browser(cx);
        });
        t.until_app("ready", |app| app.side.browser.cli.is_some(), cx);
        Self { dir }
    }

    fn play(&self, steps: &[Value]) {
        let path = self.dir.join("scene");
        let mut scene = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        for step in steps {
            writeln!(scene, "{step}").unwrap();
        }
    }

    /// The lines of its log that start with `word`, without it.
    fn log(&self, word: &str) -> Vec<String> {
        let calls = std::fs::read_to_string(self.dir.join("calls")).unwrap_or_default();
        let lines = calls.lines().filter_map(|l| l.strip_prefix(word));
        lines.map(|l| l.trim().to_string()).collect()
    }

    /// Streams running now.
    fn running(&self) -> usize {
        // SAFETY: signal 0 only asks.
        let runs = |pid: &String| unsafe { libc::kill(pid.parse().unwrap(), 0) == 0 };
        self.log("start").iter().filter(|pid| runs(pid)).count()
    }
}

impl Fixture {
    fn until_app(
        &self,
        what: &str,
        done: impl Fn(&AgentexApp) -> bool,
        cx: &mut VisualTestContext,
    ) {
        let start = Instant::now();
        while !self.app.read_with(cx, |app, _| done(app)) {
            assert!(start.elapsed() < Duration::from_secs(20), "never: {what}");
            std::thread::sleep(Duration::from_millis(5));
            cx.run_until_parked();
        }
    }

    /// The view's status, whether it has a picture, and whether it streams.
    fn seen(&self, cx: &mut VisualTestContext) -> (Status, bool, bool) {
        self.app.read_with(cx, |app, cx| {
            let (status, image, streams) = app.side.browser.view.read(cx).seen();
            (status.clone(), image, streams)
        })
    }

    fn until_seen(
        &self,
        what: &str,
        done: impl Fn(&(Status, bool, bool)) -> bool,
        cx: &mut VisualTestContext,
    ) {
        let start = Instant::now();
        while !done(&self.seen(cx)) {
            assert!(start.elapsed() < Duration::from_secs(20), "never: {what}");
            std::thread::sleep(Duration::from_millis(5));
            cx.run_until_parked();
        }
    }

    fn press(&self, selector: &'static str, cx: &mut VisualTestContext) {
        self.draw(cx);
        if selector.starts_with("browser-") {
            // The drawer slides in.
            cx.executor().advance_clock(Duration::from_secs(1));
            self.draw(cx);
        }
        let at = cx.debug_bounds(selector).expect(selector).center();
        cx.simulate_click(at, Modifiers::none());
        cx.run_until_parked();
    }

    fn page_open(&self, cx: &mut VisualTestContext) -> bool {
        self.app.read_with(cx, |app, _| app.side.browser.page_open)
    }
}

fn wait(what: &str, done: impl Fn() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(20), "never: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[gpui_kit::test]
fn the_tab_is_there_only_while_the_browser_is_ready(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    t.draw(cx);
    assert!(cx.debug_bounds("side-tab-Files").is_some());
    assert!(cx.debug_bounds("side-tab-Browser").is_none());
    let ego = Ego::install(&t, cx);
    t.draw(cx);
    assert!(cx.debug_bounds("side-tab-Browser").is_some());
    // Finding it opens nothing.
    t.app.read_with(cx, |app, _| assert!(!app.side.open));
    assert_eq!(ego.log("start").len(), 0);
}

#[gpui_kit::test]
fn it_streams_only_while_it_shows(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let ego = Ego::install(&t, cx);
    ego.play(&[live("a", &["a"]), frames("a", 1)]);
    let streams = |what: &str, t: &Fixture, cx: &mut VisualTestContext| {
        t.until_seen(what, |s| s.1 && s.2, cx);
        wait(what, || ego.running() == 1);
    };
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    t.press("side-tab-Browser", cx);
    streams("a picture", &t, cx);
    t.draw(cx);
    assert!(cx.debug_bounds("browser-live").is_some());

    let stopped = |what: &str, t: &Fixture, cx: &mut VisualTestContext| {
        assert!(!t.seen(cx).2, "{what}");
        wait(what, || ego.running() == 0);
    };
    // Another tab, then back.
    t.press("side-tab-Files", cx);
    stopped("another tab", &t, cx);
    t.press("side-tab-Browser", cx);
    streams("again", &t, cx);
    // Closed.
    t.press("side-tab-Browser", cx);
    stopped("closed", &t, cx);
    t.press("side-tab-Browser", cx);
    streams("open again", &t, cx);
    // Settings cover it.
    t.app
        .update_in(cx, |app, window, cx| app.toggle_settings(window, cx));
    cx.run_until_parked();
    stopped("settings", &t, cx);
    t.app
        .update_in(cx, |app, window, cx| app.toggle_settings(window, cx));
    streams("after settings", &t, cx);
    // Another app in front: what was last seen stays.
    cx.deactivate_window();
    cx.run_until_parked();
    stopped("inactive", &t, cx);
    assert!(t.seen(cx).1);
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    streams("active again", &t, cx);
}

#[gpui_kit::test]
fn switching_chats_switches_the_view(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let (one, two) = (t.saved_chat(cx), t.saved_chat(cx));
    t.go(&one, cx);
    let ego = Ego::install(&t, cx);
    ego.play(&[live("a", &["a"]), frames("a", 1)]);
    t.press("side-tab-Browser", cx);
    t.until_seen("a picture", |s| s.1, cx);

    std::fs::remove_file(ego.dir.join("scene")).unwrap();
    t.go(&two, cx);
    // Nothing of the other chat's.
    let (status, image, _) = t.seen(cx);
    assert_eq!((status, image), (Status::Starting, false));
    assert!(!t.page_open(cx));
    wait("its space", || ego.log("space").len() == 2);
    let spaces = ego.log("space");
    assert!(spaces[0].ends_with(&format!("/{one}")), "{spaces:?}");
    assert!(spaces[1].ends_with(&format!("/{two}")), "{spaces:?}");
    wait("one stream", || ego.running() == 1);
}

#[gpui_kit::test]
fn it_follows_the_agent_until_a_page_is_picked(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let ego = Ego::install(&t, cx);
    ego.play(&[live("a", &["a"]), frames("a", 1)]);
    t.press("side-tab-Browser", cx);
    let shows = |page: &'static str| move |s: &(Status, bool, bool)| matches!(&s.0, Status::Live { shown, .. } if shown == page);
    t.until_seen("a", |s| shows("a")(s) && s.1, cx);
    t.draw(cx);
    assert!(cx.debug_bounds("browser-page-0").is_none());

    // The agent went on to another one.
    ego.play(&[live("b", &["a", "b"])]);
    t.until_seen("b", shows("b"), cx);
    assert!(!t.seen(cx).1, "the picture was of the other page");

    let picks = || {
        let views = ego.log("view").into_iter();
        let pick = |v: String| serde_json::from_str::<Value>(&v).unwrap()["pick"].clone();
        views.map(pick).collect::<Vec<_>>()
    };
    t.press("browser-page-1", cx);
    wait("the pick", || picks().last() == Some(&json!("a")));
    t.press("browser-page-0", cx);
    wait("following", || picks().last() == Some(&Value::Null));
    // A picked page that closes: the agent is followed again.
    t.press("browser-page-1", cx);
    wait("the pick again", || picks().last() == Some(&json!("a")));
    ego.play(&[live("b", &["b"])]);
    t.until_seen(
        "one page",
        |s| matches!(&s.0, Status::Live { pages, .. } if pages.len() == 1),
        cx,
    );
    wait("following again", || picks().last() == Some(&Value::Null));
}

#[gpui_kit::test]
fn each_state_has_its_words_and_a_dead_stream_a_retry(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let ego = Ego::install(&t, cx);
    let state = |s: &str| json!({ "head": { "state": s } });
    t.press("side-tab-Browser", cx);
    for (step, status, open) in [
        (state("none"), Status::NoPage, false),
        (state("user"), Status::UserControl, true),
        (state("none"), Status::Closed, false),
    ] {
        ego.play(&[step]);
        t.until_seen("the state", |s| s.0 == status, cx);
        t.draw(cx);
        assert!(cx.debug_bounds("browser-note").is_some(), "{status:?}");
        assert!(cx.debug_bounds("browser-retry").is_none(), "{status:?}");
        assert_eq!(t.page_open(cx), open, "{status:?}");
    }
    ego.play(&[json!({ "die": true })]);
    t.until_seen("it died", |s| matches!(s.0, Status::Failed(_)), cx);
    std::fs::write(ego.dir.join("scene"), "").unwrap();
    ego.play(&[live("a", &["a"]), frames("a", 1)]);
    t.press("browser-retry", cx);
    t.until_seen("a picture", |s| s.1, cx);
    assert!(ego.log("start").len() > 1);
    assert!(t.page_open(cx));

    // The rail is told of what a new watch sees first, though the view saw
    // the same last time.
    t.press("side-tab-Files", cx);
    std::fs::write(ego.dir.join("scene"), "").unwrap();
    ego.play(&[state("none")]);
    t.press("side-tab-Browser", cx);
    t.until_seen("no page", |s| s.0 == Status::NoPage, cx);
    t.press("side-tab-Files", cx);
    t.app.update(cx, |app, cx| app.set_page_open(true, cx));
    t.press("side-tab-Browser", cx);
    t.until_app("unmarked", |app| !app.side.browser.page_open, cx);
}

#[gpui_kit::test]
fn a_chat_whose_branch_changes_is_watched_in_its_new_space(cx: &mut TestAppContext) {
    super::test_home();
    let (main, tree, _) = fixtures::nested_worktrees("browser");
    // Marked as a task's, as agentex does: its space is named after it.
    fixtures::git(&tree, &["config", "branch.qa-a.agentex-task", "true"]);
    let (t, cx) = Fixture::open_in(cx, tree.clone(), None);
    let ego = Ego::install(&t, cx);
    t.press("side-tab-Browser", cx);
    wait("its space", || ego.log("space").len() == 1);
    let turn = |cx: &mut VisualTestContext| {
        t.app.update(cx, |app, cx| {
            let token = app.conv().token;
            app.dispatch(token, AgentEvent::TurnStarted, cx);
            app.dispatch(token, AgentEvent::TurnEnded, cx);
        });
        cx.run_until_parked();
    };
    turn(cx);
    fixtures::git(&tree, &["branch", "-m", "renamed"]);
    turn(cx);
    t.until_app("the new space", |_| ego.log("space").len() == 2, cx);
    let spaces = ego.log("space");
    assert!(spaces[0].ends_with("/qa-a"), "{spaces:?}");
    assert!(spaces[1].ends_with("/renamed"), "{spaces:?}");
    fixtures::cleanup(&main);
}

#[gpui_kit::test]
fn the_rail_marks_an_open_page_without_the_tab(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let ego = Ego::install(&t, cx);
    t.until_app("a look", |_| ego.log("look").len() == 1, cx);
    assert!(!t.page_open(cx));

    std::fs::write(ego.dir.join("open"), "").unwrap();
    let run = |id: &str, command: &str, cx: &mut VisualTestContext| {
        t.app.update(cx, |app, cx| {
            let token = app.conv().token;
            let call = AgentEvent::ToolCall {
                id: id.into(),
                name: "bash".into(),
                summary: command.into(),
                input: json!({ "command": command }),
                diff: None,
            };
            app.dispatch(token, call, cx);
            let result = AgentEvent::ToolResult {
                id: id.into(),
                content: "ok".into(),
                is_error: false,
                full_output: None,
                total_lines: None,
            };
            app.dispatch(token, result, cx);
        });
    };
    run("1", "ls", cx);
    cx.run_until_parked();
    assert_eq!(ego.log("look").len(), 1);
    run("2", "ego-browser nodejs < a.js", cx);
    t.until_app("marked", |app| app.side.browser.page_open, cx);
    // The drawer doesn't open by itself.
    t.app.read_with(cx, |app, _| assert!(!app.side.open));

    std::fs::remove_file(ego.dir.join("open")).unwrap();
    t.app.update(cx, |app, cx| {
        let token = app.conv().token;
        app.dispatch(token, AgentEvent::TurnEnded, cx);
    });
    t.until_app("unmarked", |app| !app.side.browser.page_open, cx);

    // A script in the background opens its page after its call ended.
    let looks = ego.log("look").len();
    t.app.update(cx, |app, cx| {
        let token = app.conv().token;
        app.dispatch(token, AgentEvent::TurnStarted, cx);
    });
    run("3", "ego-browser nodejs < b.js", cx);
    t.until_app("a look", |_| ego.log("look").len() > looks, cx);
    std::fs::write(ego.dir.join("open"), "").unwrap();
    t.app.update(cx, |app, cx| {
        let token = app.conv().token;
        app.dispatch(token, AgentEvent::TurnEnded, cx);
    });
    t.until_app("marked at the end", |app| app.side.browser.page_open, cx);
    assert_eq!(ego.log("start").len(), 0);
}

#[gpui_kit::test]
fn a_frame_draws_neither_the_transcript_nor_the_sidebar(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let chat = t.saved_chat(cx);
    t.go(&chat, cx);
    let ego = Ego::install(&t, cx);
    ego.play(&[live("a", &["a"]), frames("a", 1)]);
    t.press("side-tab-Browser", cx);
    t.until_seen("a picture", |s| s.1, cx);
    // The drawer slid in.
    cx.executor().advance_clock(Duration::from_secs(1));
    t.draw(cx);

    let drawn = |cx: &mut VisualTestContext| {
        t.app.read_with(cx, |app, cx| {
            let sidebar = app.sidebar_view.read(cx).renders;
            (app.transcript_view.read(cx).renders, sidebar)
        })
    };
    let shown = |app: &AgentexApp, cx: &gpui_kit::App| app.side.browser.view.read(cx).frames;
    let (before, first) = (drawn(cx), t.app.read_with(cx, shown));
    assert!(before.0 > 0 && before.1 > 0);
    for n in 1..=10 {
        ego.play(&[frames("a", 1)]);
        let start = Instant::now();
        while t.app.read_with(cx, shown) < first + n {
            assert!(start.elapsed() < Duration::from_secs(20), "frame {n}");
            std::thread::sleep(Duration::from_millis(2));
            cx.run_until_parked();
        }
    }
    assert_eq!(drawn(cx), before);
    // What the app says still draws both.
    t.draw(cx);
    let after = drawn(cx);
    assert!(after.0 > before.0 && after.1 > before.1);
}
