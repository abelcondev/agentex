//! How much of each subscription (Claude Code, Codex, Antigravity) is used:
//! one normalized [`Window`] per limit, whichever CLI reported it, for the
//! app's usage row and view, Settings, and Project chat's hand-offs.
//!
//! It comes from the official CLIs alone: `claude`'s `get_usage` control
//! request, `codex app-server`'s `account/rateLimits/read` and `agy usage`.
//! No prompt is sent, so nothing is billed and no session starts; no
//! credentials are read and no private endpoint is called. A [`read`] starts
//! the CLI, asks, and ends it. Running sessions also report changes, which
//! the engines [`Board::merge`].
//!
//! Always what is *used*: Antigravity reports what remains, and it is turned
//! around as it is read ([`crate::antigravity`]).

use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::watch;

use crate::acp;
use crate::claude_code::resolved_model;
use crate::config::{ApiKind, ProviderConfig};
use crate::prompt::REMINDER_TAG;
use crate::start_worktree::{Candidate, tokens};

/// From this percentage on, a limit is nearly reached: the app marks it, and
/// Project chat doesn't choose the model by itself.
pub const NEARLY: u8 = 90;

/// How long one read may take, from starting the CLI to its answer.
const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// The account a CLI is signed in to: the engine, and its executable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Subscription {
    pub api: ApiKind,
    pub program: String,
}

impl Subscription {
    /// The subscription `p` runs on; `None` for an API.
    pub fn of(p: &ProviderConfig) -> Option<Self> {
        let program = match p.api {
            ApiKind::ClaudeCode => crate::claude_code::program(&p.base_url),
            ApiKind::Codex => crate::codex::program(&p.base_url),
            ApiKind::Antigravity => crate::antigravity::program(&p.base_url),
            ApiKind::Anthropic | ApiKind::Openai => return None,
        };
        Some(Self {
            api: p.api,
            program: program.to_string(),
        })
    }

    /// The engine's name.
    pub fn name(&self) -> &'static str {
        match self.api {
            ApiKind::ClaudeCode => "Claude Code",
            ApiKind::Codex => "Codex",
            _ => "Antigravity",
        }
    }
}

/// How long a limit's window lasts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Span {
    FiveHour,
    Weekly,
    /// Another length, as it reads before "limit" ("3-day").
    Other(String),
}

impl Span {
    pub fn label(&self) -> &str {
        match self {
            Self::FiveHour => "5-hour",
            Self::Weekly => "weekly",
            Self::Other(name) => name,
        }
    }

    fn minutes(mins: Option<u64>) -> Self {
        match mins {
            Some(300) => Self::FiveHour,
            Some(10_080) => Self::Weekly,
            Some(m) if m > 0 && m % 1440 == 0 => Self::Other(format!("{}-day", m / 1440)),
            Some(m) if m > 0 && m % 60 == 0 => Self::Other(format!("{}-hour", m / 60)),
            Some(m) if m > 0 => Self::Other(format!("{m}-minute")),
            _ => Self::Other("usage".into()),
        }
    }
}

/// How close a limit is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Fine,
    /// [`NEARLY`] or more.
    Near,
    Reached,
}

/// One usage limit of a subscription.
#[derive(Clone, Debug, PartialEq)]
pub struct Window {
    /// The models it counts, when not all ("Gemini Models", "Opus").
    pub scope: Option<String>,
    pub span: Span,
    /// The percentage used, 0 to 100.
    pub used: f64,
    /// When it starts over, in seconds since the epoch.
    pub resets_at: Option<u64>,
}

impl Window {
    pub fn new(scope: Option<&str>, span: Span, used: f64, resets_at: Option<u64>) -> Self {
        Self {
            scope: scope.map(String::from),
            span,
            used: used.clamp(0., 100.),
            resets_at,
        }
    }

    /// The percentage used as shown: 100 only when it is all used.
    pub fn percent(&self) -> u8 {
        if self.used >= 100. {
            100
        } else {
            (self.used.round() as u8).min(99)
        }
    }

    pub fn level(&self) -> Level {
        match self.percent() {
            100 => Level::Reached,
            p if p >= NEARLY => Level::Near,
            _ => Level::Fine,
        }
    }

    /// It started over since it was read: what it says no longer holds.
    pub fn passed(&self, now: u64) -> bool {
        self.resets_at.is_some_and(|t| t <= now)
    }

    /// `weekly limit`, or `Gemini Models weekly limit`.
    fn limit(&self) -> String {
        let span = self.span.label();
        match &self.scope {
            Some(scope) => format!("{scope} {span} limit"),
            None => format!("{span} limit"),
        }
    }

    /// One line for the user: `Gemini Models 5-hour limit: 50% used (resets
    /// Dec 26, 14:32)`.
    pub fn summary(&self) -> String {
        let resets = self
            .resets_at
            .map(|t| format!(" (resets {})", local_time(t)))
            .unwrap_or_default();
        format!("{}: {}% used{resets}", self.limit(), self.percent())
    }

    /// Whether it counts the model of these [`model_names`]. Antigravity
    /// names a group's vendors ("Claude and GPT models"), the others one
    /// model.
    fn counts(&self, api: ApiKind, names: &[String]) -> bool {
        let Some(scope) = &self.scope else {
            return true;
        };
        let model: Vec<String> = names.iter().flat_map(|n| tokens(n)).collect();
        let mut words = tokens(scope).into_iter();
        if api == ApiKind::Antigravity {
            words.any(|w| model.contains(&w))
        } else {
            words.all(|w| model.contains(&w))
        }
    }
}

