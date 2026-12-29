//! The Codex engine: a session that runs on the user's ChatGPT subscription
//! through the official Codex CLI, `codex app-server`, unmodified.
//!
//! agentex never reads, stores or sends OpenAI credentials: the CLI owns the
//! login (`codex login`) and runs the agent loop and its own tools. agentex
//! talks to it over stdin/stdout in JSON-RPC 2.0 (`codex app-server`, reusing
//! the stdio transport in [`crate::acp`]) and turns its v2 notifications into
//! [`AgentEvent`]s, so the UIs show it like any other session.
//!
//! One `codex app-server` process serves a session and is kept between turns.
//! The model, effort, approval policy, sandbox policy and plan mode are passed
//! on each `turn/start`; a saved session is reopened with `thread/resume`.
//! A message the user sends meanwhile joins the running turn with `turn/steer`.

pub(crate) mod background;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::acp::{self, Incoming};
use crate::agent::{Agent, AgentEvent, Decision, Mode};
use crate::ask::{Choice, Question};
use crate::claude_code::{Model, append};
use crate::image::ImageSource;
use crate::mcp::ServerConfig;
use crate::message::{Block, Message, Role, Usage};
use crate::own_mcp::{Server, Setup, Status as ServerStatus};
use crate::tools::Todo;

/// Fallback models offered for the engine until `model/list` discovers the
/// account's catalog: `default` leaves Codex's own choice.
pub const MODELS: [&str; 4] = ["default", "gpt-5.4", "gpt-5.3-codex", "gpt-5.4-mini"];

/// The reasoning efforts Codex accepts, lowest first.
pub const EFFORTS: [&str; 6] = ["none", "minimal", "low", "medium", "high", "xhigh"];

/// Tells of the account's usage limits, in no thread.
const RATE_LIMITS: &str = "account/rateLimits/updated";

/// How long starting or resuming a thread (or compacting) may take.
const START_TIMEOUT: Duration = Duration::from_secs(120);

/// How long Codex may take to answer a `turn/steer` once its turn ended.
const STEER_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a quick metadata request (`account/read`, `model/list`) may take.
const META_TIMEOUT: Duration = Duration::from_secs(30);

const SIGN_IN_HINT: &str = "Sign in to Codex in Settings › Providers, or run `codex login`.";

const INSTALL_HINT: &str =
    "Install the Codex CLI (https://github.com/openai/codex) and sign in with `codex login`.";

/// Arguments passed to `codex` when launching the app-server.
pub(crate) const APP_SERVER_ARGS: [&str; 3] = ["app-server", "-c", "thread_unload_delay_secs=0"];

/// The executable a provider's `base_url` names: `codex` when empty.
pub fn program(base_url: &str) -> &str {
    match base_url.trim() {
        "" => "codex",
        p => p,
    }
}

/// Whether Codex is installed and signed in, for Settings.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    /// `codex --version`; `None` when it could not be run.
    pub version: Option<String>,
    pub logged_in: bool,
    /// The account or sign-in method, as `codex login status` reports it.
    pub account: Option<String>,
    /// Why the status is unknown.
    pub error: Option<String>,
}

impl Status {
    /// One line for the user.
    pub fn summary(&self) -> String {
        let Some(version) = &self.version else {
            return format!(
                "Codex not found{}. {INSTALL_HINT}",
                self.error
                    .as_deref()
                    .map(|e| format!(" ({e})"))
                    .unwrap_or_default()
            );
        };
        if !self.logged_in {
            return format!("Codex {version}: not signed in. Sign in to use your subscription.");
        }
        let mut s = format!("Codex {version}: signed in");
        if let Some(a) = &self.account {
            if a.contains('@') {
                s.push_str(&format!(" as {a}"));
            } else {
                s.push_str(&format!(" ({a})"));
            }
        }
        s.push('.');
        s
    }
}

