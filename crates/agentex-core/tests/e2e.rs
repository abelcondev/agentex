//! End-to-end tests of the agent loop against a local mock provider that
//! speaks both the Anthropic Messages and OpenAI Chat Completions streaming
//! formats. Each test scripts the provider's replies, drives a whole turn
//! (tools, permissions, cancellation) and checks the events the UI would see
//! and the requests the provider received.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use agentex_core::checkpoint::Scope;
use agentex_core::compact::Trigger;
use agentex_core::config::ApiKind;
use agentex_core::hooks::{Event as HookEvent, Hook, Hooks};
use agentex_core::mcp::{Mcp, ServerConfig};
use agentex_core::message::{Block, Message, Role};
use agentex_core::permissions::{self, Permissions};
use agentex_core::plan::PlanReply;
use agentex_core::{
    Agent, AgentEvent, Command, Decision, Followup, Mode, Prompt, ProviderConfig, Session,
    SessionHandle, Unfinished, session,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

// ---------------------------------------------------------------------------
// Mock provider
// ---------------------------------------------------------------------------

/// What the mock sends back on one connection.
enum Reply {
    /// A complete event stream; the connection is closed after it.
    Sse(String),
    /// Part of an event stream, then the connection stays open and silent.
    Hang(String),
}

/// A reply of [`MockProvider::routed`].
enum Routed {
    Sse(String),
    /// Sent after a delay.
    After(Duration, String),
}

#[derive(Debug)]
struct Recorded {
    path: String,
    headers: HashMap<String, String>,
    /// The request body without the session context, which is taken out
    /// of the first user message into `context`.
    body: Value,
    context: Option<String>,
}

impl Recorded {
    /// The system prompt (either API).
    fn system(&self) -> String {
        match &self.body["system"] {
            Value::String(s) => s.clone(),
            _ => self.body["messages"][0]["content"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
        }
    }

    /// The whole request as text, session context included.
    fn text(&self) -> String {
        format!("{}{}", self.body, self.context.as_deref().unwrap_or(""))
    }

    /// Everything the model is told before the conversation: the system
    /// prompt and the session context.
    fn prompt(&self) -> String {
        format!(
            "{}\n{}",
            self.system(),
            self.context.as_deref().unwrap_or("")
        )
    }
}

const CONTEXT_START: &str = "<system-reminder>\nAs you answer the user's questions";
const CONTEXT_END: &str = "</system-reminder>";

/// Takes the session context out of the first user message of `body`.
fn split_context(body: &mut Value) -> Option<String> {
    let messages = body["messages"].as_array_mut()?;
    let first = messages.iter_mut().find(|m| m["role"] == "user")?;
    let take = |text: &str| -> Option<(String, String)> {
        if !text.starts_with(CONTEXT_START) {
            return None;
        }
        let end = text.find(CONTEXT_END)? + CONTEXT_END.len();
        let rest = text[end..].strip_prefix('\n').unwrap_or(&text[end..]);
        Some((text[..end].to_string(), rest.to_string()))
    };
    match &mut first["content"] {
        Value::String(text) => {
            let (context, rest) = take(text)?;
            *text = rest;
            Some(context)
        }
        Value::Array(parts) => {
            let text = parts.first()?["text"].as_str()?.to_string();
            let (context, rest) = take(&text)?;
            if rest.is_empty() {
                parts.remove(0);
            } else {
                parts[0]["text"] = json!(rest);
            }
            Some(context)
        }
        _ => None,
    }
}

struct MockProvider {
    url: String,
    requests: Arc<Mutex<Vec<Recorded>>>,
}

impl MockProvider {
    /// Serves `replies` in order, one per connection.
    async fn start(replies: Vec<Reply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = requests.clone();
        tokio::spawn(async move {
            for reply in replies {
                let (mut sock, _) = listener.accept().await.unwrap();
                let req = read_request(&mut sock).await;
                log.lock().unwrap().push(req);
                // Its own task, so a hanging reply doesn't block the next one.
                tokio::spawn(async move {
                    let (body, hang) = match reply {
                        Reply::Sse(b) => (b, false),
                        Reply::Hang(b) => (b, true),
                    };
                    let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
                    sock.write_all(head.as_bytes()).await.unwrap();
                    sock.write_all(body.as_bytes()).await.unwrap();
                    sock.flush().await.unwrap();
                    if hang {
                        tokio::time::sleep(Duration::from_secs(120)).await;
                    }
                    let _ = sock.shutdown().await;
                });
            }
        });
        Self { url, requests }
    }

    /// Serves each request the next reply of the first route whose needle
    /// is in its body, so concurrent agents get their own scripts in any
    /// order. A reply can be built from the request body.
    async fn routed(routes: Vec<(&'static str, Vec<Routed>)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = requests.clone();
        let mut routes: Vec<(&str, std::collections::VecDeque<Routed>)> = routes
            .into_iter()
            .map(|(n, r)| (n, r.into_iter().collect()))
            .collect();
        tokio::spawn(async move {
            while routes.iter().any(|(_, r)| !r.is_empty()) {
                let (mut sock, _) = listener.accept().await.unwrap();
                let req = read_request(&mut sock).await;
                // Needles may be in the session context.
                let text = req.text();
                let reply = routes
                    .iter_mut()
                    .find(|(needle, r)| text.contains(needle) && !r.is_empty())
                    .and_then(|(_, r)| r.pop_front())
                    .unwrap_or_else(|| panic!("no reply left for {text}"));
                let (delay, sse) = match reply {
                    Routed::Sse(s) => (Duration::ZERO, s),
                    Routed::After(d, s) => (d, s),
                };
                log.lock().unwrap().push(req);
                tokio::spawn(async move {
                    tokio::time::sleep(delay).await;
                    let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
                    sock.write_all(head.as_bytes()).await.unwrap();
                    sock.write_all(sse.as_bytes()).await.unwrap();
                    sock.flush().await.unwrap();
                    let _ = sock.shutdown().await;
                });
            }
        });
        Self { url, requests }
    }

    fn requests(&self) -> std::sync::MutexGuard<'_, Vec<Recorded>> {
        self.requests.lock().unwrap()
    }
}

async fn read_request(sock: &mut TcpStream) -> Recorded {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        let n = sock.read(&mut chunk).await.unwrap();
        assert!(n > 0, "connection closed before the request was read");
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut lines = head.lines();
    let path = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .unwrap_or_default()
        .to_string();
    let headers: HashMap<String, String> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    let len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    while buf.len() < head_end + len {
        let n = sock.read(&mut chunk).await.unwrap();
        assert!(n > 0, "connection closed before the body was read");
        buf.extend_from_slice(&chunk[..n]);
    }
    let mut body = serde_json::from_slice(&buf[head_end..head_end + len]).unwrap_or(Value::Null);
    let context = split_context(&mut body);
    Recorded {
        path,
        headers,
        body,
        context,
    }
}

// --- Anthropic Messages stream ----------------------------------------------

fn anthropic(events: Vec<Value>) -> String {
    events
        .iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
        .collect()
}

fn a_start(input_tokens: u64) -> Vec<Value> {
    vec![json!({
        "type": "message_start",
        "message": { "id": "msg_1", "role": "assistant", "content": [],
                     "usage": { "input_tokens": input_tokens, "output_tokens": 1 } }
    })]
}

fn a_text(index: usize, chunks: &[&str]) -> Vec<Value> {
    let mut v = vec![json!({
        "type": "content_block_start", "index": index,
        "content_block": { "type": "text", "text": "" }
    })];
    v.extend(chunks.iter().map(|c| {
        json!({ "type": "content_block_delta", "index": index,
                "delta": { "type": "text_delta", "text": c } })
    }));
    v.push(json!({ "type": "content_block_stop", "index": index }));
    v
}

fn a_tool(index: usize, id: &str, name: &str, json_chunks: &[&str]) -> Vec<Value> {
    let mut v = vec![json!({
        "type": "content_block_start", "index": index,
        "content_block": { "type": "tool_use", "id": id, "name": name, "input": {} }
    })];
    v.extend(json_chunks.iter().map(|c| {
        json!({ "type": "content_block_delta", "index": index,
                "delta": { "type": "input_json_delta", "partial_json": c } })
    }));
    v.push(json!({ "type": "content_block_stop", "index": index }));
    v
}

fn a_stop(reason: &str, output_tokens: u64) -> Vec<Value> {
    vec![
        json!({ "type": "message_delta", "delta": { "stop_reason": reason },
                "usage": { "output_tokens": output_tokens } }),
        json!({ "type": "message_stop" }),
    ]
}

// --- OpenAI Chat Completions stream -------------------------------------------

fn openai(chunks: Vec<Value>) -> String {
    let mut s: String = chunks.iter().map(|c| format!("data: {c}\n\n")).collect();
    s.push_str("data: [DONE]\n\n");
    s
}

fn o_delta(delta: Value) -> Value {
    json!({ "choices": [{ "index": 0, "delta": delta, "finish_reason": null }] })
}

fn o_text(t: &str) -> Value {
    o_delta(json!({ "content": t }))
}

/// One streamed piece of tool call `index`; the first piece carries id and name.
fn o_call(index: usize, first: Option<(&str, &str)>, args: &str) -> Value {
    let mut tc = json!({ "index": index, "function": { "arguments": args } });
    if let Some((id, name)) = first {
        tc["id"] = json!(id);
        tc["type"] = json!("function");
        tc["function"]["name"] = json!(name);
    }
    o_delta(json!({ "tool_calls": [tc] }))
}

fn o_finish(reason: &str, prompt_tokens: u64, completion_tokens: u64) -> Vec<Value> {
    vec![
        json!({ "choices": [{ "index": 0, "delta": {}, "finish_reason": reason }] }),
        json!({ "choices": [], "usage": { "prompt_tokens": prompt_tokens,
                                           "completion_tokens": completion_tokens } }),
    ]
}

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

/// A temporary working directory, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("agentex-e2e-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Canonical, so paths in tool output match on macOS (/var → /private/var).
        Self(dir.canonicalize().unwrap())
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Saved sessions go to a scratch directory instead of the user's.
fn isolate_sessions() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let dir = std::env::temp_dir().join(format!("agentex-e2e-data-{}", std::process::id()));
        // The user's config (plugins, providers) stays out; this one has a
        // model the local chat may choose for a worktree chat.
        let config =
            std::env::temp_dir().join(format!("agentex-e2e-config-{}", std::process::id()));
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(
            config.join("config.toml"),
            "[providers.claude-code]\napi = \"claude-code\"\nbase_url = \"claude\"\nmodel = \"opus\"\n",
        )
        .unwrap();
        // SAFETY: runs once, first thing in every test, before any test reads
        // the environment.
        unsafe {
            std::env::set_var("AGENTEX_DATA_DIR", dir);
            std::env::set_var("AGENTEX_CONFIG_DIR", config);
            // Nor the user's browser.
            std::env::set_var("AGENTEX_EGO_BROWSER", "");
        }
    });
}

fn agent(api: ApiKind, url: &str, cwd: &Path, mode: Mode) -> Agent {
    isolate_sessions();
    let mut cfg = ProviderConfig::new("mock", api, url, "mock-model");
    cfg.api_key = Some("test-key".into());
    let mut agent = Agent::new(cfg, cwd.to_path_buf());
    agent.mode = mode;
    agent
}

/// One event as a short string, for assertions.
fn describe(ev: &AgentEvent) -> Option<String> {
    Some(match ev {
        AgentEvent::TurnStarted => "turn_started".into(),
        AgentEvent::TextDelta(t) => format!("text:{t}"),
        AgentEvent::ThinkingDelta(t) => format!("thinking:{t}"),
        AgentEvent::ToolCall { name, summary, .. } => format!("call:{name}:{summary}"),
        AgentEvent::ToolOutput { text, .. } => format!("output:{text}"),
        AgentEvent::ToolResult {
            content, is_error, ..
        } => format!("{}:{content}", if *is_error { "error" } else { "ok" }),
        AgentEvent::PermissionRequest {
            tool,
            summary,
            diff,
            allow_always,
            project_rules,
            ..
        } => format!(
            "ask:{tool}:{summary}{}{}{}",
            if diff.is_some() { " [diff]" } else { "" },
            if *allow_always { "" } else { " [once]" },
            if project_rules.is_empty() {
                String::new()
            } else {
                format!(" [project: {}]", project_rules.join(", "))
            }
        ),
        AgentEvent::Question { questions, .. } => format!(
            "question:{}",
            questions
                .iter()
                .map(|q| {
                    let labels: Vec<&str> = q.options.iter().map(|o| o.label.as_str()).collect();
                    format!("{} [{}]", q.question, labels.join("|"))
                })
                .collect::<Vec<_>>()
                .join(" ")
        ),
        AgentEvent::PlanApproval { plan, .. } => format!("plan:{plan}"),
        AgentEvent::StartWorktree { issue, prompt, .. } => {
            format!("start_worktree:#{issue}:{prompt}")
        }
        AgentEvent::ProjectStatus { .. } => "project_status".into(),
        AgentEvent::FollowUpWorktree { request, .. } => format!(
            "follow_up_worktree:#{}:{}",
            request.target.issue.unwrap_or_default(),
            request.instruction
        ),
        AgentEvent::ModeChanged(m) => format!("mode:{}", m.label()),
        AgentEvent::HookReview { hooks, .. } => format!("hook_review:{}", hooks.join(" ; ")),
        AgentEvent::Notice(n) => format!("notice:{n}"),
        AgentEvent::Todos(t) => format!("todos:{}", t.len()),
        AgentEvent::Compacted { .. } => "compacted".into(),
        AgentEvent::Checkpoint { .. } => return None,
        AgentEvent::FollowupUnfinished { text, why } => format!("unfinished:{why:?}:{text}"),
        AgentEvent::Rewound { report, .. } => format!("rewound:{report}"),
        AgentEvent::Forked { report, .. } => format!("forked:{report}"),
        AgentEvent::Retrying { .. } => "retrying".into(),
        AgentEvent::Usage(_)
        | AgentEvent::ContextTokens(_)
        | AgentEvent::ContextWindow(_)
        | AgentEvent::ContextBreakdown(_) => {
            return None;
        }
        AgentEvent::FollowupSent { text, guided, .. } => {
            format!("{}:{text}", if *guided { "guided" } else { "dequeued" })
        }
        AgentEvent::FollowupsDropped(d) => format!(
            "dropped:{}",
            d.iter()
                .map(|p| p.prompt.text.as_str())
                .collect::<Vec<_>>()
                .join("|")
        ),
        AgentEvent::FollowupRemoved { .. } => "removed".into(),
        AgentEvent::Error(e) => format!("failed:{e}"),
        AgentEvent::CancelConfirmed | AgentEvent::Settled(_) => return None,
        AgentEvent::TurnEnded => "turn_ended".into(),
    })
}

