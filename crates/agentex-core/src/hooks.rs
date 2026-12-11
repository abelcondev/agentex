//! Hooks, as in ZCode: shell commands run on agent events, configured in the
//! user's config file and in the project's `.agentex/config.toml`:
//!
//! ```toml
//! [hooks]
//! timeout_ms = 60000          # default for this file's hooks
//!
//! [[hooks.PreToolUse]]
//! matcher = "bash|edit"       # tool names, `*`, or a regex
//! hooks = [{ command = "./scripts/check.sh", timeout = 10, on_error = "deny" }]
//! ```
//!
//! Events: `SessionStart` (matched against its source: startup, resume,
//! clear), `UserPromptSubmit`, `PreToolUse`, `PermissionRequest`,
//! `PostToolUse`, `PostToolUseFailure` (matched against the tool name) and
//! `Stop`.
//!
//! A hook gets the event as JSON on stdin (`hook_event_name`, `session_id`,
//! `cwd`, `permission_mode`, `tool_name`, `tool_input`, ...). Exit code 0
//! with a JSON object on stdout can block, decide a permission or add
//! context (`continue`, `decision`, `reason`, `additionalContext`,
//! `hookSpecificOutput`, the same fields as ZCode and Claude Code). Exit
//! code 2 blocks, with stderr as the reason. Any other failure, a timeout
//! included, is reported and ignored, unless a PreToolUse hook says
//! `on_error = "deny"`.
//!
//! Project hooks run only once the user trusts them; trust is kept per
//! project and per exact declaration, so editing a hook asks again.
//!
//! The project file can also declare cheap checks (tests, build, lint) that
//! run when the main agent ends a turn that changed files (see
//! [`crate::verify`]):
//!
//! ```toml
//! [verify]
//! checks = ["cargo test -q", "cargo clippy -q -- -D warnings"]
//! timeout = 600               # seconds per check; default 600
//! ```
//!
//! They are hooks of the [`Event::Check`] event, so they need the same trust.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use crate::agent::Mode;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
/// Output kept per stream of a hook; the rest is dropped.
const MAX_OUTPUT_BYTES: usize = 1 << 20;
/// Hook stderr shown in errors and block reasons is cut to this many chars.
const MAX_PREVIEW_CHARS: usize = 4000;
/// Stop hooks can make the model go on at most this many times per turn.
pub const MAX_STOP_CONTINUATIONS: usize = 3;
/// Default timeout of a project check: test suites take a while.
const CHECK_TIMEOUT: Duration = Duration::from_secs(600);
/// Output of a failing check kept for the model: its last this many chars.
const MAX_CHECK_CHARS: usize = 6000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Event {
    SessionStart,
    UserPromptSubmit,
    PreToolUse,
    PermissionRequest,
    PostToolUse,
    PostToolUseFailure,
    Stop,
    /// A project check from `[verify] checks`; not a `[hooks]` event.
    Check,
}

impl Event {
    pub fn name(self) -> &'static str {
        match self {
            Event::SessionStart => "SessionStart",
            Event::UserPromptSubmit => "UserPromptSubmit",
            Event::PreToolUse => "PreToolUse",
            Event::PermissionRequest => "PermissionRequest",
            Event::PostToolUse => "PostToolUse",
            Event::PostToolUseFailure => "PostToolUseFailure",
            Event::Stop => "Stop",
            Event::Check => "Check",
        }
    }

    /// Events whose hooks can decide a tool call's permission.
    fn decides_permission(self) -> bool {
        matches!(self, Event::PreToolUse | Event::PermissionRequest)
    }

    /// Events a block stops: the tool call, or the prompt.
    fn can_block(self) -> bool {
        matches!(
            self,
            Event::PreToolUse | Event::PermissionRequest | Event::UserPromptSubmit
        )
    }
}

/// The prefix of the text added to history for hook context, like
/// `UserPromptSubmit hook additional context: `.
pub fn context_prefix(event: Event) -> String {
    format!("{} hook additional context: ", event.name())
}

/// Whether a user text block in history was added by hooks.
pub fn is_context(text: &str) -> bool {
    [Event::SessionStart, Event::UserPromptSubmit, Event::Stop]
        .into_iter()
        .any(|e| text.starts_with(&context_prefix(e)))
}

/// The history text for the contexts of a lifecycle event, as ZCode words it.
pub fn context_text(event: Event, contexts: &[String]) -> Option<String> {
    if contexts.is_empty() {
        return None;
    }
    let items: Vec<String> = contexts
        .iter()
        .enumerate()
        .map(|(i, c)| format!("#{}\n{c}", i + 1))
        .collect();
    Some(format!("{}\n{}", context_prefix(event), items.join("\n\n")))
}

// ---- configuration ---------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct File {
    #[serde(default)]
    hooks: Option<Section>,
    #[serde(default)]
    verify: Option<Verify>,
}

/// `[verify]`: the project's cheap checks.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Verify {
    #[serde(default)]
    checks: Vec<String>,
    /// Seconds per check.
    timeout: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct Section {
    #[serde(default = "yes")]
    enabled: bool,
    timeout_ms: Option<u64>,
    #[serde(flatten)]
    events: BTreeMap<String, toml::Value>,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Deserialize)]
struct MatcherGroup {
    matcher: Option<String>,
    hooks: Vec<CommandConfig>,
}

#[derive(Debug, Deserialize)]
struct CommandConfig {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    command: String,
    #[serde(default = "yes")]
    enabled: bool,
    /// Seconds.
    timeout: Option<f64>,
    timeout_ms: Option<u64>,
    on_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hook {
    pub event: Event,
    pub matcher: Option<String>,
    pub command: String,
    pub timeout: Duration,
    /// A PreToolUse hook that fails (not by exit code 2) blocks the call.
    pub deny_on_error: bool,
    /// Declared in the project's config file.
    pub project: bool,
    /// Extra environment, like a plugin's `CLAUDE_PLUGIN_ROOT`.
    pub env: Vec<(String, String)>,
}

impl Hook {
    /// One line for the trust prompt, like `PreToolUse [bash] ./check.sh`.
    pub fn display(&self) -> String {
        match &self.matcher {
            Some(m) if !m.is_empty() && m != "*" => {
                format!("{} [{m}] {}", self.event.name(), self.command)
            }
            _ => format!("{} {}", self.event.name(), self.command),
        }
    }

