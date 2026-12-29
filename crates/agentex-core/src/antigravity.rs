//! The Antigravity engine: a session that runs on the user's Google (Gemini)
//! subscription through the official Antigravity CLI, `agy`, unmodified.
//!
//! agentex never reads, stores or sends Google credentials: the CLI owns the
//! login (`agy login`, the user's default profile) and runs the agent loop
//! and its own tools. agentex talks to it over stdin/stdout in the Agent
//! Client Protocol (`agy acp`, see [`crate::acp`]) and turns its
//! `session/update` notifications into [`AgentEvent`]s, so the UIs show it
//! like any other session.
//!
//! One `agy acp` process serves a session and is kept between turns. The
//! model, effort and mode are switched on it live; a saved session is
//! reopened with `session/load`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::acp::{self, Incoming};
use crate::agent::{Agent, AgentEvent, Decision, Mode};
use crate::claude_code::{Model, append};
use crate::image::ImageSource;
use crate::mcp::ServerConfig;
use crate::message::{Block, Message, Role, Usage};
use crate::tools::Todo;
use crate::usage::{Span, Window, when};

/// The models offered for the engine until the user picks others in
/// Settings: `default` leaves Antigravity's own choice.
pub const MODELS: [&str; 4] = [
    "default",
    "gemini-4-neon",
    "gemini-4-carbon",
    "gemini-4-hydrogen",
];

/// The thinking levels `agy` takes (its `thought_level`), lowest first.
pub const EFFORTS: [&str; 4] = ["low", "medium", "high", "xhigh"];

/// How long starting a session may take: a `session/load` replays the
/// whole conversation first.
const START_TIMEOUT: Duration = Duration::from_secs(120);

/// How long a switch of model, effort or mode may take.
const CONFIG_TIMEOUT: Duration = Duration::from_secs(30);

const SIGN_IN_HINT: &str = "Sign in to Antigravity in Settings › Providers, or run `agy login`.";

const INSTALL_HINT: &str =
    "Install the Antigravity CLI (https://antigravity.google) and sign in with `agy login`.";

/// The executable a provider's `base_url` names: `agy` when empty.
pub fn program(base_url: &str) -> &str {
    match base_url.trim() {
        "" => "agy",
        p => p,
    }
}

/// Whether Antigravity is installed and signed in, for Settings.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    /// `agy --version`; `None` when it could not be run.
    pub version: Option<String>,
    pub logged_in: bool,
    /// The Google account, as `agy login --status` shows it.
    pub account: Option<String>,
    /// The account's limits (`agy usage --json`).
    pub limits: Vec<Window>,
    /// Why the status is unknown.
    pub error: Option<String>,
}

impl Status {
    /// One line for the user.
    pub fn summary(&self) -> String {
        let Some(version) = &self.version else {
            return format!(
                "Antigravity not found{}. {INSTALL_HINT}",
                self.error
                    .as_deref()
                    .map(|e| format!(" ({e})"))
                    .unwrap_or_default()
            );
        };
        if !self.logged_in {
            return format!(
                "Antigravity {version}: not signed in. Sign in to use your subscription."
            );
        }
        let mut s = format!("Antigravity {version}: signed in");
        if let Some(a) = &self.account {
            s.push_str(&format!(" as {a}"));
        }
        s.push('.');
        s
    }
}

/// The account in `agy login --status`'s `Signed in as <account> (Google
/// OAuth).`.
fn parse_account(out: &str) -> Option<String> {
    let rest = out
        .lines()
        .find_map(|l| l.trim().strip_prefix("Signed in as "))?;
    let account = rest
        .split(" (")
        .next()
        .unwrap_or(rest)
        .trim_end_matches('.')
        .trim();
    (!account.is_empty()).then(|| account.to_string())
}

/// The limits in `agy usage --json`, which says what remains of each.
fn parse_usage(json: &Value) -> Vec<Window> {
    let mut windows = Vec::new();
    for group in json["command"]["data"]["groups"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let name = group["name"].as_str().filter(|n| !n.is_empty());
        for b in group["buckets"].as_array().into_iter().flatten() {
            let Some(remaining) = b["remaining_fraction"].as_f64() else {
                continue;
            };
            let span = match b["window"].as_str() {
                Some("5h") => Span::FiveHour,
                Some("weekly") => Span::Weekly,
                other => Span::Other(other.unwrap_or("usage").to_string()),
            };
            let used = (1. - remaining) * 100.;
            windows.push(Window::new(name, span, used, when(&b["reset_time"])));
        }
    }
    windows
}

/// The account's limits (`agy usage`); `None` when nobody is signed in.
pub(crate) async fn usage(program: &str) -> Result<Option<Vec<Window>>> {
    let (signed_in, out, err) = run_cli(program, &["login", "--status"]).await?;
    if !signed_in {
        // Another failure says nothing of the login.
        let said = format!("{out}\n{err}");
        if said.to_lowercase().contains("not signed in") {
            return Ok(None);
        }
        return Err(anyhow!("`agy login --status` failed: {}", said.trim()));
    }
    read_usage(program).await.map(Some)
}

async fn read_usage(program: &str) -> Result<Vec<Window>> {
    let (ok, out, err) = run_cli(program, &["usage", "--json"]).await?;
    if !ok {
        return Err(anyhow!("`agy usage` failed: {err}"));
    }
    let json = serde_json::from_str(&out).context("unreadable `agy usage`")?;
    Ok(parse_usage(&json))
}

/// Runs `program args` with a timeout: whether it succeeded, and its stdout
/// and stderr.
async fn run_cli(program: &str, args: &[&str]) -> Result<(bool, String, String)> {
    // In a process group of its own: what it started ends with it.
    let mut child = acp::ProviderChild::spawn(
        tokio::process::Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    )?;
    let mut stdout = child.0.stdout.take().context("no stdout")?;
    let mut stderr = child.0.stderr.take().context("no stderr")?;
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let done = async {
        tokio::try_join!(stdout.read_to_end(&mut out), stderr.read_to_end(&mut err))?;
        child.0.wait().await
    };
    let status = tokio::time::timeout(Duration::from_secs(20), done)
        .await
        .context("timed out")??;
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).trim().to_string();
    Ok((status.success(), text(&out), text(&err)))
}

