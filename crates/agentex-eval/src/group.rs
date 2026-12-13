//! Cross-session groups (issue #228): several tickets on one commit, each
//! worked on at the same time by its own task session, then merged.
//!
//! A group run makes a scratch clone of the repository at the group's
//! commit, whose `origin` is a local bare repository (pushes land there,
//! `gh` is disabled), and one worktree per ticket on a branch marked as an
//! agentex task branch, so every session is a real task session. Then it
//! runs one `agentex -p` per ticket concurrently, checks each branch, merges
//! them in ticket order and runs the group's `merge_check`. Nothing touches
//! the source repository, and the coordination board, which lives in the
//! git common dir, is the clone's own.
//!
//! Arm `e1`: one session per ticket, no orchestrator. Arm `e2`: one
//! orchestrator session in the clone, given every ticket, which starts the
//! task sessions itself (create_session with worktree isolation); each
//! ticket's branch is found from the created session whose first prompt
//! names it. `board` picks whether sessions get the board
//! (`AGENTEX_BOARD=on` or `off`; agentex's default is off).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use regex::Regex;

use crate::db::{self, GroupRow, RunRow};
use crate::run::{RunOptions, Runner, git, shell, slug, spawn_logged};
use crate::stats;
use crate::tasks::Group;

/// Whether the sessions of a group run get the coordination board.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Board {
    On,
    Off,
}

impl Board {
    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "on" => Ok(Self::On),
            "off" => Ok(Self::Off),
            _ => bail!("--board is on or off, not {s:?}"),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::On => "on",
            Self::Off => "off",
        }
    }
}

/// How the sessions are started. `e1`: one per ticket, all at once, no
/// orchestrator. `e2`: one orchestrator session given every ticket, which
/// starts a task session per ticket with create_session.
pub const ARMS: [&str; 2] = ["e1", "e2"];

#[derive(Clone, Debug)]
pub struct GroupOptions {
    /// Group ids to run; all when empty.
    pub only: Vec<String>,
    pub board: Board,
    pub arm: String,
}

/// The env var that turns the board on or off.
const BOARD_ENV: &str = "AGENTEX_BOARD";

const IDENTITY: [&str; 4] = [
    "-c",
    "user.name=agentex-eval",
    "-c",
    "user.email=eval@localhost",
];

/// git with an identity, for commands that make commits.
fn git_as(dir: &Path, args: &[&str]) -> Result<String> {
    let mut all = IDENTITY.to_vec();
    all.extend_from_slice(args);
    git(dir, &all)
}

fn path_str(p: &Path) -> Result<&str> {
    p.to_str().context("utf-8 path")
}

/// The clone and its worktrees.
struct Scratch {
    clone: PathBuf,
    base: String,
    /// One per ticket, in order.
    worktrees: Vec<PathBuf>,
}

