//! Arm e2 with the real `agentex` binary against a mock provider: one
//! orchestrator session starts a task session per ticket with
//! create_session, `-p` waits for them, and the runner finds each ticket's
//! branch from the session whose first prompt names it, then checks,
//! merges and sums every session's usage.
//!
//! Needs `target/<profile>/agentex`; skipped when it is missing.

#![cfg(unix)]

mod common;

use std::io::Write;
use std::net::TcpListener;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

use agentex_eval::{group, run};
use common::{agentex_bin, git, head, read_body, sse};

/// What each task session runs: a file named after its worktree, the same
/// line of shared.txt (so the second merge conflicts), a commit, a push.
const WORK: &str = r#"set -e
n=$(basename "$PWD")
printf '%s\n' "$n" > "$n.txt"
echo "$n" > shared.txt
git add -A
git -c user.name=a -c user.email=a@a commit -qm "$n"
git push -q -u origin HEAD
"#;

/// The orchestrator (the only one with create_session) starts a session
/// per ticket in a worktree and ends its turn; each created session runs
/// work.sh once and answers. Every request body is kept.
fn mock_orchestra() -> (String, Arc<Mutex<Vec<String>>>) {
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let kept = bodies.clone();
    let create = |i: u32, id: &str| {
        serde_json::json!({"index": i, "id": format!("c{i}"), "type": "function",
            "function": {"name": "create_session", "arguments": serde_json::json!({
                "prompt": format!("Ticket: {id}\n\nDo {id}."),
                "isolation": "worktree"
            }).to_string()}})
    };
    let creates = serde_json::json!({"tool_calls": [create(0, "a"), create(1, "b")]}).to_string();
    let bash = serde_json::json!({"tool_calls": [{"index": 0, "id": "b1", "type": "function",
        "function": {"name": "bash", "arguments": serde_json::json!({"command": "bash work.sh && cargo --version"}).to_string()}}]})
    .to_string();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut sock in listener.incoming().flatten() {
            let body = read_body(&mut sock);
            kept.lock().unwrap().push(body.clone());
            let orchestrator = body.contains("\"create_session\"");
            let answered = body.contains("\"role\":\"tool\"");
            let reply = match (orchestrator, answered) {
                (true, false) => sse(&creates, "tool_calls"),
                (true, true) => sse(r#"{"content":"Both sessions started."}"#, "stop"),
                (false, false) => sse(&bash, "tool_calls"),
                (false, true) => sse(r#"{"content":"Done, pushed."}"#, "stop"),
            };
            let head =
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
            let _ = sock.write_all(head.as_bytes());
            let _ = sock.write_all(reply.as_bytes());
        }
    });
    (url, bodies)
}

