//! Running shell commands: in the foreground with output streamed line by
//! line, or in the background, where output is buffered until the model reads
//! it with `bash_output`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStdout};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::agent::Command;

/// Output kept per background shell; older output is dropped first.
const MAX_BACKGROUND_BYTES: usize = 1 << 20;
/// Foreground output kept for the result: more than the 30k-char tool cap
/// even at 4 bytes a char; the rest is still streamed, but only counted.
const MAX_FOREGROUND_BYTES: usize = 128 << 10;
/// Output tail a finished shell's notification carries; `bash_output` still
/// reads the rest.
const MAX_NOTIFY_BYTES: usize = 6 << 10;
/// A partial line this long is streamed without waiting for its newline.
const MAX_PENDING_BYTES: usize = 4096;

/// Process groups of the background shells running now, in any session of
/// this process, so a program can end them all before it exits (see
/// [`kill_background_shells`]): `exit` and signals skip the destructors that
/// would stop them.
static LIVE: Mutex<BTreeSet<u32>> = Mutex::new(BTreeSet::new());

/// Ends what the chats of this process still run: their engines and
/// background shells, with what those started. For a program about to exit.
pub fn end_processes() {
    crate::acp::end_engines();
    kill_background_shells();
}

/// Kills every background shell still running, with what it started; the
/// shells' own tasks may not get to run again.
fn kill_background_shells() {
    #[cfg(unix)]
    for pid in std::mem::take(&mut *LIVE.lock().unwrap()) {
        // SAFETY: plain syscall; pid leads the process group of a shell
        // that was still running when it was listed.
        unsafe { libc::killpg(pid as libc::pid_t, libc::SIGKILL) };
    }
}

fn spawn(command: &str, cwd: &std::path::Path) -> Result<(Child, ChildStdout)> {
    let mut cmd = tokio::process::Command::new("bash");
    cmd.arg("-c")
        // Merge stderr into stdout so output keeps its order.
        .arg(format!("exec 2>&1\n{command}"))
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true);
    // Its own process group, so killing it also stops what it started
    // (a dev server's children, a pipeline).
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd.spawn().context("failed to spawn bash")?;
    let stdout = child.stdout.take().expect("piped stdout");
    Ok((child, stdout))
}

/// Kills the child and its process group.
pub(crate) async fn kill(child: &mut Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        // SAFETY: plain syscall; pid is our child's, which leads its own group.
        unsafe { libc::killpg(pid as libc::pid_t, libc::SIGKILL) };
    }
    let _ = child.kill().await;
}

/// How a background shell ended.
enum Outcome {
    Code(i32),
    Signal,
    /// Stopped from the UI.
    Killed,
    /// Waiting for it failed.
    Failed(String),
}

impl Outcome {
    fn of(status: ExitStatus) -> Self {
        status.code().map_or(Self::Signal, Self::Code)
    }

    /// The status `bash_output` and the task list show.
    fn describe(&self) -> String {
        match self {
            Self::Code(0) => "exited with code 0".into(),
            Self::Code(c) => format!("exit code {c}"),
            Self::Signal => "failed (killed by a signal)".into(),
            Self::Killed => "killed".into(),
            Self::Failed(e) => format!("failed: {e}"),
        }
    }

    /// The `<status>` of its notification, and the end of its summary.
    fn status(&self) -> (&'static str, String) {
        match self {
            Self::Code(0) => ("completed", "completed (exit code 0)".into()),
            Self::Code(c) => ("failed", format!("failed with exit code {c}")),
            Self::Signal => ("failed", "failed (killed by a signal)".into()),
            Self::Killed => ("killed", "was stopped".into()),
            Self::Failed(e) => ("failed", format!("failed: {e}")),
        }
    }
}

/// What the model is told when a background shell ends: ZCode's summary
/// wording and the tail of its output.
fn notification(id: &str, command: &str, outcome: &Outcome, buf: &OutputBuf) -> String {
    use crate::tasks::escape;
    let (status, ending) = outcome.status();
    // Only what the model has not read: the rest it already has.
    let unread = &buf.text[buf.read.max(buf.start) - buf.start..];
    let tail = crate::tasks::tail(unread, MAX_NOTIFY_BYTES);
    let omitted = buf.start.saturating_sub(buf.read) + unread.len() - tail.len();
    let mut result = String::new();
    if omitted > 0 {
        result.push_str(&format!(
            "[{omitted} earlier unread bytes of output omitted]\n"
        ));
    }
    result.push_str(if tail.trim().is_empty() {
        "(no new output)"
    } else {
        tail.trim_end()
    });
    [
        crate::tasks::NOTIFICATION.to_string(),
        format!("<task-id>{}</task-id>", escape(id)),
        format!("<status>{status}</status>"),
        format!(
            "<summary>{}</summary>",
            escape(&format!("Background command \"{command}\" {ending}"))
        ),
        "<note>Read the output not shown here with bash_output; the shell stays known until you read it.</note>".into(),
        format!("<result>{}</result>", escape(&result)),
        "</task-notification>".into(),
    ]
    .join("\n")
}

/// Splits streamed bytes into whole lines for `on_output`.
struct LineSplitter {
    pending: Vec<u8>,
}