    fn matches(&self, value: Option<&str>) -> bool {
        let Some(m) = self
            .matcher
            .as_deref()
            .filter(|m| !m.is_empty() && *m != "*")
        else {
            return true;
        };
        // Events with nothing to match (UserPromptSubmit, Stop) ignore the
        // matcher, like Claude Code.
        let Some(value) = value else {
            return true;
        };
        // Plain names are compared without case, so Claude Code style
        // `Bash|Edit` matches agentex's `bash` and `edit`.
        if m.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '|')
        {
            return m.split('|').any(|n| n.eq_ignore_ascii_case(value));
        }
        regex::Regex::new(m).is_ok_and(|r| r.is_match(value))
    }

    fn trust_key(&self) -> TrustedHook {
        TrustedHook {
            event: self.event,
            matcher: self.matcher.clone(),
            command: self.command.clone(),
        }
    }
}

fn parse_event(name: &str) -> Option<Event> {
    [
        Event::SessionStart,
        Event::UserPromptSubmit,
        Event::PreToolUse,
        Event::PermissionRequest,
        Event::PostToolUse,
        Event::PostToolUseFailure,
        Event::Stop,
    ]
    .into_iter()
    .find(|e| e.name() == name)
}

/// Reads the hooks of one config file; a missing file has none.
fn load_file(path: &Path, project: bool) -> Result<Vec<Hook>> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    parse(&text, project).with_context(|| format!("in {}", path.display()))
}

fn parse(text: &str, project: bool) -> Result<Vec<Hook>> {
    let file: File = toml::from_str(text)?;
    let mut hooks = match file.verify {
        // Checks are the project's: they make no sense in every project.
        Some(_) if !project => bail!("`[verify]` belongs in a project's .agentex/config.toml"),
        Some(v) => parse_checks(v)?,
        None => Vec::new(),
    };
    let Some(section) = file.hooks.filter(|s| s.enabled) else {
        return Ok(hooks);
    };
    let default_timeout = section
        .timeout_ms
        .map_or(DEFAULT_TIMEOUT, Duration::from_millis);
    for (name, value) in section.events {
        let event = parse_event(&name).ok_or_else(|| {
            anyhow!(
                "unknown hook event `{name}` (known: SessionStart, UserPromptSubmit, \
                 PreToolUse, PermissionRequest, PostToolUse, PostToolUseFailure, Stop)"
            )
        })?;
        let groups: Vec<MatcherGroup> = value
            .try_into()
            .with_context(|| format!("`hooks.{name}` must be a list of {{ matcher, hooks }}"))?;
        for group in groups {
            for c in group.hooks {
                if let Some(kind) = c.kind.as_deref().filter(|k| *k != "command") {
                    bail!("hook type `{kind}` is not supported; use `command`");
                }
                if c.command.trim().is_empty() {
                    bail!("a `hooks.{name}` hook has an empty command");
                }
                let on_error = match c.on_error.as_deref() {
                    None | Some("allow") => false,
                    Some("deny") => true,
                    Some(o) => bail!("hook on_error must be `allow` or `deny`, not `{o}`"),
                };
                if !c.enabled {
                    continue;
                }
                let timeout = match (c.timeout_ms, c.timeout) {
                    (Some(ms), _) => Duration::from_millis(ms.max(1)),
                    (None, Some(s)) if s > 0.0 => {
                        Duration::try_from_secs_f64(s).unwrap_or(default_timeout)
                    }
                    _ => default_timeout,
                };
                hooks.push(Hook {
                    event,
                    matcher: group.matcher.clone(),
                    command: c.command,
                    timeout,
                    deny_on_error: on_error,
                    project,
                    env: Vec::new(),
                });
            }
        }
    }
    Ok(hooks)
}

fn parse_checks(v: Verify) -> Result<Vec<Hook>> {
    let timeout = match v.timeout {
        Some(s) if s > 0.0 => Duration::try_from_secs_f64(s).unwrap_or(CHECK_TIMEOUT),
        _ => CHECK_TIMEOUT,
    };
    v.checks
        .into_iter()
        .map(|command| {
            if command.trim().is_empty() {
                bail!("`[verify] checks` has an empty command");
            }
            Ok(Hook {
                event: Event::Check,
                matcher: None,
                command,
                timeout,
                deny_on_error: false,
                project: true,
                env: Vec::new(),
            })
        })
        .collect()
}

/// The hooks of a plugin's `{ "<Event>": [{ matcher, hooks: [...] }] }`
/// (Claude Code's JSON format), run with `env`. Events and hook types
/// agentex lacks are reported in `warnings` and skipped.
pub(crate) fn from_plugin(
    events: &Value,
    plugin: &str,
    env: Vec<(String, String)>,
    warnings: &mut Vec<String>,
) -> Vec<Hook> {
    let mut hooks = Vec::new();
    for (name, groups) in events.as_object().into_iter().flatten() {
        let Some(event) = parse_event(name) else {
            warnings.push(format!(
                "plugin {plugin}: hook event `{name}` is not supported and is ignored"
            ));
            continue;
        };
        let Some(groups) = groups.as_array() else {
            warnings.push(format!("plugin {plugin}: hook event {name} must be a list"));
            continue;
        };
        for group in groups {
            let matcher = group["matcher"].as_str().map(str::to_string);
            let Some(list) = group["hooks"].as_array() else {
                warnings.push(format!(
                    "plugin {plugin}: a {name} entry needs a `hooks` list"
                ));
                continue;
            };
            for h in list {
                let kind = h["type"].as_str().unwrap_or("command");
                let command = h["command"].as_str().unwrap_or("").trim();
                if kind != "command" {
                    warnings.push(format!(
                        "plugin {plugin}: {name} hook type `{kind}` is not supported; use `command`"
                    ));
                    continue;
                }
                if command.is_empty() {
                    warnings.push(format!("plugin {plugin}: a {name} hook has no command"));
                    continue;
                }
                let timeout = match (h["timeoutMs"].as_u64(), h["timeout"].as_f64()) {
                    (Some(ms), _) => Duration::from_millis(ms.max(1)),
                    (None, Some(s)) if s > 0.0 => {
                        Duration::try_from_secs_f64(s).unwrap_or(DEFAULT_TIMEOUT)
                    }
                    _ => DEFAULT_TIMEOUT,
                };
                hooks.push(Hook {
                    event,
                    matcher: matcher.clone(),
                    command: command.to_string(),
                    timeout,
                    deny_on_error: false,
                    project: false,
                    env: env.clone(),
                });
            }
        }
    }
    hooks
}

