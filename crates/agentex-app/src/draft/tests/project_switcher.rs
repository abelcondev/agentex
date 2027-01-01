use std::path::{Path, PathBuf};
use std::process::Command;

use agentex_core::{AgentEvent, Decision};
use gpui_kit::{Modifiers, TestAppContext, VisualTestContext};
use tokio::sync::oneshot;

use super::{Fixture, folder, held};
use crate::project_switcher::{HOLD_DELAY, ResolvedDestination};
use crate::side::SideTab;

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

pub(super) fn repo_with_worktree(home: &Path, branch: &str) -> (PathBuf, PathBuf) {
    let main = folder(home);
    git(&main, &["init", "-q", "-b", "main", "."]);
    git(&main, &["commit", "-q", "--allow-empty", "-m", "init"]);
    let wt = home.join(format!("wt-{}", agentex_core::session::new_id()));
    git(
        &main,
        &["worktree", "add", "-q", "-b", branch, wt.to_str().unwrap()],
    );
    (main, wt)
}

fn release_ctrl(cx: &mut VisualTestContext) {
    cx.simulate_modifiers_change(Modifiers::none());
}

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
fn quick_ctrl_tab_toggles_between_two_most_recently_used_projects(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let cwd_a = folder(&t.home);
    let cwd_b = folder(&t.home);
    let cwd_c = folder(&t.home);
    let chat_a = Fixture::save(cwd_a.clone());
    let chat_b = Fixture::save(cwd_b.clone());
    let _chat_c = Fixture::save(cwd_c.clone());

    t.app.update(cx, |app, cx| app.refresh_sessions(cx));
    t.app.update_in(cx, |app, window, cx| {
        app.open_project(cwd_a.clone(), window, cx);
    });
    t.draw(cx);
    t.app.update_in(cx, |app, window, cx| {
        app.open_project(cwd_b.clone(), window, cx);
    });
    t.draw(cx);
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.conv().session_id, chat_b);
    });

    // Quick Ctrl+Tab: release Ctrl before HOLD_DELAY -> commits without ever
    // showing the floating panel.
    cx.simulate_keystrokes("ctrl-tab");
    t.app.read_with(cx, |app, _| {
        assert!(app.project_switcher.is_active());
        assert!(!app.project_switcher.is_visible());
    });
    release_ctrl(cx);
    t.draw(cx);
    t.app.read_with(cx, |app, _| {
        assert!(!app.project_switcher.is_active());
        assert_eq!(app.conv().session_id, chat_a);
    });

    // Another quick Ctrl+Tab toggles right back to B.
    cx.simulate_keystrokes("ctrl-tab");
    release_ctrl(cx);
    t.draw(cx);
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.conv().session_id, chat_b);
    });
}

#[gpui_kit::test]
fn hold_ctrl_cycles_forward_and_reverse_keeps_order_stable_and_preview_is_side_effect_free(
    cx: &mut TestAppContext,
) {
    let (t, cx) = Fixture::open(cx);
    let cwd_a = folder(&t.home);
    let cwd_b = folder(&t.home);
    let cwd_c = folder(&t.home);
    let chat_a = Fixture::save(cwd_a.clone());
    let chat_b = Fixture::save(cwd_b.clone());
    let chat_c = Fixture::save(cwd_c.clone());

    t.app.update(cx, |app, cx| app.refresh_sessions(cx));
    // Visit A -> B (with an unread completion) -> C so MRU is [C, B, A].
    t.go(&chat_a, cx);
    t.go(&chat_b, cx);
    let tok_b = t.app.update(cx, |app, cx| {
        let token = app.conv().token;
        app.dispatch(token, AgentEvent::TurnStarted, cx);
        token
    });
    t.go(&chat_c, cx);
    t.app.update(cx, |app, cx| {
        app.dispatch(tok_b, AgentEvent::TextDelta("done".into()), cx);
        app.dispatch(tok_b, AgentEvent::TurnEnded, cx);
        assert!(app.notifications.unread(&chat_b).is_some());
    });
    t.draw(cx);

    // Press Ctrl+Tab and hold past HOLD_DELAY: panel becomes visible.
    cx.simulate_keystrokes("ctrl-tab");
    cx.executor().advance_clock(HOLD_DELAY);
    t.draw(cx);

    let initial_order: Vec<PathBuf> = t.app.read_with(cx, |app, _| {
        assert!(app.project_switcher.is_visible());
        assert_eq!(app.project_switcher.selected_index(), Some(1));
        // Previewing B must not switch away from C or clear B's unread notice.
        assert_eq!(app.conv().session_id, chat_c);
        assert!(app.notifications.unread(&chat_b).is_some());
        app.project_switcher
            .items()
            .unwrap()
            .iter()
            .map(|i| i.project_key.clone())
            .collect()
    });
    assert!(initial_order.len() >= 3);

    // Forward with Tab, then Right arrow; reverse with Shift+Tab, then Left arrow.
    cx.simulate_keystrokes("ctrl-tab");
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.project_switcher.selected_index(), Some(2));
        let order: Vec<PathBuf> = app
            .project_switcher
            .items()
            .unwrap()
            .iter()
            .map(|i| i.project_key.clone())
            .collect();
        assert_eq!(order, initial_order);
        assert_eq!(app.conv().session_id, chat_c);
        assert!(app.notifications.unread(&chat_b).is_some());
    });

    cx.simulate_keystrokes("ctrl-shift-tab");
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.project_switcher.selected_index(), Some(1));
    });

    cx.simulate_keystrokes("right");
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.project_switcher.selected_index(), Some(2));
    });

    cx.simulate_keystrokes("left");
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.project_switcher.selected_index(), Some(1));
    });

    // Release Ctrl commits index 1 (project B) and only now clears unread.
    release_ctrl(cx);
    t.draw(cx);
    t.app.read_with(cx, |app, _| {
        assert!(!app.project_switcher.is_active());
        assert_eq!(app.conv().session_id, chat_b);
        assert!(app.notifications.unread(&chat_b).is_none());
    });
}

