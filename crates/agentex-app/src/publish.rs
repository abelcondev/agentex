//! A worktree in a project whose `origin` is still empty: there is no main
//! branch to start it from until the project's first publication
//! (`agentex_core::publish`). A dialog says what would be published and
//! where; only its button approves it. Then it is published, checked, and
//! the worktree made as any other. Both ways of making a worktree come
//! through here: the composer (and the Issues pane), and the local chat's
//! start_worktree tool.

use std::path::PathBuf;

use agentex_core::publish::{self as first, Plan};
use agentex_core::worktree::{CreateError, Created, create_named};
use futures::lock::Mutex;

use super::*;

/// Why no worktree was made when the user didn't approve publishing.
pub(crate) const NOT_APPROVED: &str = "Nothing was published. origin is still empty, so there is no main branch to start a worktree from.";

/// Held while one publication is asked about and made, so several tasks
/// handed off at once ask one after the other, and only until one publishes.
static ASKING: Mutex<()> = Mutex::new(());

/// Makes a worktree on branch `name` in `project`, off the UI thread
/// ([`create_named`]). With an empty origin, asks in `window` to publish the
/// project first. `progress` hears what is being done, and says whether the
/// worktree is still wanted: nothing is asked for one that isn't.
pub(crate) async fn make_worktree(
    project: PathBuf,
    name: String,
    issue: Option<worktree::IssueKey>,
    window: Option<AnyWindowHandle>,
    progress: impl Fn(String, &mut AsyncApp) -> bool,
    cx: &mut AsyncApp,
) -> Result<Created, String> {
    let background = cx.background_executor().clone();
    let make = || {
        let (project, name) = (project.clone(), name.clone());
        let source = issue
            .clone()
            .map_or(worktree::TaskSource::Prompt, worktree::TaskSource::Issue);
        background.spawn(async move {
            let root = agentex_core::config::worktrees_dir();
            let made = create_named(&project, &name, root.as_deref())?;
            if let Err(error) = source.record(&made.path) {
                let mut message = format!("Could not record the worktree task: {error}");
                if let Err(e) = agentex_core::worktree::discard(&made) {
                    message.push_str(&format!("; could not remove {}: {e}", made.path.display()));
                }
                return Err(CreateError::Failed(message));
            }
            Ok(made)
        })
    };
    let mut made = make().await;
    if made != Err(CreateError::EmptyOrigin) {
        return made.map_err(|e| e.to_string());
    }
    let _turn = match ASKING.try_lock() {
        Some(turn) => turn,
        None => {
            let turn = ASKING.lock().await;
            // It may be published now.
            made = make().await;
            if made != Err(CreateError::EmptyOrigin) {
                return made.map_err(|e| e.to_string());
            }
            turn
        }
    };
    let dir = project.clone();
    let plan = background.spawn(async move { first::plan(&dir) }).await?;
    if !progress("origin is empty: waiting for your approval…".into(), cx)
        || !ask(&plan, window, cx).await
    {
        return Err(NOT_APPROVED.into());
    }
    progress(format!("Publishing {} to origin…", plan.branch), cx);
    background
        .spawn(async move { first::publish(&plan) })
        .await?;
    make().await.map_err(|e| e.to_string())
}

/// Whether the user approves `plan`. Closing the dialog, or having no window
/// to show it in, is a no.
async fn ask(plan: &Plan, window: Option<AnyWindowHandle>, cx: &mut AsyncApp) -> bool {
    let (reply, answer) = oneshot::channel();
    let reply = std::cell::RefCell::new(Some(reply));
    let title = format!("Publish {} to origin?", plan.branch);
    let text = plan.lines().join("\n\n");
    if let Some(window) = window {
        let _ = cx.update_window(window, |_, window, cx| {
            style::open_approval(window, cx, title, text, "Publish", move |yes| {
                if let Some(reply) = reply.borrow_mut().take() {
                    let _ = reply.send(yes);
                }
            });
        });
    }
    answer.await.unwrap_or(false)
}

#[cfg(test)]
mod tests;
