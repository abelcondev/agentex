//! Visual and integration regression tests for the per-chat background activity
//! badge, upward popover, scroll-to-bottom arrow collision handling, and
//! subagent redirection.
use super::Fixture;
use crate::{AgentEvent, Decision, Item, subagents};
use agentex_core::tasks::{TaskInfo, TaskKind};
use gpui_kit::{ListOffset, Modifiers, TestAppContext, point, px, size};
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
fn badge_and_arrow_never_overlap_and_popover_suppresses_arrow_until_dismissed(
    cx: &mut TestAppContext,
) {
    let (t, cx) = Fixture::open(cx);
    let chat = t.saved_chat(cx);
    t.go(&chat, cx);
    cx.simulate_resize(size(px(520.), px(500.)));
    seed_scrolled_chat(&t, cx);
    t.write("Line one\nLine two\nLine three", cx);
    t.attach("shot.png", cx);
    t.draw(cx);

    // Idle: no badge row rendered, scroll-to-bottom arrow is visible.
    assert!(cx.debug_bounds("badge").is_none());
    let idle_arrow = cx
        .debug_bounds("arrow")
        .expect("arrow should show while scrolled up");
    let offset_before = t
        .app
        .read_with(cx, |app, _| app.scroll.scroll_px_offset_for_scrollbar());

    // Activity starts while scrolled up: badge appears in flow below transcript,
    // arrow stays strictly above badge without overlapping or forcing scroll.
    t.app.update(cx, |app, cx| {
        app.activity.tasks = vec![
            running_task("sh-1", TaskKind::Shell, "Build app"),
            running_task("ag-1", TaskKind::Agent, "Review diff"),
            running_task("wf-1", TaskKind::Workflow, "Check release"),
        ];
        cx.notify();
    });
    t.draw(cx);

    let badge = cx
        .debug_bounds("badge")
        .expect("badge should render when tasks run");
    let arrow = cx
        .debug_bounds("arrow")
        .expect("arrow should remain visible while popover is closed");
    assert!(
        arrow.bottom() <= badge.top(),
        "arrow ({arrow:?}) must stay strictly above badge ({badge:?})"
    );
    assert!(
        idle_arrow.bottom() >= arrow.bottom(),
        "adding the badge row in normal flow should push the transcript bottom up"
    );
    assert_eq!(
        t.app
            .read_with(cx, |app, _| app.scroll.scroll_px_offset_for_scrollbar()),
        offset_before,
        "starting activity must not force scrolling"
    );

    // Clicking the badge opens the popover and suppresses the arrow and its hit target.
    cx.simulate_click(badge.center(), Modifiers::none());
    cx.run_until_parked();
    assert!(t.app.read_with(cx, |app, _| app.activity.open));
    assert!(cx.debug_bounds("activity-list").is_some());
    assert!(
        cx.debug_bounds("arrow").is_none(),
        "arrow must be suppressed while popover is open"
    );

    // Last task finishes while popover is open: detail stays open without empty badge row.
    t.app.update(cx, |app, cx| {
        for task in &mut app.activity.tasks {
            task.running = false;
            task.ended_ms = crate::session::now_ms();
        }
        cx.notify();
    });
    t.draw(cx);
    assert!(t.app.read_with(cx, |app, _| app.activity.open));
    assert!(cx.debug_bounds("activity-list").is_some());
    assert!(cx.debug_bounds("badge").is_none());
    assert!(cx.debug_bounds("arrow").is_none());

    // Escape dismisses the popover and restores the arrow because we are still scrolled up.
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(!t.app.read_with(cx, |app, _| app.activity.open));
    assert!(cx.debug_bounds("activity-list").is_none());
    assert!(
        cx.debug_bounds("arrow").is_some(),
        "arrow should restore after Esc dismissal while scrolled up"
    );
    assert_eq!(
        t.app
            .read_with(cx, |app, _| app.scroll.scroll_px_offset_for_scrollbar()),
        offset_before,
        "dismissing popover must not force scrolling"
    );

    // Outside click dismissal while scrolled up also restores the arrow without scrolling.
    t.app.update(cx, |app, cx| {
        app.activity.tasks[0].running = true;
        app.show_activity(None, cx);
    });
    t.draw(cx);
    assert!(cx.debug_bounds("arrow").is_none());
    let pop = cx
        .debug_bounds("activity-list")
        .expect("popover should reopen");
    let outside = point(px(505.), (pop.top() - px(10.)).max(px(50.)));
    assert!(
        !pop.contains(&outside),
        "outside click point ({outside:?}) must be outside popover ({pop:?})"
    );
    cx.simulate_click(outside, Modifiers::none());
    cx.run_until_parked();
    assert!(!t.app.read_with(cx, |app, _| app.activity.open));
    assert!(cx.debug_bounds("arrow").is_some());
    assert_eq!(
        t.app
            .read_with(cx, |app, _| app.scroll.scroll_px_offset_for_scrollbar()),
        offset_before
    );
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

    // Switching back to chat A clears stale popover/task state.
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

    let badge = cx
        .debug_bounds("badge")
        .expect("badge should show on narrow window with permission card");
    let arrow = cx
        .debug_bounds("arrow")
        .expect("arrow should show while scrolled up and popover closed");
    assert!(
        arrow.bottom() <= badge.top(),
        "arrow ({arrow:?}) must stay strictly above badge ({badge:?}) even on narrow windows with cards"
    );

    t.app.update(cx, |app, cx| app.show_activity(None, cx));
    t.draw(cx);
    assert!(cx.debug_bounds("arrow").is_none());
    let popover = cx
        .debug_bounds("activity-list")
        .expect("popover should render");
    assert!(
        popover.right() <= px(480.),
        "popover ({popover:?}) must fit inside narrow window"
    );
}
