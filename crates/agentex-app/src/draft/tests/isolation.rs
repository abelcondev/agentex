//! Drive the real window and session routing without submitting a prompt.
use super::{Fixture, held};
use crate::{AgentEvent, Command, Decision, Item, Question, Usage, session};
use gpui_kit::{TestAppContext, VisualTestContext};
use tokio::sync::oneshot;

impl Fixture {
    fn start(&self, id: &str, cx: &mut VisualTestContext) -> u64 {
        self.go(id, cx);
        self.app.update(cx, |app, cx| {
            app.dispatch(app.conv().token, AgentEvent::TurnStarted, cx);
            app.conv().token
        })
    }
}

fn permission() -> (AgentEvent, oneshot::Receiver<Decision>) {
    let (reply, rx) = oneshot::channel();
    (
        AgentEvent::PermissionRequest {
            tool: "read".into(),
            summary: "Read A".into(),
            diff: None,
            allow_always: false,
            project_rules: vec![],
            reply,
        },
        rx,
    )
}

fn assert_answer(items: &[Item], expected: &str) {
    assert!(matches!(items.last(), Some(Item::Assistant {text, ..}) if text == expected));
}

#[gpui_kit::test]
fn interleaved_streams_and_cards_follow_their_drafts(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let (a, b) = (t.saved_chat(cx), t.saved_chat(cx));
    let ta = t.start(&a, cx);
    t.write("alpha", cx);
    t.attach("a.png", cx);
    let tb = t.start(&b, cx);
    t.write("beta", cx);
    t.attach("b.png", cx);
    let (request, mut approval) = permission();
    let (reply, mut answers) = oneshot::channel();
    t.app.update(cx, |app, cx| {
        for (token, text) in [(ta, "A"), (tb, "B"), (ta, "1"), (tb, "2")] {
            app.dispatch(token, AgentEvent::TextDelta(text.into()), cx);
        }
        app.dispatch(ta, request, cx);
    });
    t.draw(cx);
    assert_eq!(t.composer(cx), held("beta [Image #1] ", &["b.png"]));
    t.app.update_in(cx, |app, window, cx| {
        assert_answer(&app.conv().items, "B2");
        let parked = app.parked(&a).unwrap();
        assert_answer(&parked.items, "A1");
        assert_eq!(parked.pending[0].summary, "Read A");
        assert!(app.render_permission(cx).is_none());
        assert!(!app.permission_focus.is_focused(window));
        app.dispatch(
            tb,
            AgentEvent::Question {
                id: "q".into(),
                questions: vec![Question {
                    header: "B".into(),
                    question: "Which option?".into(),
                    options: vec![agentex_core::ask::Choice {
                        label: "Blue".into(),
                        description: String::new(),
                    }],
                    multi_select: false,
                }],
                reply,
            },
            cx,
        );
    });
    t.draw(cx);
    t.go(&a, cx);
    assert_eq!(t.composer(cx), held("alpha [Image #1] ", &["a.png"]));
    t.app.update_in(cx, |app, window, cx| {
        assert!(app.permission_focus.is_focused(window));
        assert!(app.render_permission(cx).is_some());
        assert!(app.render_questions(cx).is_none());
        assert!(app.parked(&b).unwrap().questions.is_some());
        app.respond(Decision::Allow, window, cx);
    });
    assert_eq!(approval.try_recv().unwrap(), Decision::Allow);
    assert_eq!(answers.try_recv(), Err(oneshot::error::TryRecvError::Empty));
    t.go(&b, cx);
    t.app.update_in(cx, |app, window, cx| {
        assert!(app.permission_focus.is_focused(window));
        assert!(app.render_questions(cx).is_some());
        assert!(app.parked(&a).unwrap().pending.is_empty());
        app.answer_questions(false, window, cx);
    });
    assert!(answers.try_recv().unwrap().is_empty());
    assert_eq!(t.composer(cx), held("beta [Image #1] ", &["b.png"]));
}

