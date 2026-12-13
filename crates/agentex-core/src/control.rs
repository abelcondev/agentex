//! Session control tools, like ZCode's: the main agent can list, read,
//! create, fork, message, wait for, interrupt and rename the other sessions
//! of its workspace.
//!
//! A session the agent creates or sends to runs in this process, in the
//! background, on its own [`SessionHandle`] with its own mode and
//! permissions. Its permission prompts and questions reach the user through
//! the calling session's UI; the tools never answer them. Create and send
//! return an operation, admitted but not finished: `wait_sessions` waits
//! for it. Subagents and the sessions being controlled don't get the tools.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::agent::{AgentEvent, Command, Mode, SessionHandle, StartedSession};
use crate::config::ProviderConfig;
use crate::followup::Followup;
use crate::message::{Block, Message, Role, Usage};
use crate::provider::ToolSpec;
use crate::session::{self, Session};

pub const LIST: &str = "list_sessions";
pub const READ: &str = "read_session";
pub const CREATE: &str = "create_session";
pub const FORK: &str = "fork_session";
pub const SEND: &str = "send_to_session";
pub const WAIT: &str = "wait_sessions";
pub const INTERRUPT: &str = "interrupt_session";
pub const RENAME: &str = "rename_session";

pub const TOOLS: &[&str] = &[LIST, READ, CREATE, FORK, SEND, WAIT, INTERRUPT, RENAME];

const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 200;
const DEFAULT_WAIT_MS: u64 = 30_000;
const MAX_WAIT_MS: u64 = 300_000;
/// The most text one message shows in read_session.
const MESSAGE_CHARS: usize = 2000;

pub fn is_tool(name: &str) -> bool {
    TOOLS.contains(&name)
}

/// The tools that change nothing, and so run without asking.
pub fn read_only(name: &str) -> bool {
    matches!(name, LIST | READ | WAIT)
}

/// ZCode's instructions for every session control tool.
const RULES: &str = "\n\nTarget an existing session by its sessionId. When you do not know the id, find it with list_sessions by title substring; never infer identity from a title or a path.\nCreate or send work only when authorized by the user or an existing delegation. Keep the target session's permissions; this tool never approves its later permission requests.\nAccepted or queued means admitted, not completed. Wait for the returned operation, and surface needs_attention to the user.";

/// The `isolation` parameter of create_session, worded like the `agent`
/// tool's ([`crate::subagents::ISOLATION_DESCRIPTION`]).
pub(crate) const ISOLATION_DESCRIPTION: &str = "Set to \"worktree\" to start the session as a task: in a new git worktree on a branch of its own from the remote's default branch (origin/main, fetched first; your HEAD when there is no origin), so its edits can't collide with yours or with other sessions' (useful for sessions that work in parallel). It starts from what is on origin, not from your uncommitted or unpushed work. It runs as a task session: it carries its prompt to a pull request on its branch, its file edits and shell commands happen in the worktree, and the worktree stays until the task is ended. The result gives the worktree path and branch.";

const SESSION_ID: &str = "The target session id, as list_sessions or another tool result gave it. Take it from a tool result or the user, never invent one.";

