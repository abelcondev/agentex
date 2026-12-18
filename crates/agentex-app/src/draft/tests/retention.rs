//! Tests for bounded retention and safe eviction of idle background conversations.
use super::{Fixture, held};
use crate::{
    AgentEvent, Command, Decision, Item, PlanReply, Question, attention::Status,
    conversation::MAX_IDLE_BACKGROUND, session,
};
use gpui_kit::component::input::{InlineToken, InputContent};
use gpui_kit::{TestAppContext, VisualTestContext};
use tokio::sync::oneshot;

fn start_chat(t: &Fixture, id: &str, cx: &mut VisualTestContext) -> u64 {
    t.go(id, cx);
    t.app.update(cx, |app, cx| {
        app.dispatch(app.conv().token, AgentEvent::TurnStarted, cx);
        app.conv().token
    })
}

fn after_commands(session: &crate::SessionHandle) -> String {
    let (reply, rx) = oneshot::channel();
    session.send(Command::Id(reply));
    rx.blocking_recv().unwrap()
}

#[gpui_kit::test]
fn idle_background_chats_are_bounded_lru_and_restore_drafts_attachments_and_unread(
    cx: &mut TestAppContext,
) {
    let (t, cx) = Fixture::open(cx);
    let active = t.saved_chat(cx);
    let total_bg = MAX_IDLE_BACKGROUND + 4;
    let mut bg = Vec::new();
    for i in 0..total_bg {
        let id = t.saved_chat(cx);
        let token = start_chat(&t, &id, cx);
        let mention = InputContent::new(format!("note {i} @f{i}.rs"))
            .with_token(
                7..13,
                InlineToken::new(format!("f{i}.rs"), format!("@f{i}.rs"))
                    .with_label(format!("f{i}.rs")),
            )
            .unwrap();
        t.write(mention, cx);
        t.attach(&format!("img-{i}.png"), cx);
        bg.push((id, token));
    }
    t.go(&active, cx);

    // All running background chats stay live while busy.
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.conversations.len(), 1 + total_bg);
    });

    // Finish them in order: oldest idle ones beyond MAX_IDLE_BACKGROUND are evicted.
    for (id, token) in &bg {
        t.app.update(cx, |app, cx| {
            app.dispatch(*token, AgentEvent::TurnEnded, cx);
            assert_eq!(app.notifications.unread(id), Some(Status::Done));
        });
    }
    t.draw(cx);

    let evicted_count = total_bg - MAX_IDLE_BACKGROUND;
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.conversations.len(), 1 + MAX_IDLE_BACKGROUND);
        for (id, _) in &bg[..evicted_count] {
            assert!(
                app.parked(id).is_none(),
                "oldest idle chat should be evicted"
            );
            assert_eq!(
                app.notifications.unread(id),
                Some(Status::Done),
                "eviction must preserve unread state"
            );
        }
        for (id, _) in &bg[evicted_count..] {
            assert!(app.parked(id).is_some(), "newest idle chats stay warm");
            assert_eq!(app.notifications.unread(id), Some(Status::Done));
        }
    });

    // Late events for an evicted chat's old token are safely ignored.
    let (evicted_id, evicted_token) = bg[0].clone();
    t.app.update(cx, |app, cx| {
        app.dispatch(evicted_token, AgentEvent::TextDelta("late".into()), cx);
        app.dispatch(evicted_token, AgentEvent::TurnEnded, cx);
        assert_eq!(app.conv().session_id, active);
    });

    // Reopen the evicted chat: history, draft with inline tokens, and attachments return,
    // and unread state is cleared once viewed.
    t.go(&evicted_id, cx);
    assert_eq!(
        t.composer(cx),
        held("note 0 @f0.rs [Image #1] ", &["img-0.png"])
    );
    t.app.read_with(cx, |app, cx| {
        assert_eq!(app.conv().session_id, evicted_id);
        assert_ne!(app.conv().token, evicted_token);
        assert_eq!(app.notifications.unread(&evicted_id), None);
        assert!(
            app.conv()
                .items
                .iter()
                .any(|item| matches!(item, Item::User { text, .. } if text == "hello"))
        );
        let tokens: Vec<_> = app
            .input
            .read(cx)
            .content()
            .tokens()
            .iter()
            .map(|s| s.token().text().to_string())
            .collect();
        assert_eq!(tokens, vec!["@f0.rs".to_string(), "[Image #1]".to_string()]);
    });
}

