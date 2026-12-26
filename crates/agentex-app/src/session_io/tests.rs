//! What a navigation reads from disk, counted, and that no change is missed.
//! The tests of this binary share one data folder, where any of them saving
//! a session is a change, so each of these runs alone in its own process.
use std::path::{Path, PathBuf};
use std::time::Duration;

use agentex_core::{AgentEvent, session};
use gpui_kit::{TestAppContext, VisualTestContext};

use super::{RECONCILE_AFTER, Session};
use crate::draft::tests::{Fixture, folder, test_home};
use crate::worktree::fixtures::{cleanup, git, nested_worktrees};

fn alone(test: &str) {
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "--ignored", "--nocapture"])
        .arg(format!("session_io::tests::{test}"))
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && text.contains("1 passed"),
        "{text}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    print!("{text}");
}

#[test]
fn going_around_unchanged_chats_reads_no_list_and_no_worktree() {
    alone("unchanged");
}

#[test]
fn a_navigation_finds_what_changed_and_reads_only_that() {
    alone("changed");
}

#[test]
fn a_navigation_reconciles_after_a_while() {
    alone("reconciled");
}

/// Synthetic projects, each with a local chat, two worktree chats and older
/// ones, and the app open on the first.
struct Projects {
    t: Fixture,
    /// Per project: main checkout, worktree A and worktree B.
    folders: Vec<[PathBuf; 3]>,
    /// The chat each of those opens.
    chats: Vec<[String; 3]>,
}

impl Projects {
    fn open(cx: &mut TestAppContext) -> (Self, &mut VisualTestContext) {
        test_home();
        let mut folders = vec![];
        let mut chats = vec![];
        for i in 0..3 {
            let (main, a, b) = nested_worktrees(&format!("navigation-{i}"));
            for _ in 0..20 {
                Fixture::save(main.clone());
            }
            chats.push([&main, &a, &b].map(|cwd| Fixture::save(cwd.clone())));
            folders.push([main, a, b]);
        }
        let (t, cx) = Fixture::open(cx);
        let this = Self { t, folders, chats };
        this.settle(cx);
        this.go(&this.chats[0][0], cx);
        this.settle(cx);
        (this, cx)
    }

    /// Reads everything, once the last change is old enough to be told from
    /// a later one.
    fn settle(&self, cx: &mut VisualTestContext) {
        std::thread::sleep(Duration::from_millis(100));
        self.t.app.update(cx, |app, cx| app.refresh_sessions(cx));
        self.t.draw(cx);
    }

    fn go(&self, id: &str, cx: &mut VisualTestContext) {
        self.t.go(id, cx);
    }

    /// Sessions listings and worktree maps `run` took.
    fn work(
        &self,
        cx: &mut VisualTestContext,
        run: impl FnOnce(&mut VisualTestContext),
    ) -> (usize, usize) {
        let read = |cx: &mut VisualTestContext| {
            self.t.app.read_with(cx, |app, _| {
                app.session_io.scanner.as_ref().expect("no scan runs").work
            })
        };
        let before = read(cx);
        run(cx);
        let after = read(cx);
        (after.0 - before.0, after.1 - before.1)
    }

    fn branch(&self, cwd: &Path, cx: &mut VisualTestContext) -> Option<String> {
        self.t.app.read_with(cx, |app, _| {
            app.workspace.worktrees().info(cwd).unwrap().branch.clone()
        })
    }

    fn title(&self, id: &str, cx: &mut VisualTestContext) -> Option<String> {
        self.t.app.read_with(cx, |app, _| {
            app.workspace.session(id).map(|m| m.title.clone())
        })
    }
}

impl Drop for Projects {
    fn drop(&mut self) {
        for [main, ..] in &self.folders {
            cleanup(main);
        }
    }
}

#[gpui_kit::test]
#[ignore = "runs alone, from going_around_unchanged_chats_reads_no_list_and_no_worktree"]
fn unchanged(cx: &mut TestAppContext) {
    let (p, cx) = Projects::open(cx);
    let [local, a, b] = p.chats[0].clone();
    let lap = [&a, &b, &local, &p.chats[1][1], &p.chats[2][2], &local];

    // Each chat opened from disk.
    let work = p.work(cx, |cx| {
        for id in lap.iter().cycle().take(5 * lap.len()) {
            p.go(id, cx);
        }
    });
    println!("30 switches from disk: {work:?} (listings, worktree maps)");
    assert_eq!(work, (0, 0));

    // Each chat working in the background, so it is still in memory.
    let work = p.work(cx, |cx| {
        for id in lap.iter().cycle().take(5 * lap.len()) {
            p.t.app.update(cx, |app, cx| {
                app.dispatch(app.active, AgentEvent::TurnStarted, cx)
            });
            p.go(id, cx);
        }
    });
    println!("30 switches in memory: {work:?} (listings, worktree maps)");
    assert_eq!(work, (0, 0));

    // Several at once: the last one wins.
    let work = p.work(cx, |cx| {
        p.t.app.update(cx, |app, cx| {
            for id in [&a, &b, &local, &b] {
                app.open_from_list(id, cx);
            }
        });
        p.t.draw(cx);
    });
    assert_eq!(work, (0, 0));
    p.t.app.read_with(cx, |app, _| {
        assert_eq!(app.conv().session_id, b);
        assert_eq!(app.workspace.sessions().len(), 69);
    });
}

