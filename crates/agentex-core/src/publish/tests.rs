//! On disposable repositories only: `origin` is a bare folder next to the
//! project, or a port on this machine that refuses.

use std::fs;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::TcpListener;

use super::*;
use crate::worktree::{CreateError, create};

/// An empty bare `origin.git`, a project `proj` with it as origin and
/// nothing committed on `main`, and the folder worktrees go in.
struct Fixture {
    dir: PathBuf,
    proj: PathBuf,
    root: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "agentex-publish-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let dir = fs::canonicalize(&dir).unwrap();
        run(&dir, &["init", "-q", "--bare", "-b", "main", "origin.git"]);
        run(&dir, &["init", "-q", "-b", "main", "proj"]);
        let proj = dir.join("proj");
        let origin = dir.join("origin.git");
        run(
            &proj,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        for (key, value) in [("user.name", "Test"), ("user.email", "test@example.com")] {
            run(&proj, &["config", key, value]);
        }
        Self {
            root: dir.join("wts"),
            proj,
            dir,
        }
    }

    /// With commits `a.txt` and `b.txt` on `main`.
    fn with_commits(name: &str) -> Self {
        let f = Self::new(name);
        f.commit("a.txt");
        f.commit("b.txt");
        f
    }

    fn commit(&self, file: &str) -> String {
        fs::write(self.proj.join(file), file).unwrap();
        run(&self.proj, &["add", file]);
        run(&self.proj, &["commit", "-qm", &format!("Add {file}")]);
        self.head()
    }

    fn head(&self) -> String {
        run(&self.proj, &["rev-parse", "HEAD"])
    }

    /// What origin has.
    fn origin(&self) -> String {
        run(
            &self.dir.join("origin.git"),
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        )
    }

    /// Another person publishes a README to origin's `branch`; the commit.
    fn someone_publishes(&self, branch: &str) -> String {
        let other = self.dir.join("other");
        run(&self.dir, &["init", "-q", "-b", branch, "other"]);
        fs::write(other.join("README"), "theirs").unwrap();
        run(&other, &["add", "README"]);
        run(&other, &["commit", "-qm", "Theirs"]);
        let origin = self.dir.join("origin.git");
        run(&other, &["push", "-q", origin.to_str().unwrap(), branch]);
        run(&other, &["rev-parse", "HEAD"])
    }

    fn set_origin(&self, url: &str) {
        run(&self.proj, &["remote", "set-url", "origin", url]);
    }

    fn status(&self) -> String {
        run(&self.proj, &["status", "--porcelain"])
    }