pub(crate) fn specs() -> Vec<ToolSpec> {
    let spec = |name: &str, description: &str, schema: Value| ToolSpec {
        name: name.into(),
        description: format!("{description}{RULES}"),
        schema,
    };
    let page = json!({
        "cursor": { "type": "string", "description": "The nextCursor from the previous page of this same call. Omit it for the first page." },
        "limit": { "type": "integer", "minimum": 1, "maximum": MAX_LIMIT }
    });
    let with = |extra: Value| {
        let mut props = page.as_object().unwrap().clone();
        props.extend(extra.as_object().unwrap().clone());
        Value::Object(props)
    };
    let operation = json!({
        "type": "object",
        "properties": {
            "sessionId": { "type": "string", "description": "The id of the session that returned this operation, as given in its result." },
            "commandId": { "type": "string", "description": "Replay the whole `operation` object from the create or send result; do not rebuild it." }
        },
        "required": ["sessionId", "commandId"],
        "additionalProperties": false
    });
    vec![
        spec(
            LIST,
            "List the sessions of this workspace, most recently updated first, with their status (idle, running or needs_attention) and, while one runs, its executionId. `query` filters by case-insensitive title substring, not full-text message search. Does not resume or navigate.",
            json!({
                "type": "object",
                "properties": with(json!({
                    "query": { "type": "string", "description": "A case-insensitive substring of the title." }
                })),
                "additionalProperties": false
            }),
        ),
        spec(
            READ,
            "Read a session summary or bounded history without execution, navigation or marking it read. view=messages lists messages oldest first, each with the `id` fork_session takes.",
            json!({
                "type": "object",
                "properties": with(json!({
                    "sessionId": { "type": "string", "description": SESSION_ID },
                    "view": { "type": "string", "enum": ["summary", "messages"] }
                })),
                "required": ["sessionId", "view"],
                "additionalProperties": false
            }),
        ),
        spec(
            CREATE,
            "Create a session in this workspace and submit its first prompt. It runs in the background with this session's mode. Creation and input admission are reported separately. Does not steal focus.",
            json!({
                "type": "object",
                "properties": {
                    "prompt": { "type": "string", "description": "The first prompt of the new session." },
                    "model": { "type": "string", "description": "A model, either a model of the current provider or `provider/model`. Omit it to use this session's model." },
                    "isolation": { "type": "string", "enum": ["worktree"], "description": ISOLATION_DESCRIPTION }
                },
                "required": ["prompt"],
                "additionalProperties": false
            }),
        ),
        spec(
            FORK,
            "Fork a session at an explicit stable message boundary: the end of an assistant reply that calls no tool. Does not copy running tools, permission approvals, pending inputs, or change workspace files. Does not send a prompt.",
            json!({
                "type": "object",
                "properties": {
                    "sessionId": { "type": "string", "description": SESSION_ID },
                    "atMessage": { "type": "string", "description": "A message id from read_session with view=messages: the `id` of the entry to fork at. Never invent one." }
                },
                "required": ["sessionId", "atMessage"],
                "additionalProperties": false
            }),
        ),
        spec(
            SEND,
            "Submit a prompt to the target session. Busy targets queue it. Preserve the target model, mode and permissions. You cannot send to your own session.",
            json!({
                "type": "object",
                "properties": {
                    "sessionId": { "type": "string", "description": SESSION_ID },
                    "prompt": { "type": "string" }
                },
                "required": ["sessionId", "prompt"],
                "additionalProperties": false
            }),
        ),
        spec(
            WAIT,
            "Wait for the exact create/send operations, using any or all. timeoutMs=0 queries now. Cancelling this wait does not stop target execution. Never wait for your own future completion. Read the result with read_session.",
            json!({
                "type": "object",
                "properties": {
                    "operations": { "type": "array", "items": operation, "minItems": 1, "maxItems": 100 },
                    "mode": { "type": "string", "enum": ["any", "all"] },
                    "timeoutMs": { "type": "integer", "minimum": 0, "maximum": MAX_WAIT_MS, "description": "Default 30000." }
                },
                "required": ["operations", "mode"],
                "additionalProperties": false
            }),
        ),
        spec(
            INTERRUPT,
            "Interrupt only expectedExecutionId. A changed execution is rejected; session history is retained.",
            json!({
                "type": "object",
                "properties": {
                    "sessionId": { "type": "string", "description": SESSION_ID },
                    "expectedExecutionId": { "type": "string", "description": "The executionId reported by list_sessions or wait_sessions for this session. If neither reports one the session is not executing, so there is nothing to interrupt." }
                },
                "required": ["sessionId", "expectedExecutionId"],
                "additionalProperties": false
            }),
        ),
        spec(
            RENAME,
            "Set the target session's title.",
            json!({
                "type": "object",
                "properties": {
                    "sessionId": { "type": "string", "description": SESSION_ID },
                    "title": { "type": "string", "minLength": 1, "maxLength": 1024 }
                },
                "required": ["sessionId", "title"],
                "additionalProperties": false
            }),
        ),
    ]
}

/// The call's one-line summary for the UI.
pub fn summarize(name: &str, input: &Value) -> String {
    let s = |k: &str| input[k].as_str().unwrap_or_default().to_string();
    let short = |t: String| crate::checkpoint::short_prompt(&t);
    match name {
        LIST => s("query"),
        READ => format!("{} ({})", s("sessionId"), s("view")),
        CREATE if input["isolation"].as_str() == Some("worktree") => {
            format!("{} (worktree)", short(s("prompt")))
        }
        CREATE => short(s("prompt")),
        FORK => format!("{} at {}", s("sessionId"), s("atMessage")),
        SEND => format!("to {}: {}", s("sessionId"), short(s("prompt"))),
        WAIT => {
            let n = input["operations"].as_array().map_or(0, Vec::len);
            format!(
                "{n} operation{} ({})",
                if n == 1 { "" } else { "s" },
                s("mode")
            )
        }
        INTERRUPT => s("sessionId"),
        RENAME => format!("{} to \u{201c}{}\u{201d}", s("sessionId"), s("title")),
        _ => String::new(),
    }
}

pub(crate) fn str_arg<'a>(input: &'a Value, key: &str) -> Result<&'a str> {
    input[key]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("missing or invalid string argument '{key}'"))
}

/// Where an operation is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpStatus {
    Queued,
    Running,
    Completed,
    Interrupted,
    Failed,
}

impl OpStatus {
    fn label(self) -> &'static str {
        match self {
            OpStatus::Queued => "queued",
            OpStatus::Running => "running",
            OpStatus::Completed => "completed",
            OpStatus::Interrupted => "interrupted",
            OpStatus::Failed => "failed",
        }
    }

    fn settled(self) -> bool {
        matches!(
            self,
            OpStatus::Completed | OpStatus::Interrupted | OpStatus::Failed
        )
    }
}

struct Op {
    session: String,
    status: OpStatus,
    reason: Option<String>,
}

/// A session running in this process.
struct Live {
    handle: SessionHandle,
    /// Until it is saved: the first prompt's title.
    title: String,
    /// Follow-up id → the operation it carries.
    pending: HashMap<u64, String>,
    /// The operation whose turn is running: its executionId.
    current: Option<String>,
    /// The running turn reported an error.
    error: Option<String>,
    /// The running turn was interrupted through interrupt_session.
    interrupted: bool,
    /// Permission prompts and questions waiting for the user.
    attention: usize,
    /// Its usage when it started running here, and the latest it reported:
    /// what it spent here is the difference.
    usage: (Usage, Usage),
    /// Where its events go on to, for a UI that shows the session (see
    /// [`AgentEvent::SessionStarted`]); closed when that UI let it go.
    view: mpsc::UnboundedSender<AgentEvent>,
    /// The controlling session's events: the session's prompts for the
    /// user, and its [`AgentEvent::SessionStarted`].
    ui: mpsc::UnboundedSender<AgentEvent>,
    /// What a UI needs to show it again: its folder, provider and mode as
    /// it started running here.
    about: (std::path::PathBuf, ProviderConfig, Mode),
}

