//! A client for the Agent Client Protocol (ACP): JSON-RPC 2.0, one message
//! per line, over an agent's stdin and stdout. The agent is a separate
//! program (Antigravity's `agy acp`, say) that runs the loop and its own
//! tools; agentex is the client that sends prompts, answers its permission
//! requests and shows its `session/update` notifications.
//!
//! Only the transport and the message shapes live here, so any ACP agent can
//! reuse it; what an agent's updates mean to a session is its engine's job
//! (see [`crate::antigravity`]).

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin};
use tokio::sync::mpsc;

/// The protocol version agentex speaks.
pub const PROTOCOL_VERSION: u64 = 1;

/// JSON-RPC's "method not found", for requests agentex does not serve
/// (`fs/*`, `terminal/*`: it offers neither capability).
pub const METHOD_NOT_FOUND: i64 = -32601;

/// ACP's "authentication required" error code.
pub const AUTH_REQUIRED: i64 = -32000;

/// How much of what the agent writes to stderr is kept, for errors.
const STDERR_TAIL: usize = 4000;

/// An error a request was answered with.
#[derive(Clone, Debug, PartialEq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

impl std::error::Error for RpcError {}

/// One message from the agent.
#[derive(Clone, Debug, PartialEq)]
pub enum Incoming {
    /// A notification (`session/update`).
    Notification { method: String, params: Value },
    /// A request the client must answer (`session/request_permission`),
    /// with its id as the agent sent it (a number or a string).
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    /// The answer to one of the client's requests.
    Response {
        id: u64,
        result: Result<Value, RpcError>,
    },
}

/// Reads one line of the agent's output; `None` for what is not a JSON-RPC
/// message (a log line, a response to an id agentex never sends).
pub fn parse(line: &str) -> Option<Incoming> {
    let msg: Value = serde_json::from_str(line).ok()?;
    if let Some(method) = msg["method"].as_str() {
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        return Some(match msg.get("id").filter(|id| !id.is_null()) {
            Some(id) => Incoming::Request {
                id: id.clone(),
                method: method.to_string(),
                params,
            },
            None => Incoming::Notification {
                method: method.to_string(),
                params,
            },
        });
    }
    let id = msg["id"].as_u64()?;
    let result = match msg.get("error").filter(|e| !e.is_null()) {
        Some(e) => Err(RpcError {
            code: e["code"].as_i64().unwrap_or(0),
            message: e["message"].as_str().unwrap_or("error").to_string(),
        }),
        None => Ok(msg.get("result").cloned().unwrap_or(Value::Null)),
    };
    Some(Incoming::Response { id, result })
}

/// The text of an ACP content block, or of a list of them: `text` blocks,
/// and the `content` of a tool call's `{type: "content"}` entries.
pub fn text_of(content: &Value) -> String {
    match content {
        Value::Array(items) => items
            .iter()
            .map(text_of)
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Object(_) => match content["type"].as_str() {
            Some("text") => content["text"].as_str().unwrap_or("").to_string(),
            Some("content") => text_of(&content["content"]),
            _ => String::new(),
        },
        Value::String(s) => s.clone(),
        _ => String::new(),
    }
}

/// Bound the *whole* operation after Stop. An interrupt sent by the
/// read loop cannot help during startup, a blocked write or a stalled RPC.
pub(crate) async fn interruptible<T>(
    cancel: &tokio_util::sync::CancellationToken,
    operation: impl Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        biased;
        _ = async {
            cancel.cancelled().await;
            tokio::time::sleep(Duration::from_secs(1)).await;
        } => None,
        result = operation => Some(result),
    }
}

/// The CLIs running now, in any session of this process, for
/// [`end_engines`].
static LIVE: Mutex<BTreeSet<u32>> = Mutex::new(BTreeSet::new());

/// How long an engine asked to end has to finish writing its conversation.
#[cfg(unix)]
const END_GRACE: Duration = Duration::from_secs(1);

/// Ends every engine still running, with what it started. For a program
/// about to exit, which skips the destructors that would; it returns once
/// they are gone. The engine is asked first, so it can finish writing its
/// conversation. Closing its input is not enough: Claude Code lives on while
/// a background task runs.
pub(crate) fn end_engines() {
    // Held to the end: another exit path waits for this one, and no engine
    // starts meanwhile.
    let mut live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    #[cfg(unix)]
    {
        live.retain(|&pid| running(pid));
        if live.is_empty() {
            return;
        }
        let table = processes();
        for &pid in live.iter() {
            end_tree(pid, &table, libc::SIGTERM);
        }
        let deadline = std::time::Instant::now() + END_GRACE;
        while live.iter().any(|&pid| running(pid)) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        for &pid in live.iter().filter(|&&pid| running(pid)) {
            end_tree(pid, &processes(), libc::SIGKILL);
        }
    }
    live.clear();
}

