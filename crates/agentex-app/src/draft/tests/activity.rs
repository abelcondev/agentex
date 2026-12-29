//! Visual and integration regression tests for the Background tasks card of
//! the composer's stack: where it opens, the scroll-to-bottom arrow over it,
//! and subagent redirection.
use super::Fixture;
use crate::{AgentEvent, Decision, Item, subagents};
use agentex_core::tasks::{TaskInfo, TaskKind};
use gpui_kit::{ListOffset, Modifiers, TestAppContext, px, size};
use tokio::sync::oneshot;

fn running_task(id: &str, kind: TaskKind, title: &str) -> TaskInfo {
    TaskInfo {
        id: id.into(),
        title: title.into(),
        command: "cargo test --locked".into(),
        kind,
        running: true,
        started_ms: crate::session::now_ms(),
        ..Default::default()
    }
}

fn seed_scrolled_chat(t: &Fixture, cx: &mut gpui_kit::VisualTestContext) {
    t.app.update(cx, |app, cx| {
        app.sidebar_open = false;
        app.conv_mut().items = (1..48)
            .map(|i| Item::Notice(format!("Transcript line {i} for scroll testing")))
            .collect();
        cx.notify();
    });
    t.draw(cx);
    // Scroll up away from the bottom (item 0 is top of transcript).
    t.app.update(cx, |app, cx| {
        app.scroll.scroll_to(ListOffset {
            item_ix: 0,
            offset_in_item: px(0.),
        });
        cx.notify();
    });
    t.draw(cx);
}

#[gpui_kit::test]
fn the_card_opens_in_the_stack_and_never_covers_the_arrow_or_scrolls(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let chat = t.saved_chat(cx);
    t.go(&chat, cx);
    cx.update(|_, cx| crate::bind_keys(cx));
    cx.simulate_resize(size(px(520.), px(500.)));
    seed_scrolled_chat(&t, cx);
    t.write("Line one\nLine two\nLine three", cx);
    t.attach("shot.png", cx);
    t.draw(cx);

    // Idle: only the base.
    assert!(cx.debug_bounds("background-header").is_none());
    let idle_arrow = cx
        .debug_bounds("arrow")
        .expect("arrow should show while scrolled up");
    let base = cx.debug_bounds("composer-base").unwrap();
    let offset = |cx: &mut gpui_kit::VisualTestContext| {
        t.app
            .read_with(cx, |app, _| app.scroll.scroll_px_offset_for_scrollbar())
    };
    let before = offset(cx);

    t.app.update(cx, |app, cx| {
        app.activity.tasks = vec![
            running_task("sh-1", TaskKind::Shell, "Build app"),
            running_task("ag-1", TaskKind::Agent, "Review diff"),
            running_task("wf-1", TaskKind::Workflow, "Check release"),
        ];
        cx.notify();
    });
    t.draw(cx);
    let disjoint = |cx: &mut gpui_kit::VisualTestContext| {
        let header = cx.debug_bounds("background-header").expect("header");
        let arrow = cx.debug_bounds("arrow").expect("arrow");
        assert!(
            arrow.bottom() <= header.top(),
            "arrow ({arrow:?}) must stay above the card ({header:?})"
        );
        assert_eq!(cx.debug_bounds("composer-base").unwrap(), base);
        header
    };
    let header = disjoint(cx);
    let arrow = cx.debug_bounds("arrow").unwrap();
    assert!(
        idle_arrow.bottom() >= arrow.bottom(),
        "the card pushes the transcript's bottom up"
    );
    assert_eq!(offset(cx), before, "starting activity must not scroll");

    cx.simulate_click(header.center(), Modifiers::none());
    cx.run_until_parked();
    assert!(t.app.read_with(cx, |app, _| app.activity.open));
    assert!(cx.debug_bounds("activity-list").is_some());
    disjoint(cx);

    assert!(t.app.read_with(cx, |app, _| app.clock.deadline().is_some()));
    cx.simulate_visibility_change(gpui_kit::WindowVisibility::Hidden);
    assert!(t.app.read_with(cx, |app, _| app.clock.deadline().is_none()));
    cx.simulate_visibility_change(gpui_kit::WindowVisibility::Visible);
    assert!(t.app.read_with(cx, |app, _| app.clock.deadline().is_some()));

    // The last task ends while it is open: it stays open to be read.
    t.app.update(cx, |app, cx| {
        for task in &mut app.activity.tasks {
            task.running = false;
            task.ended_ms = crate::session::now_ms();
        }
        cx.notify();
    });
    t.draw(cx);
    assert!(cx.debug_bounds("activity-list").is_some());
    disjoint(cx);

    assert!(t.app.read_with(cx, |app, _| app.clock.deadline().is_none()));
    // Esc closes it, and with nothing running it goes.
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(!t.app.read_with(cx, |app, _| app.activity.open));
    assert!(cx.debug_bounds("activity-list").is_none());
    assert!(cx.debug_bounds("background-header").is_none());
    assert!(cx.debug_bounds("arrow").is_some());
    assert_eq!(offset(cx), before, "closing it must not scroll");

    // While a turn runs Esc is for the turn, and the card stays.
    t.app.update(cx, |app, cx| {
        app.activity.tasks[0].running = true;
        app.conv_mut().running = true;
        app.show_activity(None, cx);
        app.stop_or_fold(cx);
        assert!(app.conv().stopping && app.activity.open);
        app.conv_mut().running = false;
        app.stop_or_fold(cx);
        assert!(!app.activity.open);
    });
}

