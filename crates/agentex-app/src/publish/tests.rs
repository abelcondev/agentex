//! On disposable repositories: `origin` is a bare folder next to the project.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use agentex_core::worktree::{self as task_wt, Created};
use gpui_kit::component::{Root, WindowExt as _};
use gpui_kit::{
    AppContext as _, AsyncApp, Context, IntoElement, Modifiers, Render, Styled as _,
    TestAppContext, VisualTestContext, Window, div,
};

use super::{NOT_APPROVED, make_worktree};
use crate::draft::tests::{folder, test_home};

struct Host;

impl Render for Host {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size_full()
    }
}

fn run(cwd: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "git {args:?}: {err}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A project with one commit and an untracked file, whose origin is empty.
fn project() -> PathBuf {
    let dir = std::fs::canonicalize(folder(&test_home())).unwrap();
    run(&dir, &["init", "-q", "--bare", "-b", "main", "origin.git"]);
    run(&dir, &["init", "-q", "-b", "main", "proj"]);
    let proj = dir.join("proj");
    run(&proj, &["commit", "-q", "--allow-empty", "-m", "First"]);
    run(&proj, &["remote", "add", "origin", "../origin.git"]);
    std::fs::write(proj.join("notes.txt"), "private").unwrap();
    proj
}

fn published(proj: &Path) -> String {
    run(&proj.join("../origin.git"), &["for-each-ref"])
}

fn window(cx: &mut TestAppContext) -> &mut VisualTestContext {
    // Git runs on real threads.
    cx.executor().allow_parking();
    cx.update(|cx| {
        gpui_kit::init(cx);
        cx.set_global(crate::Look(Default::default()));
    });
    cx.add_window_view(|window, cx| {
        let host = cx.new(|_| Host);
        Root::new(host, window, cx)
    })
    .1
}

type Made = Rc<RefCell<Option<Result<Created, String>>>>;

/// Starts making a worktree; what it came to, and the progress it told.
fn start(
    proj: &Path,
    name: &str,
    wanted: bool,
    cx: &mut VisualTestContext,
) -> (Made, Rc<RefCell<Vec<String>>>) {
    let (made, told) = (Made::default(), Rc::<RefCell<Vec<String>>>::default());
    let (out, tell) = (made.clone(), told.clone());
    let (proj, name) = (proj.to_path_buf(), name.to_string());
    cx.update(|window, cx| {
        let window = window.window_handle();
        cx.spawn(async move |cx| {
            let progress = move |text: String, _: &mut AsyncApp| {
                tell.borrow_mut().push(text);
                wanted
            };
            let result = make_worktree(proj, name, None, Some(window), progress, cx).await;
            *out.borrow_mut() = Some(result);
        })
        .detach();
    });
    cx.run_until_parked();
    (made, told)
}

fn asking(cx: &mut VisualTestContext) -> bool {
    cx.update(|window, cx| window.has_active_dialog(cx))
}

fn press(button: &'static str, cx: &mut VisualTestContext) {
    cx.refresh().unwrap();
    cx.run_until_parked();
    let at = cx.debug_bounds(button).expect("the button shows").center();
    cx.simulate_click(at, Modifiers::default());
    cx.run_until_parked();
}

/// One test: the lock that makes tasks ask in turn is the whole app's, so
/// tests in parallel would wait for each other's dialogs.
#[gpui_kit::test]
fn an_empty_origin_is_published_only_when_approved(cx: &mut TestAppContext) {
    let cx = window(cx);
    let proj = project();

    // Enter, typed as the dialog came up, is not an answer; Escape is a no.
    let (made, told) = start(&proj, "login", true, cx);
    assert!(asking(cx) && made.borrow().is_none());
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(asking(cx) && made.borrow().is_none());
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert_eq!(made.take(), Some(Err(NOT_APPROVED.into())));
    assert_eq!(told.borrow().len(), 1);

    // So is Cancel.
    let (made, _) = start(&proj, "login", true, cx);
    press("dialog-cancel", cx);
    assert!(!asking(cx));
    assert_eq!(made.take(), Some(Err(NOT_APPROVED.into())));

    // Left meanwhile: not even asked.
    let (made, _) = start(&proj, "login", false, cx);
    assert!(!asking(cx));
    assert_eq!(made.take(), Some(Err(NOT_APPROVED.into())));
    assert_eq!(published(&proj), "");

    // Two tasks at once: one question, and both start from what it published.
    let (login, told) = start(&proj, "login", true, cx);
    let (logout, _) = start(&proj, "logout", true, cx);
    press("dialog-ok", cx);
    assert!(!asking(cx));
    assert!(published(&proj).ends_with("refs/heads/main"));
    assert_eq!(told.borrow()[1], "Publishing main to origin…");
    for (made, branch) in [(login, "login"), (logout, "logout")] {
        let made = made.take().unwrap().unwrap();
        assert_eq!((made.branch.as_str(), &*made.base), (branch, "origin/main"));
        assert!(!made.path.join("notes.txt").exists());
        assert_eq!(task_wt::task_branch(&made.path).as_deref(), Some(branch));
    }
    assert!(proj.join("notes.txt").exists());

    // Its history arrived while the user decided: refused, not overwritten.
    let proj = project();
    let (made, _) = start(&proj, "login", true, cx);
    let other = proj.join("../other");
    run(&proj, &["init", "-q", "-b", "main", "../other"]);
    run(&other, &["commit", "-q", "--allow-empty", "-m", "Theirs"]);
    run(&other, &["push", "-q", "../origin.git", "main"]);
    let theirs = published(&proj);
    press("dialog-ok", cx);
    let error = made.take().unwrap().unwrap_err();
    assert!(error.contains("no longer empty"), "{error}");
    assert_eq!(published(&proj), theirs);
}
