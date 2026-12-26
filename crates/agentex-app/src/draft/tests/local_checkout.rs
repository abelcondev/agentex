use agentex_core::AgentEvent;
use gpui_kit::{TestAppContext, VisualTestContext};

use super::{Fixture, folder, test_home};
use crate::worktree::fixtures::git;

/// Whether the open chat shows as the project's local chat.
fn local(t: &Fixture, cx: &mut VisualTestContext) -> bool {
    t.draw(cx);
    t.app.read_with(cx, |app, _| app.local_read_only())
}

fn dispatch(t: &Fixture, ev: AgentEvent, cx: &mut VisualTestContext) {
    t.app
        .update(cx, |app, cx| app.dispatch(app.conv().token, ev, cx));
}

#[gpui_kit::test]
fn a_folder_that_becomes_a_repository_becomes_the_local_chat(cx: &mut TestAppContext) {
    // #430: what the chat shows follows its agent, which looks at the
    // folder again as each prompt starts.
    let dir = folder(&test_home());
    let (t, cx) = Fixture::open_in(cx, dir.clone(), None);
    assert!(!local(&t, cx));

    // Without commits it is still set up in place.
    git(&dir, &["init", "-q", "-b", "main"]);
    dispatch(&t, AgentEvent::TurnStarted, cx);
    dispatch(&t, AgentEvent::TurnEnded, cx);
    assert!(!local(&t, cx));

    // The first commit is seen as the turn that made it ends.
    dispatch(&t, AgentEvent::TurnStarted, cx);
    git(&dir, &["commit", "-q", "--allow-empty", "-m", "first"]);
    dispatch(&t, AgentEvent::TurnEnded, cx);
    assert!(local(&t, cx));
}

#[gpui_kit::test]
fn a_commit_made_outside_the_chat_shows_with_the_next_prompt(cx: &mut TestAppContext) {
    let dir = folder(&test_home());
    let (t, cx) = Fixture::open_in(cx, dir.clone(), None);
    assert!(!local(&t, cx));
    git(&dir, &["init", "-q", "-b", "main"]);
    git(&dir, &["commit", "-q", "--allow-empty", "-m", "first"]);
    dispatch(&t, AgentEvent::TurnStarted, cx);
    assert!(local(&t, cx));
}
