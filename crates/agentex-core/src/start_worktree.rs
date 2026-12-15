//! The start_worktree tool, offered only in a project's local chat (see
//! [`crate::agent::Agent::local_read_only`]): it hands a GitHub issue to a
//! worktree chat, as the Issues pane's "Work on it in a worktree" does, with
//! the prompt the local chat wrote. The UI makes the worktree and starts its
//! chat (or finds the issue's worktree, if it has one), and answers with
//! where it is ([`Started`]). Fire and forget: the local chat neither
//! messages nor watches that chat afterwards; the user talks to it.

use std::path::PathBuf;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::provider::ToolSpec;

pub const TOOL: &str = "start_worktree";

/// What the tool is asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    /// The GitHub issue's number.
    pub issue: u64,
    /// The worktree chat's first prompt.
    pub prompt: String,
}

/// The worktree chat the call started, or found.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Started {
    pub issue: u64,
    /// The issue's title, when it was read.
    #[serde(default)]
    pub title: String,
    /// The worktree's branch.
    pub branch: String,
    /// The worktree's folder.
    pub path: PathBuf,
    /// The id of its chat (its session).
    pub session_id: String,
    /// The issue already had a worktree: it was not made again, and the
    /// prompt was not sent.
    pub existing: bool,
}

pub fn spec() -> ToolSpec {
    ToolSpec {
        name: TOOL.into(),
        description: "\
Hand a GitHub issue to its own worktree chat: agentex makes a git worktree for the issue on a new branch and starts a chat there whose agent works on it, with `prompt` as its first message. Use it when the user asks to work on, implement or fix an issue (\"work on #12\"): this chat only reads, so the work is done there. When a change has no issue, propose filing one; once the user agrees, file it with `gh issue create` and hand it off here. Never make the worktree or branch yourself.

- `prompt` is all that agent gets; it doesn't see this conversation. Start with what to do and the issue's number, then add what was settled here that the issue doesn't say (decisions, constraints, findings). It can read the issue itself with `gh issue view`.
- One agent per worktree: if the issue already has one, it is returned instead and the prompt isn't sent.
- Fire and forget: you can't message or watch that chat afterwards; the user talks to it from now on. Don't wait for it or report on its work. To correct or add to the task later, comment on its issue (`gh issue comment`): agentex ends the prompt with a line telling that agent to re-read the issue's comments before each commit and before opening the PR.
- The user stays in this chat. Once the call succeeds, tell them in one short sentence that you handed the issue off (its number and the worktree's branch), and that the card here opens that chat; then end your turn.
- The user asking for the work is the go-ahead; don't ask for confirmation first."
            .into(),
        schema: json!({
            "type": "object",
            "properties": {
                "issue": { "type": "integer", "minimum": 1, "description": "The GitHub issue's number" },
                "prompt": { "type": "string", "description": "The first message of the worktree chat's agent" }
            },
            "required": ["issue", "prompt"],
            "additionalProperties": false
        }),
    }
}

/// Reads a call's input. The issue may come as a number or as text
/// (`"12"`, `"#12"`).
pub fn parse(input: &Value) -> Result<Request> {
    let issue = match &input["issue"] {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().trim_start_matches('#').parse().ok(),
        _ => None,
    };
    let Some(issue) = issue.filter(|n| *n > 0) else {
        bail!("'issue' must be the issue's number, like 12");
    };
    let prompt = input["prompt"].as_str().unwrap_or("").trim().to_string();
    if prompt.is_empty() {
        bail!("'prompt' is empty: write the worktree agent's first message");
    }
    Ok(Request { issue, prompt })
}

/// The line that closes the first prompt of a worktree chat started from
/// issue `issue`: corrections reach it as the issue's comments (the local
/// chat posts them; there is no messaging between chats), so it re-reads
/// them before committing and before opening the PR.
pub fn corrections_line(issue: u64) -> String {
    format!(
        "Before each commit and before opening the PR, run `gh issue view {issue} --comments`: \
         a comment that corrects the issue overrides its body."
    )
}

/// `prompt` ending with [`corrections_line`], added once: the first prompt
/// of issue `issue`'s worktree chat, however it was started.
pub fn with_corrections(issue: u64, prompt: &str) -> String {
    let line = corrections_line(issue);
    let prompt = prompt.trim_end();
    if prompt.ends_with(&line) {
        prompt.to_string()
    } else if prompt.is_empty() {
        line
    } else {
        format!("{prompt}\n\n{line}")
    }
}

/// A call's one-line summary: the issue.
pub fn summarize(input: &Value) -> String {
    match parse(input) {
        Ok(r) => format!("#{}", r.issue),
        Err(_) => String::new(),
    }
}

/// The call's result, for the model and the UI's card: [`Started`] as JSON,
/// with a note for the model.
pub fn result_text(started: &Started) -> String {
    let note = if started.existing {
        "The issue already had this worktree chat; nothing new was started and the prompt was not sent. Tell the user in one short sentence that the issue is already being worked on in that worktree, which the card here opens; then end your turn."
    } else {
        "The worktree chat started with the prompt. Tell the user in one short sentence that you handed the issue off to it (number and branch), and that the card here opens it; they talk to it from now on and you don't follow up on it. Then end your turn."
    };
    let mut v = serde_json::to_value(started).unwrap_or_default();
    v["note"] = json!(note);
    serde_json::to_string_pretty(&v).unwrap_or_default()
}

/// The [`Started`] of a successful call's result ([`result_text`]).
pub fn parse_result(content: &str) -> Option<Started> {
    serde_json::from_str(content.trim()).ok()
}

/// What the model is told when it calls the tool outside the local chat.
pub const NOT_LOCAL: &str =
    "start_worktree only runs in the project's local chat; this chat can do the work itself.";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_issue_as_a_number_or_text() {
        let r = parse(&json!({ "issue": 12, "prompt": " Fix it " })).unwrap();
        assert_eq!(
            r,
            Request {
                issue: 12,
                prompt: "Fix it".into()
            }
        );
        assert_eq!(
            parse(&json!({ "issue": "#7", "prompt": "x" }))
                .unwrap()
                .issue,
            7
        );
        assert!(parse(&json!({ "issue": 0, "prompt": "x" })).is_err());
        assert!(parse(&json!({ "issue": "abc", "prompt": "x" })).is_err());
        assert!(parse(&json!({ "issue": 3, "prompt": "  " })).is_err());
        assert_eq!(summarize(&json!({ "issue": 3, "prompt": "x" })), "#3");
    }

    #[test]
    fn the_prompt_ends_with_the_corrections_line_once() {
        let line = corrections_line(12);
        assert!(line.contains("`gh issue view 12 --comments`"), "{line}");
        let p = with_corrections(12, "Fix the login bug (#12)\n");
        assert_eq!(p, format!("Fix the login bug (#12)\n\n{line}"));
        assert_eq!(with_corrections(12, &p), p);
        assert_eq!(with_corrections(12, ""), line);
    }

    #[test]
    fn the_result_reads_back() {
        let s = Started {
            issue: 9,
            title: String::new(),
            branch: "fix-login-9".into(),
            path: "/w/fix-login-9".into(),
            session_id: "abc".into(),
            existing: true,
        };
        let text = result_text(&s);
        assert!(text.contains("already had"));
        assert_eq!(parse_result(&text), Some(s));
        assert_eq!(parse_result("Refused: no"), None);
    }
}
