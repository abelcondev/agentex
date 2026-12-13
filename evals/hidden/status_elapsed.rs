// Group status-card, ticket status-task-elapsed: Running tasks rows end with
// how long the task has run.

use agentex_core::status::{StatusKind, collect};
use agentex_core::tasks::{TaskInfo, TaskKind};
use super::common::*;

fn task(started_ms: u64) -> TaskInfo {
    TaskInfo {
        id: format!("t{started_ms}"),
        kind: TaskKind::Shell,
        title: "cargo test".into(),
        running: true,
        started_ms,
        ..Default::default()
    }
}

#[test]
fn running_tasks_show_how_long_they_have_run() {
    let dir = repo("elapsed");
    let now = now_ms();
    let tasks = [
        task(now - 42_000),
        task(now - 125_000),
        task(now - 3_725_000),
        task(0),
    ];
    let report = collect(&dir, &tasks);
    let rows = rows_of(&report, StatusKind::Task);
    assert_eq!(rows.len(), 4, "{}", report.text());
    let last = |i: usize| fields(&rows[i].text).last().cloned().unwrap();
    assert!(["42s", "43s"].contains(&last(0).as_str()), "{}", report.text());
    assert!(
        ["2m 5s", "2m 6s"].contains(&last(1).as_str()),
        "{}",
        report.text()
    );
    assert_eq!(last(2), "1h 2m", "{}", report.text());
    assert_eq!(rows[3].text, "Shell · cargo test", "{}", report.text());
    assert!(fields(&rows[1].text).starts_with(&["Shell".into(), "cargo test".into()]));
}

#[test]
fn finished_tasks_stay_out() {
    let dir = repo("elapsed-done");
    let mut done = task(now_ms() - 5_000);
    done.running = false;
    let report = collect(&dir, &[done]);
    let rows = rows_of(&report, StatusKind::Task);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].text, "None running");
}