// ---- trust -----------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct TrustedHook {
    event: Event,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    matcher: Option<String>,
    command: String,
}

/// Trusted project hooks, by canonical project directory.
type TrustFile = BTreeMap<String, Vec<TrustedHook>>;

fn trust_path() -> PathBuf {
    crate::config::config_dir().join("trusted_hooks.json")
}

fn project_key(cwd: &Path) -> String {
    cwd.canonicalize()
        .unwrap_or_else(|_| cwd.to_path_buf())
        .display()
        .to_string()
}

fn read_trust(path: &Path) -> TrustFile {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

// ---- the hook set ----------------------------------------------------------

/// The hooks a session runs.
#[derive(Clone, Debug, Default)]
pub struct Hooks {
    hooks: Vec<Hook>,
    /// Project hooks not trusted yet; they don't run until [`Hooks::trust`].
    untrusted: Vec<Hook>,
    trust_file: Option<PathBuf>,
    cwd: PathBuf,
}

impl Hooks {
    /// Hooks from the user's config file, the enabled plugins (trusted like
    /// the user's own, as the user installed them) and the project's.
    pub fn load(cwd: &Path) -> Result<Self> {
        let mut hooks = Self::load_from(
            &crate::config::config_dir().join("config.toml"),
            &crate::permissions::project_file(cwd),
            &trust_path(),
            cwd,
        )?;
        hooks.hooks.extend(crate::plugins::hooks());
        Ok(hooks)
    }

    pub fn load_from(user: &Path, project: &Path, trust: &Path, cwd: &Path) -> Result<Self> {
        let mut hooks = load_file(user, false)?;
        let trusted = read_trust(trust)
            .remove(&project_key(cwd))
            .unwrap_or_default();
        let mut untrusted = Vec::new();
        for h in load_file(project, true)? {
            if trusted.contains(&h.trust_key()) {
                hooks.push(h);
            } else {
                untrusted.push(h);
            }
        }
        Ok(Self {
            hooks,
            untrusted,
            trust_file: Some(trust.to_path_buf()),
            cwd: cwd.to_path_buf(),
        })
    }

    /// Hooks that are always trusted (for tests and embedders).
    pub fn from_hooks(hooks: Vec<Hook>) -> Self {
        Self {
            hooks,
            ..Self::default()
        }
    }

    pub fn is_empty(&self) -> bool {
        self.hooks.is_empty()
    }

    /// The hooks that run: the user's, the plugins' and the trusted
    /// project ones.
    pub fn active(&self) -> &[Hook] {
        &self.hooks
    }

    /// Project hooks waiting for the user's trust.
    pub fn untrusted(&self) -> &[Hook] {
        &self.untrusted
    }

    /// Trusts the untrusted project hooks: they run from now on, and in
    /// later sessions of this project while they stay the same.
    pub fn trust(&mut self) -> Result<()> {
        self.trust_where(|_| true)
    }

    /// [`Self::trust`] for the untrusted checks only; the other hooks stay
    /// untrusted (for an engine that runs only the checks).
    pub fn trust_checks(&mut self) -> Result<()> {
        self.trust_where(|h| h.event == Event::Check)
    }

    /// Leaves the untrusted checks off for this session.
    pub fn skip_untrusted_checks(&mut self) {
        self.untrusted.retain(|h| h.event != Event::Check);
    }

    fn trust_where(&mut self, pick: impl Fn(&Hook) -> bool) -> Result<()> {
        let (untrusted, rest): (Vec<Hook>, Vec<Hook>) = std::mem::take(&mut self.untrusted)
            .into_iter()
            .partition(|h| pick(h));
        self.untrusted = rest;
        if let Some(path) = &self.trust_file {
            let mut file = read_trust(path);
            let list = file.entry(project_key(&self.cwd)).or_default();
            for h in &untrusted {
                let key = h.trust_key();
                if !list.contains(&key) {
                    list.push(key);
                }
            }
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let tmp = path.with_extension("json.tmp");
            std::fs::write(&tmp, serde_json::to_string_pretty(&file)?)?;
            std::fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))?;
        }
        self.hooks.extend(untrusted);
        Ok(())
    }

    /// Leaves the untrusted project hooks off for this session.
    pub fn skip_untrusted(&mut self) {
        self.untrusted.clear();
    }

    /// Whether the project declares checks that run (trusted).
    pub fn has_checks(&self) -> bool {
        self.hooks.iter().any(|h| h.event == Event::Check)
    }

    /// Whether some declared checks wait for the user's trust.
    pub fn has_untrusted_checks(&self) -> bool {
        self.untrusted.iter().any(|h| h.event == Event::Check)
    }

    /// Runs every project check, one after the other, and returns the ones
    /// that failed. Empty when they all passed or the run was cancelled.
    pub async fn run_checks(&self, ctx: &Context<'_>, cancel: &CancellationToken) -> Vec<Failed> {
        let mut failed = Vec::new();
        for hook in self.hooks.iter().filter(|h| h.event == Event::Check) {
            if cancel.is_cancelled() {
                return Vec::new();
            }
            if let Some(f) = run_check(hook, ctx, cancel).await {
                failed.push(f);
            }
        }
        if cancel.is_cancelled() {
            return Vec::new();
        }
        failed
    }

    /// Whether any hook of `event` would run for `value`.
    pub fn has(&self, event: Event, value: Option<&str>) -> bool {
        self.hooks
            .iter()
            .any(|h| h.event == event && h.matches(value))
    }

    /// Runs the hooks of `event` that match `value` (a tool name, or the
    /// SessionStart source), one after the other, and merges what they say.
    pub async fn run(
        &self,
        event: Event,
        value: Option<&str>,
        ctx: &Context<'_>,
        mut payload: Value,
        cancel: &CancellationToken,
    ) -> Outcome {
        let mut out = Outcome::default();
        let hooks: Vec<&Hook> = self
            .hooks
            .iter()
            .filter(|h| h.event == event && h.matches(value))
            .collect();
        if hooks.is_empty() {
            return out;
        }
        if let Value::Object(map) = &mut payload {
            map.insert("hook_event_name".into(), event.name().into());
            map.insert("session_id".into(), ctx.session_id.into());
            map.insert("cwd".into(), ctx.cwd.display().to_string().into());
            map.insert("permission_mode".into(), mode_name(ctx.mode).into());
        }
        let stdin = format!("{payload}\n");
        for hook in hooks {
            match run_one(hook, ctx, &stdin, cancel).await {
                Ok(Exit::Ok(stdout)) => match parse_output(event, &stdout) {
                    Ok(Some(o)) => out.merge(event, o),
                    Ok(None) => {}
                    Err(e) => out.errors.push(format!("{}: {e:#}", hook.display())),
                },
                Ok(Exit::Block(reason)) => out.merge(event, block_output(event, &reason, value)),
                Err(_) if cancel.is_cancelled() => return out,
                Err(e) => {
                    let msg = format!("{e:#}");
                    if hook.deny_on_error && event == Event::PreToolUse {
                        out.merge(
                            event,
                            Output::deny(format!(
                                "PreToolUse hook failed and its on_error is \"deny\", so the \
                                 tool call is blocked: {msg}"
                            )),
                        );
                    }
                    out.errors.push(format!(
                        "{} hook `{}` failed: {msg}",
                        event.name(),
                        hook.command
                    ));
                }
            }
        }
        out
    }
}