#[gpui_kit::test]
fn escape_and_window_deactivation_cancel_without_switching(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let cwd_a = folder(&t.home);
    let cwd_b = folder(&t.home);
    let chat_a = Fixture::save(cwd_a.clone());
    let chat_b = Fixture::save(cwd_b.clone());

    t.app.update(cx, |app, cx| app.refresh_sessions(cx));
    t.go(&chat_a, cx);
    t.go(&chat_b, cx);

    // Esc cancels.
    cx.simulate_keystrokes("ctrl-tab");
    cx.executor().advance_clock(HOLD_DELAY);
    t.draw(cx);
    assert!(
        t.app
            .read_with(cx, |app, _| app.project_switcher.is_visible())
    );

    cx.simulate_keystrokes("escape");
    t.draw(cx);
    t.app.read_with(cx, |app, _| {
        assert!(!app.project_switcher.is_active());
        assert_eq!(app.conv().session_id, chat_b);
    });

    // Window focus loss cancels.
    cx.update(|window, _| window.activate_window());
    cx.simulate_keystrokes("ctrl-tab");
    cx.executor().advance_clock(HOLD_DELAY);
    t.draw(cx);
    assert!(
        t.app
            .read_with(cx, |app, _| app.project_switcher.is_visible())
    );

    cx.deactivate_window();
    t.draw(cx);
    t.app.read_with(cx, |app, _| {
        assert!(!app.project_switcher.is_active());
        assert_eq!(app.conv().session_id, chat_b);
    });
}

#[gpui_kit::test]
fn works_when_composer_or_integrated_terminal_has_focus(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let cwd_a = folder(&t.home);
    let cwd_b = folder(&t.home);
    let chat_a = Fixture::save(cwd_a.clone());
    let chat_b = Fixture::save(cwd_b.clone());

    t.app.update(cx, |app, cx| app.refresh_sessions(cx));
    t.go(&chat_a, cx);
    t.go(&chat_b, cx);
    t.write("hello", cx);
    t.app.update_in(cx, |app, window, cx| {
        app.input.update(cx, |s, cx| s.focus(window, cx));
    });
    t.draw(cx);

    // With composer focused, Ctrl+Tab switches to A without inserting a tab.
    cx.simulate_keystrokes("ctrl-tab");
    release_ctrl(cx);
    t.draw(cx);
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.conv().session_id, chat_a);
    });

    // Open and focus the integrated terminal in A, then Ctrl+Tab back to B.
    t.app.update_in(cx, |app, window, cx| {
        app.side.open = true;
        app.side.tab = SideTab::Terminal;
        let term = app.side.terminals.get(&cwd_a, cx);
        let focus = term.read(cx).focus_handle().clone();
        focus.focus(window, cx);
        cx.notify();
    });
    t.draw(cx);

    cx.simulate_keystrokes("ctrl-tab");
    release_ctrl(cx);
    t.draw(cx);
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.conv().session_id, chat_b);
    });
    assert_eq!(t.composer(cx), held("hello", &[]));
}

