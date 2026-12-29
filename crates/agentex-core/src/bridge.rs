//! The MCP server that gives a CLI engine's local chat agentex's own
//! start_worktree ([`crate::start_worktree`]), project_status
//! ([`crate::project_status`]) and follow_up_worktree
//! ([`crate::follow_up_worktree`]) tools.
//!
//! On Claude Code and Antigravity the agent loop runs in the CLI, which
//! only reaches tools through MCP. agentex serves them to it over
//! MCP's streamable HTTP transport, on `127.0.0.1` at a random path the URL
//! carries as its secret: both CLIs take an `http` server. A call runs as
//! agentex's own tool does: an [`AgentEvent::StartWorktree`],
//! [`AgentEvent::ProjectStatus`] or [`AgentEvent::FollowUpWorktree`] to the UI, whose answer is the call's
//! result. The server lives as long as
//! its session's agent, and holds the session's events only weakly: they
//! end when the session does.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::agent::AgentEvent;
use crate::provider::ToolSpec;

/// The server's name, as the CLIs prefix its tools.
pub const SERVER: &str = "agentex";
/// start_worktree as Claude Code (and [`crate::mcp::tool_name`]) names it.
pub const START_WORKTREE: &str = "mcp__agentex__start_worktree";
/// The same for project_status.
pub const PROJECT_STATUS: &str = "mcp__agentex__project_status";
/// The same for follow_up_worktree.
pub const FOLLOW_UP_WORKTREE: &str = "mcp__agentex__follow_up_worktree";
/// The tools only the project's local chat has, by agentex's names.
pub(crate) const TOOLS: [&str; 3] = [
    crate::start_worktree::TOOL,
    crate::project_status::TOOL,
    crate::follow_up_worktree::TOOL,
];

/// The longest a request's headers or body may be.
const MAX_HEADERS: usize = 64 * 1024;
const MAX_BODY: usize = 1024 * 1024;
/// How long a call may wait for the UI.
const CALL_TIMEOUT: Duration = Duration::from_secs(600);

/// agentex's name for a tool of the server, as the CLI calls it
/// (`mcp__agentex__start_worktree` → `start_worktree`).
pub fn local_name(name: &str) -> Option<&'static str> {
    match name {
        START_WORKTREE => Some(crate::start_worktree::TOOL),
        PROJECT_STATUS => Some(crate::project_status::TOOL),
        FOLLOW_UP_WORKTREE => Some(crate::follow_up_worktree::TOOL),
        _ => None,
    }
}

/// The running server. Dropping it stops it.
#[derive(Debug)]
pub struct Bridge {
    url: String,
    stop: CancellationToken,
    events: Events,
}

/// Where calls send their events: the running turn's channel.
type Events = Arc<Mutex<mpsc::WeakUnboundedSender<AgentEvent>>>;

impl Drop for Bridge {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl Bridge {
    /// Starts the server; its calls send their events on `tx` (see
    /// [`Self::send_to`]). `tools` are [`TOOLS`] as the chat offers them.
    pub async fn start(
        tx: &mpsc::UnboundedSender<AgentEvent>,
        tools: Vec<ToolSpec>,
    ) -> Result<Self> {
        let tools = Arc::new(tools);
        let events: Events = Arc::new(Mutex::new(tx.downgrade()));
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .context("could not start agentex's MCP server for the engine")?;
        let port = listener.local_addr()?.port();
        let path = format!("/mcp/{}", secret());
        let url = format!("http://127.0.0.1:{port}{path}");
        let stop = CancellationToken::new();
        let token = stop.clone();
        let events_ = events.clone();
        tokio::spawn(async move {
            let events = events_;
            loop {
                let conn = tokio::select! {
                    _ = token.cancelled() => break,
                    c = listener.accept() => c,
                };
                let Ok((stream, _)) = conn else { continue };
                let (events, path, token) = (events.clone(), path.clone(), token.clone());
                let tools = tools.clone();
                tokio::spawn(async move {
                    tokio::select! {
                        _ = token.cancelled() => {}
                        _ = serve(stream, &path, &tools[..], &events, &token) => {}
                    }
                });
            }
        });
        Ok(Self { url, stop, events })
    }

    /// Sends the calls' events on `tx` from now on: the turn's channel.
    pub fn send_to(&self, tx: &mpsc::UnboundedSender<AgentEvent>) {
        *self.events.lock().unwrap() = tx.downgrade();
    }