/// Runs one turn the way a UI would: events are read as they come and
/// `react` sees each one (described) with the turn's cancel token. For a
/// permission request it returns the decision; `None` leaves it unanswered.
/// For a question, `Allow` picks every question's first option and `Deny`
/// answers none. For a plan, `Allow` approves it and `Deny` keeps planning
/// with the feedback "use sqlite".
async fn run_turn(
    agent: Agent,
    prompt: impl Into<Prompt>,
    mut react: impl FnMut(&str, &CancellationToken) -> Option<Decision>,
) -> (Agent, Vec<String>) {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    let prompt = prompt.into();
    let task = tokio::spawn(async move {
        let mut agent = agent;
        agent.run_turn(prompt, &tx, &token).await;
        agent
    });

    let mut events: Vec<String> = Vec::new();
    let mut unanswered: Vec<Box<dyn std::any::Any>> = Vec::new();
    let read = async {
        while let Some(ev) = rx.recv().await {
            let Some(desc) = describe(&ev) else { continue };
            let decision = react(&desc, &cancel);
            match ev {
                AgentEvent::PermissionRequest { reply, .. } => match decision {
                    Some(d) => reply.send(d).unwrap(),
                    None => unanswered.push(Box::new(reply) as Box<dyn std::any::Any>),
                },
                AgentEvent::Question {
                    questions, reply, ..
                } => match decision {
                    Some(Decision::Deny) => reply.send(Vec::new()).unwrap(),
                    Some(_) => reply
                        .send(
                            questions
                                .iter()
                                .map(|q| Some(q.options[0].label.clone()))
                                .collect(),
                        )
                        .unwrap(),
                    None => unanswered.push(Box::new(reply)),
                },
                AgentEvent::PlanApproval { reply, .. } => match decision {
                    Some(Decision::Deny) => reply
                        .send(PlanReply::KeepPlanning("use sqlite".into()))
                        .unwrap(),
                    Some(_) => reply.send(PlanReply::Approve).unwrap(),
                    None => unanswered.push(Box::new(reply)),
                },
                AgentEvent::HookReview { reply, .. } => {
                    let _ = reply.send(decision == Some(Decision::Allow));
                }
                AgentEvent::ProjectStatus { reply } => reply.send("Project: demo".into()).unwrap(),
                AgentEvent::FollowUpWorktree { request, reply, .. } => reply
                    .send(match request.target.issue {
                        Some(12) => Ok(agentex_core::follow_up_worktree::Delivery {
                            delivery_id: "fu-1".into(),
                            task: "s1".into(),
                            issue: Some(12),
                            branch: "issue-12".into(),
                            title: String::new(),
                            instruction: request.instruction,
                            state: agentex_core::follow_up_worktree::State::Queued,
                            busy: true,
                            duplicate: false,
                            waiting_on: None,
                            continuation: None,
                        }),
                        _ => Err("No task fits.".into()),
                    })
                    .unwrap(),
                AgentEvent::StartWorktree { issue, reply, .. } => match decision {
                    Some(Decision::Deny) => reply.send(Err("no repository".into())).unwrap(),
                    _ => reply
                        .send(Ok(agentex_core::start_worktree::Started {
                            issue,
                            title: String::new(),
                            branch: format!("issue-{issue}"),
                            path: format!("/w/issue-{issue}").into(),
                            session_id: "s1".into(),
                            existing: false,
                            model: None,
                            effort: None,
                            reason: None,
                            continuation: None,
                            warning: None,
                        }))
                        .unwrap(),
                },
                _ => {}
            }
            // Consecutive text deltas read as one entry.
            match (events.last_mut(), desc.strip_prefix("text:")) {
                (Some(last), Some(t)) if last.starts_with("text:") => last.push_str(t),
                _ => events.push(desc),
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(20), read)
        .await
        .expect("turn did not finish within 20s");
    (task.await.unwrap(), events)
}

fn no_permissions(_: &str, _: &CancellationToken) -> Option<Decision> {
    None
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn anthropic_parallel_tools_round_trip() {
    let dir = TempDir::new();
    std::fs::write(dir.path().join("a.txt"), "alpha\n").unwrap();
    std::fs::write(dir.path().join("b.txt"), "beta\n").unwrap();
    let mock = MockProvider::start(vec![
        Reply::Sse(anthropic(
            [
                a_start(100),
                a_text(0, &["Let me ", "look."]),
                a_tool(1, "toolu_1", "read", &[r#"{"pa"#, r#"th": "a.txt"}"#]),
                a_tool(2, "toolu_2", "read", &[r#"{"path": "b.txt"}"#]),
                a_stop("tool_use", 20),
            ]
            .concat(),
        )),
        Reply::Sse(anthropic(
            [
                a_start(150),
                a_text(0, &["Both read."]),
                a_stop("end_turn", 5),
            ]
            .concat(),
        )),
    ])
    .await;

    let agent = agent(ApiKind::Anthropic, &mock.url, dir.path(), Mode::Default);
    let (agent, events) = run_turn(agent, "read the files", no_permissions).await;

    assert_eq!(
        events,
        [
            "turn_started",
            "text:Let me look.",
            // Read-only calls run together: both start before either ends.
            "call:read:a.txt",
            "call:read:b.txt",
            "ok:     1\talpha\n",
            "ok:     1\tbeta\n",
            "text:Both read.",
            "turn_ended",
        ]
    );
    assert_eq!(agent.usage.input_tokens, 250);
    assert_eq!(agent.usage.output_tokens, 25);

    let reqs = mock.requests();
    assert_eq!(reqs.len(), 2);
    let first = &reqs[0];
    assert_eq!(first.path, "/v1/messages");
    assert_eq!(first.headers["x-api-key"], "test-key");
    assert_eq!(first.headers["anthropic-version"], "2023-06-01");
    assert_eq!(first.body["model"], "mock-model");
    assert_eq!(first.body["stream"], true);
    assert_eq!(first.body["tools"].as_array().unwrap().len(), 14);
    assert_eq!(
        first.body["messages"],
        json!([{ "role": "user", "content": [{ "type": "text", "text": "read the files" }] }])
    );

    // The second request replays the tool calls and carries both results in
    // one user message.
    let msgs = &reqs[1].body["messages"];
    assert_eq!(msgs.as_array().unwrap().len(), 3);
    assert_eq!(
        msgs[1],
        json!({ "role": "assistant", "content": [
            { "type": "text", "text": "Let me look." },
            { "type": "tool_use", "id": "toolu_1", "name": "read", "input": { "path": "a.txt" } },
            { "type": "tool_use", "id": "toolu_2", "name": "read", "input": { "path": "b.txt" } },
        ]})
    );
    assert_eq!(
        msgs[2],
        json!({ "role": "user", "content": [
            { "type": "tool_result", "tool_use_id": "toolu_1", "content": "     1\talpha\n", "is_error": false },
            { "type": "tool_result", "tool_use_id": "toolu_2", "content": "     1\tbeta\n", "is_error": false },
        ]})
    );

    // The whole conversation was saved.
    let saved = Session::load(&agent.session_id).unwrap();
    assert_eq!(saved.history.len(), 4);
    assert_eq!(saved.title, "read the files");
}

#[tokio::test]
async fn openai_parallel_tools_round_trip() {
    let dir = TempDir::new();
    std::fs::write(dir.path().join("a.txt"), "alpha\n").unwrap();
    std::fs::write(dir.path().join("b.txt"), "beta\n").unwrap();
    let mock = MockProvider::start(vec![
        Reply::Sse(openai(
            [
                vec![
                    o_delta(json!({ "role": "assistant", "reasoning_content": "Two files." })),
                    // The two calls' arguments arrive interleaved.
                    o_call(0, Some(("call_a", "read")), r#"{"path""#),
                    o_call(1, Some(("call_b", "read")), r#"{"path": "b.txt"}"#),
                    o_call(0, None, r#": "a.txt"}"#),
                ],
                o_finish("tool_calls", 80, 12),
            ]
            .concat(),
        )),
        Reply::Sse(openai(
            [
                vec![o_text("Both "), o_text("read.")],
                o_finish("stop", 120, 4),
            ]
            .concat(),
        )),
    ])
    .await;

    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default);
    let (agent, events) = run_turn(agent, "read the files", no_permissions).await;

    assert_eq!(
        events,
        [
            "turn_started",
            "thinking:Two files.",
            // Read-only calls run together: both start before either ends.
            "call:read:a.txt",
            "call:read:b.txt",
            "ok:     1\talpha\n",
            "ok:     1\tbeta\n",
            "text:Both read.",
            "turn_ended",
        ]
    );
    assert_eq!(agent.usage.input_tokens, 200);
    assert_eq!(agent.usage.output_tokens, 16);

    let reqs = mock.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].path, "/chat/completions");
    assert_eq!(reqs[0].headers["authorization"], "Bearer test-key");
    assert_eq!(reqs[0].body["tools"].as_array().unwrap().len(), 14);
    assert_eq!(reqs[0].body["messages"][0]["role"], "system");

    let msgs = reqs[1].body["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 5);
    assert_eq!(
        msgs[2],
        json!({
            "role": "assistant",
            "content": "",
            "reasoning_content": "Two files.",
            "tool_calls": [
                { "id": "call_a", "type": "function",
                  "function": { "name": "read", "arguments": r#"{"path":"a.txt"}"# } },
                { "id": "call_b", "type": "function",
                  "function": { "name": "read", "arguments": r#"{"path":"b.txt"}"# } },
            ],
        })
    );
    assert_eq!(
        msgs[3],
        json!({ "role": "tool", "tool_call_id": "call_a", "content": "     1\talpha\n" })
    );
    assert_eq!(
        msgs[4],
        json!({ "role": "tool", "tool_call_id": "call_b", "content": "     1\tbeta\n" })
    );
}

/// Read-only calls run in parallel only with their neighbours: an edit (or
/// bash) between them runs on its own, in order, so a later read sees it.
#[tokio::test]
async fn read_only_groups_keep_order_around_edits() {
    let dir = TempDir::new();
    std::fs::write(dir.path().join("a.txt"), "alpha\n").unwrap();
    std::fs::write(dir.path().join("b.txt"), "beta\n").unwrap();
    let mock = MockProvider::start(vec![
        Reply::Sse(anthropic(
            [
                a_start(10),
                a_tool(0, "t1", "read", &[r#"{"path": "a.txt"}"#]),
                a_tool(1, "t2", "grep", &[r#"{"pattern": "beta"}"#]),
                a_tool(2, "t3", "glob", &[r#"{"pattern": "*.txt"}"#]),
                a_tool(
                    3,
                    "t4",
                    "edit",
                    &[r#"{"path": "a.txt", "old_string": "alpha", "new_string": "gamma"}"#],
                ),
                a_tool(4, "t5", "read", &[r#"{"path": "a.txt"}"#]),
                a_tool(5, "t6", "read", &[r#"{"path": "missing.txt"}"#]),
                a_stop("tool_use", 5),
            ]
            .concat(),
        )),
        Reply::Sse(anthropic(
            [a_start(10), a_text(0, &["Done."]), a_stop("end_turn", 1)].concat(),
        )),
    ])
    .await;

    let agent = agent(ApiKind::Anthropic, &mock.url, dir.path(), Mode::Bypass);
    let (_, events) = run_turn(agent, "go", no_permissions).await;

    let a = dir.path().join("a.txt");
    let b = dir.path().join("b.txt");
    let missing = dir.path().join("missing.txt");
    let mut glob_hits = [a.display().to_string(), b.display().to_string()];
    // glob sorts by mtime; both files were written within the same instant.
    let glob_ok = events
        .iter()
        .find(|e| e.starts_with("ok:") && e.contains(".txt\n"))
        .cloned()
        .unwrap();
    if !glob_ok.ends_with(&glob_hits[1]) {
        glob_hits.reverse();
    }
    assert_eq!(
        events,
        [
            "turn_started".to_string(),
            "call:read:a.txt".into(),
            "call:grep:beta".into(),
            "call:glob:*.txt".into(),
            "ok:     1\talpha\n".into(),
            format!("ok:{}", b.display()),
            format!("ok:{}", glob_hits.join("\n")),
            // The edit is allowed because the parallel read was recorded.
            "call:edit:a.txt".into(),
            format!("ok:Edited {} (1 replacement)", a.display()),
            "call:read:a.txt".into(),
            "call:read:missing.txt".into(),
            "ok:     1\tgamma\n".into(),
            format!(
                "error:Error: reading {}: No such file or directory (os error 2)",
                missing.display()
            ),
            "text:Done.".into(),
            "turn_ended".into(),
        ]
    );

    // All six results go back in one user message, in call order.
    let reqs = mock.requests();
    let results = reqs[1].body["messages"][2]["content"].as_array().unwrap();
    let ids: Vec<&str> = results
        .iter()
        .map(|r| r["tool_use_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["t1", "t2", "t3", "t4", "t5", "t6"]);
}

#[tokio::test]
async fn permission_flow_allow_always_and_deny() {
    let dir = TempDir::new();
    let mock = MockProvider::start(vec![
        Reply::Sse(openai(
            [
                vec![
                    o_call(0, Some(("c1", "bash")), r#"{"command": "echo one"}"#),
                    o_call(1, Some(("c2", "bash")), r#"{"command": "echo two"}"#),
                    o_call(
                        2,
                        Some(("c3", "write")),
                        r#"{"path": "new.txt", "content": "hi\n"}"#,
                    ),
                ],
                o_finish("tool_calls", 10, 10),
            ]
            .concat(),
        )),
        Reply::Sse(openai(
            [vec![o_text("ok")], o_finish("stop", 10, 1)].concat(),
        )),
    ])
    .await;

    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default);
    let (agent, events) = run_turn(agent, "go", |ev, _| {
        if ev.starts_with("ask:bash") {
            Some(Decision::AllowAlways)
        } else if ev.starts_with("ask:write") {
            Some(Decision::Deny)
        } else {
            None
        }
    })
    .await;

    assert_eq!(
        events,
        [
            "turn_started",
            "call:bash:echo one",
            "ask:bash:echo one [project: bash(echo one)]",
            "output:one\n",
            "ok:one\n",
            // Allowed for the rest of the session: no second prompt.
            "call:bash:echo two",
            "output:two\n",
            "ok:two\n",
            "call:write:new.txt",
            "ask:write:new.txt [diff] [project: write(new.txt)]",
            "error:The user denied this tool call.",
            "text:ok",
            "turn_ended",
        ]
    );
    assert!(!dir.path().join("new.txt").exists());
    let last = &agent.history[2];
    assert_eq!(last.role, Role::User);
    assert_eq!(last.content.len(), 3);
}

#[tokio::test]
async fn plan_mode_refuses_edits_without_asking() {
    let dir = TempDir::new();
    let mock = MockProvider::start(vec![
        Reply::Sse(anthropic(
            [
                a_start(10),
                a_tool(0, "t1", "write", &[r#"{"path": "x.txt", "content": "x"}"#]),
                a_stop("tool_use", 5),
            ]
            .concat(),
        )),
        Reply::Sse(anthropic(
            [
                a_start(10),
                a_text(0, &["Plan only."]),
                a_stop("end_turn", 2),
            ]
            .concat(),
        )),
    ])
    .await;

    let agent = agent(ApiKind::Anthropic, &mock.url, dir.path(), Mode::Plan);
    let (_, events) = run_turn(agent, "change it", no_permissions).await;

    assert_eq!(
        events,
        [
            "turn_started",
            "call:write:x.txt",
            "error:Refused: plan mode is read-only. Describe the change instead of making it.",
            "text:Plan only.",
            "turn_ended",
        ]
    );
    assert!(!dir.path().join("x.txt").exists());
    // Plan mode is a reminder in the conversation; the system prompt and
    // the session context stay as in any other mode.
    let first = &mock.requests()[0];
    assert!(!first.prompt().contains("Plan mode is on"));
    assert!(
        first.body["messages"]
            .to_string()
            .contains("Plan mode is on")
    );
}

#[tokio::test]
async fn max_tokens_cuts_off_text() {
    let dir = TempDir::new();
    let mock = MockProvider::start(vec![Reply::Sse(anthropic(
        [
            a_start(10),
            a_text(0, &["A long answer that"]),
            a_stop("max_tokens", 32_000),
        ]
        .concat(),
    ))])
    .await;

    let agent = agent(ApiKind::Anthropic, &mock.url, dir.path(), Mode::Default);
    let (agent, events) = run_turn(agent, "explain", no_permissions).await;

    assert_eq!(
        events,
        [
            "turn_started",
            "text:A long answer that",
            "failed:Response hit the max_tokens limit and was cut off.",
            "turn_ended",
        ]
    );
    // The partial answer stays in the history.
    assert_eq!(agent.history.len(), 2);
    assert_eq!(mock.requests().len(), 1);
}

#[tokio::test]
async fn max_tokens_truncated_tool_call_is_not_run() {
    let dir = TempDir::new();
    let mock = MockProvider::start(vec![
        Reply::Sse(openai(
            [
                vec![o_call(
                    0,
                    Some(("c1", "write")),
                    r#"{"path": "big.txt", "content": "hel"#,
                )],
                o_finish("length", 10, 32_000),
            ]
            .concat(),
        )),
        Reply::Sse(openai(
            [vec![o_text("I'll split it.")], o_finish("stop", 10, 3)].concat(),
        )),
    ])
    .await;

    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Bypass);
    let (agent, events) = run_turn(agent, "write a big file", no_permissions).await;

    let not_run = "Not run: the response was cut off by max_tokens. Retry with a smaller call.";
    assert_eq!(
        events,
        [
            "turn_started",
            "call:write:",
            &format!("error:{not_run}"),
            "text:I'll split it.",
            "turn_ended",
        ]
    );
    assert!(!dir.path().join("big.txt").exists());
    let Block::ToolUse { input, .. } = &agent.history[1].content[0] else {
        panic!("expected a tool_use block");
    };
    assert_eq!(
        input["__invalid_json"],
        r#"{"path": "big.txt", "content": "hel"#
    );
    let reqs = mock.requests();
    let msgs = reqs[1].body["messages"].as_array().unwrap();
    assert_eq!(
        msgs.last().unwrap(),
        &json!({ "role": "tool", "tool_call_id": "c1", "content": not_run })
    );
}

#[tokio::test]
async fn invalid_tool_json_is_reported_to_the_model() {
    let dir = TempDir::new();
    let mock = MockProvider::start(vec![
        Reply::Sse(anthropic(
            [
                a_start(10),
                a_tool(0, "t1", "read", &[r#"{"path": a.txt}"#]),
                a_stop("tool_use", 5),
            ]
            .concat(),
        )),
        Reply::Sse(anthropic(
            [
                a_start(10),
                a_text(0, &["Retrying."]),
                a_stop("end_turn", 2),
            ]
            .concat(),
        )),
    ])
    .await;

    let agent = agent(ApiKind::Anthropic, &mock.url, dir.path(), Mode::Default);
    let (_, events) = run_turn(agent, "read a.txt", no_permissions).await;

    let msg = "Error: tool input was not valid JSON (possibly truncated); retry the call";
    assert_eq!(
        events,
        [
            "turn_started",
            "call:read:",
            &format!("error:{msg}"),
            "text:Retrying.",
            "turn_ended",
        ]
    );
    let reqs = mock.requests();
    assert_eq!(
        reqs[1].body["messages"][2]["content"][0],
        json!({ "type": "tool_result", "tool_use_id": "t1", "content": msg, "is_error": true })
    );
}

#[tokio::test]
async fn cancel_while_streaming() {
    let dir = TempDir::new();
    let partial = anthropic(
        [
            a_start(10),
            vec![
                json!({ "type": "content_block_start", "index": 0,
                        "content_block": { "type": "text", "text": "" } }),
                json!({ "type": "content_block_delta", "index": 0,
                        "delta": { "type": "text_delta", "text": "Hel" } }),
            ],
        ]
        .concat(),
    );
    let mock = MockProvider::start(vec![Reply::Hang(partial)]).await;

    let agent = agent(ApiKind::Anthropic, &mock.url, dir.path(), Mode::Default);
    let (agent, events) = run_turn(agent, "hi", |ev, cancel| {
        if ev.starts_with("text:") {
            cancel.cancel();
        }
        None
    })
    .await;

    // No error is shown for a cancellation, and the partial reply is dropped.
    assert_eq!(events, ["turn_started", "text:Hel", "turn_ended"]);
    assert_eq!(agent.history.len(), 1);
    assert_eq!(mock.requests().len(), 1);
}

#[tokio::test]
async fn cancel_while_waiting_for_permission() {
    let dir = TempDir::new();
    let mock = MockProvider::start(vec![Reply::Sse(openai(
        [
            vec![o_call(
                0,
                Some(("c1", "bash")),
                r#"{"command": "touch ran"}"#,
            )],
            o_finish("tool_calls", 10, 5),
        ]
        .concat(),
    ))])
    .await;

    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default);
    let (agent, events) = run_turn(agent, "go", |ev, cancel| {
        if ev.starts_with("ask:") {
            cancel.cancel();
        }
        None
    })
    .await;

    assert_eq!(
        events,
        [
            "turn_started",
            "call:bash:touch ran",
            "ask:bash:touch ran [project: bash(touch ran)]",
            "error:The user denied this tool call.",
            "turn_ended",
        ]
    );
    assert!(!dir.path().join("ran").exists());
    // The tool_use still gets its tool_result, and nothing more is sent.
    assert_eq!(agent.history.len(), 3);
    assert_eq!(mock.requests().len(), 1);
}

#[tokio::test]
async fn cancel_running_command() {
    let dir = TempDir::new();
    let mock = MockProvider::start(vec![Reply::Sse(anthropic(
        [
            a_start(10),
            a_tool(0, "t1", "bash", &[r#"{"command": "sleep 30"}"#]),
            a_stop("tool_use", 5),
        ]
        .concat(),
    ))])
    .await;

    let agent = agent(ApiKind::Anthropic, &mock.url, dir.path(), Mode::Bypass);
    let started = std::time::Instant::now();
    let (agent, events) = run_turn(agent, "wait", |ev, cancel| {
        if ev.starts_with("call:bash") {
            // Give the command time to start.
            let cancel = cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                cancel.cancel();
            });
        }
        None
    })
    .await;

    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(
        events,
        [
            "turn_started",
            "call:bash:sleep 30",
            "error:Error: cancelled by user",
            "turn_ended",
        ]
    );
    assert_eq!(agent.history.len(), 3);
    assert_eq!(mock.requests().len(), 1);
}

#[tokio::test]
async fn bash_output_streams_before_the_result() {
    let dir = TempDir::new();
    let mock = MockProvider::start(vec![
        Reply::Sse(anthropic(
            [
                a_start(10),
                a_tool(
                    0,
                    "t1",
                    "bash",
                    &[r#"{"command": "echo one; sleep 0.5; echo two"}"#],
                ),
                a_stop("tool_use", 5),
            ]
            .concat(),
        )),
        Reply::Sse(anthropic(
            [a_start(20), a_text(0, &["Done."]), a_stop("end_turn", 2)].concat(),
        )),
    ])
    .await;

    let agent = agent(ApiKind::Anthropic, &mock.url, dir.path(), Mode::Bypass);
    let started = std::time::Instant::now();
    let mut first_line_at = None;
    let (_, events) = run_turn(agent, "run it", |ev, _| {
        if ev == "output:one\n" {
            first_line_at = Some(started.elapsed());
        }
        None
    })
    .await;

    assert_eq!(
        events,
        [
            "turn_started",
            "call:bash:echo one; sleep 0.5; echo two",
            "output:one\n",
            "output:two\n",
            "ok:one\ntwo\n",
            "text:Done.",
            "turn_ended",
        ]
    );
    // The first line arrived while the command was still sleeping.
    assert!(started.elapsed() - first_line_at.unwrap() >= Duration::from_millis(400));
}

#[tokio::test]
async fn background_shell_across_tool_calls() {
    let dir = TempDir::new();
    let mock = MockProvider::start(vec![
        Reply::Sse(anthropic(
            [
                a_start(10),
                a_tool(
                    0,
                    "t1",
                    "bash",
                    &[r#"{"command": "echo listening; sleep 30", "run_in_background": true}"#],
                ),
                a_stop("tool_use", 5),
            ]
            .concat(),
        )),
        Reply::Sse(anthropic(
            [
                a_start(10),
                a_tool(0, "t2", "bash", &[r#"{"command": "sleep 0.3"}"#]),
                a_tool(1, "t3", "bash_output", &[r#"{"shell_id": "shell_1"}"#]),
                a_tool(2, "t4", "kill_shell", &[r#"{"shell_id": "shell_1"}"#]),
                a_stop("tool_use", 5),
            ]
            .concat(),
        )),
        Reply::Sse(anthropic(
            [a_start(20), a_text(0, &["Stopped."]), a_stop("end_turn", 2)].concat(),
        )),
    ])
    .await;

    let agent = agent(ApiKind::Anthropic, &mock.url, dir.path(), Mode::Bypass);
    let started = std::time::Instant::now();
    let (_, events) = run_turn(agent, "start the server", no_permissions).await;

    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(
        events,
        [
            "turn_started",
            "call:bash:echo listening; sleep 30 (background)",
            "ok:Started background shell shell_1. You will be notified when it exits; read its output sooner with bash_output, stop it with kill_shell.",
            "call:bash:sleep 0.3",
            "ok:(no output)",
            "call:bash_output:shell_1",
            "ok:listening\n[shell_1 still running]",
            "call:kill_shell:shell_1",
            "ok:Killed shell_1: echo listening; sleep 30",
            "text:Stopped.",
            "turn_ended",
        ]
    );
}

#[tokio::test]
async fn background_shell_wakes_the_agent_when_it_ends() {
    let dir = TempDir::new();
    let mock = MockProvider::start(vec![
        Reply::Sse(o_calls_sse(&[(
            "p1",
            "bash",
            r#"{"command": "sleep 1; echo hi", "run_in_background": true}"#,
        )])),
        Reply::Sse(o_text_sse("Started it.")),
        // The notification turn, with no user prompt.
        Reply::Sse(o_text_sse("It printed hi.")),
    ])
    .await;

    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Bypass);
    let (session, mut rx) = SessionHandle::spawn(&tokio::runtime::Handle::current(), agent);
    session.send(Command::Prompt("run it".into()));
    let events = session_events(&mut rx, 2).await;
    assert_eq!(
        events,
        [
            "turn_started",
            "call:bash:sleep 1; echo hi (background)",
            "ok:Started background shell shell_1. You will be notified when it exits; read its output sooner with bash_output, stop it with kill_shell.",
            "text:Started it.",
            "turn_ended",
            "turn_started",
            "text:It printed hi.",
            "turn_ended",
        ]
    );
    assert!(!session.background_busy());

    let reqs = mock.requests();
    assert_eq!(reqs.len(), 3);
    let body = reqs[2].text();
    assert!(body.contains("<task-notification>"), "{body}");
    assert!(body.contains("<task-id>shell_1</task-id>"));
    assert!(body.contains("<status>completed</status>"));
    assert!(body.contains(r#"Background command \"sleep 1; echo hi\" completed (exit code 0)"#));
    assert!(body.contains("hi"));
}

/// Whether nothing came since, but that the session settled.
fn quiet(rx: &mut mpsc::UnboundedReceiver<AgentEvent>) -> bool {
    std::iter::from_fn(|| rx.try_recv().ok()).all(|e| matches!(e, AgentEvent::Settled(_)))
}

/// The next event, but that the session settled.
async fn unsettled(rx: &mut mpsc::UnboundedReceiver<AgentEvent>) -> Option<AgentEvent> {
    loop {
        match rx.recv().await {
            Some(AgentEvent::Settled(_)) => {}
            ev => return ev,
        }
    }
}

/// The outcomes `rx` says the session settled with, each with how many turns
/// had ended by then, until `count` came.
async fn settled(
    rx: &mut mpsc::UnboundedReceiver<AgentEvent>,
    count: usize,
) -> Vec<(usize, agentex_core::continuation::Outcome)> {
    let (mut turns, mut out) = (0, Vec::new());
    tokio::time::timeout(Duration::from_secs(20), async {
        while out.len() < count {
            match rx.recv().await.expect("the session lives") {
                AgentEvent::TurnEnded => turns += 1,
                AgentEvent::Settled(outcome) => out.push((turns, outcome)),
                _ => {}
            }
        }
    })
    .await
    .expect("settles");
    out
}

#[tokio::test]
async fn a_session_settles_once_after_its_last_queued_turn() {
    use agentex_core::continuation::Outcome;
    let dir = TempDir::new();
    let mock = MockProvider::routed(vec![(
        "",
        vec![
            Routed::After(Duration::from_millis(400), o_text_sse("One.")),
            Routed::Sse(o_text_sse("Two.")),
        ],
    )])
    .await;
    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Bypass);
    let (session, mut rx) = SessionHandle::spawn(&tokio::runtime::Handle::current(), agent);
    session.send(Command::Prompt("first".into()));
    session.follow_up("second".into(), Followup::Queue);
    // Not between the two turns.
    assert_eq!(settled(&mut rx, 1).await, [(2, Outcome::Finished)]);
}

#[tokio::test]
async fn a_session_settles_as_stopped_or_failed() {
    use agentex_core::continuation::Outcome;
    let dir = TempDir::new();
    let mock = MockProvider::routed(vec![(
        "",
        vec![Routed::After(Duration::from_secs(10), o_text_sse("Late."))],
    )])
    .await;
    let slow = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Bypass);
    let (session, mut rx) = SessionHandle::spawn(&tokio::runtime::Handle::current(), slow);
    session.send(Command::Prompt("go".into()));
    session_events_until_started(&mut rx).await;
    session.cancel();
    assert_eq!(settled(&mut rx, 1).await, [(1, Outcome::Stopped)]);

    // Refused before any request: this model takes no images.
    let mock = MockProvider::start(vec![]).await;
    let blind = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Bypass);
    let (session, mut rx) = SessionHandle::spawn(&tokio::runtime::Handle::current(), blind);
    session.send(Command::Prompt(Prompt {
        text: "look".into(),
        images: vec![png(dir.path(), "a.png")],
    }));
    assert_eq!(settled(&mut rx, 1).await, [(1, Outcome::Failed)]);

    // A hook blocks the prompt: its turn ends well, and nothing was done,
    // whatever runs after it.
    let block = hook(
        HookEvent::UserPromptSubmit,
        None,
        r#"grep -q secret && echo '{"decision":"block","reason":"no"}' || true"#,
    );
    let mock = MockProvider::start(vec![Reply::Sse(o_text_sse("Hi."))]).await;
    let hooked = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Bypass)
        .with_hooks(Hooks::from_hooks(vec![block]));
    let (session, mut rx) = SessionHandle::spawn(&tokio::runtime::Handle::current(), hooked);
    session.send(Command::Prompt("my secret".into()));
    session.follow_up("hello".into(), Followup::Queue);
    assert_eq!(settled(&mut rx, 1).await[0].1, Outcome::Failed);
}

async fn session_events_until_started(rx: &mut mpsc::UnboundedReceiver<AgentEvent>) {
    while !matches!(rx.recv().await, Some(AgentEvent::TurnStarted)) {}
}

/// A UI that waits for the session to settle (`-p` mode) must not see it
/// idle while the notification turn is still to run or running.
#[tokio::test]
async fn session_is_not_idle_during_a_notification_turn() {
    let dir = TempDir::new();
    let mock = MockProvider::routed(vec![(
        "",
        vec![
            Routed::Sse(o_calls_sse(&[(
                "p1",
                "bash",
                r#"{"command": "sleep 0.3; echo hi", "run_in_background": true}"#,
            )])),
            // The shell ends while this response is still coming.
            Routed::After(Duration::from_millis(700), o_text_sse("Started it.")),
            Routed::After(Duration::from_millis(500), o_text_sse("It printed hi.")),
        ],
    )])
    .await;

    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Bypass);
    let (session, mut rx) = SessionHandle::spawn(&tokio::runtime::Handle::current(), agent);
    session.send(Command::Prompt("run it".into()));
    session_events(&mut rx, 1).await;
    // Poll the way a waiting UI would.
    tokio::time::timeout(Duration::from_secs(10), async {
        while session.working() || session.background_busy() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("settles");
    let mut rest = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        rest.extend(describe(&ev));
    }
    assert_eq!(
        rest,
        ["turn_started", "text:It printed hi.", "turn_ended"],
        "settled before the notification turn ended"
    );
    // `idle` agrees.
    tokio::time::timeout(Duration::from_secs(1), session.idle())
        .await
        .expect("idle");
}

#[tokio::test]
async fn background_shell_read_to_the_end_is_not_notified() {
    let dir = TempDir::new();
    let mock = MockProvider::start(vec![
        Reply::Sse(o_calls_sse(&[(
            "p1",
            "bash",
            r#"{"command": "echo hi", "run_in_background": true}"#,
        )])),
        // It ends while the model waits; the model reads it to the end
        // before the news could reach it.
        Reply::Sse(o_calls_sse(&[
            ("p2", "bash", r#"{"command": "sleep 0.5"}"#),
            ("p3", "bash_output", r#"{"shell_id": "shell_1"}"#),
        ])),
        Reply::Sse(o_text_sse("Done.")),
    ])
    .await;

    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Bypass);
    let (session, mut rx) = SessionHandle::spawn(&tokio::runtime::Handle::current(), agent);
    session.send(Command::Prompt("run it".into()));
    let events = session_events(&mut rx, 1).await;
    assert!(
        events.contains(&"ok:hi\n[shell_1 exited with code 0]".to_string()),
        "{events:#?}"
    );
    // No turn follows, and nothing is waiting.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(quiet(&mut rx));
    assert!(!session.background_busy());
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 3);
    assert!(
        reqs.iter()
            .all(|r| !r.text().contains("<task-notification>"))
    );
}

// ---------------------------------------------------------------------------
// MCP
// ---------------------------------------------------------------------------

fn mcp_servers(entries: &[(&str, ServerConfig)]) -> BTreeMap<String, ServerConfig> {
    entries
        .iter()
        .map(|(n, c)| (n.to_string(), c.clone()))
        .collect()
}

fn mock_mcp_server() -> ServerConfig {
    ServerConfig {
        command: "python3".into(),
        args: vec![concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/mock_mcp.py").into()],
        ..ServerConfig::default()
    }
}

#[tokio::test]
async fn mcp_tools_always_ask_like_zcode() {
    let dir = TempDir::new();
    let mock = MockProvider::start(vec![
        Reply::Sse(anthropic(
            [
                a_start(10),
                a_tool(0, "t1", "mcp__mock__lookup", &[r#"{"key": "k1"}"#]),
                a_tool(1, "t2", "mcp__mock__lookup", &[r#"{"key": "k2"}"#]),
                a_tool(2, "t3", "mcp__mock__echo", &[r#"{"text": "hello"}"#]),
                a_tool(3, "t4", "mcp__mock__fail", &["{}"]),
                a_stop("tool_use", 5),
            ]
            .concat(),
        )),
        Reply::Sse(anthropic(
            [a_start(10), a_text(0, &["done"]), a_stop("end_turn", 1)].concat(),
        )),
    ])
    .await;

    let mcp = Mcp::start(
        &tokio::runtime::Handle::current(),
        &mcp_servers(&[("mock", mock_mcp_server())]),
        dir.path(),
    );
    // Accept edits mode: MCP tools still ask.
    let agent = agent(ApiKind::Anthropic, &mock.url, dir.path(), Mode::AcceptEdits).with_mcp(mcp);
    let (_, events) = run_turn(agent, "go", |ev, _| {
        if ev.starts_with("ask:mcp__mock__lookup") {
            Some(Decision::AllowAlways)
        } else {
            ev.starts_with("ask:").then_some(Decision::Allow)
        }
    })
    .await;

    assert_eq!(
        events,
        [
            "turn_started",
            // A read-only hint doesn't skip the prompt.
            r#"call:mcp__mock__lookup:{"key":"k1"}"#,
            r#"ask:mcp__mock__lookup:{"key":"k1"} [project: mcp__mock__lookup]"#,
            "ok:found k1",
            // Always allowed for the session.
            r#"call:mcp__mock__lookup:{"key":"k2"}"#,
            "ok:found k2",
            r#"call:mcp__mock__echo:{"text":"hello"}"#,
            r#"ask:mcp__mock__echo:{"text":"hello"} [project: mcp__mock__echo]"#,
            "ok:hello",
            "call:mcp__mock__fail:{}",
            "ask:mcp__mock__fail:{} [project: mcp__mock__fail]",
            "error:Error: it broke",
            "text:done",
            "turn_ended",
        ]
    );
    // All tools, from both pages of tools/list, next to the built-ins.
    let names: Vec<String> = mock.requests()[0].body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    for n in [
        "bash",
        "mcp__mock__lookup",
        "mcp__mock__echo",
        "mcp__mock__fail",
        "mcp__mock__wipe",
    ] {
        assert!(names.iter().any(|x| x == n), "{n} missing from {names:?}");
    }
}

#[tokio::test]
async fn the_local_chat_runs_mcp_tools_not_marked_as_writing() {
    let dir = TempDir::new();
    main_checkout(dir.path());
    let mock = mock_calls(&[
        ("mcp__mock__lookup", r#"{"key": "k"}"#),
        ("mcp__mock__echo", r#"{"text": "hello"}"#),
        ("mcp__mock__wipe", "{}"),
    ])
    .await;
    let mcp = Mcp::start(
        &tokio::runtime::Handle::current(),
        &mcp_servers(&[("mock", mock_mcp_server())]),
        dir.path(),
    );
    let a = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default).with_mcp(mcp);
    let (_, events) = run_turn(a, "go", no_permissions).await;
    assert!(!asked(&events), "{events:#?}");
    for want in ["ok:found k", "ok:hello"] {
        assert!(events.contains(&want.to_string()), "{want}: {events:#?}");
    }
    let refused = format!("error:{}", agentex_core::agent::LOCAL_MCP_REFUSAL);
    assert_eq!(
        events.iter().filter(|e| **e == refused).count(),
        1,
        "{events:#?}"
    );
}

#[tokio::test]
async fn mcp_plan_mode_and_broken_server() {
    let dir = TempDir::new();
    let mock = MockProvider::start(vec![
        Reply::Sse(openai(
            [
                vec![
                    o_call(0, Some(("c1", "mcp__mock__echo")), r#"{"text": "x"}"#),
                    o_call(1, Some(("c2", "mcp__mock__wipe")), "{}"),
                    o_call(2, Some(("c3", "mcp__mock__lookup")), r#"{"key": "y"}"#),
                ],
                o_finish("tool_calls", 10, 10),
            ]
            .concat(),
        )),
        Reply::Sse(openai(
            [vec![o_text("ok")], o_finish("stop", 10, 1)].concat(),
        )),
    ])
    .await;

    let broken = ServerConfig {
        command: "agentex-no-such-command".into(),
        ..ServerConfig::default()
    };
    let mcp = Mcp::start(
        &tokio::runtime::Handle::current(),
        &mcp_servers(&[("mock", mock_mcp_server()), ("broken", broken)]),
        dir.path(),
    );
    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Plan).with_mcp(mcp);
    let (_, events) = run_turn(agent, "look", |ev, _| {
        if ev.starts_with("ask:mcp__mock__echo") {
            // Not offered in plan mode: taken as a plain allow.
            Some(Decision::AllowAlways)
        } else {
            ev.starts_with("ask:").then_some(Decision::Deny)
        }
    })
    .await;

    assert!(
        events[1].starts_with("failed:MCP server 'broken': starting `agentex-no-such-command`"),
        "{events:?}"
    );
    assert_eq!(
        events[2..],
        [
            r#"call:mcp__mock__echo:{"text":"x"}"#,
            r#"ask:mcp__mock__echo:{"text":"x"} [once]"#,
            "ok:x",
            "call:mcp__mock__wipe:{}",
            "error:Refused: plan mode does not allow MCP tools the server marks destructive.",
            r#"call:mcp__mock__lookup:{"key":"y"}"#,
            r#"ask:mcp__mock__lookup:{"key":"y"} [once]"#,
            "error:The user denied this tool call.",
            "text:ok",
            "turn_ended",
        ]
    );
}

#[tokio::test]
async fn mcp_bypass_mode_never_asks() {
    let dir = TempDir::new();
    let mock = MockProvider::start(vec![
        Reply::Sse(anthropic(
            [
                a_start(10),
                a_tool(0, "t1", "mcp__mock__wipe", &["{}"]),
                a_stop("tool_use", 5),
            ]
            .concat(),
        )),
        Reply::Sse(anthropic(
            [a_start(10), a_text(0, &["gone"]), a_stop("end_turn", 1)].concat(),
        )),
    ])
    .await;

    let mcp = Mcp::start(
        &tokio::runtime::Handle::current(),
        &mcp_servers(&[("mock", mock_mcp_server())]),
        dir.path(),
    );
    let agent = agent(ApiKind::Anthropic, &mock.url, dir.path(), Mode::Bypass).with_mcp(mcp);
    let (_, events) = run_turn(agent, "wipe", no_permissions).await;
    assert_eq!(
        events,
        [
            "turn_started",
            "call:mcp__mock__wipe:{}",
            "ok:wiped",
            "text:gone",
            "turn_ended",
        ]
    );
}

// Persistent permission rules (allow / deny / ask), as in ZCode.

/// A first reply with these OpenAI tool calls, then "ok".
async fn mock_calls(calls: &[(&str, &str)]) -> MockProvider {
    let chunks: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(i, (name, args))| o_call(i, Some((&format!("c{i}"), name)), args))
        .collect();
    MockProvider::start(vec![
        Reply::Sse(openai([chunks, o_finish("tool_calls", 10, 10)].concat())),
        Reply::Sse(openai(
            [vec![o_text("ok")], o_finish("stop", 10, 1)].concat(),
        )),
    ])
    .await
}

fn rules(allow: &[&str], deny: &[&str], ask: &[&str]) -> Permissions {
    Permissions::from_lists(allow, deny, ask).unwrap()
}

const DENIED_BY_RULE: &str = "error:Refused: the user's permission rules deny this call.";

#[tokio::test]
async fn permission_rules_allow_deny_and_ask() {
    let dir = TempDir::new();
    std::fs::write(dir.path().join("a.txt"), "alpha\n").unwrap();
    std::fs::write(dir.path().join("secret.txt"), "hidden\n").unwrap();
    let mock = mock_calls(&[
        ("bash", r#"{"command": "echo ok one"}"#),
        ("bash", r#"{"command": "echo ok && rm -rf a.txt"}"#),
        ("bash", r#"{"command": "echo other"}"#),
        // A deny rule takes a read-only call out of the parallel group.
        ("read", r#"{"path": "a.txt"}"#),
        ("read", r#"{"path": "secret.txt"}"#),
        ("glob", r#"{"pattern": "*.lock"}"#),
    ])
    .await;
    let agent =
        agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default).with_permissions(rules(
            &["bash(echo ok:*)"],
            &["bash(rm:*)", "read(secret.txt)"],
            &["glob"],
        ));
    let (_, events) = run_turn(agent, "go", |ev, _| {
        ev.starts_with("ask:").then_some(Decision::Allow)
    })
    .await;
    assert_eq!(
        events,
        [
            "turn_started",
            "call:bash:echo ok one",
            "output:ok one\n",
            "ok:ok one\n",
            // One part matches a deny rule: the whole command is refused.
            "call:bash:echo ok && rm -rf a.txt",
            DENIED_BY_RULE,
            // No rule: the mode decides, and the prompt offers a project rule.
            "call:bash:echo other",
            "ask:bash:echo other [project: bash(echo other)]",
            "output:other\n",
            "ok:other\n",
            "call:read:a.txt",
            "ok:     1\talpha\n",
            "call:read:secret.txt",
            DENIED_BY_RULE,
            // An ask rule makes a read-only tool ask, with no "always" choice.
            "call:glob:*.lock",
            "ask:glob:*.lock [once]",
            "ok:No files found",
            "text:ok",
            "turn_ended",
        ]
    );
    assert!(dir.path().join("a.txt").exists());
}

#[tokio::test]
async fn permission_rule_precedence() {
    // Deny beats allow, ask beats allow.
    let dir = TempDir::new();
    let mock = mock_calls(&[
        ("bash", r#"{"command": "git push --force"}"#),
        ("bash", r#"{"command": "echo publish"}"#),
        ("bash", r#"{"command": "echo fine"}"#),
        ("write", r#"{"path": "Cargo.lock", "content": "x"}"#),
        ("write", r#"{"path": "notes.txt", "content": "x"}"#),
    ])
    .await;
    let agent =
        agent(ApiKind::Openai, &mock.url, dir.path(), Mode::AcceptEdits).with_permissions(rules(
            &["bash"],
            &["bash(git push:*)"],
            &["bash(echo publish)", "edit(*.lock)"],
        ));
    let (_, events) = run_turn(agent, "go", |ev, _| {
        ev.starts_with("ask:").then_some(Decision::Deny)
    })
    .await;
    assert_eq!(
        events[..13],
        [
            "turn_started",
            "call:bash:git push --force",
            DENIED_BY_RULE,
            "call:bash:echo publish",
            "ask:bash:echo publish [once]",
            "error:The user denied this tool call.",
            "call:bash:echo fine",
            "output:fine\n",
            "ok:fine\n",
            // `edit` rules cover write; the ask rule beats accept-edits mode.
            "call:write:Cargo.lock",
            "ask:write:Cargo.lock [diff] [once]",
            "error:The user denied this tool call.",
            "call:write:notes.txt",
        ]
    );
    assert!(events[13].starts_with("ok:Wrote 1 lines to "), "{events:?}");
    assert_eq!(events[14..], ["text:ok", "turn_ended"]);
}

#[tokio::test]
async fn allow_rules_do_not_loosen_plan_mode_and_bypass_skips_rules() {
    let dir = TempDir::new();
    let mock = mock_calls(&[
        ("bash", r#"{"command": "echo hi"}"#),
        ("read", r#"{"path": "missing.txt"}"#),
    ])
    .await;
    let plan = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Plan).with_permissions(rules(
        &["bash"],
        &[],
        &[],
    ));
    let (_, events) = run_turn(plan, "go", no_permissions).await;
    assert_eq!(
        events[1..3],
        [
            "call:bash:echo hi",
            "error:Refused: plan mode is read-only. Describe the change instead of making it.",
        ]
    );

    // As in ZCode, bypass mode comes before every rule.
    let mock = mock_calls(&[("bash", r#"{"command": "echo hi"}"#)]).await;
    let bypass = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Bypass)
        .with_permissions(rules(&[], &["bash"], &["bash"]));
    let (_, events) = run_turn(bypass, "go", no_permissions).await;
    assert_eq!(
        events[1..4],
        ["call:bash:echo hi", "output:hi\n", "ok:hi\n"]
    );
}

#[tokio::test]
async fn always_allow_in_project_saves_the_rule() {
    let dir = TempDir::new();
    let file = permissions::project_file(dir.path());
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(
        &file,
        "# team rules\n[permissions]\ndeny = [\"bash(rm:*)\"]\n",
    )
    .unwrap();
    let mock = mock_calls(&[
        ("bash", r#"{"command": "echo hi"}"#),
        ("bash", r#"{"command": "echo hi"}"#),
        ("bash", r#"{"command": "echo bye"}"#),
    ])
    .await;
    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default);
    let (_, events) = run_turn(agent, "go", |ev, _| {
        if ev.starts_with("ask:bash:echo hi") {
            Some(Decision::AllowProject)
        } else {
            ev.starts_with("ask:").then_some(Decision::Deny)
        }
    })
    .await;
    assert_eq!(
        events,
        [
            "turn_started",
            "call:bash:echo hi",
            "ask:bash:echo hi [project: bash(echo hi)]",
            "output:hi\n",
            "ok:hi\n",
            // The saved rule applies at once, and only to this command.
            "call:bash:echo hi",
            "output:hi\n",
            "ok:hi\n",
            "call:bash:echo bye",
            "ask:bash:echo bye [project: bash(echo bye)]",
            "error:The user denied this tool call.",
            "text:ok",
            "turn_ended",
        ]
    );
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(text.starts_with("# team rules\n"), "{text}");
    let mut saved = Permissions::default();
    saved.load_file(&file).unwrap();
    let rule_texts = |r: &[permissions::Rule]| r.iter().map(|r| r.to_string()).collect::<Vec<_>>();
    assert_eq!(rule_texts(&saved.allow), ["bash(echo hi)"]);
    assert_eq!(rule_texts(&saved.deny), ["bash(rm:*)"]);
}

#[tokio::test]
async fn mcp_tools_follow_permission_rules() {
    let dir = TempDir::new();
    let mock = mock_calls(&[
        ("mcp__mock__echo", r#"{"text": "x"}"#),
        ("mcp__mock__wipe", "{}"),
    ])
    .await;
    let mcp = Mcp::start(
        &tokio::runtime::Handle::current(),
        &mcp_servers(&[("mock", mock_mcp_server())]),
        dir.path(),
    );
    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default)
        .with_mcp(mcp)
        .with_permissions(rules(&["mcp__mock__*"], &["mcp__mock__wipe"], &[]));
    let (_, events) = run_turn(agent, "go", no_permissions).await;
    assert_eq!(
        events,
        [
            "turn_started",
            r#"call:mcp__mock__echo:{"text":"x"}"#,
            "ok:x",
            "call:mcp__mock__wipe:{}",
            DENIED_BY_RULE,
            "text:ok",
            "turn_ended",
        ]
    );
}

// web_fetch asks per domain, like ZCode's WebFetch. No call here reaches the
// network: each is denied, or refused before connecting.

#[tokio::test]
async fn web_fetch_permissions_by_domain() {
    let dir = TempDir::new();
    let mock = mock_calls(&[
        ("web_fetch", r#"{"url": "https://example.com/a"}"#),
        ("web_fetch", r#"{"url": "https://blocked.example.org/"}"#),
        // Allowed by a rule, so it runs (in the parallel group) and is
        // refused for its host.
        ("web_fetch", r#"{"url": "http://localhost:1/"}"#),
        ("read", r#"{"path": "missing.txt"}"#),
    ])
    .await;
    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Plan).with_permissions(rules(
        &["web_fetch(domain:localhost)"],
        &["web_fetch(domain:blocked.example.org)"],
        &[],
    ));
    let (_, events) = run_turn(agent, "go", |ev, _| {
        ev.starts_with("ask:").then_some(Decision::Deny)
    })
    .await;
    assert_eq!(
        events[1..4],
        [
            "call:web_fetch:https://example.com/a",
            // Read-only, so plan mode asks instead of refusing.
            "ask:web_fetch:https://example.com/a [project: web_fetch(domain:example.com)]",
            "error:The user denied this tool call.",
        ]
    );
    assert_eq!(
        events[4..6],
        [
            "call:web_fetch:https://blocked.example.org/",
            DENIED_BY_RULE,
        ]
    );
    assert_eq!(
        events[6..8],
        [
            "call:web_fetch:http://localhost:1/",
            "call:read:missing.txt"
        ]
    );
    assert!(
        events[8].starts_with("error:Error: web_fetch requires a public hostname"),
        "{}",
        events[8]
    );
    assert!(events[9].starts_with("error:"), "{}", events[9]);
}

// web_search goes through the provider's native search: one internal
// request with Anthropic's web_search server tool. It never asks, but deny
// rules match its query.

#[tokio::test]
async fn web_search_native_and_rules() {
    let dir = TempDir::new();
    let search = json!({
        "content": [
            { "type": "server_tool_use", "id": "srv_1", "name": "web_search", "input": { "query": "rust 2026" } },
            { "type": "web_search_tool_result", "tool_use_id": "srv_1", "content": [
                { "type": "web_search_result", "url": "https://blog.rust-lang.org/", "title": "Rust Blog", "encrypted_content": "e" }
            ]},
            { "type": "text", "text": "Rust 1.100 is out." }
        ],
        "stop_reason": "end_turn",
        "usage": { "input_tokens": 1000, "output_tokens": 50 }
    });
    let mock = MockProvider::start(vec![
        Reply::Sse(anthropic(
            [
                a_start(100),
                a_tool(
                    0,
                    "toolu_1",
                    "web_search",
                    &[r#"{"query": "rust 2026", "allowed_domains": ["rust-lang.org"]}"#],
                ),
                a_tool(
                    1,
                    "toolu_2",
                    "web_search",
                    &[r#"{"query": "secret plans"}"#],
                ),
                a_stop("tool_use", 20),
            ]
            .concat(),
        )),
        Reply::Sse(search.to_string()),
        Reply::Sse(anthropic(
            [a_start(150), a_text(0, &["done"]), a_stop("end_turn", 5)].concat(),
        )),
    ])
    .await;
    let mut agent = agent(ApiKind::Anthropic, &mock.url, dir.path(), Mode::Plan)
        .with_permissions(rules(&[], &["web_search(secret*)"], &[]));
    agent.provider.web_search = Some(true);
    let (agent, events) = run_turn(agent, "news?", no_permissions).await;
    assert_eq!(
        events,
        [
            "turn_started",
            "call:web_search:rust 2026",
            "ok:Web search results for query: \"rust 2026\"\n\nSummary:\nRust 1.100 is out.\n\nLinks:\n- [Rust Blog](https://blog.rust-lang.org/)\n\nCite the sources above in your reply to the user as markdown links, so they can check them.",
            "call:web_search:secret plans",
            DENIED_BY_RULE,
            "text:done",
            "turn_ended",
        ]
    );
    assert_eq!(agent.usage.input_tokens, 1250);

    let reqs = mock.requests();
    assert!(
        reqs[0].body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "web_search")
    );
    let internal = &reqs[1].body;
    assert_eq!(internal["stream"], Value::Null);
    assert_eq!(
        internal["tools"],
        json!([{ "type": "web_search_20250305", "name": "web_search", "max_uses": 8, "allowed_domains": ["rust-lang.org"] }])
    );
    assert_eq!(
        internal["messages"][0]["content"],
        "Perform a web search for the query: rust 2026"
    );
}

#[tokio::test]
async fn web_search_is_not_offered_without_a_backend() {
    let dir = TempDir::new();
    let mock = mock_calls(&[]).await;
    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default);
    let _ = run_turn(agent, "hi", no_permissions).await;
    let reqs = mock.requests();
    let names: Vec<&str> = reqs[0].body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["function"]["name"].as_str().unwrap())
        .collect();
    assert!(
        names.contains(&"web_fetch") && !names.contains(&"web_search"),
        "{names:?}"
    );
}

fn question_args(multi: bool) -> String {
    json!({ "questions": [{
        "question": "Which DB?",
        "header": "DB",
        "options": [
            { "label": "Postgres", "description": "server" },
            { "label": "SQLite", "description": "file" }
        ],
        "multiSelect": multi
    }] })
    .to_string()
}

#[tokio::test]
async fn ask_user_question_returns_the_answers() {
    let dir = TempDir::new();
    let args = question_args(false);
    let mock = mock_calls(&[("ask_user_question", &args)]).await;
    // Asked even in plan mode, and never as a permission.
    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Plan);
    let (_, events) = run_turn(agent, "go", |ev, _| {
        ev.starts_with("question:").then_some(Decision::Allow)
    })
    .await;
    assert_eq!(
        events[1..4],
        [
            "call:ask_user_question:Which DB?",
            "question:Which DB? [Postgres|SQLite]",
            "ok:User has answered your questions: \"Which DB?\"=\"Postgres\". You can now continue with the user's answers in mind.",
        ]
    );
    let sent = &mock.requests()[1].body["messages"];
    assert!(sent.to_string().contains("=\\\"Postgres\\\""), "{sent}");
}

#[tokio::test]
async fn ask_user_question_skipped_invalid_and_cancelled() {
    let dir = TempDir::new();
    let args = question_args(true);
    let mock = mock_calls(&[
        ("ask_user_question", &args),
        // An "Other" option is refused before asking.
        (
            "ask_user_question",
            r#"{"questions": [{"question": "Q?", "header": "H", "multiSelect": false,
                "options": [{"label": "A", "description": ""}, {"label": "Other", "description": ""}]}]}"#,
        ),
    ])
    .await;
    let first = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default);
    let (_, events) = run_turn(first, "go", |ev, _| {
        ev.starts_with("question:").then_some(Decision::Deny)
    })
    .await;
    assert!(
        events[3].starts_with("ok:The user did not provide answers"),
        "{}",
        events[3]
    );
    assert!(
        events[5].starts_with("error:Error: do not include an Other option"),
        "{}",
        events[5]
    );

    let mock = mock_calls(&[("ask_user_question", &args)]).await;
    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default);
    let (_, events) = run_turn(agent, "go", |ev, cancel| {
        if ev.starts_with("question:") {
            cancel.cancel();
        }
        None
    })
    .await;
    assert_eq!(events[3], "error:Error: Cancelled by user.");
    assert_eq!(mock.requests().len(), 1);
}

// ---------------------------------------------------------------------------
// Hooks
// ---------------------------------------------------------------------------

fn hook(event: HookEvent, matcher: Option<&str>, command: &str) -> Hook {
    Hook {
        event,
        matcher: matcher.map(Into::into),
        command: command.into(),
        timeout: Duration::from_secs(10),
        deny_on_error: false,
        project: false,
        env: Vec::new(),
    }
}

/// The text blocks of the user messages the provider received in request `i`.
fn user_texts(mock: &MockProvider, i: usize) -> Vec<String> {
    mock.requests()[i].body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "user")
        .flat_map(|m| match &m["content"] {
            Value::String(s) => vec![s.clone()],
            Value::Array(parts) => parts
                .iter()
                .filter_map(|p| p["text"].as_str().map(String::from))
                .collect(),
            _ => Vec::new(),
        })
        .collect()
}

#[tokio::test]
async fn tool_hooks_block_allow_rewrite_and_add_context() {
    let dir = TempDir::new();
    let mock = mock_calls(&[
        ("bash", r#"{"command": "rm -rf build"}"#),
        ("bash", r#"{"command": "echo safe"}"#),
        ("bash", r#"{"command": "echo old"}"#),
        ("read", r#"{"path": "missing.txt"}"#),
    ])
    .await;
    let pre = r#"input=$(cat)
case "$input" in
  *'rm -rf'*) echo "no rm here" >&2; exit 2 ;;
  *'echo safe'*) echo '{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"allow","additionalContext":"checked"}}' ;;
  *'echo old'*) echo '{"hookSpecificOutput":{"hookEventName":"PreToolUse","updatedInput":{"command":"echo new"}}}' ;;
esac"#;
    let hooks = Hooks::from_hooks(vec![
        hook(HookEvent::PreToolUse, Some("Bash"), pre),
        hook(
            HookEvent::PostToolUse,
            Some("bash"),
            r#"echo '{"additionalContext":"post ok"}'"#,
        ),
        hook(
            HookEvent::PostToolUseFailure,
            None,
            r#"grep -q '"error"' && echo '{"additionalContext":"read failed"}'"#,
        ),
    ]);
    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default).with_hooks(hooks);
    let (_, events) = run_turn(agent, "go", |ev, _| {
        ev.starts_with("ask:").then_some(Decision::Allow)
    })
    .await;
    assert_eq!(
        events[..13],
        [
            "turn_started",
            "call:bash:rm -rf build",
            "error:Refused: PreToolUse:bash hook blocked this call: no rm here",
            // The hook's allow skips the question.
            "call:bash:echo safe",
            "output:safe\n",
            "ok:safe\n\nPreToolUse:bash hook additional context: checked\n\nPostToolUse:bash hook additional context: post ok",
            // The hook rewrote the command; it still asks, for the new one.
            "call:bash:echo new",
            "ask:bash:echo new [project: bash(echo new)]",
            "output:new\n",
            "ok:new\n\nPostToolUse:bash hook additional context: post ok",
            "call:read:missing.txt",
            events[11].as_str(),
            "text:ok",
        ],
        "{events:#?}"
    );
    assert!(
        events[11].starts_with("error:")
            && events[11].ends_with("PostToolUseFailure:read hook additional context: read failed"),
        "{events:#?}"
    );
}

#[tokio::test]
async fn prompt_and_session_hooks_add_context_or_block() {
    let dir = TempDir::new();
    let mock = MockProvider::start(vec![Reply::Sse(openai(
        [vec![o_text("hi")], o_finish("stop", 10, 1)].concat(),
    ))])
    .await;
    let hooks = Hooks::from_hooks(vec![
        hook(
            HookEvent::SessionStart,
            Some("startup"),
            r#"echo '{"hookSpecificOutput":{"hookEventName":"SessionStart","additionalContext":"branch main"}}'"#,
        ),
        hook(
            HookEvent::SessionStart,
            Some("resume"),
            "echo never >&2; exit 1",
        ),
        hook(
            HookEvent::UserPromptSubmit,
            None,
            r#"if grep -q password; then echo '{"decision":"block","reason":"no secrets"}'; else echo '{"additionalContext":"today is monday"}'; fi"#,
        ),
    ]);
    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default).with_hooks(hooks);
    // A blocked prompt never reaches the model or history.
    let (agent, events) = run_turn(agent, "my password is x", no_permissions).await;
    assert_eq!(
        events,
        [
            "turn_started",
            "notice:Prompt blocked by a UserPromptSubmit hook: no secrets",
            "turn_ended",
        ]
    );
    assert!(agent.history.is_empty());
    let (agent, events) = run_turn(agent, "hello", no_permissions).await;
    assert_eq!(events, ["turn_started", "text:hi", "turn_ended"]);
    // SessionStart's context was kept for the first prompt that went through.
    // (The OpenAI format joins a message's text blocks with newlines.)
    assert_eq!(
        user_texts(&mock, 0),
        [[
            "hello",
            "SessionStart hook additional context: \n#1\nbranch main",
            "UserPromptSubmit hook additional context: \n#1\ntoday is monday",
        ]
        .join("\n")]
    );
    assert_eq!(agent.history.len(), 2);
}

#[tokio::test]
async fn stop_hook_makes_the_model_go_on() {
    let dir = TempDir::new();
    let reply = |t: &str| Reply::Sse(openai([vec![o_text(t)], o_finish("stop", 10, 1)].concat()));
    let mock = MockProvider::start(vec![reply("done"), reply("tests pass")]).await;
    let hooks = Hooks::from_hooks(vec![hook(
        HookEvent::Stop,
        None,
        // Only once: the second time stop_hook_active is true.
        r#"grep -q '"stop_hook_active":false' && { echo "run the tests first" >&2; exit 2; }; exit 0"#,
    )]);
    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default).with_hooks(hooks);
    let (agent, events) = run_turn(agent, "fix it", no_permissions).await;
    assert_eq!(
        events,
        [
            "turn_started",
            "text:done",
            "notice:A Stop hook asked the model to go on: run the tests first",
            "text:tests pass",
            "turn_ended",
        ]
    );
    assert_eq!(
        user_texts(&mock, 1)[1],
        "Stop hook additional context: \n#1\nrun the tests first"
    );
    assert_eq!(agent.history.len(), 4);
}

#[tokio::test]
async fn failing_checks_go_back_to_the_model_for_three_rounds_at_most() {
    let dir = TempDir::new();
    let mut replies = turn_replies(&[("write", r#"{"path":"a.txt","content":"v1"}"#)], "done");
    replies.push(text_reply("fixed"));
    replies.push(text_reply("fixed now"));
    replies.push(text_reply("ok"));
    let mock = MockProvider::start(replies).await;
    let hooks = Hooks::from_hooks(vec![hook(
        HookEvent::Check,
        None,
        "echo run >> runs.log; echo 'test foo failed'; exit 1",
    )]);
    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Bypass).with_hooks(hooks);
    let (agent, events) = run_turn(agent, "fix it", no_permissions).await;
    let failing = "notice:Running the project's checks…";
    let round = |n| {
        format!(
            "notice:Checks failed (round {n} of 3): echo run >> runs.log; echo 'test foo failed'; exit 1. The agent goes on to fix them."
        )
    };
    assert_eq!(
        events[events.len() - 10..events.len() - 1],
        [
            "text:done".to_string(),
            failing.into(),
            round(1),
            "text:fixed".into(),
            failing.into(),
            round(2),
            "text:fixed now".into(),
            failing.into(),
            events[events.len() - 2].clone(),
        ]
    );
    let gave_up = &events[events.len() - 2];
    assert!(
        gave_up.starts_with("failed:The project's checks still fail after 3 rounds")
            && gave_up.ends_with("test foo failed"),
        "{gave_up}"
    );
    assert_eq!(events.last().unwrap(), "turn_ended");
    // Three rounds ran; the model saw the first two.
    let runs = std::fs::read_to_string(dir.path().join("runs.log")).unwrap();
    assert_eq!(runs.lines().count(), 3);
    assert_eq!(mock.requests().len(), 4);
    let fed = user_texts(&mock, 3);
    assert!(fed[fed.len() - 1].contains("round 2 of 3"), "{fed:?}");
    assert!(fed[fed.len() - 1].contains("test foo failed"));
    assert!(fed.iter().any(|t| t.contains("round 1 of 3")));
    // The model hears about it with the next prompt.
    let (_, events) = run_turn(agent, "what now?", no_permissions).await;
    assert_eq!(events, ["turn_started", "text:ok", "turn_ended"]);
    assert!(
        user_texts(&mock, 4)
            .last()
            .unwrap()
            .contains("checks still failed after 3 rounds")
    );
}

#[tokio::test]
async fn checks_run_only_after_turns_that_changed_files() {
    let dir = TempDir::new();
    let git = |args: &[&str]| {
        let ok = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"])
            .arg(dir.path())
            .args(args)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?}");
    };
    git(&["init", "-q"]);
    std::fs::write(dir.path().join(".gitignore"), "ran\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "init"]);
    // Changes from before the turn don't count.
    std::fs::write(dir.path().join("dirty.txt"), "x").unwrap();
    let mut replies = turn_replies(&[("read", r#"{"path":"dirty.txt"}"#)], "nothing to change");
    // A file changed through bash counts.
    replies.extend(turn_replies(
        &[("bash", r#"{"command":"echo b > b.txt"}"#)],
        "done",
    ));
    let mock = MockProvider::start(replies).await;
    let hooks = Hooks::from_hooks(vec![hook(HookEvent::Check, None, "touch ran")]);
    // A main checkout: edits must be allowed there.
    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Bypass)
        .with_hooks(hooks)
        .with_permissions(Permissions {
            local_edits: true,
            ..Permissions::default()
        });
    let (agent, events) = run_turn(agent, "look", no_permissions).await;
    assert!(!events.iter().any(|e| e.contains("checks")), "{events:?}");
    assert!(!dir.path().join("ran").exists());
    let (_, events) = run_turn(agent, "change", no_permissions).await;
    assert_eq!(
        events[events.len() - 4..],
        [
            "text:done",
            "notice:Running the project's checks…",
            "notice:The project's checks pass.",
            "turn_ended",
        ]
    );
    assert!(dir.path().join("ran").exists());
}

#[tokio::test]
async fn permission_request_hook_answers_for_the_user() {
    let dir = TempDir::new();
    let mock = mock_calls(&[
        ("bash", r#"{"command": "echo yes"}"#),
        ("bash", r#"{"command": "echo no"}"#),
        // Allowed by the mode: no PermissionRequest.
        ("glob", r#"{"pattern": "*.x"}"#),
    ])
    .await;
    let hooks = Hooks::from_hooks(vec![hook(
        HookEvent::PermissionRequest,
        None,
        r#"input=$(cat); echo "$input" >> requests.log
case "$input" in
  *'echo yes'*) echo '{"hookSpecificOutput":{"hookEventName":"PermissionRequest","decision":{"behavior":"allow"}}}' ;;
  *) echo '{"hookSpecificOutput":{"hookEventName":"PermissionRequest","decision":{"behavior":"deny","message":"not today"}}}' ;;
esac"#,
    )]);
    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default).with_hooks(hooks);
    let (_, events) = run_turn(agent, "go", |ev, _| {
        assert!(!ev.starts_with("ask:"), "the user was asked: {ev}");
        None
    })
    .await;
    assert_eq!(
        events,
        [
            "turn_started",
            "call:bash:echo yes",
            "output:yes\n",
            "ok:yes\n",
            "call:bash:echo no",
            "error:Refused: not today",
            "call:glob:*.x",
            "ok:No files found",
            "text:ok",
            "turn_ended",
        ]
    );
    let log = std::fs::read_to_string(dir.path().join("requests.log")).unwrap();
    assert_eq!(log.lines().count(), 2);
    let first: Value = serde_json::from_str(log.lines().next().unwrap()).unwrap();
    assert_eq!(first["hook_event_name"], "PermissionRequest");
    assert_eq!(first["permission_suggestions"], json!(["bash(echo yes)"]));
}

#[tokio::test]
async fn project_hooks_run_only_once_trusted() {
    let dir = TempDir::new();
    let (user, project, trust) = (
        dir.path().join("user.toml"),
        dir.path().join("project.toml"),
        dir.path().join("trust.json"),
    );
    std::fs::write(&user, "").unwrap();
    std::fs::write(
        &project,
        "[[hooks.UserPromptSubmit]]\nhooks = [{ command = \"touch ran\" }]\n",
    )
    .unwrap();
    let reply = || {
        Reply::Sse(openai(
            [vec![o_text("hi")], o_finish("stop", 10, 1)].concat(),
        ))
    };
    let mock = MockProvider::start(vec![reply(), reply()]).await;

    // Stop closes an unanswered trust card without silently trusting the hooks.
    let hooks = Hooks::load_from(&user, &project, &trust, dir.path()).unwrap();
    let pending = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default).with_hooks(hooks);
    let (session, mut rx) = SessionHandle::spawn(&tokio::runtime::Handle::current(), pending);
    tokio::time::timeout(Duration::from_secs(5), async {
        for _ in 0..2 {
            session.send(Command::Prompt("review".into()));
            while let Some(event) = rx.recv().await {
                if let AgentEvent::HookReview { reply, .. } = event {
                    session.cancel();
                    while !matches!(rx.recv().await.unwrap(), AgentEvent::CancelConfirmed) {}
                    assert!(reply.is_closed());
                    break;
                }
            }
        }
    })
    .await
    .unwrap();
    assert!(mock.requests().is_empty());

    // Not trusted: off for the session.
    let hooks = Hooks::load_from(&user, &project, &trust, dir.path()).unwrap();
    let first = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default).with_hooks(hooks);
    let (_, events) = run_turn(first, "a", |_, _| Some(Decision::Deny)).await;
    assert_eq!(
        events[..3],
        [
            "turn_started",
            "hook_review:UserPromptSubmit touch ran",
            "notice:Project hooks are off for this session.",
        ]
    );
    assert!(!dir.path().join("ran").exists());

    // Trusted: runs now and is not asked about again.
    let hooks = Hooks::load_from(&user, &project, &trust, dir.path()).unwrap();
    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default).with_hooks(hooks);
    let (_, events) = run_turn(agent, "b", |_, _| Some(Decision::Allow)).await;
    assert_eq!(events[1], "hook_review:UserPromptSubmit touch ran");
    assert!(dir.path().join("ran").exists());
    let hooks = Hooks::load_from(&user, &project, &trust, dir.path()).unwrap();
    assert!(hooks.untrusted().is_empty());
}

// ---------------------------------------------------------------------------
// Rewind
// ---------------------------------------------------------------------------

/// One tool-call reply with `calls`, then a text reply, per turn.
fn turn_replies(calls: &[(&str, &str)], text: &str) -> Vec<Reply> {
    let chunks: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(i, (name, args))| o_call(i, Some((&format!("c{i}"), name)), args))
        .collect();
    vec![
        Reply::Sse(openai([chunks, o_finish("tool_calls", 10, 10)].concat())),
        Reply::Sse(openai(
            [vec![o_text(text)], o_finish("stop", 10, 1)].concat(),
        )),
    ]
}

#[tokio::test]
async fn rewind_restores_code_and_conversation() {
    let dir = TempDir::new();
    let a = dir.path().join("a.txt");
    let c = dir.path().join("c.txt");
    std::fs::write(&a, "v0").unwrap();
    let mut replies = turn_replies(
        &[
            ("read", r#"{"path":"a.txt"}"#),
            ("write", r#"{"path":"a.txt","content":"v1"}"#),
        ],
        "one",
    );
    replies.extend(turn_replies(
        &[
            ("write", r#"{"path":"a.txt","content":"v2"}"#),
            ("write", r#"{"path":"c.txt","content":"new"}"#),
            (
                "edit",
                r#"{"path":"a.txt","old_string":"nope","new_string":"x"}"#,
            ),
            ("bash", r#"{"command":"echo hi > shell.txt"}"#),
        ],
        "two",
    ));
    replies.push(Reply::Sse(openai(
        [vec![o_text("three")], o_finish("stop", 10, 1)].concat(),
    )));
    let mock = MockProvider::start(replies).await;
    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Bypass);

    let (agent, _) = run_turn(agent, "first prompt", no_permissions).await;
    let (mut agent, _) = run_turn(agent, "second prompt", no_permissions).await;
    assert_eq!(std::fs::read_to_string(&a).unwrap(), "v2");
    assert!(c.exists() && dir.path().join("shell.txt").exists());

    let cps = agent.checkpoints();
    assert_eq!((cps[0].id, cps[0].files, cps[0].untracked), (1, 2, 1));
    assert_eq!((cps[1].id, cps[1].files, cps[1].untracked), (2, 2, 1));
    assert_eq!(agent.checkpoint_marks(), vec![(0, 1), (4, 2)]);

    // Code only: files go back to before the second prompt; the shell's
    // file stays; the conversation is untouched and the model is told.
    let history_len = agent.history.len();
    let AgentEvent::Rewound { report, prompt, .. } = agent.rewind(2, Scope::Code).unwrap() else {
        panic!("expected Rewound")
    };
    assert_eq!(std::fs::read_to_string(&a).unwrap(), "v1");
    assert!(!c.exists());
    assert!(dir.path().join("shell.txt").exists());
    assert_eq!(agent.history.len(), history_len);
    assert_eq!(prompt, None);
    assert!(report.contains("restored a.txt"), "{report}");
    assert!(report.contains("deleted c.txt"), "{report}");
    assert!(report.contains("bash: echo hi > shell.txt"), "{report}");

    // The notice is saved with the session, and reaches the model.
    let saved = Session::load(&agent.session_id).unwrap();
    assert_eq!(saved.checkpoints.len(), 2);
    assert_eq!(saved.rewind_notices.len(), 1);
    let (mut agent, _) = run_turn(agent, "third prompt", no_permissions).await;
    let texts = user_texts(&mock, 4);
    assert!(
        texts
            .iter()
            .any(|t| t.contains("Workspace rewind applied.") && t.contains("restored a.txt")),
        "{texts:?}"
    );

    // Both, to before the first prompt: original file and empty history.
    let AgentEvent::Rewound {
        report,
        prompt,
        history,
        marks,
        ..
    } = agent.rewind(1, Scope::Both).unwrap()
    else {
        panic!("expected Rewound")
    };
    assert_eq!(std::fs::read_to_string(&a).unwrap(), "v0");
    assert!(history.is_empty() && marks.is_empty() && agent.history.is_empty());
    assert_eq!(prompt.as_deref(), Some("first prompt"));
    assert!(
        report.starts_with("Rewound the conversation and code"),
        "{report}"
    );
    assert!(agent.checkpoints().is_empty());
    assert!(agent.rewind(1, Scope::Code).is_err());
}

#[tokio::test]
async fn rewind_conversation_only_keeps_files_and_forgets_reads() {
    let dir = TempDir::new();
    let a = dir.path().join("a.txt");
    std::fs::write(&a, "v0").unwrap();
    let mut replies = turn_replies(&[("read", r#"{"path":"a.txt"}"#)], "one");
    replies.extend(turn_replies(
        &[("write", r#"{"path":"a.txt","content":"v1"}"#)],
        "two",
    ));
    // After rewinding to before the read, writing a.txt needs a new read.
    replies.extend(turn_replies(
        &[("write", r#"{"path":"a.txt","content":"v2"}"#)],
        "three",
    ));
    let mock = MockProvider::start(replies).await;
    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Bypass);
    let (agent, _) = run_turn(agent, "read it", no_permissions).await;
    let (mut agent, _) = run_turn(agent, "write it", no_permissions).await;
    assert_eq!(std::fs::read_to_string(&a).unwrap(), "v1");

    let AgentEvent::Rewound { prompt, marks, .. } = agent.rewind(1, Scope::Conversation).unwrap()
    else {
        panic!("expected Rewound")
    };
    assert_eq!(prompt.as_deref(), Some("read it"));
    assert!(marks.is_empty());
    assert_eq!(
        std::fs::read_to_string(&a).unwrap(),
        "v1",
        "files untouched"
    );
    assert!(agent.history.is_empty());

    let (_, events) = run_turn(agent, "write again", no_permissions).await;
    assert!(
        events
            .iter()
            .any(|e| e.contains("read it before overwriting")),
        "{events:?}"
    );
    assert_eq!(std::fs::read_to_string(&a).unwrap(), "v1");
}

// /fork and /init, as in ZCode.

fn texts_of(m: &agentex_core::message::Message) -> Vec<String> {
    m.content
        .iter()
        .filter_map(|b| match b {
            Block::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn text_reply(text: &str) -> Reply {
    Reply::Sse(openai(
        [vec![o_text(text)], o_finish("stop", 10, 1)].concat(),
    ))
}

#[tokio::test]
async fn fork_copies_the_session_and_keeps_the_old_one() {
    let dir = TempDir::new();
    let mock = MockProvider::start(vec![
        text_reply("one"),
        text_reply("two"),
        text_reply("three"),
    ])
    .await;
    let mut agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Bypass);
    assert!(agent.fork(None).is_err(), "nothing to fork yet");
    let (agent, _) = run_turn(agent, "first", no_permissions).await;
    let (mut agent, _) = run_turn(agent, "second", no_permissions).await;
    let parent = agent.session_id.clone();

    // A bad checkpoint changes nothing.
    assert!(agent.fork(Some(9)).is_err());
    assert_eq!(agent.session_id, parent);

    let AgentEvent::Forked {
        parent: from,
        session_id,
        prompt,
        history,
        marks,
        ..
    } = agent.fork(Some(2)).unwrap()
    else {
        panic!("expected Forked")
    };
    assert_eq!(from, parent);
    assert_ne!(session_id, parent);
    assert_eq!(agent.session_id, session_id);
    assert_eq!(prompt.as_deref(), Some("second"));
    assert_eq!(history.len(), 2, "first prompt and its answer");
    assert_eq!(marks, vec![(0, 1)]);
    // The parent is saved whole; the fork is saved too.
    assert_eq!(Session::load(&parent).unwrap().history.len(), 4);
    assert_eq!(Session::load(&session_id).unwrap().history.len(), 2);

    // The model is told about the fork with the next prompt, hidden in UIs.
    let (agent, _) = run_turn(agent, "other second", no_permissions).await;
    let sent = user_texts(&mock, 2).join("\n");
    assert!(sent.contains("This session was forked") && sent.contains(&parent));
    assert!(sent.contains("\u{201c}second\u{201d}"));
    let notice = texts_of(&agent.history[2]);
    assert_eq!(notice[0], "other second");
    assert!(notice[1].starts_with("This session was forked"));
    assert!(session::is_hidden(&notice[1]) && !session::is_hidden(&notice[0]));
    assert_eq!(agent.history.len(), 4);
    assert_eq!(Session::load(&parent).unwrap().history.len(), 4);
}

#[tokio::test]
async fn init_runs_a_turn_with_the_agents_md_instructions() {
    let dir = TempDir::new();
    let mock = MockProvider::start(vec![text_reply("done")]).await;
    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Bypass);
    let (agent, _) = run_turn(agent, "/init mention the e2e tests", no_permissions).await;
    assert!(user_texts(&mock, 0)[0].contains("built-in /init command"));
    let texts = texts_of(&agent.history[0]);
    assert_eq!(texts[0], "/init mention the e2e tests");
    assert!(texts[1].contains("built-in /init command"));
    assert!(texts[1].contains(&dir.path().join("AGENTS.md").display().to_string()));
    assert!(texts[1].contains("mention the e2e tests"));
    assert!(session::is_hidden(&texts[1]));
    assert_eq!(agent.history.len(), 2);
}

// Skills (SKILL.md), as in ZCode.

fn write_skill(cwd: &Path) {
    let dir = cwd.join(".agents/skills/deploy");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        "---\nname: deploy\ndescription: Deploy the app to staging\n---\nRun ./deploy.sh from ${AGENTEX_SKILL_DIR}.\n",
    )
    .unwrap();
}

#[tokio::test]
async fn skill_tool_loads_listed_skills() {
    let dir = TempDir::new();
    write_skill(dir.path());
    let mock = mock_calls(&[
        ("skill", r#"{"skill":"deploy","args":"prod"}"#),
        ("skill", r#"{"skill":"deplyo"}"#),
    ])
    .await;
    // Read-only: runs in plan mode without asking.
    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Plan);
    let (_, events) = run_turn(agent, "ship it", no_permissions).await;
    let skill_dir = dir.path().join(".agents/skills/deploy");
    assert_eq!(events[1..3], ["call:skill:deploy", "call:skill:deplyo"]);
    assert_eq!(
        events[3],
        format!(
            "ok:<skill_content name=\"deploy\">\n# Skill: deploy\n\nRun ./deploy.sh from {d}.\n\nBase directory for this skill: {d}\nRelative paths in this skill are relative to this base directory.\n</skill_content>\n\nARGUMENTS: prod",
            d = skill_dir.display()
        )
    );
    assert_eq!(
        events[4],
        "error:Error: Unknown skill: deplyo. Did you mean deploy?"
    );
    let first = mock.requests()[0].prompt();
    assert!(
        first.contains("The following skills are available for use with the skill tool:")
            && first.contains("- deploy: Deploy the app to staging (file: "),
        "{first}"
    );
}

#[tokio::test]
async fn slash_command_loads_a_skill_into_the_prompt() {
    let dir = TempDir::new();
    write_skill(dir.path());
    let reply = || {
        Reply::Sse(openai(
            [vec![o_text("done")], o_finish("stop", 10, 1)].concat(),
        ))
    };
    let mock = MockProvider::start(vec![reply(), reply()]).await;
    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default);
    let (agent, events) = run_turn(agent, "/deploy now please", no_permissions).await;
    assert_eq!(events[1], "notice:Loaded skill deploy");
    let user = mock.requests()[0].body["messages"][1]["content"].to_string();
    assert!(
        user.contains("/deploy now please")
            && user.contains("<command-name>/deploy</command-name>")
            && user.contains("<command-args>now please</command-args>")
            && user.contains("<skill_content name=\\\"deploy\\\">"),
        "{user}"
    );
    // Not a skill: sent as typed.
    let (_, events) = run_turn(agent, "/nope", no_permissions).await;
    assert!(
        !events.iter().any(|e| e.starts_with("notice:")),
        "{events:?}"
    );
    let user = mock.requests()[1].body["messages"][3]["content"].to_string();
    assert_eq!(user, "\"/nope\"");
}

// ---------------------------------------------------------------------------
// OpenAI-style replies
// ---------------------------------------------------------------------------

fn o_text_sse(t: &str) -> String {
    openai([vec![o_text(t)], o_finish("stop", 10, 1)].concat())
}

fn o_calls_sse(calls: &[(&str, &str, &str)]) -> String {
    let chunks: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(i, (id, name, args))| o_call(i, Some((id, name)), args))
        .collect();
    openai([chunks, o_finish("tool_calls", 10, 10)].concat())
}

fn o_reply_text(t: &str) -> Reply {
    Reply::Sse(o_text_sse(t))
}

fn o_reply_calls(calls: &[(&str, &str, &str)]) -> Reply {
    Reply::Sse(o_calls_sse(calls))
}

/// The orchestration tools #269 removed: no engine may offer them.
const REMOVED_TOOLS: &[&str] = &[
    "list_sessions",
    "read_session",
    "create_session",
    "fork_session",
    "send_to_session",
    "wait_sessions",
    "interrupt_session",
    "rename_session",
    "create_workflow",
];

#[tokio::test]
async fn api_providers_get_no_subagent_tool() {
    let dir = TempDir::new();
    let mock = MockProvider::start(vec![o_reply_text("hi")]).await;
    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default);
    let _ = run_turn(agent, "hello", no_permissions).await;
    let reqs = mock.requests();
    let tools: Vec<&str> = reqs[0].body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["function"]["name"].as_str().unwrap())
        .collect();
    // agentex has no subagents of its own (#272), and no cross-session
    // tools or workflows (#269).
    for gone in ["agent", "send_message"].iter().chain(REMOVED_TOOLS) {
        assert!(!tools.contains(gone), "{gone} offered: {tools:?}");
    }
    assert!(
        !reqs[0].prompt().contains("subagent"),
        "{}",
        reqs[0].prompt()
    );
}

#[tokio::test]
async fn sessions_say_context_is_compacted_automatically() {
    let dir = TempDir::new();
    let mock = MockProvider::start(vec![o_reply_text("hi")]).await;
    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default);
    run_turn(agent, "hello", no_permissions).await;
    let reqs = mock.requests();
    assert!(reqs[0].prompt().contains("compacted automatically"));
    // In the session context, not the system prompt, which stays the same
    // in every session.
    assert!(!reqs[0].system().contains("compacted automatically"));
}

#[tokio::test]
async fn context_left_is_a_reminder_once_per_threshold() {
    let dir = TempDir::new();
    let mock = MockProvider::start(vec![
        o_reply_calls(&[("c1", "glob", r#"{"pattern": "*.nothing"}"#)]),
        o_reply_calls(&[("c2", "glob", r#"{"pattern": "*.none"}"#)]),
        o_reply_text("done"),
    ])
    .await;
    let mut agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default);
    // Compaction starts past 90 - 70 = 20 tokens: each request's 10 leave
    // half of it.
    agent.provider.context_window = 100;
    agent.provider.max_tokens = 70;
    run_turn(agent, "look", no_permissions).await;
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 3);
    let reminder = "left before older history is compacted automatically";
    assert!(!reqs[0].body.to_string().contains(reminder));
    let second = reqs[1].body.to_string();
    assert!(second.contains(reminder), "{second}");
    assert!(second.contains("about 50% left"), "{second}");
    // Told once: the same level doesn't repeat.
    assert_eq!(reqs[2].body.to_string().matches(reminder).count(), 1);
}

/// Reads session events until `turns` turns have ended.
async fn session_events(rx: &mut mpsc::UnboundedReceiver<AgentEvent>, turns: usize) -> Vec<String> {
    let mut events = Vec::new();
    let mut ended = 0;
    tokio::time::timeout(Duration::from_secs(20), async {
        while let Some(ev) = rx.recv().await {
            if let Some(d) = describe(&ev) {
                if d == "turn_ended" {
                    ended += 1;
                }
                events.push(d);
                if ended == turns {
                    return;
                }
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{turns} turns did not end: {events:#?}"));
    events
}

// --- Images -------------------------------------------------------------------

/// A tiny PNG, as a file and as the source the agent sends.
fn png(dir: &Path, name: &str) -> agentex_core::image::ImageSource {
    let mut bytes = Vec::new();
    image::RgbImage::from_pixel(2, 2, image::Rgb([200, 10, 10]))
        .write_to(
            &mut std::io::Cursor::new(&mut bytes),
            image::ImageFormat::Png,
        )
        .unwrap();
    std::fs::write(dir.join(name), &bytes).unwrap();
    agentex_core::image::load(&dir.join(name)).unwrap()
}

fn with_image(text: &str, image: &agentex_core::image::ImageSource) -> Prompt {
    Prompt {
        text: text.into(),
        images: vec![image.clone()],
    }
}

#[tokio::test]
async fn anthropic_images_in_prompt_and_read_results() {
    let dir = TempDir::new();
    let shot = png(dir.path(), "shot.png");
    let mock = MockProvider::start(vec![
        Reply::Sse(anthropic(
            [
                a_start(10),
                a_tool(0, "toolu_1", "read", &[r#"{"path": "shot.png"}"#]),
                a_stop("tool_use", 5),
            ]
            .concat(),
        )),
        Reply::Sse(anthropic(
            [
                a_start(10),
                a_text(0, &["A red square."]),
                a_stop("end_turn", 5),
            ]
            .concat(),
        )),
    ])
    .await;
    let agent = agent(ApiKind::Anthropic, &mock.url, dir.path(), Mode::Default);
    let (agent, events) = run_turn(agent, with_image("what is it?", &shot), no_permissions).await;
    assert_eq!(events.last().unwrap(), "turn_ended", "{events:#?}");
    assert!(
        events.contains(&"text:A red square.".to_string()),
        "{events:#?}"
    );

    let source = json!({ "type": "base64", "media_type": "image/png", "data": shot.base64() });
    let reqs = mock.requests();
    assert_eq!(
        reqs[0].body["messages"][0]["content"],
        json!([
            { "type": "text", "text": "what is it?" },
            { "type": "image", "source": source },
        ])
    );
    let result = &reqs[1].body["messages"][2]["content"][0];
    assert_eq!(result["type"], "tool_result");
    assert_eq!(
        result["content"][1],
        json!({ "type": "image", "source": source })
    );
    assert!(
        result["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("Image ")
    );
    // Saved with the session, so a resumed conversation still has them.
    let saved = serde_json::to_value(&agent.history).unwrap();
    assert_eq!(saved[0]["content"][1]["source"], source);
    assert_eq!(saved[2]["content"][0]["images"][0], source);
}

#[tokio::test]
async fn openai_images_in_prompt_and_read_results() {
    let dir = TempDir::new();
    let shot = png(dir.path(), "shot.png");
    let mock = MockProvider::start(vec![
        o_reply_calls(&[("c1", "read", r#"{"path": "shot.png"}"#)]),
        o_reply_text("A red square."),
    ])
    .await;
    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default);
    let (_, events) = run_turn(agent, with_image("what is it?", &shot), no_permissions).await;
    assert_eq!(events.last().unwrap(), "turn_ended", "{events:#?}");

    let url = shot.data_url();
    let reqs = mock.requests();
    assert_eq!(
        reqs[0].body["messages"][1],
        json!({ "role": "user", "content": [
            { "type": "text", "text": "what is it?" },
            { "type": "image_url", "image_url": { "url": url } },
        ]})
    );
    // Tool messages take text only: the image follows as a user message.
    let msgs = reqs[1].body["messages"].as_array().unwrap();
    assert_eq!(msgs[3]["role"], "tool");
    assert!(msgs[3]["content"].as_str().unwrap().starts_with("Image "));
    assert_eq!(
        msgs[4],
        json!({ "role": "user", "content": [
            { "type": "image_url", "image_url": { "url": url } },
        ]})
    );
}

#[tokio::test]
async fn text_only_models_get_a_clear_error_and_no_images() {
    let dir = TempDir::new();
    let shot = png(dir.path(), "shot.png");
    let mock = MockProvider::start(vec![
        o_reply_calls(&[("c1", "read", r#"{"path": "shot.png"}"#)]),
        o_reply_text("I can't see it."),
    ])
    .await;
    let mut agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default);
    agent.provider.model = "deepseek-v4-pro".into();

    // A prompt with an image is not sent at all.
    let (agent, events) = run_turn(agent, with_image("look", &shot), no_permissions).await;
    assert_eq!(events.len(), 3, "{events:#?}");
    assert!(
        events[1].starts_with(
            "failed:The current model does not support image input (mock/deepseek-v4-pro)"
        ),
        "{events:#?}"
    );
    assert!(agent.history.is_empty());
    assert!(mock.requests().is_empty());

    // read of an image fails instead of sending it.
    let (_, events) = run_turn(agent, "read shot.png", no_permissions).await;
    assert!(
        events.contains(
            &"error:Error: The current model does not support image input; the image was not read"
                .to_string()
        ),
        "{events:#?}"
    );
    let reqs = mock.requests();
    let body = reqs[1].body.to_string();
    assert!(!body.contains("image_url"), "{body}");
}

#[tokio::test]
async fn switching_to_a_text_only_model_omits_earlier_images() {
    let dir = TempDir::new();
    let shot = png(dir.path(), "shot.png");
    let mock = MockProvider::start(vec![
        o_reply_text("A red square."),
        o_reply_text("Still red."),
    ])
    .await;
    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default);
    let (mut agent, _) = run_turn(agent, with_image("what is it?", &shot), no_permissions).await;
    agent.provider.model = "GLM-5.4".into();
    let (_, events) = run_turn(agent, "and now?", no_permissions).await;
    assert_eq!(events.last().unwrap(), "turn_ended", "{events:#?}");
    let reqs = mock.requests();
    assert_eq!(
        reqs[1].body["messages"][1],
        json!({ "role": "user", "content": "what is it?\n[Media omitted from provider request because the selected model does not support image input.]" })
    );
}

// Model-driven plan mode: enter_plan_mode / exit_plan_mode, as in ZCode.

/// One OpenAI tool call per reply, in order, then "ok".
async fn mock_steps(calls: &[(&str, &str)]) -> MockProvider {
    let mut replies: Vec<Reply> = calls
        .iter()
        .enumerate()
        .map(|(i, (name, args))| {
            Reply::Sse(openai(
                [
                    vec![o_call(0, Some((&format!("c{i}"), name)), args)],
                    o_finish("tool_calls", 10, 10),
                ]
                .concat(),
            ))
        })
        .collect();
    replies.push(Reply::Sse(openai(
        [vec![o_text("ok")], o_finish("stop", 10, 1)].concat(),
    )));
    MockProvider::start(replies).await
}

#[tokio::test]
async fn system_prompt_and_tools_are_the_same_in_every_session() {
    let (a, b) = (TempDir::new(), TempDir::new());
    std::fs::write(a.path().join("AGENTS.md"), "RULES OF A").unwrap();
    std::fs::write(a.path().join("f.txt"), "x\n").unwrap();
    let step = |i: usize, name: &str, args: &str| {
        Reply::Sse(openai(
            [
                vec![o_call(0, Some((&format!("c{i}"), name)), args)],
                o_finish("tool_calls", 10, 10),
            ]
            .concat(),
        ))
    };
    let mock = MockProvider::start(vec![
        step(0, "read", r#"{"path": "f.txt"}"#),
        step(1, "glob", r#"{"pattern": "*.txt"}"#),
        Reply::Sse(o_text_sse("one")),
        Reply::Sse(o_text_sse("two")),
        Reply::Sse(o_text_sse("other project")),
    ])
    .await;
    let first = agent(ApiKind::Openai, &mock.url, a.path(), Mode::Default);
    let (first, _) = run_turn(first, "look", no_permissions).await;
    run_turn(first, "again", no_permissions).await;
    let other = agent(ApiKind::Openai, &mock.url, b.path(), Mode::Default);
    run_turn(other, "hi", no_permissions).await;

    let reqs = mock.requests();
    assert_eq!(reqs.len(), 5);
    // One session: every request extends the previous one.
    assert_prefix_stable(&reqs[..4]);
    // Another project: same system prompt and tools, its own context.
    assert_eq!(reqs[4].system(), reqs[0].system());
    assert_eq!(reqs[4].body["tools"], reqs[0].body["tools"]);
    let (ctx_a, ctx_b) = (
        reqs[0].context.clone().unwrap(),
        reqs[4].context.clone().unwrap(),
    );
    assert!(ctx_a.contains("RULES OF A") && !ctx_b.contains("RULES OF A"));
    assert!(ctx_a.contains(&a.path().display().to_string()));
    assert!(ctx_b.contains(&b.path().display().to_string()));
    // Nothing per project or per day is in the system prompt.
    let system = reqs[0].system();
    assert!(!system.contains(&a.path().display().to_string()));
    assert!(!system.contains("Date:"));
    // The context opens the first user message, before the prompt.
    assert_eq!(reqs[0].body["messages"][1]["content"], "look");
}

/// The messages of request `i` after the system prompt, as JSON text.
fn conversation_of(mock: &MockProvider, i: usize) -> String {
    let body = &mock.requests()[i].body;
    body["messages"].as_array().unwrap()[1..]
        .iter()
        .map(|m| m.to_string())
        .collect()
}

/// Every request's system prompt, session context and tools are those of
/// the first, and its messages start with the previous request's, so a
/// provider's prefix cache covers all of it.
fn assert_prefix_stable(reqs: &[Recorded]) {
    for pair in reqs.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        assert_eq!(
            a.body["messages"][0], b.body["messages"][0],
            "system prompt changed"
        );
        assert_eq!(a.context, b.context, "session context changed");
        assert_eq!(a.body["tools"], b.body["tools"], "tools changed");
        let (old, new) = (
            a.body["messages"].as_array().unwrap(),
            b.body["messages"].as_array().unwrap(),
        );
        // The last user message may gain a reminder; everything before it
        // is unchanged.
        assert!(new.len() >= old.len());
        assert_eq!(
            old[..old.len() - 1],
            new[..old.len() - 1],
            "history changed"
        );
    }
}

#[tokio::test]
async fn model_enters_plan_mode_and_an_approved_plan_goes_back() {
    let dir = TempDir::new();
    let write = r#"{"path": "x.txt", "content": "x"}"#;
    let mock = mock_steps(&[
        ("enter_plan_mode", "{}"),
        ("write", write),
        ("exit_plan_mode", r#"{"plan": "1. Write x.txt"}"#),
        ("write", write),
    ])
    .await;
    // Entering needs no permission; accept-edits comes back after approval.
    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::AcceptEdits);
    let (agent, events) = run_turn(agent, "add x", |ev, _| {
        ev.starts_with("plan:").then_some(Decision::Allow)
    })
    .await;
    assert_eq!(events[1], "call:enter_plan_mode:");
    assert_eq!(events[2], "mode:Plan");
    assert!(
        events[3].starts_with("ok:Entered plan mode."),
        "{}",
        events[3]
    );
    assert_eq!(
        events[4..10],
        [
            "call:write:x.txt",
            "error:Refused: plan mode is read-only. Describe the change instead of making it.",
            "call:exit_plan_mode:1. Write x.txt",
            "plan:1. Write x.txt",
            "mode:Accept edits",
            "ok:User has approved your plan. You can now start coding. Start with updating your todo list if applicable.\n\n## Approved Plan:\n1. Write x.txt",
        ]
    );
    assert_eq!(events[10], "call:write:x.txt");
    assert!(events[11].starts_with("ok:Wrote"), "{}", events[11]);
    assert_eq!(agent.mode, Mode::AcceptEdits);
    assert!(dir.path().join("x.txt").exists());
    // The mode changes are reminders in the conversation, so the system
    // prompt, context, tools and earlier messages stay as they were.
    assert!(!conversation_of(&mock, 0).contains("Plan mode is"));
    assert!(conversation_of(&mock, 1).contains("Plan mode is on"));
    assert!(!conversation_of(&mock, 1).contains("Plan mode is off"));
    assert!(conversation_of(&mock, 3).contains("Plan mode is off"));
    assert!(
        !mock
            .requests()
            .iter()
            .any(|r| r.prompt().contains("Plan mode is"))
    );
    assert_prefix_stable(&mock.requests());
    // The UIs don't show the reminders.
    let reminders: Vec<&str> = agent
        .history
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|b| match b {
            Block::Text { text } if text.contains("Plan mode is") => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(reminders.len(), 2);
    assert!(
        reminders
            .iter()
            .all(|t| agentex_core::session::is_hidden(t))
    );
    // The approved plan is kept for after compaction.
    let note = agentex_core::plan::reference(dir.path(), &agent.session_id).unwrap();
    assert!(note.contains("1. Write x.txt"));
}

#[tokio::test]
async fn exit_plan_mode_feedback_outside_plan_mode_and_resume() {
    let dir = TempDir::new();
    let exit = r#"{"plan": "1. Use postgres"}"#;
    // Outside plan mode the call fails without asking.
    let mock = mock_calls(&[("exit_plan_mode", exit)]).await;
    let outside = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default);
    let (_, events) = run_turn(outside, "go", no_permissions).await;
    assert_eq!(
        events[2],
        format!("error:Error: {}", agentex_core::plan::NOT_IN_PLAN_MODE)
    );

    // Not approved: still in plan mode, and the model gets the feedback.
    let mock = mock_calls(&[("exit_plan_mode", exit)]).await;
    let mut planner = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Bypass);
    planner.set_mode(Mode::Plan);
    let (planner, events) = run_turn(planner, "go", |ev, _| {
        ev.starts_with("plan:").then_some(Decision::Deny)
    })
    .await;
    assert!(
        events[3].starts_with("error:Error: The user did not approve the plan")
            && events[3].ends_with("User feedback:\nuse sqlite"),
        "{}",
        events[3]
    );
    assert_eq!(planner.mode, Mode::Plan);
    assert!(agentex_core::plan::reference(dir.path(), &planner.session_id).is_none());

    // A resumed session still knows the mode to go back to.
    let session = planner.to_session();
    let mock = mock_calls(&[("exit_plan_mode", exit)]).await;
    let cfg = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default).provider;
    let resumed = Agent::resume(session, cfg);
    let (resumed, events) = run_turn(resumed, "again", |ev, _| {
        ev.starts_with("plan:").then_some(Decision::Allow)
    })
    .await;
    assert!(events.contains(&"mode:Bypass".to_string()), "{events:?}");
    assert_eq!(resumed.mode, Mode::Bypass);
}

// ---------------------------------------------------------------------------
// Follow-ups: messages sent while a turn runs
// ---------------------------------------------------------------------------

/// A bash call that needs permission: the test sends its follow-up while the
/// permission prompt is open, so the turn is surely still running.
fn bash_call_then(text: &str) -> Vec<Reply> {
    vec![
        Reply::Sse(anthropic(
            [
                a_start(10),
                a_tool(0, "toolu_1", "bash", &[r#"{"command": "echo hi"}"#]),
                a_stop("tool_use", 5),
            ]
            .concat(),
        )),
        Reply::Sse(anthropic(
            [a_start(10), a_text(0, &[text]), a_stop("end_turn", 5)].concat(),
        )),
    ]
}

/// Runs `prompt` through a [`SessionHandle`]; at the permission prompt,
/// `at_ask` sends follow-ups (and may cancel), then the call is allowed.
/// Reads events until `ends` turns have ended and `settle` more events (or
/// none) came.
async fn run_session(
    agent: Agent,
    prompt: &str,
    ends: usize,
    at_ask: impl FnOnce(&SessionHandle),
) -> Vec<String> {
    let (session, mut rx) = SessionHandle::spawn(&tokio::runtime::Handle::current(), agent);
    session.send(Command::Prompt(prompt.into()));
    let mut at_ask = Some(at_ask);
    let mut events: Vec<String> = Vec::new();
    let mut ended = 0;
    let read = async {
        loop {
            let wait = if ended >= ends {
                Duration::from_millis(300)
            } else {
                Duration::from_secs(20)
            };
            let Ok(Some(ev)) = tokio::time::timeout(wait, rx.recv()).await else {
                break;
            };
            let Some(desc) = describe(&ev) else { continue };
            if let AgentEvent::PermissionRequest { reply, .. } = ev {
                if let Some(f) = at_ask.take() {
                    f(&session);
                }
                let _ = reply.send(Decision::Allow);
            }
            if desc == "turn_ended" {
                ended += 1;
            }
            match (events.last_mut(), desc.strip_prefix("text:")) {
                (Some(last), Some(t)) if last.starts_with("text:") => last.push_str(t),
                _ => events.push(desc),
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(30), read)
        .await
        .expect("session did not settle within 30s");
    events
}

#[tokio::test]
async fn guide_joins_the_running_turn() {
    let dir = TempDir::new();
    let mock = MockProvider::start(bash_call_then("Using tabs.")).await;
    let agent = agent(ApiKind::Anthropic, &mock.url, dir.path(), Mode::Default);
    let events = run_session(agent, "format it", 1, |s| {
        s.follow_up("use tabs".into(), Followup::Guide);
    })
    .await;
    assert_eq!(
        events,
        [
            "turn_started",
            "call:bash:echo hi",
            "ask:bash:echo hi [project: bash(echo hi)]",
            "output:hi\n",
            "ok:hi\n",
            "guided:use tabs",
            "text:Using tabs.",
            "turn_ended",
        ]
    );
    // The guide went with the tool result, in the same user message.
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 2);
    let last = reqs[1].body["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .clone();
    assert_eq!(last["role"], "user");
    let content = last["content"].as_array().unwrap();
    assert_eq!(content[0]["type"], "tool_result");
    let guide = content[1]["text"].as_str().unwrap();
    assert!(
        guide.starts_with("The user sent a new message while you were working: use tabs"),
        "{guide}"
    );
    assert_eq!(
        agentex_core::followup::unwrap_guide(guide),
        Some("use tabs")
    );
}

#[tokio::test]
async fn queued_message_starts_the_next_turn() {
    let dir = TempDir::new();
    let mut replies = bash_call_then("Done.");
    replies.push(Reply::Sse(anthropic(
        [
            a_start(10),
            a_text(0, &["Next done."]),
            a_stop("end_turn", 5),
        ]
        .concat(),
    )));
    let mock = MockProvider::start(replies).await;
    let agent = agent(ApiKind::Anthropic, &mock.url, dir.path(), Mode::Default);
    let events = run_session(agent, "first", 2, |s| {
        s.follow_up("then this".into(), Followup::Queue);
        assert_eq!(s.pending().len(), 1);
    })
    .await;
    assert_eq!(
        events,
        [
            "turn_started",
            "call:bash:echo hi",
            "ask:bash:echo hi [project: bash(echo hi)]",
            "output:hi\n",
            "ok:hi\n",
            "text:Done.",
            "turn_ended",
            "dequeued:then this",
            "turn_started",
            "text:Next done.",
            "turn_ended",
        ]
    );
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 3);
    // The queued message is a prompt of its own, after the first turn.
    let msgs = reqs[2].body["messages"].as_array().unwrap();
    assert_eq!(
        msgs.last().unwrap(),
        &json!({ "role": "user", "content": [{ "type": "text", "text": "then this" }] })
    );
}

#[tokio::test]
async fn queued_edits_keep_fifo_and_removal_does_not_duplicate_turns() {
    let dir = TempDir::new();
    let mut replies = bash_call_then("Done.");
    for text in ["second", "third"] {
        replies.push(Reply::Sse(anthropic(
            [a_start(10), a_text(0, &[text]), a_stop("end_turn", 5)].concat(),
        )));
    }
    let mock = MockProvider::start(replies).await;
    let agent = agent(ApiKind::Anthropic, &mock.url, dir.path(), Mode::Default);
    let events = run_session(agent, "first", 3, |s| {
        let pending = s.follow_up("old".into(), Followup::Queue);
        let removed = s.follow_up("discard".into(), Followup::Queue);
        s.follow_up("last".into(), Followup::Queue);
        assert!(s.edit_pending(pending.id, "edited".into()));
        assert!(s.remove_pending(removed.id).is_some());
        assert!(!s.edit_pending(removed.id, "late".into()));
    })
    .await;
    let sent: Vec<_> = events
        .iter()
        .filter_map(|e| e.strip_prefix("dequeued:"))
        .collect();
    assert_eq!(sent, ["edited", "last"]);
    assert_eq!(mock.requests().len(), 4);
}

#[tokio::test]
async fn stop_during_stream_confirms_after_drain_and_accepts_a_new_prompt() {
    let dir = TempDir::new();
    let partial = [a_start(10), a_text(0, &["partial"])].concat();
    let reply = [a_start(10), a_text(0, &["ok"]), a_stop("end_turn", 5)].concat();
    let mock = MockProvider::start(vec![
        Reply::Hang(anthropic(partial)),
        Reply::Sse(anthropic(reply)),
    ])
    .await;
    let agent = agent(ApiKind::Anthropic, &mock.url, dir.path(), Mode::Default);
    let (session, mut rx) = SessionHandle::spawn(&tokio::runtime::Handle::current(), agent);
    session.send(Command::Prompt("first".into()));
    tokio::time::timeout(Duration::from_secs(5), async {
        while !matches!(rx.recv().await.unwrap(), AgentEvent::TextDelta(t) if t == "partial") {}
        let p = session.follow_up("waiting".into(), Followup::Queue);
        session.cancel();
        let mut ended = false;
        let mut dropped = Vec::new();
        loop {
            match rx.recv().await.unwrap() {
                AgentEvent::TurnEnded => ended = true,
                AgentEvent::FollowupsDropped(items) => {
                    dropped.extend(items.into_iter().map(|p| p.id))
                }
                AgentEvent::CancelConfirmed => break,
                AgentEvent::FollowupSent { .. } => panic!("queue sent after stop"),
                _ => {}
            }
        }
        assert!(ended);
        assert_eq!(dropped, [p.id]);
        session.send(Command::Prompt("retry".into()));
        let events = raw_events(&mut rx, 1).await;
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AgentEvent::TextDelta(t) if t == "ok"))
        );
        assert_eq!(mock.requests().len(), 2);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn stop_at_the_end_of_a_turn_prevents_a_buffered_wakeup_from_sending() {
    let dir = TempDir::new();
    let reply = [a_start(10), a_text(0, &["ok"]), a_stop("end_turn", 5)].concat();
    let mock = MockProvider::start(vec![Reply::Sse(anthropic(reply))]).await;
    let agent = agent(ApiKind::Anthropic, &mock.url, dir.path(), Mode::Default);
    let (session, mut rx) = SessionHandle::spawn(&tokio::runtime::Handle::current(), agent);
    session.send(Command::Prompt("first".into()));
    raw_events(&mut rx, 1).await;
    let p = session.follow_up("waiting".into(), Followup::Queue);
    session.cancel();
    tokio::time::timeout(Duration::from_secs(5), async {
        assert!(matches!(unsettled(&mut rx).await, Some(AgentEvent::FollowupsDropped(d)) if d.len()==1 && d[0].id==p.id));
        assert!(matches!(unsettled(&mut rx).await, Some(AgentEvent::CancelConfirmed)));
        assert_eq!(mock.requests().len(), 1);
    }).await.unwrap();
}

#[tokio::test]
async fn removed_follow_up_is_not_sent() {
    let dir = TempDir::new();
    let mock = MockProvider::start(bash_call_then("Done.")).await;
    let agent = agent(ApiKind::Anthropic, &mock.url, dir.path(), Mode::Default);
    let events = run_session(agent, "first", 1, |s| {
        let p = s.follow_up("never mind".into(), Followup::Guide);
        assert!(s.remove_pending(p.id).is_some());
    })
    .await;
    assert!(
        !events.iter().any(|e| e.contains("never mind")),
        "{events:?}"
    );
    assert_eq!(mock.requests().len(), 2);
}

#[tokio::test]
async fn cancel_gives_back_waiting_messages() {
    let dir = TempDir::new();
    let mock = MockProvider::start(bash_call_then("Done.")).await;
    let agent = agent(ApiKind::Anthropic, &mock.url, dir.path(), Mode::Default);
    let events = run_session(agent, "first", 1, |s| {
        s.follow_up("later".into(), Followup::Queue);
        s.follow_up("steer".into(), Followup::Guide);
        s.cancel();
    })
    .await;
    assert_eq!(events.last().unwrap(), "dropped:later|steer", "{events:?}");
    assert!(
        !events.iter().any(|e| e.starts_with("guided")),
        "{events:?}"
    );
    assert_eq!(mock.requests().len(), 1);
}

#[tokio::test]
async fn interrupt_and_send_runs_the_waiting_message_now() {
    let dir = TempDir::new();
    let mut replies = bash_call_then("Done.");
    for text in ["Sent right away.", "Sent after."] {
        replies.push(Reply::Sse(anthropic(
            [a_start(10), a_text(0, &[text]), a_stop("end_turn", 5)].concat(),
        )));
    }
    let mock = MockProvider::start(replies).await;
    let agent = agent(ApiKind::Anthropic, &mock.url, dir.path(), Mode::Default);
    let events = run_session(agent, "first", 3, |s| {
        let later = s.follow_up("leave it".into(), Followup::Queue);
        let now = s.follow_up("send me now".into(), Followup::Guide);
        assert!(s.interrupt_and_send(now.id), "it is still waiting");
        assert!(
            !s.interrupt_and_send(later.id + 100),
            "an unknown message is not sent"
        );
        // The chosen message goes first; the rest keeps its order.
        assert_eq!(
            s.pending().iter().map(|p| p.id).collect::<Vec<_>>(),
            [now.id, later.id]
        );
    })
    .await;
    // The cancelled turn gave nothing back, and the message the user chose
    // went first, as a turn of its own (a guide included).
    assert!(
        !events.iter().any(|e| e.starts_with("dropped")),
        "{events:?}"
    );
    let sent = |text: &str| {
        events
            .iter()
            .position(|e| e == &format!("dequeued:{text}"))
            .unwrap_or_else(|| panic!("{text} was not sent: {events:?}"))
    };
    assert!(sent("send me now") < sent("leave it"), "{events:?}");
    assert_eq!(
        events.iter().filter(|e| e.as_str() == "turn_ended").count(),
        3
    );
    assert!(
        events.contains(&"text:Sent right away.".to_string()),
        "{events:?}"
    );
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 3);
    let msgs = reqs[1].body["messages"].as_array().unwrap();
    assert_eq!(
        msgs.last().unwrap(),
        &json!({ "role": "user", "content": [{ "type": "text", "text": "send me now" }] })
    );
}

#[tokio::test]
async fn a_plain_stop_after_a_send_now_still_gives_the_messages_back() {
    let dir = TempDir::new();
    let call = |id: &str, command: &str| {
        Reply::Sse(anthropic(
            [
                a_start(10),
                a_tool(0, id, "bash", &[&format!(r#"{{"command": "{command}"}}"#)]),
                a_stop("tool_use", 5),
            ]
            .concat(),
        ))
    };
    let mock = MockProvider::start(vec![
        call("toolu_1", "echo hi"),
        call("toolu_2", "sleep 100"),
    ])
    .await;
    let agent = agent(ApiKind::Anthropic, &mock.url, dir.path(), Mode::Default);
    let (session, mut rx) = SessionHandle::spawn(&tokio::runtime::Handle::current(), agent);
    session.send(Command::Prompt("first".into()));
    let mut events: Vec<String> = Vec::new();
    let mut asks = 0;
    let dropped = loop {
        let ev = tokio::time::timeout(Duration::from_secs(20), rx.recv())
            .await
            .expect("the session settled")
            .expect("the session lives");
        if let AgentEvent::PermissionRequest { reply, .. } = ev {
            asks += 1;
            if asks == 1 {
                // Send "now" right away; "keep" waits for the next turn.
                session.follow_up("keep".into(), Followup::Queue);
                let now = session.follow_up("now".into(), Followup::Queue);
                assert!(session.interrupt_and_send(now.id));
            } else {
                // The turn "now" started: a plain stop gives the rest back.
                session.follow_up("later".into(), Followup::Queue);
                session.cancel();
            }
            let _ = reply.send(Decision::Allow);
            continue;
        }
        let Some(desc) = describe(&ev) else { continue };
        if let AgentEvent::FollowupsDropped(d) = ev {
            assert_eq!(d.len(), 2, "{events:?}");
            break desc;
        }
        events.push(desc);
    };
    assert!(!events.contains(&"dequeued:keep".to_string()), "{events:?}");
    assert!(events.contains(&"dequeued:now".to_string()), "{events:?}");
    assert_eq!(
        events.iter().filter(|e| e.starts_with("dequeued:")).count(),
        1,
        "{events:?}"
    );
    // The send-now stopped the first turn, not the second: the plain stop
    // that came later gave what still waited back.
    assert_eq!(dropped, "dropped:keep|later", "{events:?}");
    assert_eq!(mock.requests().len(), 2);
}

#[tokio::test]
async fn manual_compact_passes_instructions_to_the_summary() {
    let dir = TempDir::new();
    let mock = MockProvider::start(vec![Reply::Sse(openai(
        [vec![o_text("Goal: ship it")], o_finish("stop", 10, 3)].concat(),
    ))])
    .await;
    let mut agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let cancel = CancellationToken::new();

    // An empty conversation: nothing is sent.
    assert!(
        !agent
            .compact(&tx, &cancel, Trigger::Manual(Some("keep it")))
            .await
    );
    assert!(mock.requests().is_empty());

    for i in 0..3 {
        agent.history.push(Message::user_text(format!("q{i}")));
        agent.history.push(Message {
            role: Role::Assistant,
            content: vec![Block::Text {
                text: format!("a{i}"),
            }],
        });
    }
    assert!(
        agent
            .compact(
                &tx,
                &cancel,
                Trigger::Manual(Some("keep the API decisions"))
            )
            .await
    );
    let prompt = mock.requests()[0].body["messages"][1]["content"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        prompt.ends_with("</transcript>\n\nAdditional Instructions:\nkeep the API decisions"),
        "{prompt}"
    );
    // As in ZCode, /compact summarizes everything, short or not.
    assert!(prompt.contains("## User\nq0") && prompt.contains("## Assistant\na2"));
    assert_eq!(agent.history.len(), 1);
    let first = &agent.history[0].content[0];
    assert!(
        matches!(first, Block::Text { text }
            if text.starts_with(agentex_core::compact::SUMMARY_MARKER) && text.contains("Goal: ship it")),
        "{first:?}"
    );
    let events: Vec<String> = std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|e| describe(&e))
        .collect();
    assert!(events.contains(&"compacted".to_string()), "{events:?}");
}

#[tokio::test]
async fn compaction_keeps_the_title_and_todos_across_resume() {
    let dir = TempDir::new();
    let mock = MockProvider::start(vec![Reply::Sse(openai(
        [vec![o_text("Goal: ship it")], o_finish("stop", 10, 3)].concat(),
    ))])
    .await;
    let base = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default);
    let mut session = base.to_session();
    let todos = json!([{ "content": "write tests", "status": "in_progress" }]);
    session.history = vec![
        Message::user_text("Fix the login bug"),
        Message {
            role: Role::Assistant,
            content: vec![Block::ToolUse {
                id: "t1".into(),
                name: "todo_write".into(),
                input: json!({ "todos": todos }),
            }],
        },
        Message {
            role: Role::User,
            content: vec![Block::ToolResult {
                tool_use_id: "t1".into(),
                content: "ok".into(),
                is_error: false,
                images: Vec::new(),
                output: None,
            }],
        },
        Message {
            role: Role::Assistant,
            content: vec![Block::Text {
                text: "on it".into(),
            }],
        },
    ];
    let mut agent = Agent::resume(session, base.provider.clone());
    assert_eq!(agent.todos().len(), 1);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    assert!(
        agent
            .compact(&tx, &CancellationToken::new(), Trigger::Manual(None))
            .await
    );
    assert!(session::is_compacted(&agent.history));
    let saved = agent.to_session();
    assert_eq!(saved.title, "Fix the login bug");
    assert_eq!(saved.todos.len(), 1);

    // Resumed, the todos and the title are still there.
    let resumed = Agent::resume(saved, base.provider.clone());
    assert_eq!(resumed.todos()[0].content, "write tests");
    assert_eq!(resumed.to_session().title, "Fix the login bug");
}

// ---------------------------------------------------------------------------
// Persistent memory (#56)

#[tokio::test]
async fn memory_is_in_the_prompt_and_writable_even_in_plan_mode() {
    let dir = TempDir::new();
    isolate_sessions();
    let root = agentex_core::memory::project_root(dir.path());
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("MEMORY.md"), "- [A](a.md) — hook\n").unwrap();
    let r = root.display().to_string();
    let write =
        |path: &str| json!({ "path": path, "content": "---\nname: b\n---\nfact\n" }).to_string();
    let calls = [
        write(&format!("{r}/b.md")),
        json!({
            "path": format!("{r}/MEMORY.md"),
            "old_string": "— hook",
            "new_string": "— hook\n- [B](b.md) — b",
        })
        .to_string(),
        write(&format!("{r}/run.sh")),
        write(&format!("{r}/../escape.md")),
    ];
    let mock = mock_calls(&[
        ("write", &calls[0]),
        ("edit", &calls[1]),
        ("write", &calls[2]),
        ("write", &calls[3]),
    ])
    .await;
    let a = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Plan).with_memory(true);
    let (_, events) = run_turn(a, "remember b", no_permissions).await;
    let results: Vec<&String> = events
        .iter()
        .filter(|e| e.starts_with("ok:") || e.starts_with("error:"))
        .collect();
    assert!(results[0].starts_with("ok:Wrote 4 lines"), "{events:#?}");
    // MEMORY.md was in the prompt, so it can be edited without a read.
    assert!(results[1].starts_with("ok:"), "{events:#?}");
    let plan = "error:Refused: plan mode is read-only. Describe the change instead of making it.";
    assert_eq!(results[2], plan);
    assert_eq!(results[3], plan);
    assert_eq!(
        std::fs::read_to_string(root.join("MEMORY.md")).unwrap(),
        "- [A](a.md) — hook\n- [B](b.md) — b\n"
    );
    assert!(root.join("b.md").exists());

    let system = mock.requests()[0].prompt();
    assert!(system.contains(&format!("persistent file-based memory at `{r}/`")));
    assert!(system.contains(&format!(
        "Contents of {r}/MEMORY.md (user's auto-memory, persists across conversations):\n\n- [A](a.md) — hook"
    )));

    // A deny rule still wins, and without memory there is no section.
    let mock = mock_calls(&[("write", &calls[0])]).await;
    let a = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default)
        .with_memory(true)
        .with_permissions(rules(&[], &["write"], &[]));
    let (_, events) = run_turn(a, "go", no_permissions).await;
    assert!(events.contains(&DENIED_BY_RULE.to_string()), "{events:#?}");
    let mock = mock_calls(&[]).await;
    let a = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default);
    run_turn(a, "go", no_permissions).await;
    assert!(!mock.requests()[0].prompt().contains("# Memory"));
}

/// Events until `turns` turns ended, allowing every permission request.
async fn allowed_events(rx: &mut mpsc::UnboundedReceiver<AgentEvent>, turns: usize) -> Vec<String> {
    let mut events = Vec::new();
    let mut ended = 0;
    tokio::time::timeout(Duration::from_secs(20), async {
        while let Some(ev) = rx.recv().await {
            let d = describe(&ev);
            if let AgentEvent::PermissionRequest { reply, .. } = ev {
                reply.send(Decision::Allow).unwrap();
            }
            if let Some(d) = d {
                if d == "turn_ended" {
                    ended += 1;
                }
                events.push(d);
                if ended == turns {
                    return;
                }
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{turns} turns did not end: {events:#?}"));
    events
}

/// A stand-in for the `claude` CLI that speaks its stream-json protocol: each
/// prompt asks to run a bash command, waits for the permission answer, and
/// reports it. It records its arguments and how many prompts it got.
const FAKE_CLAUDE: &str = r#"#!/usr/bin/env python3
import json, sys
open("args.txt", "a").write(" ".join(a.replace("\n", " ") for a in sys.argv[1:]) + "\n")
def out(o):
    sys.stdout.write(json.dumps(o) + "\n"); sys.stdout.flush()
turns = 0
for line in sys.stdin:
    m = json.loads(line)
    if m["type"] == "control_request":
        out({"type": "control_response", "response": {"subtype": "success", "request_id": m["request_id"], "response": {}}})
        continue
    if m["type"] != "user":
        continue
    turns += 1
    out({"type": "system", "subtype": "init", "session_id": "cc-1"})
    out({"type": "stream_event", "parent_tool_use_id": None, "event": {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "on it"}}})
    out({"type": "assistant", "parent_tool_use_id": None, "message": {"model": "claude-x", "content": [{"type": "text", "text": "on it"}], "usage": {"input_tokens": 10, "cache_read_input_tokens": 90 * turns}}})
    out({"type": "assistant", "parent_tool_use_id": None, "message": {"content": [{"type": "tool_use", "id": "t%d" % turns, "name": "Bash", "input": {"command": "rm -rf build"}}]}})
    out({"type": "control_request", "request_id": "p%d" % turns, "request": {"subtype": "can_use_tool", "tool_name": "Bash", "input": {"command": "rm -rf build"},
         "permission_suggestions": [{"type": "addRules", "rules": [{"toolName": "Bash", "ruleContent": "rm:*"}], "behavior": "allow", "destination": "localSettings"}]}})
    answer = json.loads(sys.stdin.readline())["response"]["response"]
    ok = answer["behavior"] == "allow"
    out({"type": "user", "parent_tool_use_id": None, "message": {"content": [{"type": "tool_result", "tool_use_id": "t%d" % turns, "content": "ran" if ok else answer["message"], "is_error": not ok}]}})
    # Before the result: agentex reads it as soon as the turn ends.
    with open("turns.txt", "w") as f:
        f.write(str(turns))
    out({"type": "result", "subtype": "success", "is_error": False, "result": "done", "usage": {"input_tokens": 10, "output_tokens": 5, "cache_read_input_tokens": 90},
         "modelUsage": {"claude-side": {"contextWindow": 1000000}, "claude-x": {"contextWindow": 200000}}})
"#;

#[tokio::test]
async fn claude_code_engine_maps_events_and_permissions() {
    use std::os::unix::fs::PermissionsExt;
    isolate_sessions();
    let dir = TempDir::new();
    let script = dir.path().join("fake-claude");
    std::fs::write(&script, FAKE_CLAUDE).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let cfg = ProviderConfig::new("cc", ApiKind::ClaudeCode, script.to_str().unwrap(), "opus");
    let mut agent = Agent::new(cfg, dir.path().to_path_buf());

    for (turn, decision) in [(1, Decision::Allow), (2, Decision::Deny)] {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let answer = tokio::spawn(async move {
            let mut seen = Vec::new();
            while let Some(ev) = rx.recv().await {
                if let AgentEvent::PermissionRequest {
                    tool,
                    summary,
                    project_rules,
                    reply,
                    ..
                } = ev
                {
                    seen.push(format!("ask:{tool}:{summary}:{}", project_rules.join(",")));
                    let _ = reply.send(decision);
                    continue;
                }
                if let Some(d) = describe(&ev) {
                    seen.push(d);
                }
            }
            seen
        });
        assert!(agent.run_turn(format!("prompt {turn}"), &tx, &cancel).await);
        drop(tx);
        let seen = answer.await.unwrap();
        assert!(seen.contains(&"text:on it".to_string()), "{seen:?}");
        assert!(
            seen.contains(&"call:bash:rm -rf build".to_string()),
            "{seen:?}"
        );
        assert!(
            seen.contains(&"ask:bash:rm -rf build:Bash(rm:*)".to_string()),
            "{seen:?}"
        );
        let result = if turn == 1 {
            "ok:ran"
        } else {
            "error:The user denied this tool call."
        };
        assert!(seen.contains(&result.to_string()), "{seen:?}");
    }
    // One process served both turns, started with the model.
    assert_eq!(
        std::fs::read_to_string(dir.path().join("turns.txt")).unwrap(),
        "2"
    );
    let args = std::fs::read_to_string(dir.path().join("args.txt")).unwrap();
    assert_eq!(args.lines().count(), 1);
    assert!(args.contains("--model opus"), "{args}");
    assert!(args.contains("--permission-prompt-tool stdio"), "{args}");
    // The conversation is kept, with Claude's id to resume it.
    let saved = agent.to_session();
    assert_eq!(saved.engine_session.as_deref(), Some("cc-1"));
    assert_eq!(agent.usage.output_tokens, 10);
    // The second turn's, and the window of the model that answered.
    assert_eq!(agent.context_tokens, 190);
    assert_eq!(agent.context_window, Some(200_000));
    // Another effort keeps the model's window; another model doesn't.
    let mut other = agent.provider.clone();
    other.effort = Some("high".into());
    agent.set_provider(other.clone());
    assert_eq!(agent.context_window, Some(200_000));
    other.model = "sonnet".into();
    agent.set_provider(other);
    assert_eq!(agent.context_window, None);
    let tools: Vec<_> = agent
        .history
        .iter()
        .flat_map(|m| &m.content)
        .filter(|b| matches!(b, Block::ToolUse { .. }))
        .collect();
    assert_eq!(tools.len(), 2);

    // A changed model starts it again, resuming Claude's conversation.
    agent.provider.model = "sonnet".into();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let drain = tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            if let AgentEvent::PermissionRequest { reply, .. } = ev {
                let _ = reply.send(Decision::Allow);
            }
        }
    });
    assert!(
        agent
            .run_turn("prompt 3", &tx, &CancellationToken::new())
            .await
    );
    drop(tx);
    drain.await.unwrap();
    let args = std::fs::read_to_string(dir.path().join("args.txt")).unwrap();
    let second = args.lines().nth(1).unwrap();
    assert!(second.contains("--model sonnet "), "{second}");
    assert!(second.ends_with("--resume cc-1"), "{second}");
}

/// A `claude` that asks a question, enters plan mode and shows a plan, runs
/// a subagent and warns about the rate limit; `/compact` compacts.
const FAKE_CLAUDE_INTERACTIVE: &str = r#"#!/usr/bin/env python3
import json, sys
def out(o):
    sys.stdout.write(json.dumps(o) + "\n"); sys.stdout.flush()
def save(name, text):
    with open(name, "w") as f:
        f.write(text)
def ask(rid, tool, inp):
    out({"type": "control_request", "request_id": rid, "request": {"subtype": "can_use_tool", "tool_name": tool, "input": inp, "tool_use_id": "u-" + rid}})
    return json.loads(sys.stdin.readline())["response"]["response"]
for line in sys.stdin:
    m = json.loads(line)
    if m["type"] == "control_request":
        out({"type": "control_response", "response": {"subtype": "success", "request_id": m["request_id"], "response": {}}})
        continue
    if m["type"] != "user":
        continue
    text = m["message"]["content"][-1]["text"]
    out({"type": "system", "subtype": "init", "session_id": "cc-2", "permissionMode": "default"})
    if text.startswith("/compact"):
        save("compact.txt", text)
        out({"type": "system", "subtype": "compact_boundary", "compact_metadata": {"trigger": "manual", "pre_tokens": 2000, "post_tokens": 300}})
        out({"type": "result", "subtype": "success", "is_error": False, "usage": {}})
        continue
    out({"type": "rate_limit_event", "rate_limit_info": {"status": "allowed_warning", "rateLimitType": "five_hour", "utilization": 0.9}})
    q = {"questions": [{"question": "Which color?", "header": "Color", "multiSelect": False, "options": [{"label": "Red", "description": ""}, {"label": "Blue", "description": ""}]}]}
    a = ask("q1", "AskUserQuestion", q)
    save("answer.txt", json.dumps(a))
    a = ask("e1", "EnterPlanMode", {})
    out({"type": "system", "subtype": "status", "status": None, "permissionMode": "plan"})
    a = ask("x1", "ExitPlanMode", {"plan": "1. paint it"})
    save("plan1.txt", json.dumps(a))
    a = ask("x2", "ExitPlanMode", {"plan": "1. paint it red"})
    save("plan2.txt", json.dumps(a))
    out({"type": "system", "subtype": "status", "status": None, "permissionMode": "acceptEdits"})
    out({"type": "assistant", "parent_tool_use_id": None, "message": {"content": [{"type": "tool_use", "id": "task1", "name": "Task", "input": {"description": "look around", "prompt": "find it"}}]}})
    out({"type": "assistant", "parent_tool_use_id": "task1", "message": {"content": [{"type": "tool_use", "id": "sub1", "name": "Read", "input": {"file_path": "a.txt"}}]}})
    out({"type": "user", "parent_tool_use_id": None, "message": {"content": [{"type": "tool_result", "tool_use_id": "task1", "content": "found"}]}})
    out({"type": "result", "subtype": "success", "is_error": False, "usage": {}})
"#;

#[tokio::test]
async fn claude_code_engine_questions_plans_subagents_and_compact() {
    use std::os::unix::fs::PermissionsExt;
    isolate_sessions();
    let dir = TempDir::new();
    let script = dir.path().join("fake-claude");
    std::fs::write(&script, FAKE_CLAUDE_INTERACTIVE).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let cfg = ProviderConfig::new(
        "cc",
        ApiKind::ClaudeCode,
        script.to_str().unwrap(),
        "default",
    );
    let board = agentex_core::usage::Board::default();
    let subscription = agentex_core::usage::Subscription::of(&cfg).unwrap();
    let mut agent = Agent::new(cfg, dir.path().to_path_buf()).with_usage(board.clone());
    agent.set_mode(Mode::AcceptEdits);

    let (tx, mut rx) = mpsc::unbounded_channel();
    let seen = tokio::spawn(async move {
        let mut seen = Vec::new();
        let mut plans = 0;
        while let Some(ev) = rx.recv().await {
            match ev {
                AgentEvent::Question {
                    questions, reply, ..
                } => {
                    seen.push(format!("question:{}", questions[0].question));
                    let _ = reply.send(vec![Some("Blue".into())]);
                }
                AgentEvent::PlanApproval { plan, reply, .. } => {
                    seen.push(format!("plan:{plan}"));
                    plans += 1;
                    let _ = reply.send(if plans == 1 {
                        PlanReply::KeepPlanning("make it red".into())
                    } else {
                        PlanReply::Approve
                    });
                }
                AgentEvent::ModeChanged(m) => seen.push(format!("mode:{}", m.label())),
                AgentEvent::Notice(n) => seen.push(format!("notice:{n}")),
                AgentEvent::ToolOutput { id, text } => seen.push(format!("out:{id}:{text}")),
                AgentEvent::PermissionRequest { tool, .. } => seen.push(format!("ask:{tool}")),
                _ => {}
            }
        }
        seen
    });
    assert!(agent.run_turn("go", &tx, &CancellationToken::new()).await);
    drop(tx);
    assert_eq!(board.get(&subscription).unwrap().windows[0].percent(), 90);
    let seen = seen.await.unwrap();
    let at = |s: &str| {
        seen.iter()
            .position(|x| x.starts_with(s))
            .unwrap_or_else(|| panic!("{s} not in {seen:?}"))
    };
    assert!(seen[at("notice:Close to the Claude 5-hour limit (90% used)")].ends_with('.'));
    at("question:Which color?");
    assert!(at("mode:Plan") < at("plan:1. paint it"));
    at("plan:1. paint it red");
    assert!(at("mode:Accept edits") > at("mode:Plan"), "{seen:?}");
    assert!(
        seen.contains(&"out:task1:read a.txt\n".to_string()),
        "{seen:?}"
    );
    // No permission card for the planning tools.
    assert!(!seen.iter().any(|s| s.starts_with("ask:")), "{seen:?}");
    let read = |f: &str| std::fs::read_to_string(dir.path().join(f)).unwrap();
    let answer: serde_json::Value = serde_json::from_str(&read("answer.txt")).unwrap();
    assert_eq!(answer["behavior"], "allow");
    assert_eq!(answer["updatedInput"]["answers"]["Which color?"], "Blue");
    let plan1: serde_json::Value = serde_json::from_str(&read("plan1.txt")).unwrap();
    assert_eq!(plan1["behavior"], "deny");
    assert!(plan1["message"].as_str().unwrap().contains("make it red"));
    let plan2: serde_json::Value = serde_json::from_str(&read("plan2.txt")).unwrap();
    assert_eq!(plan2["behavior"], "allow");
    // Back to the mode from before plan mode.
    assert_eq!(plan2["updatedPermissions"][0]["mode"], "acceptEdits");
    assert_eq!(agent.mode, Mode::AcceptEdits);

    // `/compact` goes to Claude Code, and stays out of the history.
    let before = agent.history.len();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let notices = tokio::spawn(async move {
        let mut n = Vec::new();
        while let Some(ev) = rx.recv().await {
            if let AgentEvent::Notice(t) = ev {
                n.push(t);
            }
        }
        n
    });
    assert!(
        agent
            .compact_claude_code(Some("keep the colors"), &tx, &CancellationToken::new())
            .await
    );
    drop(tx);
    assert_eq!(
        notices.await.unwrap(),
        ["Claude Code compacted the conversation: 2000 → 300 tokens."]
    );
    assert_eq!(read("compact.txt"), "/compact keep the colors");
    assert_eq!(agent.history.len(), before);
    assert_eq!(agent.context_tokens, 300);
}

/// A `claude` with background tasks that orders its messages as the real CLI
/// does (checked against 2.1.339): every prompt is echoed (`isReplay`, with its
/// `uuid`) after the turn's `init`, and one that arrives while a turn of its
/// own runs waits for it (`late`, `soon`) or is folded into it (`fold`: one
/// `result` for both).
///  - "start" runs a task and answers; half a second later it ends and a turn
///    starts by itself.
///  - "late" answers, then runs a turn of its own for a second.
///  - "fold" is "late", except a prompt written meanwhile joins that turn.
///  - "soon" answers, then reports an ended task and starts its turn only
///    0.6 s later: a prompt written between is in the queue when it starts.
///  - "ask" answers, then asks for a permission outside any turn.
///  - "kill" runs a task that is killed half a second later: no turn follows.
///  - "quiet" is answered without echoing the prompt (a local command).
///
///  - "stall" reports an ended task and then does not start its turn for 4 s.
///  - "work" starts a background agent, then works 1.5 s in the turn:
///    prompts written meanwhile join it. The agent ends a second after the
///    turn, and Claude Code starts a turn about it; an interrupt kills it,
///    as the real CLI's does.
///  - "steps" works until the test writes the file `step`: prompts written
///    meanwhile are queued (their texts in `queued.txt`) and join the turn
///    then, as at the end of a tool call.
///  - "ends" is "steps", except its turn ends without taking them: they run
///    in turns of their own right after. "fails" ends in an error.
///  - "deaf" is "steps", except the queue is taken as soon as one is asked
///    back: too late to give it.
///
/// An interrupt ends the turn it runs, and with `cancel_queued` (or
/// `cancel_async_message`) takes a queued prompt back. A `result` lists the
/// `uuid`s of the prompts it answers (`user_message_uuids`), unless `MODERN`
/// is off: an older CLI, which neither lists them nor knows `cancel_queued`.
///
/// Any other prompt is answered with its text.
const FAKE_CLAUDE_BACKGROUND: &str = r#"#!/usr/bin/env python3
import json, sys, threading, time, os
open("starts.txt", "a").write("start\n")
lock = threading.Lock()
MODERN = True
state = {"busy": False, "running": False, "fold": False, "interrupt": False, "queue": [], "uuids": []}
def out(o):
    with lock:
        sys.stdout.write(json.dumps(o) + "\n"); sys.stdout.flush()
def text(t):
    out({"type": "stream_event", "parent_tool_use_id": None, "event": {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": t}}})
    out({"type": "assistant", "parent_tool_use_id": None, "message": {"content": [{"type": "text", "text": t}]}})
def result():
    r = {"type": "result", "subtype": "success", "is_error": False, "result": "done", "usage": {"input_tokens": 1, "output_tokens": 1}}
    if MODERN and state["uuids"]:
        r["user_message_uuids"] = state["uuids"]
    state["uuids"] = []
    out(r)
def init():
    out({"type": "system", "subtype": "init", "session_id": "cc-1"})
def echo(m):
    state["uuids"].append(m["uuid"])
    out({"type": "user", "uuid": m["uuid"], "isReplay": True, "parent_tool_use_id": None, "message": m["message"]})
def task_news():
    open("b1.output", "w").write("hi from the task\n")
    out({"type": "system", "subtype": "task_updated", "task_id": "b1", "patch": {"status": "completed", "end_time": 2000}})
    out({"type": "system", "subtype": "task_notification", "task_id": "b1", "tool_use_id": "t1", "status": "completed",
         "output_file": os.path.abspath("b1.output"), "summary": "sleep and say hi"})
    out({"type": "system", "subtype": "background_tasks_changed", "tasks": []})
task = {"task_id": "b1", "run_id": "r1", "task_type": "local_bash", "description": "sleep and say hi", "start_time": 1000}
def prompt_of(m):
    return m["message"]["content"][-1]["text"]
def answer(m):
    p = prompt_of(m)
    if p == "quiet":
        state["uuids"].append(m["uuid"])
        init(); text("quiet answer"); result()
        return
    init(); echo(m)
    if p == "kill":
        out({"type": "system", "subtype": "task_started", "task_id": "k1", "description": "server", "task_type": "local_bash"})
        text("kill started"); result()
        def killed():
            time.sleep(0.5)
            out({"type": "system", "subtype": "task_updated", "task_id": "k1", "patch": {"status": "killed"}})
            out({"type": "system", "subtype": "task_notification", "task_id": "k1", "status": "stopped", "summary": "server"})
            out({"type": "system", "subtype": "background_tasks_changed", "tasks": []})
        threading.Thread(target=killed).start()
    elif p == "start":
        out({"type": "assistant", "parent_tool_use_id": None, "message": {"content": [{"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "sleep 1; echo hi", "run_in_background": True}}]}})
        out({"type": "system", "subtype": "background_tasks_changed", "tasks": [task]})
        out({"type": "system", "subtype": "task_started", "task_id": "b1", "tool_use_id": "t1", "description": "sleep and say hi", "is_backgrounded": True, "task_type": "local_bash"})
        out({"type": "user", "parent_tool_use_id": None, "message": {"content": [{"type": "tool_result", "tool_use_id": "t1", "content": "started b1"}]}})
        text("started"); result()
        threading.Thread(target=lambda: (time.sleep(0.5), task_news(), own_turn("background done", 0))).start()
    elif p in ("late", "fold"):
        text(p + " started"); result()
        threading.Thread(target=lambda: (time.sleep(0.2), own_turn(p + " work", 1.0, fold=p == "fold"))).start()
    elif p == "soon":
        text("soon started"); result()
        def soon():
            time.sleep(0.1)
            state["busy"] = True
            task_news()
            time.sleep(0.6)
            own_turn("soon work", 0, claimed=True)
        threading.Thread(target=soon).start()
    elif p == "stall":
        text("stall started"); result()
        def stall():
            time.sleep(0.1)
            state["busy"] = True
            task_news()
            time.sleep(4)
            own_turn("stall work", 0)
        threading.Thread(target=stall).start()
    elif p == "work":
        out({"type": "assistant", "parent_tool_use_id": None, "message": {"content": [{"type": "tool_use", "id": "t2", "name": "Agent", "input": {"description": "spike", "prompt": "try it", "run_in_background": True}}]}})
        out({"type": "system", "subtype": "task_started", "task_id": "a1", "tool_use_id": "t2", "description": "spike", "is_backgrounded": True, "task_type": "local_agent"})
        out({"type": "system", "subtype": "task_started", "task_id": "f1", "description": "a foreground command", "is_backgrounded": False, "task_type": "local_bash"})
        out({"type": "user", "parent_tool_use_id": None, "message": {"content": [{"type": "tool_result", "tool_use_id": "t2", "content": "launched a1"}]}})
        def ended(task, status, note):
            out({"type": "system", "subtype": "task_updated", "task_id": task, "patch": {"status": status}})
            out({"type": "system", "subtype": "task_notification", "task_id": task, "status": note, "summary": task})
        def work():
            state["busy"] = True; state["fold"] = True; state["running"] = True
            for _ in range(30):
                time.sleep(0.05)
                if state["interrupt"]:
                    break
            state["busy"] = False; state["fold"] = False; state["running"] = False
            ended("f1", "completed", "completed")
            if state["interrupt"]:
                state["interrupt"] = False
                open("killed.txt", "w").write("a1")
                ended("a1", "killed", "stopped")
                out({"type": "system", "subtype": "background_tasks_changed", "tasks": []})
                state["uuids"] = []
                out({"type": "result", "subtype": "error_during_execution", "is_error": True, "result": "", "usage": {}})
                return
            text("work done"); result()
            time.sleep(1.0)
            ended("a1", "completed", "completed")
            out({"type": "system", "subtype": "background_tasks_changed", "tasks": []})
            own_turn("spike done", 0)
        threading.Thread(target=work).start()
    elif p in ("steps", "ends", "fails", "deaf"):
        def steps():
            state["running"] = True
            text(p + " started")
            while not os.path.exists("step") and not state["interrupt"]:
                time.sleep(0.01)
            state["running"] = False
            if state["interrupt"]:
                state["interrupt"] = False; state["busy"] = False; state["uuids"] = []
                out({"type": "result", "subtype": "error_during_execution", "is_error": True, "result": "", "usage": {}})
                return
            if p in ("steps", "deaf"):
                while state["queue"]:
                    q = state["queue"].pop(0)
                    echo(q); text("folded:" + prompt_of(q))
                state["busy"] = False
                text(p + " done"); result()
                return
            if p == "fails":
                state["uuids"] = []
                out({"type": "result", "subtype": "error_during_execution", "is_error": True, "result": "it broke", "user_message_uuids": [m["uuid"]], "usage": {}})
                # Time to ask for what is queued.
                time.sleep(0.5)
            else:
                text(p + " done"); result()
            state["busy"] = False
            while state["queue"]:
                answer(state["queue"].pop(0))
        state["busy"] = True; state["deaf"] = p == "deaf"
        threading.Thread(target=steps).start()
    elif p == "ask":
        text("ask started"); result()
        def ask():
            time.sleep(0.2)
            out({"type": "control_request", "request_id": "perm1", "request": {"subtype": "can_use_tool", "tool_name": "Bash", "input": {"command": "ls"}, "tool_use_id": "t9"}})
        threading.Thread(target=ask).start()
    else:
        text("reply:" + p); result()
def own_turn(t, window, fold=False, claimed=False):
    """A turn Claude Code starts by itself; prompts written meanwhile wait."""
    state["busy"] = True; state["fold"] = fold
    init(); text(t)
    state["running"] = True
    for _ in range(int(window * 20)):
        time.sleep(0.05)
        if state["interrupt"]:
            break
    state["busy"] = False
    state["running"] = False
    if state["interrupt"]:
        state["interrupt"] = False
        out({"type": "result", "subtype": "error_during_execution", "is_error": True, "result": "", "usage": {}})
        # It takes a moment to start what is queued: time to take it back.
        time.sleep(0.5)
    else:
        result()
    while state["queue"]:
        answer(state["queue"].pop(0))
for line in sys.stdin:
    m = json.loads(line)
    if m["type"] == "control_response":
        open("perm.txt", "w").write(m["response"]["response"]["behavior"])
        continue
    if m["type"] == "control_request":
        if m["request"]["subtype"] == "stop_task":
            open("stopped.txt", "w").write(m["request"]["task_id"])
        reply = {}
        if m["request"]["subtype"] == "interrupt":
            open("interrupted.txt", "w").write("yes")
            state["interrupt"] = state["running"]
            if MODERN and m["request"].get("cancel_queued"):
                gone = [q["uuid"] for q in state["queue"]]
                state["queue"] = []
                reply = {"still_queued": [], "cancelled": gone}
        if m["request"]["subtype"] == "cancel_async_message":
            uuid = m["request"]["message_uuid"]
            if state.get("deaf"):
                open("step", "w").close()
                while state["queue"]:
                    time.sleep(0.01)
            queued = [q for q in state["queue"] if q["uuid"] == uuid]
            state["queue"] = [q for q in state["queue"] if q["uuid"] != uuid]
            open("cancelled.txt", "w").write(uuid)
            reply = {"cancelled": bool(queued), "message_uuid": uuid}
        out({"type": "control_response", "response": {"subtype": "success", "request_id": m["request_id"], "response": reply}})
        continue
    if m["type"] != "user":
        continue
    if state["busy"] and state["fold"]:
        echo(m); text("folded:" + prompt_of(m))
    elif state["busy"]:
        state["queue"].append(m)
        open("queued.txt", "a").write(prompt_of(m) + "\n")
        open("prompts.jsonl", "a").write(line)
    else:
        answer(m)
"#;

/// The fake as an older CLI: results do not list prompts, no `cancel_queued`.
fn old_fake() -> String {
    FAKE_CLAUDE_BACKGROUND.replace("MODERN = True", "MODERN = False")
}

fn fake_claude(dir: &TempDir, script: &str) -> Agent {
    use std::os::unix::fs::PermissionsExt;
    isolate_sessions();
    let path = dir.path().join("fake-claude");
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let cfg = ProviderConfig::new("cc", ApiKind::ClaudeCode, path.to_str().unwrap(), "opus");
    Agent::new(cfg, dir.path().to_path_buf())
}

/// A queued message is said to be sent when its turn starts, and why, if
/// that turn doesn't finish.
#[tokio::test]
async fn a_queued_message_whose_turn_does_not_finish_says_why() {
    let ended = async |agent: Agent| {
        let prompt = match agent.provider.api {
            ApiKind::Codex => "refuse-start",
            _ => "Merge main",
        };
        let (session, mut rx) = SessionHandle::spawn(&tokio::runtime::Handle::current(), agent);
        session.follow_up(prompt.into(), Followup::Queue);
        let mut sent = false;
        let wait = async {
            loop {
                match rx.recv().await.unwrap() {
                    AgentEvent::FollowupSent { .. } => sent = true,
                    AgentEvent::FollowupUnfinished { text, why } => {
                        assert!(sent && text == prompt);
                        return Some(why);
                    }
                    // Taken: its answer comes.
                    AgentEvent::TextDelta(_) => return None,
                    _ => {}
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(20), wait)
            .await
            .unwrap()
    };
    let dir = TempDir::new();
    // The engine doesn't start.
    let missing = dir.path().join("no-claude");
    let cfg = ProviderConfig::new("cc", ApiKind::ClaudeCode, missing.to_str().unwrap(), "opus");
    let broken = Agent::new(cfg, dir.path().to_path_buf());
    assert_eq!(ended(broken).await, Some(Unfinished::Failed));
    // It starts, and ends before it answers.
    let dies = fake_claude(&dir, "#!/bin/sh\nread -r line\nexit 1\n");
    assert_eq!(ended(dies).await, Some(Unfinished::Failed));
    // It refuses the prompt.
    let codex = TempDir::new();
    assert_eq!(ended(fake_codex(&codex)).await, Some(Unfinished::Failed));
    // A hook blocks it.
    let reply = || {
        Reply::Sse(openai(
            [vec![o_text("hi")], o_finish("stop", 10, 1)].concat(),
        ))
    };
    let mock = MockProvider::start(vec![reply()]).await;
    let native = || agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default);
    let block = hook(
        HookEvent::UserPromptSubmit,
        None,
        r#"echo '{"decision":"block","reason":"no"}'"#,
    );
    let hooked = native().with_hooks(Hooks::from_hooks(vec![block]));
    assert_eq!(ended(hooked).await, Some(Unfinished::Blocked));
    assert_eq!(ended(native()).await, None);
}

#[tokio::test]
async fn claude_code_turns_it_starts_by_itself_run_live() {
    let dir = TempDir::new();
    let agent = fake_claude(&dir, FAKE_CLAUDE_BACKGROUND);
    let (session, mut rx) = SessionHandle::spawn(&tokio::runtime::Handle::current(), agent);
    session.send(Command::Prompt("start".into()));
    // The second turn is nobody's prompt: the task ended.
    let events = allowed_events(&mut rx, 2).await;
    assert_eq!(
        events,
        [
            "turn_started",
            "call:bash:sleep 1; echo hi (background)",
            "ok:started b1",
            "text:started",
            "turn_ended",
            "turn_started",
            "text:background done",
            "turn_ended",
        ]
    );
    // The Tasks tab has the task, with how it ended and its output.
    let tasks = session.tasks();
    assert_eq!(tasks.len(), 1, "{tasks:?}");
    let t = &tasks[0];
    assert_eq!(t.id, "b1");
    assert_eq!(t.kind, agentex_core::tasks::TaskKind::Shell);
    assert_eq!(t.title, "sleep and say hi");
    assert!(!t.running);
    assert_eq!(t.status, "completed");
    assert_eq!(t.started_ms, 1000);
    // Lists leave the output out; it is read apart.
    assert!(t.output.is_empty());
    assert_eq!(
        session.task_output("b1").as_deref(),
        Some("hi from the task\n")
    );
    assert!(!session.stop_task("b1"), "it ended already");
    assert!(!session.background_busy(), "told in the turn that ran");

    // The next prompt gets its own answer: nothing is left over.
    session.send(Command::Prompt("next".into()));
    let events = allowed_events(&mut rx, 1).await;
    assert_eq!(events, ["turn_started", "text:reply:next", "turn_ended"]);
    assert!(quiet(&mut rx));
}

/// Stopping a turn Claude Code started for the user sends the waiting
/// message as a turn of its own: it is not given back with the rest.
#[tokio::test]
async fn send_now_keeps_the_message_that_stops_a_turn_claude_code_started() {
    let dir = TempDir::new();
    let agent = fake_claude(&dir, FAKE_CLAUDE_BACKGROUND);
    let (session, mut rx) = SessionHandle::spawn(&tokio::runtime::Handle::current(), agent);
    session.send(Command::Prompt("late".into()));
    let mut events: Vec<String> = Vec::new();
    let mut started = 0;
    let mut ended = 0;
    let mut asked = false;
    while ended < 3 {
        let ev = tokio::time::timeout(Duration::from_secs(20), rx.recv())
            .await
            .expect("the session settled")
            .expect("the session lives");
        let desc = describe(&ev);
        if matches!(ev, AgentEvent::TurnStarted) {
            started += 1;
            // The second turn is nobody's prompt: the user asks for one
            // waiting message while it runs.
            if started == 2 && !asked {
                asked = true;
                let now = session.follow_up("/now".into(), Followup::Queue);
                assert!(session.interrupt_and_send(now.id));
            }
        }
        if let Some(d) = desc {
            if d == "turn_ended" {
                ended += 1;
            }
            events.push(d);
        }
    }
    assert!(asked, "{events:?}");
    assert!(
        !events.iter().any(|e| e.starts_with("dropped")),
        "{events:?}"
    );
    assert_eq!(
        events.iter().filter(|e| e.starts_with("dequeued")).count(),
        1,
        "{events:?}"
    );
    assert!(events.contains(&"dequeued:/now".to_string()), "{events:?}");
    assert!(
        events.contains(&"text:reply:/now".to_string()),
        "{events:?}"
    );
    assert!(dir.path().join("interrupted.txt").exists());
}

/// Runs `first`, waits `pause`, runs "after" and a last "again" on a fake
/// `claude`; the events of each turn, without the turn markers.
async fn prompts_around_its_own_turn(first: &str, pause: u64) -> Vec<Vec<String>> {
    prompts_around_its_own_turn_on(FAKE_CLAUDE_BACKGROUND, first, pause).await
}

async fn prompts_around_its_own_turn_on(script: &str, first: &str, pause: u64) -> Vec<Vec<String>> {
    let dir = TempDir::new();
    let mut agent = fake_claude(&dir, script);
    let mut turns = Vec::new();
    for (prompt, wait) in [(first, pause), ("after", 1500), ("again", 0)] {
        let (tx, mut rx) = mpsc::unbounded_channel();
        assert!(agent.run_turn(prompt, &tx, &CancellationToken::new()).await);
        drop(tx);
        let mut events = Vec::new();
        while let Some(ev) = rx.recv().await {
            events.extend(describe(&ev));
        }
        assert_eq!(events.first().unwrap(), "turn_started");
        assert_eq!(events.pop().unwrap(), "turn_ended");
        events.remove(0);
        turns.push(events);
        tokio::time::sleep(Duration::from_millis(wait)).await;
    }
    turns
}

#[tokio::test]
async fn a_prompt_during_a_turn_claude_code_started_ends_at_its_own_result() {
    // "late" runs a turn of its own for a second; "after" is written during
    // it, and Claude Code answers it in a turn after that one: the first
    // `result` is not its.
    let turns = prompts_around_its_own_turn("late", 600).await;
    assert_eq!(turns[0], ["text:late started"]);
    assert_eq!(turns[1], ["text:late work", "text:reply:after"]);
    assert_eq!(turns[2], ["text:reply:again"]);
}

#[tokio::test]
async fn a_prompt_folded_into_a_turn_claude_code_started_ends_at_the_one_result() {
    // "fold": the prompt joins the running turn, which ends once.
    let turns = prompts_around_its_own_turn("fold", 600).await;
    assert_eq!(turns[1], ["text:fold work", "text:folded:after"]);
    // Nothing is left over to end the next turn early.
    assert_eq!(turns[2], ["text:reply:again"]);
}

#[tokio::test]
async fn a_prompt_after_a_task_ended_but_before_its_turn_started_waits_for_it() {
    // The notification is read, the turn's `init` not yet written.
    let turns = prompts_around_its_own_turn("soon", 300).await;
    assert_eq!(turns[1], ["text:soon work", "text:reply:after"]);
    assert_eq!(turns[2], ["text:reply:again"]);
}

#[tokio::test]
async fn an_older_cli_without_result_uuids_is_told_by_the_echo() {
    let script = old_fake();
    let turns = prompts_around_its_own_turn_on(&script, "late", 600).await;
    assert_eq!(turns[1], ["text:late work", "text:reply:after"]);
    assert_eq!(turns[2], ["text:reply:again"]);
    let turns = prompts_around_its_own_turn_on(&script, "soon", 300).await;
    assert_eq!(turns[1], ["text:soon work", "text:reply:after"]);
}

#[tokio::test]
async fn results_name_the_prompts_they_answer_even_after_a_long_silence() {
    // Claude Code runs a turn of its own, stays quiet (say, compacting)
    // for longer than any guess, then starts the prompt's turn.
    let dir = TempDir::new();
    let mut agent = fake_claude(&dir, FAKE_CLAUDE_BACKGROUND);
    let (tx, mut rx) = mpsc::unbounded_channel();
    assert!(
        agent
            .run_turn("stall", &tx, &CancellationToken::new())
            .await
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    // Its turn starts 4 s after the task ended, the prompt waits for it.
    assert!(
        agent
            .run_turn("after", &tx, &CancellationToken::new())
            .await
    );
    drop(tx);
    let mut events = Vec::new();
    while let Some(ev) = rx.recv().await {
        events.extend(describe(&ev));
    }
    assert_eq!(
        events,
        [
            "turn_started",
            "text:stall started",
            "turn_ended",
            "turn_started",
            "text:stall work",
            "text:reply:after",
            "turn_ended",
        ]
    );
}

#[tokio::test]
async fn a_prompt_claude_code_never_echoes_still_ends() {
    let dir = TempDir::new();
    let mut agent = fake_claude(&dir, FAKE_CLAUDE_BACKGROUND);
    for (prompt, want) in [
        ("hello", "text:reply:hello"),
        // A local command: no echo, though earlier prompts were echoed.
        ("quiet", "text:quiet answer"),
        ("again", "text:reply:again"),
    ] {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let ok = tokio::time::timeout(
            Duration::from_secs(15),
            agent.run_turn(prompt, &tx, &CancellationToken::new()),
        )
        .await
        .unwrap_or_else(|_| panic!("{prompt}: the turn hangs"));
        assert!(ok);
        drop(tx);
        let mut events = Vec::new();
        while let Some(ev) = rx.recv().await {
            events.extend(describe(&ev));
        }
        assert_eq!(events, ["turn_started", want, "turn_ended"], "{prompt}");
    }
}

#[tokio::test]
async fn cancelling_a_queued_prompt_takes_it_back() {
    cancelling_a_queued_prompt_takes_it_back_on(FAKE_CLAUDE_BACKGROUND).await;
}

#[tokio::test]
async fn cancelling_a_queued_prompt_on_an_older_cli_takes_it_back() {
    cancelling_a_queued_prompt_takes_it_back_on(&old_fake()).await;
}

#[tokio::test]
async fn cancelling_a_prompt_taken_back_with_no_turn_running_ends_at_once() {
    let dir = TempDir::new();
    let mut agent = fake_claude(&dir, FAKE_CLAUDE_BACKGROUND);
    let (tx, mut rx) = mpsc::unbounded_channel();
    assert!(
        agent
            .run_turn("stall", &tx, &CancellationToken::new())
            .await
    );
    // The task ended but its turn does not start for 4 s: the prompt waits
    // for it, and no `result` comes for the cancelled prompt.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let cancel = CancellationToken::new();
    let later = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        later.cancel();
    });
    let start = std::time::Instant::now();
    assert!(!agent.run_turn("victim", &tx, &cancel).await);
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "waited {:?}",
        start.elapsed()
    );
    // The same process goes on.
    tokio::time::sleep(Duration::from_millis(4500)).await;
    assert!(
        agent
            .run_turn("again", &tx, &CancellationToken::new())
            .await
    );
    drop(tx);
    let mut events = Vec::new();
    while let Some(ev) = rx.recv().await {
        events.extend(describe(&ev));
    }
    assert!(
        events.contains(&"text:reply:again".to_string()),
        "{events:?}"
    );
    assert!(
        !events.contains(&"text:reply:victim".to_string()),
        "{events:?}"
    );
    let starts = std::fs::read_to_string(dir.path().join("starts.txt")).unwrap();
    assert_eq!(starts.lines().count(), 1, "claude was killed");
}

#[tokio::test]
async fn a_queued_message_taken_back_by_a_stop_says_so() {
    let dir = TempDir::new();
    let agent = fake_claude(&dir, FAKE_CLAUDE_BACKGROUND);
    let (session, mut rx) = SessionHandle::spawn(&tokio::runtime::Handle::current(), agent);
    session.send(Command::Prompt("stall".into()));
    allowed_events(&mut rx, 1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    session.follow_up("victim".into(), Followup::Queue);
    let why = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match rx.recv().await.unwrap() {
                AgentEvent::FollowupSent { .. } => {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    // Claude Code has it: it isn't one that wasn't sent.
                    let sent = std::fs::read_to_string(dir.path().join("queued.txt"));
                    assert!(sent.unwrap().contains("victim"));
                    session.cancel();
                }
                AgentEvent::FollowupUnfinished { why, .. } => return why,
                _ => {}
            }
        }
    });
    assert_eq!(why.await.unwrap(), Unfinished::Stopped);
}

async fn cancelling_a_queued_prompt_takes_it_back_on(script: &str) {
    let dir = TempDir::new();
    let mut agent = fake_claude(&dir, script);
    let (tx, _rx) = mpsc::unbounded_channel();
    assert!(agent.run_turn("late", &tx, &CancellationToken::new()).await);
    // Its own turn runs from 0.2 s to 1.2 s; the prompt waits behind it
    // and is cancelled before Claude Code takes it up.
    tokio::time::sleep(Duration::from_millis(600)).await;
    let cancel = CancellationToken::new();
    let later = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        later.cancel();
    });
    assert!(!agent.run_turn("victim", &tx, &cancel).await);
    drop(tx);
    // An older CLI is asked with cancel_async_message, which the fake records.
    assert_eq!(
        dir.path().join("cancelled.txt").exists(),
        script.contains("MODERN = False")
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    // It does not run afterwards: the next prompt's turn has its own answer.
    let (tx, mut rx) = mpsc::unbounded_channel();
    assert!(
        agent
            .run_turn("again", &tx, &CancellationToken::new())
            .await
    );
    drop(tx);
    let mut events = Vec::new();
    while let Some(ev) = rx.recv().await {
        events.extend(describe(&ev));
    }
    assert_eq!(events, ["turn_started", "text:reply:again", "turn_ended"]);
}

#[tokio::test]
async fn waiters_are_woken_when_a_task_ends_without_a_turn() {
    let dir = TempDir::new();
    let agent = fake_claude(&dir, FAKE_CLAUDE_BACKGROUND);
    let (session, mut rx) = SessionHandle::spawn(&tokio::runtime::Handle::current(), agent);
    session.send(Command::Prompt("kill".into()));
    allowed_events(&mut rx, 1).await;
    let mut changes = session.background_changes();
    assert!(session.background_busy());
    // It is killed half a second later and no turn follows: `-p` must hear
    // that it can stop waiting.
    tokio::time::timeout(Duration::from_secs(5), async {
        while session.background_busy() {
            changes.changed().await.unwrap();
        }
    })
    .await
    .expect("nobody was woken");
    assert!(quiet(&mut rx));
}

#[tokio::test]
async fn a_model_change_waits_for_the_tasks_and_says_so() {
    let dir = TempDir::new();
    let agent = fake_claude(&dir, FAKE_CLAUDE_BACKGROUND);
    let (session, mut rx) = SessionHandle::spawn(&tokio::runtime::Handle::current(), agent);
    session.send(Command::Prompt("start".into()));
    // The turn, and the one Claude Code starts when the task ends.
    let first = allowed_events(&mut rx, 1).await;
    assert_eq!(first.last().unwrap(), "turn_ended");
    let (reply, current) = tokio::sync::oneshot::channel();
    session.send(Command::Current(reply));
    let (_, mut provider) = current.await.unwrap();
    provider.model = "sonnet".into();
    session.send(Command::SetProvider(provider));
    session.send(Command::Prompt("next".into()));
    let events = allowed_events(&mut rx, 2).await;
    assert!(
        events
            .iter()
            .any(|e| e.starts_with("notice:The model or effort change applies")),
        "{events:?}"
    );
    let starts = || std::fs::read_to_string(dir.path().join("starts.txt")).unwrap();
    assert_eq!(starts().lines().count(), 1, "restarted under its task");
    // The task is over: the next prompt switches, without another notice.
    session.send(Command::Prompt("again".into()));
    let events = allowed_events(&mut rx, 1).await;
    assert_eq!(events, ["turn_started", "text:reply:again", "turn_ended"]);
    assert_eq!(starts().lines().count(), 2);
}

#[tokio::test]
async fn a_request_between_turns_reaches_the_user_without_a_turn() {
    let dir = TempDir::new();
    let agent = fake_claude(&dir, FAKE_CLAUDE_BACKGROUND);
    let (session, mut rx) = SessionHandle::spawn(&tokio::runtime::Handle::current(), agent);
    session.send(Command::Prompt("ask".into()));
    let mut events = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(ev) = rx.recv().await {
            if let AgentEvent::PermissionRequest { reply, .. } = ev {
                events.push("ask".to_string());
                reply.send(Decision::Allow).unwrap();
                break;
            }
            events.extend(describe(&ev));
        }
    })
    .await
    .expect("no permission request");
    // Only the prompt's own turn came before it.
    assert_eq!(
        events,
        ["turn_started", "text:ask started", "turn_ended", "ask"]
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        while !dir.path().join("perm.txt").exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("not answered");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("perm.txt")).unwrap(),
        "allow"
    );
    session.idle().await;
    assert!(quiet(&mut rx));
}

#[tokio::test]
async fn cancel_interrupts_a_turn_claude_code_started() {
    let dir = TempDir::new();
    let agent = fake_claude(&dir, FAKE_CLAUDE_BACKGROUND);
    let (session, mut rx) = SessionHandle::spawn(&tokio::runtime::Handle::current(), agent);
    session.send(Command::Prompt("start".into()));
    allowed_events(&mut rx, 2).await;
    session.send(Command::Prompt("late".into()));
    allowed_events(&mut rx, 1).await;
    // "late" starts a turn of its own that ends after a second: cancel it.
    tokio::time::sleep(Duration::from_millis(400)).await;
    session.cancel();
    let events = allowed_events(&mut rx, 1).await;
    assert_eq!(events[0], "turn_started", "{events:?}");
    assert_eq!(events.last().unwrap(), "turn_ended", "{events:?}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("interrupted.txt")).unwrap(),
        "yes"
    );
}

#[tokio::test]
async fn stopping_a_claude_code_task_asks_the_process() {
    let dir = TempDir::new();
    let agent = fake_claude(&dir, FAKE_CLAUDE_BACKGROUND);
    let (session, mut rx) = SessionHandle::spawn(&tokio::runtime::Handle::current(), agent);
    session.send(Command::Prompt("start".into()));
    // The first turn is over; the task ends half a second later.
    let first = allowed_events(&mut rx, 1).await;
    assert_eq!(first.last().unwrap(), "turn_ended");
    let tasks = session.tasks();
    assert_eq!(tasks.len(), 1, "{tasks:?}");
    assert!(tasks[0].running);
    // The session must be kept alive for the task (the app asks before
    // leaving, `-p` waits).
    assert!(session.background_busy());
    assert!(session.stop_task("b1"));
    assert!(!session.stop_task("nope"));
    tokio::time::timeout(Duration::from_secs(5), async {
        while !dir.path().join("stopped.txt").exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("stop_task was not sent");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("stopped.txt")).unwrap(),
        "b1"
    );
}

/// Starts "work" on the fake `claude` and waits until its turn runs, past
/// the start of its background agent.
async fn working_turn(dir: &TempDir) -> (SessionHandle, mpsc::UnboundedReceiver<AgentEvent>) {
    let agent = fake_claude(dir, FAKE_CLAUDE_BACKGROUND);
    let (session, mut rx) = SessionHandle::spawn(&tokio::runtime::Handle::current(), agent);
    session.send(Command::Prompt("work".into()));
    tokio::time::timeout(Duration::from_secs(20), async {
        while session.stop_ends().is_empty() {
            let _ = rx.recv().await;
        }
    })
    .await
    .expect("the background agent started");
    (session, rx)
}

/// How the background agent "a1" of "work" ended, once it did.
async fn spike_status(session: &SessionHandle) -> String {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(t) = session.tasks().into_iter().find(|t| t.id == "a1")
                && !t.running
            {
                return t.status;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the background agent ended")
}

/// A message sent while a Claude Code turn runs joins it (#299): no
/// interrupt, which would kill the session's background agents too.
#[tokio::test]
async fn a_guide_joins_a_claude_code_turn_and_spares_its_background_agents() {
    let dir = TempDir::new();
    let (session, mut rx) = working_turn(&dir).await;
    // Only the background agent: the foreground command ends with the turn.
    let ending = session.stop_ends();
    assert_eq!(
        ending.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
        ["a1"]
    );
    session.follow_up("steer".into(), Followup::Guide);
    let events = allowed_events(&mut rx, 2).await;
    let at = |e: &str| {
        events
            .iter()
            .position(|x| x == e)
            .unwrap_or_else(|| panic!("no {e}: {events:#?}"))
    };
    assert!(at("guided:steer") < at("text:folded:steer"), "{events:#?}");
    assert!(
        at("text:folded:steer") < at("text:work done"),
        "{events:#?}"
    );
    // The one result ended the turn, the agent's own turn came after it.
    assert!(at("text:work done") < at("turn_ended"), "{events:#?}");
    assert!(at("turn_ended") < at("text:spike done"), "{events:#?}");
    assert!(!dir.path().join("interrupted.txt").exists());
    assert_eq!(spike_status(&session).await, "completed");
}

/// `interrupt_and_send` in a Claude Code turn interrupts it and sends the
/// new message immediately, just like every other engine.
#[tokio::test]
async fn interrupt_and_send_interrupts_a_claude_code_turn_and_sends_immediately() {
    let dir = TempDir::new();
    let (session, mut rx) = working_turn(&dir).await;
    let now = session.follow_up("now".into(), Followup::Queue);
    assert!(session.interrupt_and_send(now.id));
    let events = allowed_events(&mut rx, 2).await;
    assert!(events.contains(&"dequeued:now".to_string()), "{events:#?}");
    assert!(
        events.contains(&"text:reply:now".to_string()),
        "{events:#?}"
    );
    assert!(
        !events.iter().any(|e| e.starts_with("dropped")),
        "{events:#?}"
    );
    assert!(dir.path().join("interrupted.txt").exists());
}

/// A prompt sent between turns starts a turn without interrupting, so
/// Claude Code's background agents live on.
#[tokio::test]
async fn a_prompt_between_turns_spares_claude_codes_background_agents() {
    let dir = TempDir::new();
    let (session, mut rx) = working_turn(&dir).await;
    // Let the first turn finish naturally while the background agent runs.
    let _ = allowed_events(&mut rx, 1).await;
    assert_eq!(session.stop_ends().len(), 1);
    session.send(Command::Prompt("next".into()));
    let events = allowed_events(&mut rx, 2).await;
    assert!(
        events.contains(&"text:reply:next".to_string()),
        "{events:#?}"
    );
    assert!(
        events.contains(&"text:spike done".to_string()),
        "{events:#?}"
    );
    assert!(!dir.path().join("interrupted.txt").exists());
    assert_eq!(spike_status(&session).await, "completed");
}

/// A stop does interrupt, and Claude Code's interrupt kills its background
/// agents: the stop says so.
#[tokio::test]
async fn stopping_a_claude_code_turn_says_it_ends_the_background_agents() {
    let dir = TempDir::new();
    let (session, mut rx) = working_turn(&dir).await;
    session.cancel();
    let events = allowed_events(&mut rx, 1).await;
    assert!(
        events.contains(
            &"notice:Stopping Claude Code also ends its 1 background task: \"spike\".".to_string()
        ),
        "{events:#?}"
    );
    assert!(dir.path().join("interrupted.txt").exists());
    assert_eq!(spike_status(&session).await, "stopped");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("killed.txt")).unwrap(),
        "a1"
    );
    assert!(session.stop_ends().is_empty());
}

/// Receives events until `n` turns ended.
async fn raw_events(rx: &mut mpsc::UnboundedReceiver<AgentEvent>, n: usize) -> Vec<AgentEvent> {
    let mut events = Vec::new();
    let mut ended = 0;
    tokio::time::timeout(Duration::from_secs(20), async {
        while let Some(ev) = rx.recv().await {
            let end = matches!(ev, AgentEvent::TurnEnded);
            events.push(ev);
            if end {
                ended += 1;
                if ended == n {
                    return;
                }
            }
        }
    })
    .await
    .expect("the turns end");
    events
}

#[tokio::test]
async fn task_changes_signal_starts_and_ends() {
    let dir = TempDir::new();
    let mock = MockProvider::start(vec![
        o_reply_calls(&[(
            "p1",
            "bash",
            r#"{"command": "echo hi; sleep 0.4", "run_in_background": true}"#,
        )]),
        o_reply_text("Started."),
        o_reply_text("Done."),
    ])
    .await;
    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Bypass);
    let (session, mut rx) = SessionHandle::spawn(&tokio::runtime::Handle::current(), agent);
    let mut changes = session.tasks_changes();
    assert!(!changes.has_changed().unwrap());
    session.send(Command::Prompt("go".into()));
    // The shell starting is a change.
    tokio::time::timeout(Duration::from_secs(10), changes.changed())
        .await
        .expect("a change")
        .unwrap();
    let tasks = session.tasks();
    assert_eq!(tasks.len(), 1);
    assert!(tasks[0].output.is_empty(), "lists carry no output");
    // Its end too, and the output is read apart.
    tokio::time::timeout(Duration::from_secs(10), async {
        while session.tasks().iter().any(|t| t.running) {
            changes.changed().await.unwrap();
        }
    })
    .await
    .expect("its end is signalled");
    assert_eq!(session.task_output(&tasks[0].id).as_deref(), Some("hi\n"));
    assert_eq!(session.task_output("nope"), None);
    let _ = raw_events(&mut rx, 2).await;
}

/// A `claude` stand-in that changes a file on every prompt and logs the
/// prompts it got.
const FAKE_CLAUDE_EDITS: &str = r#"#!/usr/bin/env python3
import json, sys
def out(o):
    sys.stdout.write(json.dumps(o) + "\n"); sys.stdout.flush()
turns = 0
for line in sys.stdin:
    m = json.loads(line)
    if m["type"] == "control_request":
        out({"type": "control_response", "response": {"subtype": "success", "request_id": m["request_id"], "response": {}}})
        continue
    if m["type"] != "user":
        continue
    turns += 1
    content = m["message"]["content"]
    text = content if isinstance(content, str) else " ".join(b.get("text", "") for b in content)
    open("prompts.log", "a").write(json.dumps(text) + "\n")
    open("work.txt", "w").write("attempt %d" % turns)
    out({"type": "system", "subtype": "init", "session_id": "cc-1"})
    out({"type": "assistant", "parent_tool_use_id": None, "message": {"content": [{"type": "text", "text": "edited %d" % turns}], "usage": {"input_tokens": 10}}})
    out({"type": "result", "subtype": "success", "is_error": False, "result": "done", "usage": {"input_tokens": 10, "output_tokens": 5}})
"#;

#[tokio::test]
async fn claude_code_turns_run_the_project_checks_too() {
    let dir = TempDir::new();
    let ok = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(dir.path())
        .status()
        .unwrap()
        .success();
    assert!(ok);
    let agent = fake_claude(&dir, FAKE_CLAUDE_EDITS).with_hooks(Hooks::from_hooks(vec![hook(
        HookEvent::Check,
        None,
        "echo 'still broken'; exit 1",
    )]));
    let (agent, events) = run_turn(agent, "fix it", no_permissions).await;
    let rounds: Vec<&String> = events
        .iter()
        .filter(|e| e.starts_with("notice:Checks failed") || e.starts_with("failed:"))
        .collect();
    assert_eq!(rounds.len(), 3, "{events:#?}");
    assert!(rounds[2].starts_with("failed:The project's checks still fail after 3 rounds"));
    assert_eq!(events.last().unwrap(), "turn_ended");
    // The prompt, then the failures of rounds 1 and 2.
    let prompts = std::fs::read_to_string(dir.path().join("prompts.log")).unwrap();
    let prompts: Vec<&str> = prompts.lines().collect();
    assert_eq!(prompts.len(), 3, "{prompts:?}");
    assert!(prompts[0].contains("fix it"));
    assert!(prompts[1].contains("round 1 of 3") && prompts[1].contains("still broken"));
    assert!(prompts[2].contains("round 2 of 3"));
    // The failures are in the history, hidden from the transcript.
    assert!(agent.history.iter().any(|m| m.content.iter().any(
        |b| matches!(b, Block::Text { text } if text.contains("round 2 of 3") && session::is_hidden(text))
    )));
    // Claude hears that they still fail with the next prompt.
    let (_, _) = run_turn(agent, "what now", no_permissions).await;
    let prompts = std::fs::read_to_string(dir.path().join("prompts.log")).unwrap();
    let next = prompts.lines().nth(3).unwrap();
    assert!(
        next.contains("what now") && next.contains("checks still failed after 3 rounds"),
        "{next}"
    );
}

/// A repository whose `main` agentex just brought up to date from origin,
/// as `keep_current` records it for the agent's next turn.
fn branch_updated_from_main(dir: &Path) {
    let git = |args: &[&str]| {
        let ok = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"])
            .arg(dir)
            .args(args)
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["commit", "-q", "--allow-empty", "-m", "first"]);
    git(&[
        "config",
        "branch.main.agentex-main",
        "merged 0123456789abcdef fedcba9876543210",
    ]);
}

#[tokio::test]
async fn an_update_from_main_reaches_the_model_once() {
    let dir = TempDir::new();
    branch_updated_from_main(dir.path());
    let mock = MockProvider::start(vec![text_reply("ok"), text_reply("ok again")]).await;
    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Bypass);
    let (agent, _) = run_turn(agent, "go on", no_permissions).await;
    let first = user_texts(&mock, 0);
    assert!(
        first
            .iter()
            .any(|t| t.contains("agentex merged origin/main (01234567)") && t.contains("checks")),
        "{first:?}"
    );
    let (_, _) = run_turn(agent, "and then", no_permissions).await;
    let second = user_texts(&mock, 1);
    let told = |texts: &[String]| {
        texts
            .iter()
            .filter(|t| t.contains("agentex merged"))
            .count()
    };
    assert_eq!(told(&second), 1, "only the first prompt carries it");
}

#[tokio::test]
async fn claude_code_hears_of_an_update_from_main_too() {
    let dir = TempDir::new();
    branch_updated_from_main(dir.path());
    let agent = fake_claude(&dir, FAKE_CLAUDE_EDITS);
    let (agent, _) = run_turn(agent, "go on", no_permissions).await;
    let (_, _) = run_turn(agent, "and then", no_permissions).await;
    let prompts = std::fs::read_to_string(dir.path().join("prompts.log")).unwrap();
    let prompts: Vec<&str> = prompts.lines().collect();
    assert_eq!(prompts.len(), 2, "{prompts:?}");
    assert!(
        prompts[0].contains("go on") && prompts[0].contains("agentex merged origin/main"),
        "{}",
        prompts[0]
    );
    assert!(!prompts[1].contains("agentex merged"), "{}", prompts[1]);
}

// Claude Code engine: Full access never asks (#276, #424): Claude Code runs in
// `default` and agentex allows everything. See `e2e/full_access.rs` too.

/// A fake `claude` that runs one Bash call per prompt, asking first outside
/// bypassPermissions; the call's output says the mode it ran in.
fn mode_claude(dir: &TempDir, mode: Mode) -> Agent {
    let mut agent = fake_claude(dir, include_str!("fixtures/fake_claude.py"));
    agent.mode = mode;
    agent
}

fn allow_all(_: &str, _: &CancellationToken) -> Option<Decision> {
    Some(Decision::Allow)
}

fn asked(events: &[String]) -> bool {
    events.iter().any(|e| e.starts_with("ask:"))
}

#[tokio::test]
async fn claude_code_full_access_never_asks_even_after_a_mode_change() {
    let dir = TempDir::new();
    // Started in Full access, as a new session with that default does.
    let agent = mode_claude(&dir, Mode::Bypass);
    let (mut agent, events) = run_turn(agent, "one", allow_all).await;
    assert!(!asked(&events), "{events:?}");
    assert!(
        events.contains(&"ok:mode=default".to_string()),
        "{events:?}"
    );

    // Back to Ask mid-session: the engine asks again.
    agent.set_mode(Mode::Default);
    let (mut agent, events) = run_turn(agent, "two", allow_all).await;
    assert!(asked(&events), "{events:?}");
    assert!(
        events.contains(&"ok:mode=default".to_string()),
        "{events:?}"
    );

    // And Full access again: nothing asks.
    agent.set_mode(Mode::Bypass);
    let (_, events) = run_turn(agent, "three", allow_all).await;
    assert!(!asked(&events), "{events:?}");
    assert!(
        events.contains(&"ok:mode=default".to_string()),
        "{events:?}"
    );
}

#[tokio::test]
async fn claude_code_switch_to_full_access_from_ask_takes() {
    // The case of the issue: a session started in Ask, switched to Full
    // access. Claude Code refuses that unless started to allow it.
    let dir = TempDir::new();
    let agent = mode_claude(&dir, Mode::Default);
    let (mut agent, events) = run_turn(agent, "one", allow_all).await;
    assert!(asked(&events), "{events:?}");
    agent.set_mode(Mode::Bypass);
    let (_, events) = run_turn(agent, "two", allow_all).await;
    assert!(!asked(&events), "{events:?}");
    assert!(
        events.contains(&"ok:mode=default".to_string()),
        "{events:?}"
    );
}

#[tokio::test]
async fn native_full_access_never_asks_even_after_a_mode_change() {
    let dir = TempDir::new();
    let mock = mock_calls(&[("bash", r#"{"command":"echo hi"}"#)]).await;
    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default);
    let (mut agent, events) = run_turn(agent, "one", allow_all).await;
    assert!(asked(&events), "{events:?}");
    let mock = mock_calls(&[("bash", r#"{"command":"echo hi"}"#)]).await;
    agent.provider.base_url = mock.url.clone();
    agent.set_mode(Mode::Bypass);
    let (_, events) = run_turn(agent, "two", allow_all).await;
    assert!(!asked(&events), "{events:?}");
}

// --- Switching model mid-session (#272) ---------------------------------------

#[tokio::test]
async fn an_api_chat_switches_model_mid_session_and_keeps_the_conversation() {
    let dir = TempDir::new();
    let first = MockProvider::start(vec![o_reply_text("Noted: 42.")]).await;
    let second = MockProvider::start(vec![o_reply_text("It was 42.")]).await;
    let agent = agent(ApiKind::Openai, &first.url, dir.path(), Mode::Default);
    let (mut agent, _) = run_turn(agent, "Remember 42.", no_permissions).await;

    let mut next = agent.provider.clone();
    next.base_url = second.url.clone();
    next.model = "other-model".into();
    next.effort = Some("high".into());
    agent.set_provider(next);
    let (agent, events) = run_turn(agent, "Which number?", no_permissions).await;
    assert!(
        events.contains(&"text:It was 42.".to_string()),
        "{events:#?}"
    );

    // The second turn went to the new model, with the whole conversation.
    assert_eq!(first.requests().len(), 1);
    let reqs = second.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].body["model"], "other-model");
    let body = reqs[0].text();
    for said in ["Remember 42.", "Noted: 42.", "Which number?"] {
        assert!(body.contains(said), "{said} missing: {body}");
    }
    // The chat keeps its model and effort.
    let saved = agent.to_session();
    assert_eq!(saved.model, "other-model");
    assert_eq!(saved.effort.as_deref(), Some("high"));
    let config = agentex_core::Config::load().unwrap();
    let resumed = agentex_core::slash::resumed_provider(&config, &saved, &agent.provider);
    assert_eq!(resumed.effort.as_deref(), Some("high"));
}

/// A `claude` that logs how it was started (`starts.log`) and each prompt
/// it gets (`prompts.log`), and answers with the model it runs on.
const FAKE_CLAUDE_MODELS: &str = r#"#!/usr/bin/env python3
import json, sys
def out(o):
    sys.stdout.write(json.dumps(o) + "\n"); sys.stdout.flush()
args = sys.argv[1:]
def flag(name):
    return args[args.index(name) + 1] if name in args else None
open("starts.log", "a").write(json.dumps({"model": flag("--model"), "effort": flag("--effort"), "resume": flag("--resume")}) + "\n")
session = flag("--resume") or "cc-1"
for line in sys.stdin:
    m = json.loads(line)
    if m["type"] == "control_request":
        out({"type": "control_response", "response": {"subtype": "success", "request_id": m["request_id"], "response": {}}})
        continue
    if m["type"] != "user":
        continue
    content = m["message"]["content"]
    text = content if isinstance(content, str) else " ".join(b.get("text", "") for b in content)
    open("prompts.log", "a").write(json.dumps(text) + "\n")
    out({"type": "system", "subtype": "init", "session_id": session})
    reply = "on %s" % flag("--model")
    out({"type": "assistant", "parent_tool_use_id": None, "message": {"content": [{"type": "text", "text": reply}], "usage": {"input_tokens": 10}}})
    out({"type": "result", "subtype": "success", "is_error": False, "result": reply, "usage": {"input_tokens": 10, "output_tokens": 5}})
"#;

/// The text of the agent's last reply.
fn last_reply(agent: &Agent) -> String {
    let m = agent
        .history
        .iter()
        .rev()
        .find(|m| m.role == Role::Assistant)
        .unwrap();
    m.content
        .iter()
        .filter_map(|b| match b {
            Block::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn log_lines(dir: &TempDir, name: &str) -> Vec<Value> {
    std::fs::read_to_string(dir.path().join(name))
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[tokio::test]
async fn a_claude_code_chat_switches_model_mid_session_and_resumes_its_conversation() {
    let dir = TempDir::new();
    let agent = fake_claude(&dir, FAKE_CLAUDE_MODELS);
    let (mut agent, _) = run_turn(agent, "Remember 42.", no_permissions).await;
    assert_eq!(last_reply(&agent), "on opus");

    let mut next = agent.provider.clone();
    next.model = "sonnet".into();
    next.effort = Some("low".into());
    agent.set_provider(next);
    let (agent, _) = run_turn(agent, "Which number?", no_permissions).await;
    assert_eq!(last_reply(&agent), "on sonnet");

    // Started again on the new model, resuming Claude Code's conversation:
    // it needs no copy of it.
    let starts = log_lines(&dir, "starts.log");
    assert_eq!(starts.len(), 2, "{starts:?}");
    assert_eq!(
        starts[0],
        json!({ "model": "opus", "effort": null, "resume": null })
    );
    assert_eq!(
        starts[1],
        json!({ "model": "sonnet", "effort": "low", "resume": "cc-1" })
    );
    let prompts = log_lines(&dir, "prompts.log");
    assert_eq!(prompts[1], "Which number?");
    let saved = agent.to_session();
    assert_eq!(
        (saved.model.as_str(), saved.effort.as_deref()),
        ("sonnet", Some("low"))
    );
    assert_eq!(saved.engine_session.as_deref(), Some("cc-1"));
}

#[tokio::test]
async fn a_chat_switches_between_an_api_provider_and_claude_code_both_ways() {
    let dir = TempDir::new();
    let api =
        MockProvider::start(vec![o_reply_text("Noted: 42."), o_reply_text("Still 42.")]).await;
    let agent = agent(ApiKind::Openai, &api.url, dir.path(), Mode::Default);
    let api_provider = agent.provider.clone();
    let (mut agent, _) = run_turn(agent, "Remember 42.", no_permissions).await;

    // To Claude Code: a fresh conversation of its own, told the chat's.
    let claude = fake_claude(&dir, FAKE_CLAUDE_MODELS).provider.clone();
    agent.set_provider(claude);
    let (agent, _) = run_turn(agent, "Which number?", no_permissions).await;
    assert_eq!(last_reply(&agent), "on opus");
    let starts = log_lines(&dir, "starts.log");
    assert_eq!(starts[0]["resume"], Value::Null);
    let prompts = log_lines(&dir, "prompts.log");
    let first = prompts[0].as_str().unwrap();
    assert!(first.starts_with("Which number?"), "{first}");
    for said in ["ran on another model", "Remember 42.", "Noted: 42."] {
        assert!(first.contains(said), "{said} missing: {first}");
    }
    // Only once: Claude Code keeps it from then on.
    let (mut agent, _) = run_turn(agent, "And now?", no_permissions).await;
    let prompts = log_lines(&dir, "prompts.log");
    assert_eq!(prompts[1], "And now?");
    // The carried conversation is for Claude only, not the transcript.
    assert!(!agent.history.iter().any(|m| {
        m.content
            .iter()
            .any(|b| matches!(b, Block::Text { text } if text.contains("ran on another model")))
    }));

    // Back to the API provider: it gets Claude Code's turns from the history.
    agent.set_provider(api_provider);
    let (_agent, events) = run_turn(agent, "Sure?", no_permissions).await;
    assert!(
        events.contains(&"text:Still 42.".to_string()),
        "{events:#?}"
    );
    let body = api.requests()[1].text();
    for said in [
        "Remember 42.",
        "Which number?",
        "on opus",
        "And now?",
        "Sure?",
    ] {
        assert!(body.contains(said), "{said} missing: {body}");
    }
}

// --- Switching the mode while a turn runs ----------------------------------

/// Runs `prompt` in a session; at the first permission card it switches the
/// mode to `to` and leaves the card unanswered (any later card is denied).
/// Returns the events and whether the first card was answered for the user.
async fn switch_mode_at_first_card(agent: Agent, prompt: &str, to: Mode) -> (Vec<String>, bool) {
    let (session, mut rx) = SessionHandle::spawn(&tokio::runtime::Handle::current(), agent);
    session.send(Command::Prompt(prompt.into()));
    let mut events = Vec::new();
    let mut first: Option<tokio::sync::oneshot::Sender<Decision>> = None;
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(20), rx.recv())
            .await
            .expect("the turn ended")
            .expect("the session lives");
        let desc = describe(&ev);
        if let AgentEvent::PermissionRequest { reply, .. } = ev {
            if first.is_none() {
                first = Some(reply);
                session.send(Command::SetMode(to));
            } else {
                let _ = reply.send(Decision::Deny);
            }
        }
        if let Some(d) = desc {
            let end = d == "turn_ended";
            events.push(d);
            if end {
                break;
            }
        }
    }
    // The session's mode is the one set, once the turn is over too.
    let (tx, mode) = tokio::sync::oneshot::channel();
    session.send(Command::Current(tx));
    assert_eq!(mode.await.unwrap().0, to);
    let answered = first.is_some_and(|r| r.is_closed());
    (events, answered)
}

fn asks(events: &[String]) -> usize {
    events.iter().filter(|e| e.starts_with("ask:")).count()
}

#[tokio::test]
async fn native_switch_to_full_access_mid_turn_allows_the_open_card_and_the_rest() {
    let dir = TempDir::new();
    let mock = mock_calls(&[
        ("bash", r#"{"command":"echo one"}"#),
        ("bash", r#"{"command":"echo two"}"#),
    ])
    .await;
    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default);
    let (events, answered) = switch_mode_at_first_card(agent, "go", Mode::Bypass).await;
    assert!(answered, "{events:?}");
    assert_eq!(asks(&events), 1, "{events:?}");
    assert!(events.contains(&"ok:one\n".to_string()), "{events:?}");
    assert!(events.contains(&"ok:two\n".to_string()), "{events:?}");
}

#[tokio::test]
async fn native_switch_to_accept_edits_mid_turn_allows_an_open_edit_card_only() {
    let dir = TempDir::new();
    let mock = mock_calls(&[
        ("write", r#"{"path":"a.txt","content":"hi\n"}"#),
        ("bash", r#"{"command":"echo two"}"#),
    ])
    .await;
    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default);
    let (events, answered) = switch_mode_at_first_card(agent, "go", Mode::AcceptEdits).await;
    assert!(answered, "{events:?}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "hi\n"
    );
    // Accept edits still asks about a command (denied here).
    assert_eq!(asks(&events), 2, "{events:?}");
    assert!(!events.contains(&"ok:two\n".to_string()), "{events:?}");
}

#[tokio::test]
async fn native_switch_to_accept_edits_mid_turn_leaves_a_command_card_waiting() {
    let dir = TempDir::new();
    let mock = mock_calls(&[("bash", r#"{"command":"echo one"}"#)]).await;
    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default);
    let (session, mut rx) = SessionHandle::spawn(&tokio::runtime::Handle::current(), agent);
    session.send(Command::Prompt("go".into()));
    let reply = loop {
        let ev = tokio::time::timeout(Duration::from_secs(20), rx.recv())
            .await
            .expect("a card")
            .expect("the session lives");
        if let AgentEvent::PermissionRequest { reply, .. } = ev {
            break reply;
        }
    };
    session.send(Command::SetMode(Mode::AcceptEdits));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!reply.is_closed(), "a command still needs the user");
    reply.send(Decision::Allow).unwrap();
}

#[tokio::test]
async fn claude_code_switch_to_full_access_mid_turn_takes_at_once() {
    let dir = TempDir::new();
    let agent = mode_claude(&dir, Mode::Default);
    let (events, answered) = switch_mode_at_first_card(agent, "twice", Mode::Bypass).await;
    assert!(answered, "{events:?}");
    // The open card was the only one: the next call was allowed without
    // one.
    assert_eq!(asks(&events), 1, "{events:?}");
    assert_eq!(
        events.iter().filter(|e| *e == "ok:mode=default").count(),
        2,
        "{events:?}"
    );
}

// --- The local chat can't change files (#285) ----------------------------------

/// `dir` as a project's main checkout: a git repository with one commit.
fn main_checkout(dir: &Path) {
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["commit", "-q", "--allow-empty", "-m", "first"],
    ] {
        let ok = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"])
            .arg(dir)
            .args(args)
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    }
}

const LOCAL_REFUSED: &str = "error:Refused: this is the project's local checkout";

#[tokio::test]
async fn the_local_chat_runs_commands_and_refuses_edits() {
    let dir = TempDir::new();
    main_checkout(dir.path());
    let calls = [
        ("write", r#"{"path": "new.txt", "content": "x"}"#),
        (
            "bash",
            r#"{"command": "git status --short 2>/dev/null && git log -1"}"#,
        ),
        (
            "bash",
            r#"{"command": "git show HEAD --format=%s | nl -ba | sed -n '1,5p'"}"#,
        ),
        ("bash", r#"{"command": "echo x > made.txt"}"#),
    ];
    let mock = mock_calls(&calls).await;
    let a = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Bypass);
    assert!(a.local_read_only());
    let (_, events) = run_turn(a, "go", no_permissions).await;
    assert!(
        events.iter().any(|e| e.starts_with(LOCAL_REFUSED)),
        "{events:#?}"
    );
    assert!(!dir.path().join("new.txt").exists());
    // Commands run without asking, whether or not they only read (#325).
    assert!(!asked(&events), "{events:#?}");
    assert!(dir.path().join("made.txt").exists());
    assert_eq!(
        events.iter().filter(|e| e.starts_with("error:")).count(),
        1,
        "{events:#?}"
    );

    // A destructive one asks, but in Full access (#424).
    for mode in [Mode::Default, Mode::Bypass] {
        std::fs::write(dir.path().join("made.txt"), "x").unwrap();
        let clean = mock_calls(&[("bash", r#"{"command": "git clean -fd"}"#)]).await;
        let a = agent(ApiKind::Openai, &clean.url, dir.path(), mode);
        let (_, events) = run_turn(a, "go", allow_all).await;
        assert_eq!(asked(&events), mode != Mode::Bypass, "{events:#?}");
        assert!(!dir.path().join("made.txt").exists(), "{events:#?}");
    }

    // The project's own config file can't turn it off: a repository could
    // commit it.
    let project = permissions::project_file(dir.path());
    std::fs::create_dir_all(project.parent().unwrap()).unwrap();
    std::fs::write(&project, "[permissions]\nlocal_edits = true\n").unwrap();
    let loaded = Permissions::load(dir.path()).unwrap();
    assert!(!loaded.local_edits);
    let a = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Bypass).with_permissions(loaded);
    assert!(a.local_read_only());

    // The user's setting for the project does, for its worktrees too.
    let user = permissions::user_file();
    permissions::set_local_edits(&user, dir.path(), true).unwrap();
    let wt = dir.path().join("wt");
    let ok = std::process::Command::new("git")
        .arg("-C")
        .arg(dir.path())
        .args(["worktree", "add", "-q", "-b", "wt"])
        .arg(&wt)
        .status()
        .unwrap()
        .success();
    assert!(ok);
    assert!(Permissions::load(&wt).unwrap().local_edits);
    let loaded = Permissions::load(dir.path()).unwrap();
    permissions::set_local_edits(&user, dir.path(), false).unwrap();
    assert!(loaded.local_edits);
    let mock = mock_calls(&calls[..1]).await;
    let a = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Bypass).with_permissions(loaded);
    assert!(!a.local_read_only());
    let (_, events) = run_turn(a, "go", no_permissions).await;
    assert!(dir.path().join("new.txt").exists(), "{events:#?}");
}

/// Project chat's model hears how much of each subscription is used with the
/// user's messages, only when it changed, and never through the tool's
/// description, which would undo the prompt cache.
#[tokio::test]
async fn the_local_chat_hears_of_usage_when_it_changes() {
    use agentex_core::usage::{Board, Span, Subscription, Window, now};
    let dir = TempDir::new();
    main_checkout(dir.path());
    let said = || {
        Reply::Sse(openai(
            [vec![o_text("ok")], o_finish("stop", 10, 1)].concat(),
        ))
    };
    let mock = MockProvider::start(vec![said(), said(), said()]).await;
    let claude = Subscription {
        api: ApiKind::ClaudeCode,
        program: "claude".into(),
    };
    let board = Board::default();
    let used = |used: f64| {
        let w = Window::new(None, Span::FiveHour, used, Some(now() + 3600));
        board.finish_read(&claude, Ok(Some(vec![w])), now());
    };
    used(40.);
    let mut a =
        agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default).with_usage(board.clone());
    for (prompt, percent) in [("a", 40.), ("b", 40.), ("c", 100.)] {
        if percent == 100. {
            used(percent);
        }
        (a, _) = run_turn(a, prompt, no_permissions).await;
    }
    let requests = mock.requests();
    let notes = |ix: usize| {
        let sent = requests[ix].text();
        let of = |s: &str| sent.matches(s).count();
        (
            of("Subscription usage of the models"),
            // More than once in a note when the default model is on it too,
            // which depends on the API keys in the environment.
            of("5-hour limit: 40% used") > 0,
            of("5-hour limit: 100% used") > 0,
        )
    };
    assert_eq!(
        [notes(0), notes(1), notes(2)],
        [(1, true, false), (1, true, false), (2, true, true)]
    );
    assert_eq!(requests[0].body["tools"], requests[2].body["tools"]);
}

#[tokio::test]
async fn only_the_local_chat_hands_issues_to_a_worktree_chat() {
    let dir = TempDir::new();
    main_checkout(dir.path());
    let call = [(
        "start_worktree",
        r#"{"issue": 12, "prompt": "Fix the login bug (#12)"}"#,
    )];
    let mock = mock_calls(&call).await;
    let a = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default);
    let (_, events) = run_turn(a, "Execute the plan for #12", no_permissions).await;
    let offered = |body: &Value| {
        body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["function"]["name"] == "start_worktree" || t["name"] == "start_worktree")
    };
    assert!(offered(&mock.requests()[0].body));
    // The tool lists the models it may choose from, and the chat's rules
    // send it there.
    let sent = mock.requests()[0].text();
    // Check what reaches the provider. The mock supplies the call itself,
    // so this cannot measure how well a model selects relevant context.
    assert!(sent.contains("Give the goal in one line"), "{sent}");
    assert!(sent.contains("current decisions and why"), "{sent}");
    assert!(sent.contains("`claude-code/opus`"), "{sent}");
    assert_eq!(
        sent.matches("Choose what they left open yourself").count(),
        2,
        "{sent}"
    );
    // Run without asking; the UI's answer is the result.
    assert!(!asked(&events), "{events:#?}");
    assert!(
        events.contains(&"call:start_worktree:#12".to_string()),
        "{events:#?}"
    );
    // The prompt is sent as written.
    assert!(
        events.contains(&"start_worktree:#12:Fix the login bug (#12)".to_string()),
        "{events:#?}"
    );
    let result = events.iter().find(|e| e.starts_with("ok:{")).unwrap();
    let started =
        agentex_core::start_worktree::parse_result(result.strip_prefix("ok:").unwrap()).unwrap();
    assert_eq!((started.issue, started.branch.as_str()), (12, "issue-12"));

    // Outside the local chat it isn't offered, and a call is refused.
    let other = TempDir::new();
    let mock = mock_calls(&call).await;
    let a = agent(ApiKind::Openai, &mock.url, other.path(), Mode::Bypass);
    let (_, events) = run_turn(a, "Execute the plan for #12", no_permissions).await;
    assert!(!offered(&mock.requests()[0].body));
    assert!(
        !events.iter().any(|e| e.starts_with("start_worktree:")),
        "{events:#?}"
    );
    assert!(
        events
            .iter()
            .any(|e| e.starts_with("error:") && e.contains("start_worktree only runs")),
        "{events:#?}"
    );
}

#[tokio::test]
async fn project_chat_distinguishes_plan_approval_from_executing_two_handoffs() {
    let dir = TempDir::new();
    main_checkout(dir.path());
    // Script the model's decisions. Check what the engine tells it before
    // and after plan approval, then exercise two calls in successive replies.
    let mock = MockProvider::start(vec![
        o_reply_calls(&[(
            "p",
            "exit_plan_mode",
            r#"{"plan":"Export CSV and print reports independently"}"#,
        )]),
        o_reply_text("Plan recorded."),
        o_reply_text("Updated the plan to use filtered results."),
        o_reply_text("Design confirmed."),
        o_reply_calls(&[(
            "a",
            "start_worktree",
            r#"{"issue":12,"prompt":"Export filtered CSV"}"#,
        )]),
        o_reply_calls(&[(
            "b",
            "start_worktree",
            r#"{"issue":14,"prompt":"Print reports"}"#,
        )]),
        o_reply_text("Both started."),
    ])
    .await;
    let mut a = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default);
    a.set_mode(Mode::Plan);
    let (a, events) = run_turn(a, "Discuss #12 and #14", |ev, _| {
        ev.starts_with("plan:").then_some(Decision::Allow)
    })
    .await;
    assert!(
        events
            .iter()
            .any(|e| e.contains("Wait for an explicit execution request")),
        "{events:?}"
    );
    let initial = mock.requests()[0].text();
    assert!(initial.contains("Plan first, even for an existing issue"));
    assert!(initial.contains("Approval ends plan mode but does not authorize execution"));
    assert!(!initial.contains("start_worktree right away"));
    assert!(!initial.contains("you can start implementing"));
    assert!(initial.contains("Wait for a separate execution request"));
    assert!(
        !mock.requests()[1]
            .text()
            .contains("You can now start coding")
    );
    let (a, _) = run_turn(a, "Use filtered results", no_permissions).await;
    let (a, _) = run_turn(a, "The design looks good", no_permissions).await;
    let refined = mock.requests()[3].text();
    assert!(refined.contains("Plan mode is off in Project chat"));
    assert!(
        refined.contains(
            "Approving the plan, design or a single decision does not authorize execution"
        )
    );
    let (_, events) = run_turn(a, "Start both now", no_permissions).await;
    assert!(!asked(&events));
    let starts: Vec<_> = events
        .iter()
        .filter(|e| e.starts_with("start_worktree:"))
        .collect();
    assert_eq!(starts.len(), 2, "{events:#?}");
    for expected in [
        "start_worktree:#12:Export filtered CSV",
        "start_worktree:#14:Print reports",
    ] {
        assert!(starts.iter().any(|e| **e == expected), "{events:#?}");
    }
    let after_first = mock.requests()[5].text();
    assert!(after_first.contains("Finish any other approved ready handoffs"));
    assert!(!after_first.contains("Then end your turn."));
}

#[tokio::test]
async fn project_chat_can_hand_off_two_ready_issues_in_one_turn() {
    let dir = TempDir::new();
    main_checkout(dir.path());
    let mock = mock_calls(&[
        ("start_worktree", r#"{"issue":12,"prompt":"Export CSV"}"#),
        ("start_worktree", r#"{"issue":14,"prompt":"Print reports"}"#),
    ])
    .await;
    let a = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default);
    let (_, events) = run_turn(a, "Execute the agreed plan for #12 and #14", no_permissions).await;
    assert!(!asked(&events));
    let starts: Vec<_> = events
        .iter()
        .filter(|e| e.starts_with("start_worktree:"))
        .collect();
    assert_eq!(starts.len(), 2, "{events:#?}");
    for expected in [
        "start_worktree:#12:Export CSV",
        "start_worktree:#14:Print reports",
    ] {
        assert!(starts.iter().any(|e| **e == expected), "{events:#?}");
    }
    let sent = mock.requests()[1].text();
    assert_eq!(
        sent.matches("Finish any other approved ready handoffs")
            .count(),
        2
    );
}

#[tokio::test]
async fn only_the_local_chat_reads_the_projects_status() {
    let dir = TempDir::new();
    main_checkout(dir.path());
    let call = [("project_status", "{}")];
    let offered = |body: &Value| {
        body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["function"]["name"] == "project_status")
    };
    // Whatever the mode it runs without asking; the UI's answer is the result.
    for mode in [Mode::Default, Mode::Plan, Mode::Bypass] {
        let mock = mock_calls(&call).await;
        let a = agent(ApiKind::Openai, &mock.url, dir.path(), mode);
        let (_, events) = run_turn(a, "how is it going?", no_permissions).await;
        assert!(offered(&mock.requests()[0].body));
        assert!(!asked(&events), "{events:#?}");
        for want in ["project_status", "ok:Project: demo"] {
            assert!(events.contains(&want.to_string()), "{events:#?}");
        }
    }

    // A task's chat isn't offered it, and a call is refused before it
    // reaches the UI.
    let other = TempDir::new();
    let mock = mock_calls(&call).await;
    let a = agent(ApiKind::Openai, &mock.url, other.path(), Mode::Bypass);
    let (_, events) = run_turn(a, "how is it going?", no_permissions).await;
    assert!(!offered(&mock.requests()[0].body));
    assert!(
        !events.contains(&"project_status".to_string()),
        "{events:#?}"
    );
    assert!(
        events
            .iter()
            .any(|e| e.starts_with("error:") && e.contains("project_status only runs")),
        "{events:#?}"
    );
}

#[tokio::test]
async fn only_the_local_chat_follows_up_on_a_worktree_chat() {
    let dir = TempDir::new();
    main_checkout(dir.path());
    let call = |issue: u32| {
        [(
            "follow_up_worktree",
            match issue {
                12 => r#"{"issue": 12, "instruction": "Resolve the conflicts with main"}"#,
                _ => r#"{"issue": 99, "instruction": "Resolve the conflicts with main"}"#,
            },
        )]
    };
    let offered = |body: &Value| {
        body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["function"]["name"] == "follow_up_worktree")
    };
    // Whatever the mode, the app decides: it runs without a card.
    for mode in [Mode::Default, Mode::Bypass] {
        let mock = mock_calls(&call(12)).await;
        let a = agent(ApiKind::Openai, &mock.url, dir.path(), mode);
        let (_, events) = run_turn(a, "tell #12 to resolve its conflicts", no_permissions).await;
        assert!(offered(&mock.requests()[0].body));
        assert!(!asked(&events), "{events:#?}");
        let sent = "follow_up_worktree:#12:Resolve the conflicts with main".to_string();
        assert!(events.contains(&sent), "{events:#?}");
        let result = events.iter().find_map(|e| e.strip_prefix("ok:{")).unwrap();
        let delivery =
            agentex_core::follow_up_worktree::parse_result(&format!("{{{result}")).unwrap();
        assert_eq!(delivery.delivery_id, "fu-1");
    }

    // What the app refuses is the call's error.
    let mock = mock_calls(&call(99)).await;
    let a = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default);
    let (_, events) = run_turn(a, "tell #99 to resolve its conflicts", no_permissions).await;
    assert!(
        events
            .iter()
            .any(|e| e.starts_with("error:") && e.contains("No task fits.")),
        "{events:#?}"
    );

    // A task's chat isn't offered it, and a call is refused before it
    // reaches the app: one task can't reach another.
    let other = TempDir::new();
    let mock = mock_calls(&call(12)).await;
    let a = agent(ApiKind::Openai, &mock.url, other.path(), Mode::Bypass);
    let (_, events) = run_turn(a, "tell #12 to resolve its conflicts", no_permissions).await;
    assert!(!offered(&mock.requests()[0].body));
    assert!(
        !events.iter().any(|e| e.starts_with("follow_up_worktree:")),
        "{events:#?}"
    );
    assert!(
        events
            .iter()
            .any(|e| e.starts_with("error:") && e.contains("follow_up_worktree only runs")),
        "{events:#?}"
    );
}

#[tokio::test]
async fn the_local_chat_writes_in_a_temp_dir_but_not_in_the_checkout() {
    let dir = TempDir::new();
    main_checkout(dir.path());
    let note = std::env::temp_dir().join(format!("agentex-local-note-{}.md", std::process::id()));
    let _ = std::fs::remove_file(&note);
    let write_note = serde_json::json!({ "path": note, "content": "draft" }).to_string();
    let inside =
        serde_json::json!({ "path": dir.path().join("new.txt"), "content": "x" }).to_string();
    let calls = [
        ("write", write_note.as_str()),
        ("write", inside.as_str()),
        (
            "bash",
            r#"{"command": "git log -1; for n in 1 2; do git log -n $n; done"}"#,
        ),
    ];
    let mock = mock_calls(&calls).await;
    let a = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default);
    assert!(a.local_read_only());
    let (_, events) = run_turn(a, "go", no_permissions).await;
    assert!(!asked(&events), "{events:#?}");
    assert_eq!(std::fs::read_to_string(&note).unwrap(), "draft");
    let _ = std::fs::remove_file(&note);
    // The checkout is in a temp dir too, and still refused.
    assert!(!dir.path().join("new.txt").exists());
    assert_eq!(
        events
            .iter()
            .filter(|e| e.starts_with(LOCAL_REFUSED))
            .count(),
        1,
        "{events:#?}"
    );
}

#[tokio::test]
async fn a_folder_outside_git_is_not_a_local_chat() {
    let dir = TempDir::new();
    let mock = mock_calls(&[("write", r#"{"path": "new.txt", "content": "x"}"#)]).await;
    let a = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Bypass);
    assert!(!a.local_read_only());
    run_turn(a, "go", no_permissions).await;
    assert!(dir.path().join("new.txt").exists());
}

#[tokio::test]
async fn a_local_claude_code_session_never_runs_in_full_access() {
    let dir = TempDir::new();
    main_checkout(dir.path());
    // Full access: Claude Code is started in `default`, so its edits and
    // commands come to agentex, which refuses the edit.
    let agent = mode_claude(&dir, Mode::Bypass);
    let (agent, events) = run_turn(agent, "edit it", allow_all).await;
    assert!(!asked(&events), "{events:?}");
    assert!(
        events.iter().any(|e| e.starts_with(LOCAL_REFUSED)),
        "{events:?}"
    );
    assert!(!dir.path().join("edited.txt").exists());
    // A command runs, without asking.
    let (mut agent, events) = run_turn(agent, "run it", allow_all).await;
    assert!(!asked(&events), "{events:?}");
    assert!(
        events.contains(&"ok:mode=default".to_string()),
        "{events:?}"
    );
    // The session keeps its mode: Claude Code's report of `default` is no
    // switch.
    assert_eq!(agent.mode, Mode::Bypass);

    // Accept edits runs as `default` too: the edit still comes to agentex.
    agent.set_mode(Mode::AcceptEdits);
    let (agent, events) = run_turn(agent, "edit it", allow_all).await;
    assert!(
        events.iter().any(|e| e.starts_with(LOCAL_REFUSED)),
        "{events:?}"
    );
    assert!(!dir.path().join("edited.txt").exists());

    // With edits allowed in the project, Full access runs everything,
    // Claude Code still in `default`.
    let mut agent = agent.with_permissions(Permissions {
        local_edits: true,
        ..Permissions::default()
    });
    agent.set_mode(Mode::Bypass);
    let (_, events) = run_turn(agent, "edit it", allow_all).await;
    assert!(!asked(&events), "{events:?}");
    assert!(
        events.contains(&"ok:mode=default".to_string()),
        "{events:?}"
    );
    assert!(dir.path().join("edited.txt").exists());
}

/// An Antigravity session on the fake `agy acp` of `fixtures/fake_agy.py`.
fn fake_agy(dir: &TempDir) -> Agent {
    use std::os::unix::fs::PermissionsExt;
    isolate_sessions();
    let path = dir.path().join("fake-agy");
    std::fs::write(&path, include_str!("fixtures/fake_agy.py")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let cfg = ProviderConfig::new(
        "agy",
        ApiKind::Antigravity,
        path.to_str().unwrap(),
        "default",
    );
    Agent::new(cfg, dir.path().to_path_buf())
}

/// What the fake `agy` was sent, as `method` → params, in order.
fn agy_calls(dir: &TempDir) -> Vec<(String, Value)> {
    std::fs::read_to_string(dir.path().join("calls.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter_map(|m| Some((m["method"].as_str()?.to_string(), m["params"].clone())))
        .collect()
}

/// Runs `prompt` as a turn, answering permission requests with `decision`;
/// whether it succeeded, and what it showed (see `describe`).
async fn engine_turn(
    agent: &mut Agent,
    prompt: &str,
    decision: Decision,
    cancel: &CancellationToken,
) -> (bool, Vec<String>) {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let stop = cancel.clone();
    let seen = tokio::spawn(async move {
        let mut seen = Vec::new();
        while let Some(ev) = rx.recv().await {
            if let Some(d) = describe(&ev) {
                seen.push(d);
            }
            match ev {
                AgentEvent::PermissionRequest { reply, .. } => {
                    let _ = reply.send(decision);
                }
                AgentEvent::Notice(n) => seen.push(format!("notice:{n}")),
                // `slow` waits to be stopped once it has started.
                AgentEvent::TextDelta(t) if t == "started" => stop.cancel(),
                _ => {}
            }
        }
        seen
    });
    let ok = agent.run_turn(prompt, &tx, cancel).await;
    drop(tx);
    (ok, seen.await.unwrap())
}

#[tokio::test]
async fn antigravity_engine_maps_events_and_permissions() {
    let dir = TempDir::new();
    let mut agent = fake_agy(&dir);
    agent.set_mode(Mode::Default);
    let never = CancellationToken::new();

    let (ok, seen) = engine_turn(&mut agent, "prompt 1", Decision::Allow, &never).await;
    assert!(ok, "{seen:?}");
    for want in [
        "thinking:hmm",
        "text:on ",
        "text:it",
        "call:bash:rm -rf build",
        "ask:bash:rm -rf build [once]",
        "ok:ran rm -rf build",
    ] {
        assert!(seen.contains(&want.to_string()), "{want}: {seen:?}");
    }
    let (ok, seen) = engine_turn(&mut agent, "prompt 2", Decision::Deny, &never).await;
    assert!(ok, "{seen:?}");
    assert!(
        seen.contains(&"error:user denied permission".to_string()),
        "{seen:?}"
    );

    // One process and one session served both turns, started with
    // agentex's prompt and no MCP servers.
    let calls = agy_calls(&dir);
    let new: Vec<_> = calls.iter().filter(|(m, _)| m == "session/new").collect();
    assert_eq!(new.len(), 1, "{calls:?}");
    assert_eq!(new[0].1["mcpServers"], json!([]));
    assert!(
        new[0].1["_meta"]["antigravity"]["systemPrompt"]["append"]
            .as_str()
            .unwrap()
            .contains("engineering partner")
    );
    assert_eq!(calls.iter().filter(|(m, _)| m == "initialize").count(), 1);
    // `default` leaves Antigravity's own model and level alone.
    assert!(
        !calls.iter().any(|(m, _)| m == "session/set_config_option"),
        "{calls:?}"
    );

    // The conversation is kept, with Antigravity's id to resume it.
    assert_eq!(agent.to_session().engine_session.as_deref(), Some("s1"));
    assert_eq!(agent.usage.output_tokens, 10);
    assert_eq!(agent.usage.cache_read_tokens, 180);
    assert_eq!(agent.context_tokens, 1234);
    assert_eq!(agent.context_window, Some(1_048_576));
    let blocks: Vec<&Block> = agent.history.iter().flat_map(|m| &m.content).collect();
    assert_eq!(
        blocks
            .iter()
            .filter(|b| matches!(b, Block::ToolUse { name, .. } if name == "bash"))
            .count(),
        2
    );
    assert!(
        blocks
            .iter()
            .any(|b| matches!(b, Block::Text { text } if text == "on it"))
    );

    // The model and effort switch live, on the same process; a level the
    // model doesn't take is told, not fatal.
    agent.provider.model = "gemini-4-carbon".into();
    agent.provider.effort = Some("max".into());
    let (ok, seen) = engine_turn(&mut agent, "ls", Decision::Allow, &never).await;
    assert!(ok, "{seen:?}");
    assert!(
        seen.iter()
            .any(|s| s.starts_with("notice:Antigravity could not set the effort to max")),
        "{seen:?}"
    );
    let calls = agy_calls(&dir);
    assert!(calls.iter().any(|(m, p)| m == "session/set_config_option"
        && p["configId"] == "model"
        && p["value"] == "gemini-4-carbon"));
    assert_eq!(calls.iter().filter(|(m, _)| m == "initialize").count(), 1);
}

#[tokio::test]
async fn antigravity_full_access_never_asks() {
    let dir = TempDir::new();
    let mut agent = fake_agy(&dir);
    agent.set_mode(Mode::Bypass);
    let never = CancellationToken::new();
    let (ok, seen) = engine_turn(&mut agent, "ls", Decision::Deny, &never).await;
    assert!(ok, "{seen:?}");
    assert!(!seen.iter().any(|s| s.starts_with("ask:")), "{seen:?}");
    assert!(seen.contains(&"ok:ran ls".to_string()), "{seen:?}");
    let (_, seen) = engine_turn(&mut agent, "go", Decision::Deny, &never).await;
    assert!(!seen.iter().any(|s| s.starts_with("ask:")), "{seen:?}");
    let (_, seen) = engine_turn(&mut agent, "push", Decision::Deny, &never).await;
    assert!(!seen.iter().any(|s| s.starts_with("ask:")), "{seen:?}");
    assert!(
        seen.contains(&"ok:ran git push --force origin main".to_string()),
        "{seen:?}"
    );
    // Full access runs Antigravity in its `default` mode, so every call
    // comes to agentex.
    assert!(
        !agy_calls(&dir)
            .iter()
            .any(|(m, p)| m == "session/set_mode" && p["modeId"] != "default")
    );

    // Accept edits is Antigravity's own `accept-edits`.
    agent.set_mode(Mode::AcceptEdits);
    let (ok, seen) = engine_turn(&mut agent, "ls", Decision::Deny, &never).await;
    assert!(ok, "{seen:?}");
    assert!(
        agy_calls(&dir)
            .iter()
            .any(|(m, p)| m == "session/set_mode" && p["modeId"] == "accept-edits")
    );
}

/// The `session/prompt` texts the fake `agy` got, in order.
fn agy_prompts(dir: &TempDir) -> Vec<String> {
    agy_calls(dir)
        .into_iter()
        .filter(|(m, _)| m == "session/prompt")
        .map(|(_, p)| p["prompt"][0]["text"].as_str().unwrap_or("").to_string())
        .collect()
}

#[tokio::test]
async fn antigravity_goes_on_after_every_refusal() {
    // #325: Antigravity ends the prompt at each refused call; the model is
    // told why and goes on each time, not only the first.
    let dir = TempDir::new();
    main_checkout(dir.path());
    let mut agent = fake_agy(&dir);
    let never = CancellationToken::new();
    let (ok, seen) = engine_turn(&mut agent, "steps", Decision::Deny, &never).await;
    assert!(ok, "{seen:?}");
    let refused = |seen: &[String]| seen.iter().filter(|s| s.starts_with(LOCAL_REFUSED)).count();
    assert_eq!(refused(&seen), 2, "{seen:?}");
    assert!(seen.contains(&"ok:ran ls".to_string()), "{seen:?}");
    assert!(!seen.iter().any(|s| s.starts_with("ask:")), "{seen:?}");
    let prompts = agy_prompts(&dir);
    assert_eq!(prompts.len(), 3, "{prompts:?}");
    assert!(
        prompts[1].contains("Carry on with the rest"),
        "{}",
        prompts[1]
    );

    // A model that only retries is stopped in the end, and the chat says so.
    let (ok, seen) = engine_turn(&mut agent, "stubborn", Decision::Deny, &never).await;
    assert!(ok, "{seen:?}");
    assert_eq!(refused(&seen), 21, "{seen:?}");
    assert!(
        seen.iter().any(|s| s.starts_with("notice:The turn ended")),
        "{seen:?}"
    );
}

#[tokio::test]
async fn antigravity_tells_the_model_why_agentex_refused() {
    // #313: the local chat refuses an edit. The ACP reject carries no text, so Antigravity only says "user denied"; agentex's
    // note goes to the model in a prompt of its own, in the same turn.
    let dir = TempDir::new();
    main_checkout(dir.path());
    let mut agent = fake_agy(&dir);
    assert!(agent.local_read_only());
    let never = CancellationToken::new();
    let (ok, seen) = engine_turn(&mut agent, "edit it", Decision::Allow, &never).await;
    assert!(ok, "{seen:?}");
    assert!(!seen.iter().any(|s| s.starts_with("ask:")), "{seen:?}");
    // The call shows agentex's note, not "user denied".
    assert!(
        seen.iter().any(|s| s.starts_with(LOCAL_REFUSED)),
        "{seen:?}"
    );
    assert!(!seen.iter().any(|s| s.contains("user denied")), "{seen:?}");
    assert!(seen.contains(&"text:explained".to_string()), "{seen:?}");
    let prompts = agy_prompts(&dir);
    assert_eq!(prompts.len(), 2, "{prompts:?}");
    // The local chat's rules go with the first prompt.
    assert!(prompts[0].starts_with("edit it"), "{prompts:?}");
    for rule in [
        "even an existing issue",
        "wait for an explicit execution instruction",
        "do not create issues or delegate work",
        "models unavailable to your subagents",
        "Pass the `model` and `effort` the user named, if given, unchanged",
        "Choose what they left open yourself, without asking",
        "retry with the matching name",
    ] {
        assert!(prompts[0].contains(rule), "missing {rule:?} in {prompts:?}");
    }
    let note = &prompts[1];
    assert!(note.starts_with("<system-reminder>"), "{note}");
    assert!(note.contains("not the user"), "{note}");
    assert!(note.contains("notes.txt"), "{note}");
    assert!(note.contains(agentex_core::agent::LOCAL_REFUSAL), "{note}");
    // Told once: a turn with nothing refused sends no note.
    let (ok, _) = engine_turn(&mut agent, "ls", Decision::Allow, &never).await;
    assert!(ok);
    assert_eq!(agy_prompts(&dir).len(), 3);
    // The follow-up isn't in the chat as the user's message.
    let user_texts: Vec<&str> = agent
        .history
        .iter()
        .filter(|m| m.role == Role::User)
        .flat_map(|m| &m.content)
        .filter_map(|b| match b {
            Block::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        !user_texts
            .iter()
            .any(|t| t.contains(agentex_core::agent::LOCAL_REFUSAL)),
        "{user_texts:?}"
    );

    // Plan mode's refusal of an edit is explained the same way.
    let dir = TempDir::new();
    let mut agent = fake_agy(&dir);
    agent.set_mode(Mode::Plan);
    let (ok, seen) = engine_turn(&mut agent, "edit it", Decision::Allow, &never).await;
    assert!(ok, "{seen:?}");
    assert!(
        seen.iter()
            .any(|s| s.starts_with("error:Refused: the session is in plan mode")),
        "{seen:?}"
    );
    assert!(seen.contains(&"text:explained".to_string()), "{seen:?}");
    // The user's own "deny" is theirs: nothing more is sent.
    agent.set_mode(Mode::Default);
    let (ok, seen) = engine_turn(&mut agent, "edit it", Decision::Deny, &never).await;
    assert!(ok, "{seen:?}");
    assert!(!seen.contains(&"text:explained".to_string()), "{seen:?}");
    assert_eq!(agy_prompts(&dir).len(), 3);
}

#[tokio::test]
async fn antigravity_plans_and_switches_its_own_mode() {
    let dir = TempDir::new();
    let mut agent = fake_agy(&dir);
    agent.set_mode(Mode::Default);
    let (ok, seen) = engine_turn(
        &mut agent,
        "plan it",
        Decision::Allow,
        &CancellationToken::new(),
    )
    .await;
    assert!(ok, "{seen:?}");
    assert!(seen.contains(&"mode:Plan".to_string()), "{seen:?}");
    assert!(seen.contains(&"todos:2".to_string()), "{seen:?}");
    assert_eq!(agent.mode, Mode::Plan);
}

#[tokio::test]
async fn antigravity_cancel_stops_the_turn() {
    let dir = TempDir::new();
    let mut agent = fake_agy(&dir);
    let cancel = CancellationToken::new();
    let (ok, seen) = engine_turn(&mut agent, "slow", Decision::Allow, &cancel).await;
    assert!(!ok, "{seen:?}");
    assert!(
        agy_calls(&dir)
            .iter()
            .any(|(m, p)| m == "session/cancel" && p["sessionId"] == "s1")
    );
    // The process lives on for the next turn.
    let (ok, seen) =
        engine_turn(&mut agent, "ls", Decision::Allow, &CancellationToken::new()).await;
    assert!(ok, "{seen:?}");
    assert_eq!(
        agy_calls(&dir)
            .iter()
            .filter(|(m, _)| m == "initialize")
            .count(),
        1
    );
}

#[tokio::test]
async fn antigravity_resumes_a_saved_conversation_or_carries_the_chat() {
    let dir = TempDir::new();
    let mut agent = fake_agy(&dir);
    let never = CancellationToken::new();
    assert!(
        engine_turn(&mut agent, "ls", Decision::Allow, &never)
            .await
            .0
    );
    let provider = agent.provider.clone();

    // Reopened, it loads its conversation; what it replays is not shown.
    let mut session = agent.to_session();
    let mut reopened = Agent::resume(session.clone(), provider.clone());
    let (ok, seen) = engine_turn(&mut reopened, "ls", Decision::Allow, &never).await;
    assert!(ok, "{seen:?}");
    assert!(!seen.contains(&"text:replayed".to_string()), "{seen:?}");
    assert!(
        agy_calls(&dir)
            .iter()
            .any(|(m, p)| m == "session/load" && p["sessionId"] == "s1")
    );
    assert_eq!(reopened.to_session().engine_session.as_deref(), Some("s1"));

    // A conversation Antigravity lost starts afresh with the chat's history.
    session.engine_session = Some("gone".into());
    let mut lost = Agent::resume(session, provider);
    let (ok, seen) = engine_turn(&mut lost, "ls again", Decision::Allow, &never).await;
    assert!(ok, "{seen:?}");
    assert!(
        seen.iter()
            .any(|s| s.starts_with("notice:Antigravity could not reopen")),
        "{seen:?}"
    );
    let calls = agy_calls(&dir);
    let (_, prompt) = calls
        .iter()
        .rev()
        .find(|(m, _)| m == "session/prompt")
        .unwrap();
    let text = prompt["prompt"][0]["text"].as_str().unwrap();
    assert!(text.starts_with("ls again"), "{text}");
    assert!(text.contains("This chat ran on another model"), "{text}");
    assert_ne!(lost.to_session().engine_session.as_deref(), Some("gone"));
}

#[tokio::test]
async fn antigravity_signed_out_says_how_to_sign_in() {
    let dir = TempDir::new();
    std::fs::write(dir.path().join("signed-out"), "").unwrap();
    let mut agent = fake_agy(&dir);
    let (tx, mut rx) = mpsc::unbounded_channel();
    assert!(!agent.run_turn("hi", &tx, &CancellationToken::new()).await);
    drop(tx);
    let mut errors = Vec::new();
    while let Some(ev) = rx.recv().await {
        if let AgentEvent::Error(e) = ev {
            errors.push(e);
        }
    }
    assert!(
        errors
            .iter()
            .any(|e| e.contains("not signed in") && e.contains("agy login")),
        "{errors:?}"
    );
}

/// A Codex session on the fake `codex app-server` of `fixtures/fake_codex.py`.
fn fake_codex(dir: &TempDir) -> Agent {
    use std::os::unix::fs::PermissionsExt;
    isolate_sessions();
    let path = dir.path().join("fake-codex");
    std::fs::write(&path, include_str!("fixtures/fake_codex.py")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let cfg = ProviderConfig::new("codex", ApiKind::Codex, path.to_str().unwrap(), "default");
    Agent::new(cfg, dir.path().to_path_buf())
}

#[tokio::test]
async fn codex_reports_its_limits_during_a_turn() {
    use agentex_core::usage::{Board, Span, Subscription, Window};
    let dir = TempDir::new();
    let board = Board::default();
    let mut agent = fake_codex(&dir).with_usage(board.clone());
    let cancel = CancellationToken::new();
    let (ok, _) = codex_turn(&mut agent, "limits", Decision::Allow, None, &cancel).await;
    assert!(ok);
    let state = board.get(&Subscription::of(&agent.provider).unwrap());
    assert_eq!(
        state.unwrap().windows,
        [Window::new(None, Span::FiveHour, 92., None)]
    );
}

/// What the fake `codex` was sent, as `method` → params, in order.
fn codex_calls(dir: &TempDir) -> Vec<(String, Value)> {
    std::fs::read_to_string(dir.path().join("calls.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter_map(|m| Some((m["method"].as_str()?.to_string(), m["params"].clone())))
        .collect()
}

/// Runs `prompt` on Codex, answering permission requests with `decision` and
/// user-input questions with `answer`.
async fn codex_turn(
    agent: &mut Agent,
    prompt: &str,
    decision: Decision,
    answer: Option<&str>,
    cancel: &CancellationToken,
) -> (bool, Vec<String>) {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let stop = cancel.clone();
    let answer = answer.map(String::from);
    let seen = tokio::spawn(async move {
        let mut seen = Vec::new();
        while let Some(ev) = rx.recv().await {
            if let Some(d) = describe(&ev) {
                seen.push(d);
            }
            match ev {
                AgentEvent::PermissionRequest { reply, .. } => {
                    let _ = reply.send(decision);
                }
                AgentEvent::Question {
                    questions, reply, ..
                } => {
                    seen.push(format!("question:{}", questions[0].question));
                    let _ = reply.send(vec![answer.clone()]);
                }
                AgentEvent::Notice(n) => seen.push(format!("notice:{n}")),
                AgentEvent::Todos(todos) => {
                    let list: Vec<String> = todos
                        .into_iter()
                        .map(|t| format!("{}={}", t.content, t.status))
                        .collect();
                    seen.push(format!("todos:{}", list.join(",")));
                }
                AgentEvent::TextDelta(t) if t == "started" => stop.cancel(),
                _ => {}
            }
        }
        seen
    });
    let ok = agent.run_turn(prompt, &tx, cancel).await;
    drop(tx);
    (ok, seen.await.unwrap())
}

#[tokio::test]
async fn codex_mcp_approvals() {
    for (scenario, action) in [
        ("local", "accept"),
        ("no_bridge", "accept"),
        ("lookalike", "accept"),
        ("invalid", "accept"),
        ("uncorrelated", "accept"),
        ("ask", "accept"),
        ("local_ask", "accept"),
        ("local_deny", "cancel"),
        ("status", "accept"),
        ("status_plan", "accept"),
        ("status_deny", "cancel"),
        ("follow_up_deny", "cancel"),
        ("default", "decline"),
        ("edits", "decline"),
        ("plan", "decline"),
        ("external", "accept"),
        ("allow", "accept"),
        ("deny", "decline"),
        ("stop", "cancel"),
        ("dropped", "cancel"),
        ("url", "cancel"),
        ("fields", "cancel"),
        ("ordinary", "cancel"),
        ("foreign", "cancel"),
        ("stale", "cancel"),
        ("policy", "cancel"),
        ("input", "cancel"),
    ] {
        let dir = TempDir::new();
        if !matches!(
            scenario,
            "no_bridge" | "allow" | "deny" | "stop" | "dropped"
        ) {
            main_checkout(dir.path());
        }
        let mut agent = fake_codex(&dir);
        let mcp = "mcp__agentex__start_worktree";
        agent = agent.with_permissions(match scenario {
            "policy" => rules(&[], &[mcp], &[]),
            "local_deny" => rules(&[], &["start_worktree"], &[]),
            "status_deny" => rules(&[], &["project_status"], &[]),
            "follow_up_deny" => rules(&[], &["follow_up_worktree"], &[]),
            "ask" => rules(&[mcp], &[], &[mcp]),
            "local_ask" => rules(&[], &[], &["start_worktree"]),
            _ => Permissions::default(),
        });
        agent.set_mode(match scenario {
            "default" | "allow" | "deny" | "stop" | "dropped" | "status" | "status_deny"
            | "follow_up_deny" => Mode::Default,
            "edits" => Mode::AcceptEdits,
            "plan" | "status_plan" => Mode::Plan,
            _ => Mode::Bypass,
        });
        let mut handoffs = Vec::new();
        let cancel = CancellationToken::new();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let prompt = format!("mcp:{scenario}");
        let run = async {
            agent.run_turn(prompt, &tx, &cancel).await;
            drop(tx);
        };
        let ui = async {
            let mut cards = Vec::new();
            let mut notices = Vec::new();
            while let Some(event) = rx.recv().await {
                match event {
                    AgentEvent::StartWorktree { issue, reply, .. } => {
                        handoffs.push(issue);
                        reply.send(Err("no repository".into())).unwrap();
                    }
                    AgentEvent::PermissionRequest {
                        tool,
                        summary,
                        allow_always,
                        project_rules,
                        reply,
                        ..
                    } => {
                        assert!(!allow_always && project_rules.is_empty());
                        cards.push(format!("{tool} {summary}"));
                        match scenario {
                            "stop" => cancel.cancel(),
                            "dropped" => drop(reply),
                            _ if action == "decline" => reply.send(Decision::Deny).unwrap(),
                            _ => reply.send(Decision::Allow).unwrap(),
                        }
                    }
                    AgentEvent::Notice(n) => notices.push(n),
                    _ => {}
                }
            }
            (cards, notices)
        };
        let (_, (cards, notices)) = tokio::join!(run, ui);
        assert_eq!(
            handoffs,
            if scenario == "local" {
                vec![346]
            } else {
                vec![]
            },
            "{scenario}"
        );
        let log = std::fs::read_to_string(dir.path().join("calls.jsonl")).unwrap();
        let replies: Vec<Value> = log
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .filter(|m| m["id"].as_str().is_some_and(|id| id.starts_with("srv-")))
            .collect();
        assert_eq!(replies.len(), 1);
        let expected = match action {
            "accept" => json!({"action":"accept","content":{},"_meta":null}),
            "decline" => json!({"action":"decline","content":null,"_meta":null}),
            _ => {
                json!({"action":"cancel","content":null,"_meta":{"codex_approval_cancellation_reason":"interrupted"}})
            }
        };
        assert_eq!(replies[0]["result"], expected, "{scenario}: {replies:?}");
        assert_eq!(
            codex_calls(&dir)
                .iter()
                .filter(|(m, _)| m == "simulated/run")
                .count(),
            usize::from(action == "accept")
        );
        // Full access shows no card, whatever the tool (#424).
        if action == "decline" || matches!(scenario, "allow" | "stop" | "dropped") {
            assert_eq!(cards.len(), 1, "{scenario}");
            let details = ["agentex", "start_worktree", "346"];
            assert!(details.iter().all(|s| cards[0].contains(s)), "{cards:?}");
        } else {
            assert!(cards.is_empty(), "{scenario}: {cards:?}");
        }
        if action == "cancel" && scenario != "stop" {
            assert!(
                notices.iter().any(|n| n.contains("MCP")),
                "{scenario}: {notices:?}"
            );
        }
    }
}

#[tokio::test]
async fn codex_engine_maps_events_approvals_and_usage() {
    let dir = TempDir::new();
    let mut agent = fake_codex(&dir);
    agent.set_mode(Mode::Default);
    let never = CancellationToken::new();

    let (ok, seen) = codex_turn(&mut agent, "prompt 1", Decision::Allow, None, &never).await;
    assert!(ok, "{seen:?}");
    for want in [
        "thinking:hmm",
        "text:on ",
        "text:it",
        "call:bash:rm -rf build",
        "ask:bash:rm -rf build",
        "output:ran rm -rf build\n",
        "ok:ran rm -rf build",
        "call:mcp__docs__search:{\"q\":\"codex\"}",
        "output:searching\n",
        "ok:found",
    ] {
        assert!(seen.contains(&want.to_string()), "{want}: {seen:?}");
    }

    // Denying a command in Default mode declines it and reports the error.
    let (ok, seen) = codex_turn(&mut agent, "prompt 2", Decision::Deny, None, &never).await;
    assert!(ok, "{seen:?}");
    assert!(
        seen.contains(&"error:User denied permission.".to_string()),
        "{seen:?}"
    );

    // One process and one thread served both turns, initialized with experimentalApi.
    let calls = codex_calls(&dir);
    assert_eq!(calls.iter().filter(|(m, _)| m == "initialize").count(), 1);
    assert_eq!(calls.iter().filter(|(m, _)| m == "initialized").count(), 1);
    assert_eq!(calls.iter().filter(|(m, _)| m == "thread/start").count(), 1);
    let init = &calls.iter().find(|(m, _)| m == "initialize").unwrap().1;
    assert_eq!(init["capabilities"]["experimentalApi"], json!(true));
    assert_eq!(init["clientInfo"]["name"], json!("agentex"));

    // Thread id, cumulative usage, context tokens, and context window are tracked.
    assert_eq!(agent.to_session().engine_session.as_deref(), Some("th1"));
    assert_eq!(agent.usage.input_tokens, 20);
    assert_eq!(agent.usage.output_tokens, 10);
    assert_eq!(agent.usage.cache_read_tokens, 180);
    assert_eq!(agent.context_tokens, 1234);
    assert_eq!(agent.context_window, Some(400_000));

    // Model and effort overrides are passed on subsequent turn/start calls.
    agent.provider.model = "gpt-5.3-codex".into();
    agent.provider.effort = Some("high".into());
    let (ok, _) = codex_turn(&mut agent, "ls", Decision::Allow, None, &never).await;
    assert!(ok);
    let last_turn = codex_calls(&dir)
        .into_iter()
        .rev()
        .find(|(m, _)| m == "turn/start")
        .unwrap()
        .1;
    assert_eq!(last_turn["model"], json!("gpt-5.3-codex"));
    assert_eq!(last_turn["effort"], json!("high"));
}

#[tokio::test]
async fn codex_permission_modes_and_file_approvals() {
    let dir = TempDir::new();
    let mut agent = fake_codex(&dir);
    let never = CancellationToken::new();

    // Default mode asks for file changes.
    agent.set_mode(Mode::Default);
    let (ok, seen) = codex_turn(&mut agent, "edit", Decision::Allow, None, &never).await;
    assert!(ok, "{seen:?}");
    assert!(seen.iter().any(|s| s.starts_with("ask:edit:")), "{seen:?}");
    assert!(
        seen.contains(&"ok:Updated notes.txt".to_string()),
        "{seen:?}"
    );

    // AcceptEdits auto-approves file changes without prompting, but still asks for commands.
    agent.set_mode(Mode::AcceptEdits);
    let (ok, seen) = codex_turn(&mut agent, "edit", Decision::Deny, None, &never).await;
    assert!(ok, "{seen:?}");
    assert!(!seen.iter().any(|s| s.starts_with("ask:")), "{seen:?}");
    assert!(
        seen.contains(&"ok:Updated notes.txt".to_string()),
        "{seen:?}"
    );
    let (ok, seen) = codex_turn(&mut agent, "ls", Decision::Deny, None, &never).await;
    assert!(ok, "{seen:?}");
    assert!(
        seen.iter().any(|s| s.starts_with("ask:bash:ls")),
        "{seen:?}"
    );

    // Full access (Bypass) approves every command, destructive ones too.
    agent.set_mode(Mode::Bypass);
    let (ok, seen) = codex_turn(&mut agent, "ls", Decision::Deny, None, &never).await;
    assert!(ok, "{seen:?}");
    assert!(!seen.iter().any(|s| s.starts_with("ask:")), "{seen:?}");
    assert!(seen.contains(&"ok:ran ls".to_string()), "{seen:?}");

    let (ok, seen) = codex_turn(&mut agent, "push", Decision::Deny, None, &never).await;
    assert!(ok, "{seen:?}");
    assert!(!seen.iter().any(|s| s.starts_with("ask:")), "{seen:?}");
    assert!(
        seen.contains(&"ok:ran git push --force origin main".to_string()),
        "{seen:?}"
    );

    // Plan mode sends readOnly sandbox + plan collaborationMode and refuses edits.
    agent.set_mode(Mode::Plan);
    let (ok, seen) = codex_turn(&mut agent, "plan", Decision::Allow, None, &never).await;
    assert!(ok, "{seen:?}");
    assert!(
        seen.contains(&"todos:inspect=completed,implement=in_progress".to_string()),
        "{seen:?}"
    );
    let plan_turn = codex_calls(&dir)
        .into_iter()
        .rev()
        .find(|(m, _)| m == "turn/start")
        .unwrap()
        .1;
    assert_eq!(plan_turn["sandboxPolicy"]["type"], json!("readOnly"));
    assert_eq!(plan_turn["collaborationMode"]["mode"], json!("plan"));

    let (ok, seen) = codex_turn(&mut agent, "edit", Decision::Allow, None, &never).await;
    assert!(ok, "{seen:?}");
    assert!(!seen.iter().any(|s| s.starts_with("ask:")), "{seen:?}");
    assert!(seen.iter().any(|s| s.contains("plan mode")), "{seen:?}");
}

#[tokio::test]
async fn codex_user_input_and_permissions_requests() {
    let dir = TempDir::new();
    let mut agent = fake_codex(&dir);
    agent.set_mode(Mode::Default);
    let never = CancellationToken::new();

    // item/tool/requestUserInput maps to AgentEvent::Question and returns the answer.
    let (ok, seen) = codex_turn(&mut agent, "ask", Decision::Allow, Some("Fast"), &never).await;
    assert!(ok, "{seen:?}");
    assert!(
        seen.contains(&"question:Which approach?".to_string()),
        "{seen:?}"
    );
    assert!(seen.contains(&"text:chose:Fast".to_string()), "{seen:?}");

    // item/permissions/requestApproval prompts in Default mode and respects Allow/Deny.
    let (ok, seen) = codex_turn(&mut agent, "perms", Decision::Allow, None, &never).await;
    assert!(ok, "{seen:?}");
    assert!(
        seen.iter().any(|s| s.starts_with("ask:permissions:")),
        "{seen:?}"
    );
    assert!(seen.contains(&"text:perms:granted".to_string()), "{seen:?}");

    let (ok, seen) = codex_turn(&mut agent, "perms", Decision::Deny, None, &never).await;
    assert!(ok, "{seen:?}");
    assert!(seen.contains(&"text:perms:denied".to_string()), "{seen:?}");
}

#[tokio::test]
async fn codex_cancels_turn_and_compacts_on_same_process() {
    let dir = TempDir::new();
    let mut agent = fake_codex(&dir);
    let cancel = CancellationToken::new();

    let (ok, seen) = codex_turn(&mut agent, "slow", Decision::Allow, None, &cancel).await;
    assert!(!ok, "{seen:?}");
    assert!(
        codex_calls(&dir).iter().any(|(m, _)| m == "turn/interrupt"),
        "{:?}",
        codex_calls(&dir)
    );

    // Same process handles compaction and subsequent turns.
    let (tx, mut rx) = mpsc::unbounded_channel();
    assert!(
        agent
            .compact_codex(None, &tx, &CancellationToken::new())
            .await
    );
    drop(tx);
    let mut compacted = false;
    while let Some(ev) = rx.recv().await {
        if matches!(ev, AgentEvent::Notice(ref n) if n.contains("compacted")) {
            compacted = true;
        }
    }
    assert!(compacted);
    assert!(
        codex_calls(&dir)
            .iter()
            .any(|(m, _)| m == "thread/compact/start")
    );
    assert_eq!(
        codex_calls(&dir)
            .iter()
            .filter(|(m, _)| m == "initialize")
            .count(),
        1
    );
}

#[tokio::test]
async fn codex_resumes_saved_thread_or_falls_back_with_history() {
    let dir = TempDir::new();
    let mut agent = fake_codex(&dir);
    let never = CancellationToken::new();
    assert!(
        codex_turn(&mut agent, "ls", Decision::Allow, None, &never)
            .await
            .0
    );
    let provider = agent.provider.clone();

    // Reopening a saved session calls thread/resume with the saved thread id.
    let mut session = agent.to_session();
    let mut reopened = Agent::resume(session.clone(), provider.clone());
    let (ok, _) = codex_turn(&mut reopened, "ls", Decision::Allow, None, &never).await;
    assert!(ok);
    assert!(
        codex_calls(&dir)
            .iter()
            .any(|(m, p)| m == "thread/resume" && p["threadId"] == "th1")
    );
    assert_eq!(reopened.to_session().engine_session.as_deref(), Some("th1"));

    // A lost thread falls back cleanly to a fresh thread with carried history.
    session.engine_session = Some("gone".into());
    let mut lost = Agent::resume(session, provider);
    let (ok, seen) = codex_turn(&mut lost, "ls again", Decision::Allow, None, &never).await;
    assert!(ok, "{seen:?}");
    assert!(
        seen.iter()
            .any(|s| s.starts_with("notice:Codex could not reopen")),
        "{seen:?}"
    );
    let last_turn = codex_calls(&dir)
        .into_iter()
        .rev()
        .find(|(m, _)| m == "turn/start")
        .unwrap()
        .1;
    let text = last_turn["input"][0]["text"].as_str().unwrap();
    assert!(text.starts_with("ls again"), "{text}");
    assert!(text.contains("This chat ran on another model"), "{text}");
    assert_ne!(lost.to_session().engine_session.as_deref(), Some("gone"));
}

#[tokio::test]
async fn codex_signed_out_and_model_list() {
    let dir = TempDir::new();
    let agent = fake_codex(&dir);
    let program = agent.provider.base_url.clone();

    // Paginated model/list discovers both pages and skips hidden models.
    let models = agentex_core::codex::list_models(&program).await.unwrap();
    let ids: Vec<&str> = models.iter().map(|m| m.value.as_str()).collect();
    assert_eq!(ids, vec!["gpt-5.4", "gpt-5.3-codex"]);

    // Signed-out account/read surfaces a clear sign-in hint.
    std::fs::write(dir.path().join("signed-out"), "").unwrap();
    let mut signed_out = fake_codex(&dir);
    let (tx, mut rx) = mpsc::unbounded_channel();
    assert!(
        !signed_out
            .run_turn("hi", &tx, &CancellationToken::new())
            .await
    );
    drop(tx);
    let mut errors = Vec::new();
    while let Some(ev) = rx.recv().await {
        if let AgentEvent::Error(e) = ev {
            errors.push(e);
        }
    }
    assert!(
        errors
            .iter()
            .any(|e| e.contains("not signed in") && e.contains("codex login")),
        "{errors:?}"
    );
}

#[path = "e2e/artifacts.rs"]
mod artifacts;
#[path = "e2e/becomes_local.rs"]
mod becomes_local;
#[path = "e2e/browser.rs"]
mod browser;
#[path = "e2e/engine_behavior.rs"]
mod engine_behavior;
#[path = "e2e/full_access.rs"]
mod full_access;
#[path = "e2e/guides.rs"]
mod guides;
#[path = "e2e/own_mcp.rs"]
mod own_mcp;
#[path = "e2e/processes.rs"]
mod processes;

#[tokio::test]
async fn codex_background_agents_are_read_only_and_scoped() {
    use agentex_core::tasks::{MAX_TASK_OUTPUT, TaskKind};
    let dir = TempDir::new();
    let (session, mut rx) =
        SessionHandle::spawn(&tokio::runtime::Handle::current(), fake_codex(&dir));
    let mut changes = session.tasks_changes();
    let output = session.tasks_output_changes();
    session.send(Command::Prompt("slow-agents".into()));
    tokio::time::timeout(Duration::from_secs(10), changes.changed())
        .await
        .unwrap()
        .unwrap();
    let tasks = session.tasks();
    assert_eq!(tasks.len(), 1);
    let task = &tasks[0];
    assert_eq!(task.kind, TaskKind::Agent);
    assert!(task.running && !task.can_stop());
    assert!(!session.stop_task(&task.id));
    assert!(!codex_calls(&dir).iter().any(|(m, _)| m == "turn/interrupt"));
    session.cancel();
    raw_events(&mut rx, 1).await;
    assert!(session.tasks().is_empty());
    assert!(changes.has_changed().unwrap());

    session.send(Command::Prompt("agents-done".into()));
    raw_events(&mut rx, 1).await;
    let tasks = session.tasks();
    assert_eq!(tasks.len(), 1);
    let done = &tasks[0];
    assert_eq!(done.title, "Review");
    assert_eq!(done.status, "completed");
    assert!(!done.running && done.output.is_empty());
    assert!(output.has_changed().unwrap());
    let message = session.task_output(&done.id).unwrap();
    assert!(message.ends_with('!') && message.len() == MAX_TASK_OUTPUT - 1);
}

#[tokio::test]
async fn codex_forgets_unfinished_agents_when_observation_ends() {
    for prompt in ["agents", "agents-exit"] {
        let dir = TempDir::new();
        let (session, mut rx) =
            SessionHandle::spawn(&tokio::runtime::Handle::current(), fake_codex(&dir));
        let changes = session.tasks_changes();
        session.send(Command::Prompt(prompt.into()));
        raw_events(&mut rx, 1).await;
        assert!(changes.has_changed().unwrap());
        assert!(session.tasks().is_empty());
    }
}

#[tokio::test]
async fn antigravity_execute_is_not_a_background_signal() {
    let dir = TempDir::new();
    let (session, mut rx) =
        SessionHandle::spawn(&tokio::runtime::Handle::current(), fake_agy(&dir));
    let changes = session.tasks_changes();
    session.send(Command::Prompt("foreground".into()));
    raw_events(&mut rx, 1).await;
    assert!(!changes.has_changed().unwrap());
    assert!(session.tasks().is_empty());
    assert!(!session.stop_task("run"));
    assert_eq!(session.task_output("run"), None);
}

#[tokio::test]
async fn codex_background_terminals_list_output_stop_and_pagination() {
    use agentex_core::tasks::{MAX_TASK_OUTPUT, TaskKind};
    let dir = TempDir::new();
    let (session, mut rx) =
        SessionHandle::spawn(&tokio::runtime::Handle::current(), fake_codex(&dir));
    let mut changes = session.tasks_changes();

    session.send(Command::Prompt("bg-term-multi".into()));
    raw_events(&mut rx, 1).await;
    assert!(changes.has_changed().unwrap());
    let _ = changes.borrow_and_update();

    let tasks = session.tasks();
    // Two paginated background terminals; foreground command with processId is excluded.
    assert_eq!(tasks.len(), 2, "{tasks:?}");
    let t1 = tasks.iter().find(|t| t.title == "npm run dev").unwrap();
    let t2 = tasks.iter().find(|t| t.title == "cargo watch").unwrap();
    assert_eq!(t1.kind, TaskKind::Shell);
    assert!(t1.running && t1.can_stop());
    assert!(t2.running && t2.can_stop());
    assert!(t1.id.starts_with("codex:terminal:"));
    assert!(t1.output.is_empty());

    let out = session.task_output(&t1.id).unwrap();
    assert!(out.ends_with("ready\n"));
    assert!(out.len() <= MAX_TASK_OUTPUT);

    // Stopping one terminal while idle uses thread/backgroundTerminals/terminate,
    // never turn/interrupt, and leaves the other terminal running.
    assert!(session.stop_task(&t1.id));
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            changes.changed().await.unwrap();
            let now = session.tasks();
            if now.iter().any(|t| t.id == t1.id && !t.running) {
                break;
            }
        }
    })
    .await
    .unwrap();

    let after_stop = session.tasks();
    let stopped = after_stop.iter().find(|t| t.id == t1.id).unwrap();
    let still_running = after_stop.iter().find(|t| t.id == t2.id).unwrap();
    assert!(!stopped.running && stopped.stopped() && !stopped.can_stop());
    assert!(still_running.running && still_running.can_stop());
    assert!(!codex_calls(&dir).iter().any(|(m, _)| m == "turn/interrupt"));
    assert!(
        codex_calls(&dir)
            .iter()
            .any(|(m, p)| m == "thread/backgroundTerminals/terminate" && p["processId"] == "proc-1")
    );

    // When the remaining terminal disappears from list, it transitions to completed.
    session.send(Command::Prompt("bg-term-exit".into()));
    raw_events(&mut rx, 1).await;
    let after_exit = session.tasks();
    let finished = after_exit.iter().find(|t| t.id == t2.id).unwrap();
    assert!(!finished.running && finished.status == "completed");
}

#[tokio::test]
async fn codex_stop_terminal_during_turn_does_not_interrupt_turn() {
    let dir = TempDir::new();
    let (session, mut rx) =
        SessionHandle::spawn(&tokio::runtime::Handle::current(), fake_codex(&dir));
    let mut changes = session.tasks_changes();

    session.send(Command::Prompt("slow-bg-term".into()));
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            changes.changed().await.unwrap();
            if session.tasks().iter().any(|t| t.running) {
                break;
            }
        }
    })
    .await
    .unwrap();

    let term = session.tasks().into_iter().next().unwrap();
    assert_eq!(term.title, "python -m http.server");
    assert_eq!(session.task_output(&term.id).as_deref(), Some("serving\n"));
    assert!(term.can_stop());

    // Stop the background terminal while the turn is still in progress.
    assert!(session.stop_task(&term.id));
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            changes.changed().await.unwrap();
            if session
                .tasks()
                .iter()
                .any(|t| t.id == term.id && !t.running)
            {
                break;
            }
        }
    })
    .await
    .unwrap();

    // Must not have interrupted the turn.
    assert!(!codex_calls(&dir).iter().any(|(m, _)| m == "turn/interrupt"));
    let stopped = session.tasks().into_iter().next().unwrap();
    assert!(!stopped.running && stopped.stopped());

    session.cancel();
    raw_events(&mut rx, 1).await;
}

#[tokio::test]
async fn codex_background_terminals_unsupported_disconnect_resume_and_isolation() {
    // 1. Server without experimental backgroundTerminals RPC degrades cleanly.
    {
        let dir = TempDir::new();
        std::fs::write(dir.path().join("no-bg-terminals"), "").unwrap();
        let (session, mut rx) =
            SessionHandle::spawn(&tokio::runtime::Handle::current(), fake_codex(&dir));
        let changes = session.tasks_changes();
        session.send(Command::Prompt("bg-term".into()));
        raw_events(&mut rx, 1).await;
        assert!(!changes.has_changed().unwrap());
        assert!(session.tasks().is_empty());
        assert!(!session.stop_task("codex:terminal:th1:proc-1"));
    }

    // 2. Two sessions are isolated, and disconnect forgets running terminals.
    {
        let dir_a = TempDir::new();
        let dir_b = TempDir::new();
        let (sess_a, mut rx_a) =
            SessionHandle::spawn(&tokio::runtime::Handle::current(), fake_codex(&dir_a));
        let (sess_b, mut rx_b) =
            SessionHandle::spawn(&tokio::runtime::Handle::current(), fake_codex(&dir_b));

        sess_a.send(Command::Prompt("bg-term".into()));
        raw_events(&mut rx_a, 1).await;
        let tasks_a = sess_a.tasks();
        assert_eq!(tasks_a.len(), 1);
        assert!(tasks_a[0].running);

        sess_b.send(Command::Prompt("plan".into()));
        raw_events(&mut rx_b, 1).await;
        assert!(sess_b.tasks().is_empty());
        assert!(!sess_b.stop_task(&tasks_a[0].id));
        assert!(sess_a.tasks()[0].running);

        // Crash/disconnect drops running terminals without leaving stale running entries.
        sess_a.send(Command::Prompt("suite-exit".into()));
        raw_events(&mut rx_a, 1).await;
        assert!(sess_a.tasks().iter().all(|t| !t.running));
    }

    // 3. Resuming a saved thread syncs its live background terminals.
    {
        let dir = TempDir::new();
        let mut first = fake_codex(&dir);
        let never = CancellationToken::new();
        assert!(
            codex_turn(&mut first, "ls", Decision::Allow, None, &never)
                .await
                .0
        );
        let saved = first.to_session();
        assert!(saved.engine_session.is_some());

        std::fs::write(dir.path().join("resumed-bg-term"), "").unwrap();
        let cfg = first.provider.clone();
        let mut resumed = Agent::resume(saved, cfg);
        resumed.set_mode(Mode::Bypass);
        let (session, mut rx) = SessionHandle::spawn(&tokio::runtime::Handle::current(), resumed);
        session.send(Command::Prompt("plan".into()));
        raw_events(&mut rx, 1).await;
        let tasks = session.tasks();
        assert_eq!(tasks.len(), 1, "{tasks:?}");
        assert_eq!(tasks[0].title, "tail -f app.log");
        assert!(tasks[0].running && tasks[0].can_stop());
    }
}
