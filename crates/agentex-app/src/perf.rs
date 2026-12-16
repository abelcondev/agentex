//! Opt-in release measurements. See docs/performance.md.
use super::{
    AgentEvent, AgentexApp, Block, Item, Look, Message, Mode, Role, Session, session, transcript,
};
use gpui_kit::{
    AppContext as _, ScrollDelta, ScrollEvent, TestAppContext, component::text::TextViewState,
    point, px, size,
};
use std::hint::black_box;
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn seed(count: usize) -> PathBuf {
    let root = agentex_core::config::config_dir();
    assert_eq!(session::data_dir(), root.join(format!("data-{count}")));
    // Refuse to write into an existing store, even on a direct test invocation.
    std::fs::create_dir(session::data_dir()).unwrap();
    let cwd = root.join("project");
    std::fs::create_dir_all(&cwd).unwrap();
    let mut saved = Session {
        id: String::new(),
        cwd: cwd.clone(),
        title: String::new(),
        custom_title: None,
        provider: "mock".into(),
        model: "m".into(),
        effort: None,
        mode: Mode::Default,
        pre_plan_mode: None,
        created_at: 1_750_000_000_000,
        updated_at: 0,
        usage: Default::default(),
        history: (0..20)
            .flat_map(|i| {
                [
                    Message::user_text(format!("Explain example {i}")),
                    Message {
                        role: Role::Assistant,
                        content: vec![Block::Text {
                            text: "A synthetic **markdown** answer with `code`. ".repeat(12),
                        }],
                    },
                ]
            })
            .collect(),
        checkpoints: vec![],
        rewind_notices: vec![],
        todos: vec![],
        engine_session: None,
    };
    for i in 0..count {
        saved.id = format!("bench-{i:04}");
        saved.title = format!("Example {i}");
        saved.updated_at = saved.created_at + i as u64;
        saved.save().unwrap();
    }
    cwd
}