impl Live {
    /// Gives `ui` a new view of the session, with the conversation as it
    /// was last saved.
    fn reopen(&mut self, id: &str) {
        let (view, events) = mpsc::unbounded_channel();
        self.view = view;
        let saved = Session::load(id).ok();
        let (history, marks, todos, usage) = saved.map_or_else(Default::default, |s| {
            let marks = s
                .checkpoints
                .iter()
                .filter_map(|c| Some((c.message_index?, c.id)))
                .collect();
            (s.history, marks, s.todos, s.usage)
        });
        let (cwd, provider, mode) = self.about.clone();
        let _ = self
            .ui
            .send(AgentEvent::SessionStarted(Box::new(StartedSession {
                session_id: id.to_string(),
                title: self.title.clone(),
                cwd,
                provider,
                mode,
                history,
                marks,
                todos,
                usage,
                handle: self.handle.clone(),
                events,
            })));
    }

    fn status(&self) -> &'static str {
        if self.attention > 0 {
            "needs_attention"
        } else if self.current.is_some() || !self.pending.is_empty() {
            "running"
        } else {
            "idle"
        }
    }
}

#[derive(Default)]
struct State {
    live: HashMap<String, Live>,
    ops: HashMap<String, Op>,
    next: u64,
}

/// The sessions one main agent controls.
#[derive(Clone)]
pub struct Control {
    state: Arc<Mutex<State>>,
    /// Bumped on every change, for wait_sessions.
    changed: Arc<watch::Sender<u64>>,
}

/// A [`Control`] that doesn't keep its sessions alive: the tasks that follow
/// them hold this, so they stop when the controlling session goes away.
#[derive(Clone)]
struct WeakControl {
    state: Weak<Mutex<State>>,
    changed: Arc<watch::Sender<u64>>,
}

impl WeakControl {
    fn upgrade(&self) -> Option<Control> {
        Some(Control {
            state: self.state.upgrade()?,
            changed: self.changed.clone(),
        })
    }
}

impl Default for Control {
    fn default() -> Self {
        Self {
            state: Arc::default(),
            changed: Arc::new(watch::channel(0).0),
        }
    }
}

impl Control {
    fn downgrade(&self) -> WeakControl {
        WeakControl {
            state: Arc::downgrade(&self.state),
            changed: self.changed.clone(),
        }
    }

    fn bump(&self) {
        self.changed.send_modify(|n| *n += 1);
    }

    /// Whether a session started or messaged here is still running a turn,
    /// has prompts queued, or waits for the user.
    pub fn running(&self) -> bool {
        let st = self.state.lock().unwrap();
        st.live.values().any(|l| l.status() != "idle")
    }

    /// Changes whenever a controlled session starts or ends a turn, or
    /// asks for the user: wake who waits for [`Self::running`] to turn
    /// false. Take it before reading `running`, so no change is missed.
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    /// What the sessions started or messaged here have spent while running
    /// here (their own usage before that left out).
    pub fn usage(&self) -> Usage {
        let st = self.state.lock().unwrap();
        let mut total = Usage::default();
        for l in st.live.values() {
            let (base, now) = l.usage;
            total.add(Usage {
                input_tokens: now.input_tokens.saturating_sub(base.input_tokens),
                output_tokens: now.output_tokens.saturating_sub(base.output_tokens),
                cache_read_tokens: now.cache_read_tokens.saturating_sub(base.cache_read_tokens),
            });
        }
        total
    }

    /// Stops the running turn of every session running here.
    pub fn cancel_all(&self) {
        let st = self.state.lock().unwrap();
        for l in st.live.values() {
            l.handle.cancel();
        }
    }

    pub(crate) fn is_live(&self, id: &str) -> bool {
        self.state.lock().unwrap().live.contains_key(id)
    }

    /// `(status, executionId)` of a session; idle when not running here.
    fn status(&self, id: &str) -> (&'static str, Option<String>) {
        match self.state.lock().unwrap().live.get(id) {
            Some(l) => (l.status(), l.current.clone()),
            None => ("idle", None),
        }
    }

    /// Runs `agent` in the background and submits `prompt` to it. Its
    /// prompts for the user go through `ui` (the calling session's events),
    /// and the rest of its events to the UI that shows it, which `ui` gets
    /// as an [`AgentEvent::SessionStarted`] first.
    pub(crate) fn launch(
        &self,
        agent: crate::Agent,
        title: String,
        prompt: String,
        ui: mpsc::UnboundedSender<AgentEvent>,
    ) -> Result<(String, &'static str)> {
        let id = agent.session_id.clone();
        let base = agent.usage;
        let about = (agent.cwd.clone(), agent.provider.clone(), agent.mode);
        let (history, marks, todos) = (
            agent.history.clone(),
            agent.checkpoint_marks(),
            agent.todos().to_vec(),
        );
        let rt = tokio::runtime::Handle::current();
        let (handle, events) = SessionHandle::spawn(&rt, agent);
        let (view, view_events) = mpsc::unbounded_channel();
        let _ = ui.send(AgentEvent::SessionStarted(Box::new(StartedSession {
            session_id: id.clone(),
            title: title.clone(),
            cwd: about.0.clone(),
            provider: about.1.clone(),
            mode: about.2,
            history,
            marks,
            todos,
            usage: base,
            handle: handle.clone(),
            events: view_events,
        })));
        self.state.lock().unwrap().live.insert(
            id.clone(),
            Live {
                handle,
                title,
                pending: HashMap::new(),
                current: None,
                error: None,
                interrupted: false,
                attention: 0,
                usage: (base, base),
                view,
                ui: ui.clone(),
                about,
            },
        );
        rt.spawn(Self::pump(self.downgrade(), id.clone(), events, ui));
        self.submit(&id, prompt)
            .ok_or_else(|| anyhow!("session {id} stopped"))
    }

