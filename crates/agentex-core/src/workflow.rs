//! Dynamic workflows, like ZCode's: `/workflow [task]` has the model write a
//! script that orchestrates subagents and submit it with `create_workflow`;
//! after the user confirms it, the script runs in the background (see
//! [`crate::script`]) and the model is told when it ends. `/dwf` lists,
//! cancels and resumes the runs; a resumed run takes the results of the
//! `agent()` calls that already finished from the run it resumes.
//!
//! Runs are kept under the data directory, in `workflows/<runId>/`.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{Semaphore, mpsc};
use tokio_util::sync::CancellationToken;

use crate::checkpoint::FileSnapshot;
use crate::message::Usage;
use crate::provider::ToolSpec;
use crate::script::{Out, Sandbox};
use crate::session;

pub const TOOL: &str = "create_workflow";
/// The most `agent()` calls one run makes (ZCode's limit).
const MAX_AGENT_CALLS: u64 = 1000;
/// How many log lines a run keeps.
const LOG_TAIL: usize = 50;
const STRUCTURED: &str =
    "Return only JSON that conforms to the provided JSON Schema. Do not wrap it in Markdown.";

/// Where workflow runs are kept.
pub fn runs_dir() -> PathBuf {
    session::data_dir().join("workflows")
}

pub(crate) fn run_dir(id: &str) -> PathBuf {
    runs_dir().join(safe(id))
}

fn safe(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._-".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect()
}

pub(crate) fn new_id() -> String {
    let n = session::now_ms();
    let salt: u32 = rand_u32();
    format!("wf_{n:x}{salt:08x}")
}

fn rand_u32() -> u32 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(
        std::time::SystemTime::now()
            .elapsed()
            .map_or(0, |d| d.as_nanos()),
    );
    h.finish() as u32
}

/// Subagents working at once by default: the CPUs less two, between 4 and
/// 16 (ZCode's `resolveWorkflowDefaultConcurrency`).
pub fn default_concurrency() -> usize {
    let cpus = std::thread::available_parallelism().map_or(4, |n| n.get());
    cpus.saturating_sub(2).clamp(4, 16)
}

// ---------------------------------------------------------------------------
// Child agents
// ---------------------------------------------------------------------------

/// A subagent a workflow asks for.
#[derive(Clone, Debug, Default)]
pub(crate) struct ChildRequest {
    pub prompt: String,
    pub label: Option<String>,
    /// The only tools it may use.
    pub tools: Option<Vec<String>>,
    /// A subagent type, as the agent tool takes.
    pub agent_type: Option<String>,
    pub model: Option<String>,
    pub max_turns: Option<usize>,
    /// The tool call its progress shows under, if any.
    pub progress: Option<String>,
}

/// How a subagent of a workflow ended.
pub(crate) struct ChildOutcome {
    /// Its final text, or why it failed.
    pub text: Result<String, String>,
    pub tool_uses: usize,
    pub usage: Usage,
    /// What its write/edit calls changed, for rewind.
    pub files: Vec<FileSnapshot>,
    pub untracked: Vec<String>,
}

pub(crate) type Spawner = Arc<
    dyn Fn(ChildRequest, CancellationToken) -> Pin<Box<dyn Future<Output = ChildOutcome> + Send>>
        + Send
        + Sync,
>;

// ---------------------------------------------------------------------------
// Runs
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl Status {
    pub fn id(self) -> &'static str {
        match self {
            Status::Running => "running",
            Status::Completed => "completed",
            Status::Failed => "failed",
            Status::Cancelled => "cancelled",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stats {
    pub agent_calls: u64,
    pub cached: u64,
    pub failed: u64,
    pub tool_calls: u64,
    pub tokens: u64,
}

/// A finished `agent()` call, for a resumed run.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Cached {
    key: String,
    value: Value,
    #[serde(default)]
    tokens: u64,
}

/// A script workflow run, as `workflows/<id>/run.json` keeps it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Run {
    pub id: String,
    /// Always "script". Runs of the retired expert workflow said "expert";
    /// they may still be on disk and are skipped.
    pub kind: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub cwd: PathBuf,
    pub session_id: String,
    pub status: Status,
    pub created_at: u64,
    pub updated_at: u64,
    #[serde(default)]
    pub phases: Vec<String>,
    #[serde(default)]
    pub phase: Option<String>,
    #[serde(default)]
    pub logs: Vec<String>,
    #[serde(default)]
    pub stats: Stats,
    #[serde(default)]
    pub args: Value,
    /// Agents at once: what the run asked for, capped by
    /// `max_concurrent_subagents` when it runs.
    pub max_concurrency: usize,
    /// What the run asked for before the cap, so a resumed run is capped
    /// again by the limit of the day.
    #[serde(default)]
    pub requested_concurrency: Option<usize>,
    #[serde(default)]
    pub result: Option<Value>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub resumed_from: Option<String>,
    #[serde(default)]
    cache: Vec<Cached>,
}

impl Run {
    pub fn script_path(&self) -> PathBuf {
        run_dir(&self.id).join("script.js")
    }

    pub(crate) fn save(&self) -> Result<()> {
        let dir = run_dir(&self.id);
        std::fs::create_dir_all(&dir)?;
        let tmp = dir.join("run.json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(tmp, dir.join("run.json"))?;
        Ok(())
    }

    fn touch(&mut self) {
        self.updated_at = session::now_ms();
    }

    fn log(&mut self, line: String) {
        self.logs.push(line);
        if self.logs.len() > LOG_TAIL {
            let drop = self.logs.len() - LOG_TAIL;
            self.logs.drain(..drop);
        }
    }
}

/// Loads script run `id`.
pub fn load(id: &str) -> Result<Run> {
    let path = run_dir(id).join("run.json");
    let text = std::fs::read_to_string(&path).with_context(|| format!("no workflow run {id}"))?;
    let run: Run =
        serde_json::from_str(&text).with_context(|| format!("reading {}", path.display()))?;
    if run.kind != "script" {
        bail!("{id} is not a script workflow run");
    }
    Ok(run)
}

/// The script runs kept, most recently updated first.
pub fn list() -> Vec<Run> {
    let mut runs: Vec<Run> = std::fs::read_dir(runs_dir())
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| std::fs::read_to_string(e.path().join("run.json")).ok())
        .filter_map(|t| serde_json::from_str::<Run>(&t).ok())
        .filter(|r| r.kind == "script")
        .collect();
    runs.sort_by_key(|r| std::cmp::Reverse(r.updated_at));
    runs
}