    pub fn url(&self) -> &str {
        &self.url
    }
}

/// An unguessable path segment: 128 random bits, in hex.
fn secret() -> String {
    let mut bytes = [0u8; 16];
    let read = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut bytes));
    if read.is_err() {
        // No /dev/urandom: the clock, the process and an address, hashed.
        use sha2::Digest;
        let seed = format!(
            "{:?}{}{:p}",
            std::time::SystemTime::now(),
            std::process::id(),
            &bytes
        );
        bytes.copy_from_slice(&sha2::Sha256::digest(seed.as_bytes())[..16]);
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Answers one HTTP request on `stream`, then closes it.
async fn serve(
    stream: tokio::net::TcpStream,
    path: &str,
    tools: &[ToolSpec],
    events: &Events,
    cancel: &CancellationToken,
) -> Result<()> {
    let mut reader = BufReader::new(stream);
    let mut head = String::new();
    let mut length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await? == 0 {
            return Ok(());
        }
        if line == "\r\n" || line == "\n" {
            break;
        }
        if head.len() + line.len() > MAX_HEADERS {
            return reply(reader.get_mut(), 431, None).await;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
        {
            length = v.trim().parse().unwrap_or(0);
        }
        head.push_str(&line);
    }
    let mut first = head.lines().next().unwrap_or("").split_whitespace();
    let (method, target) = (first.next().unwrap_or(""), first.next().unwrap_or(""));
    let stream = reader.get_mut();
    if target != path {
        return reply(stream, 404, None).await;
    }
    if method != "POST" {
        // No server-sent events: every answer comes in its POST's response.
        return reply(stream, 405, None).await;
    }
    if length > MAX_BODY {
        return reply(stream, 413, None).await;
    }
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body).await?;
    let stream = reader.get_mut();
    let Ok(message) = serde_json::from_slice::<Value>(&body) else {
        let error = json!({ "jsonrpc": "2.0", "id": null,
            "error": { "code": -32700, "message": "parse error" } });
        return reply(stream, 400, Some(error)).await;
    };
    match handle(&message, tools, events, cancel).await {
        Some(answer) => reply(stream, 200, Some(answer)).await,
        // A notification or a response: accepted, nothing to say.
        None => reply(stream, 202, None).await,
    }
}

async fn reply(stream: &mut tokio::net::TcpStream, status: u16, body: Option<Value>) -> Result<()> {
    let reason = match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        _ => "Request Header Fields Too Large",
    };
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    let kind = if body.is_empty() {
        String::new()
    } else {
        "Content-Type: application/json\r\n".into()
    };
    let text = format!(
        "HTTP/1.1 {status} {reason}\r\n{kind}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(text.as_bytes()).await?;
    stream.shutdown().await?;
    Ok(())
}

/// The answer to a JSON-RPC `message`; `None` for a notification.
async fn handle(
    message: &Value,
    tools: &[ToolSpec],
    events: &Events,
    cancel: &CancellationToken,
) -> Option<Value> {
    let id = message.get("id").cloned().filter(|i| !i.is_null())?;
    let params = &message["params"];
    let ok = |result: Value| json!({ "jsonrpc": "2.0", "id": id, "result": result });
    Some(match message["method"].as_str().unwrap_or("") {
        "initialize" => ok(json!({
            "protocolVersion": params["protocolVersion"].as_str().unwrap_or("2025-06-18"),
            "capabilities": { "tools": {} },
            "serverInfo": { "name": SERVER, "version": env!("CARGO_PKG_VERSION") },
        })),
        "ping" => ok(json!({})),
        "tools/list" => ok(json!({ "tools": list(tools) })),
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or("");
            let tx = events.lock().unwrap().upgrade();
            let (text, is_error) = if !tools.iter().any(|t| t.name == name) {
                (format!("unknown tool '{name}'"), true)
            } else if let Some(tx) = tx {
                let call = params["_meta"]["claudecode/toolUseId"]
                    .as_str()
                    .unwrap_or_default();
                let run = async {
                    let input = &params["arguments"];
                    match name {
                        crate::project_status::TOOL => {
                            crate::project_status::run(true, &tx, cancel).await
                        }
                        crate::follow_up_worktree::TOOL => {
                            crate::follow_up_worktree::run(true, call, input, &tx, cancel).await
                        }
                        _ => crate::agent::start_worktree(true, call, input, &tx, cancel).await,
                    }
                };
                match tokio::time::timeout(CALL_TIMEOUT, run).await {
                    Ok(Ok(text)) => (text, false),
                    Ok(Err(e)) => (format!("{e:#}"), true),
                    Err(_) => ("the app did not answer in time".into(), true),
                }
            } else {
                ("the chat is closed".into(), true)
            };
            ok(json!({ "content": [{ "type": "text", "text": text }], "isError": is_error }))
        }
        other => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": format!("method not found: {other}") },
        }),
    })
}