/// Whether `pid` is a child of this process that hasn't ended. Leaves its
/// exit status for whoever waits for it.
#[cfg(unix)]
fn running(pid: u32) -> bool {
    // SAFETY: `info` is a plain C struct the call fills in; zeroed, it says
    // that no child ended.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let how = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
        libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, how) == 0 && info.si_pid() == 0
    }
}

/// Every process with its parent, or none if they can't be listed.
#[cfg(unix)]
fn processes() -> Vec<(u32, u32)> {
    let mut ps = std::process::Command::new("ps");
    ps.args(["-A", "-o", "pid=", "-o", "ppid="]);
    let out = crate::git::run_timed_for(ps, Duration::from_secs(1));
    let text = out.map(|o| o.stdout).unwrap_or_default();
    text.lines()
        .filter_map(|line| {
            let mut ids = line.split_whitespace().map(|id| id.parse().ok());
            Some((ids.next()??, ids.next()??))
        })
        .collect()
}

/// What `root` started and still has a parent under it, at any depth.
#[cfg(unix)]
fn descendants(root: u32, table: &[(u32, u32)]) -> Vec<u32> {
    let mut found = vec![root];
    let mut next = 0;
    while let Some(&parent) = found.get(next) {
        for &(pid, ppid) in table {
            if ppid == parent && !found.contains(&pid) {
                found.push(pid);
            }
        }
        next += 1;
    }
    found.split_off(1)
}

/// Sends `signal` to the group `pid` leads and kills its descendants, which
/// may be in other groups: Claude Code gives each shell its own. One whose
/// parent ended (a server started with `&`) is no longer a descendant, and
/// nothing tells it from a process of the user's, so it is left alone.
#[cfg(unix)]
fn end_tree(pid: u32, table: &[(u32, u32)], signal: libc::c_int) {
    // SAFETY: plain syscalls; `pid` is an unreaped child of ours that leads
    // its own group, and the others were just listed under it.
    unsafe {
        libc::killpg(pid as libc::pid_t, signal);
        for child in descendants(pid, table) {
            libc::kill(child as libc::pid_t, libc::SIGKILL);
        }
    }
}

/// Each CLI owns a fresh process group. Also clean it up if cancellation
/// drops an in-progress handshake before the engine is installed.
pub(crate) struct ProviderChild(pub(crate) Child, Option<u32>);

impl ProviderChild {
    pub(crate) fn spawn(command: &mut tokio::process::Command) -> std::io::Result<Self> {
        #[cfg(unix)]
        command.process_group(0);
        let child = command.kill_on_drop(true).spawn()?;
        let pid = child.id();
        LIVE.lock().unwrap_or_else(|e| e.into_inner()).extend(pid);
        Ok(Self(child, pid))
    }

    /// Kills it and what it started.
    fn kill_tree(&self) {
        #[cfg(unix)]
        if let Some(pid) = self.0.id() {
            end_tree(pid, &processes(), libc::SIGKILL);
        }
    }

    pub(crate) async fn terminate(&mut self) -> Result<()> {
        self.kill_tree();
        tokio::time::timeout(Duration::from_secs(1), self.0.kill()).await??;
        Ok(())
    }
}

impl Drop for ProviderChild {
    fn drop(&mut self) {
        self.kill_tree();
        if let Some(pid) = &self.1 {
            LIVE.lock().unwrap_or_else(|e| e.into_inner()).remove(pid);
        }
    }
}

/// A running ACP agent.
pub struct Client {
    child: ProviderChild,
    stdin: ChildStdin,
    /// Its stdout, line by line, read by a task so nothing blocks it.
    /// Closed when the process ends.
    lines: mpsc::UnboundedReceiver<String>,
    stderr: Arc<Mutex<String>>,
    next_id: u64,
    /// The agent's name for messages ("Antigravity").
    name: String,
}

impl Client {
    pub(crate) async fn terminate(&mut self) -> Result<()> {
        self.child.terminate().await
    }

