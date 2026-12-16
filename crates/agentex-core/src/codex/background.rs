//! Codex background task tracking:
//! - Background terminals (`TaskKind::Shell`), confirmed only via
//!   `thread/backgroundTerminals/list` and individually stoppable via
//!   `thread/backgroundTerminals/terminate`. A `commandExecution` `processId`
//!   alone does not prove background execution.
//! - Subagents (`TaskKind::Agent`), observed from explicit `subAgentActivity`
//!   and `collabAgentToolCall` items during a turn. Codex has no per-subagent
//!   stop RPC, so they are read-only (`TaskInfo::can_stop() == false`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::Value;
use tokio::sync::mpsc;

use crate::session::now_ms;
use crate::tasks::{MAX_TASK_OUTPUT, Signal, TaskInfo, TaskKind, tail};

/// Ended Codex tasks kept in the list; oldest ended entries are evicted.
const KEEP_ENDED: usize = 20;

/// Per-turn command output buffers remembered for correlating with newly
/// confirmed background terminals.
const KEEP_ITEM_OUTPUTS: usize = 64;

/// A request from [`crate::SessionHandle::stop_task`] to terminate one Codex
/// background terminal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StopTerminal {
    pub(crate) thread: String,
    pub(crate) process_id: String,
}

/// One live background terminal returned by `thread/backgroundTerminals/list`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BackgroundTerminal {
    pub(crate) item_id: String,
    pub(crate) process_id: String,
    pub(crate) command: String,
}

impl BackgroundTerminal {
    pub(crate) fn parse_list(data: &Value) -> Vec<Self> {
        data.as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| {
                let process_id = v["processId"].as_str()?.trim();
                if process_id.is_empty() {
                    return None;
                }
                let item_id = v["itemId"].as_str().unwrap_or("").trim().to_string();
                let command = v["command"].as_str().unwrap_or("").trim().to_string();
                Some(Self {
                    item_id,
                    process_id: process_id.to_string(),
                    command,
                })
            })
            .collect()
    }
}

/// Codex's session-owned background state and stop receiver.
pub(crate) struct CodexState {
    pub(crate) background: Background,
    pub(crate) stops: BackgroundStops,
}

impl Default for CodexState {
    fn default() -> Self {
        let (background, stops) = Background::new();
        Self { background, stops }
    }
}

/// The session loop's end of [`Background`]: terminal stop requests.
pub(crate) struct BackgroundStops(pub(crate) mpsc::UnboundedReceiver<StopTerminal>);

#[derive(Clone)]
pub(crate) struct Background {
    state: Arc<Mutex<State>>,
    stop: mpsc::UnboundedSender<StopTerminal>,
    signal: Arc<OnceLock<Signal>>,
}

#[derive(Default)]
struct State {
    tasks: Vec<Task>,
    /// Bounded output buffered per `(thread_id, item_id)` during a turn so a
    /// terminal confirmed by `thread/backgroundTerminals/list` gets output
    /// that streamed before the list response arrived.
    item_outputs: HashMap<(String, String), String>,
    item_output_order: VecDeque<(String, String)>,
}

struct Task {
    info: TaskInfo,
    output: Option<String>,
    thread: String,
    /// Present for confirmed background terminals (`TaskKind::Shell`).
    process_id: Option<String>,
    /// `itemId` for correlating `item/commandExecution/outputDelta`.
    item_id: Option<String>,
    /// Whether `stop_task` was requested for this terminal.
    stop_requested: bool,
}

impl State {
    fn prune_ended(&mut self) {
        let mut ended = self.tasks.iter().filter(|t| !t.info.running).count();
        if ended <= KEEP_ENDED {
            return;
        }
        self.tasks.retain(|t| {
            if !t.info.running && ended > KEEP_ENDED {
                ended -= 1;
                false
            } else {
                true
            }
        });
    }

    fn record_item_output(&mut self, key: (String, String), value: String) {
        if !self.item_outputs.contains_key(&key) {
            self.item_output_order.push_back(key.clone());
            while self.item_output_order.len() > KEEP_ITEM_OUTPUTS {
                if let Some(old) = self.item_output_order.pop_front() {
                    self.item_outputs.remove(&old);
                }
            }
        }
        self.item_outputs.insert(key, value);
    }
}

