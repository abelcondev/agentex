//! A minimal MCP client: stdio servers listed under `[mcp_servers.<name>]` in
//! the config file, whose tools the agent sees as `mcp__<server>__<tool>`.
//!
//! Servers start in the background when [`Mcp::start`] is called; the first
//! turn waits for them. A server that fails to start (or exits later) is
//! reported and its tools fail; the others keep working.
//!
//! Permissions follow ZCode: every MCP call needs approval (whatever the
//! server's annotations say) except in bypass mode; in plan mode a tool the
//! server marks `destructiveHint` is refused and the others ask, without
//! "always allow". A project's local chat runs them without asking, unless
//! the server marks them as writing. Permission rules
//! ([`crate::permissions`]) apply to them too.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{OnceCell, oneshot};
use tokio_util::sync::CancellationToken;

use crate::provider::ToolSpec;

const PROTOCOL_VERSION: &str = "2025-06-18";
/// Time a server has to start and list its tools (`npx` may download first).
const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
/// Stderr kept per server, for error messages.
const STDERR_TAIL: usize = 2000;
/// Tool names longer than this are rejected by some providers.
pub(crate) const MAX_NAME: usize = 64;

/// One `[mcp_servers.<name>]` entry.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerConfig {
    /// Program to run, looked up in `PATH`.
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// Extra environment variables for the server.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// How a server is doing ([`Mcp::servers`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServerState {
    Starting,
    Running { tools: usize },
    Failed(String),
}

/// A tool offered by a server.
struct Tool {
    /// The name the model sees: `mcp__<server>__<tool>`.
    name: String,
    server: usize,
    /// The name on the server.
    remote: String,
    description: String,
    schema: Value,
    /// The server's `destructiveHint`.
    destructive: bool,
    /// The server says it writes: `readOnlyHint` is false, or missing while
    /// `destructive`. A server that says nothing doesn't count.
    writes: bool,
}

/// Whether a tool's annotations say that it only reads, and that it writes:
/// `readOnlyHint` is false, or missing while `destructiveHint`.
pub(crate) fn marks(annotations: &Value) -> (bool, bool) {
    let destructive = annotations["destructiveHint"] == true;
    match annotations["readOnlyHint"].as_bool() {
        Some(read_only) => (read_only, !read_only),
        None => (false, destructive),
    }
}

struct Ready {
    servers: Vec<(String, Result<Arc<Client>, String>)>,
    tools: Vec<Tool>,
}

/// The configured servers, shared by every agent that uses them. Dropping the
/// last handle stops the servers.
pub struct Mcp {
    configs: BTreeMap<String, ServerConfig>,
    cwd: PathBuf,
    ready: OnceCell<Ready>,
    /// Startup errors are reported once, by the first turn.
    reported: AtomicBool,
}