#[gpui_kit::test]
fn subagent_click_opens_detail_across_async_chat_switch_and_isolates_sessions(
    cx: &mut TestAppContext,
) {
    let (t, cx) = Fixture::open(cx);
    let (a, b) = (t.saved_chat(cx), t.saved_chat(cx));
    t.go(&a, cx);

    let mut completed = running_task("agent-done", TaskKind::Agent, "Audit layout");
    completed.running = false;
    completed.ended_ms = crate::session::now_ms();
    let target = subagents::LiveTask {
        session_id: b.clone(),
        info: completed.clone(),
    };

    t.app.update(cx, |app, cx| app.open_subagent(target, cx));
    t.draw(cx);

    t.app.read_with(cx, |app, _| {
        assert_eq!(app.conv().session_id, b);
        assert!(app.activity.open);
        assert!(app.activity.selected(&completed.id));
    });
    assert!(cx.debug_bounds("activity-detail").is_some());

    // Switching back to chat A clears stale card/task state.
    t.go(&a, cx);
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.conv().session_id, a);
        assert!(!app.activity.open);
        assert!(!app.activity.selected(&completed.id));
    });
    assert!(cx.debug_bounds("activity-detail").is_none());
}

#[gpui_kit::test]
fn narrow_window_with_permission_card_and_side_pane_keeps_controls_disjoint(
    cx: &mut TestAppContext,
) {
    let (t, cx) = Fixture::open(cx);
    let chat = t.saved_chat(cx);
    t.go(&chat, cx);
    cx.simulate_resize(size(px(480.), px(460.)));
    seed_scrolled_chat(&t, cx);
    t.write("Multiline\ncomposer", cx);
    t.attach("a.png", cx);

    let (reply, _rx) = oneshot::channel::<Decision>();
    t.app.update(cx, |app, cx| {
        app.side.open = true;
        app.dispatch(
            app.conv().token,
            AgentEvent::PermissionRequest {
                tool: "bash".into(),
                summary: "Run cargo test".into(),
                diff: None,
                allow_always: false,
                project_rules: vec![],
                reply,
            },
            cx,
        );
        app.activity.tasks = vec![running_task("sh-1", TaskKind::Shell, "cargo test")];
        cx.notify();
    });
    t.draw(cx);

    for open in [false, true] {
        if open {
            t.app.update(cx, |app, cx| app.show_activity(None, cx));
            t.draw(cx);
            assert!(cx.debug_bounds("activity-list").is_some());
        }
        // Closed, it makes way for the question in a window this low.
        assert_eq!(cx.debug_bounds("background-header").is_some(), open);
        let base = cx.debug_bounds("composer-base").unwrap();
        assert!(base.bottom() <= px(460.), "{base:?} must fit the window");
        let card = cx.debug_bounds("ask").expect("the question");
        let arrow = cx.debug_bounds("arrow").expect("arrow while scrolled up");
        assert!(
            arrow.bottom() <= card.top(),
            "arrow ({arrow:?}) must stay above the card ({card:?}) in a narrow window"
        );
        assert!(card.right() <= px(480.), "{card:?} must fit the window");
        let strip = cx.debug_bounds("context-strip").unwrap();
        let checkout = cx.debug_bounds("context-checkout").unwrap();
        assert!(checkout.right() <= strip.right() && checkout.left() >= strip.left());
    }
}

#[gpui_kit::test]
fn activity_clock_follows_the_earliest_visible_boundary(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let now = crate::session::now_ms();
    let mut a = running_task("a", TaskKind::Shell, "A");
    let mut b = running_task("b", TaskKind::Shell, "B");
    a.started_ms = now - 75_000;
    b.started_ms = now - 95_000;
    t.app.update(cx, |app, cx| {
        app.activity.tasks = vec![a.clone(), b];
        app.show_activity(None, cx);
    });
    t.draw(cx);
    assert_eq!(
        t.app.read_with(cx, |app, _| app.clock.deadline()),
        Some(now + 25_000)
    );
    t.app.update(cx, |app, cx| app.show_activity(Some(a), cx));
    t.draw(cx);
    assert_eq!(
        t.app.read_with(cx, |app, _| app.clock.deadline()),
        Some(now + 45_000)
    );
    t.app.update(cx, |app, cx| app.close_activity(cx));
    t.draw(cx);
    assert_eq!(t.app.read_with(cx, |app, _| app.clock.deadline()), None);
}