#[gpui_kit::test]
fn cancellation_and_late_events_after_close_leave_the_other_turn_live(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let (a, b) = (t.saved_chat(cx), t.saved_chat(cx));
    let ta = t.start(&a, cx);
    let tb = t.start(&b, cx);
    let (request, waiting) = permission();
    t.app.update(cx, |app, cx| {
        app.dispatch(tb, request, cx);
        app.stop(cx);
        // Simulate the cancelled turn dropping its receiver before ending.
        drop(waiting);
        app.dispatch(tb, AgentEvent::TurnEnded, cx);
        assert!(!app.conv().running && app.conv().pending.is_empty());
        assert!(app.conv().stopping);
        app.dispatch(tb, AgentEvent::CancelConfirmed, cx);
        assert!(!app.conv().stopping);
        assert!(app.parked(&a).unwrap().running);
    });
    t.go(&a, cx);
    t.write("still here", cx);
    let (late, mut rx) = permission();
    t.app.update(cx, |app, cx| {
        assert!(app.parked(&b).is_none());
        app.dispatch(ta, AgentEvent::TextDelta("live".into()), cx);
        app.dispatch(tb, AgentEvent::TextDelta("stale".into()), cx);
        app.dispatch(tb, late, cx);
        app.dispatch(tb, AgentEvent::TurnEnded, cx);
        assert!(app.conv().running && app.conv().pending.is_empty());
        assert_answer(&app.conv().items, "live");
    });
    t.draw(cx);
    assert_eq!(rx.try_recv(), Err(oneshot::error::TryRecvError::Closed));
    assert_eq!(t.composer(cx), held("still here", &[]));
}

// Id is queued behind the command under test. Wait for the session loop
// before draining GPUI so the test never races a Tokio worker.
fn after_commands(session: &crate::SessionHandle) -> String {
    let (reply, rx) = oneshot::channel();
    session.send(Command::Id(reply));
    rx.blocking_recv().unwrap()
}

#[gpui_kit::test]
fn fork_keeps_its_token_and_leaves_the_parked_stream_alone(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let (a, b) = (t.saved_chat(cx), t.saved_chat(cx));
    let ta = t.start(&a, cx);
    t.go(&b, cx);
    let (token, child) = t.app.update(cx, |app, cx| {
        app.fork_session(&b, cx);
        (app.conv().token, after_commands(&app.conv().session))
    });
    assert_ne!(child, b);
    t.draw(cx);
    t.app.update(cx, |app, cx| {
        assert_eq!(app.conv().session_id, child);
        assert_eq!(app.conv().token, token);
        assert!(matches!(app.conv().items.last(), Some(Item::Notice(s)) if s.contains(&b)));
        app.dispatch(ta, AgentEvent::TextDelta("background".into()), cx);
        app.dispatch(token, AgentEvent::TextDelta("child".into()), cx);
        assert_answer(&app.conv().items, "child");
        assert_answer(&app.parked(&a).unwrap().items, "background");
    });
    assert!(session::Session::load(&b).is_ok());
}

#[gpui_kit::test]
fn failed_rename_reports_to_its_owner_even_after_switching(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let b = t.saved_chat(cx);
    t.start(&b, cx);
    for park in [false, true] {
        let a = t.saved_chat(cx);
        t.go(&a, cx);
        // Only this synthetic session's atomic replacement will fail.
        let file = session::sessions_dir().join(format!("{a}.json"));
        let backup = file.with_extension("backup");
        std::fs::rename(&file, &backup).unwrap();
        std::fs::create_dir(&file).unwrap();
        t.app.update_in(cx, |app, window, cx| {
            app.start_rename(a.clone(), window, cx);
            app.renaming
                .as_ref()
                .unwrap()
                .1
                .update(cx, |input, cx| input.set_value("attempt", window, cx));
            app.finish_rename(true, window, cx);
            assert_eq!(app.session_title(), "attempt");
            assert_eq!(after_commands(&app.conv().session), a);
            std::fs::remove_dir(&file).unwrap();
            std::fs::rename(&backup, &file).unwrap();
            if park {
                app.open_session(&b, cx);
            }
        });
        t.draw(cx);
        t.app.read_with(cx, |app, _| {
            assert!(!app.workspace.title_pending(&a));
            let owner = if park {
                assert_eq!(app.conv().session_id, b);
                assert!(!app.conv().items.iter().any(|i| matches!(i, Item::Error(_))));
                &app.parked(&a).unwrap().items
            } else {
                &app.conv().items
            };
            assert!(matches!(owner.last(), Some(Item::Error(s)) if s.contains("could not rename")));
        });
        t.go(&a, cx);
        t.app
            .read_with(cx, |app, _| assert_eq!(app.session_title(), "A chat"));
    }
}