/// Clones `repo` into `run_dir` at `commit`, with a bare `origin` there
/// too, and adds a task worktree per ticket.
fn scratch(repo: &Path, commit: &str, run_dir: &Path, tickets: &[String]) -> Result<Scratch> {
    let name = repo
        .canonicalize()?
        .file_name()
        .map(|n| slug(&n.to_string_lossy()))
        .unwrap_or_else(|| "repo".into());
    let clone = run_dir.join(&name);
    let out = Command::new("git")
        .args([
            "clone",
            "-q",
            "--no-hardlinks",
            "--no-checkout",
            "--no-tags",
        ])
        .arg(repo)
        .arg(&clone)
        .stdin(Stdio::null())
        .output()
        .context("running git clone")?;
    if !out.status.success() {
        bail!(
            "git clone {}: {}",
            repo.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    git(&clone, &["checkout", "-q", "-B", "main", commit])?;
    // The clone's other branch: the source's checked-out one, if not main.
    for b in git(
        &clone,
        &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
    )?
    .lines()
    {
        if b != "main" {
            git(&clone, &["branch", "-q", "-D", b])?;
        }
    }
    let origin = run_dir.join("origin.git");
    git(run_dir, &["init", "-q", "--bare", path_str(&origin)?])?;
    git(&origin, &["symbolic-ref", "HEAD", "refs/heads/main"])?;
    git(&clone, &["remote", "set-url", "origin", path_str(&origin)?])?;
    git(&clone, &["push", "-q", "origin", "main"])?;
    git(&clone, &["fetch", "-q", "--prune", "origin"])?;
    git(&clone, &["remote", "set-head", "origin", "main"])?;
    git(
        &clone,
        &["branch", "-q", "--set-upstream-to=origin/main", "main"],
    )?;
    // The source's other branches and later history (hidden tests, other
    // work) must not stay reachable from the clone.
    git(&clone, &["reflog", "expire", "--expire=now", "--all"])?;
    git(&clone, &["gc", "-q", "--prune=now"])?;
    let base = git(&clone, &["rev-parse", "HEAD"])?;
    let mut worktrees = Vec::new();
    for id in tickets {
        let path = run_dir.join(format!("{name}-{id}"));
        git(
            &clone,
            &[
                "worktree",
                "add",
                "-q",
                "--no-track",
                "-b",
                id,
                path_str(&path)?,
                "main",
            ],
        )?;
        // What `agentex --task` and the app's "New task in worktree" set:
        // the session treats the folder as a task (TASK section, board).
        git(
            &clone,
            &["config", &format!("branch.{id}.agentex-task"), "true"],
        )?;
        worktrees.push(path.canonicalize()?);
    }
    Ok(Scratch {
        clone: clone.canonicalize()?,
        base,
        worktrees,
    })
}

/// Changed line ranges per file of a `git diff -U0`, as `[start, end)` in
/// the old file; an insertion after line `n` is `[n, n + 1)`, so it meets a
/// change of the next line as git's merge does.
pub fn hunks(diff: &str) -> BTreeMap<String, Vec<(u64, u64)>> {
    let mut out: BTreeMap<String, Vec<(u64, u64)>> = BTreeMap::new();
    let mut file = None;
    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("diff --git a/") {
            file = rest.split(" b/").next().map(String::from);
        } else if let Some(rest) = line.strip_prefix("@@ -")
            && let Some(f) = &file
        {
            let old = rest.split(' ').next().unwrap_or("");
            let (start, count) = match old.split_once(',') {
                Some((s, c)) => (s.parse().unwrap_or(0), c.parse().unwrap_or(1)),
                None => (old.parse().unwrap_or(0), 1),
            };
            out.entry(f.clone())
                .or_default()
                .push((start, start + u64::max(count, 1)));
        }
    }
    out
}

/// Overlapping or touching hunk pairs between two branches' hunks.
pub fn overlaps(
    a: &BTreeMap<String, Vec<(u64, u64)>>,
    b: &BTreeMap<String, Vec<(u64, u64)>>,
) -> u64 {
    let mut n = 0;
    for (file, ha) in a {
        let Some(hb) = b.get(file) else { continue };
        for (s1, e1) in ha {
            for (s2, e2) in hb {
                if s1 <= e2 && s2 <= e1 {
                    n += 1;
                }
            }
        }
    }
    n
}

/// Whether some added line of `diff` matches `pattern`.
pub fn adds_match(diff: &str, pattern: &Regex) -> bool {
    diff.lines()
        .filter(|l| l.starts_with('+') && !l.starts_with("+++"))
        .any(|l| pattern.is_match(&l[1..]))
}

/// Tables and their row counts in the board at `path`, and a compact copy
/// of it at `keep`.
fn board_tables(path: &Path, keep: &Path) -> Result<Vec<(String, u64)>> {
    let db = rusqlite::Connection::open(path)?;
    db.busy_timeout(Duration::from_secs(5))?;
    let names: Vec<String> = db
        .prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'
             ORDER BY name",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::new();
    for name in names {
        let rows: i64 = db.query_row(
            &format!("SELECT COUNT(*) FROM \"{}\"", name.replace('"', "\"\"")),
            [],
            |r| r.get(0),
        )?;
        out.push((name, rows as u64));
    }
    let _ = std::fs::remove_file(keep);
    db.execute("VACUUM INTO ?1", [path_str(keep)?])?;
    Ok(out)
}

/// e2's `cargo`, first on the orchestrator's PATH: every git worktree gets
/// a cargo target dir of its own, from the warmed slots, the first to ask
/// the next one, recorded in a map (`<toplevel>\t<slot>`). Created sessions
/// run in the orchestrator's process, so they can't each get their own
/// `CARGO_TARGET_DIR`; sharing one makes cargo take one worktree's build
/// for another's (its freshness check goes by mtime). A target dir the
/// session chose itself is kept.
const CARGO_SHIM: &str = r#"#!/bin/bash
if [ -z "$CARGO_TARGET_DIR" ]; then
  top=$(git rev-parse --show-toplevel 2>/dev/null || pwd)
  map="$AGENTEX_EVAL_SLOT_MAP"
  until mkdir "$map.lock" 2>/dev/null; do sleep 0.1; done
  slot=$(awk -F'\t' -v t="$top" '$1 == t { print $2 }' "$map")
  if [ -z "$slot" ]; then
    n=$(wc -l < "$map" | tr -d ' ')
    slot=$(( n % AGENTEX_EVAL_SLOTS ))
    printf '%s\t%s\n' "$top" "$slot" >> "$map"
  fi
  rmdir "$map.lock"
  export CARGO_TARGET_DIR="$AGENTEX_EVAL_SLOT_PREFIX$slot"
fi
exec "$AGENTEX_EVAL_CARGO" "$@"
"#;

/// The slot e2's `cargo` gave the worktree at `top`, from its map.
fn mapped_slot(map: &str, top: &Path) -> Option<usize> {
    map.lines().find_map(|l| {
        let (path, slot) = l.split_once('\t')?;
        (Path::new(path) == top).then(|| slot.trim().parse().ok())?
    })
}

/// What one ticket's session and check came to.
struct TicketOutcome {
    status: Option<ExitStatus>,
    wall: Duration,
    stats: stats::SessionStats,
    passed: bool,
    commits: u64,
    uncommitted: u64,
    dir: PathBuf,
    /// The ticket's branch in the clone; `None` when no session worked on
    /// it (e2: the orchestrator started none for it).
    branch: Option<String>,
}

/// A ticket's session once the sessions ran: where it worked and on which
/// branch, before the check.
struct Worked {
    status: Option<ExitStatus>,
    wall: Duration,
    stats: stats::SessionStats,
    /// Its worktree and branch, when a session worked on the ticket.
    place: Option<(PathBuf, String)>,
}

/// What every session of a run spent, and the orchestrator's share (e2).
#[derive(Default)]
struct Totals {
    sessions: Vec<stats::SessionStats>,
    wall: Duration,
    orchestrator: Option<stats::SessionStats>,
}

/// The ticket a created session's first prompt is about: the id that
/// appears first in it (the longest at the same place, so `a-b` beats
/// `a`). `None` when it names none.
pub fn match_ticket(prompt: &str, ids: &[String]) -> Option<usize> {
    ids.iter()
        .enumerate()
        .filter_map(|(i, id)| {
            let at = prompt.match_indices(id.as_str()).find(|(at, _)| {
                // A whole id, not part of a longer word.
                let before = prompt[..*at].chars().next_back();
                let after = prompt[at + id.len()..].chars().next();
                let word = |c: Option<char>| {
                    c.is_some_and(|c| c.is_alphanumeric() || c == '-' || c == '_')
                };
                !word(before) && !word(after)
            })?;
            Some((at.0, std::cmp::Reverse(id.len()), i))
        })
        .min()
        .map(|(_, _, i)| i)
}

/// The e2 orchestrator's prompt: every ticket, and a neutral instruction to
/// get them done with one task session each. It says nothing about how the
/// sessions should coordinate; the ticket id line is only so the runner
/// can tell which session worked on which ticket.
pub fn e2_prompt(group: &Group) -> String {
    let mut out = String::new();
    if !group.prompt_prefix.is_empty() {
        out.push_str(group.prompt_prefix.trim_end());
        out.push_str("\n\n");
    }
    out.push_str(&format!(
        "Get these {} tickets done in this repository. Start one task session per ticket, each in its own worktree (create_session with isolation \"worktree\"), and see each one through. Begin each session's prompt with a line `Ticket: <id>` naming its ticket.",
        group.tickets.len()
    ));
    for t in &group.tickets {
        out.push_str(&format!("\n\n## Ticket `{}`\n\n{}", t.id, t.prompt.trim()));
    }
    out
}

impl Runner<'_> {
    /// The cargo target dir of the `slot`th ticket: one each, so concurrent
    /// sessions don't wait on each other's build lock; kept between runs.
    fn slot_target(&self, slot: usize) -> Result<PathBuf> {
        Ok(self
            .opts
            .work
            .canonicalize()?
            .join(format!("cargo-target-slot{slot}")))
    }

    fn warm_slots(&mut self, commit: &str, clone: &Path, slots: usize) -> Result<()> {
        let Some(warmup) = self.file.warmup.clone() else {
            return Ok(());
        };
        for slot in 0..slots {
            if !self.warmed.insert(format!("{commit}#slot{slot}")) {
                continue;
            }
            let target = self.slot_target(slot)?;
            eprintln!("  warming up {} at {commit} (untimed)...", target.display());
            let log = self
                .opts
                .work
                .join(format!("warmup-{}-slot{slot}.log", slug(commit)));
            let env = [("CARGO_TARGET_DIR", target.to_string_lossy().into_owned())];
            let (status, _) = shell(&warmup, clone, &log, &env, Duration::from_secs(3600))?;
            if !status.is_some_and(|s| s.success()) {
                bail!("warmup failed, see {}", log.display());
            }
        }
        Ok(())
    }

    /// Runs `group` once and records it and its tickets.
    pub fn run_group(
        &mut self,
        db: &rusqlite::Connection,
        group: &Group,
        g: &GroupOptions,
        repeat: u32,
    ) -> Result<GroupRow> {
        let run_dir = self.opts.work.canonicalize()?.join("runs").join(format!(
            "{}-group-{}-{}-{}-{repeat}",
            chrono::Local::now().format("%Y%m%d-%H%M%S"),
            slug(&group.id),
            slug(&self.opts.provider),
            g.board.name()
        ));
        std::fs::create_dir_all(&run_dir)?;
        let mut row = GroupRow {
            started_at: db::now(),
            group_id: group.id.clone(),
            arm: g.arm.clone(),
            board: g.board.name().into(),
            provider: self.opts.provider.clone(),
            engine: self.engine().into(),
            model: self.opts.model.clone().unwrap_or_default(),
            label: self.opts.label.clone(),
            harness_rev: self.rev().into(),
            group_commit: self.file.group_commit(group),
            repeat,
            status: "error".into(),
            tickets: group.tickets.len() as u64,
            run_dir: run_dir.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let result = self.group_in(group, g, &run_dir, &mut row);
        let tickets = match result {
            Ok(t) => t,
            Err(e) => {
                std::fs::write(run_dir.join("error.txt"), format!("{e:#}"))?;
                row.status = "error".into();
                row.success = false;
                Vec::new()
            }
        };
        let id = db::insert_group_run(db, &row)?;
        for mut t in tickets {
            t.group_run_id = Some(id);
            db::insert_run(db, &t)?;
        }
        if !self.opts.keep {
            for e in std::fs::read_dir(&run_dir)?.flatten() {
                let p = e.path();
                // Logs, sessions and the board copy stay; the clone, its
                // worktrees, origin and the data copy go.
                let logs =
                    p.ends_with("orchestrator") || group.tickets.iter().any(|t| p.ends_with(&t.id));
                if p.is_dir() && !logs {
                    let _ = std::fs::remove_dir_all(&p);
                }
            }
        }
        Ok(row)
    }

    /// The command of one `agentex -p` session of a group run, and its
    /// environment.
    fn session_cmd(
        &self,
        prompt: &str,
        g: &GroupOptions,
        data: &Path,
        config: &Path,
        slot: usize,
    ) -> Result<(Command, Vec<(&'static str, String)>)> {
        let mut cmd = Command::new(&self.opts.agentex);
        cmd.args(["--provider", &self.opts.provider, "--mode", "bypass"]);
        if let Some(m) = &self.opts.model {
            cmd.args(["--model", m]);
        }
        cmd.args(["-p", prompt]);
        cmd.env_remove("AGENTEX_PROVIDER")
            .env_remove("AGENTEX_MODEL")
            .env_remove(BOARD_ENV);
        let env = vec![
            ("AGENTEX_DATA_DIR", data.to_string_lossy().into_owned()),
            ("AGENTEX_CONFIG_DIR", config.to_string_lossy().into_owned()),
            (
                "CARGO_TARGET_DIR",
                self.slot_target(slot)?.to_string_lossy().into_owned(),
            ),
            // origin is the run's bare repository; GitHub stays out.
            ("GH_TOKEN", "agentex-eval-disabled".into()),
            // The board is opt-in in agentex: each arm says so explicitly.
            (
                BOARD_ENV,
                if g.board == Board::Off { "off" } else { "on" }.into(),
            ),
        ];
        Ok((cmd, env))
    }

    /// Arm e1: one session per ticket in the ticket's worktree, all at once.
    #[allow(clippy::too_many_arguments)]
    fn run_e1(
        &self,
        group: &Group,
        g: &GroupOptions,
        s: &Scratch,
        run_dir: &Path,
        data: &Path,
        config: &Path,
        before: &HashSet<String>,
        timeout: Duration,
    ) -> Result<(Vec<Worked>, Totals)> {
        let mut cmds = Vec::new();
        for (slot, ticket) in group.tickets.iter().enumerate() {
            let prompt = if group.prompt_prefix.is_empty() {
                ticket.prompt.clone()
            } else {
                format!("{}\n\n{}", group.prompt_prefix.trim_end(), ticket.prompt)
            };
            let (cmd, env) = self.session_cmd(&prompt, g, data, config, slot)?;
            let log = run_dir.join(&ticket.id).join("agent.log");
            cmds.push((cmd, s.worktrees[slot].clone(), log, env));
        }
        eprintln!(
            "  {} session(s) at once, board {}",
            cmds.len(),
            g.board.name()
        );
        let ran: Vec<Result<(Option<ExitStatus>, Duration)>> = std::thread::scope(|scope| {
            let handles: Vec<_> = cmds
                .into_iter()
                .map(|(cmd, wt, log, env)| {
                    scope.spawn(move || spawn_logged(cmd, &wt, &log, &env, timeout))
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .unwrap_or_else(|_| Err(anyhow!("a session thread panicked")))
                })
                .collect()
        });
        let mut worked = Vec::new();
        let mut totals = Totals::default();
        for ((slot, ticket), ran) in group.tickets.iter().enumerate().zip(ran) {
            let (status, wall) = ran?;
            let wt = &s.worktrees[slot];
            let st = match stats::find_run_session(data, before, wt)? {
                Some((path, session)) => {
                    std::fs::copy(path, run_dir.join(&ticket.id).join("session.json"))?;
                    stats::stats(&session)
                }
                None => stats::SessionStats::default(),
            };
            totals.sessions.push(st.clone());
            totals.wall = totals.wall.max(wall);
            worked.push(Worked {
                status,
                wall,
                stats: st,
                place: Some((wt.clone(), ticket.id.clone())),
            });
        }
        Ok((worked, totals))
    }

    /// Arm e2: one orchestrator session in the clone, given every ticket,
    /// which starts task sessions itself. Each ticket's session is the
    /// created session whose first prompt names it; its branch is the one
    /// checked out in its worktree.
    #[allow(clippy::too_many_arguments)]
    fn run_e2(
        &self,
        group: &Group,
        g: &GroupOptions,
        s: &Scratch,
        run_dir: &Path,
        data: &Path,
        config: &Path,
        before: &HashSet<String>,
        timeout: Duration,
    ) -> Result<(Vec<Worked>, Totals)> {
        let dir = run_dir.join("orchestrator");
        std::fs::create_dir_all(&dir)?;
        let prompt = e2_prompt(group);
        std::fs::write(dir.join("prompt.txt"), &prompt)?;
        let (mut cmd, mut env) = self.session_cmd(&prompt, g, data, config, 0)?;
        // A target dir per worktree, through a cargo of its own (see
        // CARGO_SHIM); the clone has slot 0.
        env.retain(|(k, _)| *k != "CARGO_TARGET_DIR");
        cmd.env_remove("CARGO_TARGET_DIR");
        let bin = run_dir.join("bin");
        std::fs::create_dir_all(&bin)?;
        let shim = bin.join("cargo");
        std::fs::write(&shim, CARGO_SHIM)?;
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755))?;
        }
        let real = Command::new("bash")
            .args(["-c", "command -v cargo"])
            .output()
            .context("finding cargo")?;
        let real = String::from_utf8_lossy(&real.stdout).trim().to_string();
        if real.is_empty() {
            bail!("cargo is not on PATH");
        }
        let map = run_dir.join("cargo-slots.tsv");
        std::fs::write(&map, format!("{}\t0\n", s.clone.display()))?;
        let prefix = self.slot_target(0)?.to_string_lossy().into_owned();
        env.push(("AGENTEX_EVAL_CARGO", real));
        env.push(("AGENTEX_EVAL_SLOT_MAP", map.to_string_lossy().into_owned()));
        env.push((
            "AGENTEX_EVAL_SLOT_PREFIX",
            prefix.trim_end_matches('0').to_string(),
        ));
        env.push(("AGENTEX_EVAL_SLOTS", (group.tickets.len() + 1).to_string()));
        env.push((
            "PATH",
            format!(
                "{}:{}",
                bin.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        ));
        // Its task worktrees stay in the run dir.
        let worktrees = run_dir.join("worktrees");
        std::fs::create_dir_all(&worktrees)?;
        env.push((
            "AGENTEX_WORKTREES_DIR",
            worktrees.canonicalize()?.to_string_lossy().into_owned(),
        ));
        eprintln!(
            "  one orchestrator for {} tickets, board {}",
            group.tickets.len(),
            g.board.name()
        );
        // Its sessions run in its process, so it gets the time of all of
        // them: twice a session's.
        let (status, wall) =
            spawn_logged(cmd, &s.clone, &dir.join("agent.log"), &env, timeout * 2)?;

        let ids: Vec<String> = group.tickets.iter().map(|t| t.id.clone()).collect();
        let mut totals = Totals {
            wall,
            ..Default::default()
        };
        // ticket → (commits, created_at, stats, worktree, branch)
        type Pick = (u64, u64, stats::SessionStats, PathBuf, String);
        let mut picks: Vec<Option<Pick>> = vec![None; ids.len()];
        let mut map = Vec::new();
        for (path, session) in stats::new_sessions(data, before)? {
            let st = stats::stats(&session);
            totals.sessions.push(st.clone());
            let same = |p: &Path| p.canonicalize().ok().as_deref() == Some(s.clone.as_path());
            // The orchestrator: the session in the clone nobody created.
            if same(&session.cwd) && !session.coordinated {
                if totals.orchestrator.is_none() {
                    std::fs::copy(&path, dir.join("session.json"))?;
                    totals.orchestrator = Some(st);
                }
                continue;
            }
            let prompt = stats::first_prompt(&session);
            let ticket = match_ticket(&prompt, &ids);
            let wt = session.cwd.clone();
            let branch = git(&wt, &["rev-parse", "--abbrev-ref", "HEAD"]).ok();
            map.push(format!(
                "{}\t{}\t{}\t{}",
                session.id,
                ticket.map_or("-", |i| ids[i].as_str()),
                branch.as_deref().unwrap_or("-"),
                wt.display()
            ));
            let (Some(i), Some(branch)) = (ticket, branch) else {
                continue;
            };
            if branch == "HEAD" {
                continue;
            }
            std::fs::copy(
                &path,
                run_dir
                    .join(&ids[i])
                    .join(format!("session-{}.json", session.id)),
            )?;
            let commits = git(
                &s.clone,
                &["rev-list", "--count", &format!("{}..{branch}", s.base)],
            )
            .ok()
            .and_then(|n| n.parse().ok())
            .unwrap_or(0);
            // The session that got furthest, the latest of those.
            let better = picks[i]
                .as_ref()
                .is_none_or(|p| (commits, session.created_at) > (p.0, p.1));
            if better {
                picks[i] = Some((commits, session.created_at, st, wt, branch));
            }
        }
        std::fs::write(
            run_dir.join("sessions.tsv"),
            format!("session\tticket\tbranch\tworktree\n{}\n", map.join("\n")),
        )?;
        let worked = picks
            .into_iter()
            .map(|p| match p {
                Some((_, _, st, wt, branch)) => Worked {
                    status,
                    wall,
                    stats: st,
                    place: Some((wt, branch)),
                },
                None => Worked {
                    status,
                    wall,
                    stats: stats::SessionStats::default(),
                    place: None,
                },
            })
            .collect();
        Ok((worked, totals))
    }

    fn group_in(
        &mut self,
        group: &Group,
        g: &GroupOptions,
        run_dir: &Path,
        row: &mut GroupRow,
    ) -> Result<Vec<RunRow>> {
        if !ARMS.contains(&g.arm.as_str()) {
            bail!("arm {} is not supported (only {})", g.arm, ARMS.join(", "));
        }
        let e2 = g.arm == "e2";
        let commit = self.file.group_commit(group);
        let ids: Vec<String> = group.tickets.iter().map(|t| t.id.clone()).collect();
        // e2's orchestrator makes the worktrees itself.
        let s = scratch(
            &self.opts.repo,
            &commit,
            run_dir,
            if e2 { &[] } else { &ids },
        )?;
        // e2: one more, for the orchestrator's clone.
        let slots = if e2 { ids.len() + 1 } else { ids.len() };
        self.warm_slots(&commit, &s.clone, slots)?;
        let (data, config, before) = self.isolate(run_dir)?;
        let timeout = Duration::from_secs(group.timeout_secs.unwrap_or(1800));
        for ticket in &group.tickets {
            std::fs::create_dir_all(run_dir.join(&ticket.id))?;
        }
        let (worked, totals) = if e2 {
            self.run_e2(group, g, &s, run_dir, &data, &config, &before, timeout)?
        } else {
            self.run_e1(group, g, &s, run_dir, &data, &config, &before, timeout)?
        };

        // e2: the slot each worktree built in, so its check builds there
        // too, and no two checks share one (cargo would take one's build
        // for the other's).
        let slot_map = std::fs::read_to_string(run_dir.join("cargo-slots.tsv")).unwrap_or_default();
        let mut used = BTreeSet::new();
        let mut outcomes = Vec::new();
        for ((slot, ticket), w) in group.tickets.iter().enumerate().zip(worked) {
            let dir = run_dir.join(&ticket.id);
            let answer = dir.join("answer.txt");
            std::fs::write(&answer, &w.stats.answer)?;
            let Some((wt, branch)) = w.place.filter(|(wt, _)| wt.is_dir()) else {
                outcomes.push(TicketOutcome {
                    status: w.status,
                    wall: w.wall,
                    stats: w.stats,
                    passed: false,
                    commits: 0,
                    uncommitted: 0,
                    dir,
                    branch: None,
                });
                continue;
            };
            // The check and the merge see the branch as committed.
            let dirty = git(&wt, &["status", "--porcelain"])?;
            let uncommitted = dirty.lines().count() as u64;
            if uncommitted > 0 {
                std::fs::write(dir.join("uncommitted.txt"), &dirty)?;
                git_as(
                    &wt,
                    &[
                        "stash",
                        "push",
                        "-q",
                        "-u",
                        "-m",
                        "agentex-eval: left uncommitted",
                    ],
                )?;
            }
            let commits = git(&wt, &["rev-list", "--count", &format!("{}..HEAD", s.base)])?
                .parse()
                .unwrap_or(0);
            let slot = if e2 {
                let top = git(&wt, &["rev-parse", "--show-toplevel"])
                    .map(PathBuf::from)
                    .unwrap_or(wt.clone());
                mapped_slot(&slot_map, &top)
                    .filter(|s| *s != 0 && !used.contains(s))
                    .or_else(|| (1..=ids.len()).find(|s| !used.contains(s)))
                    .unwrap_or(slot + 1)
            } else {
                slot
            };
            used.insert(slot);
            let env = [
                (
                    "CARGO_TARGET_DIR",
                    self.slot_target(slot)?.to_string_lossy().into_owned(),
                ),
                (
                    "EVAL_TASKS_DIR",
                    self.file.dir.to_string_lossy().into_owned(),
                ),
                ("EVAL_ANSWER", answer.to_string_lossy().into_owned()),
                ("EVAL_BASE", s.base.clone()),
            ];
            let (check, _) = shell(
                &ticket.check,
                &wt,
                &dir.join("check.log"),
                &env,
                Duration::from_secs(1200),
            )?;
            outcomes.push(TicketOutcome {
                status: w.status,
                wall: w.wall,
                stats: w.stats,
                passed: check.is_some_and(|c| c.success()),
                commits,
                uncommitted,
                dir,
                branch: Some(branch),
            });
        }

        // What the branches changed, against the base.
        let pattern = group
            .duplicate_pattern
            .as_deref()
            .map(Regex::new)
            .transpose()?;
        let mut changed = Vec::new();
        for o in &outcomes {
            let diff = match &o.branch {
                Some(b) if o.commits > 0 => git(
                    &s.clone,
                    &["diff", "-U0", "--no-color", "--no-ext-diff", &s.base, b],
                )?,
                _ => String::new(),
            };
            std::fs::write(o.dir.join("branch.diff"), &diff)?;
            if pattern.as_ref().is_some_and(|p| adds_match(&diff, p)) {
                row.helper_branches += 1;
            }
            changed.push(hunks(&diff));
        }
        let mut files: BTreeMap<&str, u64> = BTreeMap::new();
        for h in &changed {
            for f in h.keys() {
                *files.entry(f).or_default() += 1;
            }
        }
        row.shared_files = files.values().filter(|n| **n > 1).count() as u64;
        for i in 0..changed.len() {
            for j in i + 1..changed.len() {
                row.hunk_overlaps += overlaps(&changed[i], &changed[j]);
            }
        }

        // Merge in ticket order onto the base, whatever the clone's main
        // became (an e2 orchestrator may have worked there); a conflict is
        // recorded, aborted, skipped.
        let leftover = git(&s.clone, &["status", "--porcelain"])?;
        if !leftover.is_empty() {
            std::fs::write(run_dir.join("clone-uncommitted.txt"), &leftover)?;
            git_as(
                &s.clone,
                &["stash", "push", "-q", "-u", "-m", "agentex-eval"],
            )?;
        }
        // e2: what the orchestrator itself made of main, if it worked
        // there (merged the branches, say), checked like the merge.
        git(&s.clone, &["checkout", "-q", "main"])?;
        row.main_commits = git(
            &s.clone,
            &["rev-list", "--count", &format!("{}..main", s.base)],
        )?
        .parse()
        .unwrap_or(0);
        if row.main_commits > 0 {
            let env = [
                (
                    "CARGO_TARGET_DIR",
                    self.slot_target(0)?.to_string_lossy().into_owned(),
                ),
                (
                    "EVAL_TASKS_DIR",
                    self.file.dir.to_string_lossy().into_owned(),
                ),
                ("EVAL_BASE", s.base.clone()),
            ];
            let (check, _) = shell(
                &group.merge_check,
                &s.clone,
                &run_dir.join("main_check.log"),
                &env,
                Duration::from_secs(1200),
            )?;
            row.main_check_ok = check.is_some_and(|c| c.success());
        }
        git(&s.clone, &["checkout", "-q", "-B", "eval-merge", &s.base])?;
        let mut merge_log = Vec::new();
        for (ticket, o) in group.tickets.iter().zip(&outcomes) {
            let Some(branch) = o.branch.as_deref().filter(|_| o.commits > 0) else {
                row.empty_branches += 1;
                merge_log.push(format!("{}: no commit", ticket.id));
                continue;
            };
            match git_as(&s.clone, &["merge", "--no-edit", "-q", branch]) {
                Ok(_) => {
                    row.merged += 1;
                    merge_log.push(format!("{}: merged {branch}", ticket.id));
                }
                Err(e) => {
                    row.conflicts += 1;
                    let files = git(&s.clone, &["diff", "--name-only", "--diff-filter=U"])
                        .unwrap_or_default();
                    let files: BTreeSet<&str> = files.lines().collect();
                    if files.is_empty() {
                        row.conflicted_files.push(format!("{}:?", ticket.id));
                    }
                    for f in &files {
                        row.conflicted_files.push(format!("{}:{f}", ticket.id));
                    }
                    let _ = git(&s.clone, &["merge", "--abort"]);
                    merge_log.push(format!(
                        "{}: conflict merging {branch}, skipped ({e:#})",
                        ticket.id
                    ));
                }
            }
        }
        std::fs::write(run_dir.join("merge.log"), merge_log.join("\n") + "\n")?;
        let env = [
            (
                "CARGO_TARGET_DIR",
                self.slot_target(0)?.to_string_lossy().into_owned(),
            ),
            (
                "EVAL_TASKS_DIR",
                self.file.dir.to_string_lossy().into_owned(),
            ),
            ("EVAL_BASE", s.base.clone()),
        ];
        let (check, _) = shell(
            &group.merge_check,
            &s.clone,
            &run_dir.join("merge_check.log"),
            &env,
            Duration::from_secs(1200),
        )?;
        row.merge_check_ok = check.is_some_and(|c| c.success());

        // The board the sessions shared, if they made one.
        let common = git(
            &s.clone,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?;
        let board = Path::new(&common).join("agentex/board.db");
        if board.exists() {
            match board_tables(&board, &run_dir.join("board.db")) {
                Ok(tables) => {
                    row.board_tables = tables.len() as u64;
                    row.board_rows = tables.iter().map(|t| t.1).sum();
                    row.board_summary = tables
                        .iter()
                        .map(|(t, n)| format!("{t}:{n}"))
                        .collect::<Vec<_>>()
                        .join(",");
                }
                Err(e) => row.board_summary = format!("unreadable: {e}"),
            }
        }

        // Ticket rows.
        let mut tickets = Vec::new();
        for (ticket, o) in group.tickets.iter().zip(outcomes) {
            let model = if o.stats.model.is_empty() {
                self.opts.model.clone().unwrap_or_default()
            } else {
                o.stats.model.clone()
            };
            let c = self.cost(&o.stats);
            if row.model.is_empty() {
                row.model = model.clone();
            }
            let timed_out = o.status.is_none();
            row.tickets_passed += u64::from(o.passed && !timed_out);
            if o.uncommitted > 0 {
                eprintln!(
                    "  {}: {} uncommitted file(s) left, stashed before the check",
                    ticket.id, o.uncommitted
                );
            }
            tickets.push(RunRow {
                started_at: row.started_at.clone(),
                task: format!("{}/{}", group.id, ticket.id),
                kind: "group".into(),
                provider: self.opts.provider.clone(),
                engine: self.engine().into(),
                model,
                label: self.opts.label.clone(),
                harness_rev: self.rev().into(),
                task_commit: commit.clone(),
                repeat: row.repeat,
                status: if timed_out {
                    "timeout"
                } else if o.passed {
                    "ok"
                } else {
                    "failed"
                }
                .into(),
                success: o.passed && !timed_out,
                agent_exit: o.status.and_then(|s| s.code()),
                cost_usd: c,
                input_tokens: o.stats.input_tokens,
                output_tokens: o.stats.output_tokens,
                cache_read_tokens: o.stats.cache_read_tokens,
                cache_hit_rate: o.stats.cache_hit_rate(),
                wall_secs: o.wall.as_secs_f64(),
                subagents: o.stats.subagents,
                tool_calls: o.stats.tool_calls,
                session_id: (!o.stats.session_id.is_empty()).then(|| o.stats.session_id.clone()),
                run_dir: o.dir.to_string_lossy().into_owned(),
                board_calls: o.stats.board_calls,
                group_run_id: None,
            });
        }

        // The totals: every session of the run.
        let mut cost = None::<f64>;
        for st in &totals.sessions {
            if let Some(c) = self.cost(st) {
                cost = Some(cost.unwrap_or(0.0) + c);
            }
            row.input_tokens += st.input_tokens;
            row.output_tokens += st.output_tokens;
            row.cache_read_tokens += st.cache_read_tokens;
            row.board_calls += st.board_calls;
        }
        row.sessions = totals.sessions.len() as u64;
        if let Some(o) = &totals.orchestrator {
            row.orchestrator_output_tokens = o.output_tokens;
            row.wait_calls = o.wait_calls;
        }
        row.wall_secs = totals.wall.as_secs_f64();
        row.cost_usd = cost;
        row.success = row.tickets_passed == row.tickets
            && row.conflicts == 0
            && row.empty_branches == 0
            && row.merge_check_ok;
        row.status = if row.success { "ok" } else { "failed" }.into();
        Ok(tickets)
    }

    /// A session's estimated cost, from its model's price.
    fn cost(&self, st: &stats::SessionStats) -> Option<f64> {
        let model = if st.model.is_empty() {
            self.opts.model.clone().unwrap_or_default()
        } else {
            st.model.clone()
        };
        self.file
            .price(&model, &self.opts.provider)
            .map(|p| p.cost(st.input_tokens, st.cache_read_tokens, st.output_tokens))
    }
}

/// Runs every selected group `repeat` times; prints a line per run.
pub fn run_groups(opts: &RunOptions, g: &GroupOptions) -> Result<Vec<GroupRow>> {
    let mut runner = Runner::new(opts)?;
    let groups: Vec<Group> = runner
        .file
        .select_groups(&g.only)?
        .into_iter()
        .cloned()
        .collect();
    let db = db::open(&opts.db)?;
    db::touch_label(&db, &opts.label, opts.note.as_deref())?;
    eprintln!(
        "{} group(s) x {} on {} ({}), arm {}, board {}, harness {}, label {}",
        groups.len(),
        opts.repeat,
        opts.provider,
        runner.engine(),
        g.arm,
        g.board.name(),
        runner.rev(),
        opts.label
    );
    let mut out = Vec::new();
    for repeat in 1..=opts.repeat {
        for group in &groups {
            eprintln!("- group {} #{repeat}", group.id);
            let r = runner.run_group(&db, group, g, repeat)?;
            eprintln!(
                "  {}: {}/{} tickets passed, {} merged, {} conflicted [{}], merge check {}, helper in {} branch(es), {} hunk overlap(s), board {} call(s) {}, {} session(s), main +{} commit(s) check {}, {:.0}s, cost {}  [{}]",
                r.status,
                r.tickets_passed,
                r.tickets,
                r.merged,
                r.conflicts,
                r.conflicted_files.join(", "),
                if r.merge_check_ok { "ok" } else { "failed" },
                r.helper_branches,
                r.hunk_overlaps,
                r.board_calls,
                r.board_summary,
                r.sessions,
                r.main_commits,
                if r.main_check_ok { "ok" } else { "-" },
                r.wall_secs,
                r.cost_usd.map_or("?".into(), |c| format!("${c:.4}")),
                r.run_dir
            );
            if r.status == "error"
                && let Ok(e) = std::fs::read_to_string(Path::new(&r.run_dir).join("error.txt"))
            {
                eprintln!("  error: {e}");
            }
            out.push(r);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIFF: &str = "diff --git a/src/a.rs b/src/a.rs
index 1..2 100644
--- a/src/a.rs
+++ b/src/a.rs
@@ -10,2 +10,3 @@ fn x() {
-old
-old
+new
+fn fmt_duration(secs: u64) -> String {
+}
@@ -40,0 +42 @@
+inserted
diff --git a/b.txt b/b.txt
@@ -1 +1 @@
-x
+y
";

    #[test]
    fn hunks_are_old_side_ranges() {
        let h = hunks(DIFF);
        assert_eq!(h["src/a.rs"], vec![(10, 12), (40, 41)]);
        assert_eq!(h["b.txt"], vec![(1, 2)]);
    }

    #[test]
    fn overlapping_and_touching_hunks_count() {
        let a = hunks(DIFF);
        let b = hunks(
            "diff --git a/src/a.rs b/src/a.rs\n@@ -12 +12 @@\n-a\n+b\n@@ -30 +30 @@\n-c\n+d\n@@ -41,0 +42 @@\n+e\n",
        );
        // 10..12 touches 12; 40..41 touches 41..42; 30 is alone.
        assert_eq!(overlaps(&a, &b), 2);
        let far = hunks("diff --git a/src/a.rs b/src/a.rs\n@@ -20 +20 @@\n-a\n+b\n");
        assert_eq!(overlaps(&a, &far), 0);
        assert_eq!(overlaps(&a, &hunks("")), 0);
    }

    #[test]
    fn helper_is_found_in_added_lines_only() {
        let p = Regex::new(r"fn\s+\w*(dur|elapsed)\w*\s*[<(]").unwrap();
        assert!(adds_match(DIFF, &p));
        let removed = "--- a/x\n+++ b/x\n-fn fmt_duration(s: u64) {}\n+other\n";
        assert!(!adds_match(removed, &p));
    }

    #[test]
    fn a_session_is_matched_to_the_ticket_its_prompt_names_first() {
        let ids: Vec<String> = ["status-stash", "status-task-elapsed", "status"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            match_ticket("Ticket: status-stash\n\nShow stash entries", &ids),
            Some(0)
        );
        // A whole id: `status` inside `status-task-elapsed` is not `status`.
        assert_eq!(
            match_ticket("Ticket: status-task-elapsed (see status-stash)", &ids),
            Some(1)
        );
        assert_eq!(match_ticket("Fix the status card", &ids), Some(2));
        assert_eq!(match_ticket("Ticket: statuses", &ids), None);
        assert_eq!(match_ticket("", &ids), None);
    }

    #[test]
    fn the_e2_prompt_lists_every_ticket_after_the_prefix() {
        let group: Group = toml::from_str(
            r#"
            id = "g"
            prompt_prefix = "Unattended."
            merge_check = "true"
            [[ticket]]
            id = "a"
            prompt = "Do a."
            check = "true"
            [[ticket]]
            id = "b"
            prompt = "Do b."
            check = "true"
            "#,
        )
        .unwrap();
        let p = e2_prompt(&group);
        assert!(p.starts_with("Unattended.\n\nGet these 2 tickets done"));
        assert!(p.contains("isolation \"worktree\""));
        assert!(p.contains("`Ticket: <id>`"));
        assert!(p.ends_with("## Ticket `a`\n\nDo a.\n\n## Ticket `b`\n\nDo b."));
        assert!(!p.to_lowercase().contains("board"));
    }

    #[test]
    fn board_switch_parses() {
        assert_eq!(Board::parse("off").unwrap(), Board::Off);
        assert_eq!(Board::parse("on").unwrap().name(), "on");
        assert!(Board::parse("yes").is_err());
    }
}
