// Group status-card, ticket status-stash: the Repository row counts stash
// entries; its detail lists them.

use agentex_core::status::{StatusKind, collect};
use super::common::*;

fn git_row(dir: &std::path::Path) -> agentex_core::status::StatusRow {
    let report = collect(dir, &[]);
    rows_of(&report, StatusKind::Git)[0].clone()
}

#[test]
fn repository_row_counts_stash_entries() {
    let dir = repo("stash");
    let row = git_row(&dir);
    assert!(!row.text.contains("stash"), "{}", row.text);
    assert!(!row.detail.contains("stash@"), "{}", row.detail);

    std::fs::write(dir.join("a.txt"), "one\n").unwrap();
    git(&dir, &["stash", "push", "-q", "-m", "first try"]);
    std::fs::write(dir.join("a.txt"), "two\n").unwrap();
    git(&dir, &["stash", "push", "-q", "-m", "second try"]);
    let row = git_row(&dir);
    let f = fields(&row.text);
    assert_eq!(f[0], "main", "{}", row.text);
    assert!(f.contains(&"2 stashed".to_string()), "{}", row.text);
    assert!(f.contains(&"0 uncommitted".to_string()), "{}", row.text);
    assert!(row.detail.contains(dir.to_str().unwrap()), "{}", row.detail);
    let at0 = row.detail.find("stash@{0}").expect("stash@{0} in detail");
    let at1 = row.detail.find("stash@{1}").expect("stash@{1} in detail");
    assert!(at0 < at1, "{}", row.detail);
    assert!(row.detail.contains("second try"), "{}", row.detail);
    assert!(row.detail.contains("first try"), "{}", row.detail);

    git(&dir, &["stash", "drop", "-q"]);
    let f = fields(&git_row(&dir).text);
    assert!(f.contains(&"1 stashed".to_string()), "{f:?}");
}