#[gpui_kit::test]
fn composer_pickers_and_slash_commands_persist_model_and_effort_across_switches(
    cx: &mut TestAppContext,
) {
    let (t, cx) = Fixture::open(cx);
    let (a, b) = (t.saved_chat(cx), t.saved_chat(cx));

    // Composer model and effort pickers on an idle saved chat.
    t.go(&a, cx);
    t.app.update(cx, |app, cx| {
        app.switch_model("mock/picker-model", cx);
        app.switch_effort("high", cx);
        assert_eq!(after_commands(&app.conv().session), a);
        assert!(!app.conv().session.provider_save_pending());
    });
    t.go(&b, cx);
    t.app.read_with(cx, |app, _| {
        assert!(app.parked(&a).is_none());
    });
    t.go(&a, cx);
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.conv().provider.name, "mock");
        assert_eq!(app.conv().provider.model, "picker-model");
        assert_eq!(app.conv().provider.effort.as_deref(), Some("high"));
    });

    // `/model` and `/effort` slash commands on an idle saved chat.
    t.app.update_in(cx, |app, window, cx| {
        app.set_composer("/model mock/slash-model", window, cx);
        app.submit(window, cx);
        app.set_composer("/effort low", window, cx);
        app.submit(window, cx);
        assert_eq!(after_commands(&app.conv().session), a);
        assert!(!app.conv().session.provider_save_pending());
    });
    t.go(&b, cx);
    t.app.read_with(cx, |app, _| {
        assert!(app.parked(&a).is_none());
    });
    t.go(&a, cx);
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.conv().provider.name, "mock");
        assert_eq!(app.conv().provider.model, "slash-model");
        assert_eq!(app.conv().provider.effort.as_deref(), Some("low"));
    });
}

#[gpui_kit::test]
fn rapid_switch_after_model_change_and_after_failed_turn_preserves_selection(
    cx: &mut TestAppContext,
) {
    let (t, cx) = Fixture::open(cx);
    let (a, b) = (t.saved_chat(cx), t.saved_chat(cx));
    // Keep `b` parked so `open_session(&b)` switches synchronously in the same turn.
    t.start(&b, cx);

    // Simulate a chat that just finished a failed turn and is now idle.
    t.go(&a, cx);
    t.app.update(cx, |app, cx| {
        app.dispatch(app.conv().token, AgentEvent::TurnStarted, cx);
        app.dispatch(
            app.conv().token,
            AgentEvent::Error("rate limited".into()),
            cx,
        );
        app.dispatch(app.conv().token, AgentEvent::TurnEnded, cx);
        assert!(!app.conv().running && app.conv().turn_failed);

        // Switch model/effort and immediately leave for `b` without waiting on the save.
        app.switch_model("mock/rapid-model", cx);
        app.switch_effort("xhigh", cx);
        app.open_session(&b, cx);
        assert_eq!(app.conv().session_id, b);
    });

    // Immediately switch back to `a`: must not revert to the old model/effort.
    t.go(&a, cx);
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.conv().provider.model, "rapid-model");
        assert_eq!(app.conv().provider.effort.as_deref(), Some("xhigh"));
        assert_eq!(after_commands(&app.conv().session), a);
        assert!(!app.conv().session.provider_save_pending());
    });

    // Leave `a` once idle (dropped, not parked) and reopen from disk.
    t.go(&b, cx);
    t.app.read_with(cx, |app, _| {
        assert!(app.parked(&a).is_none());
    });
    t.go(&a, cx);
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.conv().provider.model, "rapid-model");
        assert_eq!(app.conv().provider.effort.as_deref(), Some("xhigh"));
    });
    let saved = session::Session::load(&a).unwrap();
    assert_eq!(saved.model, "rapid-model");
    assert_eq!(saved.effort.as_deref(), Some("xhigh"));
}

