//! The built-in tool set: bash (with bash_output/kill_shell for background
//! shells), read, write, edit, glob, grep, todo_write, skill (see
//! [`crate::skills`]), web_fetch, web_search, ask_user_question and the plan
//! mode tools (run by the agent, see [`crate::web`], [`crate::search`],
//! [`crate::ask`] and [`crate::plan`]), and agent (run by [`crate::agent`]
//! itself, since it needs a whole agent loop).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::image::ImageSource;
use crate::provider::{ToolSpec, truncate};
use crate::shell::Shells;

pub mod output;

const MAX_OUTPUT_CHARS: usize = 30_000;
const DEFAULT_READ_LINES: usize = 2000;
const MAX_LINE_CHARS: usize = 2000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolKind {
    ReadOnly,
    Edit,
    Exec,
    /// Reads from the network: asks unless allowed, also in plan mode.
    Network,
}

pub fn kind(name: &str) -> ToolKind {
    match name {
        "write" | "edit" => ToolKind::Edit,
        "bash" => ToolKind::Exec,
        "web_fetch" => ToolKind::Network,
        _ => ToolKind::ReadOnly,
    }
}

/// Read-only tools whose consecutive calls can run at the same time (see
/// [`execute_parallel`]; web_fetch and web_search run in the agent).
pub fn parallel_safe(name: &str) -> bool {
    matches!(
        name,
        "read" | "glob" | "grep" | "web_fetch" | crate::search::TOOL | crate::skills::TOOL
    )
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Todo {
    pub content: String,
    /// pending | in_progress | completed
    pub status: String,
}

pub struct ToolState {
    /// Files read this session; write/edit of an existing file requires a read first.
    read_files: HashSet<PathBuf>,
    pub todos: Vec<Todo>,
    /// Commands started with `run_in_background`; see [`Shells`].
    pub(crate) shells: Shells,
    /// Complete bash output is kept here when the model gets a trimmed view.
    pub(crate) output_dir: PathBuf,
}

impl Default for ToolState {
    fn default() -> Self {
        Self::for_session("tools")
    }
}

#[cfg(test)]
impl ToolState {
    pub(crate) fn for_test() -> Self {
        let mut state = Self::for_session("test");
        state.output_dir = crate::session::test_data_dir()
            .join("tool-output")
            .join(crate::session::new_id());
        state
    }
}

impl ToolState {
    pub(crate) fn set_session(&mut self, session_id: &str) {
        self.output_dir = crate::session::data_dir()
            .join("tmp")
            .join("tool-output")
            .join(session_id);
    }

    pub(crate) fn for_session(session_id: &str) -> Self {
        Self {
            read_files: HashSet::new(),
            todos: Vec::new(),
            shells: Shells::default(),
            output_dir: crate::session::data_dir()
                .join("tmp")
                .join("tool-output")
                .join(session_id),
        }
    }
    /// Records a file as read, which allows write/edit of it.
    pub fn mark_read(&mut self, path: PathBuf) {
        self.read_files.insert(path);
    }

    /// Replaces the set of files read (after a rewind).
    pub(crate) fn set_read(&mut self, paths: HashSet<PathBuf>) {
        self.read_files = paths;
    }

    /// Requires a new read before `path` is written or edited.
    pub(crate) fn forget_read(&mut self, path: &Path) {
        self.read_files.remove(path);
    }
}

pub struct ToolOutput {
    pub content: String,
    pub is_error: bool,
    /// Images to show the model with the result (read of an image file).
    pub images: Vec<ImageSource>,
    /// Complete saved output, when the model received a trimmed bash view.
    pub full_output: Option<PathBuf>,
    /// Lines captured before trimming (bash_output reports its chunk's lines).
    pub total_lines: Option<usize>,
}

impl ToolOutput {
    /// A failed call reported with exactly `content`.
    pub fn error(content: String) -> Self {
        Self {
            content,
            is_error: true,
            images: Vec::new(),
            full_output: None,
            total_lines: None,
        }
    }
}

/// Claude Code's subagent tool (`Agent`, once `Task`), as agentex names it
/// in transcripts; agentex's own loop has no subagent tool.
pub const AGENT_TOOL: &str = "agent";

pub fn specs() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: "bash".into(),
            description: "Run a shell command with bash in the working directory. Use for builds, tests, git and other CLI tools. Output (stdout+stderr) is capped at 30000 chars; output over 80 lines or 64 KiB keeps failures with context and the tail, with a path to the full output for read with offset/limit. Prefer the read/glob/grep tools over cat/find/grep. For commands that keep running (dev servers, watchers) set run_in_background: it returns a shell id at once, and you are notified when it exits (with the end of its output); read the output sooner with bash_output and stop it with kill_shell.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "The command to run." },
                    "description": { "type": "string", "description": "A short (5-10 word) description of what the command does, shown in the task list for background commands." },
                    "timeout_secs": { "type": "integer", "description": "Timeout in seconds (default 120, max 600). Ignored with run_in_background." },
                    "run_in_background": { "type": "boolean", "description": "Start the command and return immediately with a shell id. You will be notified when it exits." }
                },
                "required": ["command"],
                "additionalProperties": false
            }),
        },
        ToolSpec {
            name: "bash_output".into(),
            description: "Read the output a background shell (started with bash run_in_background) produced since the last read, and whether it is still running.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "shell_id": { "type": "string" }
                },
                "required": ["shell_id"],
                "additionalProperties": false
            }),
        },
        ToolSpec {
            name: "kill_shell".into(),
            description: "Stop a background shell started with bash run_in_background.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "shell_id": { "type": "string" }
                },
                "required": ["shell_id"],
                "additionalProperties": false
            }),
        },
        ToolSpec {
            name: "read".into(),
            description: "Read a text file. Returns lines prefixed with line numbers (cat -n style). Reads up to 2000 lines by default; use offset/limit for large files. Image files (PNG, JPEG, GIF, WebP) come back as images, when the model takes images.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path, absolute or relative to the working directory." },
                    "offset": { "type": "integer", "description": "1-based line to start at." },
                    "limit": { "type": "integer", "description": "Maximum number of lines." }
                },
                "required": ["path"],
                "additionalProperties": false
            }),
        },
        ToolSpec {
            name: "write".into(),
            description: "Create or overwrite a file with the given content. Overwriting an existing file requires reading it first. Prefer edit for changes to existing files.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "content": { "type": "string" }
                },
                "required": ["path", "content"],
                "additionalProperties": false
            }),
        },
        ToolSpec {
            name: "edit".into(),
            description: "Replace an exact string in a file. old_string must match exactly (including whitespace) and be unique unless replace_all is true. The file must have been read first. An empty old_string creates a new (or empty) file with new_string as its content.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "old_string": { "type": "string" },
                    "new_string": { "type": "string" },
                    "replace_all": { "type": "boolean" }
                },
                "required": ["path", "old_string", "new_string"],
                "additionalProperties": false
            }),
        },
        ToolSpec {
            name: "glob".into(),
            description: "Find files by glob pattern (e.g. \"src/**/*.rs\"), respecting .gitignore. Results are sorted by modification time, newest first.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string" },
                    "path": { "type": "string", "description": "Directory to search (default: working directory)." }
                },
                "required": ["pattern"],
                "additionalProperties": false
            }),
        },
        ToolSpec {
            name: "grep".into(),
            description: "Search file contents with a regular expression, respecting .gitignore. output_mode \"files\" (default) lists matching files; \"content\" shows matching lines as path:line:text.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Rust regex syntax." },
                    "path": { "type": "string", "description": "File or directory to search (default: working directory)." },
                    "glob": { "type": "string", "description": "Only search files matching this glob, e.g. \"*.ts\"." },
                    "case_insensitive": { "type": "boolean" },
                    "output_mode": { "type": "string", "enum": ["files", "content"] }
                },
                "required": ["pattern"],
                "additionalProperties": false
            }),
        },
        ToolSpec {
            name: "web_fetch".into(),
            description: "Fetch a URL and convert the page to markdown. With prompt, the prompt is answered from the page by a model and only the answer is returned; without it, the page text is returned (truncated to 30000 chars).\n\n- Fails on authenticated/private URLs: use gh or an MCP tool for those.\n- Fails on localhost and other hostnames without a dot; for a local server, use curl via bash.\n- HTTP is upgraded to HTTPS. Redirects to another host are returned to you rather than followed; call again with the redirect URL.\n- Responses are cached for 15 minutes per URL.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "The http(s) URL to fetch." },
                    "prompt": { "type": "string", "description": "What to extract or answer from the page." }
                },
                "required": ["url"],
                "additionalProperties": false
            }),
        },
        ToolSpec {
            name: "todo_write".into(),
            description: "Replace the task list for the current work. Use it for multi-step tasks: keep exactly one item in_progress and mark items completed as soon as they are done.".into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "todos": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "content": { "type": "string" },
                                "status": { "type": "string", "enum": ["pending", "in_progress", "completed"] }
                            },
                            "required": ["content", "status"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["todos"],
                "additionalProperties": false
            }),
        },
        crate::search::spec(),
        crate::ask::spec(),
        crate::skills::spec(),
        // As it is with no models to choose from; the local chat, the only
        // one offered it, sets its own.
        crate::start_worktree::spec(&[]),
        crate::project_status::spec(),
        crate::follow_up_worktree::spec(),
    ]
    .into_iter()
    .chain(crate::plan::specs())
    .collect()
}