#[gpui_kit::test]
fn handles_one_project_and_many_projects(cx: &mut TestAppContext) {
    // One project only: quick Ctrl+Tab and cycling stay safe no-ops.
    // Isolate from sessions saved by parallel tests in the shared test data dir.
    let (t, cx) = Fixture::open(cx);
    let initial_cwd = t.app.read_with(cx, |app, _| app.conv().cwd.clone());
    t.draw(cx);
    t.app.update(cx, |app, cx| {
        let mut wt = crate::worktree::WorktreeMap::default();
        wt.refresh([initial_cwd.clone()]);
        let rev = app.workspace.title_revision();
        app.workspace
            .apply_snapshot(rev, Vec::new(), wt, Default::default(), Vec::new());
        cx.notify();
    });
    t.draw(cx);

    cx.simulate_keystrokes("ctrl-tab");
    t.app.read_with(cx, |app, _| {
        assert!(app.project_switcher.is_active());
        assert_eq!(app.project_switcher.items().unwrap().len(), 1);
        assert_eq!(app.project_switcher.selected_index(), Some(0));
    });
    cx.simulate_keystrokes("ctrl-tab");
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.project_switcher.selected_index(), Some(0));
    });
    release_ctrl(cx);
    t.draw(cx);
    t.app.read_with(cx, |app, _| {
        assert!(!app.project_switcher.is_active());
        assert_eq!(app.conv().cwd, initial_cwd);
    });

    // Many projects: all appear, horizontal scrolling and wrap-around work.
    let mut cwds = Vec::new();
    for _ in 0..10 {
        let dir = folder(&t.home);
        Fixture::save(dir.clone());
        cwds.push(dir);
    }
    t.app.update(cx, |app, cx| app.refresh_sessions(cx));
    t.draw(cx);

    cx.simulate_keystrokes("ctrl-tab");
    cx.executor().advance_clock(HOLD_DELAY);
    t.draw(cx);
    let count = t.app.read_with(cx, |app, _| {
        let items = app.project_switcher.items().unwrap();
        assert!(items.len() >= 11);
        items.len()
    });

    // Cycle all the way around back to index 1.
    for _ in 0..count {
        cx.simulate_keystrokes("right");
    }
    t.draw(cx);
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.project_switcher.selected_index(), Some(1));
    });
    cx.simulate_keystrokes("escape");
    t.draw(cx);
}

#[gpui_kit::test]
fn restores_last_worktree_chat_and_falls_back_to_project_chat_when_missing(
    cx: &mut TestAppContext,
) {
    let (t, cx) = Fixture::open(cx);
    let (main_a, wt_a_dir) = repo_with_worktree(&t.home, "feat/switcher");
    let cwd_b = folder(&t.home);
    let local_a = Fixture::save(main_a.clone());
    let wt_a = Fixture::save(wt_a_dir.clone());
    let local_b = Fixture::save(cwd_b.clone());

    t.app.update(cx, |app, cx| app.refresh_sessions(cx));
    t.draw(cx);
    t.go(&wt_a, cx);
    t.go(&local_b, cx);

    // Previewing A shows the remembered worktree chat; committing restores it.
    cx.simulate_keystrokes("ctrl-tab");
    t.app.read_with(cx, |app, _| {
        let items = app.project_switcher.items().unwrap();
        assert_eq!(
            items[1].destination,
            ResolvedDestination::Session {
                id: wt_a.clone(),
                label: "A chat".into(),
            }
        );
    });
    release_ctrl(cx);
    t.draw(cx);
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.conv().session_id, wt_a);
    });

    // Switch back to B, then remove wt_a from the workspace.
    cx.simulate_keystrokes("ctrl-tab");
    release_ctrl(cx);
    t.draw(cx);
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.conv().session_id, local_b);
    });

    t.app.update(cx, |app, cx| {
        app.workspace.forget_task(&wt_a);
        cx.notify();
    });
    t.draw(cx);

    // Switching back to A now falls back cleanly to A's Project chat (local_a).
    cx.simulate_keystrokes("ctrl-tab");
    t.app.read_with(cx, |app, _| {
        let items = app.project_switcher.items().unwrap();
        assert_eq!(items[1].destination, ResolvedDestination::ProjectChat);
    });
    release_ctrl(cx);
    t.draw(cx);
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.conv().session_id, local_a);
    });
}

#[gpui_kit::test]
fn draft_isolation_does_not_transfer_new_worktree_draft_across_projects(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let cwd_a = folder(&t.home);
    let cwd_b = folder(&t.home);
    let chat_b = Fixture::save(cwd_b.clone());

    t.app.update(cx, |app, cx| app.refresh_sessions(cx));
    t.go(&chat_b, cx);
    t.write("draft in B", cx);

    // Open an empty "New task in worktree" in project A and type a draft.
    t.app.update_in(cx, |app, window, cx| {
        app.new_worktree_task(Some(cwd_a.clone()), window, cx);
    });
    t.draw(cx);
    t.write("draft in A worktree", cx);
    t.draw(cx);

    // Ctrl+Tab to B: must NOT transfer A's draft into B (unlike pick_project).
    cx.simulate_keystrokes("ctrl-tab");
    release_ctrl(cx);
    t.draw(cx);
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.conv().session_id, chat_b);
        assert!(app.worktree_draft().is_none());
    });
    assert_eq!(t.composer(cx), held("draft in B", &[]));

    // Ctrl+Tab back to A: restores A's New worktree mode and its own draft.
    cx.simulate_keystrokes("ctrl-tab");
    release_ctrl(cx);
    t.draw(cx);
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.conv().cwd, cwd_a);
        assert!(app.worktree_draft().is_some());
    });
    assert_eq!(t.composer(cx), held("draft in A worktree", &[]));
}

