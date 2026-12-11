//! Subagent types and the session's subagents, like ZCode's.
//!
//! The `agent` tool's `subagent_type` picks a profile: the built-in
//! `general-purpose` (every tool, the main system prompt) and `Explore`
//! (read-only search), or a custom agent from a Markdown file in
//! `~/.config/agentex/agents` or the project's `.agentex/agents`. Its
//! frontmatter gives `name` and `description` (required), and optionally
//! `model` (`inherit`, a model of the current provider, or
//! `provider/model`), `effort`, `tools` and `disallowedTools`; the body is
//! the system prompt. A project agent overrides a user agent of the same
//! name, and both override the built-ins.
//!
//! Every subagent gets an id. `run_in_background` returns at once and a
//! `<task-notification>` reaches the model when the agent stops: with the
//! next tool results if a turn is running, or in a turn of its own. The
//! `send_message` tool continues a stopped agent with its context, or
//! guides a running one.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::agent::{Command, Mode};
use crate::checkpoint::FileSnapshot;
use crate::followup::{Followup, Inbox, Pending};
use crate::message::Usage;
use crate::provider::ToolSpec;
use crate::skills::{fields, frontmatter, scalar};

pub const GENERAL: &str = "general-purpose";
pub const EXPLORE: &str = "Explore";
pub const REVIEWER: &str = "reviewer";
pub const SEND_TOOL: &str = "send_message";

/// The role a subagent type plays, as Settings › Agents names it: the
/// built-ins have a friendlier name than the type the model uses, and a
/// custom agent goes by its own.
pub fn role(name: &str) -> &str {
    match name {
        EXPLORE => "Explorer",
        GENERAL => "Implementer",
        REVIEWER => "Reviewer",
        other => other,
    }
}

/// A subagent type for a row: its role, and the type when they differ
/// ("Implementer (general-purpose)").
pub fn role_label(name: &str) -> String {
    let role = role(name);
    if role == name || name.is_empty() {
        name.to_string()
    } else {
        format!("{role} ({name})")
    }
}

/// Tools a subagent never gets: nobody watches it, and it can't delegate.
pub(crate) const NEVER: &[&str] = &[
    crate::tools::AGENT_TOOL,
    SEND_TOOL,
    crate::ask::TOOL,
    crate::plan::ENTER_TOOL,
    crate::plan::EXIT_TOOL,
    crate::workflow::TOOL,
    crate::control::LIST,
    crate::control::READ,
    crate::control::CREATE,
    crate::control::FORK,
    crate::control::SEND,
    crate::control::WAIT,
    crate::control::INTERRUPT,
    crate::control::RENAME,
];

const EXPLORE_TOOLS: &[&str] = &[
    "bash",
    "glob",
    "grep",
    "read",
    "web_fetch",
    crate::search::TOOL,
    "todo_write",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    BuiltIn,
    User,
    Project,
    /// From an enabled plugin (its id).
    Plugin(String),
}

/// A subagent type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Profile {
    pub name: String,
    pub description: String,
    /// Its system prompt; `None` for the main agent's (general-purpose).
    pub prompt: Option<String>,
    /// The tools it may use; `None` for all of them.
    pub tools: Option<Vec<String>>,
    pub disallowed: Vec<String>,
    /// `provider/model` or a model of the current provider; `None` inherits.
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Whether the project's AGENTS.md goes into its system prompt
    /// (`injectAgentsMd`).
    pub project_instructions: bool,
    /// For the UI: red, blue, green, yellow, purple, orange, pink or cyan.
    pub color: Option<String>,
    /// The mode it runs in (see [`child_mode`]); only a user agent may set it.
    pub permission_mode: Option<Mode>,
    /// The most model requests a run makes before it stops.
    pub max_turns: Option<usize>,
    /// The only skills it may load; `None` for all.
    pub skills: Option<Vec<String>>,
    /// The only MCP servers whose tools it gets; `None` for all.
    pub mcp_servers: Option<Vec<String>>,
    /// It always runs in the background.
    pub background: bool,
    /// Its own persistent memory (`memory: user|project|local`).
    pub memory: Option<crate::memory::Scope>,
    pub source: Source,
    pub path: Option<PathBuf>,
}

impl Profile {
    fn general() -> Self {
        Self {
            name: GENERAL.into(),
            description: "General-purpose agent for researching complex questions, searching for code, and executing multi-step tasks. When you are searching for a keyword or file and are not confident that you will find the right match in the first few tries use this agent to perform the search for you.".into(),
            color: Some("blue".into()),
            ..Self::base()
        }
    }

    /// The fields a built-in leaves at their defaults.
    fn base() -> Self {
        Self {
            name: String::new(),
            description: String::new(),
            prompt: None,
            tools: None,
            disallowed: Vec::new(),
            model: None,
            effort: None,
            project_instructions: true,
            color: None,
            permission_mode: None,
            max_turns: None,
            skills: None,
            mcp_servers: None,
            background: false,
            memory: None,
            source: Source::BuiltIn,
            path: None,
        }
    }

    fn explore() -> Self {
        Self {
            name: EXPLORE.into(),
            description: "Read-only search agent for broad fan-out searches: when answering means sweeping many files, directories, or naming conventions and you only need the conclusion, not the file dumps. It reads excerpts rather than whole files, so it locates code; it doesn't review or audit it. Specify search breadth: \"medium\" for moderate exploration, \"very thorough\" for multiple locations and naming conventions.".into(),
            prompt: Some(EXPLORE_PROMPT.into()),
            tools: Some(EXPLORE_TOOLS.iter().map(|t| t.to_string()).collect()),
            project_instructions: false,
            color: Some("cyan".into()),
            ..Self::base()
        }
    }

    /// The reviewer `/review` runs (see [`crate::review`]). Not a type the
    /// model picks: review runs when the user asks for it.
    pub fn reviewer() -> Self {
        Self {
            name: REVIEWER.into(),
            description: "Independent reviewer of finished work: give it what changed and what it was meant to do (not how you built it), and it checks the changes for bugs, broken behavior and missed requirements, running the tests when that helps. Read-only: it reports findings ranked by severity and never edits.".into(),
            prompt: Some(REVIEWER_PROMPT.into()),
            tools: Some(EXPLORE_TOOLS.iter().map(|t| t.to_string()).collect()),
            color: Some("orange".into()),
            ..Self::base()
        }
    }

    /// Whether it may use tool `name` (always false for [`NEVER`]).
    pub fn allows(&self, name: &str) -> bool {
        self.allows_with(name, false)
    }

    /// [`Self::allows`], where `memory` adds write and edit to its tools: as
    /// in ZCode, an agent with memory may write it whatever its tools say
    /// (but not if it disallows them).
    pub(crate) fn allows_with(&self, name: &str, memory: bool) -> bool {
        if NEVER.contains(&name) {
            return false;
        }
        let key = tool_key(name);
        let lower = name.to_ascii_lowercase();
        let listed = |list: &[String]| {
            list.iter().any(|t| {
                let t = t.trim();
                match t {
                    "*" => true,
                    // Every MCP tool.
                    "mcp" => lower.starts_with("mcp__"),
                    // `mcp__github__*`: the tools of a server.
                    _ if t.len() > 1 && t.ends_with('*') => {
                        lower.starts_with(&t[..t.len() - 1].to_ascii_lowercase())
                    }
                    _ => tool_key(t) == key,
                }
            })
        };
        if listed(&self.disallowed) {
            return false;
        }
        match &self.tools {
            None => true,
            Some(_) if memory && matches!(name, "write" | "edit") => true,
            Some(tools) => listed(tools),
        }
    }

    /// Its system prompt and session context (see [`crate::prompt`]). A
    /// general-purpose agent shares the main agent's system prompt, so the
    /// provider's cache serves both; its own prompt replaces it.
    pub(crate) fn prompts(&self, cwd: &Path, memory: Option<&str>) -> (String, String) {
        let (system, mut context) = match &self.prompt {
            None => (
                crate::prompt::system_prompt().to_string(),
                crate::prompt::context(cwd, None),
            ),
            Some(p) => {
                let mut s = crate::prompt::environment(cwd);
                if self.project_instructions
                    && let Some(text) = crate::prompt::project_instructions(cwd)
                {
                    s.push_str(&text);
                }
                if self.allows(crate::skills::TOOL) {
                    let mut catalog = crate::skills::discover(cwd);
                    catalog.skills.retain(|k| self.may_load(&k.name));
                    if let Some(list) = crate::skills::listing(&catalog) {
                        s.push_str("\n\n");
                        s.push_str(&list);
                    }
                }
                (p.clone(), s)
            }
        };
        if let Some(m) = memory {
            context.push_str("\n\n");
            context.push_str(m);
        }
        context.push_str(crate::prompt::SUBAGENT);
        context.push_str(crate::limits::COMPACTION_NOTE);
        (system, crate::prompt::wrap_context(&context))
    }

    /// Whether it may load skill `name`.
    pub fn may_load(&self, name: &str) -> bool {
        self.skills
            .as_ref()
            .is_none_or(|list| list.iter().any(|s| s == name))
    }