fn current_rss_kib() -> Option<u64> {
    let out = std::process::Command::new("ps")
        .args(["-p", &std::process::id().to_string(), "-o", "rss="])
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

fn report(name: &str, mut samples: Vec<Duration>, batch: u32) {
    samples.sort_unstable();
    let median = samples[samples.len() / 2].as_secs_f64() * 1e6 / f64::from(batch);
    println!("PERF {name} {median:.3} us");
}

#[gpui_kit::test]
#[ignore = "run scripts/perf.sh"]
fn baseline(cx: &mut TestAppContext) {
    let count: usize = std::env::var("AGENTEX_PERF_SIZE")
        .expect("run scripts/perf.sh")
        .parse()
        .unwrap();
    let cwd = seed(count);
    let list = || {
        let start = Instant::now();
        let sessions = black_box(session::list(None));
        let elapsed = start.elapsed();
        assert_eq!(sessions.len(), count);
        elapsed
    };
    report(&format!("list {count} cold"), vec![list()], 1);
    report(
        &format!("list {count} warm"),
        (0..11).map(|_| list()).collect(),
        1,
    );
    if count != 200 {
        return;
    }

    use transcript::Kind::*;
    for n in [50, 200, 1000, 5000] {
        let kinds: Vec<_> = [User, Thinking, Tool, Tool, Assistant]
            .into_iter()
            .cycle()
            .take(n)
            .collect();
        let samples = (0..11)
            .map(|_| {
                let start = Instant::now();
                for _ in 0..100 {
                    black_box(transcript::layout(black_box(&kinds), true));
                }
                start.elapsed()
            })
            .collect();
        report(&format!("layout {n}"), samples, 100);
    }

    cx.executor().allow_parking();
    let rt = tokio::runtime::Runtime::new().unwrap();
    cx.update(|cx| {
        gpui_kit::init(cx);
        cx.set_global(Look(Default::default()));
    });
    let (app, cx) = cx
        .add_window_view(|window, cx| AgentexApp::new(rt.handle().clone(), cwd, None, window, cx));
    cx.run_until_parked();
    let mut switches = vec![];
    for i in 0..12 {
        let id = format!("bench-{:04}", i % 2);
        let elapsed = app.update(cx, |app, cx| {
            let start = Instant::now();
            app.open_from_list(&id, cx);
            start.elapsed()
        });
        cx.run_until_parked();
        app.read_with(cx, |app, _| assert_eq!(app.conv().session_id, id));
        if i > 0 {
            switches.push(elapsed);
        }
    }
    report("switch request", switches, 1);

    // Keep nine running conversations parked behind the visible one.
    let mut tokens = vec![];
    for i in 0..10 {
        let id = format!("bench-{i:04}");
        app.update(cx, |app, cx| app.open_from_list(&id, cx));
        cx.run_until_parked();
        app.update(cx, |app, _| {
            assert_eq!(app.conv().session_id, id);
            app.conv_mut().running = true;
            tokens.push(app.conv_mut().token);
        });
    }
    cx.run_until_parked();
    let mut bursts = vec![];
    for round in 1..=11 {
        let events: Vec<_> = tokens
            .iter()
            .cycle()
            .take(1000)
            .map(|&token| (token, AgentEvent::TextDelta("x".into())))
            .collect();
        app.update(cx, |app, cx| {
            let start = Instant::now();
            for (token, event) in events {
                app.dispatch(token, event, cx);
            }
            bursts.push(start.elapsed());
            assert_eq!(app.conversations.len(), 10);
            for items in app.conversations().map(|c| &c.items) {
                let Some(Item::Assistant { text, .. }) = items.last() else {
                    panic!("missing delta")
                };
                assert!(text.ends_with(&"x".repeat(round * 100)));
            }
        });
        cx.run_until_parked();
    }
    report("burst 10x100", bursts, 1);

    // Run 4 rounds of 20 background chats (80 total) transitioning to idle,
    // measuring retained conversation handles and RSS after all chats settle.
    let mut round_tokens = tokens;
    for round in 0..4 {
        let start = if round == 0 { 10 } else { round * 20 };
        let end = (round + 1) * 20;
        for i in start..end {
            let id = format!("bench-{i:04}");
            app.update(cx, |app, cx| app.open_from_list(&id, cx));
            cx.run_until_parked();
            app.update(cx, |app, _| {
                assert_eq!(app.conv().session_id, id);
                app.conv_mut().running = true;
                round_tokens.push(app.conv().token);
            });
        }
        app.update(cx, |app, cx| app.open_from_list("bench-0199", cx));
        cx.run_until_parked();
        app.update(cx, |app, cx| {
            for token in round_tokens.drain(..) {
                app.dispatch(token, AgentEvent::TurnEnded, cx);
            }
        });
        cx.run_until_parked();
    }
    let idle_handles = app.read_with(cx, |app, _| app.conversations.len());
    let idle_rss_kib = current_rss_kib().unwrap_or(0);
    println!("PERF idle handles 80bg {idle_handles}");
    println!("PERF idle rss_kib 80bg {idle_rss_kib}");

    // 5,000-item mixed-height virtualized transcript: incremental sync, initial
    // frame, streaming delta frames, scroll frames, and peak RSS.
    cx.simulate_resize(size(px(900.), px(720.)));
    let token = app.update(cx, |app, cx| {
        let mut items = Vec::with_capacity(5000);
        for turn in 0..1000usize {
            items.push(Item::user(format!("Prompt for turn {turn}"), Vec::new()));
            items.push(Item::Thinking {
                text: format!("Thinking through step {turn}"),
                expanded: false,
            });
            for t in 0..2 {
                let out = format!("line 1\nline 2\nline 3\nok {turn}-{t}");
                items.push(Item::Tool {
                    id: format!("t-{turn}-{t}"),
                    name: if t == 0 { "read" } else { "bash" }.into(),
                    summary: format!("src/file_{turn}.rs"),
                    diff: Box::new(None),
                    output: Some((out.clone(), false)),
                    output_view: Box::new(Some((out, 4))),
                    output_expanded: false,
                    full_output: None,
                    output_total: None,
                    full_text: None,
                    full_shown_lines: None,
                    full_load_pending: false,
                    live: String::new(),
                    expanded: false,
                });
            }
            let md = if turn % 4 == 0 {
                format!(
                    "### Answer {turn}\n\n{}\n\n```rust\nfn example_{turn}() -> usize {{ {turn} }}\n```",
                    "A synthetic **markdown** paragraph with `code`. ".repeat(6)
                )
            } else {
                format!("Concise answer {turn} with `inline` code.")
            };
            let view = cx.new(|cx| TextViewState::markdown(&md, cx));
            items.push(Item::Assistant { view, text: md });
        }
        assert_eq!(items.len(), 5000);
        let token = {
            let conv = app.conv_mut();
            conv.items = items;
            conv.running = true;
            conv.transcript.invalidate_all();
            conv.token
        };
        app.sync_active_transcript();
        cx.notify();
        token
    });
    let initial_start = Instant::now();
    cx.run_until_parked();
    report(
        "transcript 5000 initial frame",
        vec![initial_start.elapsed()],
        1,
    );

    // Incremental cache sync cost on 5,000 items during a streaming delta.
    let inc_samples: Vec<_> = (0..11)
        .map(|_| {
            app.update(cx, |app, _| {
                let last = app.conv().items.len() - 1;
                let start = Instant::now();
                for _ in 0..100 {
                    let conv = app.conv_mut();
                    conv.transcript
                        .note_change(transcript::TranscriptChange::ItemChanged(last));
                    black_box(conv.transcript.sync(&conv.items, true));
                }
                start.elapsed()
            })
        })
        .collect();
    report("layout 5000 incremental delta", inc_samples, 100);

    // Streaming delta frame times on 5,000 items (while pinned at bottom).
    let mut stream_frames = Vec::with_capacity(11);
    for i in 0..11 {
        let start = Instant::now();
        app.update(cx, |app, cx| {
            app.dispatch(
                token,
                AgentEvent::TextDelta(format!(" streamed chunk {i}")),
                cx,
            );
        });
        cx.run_until_parked();
        stream_frames.push(start.elapsed());
    }
    report("transcript 5000 stream frame", stream_frames, 1);

    // Scroll frame times on 5,000 items.
    let center = app.read_with(cx, |app, _| app.scroll.viewport_bounds().center());
    let mut scroll_frames = Vec::with_capacity(11);
    for _ in 0..11 {
        let start = Instant::now();
        cx.simulate_event(ScrollEvent {
            position: center,
            delta: ScrollDelta::Pixels(point(px(0.), px(240.))),
            ..Default::default()
        });
        cx.run_until_parked();
        scroll_frames.push(start.elapsed());
    }
    report("transcript 5000 scroll frame", scroll_frames, 1);

    let peak_rss_mib = peak_rss_bytes() as f64 / (1024.0 * 1024.0);
    println!("PERF transcript 5000 peak rss {peak_rss_mib:.2} MiB");
}

fn peak_rss_bytes() -> u64 {
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
    if rc != 0 {
        return 0;
    }
    #[cfg(target_os = "macos")]
    {
        usage.ru_maxrss as u64
    }
    #[cfg(not(target_os = "macos"))]
    {
        (usage.ru_maxrss as u64) * 1024
    }
}
