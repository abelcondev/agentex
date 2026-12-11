//! Executable verification: when the main agent ends a turn that changed
//! files, agentex runs the cheap checks the project declares in
//! `[verify] checks` (see [`crate::hooks`]). When one fails, its output goes
//! back to the model and the turn goes on; after [`MAX_FAILING_ROUNDS`]
//! failing rounds in a turn agentex stops and tells the user what still
//! fails. No checks declared, or a turn that changed nothing: nothing runs.
//!
//! "Changed files" is a fingerprint of the working tree taken at the start of
//! the turn and again when the model stops: `git status` (untracked files
//! included, ignored ones not, so build output doesn't count), each listed
//! file's size and modification time, and HEAD, so a change that was
//! committed in the turn counts too. Outside a git repository only write and
//! edit calls count.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::Path;

use crate::hooks::Failed;
use crate::prompt::REMINDER_TAG;

/// Failing check rounds in one turn before agentex stops and asks the user.
pub const MAX_FAILING_ROUNDS: usize = 3;

/// Lines of a failing check's output shown to the user when agentex stops.
const USER_LINES: usize = 20;

/// The working tree's fingerprint; `None` outside a git repository (or when
/// git fails).
pub fn fingerprint(cwd: &Path) -> Option<u64> {
    // Status paths are relative to the top of the repository, not to cwd.
    let top = crate::git::git_timed(cwd, &["rev-parse", "--show-toplevel"]).ok()?;
    let top = Path::new(top.trim_end_matches(['\n', '\r']));
    let status = crate::git::git_timed(
        top,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    )
    .ok()?;
    // An unborn branch has no HEAD yet: still a repository.
    let head =
        crate::git::git_timed(cwd, &["rev-parse", "-q", "--verify", "HEAD"]).unwrap_or_default();
    let mut h = DefaultHasher::new();
    head.hash(&mut h);
    status.hash(&mut h);
    for entry in status.split('\0') {
        // `XY path`; a rename's old path follows as an entry of its own,
        // which has no such prefix and is not there any more anyway.
        let Some(path) = entry.get(3..).filter(|p| !p.is_empty()) else {
            continue;
        };
        if let Ok(meta) = std::fs::metadata(top.join(path)) {
            meta.len().hash(&mut h);
            meta.modified().ok().hash(&mut h);
        }
    }
    Some(h.finish())
}

/// [`fingerprint`] off the async runtime's threads.
pub async fn fingerprint_async(cwd: &Path) -> Option<u64> {
    let cwd = cwd.to_path_buf();
    tokio::task::spawn_blocking(move || fingerprint(&cwd))
        .await
        .ok()
        .flatten()
}

/// Whether the turn changed files: the fingerprint moved, or (outside git)
/// write or edit changed something.
pub fn changed(before: Option<u64>, now: Option<u64>, edited: bool) -> bool {
    edited || (before.is_some() && before != now)
}

/// What the model gets after failing round `round`, to go on with.
pub fn feedback(failed: &[Failed], round: usize) -> String {
    let mut text = format!(
        "{REMINDER_TAG}\nThe project's checks failed after your changes (round {round} of {MAX_FAILING_ROUNDS}; if they still fail after round {MAX_FAILING_ROUNDS}, the turn stops and the user decides).\n"
    );
    for f in failed {
        text.push_str(&format!(
            "\n$ {}  ({})\n```\n{}\n```\n",
            f.command, f.status, f.output
        ));
    }
    text.push_str(
        "\nFix what your change broke, then end your turn: the checks run again. \
         If a failure is not caused by your change, or can't be fixed here, say so \
         instead of working around it (don't weaken or skip the checks).\n</system-reminder>",
    );
    text
}

/// What the user is told when the checks still fail after the last round.
pub fn gave_up(failed: &[Failed]) -> String {
    let mut text = format!(
        "The project's checks still fail after {MAX_FAILING_ROUNDS} rounds, so the agent stopped. Decide how to go on:"
    );
    for f in failed {
        let lines: Vec<&str> = f.output.lines().collect();
        let last = &lines[lines.len().saturating_sub(USER_LINES)..];
        text.push_str(&format!("\n\n$ {} ({})", f.command, f.status));
        if !last.is_empty() {
            text.push('\n');
            text.push_str(&last.join("\n"));
        }
    }
    text
}

/// The reminder the model gets with the next prompt after agentex stopped.
pub fn gave_up_reminder(failed: &[Failed]) -> String {
    let commands: Vec<&str> = failed.iter().map(|f| f.command.as_str()).collect();
    format!(
        "{REMINDER_TAG}\nAt the end of the last turn the project's checks still failed after {MAX_FAILING_ROUNDS} rounds ({}), so agentex stopped the turn and showed the user the failures. Take the user's direction on them.\n</system-reminder>",
        commands.join("; ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("agentex-verify-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn git(dir: &Path, args: &[&str]) {
        let ok = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"])
            .arg(dir)
            .args(args)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?}");
    }

    #[test]
    fn the_fingerprint_follows_edits_new_files_and_commits() {
        let dir = tmp("fp");
        assert_eq!(fingerprint(&dir), None, "not a repository");
        git(&dir, &["init", "-q"]);
        let empty = fingerprint(&dir).unwrap();
        assert_eq!(fingerprint(&dir), Some(empty), "stable");
        std::fs::write(dir.join("a.txt"), "a").unwrap();
        let added = fingerprint(&dir).unwrap();
        assert_ne!(added, empty);
        // Same status line (`?? a.txt`), different size.
        std::fs::write(dir.join("a.txt"), "abc").unwrap();
        let edited = fingerprint(&dir).unwrap();
        assert_ne!(edited, added);
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-qm", "a"]);
        let committed = fingerprint(&dir).unwrap();
        assert_ne!(committed, empty, "a clean tree at another commit");
        // Ignored files (build output) don't count.
        std::fs::write(dir.join(".gitignore"), "target/\n").unwrap();
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-qm", "ignore"]);
        let base = fingerprint(&dir).unwrap();
        std::fs::create_dir_all(dir.join("target")).unwrap();
        std::fs::write(dir.join("target/out"), "x").unwrap();
        assert_eq!(fingerprint(&dir), Some(base));

        // From a subdirectory, a file there that was already changed still
        // moves the fingerprint when it changes again.
        let sub = dir.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("x"), "1").unwrap();
        let dirty = fingerprint(&sub).unwrap();
        std::fs::write(sub.join("x"), "12").unwrap();
        assert_ne!(fingerprint(&sub), Some(dirty));
    }

    #[test]
    fn changes_count_by_fingerprint_or_edits() {
        assert!(!changed(Some(1), Some(1), false));
        assert!(changed(Some(1), Some(2), false));
        assert!(changed(Some(1), None, false));
        assert!(!changed(None, None, false));
        assert!(changed(None, None, true));
    }

    #[test]
    fn texts_name_the_failures() {
        let failed = [Failed {
            command: "cargo test".into(),
            status: "exit code 101".into(),
            output: (1..=30)
                .map(|i| format!("line {i}"))
                .collect::<Vec<_>>()
                .join("\n"),
        }];
        let f = feedback(&failed, 2);
        assert!(crate::session::is_hidden(&f));
        assert!(f.contains("round 2 of 3") && f.contains("$ cargo test  (exit code 101)"));
        assert!(f.contains("line 1\n") && f.contains("line 30"));
        let u = gave_up(&failed);
        assert!(u.contains("$ cargo test (exit code 101)"));
        assert!(u.contains("line 30") && !u.contains("line 10\n"));
        assert!(gave_up_reminder(&failed).contains("(cargo test)"));
    }
}