/// What a limit may call model `id`: its id, its display name and, for one
/// of Claude Code's aliases, the model it stands for.
fn model_names(
    api: ApiKind,
    id: &str,
    display: &str,
    resolve: impl Fn(&str) -> Option<String>,
) -> Vec<String> {
    let model = (api == ApiKind::ClaudeCode).then(|| resolve(id)).flatten();
    let names = [id.to_string(), display.to_string()];
    names.into_iter().chain(model).collect()
}

/// A fixed local time, "Dec 26, 14:32".
pub fn local_time(secs: u64) -> String {
    use chrono::TimeZone as _;
    chrono::Local
        .timestamp_opt(secs as i64, 0)
        .single()
        .map(|t| t.format("%b %-d, %H:%M").to_string())
        .unwrap_or_default()
}

/// Seconds since the epoch.
pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// What is known of a subscription.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct State {
    /// The last good values; empty when it was never read well.
    pub windows: Vec<Window>,
    /// When all of them were last read, in seconds since the epoch.
    pub read_at: u64,
    /// Why the last read failed: `windows` are out of date.
    pub error: Option<String>,
}

/// The one figure that stands for a subscription.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Headline {
    pub percent: u8,
    pub level: Level,
    pub out_of_date: bool,
}

impl State {
    /// Its most constrained window; `None` before the first good read.
    /// When all of them started over since, the last figure, out of date.
    pub fn headline(&self, now: u64) -> Option<Headline> {
        let live = tightest(self.windows.iter().filter(|w| !w.passed(now)));
        let w = live.or_else(|| tightest(self.windows.iter()))?;
        Some(Headline {
            percent: w.percent(),
            level: live.map_or(Level::Fine, Window::level),
            out_of_date: live.is_none() || self.error.is_some(),
        })
    }

    /// The most constrained window that counts a model, by its `names`.
    /// Usage only grows until a window starts over, so a value whose refresh
    /// failed still holds; one that started over is unknown.
    fn for_model(&self, api: ApiKind, names: &[String], now: u64) -> Option<&Window> {
        tightest(
            self.windows
                .iter()
                .filter(|w| !w.passed(now) && w.counts(api, names)),
        )
    }
}

fn tightest<'a>(windows: impl Iterator<Item = &'a Window>) -> Option<&'a Window> {
    windows.max_by(|a, b| a.used.total_cmp(&b.used))
}

/// The usage of every connected subscription, shared by the app and its
/// agents. Cloning it shares it.
#[derive(Clone)]
pub struct Board(Arc<Inner>);

struct Inner {
    states: Mutex<Vec<(Subscription, State)>>,
    changed: watch::Sender<()>,
}

impl Default for Board {
    fn default() -> Self {
        Self(Arc::new(Inner {
            states: Mutex::default(),
            changed: watch::Sender::new(()),
        }))
    }
}

impl Board {
    /// Wakes on every change.
    pub fn changes(&self) -> watch::Receiver<()> {
        self.0.changed.subscribe()
    }

    /// What is known of `sub`; `None` when it isn't connected, as far as is
    /// known.
    pub fn get(&self, sub: &Subscription) -> Option<State> {
        let states = self.0.states.lock().unwrap();
        states
            .iter()
            .find(|(s, _)| s == sub)
            .map(|(_, s)| s.clone())
    }

    fn is_empty(&self) -> bool {
        self.0.states.lock().unwrap().is_empty()
    }

    fn update(&self, sub: &Subscription, change: impl FnOnce(&mut State)) {
        {
            let mut states = self.0.states.lock().unwrap();
            let at = states.iter().position(|(s, _)| s == sub);
            let at = at.unwrap_or_else(|| {
                states.push((sub.clone(), State::default()));
                states.len() - 1
            });
            change(&mut states[at].1);
        }
        self.0.changed.send_replace(());
    }

    /// Takes a [`read`]'s result: a failed one keeps the last values, out of
    /// date.
    pub fn finish_read(&self, sub: &Subscription, result: ReadResult, now: u64) {
        match result {
            Ok(Some(windows)) => self.update(sub, |s| {
                *s = State {
                    windows,
                    read_at: now,
                    error: None,
                }
            }),
            Ok(None) => {
                self.0.states.lock().unwrap().retain(|(s, _)| s != sub);
                self.0.changed.send_replace(());
            }
            Err(e) => self.update(sub, |s| s.error = Some(e)),
        }
    }

    /// Takes the windows a running session reported. They may be only some:
    /// the others stay, and it counts as a read when it gives them all.
    pub fn merge(&self, sub: &Subscription, windows: Vec<Window>, now: u64) {
        if windows.is_empty() {
            return;
        }
        self.update(sub, |s| {
            let same = |a: &Window, b: &Window| a.scope == b.scope && a.span == b.span;
            let all = s
                .windows
                .iter()
                .all(|old| windows.iter().any(|new| same(old, new)));
            if s.windows.is_empty() {
                // Never read well: there may be more than these.
                s.read_at = now;
            } else if all {
                (s.read_at, s.error) = (now, None);
            }
            for mut new in windows {
                match s.windows.iter_mut().find(|old| same(old, &new)) {
                    Some(old) => {
                        // Left out of the report, not gone.
                        if new.resets_at.is_none() && !old.passed(now) {
                            new.resets_at = old.resets_at;
                        }
                        *old = new;
                    }
                    None => s.windows.push(new),
                }
            }
        });
    }