/// Session facts every hook gets.
pub struct Context<'a> {
    pub session_id: &'a str,
    pub cwd: &'a Path,
    pub mode: Mode,
}

/// The mode as Claude Code names it in `permission_mode`.
fn mode_name(mode: Mode) -> &'static str {
    match mode {
        Mode::Default => "default",
        Mode::AcceptEdits => "acceptEdits",
        Mode::Plan => "plan",
        Mode::Bypass => "bypassPermissions",
    }
}

// ---- running one hook ------------------------------------------------------

enum Exit {
    /// Exit code 0, with stdout.
    Ok(String),
    /// Exit code 2, with the reason (stderr, else stdout).
    Block(String),
}

async fn run_one(
    hook: &Hook,
    ctx: &Context<'_>,
    stdin: &str,
    cancel: &CancellationToken,
) -> Result<Exit> {
    let dir = ctx.cwd.display().to_string();
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c")
        .arg(&hook.command)
        .current_dir(ctx.cwd)
        .env("AGENTEX_PROJECT_DIR", &dir)
        .env("AGENTEX_SESSION_ID", ctx.session_id)
        // Scripts written for Claude Code or ZCode read these.
        .env("CLAUDE_PROJECT_DIR", &dir)
        .env("CLAUDE_SESSION_ID", ctx.session_id)
        .envs(hook.env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd.spawn().context("could not start sh")?;
    let mut input = child.stdin.take().expect("piped stdin");
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let pid = child.id();
    let data = stdin.as_bytes().to_vec();
    let io = async {
        // A hook that never reads stdin must not block us: ignore the error.
        let write = async move {
            let _ = input.write_all(&data).await;
            drop(input);
        };
        let (_, out, err) = tokio::join!(write, read_capped(&mut stdout), read_capped(&mut stderr));
        let status = child.wait().await;
        (out, err, status)
    };
    let result = tokio::select! {
        r = io => Some(r),
        _ = tokio::time::sleep(hook.timeout) => None,
        _ = cancel.cancelled() => None,
    };
    let Some((out, err, status)) = result else {
        kill_group(pid);
        if cancel.is_cancelled() {
            bail!("cancelled");
        }
        bail!("timed out after {}", fmt_duration(hook.timeout));
    };
    let status = status?;
    match status.code() {
        Some(0) => Ok(Exit::Ok(out)),
        Some(2) => Ok(Exit::Block(
            preview(&err)
                .or_else(|| preview(&out))
                .unwrap_or_else(|| "Hook blocked execution".into()),
        )),
        code => {
            let what = code.map_or("killed by a signal".into(), |c| format!("exit code {c}"));
            match preview(&err) {
                Some(e) => bail!("{what}: {e}"),
                None => bail!("{what}"),
            }
        }
    }
}

/// A project check that failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failed {
    pub command: String,
    /// Exit code, timeout or the reason it could not start.
    pub status: String,
    /// The end of its output, stdout and stderr together.
    pub output: String,
}

