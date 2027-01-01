//! No project open, and removing projects from the sidebar with Undo.

use std::path::{Path, PathBuf};
use std::time::Duration;

use agentex_core::session::{self, Session};
use gpui_kit::component::{Root, WindowExt};
use gpui_kit::{TestAppContext, VisualTestContext};

use super::project_switcher::repo_with_worktree;
use super::{Fixture, folder, test_home};
use crate::AgentexApp;
use crate::launch::{Folders, initial_folder};
use crate::side::SideTab;

/// A profile of its own: nothing remembered yet.
fn profile() -> Folders {
    Folders::new(folder(&test_home()))
}

/// Launches the app as `main` does, from Finder or, with `arg`, a terminal.
fn launch<'a>(
    cx: &'a mut TestAppContext,
    folders: &Folders,
    arg: Option<&Path>,
    prompt: Option<&str>,
) -> (Fixture, &'a mut VisualTestContext) {
    cx.executor().allow_parking();
    let home = test_home();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let handle = rt.handle().clone();
    if !cx.has_global::<crate::Look>() {
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_global(crate::Look(Default::default()));
            crate::bind_keys(cx);
        });
    }
    let cwd = initial_folder(arg.map(PathBuf::from), Some("/".into()), folders);
    if let Some(cwd) = &cwd {
        folders.remember(cwd);
    }
    let (folders, prompt) = (folders.clone(), prompt.map(String::from));
    let (app, cx) = cx.add_window_view(|window, cx| {
        let config = agentex_core::Config::load().unwrap();
        AgentexApp::with_config(handle, config, folders, cwd, prompt, window, cx)
    });
    // Toasts show in the component library's root.
    cx.update(|window, cx| {
        let view = app.clone();
        window.replace_root(cx, |window, cx| Root::new(view, window, cx));
    });
    let t = Fixture { app, home, _rt: rt };
    t.draw(cx);
    (t, cx)
}

impl Fixture {
    fn is_empty(&self, cx: &mut VisualTestContext) -> bool {
        self.app.read_with(cx, |app, _| app.no_project())
    }

    fn open_chat(&self, cx: &mut VisualTestContext) -> String {
        self.app
            .read_with(cx, |app, _| app.conv().session_id.clone())
    }

    /// Removes `cwd` as if only `others` were listed besides it: the tests
    /// share the saved sessions, so each sees the others' projects.
    fn remove(&self, cwd: &Path, others: &[&Path], cx: &mut VisualTestContext) {
        self.app.update_in(cx, |app, window, cx| {
            let listed: Vec<PathBuf> = app.with_all_sections(false, |all| {
                all.projects.iter().map(|p| p.cwd.clone()).collect()
            });
            for other in listed {
                let key = app.project_key(&other);
                let keep = |p: &&Path| app.project_key(p) == key;
                if !others.iter().chain([&cwd]).any(keep) {
                    let hidden = app.folders.hide(&other);
                    app.workspace.record_hidden(hidden, &other);
                }
            }
            app.remove_project(cwd, window, cx);
        });
        self.draw(cx);
    }

    fn undo(&self, cwd: &Path, cx: &mut VisualTestContext) {
        self.app.update_in(cx, |app, window, cx| {
            let key = app.project_key(cwd);
            app.undo_remove_project(key, cwd.to_path_buf(), true, window, cx);
        });
        self.draw(cx);
    }
}

