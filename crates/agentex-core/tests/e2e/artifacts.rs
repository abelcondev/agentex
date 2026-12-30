//! claude.ai artifacts in Claude Code sessions (#494): under Full access
//! reads and writes run without asking, while protected Project chat refuses
//! artifact calls that write into the checkout. Only the fake CLI: nothing is published.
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
async fn artifact_calls_run_in_full_access_and_project_chat_blocks_checkout_saves() {
    // Project chat, and a chat that isn't one.
    for local in [true, false] {
        let dir = TempDir::new();
        if local {
            main_checkout(dir.path());
        }
        let mut agent = mode_claude(&dir);
        assert_eq!(agent.local_read_only(), local);
        let calls = READS
            .map(|c| (c, true))
            .into_iter()
            .chain(WRITES.map(|c| (c, true)))
            // Project chat refuses checkout saves itself.
            .chain(SAVES.map(|c| (c, !local)));
        for (call, runs) in calls {
            let events;
            (agent, events) = run_turn(agent, format!("tool:{call}"), deny_all).await;
            let at = format!("{call}, local: {local}: {events:?}");
            assert!(!asked(&events), "{at}");
            assert_eq!(events.iter().any(|e| e.starts_with("ok:")), runs, "{at}");
        }
        let env = std::fs::read_to_string(dir.path().join("artifact_env.txt")).unwrap();
        assert_eq!(env, "1");
    }
}

#[tokio::test]
async fn a_users_deny_rule_still_blocks_artifact_reads_in_project_chat() {
    let dir = TempDir::new();
    main_checkout(dir.path());
    let agent = mode_claude(&dir)
        .with_permissions(Permissions::from_lists(&[], &["Artifact"], &[]).unwrap());
    let (_, events) = run_turn(agent, format!("tool:{}", READS[0]), deny_all).await;
    assert!(!asked(&events), "{events:?}");
    assert!(events.contains(&DENIED_BY_RULE.to_string()), "{events:?}");
}