    /// The most constrained window `model` of `p` runs under, if known.
    fn of_model(&self, p: &ProviderConfig, now: u64) -> Option<(Subscription, Window)> {
        let sub = Subscription::of(p)?;
        let display = crate::model_name::model_display_name(p, &p.model);
        let names = model_names(sub.api, &p.model, &display, resolved_model);
        let window = self.get(&sub)?.for_model(sub.api, &names, now)?.clone();
        Some((sub, window))
    }

    /// What to warn of when a chat starts on `p`: its limit is reached or
    /// nearly so.
    pub fn warning(&self, p: &ProviderConfig, now: u64) -> Option<String> {
        let (sub, w) = self.of_model(p, now)?;
        let then = match w.level() {
            Level::Fine => return None,
            Level::Near => "it may run out during the task",
            Level::Reached => "the chat may fail until it resets",
        };
        Some(format!("{} {}: {then}.", sub.name(), w.summary()))
    }

    /// The usage of start_worktree's `candidates`, and of the model `last`
    /// used, as a reminder for Project chat's model; `None` when nothing is
    /// known of any, unless it was `told` before. It goes with the user's
    /// messages rather than in the tool's description, which stays the same
    /// for the whole chat so the provider keeps its prompt cached.
    pub(crate) fn note(
        &self,
        candidates: &[Candidate],
        last: Option<&ProviderConfig>,
        told: bool,
        now: u64,
    ) -> Option<String> {
        let mut known = false;
        let mut say = |w: Option<&Window>| match w {
            Some(w) => {
                known = true;
                w.summary()
            }
            None => "usage unknown".into(),
        };
        let mut s = format!("{NOTE}\n");
        for c in candidates {
            let Some(sub) = &c.subscription else {
                continue;
            };
            let state = self.get(sub).unwrap_or_default();
            let id = c.name.split_once('/').map_or(&*c.name, |(_, id)| id);
            let names = model_names(sub.api, id, &c.display, resolved_model);
            let w = state.for_model(sub.api, &names, now);
            s.push_str(&format!("- `{}`: {}\n", c.name, say(w)));
        }
        if let Some((_, w)) = last.and_then(|p| self.of_model(p, now)) {
            let p = last.expect("has a window");
            s.push_str(&format!(
                "- the model last used, `{}/{}`: {}\n",
                p.name,
                p.model,
                say(Some(&w))
            ));
        }
        s.push_str(&format!(
            "Don't choose one at {NEARLY}% or more, nor leave `model` out when the one last used is; say so in `reason`. One the user names is used as asked. Unknown usage rules nothing out.\n</system-reminder>"
        ));
        (known || told).then_some(s)
    }

    /// Whether there is anything to say in a [`Self::note`].
    pub(crate) fn has_news(&self, told: bool) -> bool {
        told || !self.is_empty()
    }
}

/// How a [`Board::note`] starts.
const NOTE: &str =
    "<system-reminder>\nSubscription usage of the models start_worktree may start, now:";

/// The [`Board::note`] in a message's text, which it ends.
pub(crate) fn note_in(text: &str) -> Option<&str> {
    debug_assert!(NOTE.starts_with(REMINDER_TAG));
    text.find(NOTE).map(|at| &text[at..])
}

/// A [`read`]'s answer: `None` when the CLI isn't installed, or not signed in
/// to a subscription.
pub type ReadResult = Result<Option<Vec<Window>>, String>;

/// Asks `sub`'s CLI how much is used, then ends it.
pub async fn read(sub: Subscription) -> ReadResult {
    read_within(sub, READ_TIMEOUT).await
}

async fn read_within(sub: Subscription, timeout: Duration) -> ReadResult {
    let program = sub.program.as_str();
    let ask = async {
        match sub.api {
            ApiKind::ClaudeCode => read_claude(program).await,
            ApiKind::Codex => read_codex(program).await,
            ApiKind::Antigravity => crate::antigravity::usage(program).await,
            ApiKind::Anthropic | ApiKind::Openai => Ok(None),
        }
    };
    match tokio::time::timeout(timeout, ask).await {
        Err(_) => Err(format!("{} did not answer in time", sub.name())),
        Ok(Ok(Some(windows))) if windows.is_empty() => {
            Err(format!("{} reported no limits", sub.name()))
        }
        Ok(Ok(windows)) => Ok(windows),
        Ok(Err(e)) if not_installed(&e) => Ok(None),
        Ok(Err(e)) => Err(format!("{e:#}")),
    }
}

fn not_installed(e: &anyhow::Error) -> bool {
    e.chain()
        .filter_map(|c| c.downcast_ref::<std::io::Error>())
        .any(|e| e.kind() == std::io::ErrorKind::NotFound)
}

const CLAUDE_REQUEST: &str = "agentex-usage";

