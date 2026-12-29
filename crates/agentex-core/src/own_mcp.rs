//! The MCP servers the CLI engines have of their own: the ones the user set
//! up in Claude Code, Codex or Antigravity, and the ones a project declares
//! for that CLI. agentex only decides which of them an engine may run; the
//! CLI connects to them, signs in and keeps the credentials. No server of
//! one CLI reaches another.
//!
//! - The user's own servers follow a switch per CLI (`[inherit_mcp]`).
//! - A project's servers come from files a checkout brings, so each waits
//!   for the user's approval of that exact definition ([`Approvals`]),
//!   shared by the project's worktrees: a branch that changes one needs a
//!   new approval.
//! - agentex's own servers ([`crate::mcp`], [`crate::bridge`]) win a name.
//!
//! How each CLI is held to it differs: Claude Code reads none of its files
//! and is told the allowed servers over stdin; Codex reads its own and is
//! told which to leave off; Antigravity can't be told, so agentex doesn't
//! start it with a project server that isn't approved, and points it at a
//! data folder without the user's servers when they are off.
//!
//! Definitions can hold secrets: they are never logged, shown or put in
//! arguments ([`Server::summary`], [`Server::redact`]).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::config::ApiKind;

/// Names only agentex's bridge and Claude Code's artifacts server may use.
const RESERVED: [&str; 2] = [crate::bridge::SERVER, "claude-artifacts"];

/// Where claude.ai serves the account's connectors, which agentex excludes.
const CONNECTOR_HOST: &str = "mcp-proxy.anthropic.com";

/// The largest configuration file that is read. Claude Code's own holds the
/// history of every project.
const MAX_CONFIG: u64 = 64 << 20;

/// Folders in which Antigravity looks for a project's customizations.
const AGY_ROOTS: [&str; 4] = [".agents", ".agent", "_agents", "_agent"];

/// A CLI that has MCP servers of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Cli {
    ClaudeCode,
    Codex,
    Antigravity,
}

impl Cli {
    pub const ALL: [Cli; 3] = [Cli::ClaudeCode, Cli::Codex, Cli::Antigravity];

    /// The CLI that runs sessions of `api`, if one does.
    pub fn of(api: ApiKind) -> Option<Self> {
        match api {
            ApiKind::ClaudeCode => Some(Cli::ClaudeCode),
            ApiKind::Codex => Some(Cli::Codex),
            ApiKind::Antigravity => Some(Cli::Antigravity),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Cli::ClaudeCode => "Claude Code",
            Cli::Codex => "Codex",
            Cli::Antigravity => "Antigravity",
        }
    }

    /// Its key in the config file and the approvals.
    pub fn key(self) -> &'static str {
        match self {
            Cli::ClaudeCode => "claude_code",
            Cli::Codex => "codex",
            Cli::Antigravity => "antigravity",
        }
    }

    /// How the user signs in to its server `name`.
    pub fn sign_in(self, name: &str) -> String {
        match self {
            Cli::ClaudeCode => format!("run `claude mcp login {name}`"),
            Cli::Codex => format!("run `codex mcp login {name}`"),
            Cli::Antigravity => "run `agy` and use `/mcp`".into(),
        }
    }
}

/// Which CLIs use the servers the user set up in them (`[inherit_mcp]` of
/// the config file). By default the ones that did before there was a choice.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Inherit {
    pub claude_code: bool,
    pub codex: bool,
    pub antigravity: bool,
}

impl Default for Inherit {
    fn default() -> Self {
        Self {
            claude_code: false,
            codex: true,
            antigravity: true,
        }
    }
}

impl Inherit {
    pub(crate) const NONE: Inherit = Inherit {
        claude_code: false,
        codex: false,
        antigravity: false,
    };

    /// As the config file says now. None when it can't be read.
    pub fn load() -> Self {
        Self::load_from(&crate::permissions::user_file())
    }

    fn load_from(path: &Path) -> Self {
        #[derive(Default, Deserialize)]
        struct File {
            #[serde(default)]
            inherit_mcp: Inherit,
        }
        match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str::<File>(&text)
                .map(|f| f.inherit_mcp)
                .unwrap_or(Self::NONE),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(_) => Self::NONE,
        }
    }

    pub fn of(&self, cli: Cli) -> bool {
        match cli {
            Cli::ClaudeCode => self.claude_code,
            Cli::Codex => self.codex,
            Cli::Antigravity => self.antigravity,
        }
    }

    /// Writes the switch of `cli` to the config file, keeping the rest.
    pub fn save(cli: Cli, on: bool) -> Result<()> {
        Self::save_to(&crate::permissions::user_file(), cli, on)
    }

    fn save_to(path: &Path, cli: Cli, on: bool) -> Result<()> {
        let mut doc = crate::config::read_doc(path)?;
        let there = doc.get("inherit_mcp");
        if !there.is_some_and(toml_edit::Item::is_table_like) {
            doc["inherit_mcp"] = toml_edit::table();
        }
        doc["inherit_mcp"][cli.key()] = toml_edit::value(on);
        crate::config::write_doc(path, &doc)
    }
}

/// The switches and the files the servers are read from.
#[derive(Clone, Debug)]
pub struct Setup {
    pub inherit: Inherit,
    /// Claude Code's `.claude.json`.
    pub claude_file: PathBuf,
    /// Antigravity's data folder, `~/.gemini`.
    pub gemini_dir: PathBuf,
    /// Where the approvals are kept, and Antigravity's data folder without
    /// the user's servers.
    pub data_dir: PathBuf,
}

impl Setup {
    pub fn load() -> Self {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        let claude = std::env::var_os("CLAUDE_CONFIG_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.clone());
        Self {
            inherit: Inherit::load(),
            claude_file: claude.join(".claude.json"),
            gemini_dir: home.join(".gemini"),
            data_dir: crate::session::data_dir(),
        }
    }

    pub fn approvals(&self) -> Approvals {
        Approvals::load(self.data_dir.join("mcp-approvals.json"))
    }
}

/// Where a server is declared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    /// The user's own configuration, for every project.
    User,
    /// The user's own configuration, for this project (Claude Code's
    /// `local` scope).
    Local,
    /// A file of the project, which a checkout can bring.
    Project,
}

