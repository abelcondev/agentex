//! The expert workflow, like ZCode's `/expert`: a durable long-task
//! workflow for large natural-language-to-code work. Subagents run its
//! phases one after another (clarify, task analysis, architecture
//! decomposition, environment setup, meta prompt), each writing a Markdown
//! artifact; the decomposition's JSON graph becomes the nodes the execute
//! phase runs in dependency order; a final critic may reopen nodes, and a
//! report ends the run. The run is saved after every step, so `/expert
//! resume` goes on where it stopped.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, anyhow, bail};
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::session;
use crate::workflow::{self, ChildOutcome, ChildRequest, Spawner};

/// ZCode's expert strategy.
const CLARIFY_MAX_ROUNDS: u32 = 3;
const CLARIFY_MIN_ROUNDS: u32 = 1;
const CLARIFY_CONFIDENCE: f32 = 0.8;
const FRONTIER_TARGET: usize = 3;
const MAX_CONCURRENT_LOOPS: usize = 2;
const MAX_PLANNER_RUNS: u32 = 10;
const REACT_MAX_ROUNDS: u32 = 30;
const CRITIC_MAX_ITERATIONS: u32 = 3;
/// How many times the critic may reopen one node.
const MAX_REOPENS: u32 = 2;
/// How many times a failing node runs before the run pauses.
const NODE_ATTEMPTS: u32 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Behavior {
    Agent,
    Graph,
    Critic,
    Complete,
}

struct PhaseDef {
    id: &'static str,
    title: &'static str,
    behavior: Behavior,
    artifact: Option<&'static str>,
    description: &'static str,
}

const PHASES: &[PhaseDef] = &[
    PhaseDef {
        id: "clarify",
        title: "Clarify",
        behavior: Behavior::Agent,
        artifact: Some("artifacts/01-clarify.md"),
        description: "Refine the user goal, assumptions, acceptance criteria, and unresolved questions. Ask only if blocking.",
    },
    PhaseDef {
        id: "task_analysis",
        title: "Task Analysis",
        behavior: Behavior::Agent,
        artifact: Some("artifacts/02-task-analysis.md"),
        description: "Map the task to repo context, constraints, risks, likely files, validation, and failure paths.",
    },
    PhaseDef {
        id: "arch_decompose",
        title: "Architecture Decompose",
        behavior: Behavior::Agent,
        artifact: Some("artifacts/03-architecture-decompose.md"),
        description: "Decompose the work into a dependency graph of implementation and verification nodes.",
    },
    PhaseDef {
        id: "env_setup",
        title: "Environment Setup",
        behavior: Behavior::Agent,
        artifact: Some("artifacts/04-env-setup.md"),
        description: "Check whether environment setup, dependencies, credentials, or local services are required.",
    },
    PhaseDef {
        id: "meta_prompt",
        title: "Meta Prompt",
        behavior: Behavior::Agent,
        artifact: Some("artifacts/05-meta-prompt.md"),
        description: "Create the execution instructions, constraints, and node prompts needed for downstream work.",
    },
    PhaseDef {
        id: "exec",
        title: "Execute",
        behavior: Behavior::Graph,
        artifact: Some("artifacts/06-exec.md"),
        description: "Execute the planned work through the normal agent runtime. Preserve small steps and validation.",
    },
    PhaseDef {
        id: "final_critic",
        title: "Final Critic",
        behavior: Behavior::Critic,
        artifact: Some("artifacts/07-final-critic.md"),
        description: "Review results against acceptance criteria, identify regressions, missing tests, and residual risk.",
    },
    PhaseDef {
        id: "complete",
        title: "Complete",
        behavior: Behavior::Complete,
        artifact: None,
        description: "Write final report and mark the run completed.",
    },
];

fn def(id: &str) -> &'static PhaseDef {
    PHASES.iter().find(|p| p.id == id).expect("known phase")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Pending,
    Active,
    Running,
    Paused,
    Completed,
    Failed,
    Cancelled,
}

impl Status {
    pub fn id(self) -> &'static str {
        match self {
            Status::Pending => "pending",
            Status::Active => "active",
            Status::Running => "running",
            Status::Paused => "paused",
            Status::Completed => "completed",
            Status::Failed => "failed",
            Status::Cancelled => "cancelled",
        }
    }

    fn terminal(self) -> bool {
        matches!(self, Status::Completed | Status::Failed | Status::Cancelled)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PhaseState {
    pub phase: String,
    pub status: Status,
    #[serde(default)]
    pub artifact: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

/// A node of the execute phase's graph.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Node {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub prompt: Option<String>,
    pub status: Status,
    #[serde(default)]
    pub attempts: u32,
    #[serde(default)]
    pub reopens: u32,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub artifact: Option<String>,
}

/// An expert run, as `workflows/<id>/run.json` keeps it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Run {
    pub id: String,
    /// Always "expert".
    pub kind: String,
    pub task: String,
    pub cwd: PathBuf,
    pub session_id: String,
    pub status: Status,
    pub created_at: u64,
    pub updated_at: u64,
    pub phases: Vec<PhaseState>,
    #[serde(default)]
    pub nodes: Vec<Node>,
    #[serde(default)]
    pub report: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

impl Run {
    pub fn new(task: &str, cwd: &Path, session_id: &str) -> Self {
        let now = session::now_ms();
        Self {
            id: workflow::new_id(),
            kind: "expert".into(),
            task: task.to_string(),
            cwd: cwd.to_path_buf(),
            session_id: session_id.to_string(),
            status: Status::Running,
            created_at: now,
            updated_at: now,
            phases: PHASES
                .iter()
                .map(|p| PhaseState {
                    phase: p.id.into(),
                    status: Status::Pending,
                    artifact: None,
                    error: None,
                })
                .collect(),
            nodes: Vec::new(),
            report: None,
            error: None,
        }
    }

    pub fn dir(&self) -> PathBuf {
        workflow::run_dir(&self.id)
    }

    pub fn save(&self) -> Result<()> {
        let dir = self.dir();
        std::fs::create_dir_all(&dir)?;
        let tmp = dir.join("run.json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(tmp, dir.join("run.json"))?;
        Ok(())
    }

    fn phase_mut(&mut self, id: &str) -> &mut PhaseState {
        self.phases
            .iter_mut()
            .find(|p| p.phase == id)
            .expect("known phase")
    }

    fn phase(&self, id: &str) -> &PhaseState {
        self.phases
            .iter()
            .find(|p| p.phase == id)
            .expect("known phase")
    }

    fn set_phase(&mut self, id: &str, status: Status, error: Option<String>) {
        let p = self.phase_mut(id);
        p.status = status;
        p.error = error;
        self.updated_at = session::now_ms();
    }

    /// The artifacts written so far, as `- Title: path` lines.
    fn artifacts(&self) -> Vec<String> {
        self.phases
            .iter()
            .filter_map(|p| {
                let a = p.artifact.as_ref()?;
                Some(format!(
                    "- {}: {}",
                    def(&p.phase).title,
                    self.dir().join(a).display()
                ))
            })
            .collect()
    }

    fn write_artifact(&self, rel: &str, text: &str) -> Result<()> {
        let path = self.dir().join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, text)?;
        Ok(())
    }

    /// Makes work that was active when the run stopped pending again
    /// (ZCode's `reconcileWorkflowSnapshotForResume`).
    pub fn reset_active(&mut self) {
        const REASON: &str =
            "Reset during workflow resume because the previous run stopped before completion.";
        for p in &mut self.phases {
            if p.status == Status::Active {
                p.status = Status::Pending;
                p.error = Some(REASON.into());
            }
        }
        for n in &mut self.nodes {
            if n.status == Status::Active {
                n.status = Status::Pending;
                n.error = Some(REASON.into());
            }
        }
    }
}

impl Run {
    /// Readies a paused run for `/expert resume`: active work becomes pending
    /// and nodes that used up their attempts get a fresh set, so the scheduler
    /// starts them again instead of pausing on them at once.
    pub fn prepare_resume(&mut self) {
        self.reset_active();
        for n in &mut self.nodes {
            if n.status == Status::Failed {
                n.status = Status::Pending;
                n.attempts = 0;
            }
        }
    }
}

/// Loads expert run `id`.
pub fn load(id: &str) -> Result<Run> {
    let path = workflow::run_dir(id).join("run.json");
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("no expert workflow run {id}"))?;
    let run: Run =
        serde_json::from_str(&text).with_context(|| format!("reading {}", path.display()))?;
    if run.kind != "expert" {
        bail!("{id} is not an expert workflow run; use /dwf");
    }
    Ok(run)
}

