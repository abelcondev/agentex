//! Bounded, read-only git subprocesses shared by the app and CLI.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

pub const TIMEOUT_SECS: u64 = 5;
/// Output kept per stream by [`run_timed`] and [`run_timed_for`].
pub const OUTPUT_CAP: usize = 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Worktree {
    pub path: std::path::PathBuf,
    /// None means detached HEAD.
    pub branch: Option<String>,
    /// The main entry is a bare repository, not a detached checkout.
    pub bare: bool,
}

/// Parses `git worktree list --porcelain`, including detached checkouts.
pub fn parse_worktrees(text: &str) -> Vec<Worktree> {
    let mut path = None;
    let mut branch = None;
    let mut bare = false;
    let mut out = Vec::new();
    for line in text.lines().chain([""]) {
        if line.is_empty() {
            if let Some(path) = path.take() {
                out.push(Worktree {
                    path: std::path::PathBuf::from(path),
                    branch: branch.take(),
                    bare,
                });
            }
        } else if let Some(value) = line.strip_prefix("worktree ") {
            path = Some(value.to_string());
            branch = None;
            bare = false;
        } else if line == "bare" {
            bare = true;
        } else if let Some(value) = line.strip_prefix("branch refs/heads/") {
            branch = Some(value.to_string());
        } else if line == "detached" {
            branch = None;
        }
    }
    out
}

/// Output from a bounded subprocess, including useful stderr on failure.
#[derive(Debug)]
pub struct ProcessOutput {
    pub stdout: String,
    pub stderr: String,
    pub success: bool,
}

/// Runs git with optional locks disabled.
pub fn git_timed(cwd: &Path, args: &[&str]) -> Result<String, String> {
    git_timed_with(cwd, args, Path::new("git"))
}

/// The program seam lets tests exercise the real git command path.
pub fn git_timed_with(cwd: &Path, args: &[&str], program: &Path) -> Result<String, String> {
    let mut command = std::process::Command::new(program);
    command
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(cwd)
        .args(args);
    let out = run_timed(command).map_err(|error| format!("git {error}"))?;
    if out.success {
        Ok(out.stdout)
    } else {
        Err(out.stderr.trim().to_string())
    }
}

/// The program seam lets tests exercise real pipes, output caps and deadlines.
pub fn run_timed_with(
    program: &Path,
    cwd: &Path,
    prefix: &[&str],
    args: &[&str],
) -> Result<ProcessOutput, String> {
    run_timed({
        let mut command = Command::new(program);
        command.args(prefix).args(args).current_dir(cwd);
        command
    })
}

/// Runs a command with a process-group deadline and capped output. Readers are
/// detached on timeout: a grandchild may still hold their pipes after killpg.
pub fn run_timed(command: Command) -> Result<ProcessOutput, String> {
    run_timed_for(command, Duration::from_secs(TIMEOUT_SECS))
}

/// [`run_timed`] with its own deadline, for slower commands such as a fetch.
pub fn run_timed_for(command: Command, timeout: Duration) -> Result<ProcessOutput, String> {
    run_timed_capped(command, timeout, OUTPUT_CAP)
}

/// [`run_timed_for`] keeping up to `cap` bytes of each stream, for commands
/// with long output such as `gh issue view --json`.
pub fn run_timed_capped(
    mut command: Command,
    timeout: Duration,
    cap: usize,
) -> Result<ProcessOutput, String> {
    use std::os::unix::process::CommandExt;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = command.spawn().map_err(|e| e.to_string())?;
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let out_thread = std::thread::spawn(move || drain_capped(stdout, cap));
    let err_thread = std::thread::spawn(move || drain_capped(stderr, cap));
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if std::time::Instant::now() >= deadline => {
                unsafe { libc::killpg(child.id() as i32, libc::SIGKILL) };
                let _ = child.kill();
                let _ = child.wait();
                drop(out_thread);
                drop(err_thread);
                return Err(format!("timed out after {} seconds", timeout.as_secs()));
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
    Ok(ProcessOutput {
        stdout,
        stderr,
        success: status.success(),
    })
}

/// Retains bounded output while continuing to drain the pipe. A full output
/// buffer must never block git or leave its reader threads stuck. The bytes
/// are decoded once, at the end, so a character split across reads stays
/// whole.
fn drain_capped(reader: impl Read + Send + 'static, cap: usize) -> String {
    let mut reader = reader;
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) if bytes.len() < cap => {
                let end = n.min(cap - bytes.len());
                bytes.extend_from_slice(&buffer[..end]);
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn runner_reports_nonzero_stderr() {
        let out = run_timed_with(
            Path::new("sh"),
            Path::new("."),
            &["-c"],
            &["printf boom >&2; exit 1"],
        )
        .unwrap();
        assert!(!out.success);
        assert_eq!(out.stderr.trim(), "boom");
    }
    /// Hands out its bytes in reads of the given sizes.
    struct Chunks(Vec<Vec<u8>>);

    impl Read for Chunks {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.0.is_empty() {
                return Ok(0);
            }
            let chunk = self.0.remove(0);
            buf[..chunk.len()].copy_from_slice(&chunk);
            Ok(chunk.len())
        }
    }

    #[test]
    fn characters_split_across_reads_stay_whole() {
        // "ñ" and "🚀" straddle the end of a full 8 KiB read.
        let text = format!("{}ñ{}🚀 done", "a".repeat(8191), "b".repeat(8189));
        let bytes = text.as_bytes();
        let chunks = bytes.chunks(8192).map(<[u8]>::to_vec).collect();
        assert_eq!(drain_capped(Chunks(chunks), OUTPUT_CAP), text);
        // The cap counts bytes and keeps reading to the end.
        let chunks = bytes.chunks(8192).map(<[u8]>::to_vec).collect();
        assert_eq!(drain_capped(Chunks(chunks), 10), "aaaaaaaaaa");
    }

    #[test]
    fn runner_times_out() {
        let err =
            run_timed_with(Path::new("sh"), Path::new("."), &["-c"], &["sleep 10"]).unwrap_err();
        assert!(err.contains("timed out after 5 seconds"), "{err}");
    }
}
