// Group status-card, ticket status-last-commit: the Repository row says how
// long ago the last commit was made; its detail shows hash and subject.

use agentex_core::status::{StatusKind, collect};
use super::common::*;

fn commit_at(dir: &std::path::Path, secs_ago: u64, subject: &str) -> String {
    let when = now_ms() / 1000 - secs_ago;
    git_env(
        dir,
        &["commit", "-q", "--allow-empty", "-m", subject],
        &[
            ("GIT_COMMITTER_DATE", format!("@{when} +0000")),
            ("GIT_AUTHOR_DATE", format!("@{} +0000", when - 86_400)),
        ],
    );
    git(dir, &["rev-parse", "--short", "HEAD"]).trim().to_string()
}

fn git_row(dir: &std::path::Path) -> agentex_core::status::StatusRow {
    let report = collect(dir, &[]);
    let rows = rows_of(&report, StatusKind::Git);
    assert_eq!(rows.len(), 1, "{}", report.text());
    rows[0].clone()
}

#[test]
fn repository_row_says_when_the_last_commit_was_made() {
    let dir = repo("last-commit");
    let hash = commit_at(&dir, 3_725, "Tune the cache");
    let row = git_row(&dir);
    let f = fields(&row.text);
    assert_eq!(f[0], "main", "{}", row.text);
    assert!(f.contains(&"last commit 1h 2m ago".to_string()), "{}", row.text);
    assert!(f.contains(&"0 uncommitted".to_string()), "{}", row.text);
    assert!(row.detail.contains(&hash), "{}", row.detail);
    assert!(row.detail.contains("Tune the cache"), "{}", row.detail);
    assert!(row.detail.contains(dir.to_str().unwrap()), "{}", row.detail);

    commit_at(&dir, 125, "Second");
    let row = git_row(&dir);
    let f = fields(&row.text);
    assert!(
        f.contains(&"last commit 2m 5s ago".to_string())
            || f.contains(&"last commit 2m 6s ago".to_string()),
        "{}",
        row.text
    );
    assert!(row.detail.contains("Second"), "{}", row.detail);

    commit_at(&dir, 42, "Third");
    let f = fields(&git_row(&dir).text);
    assert!(
        f.contains(&"last commit 42s ago".to_string())
            || f.contains(&"last commit 43s ago".to_string()),
        "{f:?}"
    );
}

#[test]
fn no_commits_no_field() {
    let dir = empty_repo("no-commit");
    let row = git_row(&dir);
    assert!(!row.text.contains("last commit"), "{}", row.text);
    assert!(row.text.starts_with("main"), "{}", row.text);
}
