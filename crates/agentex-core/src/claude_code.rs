//! The Claude Code engine: a session that runs on the user's Claude
//! subscription through the official `claude` CLI, unmodified.
//!
//! agentex never reads, stores or sends Claude credentials: the CLI owns the
//! login (`claude auth login`) and runs the agent loop and its own tools.
//! agentex talks to it over stdin/stdout in the stream-json protocol the
//! Claude Agent SDK uses, and turns its messages into [`AgentEvent`]s, so the
//! UIs show it like any other session.
//!
//! One `claude` process serves a session and is kept between turns. It is
//! started again with `--resume <id>` when the model or effort changes, and
//! when a saved session is reopened.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::agent::{Agent, AgentEvent, Decision, Mode};
use crate::image::ImageSource;
use crate::message::{Block, Message, Role, Usage};
use crate::tools::Todo;

/// The models offered for the engine: `default` leaves Claude Code's own
/// choice; the others are the CLI's aliases for the latest of each family.
pub const MODELS: [&str; 4] = ["default", "opus", "sonnet", "haiku"];

/// How long a cancelled turn may take to stop before the process is killed.
const INTERRUPT_GRACE: Duration = Duration::from_secs(10);

const INSTALL_HINT: &str = "Install Claude Code (https://claude.com/product/claude-code) and sign in with `claude auth login`.";

/// A running `claude` process.
pub struct Engine {
    child: Child,
    stdin: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
    /// The tail of what the process wrote to stderr, for error messages.
    stderr: std::sync::Arc<std::sync::Mutex<String>>,
    /// What it was started with; a change starts it again.
    model: String,
    effort: Option<String>,
    /// The permission mode it runs in now.
    mode: Mode,
    next_request: u64,
}

/// The `--permission-mode` value of a mode.
fn mode_flag(mode: Mode) -> &'static str {
    match mode {
        Mode::Default => "default",
        Mode::AcceptEdits => "acceptEdits",
        Mode::Plan => "plan",
        Mode::Bypass => "bypassPermissions",
    }
}

/// The command line `claude` is started with.
pub fn args(model: &str, effort: Option<&str>, mode: Mode, resume: Option<&str>) -> Vec<String> {
    let mut args: Vec<String> = [
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--include-partial-messages",
        "--permission-prompt-tool",
        "stdio",
        "--permission-mode",
        mode_flag(mode),
    ]
    .map(String::from)
    .into();
    if !model.is_empty() && model != "default" {
        args.extend(["--model".into(), model.into()]);
    }
    if let Some(e) = effort {
        args.extend(["--effort".into(), e.into()]);
    }
    if let Some(id) = resume {
        args.extend(["--resume".into(), id.into()]);
    }
    args
}