/// Runs one check; `None` when it passed (or was cancelled).
async fn run_check(hook: &Hook, ctx: &Context<'_>, cancel: &CancellationToken) -> Option<Failed> {
    let failed = |status: String, output: &str| Failed {
        command: hook.command.clone(),
        status,
        output: tail(output, MAX_CHECK_CHARS),
    };
    let dir = ctx.cwd.display().to_string();
    let mut cmd = tokio::process::Command::new("sh");
    // One stream, so the output reads in the order it was written.
    cmd.arg("-c")
        .arg(format!("exec 2>&1\n{}", hook.command))
        .current_dir(ctx.cwd)
        .env("AGENTEX_PROJECT_DIR", &dir)
        .env("AGENTEX_SESSION_ID", ctx.session_id)
        .env("CLAUDE_PROJECT_DIR", &dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Some(failed(format!("could not start sh: {e}"), "")),
    };
    let mut stdout = child.stdout.take().expect("piped stdout");
    let pid = child.id();
    let io = async {
        let out = read_capped(&mut stdout).await;
        (out, child.wait().await)
    };
    let result = tokio::select! {
        r = io => Some(r),
        _ = tokio::time::sleep(hook.timeout) => None,
        _ = cancel.cancelled() => None,
    };
    let Some((out, status)) = result else {
        kill_group(pid);
        if cancel.is_cancelled() {
            return None;
        }
        return Some(failed(
            format!("timed out after {}", fmt_duration(hook.timeout)),
            "",
        ));
    };
    match status.map(|s| s.code()) {
        Ok(Some(0)) => None,
        Ok(Some(c)) => Some(failed(format!("exit code {c}"), &out)),
        Ok(None) => Some(failed("killed by a signal".into(), &out)),
        Err(e) => Some(failed(format!("{e}"), &out)),
    }
}

/// The last `max` chars of `s`, trimmed, marked when cut.
fn tail(s: &str, max: usize) -> String {
    let s = s.trim();
    let n = s.chars().count();
    if n <= max {
        return s.to_string();
    }
    let start = s.char_indices().nth(n - max).map_or(0, |(i, _)| i);
    format!("[... earlier output cut]\n{}", &s[start..])
}

async fn read_capped(r: &mut (impl AsyncReadExt + Unpin)) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match r.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                // Keep reading past the cap so the hook never blocks on a full pipe.
                let room = MAX_OUTPUT_BYTES.saturating_sub(buf.len());
                buf.extend_from_slice(&chunk[..n.min(room)]);
            }
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

fn kill_group(pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pid) = pid {
        // SAFETY: plain syscall; pid is our child's, which leads its own group.
        unsafe { libc::killpg(pid as libc::pid_t, libc::SIGKILL) };
    }
    #[cfg(not(unix))]
    let _ = pid;
}

fn fmt_duration(d: Duration) -> String {
    if d.as_millis().is_multiple_of(1000) {
        format!("{}s", d.as_secs())
    } else {
        format!("{}ms", d.as_millis())
    }
}

fn preview(s: &str) -> Option<String> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    Some(match s.char_indices().nth(MAX_PREVIEW_CHARS) {
        Some((i, _)) => format!("{}...", &s[..i]),
        None => s.to_string(),
    })
}

// ---- output ----------------------------------------------------------------

/// What a hook prints on stdout, ZCode's (and Claude Code's) HookJSONOutput.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Output {
    #[serde(rename = "continue")]
    continue_: Option<bool>,
    decision: Option<String>,
    reason: Option<String>,
    stop_reason: Option<String>,
    system_message: Option<String>,
    additional_context: Option<String>,
    #[serde(rename = "additional_context")]
    additional_context_snake: Option<String>,
    hook_specific_output: Option<Specific>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Specific {
    hook_event_name: String,
    additional_context: Option<String>,
    /// PreToolUse: allow, ask or deny.
    permission_decision: Option<String>,
    permission_decision_reason: Option<String>,
    updated_input: Option<Value>,
    /// PermissionRequest.
    decision: Option<RequestDecision>,
}

/// A PermissionRequest hook's answer.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(tag = "behavior", rename_all = "lowercase")]
pub enum RequestDecision {
    Allow {
        #[serde(default, rename = "updatedInput")]
        updated_input: Option<Value>,
    },
    Deny {
        #[serde(default)]
        message: Option<String>,
    },
}

impl Output {
    fn deny(reason: String) -> Self {
        Self {
            continue_: Some(false),
            reason: Some(reason.clone()),
            hook_specific_output: Some(Specific {
                hook_event_name: Event::PreToolUse.name().into(),
                permission_decision: Some("deny".into()),
                permission_decision_reason: Some(reason),
                ..Specific::default()
            }),
            ..Self::default()
        }
    }
}

/// Parses a hook's stdout: only a JSON object counts, anything else is
/// ignored, and an object of the wrong shape is an error.
fn parse_output(event: Event, stdout: &str) -> Result<Option<Output>> {
    let s = stdout.trim();
    if !s.starts_with('{') {
        return Ok(None);
    }
    let Ok(value) = serde_json::from_str::<Value>(s) else {
        return Ok(None);
    };
    let out: Output =
        serde_json::from_value(value).context("hook output does not match the hook JSON format")?;
    if let Some(sp) = &out.hook_specific_output
        && sp.hook_event_name != event.name()
    {
        bail!(
            "hook returned hookSpecificOutput for {} during {}",
            sp.hook_event_name,
            event.name()
        );
    }
    Ok(Some(out))
}

