//! Shared by the pipeline tests: a mock OpenAI-compatible provider, the
//! agentex binary and git.

#![allow(dead_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

pub fn sse(delta: &str, finish: &str) -> String {
    format!(
        "data: {{\"choices\":[{{\"index\":0,\"delta\":{delta},\"finish_reason\":null}}]}}\n\n\
         data: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"{finish}\"}}]}}\n\n\
         data: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":1000,\"completion_tokens\":50,\"prompt_cache_hit_tokens\":800}}}}\n\n\
         data: [DONE]\n\n"
    )
}

pub fn read_body(sock: &mut TcpStream) -> String {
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

/// Asks for one bash call running `command`, then answers once it has a
/// tool result.
pub fn mock_provider_running(command: &str) -> String {
    mock_provider_recording(command).0
}

/// [`mock_provider_running`], keeping every request body.
pub fn mock_provider_recording(command: &str) -> (String, Arc<Mutex<Vec<String>>>) {
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let kept = bodies.clone();
    let call = serde_json::json!({"tool_calls": [{"index": 0, "id": "c1", "type": "function",
        "function": {"name": "bash", "arguments": serde_json::json!({"command": command}).to_string()}}]})
    .to_string();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut sock in listener.incoming().flatten() {
            let body = read_body(&mut sock);
            kept.lock().unwrap().push(body.clone());
            let reply = if body.contains("\"role\":\"tool\"") {
                sse(
                    r#"{"content":"Done. The setting is AGENTEX_DATA_DIR."}"#,
                    "stop",
                )
            } else {
                sse(&call, "tool_calls")
            };
            let head =
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
            let _ = sock.write_all(head.as_bytes());
            let _ = sock.write_all(reply.as_bytes());
        }
    });
    (url, bodies)
}

pub fn agentex_bin() -> Option<PathBuf> {
    // The test runs from target/<profile>/deps/ or, with cargo's newer
    // layout, deeper under target/<profile>/build/: the first ancestor
    // holding the binary.
    let exe = std::env::current_exe().ok()?;
    exe.ancestors()
        .skip(1)
        .take(6)
        .map(|dir| dir.join("agentex"))
        .find(|bin| bin.is_file())
}

pub fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .output()
        .unwrap()
        .status
        .success();
    assert!(ok, "git {args:?}");
}

/// The mock of the task pipeline test: writes `fixed` to out.txt.
pub fn mock_provider() -> String {
    mock_provider_running("echo fixed > out.txt")
}

/// HEAD of `dir`.
pub fn head(dir: &Path) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}