async fn read_claude(program: &str) -> Result<Option<Vec<Window>>> {
    // As clean as a session's engine: no settings, no MCP servers. Outside
    // any project, as nothing of one matters.
    let mut child = acp::ProviderChild::spawn(
        tokio::process::Command::new(program)
            .args(["-p", "--verbose"])
            .args(["--input-format", "stream-json"])
            .args(["--output-format", "stream-json"])
            .args(["--setting-sources", ""])
            .args(["--strict-mcp-config", "--mcp-config"])
            .arg(r#"{"mcpServers":{}}"#)
            .current_dir(std::env::temp_dir())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null()),
    )?;
    let mut stdin = child.0.stdin.take().context("no stdin")?;
    let stdout = child.0.stdout.take().context("no stdout")?;
    let request = json!({
        "type": "control_request",
        "request_id": CLAUDE_REQUEST,
        // Without what the CLI works out from the transcripts on disk.
        "request": { "subtype": "get_usage", "skip_behaviors": true },
    });
    stdin
        .write_all(format!("{request}\n").as_bytes())
        .await
        .context("Claude Code stopped")?;
    let mut lines = BufReader::new(stdout).lines();
    let answer = loop {
        let line = lines
            .next_line()
            .await?
            .context("Claude Code stopped without an answer")?;
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if msg["type"] == "control_response" && msg["response"]["request_id"] == CLAUDE_REQUEST {
            break msg["response"].clone();
        }
    };
    let _ = child.terminate().await;
    if answer["subtype"] == "error" {
        bail!(
            "Claude Code: {}",
            answer["error"].as_str().unwrap_or("could not read usage")
        );
    }
    let answer = &answer["response"];
    if answer["rate_limits_available"] == false {
        // Signed out, on an API key, or it couldn't tell.
        let status = crate::claude_code::status(program).await;
        return match status.error {
            None if !status.logged_in || status.plan.is_none() => Ok(None),
            e => Err(anyhow!(e.unwrap_or_else(|| {
                "Claude Code can't tell the usage now".into()
            }))),
        };
    }
    Ok(Some(parse_claude(&answer["rate_limits"])))
}

/// The limits in `get_usage`'s `rate_limits`: `limits`, and the windows it
/// leaves out from the fields older versions have alone.
fn parse_claude(limits: &Value) -> Vec<Window> {
    let mut windows: Vec<Window> = Vec::new();
    for l in limits["limits"].as_array().into_iter().flatten() {
        let Some(used) = l["percent"].as_f64() else {
            continue;
        };
        let kind = l["kind"].as_str().unwrap_or("");
        let span = match (kind, l["group"].as_str()) {
            ("session", _) | (_, Some("session")) => Span::FiveHour,
            (k, _) if k.starts_with("weekly") => Span::Weekly,
            (_, Some("weekly")) => Span::Weekly,
            // Not a window of the subscription (credits, say).
            _ => continue,
        };
        let scope = &l["scope"];
        let scope = [
            &scope["model"]["display_name"],
            &scope["model"],
            &scope["display_name"],
            scope,
        ]
        .into_iter()
        .find_map(Value::as_str);
        // One that counts only part of the work, but doesn't say which.
        let unnamed = !matches!(kind, "session" | "weekly_all") && scope.is_none();
        let scope = scope.or(unnamed.then_some(kind));
        windows.push(Window::new(scope, span, used, when(&l["resets_at"])));
    }
    for (key, scope, span) in CLAUDE_WINDOWS {
        let known = windows
            .iter()
            .any(|w| w.scope.as_deref() == scope && w.span == span);
        let w = &limits[key];
        if let (false, Some(used)) = (known, w["utilization"].as_f64()) {
            windows.push(Window::new(scope, span, used, when(&w["resets_at"])));
        }
    }
    windows
}

/// Claude Code's own names for its windows, in `get_usage` and in
/// `rate_limit_event`.
const CLAUDE_WINDOWS: [(&str, Option<&str>, Span); 4] = [
    ("five_hour", None, Span::FiveHour),
    ("seven_day", None, Span::Weekly),
    ("seven_day_opus", Some("Opus"), Span::Weekly),
    ("seven_day_sonnet", Some("Sonnet"), Span::Weekly),
];

/// The windows a running session's `rate_limit_event` tells of. Unlike in
/// `get_usage`, `utilization` is a fraction here.
pub(crate) fn claude_event(info: &Value) -> Vec<Window> {
    CLAUDE_WINDOWS
        .into_iter()
        .filter_map(|(key, scope, span)| {
            let window = &info["unifiedWindows"][key];
            let named = info["rateLimitType"] == key;
            let own = |field: &str| named.then(|| &info[field]).filter(|v| !v.is_null());
            let used = if named && info["status"] == "rejected" {
                1.
            } else {
                own("utilization")
                    .unwrap_or(&window["utilization"])
                    .as_f64()?
            };
            let resets = when(own("resetsAt").unwrap_or(&window["resetsAt"]));
            Some(Window::new(scope, span, used * 100., resets))
        })
        .collect()
}

