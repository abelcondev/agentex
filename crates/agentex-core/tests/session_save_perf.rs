//! Opt-in release benchmark for `Agent::to_session`, `Agent::save`, and `Session::save`.
//!
//! Run with:
//!   cargo test --locked --release -p agentex-core --test session_save_perf -- --ignored --nocapture --test-threads=1

use std::alloc::{GlobalAlloc, Layout, System};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use agentex_core::checkpoint::{Before, Checkpoint, FileSnapshot};
use agentex_core::config::{ApiKind, ProviderConfig};
use agentex_core::message::{Block, Message, Role};
use agentex_core::{Agent, Session};

struct CountingAlloc;

static COUNTING: AtomicBool = AtomicBool::new(false);
static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);
static ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if COUNTING.load(Ordering::Relaxed) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if COUNTING.load(Ordering::Relaxed) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(new_size, Ordering::Relaxed);
        }
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

fn measure_allocs<R>(f: impl FnOnce() -> R) -> (R, usize, usize) {
    ALLOC_COUNT.store(0, Ordering::SeqCst);
    ALLOC_BYTES.store(0, Ordering::SeqCst);
    COUNTING.store(true, Ordering::SeqCst);
    let out = f();
    COUNTING.store(false, Ordering::SeqCst);
    (
        out,
        ALLOC_COUNT.load(Ordering::SeqCst),
        ALLOC_BYTES.load(Ordering::SeqCst),
    )
}

fn median_us(mut samples: Vec<Duration>) -> f64 {
    samples.sort_unstable();
    samples[samples.len() / 2].as_secs_f64() * 1e6
}

fn build_agent(pairs: usize, checkpoints: usize, file_bytes: usize) -> Agent {
    let provider = ProviderConfig::new("mock", ApiKind::Openai, "http://127.0.0.1:1", "m");
    let answer = "A synthetic **markdown** answer with `code`. ".repeat(12);
    let mut history = Vec::with_capacity(pairs * 2);
    for i in 0..pairs {
        history.push(Message::user_text(format!("Explain example {i}")));
        history.push(Message {
            role: Role::Assistant,
            content: vec![Block::Text {
                text: answer.clone(),
            }],
        });
    }
    let mut cps = Vec::with_capacity(checkpoints);
    let file_content = "fn line() { println!(\"hello world\"); }\n".repeat(file_bytes / 39 + 1);
    for i in 0..checkpoints {
        let prompt = format!("Prompt {i}");
        let mut cp = Checkpoint::new((i + 1) as u32, &prompt, i * 2);
        cp.files.push(FileSnapshot {
            path: PathBuf::from(format!("/tmp/agentex-save-bench/src/mod_{i}.rs")),
            before: Before::Content(file_content[..file_bytes].to_string()),
        });
        cp.untracked.push(format!("bash: cargo test #{i}"));
        cps.push(cp);
    }
    let session = Session {
        id: agentex_core::session::new_id(),
        cwd: PathBuf::from("/tmp/agentex-save-bench"),
        title: String::new(),
        custom_title: None,
        provider: "mock".into(),
        model: "m".into(),
        effort: None,
        mode: agentex_core::Mode::Default,
        pre_plan_mode: None,
        created_at: 1_750_000_000_000,
        updated_at: 1_750_000_000_000,
        usage: Default::default(),
        history,
        checkpoints: cps,
        rewind_notices: vec![],
        todos: vec![],
        engine_session: None,
    };
    Agent::resume(session, provider)
}

fn bench_case(label: &str, pairs: usize, checkpoints: usize, file_bytes: usize) {
    let agent = build_agent(pairs, checkpoints, file_bytes);
    let session = agent.to_session();
    let json_len = serde_json::to_vec(&session).unwrap().len();

    // Warm up
    agent.save().unwrap();
    session.save().unwrap();

    let (_, to_session_allocs, to_session_bytes) = measure_allocs(|| agent.to_session());
    let (_, agent_save_allocs, agent_save_bytes) = measure_allocs(|| agent.save().unwrap());
    let (_, session_save_allocs, session_save_bytes) = measure_allocs(|| session.save().unwrap());

    let mut to_session_times = Vec::with_capacity(21);
    let mut agent_save_times = Vec::with_capacity(21);
    let mut session_save_times = Vec::with_capacity(21);
    for _ in 0..21 {
        let t0 = Instant::now();
        std::hint::black_box(agent.to_session());
        to_session_times.push(t0.elapsed());

        let t1 = Instant::now();
        agent.save().unwrap();
        agent_save_times.push(t1.elapsed());

        let t2 = Instant::now();
        session.save().unwrap();
        session_save_times.push(t2.elapsed());
    }

    println!(
        "PERF {label} (json={json_len} B):\n  to_session:   {:8.2} us | {:6} allocs | {:9} B\n  agent.save:   {:8.2} us | {:6} allocs | {:9} B\n  session.save: {:8.2} us | {:6} allocs | {:9} B",
        median_us(to_session_times),
        to_session_allocs,
        to_session_bytes,
        median_us(agent_save_times),
        agent_save_allocs,
        agent_save_bytes,
        median_us(session_save_times),
        session_save_allocs,
        session_save_bytes,
    );
}

#[test]
#[ignore = "opt-in performance benchmark"]
fn profile_session_saves() {
    let tmp = std::env::temp_dir().join(format!(
        "agentex-save-perf-{}",
        agentex_core::session::new_id()
    ));
    std::fs::create_dir_all(&tmp).unwrap();
    // SAFETY: single-threaded benchmark test.
    unsafe { std::env::set_var("AGENTEX_DATA_DIR", &tmp) };

    bench_case("small (20 pairs, 0 ckpt)", 20, 0, 0);
    bench_case("medium (100 pairs, 20 ckpt x 16 KiB)", 100, 20, 16 * 1024);
    bench_case("large (200 pairs, 40 ckpt x 64 KiB)", 200, 40, 64 * 1024);

    let _ = std::fs::remove_dir_all(&tmp);
}