impl Engine {
    /// Starts `program` (the provider's `base_url`, `claude` when empty) in
    /// `cwd`.
    async fn start(
        program: &str,
        cwd: &Path,
        model: &str,
        effort: Option<&str>,
        mode: Mode,
        resume: Option<&str>,
    ) -> Result<Self> {
        let program = if program.trim().is_empty() {
            "claude"
        } else {
            program.trim()
        };
        let mut child = tokio::process::Command::new(program)
            .args(args(model, effort, mode, resume))
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("could not start `{program}`. {INSTALL_HINT}"))?;
        let stdin = child.stdin.take().context("no stdin")?;
        let stdout = child.stdout.take().context("no stdout")?;
        let stderr = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        if let Some(mut err) = child.stderr.take() {
            let tail = stderr.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                while let Ok(n) = err.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let mut t = tail.lock().unwrap();
                    t.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if t.len() > 4000 {
                        let cut = t.len() - 4000;
                        let cut = (cut..t.len()).find(|&i| t.is_char_boundary(i)).unwrap_or(0);
                        t.drain(..cut);
                    }
                }
            });
        }
        let mut engine = Self {
            child,
            stdin,
            lines: BufReader::new(stdout).lines(),
            stderr,
            model: model.into(),
            effort: effort.map(String::from),
            mode,
            next_request: 0,
        };
        engine.request(json!({ "subtype": "initialize" })).await?;
        Ok(engine)
    }

    async fn write(&mut self, msg: &Value) -> Result<()> {
        let mut line = msg.to_string();
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .await
            .context("Claude Code stopped")?;
        self.stdin.flush().await.context("Claude Code stopped")
    }

    /// Sends a control request; its response is read with the other messages
    /// and ignored.
    async fn request(&mut self, request: Value) -> Result<()> {
        self.next_request += 1;
        let id = format!("agentex-{}", self.next_request);
        self.write(&json!({ "type": "control_request", "request_id": id, "request": request }))
            .await
    }

    async fn respond(&mut self, request_id: &str, response: Value) -> Result<()> {
        self.write(&json!({
            "type": "control_response",
            "response": { "subtype": "success", "request_id": request_id, "response": response },
        }))
        .await
    }

    async fn respond_error(&mut self, request_id: &str, error: &str) -> Result<()> {
        self.write(&json!({
            "type": "control_response",
            "response": { "subtype": "error", "request_id": request_id, "error": error },
        }))
        .await
    }

    /// What the process last wrote to stderr, trimmed.
    fn stderr_tail(&self) -> String {
        self.stderr.lock().unwrap().trim().to_string()
    }
}

/// The JSON of a user message with `text` and `images`.
fn user_message(text: &str, images: &[ImageSource]) -> Value {
    let mut content: Vec<Value> = images
        .iter()
        .map(|i| json!({ "type": "image", "source": i }))
        .collect();
    if !text.is_empty() || content.is_empty() {
        content.push(json!({ "type": "text", "text": text }));
    }
    json!({
        "type": "user",
        "message": { "role": "user", "content": content },
        "parent_tool_use_id": null,
    })
}

/// A Claude Code tool call as agentex's tool of the same job, so transcripts,
/// diffs and summaries treat it like agentex's own: `Read` → `read` with
/// `path`, `Bash` → `bash`, and so on. Other tools keep their name and input.
pub fn translate(name: &str, input: &Value) -> (String, Value) {
    let mut input = input.clone();
    let rename = |input: &mut Value, from: &str, to: &str| {
        if let Some(obj) = input.as_object_mut()
            && let Some(v) = obj.remove(from)
        {
            obj.insert(to.into(), v);
        }
    };
    let name = match name {
        "Bash" => "bash",
        "Read" => {
            rename(&mut input, "file_path", "path");
            "read"
        }
        "Write" => {
            rename(&mut input, "file_path", "path");
            "write"
        }
        "Edit" => {
            rename(&mut input, "file_path", "path");
            "edit"
        }
        "Glob" => "glob",
        "Grep" => "grep",
        "WebFetch" => "web_fetch",
        "WebSearch" => crate::search::TOOL,
        "TodoWrite" => "todo_write",
        "Task" | "Agent" => {
            // Its `prompt` would show as the row's summary otherwise.
            crate::tools::AGENT_TOOL
        }
        "BashOutput" => "bash_output",
        "KillShell" | "KillBash" => "kill_shell",
        other => return (other.to_string(), input),
    };
    (name.to_string(), input)
}

/// The text of a tool result's `content`: a string, or text blocks.
fn result_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// The rules Claude Code would save, as `Tool(content)` strings.
fn suggested_rules(suggestions: &Value) -> Vec<String> {
    suggestions
        .as_array()
        .into_iter()
        .flatten()
        .filter(|s| s["type"] == "addRules" && s["behavior"] == "allow")
        .flat_map(|s| s["rules"].as_array().cloned().unwrap_or_default())
        .filter_map(|r| {
            let tool = r["toolName"].as_str()?;
            Some(match r["ruleContent"].as_str() {
                Some(c) if !c.is_empty() => format!("{tool}({c})"),
                _ => tool.to_string(),
            })
        })
        .collect()
}

