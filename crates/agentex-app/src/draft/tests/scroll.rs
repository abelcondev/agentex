//! Exercise the actual sidebar routes, transcript layout and input events.
use super::{Fixture, Message, session, test_home};
use crate::{AgentEvent, worktree::fixtures};
use agentex_core::{
    message::Role,
    tasks::{TaskInfo, TaskKind},
    tools::Todo,
};
use gpui_kit::{
    Modifiers, ScrollDelta, ScrollEvent, ScrollHandle, TestAppContext, VisualTestContext, point,
    px, size,
};

fn running_activity_task() -> TaskInfo {
    TaskInfo {
        id: "bg-1".into(),
        title: "Background task".into(),
        command: "cargo test --locked".into(),
        kind: TaskKind::Shell,
        running: true,
        started_ms: crate::session::now_ms(),
        ..Default::default()
    }
}

fn long_chat(cwd: std::path::PathBuf) -> String {
    let id = Fixture::save(cwd);
    let mut saved = session::Session::load(&id).unwrap();
    saved.history = (0..32)
        .flat_map(|i| {
            let mut reply = Message::user_text(format!(
                "Reply {i}\n\nA longer paragraph with **markdown** formatting so wrapping and layout height vary across narrow and wide windows."
            ));
            reply.role = Role::Assistant;
            [Message::user_text(format!("Question {i}")), reply]
        })
        .collect();
    saved.save().unwrap();
    id
}

fn bottom(t: &Fixture, cx: &mut VisualTestContext) -> ScrollHandle {
    let scroll = t.app.read_with(cx, |app, _| app.scroll.clone());
    assert!(scroll.max_offset().y > px(500.));
    assert_eq!(-scroll.offset().y, scroll.max_offset().y);
    assert!(t.app.read_with(cx, |app, _| app.at_bottom()));
    scroll
}

fn read_earlier(scroll: &ScrollHandle, cx: &mut VisualTestContext) {
    cx.simulate_event(ScrollEvent {
        position: scroll.bounds().center(),
        delta: ScrollDelta::Pixels(point(px(0.), px(300.))),
        ..Default::default()
    });
    cx.run_until_parked();
    assert!(-scroll.offset().y < scroll.max_offset().y - px(100.));
}

fn click_down_arrow(scroll: &ScrollHandle, cx: &mut VisualTestContext) {
    let bounds = scroll.bounds();
    cx.simulate_click(
        point(bounds.center().x, bounds.bottom() - px(26.)),
        Modifiers::default(),
    );
}