/// What `create_workflow` asks for.
#[derive(Debug)]
pub(crate) struct Launch {
    pub name: Option<String>,
    pub script: String,
    pub args: Value,
    pub max_concurrency: Option<usize>,
}

/// Reads `create_workflow`'s input: exactly one of `script` and `path`.
pub(crate) fn parse_launch(input: &Value, cwd: &Path) -> Result<Launch> {
    let script = input["script"].as_str().filter(|s| !s.trim().is_empty());
    let path = input["path"].as_str().filter(|s| !s.trim().is_empty());
    let script = match (script, path) {
        (Some(_), Some(_)) => bail!(
            "Provide exactly one workflow source: `script` for a script written inline, or `path` for a script file on disk. Passing both is ambiguous."
        ),
        (None, None) => bail!(
            "No workflow source arrived. Pass `script` for a script written inline, or `path` for a script file on disk. If you did pass one, the call's arguments were not valid JSON: escape backslashes and double quotes in the inline source, or write it to a file and pass `path`."
        ),
        (Some(s), None) => s.to_string(),
        (None, Some(p)) => {
            let path = crate::tools::resolve(cwd, p);
            std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?
        }
    };
    let max_concurrency = match input.get("max_concurrency") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_u64()
                .filter(|n| *n > 0)
                .ok_or_else(|| anyhow!("max_concurrency must be a positive integer"))?
                as usize,
        ),
    };
    Ok(Launch {
        name: input["name"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        script,
        args: input.get("args").cloned().unwrap_or(Value::Null),
        max_concurrency,
    })
}

/// The script a `create_workflow` call runs, if it can be read.
pub(crate) fn script_of(input: &Value, cwd: &Path) -> Option<String> {
    parse_launch(input, cwd).ok().map(|l| l.script)
}

