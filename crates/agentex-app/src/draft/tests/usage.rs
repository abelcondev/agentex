//! The usage row and view, and what a hand-off says of a spent subscription,
//! in the real window. A fake reader stands for the CLIs.
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use agentex_core::config::ApiKind;
use agentex_core::usage::{ReadResult, Span, Subscription, Window, now};
use agentex_core::{AgentEvent, ProviderConfig};
use gpui_kit::{Modifiers, TestAppContext, VisualTestContext, px, size};
use tokio::sync::oneshot;

use super::Fixture;
use super::project_activity::Project;
use crate::side::SideTab;

fn used(percent: f64) -> ReadResult {
    let reset = Some(now() + 3600);
    Ok(Some(vec![Window::new(
        None,
        Span::FiveHour,
        percent,
        reset,
    )]))
}

impl Fixture {
    /// Reads with `answer`, once now, and counts the reads of Codex.
    fn reads(
        &self,
        answer: impl Fn(ApiKind) -> ReadResult + Send + Sync + 'static,
        cx: &mut VisualTestContext,
    ) -> Arc<AtomicUsize> {
        let count = Arc::new(AtomicUsize::new(0));
        let counted = count.clone();
        self.app.update(cx, |app, cx| {
            app.usage.read_with(move |sub: Subscription| {
                if sub.api == ApiKind::Codex {
                    counted.fetch_add(1, Ordering::SeqCst);
                }
                let result = answer(sub.api);
                Box::pin(async move { result })
            });
            app.refresh_usage(None, Duration::ZERO, cx);
        });
        count
    }

    fn wait_for(
        &self,
        what: &str,
        done: impl Fn(&crate::AgentexApp) -> bool,
        cx: &mut VisualTestContext,
    ) {
        let start = Instant::now();
        while !self.app.read_with(cx, |app, _| done(app)) {
            assert!(start.elapsed() < Duration::from_secs(20), "never: {what}");
            std::thread::sleep(Duration::from_millis(5));
            cx.run_until_parked();
        }
        self.draw(cx);
    }

    fn percent(app: &crate::AgentexApp, api: ApiKind, program: &str) -> Option<u8> {
        let sub = Subscription {
            api,
            program: program.into(),
        };
        Some(app.usage.board.get(&sub)?.headline(now())?.percent)
    }
}

#[gpui_kit::test]
fn the_row_shows_connected_subscriptions_and_opens_the_view(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    t.draw(cx);
    assert!(cx.debug_bounds("usage-row").is_none());
    // Antigravity isn't installed; Codex can't be read.
    let answer = |api| match api {
        ApiKind::ClaudeCode => used(42.),
        ApiKind::Codex => Err("timed out".into()),
        _ => Ok(None),
    };
    let reads = t.reads(answer, cx);
    let claude = |app: &crate::AgentexApp| Fixture::percent(app, ApiKind::ClaudeCode, "claude");
    t.wait_for("a read", |app| claude(app) == Some(42), cx);
    let before = reads.load(Ordering::SeqCst);
    use gpui_kit::component::theme::{Theme, ThemeMode};
    t.app.update(cx, |app, _| {
        app.side.open = true;
        app.side.tab = SideTab::Notifications;
    });
    for (width, sidebar, mode) in [
        (1180., 268., ThemeMode::Light),
        (340., 200., ThemeMode::Dark),
    ] {
        cx.update(|window, cx| {
            Theme::change(mode, Some(window), cx);
            crate::style::apply_component_theme(cx);
        });
        cx.simulate_resize(size(px(width), px(480.)));
        t.app.update(cx, |app, _| app.sidebar_width = px(sidebar));
        t.draw(cx);
        let row = cx.debug_bounds("usage-row").expect("the row");
        assert!(
            row.right() <= px(sidebar) && row.bottom() <= px(480.),
            "{row:?}"
        );
        for close in ["trigger", "escape", "outside"] {
            cx.simulate_click(row.center(), Modifiers::none());
            t.draw(cx);
            let view = cx.debug_bounds("usage-view").expect("open");
            assert!(
                view.size.width == px(360.).min(px(width - 32.))
                    && view.size.height > px(80.)
                    && view.left() >= px(0.)
                    && view.right() <= px(width)
                    && view.top() >= px(0.)
                    && view.bottom() <= row.top(),
                "{view:?} {row:?}"
            );
            match close {
                "escape" => cx.simulate_keystrokes("escape"),
                "outside" => cx.simulate_click(gpui_kit::point(px(2.), px(2.)), Modifiers::none()),
                _ => cx.simulate_click(row.center(), Modifiers::none()),
            }
            t.draw(cx);
            assert!(cx.debug_bounds("usage-view").is_none(), "{close}");
            t.app.read_with(cx, |app, _| {
                assert!(app.side.open && app.side.tab == SideTab::Notifications)
            });
        }
    }
    assert_eq!(reads.load(Ordering::SeqCst), before);
}