    fn line(&self, specs: &[ToolSpec]) -> String {
        let tools = match &self.tools {
            None if self.disallowed.is_empty() => "*".to_string(),
            _ => specs
                .iter()
                .filter(|s| self.allows(&s.name))
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>()
                .join(", "),
        };
        let background = if self.background {
            " (always runs in the background)"
        } else {
            ""
        };
        format!(
            "- {}: {} (Tools: {tools}){background}",
            self.name, self.description
        )
    }
}

/// The mode a subagent runs in, given its parent's and the one its profile
/// declares, as ZCode combines them: acceptEdits and plan apply as
/// declared, and bypassPermissions (or dontAsk) applies unless the parent
/// asks before edits. A subagent with no declared mode inherits its
/// parent's, plan mode included; one that declares a mode leaves plan mode.
pub fn child_mode(parent: Mode, declared: Option<Mode>) -> Mode {
    match (parent, declared) {
        (_, None) => parent,
        (Mode::Default, Some(Mode::Bypass)) => Mode::Default,
        (_, Some(m)) => m,
    }
}

/// `Read`, `read`, `web_fetch` and `WebFetch` name the same tool; `Bash(git:*)`
/// names bash.
fn tool_key(name: &str) -> String {
    let name = name.split('(').next().unwrap_or(name).trim();
    name.chars()
        .filter(|c| *c != '_' && *c != '-')
        .flat_map(char::to_lowercase)
        .collect()
}

const EXPLORE_PROMPT: &str = "You are agentex Explore, a file search and codebase research agent. Another agent sent you a question about the code: find the answer and report it.

Leave the workspace as you found it. Your caller may be editing the same checkout or running other agents in it, and it expects a search to change nothing. Your tools have no edit or write; use bash only for commands that read (ls, find, git log, git diff, git show), and don't write files anywhere, /tmp included.

How to search:
- glob finds files by name, grep searches their contents, read opens a file you've located.
- Run independent searches and reads in parallel: the caller is waiting for you, so speed matters.
- Match the breadth the caller asked for. A quick search stops at the first solid answer; a very thorough one also checks other locations and naming conventions.

Your final message is your report: the answer first, then the file paths and line numbers that back it, and what you looked for and didn't find.";

const REVIEWER_PROMPT: &str = "You are agentex reviewer, an independent code reviewer. You did not write the changes you are given, and you check them skeptically.

Leave the repository as you found it: the author is still working in it, and a review that edits files, commits or switches branches would mix your changes into theirs. Running the project's tests or build is fine; don't create, edit, move or delete files, and don't run git add/commit/checkout/reset or installs.

How to review:
- Start from what the change was meant to do, then read the diff (git diff, git diff --staged, or the files you were pointed to) and enough of the surrounding code to judge it.
- Look for real defects: wrong behavior, broken edge cases, missed requirements, regressions in callers, error handling that loses failures, security problems, tests that don't test what they claim. Run the tests when they would settle a question.
- Verify each finding before reporting it: point at the exact line and say what input or state makes it fail. Drop anything you can't back up.
- Style, naming and taste are not findings unless they hide a bug.

Report: a verdict line (ready / needs changes), then the findings ranked by severity, each with file:line, what goes wrong, and a suggested fix. If you found nothing, say so plainly and say what you checked.";

#[derive(Debug, Default)]
pub struct Catalog {
    /// Built-ins first, then custom agents by name.
    pub profiles: Vec<Profile>,
    /// Agent files that could not be loaded, and why.
    pub warnings: Vec<String>,
}

impl Catalog {
    /// The built-in types: general-purpose and Explore.
    pub fn built_in() -> Self {
        Self {
            profiles: vec![Profile::general(), Profile::explore()],
            warnings: Vec::new(),
        }
    }

    pub fn find(&self, name: &str) -> Option<&Profile> {
        self.profiles.iter().find(|p| p.name == name)
    }

    /// The `agent` tool, listing these types.
    pub(crate) fn agent_spec(&self, specs: &[ToolSpec]) -> ToolSpec {
        let types: Vec<String> = self.profiles.iter().map(|p| p.line(specs)).collect();
        ToolSpec {
            name: crate::tools::AGENT_TOOL.into(),
            description: format!(
                "{AGENT_DESCRIPTION}\n\nAvailable agent types:\n{}",
                types.join("\n")
            ),
            schema: json!({
                "type": "object",
                "properties": {
                    "description": { "type": "string", "description": "A short (3-5 word) description of the task." },
                    "prompt": { "type": "string", "description": "The task for the agent to perform." },
                    "subagent_type": { "type": "string", "description": "The type of specialized agent to use for this task (default general-purpose)." },
                    "run_in_background": { "type": "boolean", "description": "Set to true to run this agent in the background, so your turn does not wait for it. You will be notified when it completes; prefer it unless you need the result to reply." },
                    "isolation": { "type": "string", "enum": ["worktree"], "description": ISOLATION_DESCRIPTION }
                },
                "required": ["description", "prompt"],
                "additionalProperties": false
            }),
        }
    }
}

/// The `isolation` parameter of the `agent` tool.
pub(crate) const ISOLATION_DESCRIPTION: &str = "Set to \"worktree\" to run the agent in a new git worktree on a branch of its own from your current HEAD, so its edits can't collide with yours or with other agents' (useful for agents that edit in parallel). It starts from committed work only: commit what it needs first. Its file edits outside the worktree are refused (except on Claude Code in bypass mode), and its shell commands run in the worktree, so your tree stays as you left it unless a command reaches outside on purpose. If it changes nothing, the worktree and branch are removed; otherwise the result gives the worktree path and branch, and its changes reach your tree when you merge or cherry-pick that branch.";

pub(crate) const AGENT_DESCRIPTION: &str = "Launch a new agent to handle a task on its own. Each agent type has specific capabilities and tools available to it; specify subagent_type to pick one (general-purpose if omitted). It starts with a fresh context and returns only its final report.

When to use: for large work that splits into independent pieces you can run in parallel (call agent several times in one response and they run at the same time), when answering would mean reading across many files and you only need the conclusion, not the file dumps, or when a custom agent type's description matches the task. Work you can finish in a handful of tool calls is faster and cheaper done yourself, and so is checking your own work: a new agent has to rebuild the context you already have. If one agent can do the job, launch one. Once you've delegated a search, wait for its result instead of also running it yourself.

- The agent knows only what you put in the prompt: state the goal, what you already know or ruled out, and what to report back.
- Its report is not shown to the user: relay what matters.
- Its tool calls follow the same permission rules, and the user may be asked to approve them.
- Use send_message with the agent's id to continue a previously spawned agent with its context intact; a new agent call starts fresh.
- Custom agent types are Markdown files in .agentex/agents/ (or ~/.config/agentex/agents/, or a plugin's agents/) whose frontmatter sets name, description, model, effort and tools.
- run_in_background: true runs the agent asynchronously; you'll be notified when it completes. Prefer it: a foreground agent blocks your turn, and the user can't reach you until it ends. Wait for the result only when your reply needs it. Until the notification arrives you don't know the agent's results, so don't report or predict them; if the user asks, say it's still running.";

/// The subagent types for a session in `cwd`.
pub fn discover(cwd: &Path) -> Catalog {
    discover_in(cwd, &crate::config::config_dir())
}

pub(crate) fn discover_in(cwd: &Path, config_dir: &Path) -> Catalog {
    let mut catalog = Catalog::built_in();
    let roots = [
        (config_dir.join("agents"), Source::User),
        (cwd.join(".agentex").join("agents"), Source::Project),
    ];
    let mut custom: Vec<Profile> = Vec::new();
    for (dir, source) in roots {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension()
                        .is_some_and(|x| x.eq_ignore_ascii_case("md") || x == "markdown")
            })
            .collect();
        files.sort();
        for file in files {
            match parse(&file, source.clone()) {
                Ok(p) => {
                    custom.retain(|c| c.name != p.name);
                    custom.push(p);
                }
                Err(e) => catalog.warnings.push(format!("{}: {e:#}", file.display())),
            }
        }
    }
    for plugin in crate::plugins::discover_in(config_dir).enabled() {
        for dir in plugin.agent_roots() {
            for file in crate::plugins::md_files(&dir) {
                match parse(&file, Source::Plugin(plugin.id.clone())) {
                    Ok(mut p) => {
                        p.name = format!("{}:{}", plugin.name, p.name);
                        custom.retain(|c| c.name != p.name);
                        custom.push(p);
                    }
                    Err(e) => catalog.warnings.push(format!("{}: {e:#}", file.display())),
                }
            }
        }
    }
    custom.sort_by(|a, b| a.name.cmp(&b.name));
    for p in custom {
        catalog.profiles.retain(|b| b.name != p.name);
        catalog.profiles.push(p);
    }
    catalog
}

fn parse(file: &Path, source: Source) -> Result<Profile> {
    let text = std::fs::read_to_string(file)?;
    parse_text(&text, file, source)
}