async fn read_codex(program: &str) -> Result<Option<Vec<Window>>> {
    let mut client = acp::Client::spawn(
        program,
        &crate::codex::APP_SERVER_ARGS,
        Path::new(&std::env::temp_dir()),
        "Codex",
    )?;
    crate::codex::handshake(&mut client, READ_TIMEOUT).await?;
    let account = client
        .call(
            "account/read",
            json!({ "refreshToken": false }),
            READ_TIMEOUT,
        )
        .await;
    // Only a ChatGPT account has a subscription; an older CLI without the
    // request answers the next one.
    if let Ok(a) = &account
        && !a["account"]["type"]
            .as_str()
            .is_some_and(|t| t.starts_with("chatgpt"))
    {
        return Ok(None);
    }
    let limits = client
        .call("account/rateLimits/read", Value::Null, READ_TIMEOUT)
        .await?;
    let _ = client.terminate().await;
    Ok(Some(parse_codex(&limits)))
}

/// The limits in `account/rateLimits/read`'s answer: the account's, and
/// those of models with their own.
fn parse_codex(answer: &Value) -> Vec<Window> {
    let main = &answer["rateLimits"];
    let mut windows = codex_snapshot(main, None);
    for (id, limit) in answer["rateLimitsByLimitId"]
        .as_object()
        .into_iter()
        .flatten()
    {
        if main["limitId"].as_str().unwrap_or(CODEX_LIMIT) != id {
            // The model it counts, else what it is called.
            let name = limit["normalModelSlug"]
                .as_str()
                .or(limit["limitName"].as_str())
                .unwrap_or(id);
            windows.extend(codex_snapshot(limit, Some(name)));
        }
    }
    windows
}

/// The id of the account's own limit.
const CODEX_LIMIT: &str = "codex";

fn codex_snapshot(limit: &Value, scope: Option<&str>) -> Vec<Window> {
    ["primary", "secondary"]
        .into_iter()
        .filter_map(|key| {
            let w = &limit[key];
            let span = Span::minutes(w["windowDurationMins"].as_u64());
            Some(Window::new(
                scope,
                span,
                w["usedPercent"].as_f64()?,
                when(&w["resetsAt"]),
            ))
        })
        .collect()
}

/// The windows an `account/rateLimits/updated` notification tells of: the
/// account's, when it says how long they last. It is sparse, so one without
/// its length, or of a model's own limit, can't be told apart: the read after
/// the turn has it.
pub(crate) fn codex_event(params: &Value) -> Vec<Window> {
    let limit = &params["rateLimits"];
    if limit["limitId"].as_str().unwrap_or(CODEX_LIMIT) != CODEX_LIMIT {
        return Vec::new();
    }
    let mut windows = codex_snapshot(limit, None);
    windows.retain(|w| w.span != Span::minutes(None));
    windows
}