/// The latest expert run of folder `cwd`.
pub fn latest(cwd: &Path) -> Option<Run> {
    std::fs::read_dir(workflow::runs_dir())
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| std::fs::read_to_string(e.path().join("run.json")).ok())
        .filter_map(|t| serde_json::from_str::<Run>(&t).ok())
        .filter(|r| r.kind == "expert" && r.cwd == cwd)
        .max_by_key(|r| r.updated_at)
}

/// The run `id` names, or the latest one of `cwd`.
pub fn resolve(id: Option<&str>, cwd: &Path) -> Result<Run> {
    match id {
        Some(id) => load(id),
        None => latest(cwd).ok_or_else(|| anyhow!("No expert workflow found.")),
    }
}

/// What `/expert [status|resume|stop|<task>]` asks for.
#[derive(Debug, PartialEq, Eq)]
pub enum Expert {
    Status(Option<String>),
    Resume(Option<String>),
    Stop(Option<String>),
    Start(String),
}

pub const USAGE: &str = "/expert [status|resume|stop|<task>]";

/// Reads `/expert ...`; `None` if `prompt` is not an /expert command.
pub fn parse(prompt: &str) -> Option<Expert> {
    let rest = prompt.trim().strip_prefix("/expert")?;
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let rest = rest.trim();
    let (word, arg) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    let arg = arg.trim();
    // A run id after the subcommand; anything else is a task.
    let id = (!arg.is_empty() && !arg.contains(char::is_whitespace)).then(|| arg.to_string());
    let subcommand = arg.is_empty() || id.is_some();
    Some(match word {
        "" => Expert::Status(None),
        "status" if subcommand => Expert::Status(id),
        "resume" if subcommand => Expert::Resume(id),
        "stop" if subcommand => Expert::Stop(id),
        _ => Expert::Start(rest.to_string()),
    })
}

/// A run for the user (ZCode's `formatExpertWorkflowStatus`).
pub fn format_status(run: &Run) -> String {
    let mut lines = vec![
        format!("Expert workflow {}", run.id),
        format!("Status: {}", run.status.id()),
        format!("Task: {}", run.task),
        format!("Directory: {}", run.cwd.display()),
        String::new(),
        "Phases:".into(),
    ];
    for p in &run.phases {
        let mark = match p.status {
            Status::Completed => "[x]",
            Status::Active => ">",
            _ => "-",
        };
        let err = p
            .error
            .as_ref()
            .map(|e| format!(" ({e})"))
            .unwrap_or_default();
        lines.push(format!("  {mark} {}: {}{err}", p.phase, p.status.id()));
    }
    if !run.nodes.is_empty() {
        lines.push(String::new());
        lines.push("Nodes:".into());
        for n in &run.nodes {
            let err = n
                .error
                .as_ref()
                .map(|e| format!(" ({e})"))
                .unwrap_or_default();
            lines.push(format!("  - {}: {}{err}", n.id, n.status.id()));
        }
    }
    if let Some(r) = &run.report {
        lines.push(String::new());
        lines.push(format!("Report: {r}"));
    }
    if let Some(e) = &run.error
        && run.status == Status::Paused
    {
        lines.push(String::new());
        lines.push(format!("Paused: {e}"));
        lines.push("Use /expert resume to go on.".into());
    }
    lines.join("\n")
}

/// The run's last word (ZCode's `formatExpertWorkflowCompletion`).
pub fn format_completion(run: &Run) -> String {
    let mut lines = vec![
        format!("Expert workflow {} {}.", run.id, run.status.id()),
        format!("Task: {}", run.task),
    ];
    if let Some(r) = &run.report {
        lines.push(format!("Report: {r}"));
    }
    if run.status == Status::Paused
        && let Some(e) = &run.error
    {
        lines.push(format!("Paused: {e}"));
        lines.push("Use /expert resume to go on.".into());
    }
    // Paragraphs: the app shows it as Markdown.
    lines.join("\n\n")
}