impl Scope {
    pub fn label(self) -> &'static str {
        match self {
            Scope::User => "user",
            Scope::Local => "local",
            Scope::Project => "project",
        }
    }
}

/// Whether the engine may run a server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Access {
    Ready,
    /// The CLI's switch is off.
    Off,
    /// Turned off in the CLI itself.
    Disabled,
    /// A project's, whose definition the user hasn't approved. `changed`:
    /// another definition of the same name was.
    NeedsApproval {
        changed: bool,
    },
    /// It can't be used, and why.
    Blocked(String),
}

/// One of a CLI's own servers.
#[derive(Clone, PartialEq)]
pub struct Server {
    pub cli: Cli,
    pub name: String,
    pub scope: Scope,
    /// The file that declares it.
    pub source: PathBuf,
    pub access: Access,
    definition: Value,
}

/// Without the definition, which can hold secrets.
impl std::fmt::Debug for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Server")
            .field("cli", &self.cli)
            .field("name", &self.name)
            .field("scope", &self.scope)
            .field("access", &self.access)
            .finish_non_exhaustive()
    }
}

impl Server {
    fn new(cli: Cli, name: &str, scope: Scope, source: &Path, definition: Value) -> Self {
        Self {
            cli,
            name: name.to_string(),
            scope,
            source: source.to_path_buf(),
            access: Access::Ready,
            definition,
        }
    }

    pub fn ready(&self) -> bool {
        self.access == Access::Ready
    }

    /// How it is, in a few words: whether it may run and, if it does, how
    /// the last session in `cwd` that ran it found it.
    pub fn state(&self, cwd: &Path) -> String {
        match &self.access {
            Access::Off => "off".into(),
            Access::Disabled => format!("disabled in {}", self.cli.label()),
            Access::NeedsApproval { changed: false } => "needs your approval".into(),
            Access::NeedsApproval { changed: true } => "changed, needs your approval".into(),
            Access::Blocked(why) => why.clone(),
            Access::Ready => match status(self, cwd) {
                Some(Status::Connected) => "connected".into(),
                Some(Status::Connecting) => "connecting".into(),
                Some(Status::NeedsSignIn) => {
                    format!("needs sign-in: {}", self.cli.sign_in(&self.label()))
                }
                Some(Status::Failed(e)) if e.is_empty() => "failed".into(),
                Some(Status::Failed(e)) => format!("failed: {e}"),
                None if self.cli == Cli::Antigravity => "allowed, status not reported".into(),
                None => "not started".into(),
            },
        }
    }

    /// Identifies the exact definition, whatever the order of its keys.
    fn fingerprint(&self) -> String {
        let mut text = String::new();
        canonical(&self.definition, &mut text);
        format!("{:x}", Sha256::digest(text.as_bytes()))
    }

    /// Its name, as it can be shown.
    pub fn label(&self) -> String {
        plain(&self.name)
    }

    /// What it runs or connects to, for the user. Of the user's own servers,
    /// what may be a secret is left out: values of environment variables and
    /// headers, and arguments that look like one. A project's is shown
    /// whole, as the user decides by it, but for the literal values of
    /// variables and headers named like secrets.
    pub fn summary(&self) -> String {
        let d = &self.definition;
        let whole = self.scope == Scope::Project;
        let mut parts = Vec::new();
        let mut shown = vec!["enabled", "disabled"];
        if let Some(command) = d["command"].as_str() {
            shown.push("command");
            let mut line = command.to_string();
            let args = d["args"].as_array();
            if d["args"].is_null() || args.is_some_and(|a| a.iter().all(Value::is_string)) {
                shown.push("args");
                let mut after_flag = false;
                for arg in strings(&d["args"]) {
                    let (masked, flag) = mask(arg, after_flag);
                    line.push(' ');
                    line.push_str(if whole { arg } else { &masked });
                    after_flag = flag;
                }
            }
            parts.push(line);
        }
        for key in URL_KEYS {
            if let Some(url) = d[key].as_str() {
                shown.push(key);
                parts.push(if whole { url.into() } else { bare_url(url) });
            }
        }
        // The type tells which of the two a definition with both uses.
        if parts.len() < 2 {
            shown.push("type");
        }
        if parts.is_empty() {
            parts.push("an unreadable definition".into());
        }
        for (key, what) in [
            ("env", "env"),
            ("headers", "headers"),
            ("http_headers", "headers"),
        ] {
            let Some(values) = d[key].as_object() else {
                continue;
            };
            shown.push(key);
            let values: Vec<String> = values
                .iter()
                .map(|(name, v)| match whole {
                    true if hides_secret(name, v) => format!("{name}=•••"),
                    true => format!("{name}={}", v.as_str().map_or(v.to_string(), String::from)),
                    false => name.clone(),
                })
                .collect();
            if !values.is_empty() {
                parts.push(format!("{what}: {}", values.join(", ")));
            }
        }
        let rest = d
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(k, v)| !shown.contains(&k.as_str()) && !v.is_null());
        if whole {
            parts.extend(rest.map(|(k, v)| match shown_value(k, v, false) {
                Value::String(s) => format!("{k}: {s}"),
                v => format!("{k}: {v}"),
            }));
        } else {
            let rest: Vec<&str> = rest.map(|(k, _)| k.as_str()).collect();
            if !rest.is_empty() {
                parts.push(format!("also sets {}", rest.join(", ")));
            }
        }
        plain(&parts.join(" · "))
    }

    /// `text` (an error of the CLI about this server) without the secrets
    /// of its definition.
    pub fn redact(&self, text: &str) -> String {
        let d = &self.definition;
        let mut secrets: Vec<String> = Vec::new();
        for key in ["env", "headers", "http_headers"] {
            for value in d[key].as_object().into_iter().flat_map(|m| m.values()) {
                let Some(value) = value.as_str() else {
                    continue;
                };
                secrets.push(value.into());
                // `Bearer <token>`: the token alone too.
                secrets.extend(value.split_whitespace().map(String::from));
            }
        }
        let mut after_flag = false;
        for arg in strings(&d["args"]) {
            let (shown, flag) = mask(arg, after_flag);
            if shown != arg {
                secrets.push(arg.into());
                secrets.extend(arg.split_once('=').map(|(_, v)| v.to_string()));
                secrets.extend(url_secrets(arg));
            }
            after_flag = flag;
        }
        if let Some(url) = url_of(d) {
            secrets.push(url.into());
            secrets.extend(url_secrets(url));
        }
        secrets.retain(|s| s.len() >= 6);
        // The longest first, so none is cut by a shorter one inside it.
        secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
        let mut out = text.to_string();
        for s in secrets {
            out = out.replace(&s, "•••");
        }
        let line = out.lines().next().unwrap_or("").trim();
        let line = crate::provider::truncate(line, 200);
        plain(line.trim_end_matches([' ', ':', '.', ',']))
    }
}

