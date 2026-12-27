use agentex_core::{AgentEvent, Decision};
use gpui_kit::TestAppContext;
use tokio::sync::oneshot;

use super::{Fixture, folder};
use crate::attention::Status;

fn permission() -> (AgentEvent, oneshot::Receiver<Decision>) {
    let (reply, rx) = oneshot::channel();
    (
        AgentEvent::PermissionRequest {
            tool: "bash".into(),
            summary: "echo hi".into(),
            diff: None,
            allow_always: false,
            project_rules: vec![],
            reply,
        },
        rx,
    )
}

#[gpui_kit::test]
fn project_switching_opens_saved_chat_and_preserves_back_forward(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let cwd_a = folder(&t.home);
    let cwd_b = folder(&t.home);
    let cwd_c = folder(&t.home);
    let chat_a = Fixture::save(cwd_a.clone());
    let chat_b = Fixture::save(cwd_b.clone());

    t.app.update(cx, |app, cx| app.refresh_sessions(cx));
    t.draw(cx);

    // Open project A -> loads its saved local chat.
    t.app.update_in(cx, |app, window, cx| {
        app.open_project(cwd_a.clone(), window, cx);
    });
    t.draw(cx);
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.conv().session_id, chat_a);
        assert_eq!(app.conv().cwd, cwd_a);
    });

    // Switch to project B -> loads B's saved local chat and records A in Back.
    t.app.update_in(cx, |app, window, cx| {
        app.open_project(cwd_b.clone(), window, cx);
    });
    t.draw(cx);
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.conv().session_id, chat_b);
        assert_eq!(app.conv().cwd, cwd_b);
        assert!(app.workspace.can_go_back());
        assert!(!app.workspace.can_go_forward());
    });

    // Switch to project C (no saved chats yet) -> starts a fresh task in C.
    t.app.update_in(cx, |app, window, cx| {
        app.open_project(cwd_c.clone(), window, cx);
    });
    t.draw(cx);
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.conv().cwd, cwd_c);
        assert_ne!(app.conv().session_id, chat_a);
        assert_ne!(app.conv().session_id, chat_b);
    });

    // Back returns to B, then A; Forward returns to B.
    t.app.update(cx, |app, cx| app.go_back(cx));
    t.draw(cx);
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.conv().session_id, chat_b);
    });

    t.app.update(cx, |app, cx| app.go_back(cx));
    t.draw(cx);
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.conv().session_id, chat_a);
        assert!(app.workspace.can_go_forward());
    });

    t.app.update(cx, |app, cx| app.go_forward(cx));
    t.draw(cx);
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.conv().session_id, chat_b);
    });
}

#[gpui_kit::test]
fn unread_indicators_and_background_completion_update_bell_and_clear_on_open(
    cx: &mut TestAppContext,
) {
    let (t, cx) = Fixture::open(cx);
    let bg_done = t.saved_chat(cx);
    let bg_perm = t.saved_chat(cx);
    let active = t.saved_chat(cx);

    let start = |id: &str, cx: &mut gpui_kit::VisualTestContext| {
        t.go(id, cx);
        t.app.update(cx, |app, cx| {
            let token = app.conv().token;
            app.conv_mut().running = true;
            app.refresh_sessions(cx);
            token
        })
    };

    let tok_done = start(&bg_done, cx);
    let tok_perm = start(&bg_perm, cx);
    let tok_active = start(&active, cx);
    t.draw(cx);

    // Background completion produces an unread Done notice and increments the bell's unread count.
    t.app.update(cx, |app, cx| {
        app.dispatch(tok_done, AgentEvent::TextDelta("finished".into()), cx);
        app.dispatch(tok_done, AgentEvent::TurnEnded, cx);
        assert_eq!(app.notifications.unread(&bg_done), Some(Status::Done));
        assert_eq!(app.status(&bg_done), Some(Status::Done));
    });
    t.draw(cx);
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.notification_counts(), (0, 1));
    });

    // A background permission request adds a waiting task without disturbing the finished unread count.
    let (perm, _rx) = permission();
    t.app.update(cx, |app, cx| {
        app.dispatch(tok_perm, perm, cx);
        assert_eq!(app.notifications.unread(&bg_perm), Some(Status::Question));
    });
    t.draw(cx);
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.notification_counts(), (1, 1));
    });

    // Opening the completed background chat clears its unread mark.
    t.go(&bg_done, cx);
    t.draw(cx);
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.notifications.unread(&bg_done), None);
        assert_eq!(app.notification_counts(), (1, 0));
    });

    // Completing the open chat while the window is inactive creates an unread indicator,
    // which clears when the window becomes active again.
    t.go(&active, cx);
    t.draw(cx);
    t.app.update(cx, |app, cx| {
        app.notifications.set_window_active(false);
        app.dispatch(tok_active, AgentEvent::TextDelta("unseen".into()), cx);
        app.dispatch(tok_active, AgentEvent::TurnEnded, cx);
        assert_eq!(app.notifications.unread(&active), Some(Status::Done));

        app.notifications.set_window_active(true);
        app.mark_open_read(cx);
        assert_eq!(app.notifications.unread(&active), None);
    });
}

#[gpui_kit::test]
fn reading_a_request_only_clears_the_sidebar(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let task = t.saved_chat(cx);
    let other = t.saved_chat(cx);
    t.go(&task, cx);
    let token = t.app.update(cx, |app, cx| {
        let token = app.conv().token;
        app.dispatch(token, AgentEvent::TurnStarted, cx);
        token
    });
    t.go(&other, cx);
    let (request, mut reply) = permission();
    t.app.update(cx, |app, cx| {
        app.dispatch(token, request, cx);
        let cwd = &app.parked(&task).unwrap().cwd;
        assert_eq!(app.sidebar_status(&task, cwd), Some(Status::Question));
    });
    t.go(&task, cx);
    t.go(&other, cx);
    t.app.update(cx, |app, cx| {
        for _ in 0..3 {
            app.note_status(&task, false, false);
            assert_eq!(app.notifications.unread(&task), None);
            let c = app.parked(&task).unwrap();
            assert!(c.has_card());
            assert_eq!(app.sidebar_status(&task, &c.cwd), None);
            assert_eq!(app.status(&task), Some(Status::Question));
        }
        assert_eq!(app.notification_counts(), (1, 0));
        assert!(matches!(
            reply.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));

        // Another permission arrives before the next refresh sees an idle state.
        drop(reply);
        let (next, receiver) = permission();
        app.dispatch(token, next, cx);
        assert_eq!(app.notifications.unread(&task), Some(Status::Question));
        drop(receiver);
    });
    t.draw(cx);
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.notifications.unread(&task), None);
        assert_eq!(app.status(&task), Some(Status::Working));
        assert!(!app.parked(&task).unwrap().has_card());
    });
    t.draw(cx);
    t.app
        .read_with(cx, |app, _| assert_eq!(app.notification_counts(), (0, 0)));
}