#[gpui_kit::test]
fn a_fresh_profile_opens_on_the_empty_state_and_takes_no_prompt(cx: &mut TestAppContext) {
    let folders = profile();
    let (t, cx) = launch(cx, &folders, None, Some("do it"));
    assert!(t.is_empty(cx));
    assert!(cx.debug_bounds("no-projects").is_some());
    let chat = t.open_chat(cx);

    t.write("hello", cx);
    t.app
        .update_in(cx, |app, window, cx| app.submit(window, cx));
    // What works on a project does nothing without one.
    cx.simulate_keystrokes("cmd-n");
    cx.simulate_keystrokes("cmd-shift-n");
    cx.simulate_keystrokes("ctrl-`");
    t.app.update(cx, |app, cx| {
        app.show_side_tab(SideTab::Files, cx);
        assert!(!app.side.open);
        app.show_side_tab(SideTab::Notifications, cx);
        assert!(app.side.open);
    });
    t.draw(cx);
    t.app.read_with(cx, |app, _| {
        assert!(app.no_project());
        assert_eq!(app.conv().session_id, chat);
        assert!(!app.conv().running);
        assert!(app.conv().mcp.is_none());
        assert!(
            !app.conv()
                .items
                .iter()
                .any(|i| matches!(i, crate::Item::User { .. }))
        );
        assert!(!app.is_saved(&chat));
        let placeholder = app.project_key(&app.conv().cwd);
        app.with_all_sections(true, |all| {
            assert!(all.projects.iter().all(|p| p.key != placeholder))
        });
    });
    assert_eq!(folders.last(), None);

    // A chat that can't be read says so here.
    assert!(cx.debug_bounds("no-projects-error").is_none());
    t.app
        .update(cx, |app, cx| app.open_from_list("missing", cx));
    t.draw(cx);
    assert!(t.is_empty(cx));
    assert!(cx.debug_bounds("no-projects-error").is_some());
}

#[gpui_kit::test]
fn an_explicit_folder_opens_and_is_restored_at_the_next_launch(cx: &mut TestAppContext) {
    let folders = profile();
    let project = folder(&test_home());
    {
        let (t, cx) = launch(cx, &folders, Some(&project), None);
        t.app
            .read_with(cx, |app, _| assert_eq!(app.conv().cwd, project));
    }
    {
        let (t, cx) = launch(cx, &folders, None, None);
        t.app
            .read_with(cx, |app, _| assert_eq!(app.conv().cwd, project));
    }
    // Gone from disk: nothing to restore.
    std::fs::remove_dir_all(&project).unwrap();
    let (t, cx) = launch(cx, &folders, None, None);
    assert!(t.is_empty(cx));
}

#[gpui_kit::test]
fn removing_the_last_project_lasts_until_undo_or_reopening(cx: &mut TestAppContext) {
    let folders = profile();
    let project = folder(&test_home());
    let chat = Fixture::save(project.clone());
    {
        let (t, cx) = launch(cx, &folders, Some(&project), None);
        assert_eq!(t.open_chat(cx), chat);
        t.write("unsent", cx);
        t.remove(&project, &[], cx);
        assert!(t.is_empty(cx));
        assert!(cx.debug_bounds("no-projects").is_some());

        t.undo(&project, cx);
        assert_eq!(t.open_chat(cx), chat);
        assert_eq!(t.composer(cx).0, "unsent");
        assert_eq!(folders.last(), Some(project.clone()));
        t.remove(&project, &[], cx);
    }
    // Files and history stay, and so does the empty state.
    assert!(project.is_dir());
    assert!(Session::load(&chat).is_ok());
    {
        let (t, cx) = launch(cx, &folders, None, None);
        assert!(t.is_empty(cx));
        t.app.update_in(cx, |app, window, cx| {
            app.open_project(project.clone(), window, cx)
        });
        t.draw(cx);
        t.app.read_with(cx, |app, _| {
            assert_eq!(app.conv().session_id, chat);
            assert!(!app.conv().items.is_empty());
            let key = app.project_key(&project);
            assert!(!app.workspace.project_hidden().contains(&key));
        });
        assert_eq!(folders.last(), Some(project.clone()));
        t.remove(&project, &[], cx);
    }
    // A terminal launch names the folder: it opens, removed or not.
    let (t, cx) = launch(cx, &folders, Some(&project), None);
    assert_eq!(t.open_chat(cx), chat);
    assert!(!folders.hidden().contains(&project));
}

