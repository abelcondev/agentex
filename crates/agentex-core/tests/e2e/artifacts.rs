//! claude.ai artifacts in Claude Code sessions (#494): reads run, and what
//! writes asks outside Full access. Only the fake CLI: nothing is published.
use super::*;

const READS: [&str; 3] = [
    r#"Artifact {"action": "list"}"#,
    r#"Artifact {"action": "read", "url": "https://claude.ai/artifact/x", "out_dir": "/tmp/x"}"#,
    r#"mcp__claude-artifacts__read_file {"slug": "x", "path": "a.css"}"#,
];
const WRITES: [&str; 4] = [
    r#"Artifact {"file_path": "a.html"}"#,
    r#"Artifact {"action": "someday"}"#,
    r#"mcp__claude-artifacts__delete_artifact {"slug": "x"}"#,
    r#"mcp__claude-artifacts__someday {}"#,
];
/// Reads and writes of an artifact that change files in the checkout.
const SAVES: [&str; 3] = [
    r#"Artifact {"action": "read", "url": "https://claude.ai/artifact/x", "out_dir": "design"}"#,
    r#"Artifact {"file_path": "a.html", "edits": [{"old_str": "a", "new_str": "b"}]}"#,
    r#"Artifact {"file_path": "a.html", "edits": [], "out_dir": "/tmp/x"}"#,
];

fn deny_all(_: &str, _: &CancellationToken) -> Option<Decision> {
    Some(Decision::Deny)
}

#[tokio::test]
async fn artifact_reads_run_and_writes_ask_outside_full_access() {
    // Project chat, and a chat that isn't one.
    for local in [true, false] {
        for mode in [Mode::Default, Mode::AcceptEdits, Mode::Plan, Mode::Bypass] {
            let dir = TempDir::new();
            if local {
                main_checkout(dir.path());
            }
            let mut agent = mode_claude(&dir, mode);
            assert_eq!(agent.local_read_only(), local);
            let full = mode == Mode::Bypass;
            let calls = READS.map(|c| (c, false, true)).into_iter();
            let calls = calls.chain(WRITES.map(|c| (c, !full, full)));
            // Project chat refuses these itself, whatever the mode.
            let calls = calls.chain(SAVES.map(|c| (c, !full && !local, full && !local)));
            for (call, asks, runs) in calls {
                let events;
                (agent, events) = run_turn(agent, format!("tool:{call}"), deny_all).await;
                let at = format!("{call}, {mode:?}, local: {local}: {events:?}");
                assert_eq!(asked(&events), asks, "{at}");
                assert_eq!(events.iter().any(|e| e.starts_with("ok:")), runs, "{at}");
                // Allowed once, never from then on.
                let card = events.iter().find(|e| e.starts_with("ask:"));
                assert!(card.is_none_or(|e| e.ends_with(" [once]")), "{at}");
            }
            let env = std::fs::read_to_string(dir.path().join("artifact_env.txt")).unwrap();
            assert_eq!(env, "1");
        }
    }
}

#[tokio::test]
async fn a_users_rule_still_asks_about_artifact_reads() {
    let dir = TempDir::new();
    let agent = mode_claude(&dir, Mode::Default)
        .with_permissions(Permissions::from_lists(&[], &[], &["Artifact"]).unwrap());
    let (_, events) = run_turn(agent, format!("tool:{}", READS[0]), deny_all).await;
    assert!(asked(&events), "{events:?}");
}