/// [`summarize`] for display in a session rooted at `cwd`: a path inside the
/// project is shown relative to it (`src/main.rs`, not the absolute path the
/// model passed), so rows stay short; a path outside it is left as is.
pub fn summarize_in(name: &str, input: &Value, cwd: &Path) -> String {
    let Some(path) = input["path"].as_str() else {
        return summarize(name, input);
    };
    if !matches!(name, "read" | "write" | "edit" | "grep") {
        return summarize(name, input);
    }
    let shown = display_path(cwd, path);
    if shown == path {
        return summarize(name, input);
    }
    let mut input = input.clone();
    input["path"] = Value::String(shown);
    summarize(name, &input)
}

/// `path` relative to `cwd` when it lies inside it (`.` for `cwd` itself),
/// otherwise unchanged. Also matches through symlinks in `cwd` (such as
/// macOS's `/tmp` -> `/private/tmp`).
pub fn display_path(cwd: &Path, path: &str) -> String {
    let p = Path::new(path);
    if !p.is_absolute() {
        return path.to_string();
    }
    let canonical = std::fs::canonicalize(cwd).ok();
    for root in std::iter::once(cwd).chain(canonical.as_deref()) {
        if let Ok(rest) = p.strip_prefix(root) {
            let rest = rest.to_string_lossy();
            return if rest.is_empty() {
                ".".into()
            } else {
                rest.into_owned()
            };
        }
    }
    path.to_string()
}

