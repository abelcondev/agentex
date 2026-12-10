//! The whole pipeline with the real `agentex` binary against a mock
//! OpenAI-compatible provider: worktree, data and config copies, the run,
//! the session's stats, the check and the database row.
//!
//! Needs `target/<profile>/agentex` (built by a workspace `cargo build` or
//! `cargo test`); skipped when it is missing.

#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;

use agentex_eval::{db, run};

fn sse(delta: &str, finish: &str) -> String {
    format!(
        "data: {{\"choices\":[{{\"index\":0,\"delta\":{delta},\"finish_reason\":null}}]}}\n\n\
         data: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"{finish}\"}}]}}\n\n\
         data: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":1000,\"completion_tokens\":50,\"prompt_cache_hit_tokens\":800}}}}\n\n\
         data: [DONE]\n\n"
    )
}

fn read_body(sock: &mut TcpStream) -> String {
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

/// Asks for one bash call, then answers once it has a tool result.
fn mock_provider() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut sock in listener.incoming().flatten() {
            let body = read_body(&mut sock);
            let reply = if body.contains("\"role\":\"tool\"") {
                sse(
                    r#"{"content":"Done. The setting is AGENTEX_DATA_DIR."}"#,
                    "stop",
                )
            } else {
                sse(
                    r#"{"tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":"bash","arguments":"{\"command\":\"echo fixed > out.txt\"}"}}]}"#,
                    "tool_calls",
                )
            };
            let head =
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
            let _ = sock.write_all(head.as_bytes());
            let _ = sock.write_all(reply.as_bytes());
        }
    });
    url
}

fn agentex_bin() -> Option<PathBuf> {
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

fn git(dir: &Path, args: &[&str]) {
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

#[test]
fn runs_a_task_end_to_end_with_a_mock_provider() {
    let Some(agentex) = agentex_bin() else {
        eprintln!("skipped: no agentex binary next to the test (cargo build -p agentex-cli)");
        return;
    };
    let root = std::env::temp_dir().join(format!("agentex-eval-pipeline-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    std::fs::write(repo.join("README"), "hi\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    let out = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    let commit = String::from_utf8_lossy(&out.stdout).trim().to_string();

    let evals = root.join("evals");
    std::fs::create_dir_all(&evals).unwrap();
    std::fs::write(
        evals.join("tasks.toml"),
        format!(
            r#"commit = "{commit}"
prompt_prefix = "Disposable worktree."
[prices.m]
input = 1.0
cache_read = 0.1
output = 2.0
[[task]]
id = "write-file"
kind = "feature"
setup = "echo prepared > prepared.txt"
prompt = "Write fixed to out.txt"
check = "grep -q fixed out.txt && grep -q prepared prepared.txt && [ \"$(git rev-parse HEAD)\" = \"$EVAL_BASE\" ] && grep -q AGENTEX_DATA_DIR \"$EVAL_ANSWER\""
[[task]]
id = "always-fails"
kind = "bug"
prompt = "Write fixed to out.txt"
check = "test -f never.txt"
"#
        ),
    )
    .unwrap();

    let data = root.join("data-source");
    std::fs::create_dir_all(data.join("sessions")).unwrap();
    std::fs::write(data.join("sessions/old.json"), "{not a session").unwrap();
    std::fs::write(data.join("marker"), "copied").unwrap();
    let config = root.join("config-source");
    std::fs::create_dir_all(&config).unwrap();
    let url = mock_provider();
    std::fs::write(
        config.join("config.toml"),
        format!(
            "default = \"mock\"\n[providers.mock]\napi = \"openai\"\nbase_url = \"{url}\"\nmodel = \"m\"\napi_key_cmd = \"echo k\"\n\n[agents.Explore]\nmodel = \"claude-code/haiku\"\n"
        ),
    )
    .unwrap();

    let opts = run::RunOptions {
        tasks_file: evals.join("tasks.toml"),
        only: vec![],
        provider: "mock".into(),
        model: None,
        label: "test".into(),
        note: Some("pipeline test".into()),
        repeat: 1,
        agentex,
        harness_rev: Some("rev1".into()),
        repo: repo.clone(),
        db: root.join("evals.sqlite"),
        data_source: Some(data.clone()),
        config_source: config,
        keep_agent_models: false,
        work: root.join("work"),
        keep: true,
    };
    let results = run::run(&opts).unwrap();
    assert_eq!(results.len(), 2);
    let ok = &results[0];
    let dir = Path::new(&ok.run_dir);
    let log = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap_or_default();
    assert!(
        ok.success,
        "{ok:?}\nagent:\n{}\ncheck:\n{}",
        log("agent.log"),
        log("check.log")
    );
    assert_eq!(ok.status, "ok");
    assert_eq!(ok.engine, "agentex");
    assert_eq!(ok.model, "m");
    assert_eq!(ok.harness_rev, "rev1");
    assert_eq!(ok.task_commit, commit);
    assert_eq!(ok.tool_calls, 1);
    assert_eq!(ok.subagents, 0);
    assert_eq!(ok.output_tokens, 100);
    assert_eq!(ok.cache_read_tokens, 1600);
    assert_eq!(ok.input_tokens, 400);
    assert_eq!(ok.cache_hit_rate, Some(0.8));
    assert!((ok.cost_usd.unwrap() - (400.0 + 160.0 + 200.0) / 1e6).abs() < 1e-12);
    // The run got copies, and the original data dir has no new session.
    assert_eq!(log("data/marker"), "copied");
    assert!(!log("config/config.toml").contains("claude-code/haiku"));
    assert_eq!(std::fs::read_dir(data.join("sessions")).unwrap().count(), 1);
    assert!(dir.join("session.json").exists());

    let failed = &results[1];
    assert!(!failed.success);
    assert_eq!(failed.status, "failed");

    let conn = db::open(&opts.db).unwrap();
    let text = db::report(&conn, "test", "test").unwrap();
    assert!(text.contains("write-file"), "{text}");
    assert!(text.contains("1/1 → 1/1"), "{text}");

    // Remove the kept worktrees from the temp repo before deleting it all.
    for r in &results {
        let wt = Path::new(&r.run_dir).join("worktree");
        git(
            &repo,
            &["worktree", "remove", "--force", wt.to_str().unwrap()],
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}
