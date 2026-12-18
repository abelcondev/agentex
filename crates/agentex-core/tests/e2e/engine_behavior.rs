//! Contract at the Agent boundary. Only the fixture setup and proof of resume
//! need to know which external engine is running.
//!
//! Claude Code reports final text in an assistant message and streams deltas
//! separately. Codex can stream command output before the result. Antigravity
//! puts the output in its tool update. Denial wording and whether a permission
//! can be remembered vary, but denial fails the tool and leaves the turn successful.
//!
//! MCP approvals deliberately stay outside the shell permission contract.
//! Claude Code and Antigravity route MCP tools through their usual tool permission
//! requests. Codex can issue a separate challenge even in Full access. An empty tool
//! approval form prompts once unless Full access permits the built-in Local Chat
//! start_worktree handoff without an explicit ask rule. Policy refusals,
//! stale requests, URLs and forms needing input are cancelled (see codex_mcp_approvals).
use super::*;

#[tokio::test]
async fn claude_code() {
    let dir = TempDir::new();
    suite(mode_claude(&dir, Mode::Default), |id| {
        assert_eq!(
            std::fs::read_to_string(dir.path().join("resumed.txt")).unwrap(),
            id
        );
    })
    .await;
}

#[tokio::test]
async fn antigravity() {
    let dir = TempDir::new();
    suite(fake_agy(&dir), |id| {
        assert!(
            agy_calls(&dir)
                .iter()
                .any(|(m, p)| m == "session/load" && p["sessionId"] == id)
        );
    })
    .await;
}

#[tokio::test]
async fn codex() {
    let dir = TempDir::new();
    suite(fake_codex(&dir), |id| {
        assert!(
            codex_calls(&dir)
                .iter()
                .any(|(m, p)| m == "thread/resume" && p["threadId"] == id)
        );
    })
    .await;
}

async fn turn(
    agent: &mut Agent,
    prompt: &str,
    decision: Decision,
    success: bool,
    expected: &[&str],
) {
    let cancel = CancellationToken::new();
    let (ok, seen) = tokio::time::timeout(
        Duration::from_secs(10),
        engine_turn(agent, prompt, decision, &cancel),
    )
    .await
    .unwrap_or_else(|_| panic!("timed out on {prompt}"));
    assert_eq!(ok, success, "{prompt}: {seen:?}");
    assert_eq!(cancel.is_cancelled(), prompt == "slow", "{seen:?}");
    // Ignore optional output chunks, but compare the entire remaining sequence
    // so duplicate requests, errors or terminal events cannot slip through.
    let events: Vec<_> = seen.iter().filter(|s| !s.starts_with("output:")).collect();
    assert_eq!(events.len(), expected.len(), "{prompt}: {seen:?}");
    for (event, prefix) in events.iter().zip(expected) {
        assert!(
            event.starts_with(prefix),
            "{prompt}: expected {prefix} in {seen:?}"
        );
    }
    if prompt == "suite-exit" {
        assert!(events[1].contains("stopped"), "{seen:?}");
    }
}

async fn suite(mut agent: Agent, check_resume: impl FnOnce(&str)) {
    agent.set_mode(Mode::Default);
    let allowed = &[
        "turn_started",
        "call:bash:",
        "ask:bash:",
        "ok:",
        "turn_ended",
    ];
    let denied = &[
        "turn_started",
        "call:bash:",
        "ask:bash:",
        "error:",
        "turn_ended",
    ];

    turn(&mut agent, "ls", Decision::Allow, true, allowed).await;
    let saved = agent.to_session();
    let provider = agent.provider.clone();
    drop(agent);
    let id = saved.engine_session.clone().unwrap();
    let mut agent = Agent::resume(saved, provider);
    turn(&mut agent, "ls", Decision::Deny, true, denied).await;
    check_resume(&id);
    assert_eq!(agent.to_session().engine_session.as_ref(), Some(&id));
    turn(
        &mut agent,
        "slow",
        Decision::Allow,
        false,
        &["turn_started", "text:started", "turn_ended"],
    )
    .await;
    turn(&mut agent, "ls", Decision::Allow, true, allowed).await;
    for (prompt, error) in [
        ("suite-error", "failed:fixture failure"),
        ("suite-exit", "failed:"),
    ] {
        turn(
            &mut agent,
            prompt,
            Decision::Allow,
            false,
            &["turn_started", error, "turn_ended"],
        )
        .await;
        turn(&mut agent, "ls", Decision::Allow, true, allowed).await;
    }
}

#[tokio::test]
async fn unresponsive_cli_and_tool_are_stopped_then_the_session_can_resume() {
    use tokio::io::AsyncReadExt;
    let allowed = &[
        "turn_started",
        "call:bash:",
        "ask:bash:",
        "ok:",
        "turn_ended",
    ];
    let other_dir = TempDir::new();
    let mut other = mode_claude(&other_dir, Mode::Default);
    turn(&mut other, "ls", Decision::Allow, true, allowed).await;
    let dir = TempDir::new();
    let listener = tokio::net::UnixListener::bind(dir.path().join("tool.sock")).unwrap();
    let mut agent = mode_claude(&dir, Mode::Default);
    let cancel = CancellationToken::new();
    let (ok, seen) = tokio::time::timeout(
        Duration::from_secs(5),
        engine_turn(&mut agent, "slow unresponsive", Decision::Allow, &cancel),
    )
    .await
    .unwrap();
    assert!(!ok && cancel.is_cancelled(), "{seen:?}");
    assert_eq!(seen.last().unwrap(), "turn_ended");
    // Only killing the CLI leaves the socket open in its child.
    tokio::time::timeout(Duration::from_secs(2), async {
        let (mut socket, _) = listener.accept().await.unwrap();
        assert_eq!(socket.read(&mut [0]).await.unwrap(), 0);
    })
    .await
    .unwrap();
    turn(&mut agent, "again", Decision::Allow, true, allowed).await;
    turn(&mut other, "ls", Decision::Allow, true, allowed).await;
    assert!(dir.path().join("resumed.txt").exists());
    assert!(!other_dir.path().join("resumed.txt").exists());
}
