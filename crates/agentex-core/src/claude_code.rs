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

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::ChildStdin;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::agent::{Agent, AgentEvent, Decision, Mode};
use crate::ask::Answers;
use crate::image::ImageSource;
use crate::mcp::ServerConfig;
use crate::message::{Block, Message, Role, Usage};
use crate::plan::PlanReply;
use crate::tasks::{MAX_TASK_OUTPUT, TaskInfo, TaskKind};
use crate::tools::Todo;

/// The models offered for the engine: `default` leaves Claude Code's own
/// choice; the others are the CLI's aliases for the latest of each family.
pub const MODELS: [&str; 4] = ["default", "opus", "sonnet", "haiku"];

/// For a CLI whose `result`s do not say which prompts they answer
/// (`user_message_uuids`): how long it may stay silent after a `result`
/// before the prompt is taken as answered although it was never echoed. Long,
/// as it may compact its context before it starts the prompt's turn.
const SILENT_AFTER_RESULT: Duration = Duration::from_secs(30);

/// How long a prompt waits for Claude Code to connect the user's own MCP
/// servers. It reads nothing else meanwhile, and gives up on a server that
/// doesn't answer after 30 s (its `MCP_TIMEOUT`).
const OWN_MCP_WAIT: Duration = Duration::from_secs(45);

/// A server that takes longer than this to connect or fail is slow.
const SLOW_OWN_MCP: Duration = Duration::from_secs(5);

/// How long until a slow one that failed is tried again.
const SLOW_OWN_MCP_REST: Duration = Duration::from_secs(600);

/// Keeps the claude.ai account's connectors out of every session.
const NO_CONNECTORS: (&str, &str) = ("ENABLE_CLAUDEAI_MCP_SERVERS", "false");

const SIGN_IN_HINT: &str =
    "Sign in to Claude Code in Settings › Providers, or run `claude auth login`.";

const INSTALL_HINT: &str = "Install Claude Code (https://claude.com/product/claude-code) and sign in with `claude auth login`.";

/// The executable a provider's `base_url` names: `claude` when empty.
pub fn program(base_url: &str) -> &str {
    match base_url.trim() {
        "" => "claude",
        p => p,
    }
}

/// Whether Claude Code is installed and signed in, for Settings.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    /// `claude --version`; `None` when it could not be run.
    pub version: Option<String>,
    pub logged_in: bool,
    /// The account's email, as `claude auth status` shows it.
    pub account: Option<String>,
    /// The subscription, like `max` or `team`.
    pub plan: Option<String>,
    /// When the login expires (ISO 8601).
    pub expires: Option<String>,
    /// Why the status is unknown.
    pub error: Option<String>,
}

impl Status {
    /// One line for the user.
    pub fn summary(&self) -> String {
        let Some(version) = &self.version else {
            return format!(
                "Claude Code not found{}. {INSTALL_HINT}",
                self.error
                    .as_deref()
                    .map(|e| format!(" ({e})"))
                    .unwrap_or_default()
            );
        };
        if !self.logged_in {
            return format!(
                "Claude Code {version}: not signed in. Sign in to use your subscription."
            );
        }
        let mut s = format!("Claude Code {version}: signed in");
        if let Some(a) = &self.account {
            s.push_str(&format!(" as {a}"));
        }
        if let Some(p) = &self.plan {
            s.push_str(&format!(" ({p} plan)"));
        }
        if let Some(e) = self.expires.as_deref().and_then(|e| e.get(..10)) {
            s.push_str(&format!(", login valid until {e}"));
        }
        s.push('.');
        s
    }

    /// Reads `claude auth status --json`.
    fn parse_auth(&mut self, json: &Value) {
        let text = |k: &str| json[k].as_str().filter(|s| !s.is_empty()).map(String::from);
        self.logged_in = json["loggedIn"].as_bool().unwrap_or(false);
        self.account = text("email");
        self.plan = text("subscriptionType");
        self.expires = text("loginExpiresAt");
    }
}

/// Runs `program args` with a timeout; its stdout.
async fn run_cli(program: &str, args: &[&str]) -> Result<String> {
    let out = tokio::time::timeout(
        Duration::from_secs(15),
        tokio::process::Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("timed out")??;
    if !out.status.success() && out.stdout.is_empty() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(anyhow!("{} {}", out.status, err));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// A model Claude Code offers, as its `initialize` response lists them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Model {
    /// The alias to run with (`opus`).
    pub value: String,
    /// What the CLI shows for it (`Opus 5.5`).
    pub display_name: String,
    /// The model the alias resolves to (`claude-opus-5-5`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved: Option<String>,
    /// The CLI's one-line description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// The models the last engine told us about, as last read, by the file
/// they are kept in (one per engine).
static MODELS_CACHE: Mutex<Vec<(PathBuf, Catalog)>> = Mutex::new(Vec::new());

/// What [`models`] read, and the file it read it from, so a newer file (one
/// another session wrote) is noticed without reading it again.
struct Catalog {
    /// When the file was last written and how long it was. `None` when there
    /// was nothing to read.
    stamp: Option<FileStamp>,
    models: Arc<Vec<Model>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    modified: std::time::SystemTime,
    len: u64,
}

/// How tall and how recently written `path` is, without reading it.
fn stamp(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    Some(FileStamp {
        modified: meta.modified().ok()?,
        len: meta.len(),
    })
}

/// The id of the control request [`list_models`] sends.
const MODELS_REQUEST: &str = "agentex-models";

/// Where the models of the last `initialize` response are kept, so the UIs
/// can name them before a session runs.
fn models_path() -> PathBuf {
    crate::config::config_dir().join("claude-code-models.json")
}

/// The models Claude Code offers, with the names it shows for them: what
/// the last session's (or [`list_models`]'s) `initialize` response listed,
/// else nothing. Read from `claude-code-models.json` when the file is
/// newer than the last read: a UI that names models a few times a second
/// pays a `stat`, not a parse, and a list another session wrote is not
/// missed for the life of this process.
pub fn models() -> Arc<Vec<Model>> {
    models_at(&models_path())
}

/// [`models`], read from `path` (an engine's file in the config
/// directory, or a test's).
pub(crate) fn models_at(path: &Path) -> Arc<Vec<Model>> {
    let stamp = stamp(path);
    let mut cache = MODELS_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, catalog)) = cache.iter().find(|(p, _)| p == path)
        && catalog.stamp == stamp
    {
        return catalog.models.clone();
    }
    // Nothing to read (no session has run, or the file is unreadable) is
    // remembered as nothing: the next call stats the file and reads it then,
    // so an empty answer is not kept forever.
    let models = std::sync::Arc::new(
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str::<Vec<Model>>(&text).ok())
            .unwrap_or_default(),
    );
    let catalog = Catalog {
        stamp,
        models: models.clone(),
    };
    match cache.iter_mut().find(|(p, _)| p == path) {
        Some(entry) => entry.1 = catalog,
        None => cache.push((path.to_path_buf(), catalog)),
    }
    models
}

/// The model alias `id` stands for, when Claude Code has told us.
pub(crate) fn resolved_model(id: &str) -> Option<String> {
    models()
        .iter()
        .find(|m| m.value == id)
        .and_then(|m| m.resolved.clone())
}

/// The name Claude Code shows for `id` (an alias such as `opus`, or the
/// model one resolves to), when it has told us; see [`models`].
pub fn model_name(id: &str) -> Option<String> {
    models()
        .iter()
        .find(|m| m.value == id || m.resolved.as_deref() == Some(id))
        .map(|m| m.display_name.clone())
}

/// Keeps `models` for [`models`] to find, in memory and in
/// `claude-code-models.json` of the config directory.
fn remember_models(models: &[Model]) {
    remember_models_at(&models_path(), models);
}

/// Keeps `models` for [`models_at`] to find, in memory and in `path`.
pub(crate) fn remember_models_at(path: &Path, models: &[Model]) {
    if models.is_empty() {
        return;
    }
    let mut cache = MODELS_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if cache
        .iter()
        .find(|(p, _)| p == path)
        .map(|(_, c)| c.models.as_slice())
        == Some(models)
    {
        return;
    }
    if let Ok(text) = serde_json::to_string_pretty(models) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        // Through a temporary file, so a crash never leaves half a list.
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
    // The file just written is what the cache holds, stamp included.
    let catalog = Catalog {
        stamp: stamp(path),
        models: std::sync::Arc::new(models.to_vec()),
    };
    match cache.iter_mut().find(|(p, _)| p == path) {
        Some(entry) => entry.1 = catalog,
        None => cache.push((path.to_path_buf(), catalog)),
    }
}