/// A time as the CLIs give it: seconds since the epoch, or ISO 8601.
pub(crate) fn when(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| {
        let t = chrono::DateTime::parse_from_rfc3339(v.as_str()?).ok()?;
        t.timestamp().try_into().ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;

    fn window(scope: Option<&str>, span: Span, used: f64) -> Window {
        Window::new(scope, span, used, Some(NOW + 3600))
    }

    fn sub(api: ApiKind) -> Subscription {
        Subscription {
            api,
            program: "cli".into(),
        }
    }

    #[test]
    fn claude_limits_are_read_whatever_is_missing() {
        let full = json!({
            "five_hour": { "utilization": 41, "resets_at": "2027-01-15T08:00:00+00:00" },
            "seven_day": { "utilization": 12.4, "resets_at": null },
            "seven_day_opus": { "utilization": 30 },
            "seven_day_sonnet": null,
            "extra_usage": { "utilization": 99 },
            "limits": [
                { "kind": "session", "group": "session", "percent": 41,
                  "resets_at": "2027-01-15T08:00:00+00:00", "scope": null, "new_field": [1] },
                { "kind": "weekly_scoped", "group": "weekly", "percent": 100,
                  "resets_at": null, "scope": { "model": { "display_name": "Opus" } } },
                { "kind": "weekly_scoped", "group": "weekly", "percent": 7, "scope": null },
                { "kind": "credits", "group": "credits", "percent": 80 },
                { "kind": "weekly_all", "group": "weekly" },
            ],
        });
        assert_eq!(
            parse_claude(&full),
            [
                Window::new(None, Span::FiveHour, 41., Some(NOW)),
                Window::new(Some("Opus"), Span::Weekly, 100., None),
                Window::new(Some("weekly_scoped"), Span::Weekly, 7., None),
                // Without its percentage in `limits`: from its own field.
                Window::new(None, Span::Weekly, 12.4, None),
            ]
        );
        // An older version, with the fields alone.
        let old = json!({ "five_hour": { "utilization": 5, "resets_at": "soon" } });
        assert_eq!(
            parse_claude(&old),
            [Window::new(None, Span::FiveHour, 5., None)]
        );
        assert_eq!(parse_claude(&Value::Null), []);
    }

    #[test]
    fn a_running_claudes_events_are_fractions() {
        let warn = json!({ "status": "allowed_warning", "rateLimitType": "five_hour",
            "utilization": 0.9, "resetsAt": NOW,
            "unifiedWindows": { "seven_day": { "utilization": 0.25 } } });
        assert_eq!(
            claude_event(&warn),
            [
                Window::new(None, Span::FiveHour, 90., Some(NOW)),
                Window::new(None, Span::Weekly, 25., None),
            ]
        );
        let hit = json!({ "status": "rejected", "rateLimitType": "seven_day_opus" });
        assert_eq!(
            claude_event(&hit),
            [Window::new(Some("Opus"), Span::Weekly, 100., None)]
        );
        for nothing in [
            json!({ "status": "allowed", "rateLimitType": "five_hour" }),
            json!({ "status": "rejected", "rateLimitType": "overage" }),
            Value::Null,
        ] {
            assert_eq!(claude_event(&nothing), []);
        }
    }

    #[test]
    fn codex_limits_are_read_whatever_is_missing() {
        let main = json!({
            "limitId": "codex", "limitName": null, "planType": "example",
            "primary": { "usedPercent": 100, "windowDurationMins": 300, "resetsAt": NOW },
            "secondary": { "usedPercent": 63, "windowDurationMins": 10080, "resetsAt": null },
        });
        let own = json!({
            "limitId": "codex_mini", "limitName": null, "normalModelSlug": "gpt-6.3-mini",
            "primary": { "usedPercent": 8, "windowDurationMins": 4320 }, "secondary": null,
        });
        let answer = json!({ "rateLimits": main, "accountId": "acct-example",
            "rateLimitsByLimitId": { "codex": main, "codex_mini": own } });
        let account = [
            Window::new(None, Span::FiveHour, 100., Some(NOW)),
            Window::new(None, Span::Weekly, 63., None),
        ];
        let mini = Window::new(Some("gpt-6.3-mini"), Span::Other("3-day".into()), 8., None);
        let mut all = account.to_vec();
        all.push(mini);
        assert_eq!(parse_codex(&answer), all);
        assert_eq!(parse_codex(&json!({})), []);

        // An update is sparse: what can't be told apart is left to a read.
        assert_eq!(codex_event(&json!({ "rateLimits": main })), account);
        assert_eq!(codex_event(&json!({ "rateLimits": own })), []);
        let odd = json!({ "primary": { "usedPercent": 8, "windowDurationMins": null } });
        assert_eq!(codex_event(&json!({ "rateLimits": odd })), []);
    }

    #[test]
    fn a_limit_is_reached_only_when_all_used() {
        let at = |used| {
            let w = window(None, Span::Weekly, used);
            (w.percent(), w.level())
        };
        assert_eq!(at(89.4), (89, Level::Fine));
        assert_eq!(at(89.6), (90, Level::Near));
        assert_eq!(at(99.9), (99, Level::Near));
        assert_eq!(at(100.), (100, Level::Reached));
        assert_eq!(at(130.), (100, Level::Reached));
        assert_eq!(at(-1.), (0, Level::Fine));
    }

    #[test]
    fn a_failed_read_keeps_the_last_value_out_of_date() {
        let (board, s) = (Board::default(), sub(ApiKind::Codex));
        let headline = || board.get(&s).unwrap().headline(NOW);
        // Never read: no figure at all, not 0%.
        board.finish_read(&s, Err("timed out".into()), NOW);
        assert_eq!(headline(), None);
        let windows = vec![
            window(None, Span::FiveHour, 20.),
            window(None, Span::Weekly, 95.),
        ];
        board.finish_read(&s, Ok(Some(windows.clone())), NOW);
        let good = Headline {
            percent: 95,
            level: Level::Near,
            out_of_date: false,
        };
        assert_eq!(headline(), Some(good));
        board.finish_read(&s, Err("timed out".into()), NOW + 60);
        let state = board.get(&s).unwrap();
        assert_eq!((&state.windows, state.read_at), (&windows, NOW));
        assert_eq!(
            headline(),
            Some(Headline {
                out_of_date: true,
                ..good
            })
        );
        // Signed out: gone.
        board.finish_read(&s, Ok(None), NOW + 120);
        assert_eq!(board.get(&s), None);
    }

    #[test]
    fn a_window_that_started_over_no_longer_counts() {
        let mut five = window(None, Span::FiveHour, 100.);
        five.resets_at = Some(NOW);
        let state = State {
            windows: vec![five, window(None, Span::Weekly, 40.)],
            ..State::default()
        };
        assert_eq!(state.headline(NOW - 1).unwrap().percent, 100);
        let after = state.headline(NOW).unwrap();
        assert_eq!((after.percent, after.out_of_date), (40, false));
        // All of them did: the last figure, out of date and with no alarm.
        let all = state.headline(NOW + 7200).unwrap();
        assert_eq!((all.percent, all.level), (100, Level::Fine));
        assert!(all.out_of_date);
        assert_eq!(
            state.for_model(ApiKind::Codex, &["m".to_string()], NOW + 7200),
            None
        );
    }

    #[test]
    fn a_sessions_report_joins_what_was_read() {
        let (board, s) = (Board::default(), sub(ApiKind::ClaudeCode));
        let changes = board.changes();
        let five = |used| window(None, Span::FiveHour, used);
        board.merge(&s, vec![], NOW);
        assert_eq!(board.get(&s), None);
        board.finish_read(
            &s,
            Ok(Some(vec![five(10.), window(None, Span::Weekly, 20.)])),
            NOW,
        );
        board.finish_read(&s, Err("no".into()), NOW + 1);
        board.merge(&s, vec![five(50.)], NOW + 2);
        let state = board.get(&s).unwrap();
        assert_eq!(state.windows, [five(50.), window(None, Span::Weekly, 20.)]);
        // Only some were told: the rest is still out of date.
        assert!(state.error.is_some() && state.read_at == NOW);
        board.merge(
            &s,
            vec![five(51.), window(None, Span::Weekly, 21.)],
            NOW + 3,
        );
        let state = board.get(&s).unwrap();
        assert!(state.error.is_none() && state.read_at == NOW + 3);
        assert!(changes.has_changed().unwrap());

        // A report without its reset keeps the one known, until it passes.
        let bare = Window::new(None, Span::FiveHour, 95., None);
        board.merge(&s, vec![bare.clone()], NOW + 4);
        assert_eq!(board.get(&s).unwrap().windows[0], five(95.));
        board.merge(&s, vec![bare.clone()], NOW + 3600);
        assert_eq!(board.get(&s).unwrap().windows[0], bare);

        // The first values after a failed read may not be all of them.
        let s = sub(ApiKind::Codex);
        board.finish_read(&s, Err("no".into()), NOW);
        board.merge(&s, vec![five(20.)], NOW + 1);
        let state = board.get(&s).unwrap();
        assert!(state.error.is_some() && state.read_at == NOW + 1);
    }

    #[test]
    fn a_scoped_limit_counts_its_models_only() {
        let counts = |api, scope, names: &[&str]| {
            let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
            window(Some(scope), Span::Weekly, 1.).counts(api, &names)
        };
        use ApiKind::{Antigravity, ClaudeCode, Codex};
        assert!(counts(ClaudeCode, "Opus", &["opus", "Opus 5.6"]));
        assert!(!counts(ClaudeCode, "Opus", &["sonnet", "Sonnet 5.6"]));
        // An alias counts as the model it stands for.
        let latest = |id: &str| (id == "default").then(|| "claude-opus-5-6".to_string());
        let names = model_names(ClaudeCode, "default", "Default (recommended)", latest);
        assert!(window(Some("Opus"), Span::Weekly, 1.).counts(ClaudeCode, &names));
        assert_eq!(model_names(Codex, "default", "Default", latest).len(), 2);
        let astra = &["codex/gpt-6.3-astra", "GPT-6.3 Astra"];
        assert!(!counts(Codex, "GPT-6.3-Mini", astra));
        assert!(counts(Codex, "GPT-6.3-Astra", astra));
        let neon = &["antigravity/gemini-4-neon", "Gemini 4 Neon"];
        assert!(counts(Antigravity, "Gemini Models", neon));
        assert!(!counts(Antigravity, "Claude and GPT models", neon));
        assert!(counts(
            Antigravity,
            "Claude and GPT models",
            &["claude-opus-5-5"]
        ));
    }

    fn provider(name: &str, api: ApiKind, model: &str) -> ProviderConfig {
        ProviderConfig::new(name, api, "", model)
    }

    #[test]
    fn a_start_on_a_spent_subscription_warns_with_its_reset() {
        let board = Board::default();
        let codex = provider("codex", ApiKind::Codex, "gpt-6.3-astra");
        let s = Subscription::of(&codex).unwrap();
        assert_eq!(s.program, "codex");
        let warn = |used: f64| {
            let w = window(None, Span::FiveHour, used);
            board.finish_read(&s, Ok(Some(vec![w])), NOW);
            board.warning(&codex, NOW)
        };
        let resets = local_time(NOW + 3600);
        assert_eq!(
            warn(100.).unwrap(),
            format!(
                "Codex 5-hour limit: 100% used (resets {resets}): the chat may fail until it resets."
            )
        );
        assert!(warn(90.).unwrap().contains("90% used"));
        assert_eq!(warn(89.), None);
        // It reset since.
        warn(100.);
        assert_eq!(board.warning(&codex, NOW + 3600), None);
        // Unknown, or no subscription.
        let claude = provider("claude-code", ApiKind::ClaudeCode, "opus");
        assert_eq!(board.warning(&claude, NOW), None);
        let api = provider("deepseek", ApiKind::Openai, "m");
        assert_eq!(board.warning(&api, NOW), None);
    }

    #[test]
    fn project_chat_hears_of_each_candidates_usage() {
        let board = Board::default();
        let found = crate::start_worktree::tests::found();
        let of = |api| {
            let mut c = found.iter().filter_map(|c| c.subscription.as_ref());
            c.find(|s| s.api == api).unwrap().clone()
        };
        assert_eq!(board.note(&found, None, false, NOW), None);
        let used = |scope, used| Ok(Some(vec![window(scope, Span::FiveHour, used)]));
        board.finish_read(&of(ApiKind::Codex), used(None, 100.), NOW);
        // Only its other group is known.
        let other = Some("Claude and GPT models");
        board.finish_read(&of(ApiKind::Antigravity), used(other, 97.), NOW);
        let last = ProviderConfig {
            base_url: of(ApiKind::Codex).program,
            ..provider("codex", ApiKind::Codex, "gpt-6.1-terra")
        };
        let note = board.note(&found, Some(&last), false, NOW).unwrap();
        let limit = window(None, Span::FiveHour, 100.).summary();
        for line in [
            "- `claude-code/opus`: usage unknown\n",
            &format!("- `codex/gpt-6.3-astra`: {limit}\n"),
            "- `antigravity/gemini-4-neon`: usage unknown\n",
            &format!("- the model last used, `codex/gpt-6.1-terra`: {limit}\n"),
            "Unknown usage rules nothing out.",
        ] {
            assert!(note.contains(line), "{line:?} in {note}");
        }
        assert!(note.starts_with(REMINDER_TAG));
        assert_eq!(note_in(&format!("rules\n\n{note}")), Some(note.as_str()));
        // Known no more, after it was told.
        assert_eq!(board.note(&found, None, false, NOW + 3600), None);
        let gone = board.note(&found, None, true, NOW + 3600).unwrap();
        assert_eq!(gone.matches("usage unknown").count(), 3);
    }

    /// A CLI that runs `script`.
    #[cfg(unix)]
    fn fake(name: &str, api: ApiKind, script: &str) -> Subscription {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("agentex-usage-{}", crate::session::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(
            &path,
            format!("#!/bin/sh\ncd \"$(dirname \"$0\")\"\n{script}"),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        Subscription {
            api,
            program: path.to_str().unwrap().into(),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn each_cli_is_asked_without_a_prompt() {
        let claude = |answer: &str| {
            let script = format!(
                r#"case "$1" in
--version) echo "9.9.9 (Claude Code)"; exit;;
auth) echo '{{"loggedIn": false}}'; exit;;
esac
echo 'a log line'
read -r line; echo "$line" > asked
echo '{{"type":"control_response","response":{{"subtype":"success","request_id":"agentex-usage","response":{answer}}}}}'
read -r line; echo "$line" >> asked
"#
            );
            fake("claude", ApiKind::ClaudeCode, &script)
        };
        let s = claude(
            r#"{"rate_limits_available":true,"rate_limits":{"five_hour":{"utilization":33}}}"#,
        );
        let five = |used| Ok(Some(vec![Window::new(None, Span::FiveHour, used, None)]));
        assert_eq!(read(s.clone()).await, five(33.));
        let asked = std::fs::read_to_string(s.program.replace("/claude", "/asked")).unwrap();
        assert!(asked.contains("get_usage") && asked.contains(r#""skip_behaviors":true"#));
        assert!(!asked.contains(r#""type":"user""#), "{asked}");
        // Signed out.
        let out = claude(r#"{"rate_limits_available":false,"rate_limits":null}"#);
        assert_eq!(read(out).await, Ok(None));
        // Signed in, with nothing to tell.
        let none = claude(r#"{"rate_limits_available":true,"rate_limits":null}"#);
        assert!(read(none).await.unwrap_err().contains("no limits"));

        let codex = |account: &str| {
            let script = format!(
                r#"while read -r line; do case "$line" in
*'"initialize"'*) echo '{{"id":1,"result":{{}}}}';;
*account/read*) echo '{{"id":2,"result":{{"account":{account}}}}}';;
*account/rateLimits/read*) echo '{{"id":3,"result":{{"rateLimits":{{"primary":{{"usedPercent":77,"windowDurationMins":300}}}}}}}}';;
*thread/*|*turn/*) exit 1;;
esac; done
"#
            );
            fake("codex", ApiKind::Codex, &script)
        };
        assert_eq!(read(codex(r#"{"type":"chatgpt"}"#)).await, five(77.));
        assert_eq!(read(codex("null")).await, Ok(None));
        assert_eq!(read(codex(r#"{"type":"apiKey"}"#)).await, Ok(None));

        let agy = |signed_in: &str, usage: &str| {
            let script =
                format!("case \"$1\" in login) {signed_in};; usage) {usage};; *) exit 9;; esac\n");
            fake("agy", ApiKind::Antigravity, &script)
        };
        let usage = r#"echo '{"command":{"data":{"groups":[{"name":"Gemini Models","buckets":[{"window":"5h","remaining_fraction":0.25}]}]}}}'"#;
        let gemini = Window::new(Some("Gemini Models"), Span::FiveHour, 75., None);
        assert_eq!(read(agy("exit 0", usage)).await, Ok(Some(vec![gemini])));
        let out = "echo 'Error: not signed in; run agy login' >&2; exit 1";
        assert_eq!(read(agy(out, usage)).await, Ok(None));
        // Any other failure says nothing of the login.
        let broken = read(agy("echo 'locked' >&2; exit 1", usage)).await;
        assert!(broken.unwrap_err().contains("locked"));
        let failed = read(agy("exit 0", "echo 'no network' >&2; exit 1")).await;
        assert!(failed.unwrap_err().contains("no network"));

        for api in [ApiKind::ClaudeCode, ApiKind::Codex, ApiKind::Antigravity] {
            let missing = Subscription {
                api,
                program: "/nonexistent/cli".into(),
            };
            assert_eq!(read(missing).await, Ok(None));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_cli_that_hangs_is_ended_with_what_it_started() {
        for api in [ApiKind::ClaudeCode, ApiKind::Codex, ApiKind::Antigravity] {
            let s = fake("cli", api, "sleep 60 &\necho $! > child\nwait\n");
            let child = s.program.replace("/cli", "/child");
            let result = read_within(s, Duration::from_secs(2)).await;
            assert!(result.unwrap_err().contains("in time"));
            let pid: i32 = std::fs::read_to_string(child)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            // Killed; its new parent may take a moment to reap it.
            let gone = async {
                while unsafe { libc::kill(pid, 0) } == 0 {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            };
            let ended = tokio::time::timeout(Duration::from_secs(10), gone).await;
            assert!(ended.is_ok(), "{api:?} left {pid} running");
        }
    }
}
