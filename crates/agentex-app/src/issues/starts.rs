//! Exercise the Issues action and the tool event with real temporary git
//! worktrees, the fixture's local mock provider and a fake issue lookup.
use super::{RepoKey, WorkOn, work_prompt};
use crate::draft::tests::{Fixture, folder, test_home};
use crate::worktree::fixtures::git;
use crate::worktree::{IssueKey, TaskSource};
use crate::{AgentexApp, transcript::Item, worktree};
use agentex_core::start_worktree::Started;
use agentex_core::{AgentEvent, session};
use gpui_kit::{Context, TestAppContext, Window};
use std::{path::PathBuf, sync::Arc};
use tokio::sync::oneshot;

fn project() -> PathBuf {
    let dir = worktree::path_key(&folder(&test_home()));
    git(&dir, &["init", "-q", "-b", "main"]);
    git(&dir, &["commit", "-q", "--allow-empty", "-m", "first"]);
    dir
}

fn tool(
    app: &mut AgentexApp,
    issue: u64,
    prompt: &str,
    cx: &mut Context<AgentexApp>,
) -> oneshot::Receiver<Result<Started, String>> {
    let (reply, answer) = oneshot::channel();
    app.dispatch(
        app.active,
        AgentEvent::StartWorktree {
            id: "call".into(),
            issue,
            prompt: prompt.into(),
            model: None,
            effort: None,
            reason: None,
            then: None,
            reply,
        },
        cx,
    );
    answer
}

fn pane(app: &mut AgentexApp, number: u64, window: &mut Window, cx: &mut Context<AgentexApp>) {
    app.side.issues.cache.select(RepoKey::new(&app.conv().cwd));
    let issue =
        serde_json::from_value(serde_json::json!({"number": number, "title": "Update search"}))
            .unwrap();
    app.work_on_issue(&issue, window, cx);
}

fn prompts(app: &AgentexApp, id: &str) -> Vec<String> {
    app.conversation(id)
        .unwrap()
        .items
        .iter()
        .filter_map(|i| match i {
            Item::User { text, .. } => Some(text.to_string()),
            _ => None,
        })
        .collect()
}

#[gpui_kit::test]
fn linked_issues_get_separate_prompts_and_concurrent_starts_share_one_chat(
    cx: &mut TestAppContext,
) {
    let (t, cx) = Fixture::open(cx);
    cx.update(|window, cx| {
        window.replace_root(cx, |window, cx| {
            gpui_kit::component::Root::new(t.app.clone(), window, cx)
        });
    });
    let main = project();
    let local = Fixture::save(main.clone());
    t.app.update(cx, |app, cx| {
        app.notifications.prs_mut().start(&main);
        app.side.issues.mock_gh = Some(Arc::new(|_, _| {
            Ok(br#"{"title":"Implement search"}"#.to_vec())
        }));
        app.refresh_sessions(cx);
    });
    t.draw(cx);
    t.go(&local, cx);
    let (mut first, mut duplicate) = t.app.update(cx, |app, cx| {
        let first = tool(app, 41, "Depends on #42 and #43", cx);
        let duplicate = tool(app, 41, "Do not send twice", cx);
        (first, duplicate)
    });
    t.draw(cx);
    let first = first.try_recv().unwrap().unwrap();
    let duplicate = duplicate.try_recv().unwrap().unwrap();
    assert!(!first.existing && duplicate.existing);
    assert_eq!(first.session_id, duplicate.session_id);
    let mut joined = t.app.update_in(cx, |app, window, cx| {
        let messages = prompts(app, &first.session_id);
        assert_eq!(messages.len(), 1);
        assert!(messages[0].starts_with("Depends on #42 and #43"));
        assert_eq!(app.work_on_for(41), WorkOn::OpenWorktree);
        assert_eq!(app.work_on_for(42), WorkOn::MakeWorktree);
        pane(app, 42, window, cx);
        tool(app, 42, "Do not replace the Issues prompt", cx)
    });
    t.draw(cx);
    t.app.update(cx, |app, cx| {
        let second = app.conv().session_id.clone();
        let joined = joined.try_recv().unwrap().unwrap();
        assert!(joined.existing);
        assert_eq!(joined.session_id, second);
        assert_ne!(second, first.session_id);
        assert_ne!(app.conv().cwd, first.path);
        assert_eq!(
            prompts(app, &second),
            [work_prompt(42, "Update search", None, 0)]
        );
        assert_eq!(app.issue_worktree(&main, 42), Some(second.clone()));
        let repeat = tool(app, 42, "Duplicate", cx).try_recv().unwrap().unwrap();
        assert!(repeat.existing);
        assert_eq!(repeat.session_id, second);
        assert_eq!(prompts(app, &second).len(), 1);
    });
    t.go(&local, cx);
    // The tool wins this race. The Issues action should open its result.
    let mut third = t.app.update_in(cx, |app, window, cx| {
        let third = tool(app, 43, "Handle the other dependency", cx);
        pane(app, 43, window, cx);
        third
    });
    t.draw(cx);
    let third = third.try_recv().unwrap().unwrap();
    assert!(!third.existing);
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.conv().session_id, third.session_id);
        let messages = prompts(app, &third.session_id);
        assert_eq!(messages.len(), 1);
        assert!(messages[0].starts_with("Handle the other dependency"));
    });
    t.go(&local, cx);
    t.app
        .update_in(cx, |app, window, cx| pane(app, 41, window, cx));
    t.draw(cx);
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.conv().session_id, first.session_id)
    });
}

#[gpui_kit::test]
fn a_new_window_finds_renamed_chats_in_their_own_repositories(cx: &mut TestAppContext) {
    let projects = [project(), project()];
    let ids = projects.each_ref().map(|main| {
        let made = agentex_core::worktree::create_named(main, "fix-41-2", None).unwrap();
        TaskSource::Issue(IssueKey {
            project: main.clone(),
            number: 41,
        })
        .record(&made.path)
        .unwrap();
        git(&made.path, &["branch", "-m", "renamed-99"]);
        let id = Fixture::save(made.path);
        let mut saved = session::Session::load(&id).unwrap();
        saved.title = "Now mentions #42".into();
        saved.custom_title = Some(saved.title.clone());
        saved.save().unwrap();
        id
    });
    let (t, cx) = Fixture::open(cx);
    t.draw(cx);
    t.app.read_with(cx, |app, _| {
        for (project, id) in projects.iter().zip(ids) {
            assert_eq!(
                app.task_issue(app.workspace.session(&id).unwrap()),
                Some(41)
            );
            assert_eq!(app.issue_worktree(project, 41), Some(id));
            for other in [2, 42, 99] {
                assert_eq!(app.issue_worktree(project, other), None);
            }
        }
    });
}

#[gpui_kit::test]
fn another_model_in_the_dialog_keeps_the_effort_picked_there(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    t.app.update(cx, |app, cx| {
        let picked = |app: &AgentexApp| app.side.issues.worktree_model.clone().unwrap();
        app.pick_issue_worktree_model(None, Some("low"), cx);
        app.pick_issue_worktree_model(Some("claude-code/opus"), None, cx);
        assert_eq!(picked(app).name, "claude-code");
        assert_eq!(picked(app).effort.as_deref(), Some("low"));
        // Codex has no `max`: the nearest it takes.
        app.pick_issue_worktree_model(None, Some("max"), cx);
        let codex = app.config.providers["codex"].model.clone();
        app.pick_issue_worktree_model(Some(&format!("codex/{codex}")), None, cx);
        assert_eq!(picked(app).effort.as_deref(), Some("xhigh"));
    });
}