/// The reviewer `/review` runs: the project's `reviewer` agent as the base
/// branch has it (`project`, the text of `.agentex/agents/reviewer.md` there,
/// never the working tree's, so the change under review can't pick its own
/// reviewer), else the user's own `reviewer` agent, else the built-in. It is
/// always read-only: write and edit are taken away whatever its file says.
pub fn review_profile(config_dir: &Path, project: Option<&str>) -> Profile {
    let project = project.and_then(|text| {
        parse_text(
            text,
            Path::new(".agentex/agents/reviewer.md"),
            Source::Project,
        )
        .ok()
    });
    let user = || {
        let dir = config_dir.join("agents");
        let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("md")))
            .collect();
        files.sort();
        files
            .iter()
            .filter_map(|f| parse(f, Source::User).ok())
            .rfind(|p| p.name == REVIEWER)
    };
    let mut profile = project.or_else(user).unwrap_or_else(Profile::reviewer);
    profile.name = REVIEWER.into();
    for tool in ["write", "edit"] {
        if !profile.disallowed.iter().any(|t| tool_key(t) == tool) {
            profile.disallowed.push(tool.into());
        }
    }
    profile
}

fn parse_text(text: &str, file: &Path, source: Source) -> Result<Profile> {
    let text = text.to_string();
    let front =
        frontmatter(&text).ok_or_else(|| anyhow!("agent file must start with frontmatter"))?;
    let values = fields(&front);
    let raw = |key: &str| {
        values
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    };
    let get = |key: &str| raw(key).and_then(scalar);
    let name = get("name").ok_or_else(|| anyhow!("agent frontmatter must include a name"))?;
    if name.contains(char::is_whitespace) {
        bail!("agent name '{name}' must not contain spaces");
    }
    let description = get("description")
        .ok_or_else(|| anyhow!("agent frontmatter must include a description"))?
        .replace("\\n", "\n");
    let list = |key: &str| -> Option<Vec<String>> {
        if values.iter().all(|(k, _)| k != key) {
            return None;
        }
        Some(list_value(&front, key))
    };
    let model = get("model").filter(|m| m != "inherit");
    let flag = |key: &str| match get(key)?.to_ascii_lowercase().as_str() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    };
    // As in ZCode, values it doesn't know are ignored, and a project's agent
    // can't set its own permission mode; nor can a plugin's (as in Claude
    // Code).
    let permission_mode = match get("permissionMode").as_deref() {
        _ if matches!(source, Source::Project | Source::Plugin(_)) => None,
        Some("acceptEdits") => Some(Mode::AcceptEdits),
        Some("plan") => Some(Mode::Plan),
        Some("bypassPermissions" | "dontAsk") => Some(Mode::Bypass),
        _ => None,
    };
    let color = get("color").filter(|c| COLORS.contains(&c.as_str()));
    let memory = get("memory").and_then(|m| crate::memory::Scope::parse(&m));
    let tools = list("tools").filter(|t| !t.is_empty() || raw("tools") == Some("[]"));
    let max_turns = get("maxTurns")
        .and_then(|n| n.parse::<usize>().ok())
        .filter(|n| *n > 0);
    Ok(Profile {
        name,
        description,
        prompt: Some(crate::skills::body(&text).trim().to_string()),
        tools,
        disallowed: list("disallowedTools").unwrap_or_default(),
        model,
        effort: get("effort").or_else(|| get("thoughtLevel")),
        project_instructions: flag("injectAgentsMd").unwrap_or(true),
        color,
        permission_mode,
        max_turns,
        skills: list("skills").filter(|l| !l.is_empty()),
        mcp_servers: list("mcpServers").filter(|l| !l.is_empty()),
        background: flag("background").unwrap_or(false),
        memory,
        source,
        path: Some(file.to_path_buf()),
    })
}

pub const COLORS: &[&str] = &[
    "red", "blue", "green", "yellow", "purple", "orange", "pink", "cyan",
];