/// Parses an account or sign-in method from `codex login status` output
/// (e.g. `Logged in using ChatGPT` or `Logged in as user@example.com`).
fn parse_login_status(out: &str) -> Option<String> {
    for line in out.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Logged in using ") {
            let val = rest.trim_end_matches('.').trim();
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
        if let Some(rest) = trimmed.strip_prefix("Logged in as ") {
            let val = rest
                .split(" (")
                .next()
                .unwrap_or(rest)
                .trim_end_matches('.')
                .trim();
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

/// Runs `program args` with a timeout: whether it succeeded, and its stdout
/// and stderr.
async fn run_cli(program: &str, args: &[&str]) -> Result<(bool, String, String)> {
    let out = tokio::time::timeout(
        Duration::from_secs(20),
        tokio::process::Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("timed out")??;
    Ok((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).trim().to_string(),
        String::from_utf8_lossy(&out.stderr).trim().to_string(),
    ))
}

/// Asks the `codex` at `base_url` whether it is installed and signed in.
/// Only the CLI's own status command is run; no credentials are read.
pub async fn status(base_url: &str) -> Status {
    let program = program(base_url);
    let mut status = Status::default();
    match run_cli(program, &["--version"]).await {
        Ok((true, v, _)) => {
            status.version = Some(v.split_whitespace().last().unwrap_or(&v).to_string());
        }
        Ok((false, _, err)) => {
            status.error = Some(err);
            return status;
        }
        Err(e) => {
            status.error = Some(format!("{e:#}"));
            return status;
        }
    }
    match run_cli(program, &["login", "status"]).await {
        Ok((ok, out, err)) => {
            status.logged_in = ok;
            let combined = if out.is_empty() { &err } else { &out };
            status.account = ok.then(|| parse_login_status(combined)).flatten();
        }
        Err(e) => status.error = Some(format!("{e:#}")),
    }
    status
}

/// Where the models `codex` offers are kept, so the UIs can name them before a
/// session runs.
fn models_path() -> PathBuf {
    crate::config::config_dir().join("codex-models.json")
}

/// The models Codex offers, with its names for them, as a session or
/// [`list_models`] last saw them.
pub fn models() -> Arc<Vec<Model>> {
    crate::claude_code::models_at(&models_path())
}

/// Codex's display name for model `id`, when it has told us.
pub fn model_name(id: &str) -> Option<String> {
    models()
        .iter()
        .find(|m| m.value == id)
        .map(|m| m.display_name.clone())
}

/// Performs the `initialize` + `initialized` handshake on a freshly spawned
/// `codex app-server` client.
pub(crate) async fn handshake(client: &mut acp::Client, timeout: Duration) -> Result<Value> {
    let resp = client
        .call(
            "initialize",
            json!({
                "clientInfo": {
                    "name": "agentex",
                    "title": "agentex",
                    "version": env!("CARGO_PKG_VERSION"),
                },
                "capabilities": {
                    "experimentalApi": true,
                },
            }),
            timeout,
        )
        .await?;
    client.notify("initialized", Value::Null).await?;
    Ok(resp)
}

/// Parses one page of `model/list` entries into [`Model`]s.
fn parse_model_page(data: &Value) -> Vec<Model> {
    data.as_array()
        .into_iter()
        .flatten()
        .filter(|m| !m["hidden"].as_bool().unwrap_or(false))
        .filter_map(|m| {
            let value = m["model"].as_str().or_else(|| m["id"].as_str())?.trim();
            if value.is_empty() {
                return None;
            }
            let display_name = m["displayName"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(value)
                .to_string();
            let description = m["description"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from);
            Some(Model {
                value: value.to_string(),
                display_name,
                resolved: None,
                description,
            })
        })
        .collect()
}

/// Fetches all pages from `model/list` on an initialized client.
async fn fetch_models(client: &mut acp::Client) -> Result<Vec<Model>> {
    let mut all = Vec::new();
    let mut seen = HashSet::new();
    let mut cursor: Option<String> = None;
    loop {
        let mut params = json!({ "includeHidden": false });
        if let Some(c) = &cursor {
            params["cursor"] = json!(c);
        }
        let resp = client.call("model/list", params, META_TIMEOUT).await?;
        for m in parse_model_page(&resp["data"]) {
            if seen.insert(m.value.clone()) {
                all.push(m);
            }
        }
        match resp["nextCursor"].as_str().filter(|c| !c.is_empty()) {
            Some(next) if cursor.as_deref() != Some(next) => cursor = Some(next.to_string()),
            _ => break,
        }
    }
    Ok(all)
}

/// Asks `codex app-server`'s `model/list` which models the account offers,
/// and remembers them for [`models`]. Nothing is billed.
pub async fn list_models(base_url: &str) -> Result<Vec<Model>> {
    let program = program(base_url);
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut client = acp::Client::spawn(program, &APP_SERVER_ARGS, &cwd, "Codex")
        .with_context(|| INSTALL_HINT.to_string())?;
    handshake(&mut client, META_TIMEOUT).await?;
    check_account(&mut client).await?;
    let models = fetch_models(&mut client).await.map_err(signed_in)?;
    if models.is_empty() {
        return Err(anyhow!("`{program}` listed no models. {SIGN_IN_HINT}"));
    }
    crate::claude_code::remember_models_at(&models_path(), &models);
    Ok(models)
}

/// Verifies the account is signed in via `account/read` when the server
/// requires OpenAI auth.
async fn check_account(client: &mut acp::Client) -> Result<()> {
    let resp = match client
        .call(
            "account/read",
            json!({ "refreshToken": false }),
            META_TIMEOUT,
        )
        .await
    {
        Ok(r) => r,
        // Older or custom servers without `account/read`: let `thread/start`
        // report any auth failure.
        Err(e)
            if e.downcast_ref::<acp::RpcError>()
                .is_some_and(|r| r.code == acp::METHOD_NOT_FOUND) =>
        {
            return Ok(());
        }
        Err(e) => return Err(signed_in(e)),
    };
    if resp["requiresOpenaiAuth"].as_bool().unwrap_or(false) && resp["account"].is_null() {
        return Err(anyhow!("Codex is not signed in. {SIGN_IN_HINT}"));
    }
    Ok(())
}

/// Codex `config` overrides for agentex's MCP servers (including the local
/// chat's [`crate::bridge`]), and for the ones of its own (`own`): off if it
/// may not run them, else asking about every call. Codex merges them into its configuration: a server of
/// agentex's whose name it already has gets another, as the two definitions
/// would be mixed. Also returns those names, with the ones they stand for.
pub fn mcp_config(
    servers: &BTreeMap<String, ServerConfig>,
    bridge: Option<&str>,
    own: &[Server],
) -> (Option<Value>, BTreeMap<String, String>) {
    let mut map = crate::own_mcp::codex_config(own);
    let mut renamed = BTreeMap::new();
    let ours: Vec<String> = servers
        .keys()
        .map(|n| crate::own_mcp::clean_name(n))
        .collect();
    let mut free = |name: String| -> String {
        let mut free = name.clone();
        let theirs = |n: &String| own.iter().any(|s| s.name == *n);
        while theirs(&free) || free != name && (ours.contains(&free) || renamed.contains_key(&free))
        {
            free.push_str("_agentex");
        }
        if free != name {
            renamed.insert(free.clone(), name);
        }
        free
    };
    for (name, s) in servers {
        let key = free(crate::own_mcp::clean_name(name));
        let mut entry = json!({
            "command": s.command,
            "args": s.args,
        });
        if !s.env.is_empty() {
            entry["env"] = json!(s.env);
        }
        map.insert(key, entry);
    }
    if let Some(url) = bridge {
        map.insert(free(crate::bridge::SERVER.into()), json!({ "url": url }));
    }
    let config = (!map.is_empty()).then(|| json!({ "mcp_servers": Value::Object(map) }));
    (config, renamed)
}

/// Codex's configuration for `cwd`, by layer (`config/read`).
async fn config_layers(client: &mut acp::Client, cwd: &Path) -> Result<Value> {
    let params = json!({ "cwd": cwd, "includeLayers": true });
    let read = client.call("config/read", params, START_TIMEOUT).await?;
    if !read["layers"].is_array() {
        return Err(anyhow!(
            "this version doesn't say where its settings come from"
        ));
    }
    Ok(read)
}

/// [`config_layers`] of a process of its own, which starts no MCP server.
pub(crate) async fn read_config(base_url: &str, cwd: &Path) -> Result<Value> {
    let mut client = acp::Client::spawn(program(base_url), &APP_SERVER_ARGS, cwd, "Codex")
        .with_context(|| INSTALL_HINT.to_string())?;
    let read = async {
        handshake(&mut client, START_TIMEOUT).await?;
        config_layers(&mut client, cwd).await
    }
    .await;
    let _ = client.terminate().await;
    read
}

/// The MCP servers Codex has of its own for `cwd`. One that can't list them
/// (`None`) may still run when none is to be left off.
async fn own_servers(
    client: &mut acp::Client,
    cwd: &Path,
    setup: &Setup,
    managed: &[String],
) -> Result<Option<Vec<Server>>> {
    match config_layers(client, cwd).await {
        Ok(read) => Ok(Some(crate::own_mcp::codex(setup, cwd, managed, &read))),
        Err(_) if setup.inherit.codex && !crate::own_mcp::codex_project_files(cwd) => Ok(None),
        Err(e) => Err(e.context(
            "Codex wasn't started: agentex can't tell which MCP servers it would run. Update Codex",
        )),
    }
}

/// Maps agentex's mode (and local read-only state) to Codex's `approvalPolicy`
/// and `SandboxMode` (for `thread/start` / `thread/resume`).
fn thread_policy(mode: Mode, local_read_only: bool) -> (&'static str, &'static str) {
    if local_read_only {
        return ("untrusted", "read-only");
    }
    match mode {
        Mode::Plan => ("on-request", "read-only"),
        Mode::Default | Mode::AcceptEdits => ("untrusted", "workspace-write"),
        // Full access still routes commands through agentex, which allows
        // them, so leaving it in the middle of a turn asks again at once.
        Mode::Bypass => ("untrusted", "danger-full-access"),
    }
}

/// Maps agentex's mode (and local read-only state) to Codex's `approvalPolicy`
/// and `SandboxPolicy` (for `turn/start`).
fn turn_policy(mode: Mode, local_read_only: bool) -> (&'static str, Value) {
    if local_read_only {
        return ("untrusted", json!({ "type": "readOnly" }));
    }
    match mode {
        Mode::Plan => ("on-request", json!({ "type": "readOnly" })),
        Mode::Default | Mode::AcceptEdits => ("untrusted", json!({ "type": "workspaceWrite" })),
        Mode::Bypass => ("untrusted", json!({ "type": "dangerFullAccess" })),
    }
}

/// Builds the `UserInput` array for `turn/start`.
fn turn_input(text: &str, images: &[ImageSource]) -> Value {
    let mut items: Vec<Value> = images
        .iter()
        .map(|i| json!({ "type": "image", "url": i.data_url() }))
        .collect();
    if !text.is_empty() || items.is_empty() {
        items.push(json!({ "type": "text", "text": text }));
    }
    Value::Array(items)
}

/// Adds streamed `text` to the conversation: to the last block if it is of
/// the same kind, else as a new block.
fn push_text(history: &mut Vec<Message>, text: &str, thinking: bool) {
    if let Some(m) = history.last_mut()
        && m.role == Role::Assistant
    {
        match (m.content.last_mut(), thinking) {
            (Some(Block::Text { text: t }), false) => return t.push_str(text),
            (Some(Block::Thinking { thinking: t, .. }), true) => return t.push_str(text),
            _ => {}
        }
    }
    let block = if thinking {
        Block::Thinking {
            thinking: text.into(),
            signature: None,
        }
    } else {
        Block::Text { text: text.into() }
    };
    append(history, Role::Assistant, block);
}

/// What the model is told when Codex tries to edit in plan mode.
pub const PLAN_REFUSAL: &str = "Refused: the session is in plan mode, which changes nothing. \
     Finish the plan and present it; the user leaves plan mode to carry it out.";

/// An error that means the user is not signed in, with how to sign in.
fn signed_in(e: anyhow::Error) -> anyhow::Error {
    let msg = format!("{e:#}");
    let lower = msg.to_ascii_lowercase();
    let is_auth = e
        .downcast_ref::<acp::RpcError>()
        .is_some_and(|r| r.code == acp::AUTH_REQUIRED)
        || lower.contains("not signed in")
        || lower.contains("not logged in")
        || lower.contains("authentication required")
        || lower.contains("unauthorized")
        || lower.contains("login required");
    if is_auth && !msg.contains("codex login") {
        anyhow!("Codex is not signed in. {SIGN_IN_HINT}")
    } else {
        e
    }
}

/// Formats `changes` from a Codex `fileChange` item into `(tool_name, input,
/// diff, paths)`.
fn describe_file_changes(
    changes: &Value,
    cwd: &Path,
) -> (String, Value, Option<String>, Vec<String>) {
    let mut paths = Vec::new();
    let mut diffs = Vec::new();
    for ch in changes.as_array().into_iter().flatten() {
        if let Some(p) = ch["path"].as_str() {
            paths.push(p.to_string());
        }
        if let Some(d) = ch["diff"].as_str()
            && !d.trim().is_empty()
        {
            diffs.push(d.to_string());
        }
    }
    let first_path = paths.first().cloned().unwrap_or_default();
    let is_add = changes
        .as_array()
        .is_some_and(|a| a.len() == 1 && a[0]["kind"]["type"].as_str() == Some("add"));
    let name = if is_add { "write" } else { "edit" }.to_string();
    let rel_first = Path::new(&first_path)
        .strip_prefix(cwd)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| first_path.clone());
    let input = json!({
        "path": first_path,
        "paths": paths,
        "summary_path": rel_first,
    });
    let diff = (!diffs.is_empty()).then(|| diffs.join("\n"));
    (name, input, diff, paths)
}

/// Extracts text from an MCP `McpToolCallResult`.
fn mcp_result_text(item: &Value) -> String {
    if let Some(msg) = item["error"]["message"].as_str()
        && !msg.is_empty()
    {
        return msg.to_string();
    }
    if let Some(content) = item["result"]["content"].as_array() {
        let parts: Vec<&str> = content
            .iter()
            .filter_map(|c| c["text"].as_str())
            .filter(|t| !t.is_empty())
            .collect();
        if !parts.is_empty() {
            return parts.join("\n");
        }
    }
    if !item["result"]["structuredContent"].is_null() {
        return item["result"]["structuredContent"].to_string();
    }
    if item["status"].as_str() == Some("failed") {
        "Failed.".into()
    } else {
        "Done.".into()
    }
}

/// Converts a Codex `TurnPlanStep` status to agentex's [`Todo`] status.
fn plan_step_status(status: &str) -> &'static str {
    match status {
        "inProgress" => "in_progress",
        "completed" => "completed",
        _ => "pending",
    }
}

/// Formats a `PermissionsRequestApprovalParams` into a short readable summary.
fn summarize_permissions(params: &Value) -> String {
    let mut parts = Vec::new();
    let perms = &params["permissions"];
    if let Some(fs) = perms.get("fileSystem").filter(|v| !v.is_null()) {
        let mut paths = Vec::new();
        for key in ["read", "write"] {
            if let Some(arr) = fs[key].as_array() {
                for p in arr.iter().filter_map(Value::as_str) {
                    paths.push(format!("{key}:{p}"));
                }
            }
        }
        if let Some(entries) = fs["entries"].as_array() {
            for e in entries {
                let mode = e["access"].as_str().unwrap_or("access");
                let target = e["path"]["path"]
                    .as_str()
                    .or_else(|| e["path"]["pattern"].as_str())
                    .unwrap_or("*");
                paths.push(format!("{mode}:{target}"));
            }
        }
        if paths.is_empty() {
            parts.push("filesystem access".to_string());
        } else {
            parts.push(format!("fs({})", paths.join(", ")));
        }
    }
    if perms["network"]["enabled"].as_bool() == Some(true) {
        parts.push("network access".to_string());
    }
    if let Some(reason) = params["reason"].as_str().filter(|r| !r.trim().is_empty()) {
        if parts.is_empty() {
            return reason.trim().to_string();
        }
        return format!("{} — {}", parts.join(", "), reason.trim());
    }
    if parts.is_empty() {
        "additional permissions".into()
    } else {
        parts.join(", ")
    }
}

/// How long we wait for an in-flight `thread/backgroundTerminals/list` at turn
/// end or resume before moving on.
const BG_LIST_TIMEOUT: Duration = Duration::from_secs(2);

/// How often an idle Codex session refreshes live background terminals so
/// terminals that exit on their own between turns transition out of running.
const TERMINAL_POLL_INTERVAL: Duration = Duration::from_secs(2);

struct PendingList {
    req_id: u64,
    accumulated: Vec<background::BackgroundTerminal>,
}

/// Non-blocking state for `thread/backgroundTerminals/{list,terminate}` RPCs.
#[derive(Default)]
struct BackgroundSync {
    pending_list: Option<PendingList>,
    refresh_queued: bool,
    pending_terminates: HashMap<u64, String>,
    unsupported: bool,
}

/// A running `codex app-server` process and its thread.
pub struct Engine {
    client: acp::Client,
    /// The Codex thread id it serves.
    thread: String,
    /// The MCP servers it was started with; a change restarts the process.
    mcp: BTreeMap<String, ServerConfig>,
    /// The URL of agentex's own MCP server it was started with.
    bridge: Option<String>,
    /// The MCP servers of its own, and what decided which it may run: a
    /// change restarts the process.
    own: Vec<Server>,
    /// It could list them.
    own_known: bool,
    own_gate: crate::own_mcp::Gate,
    /// The names it knows agentex's servers by, when not theirs
    /// ([`mcp_config`]).
    renamed: BTreeMap<String, String>,
    /// What to tell the user about them.
    own_news: Vec<String>,
    cwd: PathBuf,
    /// Codex's default model for this thread (from `thread/start` or `thread/resume`),
    /// needed when building `collaborationMode.settings.model`.
    default_model: Option<String>,
    /// Whether the last turn was started in `plan` collaboration mode, so we
    /// explicitly send `default` collaboration mode when leaving Plan mode.
    in_plan_collab: bool,
    /// Last cumulative thread token usage reported by `thread/tokenUsage/updated`,
    /// so we add only deltas to `Agent::usage`.
    last_total_usage: Usage,
    bg_sync: BackgroundSync,
}

impl Engine {
    /// Starts `codex app-server` in `cwd` and opens a thread: resuming
    /// `resume` when possible, else starting a new one. Also returns whether
    /// it resumed.
    #[allow(clippy::too_many_arguments)]
    async fn start(
        program: &str,
        cwd: &Path,
        mcp: BTreeMap<String, ServerConfig>,
        setup: &Setup,
        own_gate: crate::own_mcp::Gate,
        managed: &[String],
        bridge: Option<String>,
        resume: Option<&str>,
        model: Option<&str>,
        mode: Mode,
        local_read_only: bool,
        developer_instructions: &str,
    ) -> Result<(Self, bool)> {
        let program = self::program(program);
        let mut client = acp::Client::spawn(program, &APP_SERVER_ARGS, cwd, "Codex")
            .with_context(|| INSTALL_HINT.to_string())?;
        handshake(&mut client, START_TIMEOUT).await?;
        check_account(&mut client).await?;

        let (approval_policy, sandbox_mode) = thread_policy(mode, local_read_only);
        let own = own_servers(&mut client, cwd, setup, managed).await?;
        let own_known = own.is_some();
        let own = own.unwrap_or_default();
        let (config, renamed) = mcp_config(&mcp, bridge.as_deref(), &own);
        let mut base_params = json!({
            "cwd": cwd,
            "approvalPolicy": approval_policy,
            "sandbox": sandbox_mode,
            "developerInstructions": developer_instructions,
        });
        if let Some(m) = model {
            base_params["model"] = json!(m);
        }
        if let Some(cfg) = config {
            base_params["config"] = cfg;
        }

        let mut resumed = false;
        let mut opened = None;
        if let Some(id) = resume {
            let mut resume_params = base_params.clone();
            resume_params["threadId"] = json!(id);
            if let Ok(r) = client
                .call("thread/resume", resume_params, START_TIMEOUT)
                .await
            {
                let tid = r["thread"]["id"].as_str().unwrap_or(id).to_string();
                opened = Some((tid, r));
                resumed = true;
            }
        }
        let (thread, resp) = match opened {
            Some(o) => o,
            None => {
                let r = client
                    .call("thread/start", base_params, START_TIMEOUT)
                    .await
                    .map_err(signed_in)?;
                let id = r["thread"]["id"]
                    .as_str()
                    .context("Codex opened no thread")?
                    .to_string();
                (id, r)
            }
        };

        let default_model = resp["model"]
            .as_str()
            .filter(|m| !m.is_empty())
            .map(String::from);

        Ok((
            Self {
                client,
                thread,
                mcp,
                bridge,
                own,
                own_known,
                own_gate,
                renamed,
                own_news: Vec::new(),
                cwd: cwd.to_path_buf(),
                default_model,
                in_plan_collab: mode == Mode::Plan,
                last_total_usage: Usage::default(),
                bg_sync: BackgroundSync::default(),
            },
            resumed,
        ))
    }

    /// The name of the server Codex calls `name`: agentex's may have
    /// another there ([`mcp_config`]).
    fn server_name<'a>(&'a self, name: &'a str) -> &'a str {
        self.renamed.get(name).map_or(name, String::as_str)
    }

    /// Takes in how one of its own MCP servers is doing.
    fn own_server_status(&mut self, params: &Value) {
        let name = params["name"].as_str().unwrap_or("");
        let Some(s) = self.own.iter().find(|s| s.ready() && s.name == name) else {
            return;
        };
        let error = params["error"].as_str().unwrap_or("");
        let status = match params["status"].as_str().unwrap_or("") {
            "ready" => ServerStatus::Connected,
            "starting" => ServerStatus::Connecting,
            _ if params["failureReason"] == "reauthenticationRequired"
                || error.contains("not logged in")
                || error.contains("HTTP 401") =>
            {
                ServerStatus::NeedsSignIn
            }
            _ => ServerStatus::Failed(s.redact(cause(error))),
        };
        self.own_news.extend(crate::own_mcp::trouble(s, &status));
        crate::own_mcp::note_status(s, &self.cwd, status);
    }

    /// Sends a non-blocking `thread/backgroundTerminals/list` request if one is
    /// not already in flight; otherwise queues a follow-up refresh.
    async fn request_background_terminals(&mut self) {
        if self.bg_sync.unsupported {
            return;
        }
        if self.bg_sync.pending_list.is_some() {
            self.bg_sync.refresh_queued = true;
            return;
        }
        if let Ok(req_id) = self
            .client
            .send_request(
                "thread/backgroundTerminals/list",
                json!({ "threadId": self.thread }),
            )
            .await
        {
            self.bg_sync.pending_list = Some(PendingList {
                req_id,
                accumulated: Vec::new(),
            });
        }
    }

    /// Sends a non-blocking `thread/backgroundTerminals/terminate` request for
    /// one process on this thread.
    async fn request_terminate_terminal(&mut self, req: background::StopTerminal) {
        if req.thread != self.thread || self.bg_sync.unsupported {
            return;
        }
        if let Ok(req_id) = self
            .client
            .send_request(
                "thread/backgroundTerminals/terminate",
                json!({ "threadId": req.thread, "processId": req.process_id }),
            )
            .await
        {
            self.bg_sync
                .pending_terminates
                .insert(req_id, req.process_id);
        }
    }

    /// Handles a JSON-RPC response if it belongs to a pending background
    /// terminal `list` or `terminate` request.
    async fn handle_background_response(
        &mut self,
        id: u64,
        result: Result<Value, acp::RpcError>,
        bg: &background::Background,
    ) -> bool {
        if self
            .bg_sync
            .pending_list
            .as_ref()
            .is_some_and(|p| p.req_id == id)
        {
            let mut pending = self.bg_sync.pending_list.take().unwrap();
            match result {
                Ok(resp) => {
                    pending
                        .accumulated
                        .extend(background::BackgroundTerminal::parse_list(&resp["data"]));
                    if let Some(cursor) = resp["nextCursor"].as_str().filter(|s| !s.is_empty()) {
                        if let Ok(req_id) = self
                            .client
                            .send_request(
                                "thread/backgroundTerminals/list",
                                json!({ "threadId": self.thread, "cursor": cursor }),
                            )
                            .await
                        {
                            self.bg_sync.pending_list = Some(PendingList {
                                req_id,
                                accumulated: pending.accumulated,
                            });
                            return true;
                        }
                    } else {
                        bg.reconcile_terminals(&self.thread, &pending.accumulated);
                    }
                    if std::mem::take(&mut self.bg_sync.refresh_queued) {
                        self.request_background_terminals().await;
                    }
                }
                Err(err) => {
                    if err.code == acp::METHOD_NOT_FOUND {
                        self.bg_sync.unsupported = true;
                    }
                    self.bg_sync.refresh_queued = false;
                }
            }
            return true;
        }
        if let Some(process_id) = self.bg_sync.pending_terminates.remove(&id) {
            match result {
                Ok(resp) if resp["terminated"].as_bool() == Some(true) => {
                    bg.mark_terminal_stopped(&self.thread, &process_id);
                }
                Err(err) if err.code == acp::METHOD_NOT_FOUND => {
                    self.bg_sync.unsupported = true;
                }
                _ => {}
            }
            self.request_background_terminals().await;
            return true;
        }
        false
    }

    /// Ensures one fresh `thread/backgroundTerminals/list` round-trip finishes
    /// (best-effort, bounded by [`BG_LIST_TIMEOUT`]).
    async fn flush_background_terminals(&mut self, bg: &background::Background) {
        if self.bg_sync.unsupported {
            return;
        }
        self.request_background_terminals().await;
        let deadline = tokio::time::Instant::now() + BG_LIST_TIMEOUT;
        while self.bg_sync.pending_list.is_some() {
            let msg = tokio::select! {
                _ = tokio::time::sleep_until(deadline) => break,
                msg = self.client.next() => msg,
            };
            let Some(msg) = msg else {
                break;
            };
            match msg {
                Incoming::Response { id, result } => {
                    self.handle_background_response(id, result, bg).await;
                }
                Incoming::Notification { method, params } if method == OWN_MCP_STATUS => {
                    self.own_server_status(&params);
                }
                Incoming::Notification { method, params }
                    if method == "item/commandExecution/outputDelta"
                        && params["threadId"].as_str() == Some(self.thread.as_str()) =>
                {
                    if let (Some(id), Some(delta)) =
                        (params["itemId"].as_str(), params["delta"].as_str())
                    {
                        bg.append_item_output(&self.thread, id, delta);
                    }
                }
                _ => {}
            }
        }
    }
}

/// What went wrong, in what Codex says of a server it couldn't start: that
/// comes after the names of its own types.
fn cause(error: &str) -> &str {
    let error = error.split_once("] error: ").map_or(error, |(_, e)| e);
    error.split(", when send ").next().unwrap_or(error)
}

/// Tracked metadata for an in-flight `fileChange` item so
/// `item/fileChange/requestApproval` can show its paths and unified diff.
#[derive(Clone, Debug)]
struct FileChangeInfo {
    name: String,
    input: Value,
    diff: Option<String>,
    paths: Vec<String>,
}

const MCP_ELICITATION: &str = "mcpServer/elicitation/request";
const OWN_MCP_STATUS: &str = "mcpServer/startupStatus/updated";

// Codex treats JSON-RPC errors as declines and unqualified cancellations
// as user cancellations. Preserve provenance when no decision was made.
fn cancel_elicitation(tx: &mpsc::UnboundedSender<AgentEvent>, reason: &str) -> Value {
    let _ = tx.send(AgentEvent::Notice(format!(
        "Codex MCP request cancelled: {reason}."
    )));
    json!({"action":"cancel","content":null,"_meta":{"codex_approval_cancellation_reason":"interrupted"}})
}

/// What a single Codex turn tracks while streaming.
#[derive(Default)]
struct TurnState {
    turn_id: Option<String>,
    /// Tool items announced via `AgentEvent::ToolCall`.
    called: HashSet<String>,
    /// Tool items completed via `AgentEvent::ToolResult`.
    finished: HashSet<String>,
    /// Agent/plan items that already streamed deltas.
    streamed_items: HashSet<String>,
    /// File change metadata keyed by `itemId`.
    file_changes: HashMap<String, FileChangeInfo>,
    /// Refusal notes for items agentex declined on its own (local read-only /
    /// plan mode), keyed by `itemId`.
    refused_items: HashMap<String, String>,
    /// The guides sent with `turn/steer` that Codex hasn't taken up yet.
    steers: Vec<Steer>,
    /// Codex refused a `turn/steer`: guides wait for the next turn.
    unsteerable: bool,
    /// Guides taken up while a tool runs: its result goes first in the
    /// history, right after its call.
    late: Vec<crate::followup::Pending>,
    /// The turn's `turn/completed`, kept until every steer is answered, and
    /// when to stop waiting for that.
    completed: Option<(Value, tokio::time::Instant)>,
}

/// A message sent to Codex while a turn runs.
struct Steer {
    request: u64,
    pending: crate::followup::Pending,
    /// Codex answered that it joined the turn.
    accepted: bool,
}

/// How a guide is named to Codex, which repeats it in the item it makes.
fn steer_id(pending: &crate::followup::Pending) -> String {
    format!("agentex-guide-{}", pending.id)
}

impl Engine {
    /// Sends `pending` to join the running turn.
    async fn steer(
        &mut self,
        thread: &str,
        pending: crate::followup::Pending,
        state: &mut TurnState,
    ) -> Result<()> {
        let params = json!({
            "threadId": thread,
            "expectedTurnId": state.turn_id,
            "clientUserMessageId": steer_id(&pending),
            "input": turn_input(&pending.prompt.text, &pending.prompt.images),
        });
        let request = self.client.send_request("turn/steer", params).await?;
        state.steers.push(Steer {
            request,
            pending,
            accepted: false,
        });
        Ok(())
    }
}

impl Agent {
    fn drop_codex(&mut self) {
        self.codex = None;
        self.codex_state.background.forget_running();
    }

    /// Handles Codex background terminal stop requests, idle notifications,
    /// periodic liveness refreshes while terminals are running, and process
    /// exit while no turn is running.
    pub(crate) async fn codex_idle(&mut self) {
        let Some(engine) = self.codex.as_mut() else {
            return std::future::pending().await;
        };
        let thread = engine.thread.clone();
        let poll = self.codex_state.background.has_running_terminals(&thread)
            && !engine.bg_sync.unsupported;
        tokio::select! {
            Some(req) = self.codex_state.stops.0.recv() => {
                engine.request_terminate_terminal(req).await;
            }
            _ = tokio::time::sleep(TERMINAL_POLL_INTERVAL), if poll => {
                engine.request_background_terminals().await;
            }
            msg = engine.client.next() => {
                let Some(msg) = msg else {
                    self.drop_codex();
                    return;
                };
                match msg {
                    Incoming::Response { id, result } => {
                        engine
                            .handle_background_response(id, result, &self.codex_state.background)
                            .await;
                    }
                    Incoming::Notification { method, params } => {
                        if method == RATE_LIMITS {
                            self.note_usage(crate::usage::codex_event(&params));
                            return;
                        }
                        if params["threadId"].as_str() != Some(thread.as_str()) {
                            return;
                        }
                        match method.as_str() {
                            OWN_MCP_STATUS => engine.own_server_status(&params),
                            "item/commandExecution/outputDelta" => {
                                if let (Some(id), Some(delta)) =
                                    (params["itemId"].as_str(), params["delta"].as_str())
                                {
                                    self.codex_state
                                        .background
                                        .append_item_output(&thread, id, delta);
                                }
                            }
                            "item/commandExecution/terminalInteraction" => {
                                engine.request_background_terminals().await;
                            }
                            "thread/closed" => {
                                self.codex_state.background.forget_running();
                            }
                            _ => {}
                        }
                    }
                    Incoming::Request { id, .. } => {
                        let _ = engine
                            .client
                            .respond_error(&id, acp::METHOD_NOT_FOUND, "not supported while idle")
                            .await;
                    }
                }
            }
        }
    }

    /// Runs one turn on Codex; see [`Agent::run_turn`].
    pub(crate) async fn run_codex(
        &mut self,
        text: String,
        images: Vec<ImageSource>,
        tx: &mpsc::UnboundedSender<AgentEvent>,
        cancel: &CancellationToken,
    ) -> bool {
        self.codex_session(&text, &images, true, tx, cancel).await
    }

    /// Runs Codex's `thread/compact/start`.
    pub async fn compact_codex(
        &mut self,
        _instructions: Option<&str>,
        tx: &mpsc::UnboundedSender<AgentEvent>,
        cancel: &CancellationToken,
    ) -> bool {
        let _ = tx.send(AgentEvent::TurnStarted);
        let result =
            match crate::acp::interruptible(cancel, self.codex_compact_inner(tx, cancel)).await {
                None => self.force_stop_codex().await,
                Some(result) => result,
            };
        let ok = match result {
            Ok(ok) => ok,
            Err(e) => {
                let _ = tx.send(AgentEvent::Error(format!("{e:#}")));
                self.drop_codex();
                false
            }
        };
        if let Err(e) = self.save() {
            let _ = tx.send(AgentEvent::Error(format!("could not save session: {e:#}")));
        }
        let _ = tx.send(AgentEvent::TurnEnded);
        ok && !cancel.is_cancelled()
    }

    async fn codex_compact_inner(
        &mut self,
        tx: &mpsc::UnboundedSender<AgentEvent>,
        cancel: &CancellationToken,
    ) -> Result<bool> {
        if cancel.is_cancelled() {
            return Ok(false);
        }
        self.ensure_bridge(tx).await;
        self.codex_engine(tx).await?;
        if cancel.is_cancelled() {
            return Ok(false);
        }
        let engine = self.codex.as_mut().expect("started above");
        let thread = engine.thread.clone();
        let req_id = engine
            .client
            .send_request("thread/compact/start", json!({ "threadId": thread }))
            .await?;
        let deadline = tokio::time::Instant::now() + START_TIMEOUT;
        loop {
            let engine = self.codex.as_mut().expect("started above");
            let msg = tokio::select! {
                _ = cancel.cancelled() => return self.force_stop_codex().await,
                _ = tokio::time::sleep_until(deadline) => {
                    return Err(anyhow!("Codex did not answer `thread/compact/start`"));
                }
                msg = engine.client.next() => msg,
            };
            let Some(msg) = msg else {
                let err = engine.client.stopped().await;
                self.drop_codex();
                return Err(err);
            };
            match msg {
                Incoming::Response { id, result } if id == req_id => {
                    result.map_err(anyhow::Error::from).map_err(signed_in)?;
                    self.retell_reminders();
                    self.context_tokens = 0;
                    let _ = tx.send(AgentEvent::ContextTokens(0));
                    let _ = tx.send(AgentEvent::Notice("Conversation compacted.".into()));
                    return Ok(true);
                }
                Incoming::Notification { method, params } => {
                    if method == "thread/compacted" {
                        self.context_tokens = 0;
                        let _ = tx.send(AgentEvent::ContextTokens(0));
                    } else if method == "thread/tokenUsage/updated" {
                        self.codex_token_usage(&params["tokenUsage"], tx);
                    }
                }
                Incoming::Request { id, method, .. } if method == MCP_ELICITATION => {
                    let answer = cancel_elicitation(tx, "approval unavailable during compaction");
                    self.codex
                        .as_mut()
                        .expect("running")
                        .client
                        .respond(&id, answer)
                        .await?;
                }
                Incoming::Request { id, .. } => {
                    let engine = self.codex.as_mut().expect("running");
                    engine
                        .client
                        .respond_error(&id, acp::METHOD_NOT_FOUND, "not supported by agentex")
                        .await?;
                }
                Incoming::Response { .. } => {}
            }
        }
    }

    /// Sends `text` as a Codex turn, running project checks when files changed.
    async fn codex_session(
        &mut self,
        text: &str,
        images: &[ImageSource],
        record: bool,
        tx: &mpsc::UnboundedSender<AgentEvent>,
        cancel: &CancellationToken,
    ) -> bool {
        let _ = tx.send(AgentEvent::TurnStarted);
        self.begin_turn();
        let result = match crate::acp::interruptible(cancel, async {
            if record
                && cancel
                    .run_until_cancelled(self.review_checks(tx))
                    .await
                    .is_none()
            {
                return Ok(false);
            }
            let mut checks = match record {
                true => self.start_checks().await,
                false => None,
            };
            let mut result = self.codex_turn(text, images, record, tx, cancel).await;
            while let (Ok(true), Some(c)) = (&result, &mut checks) {
                let Some(feedback) = self.run_checks(c, tx, cancel).await else {
                    break;
                };
                result = self.codex_turn(&feedback, &[], true, tx, cancel).await;
            }
            result
        })
        .await
        {
            Some(result) => result,
            None => self.force_stop_codex().await,
        };
        let ok = match result {
            Ok(ok) => ok,
            Err(e) => {
                let _ = tx.send(AgentEvent::Error(format!("{e:#}")));
                self.drop_codex();
                false
            }
        };
        self.reclaim_guides(tx);
        if let Err(e) = self.save() {
            let _ = tx.send(AgentEvent::Error(format!("could not save session: {e:#}")));
        }
        let _ = tx.send(AgentEvent::TurnEnded);
        ok && !cancel.is_cancelled()
    }

    async fn force_stop_codex(&mut self) -> Result<bool> {
        self.codex_state.background.forget_running();
        if let Some(mut engine) = self.codex.take() {
            engine.client.terminate().await?;
        }
        Ok(false)
    }

    /// agentex's MCP servers, the ones Codex gets.
    fn codex_mcp(&self) -> BTreeMap<String, ServerConfig> {
        self.mcp
            .as_ref()
            .map(|m| m.configs().clone())
            .unwrap_or_default()
    }

    /// Starts `codex app-server` if needed (or restarts if it exited or MCP
    /// servers changed).
    async fn codex_engine(&mut self, tx: &mpsc::UnboundedSender<AgentEvent>) -> Result<()> {
        self.sync_mode();
        let mcp = self.codex_mcp();
        let bridge = self.bridge_url();
        let setup = self.own_mcp_setup();
        let gate = crate::own_mcp::Gate::of(crate::own_mcp::Cli::Codex, &setup, &self.cwd);
        let background = &self.codex_state.background;
        // A restart ends its background terminals: one for a server it may
        // run now waits for them, one for a server it may no longer doesn't.
        let mut news = None;
        let mut regated = false;
        if let Some(e) = self.codex.as_mut()
            && e.own_gate != gate
        {
            let running = background.has_running_terminals(&e.thread);
            regated = !running || gate.leaves_out(e.own_known.then_some(&e.own));
            news = running.then_some(match regated {
                true => {
                    "Codex restarted to leave out an MCP server; its background terminals ended."
                }
                false => {
                    "The change to Codex's MCP servers applies when its background terminals end; stop them in Tasks to apply it now."
                }
            });
        }
        match news {
            Some(news) if regated => {
                let _ = tx.send(AgentEvent::Notice(news.into()));
            }
            news => self.tell_own_mcp(news.map(String::from), tx),
        }
        let background = &self.codex_state.background;
        if let Some(e) = self.codex.as_mut()
            && (e.client.exited()
                || e.mcp != mcp
                || regated
                // A restart ends its background terminals: start_worktree
                // waits for them.
                || (e.bridge != bridge && !background.has_running_terminals(&e.thread)))
        {
            self.drop_codex();
        }
        if self.codex.is_none() {
            let resume = self.engine_session.clone();
            let model = match self.provider.model.trim() {
                "" | "default" => None,
                m => Some(m),
            };
            let local_read_only = self.local_read_only();
            let (mut engine, resumed) = Engine::start(
                &self.provider.base_url,
                &self.cwd,
                mcp,
                &setup,
                gate,
                &self.managed_mcp(),
                bridge,
                resume.as_deref(),
                model,
                self.mode,
                local_read_only,
                &crate::prompt::codex_prompt(),
            )
            .await?;
            if resume.is_some() && !resumed {
                let _ = tx.send(AgentEvent::Notice(
                    "Codex could not reopen its thread; it starts a new one with this chat's history."
                        .into(),
                ));
                self.engine_session = None;
                self.codex_state.background.clear();
            } else if resumed {
                engine
                    .flush_background_terminals(&self.codex_state.background)
                    .await;
            }
            self.own_mcp_servers = engine.own.clone();
            self.codex = Some(engine);
            self.tell_own_mcp(crate::own_mcp::waiting(&self.own_mcp_servers), tx);
        }
        // What came outside a turn.
        let news = self.codex.as_mut().map(|e| std::mem::take(&mut e.own_news));
        for news in news.into_iter().flatten() {
            self.tell_own_mcp(Some(news), tx);
        }
        Ok(())
    }

    /// Runs one `turn/start` and streams notifications & interactive requests
    /// until `turn/completed`.
    async fn codex_turn(
        &mut self,
        text: &str,
        images: &[ImageSource],
        record: bool,
        tx: &mpsc::UnboundedSender<AgentEvent>,
        cancel: &CancellationToken,
    ) -> Result<bool> {
        if cancel.is_cancelled() {
            return Ok(false);
        }
        self.ensure_bridge(tx).await;
        self.codex_engine(tx).await?;
        if cancel.is_cancelled() {
            return Ok(false);
        }
        self.sync_mode();

        let reminders: Vec<String> = if record {
            self.claude_carried_conversation()
                .into_iter()
                .chain(self.claude_task_reminder())
                .chain(self.checks_reminder.take())
                .chain(self.update_reminder.take())
                .collect()
        } else {
            Vec::new()
        };
        let has_tool = self.codex.as_ref().is_some_and(|e| e.bridge.is_some());
        let (local, news) = match record {
            true => (
                self.take_local_news(has_tool, tx),
                self.take_full_access_news(),
            ),
            false => (None, None),
        };
        let browser = record.then(|| self.take_browser_news()).flatten();
        let sent = std::iter::once(text.to_string())
            .chain(reminders)
            .chain(local.clone())
            .chain(news.clone())
            .chain(browser.clone())
            .collect::<Vec<_>>()
            .join("\n\n");

        let local_read_only = self.local_read_only();
        let (approval_policy, sandbox_policy) = turn_policy(self.mode, local_read_only);
        let configured_model = match self.provider.model.trim() {
            "" | "default" => None,
            m => Some(m.to_string()),
        };
        let effort = self.provider.effort.clone();

        let engine = self.codex.as_mut().expect("started above");
        let thread = engine.thread.clone();
        let effective_model = configured_model
            .clone()
            .or_else(|| engine.default_model.clone());

        let mut params = json!({
            "threadId": thread,
            "input": turn_input(&sent, images),
            "cwd": self.cwd,
            "approvalPolicy": approval_policy,
            "sandboxPolicy": sandbox_policy,
        });
        if let Some(m) = &configured_model {
            params["model"] = json!(m);
        }
        if let Some(e) = &effort {
            params["effort"] = json!(e);
        }
        if self.mode == Mode::Plan {
            if let Some(m) = &effective_model {
                params["collaborationMode"] = json!({
                    "mode": "plan",
                    "settings": {
                        "model": m,
                        "reasoning_effort": effort,
                        "developer_instructions": Value::Null,
                    },
                });
            }
            engine.in_plan_collab = true;
        } else if engine.in_plan_collab {
            if let Some(m) = &effective_model {
                params["collaborationMode"] = json!({
                    "mode": "default",
                    "settings": {
                        "model": m,
                        "reasoning_effort": effort,
                        "developer_instructions": Value::Null,
                    },
                });
            }
            engine.in_plan_collab = false;
        }

        let start_req_id = engine.client.send_request("turn/start", params).await?;
        if record {
            self.record_prompt(text, images);
            self.record_reminder(local);
            self.record_reminder(news);
            self.record_reminder(browser);
        }
        if self.engine_session.as_deref() != Some(&thread) {
            self.engine_session = Some(thread.clone());
            self.save()?;
        }

        let mut state = TurnState::default();
        let mut interrupted = false;
        let background = background::Turn(self.codex_state.background.clone());
        let mut saw_terminal_candidate = false;
        let mut interrupt_sent = false;
        let inbox = self.inbox.clone();
        // The user may switch the mode while the turn runs: the model is
        // told. A switch made since the prompt was put together counts.
        let mut modes = self.mode_cell.subscribe();
        let mut mode_changed = true;

        loop {
            if let Some((turn, _)) = &state.completed
                && state.steers.iter().all(|s| s.accepted)
            {
                let turn = turn.clone();
                self.codex_settle_steers(&turn, &mut state, tx);
                if saw_terminal_candidate
                    || self.codex_state.background.has_running_terminals(&thread)
                {
                    let engine = self.codex.as_mut().expect("running");
                    engine
                        .flush_background_terminals(&self.codex_state.background)
                        .await;
                }
                return self.codex_finish_turn(&turn, interrupted, tx);
            }
            let steerable = !interrupted
                && !state.unsteerable
                && state.completed.is_none()
                && state.turn_id.is_some();
            if steerable {
                self.codex_steer(&thread, &mut state).await?;
                if std::mem::take(&mut mode_changed)
                    || modes.has_changed().unwrap_or(false)
                    || self.retell_full_access
                {
                    modes.mark_unchanged();
                    self.sync_mode();
                    self.codex_tell_full_access(&thread, &mut state).await?;
                }
            }
            let engine = self.codex.as_mut().expect("started above");
            let msg = tokio::select! {
                _ = async {
                    match &inbox {
                        Some(i) => i.guided().await,
                        None => std::future::pending().await,
                    }
                }, if steerable => continue,
                Ok(()) = modes.changed(), if steerable => {
                    mode_changed = true;
                    continue;
                }
                _ = async {
                    match &state.completed {
                        Some((_, deadline)) => tokio::time::sleep_until(*deadline).await,
                        None => std::future::pending().await,
                    }
                } => return Err(anyhow!("Codex did not answer `turn/steer`")),
                _ = cancel.cancelled(), if !interrupted => {
                    interrupted = true;
                    if let Some(tid) = &state.turn_id {
                        interrupt_sent = true;
                        let _ = engine
                            .client
                            .send_request(
                                "turn/interrupt",
                                json!({ "threadId": thread, "turnId": tid }),
                            )
                            .await;
                    }
                    continue;
                }
                Some(req) = self.codex_state.stops.0.recv() => {
                    engine.request_terminate_terminal(req).await;
                    continue;
                }
                msg = engine.client.next() => msg,
            };
            let Some(msg) = msg else {
                let err = engine.client.stopped().await;
                self.drop_codex();
                return Err(err);
            };
            match msg {
                Incoming::Response { id, result } if id == start_req_id => {
                    let r = result.map_err(anyhow::Error::from).map_err(signed_in)?;
                    if let Some(tid) = r["turn"]["id"].as_str() {
                        state.turn_id = Some(tid.to_string());
                        if interrupted && !interrupt_sent {
                            interrupt_sent = true;
                            let engine = self.codex.as_mut().expect("running");
                            let _ = engine
                                .client
                                .send_request(
                                    "turn/interrupt",
                                    json!({ "threadId": thread, "turnId": tid }),
                                )
                                .await;
                        }
                    }
                    // If the turn already completed synchronously in the response.
                    if let Some(status) = r["turn"]["status"].as_str()
                        && status != "inProgress"
                    {
                        return self.codex_finish_turn(&r["turn"], interrupted, tx);
                    }
                }
                Incoming::Response { id, result }
                    if state.steers.iter().any(|s| s.request == id) =>
                {
                    let at = state.steers.iter().position(|s| s.request == id);
                    let at = at.expect("checked above");
                    if result.is_ok() {
                        state.steers[at].accepted = true;
                    } else {
                        // The turn just ended, or takes no messages (a
                        // review): it waits for the next one.
                        let steer = state.steers.remove(at);
                        state.unsteerable = true;
                        self.guide_given_back(steer.pending.id, tx);
                    }
                }
                Incoming::Response { id, result } => {
                    let engine = self.codex.as_mut().expect("running");
                    engine
                        .handle_background_response(id, result, &self.codex_state.background)
                        .await;
                }
                Incoming::Notification { method, params } => {
                    if let Some(tid) = params["threadId"].as_str()
                        && tid != thread
                    {
                        continue;
                    }
                    if method == OWN_MCP_STATUS {
                        let engine = self.codex.as_mut().expect("running");
                        engine.own_server_status(&params);
                        for news in std::mem::take(&mut engine.own_news) {
                            self.tell_own_mcp(Some(news), tx);
                        }
                        continue;
                    }
                    if matches!(method.as_str(), "item/started" | "item/completed")
                        && params["threadId"] == thread
                        && let Some(turn) = state.turn_id.as_deref()
                        && params["turnId"] == turn
                    {
                        background.observe(&thread, &params["item"]);
                    }
                    if method == "item/commandExecution/outputDelta"
                        && params["threadId"] == thread
                        && let (Some(id), Some(delta)) =
                            (params["itemId"].as_str(), params["delta"].as_str())
                    {
                        self.codex_state
                            .background
                            .append_item_output(&thread, id, delta);
                    }
                    if method == "item/commandExecution/terminalInteraction"
                        && params["threadId"] == thread
                    {
                        saw_terminal_candidate = true;
                        let engine = self.codex.as_mut().expect("running");
                        engine.request_background_terminals().await;
                    }
                    if method == "item/completed"
                        && params["threadId"] == thread
                        && params["item"]["type"] == "commandExecution"
                    {
                        if let (Some(id), Some(out)) = (
                            params["item"]["id"].as_str(),
                            params["item"]["aggregatedOutput"].as_str(),
                        ) {
                            self.codex_state
                                .background
                                .set_item_output(&thread, id, out);
                        }
                        if params["item"]["processId"]
                            .as_str()
                            .is_some_and(|s| !s.is_empty())
                        {
                            saw_terminal_candidate = true;
                            let engine = self.codex.as_mut().expect("running");
                            engine.request_background_terminals().await;
                        }
                    }
                    if matches!(method.as_str(), "turn/started" | "turn/completed")
                        && let (Some(active), Some(event)) =
                            (state.turn_id.as_deref(), params["turn"]["id"].as_str())
                        && active != event
                    {
                        continue;
                    }
                    match method.as_str() {
                        "turn/started" => {
                            if let Some(tid) = params["turn"]["id"].as_str() {
                                state.turn_id = Some(tid.to_string());
                                if interrupted && !interrupt_sent {
                                    interrupt_sent = true;
                                    let engine = self.codex.as_mut().expect("running");
                                    let _ = engine
                                        .client
                                        .send_request(
                                            "turn/interrupt",
                                            json!({ "threadId": thread, "turnId": tid }),
                                        )
                                        .await;
                                }
                            }
                        }
                        // A steer sent as the turn ended may still have no
                        // answer: the loop finishes once it does.
                        "turn/completed" => {
                            let deadline = tokio::time::Instant::now() + STEER_TIMEOUT;
                            state.completed = Some((params["turn"].clone(), deadline));
                        }
                        _ => {
                            self.codex_notification(&method, &params, &mut state, tx);
                            self.codex_record_late(&mut state, false);
                        }
                    }
                }
                Incoming::Request { id, method, params } => {
                    self.codex_request(&id, &method, &params, &mut state, tx, cancel)
                        .await?;
                }
            }
        }
    }

    /// Sends the guides waiting to Codex, which adds them to the running
    /// turn before its next request to the model.
    async fn codex_steer(&mut self, thread: &str, state: &mut TurnState) -> Result<()> {
        let (Some(inbox), Some(engine)) = (&self.inbox, self.codex.as_mut()) else {
            return Ok(());
        };
        for pending in inbox.lend() {
            engine.steer(thread, pending, state).await?;
        }
        Ok(())
    }

    /// Tells the model when Full access turned on or off during the turn, or
    /// its conversation was compacted, as a guide would be: the user may
    /// switch and leave, so the rest of the turn is what needs it.
    async fn codex_tell_full_access(&mut self, thread: &str, state: &mut TurnState) -> Result<()> {
        let mut sent = state.steers.iter().map(|s| &s.pending).chain(&state.late);
        let sent = sent.rfind(|p| p.is_reminder());
        let news = self.full_access_news(false, sent.map(|p| p.prompt.text.as_str()));
        self.retell_full_access = false;
        if let (Some(text), Some(engine)) = (news, self.codex.as_mut()) {
            let pending = crate::followup::Pending::reminder(text);
            engine.steer(thread, pending, state).await?;
        }
        Ok(())
    }

    /// The guide at `at` is part of the turn.
    fn codex_steered(
        &mut self,
        at: usize,
        state: &mut TurnState,
        tx: &mpsc::UnboundedSender<AgentEvent>,
    ) {
        let steer = state.steers.remove(at);
        self.guide_taken(&steer.pending, tx);
        state.late.push(steer.pending);
    }

    /// Adds the guides taken up to the history, unless a tool still runs
    /// (`all`: even then).
    fn codex_record_late(&mut self, state: &mut TurnState, all: bool) {
        if all || state.called.len() == state.finished.len() {
            for guide in state.late.drain(..) {
                crate::followup::record_guide(&mut self.history, &guide);
            }
        }
    }

    /// The turn is over: the guides Codex accepted without showing them as
    /// items (an older one names none) went with it, unless it was cut short.
    fn codex_settle_steers(
        &mut self,
        turn: &Value,
        state: &mut TurnState,
        tx: &mpsc::UnboundedSender<AgentEvent>,
    ) {
        while !state.steers.is_empty() {
            if turn["status"] == "completed" {
                self.codex_steered(0, state, tx);
            } else {
                let steer = state.steers.remove(0);
                self.guide_given_back(steer.pending.id, tx);
            }
        }
        self.codex_record_late(state, true);
    }

    fn codex_finish_turn(
        &self,
        turn: &Value,
        interrupted: bool,
        tx: &mpsc::UnboundedSender<AgentEvent>,
    ) -> Result<bool> {
        match turn["status"].as_str().unwrap_or("completed") {
            "completed" => Ok(!interrupted),
            "interrupted" => Ok(false),
            "failed" => {
                let msg = turn["error"]["message"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Codex turn failed");
                Err(signed_in(anyhow!("{msg}")))
            }
            other => {
                let _ = tx.send(AgentEvent::Notice(format!(
                    "Codex ended the turn: {other}."
                )));
                Ok(!interrupted)
            }
        }
    }

    /// Maps one Codex v2 notification to [`AgentEvent`]s and history.
    fn codex_notification(
        &mut self,
        method: &str,
        params: &Value,
        state: &mut TurnState,
        tx: &mpsc::UnboundedSender<AgentEvent>,
    ) {
        match method {
            "item/agentMessage/delta" => {
                let Some(delta) = params["delta"].as_str().filter(|s| !s.is_empty()) else {
                    return;
                };
                if let Some(id) = params["itemId"].as_str() {
                    state.streamed_items.insert(id.to_string());
                }
                push_text(&mut self.history, delta, false);
                let _ = tx.send(AgentEvent::TextDelta(delta.to_string()));
            }
            "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
                let Some(delta) = params["delta"].as_str().filter(|s| !s.is_empty()) else {
                    return;
                };
                if let Some(id) = params["itemId"].as_str() {
                    state.streamed_items.insert(id.to_string());
                }
                push_text(&mut self.history, delta, true);
                let _ = tx.send(AgentEvent::ThinkingDelta(delta.to_string()));
            }
            "item/plan/delta" => {
                let Some(delta) = params["delta"].as_str().filter(|s| !s.is_empty()) else {
                    return;
                };
                if let Some(id) = params["itemId"].as_str() {
                    state.streamed_items.insert(id.to_string());
                }
                push_text(&mut self.history, delta, false);
                let _ = tx.send(AgentEvent::TextDelta(delta.to_string()));
            }
            "item/commandExecution/outputDelta" | "item/fileChange/outputDelta" => {
                if let (Some(id), Some(delta)) =
                    (params["itemId"].as_str(), params["delta"].as_str())
                    && !delta.is_empty()
                {
                    let _ = tx.send(AgentEvent::ToolOutput {
                        id: id.to_string(),
                        text: delta.to_string(),
                    });
                }
            }
            "item/mcpToolCall/progress" => {
                if let (Some(id), Some(message)) =
                    (params["itemId"].as_str(), params["message"].as_str())
                    && !message.is_empty()
                {
                    let _ = tx.send(AgentEvent::ToolOutput {
                        id: id.to_string(),
                        text: format!("{message}\n"),
                    });
                }
            }
            "item/started" => self.codex_item_started(&params["item"], state, tx),
            "item/completed" => self.codex_item_completed(&params["item"], state, tx),
            "turn/plan/updated" => {
                let todos: Vec<Todo> = params["plan"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|s| {
                        Some(Todo {
                            content: s["step"].as_str()?.to_string(),
                            status: plan_step_status(s["status"].as_str().unwrap_or("pending"))
                                .to_string(),
                        })
                    })
                    .collect();
                self.state.todos = todos.clone();
                let _ = tx.send(AgentEvent::Todos(todos));
            }
            "thread/tokenUsage/updated" => {
                self.codex_token_usage(&params["tokenUsage"], tx);
            }
            "thread/compacted" => {
                self.retell_reminders();
                self.context_tokens = 0;
                let _ = tx.send(AgentEvent::ContextTokens(0));
            }
            RATE_LIMITS => self.note_usage(crate::usage::codex_event(params)),
            "error" => {
                if params["willRetry"].as_bool() == Some(true)
                    && let Some(msg) = params["error"]["message"].as_str()
                    && !msg.is_empty()
                {
                    let _ = tx.send(AgentEvent::Notice(format!("Codex retrying: {msg}")));
                }
            }
            _ => {}
        }
    }

    fn codex_item_started(
        &mut self,
        item: &Value,
        state: &mut TurnState,
        tx: &mpsc::UnboundedSender<AgentEvent>,
    ) {
        let Some(id) = item["id"].as_str().map(String::from) else {
            return;
        };
        match item["type"].as_str().unwrap_or("") {
            // A message of the user's joined the conversation: the prompt,
            // or a guide.
            "userMessage" => {
                if let Some(client) = item["clientId"].as_str()
                    && let Some(at) = state
                        .steers
                        .iter()
                        .position(|s| steer_id(&s.pending) == client)
                {
                    self.codex_steered(at, state, tx);
                }
            }
            "commandExecution" => {
                if !state.called.insert(id.clone()) {
                    return;
                }
                let cmd = item["command"].as_str().unwrap_or("");
                let input = json!({ "command": cmd });
                let summary = crate::tools::summarize_in("bash", &input, &self.cwd);
                let _ = tx.send(AgentEvent::ToolCall {
                    id: id.clone(),
                    name: "bash".into(),
                    summary,
                    input: input.clone(),
                    diff: None,
                });
                append(
                    &mut self.history,
                    Role::Assistant,
                    Block::ToolUse {
                        id,
                        name: "bash".into(),
                        input,
                    },
                );
            }
            "fileChange" => {
                let (name, input, diff, paths) = describe_file_changes(&item["changes"], &self.cwd);
                state.file_changes.insert(
                    id.clone(),
                    FileChangeInfo {
                        name: name.clone(),
                        input: input.clone(),
                        diff: diff.clone(),
                        paths: paths.clone(),
                    },
                );
                if !state.called.insert(id.clone()) {
                    return;
                }
                let summary = if paths.len() > 1 {
                    paths.join(", ")
                } else {
                    crate::tools::summarize_in(&name, &input, &self.cwd)
                };
                let _ = tx.send(AgentEvent::ToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    summary,
                    input: input.clone(),
                    diff,
                });
                append(
                    &mut self.history,
                    Role::Assistant,
                    Block::ToolUse { id, name, input },
                );
            }
            "mcpToolCall" => {
                if !state.called.insert(id.clone()) {
                    return;
                }
                let server = item["server"].as_str().unwrap_or("");
                let engine = self.codex.as_ref();
                let raw_name = crate::mcp::tool_name(
                    engine.map_or(server, |e| e.server_name(server)),
                    item["tool"].as_str().unwrap_or(""),
                );
                let name = crate::bridge::local_name(&raw_name).map_or(raw_name, String::from);
                let input = item["arguments"].clone();
                let summary = crate::tools::summarize_in(&name, &input, &self.cwd);
                let _ = tx.send(AgentEvent::ToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    summary,
                    input: input.clone(),
                    diff: None,
                });
                append(
                    &mut self.history,
                    Role::Assistant,
                    Block::ToolUse { id, name, input },
                );
            }
            "webSearch" => {
                if !state.called.insert(id.clone()) {
                    return;
                }
                let input = json!({ "query": item["query"].as_str().unwrap_or("") });
                let summary = crate::tools::summarize_in("web_search", &input, &self.cwd);
                let _ = tx.send(AgentEvent::ToolCall {
                    id: id.clone(),
                    name: "web_search".into(),
                    summary,
                    input: input.clone(),
                    diff: None,
                });
                append(
                    &mut self.history,
                    Role::Assistant,
                    Block::ToolUse {
                        id,
                        name: "web_search".into(),
                        input,
                    },
                );
            }
            _ => {}
        }
    }

    fn codex_item_completed(
        &mut self,
        item: &Value,
        state: &mut TurnState,
        tx: &mpsc::UnboundedSender<AgentEvent>,
    ) {
        let Some(id) = item["id"].as_str().map(String::from) else {
            return;
        };
        match item["type"].as_str().unwrap_or("") {
            "userMessage" => self.codex_item_started(item, state, tx),
            "agentMessage" | "plan" => {
                if !state.streamed_items.contains(&id)
                    && let Some(text) = item["text"].as_str()
                    && !text.is_empty()
                {
                    push_text(&mut self.history, text, false);
                    let _ = tx.send(AgentEvent::TextDelta(text.to_string()));
                }
            }
            "commandExecution" => {
                self.codex_item_started(item, state, tx);
                if !state.finished.insert(id.clone()) {
                    return;
                }
                let status = item["status"].as_str().unwrap_or("");
                let exit = item["exitCode"].as_i64();
                let refused = state.refused_items.remove(&id);
                let is_error = refused.is_some()
                    || matches!(status, "failed" | "declined")
                    || exit.is_some_and(|c| c != 0);
                let content = if let Some(note) = refused {
                    note
                } else if let Some(out) =
                    item["aggregatedOutput"].as_str().filter(|s| !s.is_empty())
                {
                    out.to_string()
                } else if status == "declined" {
                    "User denied permission.".into()
                } else if is_error {
                    "Failed.".into()
                } else {
                    "Done.".into()
                };
                self.emit_tool_result(id, content, is_error, tx);
            }
            "fileChange" => {
                self.codex_item_started(item, state, tx);
                if !state.finished.insert(id.clone()) {
                    return;
                }
                let info = state.file_changes.remove(&id);
                let status = item["status"].as_str().unwrap_or("");
                let refused = state.refused_items.remove(&id);
                let is_error = refused.is_some() || matches!(status, "failed" | "declined");
                let content = if let Some(note) = refused {
                    note
                } else if status == "declined" {
                    "User denied permission.".into()
                } else if is_error {
                    "Failed.".into()
                } else {
                    let paths = info
                        .map(|i| i.paths)
                        .unwrap_or_else(|| describe_file_changes(&item["changes"], &self.cwd).3);
                    if paths.is_empty() {
                        "Done.".into()
                    } else {
                        format!("Updated {}", paths.join(", "))
                    }
                };
                self.emit_tool_result(id, content, is_error, tx);
            }
            "mcpToolCall" => {
                self.codex_item_started(item, state, tx);
                if !state.finished.insert(id.clone()) {
                    return;
                }
                let is_error =
                    item["status"].as_str() == Some("failed") || !item["error"].is_null();
                let content = mcp_result_text(item);
                self.emit_tool_result(id, content, is_error, tx);
            }
            "webSearch" => {
                self.codex_item_started(item, state, tx);
                if !state.finished.insert(id.clone()) {
                    return;
                }
                let query = item["query"].as_str().unwrap_or("");
                let content = if query.is_empty() {
                    "Done.".into()
                } else {
                    format!("Searched: {query}")
                };
                self.emit_tool_result(id, content, false, tx);
            }
            _ => {}
        }
    }

    fn emit_tool_result(
        &mut self,
        id: String,
        content: String,
        is_error: bool,
        tx: &mpsc::UnboundedSender<AgentEvent>,
    ) {
        let _ = tx.send(AgentEvent::ToolResult {
            id: id.clone(),
            content: content.clone(),
            is_error,
            full_output: None,
            total_lines: None,
        });
        append(
            &mut self.history,
            Role::User,
            Block::ToolResult {
                tool_use_id: id,
                content,
                is_error,
                images: Vec::new(),
                output: None,
            },
        );
    }

    /// Updates session usage and context window from `thread/tokenUsage/updated`.
    fn codex_token_usage(&mut self, u: &Value, tx: &mpsc::UnboundedSender<AgentEvent>) {
        self.note_context_window(u["modelContextWindow"].as_u64(), tx);
        let last = &u["last"];
        let ctx = last["inputTokens"]
            .as_u64()
            .filter(|&n| n > 0)
            .or_else(|| last["totalTokens"].as_u64().filter(|&n| n > 0));
        if let Some(used) = ctx {
            self.context_tokens = used;
        }
        let total = &u["total"];
        let n = |k: &str| total[k].as_u64().unwrap_or(0);
        let reported = Usage {
            input_tokens: n("inputTokens") + n("cacheWriteInputTokens"),
            output_tokens: n("outputTokens"),
            cache_read_tokens: n("cachedInputTokens"),
        };
        let prev = self
            .codex
            .as_ref()
            .map(|e| e.last_total_usage)
            .unwrap_or_default();
        self.usage = Usage {
            input_tokens: self
                .usage
                .input_tokens
                .saturating_add(reported.input_tokens.saturating_sub(prev.input_tokens)),
            output_tokens: self
                .usage
                .output_tokens
                .saturating_add(reported.output_tokens.saturating_sub(prev.output_tokens)),
            cache_read_tokens: self.usage.cache_read_tokens.saturating_add(
                reported
                    .cache_read_tokens
                    .saturating_sub(prev.cache_read_tokens),
            ),
        };
        if let Some(e) = self.codex.as_mut() {
            e.last_total_usage = reported;
        }
        let _ = tx.send(AgentEvent::Usage(self.usage));
        let _ = tx.send(AgentEvent::ContextTokens(self.context_tokens));
    }

    /// Answers an interactive server request from `codex app-server`.
    async fn codex_request(
        &mut self,
        id: &Value,
        method: &str,
        params: &Value,
        state: &mut TurnState,
        tx: &mpsc::UnboundedSender<AgentEvent>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        match method {
            MCP_ELICITATION => {
                let answer = self.codex_mcp_approval(params, state, tx, cancel).await;
                self.codex
                    .as_mut()
                    .expect("running")
                    .client
                    .respond(id, answer)
                    .await
                    .context("could not send MCP approval response to Codex")
            }
            "item/commandExecution/requestApproval" => {
                let answer = self.codex_command_approval(params, state, tx, cancel).await;
                let engine = self.codex.as_mut().expect("running");
                engine.client.respond(id, answer).await
            }
            "item/fileChange/requestApproval" => {
                let answer = self
                    .codex_file_change_approval(params, state, tx, cancel)
                    .await;
                let engine = self.codex.as_mut().expect("running");
                engine.client.respond(id, answer).await
            }
            "item/permissions/requestApproval" => {
                let answer = self.codex_permissions_approval(params, tx, cancel).await;
                let engine = self.codex.as_mut().expect("running");
                engine.client.respond(id, answer).await
            }
            "item/tool/requestUserInput" => {
                let answer = self.codex_user_input(params, tx, cancel).await;
                let engine = self.codex.as_mut().expect("running");
                engine.client.respond(id, answer).await
            }
            _ => {
                let engine = self.codex.as_mut().expect("running");
                engine
                    .client
                    .respond_error(id, acp::METHOD_NOT_FOUND, "not supported by agentex")
                    .await
            }
        }
    }

    async fn codex_mcp_approval(
        &mut self,
        params: &Value,
        state: &TurnState,
        tx: &mpsc::UnboundedSender<AgentEvent>,
        cancel: &CancellationToken,
    ) -> Value {
        use crate::agent::Verdict;
        let engine = self.codex.as_ref().expect("running");
        let thread = &engine.thread;
        // turnId is nullable when app-server cannot correlate an elicitation.
        if params["threadId"] != *thread
            || (!params["turnId"].is_null()
                && params["turnId"].as_str() != state.turn_id.as_deref())
        {
            return cancel_elicitation(tx, "request belongs to another thread or turn");
        }
        let meta = &params["_meta"];
        let (Some(server), Some(tool), Some(message)) = (
            params["serverName"]
                .as_str()
                .map(|s| engine.server_name(s).to_string()),
            meta["tool_name"].as_str(),
            params["message"].as_str(),
        ) else {
            return cancel_elicitation(tx, "unsupported elicitation or missing tool details");
        };
        // Only Codex's privileged, empty tool approval form can be answered
        // with a yes/no card. Never submit arbitrary forms or open URLs.
        if params["mode"] != "form"
            || meta["codex_approval_kind"] != "mcp_tool_call"
            || !(meta["codex_requires_user_input"].is_null()
                || meta["codex_requires_user_input"] == false)
            || params["requestedSchema"] != json!({"type":"object","properties":{}})
            || server.trim().is_empty()
            || tool.trim().is_empty()
            || message.trim().is_empty()
        {
            return cancel_elicitation(
                tx,
                "unsupported elicitation; only empty tool approval forms are supported",
            );
        }
        let name = crate::mcp::tool_name(&server, tool);
        let input = &meta["tool_params"];
        let own_server = engine
            .own
            .iter()
            .any(|s| params["serverName"] == s.name.as_str());
        let (read_only, writes) = crate::mcp::marks(&meta["tool_annotations"]);
        let mut modes = self.mode_cell.subscribe();
        self.sync_mode();

        let verdict = self.verdict(&name, input);
        if let Verdict::Deny(note) = verdict {
            return cancel_elicitation(tx, &note);
        }
        if server != crate::bridge::SERVER && writes && self.local_read_only() {
            return cancel_elicitation(tx, crate::agent::LOCAL_MCP_REFUSAL);
        }
        let destructive = meta["tool_annotations"]["destructiveHint"] == true;
        if own_server && destructive && self.mode == Mode::Plan {
            return cancel_elicitation(tx, crate::agent::PLAN_MCP_REFUSAL);
        }
        if cancel.is_cancelled() {
            return cancel_elicitation(tx, "turn interrupted");
        }
        // Full access never asks, Codex's own challenges included. A deny
        // rule may also name the bridge's tool as agentex's own loop does.
        let own = (server == crate::bridge::SERVER)
            .then(|| crate::bridge::local_name(&name))
            .flatten()
            .filter(|own| *own == tool);
        let full_access = |agent: &Self| {
            if agent.mode != Mode::Bypass {
                return None;
            }
            if let Some(own) = own
                && let Verdict::Deny(note) = agent.verdict(own, input)
            {
                return Some(cancel_elicitation(tx, &note));
            }
            Some(json!({"action":"accept","content":{},"_meta":null}))
        };
        // A rule against reaching other chats, by either name, comes before
        // the card.
        if own == Some(crate::follow_up_worktree::TOOL)
            && let Verdict::Deny(note) = self.verdict(crate::follow_up_worktree::TOOL, input)
        {
            return cancel_elicitation(tx, &note);
        }
        // Reading the project's status changes nothing: it runs unasked in
        // every mode, as in agentex's own loop, unless a rule denies it.
        if own == Some(crate::project_status::TOOL) {
            return match self.verdict(crate::project_status::TOOL, input) {
                Verdict::Deny(note) => cancel_elicitation(tx, &note),
                _ => json!({"action":"accept","content":{},"_meta":null}),
            };
        }
        if let Some(answer) = full_access(self) {
            return answer;
        }
        // Codex asks about every tool of its own servers so that the chat's
        // rules decide. Unasked run the ones they allow, as in agentex's
        // own loop, and, unless a rule says to ask, the ones that only read.
        let rule = crate::permissions::Behavior::Ask;
        let asks = self.permissions.matches(rule, &name, input, &self.cwd);
        let runs = matches!(verdict, Verdict::Allow) || read_only;
        if own_server && runs && !asks {
            return json!({"action":"accept","content":{},"_meta":null});
        }
        let (always, project_rules) = match verdict {
            // Kept by name, for the whole tool: only if no other has it.
            Verdict::Ask {
                allow_always: true, ..
            } if own_server
                && name == format!("mcp__{server}__{tool}")
                && name.matches("__").count() == 2 =>
            {
                let rule = crate::permissions::suggest(&name, &json!({}), &self.cwd);
                (true, rule)
            }
            _ => (false, Vec::new()),
        };
        let mut summary = format!("{server} / {tool} — {message}");
        if !input.is_null() {
            summary.push_str(&format!(" {input}"));
        }
        // For the other servers each challenge takes a one-time decision.
        let (reply, mut rx) = oneshot::channel();
        let _ = tx.send(AgentEvent::PermissionRequest {
            tool: name.clone(),
            summary,
            diff: None,
            allow_always: always,
            project_rules: project_rules.iter().map(ToString::to_string).collect(),
            reply,
        });
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return cancel_elicitation(tx, "turn interrupted"),
                decision = &mut rx => return match decision {
                    Ok(Decision::Allow) => json!({"action":"accept","content":{},"_meta":null}),
                    Ok(Decision::Deny) => json!({"action":"decline","content":null,"_meta":null}),
                    Ok(Decision::AllowAlways) if always => {
                        self.always_allow.insert(name);
                        json!({"action":"accept","content":{},"_meta":null})
                    }
                    Ok(Decision::AllowProject) if !project_rules.is_empty() => {
                        self.allow_in_project(project_rules, tx);
                        json!({"action":"accept","content":{},"_meta":null})
                    }
                    Ok(Decision::AllowAlways | Decision::AllowProject) | Err(_) =>
                        cancel_elicitation(tx, "no valid one-time permission reply received"),
                },
                // A switch to Full access answers the open card.
                Ok(()) = modes.changed() => {
                    self.sync_mode();
                    if let Some(answer) = full_access(self) {
                        return answer;
                    }
                }
            }
        }
    }

    /// Answers `item/commandExecution/requestApproval`.
    async fn codex_command_approval(
        &mut self,
        params: &Value,
        state: &mut TurnState,
        tx: &mpsc::UnboundedSender<AgentEvent>,
        cancel: &CancellationToken,
    ) -> Value {
        let cmd = params["command"].as_str().unwrap_or("");
        let mut input = json!({ "command": cmd });
        if let Some(reason) = params["reason"].as_str().filter(|r| !r.is_empty()) {
            input["description"] = json!(reason);
        }
        let item_id = params["itemId"].as_str().map(String::from);

        let mut modes = self.mode_cell.subscribe();
        self.sync_mode();
        match self.local_verdict("bash", &input) {
            Some(crate::agent::Verdict::Deny(note)) => {
                if let Some(id) = item_id {
                    state.refused_items.insert(id, note);
                }
                return json!({ "decision": "decline" });
            }
            Some(crate::agent::Verdict::Allow) => return json!({ "decision": "accept" }),
            Some(crate::agent::Verdict::Ask { .. }) | None => {}
        }
        // Full access never asks; in the other modes a destructive command
        // is asked about, every time.
        let bypass = self.mode == Mode::Bypass;
        let always_asks = !bypass && self.always_asks("bash", &input);
        if bypass || (!always_asks && self.task_allows("bash", &input)) {
            return json!({ "decision": "accept" });
        }

        let (reply, mut rx) = oneshot::channel();
        let _ = tx.send(AgentEvent::PermissionRequest {
            tool: "bash".into(),
            summary: crate::tools::summarize_in("bash", &input, &self.cwd),
            diff: None,
            allow_always: !always_asks,
            project_rules: Vec::new(),
            reply,
        });
        let decision = loop {
            tokio::select! {
                _ = cancel.cancelled() => return json!({ "decision": "cancel" }),
                d = &mut rx => break d.unwrap_or(Decision::Deny),
                Ok(()) = modes.changed() => {
                    self.sync_mode();
                    if self.mode == Mode::Bypass
                        || (!always_asks && self.task_allows("bash", &input))
                    {
                        break Decision::Allow;
                    }
                }
            }
        };
        match decision {
            Decision::Allow => json!({ "decision": "accept" }),
            Decision::AllowAlways | Decision::AllowProject => {
                json!({ "decision": "acceptForSession" })
            }
            Decision::Deny => json!({ "decision": "decline" }),
        }
    }

    /// Answers `item/fileChange/requestApproval`.
    async fn codex_file_change_approval(
        &mut self,
        params: &Value,
        state: &mut TurnState,
        tx: &mpsc::UnboundedSender<AgentEvent>,
        cancel: &CancellationToken,
    ) -> Value {
        let item_id = params["itemId"].as_str().map(String::from);
        let info = item_id
            .as_deref()
            .and_then(|id| state.file_changes.get(id))
            .cloned();
        let (name, input, diff, summary) = match info {
            Some(i) => {
                let summary = if i.paths.len() > 1 {
                    i.paths.join(", ")
                } else {
                    crate::tools::summarize_in(&i.name, &i.input, &self.cwd)
                };
                (i.name, i.input, i.diff, summary)
            }
            None => {
                let path = params["grantRoot"].as_str().unwrap_or("");
                let input = json!({ "path": path });
                let summary = params["reason"]
                    .as_str()
                    .filter(|r| !r.is_empty())
                    .map(String::from)
                    .unwrap_or_else(|| crate::tools::summarize_in("edit", &input, &self.cwd));
                ("edit".into(), input, None, summary)
            }
        };

        let mut modes = self.mode_cell.subscribe();
        self.sync_mode();
        match self.local_verdict(&name, &input) {
            Some(crate::agent::Verdict::Deny(note)) => {
                if let Some(id) = item_id {
                    state.refused_items.insert(id, note);
                }
                return json!({ "decision": "decline" });
            }
            Some(crate::agent::Verdict::Allow) => return json!({ "decision": "accept" }),
            Some(crate::agent::Verdict::Ask { .. }) | None => {}
        }
        if self.mode == Mode::Plan {
            if let Some(id) = item_id {
                state.refused_items.insert(id, PLAN_REFUSAL.into());
            }
            return json!({ "decision": "decline" });
        }
        if matches!(self.mode, Mode::Bypass | Mode::AcceptEdits) {
            return json!({ "decision": "accept" });
        }

        let (reply, mut rx) = oneshot::channel();
        let _ = tx.send(AgentEvent::PermissionRequest {
            tool: name,
            summary,
            diff,
            allow_always: true,
            project_rules: Vec::new(),
            reply,
        });
        let decision = loop {
            tokio::select! {
                _ = cancel.cancelled() => return json!({ "decision": "cancel" }),
                d = &mut rx => break d.unwrap_or(Decision::Deny),
                Ok(()) = modes.changed() => {
                    self.sync_mode();
                    if matches!(self.mode, Mode::Bypass | Mode::AcceptEdits) {
                        break Decision::Allow;
                    }
                }
            }
        };
        match decision {
            Decision::Allow => json!({ "decision": "accept" }),
            Decision::AllowAlways | Decision::AllowProject => {
                json!({ "decision": "acceptForSession" })
            }
            Decision::Deny => json!({ "decision": "decline" }),
        }
    }

    /// Answers `item/permissions/requestApproval`.
    async fn codex_permissions_approval(
        &mut self,
        params: &Value,
        tx: &mpsc::UnboundedSender<AgentEvent>,
        cancel: &CancellationToken,
    ) -> Value {
        let mut modes = self.mode_cell.subscribe();
        self.sync_mode();
        if self.mode == Mode::Bypass {
            return json!({ "permissions": params["permissions"], "scope": "session" });
        }
        if self.mode == Mode::Plan {
            return json!({ "permissions": {}, "scope": "turn" });
        }

        let (reply, mut rx) = oneshot::channel();
        let _ = tx.send(AgentEvent::PermissionRequest {
            tool: "permissions".into(),
            summary: summarize_permissions(params),
            diff: None,
            allow_always: true,
            project_rules: Vec::new(),
            reply,
        });
        let decision = loop {
            tokio::select! {
                _ = cancel.cancelled() => return json!({ "permissions": {}, "scope": "turn" }),
                d = &mut rx => break d.unwrap_or(Decision::Deny),
                Ok(()) = modes.changed() => {
                    self.sync_mode();
                    if self.mode == Mode::Bypass {
                        break Decision::AllowAlways;
                    }
                }
            }
        };
        match decision {
            Decision::Allow => json!({ "permissions": params["permissions"], "scope": "turn" }),
            Decision::AllowAlways | Decision::AllowProject => {
                json!({ "permissions": params["permissions"], "scope": "session" })
            }
            Decision::Deny => json!({ "permissions": {}, "scope": "turn" }),
        }
    }

    /// Answers `item/tool/requestUserInput` via [`AgentEvent::Question`].
    async fn codex_user_input(
        &mut self,
        params: &Value,
        tx: &mpsc::UnboundedSender<AgentEvent>,
        cancel: &CancellationToken,
    ) -> Value {
        let item_id = params["itemId"].as_str().unwrap_or("question").to_string();
        let mut q_ids = Vec::new();
        let mut questions = Vec::new();
        for q in params["questions"].as_array().into_iter().flatten() {
            let Some(qid) = q["id"].as_str() else {
                continue;
            };
            let options: Vec<Choice> = q["options"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|o| {
                    Some(Choice {
                        label: o["label"].as_str()?.to_string(),
                        description: o["description"].as_str().unwrap_or("").to_string(),
                    })
                })
                .collect();
            q_ids.push(qid.to_string());
            questions.push(Question {
                question: q["question"].as_str().unwrap_or("").to_string(),
                header: q["header"].as_str().unwrap_or("").to_string(),
                options,
                multi_select: false,
            });
        }
        if questions.is_empty() {
            return json!({ "answers": {} });
        }

        let (reply, rx) = oneshot::channel();
        let _ = tx.send(AgentEvent::Question {
            id: item_id,
            questions,
            reply,
        });
        let answers = tokio::select! {
            _ = cancel.cancelled() => Vec::new(),
            ans = rx => ans.unwrap_or_default(),
        };
        let mut out = Map::new();
        for (qid, ans) in q_ids.into_iter().zip(answers) {
            let list = match ans.filter(|s| !s.trim().is_empty()) {
                Some(s) => vec![Value::String(s)],
                None => Vec::new(),
            };
            out.insert(qid, json!({ "answers": list }));
        }
        json!({ "answers": Value::Object(out) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_parses_login_output() {
        assert_eq!(
            parse_login_status("Logged in using ChatGPT"),
            Some("ChatGPT".into())
        );
        assert_eq!(
            parse_login_status("Logged in as dev@example.com (Plus)."),
            Some("dev@example.com".into())
        );
        assert_eq!(parse_login_status("Not logged in"), None);

        let s = Status {
            version: Some("0.178.0".into()),
            logged_in: true,
            account: Some("ChatGPT".into()),
            error: None,
        };
        assert_eq!(s.summary(), "Codex 0.178.0: signed in (ChatGPT).");

        let s_email = Status {
            version: Some("0.178.0".into()),
            logged_in: true,
            account: Some("dev@example.com".into()),
            error: None,
        };
        assert_eq!(
            s_email.summary(),
            "Codex 0.178.0: signed in as dev@example.com."
        );

        assert!(Status::default().summary().starts_with("Codex not found"));
    }

    #[tokio::test]
    async fn status_of_a_missing_cli() {
        let s = status("/nonexistent/codex").await;
        assert!(s.version.is_none() && !s.logged_in);
        assert!(s.summary().contains("codex login"), "{}", s.summary());
    }

    #[test]
    fn model_page_skips_hidden_and_uses_display_name() {
        let data = json!([
            { "id": "m1", "model": "gpt-5.4", "displayName": "GPT-5.4", "description": "Flagship", "hidden": false },
            { "id": "m2", "model": "hidden-model", "displayName": "Hidden", "hidden": true },
            { "id": "m3", "model": "gpt-5.3-codex", "displayName": "", "hidden": false },
        ]);
        let models = parse_model_page(&data);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].value, "gpt-5.4");
        assert_eq!(models[0].display_name, "GPT-5.4");
        assert_eq!(models[0].description.as_deref(), Some("Flagship"));
        assert_eq!(models[1].value, "gpt-5.3-codex");
        assert_eq!(models[1].display_name, "gpt-5.3-codex");
    }

    #[test]
    fn policies_match_modes() {
        assert_eq!(
            thread_policy(Mode::Plan, false),
            ("on-request", "read-only")
        );
        assert_eq!(
            thread_policy(Mode::Default, false),
            ("untrusted", "workspace-write")
        );
        assert_eq!(
            thread_policy(Mode::AcceptEdits, false),
            ("untrusted", "workspace-write")
        );
        assert_eq!(
            thread_policy(Mode::Bypass, false),
            ("untrusted", "danger-full-access")
        );
        for mode in [Mode::Plan, Mode::Default, Mode::AcceptEdits, Mode::Bypass] {
            assert_eq!(thread_policy(mode, true), ("untrusted", "read-only"));
            assert_eq!(
                turn_policy(mode, true),
                ("untrusted", json!({ "type": "readOnly" }))
            );
        }

        assert_eq!(
            turn_policy(Mode::Plan, false),
            ("on-request", json!({ "type": "readOnly" }))
        );
        assert_eq!(
            turn_policy(Mode::Bypass, false),
            ("untrusted", json!({ "type": "dangerFullAccess" }))
        );
    }

    #[test]
    fn turn_input_places_images_first() {
        let img = ImageSource::Base64 {
            media_type: "image/png".into(),
            data: "AAAA".into(),
        };
        assert_eq!(
            turn_input("check this", &[img]),
            json!([
                { "type": "image", "url": "data:image/png;base64,AAAA" },
                { "type": "text", "text": "check this" },
            ])
        );
    }

    #[test]
    fn mcp_config_builds_codex_override() {
        let mut servers = BTreeMap::new();
        servers.insert(
            "plugin:kit:db".to_string(),
            ServerConfig {
                command: "db-mcp".into(),
                args: vec!["--ro".into()],
                env: BTreeMap::from([("TOKEN".to_string(), "t".to_string())]),
            },
        );
        assert_eq!(
            mcp_config(&servers, Some("http://127.0.0.1:1/mcp/s"), &[]).0,
            Some(json!({
                "mcp_servers": {
                    "plugin_kit_db": {
                        "command": "db-mcp",
                        "args": ["--ro"],
                        "env": { "TOKEN": "t" },
                    },
                    "agentex": { "url": "http://127.0.0.1:1/mcp/s" },
                }
            }))
        );
        assert_eq!(mcp_config(&BTreeMap::new(), None, &[]).0, None);
    }

    #[test]
    fn a_renamed_server_takes_no_other_ones_name() {
        let server = |arg: &str| ServerConfig {
            command: "s".into(),
            args: vec![arg.into()],
            ..Default::default()
        };
        let servers = BTreeMap::from([
            ("fs".to_string(), server("one")),
            ("fs_agentex".to_string(), server("two")),
        ]);
        let theirs = json!({ "mcp_servers": { "fs": { "command": "theirs" } } });
        let layer = json!({ "name": { "type": "user", "file": "c" }, "config": theirs });
        let read = json!({ "config": theirs, "layers": [layer] });
        let setup = Setup {
            inherit: crate::own_mcp::Inherit::NONE,
            claude_file: PathBuf::new(),
            gemini_dir: PathBuf::new(),
            data_dir: PathBuf::new(),
        };
        let own = crate::own_mcp::codex(&setup, Path::new("/"), &[], &read);
        let (config, renamed) = mcp_config(&servers, None, &own);
        let config = &config.unwrap()["mcp_servers"];
        assert_eq!(config["fs"], json!({ "enabled": false }));
        assert_eq!(config["fs_agentex"]["args"], json!(["two"]));
        assert_eq!(config["fs_agentex_agentex"]["args"], json!(["one"]));
        assert_eq!(renamed["fs_agentex_agentex"], "fs");
        assert_eq!(renamed.len(), 1);
    }

    #[test]
    fn a_servers_failure_is_told_without_codexs_types() {
        let said = "MCP client for `x` failed to start: Send message error Transport \
                    [codex_rmcp_client::A<B>] error: Client error: HTTP 500, when send \
                    initialize request: Send message error Transport [A<B>] error: again";
        assert_eq!(cause(said), "Client error: HTTP 500");
        assert_eq!(cause("No such file"), "No such file");
    }
}
