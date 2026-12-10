//! Bounded, read-only git subprocesses shared by the app and CLI.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

pub const TIMEOUT_SECS: u64 = 5;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Worktree {
    pub path: std::path::PathBuf,
    /// None means detached HEAD.
    pub branch: Option<String>,
}

/// Parses `git worktree list --porcelain`, including detached checkouts.
pub fn parse_worktrees(text: &str) -> Vec<Worktree> {
    let mut path = None;
    let mut branch = None;
    let mut out = Vec::new();
    for line in text.lines().chain([""]) {
        if line.is_empty() {
            if let Some(path) = path.take() {
                out.push(Worktree {
                    path: std::path::PathBuf::from(path),
                    branch: branch.take(),
                });
            }
        } else if let Some(value) = line.strip_prefix("worktree ") {
            path = Some(value.to_string());
            branch = None;
        } else if let Some(value) = line.strip_prefix("branch refs/heads/") {
            branch = Some(value.to_string());
        } else if line == "detached" {
            branch = None;
        }
    }
    out
}

/// Runs git with optional locks disabled and kills only this command's own
/// process group on timeout. Both pipes are drained continuously and capped.
pub fn git_timed(cwd: &Path, args: &[&str]) -> Result<String, String> {
    git_timed_with(cwd, args, Path::new("git"))
}

/// The program seam lets tests exercise real pipes, output caps and deadlines.
pub fn git_timed_with(cwd: &Path, args: &[&str], program: &Path) -> Result<String, String> {
    use std::os::unix::process::CommandExt;
    let mut command = Command::new(program);
    command
        .args(["--no-optional-locks", "-C"])
        .arg(cwd)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = command.spawn().map_err(|e| e.to_string())?;
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let out_thread = std::thread::spawn(|| drain_capped(stdout));
    let err_thread = std::thread::spawn(|| drain_capped(stderr));
    let deadline = std::time::Instant::now() + Duration::from_secs(TIMEOUT_SECS);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if std::time::Instant::now() >= deadline => {
                unsafe { libc::killpg(child.id() as i32, libc::SIGKILL) };
                let _ = child.kill();
                let _ = child.wait();
                drop(out_thread);
                drop(err_thread);
                return Err(format!("git timed out after {TIMEOUT_SECS} seconds"));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => {
                unsafe { libc::killpg(child.id() as i32, libc::SIGKILL) };
                let _ = child.kill();
                let _ = child.wait();
                drop(out_thread);
                drop(err_thread);
                return Err(e.to_string());
            }
        }
    };
    let stdout = out_thread.join().unwrap_or_default();
    let stderr = err_thread.join().unwrap_or_default();
    if status.success() {
        Ok(stdout)
    } else {
        Err(stderr.trim().to_string())
    }
}

/// Retains bounded output while continuing to drain the pipe. A full output
/// buffer must never block git or leave its reader threads stuck.
fn drain_capped(reader: impl Read + Send + 'static) -> String {
    let mut reader = reader;
    let mut text = String::new();
    let mut buffer = [0u8; 8192];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) if text.len() < 1024 * 1024 => {
                let end = n.min(1024 * 1024 - text.len());
                text.push_str(&String::from_utf8_lossy(&buffer[..end]));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    text
}