/// One-line description of a call, for transcripts and permission prompts.
pub fn summarize(name: &str, input: &Value) -> String {
    let s = |k: &str| input[k].as_str().unwrap_or("").to_string();
    match name {
        "bash" if input["run_in_background"].as_bool() == Some(true) => {
            format!("{} (background)", s("command"))
        }
        "bash" => s("command"),
        "bash_output" | "kill_shell" => s("shell_id"),
        "read" | "write" | "edit" => s("path"),
        "glob" => s("pattern"),
        "web_fetch" => s("url"),
        crate::search::TOOL => s("query"),
        crate::ask::TOOL => crate::ask::summarize(input),
        crate::skills::TOOL => s("skill"),
        crate::start_worktree::TOOL => crate::start_worktree::summarize(input),
        crate::follow_up_worktree::TOOL => crate::follow_up_worktree::summarize(input),
        crate::project_status::TOOL | crate::plan::ENTER_TOOL => String::new(),
        crate::plan::EXIT_TOOL => input["plan"]
            .as_str()
            .and_then(|p| p.lines().find(|l| !l.trim().is_empty()))
            .map(|l| truncate(l.trim(), 120).to_string())
            .unwrap_or_default(),
        "grep" => match input["path"].as_str() {
            Some(p) => format!("{} in {p}", s("pattern")),
            None => s("pattern"),
        },
        "todo_write" => format!("{} items", input["todos"].as_array().map_or(0, |a| a.len())),
        AGENT_TOOL => {
            let mut text = s("description");
            if let Some(t) = input["subagent_type"].as_str()
                && !t.is_empty()
                && t != "general-purpose"
            {
                text = format!("{text} ({t})");
            }
            if input["run_in_background"].as_bool() == Some(true) {
                text.push_str(" (background)");
            }
            text
        }
        _ if crate::artifacts::is_tool(name) => crate::artifacts::summarize(name, input),
        _ => truncate(&input.to_string(), 200).to_string(),
    }
}

fn str_arg<'a>(input: &'a Value, key: &str) -> Result<&'a str> {
    input[key]
        .as_str()
        .ok_or_else(|| anyhow!("missing or invalid string argument '{key}'"))
}

