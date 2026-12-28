//! `agentex -p` on Claude Code with a background task that ends without a
//! turn following (killed, or `claude` itself gone): it must stop waiting.
//! Runs the built CLI against a fake `claude`.

#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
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

/// Writes the fake to `script` and a config that uses it.
fn write_provider(dir: &Path, script: &Path, fake: &str) {
    std::fs::write(script, fake).unwrap();
    std::fs::set_permissions(script, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        dir.join("config/config.toml"),
        format!(
            "default = \"fake\"\n[providers.fake]\napi = \"claude-code\"\nbase_url = \"{}\"\nmodel = \"default\"\n",
            script.display()
        ),
    )
    .unwrap();
}

/// Starts `agentex -p go` in `dir`.
fn start(dir: &Path) -> Child {
    Command::new(env!("CARGO_BIN_EXE_agentex"))
        .args(["--mode", "bypass", "-p", "go"])
        .current_dir(dir)
        .env("AGENTEX_CONFIG_DIR", dir.join("config"))
        .env("AGENTEX_DATA_DIR", dir.join("data"))
        .env("AGENTEX_EGO_BROWSER", "")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

/// Runs `agentex -p go` on the fake and checks it exits within `limit`.
fn exits_by_itself(name: &str, ending: &str, limit: Duration) {
    let dir = temp(name);
    let script = dir.join("fake-claude");
    write_provider(&dir, &script, &fake_claude(ending));
    let mut child = start(&dir);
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

/// Claude Code lives on with its background shells, each in a session of its
/// own, when only its input closes (#481).
#[test]
fn ending_the_cli_stops_claude_and_its_servers_and_nothing_else() {
    ends_with_its_servers("servers", "");
}

#[test]
fn a_claude_that_ignores_sigterm_ends_with_the_cli_too() {
    ends_with_its_servers(
        "stubborn",
        "import signal\nsignal.signal(signal.SIGTERM, signal.SIG_IGN)\n",
    );
}

fn ends_with_its_servers(name: &str, first: &str) {
    let dir = temp(name);
    let script = dir.join("fake-claude");
    let fake = fake_claude("    pass").replacen(
        "for line in sys.stdin:",
        &(first.to_string()
            + r#"import subprocess
servers = [subprocess.Popen(["sh", "-c", "sleep 300; :"], start_new_session=True) for _ in range(2)]
with open("pids.tmp", "w") as f:
    f.write(" ".join(str(p) for p in [os.getpid()] + [s.pid for s in servers]))
os.rename("pids.tmp", "pids")
for line in sys.stdin:"#),
        1,
    ) + "servers[0].wait()\n";
    write_provider(&dir, &script, &fake);
    let mut bystander = Command::new("sleep").arg("300").spawn().unwrap();
    let mut child = start(&dir);
    let deadline = Instant::now() + Duration::from_secs(30);
    let pids = loop {
        if let Ok(pids) = std::fs::read_to_string(dir.join("pids")) {
            break pids;
        }
        assert!(Instant::now() < deadline, "claude did not start");
        std::thread::sleep(Duration::from_millis(50));
    };
    let pids: Vec<&str> = pids.split(' ').collect();
    let alive = |pid: &str| {
        let probe = Command::new("kill")
            .args(["-0", pid])
            .stderr(Stdio::null())
            .status();
        probe.unwrap().success()
    };
    assert!(pids.iter().all(|p| alive(p)), "{pids:?}");
    let id = child.id().to_string();
    Command::new("kill").arg(&id).status().unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(143));
    let deadline = Instant::now() + Duration::from_secs(5);
    while pids.iter().any(|p| alive(p)) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let left: Vec<_> = pids.iter().filter(|p| alive(p)).collect();
    for pid in &left {
        let group = format!("-{pid}");
        let _ = Command::new("kill").args(["-KILL", "--", &group]).status();
    }
    let untouched = bystander.try_wait().unwrap().is_none();
    let _ = bystander.kill();
    let _ = bystander.wait();
    assert!(left.is_empty(), "outlived the CLI: {left:?} of {pids:?}");
    assert!(untouched, "a process of someone else's was stopped");
    let _ = std::fs::remove_dir_all(&dir);
}