    /// Queues `prompt` in live session `id`: `(commandId, delivery)`, or
    /// `None` if it is not running here.
    pub(crate) fn submit(&self, id: &str, prompt: String) -> Option<(String, &'static str)> {
        let mut st = self.state.lock().unwrap();
        st.next += 1;
        let command = format!("cmd-{}", st.next);
        let live = st.live.get_mut(id)?;
        // The UI that showed it let it go: hand it over again, before the
        // prompt, so its events from this prompt on show.
        if live.view.is_closed() {
            live.reopen(id);
        }
        let delivery = if live.status() == "idle" {
            "start_now"
        } else {
            "queued"
        };
        // Under the lock, so its FollowupSent can't come first.
        let pending = live.handle.follow_up(prompt.into(), Followup::Queue);
        live.pending.insert(pending.id, command.clone());
        st.ops.insert(
            command.clone(),
            Op {
                session: id.to_string(),
                status: OpStatus::Queued,
                reason: None,
            },
        );
        drop(st);
        self.bump();
        Some((command, delivery))
    }

    /// Follows a live session's events: which operation runs, how its turn
    /// ends, and the prompts for the user, which go on to `ui`.
    async fn pump(
        weak: WeakControl,
        id: String,
        mut events: mpsc::UnboundedReceiver<AgentEvent>,
        ui: mpsc::UnboundedSender<AgentEvent>,
    ) {
        let label = |st: &State| {
            let title = st
                .live
                .get(&id)
                .map(|l| l.title.clone())
                .unwrap_or_default();
            if title.is_empty() {
                format!("session {id}")
            } else {
                format!("session {id} \u{201c}{title}\u{201d}")
            }
        };
        while let Some(ev) = events.recv().await {
            let Some(this) = weak.upgrade() else {
                return;
            };
            let mut guard = this.state.lock().unwrap();
            let who = label(&guard);
            let st = &mut *guard;
            let Some(live) = st.live.get_mut(&id) else {
                return;
            };
            // Follow what changes its operations.
            let mut changed = true;
            match &ev {
                AgentEvent::FollowupSent { id: pending, .. } => {
                    if let Some(cmd) = live.pending.remove(pending) {
                        if let Some(op) = st.ops.get_mut(&cmd) {
                            op.status = OpStatus::Running;
                        }
                        live.current = Some(cmd);
                        live.error = None;
                        live.interrupted = false;
                    }
                }
                AgentEvent::Usage(u) => live.usage.1 = *u,
                AgentEvent::Error(e) if live.current.is_some() => live.error = Some(e.clone()),
                AgentEvent::TurnEnded => {
                    if let Some(cmd) = live.current.take()
                        && let Some(op) = st.ops.get_mut(&cmd)
                    {
                        (op.status, op.reason) = if live.interrupted {
                            (OpStatus::Interrupted, None)
                        } else if let Some(e) = live.error.take() {
                            (OpStatus::Failed, Some(e))
                        } else {
                            (OpStatus::Completed, None)
                        };
                    }
                }
                AgentEvent::FollowupsDropped(dropped) => {
                    for p in dropped {
                        if let Some(cmd) = live.pending.remove(&p.id)
                            && let Some(op) = st.ops.get_mut(&cmd)
                        {
                            op.status = OpStatus::Failed;
                            op.reason = Some(
                                "Not sent: the turn before it failed or was interrupted.".into(),
                            );
                        }
                    }
                }
                AgentEvent::PermissionRequest { .. }
                | AgentEvent::Question { .. }
                | AgentEvent::PlanApproval { .. }
                | AgentEvent::HookReview { .. } => {}
                _ => changed = false,
            }
            // Its prompts for the user go to the controlling session's UI;
            // everything else to the UI that shows the session.
            match ev {
                AgentEvent::PermissionRequest {
                    tool,
                    summary,
                    diff,
                    allow_always,
                    project_rules,
                    subagent,
                    reply,
                } => {
                    live.attention += 1;
                    let who = match subagent {
                        Some(s) => format!("{who}, subagent {s}"),
                        None => who,
                    };
                    let _ = ui.send(AgentEvent::PermissionRequest {
                        tool,
                        summary,
                        diff,
                        allow_always,
                        project_rules,
                        subagent: Some(who),
                        reply: this.relay(&id, reply),
                    });
                }
                AgentEvent::Question {
                    id: q,
                    questions,
                    reply,
                } => {
                    live.attention += 1;
                    let _ = ui.send(AgentEvent::Question {
                        id: q,
                        questions,
                        reply: this.relay(&id, reply),
                    });
                }
                AgentEvent::PlanApproval { id: q, plan, reply } => {
                    live.attention += 1;
                    let _ = ui.send(AgentEvent::PlanApproval {
                        id: q,
                        plan: format!("_From {who}:_\n\n{plan}"),
                        reply: this.relay(&id, reply),
                    });
                }
                AgentEvent::HookReview { hooks, reply } => {
                    live.attention += 1;
                    let _ = ui.send(AgentEvent::HookReview {
                        hooks,
                        reply: this.relay(&id, reply),
                    });
                }
                ev => {
                    let _ = live.view.send(ev);
                }
            }
            drop(guard);
            if changed {
                this.bump();
            }
        }
    }