#[gpui_kit::test]
#[ignore = "runs alone, from a_navigation_finds_what_changed_and_reads_only_that"]
fn changed(cx: &mut TestAppContext) {
    let (p, cx) = Projects::open(cx);
    let [local, a, b] = p.chats[0].clone();
    let [main, wt_a, wt_b] = p.folders[0].clone();
    // The first navigation after `change` finds it and the next one has
    // nothing left to read.
    let after = |change: &dyn Fn(), cx: &mut VisualTestContext| {
        change();
        std::thread::sleep(Duration::from_millis(100));
        let work = p.work(cx, |cx| p.go(&a, cx));
        let rest = p.work(cx, |cx| p.go(&local, cx));
        assert_eq!(rest, (0, 0));
        work
    };

    // Another process adds, renames and deletes a chat.
    let added = Fixture::save(main.clone());
    assert_eq!(p.title(&added, cx), None);
    assert_eq!(after(&|| (), cx), (1, 0));
    assert_eq!(p.title(&added, cx).as_deref(), Some("A chat"));
    let rename = || {
        let mut saved = Session::load(&added).unwrap();
        saved.title = "Renamed".into();
        saved.save().unwrap();
    };
    assert_eq!(after(&rename, cx), (1, 0));
    assert_eq!(p.title(&added, cx).as_deref(), Some("Renamed"));
    assert_eq!(after(&|| session::remove(&added).unwrap(), cx), (1, 0));
    assert_eq!(p.title(&added, cx), None);

    // A chat in a folder the map doesn't know.
    let elsewhere = folder(&test_home());
    let work = after(&|| drop(Fixture::save(elsewhere.clone())), cx);
    assert_eq!(work, (1, 1));
    p.branch(&elsewhere, cx);

    // Git run elsewhere: a branch switched, a worktree removed.
    let switch = || git(&wt_b, &["checkout", "-qb", "elsewhere"]);
    assert_eq!(after(&switch, cx), (0, 1));
    assert_eq!(p.branch(&wt_b, cx).as_deref(), Some("elsewhere"));
    let remove = || {
        let path = wt_b.to_str().unwrap();
        git(&main, &["worktree", "remove", "--force", path]);
    };
    assert_eq!(after(&remove, cx), (0, 1));
    p.t.app.read_with(cx, |app, _| {
        let info = app.workspace.worktrees().info(&wt_b).unwrap();
        assert!(!info.linked.as_ref().unwrap().exists);
        assert_eq!(info.project_cwd, main);
        assert!(app.is_saved(&b));
    });

    // A new chat's first turn is listed while it works, though nothing is
    // saved, and is gone once it is left without having saved anything.
    let fresh = p.t.app.update_in(cx, |app, window, cx| {
        app.new_task_in(Some(wt_a.clone()), window, cx);
        app.conv_mut().running = true;
        app.conv().session_id.clone()
    });
    p.t.draw(cx);
    let work = p.work(cx, |cx| {
        p.go(&local, cx);
        assert!(p.title(&fresh, cx).is_some());
        p.go(&fresh, cx);
        p.t.app.update(cx, |app, _| app.conv_mut().running = false);
        p.go(&local, cx);
        assert_eq!(p.title(&fresh, cx), None);
    });
    assert_eq!(work, (0, 0));
}

#[gpui_kit::test]
#[ignore = "runs alone, from a_navigation_reconciles_after_a_while"]
fn reconciled(cx: &mut TestAppContext) {
    let (p, cx) = Projects::open(cx);
    let [local, a, b] = p.chats[0].clone();
    // Not how a session is saved: the folder doesn't show it.
    let file = session::sessions_dir().join(format!("{b}.json"));
    let text = std::fs::read_to_string(&file).unwrap();
    std::fs::write(&file, text.replace("A chat", "In place")).unwrap();
    assert_eq!(p.work(cx, |cx| p.go(&a, cx)), (0, 0));
    assert_eq!(p.title(&b, cx).as_deref(), Some("A chat"));

    p.t.app.update(cx, |app, _| {
        let scanner = app.session_io.scanner.as_mut().unwrap();
        scanner.full = std::time::Instant::now().checked_sub(RECONCILE_AFTER);
    });
    assert_eq!(p.work(cx, |cx| p.go(&local, cx)), (1, 1));
    assert_eq!(p.title(&b, cx).as_deref(), Some("In place"));
    assert_eq!(p.work(cx, |cx| p.go(&a, cx)), (0, 0));

    // One asked for while a navigation's runs is not lost to it.
    let work = p.work(cx, |cx| {
        p.t.app.update(cx, |app, cx| {
            app.refresh_after_switch(cx);
            app.refresh_sessions(cx);
            app.refresh_after_switch(cx);
        });
        p.t.draw(cx);
    });
    assert_eq!(work, (1, 1));
}