impl Background {
    pub(crate) fn new() -> (Self, BackgroundStops) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            Self {
                state: Arc::new(Mutex::new(State::default())),
                stop: tx,
                signal: Arc::new(OnceLock::new()),
            },
            BackgroundStops(rx),
        )
    }

    pub(crate) fn set_signal(&self, signal: Signal) {
        let _ = self.signal.set(signal);
    }

    fn bump(&self) {
        if let Some(s) = self.signal.get() {
            s.bump();
        }
    }

    fn bump_output(&self) {
        if let Some(s) = self.signal.get() {
            s.bump_output();
        }
    }

    pub(crate) fn list(&self) -> Vec<TaskInfo> {
        self.state
            .lock()
            .unwrap()
            .tasks
            .iter()
            .map(|t| t.info.clone())
            .collect()
    }

    pub(crate) fn output(&self, id: &str) -> Option<String> {
        self.state
            .lock()
            .unwrap()
            .tasks
            .iter()
            .find(|t| t.info.id == id)?
            .output
            .clone()
    }

    /// Requests stopping one Codex background terminal. Returns `false` for
    /// Codex subagents (which have no per-agent stop RPC), ended tasks, or
    /// unknown ids.
    pub(crate) fn stop(&self, id: &str) -> bool {
        let req = {
            let mut state = self.state.lock().unwrap();
            let Some(task) = state
                .tasks
                .iter_mut()
                .find(|t| t.info.id == id && t.info.running)
            else {
                return false;
            };
            let Some(process_id) = task.process_id.clone() else {
                return false;
            };
            task.stop_requested = true;
            StopTerminal {
                thread: task.thread.clone(),
                process_id,
            }
        };
        self.stop.send(req).is_ok()
    }

    pub(crate) fn has_running_terminals(&self, thread: &str) -> bool {
        self.state
            .lock()
            .unwrap()
            .tasks
            .iter()
            .any(|t| t.thread == thread && t.info.kind == TaskKind::Shell && t.info.running)
    }

    pub(crate) fn any_running(&self) -> bool {
        self.state
            .lock()
            .unwrap()
            .tasks
            .iter()
            .any(|t| t.info.running)
    }

    /// Clears all tracked Codex tasks (new conversation or provider switch).
    pub(crate) fn clear(&self) {
        let mut state = self.state.lock().unwrap();
        let had = !state.tasks.is_empty();
        state.tasks.clear();
        state.item_outputs.clear();
        state.item_output_order.clear();
        if had {
            drop(state);
            self.bump();
        }
    }

    /// Drops all running tasks when the Codex connection ends so no stale
    /// running entries remain.
    pub(crate) fn forget_running(&self) {
        let mut state = self.state.lock().unwrap();
        let before = state.tasks.len();
        state.tasks.retain(|t| !t.info.running);
        state.item_outputs.clear();
        state.item_output_order.clear();
        let changed = state.tasks.len() != before;
        drop(state);
        if changed {
            self.bump();
        }
    }

    /// Appends streamed `item/commandExecution/outputDelta` text for `item_id`.
    pub(crate) fn append_item_output(&self, thread: &str, item_id: &str, delta: &str) {
        if item_id.is_empty() || delta.is_empty() {
            return;
        }
        let mut state = self.state.lock().unwrap();
        let key = (thread.to_string(), item_id.to_string());
        let mut buf = state.item_outputs.get(&key).cloned().unwrap_or_default();
        buf.push_str(delta);
        let bounded = tail(&buf, MAX_TASK_OUTPUT).to_string();
        state.record_item_output(key, bounded.clone());

        let mut output_changed = false;
        if let Some(task) = state.tasks.iter_mut().find(|t| {
            t.thread == thread
                && t.info.kind == TaskKind::Shell
                && t.item_id.as_deref() == Some(item_id)
        }) {
            let mut cur = task.output.take().unwrap_or_default();
            cur.push_str(delta);
            let next = tail(&cur, MAX_TASK_OUTPUT).to_string();
            output_changed = true;
            task.output = Some(next);
        }
        drop(state);
        if output_changed {
            self.bump_output();
        }
    }

    /// Records final `aggregatedOutput` from a completed `commandExecution`.
    pub(crate) fn set_item_output(&self, thread: &str, item_id: &str, output: &str) {
        if item_id.is_empty() || output.is_empty() {
            return;
        }
        let bounded = tail(output, MAX_TASK_OUTPUT).to_string();
        let mut state = self.state.lock().unwrap();
        let key = (thread.to_string(), item_id.to_string());
        state.record_item_output(key, bounded.clone());

        let mut output_changed = false;
        if let Some(task) = state.tasks.iter_mut().find(|t| {
            t.thread == thread
                && t.info.kind == TaskKind::Shell
                && t.item_id.as_deref() == Some(item_id)
        }) && task.output.as_deref() != Some(bounded.as_str())
        {
            task.output = Some(bounded);
            output_changed = true;
        }
        drop(state);
        if output_changed {
            self.bump_output();
        }
    }

    /// Reconciles live background terminals for `thread` against a complete
    /// snapshot from `thread/backgroundTerminals/list`.
    pub(crate) fn reconcile_terminals(&self, thread: &str, terminals: &[BackgroundTerminal]) {
        let mut state = self.state.lock().unwrap();
        let mut list_changed = false;
        let mut output_changed = false;
        let active_pids: HashSet<&str> = terminals
            .iter()
            .map(|t| t.process_id.as_str())
            .filter(|s| !s.is_empty())
            .collect();

        for term in terminals {
            if term.process_id.is_empty() {
                continue;
            }
            let id = format!("codex:terminal:{thread}:{}", term.process_id);
            let title = if term.command.is_empty() {
                term.process_id.clone()
            } else {
                term.command.chars().take(256).collect()
            };
            let buffered = if term.item_id.is_empty() {
                None
            } else {
                state
                    .item_outputs
                    .get(&(thread.to_string(), term.item_id.clone()))
                    .cloned()
            };

            if let Some(task) = state.tasks.iter_mut().find(|t| t.info.id == id) {
                let before = task.info.clone();
                if !task.info.running {
                    task.info.running = true;
                    task.info.status.clear();
                    task.info.started_ms = now_ms();
                    task.info.ended_ms = 0;
                    task.stop_requested = false;
                }
                if !term.item_id.is_empty() {
                    task.item_id = Some(term.item_id.clone());
                }
                if task.info.title.is_empty() || task.info.title == term.process_id {
                    task.info.title = title;
                }
                if task.output.is_none()
                    && let Some(out) = buffered
                {
                    task.output = Some(out);
                    output_changed = true;
                }
                if task.info != before {
                    list_changed = true;
                }
            } else {
                let has_out = buffered.is_some();
                state.tasks.push(Task {
                    info: TaskInfo {
                        id,
                        kind: TaskKind::Shell,
                        title,
                        running: true,
                        started_ms: now_ms(),
                        ..Default::default()
                    },
                    output: buffered,
                    thread: thread.to_string(),
                    process_id: Some(term.process_id.clone()),
                    item_id: (!term.item_id.is_empty()).then(|| term.item_id.clone()),
                    stop_requested: false,
                });
                list_changed = true;
                if has_out {
                    output_changed = true;
                }
            }
        }

        for task in &mut state.tasks {
            if task.thread == thread
                && task.info.kind == TaskKind::Shell
                && task.info.running
                && let Some(pid) = task.process_id.as_deref()
                && !active_pids.contains(pid)
            {
                task.info.running = false;
                if task.info.ended_ms == 0 {
                    task.info.ended_ms = now_ms();
                }
                task.info.status = if task.stop_requested {
                    "stopped".into()
                } else {
                    "completed".into()
                };
                list_changed = true;
            }
        }

        state.prune_ended();
        drop(state);
        if output_changed {
            self.bump_output();
        }
        if list_changed {
            self.bump();
        }
    }

    /// Marks a background terminal stopped when `thread/backgroundTerminals/terminate`
    /// confirms `terminated: true`.
    pub(crate) fn mark_terminal_stopped(&self, thread: &str, process_id: &str) {
        let id = format!("codex:terminal:{thread}:{process_id}");
        let mut state = self.state.lock().unwrap();
        let mut changed = false;
        if let Some(task) = state.tasks.iter_mut().find(|t| t.info.id == id)
            && task.info.running
        {
            task.info.running = false;
            task.info.ended_ms = now_ms();
            task.info.status = "stopped".into();
            changed = true;
        }
        state.prune_ended();
        drop(state);
        if changed {
            self.bump();
        }
    }
}