fn strategy() -> String {
    [
        "Scheduling strategy:".to_string(),
        format!(
            "- Clarify max rounds: {CLARIFY_MAX_ROUNDS}, min rounds: {CLARIFY_MIN_ROUNDS}, confidence threshold: {CLARIFY_CONFIDENCE}"
        ),
        format!(
            "- Executor frontier target: {FRONTIER_TARGET}, max concurrent loops: {MAX_CONCURRENT_LOOPS}, max planner runs: {MAX_PLANNER_RUNS}"
        ),
        format!("- React loop max rounds: {REACT_MAX_ROUNDS}"),
        format!("- Final critic max iterations: {CRITIC_MAX_ITERATIONS}"),
    ]
    .join("\n")
}

/// Keeps the artifacts out of the project: the run saves them.
const ARTIFACT_IS_ANSWER: &str = "Give the artifact as your final answer: the workflow saves it with the run. Do not write it to a file yourself.";

const GRAPH_CONTRACT: &str = r#"Architecture graph contract:
Return a JSON object, either raw or fenced as ```json, so the workflow runtime can seed the exec DAG:
{"nodes":[{"id":"implement_auth","title":"Implement auth","description":"small executable unit","dependsOn":["setup_config"],"prompt":"optional node-specific instructions"}],"edges":[{"from":"setup_config","to":"implement_auth"}],"reasoning":"brief rationale"}
Node ids must be unique, references must point to real node ids, and edges must not create cycles."#;

const NODE_PROMPTS_CONTRACT: &str = r#"Node prompts contract:
End with a JSON object, raw or fenced as ```json, giving each exec node its instructions:
{"nodes":[{"id":"implement_auth","prompt":"concrete instructions for this node"}]}
Use the node ids of the architecture artifact."#;