impl LineSplitter {
    fn push(&mut self, bytes: &[u8], on_output: &mut (dyn FnMut(&str) + Send)) {
        self.pending.extend_from_slice(bytes);
        let cut = match self.pending.iter().rposition(|&b| b == b'\n') {
            Some(nl) => nl + 1,
            None if self.pending.len() >= MAX_PENDING_BYTES => {
                // Never split a character: step back over continuation bytes.
                let mut cut = self.pending.len() - MAX_PENDING_BYTES;
                let floor = cut.saturating_sub(3);
                while cut > floor && cut > 0 && self.pending[cut] & 0b1100_0000 == 0b1000_0000 {
                    cut -= 1;
                }
                cut
            }
            None => return,
        };
        let rest = self.pending.split_off(cut);
        Self::emit(&self.pending, on_output);
        self.pending = rest;
    }
    fn finish(&mut self, on_output: &mut (dyn FnMut(&str) + Send)) {
        Self::emit(&self.pending, on_output);
        self.pending.clear();
    }

    /// Every piece passed here ends at a line break or a character
    /// boundary, so invalid bytes become U+FFFD and decoding goes on after
    /// them; nothing is dropped.
    fn emit(bytes: &[u8], on_output: &mut (dyn FnMut(&str) + Send)) {
        if !bytes.is_empty() {
            on_output(&String::from_utf8_lossy(bytes));
        }
    }
}

/// Reads what a process that ended left in its output, until the output
/// closes (something it started may hold it open) or a moment passes.
async fn drain(
    stdout: &mut ChildStdout,
    lines: &mut LineSplitter,
    on_output: &mut (dyn FnMut(&str) + Send),
) {
    let mut chunk = [0u8; 8192];
    let deadline = tokio::time::Instant::now() + Duration::from_millis(200);
    while let Ok(Ok(n)) = tokio::time::timeout_at(deadline, stdout.read(&mut chunk)).await {
        if n == 0 {
            return;
        }
        lines.push(&chunk[..n], on_output);
    }
}

/// Runs `command` to completion (or timeout/cancel), streaming its output.
pub async fn run(
    command: &str,
    cwd: &std::path::Path,
    timeout: Duration,
    cancel: &CancellationToken,
    on_output: &mut (dyn FnMut(&str) + Send),
) -> Result<String> {
    run_inner(command, cwd, timeout, cancel, on_output, None)
        .await
        .map(|(text, _, _)| text)
}

/// Like [`run`], but also writes every byte of stdout+stderr (and the final
/// status line) to `full_output`, before the model-facing capture cap applies.
pub async fn run_to_file(
    command: &str,
    cwd: &std::path::Path,
    timeout: Duration,
    cancel: &CancellationToken,
    on_output: &mut (dyn FnMut(&str) + Send),
    full_output: Option<&Path>,
) -> Result<(String, crate::tools::output::Capture, Option<PathBuf>)> {
    run_inner(command, cwd, timeout, cancel, on_output, full_output).await
}

async fn run_inner(
    command: &str,
    cwd: &std::path::Path,
    timeout: Duration,
    cancel: &CancellationToken,
    on_output: &mut (dyn FnMut(&str) + Send),
    full_output: Option<&Path>,
) -> Result<(String, crate::tools::output::Capture, Option<PathBuf>)> {
    if cancel.is_cancelled() {
        bail!("cancelled by user");
    }
    let (mut child, mut stdout) = spawn(command, cwd)?;
    let mut transcript = full_output.and_then(|path| {
        let file = crate::tools::output::OutputFile::create(path.to_path_buf());
        if !file.available() { None } else { Some(file) }
    });
    let mut buf = Vec::new();
    let mut omitted = 0usize;
    let mut capture = crate::tools::output::Capture::default();
    let mut lines = LineSplitter {
        pending: Vec::new(),
    };
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);
    let mut chunk = [0u8; 8192];
    let mut open = true;
    let ending = loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                kill(&mut child).await;
                bail!("cancelled by user");
            }
            _ = &mut deadline => {
                kill(&mut child).await;
                break format!("[timed out after {}s]", timeout.as_secs());
            }
            n = stdout.read(&mut chunk), if open => {
                let n = n?;
                if n == 0 { open = false; continue; }
                let keep = n.min(MAX_FOREGROUND_BYTES.saturating_sub(buf.len()));
                buf.extend_from_slice(&chunk[..keep]);
                omitted += n - keep;
                if let Some(file) = &mut transcript { file.write(&chunk[..n]); }
                let mut emit = |text: &str| {
                    capture.push(text);
                    on_output(text);
                };
                lines.push(&chunk[..n], &mut emit);
            }
            status = child.wait(), if !open => {
                let status = status?;
                break if status.success() { String::new() } else { format!("[{}]", Outcome::of(status).describe()) };
            }
        }
    };
    let mut emit = |text: &str| {
        capture.push(text);
        on_output(text);
    };
    lines.finish(&mut emit);
    drop(emit);
    capture.push(&ending);
    if let Some(file) = &mut transcript {
        file.finish(&ending);
    }
    let mut out = String::from_utf8_lossy(&buf).into_owned();
    if out.trim().is_empty() {
        out = "(no output)".into();
    }
    if omitted > 0 {
        out.push_str(&format!("\n… [{omitted} more bytes of output omitted]"));
    }
    if !ending.is_empty() {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&ending);
    }
    let path = transcript
        .as_ref()
        .filter(|f| f.available())
        .map(|f| f.path.clone());
    Ok((out, capture.finish(), path))
}