/// Scopes subagent observations to a single Codex turn. On drop (turn end,
/// cancel, or disconnect), unfinished subagent observations are forgotten
/// because Codex has no out-of-turn subagent status subscription. Confirmed
/// background terminals are kept because they persist across turns and are
/// reconciled via `thread/backgroundTerminals/list`.
pub(super) struct Turn(pub Background);

impl Drop for Turn {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap();
        let before = state.tasks.len();
        state
            .tasks
            .retain(|t| !(t.info.kind == TaskKind::Agent && t.info.running));
        state.item_outputs.clear();
        state.item_output_order.clear();
        let changed = state.tasks.len() != before;
        drop(state);
        if changed {
            self.0.bump();
        }
    }
}

impl Turn {
    pub(super) fn observe(&self, thread: &str, item: &Value) {
        match item["type"].as_str() {
            Some("subAgentActivity") => {
                let Some(child) = item["agentThreadId"].as_str() else {
                    return;
                };
                let status = match item["kind"].as_str() {
                    Some("started") => "running",
                    Some("completed") => "completed",
                    Some("interrupted") => "interrupted",
                    _ => return,
                };
                self.update_agent(thread, child, status, item, None);
            }
            Some("collabAgentToolCall") if item["senderThreadId"] == thread => {
                let Some(receivers) = item["receiverThreadIds"].as_array() else {
                    return;
                };
                for child in receivers.iter().filter_map(Value::as_str) {
                    let state = &item["agentsStates"][child];
                    if let Some(status) = state["status"].as_str() {
                        self.update_agent(thread, child, status, item, state["message"].as_str());
                    }
                }
            }
            _ => {}
        }
    }

