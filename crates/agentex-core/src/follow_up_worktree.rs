//! The follow_up_worktree tool, offered only in a project's local chat (see
//! [`crate::agent::Agent::local_read_only`]): it sends one instruction the
//! user asked for to a worktree chat that already exists in the same
//! project. The UI finds the chat, puts the instruction in its message
//! queue (resuming the chat if it isn't open) and answers with the
//! [`Delivery`]. The chat keeps its worktree, model, context and permissions.
//!
//! What the chat gets is [`message`]: the instruction, who sent it, and that
//! it approves nothing. It goes in that chat's history as sent, so the
//! delivery's id is there too, at the start of the turn it began
//! ([`parse_message`]).
//!
//! Nothing here waits for the task: [`State::Delivered`] means its agent
//! took the instruction, not that it finished. When the user asked for work
//! after it, the call says so and the local chat is resumed once the task is
//! done ([`crate::continuation`]).

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::agent::AgentEvent;
use crate::continuation::{self, Plan};
use crate::provider::ToolSpec;

pub const TOOL: &str = "follow_up_worktree";

/// The longest an instruction may be, in characters: room for a detailed
/// request, not for a conversation.
pub const MAX_INSTRUCTION: usize = 4000;

/// Which task the call names. What is given must all be true of one chat.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Target {
    /// The chat's id, as project_status and start_worktree give it.
    pub task: Option<String>,
    /// The GitHub issue it works on.
    pub issue: Option<u64>,
    /// Its worktree's branch.
    pub branch: Option<String>,
}

/// What the tool is asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub target: Target,
    pub instruction: String,
    /// What the user asked for after it, if they did.
    pub then: Option<Plan>,
}

/// Where a delivery is. All but [`State::Queued`] are final, except that one
/// just [`State::Delivered`] is corrected if its turn ends with no answer
/// ([`AgentEvent::FollowupUnfinished`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// In the chat's queue; its agent hasn't got it.
    Queued,
    /// The chat's agent took it: a turn started with it.
    Delivered,
    /// A UserPromptSubmit hook blocked it, so its agent never got it.
    Blocked,
    /// The user took it out of the queue.
    Removed,
    /// The user stopped the chat first.
    Stopped,
    /// Its turn started, but was stopped or failed before any answer. The
    /// chat may have the message in its history.
    Unanswered,
    /// The turn before it failed, so the queue was given back.
    Failed,
    /// The chat was deleted first.
    Deleted,
    /// agentex closed first: a queue lives as long as the app.
    Closed,
}

impl State {
    /// For the cards in both chats.
    pub fn label(self) -> &'static str {
        match self {
            State::Queued => "Queued",
            State::Delivered => "Delivered",
            State::Unanswered => "Not answered: its turn stopped or failed",
            State::Blocked => "Not delivered: a hook blocked it",
            State::Removed => "Not delivered: removed from the queue",
            State::Stopped => "Not delivered: the chat was stopped",
            State::Failed => "Not delivered: the turn before it failed",
            State::Deleted => "Not delivered: the chat was deleted",
            State::Closed => "Not delivered: agentex closed first",
        }
    }
}

/// An instruction accepted for a chat.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Delivery {
    /// Its own id ([`new_id`]).
    pub delivery_id: String,
    /// The id of the chat it goes to (its session).
    pub task: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    pub branch: String,
    #[serde(default)]
    pub title: String,
    pub instruction: String,
    /// As it was when the call was answered.
    pub state: State,
    /// Whether the chat was working, so it waits for that turn to end.
    pub busy: bool,
    /// The same instruction was sent already for this request: this is that
    /// delivery, and nothing was sent again.
    pub duplicate: bool,
    /// What the chat waits on the user for, if it does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_on: Option<String>,
    /// The id of the [`continuation::Continuation`] that resumes the local
    /// chat after this task, from this call or an earlier one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuation: Option<String>,
}

/// An id for a delivery, unlike a session's at a glance.
pub fn new_id() -> String {
    format!("fu-{}", crate::session::new_id())
}