/// Output of a background shell. Offsets are absolute, counted from its start.
#[derive(Default)]
struct OutputBuf {
    text: String,
    /// Absolute offset of `text[0]`; older output was dropped.
    start: usize,
    /// How far the model has read.
    read: usize,
    /// Absolute line offset of the next new output.
    lines: usize,
    /// Set once the process has ended.
    exit: Option<String>,
    /// Unix milliseconds `exit` was set at.
    ended_ms: u64,
}

impl OutputBuf {
    fn push(&mut self, s: &str) {
        self.lines += s.bytes().filter(|&b| b == b'\n').count();
        self.text.push_str(s);
        if self.text.len() > MAX_BACKGROUND_BYTES {
            let mut cut = self.text.len() - MAX_BACKGROUND_BYTES;
            while !self.text.is_char_boundary(cut) {
                cut += 1;
            }
            self.text.drain(..cut);
            self.start += cut;
        }
    }

    /// Output not yet read, and marks it read.
    fn take_new(&mut self) -> (String, usize) {
        let dropped = self.start.saturating_sub(self.read);
        let from = self.read.max(self.start) - self.start;
        let new = self.text[from..].to_string();
        self.read = self.start + self.text.len();
        (new, dropped)
    }
}

struct Background {
    command: String,
    /// What the model said it is for; empty if it said nothing.
    description: String,
    output: Arc<Mutex<OutputBuf>>,
    /// Complete stdout+stderr, independent of the bounded model-facing buffer.
    full_output: Option<PathBuf>,
    exposed: std::sync::atomic::AtomicBool,
    stop: CancellationToken,
    started_ms: u64,
}

impl Drop for Background {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

/// Background shells started this session: a handle shared with
/// [`crate::SessionHandle`], so a UI can list and stop them. They are killed
/// by [`Shells::kill_all`], or when the last handle is dropped.
#[derive(Clone, Default)]
pub struct Shells(Arc<Mutex<ShellsState>>);

#[derive(Default)]
struct ShellsState {
    next: u32,
    /// Shells not read to their end or killed by the model, ended or not.
    running: BTreeMap<String, Background>,
    /// Notifications of shells that ended, by shell id, for the agent.
    done: Vec<(String, String)>,
    /// Wakes the session loop, so a notification that arrives while no turn
    /// runs starts one. Only the shells of an agent a session runs have it:
    /// without a session, nobody could be told.
    wake: Option<mpsc::WeakUnboundedSender<Command>>,
    /// Bumped when a shell starts, has output, ends or is forgotten.
    signal: Option<crate::tasks::Signal>,
}

impl ShellsState {
    fn bump(&self) {
        if let Some(s) = &self.signal {
            s.bump();
        }
    }
}

impl Shells {
    /// Starts `command` in the background and returns its id.
    pub fn start(&self, command: &str, cwd: &std::path::Path) -> Result<String> {
        self.start_described(command, "", cwd)
    }

    /// Starts `command`, which `description` says what it is for, in the
    /// background and returns its id.
    pub fn start_described(
        &self,
        command: &str,
        description: &str,
        cwd: &std::path::Path,
    ) -> Result<String> {
        self.start_described_in(command, description, cwd, None)
    }