/// The password and the query's values of the URL in `text`.
fn url_secrets(text: &str) -> Vec<String> {
    let start = text
        .find("://")
        .map(|at| text[..at].rfind('=').map_or(0, |eq| eq + 1));
    let Some(url) = start.and_then(|at| url::Url::parse(&text[at..]).ok()) else {
        return Vec::new();
    };
    // As written, and decoded.
    let raw = url.query().into_iter().flat_map(|q| q.split('&'));
    raw.map(|p| p.split_once('=').map_or(p, |(_, v)| v).to_string())
        .chain(url.query_pairs().map(|(_, v)| v.into_owned()))
        .chain(url.password().map(String::from))
        .chain(
            url.path()
                .split('/')
                .filter(|p| opaque(p))
                .map(String::from),
        )
        .collect()
}

fn strings(v: &Value) -> impl Iterator<Item = &str> {
    v.as_array().into_iter().flatten().filter_map(Value::as_str)
}

/// The keys the CLIs take a URL from.
const URL_KEYS: [&str; 3] = ["url", "serverUrl", "server_url"];

fn url_of(d: &Value) -> Option<&str> {
    URL_KEYS.into_iter().find_map(|k| d[k].as_str())
}

/// `s` with what could disguise it (control characters, terminal escapes,
/// changes of writing direction) written out: names and definitions come
/// from files of a checkout.
fn plain(s: &str) -> String {
    let hides = |c: char| {
        c.is_control()
            || matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
    };
    s.chars()
        .map(|c| match hides(c) {
            true => c.escape_unicode().to_string(),
            false => c.to_string(),
        })
        .collect()
}

/// Whether something of this name holds a secret.
fn secret_name(s: &str) -> bool {
    let s = s.to_lowercase();
    [
        "token",
        "secret",
        "password",
        "passwd",
        "key",
        "auth",
        "credential",
    ]
    .iter()
    .any(|w| s.contains(w))
}

/// Whether `v`, a value of a project's definition, is a literal secret by
/// its name, and not a reference to one of the user's (`${NAME}`): that one
/// is shown for the approval, as the server would get it.
fn hides_secret(name: &str, v: &Value) -> bool {
    secret_name(name) && !v.as_str().is_some_and(|s| s.contains('$'))
}

/// The value of another key of a project's definition, for its approval,
/// without literal secrets. A key that names where a secret comes from
/// (`bearer_token_env_var`, `env_http_headers`, `authProviderType`) or goes
/// to (`authServerMetadataUrl`) holds a reference, and so does what is in
/// it.
fn shown_value(key: &str, v: &Value, reference: bool) -> Value {
    let k = key.to_lowercase();
    let reference = reference
        || k.starts_with("env_")
        || [
            "env_var", "env_vars", "envvar", "type", "provider", "helper", "command", "file",
            "path", "url", "uri", "endpoint", "resource",
        ]
        .iter()
        .any(|end| k.ends_with(end));
    match v {
        Value::Object(m) => m
            .iter()
            .map(|(k, v)| (k.clone(), shown_value(k, v, reference)))
            .collect::<Map<_, _>>()
            .into(),
        Value::Array(a) => a.iter().map(|v| shown_value(key, v, reference)).collect(),
        Value::Null | Value::Bool(_) => v.clone(),
        _ if !reference && hides_secret(key, v) => json!("•••"),
        _ => v.clone(),
    }
}

/// The text of a configuration file, which may come from a checkout: only a
/// regular file of a sane size, as a link can point at a device. `Err` if
/// it is there but isn't one.
fn config_text(path: &Path) -> std::result::Result<Option<String>, ()> {
    use std::io::Read;
    let Ok(meta) = std::fs::metadata(path) else {
        return Ok(None);
    };
    if !meta.is_file() || meta.len() > MAX_CONFIG {
        return Err(());
    }
    let mut bytes = Vec::new();
    let file = std::fs::File::open(path).map_err(|_| ())?;
    file.take(MAX_CONFIG)
        .read_to_end(&mut bytes)
        .map_err(|_| ())?;
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

/// Whether `s` reads as a token: a long run of letters and digits.
fn opaque(s: &str) -> bool {
    s.len() >= 20
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        && s.chars().any(|c| c.is_ascii_digit())
        && s.chars().any(|c| c.is_ascii_alphabetic())
}

/// `url` without what can hold a secret: its user, query and fragment, and
/// the parts of its path that read as a token.
fn bare_url(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(mut u) => {
            let _ = u.set_username("");
            let _ = u.set_password(None);
            let had_query = u.query().is_some();
            u.set_query(None);
            u.set_fragment(None);
            let mut shown = u.to_string();
            for part in u.path().split('/').filter(|p| opaque(p)) {
                shown = shown.replace(part, "•••");
            }
            format!("{shown}{}", if had_query { "?…" } else { "" })
        }
        // Not a plain URL (`${HOST}/mcp`): what comes before a query.
        Err(_) => url.split(['?', '@']).next().unwrap_or("").to_string(),
    }
}