    /// Whether commands it started are running: engines give each shell a
    /// process group of its own, unlike their helpers and MCP servers.
    pub(crate) fn runs_shells(&self) -> bool {
        #[cfg(unix)]
        if let Some(pid) = self.child.0.id() {
            // SAFETY: plain syscall that only reads.
            let leads = |p: &u32| unsafe { libc::getpgid(*p as libc::pid_t) } == *p as libc::pid_t;
            return descendants(pid, &processes()).iter().any(leads);
        }
        false
    }

    /// Starts `program args` in `cwd`.
    pub fn spawn(program: &str, args: &[&str], cwd: &Path, name: &str) -> Result<Self> {
        let mut child = crate::acp::ProviderChild::spawn(
            tokio::process::Command::new(program)
                .args(args)
                .current_dir(cwd)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        )
        .with_context(|| format!("could not start `{program}`"))?;
        let stdin = child.0.stdin.take().context("no stdin")?;
        let stdout = child.0.stdout.take().context("no stdout")?;
        let stderr = Arc::new(Mutex::new(String::new()));
        if let Some(mut err) = child.0.stderr.take() {
            let tail = stderr.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                while let Ok(n) = err.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let mut t = tail.lock().unwrap_or_else(|e| e.into_inner());
                    t.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if t.len() > STDERR_TAIL {
                        let cut = t.len() - STDERR_TAIL;
                        let cut = (cut..t.len()).find(|&i| t.is_char_boundary(i)).unwrap_or(0);
                        t.drain(..cut);
                    }
                }
            });
        }
        let (line_tx, lines) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut out = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = out.next_line().await {
                if line_tx.send(line).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            stdin,
            lines,
            stderr,
            next_id: 0,
            name: name.to_string(),
        })
    }

    async fn write(&mut self, msg: &Value) -> Result<()> {
        let mut line = msg.to_string();
        line.push('\n');
        let stopped = || format!("{} stopped", self.name);
        self.stdin
            .write_all(line.as_bytes())
            .await
            .with_context(stopped)?;
        self.stdin.flush().await.with_context(stopped)
    }

    /// Sends a request; its response comes with the other messages
    /// ([`Self::next`]). Returns its id.
    pub async fn send_request(&mut self, method: &str, params: Value) -> Result<u64> {
        self.next_id += 1;
        let id = self.next_id;
        self.write(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
            .await?;
        Ok(id)
    }

    /// Sends a notification (`session/cancel`, `initialized`).
    pub async fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        let msg = if params.is_null() {
            json!({ "jsonrpc": "2.0", "method": method })
        } else {
            json!({ "jsonrpc": "2.0", "method": method, "params": params })
        };
        self.write(&msg).await
    }

    /// Answers the agent's request `id`.
    pub async fn respond(&mut self, id: &Value, result: Value) -> Result<()> {
        self.write(&json!({ "jsonrpc": "2.0", "id": id, "result": result }))
            .await
    }

    /// Answers the agent's request `id` with an error.
    pub async fn respond_error(&mut self, id: &Value, code: i64, message: &str) -> Result<()> {
        self.write(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message },
        }))
        .await
    }

    /// The next message; `None` once the process closed its output. Lines
    /// that are not messages are skipped. Cancel safe.
    pub async fn next(&mut self) -> Option<Incoming> {
        loop {
            let line = self.lines.recv().await?;
            if let Some(msg) = parse(&line) {
                return Some(msg);
            }
        }
    }

    /// Sends a request and waits up to `timeout` for its response. What
    /// comes meanwhile is dropped (the updates a `session/load` replays),
    /// and requests are refused: none is expected outside a prompt.
    pub async fn call(&mut self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let id = self.send_request(method, params).await?;
        let wait = async {
            loop {
                match self.next().await {
                    None => return Err(self.stopped().await),
                    Some(Incoming::Response { id: got, result }) if got == id => {
                        return result.map_err(anyhow::Error::from);
                    }
                    Some(Incoming::Request { id, .. }) => {
                        self.respond_error(&id, METHOD_NOT_FOUND, "not supported by agentex")
                            .await?;
                    }
                    Some(_) => {}
                }
            }
        };
        tokio::time::timeout(timeout, wait)
            .await
            .map_err(|_| anyhow!("{} did not answer `{method}`", self.name))?
    }

    /// `initialize`: agentex offers no file system or terminal of its own,
    /// so the agent uses its own tools. The agent's answer.
    pub async fn initialize(&mut self, timeout: Duration) -> Result<Value> {
        self.call(
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "clientCapabilities": {
                    "fs": { "readTextFile": false, "writeTextFile": false },
                    "terminal": false,
                },
                "clientInfo": { "name": "agentex", "version": env!("CARGO_PKG_VERSION") },
            }),
            timeout,
        )
        .await
    }

    /// Whether the process has ended.
    pub fn exited(&mut self) -> bool {
        !matches!(self.child.0.try_wait(), Ok(None))
    }

    /// What the process last wrote to stderr, trimmed.
    pub fn stderr_tail(&self) -> String {
        self.stderr
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .trim()
            .to_string()
    }

    /// The error for a process that ended: its exit status and the end of
    /// its stderr.
    pub async fn stopped(&mut self) -> anyhow::Error {
        let status = tokio::time::timeout(Duration::from_secs(2), self.child.0.wait())
            .await
            .ok()
            .and_then(|s| s.ok());
        let mut msg = format!("{} stopped", self.name);
        if let Some(s) = status {
            msg.push_str(&format!(" ({s})"));
        }
        let tail = self.stderr_tail();
        if !tail.is_empty() {
            msg.push_str(&format!(": {tail}"));
        }
        anyhow!(msg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn descendants_are_only_what_is_under_the_process() {
        // 10 runs 11, which runs 12 and 13; 20 is another process's, and 14
        // lost its parent.
        let table = [(12, 11), (10, 1), (11, 10), (13, 11), (14, 1), (20, 2)];
        assert_eq!(descendants(10, &table), [11, 12, 13]);
        assert_eq!(descendants(20, &table), [0; 0]);
        // A table read while processes change can have a loop.
        assert_eq!(descendants(1, &[(2, 1), (1, 2)]), [2]);
    }

    #[test]
    fn messages_are_told_apart() {
        assert_eq!(
            parse(r#"{"jsonrpc":"2.0","method":"session/update","params":{"a":1}}"#),
            Some(Incoming::Notification {
                method: "session/update".into(),
                params: json!({"a": 1}),
            })
        );
        assert_eq!(
            parse(
                r#"{"jsonrpc":"2.0","id":"7","method":"session/request_permission","params":{}}"#
            ),
            Some(Incoming::Request {
                id: json!("7"),
                method: "session/request_permission".into(),
                params: json!({}),
            })
        );
        assert_eq!(
            parse(r#"{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}"#),
            Some(Incoming::Response {
                id: 3,
                result: Ok(json!({"stopReason": "end_turn"})),
            })
        );
        assert_eq!(
            parse(
                r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32000,"message":"Authentication required"}}"#
            ),
            Some(Incoming::Response {
                id: 2,
                result: Err(RpcError {
                    code: AUTH_REQUIRED,
                    message: "Authentication required".into(),
                }),
            })
        );
        assert_eq!(parse("starting server…"), None);
    }

    #[test]
    fn text_comes_from_blocks_and_tool_content() {
        let content = json!([
            {"type": "content", "content": {"type": "text", "text": "one"}},
            {"type": "diff", "path": "a", "newText": "x"},
            {"type": "content", "content": {"type": "text", "text": "two"}},
        ]);
        assert_eq!(text_of(&content), "one\ntwo");
        assert_eq!(text_of(&json!({"type": "text", "text": "hi"})), "hi");
        assert_eq!(text_of(&json!("plain")), "plain");
        assert_eq!(text_of(&Value::Null), "");
    }

    #[tokio::test]
    async fn a_call_skips_updates_and_refuses_requests() {
        let dir = std::env::temp_dir();
        // An agent that sends an update and a request before its answer,
        // and echoes the refusal it gets into the answer.
        let script = r#"import json,sys
m=json.loads(sys.stdin.readline())
print(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{}}),flush=True)
print(json.dumps({"jsonrpc":"2.0","id":"r1","method":"fs/read_text_file","params":{}}),flush=True)
r=json.loads(sys.stdin.readline())
print(json.dumps({"jsonrpc":"2.0","id":m["id"],"result":{"refused":r["error"]["code"],"version":m["params"]["protocolVersion"]}}),flush=True)
"#;
        let mut client = Client::spawn("python3", &["-c", script], &dir, "Fake").unwrap();
        let answer = client.initialize(Duration::from_secs(10)).await.unwrap();
        assert_eq!(answer, json!({"refused": METHOD_NOT_FOUND, "version": 1}));
        // It ended: the next call says so.
        let err = client
            .call("session/new", json!({}), Duration::from_secs(10))
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("Fake stopped"), "{err:#}");
    }
}