pub(crate) fn resolve(cwd: &Path, p: &str) -> PathBuf {
    let path = Path::new(p);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

fn cap(mut s: String) -> String {
    if s.chars().count() > MAX_OUTPUT_CHARS {
        s = format!("{}\n… [output truncated]", truncate(&s, MAX_OUTPUT_CHARS));
    }
    s
}

/// Runs a tool. `on_output` receives a long-running tool's output as it is
/// produced (whole lines, for bash); bash results over the trimming limit point
/// at their complete text on disk instead of returning all of it.
pub async fn execute(
    name: &str,
    input: &Value,
    cwd: &Path,
    state: &mut ToolState,
    cancel: &CancellationToken,
    on_output: &mut (dyn FnMut(&str) + Send),
) -> ToolOutput {
    if cancel.is_cancelled() {
        return ToolOutput::error("Cancelled by user.".into());
    }
    if name == "bash_output" {
        return match str_arg(input, "shell_id").and_then(|id| {
            let (text, full_output, line_offset) = state.shells.read_with_file(id)?;
            let (content, full_output, total_lines) = output::finish_background(
                text,
                full_output.as_deref(),
                &state.output_dir,
                line_offset,
            );
            let mut out = finish(Ok(content));
            // A transcript removed at exit has nothing left to show.
            if let Some(path) = full_output.filter(|path| path.is_file()) {
                out.full_output = Some(path);
                out.total_lines = Some(total_lines);
            }
            Ok(out)
        }) {
            Ok(out) => out,
            Err(e) => finish(Err(e)),
        };
    }
    let result = if input.get("__invalid_json").is_some() {
        Err(invalid_json())
    } else {
        match name {
            "bash" => return bash(input, cwd, state, cancel, on_output).await,
            "kill_shell" => str_arg(input, "shell_id").and_then(|id| state.shells.kill(id)),
            "read" => return read(input, cwd, state),
            "write" => write(input, cwd, state),
            "edit" => edit(input, cwd, state),
            "glob" => glob(input, cwd, cancel),
            "grep" => grep(input, cwd, cancel),
            "todo_write" => todo_write(input, state),
            crate::skills::TOOL => crate::skills::run(input, cwd),
            _ => Err(anyhow!("unknown tool '{name}'")),
        }
    };
    match result {
        Ok(out) => finish(Ok(out)),
        Err(e) => finish(Err(e)),
    }
}

/// Runs a [`parallel_safe`] tool without touching [`ToolState`], so it can run
/// on any thread alongside others. For a successful read, also returns the
/// path to pass to [`ToolState::mark_read`].
pub fn execute_parallel(name: &str, input: &Value, cwd: &Path) -> (ToolOutput, Option<PathBuf>) {
    execute_parallel_cancel(name, input, cwd, &CancellationToken::new())
}

// Dropping a spawn_blocking handle does not stop a running filesystem walk.
pub(crate) fn execute_parallel_cancel(
    name: &str,
    input: &Value,
    cwd: &Path,
    cancel: &CancellationToken,
) -> (ToolOutput, Option<PathBuf>) {
    if cancel.is_cancelled() {
        return (ToolOutput::error("Cancelled by user.".into()), None);
    }
    let result = if input.get("__invalid_json").is_some() {
        Err(invalid_json())
    } else {
        match name {
            "read" => return read_file(input, cwd),
            "glob" => glob(input, cwd, cancel),
            "grep" => grep(input, cwd, cancel),
            crate::skills::TOOL => crate::skills::run(input, cwd),
            _ => Err(anyhow!("'{name}' cannot run in parallel")),
        }
    };
    (finish(result), None)
}

fn invalid_json() -> anyhow::Error {
    anyhow!("tool input was not valid JSON (possibly truncated); retry the call")
}

pub(crate) fn finish(result: Result<String>) -> ToolOutput {
    match result {
        Ok(content) => ToolOutput {
            content: cap(content),
            is_error: false,
            images: Vec::new(),
            full_output: None,
            total_lines: None,
        },
        Err(e) => ToolOutput {
            content: cap(format!("Error: {e:#}")),
            is_error: true,
            images: Vec::new(),
            full_output: None,
            total_lines: None,
        },
    }
}

async fn bash(
    input: &Value,
    cwd: &Path,
    state: &mut ToolState,
    cancel: &CancellationToken,
    on_output: &mut (dyn FnMut(&str) + Send),
) -> ToolOutput {
    let command = match str_arg(input, "command") {
        Ok(command) => command,
        Err(e) => return finish(Err(e)),
    };
    if input["run_in_background"].as_bool() == Some(true) {
        return match state.shells.start_described_in(
            command,
            input["description"].as_str().unwrap_or(""),
            cwd,
            Some(&state.output_dir),
        ) {
            Ok(id) => finish(Ok(format!(
                "Started background shell {id}. You will be notified when it exits; read its output sooner with bash_output, stop it with kill_shell."
            ))),
            Err(e) => finish(Err(e)),
        };
    }
    let timeout = input["timeout_secs"].as_u64().unwrap_or(120).clamp(1, 600);
    let path = output::output_file(&state.output_dir).ok();
    let result = crate::shell::run_to_file(
        command,
        cwd,
        Duration::from_secs(timeout),
        cancel,
        on_output,
        path.as_deref(),
    )
    .await;
    match result {
        Ok((text, capture, saved)) => {
            let total_lines = capture.total_lines();
            // Full-output metadata only when the model got a trimmed view and
            // the transcript was kept: short results have nothing more to show.
            if let Some(path) = saved {
                let mut out = finish(Ok(output::finish_foreground(text, Some(capture), &path)));
                if path.is_file() {
                    out.full_output = Some(path);
                    out.total_lines = Some(total_lines);
                }
                out
            } else {
                let trimmed = capture.needs_trim();
                let mut out = finish(Ok(if trimmed { capture.text() } else { text }));
                if trimmed {
                    out.total_lines = Some(total_lines);
                }
                out
            }
        }
        Err(e) => {
            if let Some(path) = path {
                let _ = std::fs::remove_file(path);
            }
            finish(Err(e))
        }
    }
}

fn read(input: &Value, cwd: &Path, state: &mut ToolState) -> ToolOutput {
    let (out, path) = read_file(input, cwd);
    if let Some(path) = path {
        state.read_files.insert(path);
    }
    out
}

/// A read's output, and the path read when it worked. An image file comes
/// back as an image for the model (see [`crate::image`]).
fn read_file(input: &Value, cwd: &Path) -> (ToolOutput, Option<PathBuf>) {
    let path = match str_arg(input, "path") {
        Ok(p) => resolve(cwd, p),
        Err(e) => return (finish(Err(e)), None),
    };
    if crate::image::is_image_path(&path) {
        return match crate::image::load(&path) {
            Ok(image) => {
                let content = format!(
                    "Image {} ({}, {}), attached below.",
                    path.display(),
                    image.media_type(),
                    image.size_label()
                );
                let mut out = finish(Ok(content));
                out.images.push(image);
                (out, Some(path))
            }
            Err(e) => (finish(Err(e)), None),
        };
    }
    match read_text(input, &path) {
        Ok(text) => (finish(Ok(text)), Some(path)),
        Err(e) => (finish(Err(e)), None),
    }
}

fn read_text(input: &Value, path: &Path) -> Result<String> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    if bytes.iter().take(8000).any(|&b| b == 0) {
        bail!("{} looks like a binary file", path.display());
    }
    let text = String::from_utf8_lossy(&bytes);
    let offset = input["offset"].as_u64().unwrap_or(1).max(1) as usize;
    let limit = input["limit"]
        .as_u64()
        .map_or(DEFAULT_READ_LINES, |l| l as usize);
    let total = text.lines().count();
    let mut out = String::new();
    for (i, line) in text.lines().enumerate().skip(offset - 1).take(limit) {
        out.push_str(&format!(
            "{:>6}\t{}\n",
            i + 1,
            truncate(line, MAX_LINE_CHARS)
        ));
    }
    if total == 0 {
        out = "(empty file)".into();
    } else if (offset - 1).saturating_add(limit) < total {
        out.push_str(&format!("… [{total} lines total; use offset to read more]"));
    }
    Ok(out)
}