impl Mcp {
    /// Starts the servers in the background on `rt`, in `cwd`. `None` when no
    /// server is configured.
    pub fn start(
        rt: &tokio::runtime::Handle,
        configs: &BTreeMap<String, ServerConfig>,
        cwd: &Path,
    ) -> Option<Arc<Self>> {
        // The enabled plugins' servers too (named `plugin:<plugin>:<server>`).
        let mut configs = configs.clone();
        for (name, server) in crate::plugins::mcp_servers(cwd) {
            configs.entry(name).or_insert(server);
        }
        if configs.is_empty() {
            return None;
        }
        let mcp = Arc::new(Self {
            configs,
            cwd: cwd.to_path_buf(),
            ready: OnceCell::new(),
            reported: AtomicBool::new(false),
        });
        let m = mcp.clone();
        rt.spawn(async move {
            m.ready().await;
        });
        Some(mcp)
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    /// The servers it runs: the config's and the enabled plugins'.
    pub fn configs(&self) -> &BTreeMap<String, ServerConfig> {
        &self.configs
    }

    /// Waits until every server has started or failed.
    async fn ready(&self) -> &Ready {
        self.ready
            .get_or_init(|| connect_all(&self.configs, &self.cwd))
            .await
    }

    /// Waits for the servers; returns their startup errors the first time it
    /// is called, nothing after that.
    pub async fn wait(&self) -> Vec<String> {
        let ready = self.ready().await;
        if self.reported.swap(true, Ordering::Relaxed) {
            return Vec::new();
        }
        ready
            .servers
            .iter()
            .filter_map(|(name, s)| {
                s.as_ref()
                    .err()
                    .map(|e| format!("MCP server '{name}': {e}"))
            })
            .collect()
    }

    /// Every configured server (the plugins' too) and how it is doing, for
    /// the settings view.
    pub fn servers(&self) -> Vec<(String, ServerConfig, ServerState)> {
        let ready = self.ready.get();
        self.configs
            .iter()
            .map(|(name, config)| {
                let state = match ready {
                    None => ServerState::Starting,
                    Some(r) => match r.servers.iter().position(|(n, _)| n == name) {
                        Some(ix) => match &r.servers[ix].1 {
                            Ok(_) => ServerState::Running {
                                tools: r.tools.iter().filter(|t| t.server == ix).count(),
                            },
                            Err(e) => ServerState::Failed(e.clone()),
                        },
                        None => ServerState::Starting,
                    },
                };
                (name.clone(), config.clone(), state)
            })
            .collect()
    }

    /// Specs of all tools. Empty until the servers are ready.
    pub fn specs(&self) -> Vec<ToolSpec> {
        let Some(ready) = self.ready.get() else {
            return Vec::new();
        };
        ready
            .tools
            .iter()
            .map(|t| ToolSpec {
                name: t.name.clone(),
                description: t.description.clone(),
                schema: t.schema.clone(),
            })
            .collect()
    }

    fn tool(&self, name: &str) -> Option<&Tool> {
        self.ready.get()?.tools.iter().find(|t| t.name == name)
    }

    /// The server of MCP tool `name`.
    pub fn server_of(&self, name: &str) -> Option<&str> {
        let ready = self.ready.get()?;
        let tool = ready.tools.iter().find(|t| t.name == name)?;
        Some(ready.servers.get(tool.server)?.0.as_str())
    }

    /// Why server `name` can't be used (not configured, or it failed to
    /// start); `None` when it is running.
    pub fn unavailable(&self, name: &str) -> Option<String> {
        if !self.configs.contains_key(name) {
            return Some(format!("MCP server '{name}' is not configured"));
        }
        let Some(ready) = self.ready.get() else {
            return Some(format!("MCP server '{name}' has not started yet"));
        };
        ready
            .servers
            .iter()
            .find(|(n, _)| n == name)
            .and_then(|(_, s)| s.as_ref().err())
            .map(|e| format!("MCP server '{name}' is not connected: {e}"))
    }

    /// Whether the server marks the tool destructive; `None` if `name` isn't
    /// an MCP tool.
    pub fn destructive(&self, name: &str) -> Option<bool> {
        self.tool(name).map(|t| t.destructive)
    }

    /// Whether the server marks the tool as writing; `false` if it says
    /// nothing, or `name` isn't an MCP tool.
    pub fn writes(&self, name: &str) -> bool {
        self.tool(name).is_some_and(|t| t.writes)
    }

    /// Calls an MCP tool. `None` if `name` isn't one.
    pub async fn call(
        &self,
        name: &str,
        input: &Value,
        cancel: &CancellationToken,
    ) -> Option<Result<(String, bool)>> {
        let tool = self.tool(name)?;
        let ready = self.ready.get()?;
        let client = match &ready.servers[tool.server].1 {
            Ok(c) => c.clone(),
            Err(e) => return Some(Err(anyhow!("server failed to start: {e}"))),
        };
        let args = if input.is_object() {
            input.clone()
        } else {
            json!({})
        };
        let params = json!({ "name": tool.remote, "arguments": args });
        Some(
            client
                .request("tools/call", params, cancel)
                .await
                .map(|r| call_result(&r)),
        )
    }

    /// One line per server: its state and tool names.
    pub async fn status(&self) -> Vec<String> {
        let ready = self.ready().await;
        ready
            .servers
            .iter()
            .enumerate()
            .map(|(i, (name, s))| match s {
                Err(e) => format!("{name}: failed: {e}"),
                Ok(c) if c.is_closed() => format!("{name}: exited{}", c.stderr_note()),
                Ok(_) => {
                    let tools: Vec<&str> = ready
                        .tools
                        .iter()
                        .filter(|t| t.server == i)
                        .map(|t| t.remote.as_str())
                        .collect();
                    format!("{name}: {} tools ({})", tools.len(), tools.join(", "))
                }
            })
            .collect()
    }
}

async fn connect_all(configs: &BTreeMap<String, ServerConfig>, cwd: &Path) -> Ready {
    let started = futures::future::join_all(configs.iter().map(|(name, cfg)| async move {
        let result = match tokio::time::timeout(STARTUP_TIMEOUT, connect(name, cfg, cwd)).await {
            Ok(r) => r,
            Err(_) => Err(anyhow!(
                "did not start within {}s",
                STARTUP_TIMEOUT.as_secs()
            )),
        };
        (name.clone(), result)
    }))
    .await;

    let mut servers = Vec::new();
    let mut tools: Vec<Tool> = Vec::new();
    for (name, result) in started {
        match result {
            Ok((client, list)) => {
                let index = servers.len();
                for t in list {
                    let Some(remote) = t["name"].as_str() else {
                        continue;
                    };
                    let full = tool_name(&name, remote);
                    // Two tools whose names sanitize alike: keep the first.
                    if tools.iter().any(|x| x.name == full) {
                        continue;
                    }
                    let mut schema = t["inputSchema"].clone();
                    if !schema.is_object() {
                        schema = json!({ "type": "object", "properties": {} });
                    }
                    let (_, writes) = marks(&t["annotations"]);
                    tools.push(Tool {
                        name: full,
                        server: index,
                        remote: remote.to_string(),
                        description: t["description"].as_str().unwrap_or("").to_string(),
                        schema,
                        destructive: t["annotations"]["destructiveHint"] == true,
                        writes,
                    });
                }
                servers.push((name, Ok(client)));
            }
            Err(e) => servers.push((name, Err(format!("{e:#}")))),
        }
    }
    Ready { servers, tools }
}

/// Starts a server, runs the handshake and lists its tools.
async fn connect(name: &str, cfg: &ServerConfig, cwd: &Path) -> Result<(Arc<Client>, Vec<Value>)> {
    let client = Arc::new(Client::spawn(cfg, cwd)?);
    let never = CancellationToken::new();
    let init = client
        .request(
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": { "name": "agentex", "version": env!("CARGO_PKG_VERSION") },
            }),
            &never,
        )
        .await
        .with_context(|| format!("initializing '{name}'"))?;
    // Some servers omit the tools capability but answer tools/list anyway.
    let _ = init;
    client
        .notify("notifications/initialized", json!({}))
        .await?;

    let mut tools = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let params = match &cursor {
            Some(c) => json!({ "cursor": c }),
            None => json!({}),
        };
        let page = client.request("tools/list", params, &never).await?;
        if let Some(list) = page["tools"].as_array() {
            tools.extend(list.iter().cloned());
        }
        match page["nextCursor"].as_str() {
            Some(c) if !c.is_empty() && cursor.as_deref() != Some(c) => cursor = Some(c.into()),
            _ => break,
        }
    }
    Ok((client, tools))
}