#[gpui_kit::test]
fn a_hidden_window_reads_nothing(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    // A window that has already started over is read again soon.
    let over = |_| Ok(Some(vec![Window::new(None, Span::FiveHour, 9., Some(1))]));
    let reads = t.reads(over, cx);
    let codex = |app: &crate::AgentexApp| Fixture::percent(app, ApiKind::Codex, "codex");
    t.wait_for("a read", |app| codex(app) == Some(9), cx);
    t.app.update(cx, |app, cx| {
        // Not within a minute of the last.
        app.usage_tick(cx);
        app.usage.forget_reads();
        app.notifications.set_window_active(false);
        app.usage_tick(cx);
    });
    t.draw(cx);
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    t.app.update(cx, |app, cx| {
        app.notifications.set_window_active(true);
        app.usage_tick(cx);
    });
    let count = || reads.load(Ordering::SeqCst);
    t.wait_for("another read", |_| count() == 2, cx);
}

#[gpui_kit::test]
fn a_hand_off_to_a_spent_subscription_starts_and_warns(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let p = Project::new(&t.home, &[]);
    t.list(&[&p], cx);
    t.go(&p.local, cx);
    t.app.update(cx, |app, _| {
        app.side.issues.mock_gh = Some(Arc::new(|_, _| Ok(br#"{"title":"Login"}"#.to_vec())));
    });
    // The chat it starts must not reach a real CLI: a runtime that never runs.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    t.app.update(cx, |app, _| app.rt = rt.handle().clone());
    let codex = ProviderConfig::new("codex", ApiKind::Codex, "codex", "default");
    let sub = Subscription::of(&codex).unwrap();
    for (issue, read, warns) in [
        (1, None, None),
        (2, Some(used(50.)), None),
        (3, Some(used(93.)), Some("93% used")),
        (4, Some(used(100.)), Some("100% used (resets ")),
        // A failed refresh doesn't undo it: usage only grows until a reset.
        (5, Some(Err("timed out".into())), Some("100% used")),
    ] {
        let (reply, mut answer) = oneshot::channel();
        t.app.update(cx, |app, cx| {
            if let Some(read) = read {
                app.usage.board.finish_read(&sub, read, now());
            }
            let token = app.conv().token;
            let ev = AgentEvent::StartWorktree {
                id: "c".into(),
                issue,
                prompt: "Fix it.".into(),
                model: Some("codex/default".into()),
                effort: None,
                reason: None,
                then: None,
                reply,
            };
            app.dispatch(token, ev, cx);
        });
        t.draw(cx);
        let started = answer.try_recv().expect("answered").unwrap();
        assert!(!started.existing, "issue {issue}");
        match (warns, &started.warning) {
            (None, None) => {}
            (Some(text), Some(warning)) => assert!(warning.contains(text), "{warning}"),
            (_, other) => panic!("issue {issue}: {other:?}"),
        }
        let result = agentex_core::start_worktree::result_text(&started, false);
        assert_eq!(result.contains("what `warning` says"), warns.is_some());
    }
}

#[gpui_kit::test]
fn a_turn_that_ends_just_after_a_read_is_read_later(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let reads = t.reads(|_| used(85.), cx);
    let codex = |app: &crate::AgentexApp| Fixture::percent(app, ApiKind::Codex, "codex");
    t.wait_for("a read", |app| codex(app) == Some(85), cx);
    let provider = ProviderConfig::new("codex", ApiKind::Codex, "codex", "default");
    t.app.update(cx, |app, cx| {
        app.usage_after_turn(&provider, cx);
        app.usage_after_turn(&provider, cx);
    });
    t.draw(cx);
    let count = || reads.load(Ordering::SeqCst);
    assert_eq!(count(), 1);
    // Even with the window inactive; once for both turns.
    t.app
        .update(cx, |app, _| app.notifications.set_window_active(false));
    cx.executor().advance_clock(Duration::from_secs(61));
    t.wait_for("the later read", |_| count() == 2, cx);
    cx.executor().advance_clock(Duration::from_secs(61));
    t.draw(cx);
    assert_eq!(count(), 2);
}

#[gpui_kit::test]
fn signing_in_or_out_in_settings_reads_at_once(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let signed_in = Arc::new(AtomicUsize::new(0));
    let now_in = signed_in.clone();
    let answer = move |_| match now_in.load(Ordering::SeqCst) {
        0 => Ok(None),
        _ => used(30.),
    };
    let reads = t.reads(answer, cx);
    let count = || reads.load(Ordering::SeqCst);
    t.wait_for("a read", |app| count() == 1 && !app.usage.busy(), cx);
    let codex = |app: &crate::AgentexApp| Fixture::percent(app, ApiKind::Codex, "codex");
    for (state, percent) in [(1, Some(30)), (0, None)] {
        signed_in.store(state, Ordering::SeqCst);
        t.app.update(cx, |app, cx| {
            app.usage_login_checked(ApiKind::Codex, state == 1, cx)
        });
        t.wait_for("the change", |app| codex(app) == percent, cx);
        t.wait_for("its end", |app| !app.usage.busy(), cx);
    }
    // Nothing changed: nothing to read.
    let before = count();
    t.app.update(cx, |app, cx| {
        app.usage_login_checked(ApiKind::Codex, false, cx)
    });
    assert_eq!(count(), before);
}

#[gpui_kit::test]
fn provider_logos_match_across_usage_settings_and_picker(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let reads = t.reads(|_| used(25.), cx);
    t.wait_for(
        "all three subscriptions read",
        |app| {
            [
                (ApiKind::ClaudeCode, "claude"),
                (ApiKind::Codex, "codex"),
                (ApiKind::Antigravity, "agy"),
            ]
            .into_iter()
            .all(|(api, prog)| Fixture::percent(app, api, prog) == Some(25))
        },
        cx,
    );

    let check = |selectors: [&'static str; 3], cx: &mut VisualTestContext| {
        for selector in selectors {
            assert!(cx.debug_bounds(selector).is_some(), "missing {selector}");
        }
    };
    check(
        [
            "usage-row-logo-claude",
            "usage-row-logo-codex",
            "usage-row-logo-antigravity",
        ],
        cx,
    );
    let row = cx.debug_bounds("usage-row").unwrap();
    cx.simulate_click(row.center(), Modifiers::none());
    t.draw(cx);
    check(
        [
            "usage-view-logo-claude",
            "usage-view-logo-codex",
            "usage-view-logo-antigravity",
        ],
        cx,
    );
    let refresh = cx.debug_bounds("usage-refresh").unwrap();
    cx.simulate_click(refresh.center(), Modifiers::none());
    t.wait_for(
        "manual refresh",
        |app| !app.usage.busy() && reads.load(Ordering::SeqCst) == 2,
        cx,
    );
    assert!(cx.debug_bounds("usage-view").is_some());
    cx.simulate_keystrokes("escape");
    t.app.update(cx, |app, cx| {
        app.conv_mut().provider.name = "codex".into();
        app.model_picker_open = true;
        cx.notify();
    });
    t.draw(cx);
    assert!(cx.debug_bounds("selected-logo-codex").is_some());
    check(
        [
            "picker-logo-claude",
            "picker-logo-codex",
            "picker-logo-antigravity",
        ],
        cx,
    );
    check(
        [
            "picker-tab-logo-claude",
            "picker-tab-logo-codex",
            "picker-tab-logo-antigravity",
        ],
        cx,
    );
    t.app.update_in(cx, |app, window, cx| {
        app.model_picker_open = false;
        app.toggle_settings(window, cx);
    });
    t.draw(cx);
    check(
        [
            "provider-logo-claude",
            "provider-logo-codex",
            "provider-logo-antigravity",
        ],
        cx,
    );
}