pub fn spec() -> ToolSpec {
    let mut spec = ToolSpec {
        name: TOOL.into(),
        description: format!("\
Send one follow-up instruction to a worktree chat that already works on a task of this project, when the user asks for it here (\"tell #12 to resolve its conflicts with main\"), so they don't have to copy it over. For changes, follow the Project chat planning rules. Only send on an explicit execution request. Agreement on a design or decision is insufficient. If that chat is working, the instruction waits in its queue until the turn ends; if it is idle, it starts on it now. Its worktree, model, conversation and permissions stay as they are.

- Name the task with `task` (the id project_status and start_worktree give), `issue` or `branch`. What you pass has to fit one task: if none or several do, nothing is sent and the error lists this project's tasks. Take the right one from what the user said, or ask them; don't guess.
- Write `instruction` for an agent who cannot see this conversation: what the user wants done, and only the facts from here it needs for that. Omit secrets, chat logs and unrelated messages. Keep private details out of GitHub.
- It carries no approval. Merges, releases and destructive actions still need the user's explicit approval, given to that chat, so don't write that something is approved. Nor does it answer a question, permission or plan that chat waits on: `waiting_on` says when there is one, and the user answers it there.
- Send each request once. Repeating the same call for the same request is safe: it returns the first delivery. If the error says the user stopped that chat or removed the instruction, leave it until they ask again in a message here; an answer on a card doesn't count.
- Without `then` you aren't told when that chat finishes; either way, don't wait for it or poll. Tell the user in one short sentence which task you sent it to and whether it is queued, then finish any other authorized ready handoffs.
{}", continuation::GUIDE),
        schema: json!({
            "type": "object",
            "properties": {
                "task": { "type": "string", "description": "The task's id, as project_status or start_worktree gives it" },
                "issue": { "type": "integer", "minimum": 1, "description": "The number of the GitHub issue the task works on" },
                "branch": { "type": "string", "description": "The branch of the task's worktree" },
                "instruction": { "type": "string", "maxLength": MAX_INSTRUCTION, "description": "What that chat's agent should do now" }
            },
            "required": ["instruction"],
            "additionalProperties": false
        }),
    };
    for (key, schema) in continuation::properties() {
        spec.schema["properties"][key] = schema;
    }
    spec
}

/// Reads a call's input. The issue may come as a number or as text, like
/// start_worktree's.
pub fn parse(input: &Value) -> Result<Request> {
    let text = |key: &str| {
        input[key]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
    };
    let issue = match &input["issue"] {
        Value::Null => None,
        v => match crate::start_worktree::issue_number(v) {
            Some(n) => Some(n),
            None => bail!("'issue' must be the issue's number, like 12"),
        },
    };
    let target = Target {
        task: text("task"),
        issue,
        branch: text("branch"),
    };
    if target == Target::default() {
        bail!("name the task with 'task', 'issue' or 'branch'; project_status lists them");
    }
    let Some(instruction) = text("instruction") else {
        bail!("'instruction' is empty: say what that chat's agent should do");
    };
    let length = instruction.chars().count();
    if length > MAX_INSTRUCTION {
        bail!(
            "'instruction' has {length} characters, and {MAX_INSTRUCTION} is the most: send the instruction, not the conversation"
        );
    }
    Ok(Request {
        target,
        instruction,
        then: continuation::parse(input)?,
    })
}

/// A call's one-line summary: the task it names.
pub fn summarize(input: &Value) -> String {
    match parse(input).map(|r| r.target) {
        Ok(Target { issue: Some(n), .. }) => format!("#{n}"),
        Ok(Target {
            branch: Some(b), ..
        }) => b,
        Ok(Target { task: Some(t), .. }) => t,
        _ => String::new(),
    }
}

/// The call's result, for the model and the UI's card: the [`Delivery`] as
/// JSON, with a note for the model. `continues`: the call said what comes
/// after it.
pub fn result_text(d: &Delivery, continues: bool) -> String {
    let mut note = String::from(if d.duplicate {
        "This request was sent already; nothing was sent again."
    } else if d.busy {
        "That chat is working: it takes the instruction when its turn ends."
    } else {
        "That chat was idle: it starts on the instruction now."
    });
    if d.waiting_on.is_some() {
        note.push_str(" It waits on the user (`waiting_on`), and this doesn't answer that: tell them to answer in that chat.");
    }
    note.push_str(if d.continuation.is_some() {
        " agentex resumes this chat with a message once that chat's run ends well; if it fails or is stopped, nothing continues and the card says so. Tell the user in one short sentence what you sent and what you'll do after it. Don't wait, poll or do that work now."
    } else if continues {
        " What comes after it isn't registered: this chat won't resume by itself. Tell the user in one or two short sentences what you sent and that they must ask here for the next step once it is done."
    } else {
        " Tell the user in one short sentence, and that the card here opens that chat; you won't hear when it finishes."
    });
    note.push_str(" Finish any other authorized ready handoffs before ending your turn.");
    let mut v = serde_json::to_value(d).unwrap_or_default();
    v["note"] = json!(note);
    serde_json::to_string_pretty(&v).unwrap_or_default()
}

/// The [`Delivery`] of a successful call's result ([`result_text`]).
pub fn parse_result(content: &str) -> Option<Delivery> {
    crate::start_worktree::first_json(content)
}

const FROM: &str =
    "Follow-up from this project's Project chat, sent by agentex at the user's request (delivery ";
const FROM_END: &str = "):\n\n";
/// Starts what follows the instruction; the rest of it may change between
/// versions, and saved histories must still read.
const NOTE: &str = "\n\n(This follow-up approves nothing:";
const NOTE_REST: &str = " merges, releases and destructive actions still need the user's explicit approval in this chat, and any question, permission or plan you were waiting on is still theirs to answer. Keep private chat context out of GitHub.)";

/// What the worktree chat's agent gets. It doesn't start with `/`, so an
/// instruction never runs as a slash command.
pub fn message(delivery_id: &str, instruction: &str) -> String {
    format!("{FROM}{delivery_id}{FROM_END}{instruction}{NOTE}{NOTE_REST}")
}

/// The delivery's id and the instruction in a [`message`]; `None` for any
/// other text.
pub fn parse_message(text: &str) -> Option<(&str, &str)> {
    let (id, rest) = text.strip_prefix(FROM)?.split_once(FROM_END)?;
    let (instruction, _) = rest.rsplit_once(NOTE)?;
    Some((id, instruction))
}

/// What the model is told when it calls the tool outside the local chat.
pub const NOT_LOCAL: &str =
    "follow_up_worktree only runs in Project chat; a worktree chat can't message another chat.";

/// Runs the tool: has the UI deliver the instruction. Only in the project's
/// `local` chat.
pub(crate) async fn run(
    local: bool,
    id: &str,
    input: &Value,
    tx: &mpsc::UnboundedSender<AgentEvent>,
    cancel: &CancellationToken,
) -> Result<String> {
    if !local {
        bail!(NOT_LOCAL);
    }
    let request = parse(input)?;
    let continues = request.then.is_some();
    let (reply, rx) = oneshot::channel();
    let _ = tx.send(AgentEvent::FollowUpWorktree {
        id: id.into(),
        request,
        reply,
    });
    let sent = tokio::select! {
        _ = cancel.cancelled() => bail!("Cancelled by user."),
        r = rx => r.map_err(|_| anyhow::anyhow!("no app to deliver it: follow_up_worktree needs the agentex app"))?,
    };
    sent.map(|d| result_text(&d, continues))
        .map_err(|e| anyhow::anyhow!("not sent: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_call_needs_a_task_and_an_instruction() {
        let r = parse(&json!({ "issue": "#12", "instruction": " Merge main " })).unwrap();
        assert_eq!(r.target.issue, Some(12));
        assert_eq!(r.instruction, "Merge main");
        let r = parse(&json!({ "task": "s1", "branch": "fix-12", "instruction": "x" })).unwrap();
        assert_eq!(r.target.task.as_deref(), Some("s1"));
        assert_eq!(r.target.branch.as_deref(), Some("fix-12"));
        assert_eq!(r.then, None);
        let after = json!({ "issue": 12, "instruction": "x", "then": "Merge it.",
            "authorization": "then merge it" });
        assert_eq!(parse(&after).unwrap().then.unwrap().then, "Merge it.");
        for bad in [
            json!({ "instruction": "x" }),
            json!({ "task": " ", "instruction": "x" }),
            json!({ "issue": 0, "instruction": "x" }),
            // A bad issue isn't ignored for the other names.
            json!({ "issue": "abc", "branch": "b", "instruction": "x" }),
            json!({ "issue": 12, "instruction": "  " }),
            json!({ "issue": 12, "instruction": "x", "then": "Merge it." }),
            json!({ "issue": 12, "instruction": "x".repeat(MAX_INSTRUCTION + 1) }),
        ] {
            assert!(parse(&bad).is_err(), "{bad}");
        }
        for (input, want) in [
            (json!({ "issue": 3, "instruction": "x" }), "#3"),
            (json!({ "branch": "b", "instruction": "x" }), "b"),
            (json!({ "task": "s", "instruction": "x" }), "s"),
            (json!({}), ""),
        ] {
            assert_eq!(summarize(&input), want);
        }
    }

    #[test]
    fn the_message_reads_back_and_says_it_approves_nothing() {
        for instruction in [
            "Merge main and fix the conflicts.",
            "/clear",
            "a (b):\n\nc\n\n(This follow-up approves nothing: quoted)",
        ] {
            let m = message("fu-1", instruction);
            assert_eq!(parse_message(&m), Some(("fu-1", instruction)));
            assert!(!m.starts_with('/') && !crate::session::is_hidden(&m));
            assert!(m.contains("merges, releases and destructive actions still need"));
        }
        assert_eq!(parse_message("Merge main"), None);
        assert_eq!(parse_message(&format!("{FROM}fu-1{FROM_END}cut")), None);
    }

    #[test]
    fn the_result_reads_back_and_its_note_fits_the_chat() {
        let d = Delivery {
            delivery_id: new_id(),
            task: "s1".into(),
            issue: Some(12),
            branch: "fix-12".into(),
            title: "Fix".into(),
            instruction: "Merge main".into(),
            state: State::Queued,
            busy: true,
            duplicate: false,
            waiting_on: Some("Permission to use bash".into()),
            continuation: None,
        };
        assert!(d.delivery_id.starts_with("fu-"));
        let text = result_text(&d, false);
        assert!(text.contains("won't hear when it finishes"));
        assert!(result_text(&d, true).contains("won't resume by itself"));
        let resumed = Delivery {
            continuation: Some("then-1".into()),
            ..d.clone()
        };
        let told = result_text(&resumed, true);
        assert!(told.contains("agentex resumes this chat"));
        assert_eq!(parse_result(&told), Some(resumed));
        assert!(text.contains("when its turn ends") && text.contains("answer in that chat"));
        assert_eq!(parse_result(&text), Some(d.clone()));
        // A PostToolUse hook adds its context after it.
        let hooked = format!("{text}\nPostToolUse hook additional context: ok");
        assert_eq!(parse_result(&hooked), Some(d.clone()));
        let again = result_text(
            &Delivery {
                duplicate: true,
                waiting_on: None,
                ..d
            },
            false,
        );
        assert!(again.contains("nothing was sent again") && !again.contains("waiting_on"));
        // Not another tool's result.
        assert_eq!(parse_result(r#"{"issue":9,"branch":"b"}"#), None);
    }

    #[test]
    fn the_guidance_keeps_approvals_with_the_user() {
        let text = spec().description;
        for rule in [
            "when the user asks for it here",
            "It carries no approval",
            "Merges, releases and destructive actions",
            "cannot see this conversation",
            "don't guess",
            "don't wait for it or poll",
            "never invent a next step",
        ] {
            assert!(text.contains(rule), "missing {rule:?}");
        }
        assert_eq!(crate::prompt::emphasis(&text), None);
    }
}
