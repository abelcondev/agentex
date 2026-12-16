//! Opt-in release measurements. See docs/performance.md.
use super::{
    AgentEvent, AgentexApp, Block, Item, Look, Message, Mode, Role, Session, session, transcript,
};
use gpui_kit::TestAppContext;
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
        app.read_with(cx, |app, _| assert_eq!(app.conv.session_id, id));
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
            assert_eq!(app.conv.session_id, id);
            app.conv.running = true;
            tokens.push(app.conv.token);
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
            assert_eq!(app.parked.len(), 9);
            for items in std::iter::once(&app.conv.items).chain(app.parked.iter().map(|c| &c.items))
            {
                let Some(Item::Assistant { text, .. }) = items.last() else {
                    panic!("missing delta")
                };
                assert!(text.ends_with(&"x".repeat(round * 100)));
            }
        });
        cx.run_until_parked();
    }
    report("burst 10x100", bursts, 1);
}