    /// A reply channel that passes the user's answer on to `reply`, and
    /// counts the prompt as answered when it comes (or is dropped).
    fn relay<T: Send + 'static>(&self, id: &str, reply: oneshot::Sender<T>) -> oneshot::Sender<T> {
        let (tx, rx) = oneshot::channel();
        let weak = self.downgrade();
        let id = id.to_string();
        tokio::spawn(async move {
            if let Ok(answer) = rx.await {
                let _ = reply.send(answer);
            }
            let Some(this) = weak.upgrade() else { return };
            if let Some(l) = this.state.lock().unwrap().live.get_mut(&id) {
                l.attention = l.attention.saturating_sub(1);
            }
            this.bump();
        });
        tx
    }

    /// Waits until the operations settle (`all`) or one does, the timeout
    /// passes or the call is cancelled.
    pub(crate) async fn wait(&self, input: &Value, cancel: &CancellationToken) -> Result<Value> {
        let ops = input["operations"]
            .as_array()
            .filter(|a| !a.is_empty())
            .ok_or_else(|| anyhow!("operations must list at least one operation"))?;
        if ops.len() > 100 {
            bail!("at most 100 operations");
        }
        let ops: Vec<(String, String)> = ops
            .iter()
            .map(|o| {
                Ok((
                    str_arg(o, "sessionId")?.into(),
                    str_arg(o, "commandId")?.into(),
                ))
            })
            .collect::<Result<_>>()?;
        let all = match input["mode"].as_str() {
            Some("all") => true,
            Some("any") => false,
            _ => bail!("mode must be \"any\" or \"all\""),
        };
        let timeout = input["timeoutMs"]
            .as_u64()
            .unwrap_or(DEFAULT_WAIT_MS)
            .min(MAX_WAIT_MS);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout);
        let mut changed = self.changed.subscribe();
        loop {
            changed.borrow_and_update();
            let (snapshot, settled) = self.snapshot(&ops);
            let done = if all {
                settled == ops.len()
            } else {
                settled > 0
            };
            let status = if done {
                Some("completed")
            } else if cancel.is_cancelled() {
                Some("cancelled")
            } else if tokio::time::Instant::now() >= deadline {
                Some("timed_out")
            } else {
                None
            };
            if let Some(status) = status {
                return Ok(json!({ "status": status, "operations": snapshot }));
            }
            tokio::select! {
                _ = changed.changed() => {}
                _ = tokio::time::sleep_until(deadline) => {}
                _ = cancel.cancelled() => {}
            }
        }
    }

    /// The operations as wait_sessions reports them, and how many settled.
    fn snapshot(&self, ops: &[(String, String)]) -> (Vec<Value>, usize) {
        let st = self.state.lock().unwrap();
        let mut settled = 0;
        let list = ops
            .iter()
            .map(|(session, command)| {
                let operation = json!({ "sessionId": session, "commandId": command });
                let Some(op) = st.ops.get(command).filter(|o| &o.session == session) else {
                    settled += 1;
                    return json!({
                        "operation": operation,
                        "status": "unknown",
                        "reason": "No such operation: replay the operation a create or send result returned."
                    });
                };
                if op.status.settled() {
                    settled += 1;
                }
                let live = st.live.get(session);
                let mut v = json!({ "operation": operation, "status": op.status.label() });
                if op.status == OpStatus::Running {
                    if live.is_some_and(|l| l.attention > 0) {
                        v["status"] = "needs_attention".into();
                        v["attention"] = json!({
                            "kind": "approval",
                            "message": "The session waits for the user to answer a prompt."
                        });
                    }
                    v["executionId"] = command.clone().into();
                }
                if let Some(r) = &op.reason {
                    v["reason"] = r.clone().into();
                }
                v
            })
            .collect();
        (list, settled)
    }

    /// Cancels the running turn of session `id` if it is `expected`.
    pub(crate) fn interrupt(&self, id: &str, expected: &str) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        let Some(live) = st.live.get_mut(id) else {
            bail!("session {id} is not executing, so there is nothing to interrupt");
        };
        match &live.current {
            Some(c) if c == expected => {
                live.interrupted = true;
                live.handle.cancel();
                Ok(())
            }
            Some(c) => bail!(
                "the execution changed: session {id} now runs {c}, not {expected}; nothing was interrupted"
            ),
            None => bail!("session {id} is not executing, so there is nothing to interrupt"),
        }
    }

    /// Renames live session `id` through its agent; false if it isn't live.
    pub(crate) fn rename(&self, id: &str, title: &str) -> bool {
        let mut st = self.state.lock().unwrap();
        match st.live.get_mut(id) {
            Some(l) => {
                l.title = title.to_string();
                l.handle.send(Command::Rename(title.to_string()));
                true
            }
            None => false,
        }
    }

    /// A live session's title, which a rename changes before its file does.
    fn live_title(&self, id: &str) -> Option<String> {
        let st = self.state.lock().unwrap();
        st.live.get(id).map(|l| l.title.clone())
    }

    /// Live sessions that have no file yet: `(id, title)`.
    fn unsaved(&self, saved: &[session::SessionMeta]) -> Vec<(String, String)> {
        let st = self.state.lock().unwrap();
        let mut out: Vec<(String, String)> = st
            .live
            .iter()
            .filter(|(id, _)| !saved.iter().any(|m| &m.id == *id))
            .map(|(id, l)| (id.clone(), l.title.clone()))
            .collect();
        out.sort();
        out.reverse();
        out
    }
}

