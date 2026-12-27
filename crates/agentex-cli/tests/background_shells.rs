//! `agentex -p` with a background shell still running: Ctrl+C and SIGTERM
//! end it promptly and take the shell (its own process group) with them.
//! Runs the built CLI against a mock OpenAI-compatible provider.

#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

fn sse(deltas: &[String], finish: &str) -> String {
    let mut out = String::new();
    for d in deltas {
        out.push_str(&format!(
            "data: {{\"choices\":[{{\"index\":0,\"delta\":{d},\"finish_reason\":null}}]}}\n\n"
        ));
    }
    out.push_str(&format!(
        "data: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"{finish}\"}}]}}\n\n"
    ));
    out.push_str(
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}\n\n",
    );
    out.push_str("data: [DONE]\n\n");
    out
}

/// Reads one HTTP request (head and body) and drops it.
fn read_request(sock: &mut TcpStream) {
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
}

/// A provider that starts `sleep 300` in the background (its pid goes to
/// `pidfile`), then says "started".
fn mock_provider(pidfile: &Path) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let args = format!(
        r#"{{\"command\":\"echo $$ > {}; exec sleep 300\",\"run_in_background\":true}}"#,
        pidfile.display()
    );
    let replies = [
        sse(
            &[format!(
                r#"{{"tool_calls":[{{"index":0,"id":"p1","type":"function","function":{{"name":"bash","arguments":"{args}"}}}}]}}"#
            )],
            "tool_calls",
        ),
        sse(&[r#"{"content":"started"}"#.to_string()], "stop"),
    ];
    std::thread::spawn(move || {
        for (i, mut sock) in listener.incoming().flatten().enumerate() {
            read_request(&mut sock);
            let body = replies
                .get(i)
                .cloned()
                .unwrap_or_else(|| sse(&[r#"{"content":"ok"}"#.to_string()], "stop"));
            let head =
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
            let _ = sock.write_all(head.as_bytes());
            let _ = sock.write_all(body.as_bytes());
        }
    });
    url
}

fn alive(pid: &str) -> bool {
    Command::new("kill")
        .args(["-0", pid])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("agentex-cli-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Runs the CLI in -p mode until it prints "started", sends it `signal`,
/// and checks it exits promptly with `code` and the `sleep` is gone.
fn ends_on(signal: &str, code: i32) {
    let dir = temp(signal);
    let pidfile = dir.join("pid");
    let url = mock_provider(&pidfile);
    std::fs::create_dir_all(dir.join("config")).unwrap();
    std::fs::write(
        dir.join("config/config.toml"),
        format!(
            "default = \"mock\"\n[providers.mock]\napi = \"openai\"\nbase_url = \"{url}\"\nmodel = \"m\"\napi_key_env = [\"AGENTEX_MOCK_KEY\"]\n"
        ),
    )
    .unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_agentex"))
        .args(["--mode", "bypass", "-p", "go"])
        .current_dir(&dir)
        .env("AGENTEX_CONFIG_DIR", dir.join("config"))
        .env("AGENTEX_DATA_DIR", dir.join("data"))
        .env("AGENTEX_EGO_BROWSER", "")
        .env("AGENTEX_MOCK_KEY", "k")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let out = child.stdout.take().unwrap();
    let (tx, seen) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            if line.trim() == "started" {
                let _ = tx.send(());
            }
        }
    });
    seen.recv_timeout(Duration::from_secs(30)).expect("started");
    let pid = std::fs::read_to_string(&pidfile).expect("shell pid");
    let pid = pid.trim().to_string();
    assert!(alive(&pid), "the shell should run while -p waits");
    // It must be waiting, not exiting by itself.
    std::thread::sleep(Duration::from_millis(500));
    assert!(child.try_wait().unwrap().is_none(), "-p did not wait");

    let sent = Command::new("kill")
        .args([&format!("-{signal}"), &child.id().to_string()])
        .status()
        .unwrap();
    assert!(sent.success());
    let start = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if start.elapsed() > Duration::from_secs(5) {
            let _ = child.kill();
            let _ = Command::new("kill").args(["-KILL", &pid]).status();
            panic!("still running 5s after SIG{signal}");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(status.code(), Some(code));
    let gone = (0..40).any(|_| {
        std::thread::sleep(Duration::from_millis(50));
        !alive(&pid)
    });
    if !gone {
        let _ = Command::new("kill").args(["-KILL", &pid]).status();
    }
    assert!(gone, "the background shell outlived the CLI");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ctrl_c_while_waiting_stops_shells_and_exits() {
    ends_on("INT", 130);
}

#[test]
fn sigterm_kills_background_shells() {
    ends_on("TERM", 143);
}
