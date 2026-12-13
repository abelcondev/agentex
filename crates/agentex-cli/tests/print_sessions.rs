//! `agentex -p` waits for the sessions it started with create_session
//! before exiting, and reports what they spent. Runs the built CLI against
//! a mock OpenAI-compatible provider.

#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn sse(delta: &str, finish: &str) -> String {
    format!(
        "data: {{\"choices\":[{{\"index\":0,\"delta\":{delta},\"finish_reason\":null}}]}}\n\n\
         data: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"{finish}\"}}]}}\n\n\
         data: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":10,\"completion_tokens\":5}}}}\n\n\
         data: [DONE]\n\n"
    )
}

/// Reads one HTTP request and returns its body.
fn read_request(sock: &mut TcpStream) -> String {
    let mut reader = BufReader::new(sock);
    let mut length = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
            break;
        }
        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0; length];
    let _ = reader.read_exact(&mut body);
    String::from_utf8_lossy(&body).into_owned()
}

/// One create_session call, without isolation.
const CREATE_ONE: &str = r#"{"tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":"create_session","arguments":"{\"prompt\":\"child task\"}"}}]}"#;

/// Two calls at once: one session in the same folder, one in a worktree.
const CREATE_TWO: &str = r#"{"tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":"create_session","arguments":"{\"prompt\":\"child task\"}"}},{"index":1,"id":"c2","type":"function","function":{"name":"create_session","arguments":"{\"prompt\":\"isolated task\",\"isolation\":\"worktree\"}"}}]}"#;

/// The orchestrator (it has the create_session tool) makes `calls`, then
/// says "started"; the created sessions (no session tools) answer "child
/// done" after `delay`. Every request body is kept.
fn mock_provider(delay: Duration, calls: &'static str) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let kept = bodies.clone();
    std::thread::spawn(move || {
        for mut sock in listener.incoming().flatten() {
            let kept = kept.clone();
            std::thread::spawn(move || {
                let body = read_request(&mut sock);
                kept.lock().unwrap().push(body.clone());
                let reply = if !body.contains("\"create_session\"") {
                    std::thread::sleep(delay);
                    sse(r#"{"content":"child done"}"#, "stop")
                } else if body.contains("\"tool_call_id\"") {
                    sse(r#"{"content":"started"}"#, "stop")
                } else {
                    sse(calls, "tool_calls")
                };
                let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
                let _ = sock.write_all(head.as_bytes());
                let _ = sock.write_all(reply.as_bytes());
            });
        }
    });
    (url, bodies)
}

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("agentex-cli-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::canonicalize(&dir).unwrap()
}

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .args(args)
        .current_dir(dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success();
    assert!(ok, "git {args:?}");
}

/// Runs `agentex --mode bypass -p PROMPT` in `dir/work` against `url`, with
/// `env`, until it exits: its output and how long it took.
fn run(dir: &Path, url: &str, env: &[(&str, &str)]) -> (String, Duration) {
    std::fs::create_dir_all(dir.join("config")).unwrap();
    std::fs::create_dir_all(dir.join("work")).unwrap();
    std::fs::write(
        dir.join("config/config.toml"),
        format!(
            "default = \"mock\"\n[providers.mock]\napi = \"openai\"\nbase_url = \"{url}\"\nmodel = \"m\"\napi_key_env = [\"AGENTEX_MOCK_KEY\"]\n"
        ),
    )
    .unwrap();
    let start = Instant::now();
    let mut child = Command::new(env!("CARGO_BIN_EXE_agentex"))
        .args(["--mode", "bypass", "-p", "start a session"])
        .current_dir(dir.join("work"))
        .env("AGENTEX_CONFIG_DIR", dir.join("config"))
        .env("AGENTEX_DATA_DIR", dir.join("data"))
        .env("AGENTEX_WORKTREES_DIR", dir.join("worktrees"))
        .env("AGENTEX_MOCK_KEY", "k")
        .env_remove("AGENTEX_BOARD")
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if start.elapsed() > Duration::from_secs(60) {
            let _ = child.kill();
            panic!("-p still running after 60s");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let elapsed = start.elapsed();
    let mut out = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut out)
        .unwrap();
    assert!(status.success(), "{out}");
    (out, elapsed)
}

#[test]
fn print_mode_waits_for_created_sessions() {
    let dir = temp("print-sessions");
    let delay = Duration::from_secs(2);
    let (url, _) = mock_provider(delay, CREATE_ONE);
    let (out, elapsed) = run(&dir, &url, &[]);
    assert!(out.contains("started"), "{out}");
    assert!(
        elapsed >= delay,
        "-p exited before the created session answered: {out}"
    );
    // The created session's own turn ran to its end and was saved.
    let saved: Vec<String> = std::fs::read_dir(dir.join("data/sessions"))
        .unwrap()
        .flatten()
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .collect();
    assert!(
        saved.iter().any(|s| s.contains("child done")),
        "the created session was cut off"
    );
    // One request of the created session: 10 in, 5 out.
    assert!(
        out.contains("[sessions it ran: tokens in 10 (cached 0) · out 5]"),
        "{out}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

const BOARD: &str = "Coordination board:";
const ORCHESTRATOR: &str = "Coordination board: the sessions you create";
const TASK: &str = "This session is a task";

/// With the board on, a created session gets the board's line in its
/// context, once, whether it is a task session (in its task section) or
/// not; the orchestrator gets its own line once, in the first
/// create_session result. With it off, nobody does.
#[test]
fn created_sessions_and_their_orchestrator_get_the_board_once() {
    if Command::new("sqlite3").arg("-version").output().is_err() {
        return;
    }
    for board in ["on", "off"] {
        let dir = temp(&format!("board-{board}"));
        std::fs::create_dir_all(dir.join("work")).unwrap();
        let work = dir.join("work");
        git(&work, &["init", "-q", "-b", "main"]);
        std::fs::write(work.join("a.txt"), "a").unwrap();
        git(&work, &["add", "."]);
        git(
            &work,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-qm",
                "a",
            ],
        );
        let (url, bodies) = mock_provider(Duration::ZERO, CREATE_TWO);
        let (out, _) = run(&dir, &url, &[("AGENTEX_BOARD", board)]);
        let bodies = bodies.lock().unwrap().clone();
        let children: Vec<&String> = bodies
            .iter()
            .filter(|b| !b.contains("\"create_session\""))
            .collect();
        assert_eq!(children.len(), 2, "{out}");
        let task = children.iter().find(|b| b.contains(TASK)).expect("a task");
        let plain = children.iter().find(|b| !b.contains(TASK)).expect("plain");
        let results = bodies
            .iter()
            .find(|b| b.contains("\"create_session\"") && b.contains("\"tool_call_id\""))
            .expect("the orchestrator's second request");
        if board == "on" {
            assert_eq!(task.matches(BOARD).count(), 1, "{task}");
            assert_eq!(plain.matches(BOARD).count(), 1, "{plain}");
            assert_eq!(results.matches(ORCHESTRATOR).count(), 1, "{results}");
            assert!(dir.join("work/.git/agentex/board.db").exists());
        } else {
            for b in &bodies {
                assert!(!b.contains(BOARD), "{b}");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