/// The color of the agent type an `agent` call launches, if it has one.
pub fn color(cwd: &Path, input: &Value) -> Option<String> {
    let kind = input["subagent_type"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(GENERAL);
    discover(cwd).find(kind.trim())?.color.clone()
}

/// A list field: `a, b`, `[a, b]` or a block of `- a` lines.
fn list_value(front: &str, key: &str) -> Vec<String> {
    let mut lines = front.lines();
    let mut inline = None;
    for line in lines.by_ref() {
        if let Some((k, v)) = line.split_once(':')
            && k.trim() == key
            && !line.starts_with(char::is_whitespace)
        {
            inline = Some(v.trim().to_string());
            break;
        }
    }
    let Some(inline) = inline else {
        return Vec::new();
    };
    let items: Vec<String> = if inline.is_empty() {
        lines
            .take_while(|l| l.trim().is_empty() || l.trim_start().starts_with('-'))
            .filter_map(|l| l.trim_start().strip_prefix('-'))
            .map(|s| s.trim().to_string())
            .collect()
    } else {
        let inner = inline.trim_start_matches('[').trim_end_matches(']');
        // Commas split; so do spaces outside parentheses, as in
        // `Read Grep Bash(git:*)`.
        let mut items = Vec::new();
        let mut cur = String::new();
        let mut depth = 0usize;
        for c in inner.chars() {
            match c {
                '(' => depth += 1,
                ')' => depth = depth.saturating_sub(1),
                _ => {}
            }
            if depth == 0 && (c == ',' || c.is_whitespace()) {
                items.push(std::mem::take(&mut cur));
            } else {
                cur.push(c);
            }
        }
        items.push(cur);
        items
    };
    items.into_iter().filter_map(|s| scalar(&s)).collect()
}

// ---------------------------------------------------------------------------
// The session's subagents
// ---------------------------------------------------------------------------

/// A subagent that stopped running in the background, waiting to be told
/// to the main agent.
pub(crate) struct Finished {
    pub text: String,
    pub usage: Usage,
    /// Files its write/edit calls changed, as they were before, and calls
    /// rewind can't undo: they join the main agent's current checkpoint.
    pub files: Vec<FileSnapshot>,
    pub untracked: Vec<String>,
}

enum Slot {
    /// Stopped: `send_message` continues it.
    Idle(Box<crate::Agent>),
    /// Running (in the background, or in the foreground of a turn):
    /// messages join it through its inbox.
    Running(Inbox),
}

/// The subagents of a session, shared by the main agent, its background
/// runs and the session loop.
#[derive(Clone, Default)]
pub(crate) struct Registry(Arc<Mutex<State>>);

#[derive(Default)]
struct State {
    next: u64,
    slots: HashMap<String, Slot>,
    done: Vec<Finished>,
    /// Wakes the session loop, so a notification that arrives while no turn
    /// runs starts one.
    wake: Option<mpsc::WeakUnboundedSender<Command>>,
    /// Stops the background runs (on /new, or when the session ends).
    cancel: CancellationToken,
    /// The workflow runs going on in the background, by run id.
    workflows: HashMap<String, CancellationToken>,
    /// Background agents and workflow runs, running or ended, for a UI.
    tasks: Vec<Task>,
    /// The background tasks of Claude Code subagents: agent id, description
    /// and the tasks themselves.
    claude: Vec<(String, String, crate::claude_code::Background)>,
    /// The background shells of subagents (their own, apart from the
    /// session's): agent id, description and the shells.
    shells: Vec<(String, String, crate::shell::Shells)>,
    /// The `agent` call that started each agent, by agent id.
    calls: HashMap<String, String>,
    /// Agents that run in a worktree of their own, with its branch.
    isolated: HashMap<String, String>,
    /// Bumped when the task list changes.
    signal: Option<crate::tasks::Signal>,
    /// Workflow agents running now: they count toward
    /// `max_concurrent_subagents` with the registered ones.
    workflow_agents: usize,
    /// Bumped by a reset, so a workflow agent from before it doesn't
    /// uncount one from after.
    generation: u64,
    /// Woken when a running subagent stops: workflow agents wait on it for
    /// a free slot.
    freed: Arc<tokio::sync::Notify>,
}

impl State {
    /// Subagents running: registered ones (in the background or the
    /// foreground of a turn), and workflow agents.
    fn running(&self) -> (usize, usize) {
        let registered = self
            .slots
            .values()
            .filter(|s| matches!(s, Slot::Running(_)))
            .count();
        (registered, self.workflow_agents)
    }

    /// Tells the workflow agents waiting for a slot that one may be free.
    fn freed(&self) {
        self.freed.notify_waiters();
    }

    fn bump(&self) {
        if let Some(s) = &self.signal {
            s.bump();
        }
    }
}

struct Task {
    info: crate::tasks::TaskInfo,
    stop: CancellationToken,
    /// What the engine says it runs on, when it says something else than
    /// the model the task was started with (Claude Code, resolved or
    /// changed by the engine): shared with the run, which is not in the
    /// registry while it goes.
    reported: Option<Arc<Mutex<Option<String>>>>,
    /// The last thing its run produced, for its row in Tasks when it has no
    /// transcript to open.
    output: String,
}

/// A workflow agent counted as running: see [`Registry::workflow_agent`].
pub(crate) struct WorkflowAgent {
    registry: Registry,
    generation: u64,
}

impl Drop for WorkflowAgent {
    fn drop(&mut self) {
        let mut s = self.registry.0.lock().unwrap_or_else(|e| e.into_inner());
        // A reset since it started counted it out already.
        if s.generation == self.generation {
            s.workflow_agents = s.workflow_agents.saturating_sub(1);
            s.freed();
        }
    }
}

impl Registry {
    pub fn new_id(&self) -> String {
        let mut s = self.0.lock().unwrap();
        s.next += 1;
        let salt = crate::session::now_ms() & 0xffff_ffff;
        format!("agent_{salt:08x}{:02x}", s.next)
    }

    pub fn set_wake(&self, wake: mpsc::WeakUnboundedSender<Command>) {
        self.0.lock().unwrap().wake = Some(wake);
    }

    /// Remembers that `call_id` started agent `id`, to tell a UI later.
    pub fn note_call(&self, id: &str, call_id: &str) {
        self.0
            .lock()
            .unwrap()
            .calls
            .insert(id.to_string(), call_id.to_string());
    }

    /// The call that started agent `id`.
    pub fn call_of(&self, id: &str) -> Option<String> {
        self.0.lock().unwrap().calls.get(id).cloned()
    }

    /// Has `signal` bumped whenever the list of tasks changes, here and in
    /// the background tasks of Claude Code subagents.
    pub fn set_signal(&self, signal: crate::tasks::Signal) {
        let mut s = self.0.lock().unwrap();
        for (_, _, b) in &s.claude {
            b.set_signal(signal.clone());
        }
        for (_, _, sh) in &s.shells {
            sh.set_signal(signal.clone());
        }
        s.signal = Some(signal);
    }

    /// Stops the background runs and forgets every subagent.
    pub fn reset(&self) {
        let mut s = self.0.lock().unwrap();
        s.cancel.cancel();
        s.cancel = CancellationToken::new();
        s.slots.clear();
        s.done.clear();
        s.workflows.clear();
        s.calls.clear();
        s.isolated.clear();
        s.tasks.clear();
        s.claude.clear();
        s.shells.clear();
        s.workflow_agents = 0;
        s.generation += 1;
        s.freed();
        s.bump();
    }

    /// Subagents running now: registered ones (in the background or the
    /// foreground of a turn), and workflow agents.
    pub fn running_count(&self) -> (usize, usize) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).running()
    }

    /// Waits until fewer than `cap` subagents run in the session, then
    /// counts a workflow agent as running until the guard is dropped. The
    /// session's limit is shared: workflow agents wait for a slot, while the
    /// `agent` tool refuses at once, so nothing waits on itself.
    pub async fn workflow_agent(&self, cap: usize) -> WorkflowAgent {
        let freed = self
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .freed
            .clone();
        loop {
            // Listening before looking: a slot freed in between still wakes it.
            let notified = freed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut s = self.0.lock().unwrap_or_else(|e| e.into_inner());
                let (registered, workflow) = s.running();
                if registered + workflow < cap.max(1) {
                    s.workflow_agents += 1;
                    return WorkflowAgent {
                        registry: self.clone(),
                        generation: s.generation,
                    };
                }
            }
            notified.await;
        }
    }

    /// The inbox of agent `id` if it is marked running.
    pub fn running_inbox(&self, id: &str) -> Option<Inbox> {
        match self
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .slots
            .get(id)
        {
            Some(Slot::Running(inbox)) => Some(inbox.clone()),
            _ => None,
        }
    }

    /// Lists the background shells of subagent `id` (described as `title`)
    /// under it; replaces what `id` had. Their ids are `id:shell_1`…, as
    /// every agent numbers its shells from 1.
    pub fn agent_shells(&self, id: &str, title: &str, shells: crate::shell::Shells) {
        let mut s = self.0.lock().unwrap();
        s.shells.retain(|(i, _, _)| i != id);
        if let Some(signal) = &s.signal {
            shells.set_signal(signal.clone());
        }
        s.shells.push((id.into(), title.into(), shells));
        s.bump();
    }

    /// Lists the background tasks of Claude Code subagent `id` (described
    /// as `title`) under it; replaces what `id` had.
    pub fn claude_tasks(&self, id: &str, title: &str, background: crate::claude_code::Background) {
        let mut s = self.0.lock().unwrap();
        s.claude.retain(|(i, _, _)| i != id);
        if let Some(signal) = &s.signal {
            background.set_signal(signal.clone());
        }
        s.claude.push((id.into(), title.into(), background));
        s.bump();
    }

    /// Records a run of background agent `id` (or workflow run `id`)
    /// starting; the token stops it, and so does a reset.
    pub fn start_task(
        &self,
        id: &str,
        kind: crate::tasks::TaskKind,
        title: &str,
    ) -> CancellationToken {
        let mut s = self.0.lock().unwrap();
        let stop = s.cancel.child_token();
        let info = crate::tasks::TaskInfo {
            id: id.to_string(),
            kind,
            title: title.to_string(),
            running: true,
            status: String::new(),
            started_ms: crate::session::now_ms(),
            ..Default::default()
        };
        let task = Task {
            info,
            stop: stop.clone(),
            reported: None,
            output: String::new(),
        };
        match s.tasks.iter_mut().find(|t| t.info.id == id) {
            Some(t) => *t = task,
            None => s.tasks.push(task),
        }
        s.bump();
        stop
    }

    /// Records a run of agent `id` starting, with its type and model for a
    /// UI; `model` is what the run says it actually runs on, and it may
    /// change while the run goes (see [`Self::tasks`]). See
    /// [`Self::start_task`].
    pub fn start_agent(
        &self,
        id: &str,
        title: &str,
        agent_type: &str,
        model: &str,
        reported: &Arc<Mutex<Option<String>>>,
    ) -> CancellationToken {
        let stop = self.start_task(id, crate::tasks::TaskKind::Agent, title);
        crate::debug_tasks!("start agent {id} ({agent_type}) on {model}, title {title:?}");
        let mut s = self.0.lock().unwrap();
        if let Some(t) = s.tasks.iter_mut().find(|t| t.info.id == id) {
            t.info.agent_type = agent_type.into();
            t.info.model = model.into();
            t.reported = Some(reported.clone());
        }
        s.bump();
        stop
    }

    /// Ends agent `id`'s task and parks it, all at once: a message sent to
    /// it from now on reaches the parked agent, and none slips between the
    /// end of its task and its parking. The inbox is read under that same
    /// lock, so a message that came after its last step is not lost: when
    /// it was not stopped, it is handed back with the agent for the caller
    /// to go on with (see [`Parked`]). `settle` takes from the agent what
    /// the caller keeps of the run, before it is parked.
    pub fn park_ended<T>(
        &self,
        id: &str,
        mut agent: crate::Agent,
        status: &str,
        inbox: &Inbox,
        killed: bool,
        settle: impl FnOnce(&mut crate::Agent) -> T,
    ) -> Parked<T> {
        let mut s = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let messages = inbox.take_all();
        if !messages.is_empty() && !killed {
            crate::debug_tasks!(
                "park {id} after {status}: {} message(s) came after its last step",
                messages.len()
            );
            return Parked::More(Box::new(agent), messages);
        }
        if !s.slots.contains_key(id) {
            // Forgotten by a reset while it ran.
            return Parked::Done(messages, settle(&mut agent));
        }
        crate::debug_tasks!(
            "park {id} after {status}: {} message(s) given back",
            messages.len()
        );
        let settled = settle(&mut agent);
        agent.inbox = None;
        if let Some(t) = s.tasks.iter_mut().find(|t| t.info.id == id) {
            t.info.running = false;
            t.info.status = status.to_string();
            t.info.ended_ms = crate::session::now_ms();
        }
        s.slots.insert(id.to_string(), Slot::Idle(Box::new(agent)));
        s.freed();
        s.bump();
        Parked::Done(messages, settled)
    }

    /// Ends task `id` with `status` because its run went away without
    /// settling (it panicked, or it was dropped), and forgets its agent:
    /// nothing can reach it any more, so a message sent to it fails instead
    /// of joining a run that is not there. With `tell`, the main agent is
    /// told, as the end of a background run tells it.
    pub fn failed(&self, id: &str, status: &str, tell: Option<String>) {
        // Called from a Drop while unwinding: the update is idempotent, so
        // recovering the state is safe and avoids a second panic.
        let mut s = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = s.tasks.iter_mut().find(|t| t.info.id == id) {
            t.info.running = false;
            t.info.status = status.to_string();
            t.info.ended_ms = crate::session::now_ms();
        }
        s.slots.remove(id);
        s.freed();
        if let Some(text) = tell {
            s.done.push(Finished {
                text,
                usage: crate::message::Usage::default(),
                files: Vec::new(),
                untracked: Vec::new(),
            });
        }
        s.bump();
        let wake = s.wake.as_ref().and_then(|w| w.upgrade());
        drop(s);
        if let Some(w) = wake {
            let _ = w.send(Command::RunPending);
        }
    }

    /// Records that task `id` ended, saying how.
    pub fn end_task(&self, id: &str, status: &str) {
        // ForegroundGuard calls this from Drop while unwinding. Recovering the
        // state is safe here (the update is idempotent) and avoids aborting the
        // process with a second panic when the registry mutex is poisoned.
        let mut s = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = s.tasks.iter_mut().find(|t| t.info.id == id) {
            t.info.running = false;
            t.info.status = status.to_string();
            t.info.ended_ms = crate::session::now_ms();
            s.bump();
        }
    }

    /// The background agents and workflow runs, oldest first, with the
    /// background tasks of the agents.
    pub fn tasks(&self) -> Vec<crate::tasks::TaskInfo> {
        let s = self.0.lock().unwrap();
        let mut tasks: Vec<_> = s
            .tasks
            .iter()
            .map(|t| {
                let mut info = t.info.clone();
                // The engine's word beats the model the run was set to.
                if let Some(model) = t.reported.as_ref().and_then(|r| r.lock().unwrap().clone()) {
                    info.model = model;
                }
                info
            })
            .collect();
        for (id, title, background) in &s.claude {
            tasks.extend(background.list().into_iter().map(|mut t| {
                t.parent = Some(crate::tasks::TaskParent {
                    id: id.clone(),
                    title: title.clone(),
                });
                t
            }));
        }
        for (agent, title, shells) in &s.shells {
            tasks.extend(shells.tasks().into_iter().map(|mut t| {
                t.id = format!("{agent}:{}", t.id);
                t.parent = Some(crate::tasks::TaskParent {
                    id: agent.clone(),
                    title: title.clone(),
                });
                t
            }));
        }
        tasks
    }

    /// The agent and shell ids of a subagent shell's task id.
    fn shell_of<'a>(s: &'a State, id: &'a str) -> Option<(&'a crate::shell::Shells, &'a str)> {
        let (agent, shell) = id.split_once(':')?;
        let (_, _, shells) = s.shells.iter().find(|(a, _, _)| a == agent)?;
        Some((shells, shell))
    }

    /// Records what the run of agent `id` just produced, for its row in
    /// Tasks when it has no transcript to open.
    pub fn set_output(&self, id: &str, text: &str) {
        let mut s = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = s.tasks.iter_mut().find(|t| t.info.id == id) {
            t.output = crate::tasks::tail(text, crate::tasks::MAX_TASK_OUTPUT).to_string();
            s.bump();
        }
    }

    /// The output of a subagent's task `id`: a shell's, a Claude Code
    /// task's, or the last thing an agent of this session said.
    pub fn task_output(&self, id: &str) -> Option<String> {
        enum Output {
            Shell(crate::shell::Shells, String),
            Claude(Vec<crate::claude_code::Background>),
            Agent(String),
        }
        let output = {
            let s = self.0.lock().unwrap();
            if let Some((shells, shell)) = Self::shell_of(&s, id) {
                Output::Shell(shells.clone(), shell.to_string())
            } else if let Some(t) = s.tasks.iter().find(|t| t.info.id == id) {
                Output::Agent(t.output.clone())
            } else {
                Output::Claude(s.claude.iter().map(|(_, _, b)| b.clone()).collect())
            }
        };
        // File reads can block; never hold the registry lock across them.
        match output {
            Output::Shell(shells, shell) => shells.output(&shell),
            Output::Claude(claude) => claude.iter().find_map(|b| b.output(id)),
            Output::Agent(text) => Some(text),
        }
    }

    /// Stops task `id`; false if it isn't running.
    pub fn stop_task(&self, id: &str) -> bool {
        let s = self.0.lock().unwrap();
        if let Some((shells, shell)) = Self::shell_of(&s, id) {
            return shells.stop(shell);
        }
        match s.tasks.iter().find(|t| t.info.id == id && t.info.running) {
            Some(t) => {
                t.stop.cancel();
                true
            }
            None => s.claude.iter().any(|(_, _, b)| b.stop(id)),
        }
    }

    /// Records workflow run `id` as running; the token stops it.
    pub fn start_workflow(&self, id: &str, name: &str) -> CancellationToken {
        let token = self.start_task(id, crate::tasks::TaskKind::Workflow, name);
        self.0
            .lock()
            .unwrap()
            .workflows
            .insert(id.to_string(), token.clone());
        token
    }

    /// Records that workflow run `id` ended, with the notification for the
    /// main agent, and wakes the session. Nothing if a reset forgot it.
    pub fn end_workflow(&self, id: &str, finished: Finished) {
        let wake = {
            let mut s = self.0.lock().unwrap();
            if s.workflows.remove(id).is_none() {
                return;
            }
            s.done.push(finished);
            s.wake.as_ref().and_then(|w| w.upgrade())
        };
        if let Some(w) = wake {
            let _ = w.send(Command::RunPending);
        }
    }

    /// Stops workflow run `id`; false if it isn't running.
    pub fn cancel_workflow(&self, id: &str) -> bool {
        match self.0.lock().unwrap().workflows.get(id) {
            Some(t) => {
                t.cancel();
                true
            }
            None => false,
        }
    }

    /// The workflow runs going on, by id.
    pub fn running_workflows(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.0.lock().unwrap().workflows.keys().cloned().collect();
        ids.sort();
        ids
    }

    /// Marks agent `id` as running now, with `inbox` for the messages that
    /// join it: a background run, or the foreground one of a turn.
    pub fn running(&self, id: &str, inbox: Inbox) {
        self.0
            .lock()
            .unwrap()
            .slots
            .insert(id.to_string(), Slot::Running(inbox));
    }

    /// Notes that agent `id` runs in a worktree of its own on `branch`: its
    /// Tasks row shows the branch, and the parent's checks don't wait for it.
    pub fn isolate(&self, id: &str, branch: &str) {
        let mut s = self.0.lock().unwrap_or_else(|e| e.into_inner());
        s.isolated.insert(id.to_string(), branch.to_string());
        if let Some(t) = s.tasks.iter_mut().find(|t| t.info.id == id) {
            t.info.branch = branch.to_string();
        }
        s.bump();
    }

    /// Whether a subagent may be changing the parent's working tree: one
    /// runs in it (not in a worktree of its own), a notification is
    /// waiting, or a workflow runs.
    pub fn busy_in_tree(&self) -> bool {
        let s = self.0.lock().unwrap();
        s.slots
            .iter()
            .any(|(id, slot)| matches!(slot, Slot::Running(_)) && !s.isolated.contains_key(id))
            || !s.done.is_empty()
            || !s.workflows.is_empty()
    }

    /// Whether any subagent runs in the background.
    pub fn busy(&self) -> bool {
        let s = self.0.lock().unwrap();
        s.slots.values().any(|s| matches!(s, Slot::Running(_)))
            || !s.done.is_empty()
            || !s.workflows.is_empty()
    }

    /// Records a background run that stopped: parks its agent, keeps its
    /// notification (built by `finished`) and wakes the session. If
    /// messages reached its inbox after its last step, and it was not
    /// stopped, it is not done: the agent and the messages come back.
    pub fn finish(
        &self,
        id: &str,
        inbox: &Inbox,
        mut agent: crate::Agent,
        killed: bool,
        finished: impl FnOnce(&mut crate::Agent) -> Finished,
    ) -> Settled {
        let (wake, dropped) = {
            let mut s = self.0.lock().unwrap();
            let messages = inbox.take_all();
            if !messages.is_empty() && !killed {
                return Settled::More(Box::new(agent), messages);
            }
            if !s.slots.contains_key(id) {
                // Forgotten by a reset while it ran.
                return Settled::Done(messages);
            }
            let f = finished(&mut agent);
            agent.inbox = None;
            s.slots.insert(id.to_string(), Slot::Idle(Box::new(agent)));
            s.freed();
            s.done.push(f);
            (s.wake.as_ref().and_then(|w| w.upgrade()), messages)
        };
        if let Some(w) = wake {
            let _ = w.send(Command::RunPending);
        }
        Settled::Done(dropped)
    }

    pub fn take_finished(&self) -> Vec<Finished> {
        std::mem::take(&mut self.0.lock().unwrap().done)
    }

    pub fn has_finished(&self) -> bool {
        !self.0.lock().unwrap().done.is_empty()
    }

    /// Sends `message` to agent `id`: into a running agent's inbox, or, for
    /// a stopped one, takes it out and marks it running with a new inbox;
    /// the caller runs it on the message.
    /// A stopped agent runs again only if `admit` lets it, given the
    /// subagents running (registered, workflow agents); refused, it stays
    /// parked and the error says why.
    pub fn send(
        &self,
        id: &str,
        message: &str,
        admit: impl FnOnce(usize, usize) -> std::result::Result<(), String>,
    ) -> Result<Reached> {
        let mut s = self.0.lock().unwrap();
        crate::debug_tasks!(
            "send to {id}: {:?}, slot {}",
            message.lines().next().unwrap_or(""),
            match s.slots.get(id) {
                Some(Slot::Running(_)) => "running",
                Some(Slot::Idle(_)) => "idle",
                None => "gone",
            }
        );
        match s.slots.get(id) {
            Some(Slot::Running(inbox)) => {
                inbox.push(message.into(), Followup::Guide);
                Ok(Reached::Running)
            }
            Some(Slot::Idle(_)) => {
                let (registered, workflow) = s.running();
                admit(registered, workflow).map_err(anyhow::Error::msg)?;
                let inbox = Inbox::default();
                let Some(Slot::Idle(agent)) =
                    s.slots.insert(id.to_string(), Slot::Running(inbox.clone()))
                else {
                    unreachable!("checked above")
                };
                Ok(Reached::Idle(agent, inbox))
            }
            None => {
                let mut known: Vec<&str> = s.slots.keys().map(String::as_str).collect();
                known.sort();
                if known.is_empty() {
                    bail!("no agent '{id}' in this session")
                }
                bail!(
                    "no agent '{id}' in this session; known agents: {}",
                    known.join(", ")
                )
            }
        }
    }
}