/// `cursor` and `limit` of a paged call: `(offset, limit)`.
fn page(input: &Value) -> Result<(usize, usize)> {
    let offset = match input["cursor"].as_str() {
        None => 0,
        Some(c) => c
            .parse()
            .map_err(|_| anyhow!("invalid cursor: pass the nextCursor of the previous page"))?,
    };
    let limit = input["limit"]
        .as_u64()
        .map_or(DEFAULT_LIMIT, |l| (l as usize).clamp(1, MAX_LIMIT));
    Ok((offset, limit))
}

fn iso(ms: u64) -> String {
    chrono::DateTime::from_timestamp_millis(ms as i64)
        .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_default()
}

/// list_sessions: the workspace's sessions. `own` is the calling session,
/// which is running (it is making this call).
pub(crate) fn list(
    control: &Control,
    cwd: &std::path::Path,
    own: (&str, &str),
    input: &Value,
) -> Result<String> {
    let (own, own_title) = own;
    let (offset, limit) = page(input)?;
    let query = input["query"].as_str().unwrap_or_default().to_lowercase();
    let saved = session::list_workspace(cwd);
    let mut rows: Vec<Value> = Vec::new();
    let mut row = |id: &str, title: &str, updated: Option<u64>| {
        if !title.to_lowercase().contains(&query) {
            return;
        }
        let (status, execution) = if id == own {
            ("running", None)
        } else {
            control.status(id)
        };
        let mut v = json!({ "sessionId": id, "title": title, "status": status });
        if let Some(ms) = updated {
            v["updatedAt"] = iso(ms).into();
        }
        if let Some(e) = execution {
            v["executionId"] = e.into();
        }
        if id == own {
            v["current"] = true.into();
        }
        rows.push(v);
    };
    if !saved.iter().any(|m| m.id == own) {
        row(own, own_title, None);
    }
    for (id, title) in control.unsaved(&saved) {
        row(&id, &title, None);
    }
    for m in &saved {
        let title = control.live_title(&m.id).unwrap_or_else(|| m.title.clone());
        row(&m.id, &title, Some(m.updated_at));
    }
    let total = rows.len();
    let sessions: Vec<Value> = rows.into_iter().skip(offset).take(limit).collect();
    let mut out = json!({ "sessions": sessions });
    if offset + limit < total {
        out["nextCursor"] = (offset + limit).to_string().into();
    }
    Ok(serde_json::to_string_pretty(&out)?)
}

/// Loads session `id`, which must belong to the workspace `cwd`: run there,
/// or created from there in a worktree of its own.
pub(crate) fn load(id: &str, cwd: &std::path::Path) -> Result<Session> {
    let s = Session::load(id)?;
    if s.cwd != cwd && s.workspace.as_deref() != Some(cwd) {
        bail!(
            "session {id} belongs to another workspace ({}); only this workspace's sessions can be controlled",
            s.cwd.display()
        );
    }
    Ok(s)
}

/// read_session.
pub(crate) fn read(
    control: &Control,
    cwd: &std::path::Path,
    own: &str,
    input: &Value,
) -> Result<String> {
    let id = str_arg(input, "sessionId")?;
    let view = input["view"].as_str().unwrap_or("summary");
    let saved = match load(id, cwd) {
        Ok(s) => Some(s),
        // Created here and not saved yet.
        Err(_) if control.is_live(id) => None,
        Err(e) => return Err(e),
    };
    let (status, execution) = if id == own {
        ("running", None)
    } else {
        control.status(id)
    };
    match view {
        "summary" => {
            let mut v = json!({ "sessionId": id, "status": status });
            if let Some(s) = &saved {
                v["title"] = s.title.clone().into();
                v["model"] = format!("{}/{}", s.provider, s.model).into();
                v["mode"] = s.mode.id().into();
                v["messages"] = s.history.len().into();
                v["createdAt"] = iso(s.created_at).into();
                v["updatedAt"] = iso(s.updated_at).into();
                if let Some(last) = last_reply(&s.history) {
                    v["lastReply"] = last.into();
                }
            } else {
                v["title"] = control
                    .state
                    .lock()
                    .unwrap()
                    .live
                    .get(id)
                    .map(|l| l.title.clone())
                    .unwrap_or_default()
                    .into();
                v["messages"] = 0.into();
            }
            if let Some(e) = execution {
                v["executionId"] = e.into();
            }
            Ok(serde_json::to_string_pretty(
                &json!({ "view": "summary", "summary": v }),
            )?)
        }
        "messages" => {
            let (offset, limit) = page(input)?;
            let history = saved.map(|s| s.history).unwrap_or_default();
            let entries = entries(&history);
            let total = entries.len();
            let messages: Vec<Value> = entries.into_iter().skip(offset).take(limit).collect();
            let mut out = json!({ "view": "messages", "sessionId": id, "messages": messages });
            if offset + limit < total {
                out["nextCursor"] = (offset + limit).to_string().into();
            }
            Ok(serde_json::to_string_pretty(&out)?)
        }
        other => bail!("view must be \"summary\" or \"messages\", not \"{other}\""),
    }
}