#[gpui_kit::test]
fn unsaved_chat_model_change_does_not_create_session_file_or_park_empty_chat(
    cx: &mut TestAppContext,
) {
    let (t, cx) = Fixture::open(cx);
    let b = t.saved_chat(cx);
    let unsaved_id = t.app.update(cx, |app, cx| {
        let id = app.conv().session_id.clone();
        assert!(!app.is_saved(&id));
        app.switch_model("mock/unsaved-model", cx);
        app.switch_effort("medium", cx);
        assert_eq!(after_commands(&app.conv().session), id);
        id
    });
    t.go(&b, cx);
    t.app.read_with(cx, |app, _| {
        assert!(app.parked(&unsaved_id).is_none());
    });
    assert!(session::Session::load(&unsaved_id).is_err());
}

#[gpui_kit::test]
fn usage_and_identity_stay_isolated_across_switches(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let (a, b) = (t.saved_chat(cx), t.saved_chat(cx));
    let ta = t.start(&a, cx);
    let tb = t.start(&b, cx);

    let usage_a = Usage {
        input_tokens: 1_200,
        output_tokens: 340,
        ..Default::default()
    };
    let usage_b = Usage {
        input_tokens: 5_600,
        output_tokens: 780,
        ..Default::default()
    };

    t.app.update(cx, |app, cx| {
        app.dispatch(ta, AgentEvent::Usage(usage_a), cx);
        app.dispatch(ta, AgentEvent::ContextTokens(1_540), cx);
        app.dispatch(ta, AgentEvent::ContextWindow(Some(128_000)), cx);

        app.dispatch(tb, AgentEvent::Usage(usage_b), cx);
        app.dispatch(tb, AgentEvent::ContextTokens(6_380), cx);
        app.dispatch(tb, AgentEvent::ContextWindow(Some(200_000)), cx);
    });
    t.draw(cx);

    t.app.read_with(cx, |app, _| {
        assert_eq!(app.conv().session_id, b);
        assert_eq!(app.conv().token, tb);
        assert_eq!(app.conv().usage.input_tokens, 5_600);
        assert_eq!(app.conv().usage.output_tokens, 780);
        assert_eq!(app.conv().context_tokens, 6_380);
        assert_eq!(app.conv().context_window, Some(200_000));

        let parked = app.parked(&a).unwrap();
        assert_eq!(parked.session_id, a);
        assert_eq!(parked.token, ta);
        assert_eq!(parked.usage.input_tokens, 1_200);
        assert_eq!(parked.usage.output_tokens, 340);
        assert_eq!(parked.context_tokens, 1_540);
        assert_eq!(parked.context_window, Some(128_000));
    });

    t.go(&a, cx);
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.conv().session_id, a);
        assert_eq!(app.conv().token, ta);
        assert_eq!(app.conv().usage.input_tokens, 1_200);
        assert_eq!(app.conv().context_tokens, 1_540);
        assert_eq!(app.conv().context_window, Some(128_000));

        let parked = app.parked(&b).unwrap();
        assert_eq!(parked.usage.input_tokens, 5_600);
        assert_eq!(parked.context_window, Some(200_000));
    });

    t.go(&b, cx);
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.conv().session_id, b);
        assert_eq!(app.conv().token, tb);
        assert_eq!(app.conv().usage.input_tokens, 5_600);
    });
}

#[gpui_kit::test]
fn background_fork_updates_session_id_without_disturbing_active_chat(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let (a, b) = (t.saved_chat(cx), t.saved_chat(cx));
    let ta = t.start(&a, cx);
    t.write("draft a", cx);
    let tb = t.start(&b, cx);
    t.write("draft b", cx);

    let forked_id = format!("{a}-forked");
    t.app.update(cx, |app, cx| {
        app.dispatch(
            ta,
            AgentEvent::Forked {
                session_id: forked_id.clone(),
                report: format!("Forked from {a}"),
                prompt: Some("rewound prompt".into()),
                history: Vec::new(),
                marks: Default::default(),
                todos: Vec::new(),
                parent: a.clone(),
            },
            cx,
        );
        app.dispatch(ta, AgentEvent::TextDelta("after fork".into()), cx);
        app.dispatch(tb, AgentEvent::TextDelta("active stream".into()), cx);
    });
    t.draw(cx);

    assert_eq!(t.composer(cx), held("draft b", &[]));
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.conv().session_id, b);
        assert_eq!(app.conv().token, tb);
        assert_answer(&app.conv().items, "active stream");
        assert!(app.parked(&a).is_none());
        let parked = app.parked(&forked_id).unwrap();
        assert_eq!(parked.token, ta);
        assert_answer(&parked.items, "after fork");
    });

    t.go(&forked_id, cx);
    assert_eq!(t.composer(cx), held("rewound prompt", &[]));
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.conv().session_id, forked_id);
        assert_eq!(app.conv().token, ta);
        assert_answer(&app.conv().items, "after fork");
    });
}

