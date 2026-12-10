//! How agent commits were verified: recorded by hand (`verified`) or read
//! from a `Verified-by:` trailer (`scan`), and the commits without any.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use rusqlite::Connection;

use crate::db;

pub const TRAILER: &str = "Verified-by";

fn git(repo: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .context("running git")?;
    if !out.status.success() {
        bail!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The repository's identity, the same from every worktree of it: its
/// common git dir.
pub fn repo_id(repo: &Path) -> Result<String> {
    let dir = git(
        repo,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let dir = PathBuf::from(dir.trim());
    Ok(dir
        .canonicalize()
        .unwrap_or(dir)
        .to_string_lossy()
        .into_owned())
}

pub fn resolve(repo: &Path, commit: &str) -> Result<String> {
    Ok(git(
        repo,
        &["rev-parse", "--verify", &format!("{commit}^{{commit}}")],
    )?
    .trim()
    .to_string())
}

/// `tests: cargo test -p x` → ("tests", "cargo test -p x"); the method is
/// the first word, case-insensitive.
pub fn parse_trailer(value: &str) -> Option<(String, String)> {
    let value = value.trim();
    let end = value
        .find(|c: char| !c.is_ascii_alphabetic())
        .unwrap_or(value.len());
    let method = value[..end].to_ascii_lowercase();
    if !db::METHODS.contains(&method.as_str()) {
        return None;
    }
    let detail = value[end..]
        .trim_start_matches([':', ' ', '(', '-'])
        .trim_end_matches(')');
    Some((method, detail.trim().to_string()))
}

/// Records the `Verified-by:` trailers of the commits in `range`; returns
/// how many were recorded.
pub fn scan(db: &Connection, repo: &Path, range: &str) -> Result<usize> {
    let id = repo_id(repo)?;
    let log = git(
        repo,
        &[
            "log",
            &format!("--format=%H%x1f%(trailers:key={TRAILER},valueonly,separator=%x1e)%x1d"),
            range,
        ],
    )?;
    let mut n = 0;
    for entry in log.split('\x1d') {
        let Some((sha, values)) = entry.trim().split_once('\x1f') else {
            continue;
        };
        for value in values.split('\x1e').filter(|v| !v.trim().is_empty()) {
            match parse_trailer(value) {
                Some((method, detail)) => {
                    db::record_verification(db, &id, sha, &method, &detail, "trailer")?;
                    n += 1;
                }
                None => eprintln!("{sha}: unknown {TRAILER} value {:?}", value.trim()),
            }
        }
    }
    Ok(n)
}

/// The commits of `range` with no verification but `none`, as
/// `sha subject` lines.
pub fn unverified(db: &Connection, repo: &Path, range: &str) -> Result<Vec<String>> {
    let id = repo_id(repo)?;
    let log = git(repo, &["log", "--no-merges", "--format=%H %s", range])?;
    let mut out = Vec::new();
    for line in log.lines() {
        let sha = line.split(' ').next().unwrap_or_default();
        if !db::is_verified(db, &id, sha)? {
            out.push(line.to_string());
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trailers_name_a_method_and_detail() {
        assert_eq!(
            parse_trailer("tests: cargo test -p agentex-core"),
            Some(("tests".into(), "cargo test -p agentex-core".into()))
        );
        assert_eq!(
            parse_trailer("Review (independent agent)"),
            Some(("review".into(), "independent agent".into()))
        );
        assert_eq!(parse_trailer("none"), Some(("none".into(), String::new())));
        assert_eq!(parse_trailer("vibes"), None);
    }

    #[test]
    fn scans_trailers_and_lists_unverified_commits() {
        let dir = std::env::temp_dir().join(format!("agentex-eval-verify-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let run = |args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?}");
        };
        run(&["init", "-q"]);
        run(&[
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "one\n\nVerified-by: tests: cargo test",
        ]);
        run(&["commit", "-q", "--allow-empty", "-m", "two"]);
        run(&[
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "three\n\nVerified-by: none",
        ]);
        let db = db::open(Path::new(":memory:")).unwrap();
        assert_eq!(scan(&db, &dir, "HEAD").unwrap(), 2);
        let left = unverified(&db, &dir, "HEAD").unwrap();
        let subjects: Vec<&str> = left.iter().map(|l| l.split_once(' ').unwrap().1).collect();
        assert_eq!(subjects, ["three", "two"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