/// `arg` as it can be shown, and whether the next one is its secret value.
fn mask(arg: &str, after_flag: bool) -> (String, bool) {
    if after_flag && !arg.starts_with('-') {
        return ("•••".into(), false);
    }
    // Only a `=` before any URL sets a name: the rest are the URL's own.
    let url_at = arg.find("://").unwrap_or(arg.len());
    if let Some((name, value)) = arg.split_once('=')
        && name.len() < url_at
    {
        if secret_name(name) {
            return (format!("{name}=•••"), false);
        }
        if url_at < arg.len() {
            return (format!("{name}={}", bare_url(value)), false);
        }
    }
    if url_at < arg.len() {
        return (bare_url(arg), false);
    }
    if arg.starts_with('-') {
        return (arg.into(), secret_name(arg));
    }
    if secret_name(arg) && arg.contains(':') {
        return ("•••".into(), false);
    }
    match opaque(arg) {
        true => ("•••".into(), false),
        false => (arg.into(), false),
    }
}

/// `v` as JSON with sorted keys and no nulls.
fn canonical(v: &Value, out: &mut String) {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().filter(|k| !m[*k].is_null()).collect();
            keys.sort();
            out.push('{');
            for k in keys {
                out.push_str(&json!(k).to_string());
                out.push(':');
                canonical(&m[k], out);
                out.push(',');
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for i in items {
                canonical(i, out);
                out.push(',');
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

/// `name` as the CLIs take agentex's servers: letters, digits, `-`, `_`.
pub(crate) fn clean_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn reserved(name: &str) -> bool {
    let name = clean_name(name).to_lowercase();
    RESERVED.contains(&name.as_str())
}

/// Whether it is one of the claude.ai account's connectors, by the name or
/// the transport Claude Code gives them.
fn connector(name: &str, d: &Value) -> bool {
    let name = clean_name(name).to_lowercase();
    name.starts_with("claude_ai_")
        || d["type"] == "claudeai-proxy"
        || url_of(d)
            .and_then(|u| url::Url::parse(u).ok())
            .is_some_and(|u| u.host_str() == Some(CONNECTOR_HOST))
}

const RESERVED_NOTE: &str = "The name is reserved for agentex. Rename the server.";
const MANAGED_NOTE: &str = "agentex has a server with this name, which is used instead.";

/// Sets the access of `s`. `managed`: the names of agentex's servers;
/// `on`: whether its CLI uses its own servers.
fn decide(s: &mut Server, managed: &[String], on: bool, approved: &ProjectApprovals) {
    if matches!(s.access, Access::Blocked(_)) {
        return;
    }
    s.access = if reserved(&s.name) {
        Access::Blocked(RESERVED_NOTE.into())
    } else if connector(&s.name, &s.definition) {
        Access::Blocked("claude.ai connectors are not used in agentex.".into())
    } else if managed.contains(&clean_name(&s.name)) {
        Access::Blocked(MANAGED_NOTE.into())
    } else if s.access == Access::Disabled {
        Access::Disabled
    } else if !on {
        Access::Off
    } else if s.scope == Scope::Project {
        approved.access(s)
    } else {
        Access::Ready
    };
}

/// The project definitions the user approved: hashes, by project, CLI and
/// name. Unreadable, it approves nothing.
pub struct Approvals {
    path: PathBuf,
    projects: BTreeMap<String, BTreeMap<String, Vec<String>>>,
}

/// The approvals of one project.
struct ProjectApprovals(BTreeMap<String, Vec<String>>);

impl ProjectApprovals {
    fn access(&self, s: &Server) -> Access {
        match self.0.get(&approval_key(s)) {
            Some(known) if known.contains(&s.fingerprint()) => Access::Ready,
            known => Access::NeedsApproval {
                changed: known.is_some(),
            },
        }
    }
}

fn approval_key(s: &Server) -> String {
    format!("{}:{}", s.cli.key(), s.name)
}

/// Approvals are read, changed and written whole: one at a time.
static APPROVING: Mutex<()> = Mutex::new(());

impl Approvals {
    fn load(path: PathBuf) -> Self {
        let projects = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        Self { path, projects }
    }

    /// Those of the project `cwd` is in, its worktrees included.
    fn project(&self, cwd: &Path) -> ProjectApprovals {
        // Without any, git isn't asked which project it is.
        if self.projects.is_empty() {
            return ProjectApprovals(BTreeMap::new());
        }
        let key = crate::permissions::project_key(cwd);
        ProjectApprovals(self.projects.get(&key).cloned().unwrap_or_default())
    }

    fn change(
        setup: &Setup,
        cwd: &Path,
        f: impl FnOnce(&mut BTreeMap<String, Vec<String>>),
    ) -> Result<()> {
        let _one = APPROVING.lock().unwrap_or_else(|e| e.into_inner());
        let mut all = setup.approvals();
        let key = crate::permissions::project_key(cwd);
        let project = all.projects.entry(key.clone()).or_default();
        f(project);
        if project.is_empty() {
            all.projects.remove(&key);
        }
        if let Some(dir) = all.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = all.path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(&all.projects)?)?;
        std::fs::rename(&tmp, &all.path).with_context(|| format!("writing {}", all.path.display()))
    }

    /// Lets the project of `cwd` run exactly this definition of `s`.
    pub fn approve(setup: &Setup, cwd: &Path, s: &Server) -> Result<()> {
        if s.scope != Scope::Project {
            bail!("only a project's servers need approval");
        }
        Self::change(setup, cwd, |project| {
            let known = project.entry(approval_key(s)).or_default();
            let print = s.fingerprint();
            if !known.contains(&print) {
                known.push(print);
            }
        })
    }

    /// Takes back every approval of the name of `s` in the project.
    pub fn revoke(setup: &Setup, cwd: &Path, s: &Server) -> Result<()> {
        Self::change(setup, cwd, |project| {
            project.remove(&approval_key(s));
        })
    }
}

/// `cwd` and the folders above it, as far as its git checkout's root.
/// `cwd` alone outside git.
fn folders(cwd: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for dir in cwd.ancestors() {
        out.push(dir.to_path_buf());
        if dir.join(".git").exists() {
            return out;
        }
    }
    vec![cwd.to_path_buf()]
}

// ---------------------------------------------------------------------------
// Claude Code
// ---------------------------------------------------------------------------

/// Claude Code's servers for a session in `cwd`: of `.claude.json` (the
/// user's, and those it keeps for this project alone) and of the checkout's
/// `.mcp.json`. A usable one hides the next of its name, in that order: the
/// project's alone, the checkout's, the user's.
pub fn claude_code(setup: &Setup, cwd: &Path, managed: &[String]) -> Vec<Server> {
    let cli = Cli::ClaudeCode;
    let file: Value = std::fs::read_to_string(&setup.claude_file)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    let projects = &file["projects"];
    // Claude Code keeps a worktree's choices with its main checkout.
    let project = if projects.as_object().is_some_and(|p| !p.is_empty()) {
        &projects[crate::permissions::project_key(cwd)]
    } else {
        &Value::Null
    };
    let mut found = Vec::new();
    let mut add = |scope, source: &Path, map: &Value| {
        for (name, d) in map.as_object().into_iter().flatten() {
            let mut s = Server::new(cli, name, scope, source, d.clone());
            let off = |key: &str| strings(&project[key]).any(|n| n == name);
            if off("disabledMcpServers")
                || (scope == Scope::Project && off("disabledMcpjsonServers"))
            {
                s.access = Access::Disabled;
            } else if let Err(e) = claude_usable(name, d) {
                s.access = Access::Blocked(e);
            }
            found.push(s);
        }
    };
    add(Scope::Local, &setup.claude_file, &project["mcpServers"]);
    for dir in folders(cwd) {
        let path = dir.join(".mcp.json");
        if let Ok(Some(text)) = config_text(&path) {
            let v: Value = serde_json::from_str(&text).unwrap_or_default();
            add(Scope::Project, &path, &v["mcpServers"]);
        }
    }
    add(Scope::User, &setup.claude_file, &file["mcpServers"]);

    let approved = setup.approvals().project(cwd);
    let mut used: Vec<(String, Scope)> = Vec::new();
    for s in &mut found {
        decide(s, managed, setup.inherit.of(cli), &approved);
        if !s.ready() {
            continue;
        }
        match used.iter().find(|(n, _)| *n == s.name) {
            Some((_, scope)) => {
                s.access = Access::Blocked(format!(
                    "The {} server with this name is used instead.",
                    scope.label()
                ));
            }
            None => used.push((s.name.clone(), s.scope)),
        }
    }
    found
}

/// Whether Claude Code can be given a definition.
fn claude_usable(name: &str, d: &Value) -> std::result::Result<(), String> {
    if name.is_empty() || clean_name(name) != name {
        return Err("Its name may only have letters, digits, - and _.".into());
    }
    let has = |k: &str| d[k].as_str().is_some_and(|s| !s.trim().is_empty());
    match d["type"].as_str().unwrap_or("stdio") {
        "stdio" if has("command") => Ok(()),
        "http" | "streamable-http" | "sse" | "ws" if has("url") => Ok(()),
        "stdio" | "http" | "streamable-http" | "sse" | "ws" => {
            Err("Its definition is incomplete.".into())
        }
        other => Err(format!("Servers of type \"{other}\" can't be used here.")),
    }
}

/// The usable ones as the `servers` of a `mcp_set_servers` request.
pub(crate) fn claude_set(servers: &[Server]) -> Value {
    Value::Object(
        servers
            .iter()
            .filter(|s| s.ready())
            .map(|s| {
                let mut d = s.definition.clone();
                if d["type"].is_null() {
                    d["type"] = json!("stdio");
                }
                (s.name.clone(), d)
            })
            .collect(),
    )
}

// ---------------------------------------------------------------------------
// Codex
// ---------------------------------------------------------------------------

/// Codex's servers, from its answer to `config/read` with the layers of
/// `cwd`: Codex reads and merges its own files. A server a project's layer
/// has a say in is the project's, also when it only changes one of the
/// user's.
pub fn codex(setup: &Setup, cwd: &Path, managed: &[String], read: &Value) -> Vec<Server> {
    let layers: Vec<&Value> = read["layers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|l| l["disabledReason"].is_null())
        .collect();
    let approved = setup.approvals().project(cwd);
    let effective = read["config"]["mcp_servers"].as_object();
    effective
        .into_iter()
        .flatten()
        .map(|(name, merged)| {
            let in_layers: Vec<&Value> = layers
                .iter()
                .copied()
                .filter(|l| !l["config"]["mcp_servers"][name].is_null())
                .collect();
            let project = in_layers.iter().find(|l| l["name"]["type"] == "project");
            let from = project.or(in_layers.first());
            let source = from.map(|l| &l["name"]).map_or(PathBuf::new(), |n| {
                match n["dotCodexFolder"].as_str() {
                    Some(dir) => Path::new(dir).join("config.toml"),
                    None => PathBuf::from(n["file"].as_str().unwrap_or("")),
                }
            });
            let scope = if project.is_some() {
                Scope::Project
            } else {
                Scope::User
            };
            // Without the defaults Codex fills in: another version's would
            // read as another definition.
            let mut definition = merged.clone();
            if let Some(d) = definition.as_object_mut() {
                d.retain(|key, _| {
                    in_layers
                        .iter()
                        .any(|l| !l["config"]["mcp_servers"][name][key].is_null())
                });
            }
            let mut s = Server::new(Cli::Codex, name, scope, &source, definition);
            if merged["enabled"] == false {
                s.access = Access::Disabled;
            }
            decide(&mut s, managed, setup.inherit.of(Cli::Codex), &approved);
            s
        })
        .collect()
}

/// Whether a checkout has Codex configuration that may declare servers: for
/// a Codex that can't list them.
pub(crate) fn codex_project_files(cwd: &Path) -> bool {
    folders(cwd)
        .iter()
        .any(|d| d.join(".codex").join("config.toml").exists())
}

// ---------------------------------------------------------------------------
// Antigravity
// ---------------------------------------------------------------------------

/// Antigravity's servers for a session in `cwd`: of its data folder, and of
/// the customization folders of the checkout, its plugins included.
pub fn antigravity(setup: &Setup, cwd: &Path) -> Vec<Server> {
    let cli = Cli::Antigravity;
    let mut found = Vec::new();
    agy_file(
        &setup.gemini_dir.join("config").join("mcp_config.json"),
        Scope::User,
        None,
        &mut found,
    );
    let dirs = folders(cwd);
    let root = dirs.last().cloned().unwrap_or_else(|| cwd.to_path_buf());
    for dir in &dirs {
        for name in AGY_ROOTS {
            let custom = dir.join(name);
            if !custom.is_dir() {
                continue;
            }
            agy_file(
                &custom.join("mcp_config.json"),
                Scope::Project,
                None,
                &mut found,
            );
            let mut plugins = children(&custom.join("plugins"));
            agy_registered(
                &custom.join("plugins.json"),
                dir,
                &root,
                0,
                &mut plugins,
                &mut found,
            );
            plugins.sort();
            plugins.dedup();
            for plugin in plugins {
                let id = plugin.file_name().map(|n| n.to_string_lossy().into_owned());
                for file in ["mcp_config.json", "mcp.json"] {
                    agy_file(
                        &plugin.join(file),
                        Scope::Project,
                        id.as_deref(),
                        &mut found,
                    );
                }
            }
        }
    }
    let approved = setup.approvals().project(cwd);
    let on = setup.inherit.of(cli);
    for s in &mut found {
        // A project's can't be left out, so its approval alone decides.
        // Even one marked disabled is started (only its tools are hidden).
        let on = on || s.scope == Scope::Project;
        // It gives agentex's server another name when theirs has it, so
        // both work.
        decide(s, &[], on, &approved);
    }
    // One server can't be left out: a name that would pass for agentex's
    // leaves out all of the user's.
    let clash = found
        .iter()
        .any(|s| s.scope == Scope::User && matches!(s.access, Access::Blocked(_)));
    if clash {
        for s in &mut found {
            if s.scope == Scope::User && s.ready() {
                s.access = Access::Blocked(
                    "Left out with the server whose name is reserved. Rename that one.".into(),
                );
            }
        }
    }
    found
}

fn children(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect()
}

/// The folders a `plugins.json` registers that can be plugins: each entry
/// and what is directly in it, whatever its filters say. Only inside the
/// checkout, however the path is written: Antigravity (1.6.5) loads no
/// others. A file that can't be read counts as a server (`unread`), as what
/// Antigravity may find in it is unknown.
fn agy_registered(
    file: &Path,
    dir: &Path,
    root: &Path,
    depth: u8,
    out: &mut Vec<PathBuf>,
    unread: &mut Vec<Server>,
) {
    let text = match config_text(file) {
        Ok(Some(text)) => text,
        Ok(None) => return,
        Err(()) => {
            unread.push(agy_unread("plugins.json", Scope::Project, file));
            return;
        }
    };
    if text.trim().is_empty() {
        return;
    }
    let Some(v) = lenient_json(&text) else {
        let (cli, name) = (Cli::Antigravity, "plugins.json");
        unread.push(Server::new(cli, name, Scope::Project, file, json!(text)));
        return;
    };
    let inside = |path: &str| -> Vec<PathBuf> {
        let real = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let home = path.strip_prefix("~/").zip(dirs::home_dir());
        // A link in the checkout counts, wherever it leads.
        let link = |p: &Path| {
            p.starts_with(root)
                && !p
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
        };
        [
            Some(dir.join(path)),
            Some(root.join(path)),
            home.map(|(rest, home)| home.join(rest)),
        ]
        .into_iter()
        .flatten()
        .filter_map(|p| Some((std::fs::canonicalize(&p).ok()?, p)))
        .filter(|(to, p)| to.starts_with(&real) || link(p))
        .map(|(to, _)| to)
        .collect()
    };
    let paths = |key: &str| -> Vec<String> {
        v[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|e| e["path"].as_str().map(String::from))
            .collect()
    };
    for path in paths("entries") {
        for p in inside(&path) {
            out.extend(children(&p));
            out.extend(children(&p.join("plugins")));
            out.push(p);
        }
    }
    if depth < 5 {
        for path in paths("inherits") {
            for p in inside(&path) {
                agy_registered(&p, dir, root, depth + 1, out, unread);
            }
        }
    }
}

/// Stands for the servers of a file that can't be read.
fn agy_unread(name: &str, scope: Scope, path: &Path) -> Server {
    let mut s = Server::new(Cli::Antigravity, name, scope, path, Value::Null);
    s.access = Access::Blocked("The file can't be read.".into());
    s
}

/// Adds the servers of an `mcp_config.json`. One that can't be read as JSON
/// counts as a server of its own, so what Antigravity may read in it still
/// needs approval.
fn agy_file(path: &Path, scope: Scope, plugin: Option<&str>, out: &mut Vec<Server>) {
    let cli = Cli::Antigravity;
    let named = |name: &str| match plugin {
        Some(p) => format!("{p}:{name}"),
        None => name.to_string(),
    };
    let text = match config_text(path) {
        Ok(Some(text)) => text,
        Ok(None) => return,
        Err(()) => return out.push(agy_unread(&named("mcp_config.json"), scope, path)),
    };
    if text.trim().is_empty() {
        return;
    }
    let servers = lenient_json(&text).filter(Value::is_object);
    let Some(servers) = servers else {
        let mut s = Server::new(cli, &named("mcp_config.json"), scope, path, json!(text));
        if scope == Scope::User {
            s.access = Access::Blocked("The file isn't valid JSON.".into());
        }
        out.push(s);
        return;
    };
    for (name, d) in servers["mcpServers"].as_object().into_iter().flatten() {
        let mut s = Server::new(cli, &named(name), scope, path, d.clone());
        if d["disabled"] == true && scope == Scope::User {
            s.access = Access::Disabled;
        }
        // A plugin's name hides one that is reserved.
        if reserved(name) {
            s.access = Access::Blocked(RESERVED_NOTE.into());
        }
        out.push(s);
    }
}

/// JSON with what Antigravity also takes: a byte order mark, comments and
/// trailing commas.
fn lenient_json(text: &str) -> Option<Value> {
    let text = text.trim_start_matches('\u{feff}');
    if let Ok(v) = serde_json::from_str(text) {
        return Some(v);
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            match c {
                '\\' => out.extend(chars.next()),
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match (c, chars.peek()) {
            ('"', _) => {
                in_string = true;
                out.push(c);
            }
            ('/', Some('/')) => while chars.next_if(|&c| c != '\n').is_some() {},
            ('/', Some('*')) => {
                chars.next();
                let mut last = ' ';
                for c in chars.by_ref() {
                    if last == '*' && c == '/' {
                        break;
                    }
                    last = c;
                }
            }
            (']' | '}', _) => {
                let end = out.trim_end().len();
                if out[..end].ends_with(',') {
                    out.truncate(end - 1);
                }
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    serde_json::from_str(&out).ok()
}

/// Why Antigravity can't run in a folder with these servers: it starts a
/// project's by itself, and has no way to leave one out.
pub(crate) fn agy_refusal(servers: &[Server]) -> Option<String> {
    let bad: Vec<String> = servers
        .iter()
        .filter(|s| s.scope == Scope::Project && !s.ready())
        .map(|s| match &s.access {
            Access::Blocked(why) => format!("{} ({why})", s.label()),
            Access::NeedsApproval { changed: true } => {
                format!("{} (its definition changed)", s.label())
            }
            _ => s.label(),
        })
        .collect();
    (!bad.is_empty()).then(|| {
        format!(
            "Antigravity wasn't started: this project declares MCP servers you haven't approved, \
             and Antigravity would run them without asking: {}. Review them in Settings › MCP \
             servers (`/mcp approve <name>` in the terminal), or use another engine.",
            bad.join(", ")
        )
    })
}

/// Whether the user's servers must be kept from Antigravity.
pub(crate) fn agy_isolated(setup: &Setup, servers: &[Server]) -> bool {
    !setup.inherit.antigravity
        || servers
            .iter()
            .any(|s| s.scope == Scope::User && matches!(s.access, Access::Blocked(_)))
}

/// Antigravity's data folder without the user's servers: links to
/// everything in the real one (its login, conversations and settings), but
/// an empty `mcp_config.json`. Made again at each start, so new entries are
/// linked too, and what Antigravity wrote in place of a link goes to the
/// real folder, where it would have written it.
///
/// Sessions share the folder: each holds the returned lock while it runs,
/// and nothing is moved out from under one.
pub(crate) fn agy_data_without_servers(setup: &Setup) -> Result<(PathBuf, std::fs::File)> {
    let dir = setup.data_dir.join("antigravity-without-mcp");
    let config = dir.join("config");
    std::fs::create_dir_all(&config)?;
    let real = &setup.gemini_dir;
    let lock = std::fs::File::create(dir.with_extension("lock"))?;
    if lock.try_lock().is_ok() {
        take_back(&dir, real, "config");
        take_back(&config, &real.join("config"), "mcp_config.json");
        lock.unlock()?;
    } else {
        level(&dir, real, "config");
        level(&config, &real.join("config"), "mcp_config.json");
    }
    lock.lock_shared()?;
    link_entries(real, &dir, "config")?;
    link_entries(&real.join("config"), &config, "mcp_config.json")?;
    let file = config.join("mcp_config.json");
    // Never through a link to the user's own.
    if file.is_symlink() {
        std::fs::remove_file(&file)?;
    }
    std::fs::write(&file, "{\"mcpServers\":{}}\n")?;
    Ok((dir, lock))
}

/// Moves what Antigravity wrote in `dir` instead of through a link to the
/// folder the links point at (`real`), unless that one changed later. Best
/// effort: what can't be moved stays.
fn take_back(dir: &Path, real: &Path, except: &str) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let (ours, name) = (entry.path(), entry.file_name());
        if name == except || ours.is_symlink() {
            continue;
        }
        let theirs = real.join(&name);
        if !theirs.exists() {
            let _ = std::fs::rename(&ours, &theirs);
            continue;
        }
        if !ours.is_file() || !theirs.is_file() {
            continue;
        }
        if changed(&ours) <= changed(&theirs) || replace(&theirs, &ours).is_ok() {
            let _ = std::fs::remove_file(&ours);
        }
    }
}

/// While a session uses `dir`, gives the files that are both there and in
/// `real` the contents that changed last, and moves none.
fn level(dir: &Path, real: &Path, except: &str) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let (ours, name) = (entry.path(), entry.file_name());
        let theirs = real.join(&name);
        if name == except || ours.is_symlink() || !ours.is_file() || !theirs.is_file() {
            continue;
        }
        let _ = match changed(&ours).cmp(&changed(&theirs)) {
            std::cmp::Ordering::Greater => replace(&theirs, &ours),
            std::cmp::Ordering::Less => replace(&ours, &theirs),
            std::cmp::Ordering::Equal => Ok(()),
        };
    }
}

fn changed(path: &Path) -> Option<std::time::SystemTime> {
    path.metadata().and_then(|m| m.modified()).ok()
}

/// Gives `path` the contents, permissions and date of `with`, at once.
fn replace(path: &Path, with: &Path) -> std::io::Result<()> {
    // Beside the file itself, which may be a link of the user's.
    let path = std::fs::canonicalize(path)?;
    let new = path.with_extension(format!("agentex-{}", std::process::id()));
    let made = std::fs::copy(with, &new).and_then(|_| {
        if let Some(at) = changed(with) {
            let file = std::fs::File::options().write(true).open(&new)?;
            file.set_modified(at)?;
        }
        std::fs::rename(&new, &path)
    });
    if made.is_err() {
        let _ = std::fs::remove_file(&new);
    }
    made
}

/// Links every entry of `from` into `to`, but `except`.
fn link_entries(from: &Path, to: &Path, except: &str) -> Result<()> {
    for entry in std::fs::read_dir(from).into_iter().flatten().flatten() {
        if entry.file_name() == except {
            continue;
        }
        let link = to.join(entry.file_name());
        if link.is_symlink() {
            if std::fs::read_link(&link).is_ok_and(|t| t == entry.path()) {
                continue;
            }
            std::fs::remove_file(&link)?;
        } else if link.exists() {
            // What [`take_back`] couldn't move.
            continue;
        }
        #[cfg(unix)]
        match std::os::unix::fs::symlink(entry.path(), &link) {
            // Another session made it meanwhile.
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            r => r.with_context(|| format!("linking {}", link.display()))?,
        }
        #[cfg(not(unix))]
        bail!("leaving out Antigravity's servers isn't supported on this system");
    }
    Ok(())
}

/// The name agentex gave a server Antigravity shows as `shown`: when one of
/// the CLI's own has the name, it runs agentex's as `<name>_<8 hex digits>`.
/// Never agentex's bridge, whose name no other server may have.
pub(crate) fn agy_managed_name<'a>(shown: &'a str, managed: &[String], own: &[Server]) -> &'a str {
    match shown.rsplit_once('_') {
        Some((name, hash))
            if hash.len() == 8
                && hash.chars().all(|c| c.is_ascii_hexdigit())
                && managed.iter().any(|m| m == name)
                && own.iter().any(|s| s.name == name)
                && !own.iter().any(|s| s.name == shown) =>
        {
            name
        }
        _ => shown,
    }
}

// ---------------------------------------------------------------------------
// Connection status
// ---------------------------------------------------------------------------

/// How a server is doing in the last session that ran it, as its CLI says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    Connecting,
    Connected,
    NeedsSignIn,
    /// Without secrets ([`Server::redact`]).
    Failed(String),
}