    /// Starts a background command and tees its complete output to `dir`.
    pub fn start_described_in(
        &self,
        command: &str,
        description: &str,
        cwd: &std::path::Path,
        output_dir: Option<&Path>,
    ) -> Result<String> {
        let (mut child, mut stdout) = spawn(command, cwd)?;
        let mut full_output =
            output_dir.and_then(|dir| crate::tools::output::output_file(dir).ok());
        let mut transcript = full_output.as_ref().and_then(|path| {
            let file = crate::tools::output::OutputFile::create(path.clone());
            if !file.available() { None } else { Some(file) }
        });
        if transcript.is_none() {
            // Don't expose a path whose file could not be opened.
            full_output = None;
        }
        let mut state = self.0.lock().unwrap();
        state.next += 1;
        let id = format!("shell_{}", state.next);
        let output = Arc::new(Mutex::new(OutputBuf::default()));
        let stop = CancellationToken::new();
        let (out, token) = (output.clone(), stop.clone());
        let signal = state.signal.clone();
        let pid = child.id();
        if let Some(pid) = pid {
            LIVE.lock().unwrap().insert(pid);
        }
        let (shells, name) = (Arc::downgrade(&self.0), id.clone());
        let cmd = command.to_string();
        let completed_output = full_output.clone();
        tokio::spawn(async move {
            let mut lines = LineSplitter {
                pending: Vec::new(),
            };
            let mut push = |s: &str| {
                out.lock().unwrap().push(s);
                if let Some(file) = &mut transcript {
                    file.write(s.as_bytes());
                }
                if let Some(s) = &signal {
                    s.bump_output();
                }
            };
            let mut chunk = [0u8; 8192];
            let outcome = loop {
                tokio::select! {
                    _ = token.cancelled() => {
                        kill(&mut child).await;
                        break Outcome::Killed;
                    }
                    // The process ended: the shell ended, even if something
                    // it started still holds its output open.
                    status = child.wait() => {
                        drain(&mut stdout, &mut lines, &mut push).await;
                        break match status {
                            Ok(s) => Outcome::of(s),
                            Err(e) => Outcome::Failed(e.to_string()),
                        };
                    }
                    n = stdout.read(&mut chunk) => match n {
                        Ok(n) if n > 0 => lines.push(&chunk[..n], &mut push),
                        _ => {
                            // Its output closed but it may still run (it sent
                            // it elsewhere): wait for it to end.
                            let status = tokio::select! {
                                _ = token.cancelled() => {
                                    kill(&mut child).await;
                                    break Outcome::Killed;
                                }
                                s = child.wait() => s,
                            };
                            break match status {
                                Ok(s) => Outcome::of(s),
                                Err(e) => Outcome::Failed(e.to_string()),
                            };
                        }
                    }
                }
            };
            lines.finish(&mut push);
            if let Some(file) = &mut transcript {
                if !matches!(outcome, Outcome::Code(0)) {
                    file.write(format!("\n[{}]\n", outcome.describe()).as_bytes());
                }
                file.finish("");
            }
            drop(transcript);
            if let Some(pid) = pid {
                LIVE.lock().unwrap().remove(&pid);
            }
            // Nobody to tell once the shells are gone.
            let Some(shells) = shells.upgrade() else {
                return;
            };
            let wake = {
                let mut state = shells.lock().unwrap();
                let mut buf = out.lock().unwrap();
                let exposed = crate::tools::output::needs_trim(&buf.text)
                    || state
                        .running
                        .get(&name)
                        .is_some_and(|s| s.exposed.load(std::sync::atomic::Ordering::Relaxed));
                if let Some(path) = &completed_output
                    && !exposed
                {
                    let _ = std::fs::remove_file(path);
                }
                buf.exit = Some(outcome.describe());
                buf.ended_ms = crate::session::now_ms();
                state.bump();
                // Gone from `running` means the model read it to the end or
                // killed it, or the session cleared it: no news to bring.
                if !state.running.contains_key(&name) || state.wake.is_none() {
                    return;
                }
                let text = notification(&name, &cmd, &outcome, &buf);
                state.done.push((name.clone(), text));
                state.wake.as_ref().and_then(|w| w.upgrade())
            };
            if let Some(w) = wake {
                let _ = w.send(Command::RunPending);
            }
        });
        state.running.insert(
            id.clone(),
            Background {
                command: command.to_string(),
                description: description.trim().to_string(),
                output,
                full_output,
                exposed: std::sync::atomic::AtomicBool::new(false),
                stop,
                started_ms: crate::session::now_ms(),
            },
        );
        state.bump();
        Ok(id)
    }

    /// New output of a background shell since the last read, with its status.
    pub fn read(&self, id: &str) -> Result<String> {
        self.read_with_file(id).map(|(text, _, _)| text)
    }

