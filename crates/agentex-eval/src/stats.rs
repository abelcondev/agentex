//! What a run's saved session says: tokens, subagents, the answer.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use agentex_core::Session;
use agentex_core::message::{Block, Role};
use anyhow::{Context, Result};

#[derive(Debug, Default, Clone, PartialEq)]
pub struct SessionStats {
    pub session_id: String,
    pub provider: String,
    pub model: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    /// `agent` tool calls in the main history (both engines map their
    /// subagent tool to that name). A subagent's usage is already in the
    /// main session's usage.
    pub subagents: u64,
    pub tool_calls: u64,
    /// `bash` calls that run `sqlite3`: how much the session used the
    /// coordination board (issue #228).
    pub board_calls: u64,
    /// `wait_sessions` calls.
    pub wait_calls: u64,
    /// Every text the main agent wrote, in order.
    pub answer: String,
}

impl SessionStats {
    pub fn cache_hit_rate(&self) -> Option<f64> {
        let total = self.input_tokens + self.cache_read_tokens;
        (total > 0).then(|| self.cache_read_tokens as f64 / total as f64)
    }
}

pub fn stats(session: &Session) -> SessionStats {
    let mut s = SessionStats {
        session_id: session.id.clone(),
        provider: session.provider.clone(),
        model: session.model.clone(),
        input_tokens: session.usage.input_tokens,
        output_tokens: session.usage.output_tokens,
        cache_read_tokens: session.usage.cache_read_tokens,
        ..Default::default()
    };
    let mut texts = Vec::new();
    for m in &session.history {
        for b in &m.content {
            match b {
                Block::ToolUse { name, input, .. } => {
                    s.tool_calls += 1;
                    if name == agentex_core::tools::AGENT_TOOL {
                        s.subagents += 1;
                    }
                    if name == "wait_sessions" {
                        s.wait_calls += 1;
                    }
                    if name.eq_ignore_ascii_case("bash")
                        && input
                            .get("command")
                            .and_then(|c| c.as_str())
                            .is_some_and(|c| c.contains("sqlite3"))
                    {
                        s.board_calls += 1;
                    }
                }
                Block::Text { text } if m.role == Role::Assistant => texts.push(text.as_str()),
                _ => {}
            }
        }
    }
    s.answer = texts.join("\n\n");
    s
}

/// Ids of the sessions saved under `data_dir`.
pub fn session_ids(data_dir: &Path) -> HashSet<String> {
    session_files(data_dir)
        .into_iter()
        .filter_map(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
        .collect()
}

fn session_files(data_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(data_dir.join("sessions")) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .collect()
}

/// Every session saved under `data_dir` since `before`, oldest first.
pub fn new_sessions(data_dir: &Path, before: &HashSet<String>) -> Result<Vec<(PathBuf, Session)>> {
    let mut out = Vec::new();
    for path in session_files(data_dir) {
        let id = path.file_stem().unwrap().to_string_lossy().into_owned();
        if before.contains(&id) {
            continue;
        }
        let text = std::fs::read_to_string(&path)?;
        let session: Session =
            serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        out.push((path, session));
    }
    out.sort_by_key(|(_, s)| s.created_at);
    Ok(out)
}

/// The text of a session's first prompt: its first user message's visible
/// text.
pub fn first_prompt(session: &Session) -> String {
    session
        .history
        .iter()
        .find(|m| m.role == Role::User)
        .map(|m| {
            m.content
                .iter()
                .filter_map(|b| match b {
                    Block::Text { text } if !agentex_core::session::is_hidden(text) => {
                        Some(text.as_str())
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

/// The session the run made: new since `before`, in `cwd`, the earliest
/// one if there are several (a /new or a fork would make more).
pub fn find_run_session(
    data_dir: &Path,
    before: &HashSet<String>,
    cwd: &Path,
) -> Result<Option<(PathBuf, Session)>> {
    let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    let mut found: Option<(PathBuf, Session)> = None;
    for path in session_files(data_dir) {
        let id = path.file_stem().unwrap().to_string_lossy().into_owned();
        if before.contains(&id) {
            continue;
        }
        let text = std::fs::read_to_string(&path)?;
        let session: Session =
            serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        let same = session.cwd.canonicalize().unwrap_or(session.cwd.clone()) == cwd;
        if same
            && found
                .as_ref()
                .is_none_or(|(_, f)| session.created_at < f.created_at)
        {
            found = Some((path, session));
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_subagents_tools_and_answer() {
        let json = serde_json::json!({
            "id": "s1", "cwd": "/tmp", "provider": "deepseek", "model": "deepseek-flash",
            "mode": "bypass", "created_at": 1, "updated_at": 2,
            "usage": {"input_tokens": 100, "output_tokens": 20, "cache_read_tokens": 300},
            "history": [
                {"role": "user", "content": [{"type": "text", "text": "do it"}]},
                {"role": "assistant", "content": [
                    {"type": "text", "text": "Looking."},
                    {"type": "tool_use", "id": "a", "name": "agent", "input": {}},
                    {"type": "tool_use", "id": "b", "name": "agent", "input": {}},
                    {"type": "tool_use", "id": "c", "name": "bash", "input": {}},
                    {"type": "tool_use", "id": "d", "name": "bash", "input": {"command": "sqlite3 -cmd '.timeout 5000' b.db .tables"}}
                ]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "a", "content": "x"}]},
                {"role": "assistant", "content": [{"type": "text", "text": "It is child_mode."}]}
            ]
        });
        let session: Session = serde_json::from_value(json).unwrap();
        let s = stats(&session);
        assert_eq!(s.subagents, 2);
        assert_eq!(s.tool_calls, 4);
        assert_eq!(s.board_calls, 1);
        assert_eq!(s.answer, "Looking.\n\nIt is child_mode.");
        assert_eq!(s.cache_hit_rate(), Some(0.75));
        assert_eq!(s.model, "deepseek-flash");
    }
}