const CRITIC_CONTRACT: &str = r#"Verdict contract:
End with a JSON object, raw or fenced as ```json:
{"verdict":"pass"|"fail","reasoning":"why","acceptanceGaps":["..."],"reopenProposals":[{"nodeId":"implement_auth","reason":"what is wrong","severity":"critical"|"major"|"minor"}]}
Fail only for real gaps against the acceptance criteria; propose reopening the exec nodes whose work must be redone."#;

/// The prompt of an agent phase (ZCode's `buildPhasePrompt`).
fn phase_prompt(run: &Run, phase: &PhaseDef) -> String {
    let artifacts = run.artifacts();
    let mut lines = vec![
        format!("You are running the agentex workflow phase: {}.", phase.id),
        format!("Workflow run: {}", run.id),
        format!("Working directory: {}", run.cwd.display()),
        String::new(),
        format!("User task:\n{}", run.task),
        String::new(),
        strategy(),
        String::new(),
        format!("Phase objective:\n{}", phase.description),
        String::new(),
        if artifacts.is_empty() {
            "No previous artifacts yet.".to_string()
        } else {
            format!(
                "Previous artifacts available on disk:\n{}",
                artifacts.join("\n")
            )
        },
    ];
    let contract = match phase.id {
        "arch_decompose" => Some(GRAPH_CONTRACT),
        "meta_prompt" if !run.nodes.is_empty() => Some(NODE_PROMPTS_CONTRACT),
        "final_critic" => Some(CRITIC_CONTRACT),
        _ => None,
    };
    if let Some(c) = contract {
        lines.push(String::new());
        lines.push(c.to_string());
    }
    if phase.id == "meta_prompt" && !run.nodes.is_empty() {
        lines.push("Exec nodes:".into());
        lines.extend(run.nodes.iter().map(|n| format!("- {}: {}", n.id, n.title)));
    }
    if phase.id == "final_critic" && !run.nodes.is_empty() {
        lines.push("Exec nodes:".into());
        lines.extend(
            run.nodes
                .iter()
                .map(|n| format!("- {}: {} ({})", n.id, n.title, n.status.id())),
        );
    }
    lines.push(String::new());
    lines.push("Output a concise Markdown artifact for this phase. Preserve concrete file paths, commands, risks, and next actions. If this phase executes code, make the edits and run focused validation when practical.".into());
    lines.push(ARTIFACT_IS_ANSWER.into());
    lines.join("\n")
}

/// The prompt of an exec node (ZCode's `buildScheduledNodePrompt`).
fn node_prompt(run: &Run, node: &Node) -> String {
    let artifacts = run.artifacts();
    let mut lines = vec![
        "You are running an agentex workflow node inside phase: exec.".to_string(),
        format!("Workflow run: {}", run.id),
        format!("Working directory: {}", run.cwd.display()),
        String::new(),
        format!("User task:\n{}", run.task),
        String::new(),
        format!("Node: {}", node.title),
        format!("Node id: {}", node.id),
    ];
    if let Some(d) = &node.description {
        lines.push(format!("Node objective:\n{d}"));
    }
    if let Some(p) = &node.prompt {
        lines.push(format!("Node prompt:\n{p}"));
    }
    if let Some(e) = &node.error {
        lines.push(format!("A previous attempt was rejected: {e}"));
    }
    lines.extend([
        String::new(),
        "Scheduling constraints:".into(),
        format!("- Max concurrent loops: {MAX_CONCURRENT_LOOPS}"),
        format!("- React loop max rounds: {REACT_MAX_ROUNDS}"),
        String::new(),
        if artifacts.is_empty() {
            "No previous artifacts yet.".to_string()
        } else {
            format!("Previous artifacts available on disk:\n{}", artifacts.join("\n"))
        },
        String::new(),
        "Execute only this node's scope. Return a concise Markdown artifact with changes, validation, and residual risk.".into(),
        ARTIFACT_IS_ANSWER.into(),
    ]);
    lines.join("\n")
}

fn str_of<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| v.get(*k).and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn strs_of(v: &Value, keys: &[&str]) -> Vec<String> {
    keys.iter()
        .find_map(|k| v.get(*k).and_then(Value::as_array))
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// The exec nodes in the decomposition's JSON (ZCode's
/// `parseWorkflowGraphSeed`, lenient about key names). Edges become
/// dependencies; unknown references, duplicates and cycles are refused.
pub fn parse_graph(text: &str) -> Result<Vec<Node>> {
    let v = workflow::extract_json(text)?;
    let (nodes, edges) = match &v {
        Value::Array(a) => (a.clone(), Vec::new()),
        Value::Object(_) => (
            ["nodes", "newNodes", "new_nodes"]
                .iter()
                .find_map(|k| v.get(*k).and_then(Value::as_array).cloned())
                .unwrap_or_default(),
            ["edges", "newEdges", "new_edges"]
                .iter()
                .find_map(|k| v.get(*k).and_then(Value::as_array).cloned())
                .unwrap_or_default(),
        ),
        _ => bail!("the graph is not a JSON object"),
    };
    let mut out: Vec<Node> = Vec::new();
    for n in &nodes {
        let Some(id) = str_of(n, &["id", "name", "nodeId", "node_id"]) else {
            continue;
        };
        if out.iter().any(|o| o.id == id) {
            bail!("duplicate node id: {id}");
        }
        out.push(Node {
            id: id.to_string(),
            title: str_of(n, &["title", "summary"]).unwrap_or(id).to_string(),
            description: str_of(n, &["description", "goal"]).map(str::to_string),
            depends_on: strs_of(n, &["dependsOn", "depends_on", "references", "inputs"]),
            prompt: str_of(n, &["prompt", "instructions"]).map(str::to_string),
            status: Status::Pending,
            attempts: 0,
            reopens: 0,
            error: None,
            artifact: None,
        });
    }
    for e in &edges {
        let (Some(from), Some(to)) = (str_of(e, &["from", "source"]), str_of(e, &["to", "target"]))
        else {
            continue;
        };
        if from == to {
            bail!("self-loop edge: {from} -> {to}");
        }
        let from = from.to_string();
        let node = out
            .iter_mut()
            .find(|n| n.id == to)
            .ok_or_else(|| anyhow!("edge to unknown node: {to}"))?;
        if !node.depends_on.contains(&from) {
            node.depends_on.push(from);
        }
    }
    let ids: HashSet<&str> = out.iter().map(|n| n.id.as_str()).collect();
    for n in &out {
        for d in &n.depends_on {
            if !ids.contains(d.as_str()) {
                bail!("node {} depends on unknown node {d}", n.id);
            }
        }
    }
    // Kahn's algorithm: every node must come out.
    let mut indegree: HashMap<&str, usize> = out
        .iter()
        .map(|n| (n.id.as_str(), n.depends_on.len()))
        .collect();
    let mut ready: Vec<&str> = indegree
        .iter()
        .filter(|(_, d)| **d == 0)
        .map(|(id, _)| *id)
        .collect();
    let mut seen = 0;
    while let Some(id) = ready.pop() {
        seen += 1;
        for n in out.iter().filter(|n| n.depends_on.iter().any(|d| d == id)) {
            let d = indegree.get_mut(n.id.as_str()).expect("known node");
            *d -= 1;
            if *d == 0 {
                ready.push(&n.id);
            }
        }
    }
    if seen != out.len() {
        bail!("the graph has a cycle");
    }
    Ok(out)
}

/// The per-node prompts in the meta prompt's JSON (ZCode's
/// `parseWorkflowNodePromptUpdateSet`).
pub fn parse_node_prompts(text: &str) -> Vec<(String, String)> {
    let Ok(v) = workflow::extract_json(text) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let list = match &v {
        Value::Array(a) => a.clone(),
        _ => ["nodes", "nodePrompts", "node_prompts"]
            .iter()
            .find_map(|k| v.get(*k).and_then(Value::as_array).cloned())
            .unwrap_or_default(),
    };
    for n in &list {
        if let (Some(id), Some(p)) = (
            str_of(n, &["id", "name", "nodeId", "node_id"]),
            str_of(
                n,
                &[
                    "prompt",
                    "instructions",
                    "instruction",
                    "metaPrompt",
                    "nodePrompt",
                ],
            ),
        ) {
            out.push((id.to_string(), p.to_string()));
        }
    }
    // {"nodePrompts": {"id": "prompt"}}
    for key in ["nodePrompts", "node_prompts", "prompts"] {
        if let Some(map) = v.get(key).and_then(Value::as_object) {
            for (id, p) in map {
                if let Some(p) = p.as_str() {
                    out.push((id.clone(), p.to_string()));
                }
            }
        }
    }
    out
}

/// The critic's verdict.
#[derive(Debug, PartialEq)]
pub struct Verdict {
    pub pass: bool,
    pub reasoning: String,
    /// (node id, reason)
    pub reopen: Vec<(String, String)>,
}

/// Reads the critic's JSON verdict (ZCode's `parseCriticResult`).
pub fn parse_verdict(text: &str) -> Result<Verdict> {
    let v = workflow::extract_json(text)
        .map_err(|_| anyhow!("Workflow critic did not return JSON verdict data"))?;
    let pass = match (
        v.get("verdict").and_then(Value::as_str),
        v.get("passed").and_then(Value::as_bool),
        v.get("overallVerdict").and_then(Value::as_str),
    ) {
        (Some("pass"), _, _) => true,
        (Some("fail"), _, _) => false,
        (_, Some(p), _) => p,
        (_, _, Some(o)) => o == "approved" || o == "conditionallyApproved",
        _ => bail!("Workflow critic did not return JSON verdict data"),
    };
    let reasoning = str_of(&v, &["reasoning", "summary"])
        .unwrap_or_default()
        .to_string();
    let mut reopen = Vec::new();
    let mut seen = HashSet::new();
    let proposals = ["reopenProposals", "reopen_proposals"]
        .iter()
        .find_map(|k| v.get(*k).and_then(Value::as_array).cloned())
        .unwrap_or_default();
    for p in &proposals {
        if let (Some(id), Some(reason)) = (
            str_of(p, &["nodeId", "node_id", "nodeName", "node_name"]),
            str_of(p, &["reason", "issue"]),
        ) && seen.insert(id.to_string())
        {
            reopen.push((id.to_string(), reason.to_string()));
        }
    }
    for id in strs_of(&v, &["reopenNodes"]) {
        if seen.insert(id.clone()) {
            let reason = if reasoning.is_empty() {
                "critic requested reopen".to_string()
            } else {
                reasoning.clone()
            };
            reopen.push((id, reason));
        }
    }
    Ok(Verdict {
        pass,
        reasoning,
        reopen,
    })
}

/// Progress for the UI.
pub(crate) enum Progress {
    /// A subagent starts: `id` is its activity, shown as a tool call.
    Started {
        id: String,
        title: String,
    },
    Finished {
        id: String,
        text: String,
        ok: bool,
    },
    Note(String),
}

/// Runs `run` until it completes, fails, pauses on an error, or is
/// cancelled (then it pauses too, so `/expert resume` can go on). Returns
/// what the subagents' runs added, for the session.
pub(crate) async fn drive(
    run: &mut Run,
    spawn: &Spawner,
    cancel: &CancellationToken,
    progress: &(dyn Fn(Progress) + Send + Sync),
) -> Vec<ChildOutcome> {
    let mut outcomes = Vec::new();
    run.status = Status::Running;
    run.error = None;
    let _ = run.save();
    let result = phases(run, spawn, cancel, progress, &mut outcomes).await;
    match result {
        Ok(()) => {}
        Err(e) => {
            run.reset_active();
            run.status = Status::Paused;
            run.error = Some(if cancel.is_cancelled() {
                "Interrupted.".into()
            } else {
                format!("{e:#}")
            });
        }
    }
    run.updated_at = session::now_ms();
    let _ = run.save();
    outcomes
}

async fn phases(
    run: &mut Run,
    spawn: &Spawner,
    cancel: &CancellationToken,
    progress: &(dyn Fn(Progress) + Send + Sync),
    outcomes: &mut Vec<ChildOutcome>,
) -> Result<()> {
    for phase in PHASES {
        if run.phase(phase.id).status == Status::Completed
            || (phase.behavior == Behavior::Critic && run.phase(phase.id).status == Status::Failed)
        {
            continue;
        }
        if cancel.is_cancelled() {
            bail!("Interrupted.");
        }
        match phase.behavior {
            Behavior::Agent => {
                let text = agent_phase(run, phase, spawn, cancel, progress, outcomes).await?;
                if phase.id == "arch_decompose" {
                    match parse_graph(&text) {
                        Ok(nodes) if !nodes.is_empty() => {
                            progress(Progress::Note(format!(
                                "Execution graph: {} node{}",
                                nodes.len(),
                                if nodes.len() == 1 { "" } else { "s" }
                            )));
                            run.nodes = nodes;
                        }
                        Ok(_) => {}
                        Err(e) => progress(Progress::Note(format!(
                            "No execution graph in the decomposition ({e}); the execute phase runs as one step."
                        ))),
                    }
                }
                if phase.id == "meta_prompt" {
                    for (id, prompt) in parse_node_prompts(&text) {
                        if let Some(n) = run.nodes.iter_mut().find(|n| n.id == id) {
                            n.prompt = Some(prompt);
                        }
                    }
                }
                run.save()?;
            }
            Behavior::Graph => {
                graph_phase(run, spawn, cancel, progress, outcomes).await?;
            }
            Behavior::Critic => {
                critic_phase(run, spawn, cancel, progress, outcomes).await?;
            }
            Behavior::Complete => {
                let report = report(run);
                run.write_artifact("report.md", &report)?;
                let path = run.dir().join("report.md");
                run.report = Some(path.display().to_string());
                run.set_phase(phase.id, Status::Completed, None);
                run.phase_mut(phase.id).artifact = Some("report.md".into());
                run.status = Status::Completed;
                run.save()?;
            }
        }
    }
    Ok(())
}

/// Runs one subagent for `title` and gives back its text.
async fn child(
    run_id: &str,
    title: String,
    prompt: String,
    spawn: &Spawner,
    cancel: &CancellationToken,
    progress: &(dyn Fn(Progress) + Send + Sync),
    outcomes: &mut Vec<ChildOutcome>,
) -> Result<String> {
    let activity = format!("{run_id}:{}", workflow::new_id());
    progress(Progress::Started {
        id: activity.clone(),
        title: title.clone(),
    });
    let mut o = spawn(
        ChildRequest {
            prompt,
            label: Some(title),
            progress: Some(activity.clone()),
            ..ChildRequest::default()
        },
        cancel.child_token(),
    )
    .await;
    let text = std::mem::replace(&mut o.text, Ok(String::new()));
    outcomes.push(o);
    if cancel.is_cancelled() {
        progress(Progress::Finished {
            id: activity,
            text: "Interrupted.".into(),
            ok: false,
        });
        bail!("Interrupted.");
    }
    match text {
        Ok(t) => {
            progress(Progress::Finished {
                id: activity,
                text: t.clone(),
                ok: true,
            });
            Ok(t)
        }
        Err(e) => {
            progress(Progress::Finished {
                id: activity,
                text: e.clone(),
                ok: false,
            });
            Err(anyhow!(e))
        }
    }
}

async fn agent_phase(
    run: &mut Run,
    phase: &PhaseDef,
    spawn: &Spawner,
    cancel: &CancellationToken,
    progress: &(dyn Fn(Progress) + Send + Sync),
    outcomes: &mut Vec<ChildOutcome>,
) -> Result<String> {
    run.set_phase(phase.id, Status::Active, None);
    run.save()?;
    let prompt = phase_prompt(run, phase);
    let id = run.id.clone();
    match child(
        &id,
        phase.title.into(),
        prompt,
        spawn,
        cancel,
        progress,
        outcomes,
    )
    .await
    {
        Ok(text) => {
            let rel = phase.artifact.unwrap_or("artifacts/phase.md");
            run.write_artifact(rel, &text)?;
            run.phase_mut(phase.id).artifact = Some(rel.into());
            run.set_phase(phase.id, Status::Completed, None);
            run.save()?;
            Ok(text)
        }
        Err(e) => {
            // Pending, so a resume runs it again.
            run.set_phase(phase.id, Status::Pending, Some(format!("{e:#}")));
            run.save()?;
            Err(e.context(format!("{} failed", phase.title)))
        }
    }
}

/// The execute phase: the graph's nodes in dependency order, at most
/// [`MAX_CONCURRENT_LOOPS`] at once; without a graph, one subagent.
async fn graph_phase(
    run: &mut Run,
    spawn: &Spawner,
    cancel: &CancellationToken,
    progress: &(dyn Fn(Progress) + Send + Sync),
    outcomes: &mut Vec<ChildOutcome>,
) -> Result<()> {
    let phase = def("exec");
    if run.nodes.is_empty() {
        agent_phase(run, phase, spawn, cancel, progress, outcomes).await?;
        return Ok(());
    }
    run.set_phase(phase.id, Status::Active, None);
    run.save()?;
    let mut running = FuturesUnordered::new();
    let run_id = run.id.clone();
    // The first node that used up its attempts: nothing new starts after it,
    // but the nodes already running finish and keep their results.
    let mut failed: Option<(String, String)> = None;
    loop {
        let done: HashSet<String> = run
            .nodes
            .iter()
            .filter(|n| n.status == Status::Completed)
            .map(|n| n.id.clone())
            .collect();
        // Start what is ready, up to the limit.
        while failed.is_none() && running.len() < MAX_CONCURRENT_LOOPS {
            let Some(i) = run.nodes.iter().position(|n| {
                n.status == Status::Pending && n.depends_on.iter().all(|d| done.contains(d))
            }) else {
                break;
            };
            run.nodes[i].status = Status::Active;
            run.nodes[i].attempts += 1;
            let node = run.nodes[i].clone();
            let prompt = node_prompt(run, &node);
            let activity = format!("{run_id}:{}", workflow::new_id());
            progress(Progress::Started {
                id: activity.clone(),
                title: format!("Execute · {}", node.title),
            });
            let fut = spawn(
                ChildRequest {
                    prompt,
                    label: Some(node.title.clone()),
                    progress: Some(activity.clone()),
                    ..ChildRequest::default()
                },
                cancel.child_token(),
            );
            running.push(async move { (node.id, activity, fut.await) });
        }
        run.save()?;
        let Some((id, activity, mut o)) = running.next().await else {
            break;
        };
        let text = std::mem::replace(&mut o.text, Ok(String::new()));
        outcomes.push(o);
        let i = run
            .nodes
            .iter()
            .position(|n| n.id == id)
            .expect("known node");
        if cancel.is_cancelled() {
            progress(Progress::Finished {
                id: activity,
                text: "Interrupted.".into(),
                ok: false,
            });
            // Let the others stop too.
            while let Some((_, _, o)) = running.next().await {
                outcomes.push(o);
            }
            bail!("Interrupted.");
        }
        match text {
            Ok(t) => {
                progress(Progress::Finished {
                    id: activity,
                    text: t.clone(),
                    ok: true,
                });
                let rel = format!("artifacts/exec/{}.md", safe_name(&id));
                run.write_artifact(&rel, &t)?;
                let n = &mut run.nodes[i];
                n.status = Status::Completed;
                n.error = None;
                n.artifact = Some(rel);
            }
            Err(e) => {
                progress(Progress::Finished {
                    id: activity,
                    text: e.clone(),
                    ok: false,
                });
                let n = &mut run.nodes[i];
                n.error = Some(e.clone());
                if n.attempts < NODE_ATTEMPTS {
                    n.status = Status::Pending;
                } else {
                    n.status = Status::Failed;
                    failed.get_or_insert((id, e));
                }
            }
        }
    }
    if let Some((id, e)) = failed {
        run.set_phase(phase.id, Status::Pending, Some(format!("node {id} failed")));
        run.save()?;
        bail!("Workflow exec scheduler paused: node {id} failed: {e}");
    }
    if let Some(n) = run.nodes.iter().find(|n| n.status != Status::Completed) {
        bail!(
            "Workflow exec scheduler paused: node {} is {}",
            n.id,
            n.status.id()
        );
    }
    let summary = scheduler_summary(run);
    let rel = phase.artifact.expect("exec has an artifact");
    run.write_artifact(rel, &summary)?;
    run.phase_mut(phase.id).artifact = Some(rel.into());
    run.set_phase(phase.id, Status::Completed, None);
    run.save()?;
    Ok(())
}

/// The final critic: up to [`CRITIC_MAX_ITERATIONS`] reviews; a failing one
/// reopens the nodes it names and runs them again.
async fn critic_phase(
    run: &mut Run,
    spawn: &Spawner,
    cancel: &CancellationToken,
    progress: &(dyn Fn(Progress) + Send + Sync),
    outcomes: &mut Vec<ChildOutcome>,
) -> Result<()> {
    let phase = def("final_critic");
    for iteration in 1..=CRITIC_MAX_ITERATIONS {
        let text = agent_phase(run, phase, spawn, cancel, progress, outcomes).await?;
        let verdict = match parse_verdict(&text) {
            Ok(v) => v,
            Err(e) => {
                run.set_phase(phase.id, Status::Pending, Some(format!("{e:#}")));
                run.save()?;
                return Err(e);
            }
        };
        if verdict.pass {
            progress(Progress::Note(format!(
                "Final critic passed (iteration {iteration})."
            )));
            return Ok(());
        }
        let mut reopened = Vec::new();
        for (id, reason) in &verdict.reopen {
            if let Some(n) = run.nodes.iter_mut().find(|n| &n.id == id)
                && n.status == Status::Completed
                && n.reopens < MAX_REOPENS
            {
                n.status = Status::Pending;
                n.reopens += 1;
                n.attempts = 0;
                n.error = Some(reason.clone());
                reopened.push(id.clone());
            }
        }
        if reopened.is_empty() {
            progress(Progress::Note(format!(
                "Final critic failed with nothing to reopen: {}",
                verdict.reasoning
            )));
            return Ok(());
        }
        progress(Progress::Note(format!(
            "Final critic reopened node(s): {}",
            reopened.join(", ")
        )));
        let reason = format!("Final critic reopened node(s): {}", reopened.join(", "));
        run.set_phase("exec", Status::Pending, Some(reason.clone()));
        run.set_phase(phase.id, Status::Pending, Some(reason));
        run.save()?;
        graph_phase(run, spawn, cancel, progress, outcomes).await?;
    }
    run.set_phase(
        phase.id,
        Status::Failed,
        Some("Final critic iteration limit reached.".into()),
    );
    run.save()?;
    Ok(())
}

fn safe_name(id: &str) -> String {
    let s: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._-".contains(c) {
                c
            } else {
                '-'
            }
        })
        .collect();
    let s = s.trim_matches('-');
    if s.is_empty() {
        "node".into()
    } else {
        s.into()
    }
}

/// ZCode's `buildScheduledPhaseSummary`.
fn scheduler_summary(run: &Run) -> String {
    let mut lines = vec![
        "# exec Scheduler Summary".to_string(),
        String::new(),
        format!("Run: {}", run.id),
        String::new(),
        "## Nodes".into(),
        String::new(),
    ];
    for n in &run.nodes {
        let mut line = format!("- {}: {}", n.id, n.status.id());
        if n.attempts > 0 {
            line.push_str(&format!(" attempts={}", n.attempts));
        }
        if let Some(a) = &n.artifact {
            line.push_str(&format!(" ({})", run.dir().join(a).display()));
        }
        lines.push(line);
    }
    lines.push(String::new());
    lines.join("\n")
}

/// ZCode's `buildReport`.
fn report(run: &Run) -> String {
    let mut lines = vec![
        "# Workflow Report".to_string(),
        String::new(),
        format!("Run: {}", run.id),
        format!("Task: {}", run.task),
        format!("Directory: {}", run.cwd.display()),
        String::new(),
        "## Phases".into(),
        String::new(),
    ];
    for p in &run.phases {
        let mut line = format!("- {}: {}", p.phase, p.status.id());
        if let Some(a) = &p.artifact {
            line.push_str(&format!(" ({})", run.dir().join(a).display()));
        }
        if let Some(e) = &p.error {
            line.push_str(&format!(" error={e}"));
        }
        lines.push(line);
    }
    if !run.nodes.is_empty() {
        lines.push(String::new());
        lines.push("## Nodes".into());
        lines.push(String::new());
        for n in &run.nodes {
            lines.push(format!("- {} ({}): {}", n.id, n.title, n.status.id()));
        }
    }
    lines.push(String::new());
    lines.push("## Artifacts".into());
    lines.push(String::new());
    lines.extend(run.artifacts());
    lines.push(String::new());
    lines.join("\n")
}

/// Whether a stopped run can be resumed, or why not.
pub fn refuse_resume(run: &Run) -> Option<String> {
    run.status.terminal().then(|| format_status(run))
}

/// `/expert stop`: marks a run that isn't running cancelled.
pub fn stop(run: &mut Run) -> Result<()> {
    if !run.status.terminal() {
        run.status = Status::Cancelled;
        for p in &mut run.phases {
            if matches!(p.status, Status::Active | Status::Pending) {
                p.status = Status::Cancelled;
                p.error = Some("Workflow cancelled.".into());
            }
        }
        for n in &mut run.nodes {
            if matches!(n.status, Status::Active | Status::Pending) {
                n.status = Status::Cancelled;
            }
        }
        run.updated_at = session::now_ms();
        run.save()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::Usage;
    use std::sync::{Arc, Mutex};

    #[test]
    fn parses_commands() {
        assert_eq!(parse("/expert"), Some(Expert::Status(None)));
        assert_eq!(parse("/expert status"), Some(Expert::Status(None)));
        assert_eq!(
            parse("/expert status wf_1"),
            Some(Expert::Status(Some("wf_1".into())))
        );
        assert_eq!(parse("/expert resume"), Some(Expert::Resume(None)));
        assert_eq!(
            parse("/expert stop wf_2"),
            Some(Expert::Stop(Some("wf_2".into())))
        );
        assert_eq!(
            parse("/expert add a login page"),
            Some(Expert::Start("add a login page".into()))
        );
        // A sentence that starts with a subcommand word is a task.
        assert_eq!(
            parse("/expert stop the server leaking sockets"),
            Some(Expert::Start("stop the server leaking sockets".into()))
        );
        assert_eq!(parse("/experts"), None);
        assert_eq!(parse("say /expert"), None);
    }

    #[test]
    fn parses_graphs() {
        let text = "Plan:\n```json\n{\"nodes\":[{\"id\":\"a\",\"title\":\"A\"},{\"id\":\"b\",\"dependsOn\":[\"a\"]},{\"name\":\"c\"}],\"edges\":[{\"from\":\"b\",\"to\":\"c\"}]}\n```";
        let nodes = parse_graph(text).unwrap();
        assert_eq!(nodes.len(), 3);
        assert_eq!(nodes[1].depends_on, vec!["a"]);
        assert_eq!(nodes[2].depends_on, vec!["b"]);
        assert_eq!(nodes[1].title, "b");
        assert!(parse_graph("{\"nodes\":[{\"id\":\"a\",\"dependsOn\":[\"zz\"]}]}").is_err());
        assert!(parse_graph("{\"nodes\":[{\"id\":\"a\",\"dependsOn\":[\"b\"]},{\"id\":\"b\",\"dependsOn\":[\"a\"]}]}").is_err());
        assert!(parse_graph("{\"nodes\":[{\"id\":\"a\"},{\"id\":\"a\"}]}").is_err());
        assert!(parse_graph("no json").is_err());
    }

    #[test]
    fn parses_verdicts_and_prompts() {
        let v = parse_verdict("```json\n{\"verdict\":\"fail\",\"reasoning\":\"r\",\"reopenProposals\":[{\"nodeId\":\"a\",\"reason\":\"x\"},{\"nodeId\":\"a\",\"reason\":\"dup\"}]}\n```").unwrap();
        assert!(!v.pass);
        assert_eq!(v.reopen, vec![("a".into(), "x".into())]);
        assert!(parse_verdict("{\"passed\": true}").unwrap().pass);
        assert!(
            parse_verdict("{\"overallVerdict\": \"approved\"}")
                .unwrap()
                .pass
        );
        let legacy = parse_verdict("{\"passed\": false, \"reopenNodes\": [\"b\"]}").unwrap();
        assert_eq!(legacy.reopen[0].0, "b");
        assert!(parse_verdict("looks good").is_err());
        let p = parse_node_prompts(
            "{\"nodes\":[{\"id\":\"a\",\"prompt\":\"do a\"}],\"nodePrompts\":{\"b\":\"do b\"}}",
        );
        assert_eq!(
            p,
            vec![("a".into(), "do a".into()), ("b".into(), "do b".into())]
        );
    }

    /// Answers each subagent by the phase or node its prompt names.
    fn scripted(critic: Arc<Mutex<Vec<&'static str>>>) -> (Spawner, Arc<Mutex<Vec<String>>>) {
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let s = seen.clone();
        let spawn: Spawner = Arc::new(move |req: ChildRequest, _| {
            let label = req.label.clone().unwrap_or_default();
            s.lock().unwrap().push(label.clone());
            let text = if req.prompt.contains("workflow phase: arch_decompose") {
                Ok("```json\n{\"nodes\":[{\"id\":\"one\",\"title\":\"One\"},{\"id\":\"two\",\"title\":\"Two\",\"dependsOn\":[\"one\"]}]}\n```".to_string())
            } else if req.prompt.contains("workflow phase: meta_prompt") {
                Ok("{\"nodes\":[{\"id\":\"two\",\"prompt\":\"do two well\"}]}".to_string())
            } else if req.prompt.contains("workflow phase: final_critic") {
                Ok(critic.lock().unwrap().remove(0).to_string())
            } else if req.prompt.contains("Node id: two") {
                assert!(req.prompt.contains("do two well"));
                Ok("two done".to_string())
            } else {
                Ok(format!("{label} done"))
            };
            Box::pin(async move {
                ChildOutcome {
                    text,
                    tool_uses: 1,
                    usage: Usage::default(),
                    files: Vec::new(),
                    untracked: Vec::new(),
                }
            })
        });
        (spawn, seen)
    }

    #[tokio::test]
    async fn a_failed_node_keeps_parallel_work_and_resumes() {
        session::test_data_dir();
        let cwd = Path::new("/tmp/expert-failed-node");
        let fail = Arc::new(Mutex::new(true));
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let (f, s) = (fail.clone(), seen.clone());
        let spawn: Spawner = Arc::new(move |req: ChildRequest, _| {
            let label = req.label.clone().unwrap_or_default();
            s.lock().unwrap().push(label.clone());
            let slow = req.prompt.contains("Node id: slow");
            let text = if req.prompt.contains("workflow phase: arch_decompose") {
                Ok("{\"nodes\":[{\"id\":\"bad\",\"title\":\"Bad\"},{\"id\":\"slow\",\"title\":\"Slow\"}]}".to_string())
            } else if req.prompt.contains("workflow phase: meta_prompt") {
                Ok("{\"nodes\":[]}".to_string())
            } else if req.prompt.contains("workflow phase: final_critic") {
                Ok("{\"verdict\":\"pass\"}".to_string())
            } else if req.prompt.contains("Node id: bad") && *f.lock().unwrap() {
                Err("boom".to_string())
            } else {
                Ok(format!("{label} done"))
            };
            Box::pin(async move {
                if slow {
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
                ChildOutcome {
                    text,
                    tool_uses: 0,
                    usage: Usage::default(),
                    files: Vec::new(),
                    untracked: Vec::new(),
                }
            })
        });
        let mut run = Run::new("t", cwd, "s1");
        drive(&mut run, &spawn, &CancellationToken::new(), &|_| {}).await;
        assert_eq!(run.status, Status::Paused);
        let node = |run: &Run, id: &str| run.nodes.iter().find(|n| n.id == id).unwrap().clone();
        assert_eq!(node(&run, "bad").status, Status::Failed);
        // The node running alongside finished and kept its result.
        assert_eq!(node(&run, "slow").status, Status::Completed);
        assert!(run.dir().join("artifacts/exec/slow.md").is_file());

        *fail.lock().unwrap() = false;
        seen.lock().unwrap().clear();
        let mut run = load(&run.id).unwrap();
        assert!(refuse_resume(&run).is_none());
        run.prepare_resume();
        drive(&mut run, &spawn, &CancellationToken::new(), &|_| {}).await;
        assert_eq!(run.status, Status::Completed, "{:?}", run.error);
        assert_eq!(*seen.lock().unwrap(), vec!["Bad", "Final Critic"]);
    }

    #[tokio::test]
    async fn runs_every_phase_with_a_reopen() {
        session::test_data_dir();
        let cwd = Path::new("/tmp/expert-test");
        let critic = Arc::new(Mutex::new(vec![
            "{\"verdict\":\"fail\",\"reasoning\":\"two is wrong\",\"reopenProposals\":[{\"nodeId\":\"two\",\"reason\":\"broken\"}]}",
            "{\"verdict\":\"pass\"}",
        ]));
        let (spawn, seen) = scripted(critic);
        let mut run = Run::new("build it", cwd, "s1");
        let notes = Arc::new(Mutex::new(Vec::new()));
        let n = notes.clone();
        let progress = move |p: Progress| {
            if let Progress::Note(t) = p {
                n.lock().unwrap().push(t);
            }
        };
        drive(&mut run, &spawn, &CancellationToken::new(), &progress).await;
        assert_eq!(run.status, Status::Completed, "{:?}", run.error);
        let seen = seen.lock().unwrap().clone();
        assert_eq!(
            seen,
            vec![
                "Clarify",
                "Task Analysis",
                "Architecture Decompose",
                "Environment Setup",
                "Meta Prompt",
                "One",
                "Two",
                "Final Critic",
                "Two",
                "Final Critic"
            ]
        );
        assert_eq!(run.nodes[1].reopens, 1);
        let report = std::fs::read_to_string(run.report.as_ref().unwrap()).unwrap();
        assert!(report.contains("- final_critic: completed"));
        assert!(run.dir().join("artifacts/exec/two.md").is_file());
        assert!(
            notes
                .lock()
                .unwrap()
                .iter()
                .any(|n| n.contains("reopened node(s): two"))
        );
        assert_eq!(latest(cwd).unwrap().id, run.id);
        assert!(refuse_resume(&run).is_some());
    }

    #[tokio::test]
    async fn pauses_on_failure_and_resumes() {
        session::test_data_dir();
        let cwd = Path::new("/tmp/expert-test-pause");
        let fail = Arc::new(Mutex::new(true));
        let f = fail.clone();
        let spawn: Spawner = Arc::new(move |req: ChildRequest, _| {
            let text = if req.prompt.contains("workflow phase: task_analysis") && *f.lock().unwrap()
            {
                Err("provider down".to_string())
            } else if req.prompt.contains("final_critic") {
                Ok("{\"verdict\":\"pass\"}".to_string())
            } else {
                Ok("ok".to_string())
            };
            Box::pin(async move {
                ChildOutcome {
                    text,
                    tool_uses: 0,
                    usage: Usage::default(),
                    files: Vec::new(),
                    untracked: Vec::new(),
                }
            })
        });
        let mut run = Run::new("t", cwd, "s1");
        drive(&mut run, &spawn, &CancellationToken::new(), &|_| {}).await;
        assert_eq!(run.status, Status::Paused);
        assert!(run.error.as_deref().unwrap().contains("provider down"));
        assert_eq!(run.phase("clarify").status, Status::Completed);
        assert!(format_status(&run).contains("/expert resume"));
        *fail.lock().unwrap() = false;
        let mut run = resolve(None, cwd).unwrap();
        assert!(refuse_resume(&run).is_none());
        run.prepare_resume();
        drive(&mut run, &spawn, &CancellationToken::new(), &|_| {}).await;
        assert_eq!(run.status, Status::Completed, "{:?}", run.error);
        // No graph: exec ran as one step.
        assert!(run.dir().join("artifacts/06-exec.md").is_file());
        let mut other = Run::new("x", cwd, "s1");
        other.save().unwrap();
        stop(&mut other).unwrap();
        assert_eq!(load(&other.id).unwrap().status, Status::Cancelled);
    }
}