/// `tools` as MCP tools, always loaded: Claude Code would otherwise defer
/// them behind its tool search. project_status is marked read-only, so an
/// engine needn't ask before running it.
fn list(tools: &[ToolSpec]) -> Vec<Value> {
    tools
        .iter()
        .map(|t| {
            let mut tool = json!({
                "name": t.name,
                "description": t.description,
                "inputSchema": t.schema,
                "_meta": { "anthropic/alwaysLoad": true },
            });
            if t.name == crate::project_status::TOOL {
                tool["annotations"] = json!({ "readOnlyHint": true });
            }
            tool
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Posts `body` to `url`; the status and the JSON answer, if any.
    async fn post(url: &str, body: Value) -> (u16, Option<Value>) {
        let r = reqwest::Client::new()
            .post(url)
            .header("Accept", "application/json, text/event-stream")
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = r.status().as_u16();
        let text = r.text().await.unwrap();
        (status, serde_json::from_str(&text).ok())
    }

    #[tokio::test]
    async fn serves_start_worktree_over_http() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let candidates = crate::start_worktree::tests::found();
        let spec = crate::start_worktree::spec(&candidates);
        let tools = vec![
            spec.clone(),
            crate::project_status::spec(),
            crate::follow_up_worktree::spec(),
        ];
        let bridge = Bridge::start(&tx, tools).await.unwrap();
        let url = bridge.url().to_string();

        let (s, r) = post(
            &url,
            json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize",
                "params": { "protocolVersion": "2025-06-18", "capabilities": {} } }),
        )
        .await;
        assert_eq!(s, 200);
        let r = r.unwrap();
        assert_eq!(r["result"]["serverInfo"]["name"], SERVER);
        assert_eq!(r["result"]["protocolVersion"], "2025-06-18");

        let (s, _) = post(
            &url,
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        )
        .await;
        assert_eq!(s, 202);

        let (_, r) = post(
            &url,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
        )
        .await;
        let r = r.unwrap();
        let status = &r["result"]["tools"][1];
        assert_eq!(status["name"], "project_status");
        assert_eq!(status["annotations"]["readOnlyHint"], true);
        let t = &r["result"]["tools"][0];
        assert!(t["annotations"].is_null());
        assert_eq!(t["name"], "start_worktree");
        assert_eq!(t["description"], spec.description);
        assert_eq!(t["inputSchema"], spec.schema);
        for rule in [
            "Plan first, even for an existing issue",
            "explicitly requests execution of the plan",
            "Launch all authorized independent issues in parallel",
        ] {
            assert!(spec.description.contains(rule), "missing {rule:?}");
        }
        for param in ["model", "effort"] {
            assert!(
                t["inputSchema"]["properties"][param]["description"]
                    .as_str()
                    .is_some_and(|s| s.contains("the user names, else the one you choose"))
            );
        }
        assert_eq!(t["_meta"]["anthropic/alwaysLoad"], true);

        // The UI answers the call.
        tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                if let AgentEvent::ProjectStatus { reply } = ev {
                    let _ = reply.send("Project: demo".into());
                } else if let AgentEvent::FollowUpWorktree { id, request, reply } = ev {
                    assert_eq!((id.as_str(), request.target.issue), ("toolu_2", Some(5)));
                    let _ = reply.send(match request.instruction.as_str() {
                        "Rebase" => Err("No task works on #5.".into()),
                        _ => Ok(crate::follow_up_worktree::Delivery {
                            delivery_id: "fu-1".into(),
                            task: "s1".into(),
                            issue: Some(5),
                            branch: "fix-5".into(),
                            title: String::new(),
                            instruction: request.instruction,
                            state: crate::follow_up_worktree::State::Queued,
                            busy: true,
                            duplicate: false,
                            waiting_on: None,
                            continuation: None,
                        }),
                    });
                } else if let AgentEvent::StartWorktree {
                    id,
                    issue,
                    prompt,
                    model,
                    effort,
                    reason,
                    then,
                    reply,
                } = ev
                {
                    // Sent as written.
                    assert_eq!((id.as_str(), issue, prompt.as_str()), ("toolu_1", 5, "Go"));
                    assert_eq!((model.as_deref(), effort), (Some("opus"), None));
                    assert_eq!(reason.as_deref(), Some("Unclear cause"));
                    assert_eq!(then.unwrap().authorization, "then merge it");
                    let _ = reply.send(Ok(crate::start_worktree::Started {
                        issue,
                        title: String::new(),
                        branch: "fix-5".into(),
                        path: "/w/fix-5".into(),
                        session_id: "s1".into(),
                        existing: false,
                        model: None,
                        effort: None,
                        reason,
                        continuation: None,
                        warning: None,
                    }));
                }
            }
        });
        let (_, r) = post(
            &url,
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
                "name": "start_worktree", "arguments": { "issue": 5, "prompt": "Go", "model": "opus",
                    "reason": "Unclear cause", "then": "Merge it", "authorization": "then merge it" },
                "_meta": { "claudecode/toolUseId": "toolu_1" } } }),
        )
        .await;
        let r = r.unwrap();
        assert_eq!(r["id"], 2);
        assert_eq!(r["result"]["isError"], false);
        let text = r["result"]["content"][0]["text"].as_str().unwrap();
        let started = crate::start_worktree::parse_result(text).unwrap();
        assert_eq!(started.branch, "fix-5");
        assert_eq!(started.shown_reason(), Some("Unclear cause"));

        let (_, r) = post(
            &url,
            json!({ "jsonrpc": "2.0", "id": 5, "method": "tools/call",
                "params": { "name": "project_status", "arguments": {} } }),
        )
        .await;
        let r = r.unwrap();
        assert_eq!(r["result"]["isError"], false);
        assert_eq!(r["result"]["content"][0]["text"], "Project: demo");

        for (instruction, error) in [("Merge main", false), ("Rebase", true)] {
            let (_, r) = post(
                &url,
                json!({ "jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {
                    "name": "follow_up_worktree",
                    "arguments": { "issue": 5, "instruction": instruction },
                    "_meta": { "claudecode/toolUseId": "toolu_2" } } }),
            )
            .await;
            let r = r.unwrap();
            assert_eq!(r["result"]["isError"], error, "{r}");
            let text = r["result"]["content"][0]["text"].as_str().unwrap();
            match crate::follow_up_worktree::parse_result(text) {
                Some(sent) => assert_eq!((sent.delivery_id.as_str(), error), ("fu-1", false)),
                None => assert!(error && text.contains("No task works on #5."), "{text}"),
            }
        }

        let (_, r) = post(
            &url,
            json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": { "name": "rm", "arguments": {} } }),
        )
        .await;
        assert_eq!(r.unwrap()["result"]["isError"], true);
        let (_, r) = post(
            &url,
            json!({ "jsonrpc": "2.0", "id": 4, "method": "resources/list" }),
        )
        .await;
        assert_eq!(r.unwrap()["error"]["code"], -32601);
    }

    #[tokio::test]
    async fn only_its_secret_path_answers() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let spec = crate::start_worktree::spec(&[]);
        let bridge = Bridge::start(&tx, vec![spec]).await.unwrap();
        let (base, secret) = bridge.url().rsplit_once('/').unwrap();
        assert_eq!(secret.len(), 32);
        let (s, _) = post(
            &format!("{base}/other"),
            json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
        )
        .await;
        assert_eq!(s, 404);
        let r = reqwest::Client::new()
            .get(bridge.url())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 405);
        // Stopped with its agent.
        let url = bridge.url().to_string();
        drop(bridge);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            reqwest::Client::new()
                .post(&url)
                .json(&json!({}))
                .send()
                .await
                .is_err()
        );
    }

    #[test]
    fn names_its_tools_as_agentex_does() {
        assert_eq!(local_name(START_WORKTREE), Some("start_worktree"));
        assert_eq!(local_name("mcp__other__x"), None);
        for tool in TOOLS {
            assert_eq!(local_name(&crate::mcp::tool_name(SERVER, tool)), Some(tool));
        }
    }
}