/// The text of the last assistant reply, shortened.
fn last_reply(history: &[Message]) -> Option<String> {
    history
        .iter()
        .rev()
        .filter(|m| m.role == Role::Assistant)
        .find_map(|m| {
            let text = text_of(m);
            (!text.is_empty()).then(|| clip(&text))
        })
}

fn clip(text: &str) -> String {
    match text.char_indices().nth(MESSAGE_CHARS) {
        Some((i, _)) => format!("{}… [truncated]", &text[..i]),
        None => text.to_string(),
    }
}

/// A message's visible text: its text blocks (not hidden ones), tool calls
/// and tool results.
fn text_of(m: &Message) -> String {
    let parts: Vec<String> = m
        .content
        .iter()
        .filter_map(|b| match b {
            Block::Text { text } if m.role == Role::User && session::is_hidden(text) => None,
            Block::Text { text } => Some(text.clone()),
            Block::ToolUse { name, input, .. } => Some(format!(
                "[tool call] {name} {}",
                crate::tools::summarize(name, input)
            )),
            Block::ToolResult {
                content, is_error, ..
            } => Some(format!(
                "[tool {}] {}",
                if *is_error { "error" } else { "result" },
                crate::checkpoint::short_prompt(content)
            )),
            _ => None,
        })
        .collect();
    parts.join("\n").trim().to_string()
}

/// read_session's messages: `m<index>` ids, so fork_session can name one.
fn entries(history: &[Message]) -> Vec<Value> {
    history
        .iter()
        .enumerate()
        .filter_map(|(i, m)| {
            let text = text_of(m);
            if text.is_empty() {
                return None;
            }
            let tool_results = m
                .content
                .iter()
                .all(|b| matches!(b, Block::ToolResult { .. }));
            let role = match m.role {
                Role::Assistant => "assistant",
                Role::User if tool_results => "tool",
                Role::User => "user",
            };
            Some(json!({ "id": format!("m{i}"), "role": role, "text": clip(&text) }))
        })
        .collect()
}

/// The session fork_session makes of `parent`, up to and including message
/// `at` (an assistant reply that calls no tool). Not saved.
pub(crate) fn fork(parent: &Session, at: &str) -> Result<Session> {
    let index: usize = at
        .strip_prefix('m')
        .and_then(|n| n.parse().ok())
        .filter(|&i| i < parent.history.len())
        .ok_or_else(|| {
            anyhow!(
                "no message {at} in session {}: take an id from read_session with view=messages",
                parent.id
            )
        })?;
    let m = &parent.history[index];
    if m.role != Role::Assistant || m.content.iter().any(|b| matches!(b, Block::ToolUse { .. })) {
        bail!(
            "message {at} is not a stable boundary: fork at an assistant reply that calls no tool"
        );
    }
    let now = session::now_ms();
    let history = parent.history[..=index].to_vec();
    Ok(Session {
        id: session::new_id(),
        cwd: parent.cwd.clone(),
        title: session::derived_title(&history, &parent.title),
        custom_title: None,
        provider: parent.provider.clone(),
        model: parent.model.clone(),
        mode: parent.mode,
        pre_plan_mode: parent.pre_plan_mode,
        created_at: now,
        updated_at: now,
        usage: Default::default(),
        checkpoints: parent
            .checkpoints
            .iter()
            .filter(|c| c.message_index.is_some_and(|i| i < history.len()))
            .cloned()
            .collect(),
        rewind_notices: vec![session::fork_notice_at(&parent.id, at)],
        todos: Vec::new(),
        engine_session: None,
        workspace: parent.workspace.clone(),
        history,
    })
}

/// create_session's `isolation: "worktree"`: a task worktree for a session
/// whose first prompt is `prompt`, from the repository holding `cwd`, made
/// and recorded as a task's ([`crate::worktree::create`] and
/// [`crate::worktree::record`]), so the session in it is a task session.
pub(crate) async fn task_worktree(
    cwd: std::path::PathBuf,
    prompt: String,
) -> Result<crate::worktree::Created> {
    use crate::worktree;
    // Unit tests leave the user's config out.
    let root = (!cfg!(test)).then(crate::config::worktrees_dir).flatten();
    tokio::task::spawn_blocking(move || {
        if worktree::Repo::of(&cwd).is_err() {
            bail!(
                "isolation \"worktree\" needs a git repository, and {} is not in one; create the session without isolation",
                cwd.display()
            );
        }
        let made = worktree::create(&cwd, &prompt, root.as_deref())
            .map_err(|e| anyhow!("could not make the session's worktree: {e}"))?;
        if let Ok(main) = worktree::main_checkout(&made.path) {
            worktree::record(&made.path, &main, &made.branch);
        }
        Ok(made)
    })
    .await
    .map_err(|e| anyhow!("could not make the session's worktree: {e}"))?
}

