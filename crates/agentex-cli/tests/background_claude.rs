//! `agentex -p` on Claude Code with a background task that ends without a
//! turn following (killed, or `claude` itself gone): it must stop waiting.
//! Runs the built CLI against a fake `claude`.

#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// A `claude` that answers every prompt (echoing it) and starts a task;
/// one second later `ending` happens.
fn fake_claude(ending: &str) -> String {
    format!(
        r#"#!/usr/bin/env python3
import json, sys, threading, time, os
def out(o):
    sys.stdout.write(json.dumps(o) + "\n"); sys.stdout.flush()
def ends():
    time.sleep(1)
{ending}
for line in sys.stdin:
    m = json.loads(line)
    if m["type"] == "control_request":
        out({{"type": "control_response", "response": {{"subtype": "success", "request_id": m["request_id"], "response": {{}}}}}}); continue
    if m["type"] != "user": continue
    out({{"type": "system", "subtype": "init", "session_id": "cc-1"}})
    out({{"type": "user", "uuid": m.get("uuid"), "isReplay": True, "parent_tool_use_id": None, "message": m["message"]}})
    out({{"type": "system", "subtype": "task_started", "task_id": "b1", "description": "server", "task_type": "local_bash"}})
    out({{"type": "assistant", "parent_tool_use_id": None, "message": {{"content": [{{"type": "text", "text": "started"}}]}}}})
    out({{"type": "result", "subtype": "success", "is_error": False, "result": "done", "usage": {{}}}})
    threading.Thread(target=ends).start()
"#
    )
}

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("agentex-cli-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("config")).unwrap();
    dir
}

/// Runs `agentex -p go` on the fake and checks it exits within `limit`.
fn exits_by_itself(name: &str, ending: &str, limit: Duration) {
    let dir = temp(name);
    let script = dir.join("fake-claude");
    std::fs::write(&script, fake_claude(ending)).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        dir.join("config/config.toml"),
        format!(
            "default = \"fake\"\n[providers.fake]\napi = \"claude-code\"\nbase_url = \"{}\"\nmodel = \"default\"\n",
            script.display()
        ),
    )
    .unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_agentex"))
        .args(["--mode", "bypass", "-p", "go"])
        .current_dir(&dir)
        .env("AGENTEX_CONFIG_DIR", dir.join("config"))
        .env("AGENTEX_DATA_DIR", dir.join("data"))
        .env("AGENTEX_EGO_BROWSER", "")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let start = Instant::now();
    loop {
        if child.try_wait().unwrap().is_some() {
            break;
        }
        if start.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            panic!("-p still waiting after {limit:?}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    // It waited for the task to end, though.
    assert!(start.elapsed() > Duration::from_millis(900), "did not wait");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_task_killed_between_turns_ends_the_wait() {
    exits_by_itself(
        "killed",
        r#"    out({"type": "system", "subtype": "task_updated", "task_id": "b1", "patch": {"status": "killed"}})
    out({"type": "system", "subtype": "task_notification", "task_id": "b1", "status": "stopped", "summary": "x"})
    out({"type": "system", "subtype": "background_tasks_changed", "tasks": []})"#,
        Duration::from_secs(8),
    );
}

#[test]
fn a_task_dropped_from_the_list_ends_the_wait() {
    exits_by_itself(
        "dropped",
        r#"    out({"type": "system", "subtype": "background_tasks_changed", "tasks": []})"#,
        Duration::from_secs(8),
    );
}

#[test]
fn claude_dying_between_turns_ends_the_wait() {
    exits_by_itself("died", "    os._exit(1)", Duration::from_secs(8));
}