/// `mcp__<server>__<tool>`, limited to the characters and length providers
/// accept.
pub(crate) fn tool_name(server: &str, tool: &str) -> String {
    let clean = |s: &str| -> String {
        s.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    };
    let mut name = format!("mcp__{}__{}", clean(server), clean(tool));
    name.truncate(MAX_NAME);
    name
}

/// The text of a `tools/call` result, and whether it is an error.
fn call_result(r: &Value) -> (String, bool) {
    let mut parts = Vec::new();
    for c in r["content"].as_array().into_iter().flatten() {
        match c["type"].as_str() {
            Some("text") => parts.push(c["text"].as_str().unwrap_or("").to_string()),
            Some("image") | Some("audio") => parts.push(format!(
                "[{} {}]",
                c["type"].as_str().unwrap_or(""),
                c["mimeType"].as_str().unwrap_or("")
            )),
            Some("resource") => {
                let res = &c["resource"];
                parts.push(match res["text"].as_str() {
                    Some(t) => t.to_string(),
                    None => format!("[resource {}]", res["uri"].as_str().unwrap_or("")),
                });
            }
            Some("resource_link") => {
                parts.push(format!("[resource {}]", c["uri"].as_str().unwrap_or("")))
            }
            _ => parts.push(c.to_string()),
        }
    }
    if parts.is_empty()
        && let Some(s) = r.get("structuredContent")
    {
        parts.push(s.to_string());
    }
    let is_error = r["isError"].as_bool().unwrap_or(false);
    let text = parts.join("\n");
    (
        if text.is_empty() {
            "(no output)".into()
        } else {
            text
        },
        is_error,
    )
}