    fn create(&self) -> Result<worktree::Created, CreateError> {
        create(&self.proj, "Fix login", Some(&self.root))
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn run(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn publishing_the_commits_enables_the_handoff() {
    let f = Fixture::with_commits("handoff");
    // Every kind of local work, none of it committed.
    fs::write(f.proj.join("a.txt"), "edited").unwrap();
    fs::write(f.proj.join("staged.txt"), "staged").unwrap();
    run(&f.proj, &["add", "staged.txt"]);
    fs::write(f.proj.join(".env"), "SECRET=1").unwrap();
    run(&f.proj, &["branch", "idea"]);
    run(&f.proj, &["tag", "-a", "v1", "-m", "v1"]);
    run(&f.proj, &["config", "push.followTags", "true"]);
    let (status, head) = (f.status(), f.head());

    // Refused until it is published, and nothing is left behind.
    assert_eq!(f.create().unwrap_err(), CreateError::EmptyOrigin);
    assert!(!f.root.exists() && f.origin().is_empty());

    let p = plan(&f.proj).unwrap();
    assert_eq!(p.branch, "main");
    assert_eq!(p.commit.as_deref(), Some(head.as_str()));
    assert_eq!((p.commits, p.files), (2, 2));
    assert_eq!(p.url, f.dir.join("origin.git").to_str().unwrap());
    let text = p.lines().join("\n");
    for said in [
        p.url.as_str(),
        "2 commits up to",
        "“Add b.txt”, 2 files",
        "2 files with uncommitted changes (a.txt, staged.txt)",
        "1 untracked file or folder (.env)",
        "1 other branch (idea)",
    ] {
        assert!(text.contains(said), "missing {said:?} in {text}");
    }
    // Looking publishes nothing: not approving leaves all as it was.
    assert!(f.origin().is_empty());
    assert_eq!((f.status(), f.head()), (status.clone(), head.clone()));

    assert_eq!(publish(&p).unwrap(), "origin/main");
    // The approved commit and nothing else: no tag, no other branch.
    assert_eq!(f.origin(), format!("refs/heads/main {head}"));
    assert_eq!((f.status(), f.head()), (status, head.clone()));
    assert_eq!(
        run(&f.proj, &["rev-parse", "--abbrev-ref", "main@{upstream}"]),
        "origin/main"
    );

    let made = f.create().unwrap();
    assert_eq!((made.base.as_str(), &made.note), ("origin/main", &None));
    assert_eq!(run(&made.path, &["rev-parse", "HEAD"]), head);
    assert!(!made.path.join(".env").exists());
    assert_eq!(worktree::task_branch(&made.path), Some(made.branch));
}

#[test]
fn an_empty_project_gets_an_empty_first_commit() {
    let f = Fixture::new("unborn");
    assert_eq!(f.create().unwrap_err(), CreateError::EmptyOrigin);
    let p = plan(&f.proj).unwrap();
    assert_eq!((&p.commit, p.branch.as_str()), (&None, "main"));
    assert!(
        p.lines()[2].contains("new, empty commit"),
        "{:?}",
        p.lines()
    );
    // Not approved: still no commit.
    assert!(!worktree::is_local_checkout(&f.proj));
    // Staged after the question was asked: not part of the commit.
    fs::write(f.proj.join("late.txt"), "late").unwrap();
    run(&f.proj, &["add", "late.txt"]);
    assert_eq!(publish(&p).unwrap(), "origin/main");
    assert_eq!(f.origin(), format!("refs/heads/main {}", f.head()));
    assert_eq!(run(&f.proj, &["ls-tree", "-r", "HEAD"]), "");
    assert_eq!(f.status(), "A  late.txt");
    assert_eq!(f.create().unwrap().base, "origin/main");
}

#[test]
fn files_never_committed_are_the_users_to_commit() {
    let f = Fixture::new("unborn-files");
    fs::write(f.proj.join("notes.txt"), "private").unwrap();
    fs::write(f.proj.join("staged.txt"), "staged").unwrap();
    run(&f.proj, &["add", "staged.txt"]);
    let e = plan(&f.proj).unwrap_err();
    assert!(e.contains("Commit the files"), "{e}");
    assert!(
        e.contains("2 files or folders (staged.txt, notes.txt)"),
        "{e}"
    );
    assert!(f.origin().is_empty());
}

#[test]
fn a_first_commit_made_meanwhile_is_not_replaced() {
    let f = Fixture::new("unborn-race");
    let p = plan(&f.proj).unwrap();
    let head = f.commit("a.txt");
    assert!(publish(&p).unwrap_err().contains("first commit since"));
    assert_eq!(f.head(), head);
    assert!(f.origin().is_empty());
}

#[test]
fn the_main_branch_is_published_rather_than_the_one_checked_out() {
    let f = Fixture::with_commits("feature");
    let main = f.head();
    run(&f.proj, &["checkout", "-q", "-b", "feature"]);
    f.commit("wip.txt");
    let p = plan(&f.proj).unwrap();
    assert_eq!((p.branch.as_str(), p.commits), ("main", 2));
    assert_eq!(p.commit, Some(main));
    assert_eq!(p.other_branches, ["feature"]);

    // With no main, the one checked out, which becomes origin's base.
    let f = Fixture::with_commits("trunk");
    run(&f.proj, &["branch", "-m", "trunk"]);
    let p = plan(&f.proj).unwrap();
    assert_eq!(publish(&p).unwrap(), "origin/trunk");
    assert_eq!(f.create().unwrap().base, "origin/trunk");

    // An unborn branch of a project with commits elsewhere.
    let f = Fixture::with_commits("orphan");
    run(&f.proj, &["branch", "-m", "work"]);
    run(&f.proj, &["checkout", "-q", "--orphan", "site"]);
    let e = plan(&f.proj).unwrap_err();
    assert!(
        e.contains("site has no commits yet") && e.contains("work"),
        "{e}"
    );
}

#[test]
fn it_is_planned_from_a_linked_worktree_too() {
    let f = Fixture::with_commits("linked");
    let wt = f.dir.join("wt");
    run(
        &f.proj,
        &["worktree", "add", "-q", "-b", "side", wt.to_str().unwrap()],
    );
    let p = plan(&wt).unwrap();
    assert_eq!((p.project, p.branch.as_str()), (f.proj.clone(), "main"));
}

#[test]
fn a_commit_made_after_the_approval_is_not_published() {
    let f = Fixture::with_commits("later");
    let p = plan(&f.proj).unwrap();
    let later = f.commit("later.txt");
    assert_eq!(publish(&p).unwrap(), "origin/main");
    assert_eq!(
        f.origin(),
        format!("refs/heads/main {}", p.commit.as_deref().unwrap())
    );
    assert_eq!(f.head(), later);
}

#[test]
fn a_remote_that_got_history_is_never_overwritten() {
    for branch in ["main", "other"] {
        let f = Fixture::with_commits("nonempty");
        let p = plan(&f.proj).unwrap();
        let theirs = f.someone_publishes(branch);
        assert!(publish(&p).unwrap_err().contains("no longer empty"));
        assert_eq!(f.origin(), format!("refs/heads/{branch} {theirs}"));
        assert!(plan(&f.proj).unwrap_err().contains("no longer empty"));
    }
}

/// The branch appears once git has already asked the remote and seen none.
#[test]
fn a_branch_that_appears_during_the_push_is_kept() {
    use std::os::unix::fs::PermissionsExt as _;
    let f = Fixture::with_commits("race");
    let p = plan(&f.proj).unwrap();
    let other = f.dir.join("other");
    run(&f.dir, &["init", "-q", "-b", "main", "other"]);
    run(&other, &["commit", "-q", "--allow-empty", "-m", "Theirs"]);
    let theirs = run(&other, &["rev-parse", "HEAD"]);
    let hook = f.proj.join(".git/hooks/pre-push");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(
        &hook,
        format!(
            "#!/bin/sh\ncd '{}' && git push -q '{}' main\n",
            other.display(),
            f.dir.join("origin.git").display()
        ),
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let e = publish(&p).unwrap_err();
    assert!(e.contains("no longer empty"), "{e}");
    assert_eq!(f.origin(), format!("refs/heads/main {theirs}"));
}

#[test]
fn a_refused_push_changes_nothing_and_can_be_repeated() {
    use std::os::unix::fs::PermissionsExt as _;
    let f = Fixture::new("refused");
    let hook = f.dir.join("origin.git/hooks/pre-receive");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(&hook, "#!/bin/sh\necho 'not today' >&2\nexit 1\n").unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let p = plan(&f.proj).unwrap();
    let e = publish(&p).unwrap_err();
    assert!(e.contains("Nothing was published"), "{e}");
    assert!(e.contains("not today"), "{e}");
    assert!(f.origin().is_empty());
    assert!(!worktree::is_local_checkout(&f.proj), "still no commit");
    assert_eq!(f.create().unwrap_err(), CreateError::EmptyOrigin);

    fs::remove_file(&hook).unwrap();
    assert_eq!(publish(&p).unwrap(), "origin/main");
    assert!(f.create().is_ok());
}

/// The push arrived but its answer didn't: the same commit is there.
#[test]
fn publishing_what_is_already_there_succeeds() {
    let f = Fixture::with_commits("twice");
    let p = plan(&f.proj).unwrap();
    publish(&p).unwrap();
    assert_eq!(publish(&p).unwrap(), "origin/main");
}

#[test]
fn another_address_needs_another_approval() {
    let f = Fixture::with_commits("moved");
    let p = plan(&f.proj).unwrap();
    run(&f.dir, &["init", "-q", "--bare", "else.git"]);
    f.set_origin(f.dir.join("else.git").to_str().unwrap());
    assert!(publish(&p).unwrap_err().contains("address changed"));
    assert!(f.origin().is_empty());
    assert_eq!(run(&f.dir.join("else.git"), &["for-each-ref"]), "");
}

#[test]
fn the_address_pushed_to_is_the_one_shown_and_asked() {
    let f = Fixture::with_commits("pushurl");
    run(&f.dir, &["init", "-q", "--bare", "-b", "main", "push.git"]);
    let push = f.dir.join("push.git");
    let push = push.to_str().unwrap();
    run(&f.proj, &["remote", "set-url", "--push", "origin", push]);
    assert_eq!(plan(&f.proj).unwrap().url, push);
    // It has history, though the one fetched from is empty.
    run(&f.proj, &["push", "-q", push, "main:elsewhere"]);
    assert!(plan(&f.proj).unwrap_err().contains("no longer empty"));
    // Several: which one is the project's isn't known.
    run(
        &f.proj,
        &["remote", "set-url", "--push", "--add", "origin", "/x.git"],
    );
    assert!(plan(&f.proj).unwrap_err().contains("2 addresses"));
}

/// Answer each discovery GET with an HTTP status, or reset the connection
/// after reading the request to simulate a network failure.
async fn remote(status: Option<&str>) -> String {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = server.local_addr().unwrap();
    let response = status.map(|status| format!(
        "HTTP/1.1 {status}\r\nWWW-Authenticate: Basic realm=\"x\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    ));
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = server.accept().await {
            // Git's discovery GET can arrive in several reads. Closing with
            // unread headers can reset the connection and hide the status.
            let mut headers = BufReader::new(&mut stream).lines();
            while let Ok(Some(line)) = headers.next_line().await {
                if line.is_empty() {
                    if let Some(response) = &response {
                        let _ = stream.write_all(response.as_bytes()).await;
                    } else {
                        stream.set_zero_linger().unwrap();
                    }
                    break;
                }
            }
        }
    });
    format!("http://me:hunter2@{addr}/o/r.git")
}

// Serve HTTP while the test thread waits for Git. The runtime drops all
// listeners when the test ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn an_unreadable_remote_is_not_an_empty_one() {
    let f = Fixture::with_commits("unreadable");
    run(&f.proj, &["config", "credential.helper", ""]);
    run(&f.proj, &["config", "http.proxy", ""]);
    let error = |url: &str| {
        f.set_origin(url);
        let e = origin_is_empty(&f.proj).unwrap_err();
        // Neither published nor handed off.
        let text = e.to_string();
        assert_eq!(plan(&f.proj).unwrap_err(), text);
        assert_eq!(f.create().unwrap_err(), CreateError::Failed(text.clone()));
        assert!(!text.contains("hunter2"), "{text}");
        assert!(!f.root.exists());
        e
    };
    // A refused connection includes the elapsed time, which varies between
    // Git invocations. Exercise that diagnostic separately below.
    let e = error(&remote(None).await);
    assert!(matches!(e, RemoteError::Network(_)), "{e:?}");
    for status in ["401 Unauthorized", "403 Forbidden", "404 Not Found"] {
        let e = error(&remote(Some(status)).await);
        assert!(matches!(e, RemoteError::Access(_)), "{status}: {e:?}");
    }
    let e = error(f.dir.join("gone.git").to_str().unwrap());
    assert!(matches!(e, RemoteError::Access(_)), "{e:?}");
    let e = error(&remote(Some("500 Internal Server Error")).await);
    assert!(matches!(e, RemoteError::Other(_)), "{e:?}");
}

#[test]
fn tells_what_hosts_and_ssh_say_apart() {
    for (said, network) in [
        (
            "ERROR: Repository not found.\nfatal: Could not read from remote repository.",
            false,
        ),
        ("git@github.com: Permission denied (publickey).", false),
        ("Host key verification failed.", false),
        (
            "fatal: unable to access 'http://127.0.0.1:1/o/r.git/': Failed to connect to 127.0.0.1 port 1 after 2 ms: Could not connect to server",
            true,
        ),
        (
            "fatal: could not read Username for 'https://github.com': terminal prompts disabled",
            false,
        ),
        (
            "ssh: Could not resolve hostname github.com: nodename nor servname provided",
            true,
        ),
        (
            "fatal: unable to access 'https://github.com/o/r/': Could not resolve host: github.com",
            true,
        ),
        (
            "ssh: connect to host github.com port 22: Operation timed out\nfatal: Could not read from remote repository.",
            true,
        ),
        ("timed out after 60 seconds", true),
    ] {
        match RemoteError::from_git(said) {
            RemoteError::Network(_) => assert!(network, "{said}"),
            RemoteError::Access(_) => assert!(!network, "{said}"),
            RemoteError::Other(_) => panic!("{said}"),
        }
    }
}

#[test]
fn credentials_are_left_out_of_addresses() {
    for (from, to) in [
        ("https://u:p@host/o/r.git", "https://host/o/r.git"),
        ("https://token@host", "https://host"),
        ("https://host/o/r@2.git", "https://host/o/r@2.git"),
        ("ssh://git@host/o/r.git", "ssh://git@host/o/r.git"),
        ("git@host:o/r.git", "git@host:o/r.git"),
        (
            "unable to access 'https://t@a/x/' and 'http://u:p@b/': no",
            "unable to access 'https://a/x/' and 'http://b/': no",
        ),
    ] {
        assert_eq!(redact(from), to);
    }
}