/// A `create_workflow` call for the user: its name and size.
pub(crate) fn summarize(input: &Value) -> String {
    let script = input["script"].as_str().unwrap_or_default();
    let name = input["name"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .or_else(|| meta_name(script));
    match (name, input["path"].as_str()) {
        (Some(n), _) if !script.is_empty() => format!("{n} ({} lines)", script.lines().count()),
        (Some(n), Some(p)) => format!("{n} ({p})"),
        (None, Some(p)) => p.to_string(),
        (Some(n), None) => n,
        (None, None) => format!("{} lines", script.lines().count()),
    }
}

/// The `name` of a script's meta, read without running anything.
fn meta_name(script: &str) -> Option<String> {
    let meta = crate::script::split(script).ok()?.meta;
    let re = regex::Regex::new(r#"\bname\s*:\s*["'`]([^"'`]+)["'`]"#).expect("valid regex");
    re.captures(meta).map(|c| c[1].to_string())
}

/// Checks a launch's script and keeps the new run, not started yet.
pub(crate) fn prepare(launch: Launch, cwd: &Path, session_id: &str) -> Result<(Run, String)> {
    let (meta, body) = crate::script::check(&launch.script)?;
    let now = session::now_ms();
    let run = Run {
        id: new_id(),
        kind: "script".into(),
        name: launch.name.unwrap_or_else(|| meta.name.clone()),
        description: meta.description,
        cwd: cwd.to_path_buf(),
        session_id: session_id.to_string(),
        status: Status::Running,
        created_at: now,
        updated_at: now,
        phases: meta.phases.into_iter().map(|p| p.title).collect(),
        phase: None,
        logs: Vec::new(),
        stats: Stats::default(),
        args: launch.args,
        max_concurrency: launch.max_concurrency.unwrap_or_else(default_concurrency),
        requested_concurrency: None,
        result: None,
        error: None,
        resumed_from: None,
        cache: Vec::new(),
    };
    std::fs::create_dir_all(run_dir(&run.id))?;
    std::fs::write(run.script_path(), &launch.script)?;
    run.save()?;
    Ok((run, body))
}

/// A new run that resumes `old`: same script and arguments, with the
/// results of its finished `agent()` calls.
pub(crate) fn prepare_resume(old: &Run, session_id: &str) -> Result<(Run, String)> {
    let script = std::fs::read_to_string(old.script_path())
        .with_context(|| format!("the script of {} is gone", old.id))?;
    let (_, body) = crate::script::check(&script)?;
    let now = session::now_ms();
    let run = Run {
        id: new_id(),
        session_id: session_id.to_string(),
        status: Status::Running,
        created_at: now,
        updated_at: now,
        phase: None,
        logs: Vec::new(),
        stats: Stats::default(),
        result: None,
        error: None,
        resumed_from: Some(old.id.clone()),
        ..old.clone()
    };
    std::fs::create_dir_all(run_dir(&run.id))?;
    std::fs::write(run.script_path(), &script)?;
    run.save()?;
    Ok((run, body))
}

/// The prompt a subagent gets for `agent(prompt, opts)` (ZCode's
/// `buildAgentPrompt`).
fn agent_prompt(prompt: &str, opts: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(i) = opts["instructions"].as_str().filter(|s| !s.is_empty()) {
        parts.push(i.to_string());
    }
    if let Some(skills) = opts["skills"].as_array().filter(|a| !a.is_empty()) {
        let names: Vec<&str> = skills.iter().filter_map(Value::as_str).collect();
        parts.push(format!(
            "Use these skills if they are available: {}",
            names.join(", ")
        ));
    }
    parts.push(prompt.to_string());
    if let Some(schema) = opts.get("schema").filter(|s| !s.is_null()) {
        parts.push(format!("{STRUCTURED}\nSchema:\n{schema}"));
    }
    parts.join("\n\n")
}

/// The JSON in a subagent's answer (after ZCode's `extractJsonResponse`,
/// more forgiving): the last ```json block that parses, then any other
/// fenced block, then the whole text, then the first and the last object or
/// array in it.
pub(crate) fn extract_json(text: &str) -> Result<Value> {
    let t = text.trim();
    let fence = regex::Regex::new(r"(?s)```([A-Za-z0-9_-]*)[ \t]*\n(.*?)```").expect("valid regex");
    let blocks: Vec<(String, String)> = fence
        .captures_iter(t)
        .map(|c| (c[1].to_ascii_lowercase(), c[2].trim().to_string()))
        .collect();
    let mut candidates: Vec<String> = Vec::new();
    candidates.extend(
        blocks
            .iter()
            .rev()
            .filter(|(l, _)| l == "json")
            .map(|(_, b)| b.clone()),
    );
    candidates.extend(
        blocks
            .iter()
            .rev()
            .filter(|(l, _)| l.is_empty())
            .map(|(_, b)| b.clone()),
    );
    candidates.push(t.to_string());
    if let Some(start) = t.find(['{', '[']) {
        candidates.extend(value_end(t, start).map(|end| t[start..=end].to_string()));
    }
    // The last object: scan back from the end for one that closes there.
    if let Some(end) = t.rfind(['}', ']']) {
        let open = if t.as_bytes()[end] == b'}' { '{' } else { '[' };
        for (start, _) in t[..end]
            .match_indices(open)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
        {
            if value_end(t, start) == Some(end) {
                candidates.push(t[start..=end].to_string());
                break;
            }
        }
    }
    let mut last = None;
    for c in candidates {
        match serde_json::from_str::<Value>(&c) {
            Ok(v) if v.is_object() || v.is_array() => return Ok(v),
            Ok(_) => {}
            Err(e) => last = Some(e),
        }
    }
    Err(anyhow!(
        "not valid JSON: {}",
        last.map_or("no object or array found".to_string(), |e| e.to_string())
    ))
}

fn value_end(t: &str, start: usize) -> Option<usize> {
    let b = t.as_bytes();
    let mut stack = Vec::new();
    let mut i = start;
    while i < b.len() {
        match b[i] {
            b'"' => {
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    if b[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            b'{' => stack.push(b'}'),
            b'[' => stack.push(b']'),
            c @ (b'}' | b']') => {
                if stack.pop() != Some(c) {
                    return None;
                }
                if stack.is_empty() {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn call_key(prompt: &str, opts: &Value, phase: &Option<String>, n: usize) -> String {
    let input = json!({ "prompt": prompt, "opts": opts, "phase": phase });
    let digest = Sha256::digest(input.to_string().as_bytes());
    let hex: String = digest.iter().take(16).map(|b| format!("{b:02x}")).collect();
    format!("{hex}#{n}")
}

fn child_request(prompt: &str, opts: &Value) -> ChildRequest {
    let s = |k: &str| {
        opts[k]
            .as_str()
            .map(str::to_string)
            .filter(|s| !s.is_empty())
    };
    ChildRequest {
        prompt: agent_prompt(prompt, opts),
        label: s("label"),
        tools: opts["tools"].as_array().map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        }),
        agent_type: s("agentType").or_else(|| s("agent_type")),
        model: s("model"),
        max_turns: opts["maxTurns"].as_u64().map(|n| n as usize),
        progress: None,
    }
}

/// What a run gives back when it ends.
pub(crate) struct Ended {
    pub run: Run,
    pub usage: Usage,
    pub files: Vec<FileSnapshot>,
    pub untracked: Vec<String>,
}

/// The harness's caps on a run's `agent()` calls (see [`crate::limits`]).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Caps {
    pub limits: crate::limits::Limits,
    /// The depth of the agent that started the run.
    pub depth: usize,
}

impl Caps {
    /// Why the next `agent()` call may not start, after `tokens` spent by
    /// the run: past the spawn depth or the run's token cap.
    fn refuse(&self, tokens: u64) -> Option<String> {
        self.limits
            .check_depth(self.depth)
            .and_then(|_| self.limits.check_spend(tokens))
            .err()
    }
}

/// Runs `body` (the script of `run`) to the end, or until `cancel`, keeping
/// `run.json` up to date. `cache` holds the finished calls of the run this
/// one resumes. No more agents run at once than `caps` allow, whatever the
/// run asked for.
pub(crate) async fn execute(
    mut run: Run,
    body: String,
    cache: Vec<(String, Value, u64)>,
    spawn: Spawner,
    caps: Caps,
    cancel: CancellationToken,
) -> Ended {
    let requested = *run.requested_concurrency.get_or_insert(run.max_concurrency);
    run.max_concurrency = requested.min(caps.limits.max_concurrent_subagents.max(1));
    let cached: HashMap<String, (Value, u64)> =
        cache.into_iter().map(|(k, v, t)| (k, (v, t))).collect();
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut sandbox = Sandbox::start(body, run.args.clone());
    let limiter = Arc::new(Semaphore::new(run.max_concurrency.max(1)));
    let (done_tx, mut done_rx) = mpsc::unbounded_channel::<(u64, String, ChildOutcome, bool)>();
    let mut usage = Usage::default();
    let mut files: Vec<FileSnapshot> = Vec::new();
    let mut untracked = Vec::new();
    let children = cancel.child_token();
    let outcome: Result<Value, String> = loop {
        tokio::select! {
            // Cancelling stops the agents too, and their "Interrupted." must
            // not reach the script first and fail the run.
            biased;
            _ = cancel.cancelled() => {
                sandbox.stop();
                children.cancel();
                run.status = Status::Cancelled;
                run.error = Some("Cancelled.".into());
                break Err("Cancelled.".into());
            }
            out = sandbox.rx.recv() => {
                let Some(out) = out else { break Err("the workflow sandbox stopped".into()) };
                match out {
                    Out::Agent { id, prompt, opts, phase } => {
                        if run.stats.agent_calls + run.stats.cached >= MAX_AGENT_CALLS {
                            sandbox.deliver(id, Err(format!("Workflow agent call limit exceeded: {MAX_AGENT_CALLS}")));
                            continue;
                        }
                        let base = call_key(&prompt, &opts, &phase, 0);
                        let n = seen.entry(base.clone()).or_default();
                        let key = call_key(&prompt, &opts, &phase, *n);
                        *n += 1;
                        if let Some((value, tokens)) = cached.get(&key) {
                            run.stats.cached += 1;
                            run.cache.push(Cached { key, value: value.clone(), tokens: *tokens });
                            sandbox.deliver(id, Ok(json!({ "value": value, "tokens": tokens })));
                            continue;
                        }
                        // Cached results above cost nothing; a new agent must fit the caps.
                        if let Some(why) = caps.refuse(run.stats.tokens) {
                            sandbox.deliver(id, Err(why));
                            continue;
                        }
                        run.stats.agent_calls += 1;
                        let structured = opts.get("schema").is_some_and(|s| !s.is_null());
                        let req = child_request(&prompt, &opts);
                        let timeout = opts["timeoutMs"].as_u64();
                        let limiter = limiter.clone();
                        let spawn = spawn.clone();
                        let token = children.child_token();
                        let done_tx = done_tx.clone();
                        tokio::spawn(async move {
                            // A call still queued when the run is cancelled never starts.
                            let _permit = tokio::select! {
                                _ = token.cancelled() => return,
                                p = limiter.acquire_owned() => match p {
                                    Ok(p) => p,
                                    Err(_) => return,
                                },
                            };
                            let mut run = spawn(req, token.clone());
                            let outcome = match timeout {
                                Some(ms) => match tokio::time::timeout(std::time::Duration::from_millis(ms), &mut run).await {
                                    Ok(o) => o,
                                    Err(_) => {
                                        // Stop it, but wait for it: the files it
                                        // already changed must reach the checkpoint.
                                        token.cancel();
                                        let mut o = run.await;
                                        o.text = Err(format!("the agent timed out after {ms} ms"));
                                        o
                                    }
                                },
                                None => run.await,
                            };
                            let _ = done_tx.send((id, key, outcome, structured));
                        });
                    }
                    Out::Phase(p) => {
                        run.log(format!("phase: {p}"));
                        run.phase = Some(p);
                    }
                    Out::Log(m) => run.log(m),
                    Out::Done(r) => break r,
                }
            }
            Some((id, key, o, structured)) = done_rx.recv() => {
                let tokens = o.usage.input_tokens + o.usage.output_tokens;
                usage.add(o.usage);
                run.stats.tool_calls += o.tool_uses as u64;
                run.stats.tokens += tokens;
                for f in o.files {
                    crate::checkpoint::keep_oldest(&mut files, f);
                }
                untracked.extend(o.untracked);
                let result = o.text.and_then(|text| {
                    if structured {
                        extract_json(&text).map_err(|e| format!("Workflow agent returned non-JSON structured output: {e}"))
                    } else {
                        Ok(Value::String(text))
                    }
                });
                match result {
                    Ok(value) => {
                        run.cache.push(Cached { key, value: value.clone(), tokens });
                        sandbox.deliver(id, Ok(json!({ "value": value, "tokens": tokens })));
                    }
                    Err(e) => {
                        run.stats.failed += 1;
                        run.log(format!("agent failed: {e}"));
                        sandbox.deliver(id, Err(e));
                    }
                }
            }
        }
        run.touch();
        let _ = run.save();
    };
    children.cancel();
    // Agents still running (the run was cancelled, or the script returned
    // without awaiting them) stop now; wait for them, so their usage and the
    // files they already changed are not lost.
    drop(done_tx);
    while let Some((_, _, o, _)) = done_rx.recv().await {
        usage.add(o.usage);
        run.stats.tool_calls += o.tool_uses as u64;
        for f in o.files {
            crate::checkpoint::keep_oldest(&mut files, f);
        }
        untracked.extend(o.untracked);
    }
    match outcome {
        Ok(v) => {
            run.status = Status::Completed;
            run.result = Some(v);
        }
        Err(e) if run.status != Status::Cancelled => {
            run.status = Status::Failed;
            run.error = Some(e);
        }
        Err(_) => {}
    }
    run.touch();
    let _ = run.save();
    Ended {
        run,
        usage,
        files,
        untracked,
    }
}

/// The finished calls of `run`, to resume it.
pub(crate) fn cache_of(run: &Run) -> Vec<(String, Value, u64)> {
    run.cache
        .iter()
        .map(|c| (c.key.clone(), c.value.clone(), c.tokens))
        .collect()
}

fn stats_line(s: &Stats) -> String {
    format!(
        "agents: {} · cached: {} · failed: {} · tools: {} · tokens: {}",
        s.agent_calls, s.cached, s.failed, s.tool_calls, s.tokens
    )
}

/// A run for the user and the model (ZCode's `formatScriptWorkflowRun`).
pub fn format_run(run: &Run) -> String {
    let mut lines = vec![
        format!("workflow {} · {}", run.status.id(), run.name),
        format!("runId: {}", run.id),
        format!("script: {}", run.script_path().display()),
        stats_line(&run.stats),
    ];
    if let Some(from) = &run.resumed_from {
        lines.push(format!("resumed from: {from}"));
    }
    if let Some(p) = &run.phase {
        lines.push(format!("phase: {p}"));
    }
    if !run.logs.is_empty() {
        lines.push(String::new());
        lines.push("Log:".into());
        lines.extend(run.logs.iter().map(|l| format!("- {l}")));
    }
    if let Some(r) = &run.result {
        let text = match r {
            Value::String(s) => s.clone(),
            v => serde_json::to_string_pretty(v).unwrap_or_default(),
        };
        lines.push(String::new());
        lines.push(format!("result:\n{text}"));
    }
    if let Some(e) = &run.error {
        lines.push(String::new());
        lines.push(format!("failure: {e}"));
    }
    lines.join("\n")
}

/// What the model is told when a run it started ends.
pub(crate) fn notification(run: &Run, tool_use_id: &str, duration_ms: u128) -> String {
    let status = match run.status {
        Status::Completed => "completed",
        Status::Cancelled => "killed",
        _ => "failed",
    };
    let esc = crate::subagents::escape;
    [
        "<task-notification>".to_string(),
        format!("<task-id>{}</task-id>", esc(&run.id)),
        format!("<tool-use-id>{}</tool-use-id>", esc(tool_use_id)),
        format!("<status>{status}</status>"),
        format!(
            "<summary>{}</summary>",
            esc(&format!("Workflow \"{}\" {status}", run.name))
        ),
        format!("<result>{}</result>", esc(&format_run(run))),
        format!(
            "<usage><subagent_tokens>{}</subagent_tokens><tool_uses>{}</tool_uses><duration_ms>{duration_ms}</duration_ms></usage>",
            run.stats.tokens, run.stats.tool_calls
        ),
        "</task-notification>".into(),
    ]
    .join("\n")
}

/// `create_workflow`'s result: the run started in the background.
pub(crate) fn launched(run: &Run) -> String {
    let phases = if run.phases.is_empty() {
        "none".to_string()
    } else {
        run.phases.join(", ")
    };
    [
        format!("Workflow \"{}\" started in the background.", run.name),
        format!("runId: {}", run.id),
        format!("Script: {}", run.script_path().display()),
        format!("Phases: {phases}"),
        format!("Subagents at once: {}", run.max_concurrency),
        "You will be notified automatically when it ends. You know nothing about its results until then: do not report, assume, or predict them. Briefly tell the user what you launched; they can follow it with /dwf.".into(),
    ]
    .join("\n")
}

/// `create_workflow`.
pub(crate) fn spec() -> ToolSpec {
    ToolSpec {
        name: TOOL.into(),
        description: format!(
            "Launch a dynamic workflow: a JavaScript script that coordinates subagents deterministically, run in the background after the user confirms it. Use it only when the user asked for a workflow (/workflow) or for several coordinated subagents; a single delegation or a few lookups belong to the agent tool.\n\n{API}"
        ),
        schema: json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "Short run label in the user's language. Defaults to meta.name." },
                "script": { "type": "string", "description": "The whole workflow script, inline. Exactly one of `script` and `path`." },
                "path": { "type": "string", "description": "A script file on disk (relative or absolute). Exactly one of `script` and `path`." },
                "args": { "description": "Value exposed to the script as the global `args`, verbatim. Pass arrays/objects as JSON values, not as a JSON-encoded string." },
                "max_concurrency": { "type": "integer", "description": "Subagents working at once, above or below the default. Only when the user asks for more or less parallelism." }
            },
            "additionalProperties": false
        }),
    }
}

/// The script API, for the tool description and `/workflow`.
pub const API: &str = r#"Script contract:
- It must begin with `export const meta = { name, description, phases: [{ title, detail? }] }` — a pure literal (no variables, calls or interpolation) — followed by the body, which runs as the body of an async function: use top-level `await` and `return` the result.
- `await agent(prompt, opts?)` runs a fresh subagent (bypass mode, no subagents of its own, no access to this conversation) and resolves to its final text. opts: `label` (short display name), `phase` (phase title), `schema` (a JSON Schema: the agent must answer JSON and the call resolves to the parsed value), `instructions` (prepended), `tools` (the only tools it may use, e.g. ["read","grep","glob"]), `agentType` (a subagent type), `model`, `maxTurns`, `timeoutMs`. A failed agent rejects.
- `await parallel([() => agent(...), ...])` runs thunks at once; a thunk that throws yields null.
- `await pipeline(items, stage1, stage2, ...)` runs each item through the stages, items at once; stage(previous, item, index). A failed item yields null.
- `phase(title)` marks the current phase (match meta.phases titles); `log(message)` records progress; `args` is the value passed to create_workflow.
- Deterministic by design: `Date.now()`, argless `new Date()` and `Math.random()` throw, and there is no require, import, fetch, fs or process. Subagents do the work; the script only routes prompts and results.
- Each prompt must be self-contained: subagents start with no context. Give them file paths, the goal, and what to hand back; prefer `schema` when the script branches on a result.
- On resume (/dwf resume), calls with the same prompt and opts return their cached results, so only new or edited calls run again."#;

/// For a prompt `/workflow [task]`: the instructions that have the model
/// design a workflow and submit it (ZCode loads its dynamic-workflows skill).
pub fn workflow_command(prompt: &str) -> Option<String> {
    let rest = prompt.trim();
    let rest = rest.strip_prefix("/workflow")?;
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let task = rest.trim();
    let mut lines = vec![
        "<command-name>/workflow</command-name>".to_string(),
        "You are running agentex's built-in /workflow command: design a dynamic workflow and launch it with the create_workflow tool.".into(),
        String::new(),
        "1. Understand the task. Read just enough of the workspace to write precise, self-contained subagent prompts (paths, conventions, how to verify). Ask the user only if something blocking is unclear.".into(),
        "2. Choose the topology: fan out over independent pieces with parallel()/pipeline(), and use `schema` where the script branches on a result. Keep it as small as the task allows: each agent adds cost and time. Give each agent that changes code the command that shows its piece works (tests, build, lint) rather than adding reviewer or verifier agents; those re-read what the writer already checked.".into(),
        "3. Write the script and call create_workflow. The user sees the script and confirms it before it runs; it then runs in the background and you are notified when it ends.".into(),
        "4. After launching, briefly tell the user what the workflow does. Don't predict its results.".into(),
        String::new(),
        API.into(),
        String::new(),
        "Example:".into(),
        "```js\nexport const meta = { name: \"fix-lint\", description: \"Fix clippy warnings per crate\", phases: [{ title: \"Fix\" }] };\nphase(\"Fix\");\nconst crates = [\"crates/a\", \"crates/b\"];\nconst results = await parallel(crates.map((c) => () => agent(`Fix every clippy warning in ${c} without changing behavior; cargo clippy -p ... shows when it is clean. Report what you changed.`, { label: `fix ${c}`, schema: { type: \"object\", properties: { clean: { type: \"boolean\" }, changes: { type: \"string\" } }, required: [\"clean\", \"changes\"] } })));\nconst unfinished = crates.filter((c, i) => !results[i]?.clean);\nif (unfinished.length) log(`Still warning: ${unfinished.join(\", \")}`);\nreturn { results, unfinished };\n```".into(),
    ];
    if task.is_empty() {
        lines.push(String::new());
        lines.push("No task was given: ask the user what the workflow should accomplish before writing it.".into());
    } else {
        lines.push(String::new());
        lines.push(format!("What the workflow should accomplish:\n{task}"));
    }
    Some(lines.join("\n"))
}

/// What `/dwf [list|cancel [runId]|resume <runId>]` asks for.
#[derive(Debug, PartialEq, Eq)]
pub enum Dwf {
    List,
    Cancel(Option<String>),
    Resume(String),
}

pub const DWF_USAGE: &str = "/dwf [list|cancel [runId]|resume <runId>]";

/// Reads `/dwf ...`; `None` if `prompt` is not a /dwf command, `Err` with
/// the usage if its arguments are wrong.
pub fn parse_dwf(prompt: &str) -> Option<Result<Dwf, String>> {
    let rest = prompt.trim().strip_prefix("/dwf")?;
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let mut words = rest.split_whitespace();
    let usage = || Err(format!("Usage: {DWF_USAGE}"));
    Some(match (words.next(), words.next(), words.next()) {
        (None | Some("list"), None, None) => Ok(Dwf::List),
        (Some("cancel"), id, None) => Ok(Dwf::Cancel(id.map(str::to_string))),
        (Some("resume"), Some(id), None) => Ok(Dwf::Resume(id.to_string())),
        _ => usage(),
    })
}

/// `/dwf list`: this session's runs.
pub fn format_list(runs: &[Run], running: &[String]) -> String {
    if runs.is_empty() {
        return "No workflow runs in this session.".into();
    }
    let mut lines = vec!["Workflow runs:".to_string()];
    for r in runs {
        let resumable = r.status != Status::Completed && !running.contains(&r.id);
        lines.push(format!(
            "- {} · {} · {} · {} agents · {} tools{}",
            r.id,
            if running.contains(&r.id) {
                "running"
            } else if r.status == Status::Running {
                // Its process ended before it did.
                "interrupted"
            } else {
                r.status.id()
            },
            r.name,
            r.stats.agent_calls + r.stats.cached,
            r.stats.tool_calls,
            if resumable { " · resumable" } else { "" }
        ));
    }
    lines.join("\n")
}

/// Why `run` can't be resumed from session `cwd`, if it can't.
pub fn refuse_resume(run: &Run, cwd: &Path, running: &[String]) -> Option<String> {
    if running.contains(&run.id) {
        return Some(format!(
            "Workflow run {} is still running; cancel it first with /dwf cancel {}.",
            run.id, run.id
        ));
    }
    if run.status == Status::Completed {
        return Some(format!(
            "Workflow run {} already completed; nothing to resume.",
            run.id
        ));
    }
    if run.cwd != cwd {
        return Some(format!(
            "Workflow run {} belongs to {}, not this folder.",
            run.id,
            run.cwd.display()
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_workflow_command_does_not_shout() {
        let text = workflow_command("/workflow x").unwrap();
        assert_eq!(crate::prompt::emphasis(&text), None, "{text}");
    }

    #[test]
    fn parses_dwf() {
        assert_eq!(parse_dwf("/dwf"), Some(Ok(Dwf::List)));
        assert_eq!(parse_dwf(" /dwf list "), Some(Ok(Dwf::List)));
        assert_eq!(parse_dwf("/dwf cancel"), Some(Ok(Dwf::Cancel(None))));
        assert_eq!(
            parse_dwf("/dwf cancel wf_1"),
            Some(Ok(Dwf::Cancel(Some("wf_1".into()))))
        );
        assert_eq!(
            parse_dwf("/dwf resume wf_1"),
            Some(Ok(Dwf::Resume("wf_1".into())))
        );
        assert!(matches!(parse_dwf("/dwf resume"), Some(Err(_))));
        assert!(matches!(parse_dwf("/dwf bogus"), Some(Err(_))));
        assert_eq!(parse_dwf("/dwfx"), None);
        assert_eq!(parse_dwf("hi /dwf"), None);
    }

    #[test]
    fn workflow_command_wraps_the_task() {
        let text = workflow_command("/workflow fix the lints").unwrap();
        assert!(text.starts_with("<command-name>/workflow</command-name>"));
        assert!(text.ends_with("fix the lints"));
        assert!(
            workflow_command("/workflow")
                .unwrap()
                .contains("No task was given")
        );
        assert!(workflow_command("/workflows").is_none());
        assert!(workflow_command("run /workflow").is_none());
    }

    #[test]
    fn extracts_json() {
        assert_eq!(
            extract_json("Here:\n```json\n{\"a\": 1}\n```\nbye").unwrap(),
            json!({ "a": 1 })
        );
        assert_eq!(
            extract_json("ok {\"a\": \"}\", \"b\": [1]} trailing").unwrap(),
            json!({ "a": "}", "b": [1] })
        );
        assert_eq!(extract_json("[1, 2]").unwrap(), json!([1, 2]));
        // A command block before the verdict, and a verdict last.
        let critic = "Ran:\n```\npython3 -m unittest\nOK\n```\nAll good.\n```json\n{\"verdict\": \"pass\"}\n```";
        assert_eq!(extract_json(critic).unwrap(), json!({ "verdict": "pass" }));
        let trailing = "Checked {a} and {b}.\nVerdict: {\"verdict\": \"fail\", \"x\": {\"y\": 1}}";
        assert_eq!(
            extract_json(trailing).unwrap(),
            json!({ "verdict": "fail", "x": { "y": 1 } })
        );
        assert!(extract_json("no json here").is_err());
    }

    #[test]
    fn summarizes_calls() {
        let script = "export const meta = { name: 'demo', phases: [] };\nreturn 1;";
        assert_eq!(summarize(&json!({ "script": script })), "demo (2 lines)");
        assert_eq!(
            summarize(&json!({ "script": script, "name": "Mine" })),
            "Mine (2 lines)"
        );
        assert_eq!(summarize(&json!({ "path": "w.js" })), "w.js");
    }

    #[test]
    fn parses_launch() {
        let cwd = Path::new("/tmp");
        assert!(parse_launch(&json!({}), cwd).is_err());
        assert!(parse_launch(&json!({ "script": "x", "path": "y" }), cwd).is_err());
        let l = parse_launch(
            &json!({ "script": "s", "args": [1], "max_concurrency": 2 }),
            cwd,
        )
        .unwrap();
        assert_eq!(l.script, "s");
        assert_eq!(l.args, json!([1]));
        assert_eq!(l.max_concurrency, Some(2));
        assert!(parse_launch(&json!({ "script": "s", "max_concurrency": 0 }), cwd).is_err());
    }

    #[test]
    fn agent_prompt_adds_instructions_and_schema() {
        let p = agent_prompt(
            "do it",
            &json!({ "instructions": "be brief", "skills": ["a"], "schema": { "type": "object" } }),
        );
        assert!(p.starts_with("be brief\n\nUse these skills if they are available: a\n\ndo it"));
        assert!(p.contains(STRUCTURED));
        assert_eq!(agent_prompt("x", &Value::Null), "x");
    }

    fn fake(
        answer: fn(&str) -> Result<String, String>,
    ) -> (Spawner, Arc<std::sync::Mutex<Vec<String>>>) {
        let calls: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let c = calls.clone();
        let spawn: Spawner = Arc::new(move |req: ChildRequest, _| {
            c.lock().unwrap().push(req.prompt.clone());
            let text = answer(&req.prompt);
            Box::pin(async move {
                ChildOutcome {
                    text,
                    tool_uses: 1,
                    usage: Usage {
                        input_tokens: 10,
                        output_tokens: 5,
                        cache_read_tokens: 0,
                    },
                    files: Vec::new(),
                    untracked: Vec::new(),
                }
            })
        });
        (spawn, calls)
    }

    /// Agents that run until cancelled, then report a changed file named
    /// after their prompt.
    fn until_cancelled() -> (Spawner, Arc<std::sync::Mutex<Vec<String>>>) {
        let calls: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let c = calls.clone();
        let spawn: Spawner = Arc::new(move |req: ChildRequest, token: CancellationToken| {
            c.lock().unwrap().push(req.prompt.clone());
            let path = PathBuf::from(format!("/tmp/{}", req.prompt.trim()));
            Box::pin(async move {
                token.cancelled().await;
                ChildOutcome {
                    text: Err("Interrupted.".into()),
                    tool_uses: 1,
                    usage: Usage::default(),
                    files: vec![crate::checkpoint::FileSnapshot {
                        path,
                        before: crate::checkpoint::Before::Missing,
                        taken_at: 1,
                    }],
                    untracked: vec!["bash: x".into()],
                }
            })
        });
        (spawn, calls)
    }

    #[tokio::test]
    async fn cancel_and_timeout_keep_the_agents_file_changes() {
        let tmp = session::test_data_dir().join("cwd");
        let launch = |script: &str| Launch {
            name: None,
            script: format!("export const meta = {{ name: \"t\" }};\n{script}"),
            args: Value::Null,
            max_concurrency: Some(1),
        };
        // Timeout: the agent is stopped but its changes come back.
        let (run, body) = prepare(
            launch("const a = await agent(\"timed\", { timeoutMs: 20 }); return a;"),
            &tmp,
            "s1",
        )
        .unwrap();
        let (spawn, _) = until_cancelled();
        let ended = execute(
            run,
            body,
            Vec::new(),
            spawn,
            Caps::default(),
            CancellationToken::new(),
        )
        .await;
        assert_eq!(ended.run.status, Status::Failed);
        assert!(ended.run.error.as_deref().unwrap().contains("timed out"));
        assert_eq!(ended.files.len(), 1);
        assert_eq!(ended.untracked.len(), 1);

        // Cancel: the running agent's changes come back, the queued one
        // never starts.
        let (run, body) = prepare(
            launch(
                "const a = agent(\"one\"); const b = agent(\"two\"); return [await a, await b];",
            ),
            &tmp,
            "s1",
        )
        .unwrap();
        let (spawn, calls) = until_cancelled();
        let cancel = CancellationToken::new();
        let c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            c.cancel();
        });
        let ended = execute(run, body, Vec::new(), spawn, Caps::default(), cancel).await;
        assert_eq!(ended.run.status, Status::Cancelled, "{:?}", ended.run.error);
        assert_eq!(*calls.lock().unwrap(), vec!["one".to_string()]);
        assert_eq!(ended.files.len(), 1);
        assert_eq!(ended.files[0].path, PathBuf::from("/tmp/one"));
    }

    #[tokio::test]
    async fn runs_and_resumes_from_cache() {
        let tmp = session::test_data_dir().join("cwd");
        let script = r#"export const meta = { name: "t", phases: [{ title: "A" }] };
phase("A");
const a = await agent("first");
const b = await agent("second", { schema: { type: "object" } });
return { a, b };"#;
        let launch = Launch {
            name: None,
            script: script.into(),
            args: Value::Null,
            max_concurrency: Some(2),
        };
        let (run, body) = prepare(launch, &tmp, "s1").unwrap();
        // The second call fails the first time.
        let (spawn, _) = fake(|p| {
            if p.contains("second") {
                Err("down".into())
            } else {
                Ok("A!".into())
            }
        });
        let ended = execute(
            run,
            body,
            Vec::new(),
            spawn,
            Caps::default(),
            CancellationToken::new(),
        )
        .await;
        assert_eq!(ended.run.status, Status::Failed);
        assert!(ended.run.error.as_deref().unwrap().contains("down"));
        assert_eq!(ended.usage.input_tokens, 20);
        let failed = load(&ended.run.id).unwrap();
        assert_eq!(failed.phase.as_deref(), Some("A"));
        // Resumed: "first" comes from the cache, "second" runs again.
        let (run, body) = prepare_resume(&failed, "s1").unwrap();
        let (spawn, calls) = fake(|_| Ok("{\"ok\": true}".into()));
        let ended = execute(
            run,
            body,
            cache_of(&failed),
            spawn,
            Caps::default(),
            CancellationToken::new(),
        )
        .await;
        assert_eq!(ended.run.status, Status::Completed, "{:?}", ended.run.error);
        assert_eq!(
            ended.run.result,
            Some(json!({ "a": "A!", "b": { "ok": true } }))
        );
        assert_eq!(ended.run.stats.cached, 1);
        assert_eq!(calls.lock().unwrap().len(), 1);
        assert!(format_run(&ended.run).contains("workflow completed · t"));
        assert!(list().iter().any(|r| r.id == ended.run.id));
    }

    #[tokio::test]
    async fn the_workflow_command_example_runs() {
        let text = workflow_command("/workflow x").unwrap();
        let start = text.find("```js\n").unwrap() + "```js\n".len();
        let script = &text[start..start + text[start..].find("\n```").unwrap()];
        let launch = Launch {
            name: None,
            script: script.into(),
            args: Value::Null,
            max_concurrency: Some(2),
        };
        let tmp = session::test_data_dir().join("cwd");
        let (run, body) = prepare(launch, &tmp, "s1").unwrap();
        let (spawn, calls) = fake(|p| {
            let clean = !p.contains("crates/b");
            Ok(format!("{{\"clean\": {clean}, \"changes\": \"c\"}}"))
        });
        let caps = Caps {
            limits: Default::default(),
            depth: 0,
        };
        let ended = execute(run, body, Vec::new(), spawn, caps, CancellationToken::new()).await;
        assert_eq!(ended.run.status, Status::Completed, "{:?}", ended.run.error);
        assert_eq!(calls.lock().unwrap().len(), 2);
        assert_eq!(ended.run.result.unwrap()["unfinished"], json!(["crates/b"]));
    }

    #[tokio::test]
    async fn caps_limit_agent_calls() {
        let tmp = session::test_data_dir().join("cwd");
        let script = r#"export const meta = { name: "caps" };
const out = [];
for (const p of ["a", "b", "c"]) {
  try { out.push(await agent(p)); } catch (e) { out.push("refused: " + e.message); }
}
return out;"#;
        let launch = || Launch {
            name: None,
            script: script.into(),
            args: Value::Null,
            max_concurrency: Some(8),
        };
        let caps = |limits| Caps { limits, depth: 0 };

        // Each fake agent spends 15 tokens: the third call is over 20.
        let (run, body) = prepare(launch(), &tmp, "s1").unwrap();
        let (spawn, calls) = fake(|_| Ok("ok".into()));
        let limits = crate::limits::Limits {
            max_concurrent_subagents: 2,
            max_turn_tokens: Some(20),
            ..Default::default()
        };
        let ended = execute(
            run,
            body,
            Vec::new(),
            spawn,
            caps(limits),
            CancellationToken::new(),
        )
        .await;
        assert_eq!(ended.run.status, Status::Completed, "{:?}", ended.run.error);
        // Clamped to the cap, whatever the run asked for.
        assert_eq!(ended.run.max_concurrency, 2);
        assert_eq!(calls.lock().unwrap().len(), 2);
        let out = ended.run.result.unwrap();
        assert_eq!(out[0], "ok");
        assert_eq!(out[1], "ok");
        let refused = out[2].as_str().unwrap();
        assert!(refused.contains("max_turn_tokens = 20"), "{refused}");

        // Resumed, it is capped by the limit of the day, not the old one.
        let saved = load(&ended.run.id).unwrap();
        let (run, body) = prepare_resume(&saved, "s1").unwrap();
        let (spawn, _) = fake(|_| Ok("ok".into()));
        let ended = execute(
            run,
            body,
            cache_of(&saved),
            spawn,
            caps(Default::default()),
            CancellationToken::new(),
        )
        .await;
        assert_eq!(ended.run.max_concurrency, 4);

        // No subagents at all past the spawn depth.
        let (run, body) = prepare(launch(), &tmp, "s1").unwrap();
        let (spawn, calls) = fake(|_| Ok("ok".into()));
        let limits = crate::limits::Limits {
            max_spawn_depth: 0,
            ..Default::default()
        };
        let ended = execute(
            run,
            body,
            Vec::new(),
            spawn,
            caps(limits),
            CancellationToken::new(),
        )
        .await;
        assert_eq!(ended.run.status, Status::Completed, "{:?}", ended.run.error);
        assert!(calls.lock().unwrap().is_empty());
        let out = ended.run.result.unwrap();
        assert!(
            out[0].as_str().unwrap().contains("max_spawn_depth = 0"),
            "{out}"
        );
    }
}