#[gpui_kit::test]
fn removing_the_open_project_goes_to_another_one(cx: &mut TestAppContext) {
    let folders = profile();
    let (a, b) = (folder(&test_home()), folder(&test_home()));
    let (chat_a, chat_b) = (Fixture::save(a.clone()), Fixture::save(b.clone()));
    let (t, cx) = launch(cx, &folders, Some(&a), None);
    t.write("for a", cx);
    t.remove(&a, &[&b], cx);
    assert_eq!(t.open_chat(cx), chat_b);
    // The draft stays with its project.
    assert_eq!(t.composer(cx).0, "");
    assert_eq!(folders.last(), Some(b.clone()));

    // Ctrl+Tab doesn't offer it either.
    cx.simulate_keystrokes("ctrl-tab");
    t.app.update(cx, |app, cx| {
        let key = app.project_key(&a);
        let items = app.project_switcher.items().unwrap();
        assert!(items.iter().all(|i| i.project_key != key));
        app.cancel_project_switcher(cx);
    });

    t.undo(&a, cx);
    assert_eq!(t.open_chat(cx), chat_a);
    assert_eq!(t.composer(cx).0, "for a");
    assert_eq!(folders.last(), Some(a));
}

#[gpui_kit::test]
fn a_project_gone_from_disk_is_not_the_next_one(cx: &mut TestAppContext) {
    let folders = profile();
    let (a, gone) = (folder(&test_home()), folder(&test_home()));
    Fixture::save(a.clone());
    Fixture::save(gone.clone());
    std::fs::remove_dir_all(&gone).unwrap();
    let (t, cx) = launch(cx, &folders, Some(&a), None);
    t.remove(&a, &[&gone], cx);
    assert!(t.is_empty(cx));
}

#[gpui_kit::test]
fn the_removal_notice_undoes_it_and_goes_by_itself(cx: &mut TestAppContext) {
    let folders = profile();
    let project = folder(&test_home());
    let chat = Fixture::save(project.clone());
    let (t, cx) = launch(cx, &folders, Some(&project), None);
    t.remove(&project, &[], cx);
    assert_eq!(cx.update(|window, cx| window.notifications(cx).len()), 1);
    // Past its entrance, its Undo is where it will stay.
    cx.executor().advance_clock(Duration::from_secs(1));
    t.draw(cx);
    let undo = cx.debug_bounds("undo-remove-project").expect("Undo");
    cx.simulate_click(undo.center(), Default::default());
    t.draw(cx);
    assert_eq!(t.open_chat(cx), chat);

    t.remove(&project, &[], cx);
    for _ in 0..200 {
        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
    }
    assert_eq!(cx.update(|window, cx| window.notifications(cx).len()), 0);
    assert!(t.is_empty(cx));
}

#[gpui_kit::test]
fn worktree_rows_keep_when_they_were_last_updated(cx: &mut TestAppContext) {
    let folders = profile();
    let (main, wt) = repo_with_worktree(&test_home(), "times");
    let chat = Fixture::save(main.clone());
    let task = Fixture::save(wt.clone());
    let hours_ago = session::now_ms() - 3 * 60 * 60 * 1000;
    let mut saved = Session::load(&task).unwrap();
    saved.updated_at = hours_ago;
    saved.save().unwrap();

    let (t, cx) = launch(cx, &folders, Some(&main), None);
    let shown = |t: &Fixture, cx: &mut VisualTestContext| {
        t.app.read_with(cx, |app, _| {
            app.with_all_sections(false, |all| {
                all.worktrees
                    .iter()
                    .flat_map(|g| &g.rows)
                    .find(|r| r.meta.id == task)
                    .map(|r| r.meta.updated_at)
            })
        })
    };
    assert_eq!(shown(&t, cx), Some(hours_ago));
    // Left on the worktree's chat, which Undo opens again.
    t.go(&task, cx);
    t.remove(&main, &[], cx);
    assert!(t.is_empty(cx));
    t.undo(&main, cx);
    assert_eq!(t.open_chat(cx), task);
    assert_eq!(shown(&t, cx), Some(hours_ago));
    assert_eq!(Session::load(&task).unwrap().updated_at, hours_ago);
    assert!(Session::load(&chat).is_ok());
}
