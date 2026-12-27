//! The project_status tool, offered only in a project's local chat (see
//! [`crate::agent::Agent::local_read_only`]): a short summary of the
//! project's tasks, for "how is it going?". The UI answers it from what its
//! Worktrees card shows ([`crate::agent::AgentEvent::ProjectStatus`]): nothing
//! is fetched, no other chat is read or written, and only the project the
//! asking chat belongs to is in it.

use serde_json::json;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::agent::AgentEvent;
use crate::provider::ToolSpec;

pub const TOOL: &str = "project_status";

/// The tool. It takes nothing: the project is the chat's own.
pub fn spec() -> ToolSpec {
    ToolSpec {
        name: TOOL.into(),
        description: "\
Read how this project's tasks are going, as the Worktrees card over this chat's composer shows it: what waits on the user (questions, permissions, plans, blocked tasks, pull requests with green checks), what is being worked on, and results, each with its model, branch, issue, pull request and last follow-up when known, and the task id follow_up_worktree takes. Use it when the user asks about the state of their tasks. Read-only and instant: it covers this project only, reads no other chat and asks GitHub nothing.

- Pull requests are as of the GitHub read time it gives. If it says that read failed or never happened, tell the user instead of presenting them as current.
- Green checks are not permission to merge: only the user decides that.
- Call it once per question. Don't poll it to watch a task."
            .into(),
        schema: json!({ "type": "object", "properties": {}, "additionalProperties": false }),
    }
}

/// What the model is told when it calls the tool outside the local chat.
pub const NOT_LOCAL: &str = "project_status only runs in Project chat.";

/// Runs the tool: asks the UI for the summary. Only in the project's `local`
/// chat.
pub(crate) async fn run(
    local: bool,
    tx: &mpsc::UnboundedSender<AgentEvent>,
    cancel: &CancellationToken,
) -> anyhow::Result<String> {
    if !local {
        anyhow::bail!(NOT_LOCAL);
    }
    let (reply, rx) = oneshot::channel();
    let _ = tx.send(AgentEvent::ProjectStatus { reply });
    tokio::select! {
        _ = cancel.cancelled() => anyhow::bail!("Cancelled by user."),
        r = rx => r.map_err(|_| anyhow::anyhow!("no app to ask: project_status needs the agentex app")),
    }
}
