// Group status-card, ticket status-worktree-changes: each Worktrees row says
// how many uncommitted changes it has; its detail lists them.

use agentex_core::status::{StatusKind, collect};
use super::common::*;

#[test]
fn worktree_rows_count_their_own_changes() {
    let main = repo("wt-changes");
    let wt = main.parent().unwrap().join("proj-t");
    git(&main, &["worktree", "add", "-q", "-b", "t", wt.to_str().unwrap()]);
    std::fs::write(wt.join("a.txt"), "changed\n").unwrap();
    std::fs::write(wt.join("x.txt"), "x\n").unwrap();
    std::fs::write(wt.join("y.txt"), "y\n").unwrap();

    let report = collect(&main, &[]);
    let rows = rows_of(&report, StatusKind::Worktree);
    assert_eq!(rows.len(), 2, "{}", report.text());
    let main_row = rows
        .iter()
        .find(|r| r.text.contains("main") && !r.text.contains("proj-t"))
        .unwrap_or_else(|| panic!("{}", report.text()));
    let t_row = rows
        .iter()
        .find(|r| r.text.contains("proj-t"))
        .unwrap_or_else(|| panic!("{}", report.text()));
    assert!(!main_row.text.contains("uncommitted"), "{}", main_row.text);
    assert!(
        fields(&t_row.text).contains(&"3 uncommitted".to_string()),
        "{}",
        t_row.text
    );
    for path in ["a.txt", "x.txt", "y.txt"] {
        assert!(t_row.detail.contains(path), "{}", t_row.detail);
    }
    assert!(t_row.detail.contains(wt.to_str().unwrap()), "{}", t_row.detail);
    // The Repository row still counts only the checkout it was asked about.
    let git_row = &rows_of_git(&report);
    assert!(fields(git_row).contains(&"0 uncommitted".to_string()), "{git_row}");

    // Seen from the worktree, the same counts.
    let report = collect(&wt, &[]);
    let rows = rows_of(&report, StatusKind::Worktree);
    let t_row = rows.iter().find(|r| r.text.contains("proj-t")).unwrap();
    assert!(fields(&t_row.text).contains(&"3 uncommitted".to_string()), "{}", t_row.text);
    assert!(fields(&rows_of_git(&report)).contains(&"3 uncommitted".to_string()));
}

fn rows_of_git(report: &agentex_core::status::StatusReport) -> String {
    rows_of(report, StatusKind::Git)[0].text.clone()
}