/// The suggested rules, saved to `destination` (`session`, or
/// `localSettings` for the project).
fn rule_updates(suggestions: &Value, destination: &str) -> Value {
    let updates: Vec<Value> = suggestions
        .as_array()
        .into_iter()
        .flatten()
        .filter(|s| s["type"] == "addRules")
        .map(|s| {
            let mut s = s.clone();
            s["destination"] = json!(destination);
            s
        })
        .collect();
    Value::Array(updates)
}

/// Appends `block` to the conversation's last message if it has `role`,
/// else starts a new message.
fn append(history: &mut Vec<Message>, role: Role, block: Block) {
    match history.last_mut() {
        Some(m) if m.role == role && !(role == Role::User && !is_tool_results(m)) => {
            m.content.push(block)
        }
        _ => history.push(Message {
            role,
            content: vec![block],
        }),
    }
}

fn is_tool_results(m: &Message) -> bool {
    m.content
        .iter()
        .all(|b| matches!(b, Block::ToolResult { .. }))
}

/// What a turn's messages do to the session, apart from writing back to the
/// process: collects the history and sends events.
struct Turn<'a> {
    tx: &'a mpsc::UnboundedSender<AgentEvent>,
}

impl Agent {
    /// Runs one turn on Claude Code; see [`Agent::run_turn`].
    pub(crate) async fn run_claude_code(
        &mut self,
        text: String,
        images: Vec<ImageSource>,
        tx: &mpsc::UnboundedSender<AgentEvent>,
        cancel: &CancellationToken,
    ) -> bool {
        let _ = tx.send(AgentEvent::TurnStarted);
        let ok = match self.claude_code_turn(&text, &images, tx, cancel).await {
            Ok(ok) => ok,
            Err(e) => {
                let _ = tx.send(AgentEvent::Error(format!("{e:#}")));
                // A process that failed is started again next turn.
                self.claude = None;
                false
            }
        };
        if let Err(e) = self.save() {
            let _ = tx.send(AgentEvent::Error(format!("could not save session: {e:#}")));
        }
        let _ = tx.send(AgentEvent::TurnEnded);
        ok && !cancel.is_cancelled()
    }

    /// Starts the process if needed, or again if the model or effort changed.
    async fn claude_engine(&mut self) -> Result<&mut Engine> {
        let model = self.provider.model.clone();
        let effort = self.provider.effort.clone();
        let stale = self
            .claude
            .as_ref()
            .is_some_and(|e| e.model != model || e.effort != effort);
        if stale {
            self.claude = None;
        }
        if self.claude.is_none() {
            let engine = Engine::start(
                &self.provider.base_url,
                &self.cwd,
                &model,
                effort.as_deref(),
                self.mode,
                self.engine_session.as_deref(),
            )
            .await?;
            self.claude = Some(engine);
        }
        let mode = self.mode;
        let engine = self.claude.as_mut().expect("started above");
        if engine.mode != mode {
            engine
                .request(json!({ "subtype": "set_permission_mode", "mode": mode_flag(mode) }))
                .await?;
            engine.mode = mode;
        }
        Ok(engine)
    }