/// How a background run ended in the registry.
pub(crate) enum Settled {
    /// It is parked. The messages that came too late (it was stopped) were
    /// not delivered.
    Done(Vec<Pending>),
    /// Messages came after its last step: it goes on with them.
    More(Box<crate::Agent>, Vec<Pending>),
}

/// How a foreground run ended in the registry, with what its caller keeps
/// of it ([`Registry::park_ended`]).
pub(crate) enum Parked<T> {
    /// It is parked, with what its caller took from the run. The messages
    /// given back came too late: it was stopped, so they were not read.
    Done(Vec<Pending>, T),
    /// Messages came after its last step: it goes on with them, and it stays
    /// reachable meanwhile, so more can join it.
    More(Box<crate::Agent>, Vec<Pending>),
}

pub(crate) enum Reached {
    Running,
    Idle(Box<crate::Agent>, Inbox),
}

/// `send_message`.
pub(crate) fn send_spec() -> ToolSpec {
    ToolSpec {
        name: SEND_TOOL.into(),
        description: "Send a message to an agent you launched with the agent tool, by the agentId its result gave.

- To a finished agent: it resumes with its context intact and works on your message in the background; you'll be notified when it finishes.
- To a running agent: the message joins its work. One running in the background reads it at its next step; one running in the foreground of your turn runs again with it before its result comes back, so it is read, not lost.
Your plain text output is NOT visible to agents: to tell one something, you must call this tool.".into(),
        schema: json!({
            "type": "object",
            "properties": {
                "to": { "type": "string", "description": "The agentId of the agent." },
                "message": { "type": "string", "description": "The message for the agent." },
                "summary": { "type": "string", "description": "A 5-10 word recap of the message, for the user." }
            },
            "required": ["to", "message"],
            "additionalProperties": false
        }),
    }
}

