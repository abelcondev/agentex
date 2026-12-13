//! A group run with the real `agentex` binary against a mock provider: the
//! scratch clone and its bare origin, task worktrees, concurrent sessions,
//! ticket checks, merges, duplicated work, the board and the database rows.
//!
//! Needs `target/<profile>/agentex`; skipped when it is missing.

#![cfg(unix)]

mod common;

use std::path::Path;
use std::process::Command;

use agentex_eval::{db, group, run};
use common::{agentex_bin, git, head, mock_provider_recording};

/// What each session runs: its own file with a helper, the same line of
/// shared.txt (so the second merge conflicts), a commit, a push, a file
/// left uncommitted, then a note on the board.
const WORK: &str = r#"set -e
n=$(basename "$PWD")
printf '%s\nfn fmt_duration(secs: u64) {}\n' "$n" > "$n.txt"
echo "$n" > shared.txt
git add -A
git -c user.name=a -c user.email=a@a commit -qm "$n"
git push -q -u origin HEAD
echo left > uncommitted.txt
mkdir -p "$(git rev-parse --path-format=absolute --git-common-dir)/agentex"
"#;

const COMMAND: &str = r#"bash work.sh && sqlite3 -cmd '.timeout 5000' "$(git rev-parse --path-format=absolute --git-common-dir)/agentex/board.db" "CREATE TABLE IF NOT EXISTS notes(who); INSERT INTO notes VALUES('$(basename "$PWD")')""#;

fn has_sqlite3() -> bool {
    Command::new("sqlite3")
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success())
}

#[test]
fn runs_a_group_end_to_end_with_a_mock_provider() {
    let Some(agentex) = agentex_bin() else {
        eprintln!("skipped: no agentex binary next to the test (cargo build -p agentex-cli)");
        return;
    };
    let root = std::env::temp_dir().join(format!("agentex-eval-group-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    std::fs::write(repo.join("work.sh"), WORK).unwrap();
    std::fs::write(repo.join("shared.txt"), "base\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    let commit = head(&repo);
    // Later history and other branches of the source must not reach the clone.
    git(&repo, &["checkout", "-q", "-b", "secret"]);
    std::fs::write(repo.join("answers.txt"), "hidden\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "secret"]);
    let secret = head(&repo);

    let evals = root.join("evals");
    std::fs::create_dir_all(&evals).unwrap();
    let ticket = |id: &str| {
        format!(
            "[[group.ticket]]\nid = \"{id}\"\nprompt = \"Do {id}\"\ncheck = '''test -f \"$(basename \"$PWD\").txt\" && ! test -e uncommitted.txt && [ -n \"$(git ls-remote --heads origin {id})\" ] && [ \"$(git rev-parse HEAD~1)\" = \"$EVAL_BASE\" ] && ! git cat-file -e {secret} 2>/dev/null && [ -z \"$(git branch -a --list '*secret*')\" ]'''\n"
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
duplicate_pattern = 'fn\s+\w*dur\w*\s*[<(]'
merge_check = "test -f repo-a.txt && test -f repo-b.txt"
{}{}"#,
            ticket("a"),
            ticket("b")
        ),
    )
    .unwrap();

    let config = root.join("config-source");
    std::fs::create_dir_all(&config).unwrap();
    let (url, bodies) = mock_provider_recording(COMMAND);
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
        label: "pair-off".into(),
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
        board: group::Board::Off,
        arm: "e1".into(),
    };
    let results = group::run_groups(&opts, &g).unwrap();
    assert_eq!(results.len(), 1);
    let r = &results[0];
    let dir = Path::new(&r.run_dir);
    let log = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap_or_default();
    let detail = format!(
        "{r:?}\nerror: {}\na agent:\n{}\na check:\n{}\nmerge:\n{}\nmerge check:\n{}",
        log("error.txt"),
        log("a/agent.log"),
        log("a/check.log"),
        log("merge.log"),
        log("merge_check.log")
    );
    assert_eq!(r.status, "failed", "{detail}");
    assert_eq!((r.tickets, r.tickets_passed), (2, 2), "{detail}");
    assert_eq!(
        (r.merged, r.conflicts, r.empty_branches),
        (1, 1, 0),
        "{detail}"
    );
    assert_eq!(r.conflicted_files, vec!["b:shared.txt"], "{detail}");
    assert!(!r.merge_check_ok, "{detail}");
    assert_eq!(r.helper_branches, 2, "{detail}");
    assert_eq!((r.shared_files, r.hunk_overlaps), (1, 1), "{detail}");
    assert_eq!((r.board.as_str(), r.arm.as_str()), ("off", "e1"));
    assert_eq!(r.model, "m");
    // Two sessions, two calls each (bash, then the answer).
    assert_eq!(r.output_tokens, 200, "{detail}");
    assert!(r.cost_usd.is_some());
    assert_eq!(r.board_calls, 2, "{detail}");
    if has_sqlite3() {
        assert_eq!((r.board_tables, r.board_rows), (1, 2), "{detail}");
        assert_eq!(r.board_summary, "notes:2");
        assert!(dir.join("board.db").exists());
    }
    // Each session ran as a task session on its ticket's branch.
    let bodies = bodies.lock().unwrap().clone();
    for id in ["a", "b"] {
        assert!(
            bodies.iter().any(|b| b.contains("This session is a task")
                && b.contains(&format!("on branch `{id}`"))),
            "{id}: no TASK section in {bodies:?}"
        );
        assert!(log(&format!("{id}/uncommitted.txt")).contains("uncommitted.txt"));
        assert!(log(&format!("{id}/branch.diff")).contains("fmt_duration"));
    }
    assert!(log("merge.log").contains("b: conflict"), "{detail}");
    // Without --keep only the logs stay: no clone, worktrees or data copy.
    assert!(!dir.join("repo").exists() && !dir.join("repo-a").exists());
    assert!(!dir.join("data").exists() && !dir.join("origin.git").exists());

    // The source repository is untouched (the ticket checks also saw that
    // the clone has neither the later commit nor its branch).
    let branches = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["branch", "--format=%(refname:short)"])
        .output()
        .unwrap();
    let mut branches: Vec<String> = String::from_utf8_lossy(&branches.stdout)
        .lines()
        .map(String::from)
        .collect();
    branches.sort();
    assert!(
        branches
            .iter()
            .all(|b| b == "secret" || b == "main" || b == "master"),
        "{branches:?}"
    );

    let conn = db::open(&opts.db).unwrap();
    let tickets: Vec<(String, bool, i64)> = conn
        .prepare("SELECT task, success, group_run_id FROM runs ORDER BY task")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(tickets.len(), 2);
    assert_eq!(tickets[0].0, "pair/a");
    assert!(tickets.iter().all(|t| t.1 && t.2 == 1));
    let text = db::report(&conn, "pair-off", "pair-off").unwrap();
    assert!(text.contains("groups:") && text.contains("pair"), "{text}");
    assert!(text.contains("0/1 → 0/1"), "{text}");
    assert!(!text.contains("TOTAL"), "{text}");

    let _ = std::fs::remove_dir_all(&root);
}