type StatusKey = (Cli, PathBuf, String);
static STATUS: Mutex<Option<HashMap<StatusKey, Status>>> = Mutex::new(None);

pub(crate) fn note_status(s: &Server, cwd: &Path, status: Status) {
    let mut all = STATUS.lock().unwrap_or_else(|e| e.into_inner());
    all.get_or_insert_default()
        .insert((s.cli, cwd.to_path_buf(), s.name.clone()), status);
}

/// The status of `s` in a session in `cwd`; `None` if no session said.
pub fn status(s: &Server, cwd: &Path) -> Option<Status> {
    let all = STATUS.lock().unwrap_or_else(|e| e.into_inner());
    all.as_ref()?
        .get(&(s.cli, cwd.to_path_buf(), s.name.clone()))
        .cloned()
}

/// What the user is told about a server that didn't connect.
pub(crate) fn trouble(s: &Server, status: &Status) -> Option<String> {
    let what = match status {
        Status::NeedsSignIn => format!("needs you to sign in: {}", s.cli.sign_in(&s.label())),
        Status::Failed(e) if e.is_empty() => "didn't connect".into(),
        Status::Failed(e) => format!("didn't connect: {e}"),
        Status::Connecting | Status::Connected => return None,
    };
    Some(format!(
        "{}'s MCP server {} {what}.",
        s.cli.label(),
        s.label()
    ))
}