#[gpui_kit::test]
fn pending_requests_protect_background_chats_from_eviction(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let active = t.saved_chat(cx);
    let perm_chat = t.saved_chat(cx);
    let q_chat = t.saved_chat(cx);
    let plan_chat = t.saved_chat(cx);

    let t_perm = start_chat(&t, &perm_chat, cx);
    let t_q = start_chat(&t, &q_chat, cx);
    let t_plan = start_chat(&t, &plan_chat, cx);

    let mut normal = Vec::new();
    for _ in 0..(MAX_IDLE_BACKGROUND + 2) {
        let id = t.saved_chat(cx);
        let tok = start_chat(&t, &id, cx);
        normal.push((id, tok));
    }
    t.go(&active, cx);

    let (perm_tx, _perm_rx) = oneshot::channel::<Decision>();
    let (q_tx, _q_rx) = oneshot::channel();
    let (plan_tx, _plan_rx) = oneshot::channel::<PlanReply>();

    t.app.update(cx, |app, cx| {
        app.dispatch(
            t_perm,
            AgentEvent::PermissionRequest {
                tool: "bash".into(),
                summary: "Run check".into(),
                diff: None,
                allow_always: false,
                project_rules: vec![],
                reply: perm_tx,
            },
            cx,
        );
        app.dispatch(
            t_q,
            AgentEvent::Question {
                id: "q1".into(),
                questions: vec![Question {
                    header: "Pick".into(),
                    question: "Continue?".into(),
                    options: vec![agentex_core::ask::Choice {
                        label: "Yes".into(),
                        description: String::new(),
                    }],
                    multi_select: false,
                }],
                reply: q_tx,
            },
            cx,
        );
        app.dispatch(
            t_plan,
            AgentEvent::PlanApproval {
                id: "p1".into(),
                plan: "# Plan".into(),
                reply: plan_tx,
            },
            cx,
        );

        // Even after TurnEnded, live receivers keep these cards pending and protected.
        app.dispatch(t_perm, AgentEvent::TurnEnded, cx);
        app.dispatch(t_q, AgentEvent::TurnEnded, cx);
        app.dispatch(t_plan, AgentEvent::TurnEnded, cx);
        for (_, tok) in &normal {
            app.dispatch(*tok, AgentEvent::TurnEnded, cx);
        }
    });
    t.draw(cx);

    t.app.read_with(cx, |app, _| {
        assert!(app.parked(&perm_chat).is_some());
        assert!(app.parked(&q_chat).is_some());
        assert!(app.parked(&plan_chat).is_some());
        // Excess normal idle chats were evicted, leaving active + 3 protected + MAX_IDLE_BACKGROUND.
        assert_eq!(app.conversations.len(), 1 + 3 + MAX_IDLE_BACKGROUND);
        assert!(app.parked(&normal[0].0).is_none());
        assert!(app.parked(&normal[1].0).is_none());
    });

    // Drop the permission receiver and end turn again: now perm_chat becomes evictable.
    drop(_perm_rx);
    t.app.update(cx, |app, cx| {
        app.dispatch(t_perm, AgentEvent::TurnEnded, cx);
    });
    t.draw(cx);
    t.app.read_with(cx, |app, _| {
        // Still bounded: active + 2 protected + MAX_IDLE_BACKGROUND.
        assert_eq!(app.conversations.len(), 1 + 2 + MAX_IDLE_BACKGROUND);
    });
}

#[gpui_kit::test]
fn failed_save_and_unseen_background_error_protect_unsaved_results(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let active = t.saved_chat(cx);
    let failed_save = t.saved_chat(cx);
    let bg_err = t.saved_chat(cx);

    // 1. Real failed save on disk protects the chat across leave() and idle eviction.
    t.go(&failed_save, cx);
    let file = session::sessions_dir().join(format!("{failed_save}.json"));
    let backup = file.with_extension("backup");
    std::fs::rename(&file, &backup).unwrap();
    std::fs::create_dir(&file).unwrap();

    t.app.update(cx, |app, cx| {
        app.switch_model("mock/unsaved-model", cx);
        assert_eq!(after_commands(&app.conv().session), failed_save);
        assert!(app.conv().session.has_unsaved_changes());
    });
    t.go(&active, cx);
    t.app.read_with(cx, |app, _| {
        assert!(
            app.parked(&failed_save).is_some(),
            "leave() must keep a chat whose last save failed"
        );
    });

    // 2. Unseen error on a background chat also protects it from eviction.
    let err_tok = start_chat(&t, &bg_err, cx);
    t.go(&active, cx);
    t.app.update(cx, |app, cx| {
        app.dispatch(err_tok, AgentEvent::Error("network error".into()), cx);
        app.dispatch(err_tok, AgentEvent::TurnEnded, cx);
    });

    // Push MAX_IDLE_BACKGROUND + 2 normal idle chats through the background.
    for _ in 0..(MAX_IDLE_BACKGROUND + 2) {
        let id = t.saved_chat(cx);
        let tok = start_chat(&t, &id, cx);
        t.go(&active, cx);
        t.app.update(cx, |app, cx| {
            app.dispatch(tok, AgentEvent::TurnEnded, cx);
        });
    }
    t.draw(cx);

    t.app.read_with(cx, |app, _| {
        assert!(
            app.parked(&failed_save).is_some(),
            "failed-save chat must never be evicted"
        );
        assert!(
            app.parked(&bg_err).is_some(),
            "chat with unseen background error must not be evicted"
        );
    });

    // Restore disk, reopen failed_save, confirm unsaved model survived, then save cleanly.
    std::fs::remove_dir(&file).unwrap();
    std::fs::rename(&backup, &file).unwrap();
    t.go(&failed_save, cx);
    t.app.update(cx, |app, cx| {
        assert_eq!(app.conv().provider.model, "unsaved-model");
        app.switch_model("mock/recovered-model", cx);
        assert_eq!(after_commands(&app.conv().session), failed_save);
        assert!(!app.conv().session.has_unsaved_changes());
    });
    t.go(&active, cx);
    t.app.read_with(cx, |app, _| {
        assert!(
            app.parked(&failed_save).is_none(),
            "once saved cleanly, leave() drops idle chat again"
        );
    });
    assert_eq!(
        session::Session::load(&failed_save).unwrap().model,
        "recovered-model"
    );

    // Reopen bg_err: error is still there, and once viewed, leaving drops it cleanly.
    t.go(&bg_err, cx);
    t.app.read_with(cx, |app, _| {
        assert!(
            app.conv()
                .items
                .iter()
                .any(|item| matches!(item, Item::Error(e) if e == "network error"))
        );
    });
    t.go(&active, cx);
    t.app.read_with(cx, |app, _| {
        assert!(app.parked(&bg_err).is_none());
    });
}