    /// Like [`read`], plus the complete transcript, when this shell has one.
    pub fn read_with_file(&self, id: &str) -> Result<(String, Option<PathBuf>, usize)> {
        let mut state = self.0.lock().unwrap();
        let Some(shell) = state.running.get(id) else {
            bail!("no background shell '{id}'{}", state.list_hint());
        };
        let full_output = shell.full_output.clone();
        let (line_offset, new, dropped, exit) = {
            let mut buf = shell.output.lock().unwrap();
            let from = buf.read.max(buf.start) - buf.start;
            let start = buf.lines
                - buf.text[from..]
                    .bytes()
                    .filter(|&byte| byte == b'\n')
                    .count();
            let (new, dropped) = buf.take_new();
            (start, new, dropped, buf.exit.clone())
        };
        let mut out = String::new();
        if dropped > 0 {
            out.push_str(&format!("[{dropped} bytes of older output dropped]\n"));
        }
        out.push_str(if new.is_empty() {
            "(no new output)"
        } else {
            &new
        });
        if !out.ends_with('\n') {
            out.push('\n');
        }
        match exit {
            Some(ref e) => {
                out.push_str(&format!("[{id} {e}]"));
            }
            None => out.push_str(&format!("[{id} still running]")),
        }
        let exposed = crate::tools::output::needs_trim(&out);
        if exposed {
            shell
                .exposed
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        if exit.is_some() {
            state.running.remove(id);
            state.done.retain(|(done, _)| done != id);
            state.bump();
        }
        Ok((out, full_output, line_offset))
    }

    pub fn kill(&self, id: &str) -> Result<String> {
        let mut state = self.0.lock().unwrap();
        let Some(shell) = state.running.remove(id) else {
            bail!("no background shell '{id}'{}", state.list_hint());
        };
        let done = shell.output.lock().unwrap().exit.is_some();
        state.done.retain(|(done, _)| done != id);
        state.bump();
        Ok(if done {
            format!("{id} had already finished: {}", shell.command)
        } else {
            format!("Killed {id}: {}", shell.command)
        })
    }

    /// Kills every background shell and forgets them, and their news.
    pub fn kill_all(&self) {
        let mut state = self.0.lock().unwrap();
        state.running.clear();
        state.done.clear();
        state.bump();
    }

    /// Has `signal` bumped whenever the list of shells changes.
    pub(crate) fn set_signal(&self, signal: crate::tasks::Signal) {
        self.0.lock().unwrap().signal = Some(signal);
    }

    /// Lets the session loop be woken when a shell ends; see [`Self::take_finished`].
    pub fn set_wake(&self, wake: mpsc::WeakUnboundedSender<Command>) {
        self.0.lock().unwrap().wake = Some(wake);
    }

    /// The notifications of the shells that ended since the last call.
    pub fn take_finished(&self) -> Vec<String> {
        let done = std::mem::take(&mut self.0.lock().unwrap().done);
        done.into_iter().map(|(_, text)| text).collect()
    }

    /// Whether a shell is still running: its end will start a turn.
    pub fn any_running(&self) -> bool {
        let state = self.0.lock().unwrap();
        state
            .running
            .values()
            .any(|s| s.output.lock().unwrap().exit.is_none())
    }

    /// Whether a shell ended and the model has not been told.
    pub fn has_finished(&self) -> bool {
        !self.0.lock().unwrap().done.is_empty()
    }

    /// The background shells, oldest first, without their output (see
    /// [`Self::output`]).
    pub fn tasks(&self) -> Vec<crate::tasks::TaskInfo> {
        let state = self.0.lock().unwrap();
        state
            .running
            .iter()
            .map(|(id, shell)| {
                let buf = shell.output.lock().unwrap();
                crate::tasks::TaskInfo {
                    id: id.clone(),
                    kind: crate::tasks::TaskKind::Shell,
                    title: if shell.description.is_empty() {
                        shell.command.clone()
                    } else {
                        shell.description.clone()
                    },
                    command: if shell.description.is_empty() {
                        String::new()
                    } else {
                        shell.command.clone()
                    },
                    running: buf.exit.is_none(),
                    status: buf.exit.clone().unwrap_or_default(),
                    started_ms: shell.started_ms,
                    ended_ms: buf.ended_ms,
                    ..Default::default()
                }
            })
            .collect()
    }

    /// The latest output of background shell `id`, at most
    /// [`crate::tasks::MAX_TASK_OUTPUT`] bytes.
    pub fn output(&self, id: &str) -> Option<String> {
        let state = self.0.lock().unwrap();
        let buf = state.running.get(id)?.output.lock().unwrap();
        Some(crate::tasks::tail(&buf.text, crate::tasks::MAX_TASK_OUTPUT).to_string())
    }

    /// Stops background shell `id`, which stays listed as killed until the
    /// model reads it; false if there is none running with that id.
    pub fn stop(&self, id: &str) -> bool {
        let state = self.0.lock().unwrap();
        match state.running.get(id) {
            Some(shell) if shell.output.lock().unwrap().exit.is_none() => {
                shell.stop.cancel();
                true
            }
            _ => false,
        }
    }
}

impl ShellsState {
    fn list_hint(&self) -> String {
        if self.running.is_empty() {
            return "; none are running".into();
        }
        let ids: Vec<&str> = self.running.keys().map(String::as_str).collect();
        format!("; known: {}", ids.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splitter_emits_whole_lines() {
        let mut got = Vec::new();
        let mut f = |s: &str| got.push(s.to_string());
        let mut l = LineSplitter {
            pending: Vec::new(),
        };
        l.push(b"a\nb", &mut f);
        l.push(b"c\nd\n", &mut f);
        l.push(b"tail", &mut f);
        l.finish(&mut f);
        assert_eq!(got, ["a\n", "bc\nd\n", "tail"]);
    }

    #[test]
    fn buffer_drops_oldest_and_reports_it() {
        let mut b = OutputBuf::default();
        b.push(&"x".repeat(MAX_BACKGROUND_BYTES));
        b.push("yz");
        let (new, dropped) = b.take_new();
        assert_eq!(dropped, 2);
        assert!(new.ends_with("yz") && new.len() == MAX_BACKGROUND_BYTES);
        b.push("more");
        assert_eq!(b.take_new(), ("more".to_string(), 0));
    }

    #[tokio::test]
    async fn streams_lines_as_they_arrive() {
        let dir = std::env::temp_dir();
        let start = std::time::Instant::now();
        let mut first_at = None;
        let mut chunks = Vec::new();
        let mut f = |s: &str| {
            first_at.get_or_insert(start.elapsed());
            chunks.push(s.to_string());
        };
        let out = run(
            "echo one; sleep 1; echo two",
            &dir,
            Duration::from_secs(10),
            &CancellationToken::new(),
            &mut f,
        )
        .await
        .unwrap();
        assert_eq!(out, "one\ntwo\n");
        assert_eq!(chunks, ["one\n", "two\n"]);
        assert!(first_at.unwrap() < Duration::from_millis(800));
    }

    #[tokio::test]
    async fn timeout_fires_after_the_output_closes() {
        let t = std::time::Instant::now();
        let out = run(
            "echo hi; exec >/dev/null 2>&1; sleep 30",
            &std::env::temp_dir(),
            Duration::from_secs(1),
            &CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
        assert!(
            out.contains("hi") && out.contains("timed out after 1s"),
            "{out}"
        );
        assert!(t.elapsed() < Duration::from_secs(5));
        // And a normal exit after closing the output still reports its status.
        let out = run(
            "exec >/dev/null 2>&1; exit 3",
            &std::env::temp_dir(),
            Duration::from_secs(5),
            &CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
        assert!(out.contains("exit") && out.contains('3'), "{out}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelling_streaming_shell_stops_its_children_only() {
        let dir = std::env::temp_dir();
        let marker = dir.join(format!("agentex-cancel-child-{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        let cmd = format!("(echo ready; sleep 1; touch '{}') & wait", marker.display());
        let cancel = CancellationToken::new();
        let other = CancellationToken::new();
        let timeout = Duration::from_secs(10);
        let mut stop = |_: &str| cancel.cancel();
        let mut ignore = |_: &str| {};
        let (stopped, independent) = tokio::join!(
            tokio::time::timeout(
                Duration::from_secs(2),
                run(&cmd, &dir, timeout, &cancel, &mut stop)
            ),
            run("sleep 1.5; echo done", &dir, timeout, &other, &mut ignore),
        );
        assert!(
            stopped
                .unwrap()
                .unwrap_err()
                .to_string()
                .contains("cancelled")
        );
        assert!(independent.unwrap().contains("done"));
        assert!(!marker.exists(), "a child continued after cancellation");
    }

    #[tokio::test]
    async fn timeout_keeps_output_and_kills_children() {
        let dir = std::env::temp_dir();
        let marker = dir.join(format!("agentex-shell-{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        let cmd = format!("echo started; (sleep 2; touch {}) & wait", marker.display());
        let out = run(
            &cmd,
            &dir,
            Duration::from_secs(1),
            &CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
        assert!(
            out.contains("started") && out.contains("timed out after 1s"),
            "{out}"
        );
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(!marker.exists(), "child of the killed command kept running");
    }

    #[tokio::test]
    async fn full_transcript_exceeds_the_foreground_capture_cap() {
        let path = std::env::temp_dir().join(format!("agentex-full-output-{}", std::process::id()));
        let out = run_to_file(
            "for i in $(seq 1 4000); do echo '0123456789012345678901234567890123456789'; done; echo END; exit 2",
            &std::env::temp_dir(),
            Duration::from_secs(10),
            &CancellationToken::new(),
            &mut |_| {},
            Some(&path),
        )
        .await
        .unwrap();
        assert!(out.0.contains("bytes of output omitted"));
        assert!(out.0.contains("exit code 2"), "{:?}", out.0);
        assert!(out.2.is_some());
        assert!(out.1.render(out.2.as_ref().unwrap()).contains("END"));
        assert!(
            out.1
                .render(out.2.as_ref().unwrap())
                .contains("exit code 2")
        );
        let full = std::fs::read_to_string(&path).unwrap();
        assert!(full.lines().count() > MAX_FOREGROUND_BYTES / 41);
        assert!(full.contains("END\n"));
        assert!(full.lines().last().unwrap().contains("exit code 2"));
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn background_shell_lifecycle() {
        let dir = std::env::temp_dir();
        let shells = Shells::default();
        let id = shells
            .start("echo ready; sleep 0.3; echo done", &dir)
            .unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
        let first = shells.read(&id).unwrap();
        assert!(
            first.contains("ready") && first.contains("still running"),
            "{first}"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
        let second = shells.read(&id).unwrap();
        assert!(
            !second.contains("ready")
                && second.contains("done")
                && second.contains("exited with code 0"),
            "{second}"
        );
        // Finished and read: gone.
        assert!(shells.read(&id).is_err());

        let id = shells.start("sleep 30", &dir).unwrap();
        assert!(shells.kill(&id).unwrap().starts_with("Killed"));
        assert!(shells.kill(&id).is_err());

        // A UI lists it, reads its output apart, and stops it; each change
        // bumps its signal.
        let signal = crate::tasks::Signal::default();
        let seen = signal.subscribe();
        let seen_output = signal.subscribe_output();
        shells.set_signal(signal);
        let id = shells.start("echo hi; sleep 30", &dir).unwrap();
        let after_start = *seen.borrow();
        assert!(after_start >= 1);
        tokio::time::sleep(Duration::from_millis(150)).await;
        let tasks = shells.tasks();
        assert_eq!(tasks.len(), 1);
        assert!(tasks[0].running && tasks[0].output.is_empty(), "{tasks:?}");
        assert_eq!(shells.output(&id).as_deref(), Some("hi\n"));
        // Its output is not a change of the list (the one more that may come
        // is the shell killed above, ending).
        assert!(*seen.borrow() <= after_start + 1, "{}", *seen.borrow());
        assert!(*seen_output.borrow() >= 1);
        assert_eq!(tasks[0].title, "echo hi; sleep 30");
        let before = *seen.borrow();
        assert!(shells.stop(&id));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(*seen.borrow() > before, "its end bumps the signal");
        let tasks = shells.tasks();
        assert!(
            !tasks[0].running && tasks[0].status == "killed",
            "{tasks:?}"
        );
        assert!(!shells.stop(&id));
        shells.kill_all();
        assert!(shells.tasks().is_empty());
    }

    /// A shell wired like the main agent's: its notifications wake `rx`.
    fn waking() -> (
        Shells,
        mpsc::UnboundedSender<Command>,
        mpsc::UnboundedReceiver<Command>,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        let shells = Shells::default();
        shells.set_wake(tx.downgrade());
        (shells, tx, rx)
    }

    #[tokio::test]
    async fn ended_shell_notifies_once_and_wakes() {
        let dir = std::env::temp_dir();
        let (shells, _tx, mut rx) = waking();
        let id = shells.start("echo hi; exit 3", &dir).unwrap();
        let cmd = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await;
        assert!(matches!(cmd, Ok(Some(Command::RunPending))));
        assert!(shells.has_finished());
        let done = shells.take_finished();
        assert_eq!(done.len(), 1);
        let text = &done[0];
        assert!(text.starts_with("<task-notification>"), "{text}");
        assert!(text.contains(&format!("<task-id>{id}</task-id>")), "{text}");
        assert!(text.contains("<status>failed</status>"), "{text}");
        assert!(
            text.contains("Background command \"echo hi; exit 3\" failed with exit code 3"),
            "{text}"
        );
        assert!(text.contains("<result>hi</result>"), "{text}");
        assert!(!shells.has_finished());
        // Still readable: the notification doesn't mark its output read.
        assert!(shells.read(&id).unwrap().contains("hi"));
    }

    #[tokio::test]
    async fn a_finished_shell_lists_its_description_and_keeps_its_output() {
        let dir = std::env::temp_dir();
        let shells = Shells::default();
        let loud = shells
            .start_described("echo built ok", "Build it", &dir)
            .unwrap();
        let quiet = shells.start("true", &dir).unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while shells.tasks().iter().any(|t| t.running) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("both end");
        let tasks = shells.tasks();
        let find = |id: &str| tasks.iter().find(|t| t.id == id).unwrap();
        // The description is the title, the command comes apart.
        assert_eq!(
            (find(&loud).title.as_str(), find(&loud).command.as_str()),
            ("Build it", "echo built ok")
        );
        assert_eq!(
            (find(&quiet).title.as_str(), find(&quiet).command.as_str()),
            ("true", "")
        );
        // What it printed is still there, and silence is an empty string:
        // the UI says "No output", not "yet".
        assert_eq!(shells.output(&loud).as_deref(), Some("built ok\n"));
        assert_eq!(shells.output(&quiet).as_deref(), Some(""));
    }

    #[tokio::test]
    async fn read_or_killed_shells_are_not_notified() {
        let dir = std::env::temp_dir();
        let (shells, _tx, mut rx) = waking();
        // Ended, notified, then read to the end before the model took it.
        let id = shells.start("echo hi", &dir).unwrap();
        assert!(rx.recv().await.is_some());
        assert!(shells.read(&id).unwrap().contains("exited with code 0"));
        assert!(!shells.has_finished());
        // Killed by the model.
        let id = shells.start("sleep 30", &dir).unwrap();
        shells.kill(&id).unwrap();
        // Cleared with the session.
        shells.start("sleep 30", &dir).unwrap();
        shells.kill_all();
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(!shells.has_finished() && rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn stopped_shell_notifies_as_killed() {
        let dir = std::env::temp_dir();
        let (shells, _tx, mut rx) = waking();
        let id = shells.start("echo up; sleep 30", &dir).unwrap();
        // Its output arrived, so the stop can't beat the echo.
        tokio::time::timeout(Duration::from_secs(5), async {
            while shells.output(&id).as_deref() != Some("up\n") {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("output");
        assert!(shells.stop(&id));
        assert!(rx.recv().await.is_some());
        let text = shells.take_finished().remove(0);
        assert!(text.contains("<status>killed</status>"), "{text}");
        assert!(text.contains("\" was stopped"), "{text}");
        assert!(text.contains("<result>up</result>"), "{text}");
    }

    #[tokio::test]
    async fn shells_without_a_session_say_nothing() {
        // Shells without a session have no wake: nobody could be told.
        let shells = Shells::default();
        shells.start("echo hi", &std::env::temp_dir()).unwrap();
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(!shells.has_finished());
    }

    #[test]
    fn notification_keeps_the_tail_of_long_output() {
        let mut buf = OutputBuf::default();
        buf.push(&format!("{}end", "x".repeat(MAX_NOTIFY_BYTES * 2)));
        let text = notification("shell_1", "make <all>", &Outcome::Code(0), &buf);
        // The buffer is twice the cap plus "end"; the cap's worth stays.
        let omitted = MAX_NOTIFY_BYTES + 3;
        assert!(
            text.contains(&format!("[{omitted} earlier unread bytes")),
            "{}",
            &text[..300]
        );
        assert!(text.contains("make &lt;all&gt;"));
        assert!(
            text.contains("xend</result>"),
            "{}",
            &text[text.len() - 100..]
        );
        assert!(text.len() < MAX_NOTIFY_BYTES + 600);
    }

    #[test]
    fn notification_skips_what_the_model_read() {
        let mut buf = OutputBuf::default();
        buf.push("old\n");
        buf.take_new();
        buf.push("new\n");
        let text = notification("shell_1", "x", &Outcome::Code(0), &buf);
        assert!(text.contains("<result>new</result>"), "{text}");
        buf.take_new();
        let text = notification("shell_1", "x", &Outcome::Code(0), &buf);
        assert!(text.contains("<result>(no new output)</result>"), "{text}");
    }

    #[test]
    fn output_offsets_are_the_starting_line_of_each_chunk() {
        let mut buf = OutputBuf::default();
        buf.push("one\ntwo\n");
        assert_eq!(buf.lines, 2);
        buf.take_new();
        buf.push("three\nfour\n");
        assert_eq!(buf.lines, 4);
        buf.take_new();
        buf.push("five");
        assert_eq!(buf.lines, 4);
    }

    #[tokio::test]
    async fn read_with_file_reports_the_chunks_starting_line() {
        let shells = Shells::default();
        let id = shells
            .start(
                "printf 'one\\ntwo\\n'; sleep 1; printf 'three\\n'; sleep 30",
                &std::env::temp_dir(),
            )
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while shells.0.lock().unwrap().running[&id]
            .output
            .lock()
            .unwrap()
            .lines
            < 2
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "first chunk missing"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let (first, _, offset) = shells.read_with_file(&id).unwrap();
        assert_eq!(first, "one\ntwo\n[shell_1 still running]");
        assert_eq!(offset, 0);
        while shells.0.lock().unwrap().running[&id]
            .output
            .lock()
            .unwrap()
            .lines
            < 3
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "second chunk missing"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let (second, _, offset) = shells.read_with_file(&id).unwrap();
        assert_eq!(second, "three\n[shell_1 still running]");
        assert_eq!(offset, 2);
        shells.kill(&id).unwrap();
    }

    #[test]
    fn outcomes_use_zcodes_wording() {
        assert_eq!(Outcome::Code(0).status().1, "completed (exit code 0)");
        assert_eq!(Outcome::Code(2).status().1, "failed with exit code 2");
        assert_eq!(Outcome::Killed.status(), ("killed", "was stopped".into()));
        let signal = crate::tasks::TaskInfo {
            status: Outcome::Signal.describe(),
            ..Default::default()
        };
        assert!(signal.failed() && !signal.stopped());
        assert_eq!(Outcome::Signal.status().0, "failed");
    }

    #[tokio::test]
    async fn foreground_keeps_only_the_head_of_huge_output() {
        let out = run(
            "head -c 1000000 /dev/zero | tr '\\0' x",
            &std::env::temp_dir(),
            Duration::from_secs(30),
            &CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
        let omitted = 1_000_000 - MAX_FOREGROUND_BYTES;
        assert!(out.starts_with(&"x".repeat(MAX_FOREGROUND_BYTES)));
        assert!(
            out.ends_with(&format!("[{omitted} more bytes of output omitted]")),
            "{}",
            &out[out.len() - 80..]
        );
    }
    #[test]
    fn preserves_utf8_across_raw_read_boundaries() {
        for character in ["✓", "─", "é", "界"] {
            let encoded = character.as_bytes();
            for split in 1..encoded.len() {
                let mut splitter = LineSplitter {
                    pending: Vec::new(),
                };
                let mut output = String::new();
                splitter.push(&encoded[..split], &mut |s| output.push_str(s));
                assert_eq!(output, "");
                splitter.push(&encoded[split..], &mut |s| output.push_str(s));
                splitter.finish(&mut |s| output.push_str(s));
                assert_eq!(output, character);
            }
        }
    }

    #[test]
    fn preserves_utf8_at_the_pending_limit() {
        for character in ["✓", "─", "é", "界"] {
            for split in 1..character.len() {
                let mut splitter = LineSplitter {
                    pending: Vec::new(),
                };
                let mut output = String::new();
                let mut bytes = vec![b'a'; MAX_PENDING_BYTES + split - 1];
                bytes.extend_from_slice(character.as_bytes());
                splitter.push(&bytes, &mut |s| output.push_str(s));
                let before_finish = output.len();
                assert!(output.is_char_boundary(before_finish));
                splitter.finish(&mut |s| output.push_str(s));
                assert_eq!(
                    output,
                    format!("{}{}", "a".repeat(MAX_PENDING_BYTES + split - 1), character)
                );
            }
        }
    }

    #[test]
    fn invalid_bytes_become_replacement_and_decoding_goes_on() {
        let mut splitter = LineSplitter {
            pending: Vec::new(),
        };
        let mut output = String::new();
        splitter.push(b"caf\xe9 latin1 line\nnext line\n", &mut |s| {
            output.push_str(s)
        });
        splitter.finish(&mut |s| output.push_str(s));
        assert_eq!(output, "caf\u{FFFD} latin1 line\nnext line\n");
    }

    #[test]
    fn a_character_across_the_pending_cut_is_kept_whole() {
        // The cut point (len - MAX_PENDING_BYTES) lands inside the character.
        for character in ["✓", "─", "é", "界"] {
            for inside in 1..character.len() {
                let mut splitter = LineSplitter {
                    pending: Vec::new(),
                };
                let mut output = String::new();
                let mut bytes = vec![b'a'; 10];
                bytes.extend_from_slice(character.as_bytes());
                let tail = MAX_PENDING_BYTES - (character.len() - inside);
                bytes.extend(std::iter::repeat_n(b'b', tail));
                splitter.push(&bytes, &mut |s| output.push_str(s));
                splitter.finish(&mut |s| output.push_str(s));
                assert_eq!(
                    output,
                    format!("{}{}{}", "a".repeat(10), character, "b".repeat(tail)),
                    "{character} cut after {inside} bytes"
                );
                assert!(!output.contains('\u{FFFD}'));
            }
        }
    }
}