type Reply = std::result::Result<Value, String>;

#[derive(Default)]
struct Pending {
    waiting: HashMap<u64, oneshot::Sender<Reply>>,
    /// Set when the server's stdout closes.
    closed: bool,
}

/// A JSON-RPC connection to one server over its stdin/stdout.
struct Client {
    stdin: Arc<tokio::sync::Mutex<ChildStdin>>,
    pending: Arc<Mutex<Pending>>,
    next_id: AtomicU64,
    stderr: Arc<Mutex<String>>,
    /// Killed on drop.
    _child: Child,
}

impl Client {
    fn spawn(cfg: &ServerConfig, cwd: &Path) -> Result<Self> {
        if cfg.command.trim().is_empty() {
            bail!("no command configured");
        }
        let mut child = Command::new(&cfg.command)
            .args(&cfg.args)
            .envs(&cfg.env)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("starting `{}`", cfg.command))?;
        let stdin = Arc::new(tokio::sync::Mutex::new(child.stdin.take().unwrap()));
        let stdout = child.stdout.take().unwrap();
        let mut stderr_pipe = child.stderr.take().unwrap();
        let pending = Arc::new(Mutex::new(Pending::default()));
        let stderr = Arc::new(Mutex::new(String::new()));

        // Keep the end of stderr; reading it also keeps the pipe from filling.
        let tail = stderr.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 4096];
            while let Ok(n) = stderr_pipe.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                let mut t = tail.lock().unwrap();
                t.push_str(&String::from_utf8_lossy(&buf[..n]));
                if t.len() > STDERR_TAIL * 2 {
                    let mut cut = t.len() - STDERR_TAIL;
                    while !t.is_char_boundary(cut) {
                        cut += 1;
                    }
                    t.drain(..cut);
                }
            }
        });

        let (waiting, writer) = (pending.clone(), stdin.clone());
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if let Some(method) = msg["method"].as_str() {
                    // A request from the server: answer ping, refuse the rest.
                    // Notifications (no id) are ignored.
                    if let Some(id) = msg.get("id") {
                        let reply = if method == "ping" {
                            json!({ "jsonrpc": "2.0", "id": id, "result": {} })
                        } else {
                            json!({ "jsonrpc": "2.0", "id": id,
                                    "error": { "code": -32601, "message": "method not supported" } })
                        };
                        let _ = write_line(&writer, &reply).await;
                    }
                    continue;
                }
                let Some(id) = msg["id"].as_u64() else {
                    continue;
                };
                let reply = match msg.get("error") {
                    Some(e) => Err(format!(
                        "{} (code {})",
                        e["message"].as_str().unwrap_or("error"),
                        e["code"]
                    )),
                    None => Ok(msg["result"].clone()),
                };
                if let Some(tx) = waiting.lock().unwrap().waiting.remove(&id) {
                    let _ = tx.send(reply);
                }
            }
            let mut p = waiting.lock().unwrap();
            p.closed = true;
            for (_, tx) in p.waiting.drain() {
                let _ = tx.send(Err("the server exited".into()));
            }
        });

        Ok(Self {
            stdin,
            pending,
            next_id: AtomicU64::new(1),
            stderr,
            _child: child,
        })
    }

    fn is_closed(&self) -> bool {
        self.pending.lock().unwrap().closed
    }

    /// The end of the server's stderr, as a suffix for error messages.
    fn stderr_note(&self) -> String {
        let t = self.stderr.lock().unwrap();
        let t = t.trim();
        if t.is_empty() {
            return String::new();
        }
        let mut start = t.len().saturating_sub(STDERR_TAIL);
        while !t.is_char_boundary(start) {
            start += 1;
        }
        format!("; stderr: {}", &t[start..])
    }

    async fn request(
        &self,
        method: &str,
        params: Value,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        let mut writer = tokio::select! {
            biased;
            _ = cancel.cancelled() => bail!("cancelled by user"),
            writer = self.stdin.clone().lock_owned() => writer,
        };
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut p = self.pending.lock().unwrap();
            if p.closed {
                bail!("the server exited{}", self.stderr_note());
            }
            p.waiting.insert(id, tx);
        }
        let msg = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        // A shared server can stop reading stdin. Keep each JSON line atomic
        // even if its caller leaves halfway through a write. Only one writer
        // can be blocked per server, and queued callers cancel before sending.
        let stop = cancel.clone();
        let write = tokio::spawn(async move {
            let mut line = msg.to_string();
            line.push('\n');
            let n = tokio::select! {
                biased;
                _ = stop.cancelled() => return Ok(()),
                n = writer.write(line.as_bytes()) => n?,
            };
            writer.write_all(&line.as_bytes()[n..]).await
        });
        let response = async {
            if let Err(e) = write.await? {
                self.pending.lock().unwrap().waiting.remove(&id);
                return Err(e).context(format!("writing to the server{}", self.stderr_note()));
            }
            Ok(rx.await)
        };
        tokio::select! {
            _ = cancel.cancelled() => {
                self.pending.lock().unwrap().waiting.remove(&id);
                // Cancellation is request-scoped. Never kill the MCP server
                // or wait for pipe capacity on behalf of the cancelled turn.
                let stdin = self.stdin.clone();
                tokio::spawn(async move {
                    let msg = json!({
                        "jsonrpc": "2.0",
                        "method": "notifications/cancelled",
                        "params": { "requestId": id, "reason": "cancelled by the user" }
                    });
                    let _ = write_line(&stdin, &msg).await;
                });
                bail!("cancelled by user")
            }
            reply = response => match reply? {
                Ok(Ok(v)) => Ok(v),
                Ok(Err(e)) if e == "the server exited" => {
                    Err(anyhow!("{e}{}", self.stderr_note()))
                }
                Ok(Err(e)) => Err(anyhow!(e)),
                Err(_) => Err(anyhow!("the server exited{}", self.stderr_note())),
            },
        }
    }

    async fn notify(&self, method: &str, params: Value) -> Result<()> {
        write_line(
            &self.stdin,
            &json!({ "jsonrpc": "2.0", "method": method, "params": params }),
        )
        .await
    }
}