/// What the user is told about the project's servers that wait for approval.
pub(crate) fn waiting(servers: &[Server]) -> Option<String> {
    let names: Vec<String> = servers
        .iter()
        .filter_map(|s| match s.access {
            Access::NeedsApproval { changed: true } => {
                Some(format!("{} (its definition changed)", s.label()))
            }
            Access::NeedsApproval { changed: false } => Some(s.label()),
            _ => None,
        })
        .collect();
    (!names.is_empty()).then(|| {
        format!(
            "This project's MCP servers for {} wait for your approval and are not running: {}. \
             Review them in Settings › MCP servers (`/mcp approve <name>` in the terminal).",
            servers[0].cli.label(),
            names.join(", ")
        )
    })
}

/// The names agentex's servers have in the CLIs.
pub fn managed_names<'a>(names: impl IntoIterator<Item = &'a String>) -> Vec<String> {
    names.into_iter().map(|n| clean_name(n)).collect()
}

/// The servers `cli` has for `cwd`, and whether each may run. Codex is
/// asked with a process of its own (`program`), which starts none of them.
pub async fn list(
    cli: Cli,
    setup: &Setup,
    program: &str,
    cwd: &Path,
    managed: &[String],
) -> Result<Vec<Server>> {
    Ok(match cli {
        Cli::ClaudeCode => claude_code(setup, cwd, managed),
        Cli::Antigravity => antigravity(setup, cwd),
        Cli::Codex => codex(
            setup,
            cwd,
            managed,
            &crate::codex::read_config(program, cwd).await?,
        ),
    })
}