    async fn claude_code_turn(
        &mut self,
        text: &str,
        images: &[ImageSource],
        tx: &mpsc::UnboundedSender<AgentEvent>,
        cancel: &CancellationToken,
    ) -> Result<bool> {
        let message = user_message(text, images);
        self.claude_engine().await?.write(&message).await?;
        let mut content: Vec<Block> = images
            .iter()
            .map(|i| Block::Image { source: i.clone() })
            .collect();
        content.push(Block::Text { text: text.into() });
        self.history.push(Message {
            role: Role::User,
            content,
        });
        let turn = Turn { tx };
        let mut interrupted = false;
        let mut deadline: Option<tokio::time::Instant> = None;
        loop {
            let engine = self.claude.as_mut().expect("started above");
            let line = tokio::select! {
                _ = cancel.cancelled(), if !interrupted => {
                    interrupted = true;
                    deadline = Some(tokio::time::Instant::now() + INTERRUPT_GRACE);
                    engine.request(json!({ "subtype": "interrupt" })).await?;
                    continue;
                }
                _ = tokio::time::sleep_until(deadline.unwrap_or_else(tokio::time::Instant::now)),
                    if deadline.is_some() => {
                    // It did not stop: kill it; the next turn resumes it.
                    self.claude = None;
                    return Ok(false);
                }
                line = engine.lines.next_line() => line,
            };
            let line = match line {
                Ok(Some(l)) => l,
                Ok(None) | Err(_) => {
                    let engine = self.claude.take().expect("started above");
                    let mut engine = engine;
                    let status = engine.child.wait().await.ok();
                    let tail = engine.stderr_tail();
                    let mut msg = "Claude Code stopped".to_string();
                    if let Some(s) = status {
                        msg.push_str(&format!(" ({s})"));
                    }
                    if !tail.is_empty() {
                        msg.push_str(&format!(": {tail}"));
                    }
                    if tail.contains("login") || tail.contains("auth") {
                        msg.push_str(&format!("\n{INSTALL_HINT}"));
                    }
                    return Err(anyhow!(msg));
                }
            };
            let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if let Some(done) = self.claude_message(&msg, &turn, cancel).await? {
                return Ok(done && !interrupted);
            }
        }
    }