/// The result of create_session or send_to_session; `worktree` is the task
/// worktree create_session made for the session.
pub(crate) fn admitted(
    id: &str,
    command: &str,
    delivery: &str,
    created: bool,
    worktree: Option<&crate::worktree::Created>,
) -> String {
    let operation = json!({ "sessionId": id, "commandId": command });
    let v = if created {
        let mut v = json!({
            "creation": "created",
            "firstInput": "accepted",
            "delivery": delivery,
            "sessionId": id,
            "operation": operation
        });
        if let Some(w) = worktree {
            v["worktree"] = json!({
                "path": w.path,
                "branch": w.branch,
                "base": w.base,
            });
            if let Some(note) = &w.note {
                v["worktree"]["note"] = note.clone().into();
            }
        }
        v
    } else {
        json!({
            "admission": "accepted",
            "delivery": delivery,
            "sessionId": id,
            "operation": operation
        })
    };
    serde_json::to_string_pretty(&v).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::Mode;

    fn assistant(blocks: Vec<Block>) -> Message {
        Message {
            role: Role::Assistant,
            content: blocks,
        }
    }

    fn parent() -> Session {
        let text = |t: &str| Block::Text { text: t.into() };
        Session {
            id: "p".into(),
            cwd: "/w".into(),
            title: "fix it".into(),
            custom_title: None,
            provider: "x".into(),
            model: "m".into(),
            mode: Mode::Default,
            pre_plan_mode: None,
            created_at: 0,
            updated_at: 0,
            usage: Default::default(),
            history: vec![
                Message::user_text("fix it"),
                assistant(vec![
                    text("looking"),
                    Block::ToolUse {
                        id: "t1".into(),
                        name: "read".into(),
                        input: json!({ "path": "a.rs" }),
                    },
                ]),
                Message {
                    role: Role::User,
                    content: vec![Block::ToolResult {
                        tool_use_id: "t1".into(),
                        content: "fn main() {}".into(),
                        is_error: false,
                        images: Vec::new(),
                        output: None,
                    }],
                },
                assistant(vec![text("done")]),
                Message::user_text("now test it"),
            ],
            checkpoints: Vec::new(),
            rewind_notices: Vec::new(),
            todos: Vec::new(),
            engine_session: None,
            workspace: None,
        }
    }

    #[test]
    fn entries_name_messages_by_index() {
        let e = entries(&parent().history);
        let ids: Vec<&str> = e.iter().map(|v| v["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["m0", "m1", "m2", "m3", "m4"]);
        assert_eq!(e[1]["text"], "looking\n[tool call] read a.rs");
        assert_eq!(e[2]["role"], "tool");
        assert_eq!(e[3]["role"], "assistant");
    }

    #[test]
    fn fork_only_at_a_stable_reply() {
        let p = parent();
        let f = fork(&p, "m3").unwrap();
        assert_eq!(f.history.len(), 4);
        assert_ne!(f.id, p.id);
        assert!(session::is_hidden(&f.rewind_notices[0]));
        assert!(f.rewind_notices[0].contains("parentSessionId: p"));
        for bad in ["m1", "m2", "m4", "m9", "3", "x"] {
            assert!(fork(&p, bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn create_offers_worktree_isolation() {
        let specs = specs();
        let create = specs.iter().find(|s| s.name == CREATE).unwrap();
        let isolation = &create.schema["properties"]["isolation"];
        assert_eq!(isolation["enum"], json!(["worktree"]));
        assert!(
            isolation["description"]
                .as_str()
                .unwrap()
                .contains("origin/main")
        );
        assert_eq!(create.schema["required"], json!(["prompt"]));
        assert_eq!(
            summarize(
                CREATE,
                &json!({ "prompt": "fix it", "isolation": "worktree" })
            ),
            "fix it (worktree)"
        );
        assert_eq!(summarize(CREATE, &json!({ "prompt": "fix it" })), "fix it");
    }

    #[tokio::test]
    async fn a_task_worktree_needs_a_repository() {
        let dir = std::env::temp_dir().join(format!("agentex-ctl-nogit-{}", session::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let err = task_worktree(dir.clone(), "fix it".into())
            .await
            .unwrap_err()
            .to_string();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(err.contains("needs a git repository"), "{err}");
        assert!(err.contains("without isolation"), "{err}");
    }

    #[test]
    fn page_reads_cursor_and_limit() {
        assert_eq!(page(&json!({})).unwrap(), (0, DEFAULT_LIMIT));
        assert_eq!(
            page(&json!({ "cursor": "50", "limit": 999 })).unwrap(),
            (50, MAX_LIMIT)
        );
        assert!(page(&json!({ "cursor": "x" })).is_err());
    }

    #[tokio::test]
    async fn wait_reports_unknown_and_times_out() {
        let c = Control::default();
        c.state.lock().unwrap().ops.insert(
            "cmd-1".into(),
            Op {
                session: "s".into(),
                status: OpStatus::Running,
                reason: None,
            },
        );
        let cancel = CancellationToken::new();
        let op = |cmd: &str| json!({ "sessionId": "s", "commandId": cmd });
        let v = c
            .wait(
                &json!({ "operations": [op("cmd-1")], "mode": "all", "timeoutMs": 0 }),
                &cancel,
            )
            .await
            .unwrap();
        assert_eq!(v["status"], "timed_out");
        assert_eq!(v["operations"][0]["status"], "running");
        assert_eq!(v["operations"][0]["executionId"], "cmd-1");
        let v = c
            .wait(
                &json!({ "operations": [op("cmd-1"), op("nope")], "mode": "any", "timeoutMs": 0 }),
                &cancel,
            )
            .await
            .unwrap();
        assert_eq!(v["status"], "completed");
        assert_eq!(v["operations"][1]["status"], "unknown");
        // A change wakes the wait up.
        let c2 = c.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            c2.state
                .lock()
                .unwrap()
                .ops
                .get_mut("cmd-1")
                .unwrap()
                .status = OpStatus::Completed;
            c2.bump();
        });
        let v = c
            .wait(
                &json!({ "operations": [op("cmd-1")], "mode": "all", "timeoutMs": 5000 }),
                &cancel,
            )
            .await
            .unwrap();
        assert_eq!(v["status"], "completed");
        assert_eq!(v["operations"][0]["status"], "completed");
    }
}
