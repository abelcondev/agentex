//! The coordination board: one SQLite database per repository, in its git
//! common dir, so every worktree of the repository sees the same one and it
//! is never committed. Task sessions, which may run in parallel on related
//! tickets, use it through the system `sqlite3` CLI (there is no tool for
//! it) and design their own tables. Issue #228.
//!
//! Its path goes in a task's definition of done ([`crate::prompt::task_section`]),
//! at the end of the context of a session another one started with
//! `create_session`, and once in the first create_session result of the
//! session that started it ([`orchestrator_line`]). Other sessions and
//! subagents don't get it, and the system prompt and tools stay the same
//! for every session.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

/// `off` turns the board off; any other value is where it is (for example
/// one per eval run).
pub const ENV: &str = "AGENTEX_BOARD";

const DIR: &str = "agentex";
const FILE: &str = "board.db";

/// A board nobody wrote to for this long is archived and a new one started:
/// no batch of tasks is still using it, and its rows would mislead the next.
const IDLE: Duration = Duration::from_secs(14 * 24 * 60 * 60);

/// How many archived boards are kept next to the board.
const ARCHIVES: usize = 3;

/// Where the board of the repository holding `cwd` goes, given the value of
/// `AGENTEX_BOARD`. The board is opt-in while #228 measures it: unset or
/// `off` gives `None`; `on` gives `<git common dir>/agentex/board.db`
/// (`None` outside git); any other value is the board's path.
fn path(cwd: &Path, setting: Option<&OsStr>) -> Option<PathBuf> {
    match setting.filter(|p| !p.is_empty()) {
        None => return None,
        Some(p) if p == "off" => return None,
        Some(p) if p == "on" => {}
        Some(p) => return Some(PathBuf::from(p)),
    }
    let common = crate::worktree::git(
        cwd,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .ok()?;
    let common = common.trim();
    (!common.is_empty()).then(|| Path::new(common).join(DIR).join(FILE))
}

/// The board of the repository holding `cwd`, ready for agents to use:
/// archived first if it has been idle for two weeks, created if missing,
/// and in WAL mode, so several sessions can write at once. `None` when
/// the board is off (the default), outside git, without a working `sqlite3`, or where
/// WAL isn't available (a network filesystem): agents couldn't rely on it.
/// It runs `sqlite3`, so call it once per session.
pub fn ensure(cwd: &Path) -> Option<PathBuf> {
    ensure_with(cwd, std::env::var_os(ENV).as_deref(), SystemTime::now())
}

fn ensure_with(cwd: &Path, setting: Option<&OsStr>, now: SystemTime) -> Option<PathBuf> {
    let path = path(cwd, setting)?;
    std::fs::create_dir_all(path.parent()?).ok()?;
    if idle(&path, now) {
        archive(&path, now);
    }
    // WAL mode is stored in the file, so every later connection uses it.
    // On a board that already is in WAL this only reads.
    let out = sqlite(&path, "PRAGMA journal_mode=WAL;")?;
    (out.trim() == "wal" && path.exists()).then_some(path)
}

/// Runs one statement on the database at `path`; its output, or `None` if
/// `sqlite3` is missing or fails.
fn sqlite(path: &Path, sql: &str) -> Option<String> {
    let out = Command::new("sqlite3")
        .args(["-cmd", ".timeout 5000"])
        .arg(path)
        .arg(sql)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The board's sidecar files: SQLite's WAL and its shared-memory index.
fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// Whether the board at `path` exists and nothing was written to it or its
/// WAL for [`IDLE`]. Reading it only touches the `-shm` index, so sessions
/// that only looked don't keep it alive.
fn idle(path: &Path, now: SystemTime) -> bool {
    let modified = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    let Some(db) = modified(path) else {
        return false;
    };
    let last = modified(&sidecar(path, "-wal")).map_or(db, |wal| wal.max(db));
    now.duration_since(last).is_ok_and(|d| d >= IDLE)
}

/// Moves the board at `path` aside to `<stem>-<YYYYMMDD>.db` next to it,
/// so the next [`ensure`] starts an empty one, and keeps only the last
/// [`ARCHIVES`]. Its WAL is folded into it first; if that fails, the WAL
/// moves with it, so nothing written is lost. Two sessions starting at
/// once archive it once: the archive is claimed with a hard link, which
/// fails if it already exists.
fn archive(path: &Path, now: SystemTime) {
    let (Some(dir), Some(stem)) = (path.parent(), path.file_stem().and_then(|s| s.to_str())) else {
        return;
    };
    let _ = sqlite(path, "PRAGMA wal_checkpoint(TRUNCATE);");
    let date = chrono::DateTime::<chrono::Local>::from(now).format("%Y%m%d");
    let to = dir.join(format!("{stem}-{date}.db"));
    if std::fs::hard_link(path, &to).is_err() {
        return;
    }
    for suffix in ["-wal", "-shm"] {
        let from = sidecar(path, suffix);
        if from.exists() {
            let _ = std::fs::rename(&from, sidecar(&to, suffix));
        }
    }
    let _ = std::fs::remove_file(path);
    prune(dir, stem);
}

/// Deletes all but the newest [`ARCHIVES`] archives of the board `stem` in
/// `dir`, with their sidecar files. Their names hold the date, so they sort
/// by age.
fn prune(dir: &Path, stem: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut archives: Vec<String> = entries
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|name| {
            name.strip_prefix(stem)
                .and_then(|r| r.strip_prefix('-'))
                .and_then(|r| r.strip_suffix(".db"))
                .is_some_and(|d| d.len() == 8 && d.bytes().all(|b| b.is_ascii_digit()))
        })
        .collect();
    archives.sort();
    let old = archives.len().saturating_sub(ARCHIVES);
    for name in &archives[..old] {
        let p = dir.join(name);
        for suffix in ["-wal", "-shm"] {
            let _ = std::fs::remove_file(sidecar(&p, suffix));
        }
        let _ = std::fs::remove_file(p);
    }
}

/// `path` as one shell word.
fn shell_word(path: &Path) -> String {
    let s = path.to_string_lossy();
    if s.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"/._-+@%:,".contains(&b))
    {
        s.into_owned()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// The task section's line for a board at `path`: where it is, that other
/// sessions may be working on related tasks now, and what it is for.
pub fn line(path: &Path) -> String {
    format!(
        "- Coordination board: `{}`, a SQLite database shared by every session working on this repository, each in its own worktree. Other sessions may be on related tasks right now. Use it to say what you are changing, leave findings others could use and record where your PR stands, and check it before touching shared files. There is no fixed schema: look at what is there (`.tables`) and add what you need. Use `sqlite3 -cmd '.timeout 5000' {}`.",
        path.display(),
        shell_word(path)
    )
}

/// How [`orchestrator_line`] starts: a session that has it in its history
/// was told already.
pub const ORCHESTRATOR_MARK: &str = "Coordination board: the sessions you create";

/// For the session that starts others with create_session: the board at
/// `path` the sessions it creates are told about, and that it can use too.
/// It goes once at the end of its first create_session result, not in its
/// context, which was built before it started coordinating.
pub fn orchestrator_line(path: &Path) -> String {
    format!(
        "{ORCHESTRATOR_MARK} are told about `{}`, a SQLite database shared by every session working on this repository, where they can say what they are changing and leave findings for the others. You can use it too, to assign work or read their notes. There is no fixed schema: look at what is there (`.tables`). Use `sqlite3 -cmd '.timeout 5000' {}`.",
        path.display(),
        shell_word(path)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `AGENTEX_BOARD=on`: the board is opt-in.
    fn on() -> Option<&'static OsStr> {
        Some(OsStr::new("on"))
    }

    fn has_sqlite() -> bool {
        Command::new("sqlite3")
            .arg("-version")
            .output()
            .is_ok_and(|o| o.status.success())
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir = crate::session::test_data_dir().join(format!("board-{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn set_mtime(p: &Path, t: SystemTime) {
        std::fs::File::options()
            .write(true)
            .open(p)
            .unwrap()
            .set_modified(t)
            .unwrap();
    }

    #[test]
    fn worktrees_and_the_main_checkout_share_one_board_in_the_common_dir() {
        let tmp = scratch("share");
        let (main, wt) = crate::worktree::task_fixture(&tmp);
        let common = std::fs::canonicalize(main.join(".git")).unwrap();
        let from_main = path(&main, on()).unwrap();
        std::fs::create_dir(main.join("src")).unwrap();
        assert_eq!(
            std::fs::canonicalize(from_main.parent().unwrap().parent().unwrap()).unwrap(),
            common
        );
        assert!(from_main.ends_with("agentex/board.db"));
        assert_eq!(path(&wt, on()), Some(from_main.clone()));
        assert_eq!(path(&main.join("src"), on()), Some(from_main.clone()));
        assert_eq!(path(&tmp, on()), None, "outside git");
        assert_eq!(path(&wt, Some(OsStr::new("off"))), None);
        assert_eq!(path(&wt, None), None, "off unless asked for");
        assert_eq!(
            path(&wt, Some(OsStr::new("/elsewhere/b.db"))),
            Some(PathBuf::from("/elsewhere/b.db"))
        );
        assert_eq!(
            ensure_with(&wt, Some(OsStr::new("off")), SystemTime::now()),
            None
        );

        if !has_sqlite() {
            return;
        }
        let made = ensure_with(&wt, on(), SystemTime::now()).unwrap();
        assert_eq!(made, from_main);
        let mode = sqlite(&made, "PRAGMA journal_mode;").unwrap();
        assert_eq!(mode.trim(), "wal");
        // Never in the tree, so never committed.
        for dir in [&main, &wt] {
            let status = Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["status", "--porcelain"])
                .output()
                .unwrap();
            assert!(status.stdout.is_empty(), "{dir:?}");
        }
        // A second session reuses it, data included.
        sqlite(
            &made,
            "CREATE TABLE notes(t); INSERT INTO notes VALUES('hi');",
        )
        .unwrap();
        assert_eq!(
            ensure_with(&main, on(), SystemTime::now()),
            Some(made.clone())
        );
        assert_eq!(sqlite(&made, "SELECT t FROM notes;").unwrap().trim(), "hi");
    }

    #[test]
    fn no_board_where_sqlite3_cannot_open_it() {
        if !has_sqlite() {
            return;
        }
        let tmp = scratch("nowal");
        // Not a database: sqlite3 fails, so no board.
        let bad = tmp.join("bad.db");
        std::fs::write(&bad, "not sqlite, long enough to have a header....................................................................................").unwrap();
        assert_eq!(
            ensure_with(&tmp, Some(bad.as_os_str()), SystemTime::now()),
            None
        );
    }

    #[test]
    fn an_idle_board_is_archived_and_the_last_three_archives_kept() {
        if !has_sqlite() {
            return;
        }
        let tmp = scratch("rotate");
        let board = tmp.join(DIR).join(FILE);
        let setting = Some(board.as_os_str());
        let day = Duration::from_secs(24 * 60 * 60);
        let mut now = SystemTime::now();
        let made = ensure_with(&tmp, setting, now).unwrap();
        sqlite(
            &made,
            "CREATE TABLE notes(t); INSERT INTO notes VALUES('old');",
        )
        .unwrap();

        // Written to 13 days ago: still in use.
        let old = now - 13 * day;
        set_mtime(&board, old);
        if sidecar(&board, "-wal").exists() {
            set_mtime(&sidecar(&board, "-wal"), old);
        }
        assert!(!idle(&board, now));
        ensure_with(&tmp, setting, now).unwrap();
        assert_eq!(
            sqlite(&board, "SELECT t FROM notes;").unwrap().trim(),
            "old"
        );

        // Four times idle for 14 days: each time a new board, the last
        // three archives kept.
        let mut dates = Vec::new();
        for round in 0..4 {
            sqlite(
                &board,
                &format!(
                    "CREATE TABLE IF NOT EXISTS notes(t); INSERT INTO notes VALUES('r{round}');"
                ),
            )
            .unwrap();
            let last = now - 14 * day;
            set_mtime(&board, last);
            if sidecar(&board, "-wal").exists() {
                set_mtime(&sidecar(&board, "-wal"), last);
            }
            assert!(idle(&board, now));
            assert_eq!(ensure_with(&tmp, setting, now), Some(board.clone()));
            let tables = sqlite(&board, ".tables").unwrap();
            assert!(tables.trim().is_empty(), "a new, empty board: {tables}");
            let date = chrono::DateTime::<chrono::Local>::from(now).format("%Y%m%d");
            let archived = tmp.join(DIR).join(format!("board-{date}.db"));
            let rows = sqlite(&archived, "SELECT t FROM notes;").unwrap();
            assert!(rows.contains(&format!("r{round}")), "{rows}");
            dates.push(archived);
            now += 15 * day;
        }
        assert!(!dates[0].exists());
        for kept in &dates[1..] {
            assert!(kept.exists(), "{kept:?}");
        }
        let names: Vec<_> = std::fs::read_dir(tmp.join(DIR))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.ends_with(".db"))
            .collect();
        assert_eq!(names.len(), 4, "{names:?}");
    }

    #[test]
    fn the_line_names_the_path_and_what_the_board_is_for() {
        let l = line(Path::new("/repo/.git/agentex/board.db"));
        assert!(l.starts_with("- Coordination board: `/repo/.git/agentex/board.db`"));
        assert!(l.contains("Other sessions may be on related tasks right now."));
        assert!(l.ends_with("`sqlite3 -cmd '.timeout 5000' /repo/.git/agentex/board.db`."));
        assert_eq!(l.lines().count(), 1);
        assert_eq!(crate::prompt::emphasis(&l), None);
        let spaced = line(Path::new("/my repo/.git/agentex/board.db"));
        assert!(spaced.ends_with("'/my repo/.git/agentex/board.db'`."));
        // In the task section only when there is a board.
        let p = Path::new("/repo/.git/agentex/board.db");
        let with = crate::prompt::task_section("t", Some(p));
        assert!(with.ends_with(&format!("\n\n{l}")));
        assert!(!crate::prompt::task_section("t", None).contains("Coordination board"));
    }

    #[test]
    fn the_orchestrator_line_names_the_path_once() {
        let l = orchestrator_line(Path::new("/repo/.git/agentex/board.db"));
        assert!(l.starts_with(ORCHESTRATOR_MARK));
        assert_eq!(l.matches("`/repo/.git/agentex/board.db`").count(), 1);
        assert!(l.ends_with("`sqlite3 -cmd '.timeout 5000' /repo/.git/agentex/board.db`."));
        assert_eq!(l.lines().count(), 1);
        assert_eq!(crate::prompt::emphasis(&l), None);
    }
}