    fn update_agent(
        &self,
        thread: &str,
        child: &str,
        status: &str,
        item: &Value,
        message: Option<&str>,
    ) {
        if child.is_empty() || child == thread {
            return;
        }
        let status = match status {
            "running" | "pendingInit" => "",
            "interrupted" | "shutdown" => "stopped",
            "errored" => "error",
            "notFound" => "unavailable",
            "completed" => "completed",
            _ => return,
        };
        let id = format!("codex:agent:{thread}:{child}");
        let mut state = self.0.state.lock().unwrap();
        let existing = state.tasks.iter_mut().find(|t| t.info.id == id);
        let running = status.is_empty();
        let task = match existing {
            Some(task) => task,
            None if status == "unavailable" => return,
            None => {
                state.tasks.push(Task {
                    info: TaskInfo {
                        id,
                        kind: TaskKind::Agent,
                        started_ms: now_ms(),
                        ..Default::default()
                    },
                    output: None,
                    thread: thread.to_string(),
                    process_id: None,
                    item_id: None,
                    stop_requested: false,
                });
                state.tasks.last_mut().unwrap()
            }
        };
        let info = &mut task.info;
        let before = info.clone();
        if running && info.ended_ms != 0 {
            info.started_ms = now_ms();
            info.ended_ms = 0;
            task.output = None;
        }
        if !running && info.ended_ms == 0 {
            info.ended_ms = now_ms();
        }
        info.running = running;
        info.status = status.into();
        if item["tool"] == "spawnAgent"
            && let Some(prompt) = item["prompt"].as_str()
        {
            info.title = prompt.chars().take(256).collect();
        }
        if info.title.is_empty() || info.title == child {
            info.title = item["agentPath"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or(child)
                .into();
        }
        if let Some(model) = item["model"].as_str() {
            info.model = model.into();
        }
        let mut output_changed = false;
        if let Some(output) = message.map(|s| tail(s, MAX_TASK_OUTPUT))
            && task.output.as_deref() != Some(output)
        {
            task.output = Some(output.into());
            output_changed = true;
        }
        let list_changed = *info != before;
        state.prune_ended();
        drop(state);
        if output_changed {
            self.0.bump_output();
        }
        if list_changed {
            self.0.bump();
        }
    }
}