#[gpui_kit::test]
fn local_chat_follows_after_disk_and_parked_switches(cx: &mut TestAppContext) {
    test_home();
    let (main, tree, _) = fixtures::nested_worktrees("scroll");
    let local = long_chat(main.clone());
    let task = long_chat(tree.clone());
    let (t, cx) = Fixture::open_in(cx, tree, None);
    cx.simulate_resize(size(px(720.), px(650.)));
    t.draw(cx);
    let token = t.app.update(cx, |app, cx| {
        assert_eq!(app.conv().session_id, task);
        app.dispatch(app.conv().token, AgentEvent::TurnStarted, cx);
        app.conv().token
    });
    for (parked, start) in [(false, false), (false, true), (true, false)] {
        read_earlier(&bottom(&t, cx), cx);
        t.app.update_in(cx, |app, window, cx| {
            assert_eq!(app.parked(&local).is_some(), parked);
            app.open_local_chat(window, cx);
        });
        t.draw(cx);
        let scroll = bottom(&t, cx);
        let height = scroll.bounds().size.height;

        // Multiline composer growth and shrink preserve follow-at-bottom.
        t.write("one\ntwo\nthree\nfour\nfive\nsix", cx);
        cx.run_until_parked();
        assert!(scroll.bounds().size.height < height);
        bottom(&t, cx);
        t.write("", cx);
        cx.run_until_parked();
        assert_eq!(scroll.bounds().size.height, height);
        bottom(&t, cx);

        // Activity badge and todo panel visibility preserve follow-at-bottom when pinned.
        t.app.update(cx, |app, cx| {
            app.activity.tasks = vec![running_activity_task()];
            app.dispatch(
                app.conv().token,
                AgentEvent::Todos(vec![Todo {
                    content: "Check scroll".into(),
                    status: "in_progress".into(),
                }]),
                cx,
            );
            cx.notify();
        });
        t.draw(cx);
        assert!(cx.debug_bounds("badge").is_some());
        assert!(scroll.bounds().size.height < height);
        bottom(&t, cx);
        t.app.update(cx, |app, cx| {
            app.activity.tasks.clear();
            app.dispatch(app.conv().token, AgentEvent::Todos(Vec::new()), cx);
            cx.notify();
        });
        t.draw(cx);
        assert!(cx.debug_bounds("badge").is_none());
        assert_eq!(scroll.bounds().size.height, height);
        bottom(&t, cx);

        // Manual scroll up: composer height changes preserve reading position.
        read_earlier(&scroll, cx);
        assert!(!t.app.read_with(cx, |app, _| app.at_bottom()));
        let reading = scroll.offset();
        t.write("one\ntwo\nthree\nfour\nfive\nsix", cx);
        cx.run_until_parked();
        assert!(scroll.bounds().size.height < height);
        assert_eq!(scroll.offset(), reading);
        t.write("", cx);
        cx.run_until_parked();
        assert_eq!(scroll.bounds().size.height, height);
        assert_eq!(scroll.offset(), reading);

        // Streaming, updates in other chats, and activity badge / todo
        // visibility changes must not pull a reader down.
        t.app.update(cx, |app, cx| {
            assert_eq!(app.conv().session_id, local);
            app.dispatch(token, AgentEvent::TextDelta("background".into()), cx);
            if parked {
                app.dispatch(app.conv().token, AgentEvent::TextDelta("stream".into()), cx);
            }
            app.activity.tasks = vec![running_activity_task()];
            app.dispatch(
                app.conv().token,
                AgentEvent::Todos(vec![Todo {
                    content: "Background task".into(),
                    status: "in_progress".into(),
                }]),
                cx,
            );
            cx.notify();
        });
        t.draw(cx);
        assert!(cx.debug_bounds("badge").is_some());
        assert!(scroll.bounds().size.height < height);
        assert_eq!(scroll.offset(), reading);
        t.app.update(cx, |app, cx| {
            app.dispatch(app.conv().token, AgentEvent::Todos(Vec::new()), cx);
            app.activity.tasks.clear();
            cx.notify();
        });
        t.draw(cx);
        assert!(cx.debug_bounds("badge").is_none());
        assert_eq!(scroll.bounds().size.height, height);
        assert_eq!(scroll.offset(), reading);

        // Down arrow returns to bottom and clears the scrolled-up state.
        click_down_arrow(&scroll, cx);
        t.draw(cx);
        bottom(&t, cx);

        if start {
            t.app.update(cx, |app, cx| {
                app.dispatch(app.conv().token, AgentEvent::TurnStarted, cx)
            });
        }
        if parked {
            // Switch twice more before GPUI lays out the next frame.
            t.app.update_in(cx, |app, window, cx| {
                app.open_from_list(&task, cx);
                app.open_local_chat(window, cx);
            });
            t.draw(cx);
            assert_eq!(
                t.app.read_with(cx, |app, _| app.conv().session_id.clone()),
                local
            );
            bottom(&t, cx);
        }
        t.go(&task, cx);
    }
    fixtures::cleanup(&main);
}

#[gpui_kit::test]
fn stale_load_cannot_move_the_current_reader(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let id = long_chat(super::folder(&t.home));
    let stale = t.saved_chat(cx);
    t.go(&id, cx);
    let scroll = bottom(&t, cx);
    read_earlier(&scroll, cx);
    let reading = scroll.offset();
    t.app.update(cx, |app, cx| {
        app.open_from_list(&stale, cx);
        app.open_from_list(&id, cx);
    });
    t.draw(cx);
    assert_eq!(
        t.app.read_with(cx, |app, _| app.conv().session_id.clone()),
        id
    );
    assert_eq!(scroll.offset(), reading);
}

#[gpui_kit::test]
fn narrow_window_and_multiline_composer_preserve_scroll_behavior(cx: &mut TestAppContext) {
    test_home();
    let (main, tree, _) = fixtures::nested_worktrees("scroll-narrow");
    let local = long_chat(main.clone());
    let _task = long_chat(tree.clone());
    let (t, cx) = Fixture::open_in(cx, tree, None);
    cx.simulate_resize(size(px(460.), px(560.)));
    t.draw(cx);

    t.app.update_in(cx, |app, window, cx| {
        app.open_local_chat(window, cx);
    });
    t.draw(cx);
    assert_eq!(
        t.app.read_with(cx, |app, _| app.conv().session_id.clone()),
        local
    );
    let scroll = bottom(&t, cx);
    let height = scroll.bounds().size.height;

    // Multiline composer growth and shrink in a narrow window keep bottom pinned.
    t.write("line 1\nline 2\nline 3\nline 4\nline 5", cx);
    cx.run_until_parked();
    assert!(scroll.bounds().size.height < height);
    bottom(&t, cx);

    // Manual scroll up + composer shrink preserves reading position.
    read_earlier(&scroll, cx);
    let reading = scroll.offset();
    t.write("", cx);
    cx.run_until_parked();
    assert_eq!(scroll.bounds().size.height, height);
    assert_eq!(scroll.offset(), reading);

    // Down arrow works in a narrow window.
    click_down_arrow(&scroll, cx);
    t.draw(cx);
    bottom(&t, cx);

    fixtures::cleanup(&main);
}
