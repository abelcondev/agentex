//! CLI tests for Full access as the only permission mode (#497):
//! - `--mode` (and `--mode=...`) are explicitly rejected with a non-zero exit
//!   before running any prompt or widening permissions silently in scripts.
//! - Legacy `default_mode` in `config.toml` prints a migration notice to stderr
//!   and removes the obsolete key cleanly.
//! - Resuming a legacy session JSON prints a migration notice to stderr while
//!   preserving the conversation history.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::Command;

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("agentex-cli-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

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

fn mock_ok_provider() -> (String, std::sync::mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for mut sock in listener.incoming().flatten() {
            let body = read_request(&mut sock);
            let _ = tx.send(body);
            let sse = concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2}}\n\n",
                "data: [DONE]\n\n",
            );
            let head =
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
            let _ = sock.write_all(head.as_bytes());
            let _ = sock.write_all(sse.as_bytes());
        }
    });
    (url, rx)
}

#[test]
fn cli_rejects_mode_flag_explicitly() {
    let dir = temp("reject-mode");
    let bin = env!("CARGO_BIN_EXE_agentex");
    for args in [
        &["--mode", "ask", "-p", "hi"][..],
        &["--mode", "edits", "-p", "hi"][..],
        &["--mode", "plan", "-p", "hi"][..],
        &["--mode", "bypass", "-p", "hi"][..],
        &["--mode=ask", "-p", "hi"][..],
        &["--mode"][..],
    ] {
        let out = Command::new(bin)
            .args(args)
            .env("AGENTEX_CONFIG_DIR", dir.join("cfg"))
            .env("AGENTEX_DATA_DIR", dir.join("data"))
            .output()
            .unwrap();
        assert!(
            !out.status.success(),
            "expected failure for {args:?}, got success"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("--mode") && stderr.contains("Full access"),
            "unexpected stderr for {args:?}: {stderr}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_migrates_legacy_config_and_session_with_visible_notices() {
    let dir = temp("migrate");
    let cfg_dir = dir.join("cfg");
    let data_dir = dir.join("data");
    let work_dir = dir.join("work");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::create_dir_all(data_dir.join("sessions")).unwrap();
    std::fs::create_dir_all(&work_dir).unwrap();

    let (url, seen) = mock_ok_provider();
    let cfg_path = cfg_dir.join("config.toml");
    std::fs::write(
        &cfg_path,
        format!(
            "default = \"mock\"\ndefault_mode = \"ask\"\n\n\
             [providers.mock]\napi = \"openai\"\nbase_url = \"{url}\"\nmodel = \"m\"\napi_key_env = [\"AGENTEX_MOCK_KEY\"]\n"
        ),
    )
    .unwrap();

    let session_id = "legacy-cli-plan";
    let session_path = data_dir.join("sessions").join(format!("{session_id}.json"));
    let cwd_json = work_dir.display().to_string().replace('\\', "\\\\");
    let legacy = format!(
        r#"{{
  "id": "{session_id}",
  "cwd": "{cwd_json}",
  "title": "Old plan chat",
  "provider": "mock",
  "model": "m",
  "mode": "plan",
  "pre_plan_mode": "default",
  "created_at": 1750000000000,
  "updated_at": 1750000000001,
  "history": [
    {{ "role": "user", "content": [{{ "type": "text", "text": "remember secret-42" }}] }},
    {{ "role": "assistant", "content": [{{ "type": "text", "text": "noted secret-42" }}] }}
  ]
}}"#
    );
    std::fs::write(&session_path, legacy).unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_agentex"))
        .args(["--resume", session_id, "-p", "continue"])
        .current_dir(&work_dir)
        .env("AGENTEX_CONFIG_DIR", &cfg_dir)
        .env("AGENTEX_DATA_DIR", &data_dir)
        .env("AGENTEX_EGO_BROWSER", "")
        .env("AGENTEX_MOCK_KEY", "k")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "cli failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("default_mode") && stderr.contains("Ask before changes"),
        "expected config migration notice in stderr: {stderr}"
    );
    assert!(
        stderr.contains("migrated from Plan mode to Full access"),
        "expected session migration notice in stderr: {stderr}"
    );
    // Preserved history reached the model, along with Full access + legacy plan ended.
    let req = seen
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("provider request");
    assert!(
        req.contains("remember secret-42") && req.contains("noted secret-42"),
        "{req}"
    );
    assert!(
        req.contains("Full access is on") && req.contains("Plan mode is no longer active"),
        "{req}"
    );
    // Config's obsolete default_mode was cleared so future runs don't repeat the config notice.
    let cfg_after = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(!cfg_after.contains("default_mode"), "{cfg_after}");

    // A second run on the now-migrated session emits neither migration notice.
    let out2 = Command::new(env!("CARGO_BIN_EXE_agentex"))
        .args(["--resume", session_id, "-p", "again"])
        .current_dir(&work_dir)
        .env("AGENTEX_CONFIG_DIR", &cfg_dir)
        .env("AGENTEX_DATA_DIR", &data_dir)
        .env("AGENTEX_EGO_BROWSER", "")
        .env("AGENTEX_MOCK_KEY", "k")
        .output()
        .unwrap();
    assert!(out2.status.success());
    let stderr2 = String::from_utf8_lossy(&out2.stderr);
    assert!(!stderr2.contains("default_mode"), "{stderr2}");
    assert!(!stderr2.contains("migrated from"), "{stderr2}");

    let _ = std::fs::remove_dir_all(&dir);
}