fn write(input: &Value, cwd: &Path, state: &mut ToolState) -> Result<String> {
    let path = resolve(cwd, str_arg(input, "path")?);
    let content = str_arg(input, "content")?;
    if path.exists() && !state.read_files.contains(&path) {
        bail!("{} exists; read it before overwriting", path.display());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, content)?;
    state.read_files.insert(path.clone());
    Ok(format!(
        "Wrote {} lines to {}",
        content.lines().count(),
        path.display()
    ))
}

fn edit(input: &Value, cwd: &Path, state: &mut ToolState) -> Result<String> {
    let path = resolve(cwd, str_arg(input, "path")?);
    let old = str_arg(input, "old_string")?;
    let new = str_arg(input, "new_string")?;
    let all = input["replace_all"].as_bool().unwrap_or(false);
    if old == new {
        bail!("old_string and new_string are identical");
    }
    // An empty old_string creates the file, like ZCode: no read is needed when
    // there is nothing there yet.
    let creating = old.is_empty() && !path.exists();
    if !creating && !state.read_files.contains(&path) {
        bail!("read {} before editing it", path.display());
    }
    let text = if creating {
        String::new()
    } else {
        std::fs::read_to_string(&path)?
    };
    let (updated, count) =
        apply_edit(&text, old, new, all).map_err(|e| anyhow!("{e} in {}", path.display()))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, updated)?;
    state.read_files.insert(path.clone());
    if old.is_empty() {
        return Ok(format!("Wrote {}", path.display()));
    }
    Ok(format!(
        "Edited {} ({count} replacement{})",
        path.display(),
        if count == 1 { "" } else { "s" }
    ))
}

/// Applies an `edit` call to a file's text and returns the new text with the
/// number of replacements. Mirrors ZCode: line endings are compared as `\n`
/// (`read` shows CRLF lines without the `\r`, so the model sends `\n`) and the
/// result keeps the file's dominant line ending; an empty `old_string` only
/// fills an empty file.
pub(crate) fn apply_edit(text: &str, old: &str, new: &str, all: bool) -> Result<(String, usize)> {
    let crlf = uses_crlf(text);
    let lf = |s: &str| s.replace("\r\n", "\n");
    let (text, old, new) = (lf(text), lf(old), lf(new));
    let (updated, count) = if old.is_empty() {
        if !text.trim().is_empty() {
            bail!(
                "old_string is empty but the file is not: cannot create a file that already has content"
            );
        }
        (new, 1)
    } else {
        match (text.matches(old.as_str()).count(), all) {
            (0, _) => bail!("old_string not found"),
            (n @ 1, _) | (n, true) => (text.replace(old.as_str(), &new), n),
            (n, false) => bail!(
                "old_string appears {n} times; add surrounding context to make it unique or set replace_all"
            ),
        }
    };
    let updated = if crlf {
        updated.replace('\n', "\r\n")
    } else {
        updated
    };
    Ok((updated, count))
}

/// Whether most of the text's line breaks are `\r\n`.
fn uses_crlf(text: &str) -> bool {
    let crlf = text.matches("\r\n").count();
    crlf > text.matches('\n').count() - crlf
}

/// The project's files, relative to `root` and sorted, respecting
/// .gitignore as glob does; at most `limit`, and whether more were left out.
pub fn project_files(root: &Path, limit: usize) -> (Vec<PathBuf>, bool) {
    let mut files = Vec::new();
    let mut more = false;
    for entry in walker(root).flatten() {
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        if files.len() == limit {
            more = true;
            break;
        }
        if let Ok(rel) = entry.path().strip_prefix(root) {
            files.push(rel.to_path_buf());
        }
    }
    files.sort();
    (files, more)
}