async fn write_line(stdin: &tokio::sync::Mutex<ChildStdin>, msg: &Value) -> Result<()> {
    let mut line = msg.to_string();
    line.push('\n');
    let mut w = stdin.lock().await;
    w.write_all(line.as_bytes()).await?;
    w.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn cancel_when_server_stops_reading_stdin() {
        let cfg = ServerConfig {
            command: "sleep".into(),
            args: vec!["30".into()],
            ..Default::default()
        };
        let client = Client::spawn(&cfg, &std::env::temp_dir()).unwrap();
        let cancel = CancellationToken::new();
        let params = json!({"payload": "x".repeat(1_000_000)});
        let request = client.request("tools/call", params, &cancel);
        tokio::pin!(request);
        tokio::select! {
            biased;
            r = &mut request => panic!("request ended early: {r:?}"),
            _ = tokio::time::sleep(Duration::from_millis(50)) => cancel.cancel(),
        }
        let err = tokio::time::timeout(Duration::from_secs(2), request)
            .await
            .unwrap()
            .unwrap_err();
        assert!(err.to_string().contains("cancelled"));
        assert!(client.pending.lock().unwrap().waiting.is_empty());
    }

    #[test]
    fn tool_names_are_sanitized_and_capped() {
        assert_eq!(
            tool_name("git hub", "search.code"),
            "mcp__git_hub__search_code"
        );
        assert_eq!(tool_name("s", &"x".repeat(100)).len(), MAX_NAME);
    }

    #[test]
    fn call_results_become_text() {
        let r = json!({ "content": [
            { "type": "text", "text": "one" },
            { "type": "image", "data": "…", "mimeType": "image/png" },
            { "type": "resource", "resource": { "uri": "file:///a", "text": "body" } },
        ], "isError": true });
        assert_eq!(
            call_result(&r),
            ("one\n[image image/png]\nbody".into(), true)
        );
        let r = json!({ "content": [], "structuredContent": { "n": 1 } });
        assert_eq!(call_result(&r), (r#"{"n":1}"#.into(), false));
        assert_eq!(call_result(&json!({})), ("(no output)".into(), false));
    }
}