/// `send_message`'s `to` and `message`.
pub(crate) fn parse_send(input: &Value) -> Result<(String, String)> {
    let to = input["to"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("missing or invalid string argument 'to'"))?;
    let message = input["message"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow!("message must not be empty"))?;
    Ok((to.to_string(), message.to_string()))
}

/// Heads the report of an agent that hit its `maxTurns` (ZCode's wording).
pub(crate) fn partial(max_turns: usize) -> String {
    format!(
        "Everything below is PARTIAL output recovered from the agent before it was cut off at its limit of {max_turns} model requests (maxTurns). The agent did NOT finish its task \u{2014} treat these results as incomplete."
    )
}

/// Before the text a failed agent wrote before it failed.
pub(crate) const FAILED_PARTIAL: &str = "Everything below is PARTIAL output the agent wrote before it failed. It did NOT finish its task \u{2014} do not trust claims of work done; check, or continue it with send_message.";

/// The line after a finished agent's report.
pub(crate) fn continuation(id: &str) -> String {
    format!("agentId: {id} (use send_message with to: '{id}' to continue this agent)")
}

/// The `agent` result of a background launch (ZCode's wording).
pub(crate) fn launched(id: &str) -> String {
    [
        format!("{LAUNCHED} (This tool result is internal metadata \u{2014} never quote or paste any part of it, including the agentId below, into a user-facing reply.)"),
        format!("agentId: {id} (internal ID - do not mention to user. Use send_message with to: '{id}' to continue this agent.)"),
        "The agent is working in the background. You will be notified automatically when it completes. You know nothing about its results until that notification arrives \u{2014} do not report, assume, or predict them; continue other work or respond to the user in the meantime.".into(),
        "In your own words, briefly tell the user what you launched \u{2014} do not echo this tool result. Agent results will arrive in a subsequent message. If the user asks for progress, say the agent is still running.".into(),
    ]
    .join("\n")
}

/// The agent id of a background launch's result.
pub(crate) fn launched_id(content: &str) -> Option<&str> {
    let rest = content.strip_prefix(LAUNCHED)?;
    let at = rest.find("agentId: ")? + "agentId: ".len();
    rest[at..].split_whitespace().next()
}

const LAUNCHED: &str = "Async agent launched successfully.";

/// The `send_message` result for a stopped agent that resumed.
pub(crate) fn resumed(id: &str) -> String {
    format!(
        "Message sent: agent {id} resumed in the background with its context. You will be notified when it finishes; do not report, assume, or predict its results until then."
    )
}

/// The `send_message` result for a running agent.
pub(crate) fn delivered(id: &str) -> String {
    format!(
        "Message queued for agent {id}: it joins the agent's work. An agent running in the background reads it at its next step, and you are notified when it finishes; one running in the foreground runs again with it before its result comes back."
    )
}

/// How the run of a background agent ended.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Status {
    Completed,
    Failed,
    Killed,
}

impl Status {
    pub(crate) fn id(self) -> &'static str {
        match self {
            Status::Completed => "completed",
            Status::Failed => "failed",
            Status::Killed => "killed",
        }
    }

    /// For the user: "finished", "failed", "was stopped".
    pub fn verb(self) -> &'static str {
        match self {
            Status::Completed => "finished",
            Status::Failed => "failed",
            Status::Killed => "was stopped",
        }
    }
}

pub(crate) struct Report<'a> {
    pub id: &'a str,
    pub tool_use_id: &'a str,
    pub description: &'a str,
    /// The model it ran on, as a UI names it.
    pub model: &'a str,
    pub status: Status,
    pub result: &'a str,
    /// For an isolated agent: what became of its worktree.
    pub worktree: Option<&'a str>,
    pub tokens: u64,
    pub tool_uses: usize,
    pub duration_ms: u128,
}

pub(crate) const NOTIFICATION: &str = "<task-notification>";
const NOTE: &str = "A task-notification fires each time this agent stops. You can send it another message with send_message and resume it, so the same task-id may notify more than once.";

/// What the model is told when a background agent stops (ZCode's format).
pub(crate) fn notification(r: &Report) -> String {
    let summary = format!("Agent \"{}\" {}", r.description, r.status.id());
    let mut lines = vec![
        NOTIFICATION.to_string(),
        format!("<task-id>{}</task-id>", escape(r.id)),
        format!("<tool-use-id>{}</tool-use-id>", escape(r.tool_use_id)),
        format!("<status>{}</status>", r.status.id()),
        format!("<model>{}</model>", escape(r.model)),
        format!("<summary>{}</summary>", escape(&summary)),
        format!("<note>{NOTE}</note>"),
        format!("<result>{}</result>", escape(r.result)),
    ];
    if let Some(w) = r.worktree {
        lines.push(format!("<worktree>{}</worktree>", escape(w)));
    }
    lines.extend([
        format!(
            "<usage><subagent_tokens>{}</subagent_tokens><tool_uses>{}</tool_uses><duration_ms>{}</duration_ms></usage>",
            r.tokens, r.tool_uses, r.duration_ms
        ),
        "</task-notification>".into(),
    ]);
    lines.join("\n")
}

/// Whether a user text block is a task notification.
pub fn is_notification(text: &str) -> bool {
    text.starts_with(NOTIFICATION)
}

pub(crate) fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

const GUIDE_PREFIX: &str = "The coordinator sent a message while you were working: ";