fn walker(root: &Path) -> ignore::Walk {
    ignore::WalkBuilder::new(root)
        .hidden(false)
        .filter_entry(|e| e.file_name() != ".git")
        .build()
}

fn glob(input: &Value, cwd: &Path, cancel: &CancellationToken) -> Result<String> {
    let pattern = str_arg(input, "pattern")?;
    let root = input["path"]
        .as_str()
        .map_or(cwd.to_path_buf(), |p| resolve(cwd, p));
    let matcher = globset::Glob::new(pattern)?.compile_matcher();
    let mut hits: Vec<(SystemTime, PathBuf)> = walker(&root)
        .take_while(|_| !cancel.is_cancelled())
        .flatten()
        .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
        .filter(|e| {
            let rel = e.path().strip_prefix(&root).unwrap_or(e.path());
            matcher.is_match(rel)
        })
        .map(|e| {
            let mtime = e.metadata().ok().and_then(|m| m.modified().ok());
            (mtime.unwrap_or(SystemTime::UNIX_EPOCH), e.into_path())
        })
        .collect();
    if cancel.is_cancelled() {
        bail!("Cancelled by user.");
    }
    if hits.is_empty() {
        return Ok("No files found".into());
    }
    hits.sort_by_key(|(mtime, _)| std::cmp::Reverse(*mtime));
    let total = hits.len();
    let mut out: Vec<String> = hits
        .into_iter()
        .take(200)
        .map(|(_, p)| p.display().to_string())
        .collect();
    if total > 200 {
        out.push(format!("… [{total} files total, showing 200]"));
    }
    Ok(out.join("\n"))
}

