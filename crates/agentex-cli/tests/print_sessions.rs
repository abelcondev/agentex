//! `agentex -p` waits for the sessions it started with create_session
//! before exiting, and reports what they spent. Runs the built CLI against
//! a mock OpenAI-compatible provider.

#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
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

/// The orchestrator (it has the create_session tool) creates a session and
/// says "started"; the created session (no session tools) answers "child
/// done" after `delay`.
fn mock_provider(delay: Duration) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut sock in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let body = read_request(&mut sock);
                let reply = if !body.contains("\"create_session\"") {
                    std::thread::sleep(delay);
                    sse(r#"{"content":"child done"}"#, "stop")
                } else if body.contains("\"tool_call_id\"") {
                    sse(r#"{"content":"started"}"#, "stop")
                } else {
                    sse(
                        r#"{"tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":"create_session","arguments":"{\"prompt\":\"child task\"}"}}]}"#,
                        "tool_calls",
                    )
                };
                let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
                let _ = sock.write_all(head.as_bytes());
                let _ = sock.write_all(reply.as_bytes());
            });
        }
    });
    url
}

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("agentex-cli-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn print_mode_waits_for_created_sessions() {
    let dir = temp("print-sessions");
    let delay = Duration::from_secs(2);
    let url = mock_provider(delay);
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
        .env("AGENTEX_MOCK_KEY", "k")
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
    let mut out = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut out)
        .unwrap();
    assert!(status.success(), "{out}");
    assert!(out.contains("started"), "{out}");
    assert!(
        start.elapsed() >= delay,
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