/// Asks the `agy` at `base_url` whether it is installed and signed in, and
/// what is left of the account's limits. Only the CLI's own reports are
/// read; no credentials.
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
    match run_cli(program, &["login", "--status"]).await {
        Ok((ok, out, _)) => {
            status.logged_in = ok;
            status.account = ok.then(|| parse_account(&out)).flatten();
        }
        Err(e) => status.error = Some(format!("{e:#}")),
    }
    if status.logged_in {
        status.limits = read_usage(program).await.unwrap_or_default();
    }
    status
}

/// Where the models `agy` offers are kept, so the UIs can name them before a
/// session runs.
fn models_path() -> PathBuf {
    crate::config::config_dir().join("antigravity-models.json")
}

/// The models Antigravity offers, with its names for them, as a session or
/// [`list_models`] last saw them.
pub fn models() -> Arc<Vec<Model>> {
    crate::claude_code::models_at(&models_path())
}

/// Antigravity's name for model `id`, when it has told us.
pub fn model_name(id: &str) -> Option<String> {
    models()
        .iter()
        .find(|m| m.value == id)
        .map(|m| m.display_name.clone())
}

/// The models of a session's `model` config option.
fn parse_config_models(options: &Value) -> Vec<Model> {
    options
        .as_array()
        .into_iter()
        .flatten()
        .filter(|o| o["id"] == "model")
        .flat_map(|o| o["options"].as_array().cloned().unwrap_or_default())
        .filter_map(|m| {
            let value = m["value"].as_str()?;
            Some(Model {
                value: value.to_string(),
                display_name: m["name"].as_str().unwrap_or(value).to_string(),
                resolved: None,
                description: m["description"].as_str().map(String::from),
            })
        })
        .collect()
}

/// The models in `agy models`'s `<id>\t<name>` lines, one per model: its
/// ids carry the thinking level (`gemini-4-neon-high`), which agentex sets
/// as the effort.
fn parse_models_list(out: &str) -> Vec<Model> {
    let mut models: Vec<Model> = Vec::new();
    for line in out.lines() {
        let Some((id, name)) = line.split_once('\t') else {
            continue;
        };
        let (id, name) = (id.trim(), name.trim());
        let base = EFFORTS
            .iter()
            .find_map(|e| id.strip_suffix(&format!("-{e}")))
            .unwrap_or(id);
        let name = match name.rfind(" (") {
            Some(at) if base != id => &name[..at],
            _ => name,
        };
        if base.is_empty() || models.iter().any(|m| m.value == base) {
            continue;
        }
        models.push(Model {
            value: base.to_string(),
            display_name: name.to_string(),
            resolved: None,
            description: None,
        });
    }
    models
}

/// Asks `agy models` which models the account offers, and remembers them
/// for [`models`]. Nothing is billed.
pub async fn list_models(base_url: &str) -> Result<Vec<Model>> {
    let program = program(base_url);
    let (ok, out, err) = run_cli(program, &["models"])
        .await
        .with_context(|| format!("could not run `{program} models`. {INSTALL_HINT}"))?;
    let models = parse_models_list(&out);
    if models.is_empty() {
        let why = if ok {
            "listed no models".to_string()
        } else {
            err
        };
        return Err(anyhow!("`{program} models`: {why}. {SIGN_IN_HINT}"));
    }
    crate::claude_code::remember_models_at(&models_path(), &models);
    Ok(models)
}

/// The `mode` id of an agentex mode.
fn mode_id(mode: Mode) -> &'static str {
    match mode {
        Mode::Default | Mode::Bypass => "default",
        Mode::AcceptEdits => "accept-edits",
        Mode::Plan => "plan",
    }
}

/// The agentex mode of an Antigravity mode id; `None` for its own modes
/// agentex has no match for (`auto`).
fn parse_mode(id: &str) -> Option<Mode> {
    Some(match id {
        "default" => Mode::Default,
        "accept-edits" => Mode::AcceptEdits,
        "plan" => Mode::Plan,
        _ => return None,
    })
}

/// The ACP `mcpServers` of agentex's servers. Names keep letters, digits,
/// `-` and `_` (`plugin:kit:db` → `plugin_kit_db`).
pub fn mcp_servers(servers: &BTreeMap<String, ServerConfig>, bridge: Option<&str>) -> Value {
    let list: Vec<Value> = servers
        .iter()
        .map(|(name, s)| {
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
            let env: Vec<Value> = s
                .env
                .iter()
                .map(|(k, v)| json!({ "name": k, "value": v }))
                .collect();
            json!({ "name": name, "command": s.command, "args": s.args, "env": env })
        })
        .chain(bridge.map(|url| {
            json!({ "type": "http", "name": crate::bridge::SERVER, "url": url, "headers": [] })
        }))
        .collect();
    Value::Array(list)
}

/// An Antigravity tool call as agentex's tool of the same job, so
/// transcripts, diffs and the permission checks treat it like agentex's own:
/// `run_command` → `bash`, `edit_file` → `edit`, and so on. Other tools keep
/// their name and input.
pub fn translate(name: &str, input: &Value) -> (String, Value) {
    let s = |k: &str| input[k].clone();
    match name {
        "run_command" => {
            let mut out = json!({ "command": s("CommandLine") });
            if let Some(d) = input["toolSummary"].as_str() {
                out["description"] = json!(d);
            }
            ("bash".into(), out)
        }
        "read_file" => ("read".into(), json!({ "path": s("Path") })),
        "write_file" => (
            "write".into(),
            json!({ "path": s("Path"), "content": s("Content") }),
        ),
        "edit_file" => (
            "edit".into(),
            json!({ "path": s("Path"), "old_string": s("Target"), "new_string": s("Replacement") }),
        ),
        "call_mcp_tool" => {
            let name = crate::mcp::tool_name(
                input["ServerName"].as_str().unwrap_or(""),
                input["ToolName"].as_str().unwrap_or(""),
            );
            let name = crate::bridge::local_name(&name).map_or(name, String::from);
            (name, input["Arguments"].clone())
        }
        other => {
            let name = crate::bridge::local_name(other).unwrap_or(other);
            (name.to_string(), input.clone())
        }
    }
}