#[gpui_kit::test]
fn repeated_reopen_cycles_keep_handles_bounded_and_preserve_drafts(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let active = t.saved_chat(cx);
    let chats: Vec<String> = (0..(MAX_IDLE_BACKGROUND + 5))
        .map(|_| t.saved_chat(cx))
        .collect();

    for round in 0..3 {
        let mut tokens = Vec::new();
        for (i, id) in chats.iter().enumerate() {
            let tok = start_chat(&t, id, cx);
            t.write(format!("round-{round}-chat-{i}"), cx);
            t.attach(&format!("r{round}-{i}.png"), cx);
            tokens.push(tok);
        }
        t.go(&active, cx);
        for tok in tokens {
            t.app.update(cx, |app, cx| {
                app.dispatch(tok, AgentEvent::TurnEnded, cx);
            });
        }
        t.draw(cx);
        t.app.read_with(cx, |app, _| {
            assert_eq!(app.conversations.len(), 1 + MAX_IDLE_BACKGROUND);
        });

        // Reopen every chat in turn and verify its draft, attachment, and history survived.
        for (i, id) in chats.iter().enumerate() {
            t.go(id, cx);
            assert_eq!(
                t.composer(cx),
                held(
                    &format!("round-{round}-chat-{i} [Image #1] "),
                    &[&format!("r{round}-{i}.png")],
                )
            );
            t.app.read_with(cx, |app, _| {
                assert_eq!(app.notifications.unread(id), None);
                assert!(app.conversations.len() <= 1 + MAX_IDLE_BACKGROUND);
            });
            // Clear draft before next round so attachments don't accumulate.
            t.app.update_in(cx, |app, window, cx| {
                app.remove_attachment(0, window, cx);
                app.set_composer("", window, cx);
            });
        }
        t.go(&active, cx);
        t.app.read_with(cx, |app, _| {
            assert_eq!(app.conversations.len(), 1);
        });
    }
}

#[gpui_kit::test]
fn unpersisted_background_chat_and_pending_attachments_are_protected(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let active = t.saved_chat(cx);

    // 1. Fresh (unpersisted) chat that starts a turn and ends without saving on disk.
    let unpersisted_id = t.app.update(cx, |app, cx| {
        let id = app.conv().session_id.clone();
        assert!(!app.conv().session.is_persisted());
        app.dispatch(app.conv().token, AgentEvent::TurnStarted, cx);
        id
    });
    let unpersisted_tok = t.app.read_with(cx, |app, _| app.conv().token);
    t.go(&active, cx);

    // 2. Saved chat with pending_attachments (in-flight follow-up).
    let pending_att_id = t.saved_chat(cx);
    let pending_att_tok = start_chat(&t, &pending_att_id, cx);
    t.app.update(cx, |app, _| {
        app.conv_mut()
            .pending_attachments
            .push((1, Default::default()));
    });
    t.go(&active, cx);

    // End both turns and push MAX_IDLE_BACKGROUND + 2 normal idle chats through background.
    t.app.update(cx, |app, cx| {
        app.dispatch(unpersisted_tok, AgentEvent::TurnEnded, cx);
        app.dispatch(pending_att_tok, AgentEvent::TurnEnded, cx);
    });
    for _ in 0..(MAX_IDLE_BACKGROUND + 2) {
        let id = t.saved_chat(cx);
        let tok = start_chat(&t, &id, cx);
        t.go(&active, cx);
        t.app.update(cx, |app, cx| {
            app.dispatch(tok, AgentEvent::TurnEnded, cx);
        });
    }
    t.draw(cx);

    t.app.read_with(cx, |app, _| {
        assert!(
            app.parked(&unpersisted_id).is_some(),
            "unpersisted background chat must not be evicted"
        );
        assert!(
            app.parked(&pending_att_id).is_some(),
            "chat with pending follow-up attachments must not be evicted"
        );
        assert_eq!(app.conversations.len(), 1 + 2 + MAX_IDLE_BACKGROUND);
    });
}