/// A message from the parent joining a running subagent's work.
pub(crate) fn wrap_guide(text: &str) -> String {
    format!(
        "{GUIDE_PREFIX}{text}\n\nAddress it as you continue: it comes from the agent that launched you, not from the user."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_built_in_prompts_explain_instead_of_shouting() {
        for text in [
            EXPLORE_PROMPT,
            REVIEWER_PROMPT,
            AGENT_DESCRIPTION,
            ISOLATION_DESCRIPTION,
        ] {
            assert_eq!(crate::prompt::emphasis(text), None, "{text}");
        }
    }

    #[test]
    fn a_claude_subagents_tasks_are_listed_under_it_and_stoppable() {
        let registry = Registry::default();
        let (background, mut stops) = crate::claude_code::Background::new();
        registry.claude_tasks("agent_1", "watch CI", background.clone());
        background.feed(
            &serde_json::json!({ "type": "system", "subtype": "task_started",
            "task_id": "b1", "description": "gh run watch", "task_type": "local_bash" }),
        );
        let tasks = registry.tasks();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].id, "b1");
        let parent = tasks[0].parent.as_ref().unwrap();
        assert_eq!(
            (parent.id.as_str(), parent.title.as_str()),
            ("agent_1", "watch CI")
        );
        assert!(registry.stop_task("b1"));
        assert!(stops.0.try_recv().is_ok());
        assert!(!registry.stop_task("nope"));
        registry.reset();
        assert!(registry.tasks().is_empty());
    }

    fn temp() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "agentex-subagents-{}-{}",
            std::process::id(),
            crate::session::new_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_model_picks_from_general_purpose_and_explore_only() {
        let c = Catalog::built_in();
        let names: Vec<&str> = c.profiles.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, [GENERAL, EXPLORE]);
        let spec = c.agent_spec(&crate::tools::specs());
        assert!(!spec.description.contains("- reviewer:"));
        // The reviewer stays for /review, read-only.
        let r = Profile::reviewer();
        assert!(r.allows("read") && !r.allows("write") && !r.allows("edit"));
    }

    #[test]
    fn built_ins_and_custom_agents() {
        let root = temp();
        let cwd = root.join("proj");
        let user = root.join("config");
        std::fs::create_dir_all(cwd.join(".agentex/agents")).unwrap();
        std::fs::create_dir_all(user.join("agents")).unwrap();
        std::fs::write(
            user.join("agents/reviewer.md"),
            "---\nname: reviewer\ndescription: user version\n---\nUser prompt.\n",
        )
        .unwrap();
        std::fs::write(
            cwd.join(".agentex/agents/reviewer.md"),
            "---\nname: reviewer\ndescription: Reviews diffs\nmodel: deepseek/deepseek-chat\neffort: low\ntools: Read, Grep, Bash(git diff:*)\n---\nYou review code.\n",
        )
        .unwrap();
        std::fs::write(
            cwd.join(".agentex/agents/writer.md"),
            "---\nname: writer\ndescription: \"Writes docs\"\nmodel: inherit\ndisallowedTools:\n  - bash\n  - WebFetch\n---\nWrite docs.\n",
        )
        .unwrap();
        std::fs::write(cwd.join(".agentex/agents/bad.md"), "no frontmatter").unwrap();
        std::fs::write(
            cwd.join(".agentex/agents/nodesc.md"),
            "---\nname: x\n---\nbody",
        )
        .unwrap();

        let c = discover_in(&cwd, &user);
        let names: Vec<&str> = c.profiles.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, [GENERAL, EXPLORE, "reviewer", "writer"]);
        assert_eq!(c.warnings.len(), 2, "{:?}", c.warnings);

        let r = c.find("reviewer").unwrap();
        assert_eq!(r.description, "Reviews diffs");
        assert_eq!(r.source, Source::Project);
        assert_eq!(r.prompt.as_deref(), Some("You review code."));
        assert_eq!(r.model.as_deref(), Some("deepseek/deepseek-chat"));
        assert_eq!(r.effort.as_deref(), Some("low"));
        assert!(r.allows("read") && r.allows("grep") && r.allows("bash"));
        assert!(!r.allows("write") && !r.allows("agent"));

        let w = c.find("writer").unwrap();
        assert_eq!(w.model, None);
        assert!(w.allows("write") && w.allows("mcp__x__y"));
        assert!(!w.allows("bash") && !w.allows("web_fetch"));
        assert!(!w.allows(SEND_TOOL) && !w.allows("ask_user_question"));

        let e = c.find(EXPLORE).unwrap();
        assert!(e.allows("grep") && e.allows("bash"));
        assert!(!e.allows("write") && !e.allows("edit") && !e.allows("mcp__x__y"));
        assert!(c.find(GENERAL).unwrap().allows("write"));

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn secondary_fields() {
        let root = temp();
        let cwd = root.join("proj");
        let user = root.join("config");
        std::fs::create_dir_all(cwd.join(".agentex/agents")).unwrap();
        std::fs::create_dir_all(user.join("agents")).unwrap();
        let full = "---\nname: NAME\ndescription: d\ncolor: purple\npermissionMode: acceptEdits\nmaxTurns: 5\nskills: alpha, beta\nmcpServers:\n  - github\nbackground: true\ninjectAgentsMd: false\n---\nPrompt.\n";
        std::fs::write(user.join("agents/mine.md"), full.replace("NAME", "mine")).unwrap();
        std::fs::write(
            cwd.join(".agentex/agents/theirs.md"),
            full.replace("NAME", "theirs")
                .replace("purple", "beige")
                .replace("maxTurns: 5", "maxTurns: 0"),
        )
        .unwrap();
        let c = discover_in(&cwd, &user);

        let mine = c.find("mine").unwrap();
        assert_eq!(mine.color.as_deref(), Some("purple"));
        assert_eq!(mine.permission_mode, Some(Mode::AcceptEdits));
        assert_eq!(mine.max_turns, Some(5));
        assert_eq!(
            mine.skills.as_deref(),
            Some(&["alpha".to_string(), "beta".to_string()][..])
        );
        assert_eq!(
            mine.mcp_servers.as_deref(),
            Some(&["github".to_string()][..])
        );
        assert!(mine.background && !mine.project_instructions);
        assert!(mine.may_load("alpha") && !mine.may_load("gamma"));

        // A project's agent can't set its permission mode; unknown values
        // are ignored.
        let theirs = c.find("theirs").unwrap();
        assert_eq!(theirs.permission_mode, None);
        assert_eq!(theirs.color, None);
        assert_eq!(theirs.max_turns, None);

        assert_eq!(c.find(GENERAL).unwrap().color.as_deref(), Some("blue"));
        assert_eq!(
            color(&cwd, &json!({ "subagent_type": "Explore" })).as_deref(),
            Some("cyan")
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn modes_combine_like_zcode() {
        use Mode::*;
        assert_eq!(child_mode(Default, None), Default);
        assert_eq!(child_mode(Default, Some(AcceptEdits)), AcceptEdits);
        assert_eq!(child_mode(Default, Some(Bypass)), Default);
        assert_eq!(child_mode(AcceptEdits, Some(Bypass)), Bypass);
        assert_eq!(child_mode(Bypass, Some(AcceptEdits)), AcceptEdits);
        assert_eq!(child_mode(Bypass, Some(Plan)), Plan);
        assert_eq!(child_mode(Plan, None), Plan);
        assert_eq!(child_mode(Plan, Some(AcceptEdits)), AcceptEdits);
        assert_eq!(child_mode(Plan, Some(Bypass)), Bypass);
    }

    #[test]
    fn mcp_tool_patterns() {
        let p = Profile {
            tools: Some(vec!["read".into(), "mcp__github__*".into()]),
            ..Profile::base()
        };
        assert!(p.allows("read") && p.allows("mcp__github__search"));
        assert!(!p.allows("mcp__gitlab__search") && !p.allows("bash"));
        let all = Profile {
            tools: Some(vec!["mcp".into()]),
            ..Profile::base()
        };
        assert!(all.allows("mcp__x__y") && !all.allows("read"));
    }

    #[test]
    fn list_fields() {
        let f =
            "tools: [Read, \"Grep\"]\nother: Bash(git log:*) Read\nblock:\n  - a\n  - b\nnext: x";
        assert_eq!(list_value(f, "tools"), ["Read", "Grep"]);
        assert_eq!(list_value(f, "other"), ["Bash(git log:*)", "Read"]);
        assert_eq!(list_value(f, "block"), ["a", "b"]);
        assert!(list_value(f, "missing").is_empty());
    }

    #[test]
    fn agent_spec_lists_types() {
        let c = discover_in(Path::new("/nonexistent"), Path::new("/nonexistent"));
        let spec = c.agent_spec(&crate::tools::specs());
        assert!(spec.description.contains("- general-purpose: "));
        assert!(spec.description.contains("- general-purpose: "));
        let explore = spec
            .description
            .lines()
            .find(|l| l.starts_with("- Explore: "))
            .unwrap();
        assert!(
            explore.ends_with("(Tools: bash, read, glob, grep, web_fetch, todo_write, web_search)"),
            "{explore}"
        );
        assert!(spec.schema["properties"]["subagent_type"].is_object());
        let isolation = &spec.schema["properties"]["isolation"];
        assert_eq!(isolation["enum"], json!(["worktree"]));
        assert!(
            !spec.schema["required"]
                .as_array()
                .unwrap()
                .contains(&json!("isolation"))
        );
    }

    #[test]
    fn launch_result_names_the_agent() {
        assert_eq!(launched_id(&launched("agent_ab12")), Some("agent_ab12"));
        assert_eq!(launched_id("other"), None);
    }

    #[test]
    fn notification_escapes_its_values() {
        let text = notification(&Report {
            id: "agent_1",
            tool_use_id: "t1",
            description: "find <x>",
            model: "Opus 5.5",
            status: Status::Completed,
            result: "a < b && c",
            worktree: None,
            tokens: 10,
            tool_uses: 2,
            duration_ms: 5,
        });
        assert!(!text.contains("<worktree>"));
        assert!(is_notification(&text));
        assert!(text.contains("<model>Opus 5.5</model>"));
        assert!(text.contains("<summary>Agent \"find &lt;x&gt;\" completed</summary>"));
        assert!(text.contains("<result>a &lt; b &amp;&amp; c</result>"));
        assert!(text.ends_with("</task-notification>"));
        let text = notification(&Report {
            id: "agent_1",
            tool_use_id: "t1",
            description: "fix",
            model: "m",
            status: Status::Completed,
            result: "done",
            worktree: Some("[worktree: kept at /w on branch agent-fix]"),
            tokens: 0,
            tool_uses: 0,
            duration_ms: 0,
        });
        assert!(text.contains(
            "</result>\n<worktree>[worktree: kept at /w on branch agent-fix]</worktree>\n<usage>"
        ));
    }

    /// A registry with agent `id` parked (stopped, so send_message would
    /// run it again).
    fn with_parked(id: &str) -> Registry {
        let r = Registry::default();
        let inbox = Inbox::default();
        r.running(id, inbox.clone());
        let provider = crate::config::ProviderConfig::new(
            "p",
            crate::config::ApiKind::Openai,
            "http://x",
            "m",
        );
        let agent = crate::Agent::new(provider, std::env::temp_dir());
        let parked = r.park_ended(id, agent, "completed", &inbox, false, |_| ());
        assert!(matches!(parked, Parked::Done(..)));
        r
    }

    #[test]
    fn a_parked_agent_resumes_only_within_the_caps() {
        let r = with_parked("agent_1");
        r.running("agent_2", Inbox::default());
        assert_eq!(r.running_count(), (1, 0));
        let limits = crate::limits::Limits {
            max_concurrent_subagents: 1,
            ..Default::default()
        };
        let admit = |reg: usize, wf: usize| limits.check_spawn(0, reg + wf, wf, 0);
        let Err(e) = r.send("agent_1", "more", admit) else {
            panic!("over the cap")
        };
        assert!(
            e.to_string().contains("max_concurrent_subagents = 1"),
            "{e}"
        );
        // Refused, it stays parked: it runs once there is room.
        assert_eq!(r.running_count(), (1, 0));
        let Ok(Reached::Idle(..)) = r.send("agent_1", "more", |_, _| Ok(())) else {
            panic!("room now")
        };
        assert_eq!(r.running_count(), (2, 0));
    }

    #[tokio::test]
    async fn workflow_agents_share_the_sessions_limit() {
        let r = Registry::default();
        r.running("agent_1", Inbox::default());
        // Cap 2: one registered agent leaves one slot.
        let first = r.workflow_agent(2).await;
        assert_eq!(r.running_count(), (1, 1));
        // The `agent` tool is refused, and told a workflow holds a slot.
        let limits = crate::limits::Limits {
            max_concurrent_subagents: 2,
            ..Default::default()
        };
        let e = limits.check_spawn(0, 2, 1, 0).unwrap_err();
        assert!(e.contains("1 of them for a workflow run"), "{e}");
        // Another workflow agent waits for a slot...
        let waiting = {
            let r = r.clone();
            tokio::spawn(async move { r.workflow_agent(2).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!waiting.is_finished());
        // ...and gets the one the first frees.
        drop(first);
        let second = tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
            .await
            .expect("a freed slot wakes it")
            .unwrap();
        assert_eq!(r.running_count(), (1, 1));
        // A registered agent that stops frees a slot too.
        let waiting = {
            let r = r.clone();
            tokio::spawn(async move { r.workflow_agent(2).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!waiting.is_finished());
        r.failed("agent_1", "failed", None);
        let third = tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
            .await
            .expect("a stopped agent wakes it")
            .unwrap();
        assert_eq!(r.running_count(), (0, 2));
        // A reset counts them out; dropping them after it changes nothing
        // for the agents started since.
        r.reset();
        let after = r.workflow_agent(2).await;
        drop(second);
        drop(third);
        assert_eq!(r.running_count(), (0, 1));
        drop(after);
        assert_eq!(r.running_count(), (0, 0));
    }

    #[test]
    fn task_changes_bump_the_signal() {
        let r = Registry::default();
        let signal = crate::tasks::Signal::default();
        let seen = signal.subscribe();
        r.set_signal(signal);
        let before = *seen.borrow();
        r.start_task("agent_1", crate::tasks::TaskKind::Agent, "work");
        assert!(*seen.borrow() > before, "start");
        let before = *seen.borrow();
        r.end_task("agent_1", "finished");
        assert!(*seen.borrow() > before, "end");
        let before = *seen.borrow();
        r.reset();
        assert!(*seen.borrow() > before, "reset");
        // Calls are remembered for the views, until a reset.
        r.note_call("agent_2", "call_9");
        assert_eq!(r.call_of("agent_2").as_deref(), Some("call_9"));
        r.reset();
        assert_eq!(r.call_of("agent_2"), None);
    }

    #[test]
    fn ending_a_task_recovers_a_poisoned_registry() {
        let r = Registry::default();
        r.start_agent("agent_1", "review", "reviewer", "opus", &Arc::default());
        let panicking = r.clone();
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _state = panicking.0.lock().unwrap();
            panic!("poison the registry");
        }));
        assert!(panicked.is_err());
        assert!(r.0.is_poisoned());

        // This is the ForegroundGuard Drop path: it must not panic again.
        r.end_task("agent_1", "failed");
        let state = r.0.lock().unwrap_or_else(|e| e.into_inner());
        assert!(!state.tasks[0].info.running);
        assert_eq!(state.tasks[0].info.status, "failed");
    }

    #[test]
    fn an_agent_sent_a_message_runs_again_and_can_be_stopped() {
        let r = Registry::default();
        // Foreground or background: the same record.
        let reported = Arc::default();
        let first = r.start_agent("agent_1", "review", "reviewer", "opus", &reported);
        let t = &r.tasks()[0];
        assert!(t.running);
        assert_eq!(
            (t.agent_type.as_str(), t.model.as_str()),
            ("reviewer", "opus")
        );
        r.end_task("agent_1", "finished");
        assert!(!r.tasks()[0].running && r.tasks()[0].status == "finished");
        // send_message resumes it: it is running, with no status.
        let second = r.start_agent("agent_1", "review", "reviewer", "opus", &reported);
        let t = &r.tasks()[0];
        assert!(t.running && t.status.is_empty());
        assert_eq!(r.tasks().len(), 1);
        assert!(r.stop_task("agent_1"));
        assert!(second.is_cancelled() && !first.is_cancelled());
    }

    #[tokio::test]
    async fn a_subagents_shells_are_listed_under_it() {
        let r = Registry::default();
        r.start_agent("agent_1", "review", "reviewer", "", &Arc::default());
        let shells = crate::shell::Shells::default();
        r.agent_shells("agent_1", "review", shells.clone());
        let dir = std::env::temp_dir();
        // The session's own shell has the same first id.
        let own = crate::shell::Shells::default();
        let own_id = own.start("true", &dir).unwrap();
        assert_eq!(own_id, "shell_1");
        let id = shells
            .start_described("echo hi; sleep 30", "Watch CI", &dir)
            .unwrap();
        let tasks = r.tasks();
        let t = tasks.iter().find(|t| t.title == "Watch CI").unwrap();
        assert_eq!(t.id, format!("agent_1:{id}"));
        assert_eq!(t.parent.as_ref().map(|p| p.id.as_str()), Some("agent_1"));
        assert!(t.running && t.command == "echo hi; sleep 30");
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !r.task_output(&t.id).is_some_and(|o| o.contains("hi")) {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("its output is read through the agent");
        assert!(r.stop_task(&t.id));
        assert_eq!(r.task_output("agent_1:nope"), None);
        r.reset();
        assert!(r.tasks().is_empty());
    }

    #[test]
    fn registry_lists_and_stops_background_tasks() {
        use crate::tasks::TaskKind;
        let r = Registry::default();
        let agent = r.start_task("agent_1", TaskKind::Agent, "find bugs");
        let run = r.start_workflow("run_1", "review");
        let tasks = r.tasks();
        assert_eq!(tasks.len(), 2);
        assert!(tasks.iter().all(|t| t.running));
        assert_eq!(
            (tasks[0].kind, tasks[0].title.as_str()),
            (TaskKind::Agent, "find bugs")
        );
        assert!(r.stop_task("agent_1") && agent.is_cancelled() && !run.is_cancelled());
        r.end_task("agent_1", "killed");
        assert!(!r.stop_task("agent_1"));
        let t = &r.tasks()[0];
        assert!(!t.running && t.status == "killed");
        // A new run of the same agent (send_message) replaces its entry.
        r.start_task("agent_1", TaskKind::Agent, "find bugs");
        assert_eq!(r.tasks().len(), 2);
        assert!(r.tasks()[0].running);
        // /new stops and forgets everything.
        r.reset();
        assert!(run.is_cancelled() && r.tasks().is_empty());
    }
}