/// What a finished tool call returned, as text: its content, else its raw
/// output, else what it changed.
fn tool_result_text(update: &Value) -> String {
    let text = acp::text_of(&update["content"]);
    if !text.is_empty() {
        return text;
    }
    match &update["rawOutput"] {
        Value::String(s) if !s.is_empty() => return s.clone(),
        Value::Object(o) => {
            if let Some(s) = o.get("output").and_then(Value::as_str) {
                return s.to_string();
            }
        }
        _ => {}
    }
    let changed: Vec<&str> = update["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| c["type"] == "diff")
        .filter_map(|c| c["path"].as_str())
        .collect();
    if !changed.is_empty() {
        return format!("Updated {}", changed.join(", "));
    }
    if update["status"] == "failed" {
        "Failed.".into()
    } else {
        "Done.".into()
    }
}

/// The text of a prompt and its images as ACP content blocks.
fn prompt_blocks(text: &str, images: &[ImageSource]) -> Value {
    let mut blocks: Vec<Value> = images
        .iter()
        .map(|i| json!({ "type": "image", "mimeType": i.media_type(), "data": i.base64() }))
        .collect();
    if !text.is_empty() || blocks.is_empty() {
        blocks.push(json!({ "type": "text", "text": text }));
    }
    Value::Array(blocks)
}

/// The current value of config option `id` in a list of them.
fn config_value(options: &Value, id: &str) -> Option<String> {
    options.as_array()?.iter().find(|o| o["id"] == id)?["currentValue"]
        .as_str()
        .map(String::from)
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

/// The answer to a permission request: the option of one of `kinds`, else
/// `cancelled`.
fn choose(options: &Value, kinds: &[&str]) -> Value {
    let id = kinds
        .iter()
        .find_map(|k| options.as_array()?.iter().find(|o| o["kind"] == *k)?["optionId"].as_str());
    match id {
        Some(id) => json!({ "outcome": { "outcome": "selected", "optionId": id } }),
        None => json!({ "outcome": { "outcome": "cancelled" } }),
    }
}

fn allow(options: &Value) -> Value {
    choose(options, &["allow_once", "allow_always"])
}

fn deny(options: &Value) -> Value {
    choose(options, &["reject_once", "reject_always"])
}

/// What the model is told when Antigravity tries to edit in plan mode.
pub const PLAN_REFUSAL: &str = "Refused: the session is in plan mode, which changes nothing. \
     Finish the plan and present it; the user leaves plan mode to carry it out.";

/// The longest a refused call is quoted in [`refusal_reminder`].
const REFUSED_CALL_CHARS: usize = 200;

/// One refused call for [`refusal_reminder`]: what it was, and why it was
/// refused.
fn refusal_line(summary: &str, note: &str) -> String {
    let summary = summary.trim();
    let summary = match summary.char_indices().nth(REFUSED_CALL_CHARS) {
        Some((at, _)) => format!("{}…", &summary[..at]),
        None => summary.to_string(),
    };
    format!("- `{summary}`: {note}")
}

/// How many times in one turn the model is told about refusals and goes on
/// (see [`refusal_reminder`]): far more than a task needs, so only a model
/// that does nothing but retry reaches it.
const MAX_REFUSAL_ROUNDS: usize = 20;

/// What the model is told about calls agentex refused. Antigravity ends the
/// prompt at every refusal, before the model says anything, and tells it
/// only that the user denied the call: this is the prompt that has it go on.
fn refusal_reminder(lines: &[String]) -> String {
    format!(
        "{}\nagentex refused {} of yours, not the user: Antigravity reports every refusal as \
         \"user denied\". Why:\n{}\nDon't retry or work around it. Carry on with the rest \
         of what the user asked. When only what was refused is left, tell the user in a sentence \
         or two what you propose instead, following the note.\n</system-reminder>",
        crate::prompt::REMINDER_TAG,
        if lines.len() == 1 {
            "this call"
        } else {
            "these calls"
        },
        lines.join("\n")
    )
}

/// A running `agy acp` process and its session.
pub struct Engine {
    client: acp::Client,
    /// The ACP session it serves.
    session: String,
    /// The MCP servers it was started with; a change starts it again.
    mcp: BTreeMap<String, ServerConfig>,
    /// The URL of agentex's own MCP server it was started with (see
    /// [`crate::bridge`]).
    bridge: Option<String>,
    /// It runs without the user's own MCP servers: its hold on the data
    /// folder it uses then ([`crate::own_mcp::agy_data_without_servers`]).
    isolated: Option<std::fs::File>,
    /// The mode it runs in now.
    mode: Mode,
    /// Its model and thinking level now.
    model: Option<String>,
    effort: Option<String>,
    /// Its own choice of model, for a session back on `default`.
    own_model: Option<String>,
    /// The last model and level it refused, so it is told once, not every
    /// turn.
    refused: (Option<String>, Option<String>),
    /// The calls agentex refused, by id, with the note for the model: an
    /// ACP reject carries no text, so Antigravity tells the model only that
    /// the user denied it.
    refused_calls: HashMap<String, String>,
    /// The refusals the model hasn't been told about yet (see
    /// [`refusal_reminder`]).
    refusals: Vec<String>,
}

impl Engine {
    /// Starts `agy acp` in `cwd` and opens a session: conversation `resume`
    /// when it can still be loaded, else a new one. Also says whether it
    /// resumed.
    async fn start(
        program: &str,
        cwd: &Path,
        mcp: BTreeMap<String, ServerConfig>,
        bridge: Option<String>,
        data_dir: Option<(PathBuf, std::fs::File)>,
        resume: Option<&str>,
        append_prompt: &str,
    ) -> Result<(Self, bool)> {
        let program = self::program(program);
        let mut args = vec!["acp"];
        let (data_dir, isolated) = data_dir.unzip();
        let data_dir = data_dir.map(|d| d.to_string_lossy().into_owned());
        args.extend(data_dir.iter().flat_map(|d| ["--gemini-dir", d]));
        let mut client = acp::Client::spawn(program, &args, cwd, "Antigravity")
            .with_context(|| INSTALL_HINT.to_string())?;
        client.initialize(START_TIMEOUT).await?;
        let mut params = json!({
            "cwd": cwd,
            "mcpServers": mcp_servers(&mcp, bridge.as_deref()),
            "_meta": { "antigravity": { "systemPrompt": { "append": append_prompt } } },
        });
        let mut resumed = false;
        let mut opened = None;
        if let Some(id) = resume {
            params["sessionId"] = json!(id);
            // A conversation that is gone (cleaned up, another machine)
            // starts afresh: the chat's history goes with the first prompt.
            if let Ok(r) = client
                .call("session/load", params.clone(), START_TIMEOUT)
                .await
            {
                opened = Some((id.to_string(), r));
                resumed = true;
            }
            params.as_object_mut().map(|p| p.remove("sessionId"));
        }
        let (session, r) = match opened {
            Some(o) => o,
            None => {
                let r = client
                    .call("session/new", params, START_TIMEOUT)
                    .await
                    .map_err(signed_in)?;
                let id = r["sessionId"]
                    .as_str()
                    .context("Antigravity opened no session")?
                    .to_string();
                (id, r)
            }
        };
        let options = &r["configOptions"];
        crate::claude_code::remember_models_at(&models_path(), &parse_config_models(options));
        let model = config_value(options, "model");
        let engine = Self {
            client,
            session,
            mcp,
            bridge,
            isolated,
            mode: config_value(options, "mode")
                .as_deref()
                .and_then(parse_mode)
                .unwrap_or(Mode::Default),
            own_model: model.clone(),
            model,
            effort: config_value(options, "thought_level"),
            refused: (None, None),
            refused_calls: HashMap::new(),
            refusals: Vec::new(),
        };
        Ok((engine, resumed))
    }

    /// Sets config option `id` to `value`; the options it answers with.
    async fn set_option(&mut self, id: &str, value: &str) -> Result<Value> {
        let r = self
            .client
            .call(
                "session/set_config_option",
                json!({ "sessionId": self.session, "configId": id, "value": value }),
                CONFIG_TIMEOUT,
            )
            .await?;
        Ok(r["configOptions"].clone())
    }

    /// Notes the model and level a switch left it on.
    fn take_options(&mut self, options: &Value) {
        if let Some(m) = config_value(options, "model") {
            self.model = Some(m);
        }
        if let Some(e) = config_value(options, "thought_level") {
            self.effort = Some(e);
        }
    }
}

/// An error that means the user is not signed in, with how to sign in.
fn signed_in(e: anyhow::Error) -> anyhow::Error {
    let auth = e
        .downcast_ref::<acp::RpcError>()
        .is_some_and(|r| r.code == acp::AUTH_REQUIRED || r.message.contains("uthenticat"));
    if auth {
        anyhow!("Antigravity is not signed in. {SIGN_IN_HINT}")
    } else {
        e
    }
}

/// What a turn keeps track of.
#[derive(Default)]
struct TurnState {
    /// The tool calls shown, and the ones that finished.
    called: HashSet<String>,
    finished: HashSet<String>,
}

impl Agent {
    /// Runs one turn on Antigravity; see [`Agent::run_turn`].
    pub(crate) async fn run_antigravity(
        &mut self,
        text: String,
        images: Vec<ImageSource>,
        tx: &mpsc::UnboundedSender<AgentEvent>,
        cancel: &CancellationToken,
    ) -> bool {
        self.antigravity(&text, &images, true, tx, cancel).await
    }

    /// Runs Antigravity's `/compact [instructions]`.
    pub async fn compact_antigravity(
        &mut self,
        instructions: Option<&str>,
        tx: &mpsc::UnboundedSender<AgentEvent>,
        cancel: &CancellationToken,
    ) -> bool {
        let text = match instructions.map(str::trim) {
            Some(i) if !i.is_empty() => format!("/compact {i}"),
            _ => "/compact".to_string(),
        };
        let ok = self.antigravity(&text, &[], false, tx, cancel).await;
        self.retell_reminders();
        ok
    }

    /// Sends `text` as a turn; `record` puts it in the history (not for
    /// slash commands). As with Claude Code, agentex runs the project's
    /// checks when a turn changed files.
    async fn antigravity(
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
            let mut result = self.agy_turn(text, images, record, tx, cancel).await;
            while let (Ok(true), Some(c)) = (&result, &mut checks) {
                let Some(feedback) = self.run_checks(c, tx, cancel).await else {
                    break;
                };
                result = self.agy_turn(&feedback, &[], true, tx, cancel).await;
            }
            result
        })
        .await
        {
            Some(result) => result,
            None => self.force_stop_agy().await,
        };
        let ok = match result {
            Ok(ok) => ok,
            Err(e) => {
                let _ = tx.send(AgentEvent::Error(format!("{e:#}")));
                // A process that failed is started again next turn.
                self.agy = None;
                false
            }
        };
        if let Err(e) = self.save() {
            let _ = tx.send(AgentEvent::Error(format!("could not save session: {e:#}")));
        }
        let _ = tx.send(AgentEvent::TurnEnded);
        ok && !cancel.is_cancelled()
    }

    async fn force_stop_agy(&mut self) -> Result<bool> {
        if let Some(mut engine) = self.agy.take() {
            engine.client.terminate().await?;
        }
        Ok(false)
    }

    /// The mode Antigravity runs in for the session's: the same, except
    /// that Full access runs as `default`, and so does Accept edits in the
    /// project's local chat, so every edit and command comes to
    /// [`Self::agy_permission`], which answers as the session's own mode
    /// would.
    pub(crate) fn agy_mode(&self) -> Mode {
        match self.mode {
            Mode::Bypass => Mode::Default,
            Mode::AcceptEdits if self.local_read_only() => Mode::Default,
            mode => mode,
        }
    }

    /// [`translate`], with agentex's servers under their own names
    /// ([`crate::own_mcp::agy_managed_name`]).
    fn agy_call(&self, raw: &str, input: &Value) -> (String, Value) {
        if let Some(shown) = input["ServerName"].as_str() {
            let name =
                crate::own_mcp::agy_managed_name(shown, &self.managed_mcp(), &self.own_mcp_servers);
            if name != shown {
                let mut input = input.clone();
                input["ServerName"] = json!(name);
                return translate(raw, &input);
            }
        }
        translate(raw, input)
    }

    /// agentex's MCP servers, the ones Antigravity gets.
    fn agy_mcp(&self) -> BTreeMap<String, ServerConfig> {
        self.mcp
            .as_ref()
            .map(|m| m.configs().clone())
            .unwrap_or_default()
    }

    /// Starts the process if needed (or again, if it ended or the MCP
    /// servers changed), then puts it on the session's model, effort and
    /// mode.
    async fn agy_engine(&mut self, tx: &mpsc::UnboundedSender<AgentEvent>) -> Result<()> {
        self.sync_mode();
        let mcp = self.agy_mcp();
        let bridge = self.bridge_url();
        // Before each prompt: it reads the project's files again.
        let setup = self.own_mcp_setup();
        self.own_mcp_servers = crate::own_mcp::antigravity(&setup, &self.cwd);
        if let Some(why) = crate::own_mcp::agy_refusal(&self.own_mcp_servers) {
            self.agy = None;
            return Err(anyhow!(why));
        }
        let isolated = crate::own_mcp::agy_isolated(&setup, &self.own_mcp_servers);
        if isolated && setup.inherit.antigravity {
            self.tell_own_mcp(
                Some(
                    "Antigravity runs without your own MCP servers, because one has a name agentex can't allow. See Settings › MCP servers."
                        .into(),
                ),
                tx,
            );
        }
        if let Some(e) = self.agy.as_mut()
            && (e.client.exited()
                || e.mcp != mcp
                || e.bridge != bridge
                || e.isolated.is_some() != isolated)
        {
            // agentex doesn't know its background commands, so it can't wait
            // for them as it does for Claude Code's.
            if e.client.runs_shells() {
                let _ = tx.send(AgentEvent::Notice(
                    "Antigravity restarted because its MCP servers changed, which stopped the commands it had left running."
                        .into(),
                ));
            }
            self.agy = None;
        }
        if self.agy.is_none() {
            let resume = self.engine_session.clone();
            let (engine, resumed) = Engine::start(
                &self.provider.base_url,
                &self.cwd,
                mcp,
                bridge,
                match isolated {
                    true => Some(crate::own_mcp::agy_data_without_servers(&setup)?),
                    false => None,
                },
                resume.as_deref(),
                &crate::prompt::antigravity_prompt(),
            )
            .await?;
            if resume.is_some() && !resumed {
                let _ = tx.send(AgentEvent::Notice(
                    "Antigravity could not reopen its conversation; it starts a new one with this chat's history."
                        .into(),
                ));
                // The history goes with the next prompt (see
                // `claude_carried_conversation`).
                self.engine_session = None;
            }
            self.agy = Some(engine);
        }
        let model = match self.provider.model.trim() {
            "" | "default" => None,
            m => Some(m.to_string()),
        };
        let effort = self.provider.effort.clone();
        let mode = self.agy_mode();
        let engine = self.agy.as_mut().expect("started above");
        let model = model.or_else(|| engine.own_model.clone());
        if let Some(m) = model
            .filter(|m| engine.model.as_ref() != Some(m) && engine.refused.0.as_ref() != Some(m))
        {
            match engine.set_option("model", &m).await {
                Ok(options) => engine.take_options(&options),
                Err(e) => {
                    let _ = tx.send(AgentEvent::Notice(format!(
                        "Antigravity could not switch to {m}: {e:#}"
                    )));
                    engine.refused.0 = Some(m);
                }
            }
        }
        if let Some(level) = effort
            .filter(|l| engine.effort.as_ref() != Some(l) && engine.refused.1.as_ref() != Some(l))
        {
            match engine.set_option("thought_level", &level).await {
                Ok(options) => engine.take_options(&options),
                Err(e) => {
                    let _ = tx.send(AgentEvent::Notice(format!(
                        "Antigravity could not set the effort to {level}: {e:#}"
                    )));
                    engine.refused.1 = Some(level);
                }
            }
        }
        if engine.mode != mode {
            engine
                .client
                .call(
                    "session/set_mode",
                    json!({ "sessionId": engine.session, "modeId": mode_id(mode) }),
                    CONFIG_TIMEOUT,
                )
                .await?;
            engine.mode = mode;
        }
        Ok(())
    }

    /// Tells the process the session's mode in the middle of a turn: its
    /// answer is read with the turn's messages and ignored.
    async fn agy_push_mode(&mut self) -> Result<()> {
        let mode = self.agy_mode();
        if let Some(e) = self.agy.as_mut()
            && e.mode != mode
        {
            e.client
                .send_request(
                    "session/set_mode",
                    json!({ "sessionId": e.session, "modeId": mode_id(mode) }),
                )
                .await?;
            e.mode = mode;
        }
        Ok(())
    }

    /// One prompt, read until Antigravity answers it.
    async fn agy_turn(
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
        self.agy_engine(tx).await?;
        if cancel.is_cancelled() {
            return Ok(false);
        }
        // As for Claude Code: what the model must hear once goes with the
        // prompt, so the system prompt stays the same for every session.
        let reminders: Vec<String> = if record {
            self.claude_carried_conversation()
                .into_iter()
                .chain(self.claude_task_reminder())
                .chain(self.checks_reminder.take())
                .chain(self.update_reminder.take())
                .chain(self.agy_take_refusals())
                .collect()
        } else {
            Vec::new()
        };
        let (local, news) = match record {
            true => (self.take_local_news(true, tx), self.take_full_access_news()),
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
        let engine = self.agy.as_mut().expect("started above");
        let session = engine.session.clone();
        let prompt = engine
            .client
            .send_request(
                "session/prompt",
                json!({ "sessionId": session, "prompt": prompt_blocks(&sent, images) }),
            )
            .await?;
        if record {
            self.record_prompt(text, images);
            self.record_reminder(local);
            self.record_reminder(news);
            self.record_reminder(browser);
        }
        // Saved once the prompt is on its way: the conversation is
        // Antigravity's from here, and a reopened chat resumes it.
        if self.engine_session.as_deref() != Some(&session) {
            self.engine_session = Some(session.clone());
            self.save()?;
        }
        let mut state = TurnState::default();
        let mut prompt = prompt;
        // How many times the model was told, after a prompt, about the calls
        // agentex refused during it.
        let mut explained = 0;
        let mut interrupted = false;
        // The user may switch the mode while the turn runs: Antigravity is
        // told at once.
        let mut modes = self.mode_cell.subscribe();
        // A switch made before the subscription.
        if self.sync_mode() {
            self.agy_push_mode().await?;
        }
        loop {
            let engine = self.agy.as_mut().expect("started above");
            let msg = tokio::select! {
                _ = cancel.cancelled(), if !interrupted => {
                    interrupted = true;
                    engine
                        .client
                        .notify("session/cancel", json!({ "sessionId": engine.session }))
                        .await?;
                    continue;
                }
                Ok(()) = modes.changed() => {
                    modes.mark_unchanged();
                    self.sync_mode();
                    self.agy_push_mode().await?;
                    continue;
                }
                msg = engine.client.next() => msg,
            };
            let Some(msg) = msg else {
                let err = engine.client.stopped().await;
                self.agy = None;
                return Err(err);
            };
            match msg {
                Incoming::Response { id, result } if id == prompt => {
                    let r = result.map_err(anyhow::Error::from).map_err(signed_in)?;
                    self.agy_usage(&r["usage"], tx);
                    let reason = r["stopReason"].as_str().unwrap_or("end_turn");
                    // Antigravity ended the prompt because agentex refused a
                    // call: the model is told why, and goes on, in the same
                    // turn, every time. Past the limit, the note goes with
                    // the user's next prompt.
                    if reason == "end_turn"
                        && !interrupted
                        && explained < MAX_REFUSAL_ROUNDS
                        && let Some(mut note) = self.agy_take_refusals()
                    {
                        explained += 1;
                        // The only message a running turn can take, so a
                        // mode switched meanwhile is told here.
                        if let Some(news) = self.take_full_access_news() {
                            note = format!("{note}\n\n{news}");
                            self.record_reminder(Some(news));
                        }
                        let engine = self.agy.as_mut().expect("running");
                        prompt = engine
                            .client
                            .send_request(
                                "session/prompt",
                                json!({ "sessionId": session, "prompt": prompt_blocks(&note, &[]) }),
                            )
                            .await?;
                        continue;
                    }
                    if explained == MAX_REFUSAL_ROUNDS
                        && self.agy.as_ref().is_some_and(|e| !e.refusals.is_empty())
                    {
                        let _ = tx.send(AgentEvent::Notice(
                            "The turn ended: the model kept trying calls this chat refuses.".into(),
                        ));
                    }
                    if !matches!(reason, "end_turn" | "cancelled") {
                        let _ = tx.send(AgentEvent::Notice(format!(
                            "Antigravity ended the turn: {}.",
                            reason.replace('_', " ")
                        )));
                    }
                    return Ok(reason != "cancelled" && !interrupted);
                }
                // A mode switch's answer.
                Incoming::Response { .. } => {}
                Incoming::Notification { method, params } => {
                    if method == "session/update" && params["sessionId"] == json!(session) {
                        self.agy_update(&params["update"], &mut state, tx);
                    }
                }
                Incoming::Request { id, method, params } => {
                    if method == "session/request_permission" {
                        let answer = self.agy_permission(&params, tx, cancel).await;
                        let engine = self.agy.as_mut().expect("running");
                        engine.client.respond(&id, answer).await?;
                    } else {
                        let engine = self.agy.as_mut().expect("running");
                        engine
                            .client
                            .respond_error(&id, acp::METHOD_NOT_FOUND, "not supported by agentex")
                            .await?;
                    }
                }
            }
        }
    }

    /// Adds a prompt's usage to the session's.
    fn agy_usage(&mut self, u: &Value, tx: &mpsc::UnboundedSender<AgentEvent>) {
        let n = |k: &str| u[k].as_u64().unwrap_or(0);
        self.usage = Usage {
            input_tokens: self.usage.input_tokens + n("inputTokens") + n("cachedWriteTokens"),
            output_tokens: self.usage.output_tokens + n("outputTokens"),
            cache_read_tokens: self.usage.cache_read_tokens + n("cachedReadTokens"),
        };
        let _ = tx.send(AgentEvent::Usage(self.usage));
        let _ = tx.send(AgentEvent::ContextTokens(self.context_tokens));
    }

    /// Handles one `session/update`.
    fn agy_update(
        &mut self,
        update: &Value,
        state: &mut TurnState,
        tx: &mpsc::UnboundedSender<AgentEvent>,
    ) {
        match update["sessionUpdate"].as_str().unwrap_or("") {
            kind @ ("agent_message_chunk" | "agent_thought_chunk") => {
                let text = acp::text_of(&update["content"]);
                if text.is_empty() {
                    return;
                }
                let thinking = kind == "agent_thought_chunk";
                push_text(&mut self.history, &text, thinking);
                let _ = tx.send(if thinking {
                    AgentEvent::ThinkingDelta(text)
                } else {
                    AgentEvent::TextDelta(text)
                });
            }
            "tool_call" | "tool_call_update" => {
                let Some(id) = update["toolCallId"].as_str().map(String::from) else {
                    return;
                };
                if !state.called.contains(&id) {
                    // An update of a call never announced names it too.
                    let Some(raw) = update["name"].as_str() else {
                        return;
                    };
                    state.called.insert(id.clone());
                    let (name, input) = self.agy_call(raw, &update["rawInput"]);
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
                        Block::ToolUse {
                            id: id.clone(),
                            name,
                            input,
                        },
                    );
                }
                let status = update["status"].as_str().unwrap_or("");
                if matches!(status, "completed" | "failed") && state.finished.insert(id.clone()) {
                    // A call agentex refused shows why, not Antigravity's
                    // "user denied".
                    let content = match self.agy.as_mut().and_then(|e| e.refused_calls.remove(&id))
                    {
                        Some(note) => note,
                        None => tool_result_text(update),
                    };
                    let is_error = status == "failed";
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
            "usage_update" => {
                self.note_context_window(update["size"].as_u64(), tx);
                if let Some(used) = update["used"].as_u64().filter(|&u| u > 0) {
                    self.context_tokens = used;
                    let _ = tx.send(AgentEvent::ContextTokens(used));
                }
            }
            "plan" => {
                let todos: Vec<Todo> = update["entries"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|e| {
                        Some(Todo {
                            content: e["content"].as_str()?.to_string(),
                            status: e["status"].as_str().unwrap_or("pending").to_string(),
                        })
                    })
                    .collect();
                self.state.todos = todos.clone();
                let _ = tx.send(AgentEvent::Todos(todos));
            }
            // Antigravity changed its own mode. Its report of the mode
            // agentex gave it for the session's (see `agy_mode`) is no
            // change.
            "current_mode_update" => {
                if let Some(mode) = update["currentModeId"].as_str().and_then(parse_mode) {
                    if let Some(e) = self.agy.as_mut() {
                        e.mode = mode;
                    }
                    if mode != self.mode && mode != self.agy_mode() {
                        self.set_mode(mode);
                        let _ = tx.send(AgentEvent::ModeChanged(mode));
                    }
                }
            }
            "config_option_update" => {
                let options = update["configOptions"].clone();
                if let Some(e) = self.agy.as_mut() {
                    e.take_options(&options);
                }
            }
            _ => {}
        }
    }

    /// Notes that agentex refused `call`, with the note for the model, so the
    /// model hears it (see [`refusal_reminder`]) and the call shows it.
    fn agy_refuse(&mut self, call: &Value, name: &str, input: &Value, note: String) {
        let summary = crate::tools::summarize_in(name, input, &self.cwd);
        let Some(engine) = self.agy.as_mut() else {
            return;
        };
        engine.refusals.push(refusal_line(&summary, &note));
        if let Some(id) = call["toolCallId"].as_str() {
            engine.refused_calls.insert(id.to_string(), note);
        }
    }

    /// The refusals the model hasn't been told about, as a reminder, once.
    fn agy_take_refusals(&mut self) -> Option<String> {
        let engine = self.agy.as_mut()?;
        (!engine.refusals.is_empty())
            .then(|| refusal_reminder(&std::mem::take(&mut engine.refusals)))
    }

    /// Answers a `session/request_permission` as the session's mode says,
    /// asking the user when it does not.
    async fn agy_permission(
        &mut self,
        params: &Value,
        tx: &mpsc::UnboundedSender<AgentEvent>,
        cancel: &CancellationToken,
    ) -> Value {
        let options = &params["options"];
        let call = &params["toolCall"];
        let raw = call["name"]
            .as_str()
            .or_else(|| call["title"].as_str())
            .unwrap_or("tool");
        let (name, input) = self.agy_call(raw, &call["rawInput"]);
        // Subscribed before the sync, so no switch falls in between.
        let mut modes = self.mode_cell.subscribe();
        self.sync_mode();
        // The project's local chat first, whatever the mode: it refuses
        // edits and runs the rest, but a destructive command outside Full
        // access, asked about below.
        match self.local_verdict(&name, &input) {
            Some(crate::agent::Verdict::Deny(note)) => {
                self.agy_refuse(call, &name, &input, note);
                return deny(options);
            }
            Some(crate::agent::Verdict::Allow) => return allow(options),
            Some(crate::agent::Verdict::Ask { .. }) | None => {}
        }
        let edit =
            call["kind"] == "edit" || crate::tools::kind(&name) == crate::tools::ToolKind::Edit;
        // Plan mode edits nothing.
        if self.mode == Mode::Plan && edit {
            self.agy_refuse(call, &name, &input, PLAN_REFUSAL.into());
            return deny(options);
        }
        // Full access never asks; in the other modes a destructive command
        // is asked about, every time.
        let bypass = self.mode == Mode::Bypass;
        let always_asks = !bypass && self.always_asks(&name, &input);
        if bypass || (!always_asks && self.task_allows(&name, &input)) {
            return allow(options);
        }
        let (reply, rx) = oneshot::channel();
        let _ = tx.send(AgentEvent::PermissionRequest {
            tool: name.clone(),
            summary: crate::tools::summarize_in(&name, &input, &self.cwd),
            diff: crate::diff::for_call(&name, &input, &self.cwd),
            allow_always: false,
            project_rules: Vec::new(),
            reply,
        });
        let mut rx = rx;
        let decision = loop {
            tokio::select! {
                _ = cancel.cancelled() => return choose(options, &[]),
                d = &mut rx => break d.unwrap_or(Decision::Deny),
                // The user switched the mode while the card is open: one
                // that allows the call answers it. Only Full access allows a
                // destructive command.
                Ok(()) = modes.changed() => {
                    self.sync_mode();
                    if self.mode == Mode::Bypass
                        || (self.mode == Mode::AcceptEdits && edit)
                        || (!always_asks && self.task_allows(&name, &input))
                    {
                        break Decision::Allow;
                    }
                }
            }
        };
        match decision {
            Decision::Deny => deny(options),
            _ => allow(options),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_translate_to_agentex_names() {
        let (name, input) = translate(
            "run_command",
            &json!({"CommandLine": "ls", "WaitMsBeforeAsync": 5000, "toolSummary": "List files"}),
        );
        assert_eq!(name, "bash");
        assert_eq!(input, json!({"command": "ls", "description": "List files"}));
        let (name, input) = translate(
            "edit_file",
            &json!({"Path": "/a/b.txt", "Target": "hi", "Replacement": "hello"}),
        );
        assert_eq!(name, "edit");
        assert_eq!(
            input,
            json!({"path": "/a/b.txt", "old_string": "hi", "new_string": "hello"})
        );
        assert_eq!(
            translate(
                "write_file",
                &json!({"Path": "x", "Content": "c", "Overwrite": true})
            ),
            ("write".into(), json!({"path": "x", "content": "c"}))
        );
        assert_eq!(
            translate("read_file", &json!({"Path": "x"})),
            ("read".into(), json!({"path": "x"}))
        );
        assert_eq!(
            translate(
                "call_mcp_tool",
                &json!({"ServerName": "git hub", "ToolName": "search", "Arguments": {"q": 1}})
            ),
            ("mcp__git_hub__search".into(), json!({"q": 1}))
        );
        assert_eq!(
            translate(
                "call_mcp_tool",
                &json!({"ServerName": "agentex", "ToolName": "start_worktree", "Arguments": {"issue": 2}})
            ),
            ("start_worktree".into(), json!({"issue": 2}))
        );
        assert_eq!(
            translate(crate::bridge::PROJECT_STATUS, &json!({})).0,
            "project_status"
        );
        assert_eq!(
            translate(crate::bridge::FOLLOW_UP_WORKTREE, &json!({ "issue": 1 })),
            ("follow_up_worktree".into(), json!({ "issue": 1 }))
        );
        assert_eq!(
            translate("browser", &json!({"url": "u"})),
            ("browser".into(), json!({"url": "u"}))
        );
    }

    #[test]
    fn results_read_content_then_raw_output_then_changes() {
        assert_eq!(
            tool_result_text(&json!({
                "status": "completed",
                "rawOutput": {"output": "raw", "exit_code": 0},
                "content": [{"type": "content", "content": {"type": "text", "text": "shown"}}],
            })),
            "shown"
        );
        assert_eq!(
            tool_result_text(&json!({"status": "completed", "rawOutput": {"output": "raw"}})),
            "raw"
        );
        assert_eq!(
            tool_result_text(&json!({
                "status": "completed",
                "rawOutput": {},
                "content": [{"type": "diff", "path": "/a.txt", "newText": "x"}],
            })),
            "Updated /a.txt"
        );
        assert_eq!(tool_result_text(&json!({"status": "failed"})), "Failed.");
    }

    #[test]
    fn modes_round_trip() {
        for mode in [Mode::Default, Mode::AcceptEdits, Mode::Plan] {
            assert_eq!(parse_mode(mode_id(mode)), Some(mode));
        }
        // Full access runs as `default`: agentex answers every request.
        assert_eq!(mode_id(Mode::Bypass), "default");
        assert_eq!(parse_mode("auto"), None);
    }

    #[test]
    fn status_reads_login_and_usage() {
        assert_eq!(
            parse_account("Signed in as someone@example.com (Google OAuth)."),
            Some("someone@example.com".into())
        );
        assert_eq!(parse_account("Error: not signed in"), None);
        let usage = json!({"command": {"data": {"groups": [
            {"name": "Gemini Models", "buckets": [
                {"window": "weekly", "remaining_fraction": 0.994, "reset_time": "2026-12-21T03:19:21Z"},
                {"window": "5h", "remaining_fraction": 0.5, "reset_time": "2026-12-14T22:37:07Z"},
            ]},
            {"name": "Claude and GPT models", "buckets": [{"window": "5h", "remaining_fraction": 1}]},
        ]}}});
        let limits = parse_usage(&usage);
        assert_eq!(limits.len(), 3);
        let group = Some("Gemini Models");
        let resets = when(&json!("2026-12-14T22:37:07Z"));
        assert!(resets.is_some());
        assert_eq!(limits[1], Window::new(group, Span::FiveHour, 50., resets));
        // What remains, turned into what is used.
        assert_eq!((limits[0].percent(), limits[2].percent()), (1, 0));
        assert!(
            limits[1]
                .summary()
                .starts_with("Gemini Models 5-hour limit: 50% used (resets Dec 1")
        );
        assert_eq!(
            limits[2].summary(),
            "Claude and GPT models 5-hour limit: 0% used"
        );
        let status = Status {
            version: Some("1.5.30".into()),
            logged_in: true,
            account: Some("someone@example.com".into()),
            ..Status::default()
        };
        assert_eq!(
            status.summary(),
            "Antigravity 1.5.30: signed in as someone@example.com."
        );
        assert!(
            Status::default()
                .summary()
                .starts_with("Antigravity not found")
        );
    }

    #[tokio::test]
    async fn status_of_a_missing_cli() {
        let s = status("/nonexistent/agy").await;
        assert!(s.version.is_none() && !s.logged_in);
        assert!(s.summary().contains("agy login"), "{}", s.summary());
    }

    #[test]
    fn models_drop_the_thinking_level() {
        let out = "Fetching available models...\n\
            gemini-4-neon-high\tGemini 4 Neon (High)\n\
            gemini-4-neon-low\tGemini 4 Neon (Low)\n\
            gemini-pro-orchestrator\tOrchestrator (Carbon)\n\
            claude-opus-5-5-medium\tClaude Opus 5.5 (Medium)\n";
        let models: Vec<(String, String)> = parse_models_list(out)
            .into_iter()
            .map(|m| (m.value, m.display_name))
            .collect();
        assert_eq!(
            models,
            [
                ("gemini-4-neon".into(), "Gemini 4 Neon".into()),
                (
                    "gemini-pro-orchestrator".into(),
                    "Orchestrator (Carbon)".into()
                ),
                ("claude-opus-5-5".into(), "Claude Opus 5.5".into()),
            ]
        );
        let options = json!([
            {"id": "model", "currentValue": "gemini-4-neon", "options": [
                {"value": "gemini-4-neon", "name": "Gemini 4 Neon"},
            ]},
            {"id": "thought_level", "currentValue": "high", "options": []},
        ]);
        assert_eq!(
            parse_config_models(&options)[0].display_name,
            "Gemini 4 Neon"
        );
        assert_eq!(
            config_value(&options, "thought_level").as_deref(),
            Some("high")
        );
        assert_eq!(config_value(&options, "mode"), None);
    }

    #[test]
    fn mcp_servers_become_acp_entries() {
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
            mcp_servers(&servers, None),
            json!([{
                "name": "plugin_kit_db",
                "command": "db-mcp",
                "args": ["--ro"],
                "env": [{"name": "TOKEN", "value": "t"}],
            }])
        );
        // The local chat's: agentex's own server, over HTTP.
        assert_eq!(
            mcp_servers(&BTreeMap::new(), Some("http://127.0.0.1:1/mcp/s")),
            json!([{ "type": "http", "name": "agentex", "url": "http://127.0.0.1:1/mcp/s", "headers": [] }])
        );
    }

    #[test]
    fn permission_answers_pick_the_offered_options() {
        let options = json!([
            {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
            {"optionId": "deny", "name": "Deny", "kind": "reject_once"},
        ]);
        assert_eq!(allow(&options)["outcome"]["optionId"], "allow");
        assert_eq!(deny(&options)["outcome"]["optionId"], "deny");
        assert_eq!(choose(&options, &[])["outcome"]["outcome"], "cancelled");
    }

    #[test]
    fn streamed_text_joins_its_block() {
        let mut history = vec![Message {
            role: Role::User,
            content: vec![Block::Text { text: "hi".into() }],
        }];
        push_text(&mut history, "thinking ", true);
        push_text(&mut history, "more", true);
        push_text(&mut history, "Hel", false);
        push_text(&mut history, "lo", false);
        assert_eq!(history.len(), 2);
        assert!(matches!(
            &history[1].content[..],
            [Block::Thinking { thinking, .. }, Block::Text { text }]
                if thinking == "thinking more" && text == "Hello"
        ));
    }

    #[test]
    fn prompts_carry_images_first() {
        let image = ImageSource::Base64 {
            media_type: "image/png".into(),
            data: "AAAA".into(),
        };
        assert_eq!(
            prompt_blocks("look", &[image]),
            json!([
                {"type": "image", "mimeType": "image/png", "data": "AAAA"},
                {"type": "text", "text": "look"},
            ])
        );
    }
}