#[gpui_kit::test]
fn deleted_chats_drop_late_events_without_touching_active_or_inbox(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let (a, b) = (t.saved_chat(cx), t.saved_chat(cx));
    let ta = t.start(&a, cx);
    let tb = t.start(&b, cx);
    t.write("keep me", cx);

    // Delete background chat `a`, then send late events for `ta`.
    let (late_bg_perm, mut late_bg_rx) = permission();
    t.app.update(cx, |app, cx| {
        app.remove_session(&a, None, cx);
        assert!(app.parked(&a).is_none());
        assert_eq!(app.conv().session_id, b);
        app.dispatch(ta, AgentEvent::TextDelta("ghost".into()), cx);
        app.dispatch(ta, late_bg_perm, cx);
        app.dispatch(ta, AgentEvent::TurnEnded, cx);
        assert!(app.notifications.unread(&a).is_none());
        assert!(app.conv().pending.is_empty());
    });
    assert_eq!(
        late_bg_rx.try_recv(),
        Err(oneshot::error::TryRecvError::Closed)
    );
    assert_eq!(t.composer(cx), held("keep me", &[]));

    // Delete the active chat `b`, then send late events for `tb`.
    let (late_active_perm, mut late_active_rx) = permission();
    t.app.update(cx, |app, cx| {
        app.remove_session(&b, None, cx);
        assert_ne!(app.conv().token, tb);
        assert_ne!(app.conv().session_id, b);
        let replacement_token = app.conv().token;
        app.dispatch(tb, AgentEvent::TextDelta("ghost active".into()), cx);
        app.dispatch(tb, late_active_perm, cx);
        app.dispatch(tb, AgentEvent::TurnEnded, cx);
        assert_eq!(app.conv().token, replacement_token);
        assert!(app.conv().items.is_empty());
        assert!(app.conv().pending.is_empty());
        assert!(app.notifications.unread(&b).is_none());
    });
    assert_eq!(
        late_active_rx.try_recv(),
        Err(oneshot::error::TryRecvError::Closed)
    );
}

#[gpui_kit::test]
fn background_notifications_preserve_inbox_while_restricting_window_effects(
    cx: &mut TestAppContext,
) {
    let (t, cx) = Fixture::open(cx);
    let (a, b) = (t.saved_chat(cx), t.saved_chat(cx));
    let ta = t.start(&a, cx);
    t.write("bg draft", cx);
    let tb = t.start(&b, cx);
    t.write("active draft", cx);

    let (perm, _rx) = permission();
    t.app.update_in(cx, |app, window, cx| {
        // Background permission card notifies inbox without stealing focus or
        // changing the active conversation's state.
        app.dispatch(ta, perm, cx);
        assert_eq!(
            app.notifications.unread(&a),
            Some(crate::attention::Status::Question)
        );
        assert!(!app.conv().focus_permission);
        assert!(!app.permission_focus.is_focused(window));
        assert!(!app.parked(&a).unwrap().focus_permission);

        // Active chat finishing while visible does not create an unread notice.
        app.dispatch(tb, AgentEvent::TextDelta("done active".into()), cx);
        app.dispatch(tb, AgentEvent::TurnEnded, cx);
        assert!(app.notifications.unread(&b).is_none());
    });

    // Background chat finishing a normal turn creates a Done inbox notice.
    let c = t.saved_chat(cx);
    let tc = t.start(&c, cx);
    t.go(&b, cx);
    t.app.update(cx, |app, cx| {
        app.dispatch(tc, AgentEvent::TextDelta("done bg".into()), cx);
        app.dispatch(tc, AgentEvent::TurnEnded, cx);
        assert_eq!(
            app.notifications.unread(&c),
            Some(crate::attention::Status::Done)
        );
    });
    assert_eq!(t.composer(cx), held("active draft", &[]));
}