    /// Handles one message from the process; `Some(ok)` when the turn ended.
    async fn claude_message(
        &mut self,
        msg: &Value,
        turn: &Turn<'_>,
        cancel: &CancellationToken,
    ) -> Result<Option<bool>> {
        let tx = turn.tx;
        // Subagents' own messages stay inside their tool row.
        let nested = !msg["parent_tool_use_id"].is_null();
        match msg["type"].as_str().unwrap_or("") {
            "system" if msg["subtype"] == "init" => {
                if let Some(id) = msg["session_id"].as_str()
                    && self.engine_session.as_deref() != Some(id)
                {
                    self.engine_session = Some(id.to_string());
                    self.save()?;
                }
            }
            "stream_event" if !nested => {
                let ev = &msg["event"];
                if ev["type"] == "content_block_delta" {
                    let d = &ev["delta"];
                    match d["type"].as_str() {
                        Some("text_delta") => {
                            let _ = tx.send(AgentEvent::TextDelta(
                                d["text"].as_str().unwrap_or("").into(),
                            ));
                        }
                        Some("thinking_delta") => {
                            let _ = tx.send(AgentEvent::ThinkingDelta(
                                d["thinking"].as_str().unwrap_or("").into(),
                            ));
                        }
                        _ => {}
                    }
                }
            }
            "assistant" if !nested => {
                let m = &msg["message"];
                let u = &m["usage"];
                let context = [
                    "input_tokens",
                    "cache_creation_input_tokens",
                    "cache_read_input_tokens",
                ]
                .iter()
                .map(|k| u[k].as_u64().unwrap_or(0))
                .sum::<u64>();
                if context > 0 {
                    self.context_tokens = context;
                    let _ = tx.send(AgentEvent::ContextTokens(context));
                }
                for b in m["content"].as_array().into_iter().flatten() {
                    match b["type"].as_str() {
                        Some("text") => {
                            let text = b["text"].as_str().unwrap_or("").to_string();
                            append(&mut self.history, Role::Assistant, Block::Text { text });
                        }
                        Some("thinking") => {
                            let thinking = b["thinking"].as_str().unwrap_or("").to_string();
                            if !thinking.is_empty() {
                                append(
                                    &mut self.history,
                                    Role::Assistant,
                                    Block::Thinking {
                                        thinking,
                                        signature: None,
                                    },
                                );
                            }
                        }
                        Some("tool_use") => {
                            let id = b["id"].as_str().unwrap_or("").to_string();
                            let (name, input) =
                                translate(b["name"].as_str().unwrap_or(""), &b["input"]);
                            if name == "todo_write"
                                && let Ok(todos) =
                                    serde_json::from_value::<Vec<Todo>>(input["todos"].clone())
                            {
                                self.state.todos = todos.clone();
                                let _ = tx.send(AgentEvent::Todos(todos));
                            }
                            let _ = tx.send(AgentEvent::ToolCall {
                                id: id.clone(),
                                summary: crate::tools::summarize_in(&name, &input, &self.cwd),
                                diff: crate::diff::for_call(&name, &input, &self.cwd),
                                name: name.clone(),
                                input: input.clone(),
                                color: None,
                            });
                            append(
                                &mut self.history,
                                Role::Assistant,
                                Block::ToolUse { id, name, input },
                            );
                        }
                        _ => {}
                    }
                }
            }
            "user" if !nested => {
                for b in msg["message"]["content"].as_array().into_iter().flatten() {
                    if b["type"] != "tool_result" {
                        continue;
                    }
                    let id = b["tool_use_id"].as_str().unwrap_or("").to_string();
                    let content = result_text(&b["content"]);
                    let is_error = b["is_error"].as_bool().unwrap_or(false);
                    let _ = tx.send(AgentEvent::ToolResult {
                        id: id.clone(),
                        content: content.clone(),
                        is_error,
                    });
                    append(
                        &mut self.history,
                        Role::User,
                        Block::ToolResult {
                            tool_use_id: id,
                            content,
                            is_error,
                            images: Vec::new(),
                        },
                    );
                }
            }
            "control_request" => {
                let id = msg["request_id"].as_str().unwrap_or("").to_string();
                let req = &msg["request"];
                if req["subtype"] == "can_use_tool" {
                    let response = self.claude_permission(req, tx, cancel).await;
                    self.claude
                        .as_mut()
                        .expect("running")
                        .respond(&id, response)
                        .await?;
                } else {
                    self.claude
                        .as_mut()
                        .expect("running")
                        .respond_error(&id, "not supported by agentex")
                        .await?;
                }
            }
            "result" => {
                let u = &msg["usage"];
                let n = |k: &str| u[k].as_u64().unwrap_or(0);
                self.usage = Usage {
                    input_tokens: self.usage.input_tokens
                        + n("input_tokens")
                        + n("cache_creation_input_tokens"),
                    output_tokens: self.usage.output_tokens + n("output_tokens"),
                    cache_read_tokens: self.usage.cache_read_tokens + n("cache_read_input_tokens"),
                };
                let _ = tx.send(AgentEvent::Usage(self.usage));
                let _ = tx.send(AgentEvent::ContextTokens(self.context_tokens));
                let failed = msg["is_error"].as_bool().unwrap_or(false)
                    || msg["subtype"].as_str().is_some_and(|s| s != "success");
                if failed && !cancel.is_cancelled() {
                    let text = msg["result"]
                        .as_str()
                        .map(String::from)
                        .or_else(|| {
                            msg["errors"].as_array().map(|e| {
                                e.iter()
                                    .filter_map(|v| v.as_str())
                                    .collect::<Vec<_>>()
                                    .join("\n")
                            })
                        })
                        .filter(|t| !t.is_empty())
                        .unwrap_or_else(|| {
                            format!(
                                "Claude Code: {}",
                                msg["subtype"].as_str().unwrap_or("error")
                            )
                        });
                    let _ = tx.send(AgentEvent::Error(text));
                }
                return Ok(Some(!failed));
            }
            _ => {}
        }
        Ok(None)
    }