/// What exit code 2 means for each event.
fn block_output(event: Event, reason: &str, tool: Option<&str>) -> Output {
    match event {
        Event::PreToolUse => {
            let mut o = Output::deny(format!(
                "PreToolUse:{} hook blocked this call: {reason}",
                tool.unwrap_or("")
            ));
            o.reason = Some(reason.into());
            o
        }
        Event::PermissionRequest => Output {
            continue_: Some(false),
            reason: Some(reason.into()),
            hook_specific_output: Some(Specific {
                hook_event_name: event.name().into(),
                decision: Some(RequestDecision::Deny {
                    message: Some(reason.into()),
                }),
                ..Specific::default()
            }),
            ..Output::default()
        },
        Event::Stop => Output {
            decision: Some("block".into()),
            reason: Some(reason.into()),
            ..Output::default()
        },
        _ => Output {
            continue_: Some(false),
            reason: Some(reason.into()),
            ..Output::default()
        },
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Permission {
    Allow,
    Ask,
    Deny,
}

/// What the hooks of one event said, merged.
#[derive(Debug, Default)]
pub struct Outcome {
    /// Text for the model.
    pub contexts: Vec<String>,
    /// PreToolUse / PermissionRequest: refuse the call. UserPromptSubmit:
    /// drop the prompt.
    pub blocked: bool,
    pub reason: Option<String>,
    /// PreToolUse's permission decision; deny beats ask beats allow.
    pub permission: Option<Permission>,
    pub permission_reason: Option<String>,
    /// PreToolUse: run the call with this input instead.
    pub updated_input: Option<Value>,
    /// PermissionRequest: the hook answered for the user.
    pub request: Option<RequestDecision>,
    /// Stop: give `contexts` to the model and let it go on.
    pub stop_continue: bool,
    /// Hooks that failed; shown to the user.
    pub errors: Vec<String>,
}

impl Outcome {
    /// Why the call or prompt was refused.
    pub fn block_reason(&self, fallback: &str) -> String {
        self.permission_reason
            .clone()
            .or_else(|| self.reason.clone())
            .or_else(|| match &self.request {
                Some(RequestDecision::Deny { message }) => message.clone(),
                _ => None,
            })
            .unwrap_or_else(|| fallback.to_string())
    }

    fn merge(&mut self, event: Event, o: Output) {
        let reason = o.stop_reason.clone().or(o.reason.clone());
        if o.continue_ == Some(false) && event != Event::Stop {
            self.block(event, reason.clone());
            if event.decides_permission() {
                self.set_permission(Permission::Deny);
            }
        }
        if event == Event::Stop && o.continue_ == Some(true) {
            self.stop_continue = true;
            self.reason = reason.clone().or(self.reason.take());
        }
        match o.decision.as_deref() {
            Some("approve") if event.decides_permission() => {
                self.set_permission(Permission::Allow);
            }
            Some("block") => {
                let r = reason.clone().or(o.system_message.clone());
                self.block(event, r);
                if event.decides_permission() {
                    self.set_permission(Permission::Deny);
                }
                if event == Event::Stop {
                    self.stop_continue = true;
                    self.contexts.extend(o.system_message.clone());
                    self.contexts.extend(o.reason.clone());
                }
            }
            _ => {}
        }
        self.contexts.extend(o.additional_context);
        self.contexts.extend(o.additional_context_snake);
        if let Some(sp) = o.hook_specific_output {
            self.contexts.extend(sp.additional_context);
            if event == Event::PreToolUse {
                if let Some(d) = sp.permission_decision.as_deref() {
                    let p = match d {
                        "allow" => Permission::Allow,
                        "ask" => Permission::Ask,
                        _ => Permission::Deny,
                    };
                    self.set_permission(p);
                    if sp.permission_decision_reason.is_some() {
                        self.permission_reason = sp.permission_decision_reason;
                    }
                }
                if sp.updated_input.is_some() {
                    self.updated_input = sp.updated_input;
                }
            }
            if event == Event::PermissionRequest && sp.decision.is_some() {
                self.request = sp.decision;
            }
        }
    }

    fn block(&mut self, event: Event, reason: Option<String>) {
        if event.can_block() {
            self.blocked = true;
        }
        if reason.is_some() {
            self.reason = reason;
        }
    }

    fn set_permission(&mut self, p: Permission) {
        self.permission = Some(match (self.permission, p) {
            (Some(Permission::Deny), _) | (_, Permission::Deny) => Permission::Deny,
            (Some(Permission::Ask), _) | (_, Permission::Ask) => Permission::Ask,
            _ => p,
        });
    }

    /// PreToolUse refuses the call.
    pub fn denies(&self) -> bool {
        self.blocked || self.permission == Some(Permission::Deny)
    }
}

/// Builds the stdin payload of a tool event.
pub fn tool_payload(name: &str, id: &str, input: &Value) -> Value {
    json!({ "tool_name": name, "tool_input": input, "tool_use_id": id })
}

/// The tool-result text for a tool event's contexts, as ZCode words it.
pub fn tool_context_lines(event: Event, tool: &str, contexts: &[String]) -> Vec<String> {
    contexts
        .iter()
        .map(|c| format!("{}:{tool} hook additional context: {c}", event.name()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hook(event: Event, matcher: Option<&str>, command: &str) -> Hook {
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

    fn ctx(dir: &Path) -> Context<'_> {
        Context {
            session_id: "s1",
            cwd: dir,
            mode: Mode::Default,
        }
    }

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("agentex-hooks-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_config() {
        let hooks = parse(
            r#"
[hooks]
timeout_ms = 5000

[[hooks.PreToolUse]]
matcher = "bash|edit"
hooks = [{ type = "command", command = "a", timeout = 2, on_error = "deny" }, { command = "b" }]

[[hooks.Stop]]
hooks = [{ command = "c", enabled = false }, { command = "d", timeout_ms = 300 }]
"#,
            true,
        )
        .unwrap();
        assert_eq!(hooks.len(), 3);
        assert_eq!(hooks[0].event, Event::PreToolUse);
        assert_eq!(hooks[0].timeout, Duration::from_secs(2));
        assert!(hooks[0].deny_on_error && hooks[0].project);
        assert_eq!(hooks[1].timeout, Duration::from_secs(5));
        assert_eq!(hooks[2].command, "d");
        assert_eq!(hooks[2].timeout, Duration::from_millis(300));
        assert!(parse("[[hooks.Nope]]\nhooks = [{ command = \"x\" }]", false).is_err());
        assert!(
            parse(
                "[hooks]\nenabled = false\n[[hooks.Stop]]\nhooks = [{ command = \"x\" }]",
                false
            )
            .unwrap()
            .is_empty()
        );
        assert!(
            parse("[permissions]\nallow = []", false)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn parses_project_checks() {
        let hooks = parse(
            "[verify]\nchecks = [\"cargo test -q\", \"cargo clippy\"]\ntimeout = 30\n",
            true,
        )
        .unwrap();
        assert_eq!(hooks.len(), 2);
        assert_eq!(hooks[0].event, Event::Check);
        assert_eq!(hooks[0].display(), "Check cargo test -q");
        assert_eq!(hooks[1].timeout, Duration::from_secs(30));
        assert!(hooks[1].project);
        let h = Hooks::from_hooks(hooks);
        assert!(h.has_checks() && !h.has(Event::Stop, None));
        // A user's config file can't declare them, nor an unknown field.
        assert!(parse("[verify]\nchecks = [\"x\"]", false).is_err());
        assert!(parse("[verify]\ncheck = [\"x\"]", true).is_err());
        assert!(parse("[verify]\nchecks = [\" \"]", true).is_err());
        // `Check` is not a [hooks] event.
        assert!(parse("[[hooks.Check]]\nhooks = [{ command = \"x\" }]", true).is_err());
        assert!(!Hooks::from_hooks(Vec::new()).has_checks());
    }

    #[tokio::test]
    async fn checks_report_what_failed_with_its_output() {
        let dir = tmp("checks");
        let h = Hooks::from_hooks(vec![
            hook(Event::Check, None, "echo fine"),
            hook(Event::Check, None, "echo out; echo err >&2; exit 3"),
        ]);
        let failed = h.run_checks(&ctx(&dir), &CancellationToken::new()).await;
        assert_eq!(
            failed,
            [Failed {
                command: "echo out; echo err >&2; exit 3".into(),
                status: "exit code 3".into(),
                output: "out\nerr".into(),
            }]
        );
        assert_eq!(tail("abcdef", 3), "[... earlier output cut]\ndef");
    }

    #[test]
    fn huge_or_infinite_timeouts_fall_back_instead_of_panicking() {
        let hooks = parse(
            "[[hooks.Stop]]\nhooks = [{ command = \"a\", timeout = inf }, { command = \"b\", timeout = 1e20 }]",
            false,
        )
        .unwrap();
        assert!(hooks.iter().all(|h| h.timeout == DEFAULT_TIMEOUT));
        let events = json!({ "Stop": [{ "hooks": [{ "type": "command", "command": "c", "timeout": 1e20 }] }] });
        let hooks = from_plugin(&events, "kit@inline", Vec::new(), &mut Vec::new());
        assert_eq!(hooks[0].timeout, DEFAULT_TIMEOUT);
    }

    #[tokio::test]
    async fn plugin_hooks_run_with_the_plugin_environment() {
        let dir = tmp("plugin-env");
        let events = json!({
            "PreToolUse": [{ "matcher": "Bash", "hooks": [{
                "type": "command",
                "command": "echo \"$CLAUDE_PLUGIN_ROOT\" >&2; exit 2"
            }]}]
        });
        let mut warnings = Vec::new();
        let hooks = from_plugin(
            &events,
            "kit@inline",
            vec![("CLAUDE_PLUGIN_ROOT".into(), "/plugins/kit".into())],
            &mut warnings,
        );
        assert!(warnings.is_empty(), "{warnings:?}");
        let out = Hooks::from_hooks(hooks)
            .run(
                Event::PreToolUse,
                Some("bash"),
                &ctx(&dir),
                json!({}),
                &CancellationToken::new(),
            )
            .await;
        assert!(out.denies());
        assert!(out.block_reason("").ends_with(": /plugins/kit"));
    }

    #[test]
    fn matchers() {
        let h = |m| hook(Event::PreToolUse, Some(m), "x");
        assert!(h("*").matches(Some("bash")));
        assert!(h("Bash|Edit").matches(Some("edit")));
        assert!(!h("Bash|Edit").matches(Some("read")));
        assert!(h("mcp__.*").matches(Some("mcp__github__issue")));
        assert!(!h("mcp__.*").matches(Some("bash")));
        assert!(hook(Event::Stop, None, "x").matches(None));
        // No value to match: the matcher is ignored.
        assert!(h("bash").matches(None));
        assert!(hook(Event::Stop, Some(".*"), "x").matches(None));
        assert!(hook(Event::UserPromptSubmit, Some("foo"), "x").matches(None));
    }

    #[tokio::test]
    async fn exit_codes_and_json() {
        let dir = tmp("run");
        let cancel = CancellationToken::new();
        let payload = tool_payload("bash", "t1", &json!({"command": "ls"}));
        // The hook sees the event on stdin and the project in its env.
        let h = Hooks::from_hooks(vec![hook(
            Event::PreToolUse,
            Some("bash"),
            "cat > stdin.json; printf %s \"$AGENTEX_PROJECT_DIR\" > env.txt",
        )]);
        let out = h
            .run(
                Event::PreToolUse,
                Some("bash"),
                &ctx(&dir),
                payload.clone(),
                &cancel,
            )
            .await;
        assert!(out.errors.is_empty() && !out.denies(), "{out:?}");
        let seen: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("stdin.json")).unwrap())
                .unwrap();
        assert_eq!(seen["hook_event_name"], "PreToolUse");
        assert_eq!(seen["tool_name"], "bash");
        assert_eq!(seen["tool_input"]["command"], "ls");
        assert_eq!(seen["permission_mode"], "default");
        assert_eq!(seen["session_id"], "s1");
        assert_eq!(
            std::fs::read_to_string(dir.join("env.txt")).unwrap(),
            dir.display().to_string()
        );

        let h = Hooks::from_hooks(vec![hook(Event::PreToolUse, None, "echo nope >&2; exit 2")]);
        let out = h
            .run(
                Event::PreToolUse,
                Some("bash"),
                &ctx(&dir),
                payload.clone(),
                &cancel,
            )
            .await;
        assert!(out.denies());
        assert!(out.block_reason("").contains("nope"), "{out:?}");

        let h = Hooks::from_hooks(vec![
            hook(
                Event::PreToolUse,
                None,
                r#"echo '{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"allow","updatedInput":{"command":"pwd"},"additionalContext":"ctx1"}}'"#,
            ),
            hook(
                Event::PreToolUse,
                None,
                r#"echo '{"additionalContext":"ctx2"}'"#,
            ),
        ]);
        let out = h
            .run(
                Event::PreToolUse,
                Some("bash"),
                &ctx(&dir),
                payload.clone(),
                &cancel,
            )
            .await;
        assert_eq!(out.permission, Some(Permission::Allow));
        assert_eq!(out.updated_input, Some(json!({"command": "pwd"})));
        assert_eq!(out.contexts, ["ctx1", "ctx2"]);

        // Failures are reported, and only block with on_error = "deny".
        let mut failing = hook(Event::PreToolUse, None, "echo boom >&2; exit 1");
        let h = Hooks::from_hooks(vec![failing.clone()]);
        let out = h
            .run(
                Event::PreToolUse,
                Some("bash"),
                &ctx(&dir),
                payload.clone(),
                &cancel,
            )
            .await;
        assert!(!out.denies());
        assert!(out.errors[0].contains("boom"), "{out:?}");
        failing.deny_on_error = true;
        let h = Hooks::from_hooks(vec![failing]);
        let out = h
            .run(
                Event::PreToolUse,
                Some("bash"),
                &ctx(&dir),
                payload.clone(),
                &cancel,
            )
            .await;
        assert!(out.denies());

        // Wrong event name in hookSpecificOutput is an error, not a decision.
        let h = Hooks::from_hooks(vec![hook(
            Event::PreToolUse,
            None,
            r#"echo '{"hookSpecificOutput":{"hookEventName":"Stop"}}'"#,
        )]);
        let out = h
            .run(
                Event::PreToolUse,
                Some("bash"),
                &ctx(&dir),
                payload,
                &cancel,
            )
            .await;
        assert_eq!(out.errors.len(), 1);

        let mut slow = hook(Event::Stop, None, "sleep 5");
        slow.timeout = Duration::from_millis(200);
        let h = Hooks::from_hooks(vec![slow]);
        let start = std::time::Instant::now();
        let out = h
            .run(Event::Stop, None, &ctx(&dir), json!({}), &cancel)
            .await;
        assert!(start.elapsed() < Duration::from_secs(3));
        assert!(out.errors[0].contains("timed out"), "{out:?}");
    }

    #[tokio::test]
    async fn lifecycle_outputs() {
        let dir = tmp("life");
        let cancel = CancellationToken::new();
        let h = Hooks::from_hooks(vec![hook(
            Event::UserPromptSubmit,
            None,
            r#"echo '{"continue":false,"stopReason":"no secrets"}'"#,
        )]);
        let out = h
            .run(
                Event::UserPromptSubmit,
                None,
                &ctx(&dir),
                json!({"prompt": "x"}),
                &cancel,
            )
            .await;
        assert!(out.blocked);
        assert_eq!(out.reason.as_deref(), Some("no secrets"));

        let h = Hooks::from_hooks(vec![hook(
            Event::Stop,
            None,
            r#"echo '{"decision":"block","reason":"run the tests"}'"#,
        )]);
        let out = h
            .run(Event::Stop, None, &ctx(&dir), json!({}), &cancel)
            .await;
        assert!(out.stop_continue && !out.blocked);
        assert_eq!(out.contexts, ["run the tests"]);

        let h = Hooks::from_hooks(vec![hook(
            Event::PermissionRequest,
            None,
            r#"echo '{"hookSpecificOutput":{"hookEventName":"PermissionRequest","decision":{"behavior":"allow"}}}'"#,
        )]);
        let out = h
            .run(
                Event::PermissionRequest,
                Some("bash"),
                &ctx(&dir),
                json!({}),
                &cancel,
            )
            .await;
        assert_eq!(
            out.request,
            Some(RequestDecision::Allow {
                updated_input: None
            })
        );
    }

    #[test]
    fn project_hooks_need_trust() {
        let dir = tmp("trust");
        let (user, project, trust) = (
            dir.join("user.toml"),
            dir.join("project.toml"),
            dir.join("trust.json"),
        );
        std::fs::write(&user, "[[hooks.Stop]]\nhooks = [{ command = \"u\" }]\n").unwrap();
        std::fs::write(&project, "[[hooks.Stop]]\nhooks = [{ command = \"p\" }]\n").unwrap();
        let mut h = Hooks::load_from(&user, &project, &trust, &dir).unwrap();
        assert_eq!(h.hooks.len(), 1);
        assert_eq!(h.untrusted()[0].display(), "Stop p");
        h.trust().unwrap();
        assert_eq!(h.hooks.len(), 2);

        let h = Hooks::load_from(&user, &project, &trust, &dir).unwrap();
        assert!(h.untrusted().is_empty());
        assert_eq!(h.hooks.len(), 2);

        // Trusting only the checks leaves the other hooks untrusted.
        std::fs::write(
            &project,
            "[verify]\nchecks = [\"c\"]\n[[hooks.Stop]]\nhooks = [{ command = \"q\" }]\n",
        )
        .unwrap();
        let mut h = Hooks::load_from(&user, &project, &trust, &dir).unwrap();
        assert_eq!(h.untrusted().len(), 2);
        h.trust_checks().unwrap();
        assert!(h.has_checks() && !h.has_untrusted_checks());
        assert_eq!(h.untrusted()[0].display(), "Stop q");
        let h = Hooks::load_from(&user, &project, &trust, &dir).unwrap();
        assert!(h.has_checks());
        assert_eq!(h.untrusted().len(), 1);

        // A changed command needs trust again.
        std::fs::write(&project, "[[hooks.Stop]]\nhooks = [{ command = \"p2\" }]\n").unwrap();
        let h = Hooks::load_from(&user, &project, &trust, &dir).unwrap();
        assert_eq!(h.untrusted().len(), 1);
    }

    #[test]
    fn context_text_is_recognized() {
        let t = context_text(Event::UserPromptSubmit, &["a".into(), "b".into()]).unwrap();
        assert_eq!(
            t,
            "UserPromptSubmit hook additional context: \n#1\na\n\n#2\nb"
        );
        assert!(is_context(&t));
        assert!(!is_context("hello"));
        assert!(context_text(Event::Stop, &[]).is_none());
    }
}