#[gpui_kit::test]
fn shows_activity_and_attention_indicators_and_keeps_sidebar_navigation_working(
    cx: &mut TestAppContext,
) {
    let (t, cx) = Fixture::open(cx);
    let cwd_a = folder(&t.home);
    let cwd_b = folder(&t.home);
    let cwd_c = folder(&t.home);
    let chat_a = Fixture::save(cwd_a.clone());
    let chat_b = Fixture::save(cwd_b.clone());
    let chat_c = Fixture::save(cwd_c.clone());

    t.app.update(cx, |app, cx| app.refresh_sessions(cx));

    // A is actively working; B has a pending permission request; C is open.
    t.go(&chat_a, cx);
    t.app.update(cx, |app, cx| {
        let tok = app.conv().token;
        app.dispatch(tok, AgentEvent::TurnStarted, cx);
    });
    t.go(&chat_b, cx);
    let (perm, _rx) = permission();
    t.app.update(cx, |app, cx| {
        let tok = app.conv().token;
        app.dispatch(tok, AgentEvent::TurnStarted, cx);
        app.dispatch(tok, perm, cx);
    });
    t.go(&chat_c, cx);
    t.draw(cx);

    cx.simulate_keystrokes("ctrl-tab");
    t.app.read_with(cx, |app, _| {
        let items = app.project_switcher.items().unwrap();
        let item_a = items.iter().find(|i| i.project_cwd == cwd_a).unwrap();
        let item_b = items.iter().find(|i| i.project_cwd == cwd_b).unwrap();
        assert!(item_a.working);
        assert!(!item_a.attention);
        assert!(item_b.attention);
    });
    cx.simulate_keystrokes("escape");
    t.draw(cx);

    // Ongoing task in A stayed live, and sidebar pick_project still works.
    t.app.update_in(cx, |app, window, cx| {
        assert!(app.parked(&chat_a).unwrap().running);
        app.pick_project(cwd_a.clone(), window, cx);
    });
    t.draw(cx);
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.conv().session_id, chat_a);
    });
}

#[gpui_kit::test]
fn rapid_ctrl_tab_during_inflight_async_load_cancels_pending_switch(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let cwd_a = folder(&t.home);
    let cwd_b = folder(&t.home);
    let chat_a = Fixture::save(cwd_a.clone());
    let chat_b = Fixture::save(cwd_b.clone());

    t.app.update(cx, |app, cx| app.refresh_sessions(cx));
    t.draw(cx);
    t.go(&chat_a, cx);
    t.go(&chat_b, cx);

    // Trigger two rapid Ctrl+Tab commits before background tasks drain:
    // the first starts an async load of A, and the second immediately toggles
    // back to B and cancels the pending load of A.
    t.app.update_in(cx, |app, window, cx| {
        app.trigger_project_switcher(false, cx);
        app.commit_project_switcher(window, cx);
        assert!(app.session_io.loading());
        app.trigger_project_switcher(false, cx);
        app.commit_project_switcher(window, cx);
        assert!(!app.session_io.loading());
    });
    t.draw(cx);
    t.app.read_with(cx, |app, _| {
        assert!(!app.session_io.loading());
        assert_eq!(app.conv().session_id, chat_b);
    });
}

#[gpui_kit::test]
fn enter_key_commits_selected_project(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let cwd_a = folder(&t.home);
    let cwd_b = folder(&t.home);
    let chat_a = Fixture::save(cwd_a.clone());
    let chat_b = Fixture::save(cwd_b.clone());

    t.app.update(cx, |app, cx| app.refresh_sessions(cx));
    t.draw(cx);
    t.go(&chat_a, cx);
    t.go(&chat_b, cx);

    cx.simulate_keystrokes("ctrl-tab");
    cx.executor().advance_clock(HOLD_DELAY);
    t.draw(cx);
    cx.simulate_keystrokes("enter");
    t.draw(cx);
    t.app.read_with(cx, |app, _| {
        assert!(!app.project_switcher.is_active());
        assert_eq!(app.conv().session_id, chat_a);
    });
}