#[gpui_kit::test]
fn legacy_session_migration_surfaces_notice_and_preserves_history(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let dir = super::folder(&t.home);
    let write_raw = |id: &str, mode: &str| {
        let json = serde_json::json!({
            "id": id,
            "cwd": dir,
            "title": "Legacy chat",
            "provider": "mock",
            "model": "mock-model",
            "mode": mode,
            "pre_plan_mode": "default",
            "created_at": 1_750_000_000_000u64,
            "updated_at": 1_750_000_000_001u64,
            "history": [
                { "role": "user", "content": [{ "type": "text", "text": "plan this" }] },
                { "role": "assistant", "content": [
                    { "type": "tool_use", "id": "t1", "name": "enter_plan_mode", "input": {} },
                    { "type": "tool_use", "id": "t2", "name": "exit_plan_mode", "input": { "plan": "1. Ship" } }
                ]},
                { "role": "user", "content": [
                    { "type": "tool_result", "tool_use_id": "t1", "content": "Entered plan mode.", "is_error": false },
                    { "type": "tool_result", "tool_use_id": "t2", "content": "Approved.", "is_error": false }
                ]},
                { "role": "assistant", "content": [{ "type": "text", "text": "All set." }] }
            ]
        });
        let path = session::sessions_dir().join(format!("{id}.json"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, serde_json::to_string_pretty(&json).unwrap()).unwrap();
    };

    let legacy_plan = format!("legacy-plan-{}", session::new_id());
    let legacy_bypass = format!("legacy-bypass-{}", session::new_id());
    write_raw(&legacy_plan, "plan");
    write_raw(&legacy_bypass, "bypass");
    t.app.update(cx, |app, cx| app.refresh_sessions(cx));

    t.go(&legacy_plan, cx);
    t.app.read_with(cx, |app, _| {
        assert!(
            app.conv()
                .items
                .iter()
                .any(|i| matches!(i, Item::User { text, .. } if text == "plan this"))
        );
        assert!(
            app.conv()
                .items
                .iter()
                .any(|i| matches!(i, Item::Tool { name, .. } if name == "enter_plan_mode"))
        );
        assert!(
            app.conv()
                .items
                .iter()
                .any(|i| matches!(i, Item::Assistant { text, .. } if text == "All set."))
        );
        assert!(
            app.conv().items.iter().any(|i| matches!(
                i,
                Item::Notice(n) if n.contains("Plan mode") && n.contains("Full access")
            )),
            "expected migration notice in {:?}",
            app.conv().items.len()
        );
    });

    t.go(&legacy_bypass, cx);
    t.app.read_with(cx, |app, _| {
        assert!(!app.conv().items.iter().any(|i| matches!(
            i,
            Item::Notice(n) if n.contains("migrated from")
        )));
    });
}

#[gpui_kit::test]
fn legacy_config_default_mode_and_removed_mode_command_surface_notices(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    // Submitting `/mode` shows a local notice without starting a turn.
    t.write("/mode ask", cx);
    t.app
        .update_in(cx, |app, window, cx| app.submit(window, cx));
    t.app.read_with(cx, |app, _| {
        assert!(!app.conv().running);
        assert!(app.conv().items.iter().any(|i| matches!(
            i,
            Item::Notice(n) if n == agentex_core::slash::REMOVED_MODE_NOTICE
        )));
    });

    // Launching with a legacy `default_mode` surfaces a migration notice without
    // leaving a permanent composer indicator or touching other tests' shared config.
    let mut legacy_config = agentex_core::Config::load().unwrap();
    legacy_config.has_legacy_default_mode = true;
    legacy_config.migrated_default_mode = Some(agentex_core::LegacyMode::Ask);
    let fresh_dir = super::folder(&t.home);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (app, cx2) = cx.add_window_view(|window, cx| {
        crate::AgentexApp::with_config(
            rt.handle().clone(),
            legacy_config,
            crate::launch::Folders::new(crate::app_state_dir()),
            fresh_dir,
            None,
            window,
            cx,
        )
    });
    cx2.run_until_parked();
    app.read_with(cx2, |app, _| {
        assert!(app.conv().items.iter().any(|i| matches!(
            i,
            Item::Notice(n) if n.contains("default_mode") && n.contains("Ask before changes") && n.contains("Full access")
        )));
    });
}