/// The models of an `initialize` response.
fn parse_models(list: &Value) -> Vec<Model> {
    list.as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|m| {
                    let value = m["value"].as_str()?;
                    Some(Model {
                        value: value.to_string(),
                        display_name: m["displayName"]
                            .as_str()
                            .map(str::trim)
                            .filter(|n| !n.is_empty())
                            .unwrap_or(value)
                            .to_string(),
                        resolved: m["resolvedModel"].as_str().map(str::to_string),
                        description: m["description"].as_str().map(str::to_string),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Asks a throwaway `claude` process which models it offers: the `models`
/// of its `initialize` response, the same ones a session's engine answers
/// with. Remembers them for [`models`]; no prompt is sent, so nothing is
/// billed and no login token is read.
pub async fn list_models(base_url: &str) -> Result<Vec<Model>> {
    let program = program(base_url);
    let options = Options {
        model: String::new(),
        effort: None,
        append_prompt: None,
        mcp_servers: BTreeMap::new(),
        bridge: None,
    };
    // Started like a session's engine, in the working directory it would
    // run in.
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::env::temp_dir());
    let mut child = tokio::process::Command::new(program)
        .args(args(&options, Mode::Default, None))
        .env(NO_CONNECTORS.0, NO_CONNECTORS.1)
        .current_dir(&cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("could not start `{program}`. {INSTALL_HINT}"))?;
    let mut stdin = child.stdin.take().context("no stdin")?;
    let stdout = child.stdout.take().context("no stdout")?;
    let mut request = json!({
        "type": "control_request",
        "request_id": MODELS_REQUEST,
        "request": { "subtype": "initialize" },
    })
    .to_string();
    request.push('\n');
    stdin
        .write_all(request.as_bytes())
        .await
        .context("Claude Code stopped")?;
    stdin.flush().await.context("Claude Code stopped")?;
    let mut lines = BufReader::new(stdout).lines();
    let answer = tokio::time::timeout(Duration::from_secs(20), async {
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if msg["type"] == "control_response"
                && msg["response"]["request_id"].as_str() == Some(MODELS_REQUEST)
            {
                return Some(msg["response"]["response"].clone());
            }
        }
        None
    })
    .await
    .ok()
    .flatten();
    let _ = child.kill().await;
    let response = answer.with_context(|| format!("`{program}` did not answer. {SIGN_IN_HINT}"))?;
    let models = parse_models(&response["models"]);
    if models.is_empty() {
        return Err(anyhow!("`{program}` listed no models"));
    }
    remember_models(&models);
    Ok(models)
}

/// Asks the `claude` at `base_url` whether it is installed and signed in.
/// Only the CLI's own status report is read; no credentials.
pub async fn status(base_url: &str) -> Status {
    let program = program(base_url);
    let mut status = Status::default();
    match run_cli(program, &["--version"]).await {
        Ok(v) => {
            status.version = Some(v.split_whitespace().next().unwrap_or(&v).to_string());
        }
        Err(e) => {
            status.error = Some(format!("{e:#}"));
            return status;
        }
    }
    match run_cli(program, &["auth", "status", "--json"]).await {
        Ok(out) => match serde_json::from_str::<Value>(&out) {
            Ok(json) => status.parse_auth(&json),
            Err(_) => status.error = Some("unreadable `claude auth status`".into()),
        },
        Err(e) => status.error = Some(format!("{e:#}")),
    }
    status
}

/// A running `claude` process.
pub struct Engine {
    child: crate::acp::ProviderChild,
    stdin: ChildStdin,
    /// What the process writes to stdout, line by line, collected by a task
    /// so it is also read between turns: Claude Code starts turns on its
    /// own (see [`Agent::claude_idle`]). Closed when the process ends.
    lines: mpsc::UnboundedReceiver<String>,
    /// Lines read while waiting for something else, to be read first.
    held: VecDeque<String>,
    /// The user's own MCP servers it was told to run
    /// ([`crate::own_mcp::claude_set`]).
    own_set: Value,
    /// The request that told it, until it answers: it reads no prompt
    /// before.
    own_pending: Option<String>,
    /// The requests to try a server again, with its name, and since when the
    /// first of them runs.
    own_tries: Vec<(String, String)>,
    own_since: std::time::Instant,
    /// The servers that took long to fail, and when: they aren't tried again
    /// for a while, as each try holds a prompt.
    own_slow: HashMap<String, std::time::Instant>,
    /// The tail of what the process wrote to stderr, for error messages.
    stderr: std::sync::Arc<std::sync::Mutex<String>>,
    /// What it was started with; a change starts it again.
    options: Options,
    /// The permission mode it runs in now.
    mode: Mode,
    next_request: u64,
    /// The last rate-limit status reported, so each change is told once.
    rate_status: String,
    /// The `uuid` of the prompt written, until its turn's `result`.
    awaiting: Option<String>,
    /// Whether Claude Code took the prompt up (echoed it) yet. A `result`
    /// that names no prompts is, until then, of a turn that was running.
    echoed: bool,
    /// When a `result` that names no prompts was skipped as not the
    /// prompt's, until something else is read.
    skipped_at: Option<tokio::time::Instant>,
    /// Whether a turn's messages were read and its `result` not yet: a turn
    /// is running.
    open: bool,
    /// The turn was cancelled: the next `result` ends it, whose it is.
    interrupted: bool,
    /// The interrupt took the prompt back: it never runs.
    taken_back: bool,
    /// The id of the interrupt request, to read its response.
    interrupt_id: Option<String>,
    /// Whether it echoed any prompt yet: one that never does (an older
    /// CLI) has every `result` taken as the prompt's.
    echo_seen: bool,
    /// The guides written during a turn, oldest first, until Claude Code
    /// takes them up: recorded then, after the tool results they come with.
    guides: Vec<Guide>,
    /// The requests to give a guide back (its `uuid`), by request id.
    recalls: HashMap<String, String>,
    /// The turn's `result` came with guides still in Claude Code's queue,
    /// and how it went: they run next, so the turn goes on until they did.
    ended: Option<bool>,
}

/// A message written to Claude Code while a turn runs.
struct Guide {
    uuid: String,
    pending: crate::followup::Pending,
    /// It left Claude Code's queue, so it can't be given back.
    started: bool,
}

/// What a stop says when it ends background tasks too.
fn stop_notice(ending: &[TaskInfo]) -> String {
    let names = ending
        .iter()
        .map(|t| format!("\"{}\"", t.title))
        .collect::<Vec<_>>()
        .join(", ");
    let n = ending.len();
    let what = if n == 1 {
        "background task"
    } else {
        "background tasks"
    };
    format!("Stopping Claude Code also ends its {n} {what}: {names}.")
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

/// The mode of a `--permission-mode` value; `None` for Claude Code's own
/// modes agentex has no match for.
fn parse_mode(flag: &str) -> Option<Mode> {
    Some(match flag {
        "default" => Mode::Default,
        "acceptEdits" => Mode::AcceptEdits,
        "plan" => Mode::Plan,
        "bypassPermissions" => Mode::Bypass,
        _ => return None,
    })
}

/// What a `claude` process is started with, besides its mode and the
/// conversation it resumes. A change starts it again.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Options {
    /// `default` (or empty) leaves Claude Code's own choice.
    pub model: String,
    pub effort: Option<String>,
    /// Added to Claude Code's system prompt (`--append-system-prompt`).
    pub append_prompt: Option<String>,
    /// agentex's MCP servers (the config's and the plugins'). The user's own
    /// go over stdin instead ([`crate::own_mcp`]).
    pub mcp_servers: BTreeMap<String, ServerConfig>,
    /// The URL of agentex's own MCP server ([`crate::bridge`]), in the
    /// project's local chat.
    pub bridge: Option<String>,
}

/// The `--mcp-config` JSON of `servers`. Names keep letters, digits, `-` and
/// `_` (`plugin:kit:db` → `plugin_kit_db`), as Claude Code takes them.
pub fn mcp_config(servers: &BTreeMap<String, ServerConfig>, bridge: Option<&str>) -> Value {
    let mut out = serde_json::Map::new();
    for (name, s) in servers {
        let name: String = name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        out.insert(
            name,
            json!({ "type": "stdio", "command": s.command, "args": s.args, "env": s.env }),
        );
    }
    if let Some(url) = bridge {
        out.insert(
            crate::bridge::SERVER.into(),
            json!({ "type": "http", "url": url }),
        );
    }
    json!({ "mcpServers": out })
}

/// Claude Code's name for agentex tool `name`, for the ones both have.
pub fn claude_tool(name: &str) -> Option<&'static str> {
    Some(match name {
        "bash" => "Bash",
        "read" => "Read",
        "write" => "Write",
        "edit" => "Edit",
        "glob" => "Glob",
        "grep" => "Grep",
        "web_fetch" => "WebFetch",
        crate::search::TOOL => "WebSearch",
        "todo_write" => "TodoWrite",
        _ => return None,
    })
}

/// The command line `claude` is started with. Claude Code starts clean: no
/// settings files (so none of the user's plugins, hooks, permission rules
/// or MCP servers), only agentex's rules for artifacts, and only the MCP
/// servers agentex passes, here or later over stdin. Its login and
/// built-in tools stay, and so does the project's CLAUDE.md.
pub fn args(options: &Options, mode: Mode, resume: Option<&str>) -> Vec<String> {
    let mut args: Vec<String> = [
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--include-partial-messages",
        // Each user message comes back (with its `uuid`) when Claude Code
        // takes it up, which tells a turn's `result` from one of its own.
        "--replay-user-messages",
        "--permission-prompt-tool",
        "stdio",
        "--permission-mode",
        mode_flag(mode),
        // Without it Claude Code refuses to switch to bypassPermissions
        // mid-session (`bypass_not_launched`) and keeps asking, while the
        // app says Full access. It only makes bypass available: the mode
        // above still decides.
        "--allow-dangerously-skip-permissions",
        "--setting-sources",
        "",
        "--strict-mcp-config",
    ]
    .map(String::from)
    .into();
    args.extend([
        "--settings".into(),
        crate::artifacts::settings().to_string(),
        "--mcp-config".into(),
    ]);
    args.push(mcp_config(&options.mcp_servers, options.bridge.as_deref()).to_string());
    if options.bridge.is_some() {
        args.extend([
            "--allowedTools".into(),
            crate::bridge::START_WORKTREE.into(),
            crate::bridge::PROJECT_STATUS.into(),
        ]);
        // follow_up_worktree isn't there: Claude Code asks for each call,
        // and agentex answers by the user's rules, without a card.
    }
    let model = options.model.trim();
    if !model.is_empty() && model != "default" {
        args.extend(["--model".into(), model.into()]);
    }
    if let Some(e) = &options.effort {
        args.extend(["--effort".into(), e.clone()]);
    }
    if let Some(p) = options
        .append_prompt
        .as_deref()
        .filter(|p| !p.trim().is_empty())
    {
        args.extend(["--append-system-prompt".into(), p.into()]);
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
        options: Options,
        mode: Mode,
        resume: Option<&str>,
    ) -> Result<Self> {
        let program = self::program(program);
        let mut child = crate::acp::ProviderChild::spawn(
            tokio::process::Command::new(program)
                .args(args(&options, mode, resume))
                .env(crate::artifacts::ENV.0, crate::artifacts::ENV.1)
                .env(NO_CONNECTORS.0, NO_CONNECTORS.1)
                .current_dir(cwd)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        )
        .with_context(|| format!("could not start `{program}`. {INSTALL_HINT}"))?;
        let stdin = child.0.stdin.take().context("no stdin")?;
        let stdout = child.0.stdout.take().context("no stdout")?;
        let stderr = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        if let Some(mut err) = child.0.stderr.take() {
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
        let (line_tx, lines) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut out = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = out.next_line().await {
                if line_tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut engine = Self {
            child,
            stdin,
            lines,
            held: VecDeque::new(),
            own_set: json!({}),
            own_pending: None,
            own_since: std::time::Instant::now(),
            own_tries: Vec::new(),
            own_slow: HashMap::new(),
            stderr,
            options,
            mode,
            next_request: 0,
            rate_status: "allowed".into(),
            awaiting: None,
            echoed: false,
            skipped_at: None,
            open: false,
            interrupted: false,
            taken_back: false,
            interrupt_id: None,
            echo_seen: false,
            guides: Vec::new(),
            recalls: HashMap::new(),
            ended: None,
        };
        engine.request(json!({ "subtype": "initialize" })).await?;
        Ok(engine)
    }

    /// The next line it wrote; `None` when it ended. Cancel safe.
    async fn next_line(&mut self) -> Option<String> {
        match self.held.pop_front() {
            Some(line) => Some(line),
            None => self.lines.recv().await,
        }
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
    async fn request(&mut self, request: Value) -> Result<String> {
        self.next_request += 1;
        let id = format!("agentex-{}", self.next_request);
        self.write(&json!({ "type": "control_request", "request_id": id, "request": request }))
            .await?;
        Ok(id)
    }

    /// Asks for guides back; the answers are read with the other messages.
    /// The ones asked for already, or out of the queue, are left alone.
    async fn recall(&mut self, which: impl Fn(&Guide) -> bool) -> Result<()> {
        let uuids: Vec<String> = self
            .guides
            .iter()
            .filter(|g| which(g) && !g.started)
            .map(|g| g.uuid.clone())
            .filter(|uuid| !self.recalls.values().any(|u| u == uuid))
            .collect();
        for uuid in uuids {
            let id = self
                .request(json!({ "subtype": "cancel_async_message", "message_uuid": uuid }))
                .await?;
            self.recalls.insert(id, uuid);
        }
        Ok(())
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

    /// A `uuid` for a user message, in the shape Claude Code expects.
    fn new_uuid(&mut self) -> String {
        self.next_request += 1;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        format!(
            "{:08x}-{:04x}-4000-8000-{:012x}",
            std::process::id(),
            self.next_request & 0xffff,
            nanos & 0xffff_ffff_ffff
        )
    }

    /// What the process last wrote to stderr, trimmed.
    fn stderr_tail(&self) -> String {
        self.stderr.lock().unwrap().trim().to_string()
    }
}

/// A background task of Claude Code (its own `run_in_background` shells and
/// agents), as its `system` messages describe it.
#[derive(Default)]
struct BackgroundTask {
    info: TaskInfo,
    /// The Bash call that started it.
    call: Option<String>,
    /// The call of the subagent whose tool call started it.
    parent_call: Option<String>,
    /// Claude Code run. Its opaque id sorts lexicographically in start order.
    run_id: Option<String>,
    /// Where Claude Code writes its output: read for the Tasks list.
    output_file: Option<PathBuf>,
    /// A tool call of the running turn (`is_backgrounded: false`), not a
    /// background task: it ends with the turn anyway.
    foreground: bool,
}

/// The tasks Claude Code keeps, of the ones that ended.
const KEEP_ENDED: usize = 20;

/// How long after a task ended a turn about it is still waited for.
const NOTIFY_WAIT: Duration = Duration::from_secs(30);

#[derive(Default)]
struct BackgroundState {
    tasks: Vec<BackgroundTask>,
    /// When a task last ended with no turn started since: Claude Code tells
    /// the model in a turn of its own a moment later.
    ended_at: Option<std::time::Instant>,
    /// The `command` of each Bash call, by call id, for the shell a
    /// `task_started` names only by description.
    commands: HashMap<String, String>,
    /// The subagent call each nested tool call ran under.
    nested: HashMap<String, String>,
    /// Insertion order for evicting forgotten calls one at a time.
    call_order: VecDeque<String>,
}

/// Calls remembered in [`BackgroundState`]; entries past it are evicted oldest first.
const KEEP_CALLS: usize = 512;

/// Claude Code's background tasks, for [`crate::SessionHandle::tasks`]: the
/// engine updates them from the process's messages, and a UI reads them from
/// its own thread, so they are shared.
#[derive(Clone)]
pub(crate) struct Background {
    state: Arc<Mutex<BackgroundState>>,
    /// Ids to stop, taken by the session (the process is its own).
    stop: mpsc::UnboundedSender<String>,
    /// Counts the changes of what [`Self::busy`] depends on, for those who
    /// wait for it to turn false (`-p`).
    changes: tokio::sync::watch::Sender<u64>,
    /// The session's task-list signal, bumped with every change here too.
    signal: Arc<std::sync::OnceLock<crate::tasks::Signal>>,
}

/// The session's end of [`Background`]: the stop requests.
pub(crate) struct BackgroundStops(pub(crate) mpsc::UnboundedReceiver<String>);

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The end of the file at `path`, as text.
fn read_tail(path: &Path) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut file) = std::fs::File::open(path) else {
        return String::new();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut bytes = Vec::new();
    if file
        .seek(SeekFrom::Start(len.saturating_sub(MAX_TASK_OUTPUT as u64)))
        .and_then(|_| file.read_to_end(&mut bytes))
        .is_err()
    {
        return String::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    crate::tasks::tail(&text, MAX_TASK_OUTPUT).to_string()
}

/// Whether a task's status says it was stopped (no turn tells the model).
fn is_stop(status: &str) -> bool {
    matches!(status, "stopped" | "killed")
}

/// What a task's `task_type` is to the Tasks list: `local_bash` is a shell,
/// workflows are workflows, the rest (`local_agent`…) are agents.
fn task_kind(task_type: &str) -> TaskKind {
    match task_type {
        "local_bash" => TaskKind::Shell,
        t if t.contains("workflow") => TaskKind::Workflow,
        _ => TaskKind::Agent,
    }
}

impl Background {
    pub(crate) fn new() -> (Self, BackgroundStops) {
        let (stop, rx) = mpsc::unbounded_channel();
        (
            Self {
                state: Arc::default(),
                stop,
                changes: tokio::sync::watch::channel(0).0,
                signal: Arc::default(),
            },
            BackgroundStops(rx),
        )
    }

    /// The tasks, oldest first, without their output (see [`Self::output`]).
    pub(crate) fn list(&self) -> Vec<TaskInfo> {
        let state = self.state.lock().unwrap();
        let mut tasks: Vec<_> = state
            .tasks
            .iter()
            .map(|t| {
                let parent = t.parent_call.as_ref().and_then(|call| {
                    state
                        .tasks
                        .iter()
                        .find(|p| p.call.as_ref() == Some(call))
                        .map(|p| crate::tasks::TaskParent {
                            id: p.info.id.clone(),
                            title: p.info.title.clone(),
                        })
                });
                TaskInfo {
                    output: String::new(),
                    parent,
                    ..t.info.clone()
                }
            })
            .collect();
        tasks.sort_by_key(|t| t.started_ms);
        tasks
    }

    /// The output of task `id`: what its end left, else what its output
    /// file has now (also while it runs). `None` for a task not listed.
    pub(crate) fn output(&self, id: &str) -> Option<String> {
        let (kept, file, running) = {
            let state = self.state.lock().unwrap();
            let t = state.tasks.iter().find(|t| t.info.id == id)?;
            (t.info.output.clone(), t.output_file.clone(), t.info.running)
        };
        if !kept.is_empty() {
            return Some(kept);
        }
        let read = file.map(|f| read_tail(&f)).unwrap_or_default();
        if !read.is_empty() && !running {
            let mut state = self.state.lock().unwrap();
            if let Some(t) = state.tasks.iter_mut().find(|t| t.info.id == id) {
                t.info.output = read.clone();
            }
        }
        Some(read)
    }

    /// A Bash tool call of the model (`parent` is the subagent call it runs
    /// under, if it does): commands name the shells they start.
    pub(crate) fn note_call(&self, id: &str, raw_name: &str, input: &Value, parent: Option<&str>) {
        let mut state = self.state.lock().unwrap();
        if parent.is_none() && raw_name != "Bash" {
            return;
        }
        let command = (raw_name == "Bash")
            .then(|| input["command"].as_str())
            .flatten();
        if parent.is_none() && command.is_none() {
            return;
        }
        let needed = usize::from(command.is_some() && !state.commands.contains_key(id))
            + usize::from(parent.is_some() && !state.nested.contains_key(id));
        while state.commands.len() + state.nested.len() + needed > KEEP_CALLS {
            let Some(oldest) = state.call_order.pop_front() else {
                break;
            };
            state.commands.remove(&oldest);
            state.nested.remove(&oldest);
        }
        if !state.commands.contains_key(id) && !state.nested.contains_key(id) {
            state.call_order.push_back(id.to_string());
        }
        if let Some(parent) = parent {
            state.nested.insert(id.to_string(), parent.to_string());
        }
        if let Some(command) = command {
            state.commands.insert(id.to_string(), command.to_string());
        }
    }

    /// Has `signal` bumped with every change of the list (the first one set
    /// stays).
    pub(crate) fn set_signal(&self, signal: crate::tasks::Signal) {
        let _ = self.signal.set(signal);
    }

    /// Whether a task runs.
    pub(crate) fn running(&self) -> bool {
        self.state
            .lock()
            .unwrap()
            .tasks
            .iter()
            .any(|t| t.info.running)
    }

    /// The background tasks that run, the session's own (a subagent's end
    /// with it): an interrupt ends them all, Claude Code has no way to stop
    /// just the turn.
    pub(crate) fn running_background(&self) -> Vec<TaskInfo> {
        let state = self.state.lock().unwrap();
        state
            .tasks
            .iter()
            .filter(|t| t.info.running && !t.foreground && t.parent_call.is_none())
            .map(|t| TaskInfo {
                output: String::new(),
                ..t.info.clone()
            })
            .collect()
    }

    /// Whether a task runs, or ended a moment ago and the turn about it is
    /// still to come: the session must stay alive for it.
    pub(crate) fn busy(&self) -> bool {
        let state = self.state.lock().unwrap();
        state.tasks.iter().any(|t| t.info.running)
            || state.ended_at.is_some_and(|t| t.elapsed() < NOTIFY_WAIT)
    }

    /// Wakes the waiters: what [`Self::busy`] depends on changed.
    fn bump(&self) {
        self.changes.send_modify(|n| *n += 1);
        if let Some(s) = self.signal.get() {
            s.bump();
        }
    }

    /// A receiver that sees every change from now on: take it before
    /// reading [`Self::busy`], and none is missed. [`Self::busy`] can also
    /// turn false by time passing; that is a change too.
    pub(crate) fn watch(&self) -> tokio::sync::watch::Receiver<u64> {
        self.changes.subscribe()
    }

    /// The model was told what ended (Claude Code's turn about it ran, or a
    /// `result` came with nothing running): no turn is waited for.
    fn told(&self) {
        let was = self.state.lock().unwrap().ended_at.take();
        if was.is_some() {
            self.bump();
        }
    }

    /// Asks the session to stop running task `id`; false if there is none.
    pub(crate) fn stop(&self, id: &str) -> bool {
        let running = self
            .state
            .lock()
            .unwrap()
            .tasks
            .iter()
            .any(|t| t.info.id == id && t.info.running);
        running && self.stop.send(id.to_string()).is_ok()
    }

    /// A task ended by itself: Claude Code tells the model in a turn of its
    /// own a moment later, which is waited for.
    fn ended(&self) {
        self.state.lock().unwrap().ended_at = Some(std::time::Instant::now());
        self.bump();
        // The wait for its turn ends by itself: wake the waiters then.
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let this = self.clone();
            rt.spawn(async move {
                tokio::time::sleep(NOTIFY_WAIT + Duration::from_millis(100)).await;
                this.bump();
            });
        }
    }

    /// Forgets the tasks: the process they ran in is gone.
    pub(crate) fn clear(&self) {
        *self.state.lock().unwrap() = BackgroundState::default();
        self.bump();
    }

    /// Changes task `id`, added if new, and forgets the oldest ended ones
    /// beyond [`KEEP_ENDED`]. Frames from an older run are ignored. A newer
    /// run starts the task's time and output afresh; an absent id does not
    /// order the frame, preserving compatibility with older CLIs. Once a run
    /// has ended, only a frame that would revive it is rejected: its final
    /// notification and metadata patches still belong to that run.
    fn with(
        &self,
        id: &str,
        run_id: Option<&str>,
        revives: bool,
        f: impl FnOnce(&mut BackgroundTask, bool),
    ) -> bool {
        let mut state = self.state.lock().unwrap();
        let i = state
            .tasks
            .iter()
            .position(|t| t.info.id == id)
            .unwrap_or_else(|| {
                state.tasks.push(BackgroundTask {
                    info: TaskInfo {
                        id: id.to_string(),
                        running: true,
                        started_ms: now_ms(),
                        ..Default::default()
                    },
                    run_id: run_id.map(String::from),
                    ..Default::default()
                });
                state.tasks.len() - 1
            });
        let task = &mut state.tasks[i];
        if Self::rejects(task, run_id, revives) {
            return false;
        }
        let ended_same_run =
            run_id.is_some() && run_id == task.run_id.as_deref() && !task.info.running;
        if run_id > task.run_id.as_deref() {
            task.run_id = run_id.map(String::from);
            task.info.started_ms = now_ms();
            task.info.output.clear();
        }
        f(task, ended_same_run);
        let info = &mut state.tasks[i].info;
        info.ended_ms = if info.running {
            0
        } else if info.ended_ms == 0 {
            now_ms()
        } else {
            info.ended_ms
        };
        let ended = state.tasks.iter().filter(|t| !t.info.running).count();
        let mut excess = ended.saturating_sub(KEEP_ENDED);
        state.tasks.retain(|t| {
            let forget = excess > 0 && !t.info.running;
            excess -= forget as usize;
            !forget
        });
        drop(state);
        self.bump();
        true
    }

    /// Whether a known task rejects this frame as an older run, or as an
    /// attempt to revive its current run after that run already ended.
    fn rejects(task: &BackgroundTask, run_id: Option<&str>, revives: bool) -> bool {
        run_id.is_some()
            && task.run_id.is_some()
            && (run_id < task.run_id.as_deref()
                || (run_id == task.run_id.as_deref() && !task.info.running && revives))
    }

    /// Checks acceptance before a caller consumes metadata associated with a
    /// frame. [`Self::with`] checks again while applying it.
    fn applies(&self, id: &str, run_id: Option<&str>, revives: bool) -> bool {
        self.state
            .lock()
            .unwrap()
            .tasks
            .iter()
            .find(|t| t.info.id == id)
            .is_none_or(|t| !Self::rejects(t, run_id, revives))
    }

    /// Takes in a `system` message about tasks; false if it is another.
    fn message(&self, msg: &Value) -> bool {
        let id = msg["task_id"].as_str().unwrap_or("");
        let text = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(String::from);
        let subtype = msg["subtype"].as_str().unwrap_or("");
        if !matches!(
            subtype,
            "task_started" | "task_updated" | "task_notification" | "background_tasks_changed"
        ) {
            return false;
        }
        // About a task without an id: nothing to track.
        if subtype != "background_tasks_changed" && id.is_empty() {
            return true;
        }
        let revives = match subtype {
            "task_started" => true,
            "task_updated" => {
                matches!(msg["patch"]["status"].as_str(), Some("running" | "pending"))
            }
            _ => false,
        };
        if subtype != "background_tasks_changed"
            && !self.applies(id, msg["run_id"].as_str(), revives)
        {
            return true;
        }
        let file = |v: &Value| text(&v["output_file"]).map(PathBuf::from);
        match subtype {
            "task_started" => {
                let call = text(&msg["tool_use_id"]);
                let (command, parent_call) = {
                    let mut state = self.state.lock().unwrap();
                    if let Some(call) = &call {
                        state.call_order.retain(|queued| queued != call);
                    }
                    let by_call = |map: &mut HashMap<String, String>| {
                        call.as_ref().and_then(|c| map.remove(c))
                    };
                    (by_call(&mut state.commands), by_call(&mut state.nested))
                };
                self.with(id, msg["run_id"].as_str(), true, |t, _| {
                    t.info.kind = task_kind(msg["task_type"].as_str().unwrap_or(""));
                    if let Some(d) = text(&msg["description"]) {
                        t.info.title = d;
                    }
                    // Started again (an agent that was sent a message): it
                    // runs anew.
                    if !t.info.running {
                        t.info.running = true;
                        t.info.status.clear();
                        t.info.output.clear();
                        t.info.started_ms = now_ms();
                    }
                    if let Some(c) = command.filter(|c| *c != t.info.title) {
                        t.info.command = c;
                    }
                    if t.call.is_none() {
                        t.call = call;
                    }
                    if t.parent_call.is_none() {
                        t.parent_call = parent_call;
                    }
                    if let Some(f) = file(msg) {
                        t.output_file = Some(f);
                    }
                    if let Some(a) = text(&msg["subagent_type"]) {
                        t.info.agent_type = a;
                    }
                    if let Some(m) = text(&msg["model"]) {
                        t.info.model = m;
                    }
                    t.foreground = msg["is_backgrounded"].as_bool() == Some(false);
                });
            }
            // The patch has what changed: how it ended, when. It comes
            // before the task's `task_notification`, so an end already
            // waits for the turn about it.
            "task_updated" => {
                let mut ended = false;
                let changed =
                    self.with(id, msg["run_id"].as_str(), revives, |t, ended_same_run| {
                        let patch = &msg["patch"];
                        if let Some(description) = text(&patch["description"]) {
                            t.info.title = description;
                        }
                        if let Some(f) = file(patch).or_else(|| file(msg)) {
                            t.output_file = Some(f);
                        }
                        if let Some(status) = text(&patch["status"]) {
                            // A notification is the final word on an ended run's
                            // status. Other patches may still merge its metadata.
                            if !ended_same_run {
                                let was = t.info.running;
                                t.info.running = matches!(status.as_str(), "running" | "pending");
                                ended = was && !t.info.running && !is_stop(&status);
                                if t.info.running && !was {
                                    // Resumed.
                                    t.info.started_ms = now_ms();
                                    t.info.output.clear();
                                }
                                t.info.status = if t.info.running {
                                    String::new()
                                } else {
                                    status
                                };
                            }
                        }
                    });
                if ended && changed {
                    self.ended();
                }
            }
            // It ended: its output is read once, here (and again from its
            // file if that was not complete yet). The model is told in a
            // turn Claude Code starts, unless the user stopped the task.
            "task_notification" => {
                let status = text(&msg["status"]);
                let path = file(msg);
                let output = path.as_deref().map(read_tail);
                let changed = self.with(id, msg["run_id"].as_str(), false, |t, _| {
                    if t.info.title.is_empty() {
                        t.info.title = text(&msg["summary"]).unwrap_or_default();
                    }
                    if let Some(status) = &status {
                        t.info.running = false;
                        t.info.status = status.clone();
                    }
                    if path.is_some() {
                        t.output_file = path;
                    }
                    if let Some(output) = output {
                        t.info.output = output;
                    }
                });
                if changed && !status.as_deref().is_some_and(is_stop) {
                    self.ended();
                }
            }
            // The running ones: what is missing from it ended.
            _ => {
                let listed = msg["tasks"].as_array().cloned().unwrap_or_default();
                for l in &listed {
                    let id = l["task_id"].as_str().unwrap_or("");
                    if id.is_empty() {
                        continue;
                    }
                    self.with(id, l["run_id"].as_str(), true, |t, _| {
                        // The kind and title a `task_started` gave win.
                        if t.info.title.is_empty() {
                            t.info.kind = task_kind(l["task_type"].as_str().unwrap_or(""));
                            t.info.title = text(&l["description"]).unwrap_or_default();
                        }
                        if let Some(start) = l["start_time"].as_u64() {
                            t.info.started_ms = start;
                        }
                        if let Some(f) = file(l) {
                            t.output_file = Some(f);
                        }
                        // Listed, so it runs: an agent that was sent a
                        // message after it ended is working again.
                        if !t.info.running {
                            t.info.running = true;
                            t.info.status.clear();
                            t.info.output.clear();
                        }
                    });
                }
                for t in self.state.lock().unwrap().tasks.iter_mut() {
                    let listed = listed.iter().any(|l| l["task_id"] == t.info.id.as_str());
                    if t.info.running && !listed {
                        t.info.running = false;
                        t.info.ended_ms = now_ms();
                        t.info.status = "ended".into();
                    }
                }
                self.bump();
            }
        }
        true
    }
}

/// Claude Code plans with TaskCreate / TaskUpdate / TaskList. The todo card
/// shows them as agentex's todos: the calls are remembered until their
/// results, which carry the ids and say whether they worked.
#[derive(Default)]
pub(crate) struct TaskTodos {
    /// Claude Code's id of each todo, in order; `None` for a todo from a
    /// session that was reopened (its ids are not saved), until a
    /// `TaskList` says them.
    ids: Vec<Option<String>>,
    /// The calls not answered yet: tool use id → (tool, input).
    calls: HashMap<String, (String, Value)>,
}

impl TaskTodos {
    /// A tool call of the model.
    fn call(&mut self, id: &str, name: &str, input: &Value) {
        if matches!(name, "TaskCreate" | "TaskUpdate" | "TaskList") {
            self.calls
                .insert(id.to_string(), (name.to_string(), input.clone()));
        }
    }

    /// The result of call `id`, with the `tool_use_result` Claude Code adds
    /// to it. True if `todos` changed.
    fn result(
        &mut self,
        todos: &mut Vec<Todo>,
        id: &str,
        content: &str,
        is_error: bool,
        structured: &Value,
    ) -> bool {
        let Some((name, input)) = self.calls.remove(id) else {
            return false;
        };
        if is_error {
            return false;
        }
        // Todos the ids don't cover (a reopened session, a clear).
        self.ids.resize(todos.len(), None);
        let status = |v: &Value| {
            v.as_str()
                .filter(|s| matches!(*s, "pending" | "in_progress" | "completed"))
                .map(String::from)
        };
        match name.as_str() {
            "TaskCreate" => {
                // `Task #3 created successfully: …` if the structured result
                // is missing.
                let new = structured["task"]["id"]
                    .as_str()
                    .map(String::from)
                    .or_else(|| {
                        let digits = content.split_once('#')?.1;
                        let n: String = digits.chars().take_while(char::is_ascii_digit).collect();
                        (!n.is_empty()).then_some(n)
                    });
                let (Some(new), Some(subject)) = (new, input["subject"].as_str()) else {
                    return false;
                };
                todos.push(Todo {
                    content: subject.to_string(),
                    status: "pending".into(),
                });
                self.ids.push(Some(new));
                true
            }
            "TaskUpdate" => {
                let Some(i) = input["taskId"]
                    .as_str()
                    .and_then(|t| self.ids.iter().position(|id| id.as_deref() == Some(t)))
                else {
                    return false;
                };
                if input["status"] == "deleted" {
                    todos.remove(i);
                    self.ids.remove(i);
                    return true;
                }
                if let Some(s) = status(&input["status"]) {
                    todos[i].status = s;
                }
                if let Some(subject) = input["subject"].as_str() {
                    todos[i].content = subject.to_string();
                }
                true
            }
            // The whole list: what it says is what is.
            _ => {
                let Some(tasks) = structured["tasks"].as_array() else {
                    return false;
                };
                self.ids.clear();
                todos.clear();
                for t in tasks {
                    let Some(id) = t["id"].as_str() else { continue };
                    self.ids.push(Some(id.to_string()));
                    todos.push(Todo {
                        content: t["subject"].as_str().unwrap_or("").to_string(),
                        status: status(&t["status"]).unwrap_or_else(|| "pending".into()),
                    });
                }
                true
            }
        }
    }
}

/// A model id without its variant: `claude-x[1m]` → `claude-x`.
fn base_model(model: &str) -> &str {
    model.split('[').next().unwrap_or(model)
}

/// The context window of `model` in a result's `modelUsage`, which also
/// counts the models of subagents and side requests. An answer names its
/// model without the variant (`[1m]`) the key may carry.
fn reported_window(usage: &Value, model: &str) -> Option<u64> {
    let usage = usage.as_object()?;
    usage.get(model).or_else(|| {
        usage
            .iter()
            .find(|(k, _)| base_model(k) == base_model(model))
            .map(|(_, v)| v)
    })?["contextWindow"]
        .as_u64()
}

/// What a session keeps of Claude Code besides its process.
pub(crate) struct ClaudeState {
    pub(crate) background: Background,
    stops: BackgroundStops,
    todos: TaskTodos,
    /// Counts the processes started: a request of one that ended has no
    /// process to be answered on.
    generation: u64,
    /// The model the conversation runs on, as Claude Code names it.
    model: String,
    /// Whether a model or effort change waits for the tasks to end, and the
    /// user was told.
    restart_told: bool,
    /// Whether the last prompt found a model or effort change waiting.
    deferred: bool,
}

impl Default for ClaudeState {
    fn default() -> Self {
        let (background, stops) = Background::new();
        Self {
            background,
            stops,
            todos: TaskTodos::default(),
            generation: 0,
            model: String::new(),
            restart_told: false,
            deferred: false,
        }
    }
}

/// Opens the conversation a chat had before it switched to Claude Code.
const CARRIED: &str =
    "This chat ran on another model until now. Its conversation before the message above:";

/// At most this much of that conversation goes, its end.
const CARRIED_CHARS: usize = 120_000;

/// The JSON of a user message with `text` and `images`, and its `uuid`.
fn user_message(text: &str, images: &[ImageSource], uuid: &str) -> Value {
    let mut content: Vec<Value> = images
        .iter()
        .map(|i| json!({ "type": "image", "source": i }))
        .collect();
    if !text.is_empty() || content.is_empty() {
        content.push(json!({ "type": "text", "text": text }));
    }
    json!({
        "type": "user",
        "uuid": uuid,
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
        "AskUserQuestion" => crate::ask::TOOL,
        "EnterPlanMode" => crate::plan::ENTER_TOOL,
        "ExitPlanMode" => crate::plan::EXIT_TOOL,
        "Task" | "Agent" => {
            // Its `prompt` would show as the row's summary otherwise.
            crate::tools::AGENT_TOOL
        }
        "BashOutput" => "bash_output",
        "KillShell" | "KillBash" => "kill_shell",
        other => match crate::bridge::local_name(other) {
            Some(local) => local,
            None => return (other.to_string(), input),
        },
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

/// The `updatedInput` of an answered AskUserQuestion: its input with
/// `answers`, keyed by question text. `None` when nothing was answered.
fn answered_input(input: &Value, answers: &Answers) -> Option<Value> {
    let mut given = serde_json::Map::new();
    for (q, a) in input["questions"]
        .as_array()
        .into_iter()
        .flatten()
        .zip(answers)
    {
        if let (Some(q), Some(a)) = (q["question"].as_str(), a.as_deref().map(str::trim))
            && !a.is_empty()
        {
            given.insert(q.into(), json!(a));
        }
    }
    if given.is_empty() {
        return None;
    }
    let mut input = input.clone();
    input["answers"] = Value::Object(given);
    Some(input)
}

/// What Claude Code is told when a plan is not approved.
fn keep_planning(feedback: &str) -> String {
    let feedback = feedback.trim();
    let mut s = String::from(
        "The user did not approve the plan, so you are still in plan mode. Do not write or edit any files.",
    );
    if feedback.is_empty() {
        s.push_str(" Ask the user what they want changed, or revise the plan, then call ExitPlanMode again.");
    } else {
        s.push_str(&format!(
            " Revise the plan with the user's feedback, then call ExitPlanMode again.\n\nUser feedback:\n{feedback}"
        ));
    }
    s
}

/// A notice for a `rate_limit_event` whose status is not `allowed`.
fn rate_limit_notice(info: &Value, now: u64) -> Option<String> {
    let status = info["status"].as_str().unwrap_or("allowed");
    if status == "allowed" {
        return None;
    }
    let window = match info["rateLimitType"].as_str() {
        Some("five_hour") => "5-hour",
        Some("seven_day") => "weekly",
        Some("seven_day_opus") => "weekly Opus",
        Some("seven_day_sonnet") => "weekly Sonnet",
        Some(other) => other,
        None => "usage",
    };
    let what = if status == "rejected" {
        format!("Claude {window} limit reached")
    } else {
        let used = info["utilization"]
            .as_f64()
            .or_else(|| {
                info["unifiedWindows"][info["rateLimitType"].as_str().unwrap_or("")]["utilization"]
                    .as_f64()
            })
            .map(|u| format!(" ({:.0}% used)", u * 100.0))
            .unwrap_or_default();
        format!("Close to the Claude {window} limit{used}")
    };
    let resets = info["resetsAt"]
        .as_u64()
        .filter(|&t| t > now)
        .map(|t| {
            let mins = (t - now).div_ceil(60);
            if mins >= 60 {
                format!("; resets in {}h {}m", mins / 60, mins % 60)
            } else {
                format!("; resets in {mins}m")
            }
        })
        .unwrap_or_default();
    Some(format!("{what}{resets}."))
}

/// Appends `block` to the conversation's last message if it has `role`,
/// else starts a new message.
pub(crate) fn append(history: &mut Vec<Message>, role: Role, block: Block) {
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
        self.claude_code(&text, &images, true, tx, cancel).await
    }

    /// Runs Claude Code's `/compact [instructions]`.
    pub async fn compact_claude_code(
        &mut self,
        instructions: Option<&str>,
        tx: &mpsc::UnboundedSender<AgentEvent>,
        cancel: &CancellationToken,
    ) -> bool {
        let text = match instructions.map(str::trim) {
            Some(i) if !i.is_empty() => format!("/compact {i}"),
            _ => "/compact".to_string(),
        };
        self.claude_code(&text, &[], false, tx, cancel).await
    }

    /// Sends `text` as a turn; `record` puts it in the history (not for
    /// slash commands).
    async fn claude_code(
        &mut self,
        text: &str,
        images: &[ImageSource],
        record: bool,
        tx: &mpsc::UnboundedSender<AgentEvent>,
        cancel: &CancellationToken,
    ) -> bool {
        let _ = tx.send(AgentEvent::TurnStarted);
        self.begin_turn();
        // Claude Code runs without agentex's hooks, but agentex runs the
        // project's checks itself when a turn changed files (only in a git
        // repository: Claude Code's own edits aren't seen one by one).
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
            let mut result = self
                .claude_code_turn(text, images, record, tx, cancel)
                .await;
            while let (Ok(true), Some(c)) = (&result, &mut checks) {
                let Some(feedback) = self.run_checks(c, tx, cancel).await else {
                    break;
                };
                result = self
                    .claude_code_turn(&feedback, &[], true, tx, cancel)
                    .await;
            }
            result
        })
        .await
        {
            Some(result) => result,
            None => self.force_stop_claude().await,
        };
        self.claude_turn_end(result, tx, cancel)
    }

    async fn force_stop_claude(&mut self) -> Result<bool> {
        self.claude_state.background.clear();
        if let Some(mut engine) = self.claude.take() {
            engine.child.terminate().await?;
        }
        Ok(false)
    }

    /// Ends a turn: reports its error, saves the session, tells the UIs.
    fn claude_turn_end(
        &mut self,
        result: Result<bool>,
        tx: &mpsc::UnboundedSender<AgentEvent>,
        cancel: &CancellationToken,
    ) -> bool {
        let ok = match result {
            Ok(ok) => ok,
            Err(e) => {
                let _ = tx.send(AgentEvent::Error(format!("{e:#}")));
                // A process that failed is started again next turn.
                self.claude = None;
                self.claude_state.background.clear();
                false
            }
        };
        // A turn waits for the guides Claude Code has: any left were in a
        // process that is gone, and never ran.
        if let Some(e) = self.claude.as_mut() {
            if e.guides.iter().any(|g| g.pending.is_reminder()) {
                self.retell_full_access = true;
            }
            e.guides.clear();
            e.recalls.clear();
            e.ended = None;
        }
        self.reclaim_guides(tx);
        if let Err(e) = self.save() {
            let _ = tx.send(AgentEvent::Error(format!("could not save session: {e:#}")));
        }
        let _ = tx.send(AgentEvent::TurnEnded);
        ok && !cancel.is_cancelled()
    }

    /// What its `claude` process is started with now.
    fn claude_options(&self) -> Options {
        Options {
            model: self.provider.model.clone(),
            effort: self.provider.effort.clone(),
            append_prompt: Some(crate::prompt::claude_code_prompt()),
            mcp_servers: self
                .mcp
                .as_ref()
                .map(|m| m.configs().clone())
                .unwrap_or_default(),
            bridge: self.bridge_url(),
        }
    }

    /// Whether the running process differs from what one started now would
    /// have only in the server that gives it start_worktree.
    fn claude_only_lacks_bridge(&self) -> bool {
        self.claude.as_ref().is_some_and(|e| {
            let mut now = self.claude_options();
            now.bridge.clone_from(&e.options.bridge);
            e.options == now
        })
    }

    /// Starts the process if needed, or again if the model or effort changed.
    async fn claude_engine(&mut self) -> Result<&mut Engine> {
        self.sync_mode();
        let options = self.claude_options();
        // A restart ends its background tasks: it waits until they are done
        // (and the turn about them is over).
        let changed = self.claude.as_ref().is_some_and(|e| e.options != options);
        let stale = changed && !self.claude_state.background.busy();
        if stale {
            self.claude = None;
        }
        self.claude_state.deferred = changed && !stale;
        if self.claude.is_none() {
            let engine = Engine::start(
                &self.provider.base_url,
                &self.cwd,
                options,
                self.claude_mode(),
                self.engine_session.as_deref(),
            )
            .await?;
            // The tasks of the process before ran in it.
            self.claude_state.background.clear();
            self.claude_state.generation += 1;
            self.claude = Some(engine);
        }
        self.claude_push_mode().await?;
        Ok(self.claude.as_mut().expect("started above"))
    }

    /// Has the process run the user's own MCP servers it may
    /// ([`crate::own_mcp::claude_code`]), when they are not the ones it has,
    /// and waits until it tried to connect them. Over stdin: their
    /// definitions can hold secrets, which arguments would show to every
    /// process.
    async fn claude_own_servers(
        &mut self,
        tx: &mpsc::UnboundedSender<AgentEvent>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let setup = self.own_mcp_setup();
        let servers = match setup.inherit.claude_code {
            true => crate::own_mcp::claude_code(&setup, &self.cwd, &self.managed_mcp()),
            false => Vec::new(),
        };
        self.tell_own_mcp(crate::own_mcp::waiting(&servers), tx);
        let set = crate::own_mcp::claude_set(&servers);
        self.own_mcp_servers = servers;
        let engine = self.claude.as_mut().expect("started");
        if engine.own_set != set {
            let request = json!({ "subtype": "mcp_set_servers", "servers": set });
            engine.own_pending = Some(engine.request(request).await?);
            engine.own_set = set;
            engine.own_slow.clear();
        } else if engine.own_pending.is_none() && set != json!({}) {
            // The user may have signed in, or started it, meanwhile. One
            // that doesn't answer would hold every prompt: seldom.
            engine
                .own_slow
                .retain(|_, at| at.elapsed() < SLOW_OWN_MCP_REST);
            let slow = &engine.own_slow;
            let down = self.own_mcp_servers.iter().filter(|s| {
                use crate::own_mcp::Status::{Failed, NeedsSignIn};
                !slow.contains_key(&s.name)
                    && s.ready()
                    && matches!(
                        crate::own_mcp::status(s, &self.cwd),
                        Some(Failed(_) | NeedsSignIn)
                    )
            });
            let down: Vec<String> = down.map(|s| s.name.clone()).collect();
            for name in down {
                let request = json!({ "subtype": "mcp_reconnect", "serverName": name });
                let id = engine.request(request).await?;
                engine.own_tries.push((id, name));
            }
            engine.own_since = std::time::Instant::now();
            // How they are doing now, for Settings and the notices.
            engine.request(json!({ "subtype": "mcp_status" })).await?;
        }
        let deadline = tokio::time::Instant::now() + OWN_MCP_WAIT;
        let mut other = VecDeque::new();
        while let Some(engine) = self.claude.as_mut()
            && let Some(id) = engine.own_pending.clone()
        {
            let line = tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep_until(deadline) => break,
                line = engine.next_line() => line,
            };
            // It ended: the prompt says why.
            let Some(line) = line else { break };
            match serde_json::from_str::<Value>(&line) {
                Ok(msg) if msg["response"]["request_id"] == id.as_str() => {
                    self.claude_own_answer(&msg["response"], tx).await?;
                }
                _ => other.push_back(line),
            }
        }
        if let Some(engine) = self.claude.as_mut() {
            // Before what it didn't get to read again.
            other.append(&mut engine.held);
            engine.held = other;
        }
        Ok(())
    }

    /// Takes in an answer about the user's own MCP servers: that they were
    /// set, after which it asks how each is doing, or how they are.
    async fn claude_own_answer(
        &mut self,
        r: &Value,
        tx: &mpsc::UnboundedSender<AgentEvent>,
    ) -> Result<()> {
        use crate::own_mcp::Status;
        let Some(engine) = self.claude.as_mut() else {
            return Ok(());
        };
        if engine.own_pending.is_some() && r["request_id"].as_str() == engine.own_pending.as_deref()
        {
            engine.own_pending = None;
            if r["subtype"] == "error" {
                self.tell_own_mcp(
                    Some(
                        "This version of Claude Code can't be given your own MCP servers: update it to use them."
                            .into(),
                    ),
                    tx,
                );
            } else {
                engine.request(json!({ "subtype": "mcp_status" })).await?;
            }
            return Ok(());
        }
        // They are tried one after the other.
        let tried = engine
            .own_tries
            .iter()
            .position(|(id, _)| r["request_id"] == id.as_str());
        if let Some(at) = tried {
            let (_, name) = engine.own_tries.remove(at);
            let now = std::time::Instant::now();
            if now - engine.own_since > SLOW_OWN_MCP {
                engine.own_slow.insert(name, now);
            }
            engine.own_since = now;
            return Ok(());
        }
        let Some(list) = r["response"]["mcpServers"].as_array() else {
            return Ok(());
        };
        self.own_mcp_writes.clear();
        self.own_mcp_marked.clear();
        for said in list {
            let Some(s) = self
                .own_mcp_servers
                .iter()
                .find(|s| s.ready() && Some(s.name.as_str()) == said["name"].as_str())
                .cloned()
            else {
                continue;
            };
            let status = match said["status"].as_str().unwrap_or("") {
                "connected" => Status::Connected,
                "needs-auth" => Status::NeedsSignIn,
                "pending" => Status::Connecting,
                _ => Status::Failed(s.redact(said["error"].as_str().unwrap_or(""))),
            };
            if let (Status::Failed(e), Some(engine)) = (&status, self.claude.as_mut())
                && e.contains("timed out")
            {
                let now = std::time::Instant::now();
                engine.own_slow.entry(s.name.clone()).or_insert(now);
            }
            if status == Status::Connected {
                if let Some(engine) = self.claude.as_mut() {
                    engine.own_slow.remove(&s.name);
                }
                self.own_mcp_marked.insert(s.name.clone());
            }
            // It leaves out the hints that are false.
            for tool in said["tools"].as_array().into_iter().flatten() {
                let hint = &tool["annotations"];
                if hint["destructive"] == true && hint["readOnly"] != true {
                    self.own_mcp_writes.insert(crate::mcp::tool_name(
                        &s.name,
                        tool["name"].as_str().unwrap_or(""),
                    ));
                }
            }
            self.tell_own_mcp(crate::own_mcp::trouble(&s, &status), tx);
            crate::own_mcp::note_status(&s, &self.cwd, status);
        }
        Ok(())
    }

    /// The mode Claude Code runs in for the session's: the same, except
    /// that Full access runs as `default`, and so does Accept edits in the
    /// project's local chat ([`Agent::local_read_only`]). In
    /// bypassPermissions Claude Code would run everything, and in
    /// acceptEdits every edit, without a `can_use_tool` request, so agentex
    /// could not refuse the local chat's edits, nor ask again as soon as
    /// the user leaves Full access; in `default` every edit
    /// and every command it doesn't know to be read-only comes to
    /// [`Agent::claude_permission`], which answers as the session's own
    /// mode would: in Full access, it allows them all.
    pub(crate) fn claude_mode(&self) -> Mode {
        match self.mode {
            Mode::Bypass => Mode::Default,
            Mode::AcceptEdits if self.local_read_only() => Mode::Default,
            mode => mode,
        }
    }

    /// Tells the process the session's mode if it runs in another one. Its
    /// response is read with the other messages and ignored, so this is
    /// safe in the middle of a turn.
    async fn claude_push_mode(&mut self) -> Result<()> {
        let mode = self.claude_mode();
        if let Some(engine) = self.claude.as_mut()
            && engine.mode != mode
        {
            engine
                .request(json!({ "subtype": "set_permission_mode", "mode": mode_flag(mode) }))
                .await?;
            engine.mode = mode;
        }
        Ok(())
    }

    /// Tells the engine (Claude Code, Antigravity) about the background
    /// shells that ended, in a turn of their own; see
    /// [`Agent::run_notifications`].
    pub(crate) async fn engine_notifications(
        &mut self,
        tx: &mpsc::UnboundedSender<AgentEvent>,
        cancel: &CancellationToken,
    ) -> bool {
        let text: Vec<String> = self
            .take_notifications()
            .into_iter()
            .filter_map(|b| match b {
                Block::Text { text } => Some(text),
                _ => None,
            })
            .collect();
        if text.is_empty() {
            return true;
        }
        if self.provider.api == crate::config::ApiKind::Antigravity {
            return self
                .run_antigravity(text.join("\n\n"), Vec::new(), tx, cancel)
                .await;
        }
        if self.provider.api == crate::config::ApiKind::Codex {
            return self
                .run_codex(text.join("\n\n"), Vec::new(), tx, cancel)
                .await;
        }
        self.claude_code(&text.join("\n\n"), &[], true, tx, cancel)
            .await
    }

    /// Puts the user's prompt in the history.
    pub(crate) fn record_prompt(&mut self, text: &str, images: &[ImageSource]) {
        let mut content: Vec<Block> = images
            .iter()
            .map(|i| Block::Image { source: i.clone() })
            .collect();
        content.push(Block::Text { text: text.into() });
        self.history.push(Message {
            role: Role::User,
            content,
        });
    }

    async fn claude_code_turn(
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
        self.claude_engine().await?;
        // A process that can't open the conversation ends before the prompt.
        if self.claude_own_servers(tx, cancel).await.is_err() {
            return Err(self.claude_stopped().await);
        }
        if cancel.is_cancelled() {
            return Ok(false);
        }
        if !self.claude_state.deferred {
            self.claude_state.restart_told = false;
        } else if self.claude_only_lacks_bridge() {
            // Said with the local chat's rules ([`Agent::take_local_news`]).
        } else if !self.claude_state.restart_told {
            self.claude_state.restart_told = true;
            let _ = tx.send(AgentEvent::Notice(
                "The model or effort change applies when Claude Code's background tasks end; stop them in Tasks to switch now."
                    .into(),
            ));
        }
        // The checks that still failed last turn go with the next message,
        // for Claude only; a task's definition of done with its first.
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
        let has_tool = self
            .claude
            .as_ref()
            .is_some_and(|e| e.options.bridge.is_some());
        let (local, news) = match record {
            true => (
                self.take_local_news(has_tool, tx),
                self.take_full_access_news(),
            ),
            false => (None, None),
        };
        let browser = record.then(|| self.take_browser_news()).flatten();
        let engine = self.claude.as_mut().expect("started above");
        // What Claude Code wrote since the last turn was read (a turn of its
        // own that is running, say) is read as part of this one: its
        // `result` is not this turn's, the one after the prompt's echo is.
        let uuid = engine.new_uuid();
        engine.awaiting = Some(uuid.clone());
        engine.echoed = false;
        engine.interrupted = false;
        engine.taken_back = false;
        engine.interrupt_id = None;
        engine.ended = None;
        let sent = std::iter::once(text.to_string())
            .chain(reminders)
            .chain(local.clone())
            .chain(news.clone())
            .chain(browser.clone())
            .collect::<Vec<_>>()
            .join("\n\n");
        let message = user_message(&sent, images, &uuid);
        if engine.write(&message).await.is_err() {
            return Err(self.claude_stopped().await);
        }
        if record {
            self.record_prompt(text, images);
            self.record_reminder(local);
            self.record_reminder(news);
            self.record_reminder(browser);
        }
        let turn = Turn { tx };
        self.claude_read_turn(None, record, &turn, cancel).await
    }

    /// A task's definition of done, as a reminder for the first prompt of
    /// the conversation: Claude Code's system prompt gets only what is the
    /// same for every session, so its cache is shared. Later prompts don't
    /// repeat it; Claude Code keeps it in its conversation (a resumed one
    /// already has it). The local chat's rules, which may start to apply
    /// later, are [`Agent::local_news`].
    pub(crate) fn claude_task_reminder(&self) -> Option<String> {
        if self.history.iter().any(|m| m.role == Role::User) && !self.claude_lacks_history() {
            return None;
        }
        let (branch, _) = self.task()?;
        Some(format!(
            "{}{}\n</system-reminder>",
            crate::prompt::REMINDER_TAG,
            crate::prompt::task_section(branch).replacen("\n\n", "\n", 1)
        ))
    }

    /// Whether the chat has a conversation Claude Code's own does not: it
    /// was switched to Claude Code from another provider (see
    /// [`Agent::set_provider`]).
    pub(crate) fn claude_lacks_history(&self) -> bool {
        self.engine_session.is_none() && self.history.iter().any(|m| m.role == Role::User)
    }

    /// The conversation so far, for a Claude Code conversation that starts
    /// in the middle of the chat, after a switch from another provider.
    pub(crate) fn claude_carried_conversation(&self) -> Option<String> {
        if !self.claude_lacks_history() {
            return None;
        }
        Some(format!(
            "{}\n{CARRIED}\n{}\n</system-reminder>",
            crate::prompt::REMINDER_TAG,
            crate::compact::transcript(&self.history, CARRIED_CHARS).trim()
        ))
    }

    /// Whether `msg` starts a turn Claude Code runs by itself: the first
    /// messages of a turn, not a subagent's, a tool result or a request.
    fn opens_turn(msg: &Value) -> bool {
        msg["parent_tool_use_id"].is_null()
            && match msg["type"].as_str().unwrap_or("") {
                "assistant" | "stream_event" => true,
                "system" => msg["subtype"] == "init",
                _ => false,
            }
    }

    /// Waits for what happens while no turn runs: a line Claude Code writes,
    /// and carries out the requests to stop its tasks meanwhile. `None` when the process ended (or there is
    /// none): it is dropped, and started again by the next prompt. Cancel
    /// safe: the session loop races it with its commands.
    pub(crate) async fn claude_idle(&mut self) -> Option<String> {
        loop {
            let Some(engine) = self.claude.as_mut() else {
                return std::future::pending().await;
            };
            tokio::select! {
                Some(id) = self.claude_state.stops.0.recv() => {
                    let _ = engine
                        .request(json!({ "subtype": "stop_task", "task_id": id }))
                        .await;
                }
                line = engine.next_line() => {
                    if line.is_none() {
                        self.claude = None;
                        self.claude_state.background.clear();
                    }
                    return line;
                }
            }
        }
    }

    /// Handles what [`Self::claude_idle`] returned. Claude Code starts a
    /// turn of its own when a background task ends: it runs live like the
    /// user's own, as far as its `result`. Other lines (a task started or
    /// ended, a request) are answered in place without a turn. False if a
    /// turn failed or was cancelled.
    pub(crate) async fn claude_unprompted(
        &mut self,
        line: String,
        tx: &mpsc::UnboundedSender<AgentEvent>,
        cancel: &CancellationToken,
    ) -> bool {
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            return true;
        };
        let turn = Turn { tx };
        if !Self::opens_turn(&msg) {
            return match self.claude_message(&msg, &turn, cancel).await {
                Ok(_) => true,
                Err(e) => {
                    let _ = tx.send(AgentEvent::Error(format!("{e:#}")));
                    false
                }
            };
        }
        // The turn tells the model what ended.
        self.claude_state.background.told();
        if let Some(e) = self.claude.as_mut() {
            e.interrupted = false;
            e.taken_back = false;
            e.interrupt_id = None;
        }
        let _ = tx.send(AgentEvent::TurnStarted);
        let result = match crate::acp::interruptible(
            cancel,
            self.claude_read_turn(Some(msg), true, &turn, cancel),
        )
        .await
        {
            Some(result) => result,
            None => self.force_stop_claude().await,
        };
        self.claude_turn_end(result, tx, cancel)
    }

    /// Reads the process's messages until the turn's `result`, starting with
    /// `first` if it was read already. `converses`: the turn is the model's,
    /// not a slash command's, so a reminder may join it.
    async fn claude_read_turn(
        &mut self,
        mut first: Option<Value>,
        converses: bool,
        turn: &Turn<'_>,
        cancel: &CancellationToken,
    ) -> Result<bool> {
        let mut interrupted = false;
        // The user may switch the mode while the turn runs: Claude Code is
        // told at once, so its own checks (acceptEdits, plan, bypass) follow.
        // Subscribed before the first sync, so no switch falls in between.
        let mut modes = self.mode_cell.subscribe();
        let mut mode_changed = true;
        let inbox = self.inbox.clone();
        loop {
            // A message the user sends meanwhile joins the turn: an
            // interrupt would end Claude Code's background tasks too.
            if !interrupted {
                self.claude_send_guides().await?;
            }
            // Also after a message is handled: a card the switch answered
            // is followed by the new mode before anything else is read.
            let switched =
                std::mem::take(&mut mode_changed) || modes.has_changed().unwrap_or(false);
            if switched {
                modes.mark_unchanged();
                self.sync_mode();
                self.claude_push_mode().await?;
            }
            if converses && !interrupted && (switched || self.retell_full_access) {
                self.claude_tell_full_access().await?;
            }
            if let Some(msg) = first.take() {
                if let Some(done) = self.claude_message(&msg, turn, cancel).await? {
                    return Ok(done && !interrupted);
                }
                // The prompt was taken back and no turn runs: no `result`
                // is coming, there is nothing to wait for.
                if let Some(e) = self.claude.as_mut()
                    && e.taken_back
                    && !e.open
                {
                    e.awaiting = None;
                    // Nor did the model read what went with it.
                    self.retell_reminders();
                    return Ok(false);
                }
                // The guides its queue still had were all given back, so
                // nothing runs after the turn's `result`.
                if let Some(e) = self.claude.as_mut()
                    && !e.open
                    && e.guides.is_empty()
                    && let Some(ok) = e.ended.take()
                {
                    return Ok(ok && !interrupted);
                }
                continue;
            }
            let engine = self.claude.as_mut().expect("started above");
            let line = tokio::select! {
                Some(id) = self.claude_state.stops.0.recv() => {
                    engine.request(json!({ "subtype": "stop_task", "task_id": id })).await?;
                    continue;
                }
                _ = tokio::time::sleep_until(
                    engine.skipped_at.unwrap_or_else(tokio::time::Instant::now) + SILENT_AFTER_RESULT
                ), if engine.skipped_at.is_some() => {
                    // The prompt's message was not echoed and nothing came
                    // after the result: it was answered, or it never will be.
                    engine.skipped_at = None;
                    engine.awaiting = None;
                    if !engine.guides.is_empty() {
                        // Whatever is still in the queue is sent as a prompt.
                        engine.ended.get_or_insert(true);
                        engine.recall(|_| true).await?;
                        continue;
                    }
                    return Ok(!interrupted);
                }
                _ = async {
                    match &inbox {
                        Some(i) => i.guided().await,
                        None => std::future::pending().await,
                    }
                }, if !interrupted => continue,
                _ = cancel.cancelled(), if !interrupted => {
                    let ending = self.claude_state.background.running_background();
                    if !ending.is_empty() {
                        let _ = turn.tx.send(AgentEvent::Notice(stop_notice(&ending)));
                    }
                    interrupted = true;
                    engine.interrupted = true;
                    // One step: the running turn stops and a prompt still
                    // queued behind it is taken back, so it cannot run
                    // after the interrupt.
                    let id = engine
                        .request(json!({ "subtype": "interrupt", "cancel_queued": true }))
                        .await?;
                    engine.interrupt_id = Some(id);
                    continue;
                }
                Ok(()) = modes.changed() => {
                    mode_changed = true;
                    continue;
                }
                line = engine.next_line() => line,
            };
            let line = match line {
                Some(l) => l,
                None => return Err(self.claude_stopped().await),
            };
            if let Some(e) = self.claude.as_mut()
                && e.ended.is_none()
            {
                e.skipped_at = None;
            }
            let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            first = Some(msg);
        }
    }

    /// Drops the process, which ended, and says why it did.
    async fn claude_stopped(&mut self) -> anyhow::Error {
        self.claude_state.background.clear();
        let mut msg = "Claude Code stopped".to_string();
        let Some(mut engine) = self.claude.take() else {
            return anyhow!(msg);
        };
        // It closed its input or output: it is ending, if it hasn't yet.
        let ended = tokio::time::timeout(Duration::from_secs(5), engine.child.0.wait());
        if let Ok(Ok(status)) = ended.await {
            msg.push_str(&format!(" ({status})"));
        }
        let tail = engine.stderr_tail();
        if !tail.is_empty() {
            msg.push_str(&format!(": {tail}"));
        }
        if tail.contains("login") || tail.contains("auth") {
            msg.push_str(&format!("\n{INSTALL_HINT}"));
        }
        anyhow!(msg)
    }

    /// Writes the guides waiting to Claude Code, as user messages: it takes
    /// them up at the next step of the running turn, as when one types
    /// while it works (or runs them next, when the turn is ending). Until
    /// then they are in its queue, and those the user edits or removes are
    /// asked back.
    async fn claude_send_guides(&mut self) -> Result<()> {
        let (Some(inbox), Some(engine)) = (self.inbox.clone(), self.claude.as_mut()) else {
            return Ok(());
        };
        let back = inbox.recalls();
        engine.recall(|g| back.contains(&g.pending.id)).await?;
        // The turn is over but for the guides sent before.
        if engine.ended.is_some() {
            return Ok(());
        }
        for pending in inbox.lend() {
            let uuid = engine.new_uuid();
            let prompt = &pending.prompt;
            let msg = user_message(&prompt.text, &prompt.images, &uuid);
            engine.guides.push(Guide {
                uuid,
                pending,
                started: false,
            });
            engine.write(&msg).await?;
        }
        Ok(())
    }

    /// Tells the model when Full access turned on or off during the turn, or
    /// its conversation was compacted, as a guide would be: the user may
    /// switch and leave, so the rest of the turn is what needs it.
    async fn claude_tell_full_access(&mut self) -> Result<()> {
        let Some(engine) = self.claude.as_ref().filter(|e| e.ended.is_none()) else {
            return Ok(());
        };
        let mut sent = engine.guides.iter().rev();
        let sent = sent.find(|g| g.pending.is_reminder());
        let sent = sent.map(|g| g.pending.prompt.text.as_str());
        let Some(text) = self.full_access_news(false, sent) else {
            self.retell_full_access = false;
            return Ok(());
        };
        self.retell_full_access = false;
        let engine = self.claude.as_mut().expect("checked above");
        let uuid = engine.new_uuid();
        let msg = user_message(&text, &[], &uuid);
        engine.guides.push(Guide {
            uuid,
            pending: crate::followup::Pending::reminder(text),
            started: false,
        });
        engine.write(&msg).await
    }

    /// Claude Code took up guide `uuid`, if it is one: it goes after the tool
    /// results it came with, worded as agentex words its own.
    fn claude_guide_taken(&mut self, uuid: &str, tx: &mpsc::UnboundedSender<AgentEvent>) {
        let Some(e) = self.claude.as_mut() else {
            return;
        };
        let Some(at) = e.guides.iter().position(|g| g.uuid == uuid) else {
            return;
        };
        let guide = e.guides.remove(at);
        if e.ended.take().is_some() {
            // It came too late for the turn: this is one of its own, and its
            // `result` is the one to wait for.
            e.skipped_at = None;
            e.awaiting = Some(guide.uuid);
            e.echoed = true;
        }
        crate::followup::record_guide(&mut self.history, &guide.pending);
        self.guide_taken(&guide.pending, tx);
    }

    /// Claude Code took guide `uuid` out of its queue at agentex's request.
    fn claude_guide_back(&mut self, uuid: &str, tx: &mpsc::UnboundedSender<AgentEvent>) {
        if let Some(e) = self.claude.as_mut()
            && let Some(at) = e.guides.iter().position(|g| g.uuid == uuid)
        {
            let guide = e.guides.remove(at);
            self.guide_given_back(guide.pending.id, tx);
        }
    }

    /// Reads the answer to a request about queued messages: an interrupt's,
    /// or a recall's.
    async fn claude_queue_answer(
        &mut self,
        r: &Value,
        tx: &mpsc::UnboundedSender<AgentEvent>,
    ) -> Result<()> {
        let (Some(e), Some(id)) = (self.claude.as_mut(), r["request_id"].as_str()) else {
            return Ok(());
        };
        let cancelled = &r["response"]["cancelled"];
        if let Some(uuid) = e.recalls.remove(id) {
            if cancelled == true {
                self.claude_guide_back(&uuid, tx);
            } else if let Some(g) = e.guides.iter_mut().find(|g| g.uuid == uuid) {
                g.started = true;
            }
        } else if e.interrupt_id.as_deref() == Some(id) {
            if let Some(list) = cancelled.as_array() {
                let listed = |uuid: &str| list.iter().any(|u| u.as_str() == Some(uuid));
                if let Some(uuid) = &e.awaiting {
                    e.taken_back = listed(uuid);
                }
                for g in e.guides.iter_mut() {
                    g.started = !listed(&g.uuid);
                }
                for uuid in list.iter().filter_map(|u| u.as_str()) {
                    self.claude_guide_back(uuid, tx);
                }
            } else {
                // An older CLI: the interrupt leaves queued prompts.
                if let Some(uuid) = e.awaiting.clone()
                    && !e.echoed
                {
                    e.request(json!({
                        "subtype": "cancel_async_message",
                        "message_uuid": uuid,
                    }))
                    .await?;
                }
                e.recall(|_| true).await?;
            }
        } else if cancelled == true && e.interrupted {
            e.taken_back = true;
        }
        Ok(())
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
        if !nested && let Some(e) = self.claude.as_mut() {
            if msg["type"] == "result" {
                e.open = false;
            } else if Self::opens_turn(msg) {
                e.open = true;
            }
        }
        match msg["type"].as_str().unwrap_or("") {
            "system" if self.claude_state.background.message(msg) => {}
            "control_response" => {
                let r = &msg["response"];
                // The `initialize` answer lists the models, with the names
                // Claude Code shows for them.
                remember_models(&parse_models(&r["response"]["models"]));
                self.claude_own_answer(r, tx).await?;
                self.claude_queue_answer(r, tx).await?;
            }
            "system" if msg["subtype"] == "init" => {
                if let Some(id) = msg["session_id"].as_str()
                    && self.engine_session.as_deref() != Some(id)
                {
                    self.engine_session = Some(id.to_string());
                    self.save()?;
                }
                if let Some(model) = msg["model"].as_str() {
                    self.claude_state.model = model.to_string();
                }
            }
            // Claude Code changed its own mode (EnterPlanMode, an approved
            // plan).
            "system" if msg["subtype"] == "status" => {
                // Its report of the mode agentex gave it for the session's
                // (see `claude_mode`) is no change.
                if let Some(mode) = msg["permissionMode"].as_str().and_then(parse_mode)
                    && mode != self.mode
                    && mode != self.claude_mode()
                {
                    self.set_mode(mode);
                    if let Some(e) = self.claude.as_mut() {
                        e.mode = mode;
                    }
                    let _ = tx.send(AgentEvent::ModeChanged(mode));
                }
            }
            "system" if msg["subtype"] == "compact_boundary" => {
                let m = &msg["compact_metadata"];
                let pre = m["pre_tokens"].as_u64();
                let post = m["post_tokens"].as_u64();
                let mut notice = "Claude Code compacted the conversation".to_string();
                if let (Some(pre), Some(post)) = (pre, post) {
                    notice.push_str(&format!(": {pre} → {post} tokens"));
                }
                notice.push('.');
                let _ = tx.send(AgentEvent::Notice(notice));
                self.retell_reminders();
                if let Some(post) = post {
                    self.context_tokens = post;
                }
            }
            "rate_limit_event" => {
                let info = &msg["rate_limit_info"];
                self.note_usage(crate::usage::claude_event(info));
                let status = info["status"].as_str().unwrap_or("allowed").to_string();
                if let Some(e) = self.claude.as_mut()
                    && e.rate_status != status
                {
                    e.rate_status = status;
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    if let Some(n) = rate_limit_notice(info, now) {
                        let _ = tx.send(AgentEvent::Notice(n));
                    }
                }
            }
            // A subagent's tool calls: output lines of its agent row.
            "assistant" if nested => {
                let parent = msg["parent_tool_use_id"].as_str().unwrap_or("").to_string();
                for b in msg["message"]["content"].as_array().into_iter().flatten() {
                    if b["type"] == "tool_use" {
                        if let Some(id) = b["id"].as_str() {
                            self.claude_state.background.note_call(
                                id,
                                b["name"].as_str().unwrap_or(""),
                                &b["input"],
                                Some(&parent),
                            );
                        }
                        let (name, input) =
                            translate(b["name"].as_str().unwrap_or(""), &b["input"]);
                        let summary = crate::tools::summarize_in(&name, &input, &self.cwd);
                        let _ = tx.send(AgentEvent::ToolOutput {
                            id: parent.clone(),
                            text: format!("{name} {summary}\n"),
                        });
                    }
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
                // It went on with another model (a fallback, its own
                // `/model`). `<synthetic>` is an error it words itself.
                if let Some(model) = m["model"].as_str()
                    && model != "<synthetic>"
                    && base_model(model) != base_model(&self.claude_state.model)
                {
                    self.claude_state.model = model.to_string();
                }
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
                            self.claude_state.background.note_call(
                                &id,
                                b["name"].as_str().unwrap_or(""),
                                &b["input"],
                                None,
                            );
                            let (name, input) =
                                translate(b["name"].as_str().unwrap_or(""), &b["input"]);
                            if name == "todo_write"
                                && let Ok(todos) =
                                    serde_json::from_value::<Vec<Todo>>(input["todos"].clone())
                            {
                                self.state.todos = todos.clone();
                                let _ = tx.send(AgentEvent::Todos(todos));
                            }
                            self.claude_state.todos.call(&id, &name, &input);
                            let _ = tx.send(AgentEvent::ToolCall {
                                id: id.clone(),
                                summary: crate::tools::summarize_in(&name, &input, &self.cwd),
                                diff: crate::diff::for_call(&name, &input, &self.cwd),
                                name: name.clone(),
                                input: input.clone(),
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
                // Claude Code took up our prompt.
                if let Some(e) = self.claude.as_mut()
                    && let Some(uuid) = msg["uuid"].as_str()
                    && e.awaiting.as_deref() == Some(uuid)
                {
                    e.echoed = true;
                    e.echo_seen = true;
                }
                if let Some(uuid) = msg["uuid"].as_str() {
                    self.claude_guide_taken(uuid, tx);
                }
                for b in msg["message"]["content"].as_array().into_iter().flatten() {
                    if b["type"] != "tool_result" {
                        continue;
                    }
                    let id = b["tool_use_id"].as_str().unwrap_or("").to_string();
                    let content = result_text(&b["content"]);
                    let is_error = b["is_error"].as_bool().unwrap_or(false);
                    if self.claude_state.todos.result(
                        &mut self.state.todos,
                        &id,
                        &content,
                        is_error,
                        &msg["tool_use_result"],
                    ) {
                        let _ = tx.send(AgentEvent::Todos(self.state.todos.clone()));
                    }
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
                let window = reported_window(&msg["modelUsage"], &self.claude_state.model);
                self.note_context_window(window, tx);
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
                    let text = if text.to_lowercase().contains("log") {
                        format!("{text}\n{SIGN_IN_HINT}")
                    } else {
                        text
                    };
                    let _ = tx.send(AgentEvent::Error(text));
                }
                // Nothing runs: what ended was told in the turn that ended.
                if !self.claude_state.background.running() {
                    self.claude_state.background.told();
                }
                // The guides it answers, echoed or not. One a stop found out
                // of the queue is in the conversation too.
                let uuids: Vec<String> = self
                    .claude
                    .iter()
                    .flat_map(|e| e.guides.iter().map(|g| (g, e.interrupted)))
                    .filter(|(g, stopped)| {
                        let listed = msg["user_message_uuids"].as_array();
                        listed.is_some_and(|l| l.iter().any(|u| u.as_str() == Some(&g.uuid)))
                            || (*stopped && g.started)
                    })
                    .map(|(g, _)| g.uuid.clone())
                    .collect();
                for uuid in uuids {
                    self.claude_guide_taken(&uuid, tx);
                }
                // Whose `result` it is: the one that lists the prompt's
                // `uuid`, else (a CLI that lists none) the first after the
                // echo, or after the interrupt.
                if let Some(e) = self.claude.as_mut()
                    && let Some(awaiting) = e.awaiting.clone()
                {
                    let ours = match msg["user_message_uuids"].as_array() {
                        Some(list) => {
                            e.interrupted || list.iter().any(|u| u.as_str() == Some(&awaiting))
                        }
                        None => e.echoed || !e.echo_seen || e.interrupted,
                    };
                    if !ours {
                        // Nothing may follow it (a message never echoed):
                        // [`Self::claude_read_turn`] ends the turn then.
                        if msg["user_message_uuids"].is_null() {
                            e.skipped_at = Some(tokio::time::Instant::now());
                        }
                        return Ok(None);
                    }
                    e.awaiting = None;
                    e.skipped_at = None;
                }
                // Guides it didn't get to: Claude Code runs them next, as a
                // turn of its own. After a failure or a stop they are asked
                // back instead, as nothing more is to be sent.
                if let Some(e) = self.claude.as_mut()
                    && !e.guides.is_empty()
                {
                    e.ended = Some(!failed);
                    e.skipped_at = Some(tokio::time::Instant::now());
                    // So are reminders alone: they aren't worth a turn, and
                    // go with the next prompt.
                    if failed || e.interrupted || e.guides.iter().all(|g| g.pending.is_reminder()) {
                        e.recall(|_| true).await?;
                    }
                    return Ok(None);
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
        let id = req["tool_use_id"].as_str().unwrap_or("").to_string();
        match req["tool_name"].as_str().unwrap_or("") {
            "AskUserQuestion" => return self.claude_question(id, input, tx, cancel).await,
            "ExitPlanMode" => return self.claude_plan(id, input, tx, cancel).await,
            // Planning first is always fine.
            "EnterPlanMode" => return json!({ "behavior": "allow", "updatedInput": input }),
            _ => {}
        }
        let (name, shown) = translate(req["tool_name"].as_str().unwrap_or(""), &input);
        // Subscribed before the sync, so no switch falls in between.
        let mut modes = self.mode_cell.subscribe();
        self.sync_mode();
        // The project's local chat first, whatever the mode: it refuses
        // edits and runs the rest, but a destructive command outside Full
        // access, asked about below.
        match self.local_verdict(&name, &shown) {
            Some(crate::agent::Verdict::Deny(reason)) => {
                return json!({ "behavior": "deny", "message": reason });
            }
            Some(crate::agent::Verdict::Allow) => {
                return json!({ "behavior": "allow", "updatedInput": input });
            }
            Some(crate::agent::Verdict::Ask { .. }) | None => {}
        }
        // Bypass never asks, as in agentex's own loop, even where Claude Code
        // would (its own safety checks, a mode change it has not applied).
        // In the other modes a destructive command is asked about, every
        // time.
        let bypass = self.mode == Mode::Bypass;
        let always_asks = !bypass && self.always_asks(&name, &shown);
        if bypass || (!always_asks && self.task_allows(&name, &shown)) {
            return json!({ "behavior": "allow", "updatedInput": input });
        }
        let suggestions = &req["permission_suggestions"];
        let rules = if always_asks {
            Vec::new()
        } else {
            suggested_rules(suggestions)
        };
        let (reply, rx) = oneshot::channel();
        let _ = tx.send(AgentEvent::PermissionRequest {
            tool: name.clone(),
            summary: crate::tools::summarize_in(&name, &shown, &self.cwd),
            diff: crate::diff::for_call(&name, &shown, &self.cwd),
            allow_always: !rules.is_empty(),
            project_rules: rules,
            reply,
        });
        let mut rx = rx;
        let decision = loop {
            tokio::select! {
                _ = cancel.cancelled() => break Decision::Deny,
                d = &mut rx => break d.unwrap_or(Decision::Deny),
                // The user switched the mode while the card is open: one
                // that allows the call answers it. The turn's read loop
                // tells Claude Code the new mode. Only Full access allows a
                // destructive command.
                Ok(()) = modes.changed() => {
                    self.sync_mode();
                    let edit = crate::tools::kind(&name) == crate::tools::ToolKind::Edit;
                    if self.mode == Mode::Bypass
                        || (self.mode == Mode::AcceptEdits && edit)
                        || (!always_asks && self.task_allows(&name, &shown))
                    {
                        break Decision::Allow;
                    }
                }
            }
        };
        match decision {
            Decision::Allow => json!({ "behavior": "allow", "updatedInput": input }),
            // Nothing is remembered for a destructive command.
            Decision::AllowAlways | Decision::AllowProject if always_asks => {
                json!({ "behavior": "allow", "updatedInput": input })
            }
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

    /// Whether a task's commands ([`crate::permissions::task_rules`]) allow
    /// this call, Claude Code's tool translated to agentex's: answered with
    /// agentex's matcher, since Claude Code's prefix rules can't tell a
    /// plain `gh pr create` from one that reads a file. Not in plan mode,
    /// and not when one of agentex's deny or ask rules matches it. In any
    /// chat and mode, reading the browser's guide
    /// ([`crate::browser::only_prints`]) or a claude.ai artifact
    /// ([`Self::writes_artifact`]) is allowed too.
    pub(crate) fn task_allows(&self, name: &str, input: &Value) -> bool {
        // Only artifact reads and the task's shell commands, as in agentex's
        // own loop: other tools keep Claude Code's usual prompts.
        let cmd = crate::agent::bash_command(name, input);
        if cmd.is_none() && !crate::artifacts::is_tool(name) {
            return false;
        }
        let user = &self.permissions;
        if [
            crate::permissions::Behavior::Deny,
            crate::permissions::Behavior::Ask,
        ]
        .into_iter()
        .any(|b| user.matches(b, name, input, &self.cwd))
        {
            return false;
        }
        let Some(cmd) = cmd else {
            return !self.writes_artifact(name, input);
        };
        if crate::browser::only_prints(cmd) {
            return true;
        }
        let Some((_, task)) = self.task() else {
            return false;
        };
        self.mode != Mode::Plan
            && user.merged(task).matches(
                crate::permissions::Behavior::Allow,
                name,
                input,
                &self.cwd,
            )
    }

    /// AskUserQuestion: the question card; the answers go back in its input.
    async fn claude_question(
        &mut self,
        id: String,
        input: Value,
        tx: &mpsc::UnboundedSender<AgentEvent>,
        cancel: &CancellationToken,
    ) -> Value {
        let questions = match crate::ask::parse(&input) {
            Ok(q) => q,
            Err(e) => return json!({ "behavior": "deny", "message": format!("{e:#}") }),
        };
        let (reply, rx) = oneshot::channel();
        let _ = tx.send(AgentEvent::Question {
            id,
            questions: questions.clone(),
            reply,
        });
        let answers = tokio::select! {
            _ = cancel.cancelled() => {
                return json!({ "behavior": "deny", "message": "Cancelled by user." });
            }
            a = rx => a.unwrap_or_default(),
        };
        match answered_input(&input, &answers) {
            Some(updated) => json!({ "behavior": "allow", "updatedInput": updated }),
            None => json!({
                "behavior": "deny",
                "message": crate::ask::format_answers(&questions, &answers),
            }),
        }
    }

    /// ExitPlanMode: the plan card. Approved, the session goes back to the
    /// mode it was in before plan mode.
    async fn claude_plan(
        &mut self,
        id: String,
        input: Value,
        tx: &mpsc::UnboundedSender<AgentEvent>,
        cancel: &CancellationToken,
    ) -> Value {
        let plan = input["plan"].as_str().unwrap_or("").to_string();
        let (reply, rx) = oneshot::channel();
        let _ = tx.send(AgentEvent::PlanApproval { id, plan, reply });
        let reply = tokio::select! {
            _ = cancel.cancelled() => {
                return json!({ "behavior": "deny", "message": "Cancelled by user." });
            }
            r = rx => r.unwrap_or(PlanReply::KeepPlanning(String::new())),
        };
        match reply {
            PlanReply::Approve => {
                let back = match self.pre_plan_mode {
                    Mode::Plan => Mode::Default,
                    m => m,
                };
                // The session goes back to its mode, and Claude Code to the
                // one it runs for it (`claude_mode`), never
                // bypassPermissions.
                self.set_mode(back);
                let _ = tx.send(AgentEvent::ModeChanged(back));
                let there = self.claude_mode();
                if let Some(e) = self.claude.as_mut() {
                    e.mode = there;
                }
                json!({
                    "behavior": "allow",
                    "updatedInput": input,
                    "updatedPermissions": [
                        { "type": "setMode", "mode": mode_flag(there), "destination": "session" }
                    ],
                })
            }
            PlanReply::KeepPlanning(feedback) => {
                json!({ "behavior": "deny", "message": keep_planning(&feedback) })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_is_the_conversations_models() {
        let usage = json!({
            "claude-haiku-5-5": {"contextWindow": 200_000},
            "claude-opus-5-5[1m]": {"contextWindow": 1_000_000},
        });
        assert_eq!(reported_window(&usage, "claude-haiku-5-5"), Some(200_000));
        assert_eq!(
            reported_window(&usage, "claude-opus-5-5[1m]"),
            Some(1_000_000)
        );
        assert_eq!(reported_window(&usage, "claude-opus-5-5"), Some(1_000_000));
        // Not another model's, nor a guess.
        assert_eq!(reported_window(&usage, "claude-sonnet-5-5"), None);
        assert_eq!(reported_window(&Value::Null, "claude-haiku-5-5"), None);
    }

    #[test]
    fn a_catalog_written_later_is_read_without_a_restart() {
        let dir = std::env::temp_dir().join(format!(
            "agentex-models-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("claude-code-models.json");
        std::fs::write(&path, r#"[{"value":"opus","display_name":"Opus 5.5"}]"#).unwrap();
        assert_eq!(models_at(&path)[0].display_name, "Opus 5.5");
        // A newer list, as another session writes it, is read: the file is
        // newer than what was read, not read once and forgotten.
        std::fs::write(
            &path,
            r#"[{"value":"opus","display_name":"Opus 5.5"},{"value":"haiku","display_name":"Haiku 4.5"}]"#,
        )
        .unwrap();
        assert_eq!(models_at(&path).len(), 2);
        // And nothing found is not kept forever either.
        std::fs::remove_file(&path).unwrap();
        assert!(models_at(&path).is_empty());
        std::fs::write(&path, r#"[{"value":"sonnet","display_name":"Sonnet 4.6"}]"#).unwrap();
        assert_eq!(models_at(&path)[0].display_name, "Sonnet 4.6");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn initialize_models_are_parsed() {
        let list = json!([
            { "value": "default", "resolvedModel": "claude-opus-5-5",
              "displayName": "Default (recommended)", "description": "Opus 5.5" },
            { "value": "opus", "resolvedModel": "claude-opus-5-5",
              "displayName": "Opus 5.5", "supportsEffort": true },
            { "value": "haiku", "displayName": "  " },
            { "displayName": "no value" },
        ]);
        let models = parse_models(&list);
        assert_eq!(models.len(), 3);
        assert_eq!(models[0].value, "default");
        assert_eq!(models[0].display_name, "Default (recommended)");
        assert_eq!(models[0].resolved.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(models[0].description.as_deref(), Some("Opus 5.5"));
        assert_eq!(models[1].display_name, "Opus 5.5");
        assert_eq!(models[1].description, None);
        // A model without a name of its own is shown by its alias.
        assert_eq!(models[2].display_name, "haiku");
        assert!(parse_models(&json!({ "models": [] })).is_empty());
    }

    #[test]
    fn claude_code_is_a_partner_and_keeps_its_own_agent_tool() {
        let provider = crate::config::ProviderConfig::new(
            "claude-code",
            crate::config::ApiKind::ClaudeCode,
            "claude",
            "opus",
        );
        let main = Agent::new(provider, std::env::temp_dir());
        let o = main.claude_options();
        let prompt = o.append_prompt.clone().unwrap();
        assert!(prompt.starts_with(crate::prompt::PARTNER));
        // Claude delegates with its own Agent tool: it is told when to.
        assert!(prompt.contains(crate::prompt::DELEGATING));
        // Only it has tools for claude.ai artifacts.
        assert!(prompt.contains(crate::prompt::ARTIFACTS));
        for other in [
            crate::prompt::codex_prompt(),
            crate::prompt::antigravity_prompt(),
            crate::prompt::system_prompt().to_string(),
        ] {
            assert!(!other.to_lowercase().contains("artifact"), "{other}");
        }
        let a = args(&o, Mode::Default, None);
        assert!(
            !a.iter()
                .any(|x| x == "--disallowedTools" || x == "--allowedTools")
        );
        assert_eq!(translate("Agent", &json!({})).0, crate::tools::AGENT_TOOL);
    }

    #[test]
    fn claude_code_hears_what_done_means_with_the_first_prompt_only() {
        let dir = std::env::temp_dir().join(format!("agentex-task-claude-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (main_dir, wt) = crate::worktree::task_fixture(&dir);
        let claude = crate::config::ProviderConfig::new(
            "claude-code",
            crate::config::ApiKind::ClaudeCode,
            "claude",
            "opus",
        );
        let mut task = Agent::new(claude.clone(), wt);
        let reminder = task.claude_task_reminder().unwrap();
        assert!(reminder.starts_with(crate::prompt::REMINDER_TAG));
        assert_eq!(reminder.matches("This session is a task").count(), 1);
        // The system prompt stays the one every session shares.
        let o = task.claude_options();
        assert_eq!(o.append_prompt, Some(crate::prompt::claude_code_prompt()));
        // Its commands are answered with agentex's matcher.
        let bash = |cmd: &str| json!({ "command": cmd });
        assert!(task.task_allows("bash", &bash("git push -u origin t")));
        assert!(!task.task_allows("edit", &json!({ "file_path": "src/a.rs" })));
        assert!(task.task_allows("bash", &bash("gh pr create -t x -b 'y'")));
        assert!(!task.task_allows("bash", &bash("gh pr create -F key")));
        assert!(!task.task_allows("bash", &bash("git push origin main")));
        task.permissions =
            crate::permissions::Permissions::from_lists(&[], &[], &["bash(git push:*)"]).unwrap();
        assert!(!task.task_allows("bash", &bash("git push -u origin t")));
        task.permissions = Default::default();
        task.set_mode(Mode::Plan);
        assert!(!task.task_allows("bash", &bash("git push -u origin t")));
        task.record_prompt("go", &[]);
        // A chat switched from another provider: Claude Code's own
        // conversation has not heard either yet.
        assert!(task.claude_task_reminder().is_some());
        let carried = task.claude_carried_conversation().unwrap();
        assert!(carried.contains("## User\ngo"), "{carried}");
        // Once it has its own conversation, neither again.
        task.engine_session = Some("cc-1".into());
        assert_eq!(task.claude_task_reminder(), None);
        assert_eq!(task.claude_carried_conversation(), None);
        // The local chat hears its rules instead.
        let mut local = Agent::new(claude, main_dir.clone());
        assert_eq!(local.claude_task_reminder(), None);
        let rules = local.local_news(false, false).unwrap();
        assert!(rules.contains("Project chat") && rules.contains("start_worktree"));
        // A handed-off task is changed in its own chat, not through here.
        assert!(rules.contains("the user does it in that worktree's chat"));
        assert!(!rules.contains("gh issue comment"));
        assert!(!rules.contains("This session is a task"));
        // Told once: the history keeps it, for a resumed chat too.
        local.record_prompt("go", &[]);
        local.record_reminder(Some(rules));
        local.engine_session = Some("cc-1".into());
        assert_eq!(local.local_news(false, false), None);
        // Refresh older handoff rules once, including chats that already
        // know follow_up_worktree but still delegate existing issues immediately.
        let workflow = "Discuss and plan before execution";
        for missing in ["follow_up_worktree", workflow] {
            let mut old = Agent::new(local.provider.clone(), main_dir.clone());
            let rules = old.local_news(false, false).unwrap();
            old.record_prompt("go", &[]);
            old.record_reminder(Some(rules.replace(missing, "")));
            let again = old.local_news(false, false).unwrap();
            assert!(again.contains(missing));
            old.record_reminder(Some(again));
            assert_eq!(old.local_news(false, false), None);
        }
        // Unless the engine may have lost it.
        local.retell_reminders();
        assert!(local.local_news(false, false).is_some());
        let (tx, _rx) = mpsc::unbounded_channel();
        assert!(local.take_local_news(true, &tx).is_some());
        assert_eq!(local.take_local_news(true, &tx), None);
        // The user's setting lifts them, which is told once too.
        let mut normal = local;
        normal.permissions.local_edits = true;
        let off = normal.local_news(false, false).unwrap();
        assert!(off.contains("no longer apply"), "{off}");
        normal.record_reminder(Some(off));
        assert_eq!(normal.local_news(false, false), None);
        assert_eq!(normal.local_news(true, false), None);
        assert!(!normal.task_allows("bash", &bash("git push -u origin t")));
    }

    #[test]
    fn args_follow_model_effort_mode_and_resume() {
        let a = args(
            &Options {
                model: "default".into(),
                ..Options::default()
            },
            Mode::Default,
            None,
        );
        assert!(!a.contains(&"--model".to_string()));
        assert!(!a.contains(&"--append-system-prompt".to_string()));
        assert!(a.windows(2).any(|w| w == ["--permission-mode", "default"]));
        // So a switch to Full access mid-session takes.
        assert!(a.contains(&"--allow-dangerously-skip-permissions".to_string()));
        // Clean: no settings files, only agentex's MCP servers.
        assert!(a.windows(2).any(|w| w == ["--setting-sources", ""]));
        assert!(a.contains(&"--strict-mcp-config".to_string()));
        assert!(
            a.windows(2)
                .any(|w| w == ["--mcp-config", r#"{"mcpServers":{}}"#])
        );
        // Its own Agent tool stays on: it is how Claude delegates.
        assert!(!a.contains(&"--disallowedTools".to_string()));
        let options = Options {
            model: "opus".into(),
            effort: Some("high".into()),
            append_prompt: Some("You review code.".into()),
            mcp_servers: BTreeMap::from([(
                "plugin:kit:db".to_string(),
                ServerConfig {
                    command: "db-mcp".into(),
                    args: vec!["--ro".into()],
                    env: BTreeMap::new(),
                },
            )]),
            bridge: None,
        };
        let a = args(&options, Mode::Bypass, Some("abc"));
        assert!(a.windows(2).any(|w| w == ["--model", "opus"]));
        assert!(a.windows(2).any(|w| w == ["--effort", "high"]));
        assert!(
            a.windows(2)
                .any(|w| w == ["--append-system-prompt", "You review code."])
        );
        let at = a.iter().position(|x| x == "--mcp-config").unwrap();
        let config: Value = serde_json::from_str(&a[at + 1]).unwrap();
        assert_eq!(
            config["mcpServers"]["plugin_kit_db"],
            json!({ "type": "stdio", "command": "db-mcp", "args": ["--ro"], "env": {} })
        );
        assert_eq!(config["mcpServers"].as_object().unwrap().len(), 1);
        assert!(
            a.windows(2)
                .any(|w| w == ["--permission-mode", "bypassPermissions"])
        );
        assert!(a.windows(2).any(|w| w == ["--resume", "abc"]));
        assert!(!a.contains(&"--allowedTools".to_string()));
        // The local chat gets agentex's own server, its tool allowed.
        let options = Options {
            bridge: Some("http://127.0.0.1:1/mcp/s".into()),
            ..options
        };
        let a = args(&options, Mode::Default, None);
        let at = a.iter().position(|x| x == "--mcp-config").unwrap();
        let config: Value = serde_json::from_str(&a[at + 1]).unwrap();
        assert_eq!(
            config["mcpServers"]["agentex"],
            json!({ "type": "http", "url": "http://127.0.0.1:1/mcp/s" })
        );
        assert!(a.windows(3).any(|w| w
            == [
                "--allowedTools",
                crate::bridge::START_WORKTREE,
                crate::bridge::PROJECT_STATUS,
            ]));
        assert!(!a.iter().any(|x| x == crate::bridge::FOLLOW_UP_WORKTREE));
    }

    #[tokio::test]
    async fn a_rule_can_keep_the_project_chat_from_following_up() {
        let dir = std::env::temp_dir().join(format!("agentex-deny-claude-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (main_dir, _) = crate::worktree::task_fixture(&dir);
        let claude = crate::config::ProviderConfig::new(
            "claude-code",
            crate::config::ApiKind::ClaudeCode,
            "claude",
            "opus",
        );
        let mut local = Agent::new(claude, main_dir);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let req = json!({
            "tool_name": crate::bridge::FOLLOW_UP_WORKTREE,
            "tool_use_id": "t1",
            "input": { "issue": 1, "instruction": "Merge main" },
        });
        for mode in [Mode::Default, Mode::Plan, Mode::Bypass] {
            for (deny, answer) in [(&[][..], "allow"), (&["follow_up_worktree"][..], "deny")] {
                local.set_mode(mode);
                local.permissions =
                    crate::permissions::Permissions::from_lists(&[], deny, &[]).unwrap();
                let said = local
                    .claude_permission(&req, &tx, &CancellationToken::new())
                    .await;
                assert_eq!(said["behavior"], answer, "{mode:?}: {said}");
            }
        }
        // No card in any of them.
        assert!(rx.try_recv().is_err());
        std::fs::remove_dir_all(dir).unwrap();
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
        assert_eq!(
            translate(crate::bridge::START_WORKTREE, &json!({ "issue": 1 })),
            ("start_worktree".into(), json!({ "issue": 1 }))
        );
        assert_eq!(
            translate(crate::bridge::PROJECT_STATUS, &json!({})).0,
            "project_status"
        );
        assert_eq!(
            translate(crate::bridge::FOLLOW_UP_WORKTREE, &json!({ "issue": 1 })),
            ("follow_up_worktree".into(), json!({ "issue": 1 }))
        );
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
            output: None,
        };
        append(&mut h, Role::User, result("1"));
        append(&mut h, Role::User, result("2"));
        assert_eq!(h.len(), 3);
        assert_eq!(h[1].content.len(), 2);
        assert_eq!(h[2].content.len(), 2);
    }

    #[test]
    fn answers_go_back_keyed_by_question() {
        let input = json!({ "questions": [{ "question": "A?" }, { "question": "B?" }] });
        let u = answered_input(&input, &vec![None, Some("Yes".into())]).unwrap();
        assert_eq!(u["answers"], json!({ "B?": "Yes" }));
        assert_eq!(u["questions"], input["questions"]);
        assert!(answered_input(&input, &vec![None, Some("  ".into())]).is_none());
    }

    #[test]
    fn status_reads_auth_and_summarizes() {
        let mut s = Status {
            version: Some("2.1.337".into()),
            ..Status::default()
        };
        s.parse_auth(&json!({ "loggedIn": true, "email": "a@b.c",
            "subscriptionType": "max", "loginExpiresAt": "2027-01-06T06:12:43.199Z" }));
        assert_eq!(
            s.summary(),
            "Claude Code 2.1.337: signed in as a@b.c (max plan), login valid until 2027-01-06."
        );
        s.parse_auth(&json!({ "loggedIn": false }));
        assert!(s.summary().contains("not signed in"));
        assert!(
            Status::default()
                .summary()
                .starts_with("Claude Code not found.")
        );
    }

    #[tokio::test]
    async fn status_of_a_missing_cli() {
        let s = status("/nonexistent/claude").await;
        assert_eq!(s.version, None);
        assert!(s.error.is_some());
        assert!(!s.logged_in);
    }

    #[test]
    fn a_local_chat_never_runs_claude_code_where_it_skips_asking() {
        let dir = std::env::temp_dir().join(format!("agentex-cc-local-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (main_dir, wt) = crate::worktree::task_fixture(&dir);
        let claude = crate::config::ProviderConfig::new(
            "cc",
            crate::config::ApiKind::ClaudeCode,
            "",
            "opus",
        );
        let mut local = Agent::new(claude.clone(), main_dir);
        let mut task = Agent::new(claude, wt);
        for (mode, local_there, task_there) in [
            (Mode::Default, Mode::Default, Mode::Default),
            (Mode::AcceptEdits, Mode::Default, Mode::AcceptEdits),
            (Mode::Plan, Mode::Plan, Mode::Plan),
            // Full access never runs as bypassPermissions, so every call
            // still comes to agentex, which can ask once the user leaves it.
            (Mode::Bypass, Mode::Default, Mode::Default),
        ] {
            local.set_mode(mode);
            task.set_mode(mode);
            assert_eq!(local.claude_mode(), local_there, "{mode:?}");
            assert_eq!(task.claude_mode(), task_there, "{mode:?}");
        }
        local.permissions.local_edits = true;
        local.set_mode(Mode::AcceptEdits);
        assert_eq!(local.claude_mode(), Mode::AcceptEdits);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn only_full_access_allows_destructive_calls_and_the_local_chat_asks_nothing_else() {
        let dir = std::env::temp_dir().join(format!("agentex-cc-destr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (main_dir, wt) = crate::worktree::task_fixture(&dir);
        let claude = crate::config::ProviderConfig::new(
            "cc",
            crate::config::ApiKind::ClaudeCode,
            "",
            "opus",
        );
        let bash = |cmd: &str| {
            json!({ "tool_name": "Bash", "input": { "command": cmd }, "tool_use_id": "t1",
                "permission_suggestions": [{ "type": "addRules", "rules": [], "behavior": "allow" }] })
        };
        let cancel = CancellationToken::new();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut task = Agent::new(claude.clone(), wt);
        task.set_mode(Mode::Bypass);
        // Everything runs without a card.
        for cmd in ["cargo test", "git push --force origin main"] {
            let r = task.claude_permission(&bash(cmd), &tx, &cancel).await;
            assert_eq!(r["behavior"], "allow", "{cmd}");
        }
        assert!(rx.try_recv().is_err());
        // In another mode a destructive command shows one, with no "always".
        task.set_mode(Mode::Default);
        let ask = tokio::spawn(async move {
            let r = task
                .claude_permission(&bash("git push --force origin main"), &tx, &cancel)
                .await;
            (task, tx, cancel, r)
        });
        match rx.recv().await {
            Some(AgentEvent::PermissionRequest {
                allow_always,
                project_rules,
                reply,
                ..
            }) => {
                assert!(!allow_always && project_rules.is_empty());
                reply.send(Decision::Deny).unwrap();
            }
            _ => panic!("expected a permission request"),
        }
        let (_, tx, cancel, r) = ask.await.unwrap();
        assert_eq!(r["behavior"], "deny");
        // The local chat runs commands and refuses edits, with no card, in
        // every mode.
        let mut local = Agent::new(claude, main_dir.clone());
        for mode in Mode::ALL {
            local.set_mode(mode);
            for cmd in [
                "ls -la 2>/dev/null",
                "git show HEAD:a.txt | nl -ba | sed -n '1,5p'",
                "cargo test",
            ] {
                let r = local.claude_permission(&bash(cmd), &tx, &cancel).await;
                assert_eq!(r["behavior"], "allow", "{cmd} in {mode:?}");
            }
            let edit = json!({ "tool_name": "Edit", "tool_use_id": "t2",
                "input": { "file_path": "a.txt", "old_string": "a", "new_string": "b" } });
            let r = local.claude_permission(&edit, &tx, &cancel).await;
            assert_eq!(r["behavior"], "deny", "{mode:?}");
        }
        assert!(rx.try_recv().is_err());
        // A destructive command asks there too, but in Full access.
        local.set_mode(Mode::Bypass);
        let r = local
            .claude_permission(&bash("rm -rf src"), &tx, &cancel)
            .await;
        assert_eq!(r["behavior"], "allow");
        assert!(rx.try_recv().is_err());
        local.set_mode(Mode::Default);
        let ask = tokio::spawn(async move {
            local
                .claude_permission(&bash("rm -rf src"), &tx, &cancel)
                .await
        });
        match rx.recv().await {
            Some(AgentEvent::PermissionRequest { reply, .. }) => {
                reply.send(Decision::Allow).unwrap();
            }
            _ => panic!("expected a permission request"),
        }
        assert_eq!(ask.await.unwrap()["behavior"], "allow");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn modes_round_trip() {
        for m in Mode::ALL {
            assert_eq!(parse_mode(mode_flag(m)), Some(m));
        }
        assert_eq!(parse_mode("dontAsk"), None);
    }

    #[test]
    fn rate_limits_become_notices() {
        let ok = json!({ "status": "allowed", "rateLimitType": "five_hour" });
        assert_eq!(rate_limit_notice(&ok, 0), None);
        let warn = json!({ "status": "allowed_warning", "rateLimitType": "seven_day",
            "resetsAt": 100 + 3 * 3600 + 5 * 60,
            "unifiedWindows": { "seven_day": { "utilization": 0.8 } } });
        assert_eq!(
            rate_limit_notice(&warn, 100).unwrap(),
            "Close to the Claude weekly limit (80% used); resets in 3h 5m."
        );
        let hit = json!({ "status": "rejected", "rateLimitType": "five_hour", "resetsAt": 160 });
        assert_eq!(
            rate_limit_notice(&hit, 100).unwrap(),
            "Claude 5-hour limit reached; resets in 1m."
        );
    }

    #[test]
    fn result_text_reads_strings_and_blocks() {
        assert_eq!(result_text(&json!("x")), "x");
        assert_eq!(
            result_text(&json!([{ "type": "text", "text": "a" }, { "type": "text", "text": "b" }])),
            "a\nb"
        );
    }

    #[test]
    fn a_background_agents_shells_are_nested() {
        let (bg, _stops) = Background::new();
        bg.message(&json!({ "type": "system", "subtype": "task_started",
            "task_id": "ag1", "tool_use_id": "toolu_a", "description": "Review the PR",
            "task_type": "local_agent", "subagent_type": "reviewer" }));
        // Its own Bash call starts a shell, named by description.
        bg.note_call(
            "toolu_b",
            "Bash",
            &json!({ "command": "sleep 99 && echo hi", "run_in_background": true }),
            Some("toolu_a"),
        );
        assert!(
            bg.message(&json!({ "type": "system", "subtype": "task_started",
            "task_id": "sh1", "tool_use_id": "toolu_b", "description": "Wait for CI",
            "task_type": "local_bash" }))
        );
        let tasks = bg.list();
        assert_eq!(tasks.len(), 2, "{tasks:?}");
        let agent = tasks.iter().find(|t| t.kind == TaskKind::Agent).unwrap();
        assert!(agent.running);
        assert_eq!(
            (agent.id.as_str(), agent.agent_type.as_str()),
            ("ag1", "reviewer")
        );
        let shell = tasks.iter().find(|t| t.kind == TaskKind::Shell).unwrap();
        assert_eq!(shell.title, "Wait for CI");
        assert_eq!(shell.command, "sleep 99 && echo hi");
        assert_eq!(shell.parent.as_ref().map(|p| p.id.as_str()), Some("ag1"));
        bg.message(
            &json!({ "type": "system", "subtype": "background_tasks_changed",
            "tasks": [{ "task_id": "sh1", "task_type": "local_bash" },
                      { "task_id": "ag1", "task_type": "local_agent" }] }),
        );
        assert!(bg.list().iter().all(|t| t.running));
    }

    #[test]
    fn run_ids_reject_late_frames_and_reset_only_newer_runs() {
        let (bg, _stops) = Background::new();
        let started = |run: &str| {
            json!({ "type": "system", "subtype": "task_started", "task_id": "a1",
                "run_id": run, "description": "Implement it", "task_type": "local_agent" })
        };
        let ended = |run: &str| {
            json!({ "type": "system", "subtype": "task_notification", "task_id": "a1",
                "run_id": run, "status": "completed" })
        };
        bg.message(&started("run_2"));
        bg.message(&ended("run_2"));
        {
            let mut state = bg.state.lock().unwrap();
            state.tasks[0].info.started_ms = 1;
            state.tasks[0].info.output = "old output".into();
        }
        // Every kind of edge frame from an older run is late.
        bg.message(&started("run_1"));
        bg.message(
            &json!({ "type": "system", "subtype": "task_updated", "task_id": "a1",
            "run_id": "run_1", "patch": { "status": "failed" } }),
        );
        bg.message(
            &json!({ "type": "system", "subtype": "task_notification", "task_id": "a1",
            "run_id": "run_1", "status": "failed", "summary": "stale" }),
        );
        bg.message(
            &json!({ "type": "system", "subtype": "background_tasks_changed",
            "tasks": [{ "task_id": "a1", "run_id": "run_1", "start_time": 2,
                        "task_type": "local_agent" }] }),
        );
        let t = &bg.list()[0];
        assert!(!t.running && t.status == "completed");
        assert_eq!(t.started_ms, 1);
        assert_eq!(bg.output("a1").as_deref(), Some("old output"));

        // A newer run revives the same task and starts output/time afresh.
        bg.message(&started("run_3"));
        let t = &bg.list()[0];
        assert!(t.running && t.status.is_empty());
        assert_eq!(bg.output("a1").as_deref(), Some(""));
        assert!(t.started_ms > 1);
        assert_eq!(
            bg.state.lock().unwrap().tasks[0].run_id.as_deref(),
            Some("run_3")
        );
        // An equal run applies normally.
        bg.message(&ended("run_3"));
        assert!(!bg.list()[0].running);
        bg.message(
            &json!({ "type": "system", "subtype": "task_updated", "task_id": "a1",
            "run_id": "run_3", "patch": { "status": "failed" } }),
        );
        assert_eq!(bg.list()[0].status, "completed");
        // No id retains the legacy resume behaviour and the known run id.
        bg.message(
            &json!({ "type": "system", "subtype": "task_started", "task_id": "a1",
            "description": "Implement it", "task_type": "local_agent" }),
        );
        assert!(bg.list()[0].running);
        assert_eq!(
            bg.state.lock().unwrap().tasks[0].run_id.as_deref(),
            Some("run_3")
        );
    }

    #[test]
    fn same_run_notification_still_merges_after_the_ending_patch() {
        let dir = std::env::temp_dir().join(format!(
            "agentex-bg-notification-{}-{}",
            std::process::id(),
            crate::session::new_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a1.output");
        std::fs::write(&file, "final output\n").unwrap();
        let (bg, _stops) = Background::new();
        bg.message(
            &json!({ "type": "system", "subtype": "task_started", "task_id": "a1",
                "run_id": "r", "task_type": "local_bash" }),
        );
        bg.message(
            &json!({ "type": "system", "subtype": "task_updated", "task_id": "a1",
                "run_id": "r", "patch": { "status": "completed" } }),
        );
        bg.message(&json!({ "type": "system", "subtype": "task_notification",
            "task_id": "a1", "run_id": "r", "status": "completed",
            "output_file": file, "summary": "Installed everything" }));

        let state = bg.state.lock().unwrap();
        let task = &state.tasks[0];
        assert_eq!(
            task.output_file.as_deref(),
            Some(dir.join("a1.output").as_path())
        );
        assert_eq!(task.info.output, "final output\n");
        assert_eq!(task.info.title, "Installed everything");
        assert_eq!(task.info.status, "completed");
        assert!(!task.info.running);
        drop(state);

        // Non-reviving patches are harmless, but neither a status patch nor a
        // list entry may put this already-ended run back into Running.
        bg.message(
            &json!({ "type": "system", "subtype": "task_updated", "task_id": "a1",
                "run_id": "r", "patch": { "warning": "output was truncated" } }),
        );
        bg.message(
            &json!({ "type": "system", "subtype": "task_updated", "task_id": "a1",
                "run_id": "r", "patch": { "status": "running" } }),
        );
        bg.message(
            &json!({ "type": "system", "subtype": "background_tasks_changed",
                "tasks": [{ "task_id": "a1", "run_id": "r" }] }),
        );
        assert!(!bg.list()[0].running);
        assert_eq!(bg.list()[0].status, "completed");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn task_start_consumes_calls_and_evicts_only_the_oldest() {
        let (bg, _stops) = Background::new();
        for n in 0..KEEP_CALLS {
            bg.note_call(
                &format!("call_{n}"),
                "Bash",
                &json!({ "command": format!("echo {n}") }),
                None,
            );
        }
        bg.note_call("newest", "Bash", &json!({ "command": "echo new" }), None);
        {
            let state = bg.state.lock().unwrap();
            assert_eq!(state.commands.len(), KEEP_CALLS);
            assert!(!state.commands.contains_key("call_0"));
            assert_eq!(
                state.commands.get("call_1").map(String::as_str),
                Some("echo 1")
            );
            assert_eq!(
                state.commands.get("newest").map(String::as_str),
                Some("echo new")
            );
        }
        bg.message(
            &json!({ "type": "system", "subtype": "task_started", "task_id": "b1",
            "tool_use_id": "newest", "task_type": "local_bash" }),
        );
        assert_eq!(bg.list()[0].command, "echo new");
        assert!(!bg.state.lock().unwrap().commands.contains_key("newest"));

        // A stale start cannot consume metadata needed by the current run.
        bg.message(
            &json!({ "type": "system", "subtype": "task_started", "task_id": "b1",
            "run_id": "run_2", "task_type": "local_bash" }),
        );
        bg.note_call(
            "stale_call",
            "Bash",
            &json!({ "command": "echo current" }),
            None,
        );
        bg.message(
            &json!({ "type": "system", "subtype": "task_started", "task_id": "b1",
            "run_id": "run_1", "tool_use_id": "stale_call", "task_type": "local_bash" }),
        );
        assert!(bg.state.lock().unwrap().commands.contains_key("stale_call"));
        bg.message(
            &json!({ "type": "system", "subtype": "task_started", "task_id": "b1",
            "run_id": "run_2", "tool_use_id": "stale_call", "task_type": "local_bash" }),
        );
        assert_eq!(bg.list()[0].command, "echo current");

        // An equal-run start is rejected after the run ends too, before it can
        // consume a call map entry belonging to a future run.
        bg.message(&json!({ "type": "system", "subtype": "task_notification",
            "task_id": "b1", "run_id": "run_2", "status": "completed" }));
        bg.note_call(
            "same_run_call",
            "Bash",
            &json!({ "command": "echo future" }),
            None,
        );
        bg.message(
            &json!({ "type": "system", "subtype": "task_started", "task_id": "b1",
            "run_id": "run_2", "tool_use_id": "same_run_call", "task_type": "local_bash" }),
        );
        assert!(!bg.list()[0].running);
        assert!(
            bg.state
                .lock()
                .unwrap()
                .commands
                .contains_key("same_run_call")
        );
    }

    #[test]
    fn a_resumed_agent_runs_again() {
        let (bg, _stops) = Background::new();
        let started = |id: &str| {
            json!({ "type": "system", "subtype": "task_started", "task_id": id,
            "description": "Implement it", "task_type": "local_agent" })
        };
        let end = |id: &str| {
            json!({ "type": "system", "subtype": "task_notification", "task_id": id,
            "status": "completed" })
        };
        // The same task id starts again.
        bg.message(&started("a1"));
        bg.message(&end("a1"));
        assert!(!bg.list()[0].running && bg.list()[0].status == "completed");
        bg.message(&started("a1"));
        let t = &bg.list()[0];
        assert!(t.running && t.status.is_empty());
        // Or a patch says it runs.
        bg.message(&end("a1"));
        bg.message(
            &json!({ "type": "system", "subtype": "task_updated", "task_id": "a1",
            "patch": { "status": "running" } }),
        );
        assert!(bg.list()[0].running && bg.list()[0].status.is_empty());
        // Or the list of running tasks has it.
        bg.message(&end("a1"));
        bg.message(
            &json!({ "type": "system", "subtype": "background_tasks_changed",
            "tasks": [{ "task_id": "a1", "task_type": "local_agent" }] }),
        );
        assert!(bg.list()[0].running && bg.list()[0].status.is_empty());
        assert!(bg.running());
    }

    #[test]
    fn an_ended_shells_output_comes_from_its_file_even_if_it_was_late() {
        let dir = std::env::temp_dir().join(format!(
            "agentex-bg-output-{}-{}",
            std::process::id(),
            crate::session::new_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("b1.output");
        let (bg, _stops) = Background::new();
        bg.message(
            &json!({ "type": "system", "subtype": "task_started", "task_id": "b1",
            "description": "install", "task_type": "local_bash",
            "output_file": file.to_str().unwrap() }),
        );
        // It ends before the file has what it printed, and the notification
        // names no file.
        bg.message(
            &json!({ "type": "system", "subtype": "task_updated", "task_id": "b1",
            "patch": { "status": "completed" } }),
        );
        bg.message(&json!({ "type": "system", "subtype": "task_notification",
            "task_id": "b1", "status": "completed" }));
        assert_eq!(bg.output("b1").as_deref(), Some(""), "nothing printed");
        std::fs::write(&file, "installed 3 packages\n").unwrap();
        assert_eq!(bg.output("b1").as_deref(), Some("installed 3 packages\n"));
        // Read, it is kept.
        std::fs::remove_file(&file).unwrap();
        assert_eq!(bg.output("b1").as_deref(), Some("installed 3 packages\n"));
        assert_eq!(bg.output("nope"), None);
        // A notification that does name the file reads it at the end.
        std::fs::write(&file, "done\n").unwrap();
        bg.message(
            &json!({ "type": "system", "subtype": "task_started", "task_id": "b2",
            "task_type": "local_bash" }),
        );
        bg.message(&json!({ "type": "system", "subtype": "task_notification",
            "task_id": "b2", "status": "completed", "output_file": file.to_str().unwrap() }));
        assert_eq!(bg.output("b2").as_deref(), Some("done\n"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn task_messages_fill_the_background_list() {
        let (bg, mut stops) = Background::new();
        let started = json!({ "type": "system", "subtype": "task_started", "task_id": "b1",
            "tool_use_id": "t1", "description": "run tests", "task_type": "local_bash" });
        assert!(bg.message(&started));
        assert!(bg.message(
            &json!({ "type": "system", "subtype": "background_tasks_changed",
            "tasks": [{ "task_id": "b1", "task_type": "local_bash", "description": "run tests",
                        "start_time": 5000 }] })
        ));
        assert!(bg.message(
            &json!({ "type": "system", "subtype": "task_started", "task_id": "a1",
            "description": "review", "task_type": "local_agent" })
        ));
        let list = bg.list();
        let shell = list.iter().find(|t| t.id == "b1").unwrap();
        assert_eq!(shell.kind, TaskKind::Shell);
        assert_eq!(shell.title, "run tests");
        assert_eq!(shell.started_ms, 5000);
        assert!(shell.running && shell.status.is_empty());
        assert_eq!(
            list.iter().find(|t| t.id == "a1").unwrap().kind,
            TaskKind::Agent
        );

        // Stop goes to the session, for running tasks only.
        assert!(bg.stop("b1"));
        assert_eq!(stops.0.try_recv().unwrap(), "b1");
        assert!(!bg.stop("missing"));

        // It ends: the patch, the notification with its output file, and the
        // list of those still running, which no longer has it.
        let file = std::env::temp_dir().join(format!("agentex-bg-{}.out", std::process::id()));
        std::fs::write(&file, "line 1\nline 2\n").unwrap();
        assert!(bg.message(
            &json!({ "type": "system", "subtype": "task_updated", "task_id": "b1",
            "patch": { "status": "killed", "end_time": 9 } })
        ));
        assert!(
            bg.message(&json!({ "type": "system", "subtype": "task_notification",
            "task_id": "b1", "status": "stopped", "output_file": file }))
        );
        assert!(bg.message(
            &json!({ "type": "system", "subtype": "background_tasks_changed",
            "tasks": [{ "task_id": "a1", "task_type": "local_agent" }] })
        ));
        let list = bg.list();
        let shell = list.iter().find(|t| t.id == "b1").unwrap();
        assert!(!shell.running);
        assert_eq!(shell.status, "stopped");
        assert!(shell.output.is_empty());
        assert_eq!(bg.output("b1").unwrap(), "line 1\nline 2\n");
        assert!(list.iter().find(|t| t.id == "a1").unwrap().running);
        assert!(!bg.stop("b1"));
        // One that vanished from the list without a word ended.
        bg.message(
            &json!({ "type": "system", "subtype": "background_tasks_changed", "tasks": [] }),
        );
        let list = bg.list();
        let agent = list.iter().find(|t| t.id == "a1").unwrap();
        assert!(!agent.running && agent.status == "ended");
        let _ = std::fs::remove_file(file);
        // Other messages are not its.
        assert!(!bg.message(&json!({ "type": "system", "subtype": "init" })));
        bg.clear();
        assert!(bg.list().is_empty());
    }

    #[test]
    fn task_kinds() {
        assert_eq!(task_kind("local_bash"), TaskKind::Shell);
        assert_eq!(task_kind("local_agent"), TaskKind::Agent);
        assert_eq!(task_kind("local_workflow"), TaskKind::Workflow);
        assert_eq!(task_kind(""), TaskKind::Agent);
    }

    #[test]
    fn only_a_top_level_turn_start_opens_a_turn() {
        for m in [
            json!({ "type": "assistant", "parent_tool_use_id": null }),
            json!({ "type": "stream_event" }),
            json!({ "type": "system", "subtype": "init" }),
        ] {
            assert!(Agent::opens_turn(&m), "{m}");
        }
        for m in [
            json!({ "type": "system", "subtype": "task_notification" }),
            json!({ "type": "system", "subtype": "background_tasks_changed" }),
            json!({ "type": "rate_limit_event" }),
            json!({ "type": "control_response" }),
            json!({ "type": "control_request", "request": { "subtype": "can_use_tool" } }),
            json!({ "type": "user", "message": { "content": [] } }),
            json!({ "type": "result" }),
            json!({ "type": "assistant", "parent_tool_use_id": "toolu_1" }),
        ] {
            assert!(!Agent::opens_turn(&m), "{m}");
        }
    }

    #[test]
    fn the_session_stays_busy_while_tasks_run_or_just_ended() {
        let (bg, _stops) = Background::new();
        assert!(!bg.busy() && !bg.running());
        bg.message(
            &json!({ "type": "system", "subtype": "task_started", "task_id": "b1",
            "description": "x", "task_type": "local_bash" }),
        );
        assert!(bg.busy() && bg.running());
        // It ends: the turn that tells the model is still to come.
        bg.message(&json!({ "type": "system", "subtype": "task_notification",
            "task_id": "b1", "status": "completed" }));
        assert!(!bg.running());
        assert!(bg.busy());
        bg.told();
        assert!(!bg.busy());
        // One the user stopped starts no turn.
        bg.message(
            &json!({ "type": "system", "subtype": "task_started", "task_id": "b2",
            "task_type": "local_bash" }),
        );
        bg.message(&json!({ "type": "system", "subtype": "task_notification",
            "task_id": "b2", "status": "stopped" }));
        assert!(!bg.busy());
    }

    #[test]
    fn old_ended_tasks_are_forgotten_and_nameless_news_ignored() {
        let (bg, _stops) = Background::new();
        for i in 0..30 {
            let id = format!("t{i}");
            bg.message(
                &json!({ "type": "system", "subtype": "task_started", "task_id": id,
                "task_type": "local_bash" }),
            );
            bg.message(
                &json!({ "type": "system", "subtype": "task_updated", "task_id": id,
                "patch": { "status": "completed" } }),
            );
        }
        bg.message(
            &json!({ "type": "system", "subtype": "task_started", "task_id": "live",
            "task_type": "local_bash" }),
        );
        let list = bg.list();
        assert_eq!(list.len(), KEEP_ENDED + 1);
        assert!(list.iter().any(|t| t.id == "live" && t.running));
        assert!(list.iter().any(|t| t.id == "t29"));
        assert!(!list.iter().any(|t| t.id == "t0"));
        // News without a task id is consumed and changes nothing.
        assert!(bg.message(&json!({ "type": "system", "subtype": "task_started" })));
        assert!(bg.message(
            &json!({ "type": "system", "subtype": "background_tasks_changed",
            "tasks": [{ "description": "no id" }] })
        ));
        assert_eq!(bg.list().len(), KEEP_ENDED + 1);
    }

    /// Runs a task tool call and its result.
    fn task_call(
        t: &mut TaskTodos,
        todos: &mut Vec<Todo>,
        name: &str,
        input: Value,
        content: &str,
        structured: Value,
    ) -> bool {
        t.call("u", name, &input);
        t.result(todos, "u", content, false, &structured)
    }

    #[test]
    fn task_tools_keep_the_todo_card() {
        let mut t = TaskTodos::default();
        let mut todos = Vec::new();
        let create = |t: &mut TaskTodos, todos: &mut Vec<Todo>, subject: &str, id: &str| {
            task_call(
                t,
                todos,
                "TaskCreate",
                json!({ "subject": subject, "description": "d" }),
                &format!("Task #{id} created successfully: {subject}"),
                json!({ "task": { "id": id, "subject": subject } }),
            )
        };
        assert!(create(&mut t, &mut todos, "Write code", "1"));
        assert!(create(&mut t, &mut todos, "Test it", "2"));
        let state = |todos: &[Todo]| {
            todos
                .iter()
                .map(|t| format!("{}:{}", t.content, t.status))
                .collect::<Vec<_>>()
        };
        assert_eq!(state(&todos), ["Write code:pending", "Test it:pending"]);

        let update = |t: &mut TaskTodos, todos: &mut Vec<Todo>, input: Value| {
            task_call(t, todos, "TaskUpdate", input, "Updated task", json!({}))
        };
        assert!(update(
            &mut t,
            &mut todos,
            json!({ "taskId": "1", "status": "in_progress" })
        ));
        assert_eq!(state(&todos)[0], "Write code:in_progress");
        assert!(update(
            &mut t,
            &mut todos,
            json!({ "taskId": "1", "status": "completed",
            "subject": "Write the code" })
        ));
        assert_eq!(state(&todos)[0], "Write the code:completed");
        // Owner and blocks change nothing the card shows, but are not errors.
        assert!(update(
            &mut t,
            &mut todos,
            json!({ "taskId": "2", "addBlockedBy": ["1"] })
        ));
        assert_eq!(state(&todos)[1], "Test it:pending");
        // An unknown id changes nothing.
        assert!(!update(
            &mut t,
            &mut todos,
            json!({ "taskId": "9", "status": "completed" })
        ));

        // Deleting removes it; the id after it still finds its todo.
        assert!(create(&mut t, &mut todos, "Ship", "3"));
        assert!(update(
            &mut t,
            &mut todos,
            json!({ "taskId": "2", "status": "deleted" })
        ));
        assert_eq!(state(&todos), ["Write the code:completed", "Ship:pending"]);
        assert!(update(
            &mut t,
            &mut todos,
            json!({ "taskId": "3", "status": "in_progress" })
        ));
        assert_eq!(state(&todos)[1], "Ship:in_progress");

        // The id also comes from the text when the structured result is gone.
        assert!(task_call(
            &mut t,
            &mut todos,
            "TaskCreate",
            json!({ "subject": "Docs" }),
            "Task #12 created successfully: Docs",
            Value::Null,
        ));
        assert!(update(
            &mut t,
            &mut todos,
            json!({ "taskId": "12", "status": "completed" })
        ));
        assert_eq!(state(&todos)[2], "Docs:completed");

        // TaskList is the whole truth.
        assert!(task_call(
            &mut t,
            &mut todos,
            "TaskList",
            json!({}),
            "#5 [pending] Only one",
            json!({ "tasks": [{ "id": "5", "subject": "Only one", "status": "pending" }] }),
        ));
        assert_eq!(state(&todos), ["Only one:pending"]);
        assert!(update(
            &mut t,
            &mut todos,
            json!({ "taskId": "5", "status": "completed" })
        ));
        assert_eq!(state(&todos), ["Only one:completed"]);
    }

    #[test]
    fn failed_or_foreign_task_calls_change_nothing() {
        let mut t = TaskTodos::default();
        let mut todos = Vec::new();
        t.call("c", "TaskCreate", &json!({ "subject": "x" }));
        assert!(!t.result(&mut todos, "c", "no", true, &Value::Null));
        // No call was remembered for it.
        assert!(!t.result(&mut todos, "c", "Task #1 created", false, &Value::Null));
        t.call("b", "Bash", &json!({}));
        assert!(!t.result(&mut todos, "b", "", false, &Value::Null));
        assert!(todos.is_empty());
    }

    #[test]
    fn a_reopened_session_waits_for_a_task_list_before_updates() {
        let mut t = TaskTodos::default();
        let todo = |c: &str| Todo {
            content: c.into(),
            status: "pending".into(),
        };
        // The saved todos have no ids: an update could hit the wrong one.
        let mut todos = vec![todo("a"), todo("b")];
        let update = json!({ "taskId": "2", "status": "completed" });
        assert!(!task_call(
            &mut t,
            &mut todos,
            "TaskUpdate",
            update.clone(),
            "",
            json!({})
        ));
        assert_eq!(todos[1].status, "pending");
        // New ones are known, and so is everything after a TaskList.
        assert!(task_call(
            &mut t,
            &mut todos,
            "TaskCreate",
            json!({ "subject": "c" }),
            "Task #7 created",
            Value::Null,
        ));
        assert!(task_call(
            &mut t,
            &mut todos,
            "TaskUpdate",
            json!({ "taskId": "7", "status": "completed" }),
            "",
            json!({}),
        ));
        assert_eq!(todos[2].status, "completed");
        assert!(task_call(
            &mut t,
            &mut todos,
            "TaskList",
            json!({}),
            "",
            json!({ "tasks": [{ "id": "2", "subject": "b", "status": "pending" }] }),
        ));
        assert!(task_call(
            &mut t,
            &mut todos,
            "TaskUpdate",
            update,
            "",
            json!({})
        ));
        assert_eq!(todos[0].status, "completed");
    }

    #[test]
    fn waiters_wake_when_the_busy_state_changes() {
        let (bg, _stops) = Background::new();
        let mut rx = bg.watch();
        assert!(!rx.has_changed().unwrap());
        bg.message(
            &json!({ "type": "system", "subtype": "task_started", "task_id": "b1",
            "task_type": "local_bash" }),
        );
        assert!(rx.has_changed().unwrap());
        rx.borrow_and_update();
        // Ended with no turn to follow, and gone from the list: all changes.
        bg.message(&json!({ "type": "system", "subtype": "task_notification",
            "task_id": "b1", "status": "stopped" }));
        assert!(rx.has_changed().unwrap());
        rx.borrow_and_update();
        bg.message(&json!({ "type": "system", "subtype": "task_notification",
            "task_id": "b2", "status": "completed" }));
        rx.borrow_and_update();
        bg.told();
        assert!(rx.has_changed().unwrap());
        rx.borrow_and_update();
        // Told again: nothing changed.
        bg.told();
        assert!(!rx.has_changed().unwrap());
        // The process is gone.
        bg.clear();
        assert!(rx.has_changed().unwrap());
    }

    #[test]
    fn a_task_that_completes_waits_for_its_turn_from_the_patch_on() {
        let (bg, _stops) = Background::new();
        bg.message(&json!({ "type": "system", "subtype": "task_started",
            "task_id": "b1", "task_type": "local_bash" }));
        // Claude Code sends the patch before the notification: busy must
        // not turn false in between.
        bg.message(
            &json!({ "type": "system", "subtype": "task_updated", "task_id": "b1",
            "patch": { "status": "completed" } }),
        );
        assert!(!bg.running());
        assert!(bg.busy());
        bg.told();
        assert!(!bg.busy());
        // A stop waits for no turn.
        bg.message(&json!({ "type": "system", "subtype": "task_started",
            "task_id": "b2", "task_type": "local_bash" }));
        bg.message(
            &json!({ "type": "system", "subtype": "task_updated", "task_id": "b2",
            "patch": { "status": "killed" } }),
        );
        assert!(!bg.busy());
    }
}