fn grep(input: &Value, cwd: &Path, cancel: &CancellationToken) -> Result<String> {
    let pattern = str_arg(input, "pattern")?;
    let root = input["path"]
        .as_str()
        .map_or(cwd.to_path_buf(), |p| resolve(cwd, p));
    let re = regex::RegexBuilder::new(pattern)
        .case_insensitive(input["case_insensitive"].as_bool().unwrap_or(false))
        .build()?;
    let filter = match input["glob"].as_str() {
        Some(g) => Some(globset::Glob::new(g)?.compile_matcher()),
        None => None,
    };
    let content_mode = input["output_mode"].as_str() == Some("content");
    let mut out = Vec::new();
    let mut files = 0;
    for entry in walker(&root).flatten() {
        if cancel.is_cancelled() {
            bail!("Cancelled by user.");
        }
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let path = entry.path();
        if let Some(m) = &filter
            && !m.is_match(path.file_name().unwrap_or_default())
            && !m.is_match(path)
        {
            continue;
        }
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        if bytes.iter().take(8000).any(|&b| b == 0) {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        let mut matched = false;
        for (i, line) in text.lines().enumerate() {
            if i % 256 == 0 && cancel.is_cancelled() {
                bail!("Cancelled by user.");
            }
            if re.is_match(line) {
                matched = true;
                if !content_mode {
                    break;
                }
                out.push(format!(
                    "{}:{}:{}",
                    path.display(),
                    i + 1,
                    truncate(line, 300)
                ));
            }
        }
        if matched {
            files += 1;
            if !content_mode {
                out.push(path.display().to_string());
            }
        }
        if out.len() >= 500 {
            out.push("… [results truncated at 500]".into());
            break;
        }
    }
    if files == 0 {
        return Ok("No matches found".into());
    }
    Ok(out.join("\n"))
}

fn todo_write(input: &Value, state: &mut ToolState) -> Result<String> {
    let todos: Vec<Todo> = serde_json::from_value(input["todos"].clone())
        .context("todos must be an array of {content, status}")?;
    state.todos = todos;
    let list: Vec<String> = state
        .todos
        .iter()
        .map(|t| {
            let mark = match t.status.as_str() {
                "completed" => "[x]",
                "in_progress" => "[~]",
                _ => "[ ]",
            };
            format!("{mark} {}", t.content)
        })
        .collect();
    Ok(format!("Todo list updated:\n{}", list.join("\n")))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn run(name: &str, input: Value, cwd: &Path, state: &mut ToolState) -> ToolOutput {
        execute(
            name,
            &input,
            cwd,
            state,
            &CancellationToken::new(),
            &mut |_| {},
        )
        .await
    }

    #[test]
    fn project_files_respect_gitignore_and_the_limit() {
        let dir = std::env::temp_dir().join(format!("agentex-pf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("target")).unwrap();
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join(".gitignore"), "target/\n").unwrap();
        std::fs::write(dir.join("src/main.rs"), "").unwrap();
        std::fs::write(dir.join("b.md"), "").unwrap();
        std::fs::write(dir.join("target/x"), "").unwrap();
        std::fs::write(dir.join(".git/HEAD"), "").unwrap();
        let (files, more) = project_files(&dir, 10);
        assert_eq!(
            files,
            [
                PathBuf::from(".gitignore"),
                PathBuf::from("b.md"),
                PathBuf::from("src/main.rs")
            ]
        );
        assert!(!more);
        let (files, more) = project_files(&dir, 2);
        assert!(files.len() == 2 && more);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn summaries_show_project_paths_relative() {
        let cwd = Path::new("/work/proj");
        let row = |name: &str, input: Value| summarize_in(name, &input, cwd);
        assert_eq!(
            row("read", json!({ "path": "/work/proj/src/a.rs" })),
            "src/a.rs"
        );
        assert_eq!(row("edit", json!({ "path": "/work/proj" })), ".");
        assert_eq!(row("write", json!({ "path": "notes.md" })), "notes.md");
        // Outside the project, and a mere name prefix, stay absolute.
        assert_eq!(row("read", json!({ "path": "/etc/hosts" })), "/etc/hosts");
        assert_eq!(
            row("read", json!({ "path": "/work/project2/x" })),
            "/work/project2/x"
        );
        assert_eq!(
            row(
                "grep",
                json!({ "pattern": "fn main", "path": "/work/proj/src" })
            ),
            "fn main in src"
        );
        // Other tools are untouched.
        assert_eq!(
            row("bash", json!({ "command": "ls /work/proj" })),
            "ls /work/proj"
        );
    }

    #[test]
    fn display_path_sees_through_a_symlinked_cwd() {
        let base = std::env::temp_dir().join(format!("agentex-disp-{}", std::process::id()));
        let real = base.join("real");
        std::fs::create_dir_all(&real).unwrap();
        let link = base.join("link");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let real = real.canonicalize().unwrap();
        let shown = display_path(&link, &real.join("a.py").to_string_lossy());
        std::fs::remove_dir_all(&base).unwrap();
        assert_eq!(shown, "a.py");
    }

    #[tokio::test]
    async fn long_bash_output_is_trimmed_and_saved_completely() {
        let dir = std::env::temp_dir().join(format!("agentex-bash-trim-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut state = ToolState::for_test();
        state.output_dir = dir.join("output");
        let script = "for i in $(seq 1 200); do echo \"line $i\"; done; echo 'ERROR: final failure' >&2; exit 1";
        let o = run("bash", json!({"command": script}), &dir, &mut state).await;
        assert!(!o.is_error, "{}", o.content);
        assert!(o.content.contains("ERROR: final failure"));
        assert!(o.content.contains("bash output trimmed"), "{}", o.content);
        assert!(o.content.contains("line 199"));
        let full = o
            .content
            .split("Full output: ")
            .nth(1)
            .unwrap()
            .split(". Use read")
            .next()
            .unwrap();
        let text = std::fs::read_to_string(full).unwrap();
        assert!(text.contains("line 1\n"));
        assert!(text.contains("ERROR: final failure"));
        assert!(text.ends_with("[exit code 1]"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn background_bash_output_uses_the_complete_transcript() {
        let dir = std::env::temp_dir().join(format!("agentex-bg-trim-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut state = ToolState::for_test();
        state.output_dir = dir.join("output");
        let started = run(
            "bash",
            json!({"command": "for i in $(seq 1 200); do echo \"line $i\"; done; echo 'ERROR: end' >&2; exit 1", "run_in_background": true}),
            &dir,
            &mut state,
        )
        .await;
        assert!(!started.is_error, "{}", started.content);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let id = started
            .content
            .split_whitespace()
            .nth(3)
            .unwrap()
            .trim_end_matches('.');
        let mut output = String::new();
        for _ in 0..200 {
            let o = run("bash_output", json!({"shell_id": id}), &dir, &mut state).await;
            if o.is_error {
                break;
            }
            output.push_str(&o.content);
            if output.contains("[exit code 1]")
                || output.contains("[shell_") && output.contains("failed")
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        // The process may have ended after an earlier read; the first long
        // chunk's pointer must still name the full transcript.
        assert!(output.contains("bash output trimmed"), "{output}");
        assert!(output.contains("ERROR: end"));
        let full = output
            .split("Full output: ")
            .nth(1)
            .unwrap()
            .split(". Use read")
            .next()
            .unwrap();
        let text = std::fs::read_to_string(full).unwrap();
        assert!(text.contains("line 1\n"));
        assert!(text.contains("ERROR: end"));
        assert!(text.contains("[exit code 1]"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn bash_still_reports_tail_when_the_output_file_cannot_be_created() {
        let dir = ToolState::for_test().output_dir;
        std::fs::create_dir_all(&dir).unwrap();
        // A regular file where the output directory belongs makes creation fail.
        std::fs::write(dir.join("output"), "not a directory").unwrap();
        let mut state = ToolState::for_test();
        state.output_dir = dir.join("output");
        let o = run(
            "bash",
            json!({"command": "for i in $(seq 1 200); do echo \"line $i\"; done; echo END"}),
            &dir,
            &mut state,
        )
        .await;
        assert!(!o.is_error, "{}", o.content);
        assert!(o.content.contains("END"), "{}", o.content);
        assert!(o.content.contains("omitted"), "{}", o.content);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn error_results_are_capped() {
        let o = finish(Err(anyhow!("{}", "e".repeat(MAX_OUTPUT_CHARS * 2))));
        assert!(o.is_error);
        assert!(o.content.chars().count() < MAX_OUTPUT_CHARS + 100);
        assert!(o.content.ends_with("[output truncated]"));
    }

    #[tokio::test]
    async fn read_with_huge_offset_and_limit_does_not_overflow() {
        let dir = std::env::temp_dir().join(format!("agentex-read-huge-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("f.txt"), "a\nb\n").unwrap();
        let o = run(
            "read",
            serde_json::json!({ "path": "f.txt", "offset": 2, "limit": u64::MAX }),
            &dir,
            &mut ToolState::for_test(),
        )
        .await;
        assert!(!o.is_error, "{}", o.content);
        assert!(o.content.contains("\tb"), "{}", o.content);
    }

    #[test]
    fn empty_old_string_only_fills_an_empty_file() {
        let e = apply_edit("ab", "", "X", true).unwrap_err();
        assert!(e.to_string().contains("not"), "{e}");
        assert_eq!(apply_edit("", "", "new\n", false).unwrap().0, "new\n");
        assert_eq!(apply_edit(" \n", "", "new", false).unwrap().0, "new");
    }

    #[test]
    fn multi_line_edits_match_crlf_files_and_keep_crlf() {
        let (out, n) = apply_edit("a\r\nb\r\nc\r\n", "a\nb", "x\ny", false).unwrap();
        assert_eq!((out.as_str(), n), ("x\r\ny\r\nc\r\n", 1));
        // LF files stay LF.
        assert_eq!(
            apply_edit("a\nb\n", "a\nb", "x\ny", false).unwrap().0,
            "x\ny\n"
        );
    }

    #[tokio::test]
    async fn edit_with_empty_old_string_creates_a_new_file() {
        let dir = std::env::temp_dir().join(format!("agentex-create-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let _ = std::fs::remove_file(dir.join("n/new.txt"));
        let mut st = ToolState::for_test();
        let o = run(
            "edit",
            json!({"path":"n/new.txt","old_string":"","new_string":"hi\n"}),
            &dir,
            &mut st,
        )
        .await;
        assert!(!o.is_error, "{}", o.content);
        assert_eq!(
            std::fs::read_to_string(dir.join("n/new.txt")).unwrap(),
            "hi\n"
        );
        // Now it has content: an empty old_string is refused and the file kept.
        let o = run(
            "edit",
            json!({"path":"n/new.txt","old_string":"","new_string":"X","replace_all":true}),
            &dir,
            &mut st,
        )
        .await;
        assert!(o.is_error);
        assert_eq!(
            std::fs::read_to_string(dir.join("n/new.txt")).unwrap(),
            "hi\n"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn edit_requires_read_and_unique_match() {
        let dir = std::env::temp_dir().join(format!("agentex-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "foo\nbar\nfoo\n").unwrap();
        let mut st = ToolState::for_test();

        let o = run(
            "edit",
            json!({"path":"a.txt","old_string":"bar","new_string":"baz"}),
            &dir,
            &mut st,
        )
        .await;
        assert!(o.is_error && o.content.contains("read"));
        let o = run(
            "write",
            json!({"path":"a.txt","content":"x"}),
            &dir,
            &mut st,
        )
        .await;
        assert!(o.is_error);

        run("read", json!({"path":"a.txt"}), &dir, &mut st).await;
        let o = run(
            "edit",
            json!({"path":"a.txt","old_string":"foo","new_string":"x"}),
            &dir,
            &mut st,
        )
        .await;
        assert!(o.is_error && o.content.contains("2 times"));
        let o = run(
            "edit",
            json!({"path":"a.txt","old_string":"bar","new_string":"baz"}),
            &dir,
            &mut st,
        )
        .await;
        assert!(!o.is_error, "{}", o.content);
        let o = run(
            "edit",
            json!({"path":"a.txt","old_string":"foo","new_string":"q","replace_all":true}),
            &dir,
            &mut st,
        )
        .await;
        assert!(!o.is_error);
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).unwrap(),
            "q\nbaz\nq\n"
        );

        let o = run(
            "grep",
            json!({"pattern":"ba.","output_mode":"content"}),
            &dir,
            &mut st,
        )
        .await;
        assert!(o.content.contains("a.txt:2:baz"), "{}", o.content);
        let o = run(
            "bash",
            json!({"command":"echo out; echo err >&2; exit 3"}),
            &dir,
            &mut st,
        )
        .await;
        assert!(
            o.content.contains("out")
                && o.content.contains("err")
                && o.content.contains("exit code 3")
        );
        let o = run("read", json!({"__invalid_json":"{"}), &dir, &mut st).await;
        assert!(o.is_error);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