/// What decides which of its own servers a running CLI may use, but for the
/// files that declare them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Gate {
    on: bool,
    approved: Vec<(String, Vec<String>)>,
}

impl Gate {
    /// Whether it leaves out one of the servers that run: `own`, or the
    /// user's, whatever they are, if the CLI couldn't list them.
    pub(crate) fn leaves_out(&self, own: Option<&[Server]>) -> bool {
        let Some(own) = own else {
            return !self.on;
        };
        let approved = |s: &Server| {
            let (key, hash) = (approval_key(s), s.fingerprint());
            self.approved
                .iter()
                .any(|(k, hashes)| *k == key && hashes.contains(&hash))
        };
        own.iter()
            .filter(|s| s.ready())
            .any(|s| !self.on || s.scope == Scope::Project && !approved(s))
    }

    pub(crate) fn of(cli: Cli, setup: &Setup, cwd: &Path) -> Self {
        let prefix = format!("{}:", cli.key());
        Self {
            on: setup.inherit.of(cli),
            approved: setup
                .approvals()
                .project(cwd)
                .0
                .into_iter()
                .filter(|(k, _)| k.starts_with(&prefix))
                .collect(),
        }
    }
}

/// Codex `config` overrides for its own servers: the ones it may not run are
/// off. The others ask about every tool, whatever its configuration approves
/// beforehand, as the chat's permissions decide.
pub(crate) fn codex_config(servers: &[Server]) -> Map<String, Value> {
    let ask = |s: &Server| {
        let mut entry = json!({ "default_tools_approval_mode": "prompt" });
        for (tool, _) in s.definition["tools"].as_object().into_iter().flatten() {
            entry["tools"][tool] = json!({ "approval_mode": "prompt" });
        }
        entry
    };
    servers
        .iter()
        .filter(|s| s.access != Access::Disabled)
        .map(|s| {
            let entry = if s.ready() {
                ask(s)
            } else {
                json!({ "enabled": false })
            };
            (s.name.clone(), entry)
        })
        .collect()
}

#[cfg(test)]
#[path = "own_mcp_tests.rs"]
mod tests;