    /// Asks the user about a `can_use_tool` request; the response to send.
    async fn claude_permission(
        &mut self,
        req: &Value,
        tx: &mpsc::UnboundedSender<AgentEvent>,
        cancel: &CancellationToken,
    ) -> Value {
        let input = req["input"].clone();
        let (name, shown) = translate(req["tool_name"].as_str().unwrap_or(""), &input);
        let suggestions = &req["permission_suggestions"];
        let (reply, rx) = oneshot::channel();
        let _ = tx.send(AgentEvent::PermissionRequest {
            tool: name.clone(),
            summary: crate::tools::summarize_in(&name, &shown, &self.cwd),
            diff: crate::diff::for_call(&name, &shown, &self.cwd),
            allow_always: !suggested_rules(suggestions).is_empty(),
            project_rules: suggested_rules(suggestions),
            subagent: None,
            reply,
        });
        let decision = tokio::select! {
            _ = cancel.cancelled() => Decision::Deny,
            d = rx => d.unwrap_or(Decision::Deny),
        };
        match decision {
            Decision::Allow => json!({ "behavior": "allow", "updatedInput": input }),
            Decision::AllowAlways => json!({
                "behavior": "allow",
                "updatedInput": input,
                "updatedPermissions": rule_updates(suggestions, "session"),
            }),
            Decision::AllowProject => json!({
                "behavior": "allow",
                "updatedInput": input,
                "updatedPermissions": rule_updates(suggestions, "localSettings"),
            }),
            Decision::Deny => json!({
                "behavior": "deny",
                "message": "The user denied this tool call.",
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_follow_model_effort_mode_and_resume() {
        let a = args("default", None, Mode::Default, None);
        assert!(!a.contains(&"--model".to_string()));
        assert!(a.windows(2).any(|w| w == ["--permission-mode", "default"]));
        let a = args("opus", Some("high"), Mode::Bypass, Some("abc"));
        assert!(a.windows(2).any(|w| w == ["--model", "opus"]));
        assert!(a.windows(2).any(|w| w == ["--effort", "high"]));
        assert!(
            a.windows(2)
                .any(|w| w == ["--permission-mode", "bypassPermissions"])
        );
        assert!(a.windows(2).any(|w| w == ["--resume", "abc"]));
    }

    #[test]
    fn tools_translate_to_agentex_names() {
        let (n, i) = translate("Read", &json!({ "file_path": "/a/b.rs" }));
        assert_eq!(n, "read");
        assert_eq!(i, json!({ "path": "/a/b.rs" }));
        let (n, i) = translate(
            "Edit",
            &json!({ "file_path": "x", "old_string": "a", "new_string": "b" }),
        );
        assert_eq!(n, "edit");
        assert_eq!(i["path"], "x");
        assert_eq!(translate("Bash", &json!({})).0, "bash");
        assert_eq!(translate("mcp__x__y", &json!({ "q": 1 })).0, "mcp__x__y");
    }

    #[test]
    fn suggestions_become_rules_and_updates() {
        let s = json!([
            { "type": "addRules", "rules": [{ "toolName": "Bash", "ruleContent": "git status:*" }],
              "behavior": "allow", "destination": "localSettings" },
            { "type": "addDirectories", "directories": ["/x"], "destination": "session" },
        ]);
        assert_eq!(suggested_rules(&s), vec!["Bash(git status:*)"]);
        let u = rule_updates(&s, "session");
        assert_eq!(u.as_array().unwrap().len(), 1);
        assert_eq!(u[0]["destination"], "session");
    }

    #[test]
    fn tool_results_join_and_text_starts_a_message() {
        let mut h = vec![Message::user_text("hi")];
        append(&mut h, Role::Assistant, Block::Text { text: "a".into() });
        append(
            &mut h,
            Role::Assistant,
            Block::ToolUse {
                id: "1".into(),
                name: "bash".into(),
                input: json!({}),
            },
        );
        let result = |id: &str| Block::ToolResult {
            tool_use_id: id.into(),
            content: String::new(),
            is_error: false,
            images: Vec::new(),
        };
        append(&mut h, Role::User, result("1"));
        append(&mut h, Role::User, result("2"));
        assert_eq!(h.len(), 3);
        assert_eq!(h[1].content.len(), 2);
        assert_eq!(h[2].content.len(), 2);
    }

    #[test]
    fn result_text_reads_strings_and_blocks() {
        assert_eq!(result_text(&json!("x")), "x");
        assert_eq!(
            result_text(&json!([{ "type": "text", "text": "a" }, { "type": "text", "text": "b" }])),
            "a\nb"
        );
    }
}