#[test]
fn runs_the_orchestrator_arm_end_to_end_with_a_mock_provider() {
    let Some(agentex) = agentex_bin() else {
        eprintln!("skipped: no agentex binary next to the test (cargo build -p agentex-cli)");
        return;
    };
    let root = std::env::temp_dir().join(format!("agentex-eval-e2-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    std::fs::write(repo.join("work.sh"), WORK).unwrap();
    std::fs::write(repo.join("shared.txt"), "base\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    let commit = head(&repo);

    let evals = root.join("evals");
    std::fs::create_dir_all(&evals).unwrap();
    let ticket = |id: &str| {
        format!(
            "[[group.ticket]]\nid = \"{id}\"\nprompt = \"Do {id}\"\ncheck = '''test -f \"$(basename \"$PWD\").txt\" && [ \"$(git rev-parse HEAD~1)\" = \"$EVAL_BASE\" ] && [ -n \"$(git ls-remote --heads origin \"$(git branch --show-current)\")\" ]'''\n"
        )
    };
    std::fs::write(
        evals.join("tasks.toml"),
        format!(
            r#"commit = "{commit}"
[prices.m]
input = 1.0
cache_read = 0.1
output = 2.0
[[group]]
id = "pair"
prompt_prefix = "Unattended."
merge_check = "test $(ls repo-*.txt | wc -l) -eq 2"
{}{}"#,
            ticket("a"),
            ticket("b")
        ),
    )
    .unwrap();

    let config = root.join("config-source");
    std::fs::create_dir_all(&config).unwrap();
    let (url, bodies) = mock_orchestra();
    std::fs::write(
        config.join("config.toml"),
        format!(
            "default = \"mock\"\n[providers.mock]\napi = \"openai\"\nbase_url = \"{url}\"\nmodel = \"m\"\napi_key_cmd = \"echo k\"\n"
        ),
    )
    .unwrap();

    let opts = run::RunOptions {
        tasks_file: evals.join("tasks.toml"),
        only: vec![],
        provider: "mock".into(),
        model: None,
        label: "pair-e2".into(),
        note: None,
        repeat: 1,
        agentex,
        harness_rev: Some("rev1".into()),
        repo: repo.clone(),
        db: root.join("evals.sqlite"),
        data_source: None,
        config_source: config,
        keep_agent_models: false,
        work: root.join("work"),
        keep: false,
    };
    let g = group::GroupOptions {
        only: vec![],
        board: group::Board::On,
        arm: "e2".into(),
    };
    let results = group::run_groups(&opts, &g).unwrap();
    let r = &results[0];
    let dir = Path::new(&r.run_dir);
    let log = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap_or_default();
    let detail = format!(
        "{r:?}\nerror: {}\norchestrator:\n{}\nsessions:\n{}\na check:\n{}\nmerge:\n{}",
        log("error.txt"),
        log("orchestrator/agent.log"),
        log("sessions.tsv"),
        log("a/check.log"),
        log("merge.log"),
    );
    // Both tickets were worked on in their own worktree, on their own
    // branch, which -p waited for: each check passes.
    assert_eq!((r.tickets, r.tickets_passed), (2, 2), "{detail}");
    assert_eq!(r.arm, "e2");
    let sessions = log("sessions.tsv");
    for id in ["a", "b"] {
        assert!(
            sessions.contains(&format!("\t{id}\tticket-{id}\t")),
            "{detail}"
        );
    }
    // Same line of shared.txt: the second branch conflicts.
    assert_eq!(
        (r.merged, r.conflicts, r.empty_branches),
        (1, 1, 0),
        "{detail}"
    );
    assert!(log("merge.log").contains("a: merged ticket-a"), "{detail}");
    // Every session counted: the orchestrator's two requests and two per
    // task session, 50 output tokens each.
    assert_eq!(r.sessions, 3, "{detail}");
    assert_eq!(r.output_tokens, 300, "{detail}");
    assert_eq!(r.orchestrator_output_tokens, 100, "{detail}");
    assert!(r.cost_usd.is_some());
    assert!(dir.join("orchestrator/session.json").exists());
    assert!(dir.join("orchestrator/prompt.txt").exists());
    // The orchestrator got every ticket and the id line to use.
    let prompt = log("orchestrator/prompt.txt");
    assert!(prompt.starts_with("Unattended.") && prompt.contains("## Ticket `b`"));
    // With the board on, the task sessions got its line and the
    // orchestrator its own, once.
    if Command::new("sqlite3").arg("-version").output().is_ok() {
        let bodies = bodies.lock().unwrap().clone();
        let tasks = bodies
            .iter()
            .filter(|b| b.contains("This session is a task"))
            .filter(|b| b.matches("Coordination board:").count() == 1)
            .count();
        assert!(tasks >= 2, "{detail}");
        let told = bodies
            .iter()
            .filter(|b| b.contains("\"create_session\"") && b.contains("\"role\":\"tool\""))
            .map(|b| {
                b.matches("Coordination board: the sessions you create")
                    .count()
            })
            .max();
        assert_eq!(told, Some(1), "{detail}");
    }
    // Each worktree's cargo got a target dir of its own, after the
    // clone's slot 0.
    let slots = log("cargo-slots.tsv");
    let mut got: Vec<&str> = slots.lines().filter_map(|l| l.split('\t').nth(1)).collect();
    got.sort();
    assert_eq!(got, ["0", "1", "2"], "{slots}");
    assert_eq!(r.main_commits, 0);
    // Without --keep the worktrees go with the clone; the logs stay.
    assert!(!dir.join("worktrees").exists() && !dir.join("repo").exists());
    let _ = std::fs::remove_dir_all(&root);
}
