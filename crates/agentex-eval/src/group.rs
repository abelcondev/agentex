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
//! Arm `e1` is the only one so far: one session per ticket, no
//! orchestrator. `board` picks whether sessions get the board
//! (`AGENTEX_BOARD=on` or `off`; agentex's default is off).

use std::collections::{BTreeMap, BTreeSet};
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

/// How the sessions are started. `e1`: one per ticket, all at once. An
/// orchestrator arm (`e2`, one session given every ticket) comes once
/// `create_session` can make task worktrees.
pub const ARMS: [&str; 1] = ["e1"];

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

/// What one ticket's session and check came to.
struct TicketOutcome {
    status: Option<ExitStatus>,
    wall: Duration,
    stats: stats::SessionStats,
    passed: bool,
    commits: u64,
    uncommitted: u64,
    dir: PathBuf,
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
                if p.is_dir() && !group.tickets.iter().any(|t| p.ends_with(&t.id)) {
                    let _ = std::fs::remove_dir_all(&p);
                }
            }
        }
        Ok(row)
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
        let commit = self.file.group_commit(group);
        let ids: Vec<String> = group.tickets.iter().map(|t| t.id.clone()).collect();
        let s = scratch(&self.opts.repo, &commit, run_dir, &ids)?;
        self.warm_slots(&commit, &s.clone, ids.len())?;
        let (data, config, before) = self.isolate(run_dir)?;
        let timeout = Duration::from_secs(group.timeout_secs.unwrap_or(1800));

        let mut cmds = Vec::new();
        for (slot, ticket) in group.tickets.iter().enumerate() {
            let dir = run_dir.join(&ticket.id);
            std::fs::create_dir_all(&dir)?;
            let prompt = if group.prompt_prefix.is_empty() {
                ticket.prompt.clone()
            } else {
                format!("{}\n\n{}", group.prompt_prefix.trim_end(), ticket.prompt)
            };
            let mut cmd = Command::new(&self.opts.agentex);
            cmd.args(["--provider", &self.opts.provider, "--mode", "bypass"]);
            if let Some(m) = &self.opts.model {
                cmd.args(["--model", m]);
            }
            cmd.args(["-p", &prompt]);
            cmd.env_remove("AGENTEX_PROVIDER")
                .env_remove("AGENTEX_MODEL")
                .env_remove(BOARD_ENV);
            let mut env = vec![
                ("AGENTEX_DATA_DIR", data.to_string_lossy().into_owned()),
                ("AGENTEX_CONFIG_DIR", config.to_string_lossy().into_owned()),
                (
                    "CARGO_TARGET_DIR",
                    self.slot_target(slot)?.to_string_lossy().into_owned(),
                ),
                // origin is the run's bare repository; GitHub stays out.
                ("GH_TOKEN", "agentex-eval-disabled".into()),
            ];
            // The board is opt-in in agentex: each arm says so explicitly.
            env.push((
                BOARD_ENV,
                if g.board == Board::Off { "off" } else { "on" }.into(),
            ));
            cmds.push((cmd, s.worktrees[slot].clone(), dir.join("agent.log"), env));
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

        let mut outcomes = Vec::new();
        for ((slot, ticket), ran) in group.tickets.iter().enumerate().zip(ran) {
            let (status, wall) = ran?;
            let wt = &s.worktrees[slot];
            let dir = run_dir.join(&ticket.id);
            let st = match stats::find_run_session(&data, &before, wt)? {
                Some((path, session)) => {
                    std::fs::copy(path, dir.join("session.json"))?;
                    stats::stats(&session)
                }
                None => stats::SessionStats::default(),
            };
            let answer = dir.join("answer.txt");
            std::fs::write(&answer, &st.answer)?;
            // The check and the merge see the branch as committed.
            let dirty = git(wt, &["status", "--porcelain"])?;
            let uncommitted = dirty.lines().count() as u64;
            if uncommitted > 0 {
                std::fs::write(dir.join("uncommitted.txt"), &dirty)?;
                git_as(
                    wt,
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
            let commits = git(wt, &["rev-list", "--count", &format!("{}..HEAD", s.base)])?
                .parse()
                .unwrap_or(0);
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
                wt,
                &dir.join("check.log"),
                &env,
                Duration::from_secs(1200),
            )?;
            outcomes.push(TicketOutcome {
                status,
                wall,
                stats: st,
                passed: check.is_some_and(|c| c.success()),
                commits,
                uncommitted,
                dir,
            });
        }

        // What the branches changed, against the base.
        let pattern = group
            .duplicate_pattern
            .as_deref()
            .map(Regex::new)
            .transpose()?;
        let mut changed = Vec::new();
        for (ticket, o) in group.tickets.iter().zip(&outcomes) {
            let diff = if o.commits > 0 {
                git(
                    &s.clone,
                    &[
                        "diff",
                        "-U0",
                        "--no-color",
                        "--no-ext-diff",
                        &s.base,
                        &ticket.id,
                    ],
                )?
            } else {
                String::new()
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

        // Merge in ticket order; a conflict is recorded, aborted, skipped.
        let mut merge_log = Vec::new();
        for (ticket, o) in group.tickets.iter().zip(&outcomes) {
            if o.commits == 0 {
                row.empty_branches += 1;
                merge_log.push(format!("{}: no commit", ticket.id));
                continue;
            }
            match git_as(&s.clone, &["merge", "--no-edit", "-q", &ticket.id]) {
                Ok(_) => {
                    row.merged += 1;
                    merge_log.push(format!("{}: merged", ticket.id));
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
                    merge_log.push(format!("{}: conflict, skipped ({e:#})", ticket.id));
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

        // Ticket rows and the totals.
        let mut tickets = Vec::new();
        let mut cost = None::<f64>;
        for (ticket, o) in group.tickets.iter().zip(outcomes) {
            let model = if o.stats.model.is_empty() {
                self.opts.model.clone().unwrap_or_default()
            } else {
                o.stats.model.clone()
            };
            let c = self.file.price(&model, &self.opts.provider).map(|p| {
                p.cost(
                    o.stats.input_tokens,
                    o.stats.cache_read_tokens,
                    o.stats.output_tokens,
                )
            });
            if let Some(c) = c {
                cost = Some(cost.unwrap_or(0.0) + c);
            }
            if row.model.is_empty() {
                row.model = model.clone();
            }
            let timed_out = o.status.is_none();
            row.tickets_passed += u64::from(o.passed && !timed_out);
            row.input_tokens += o.stats.input_tokens;
            row.output_tokens += o.stats.output_tokens;
            row.cache_read_tokens += o.stats.cache_read_tokens;
            row.board_calls += o.stats.board_calls;
            row.wall_secs = row.wall_secs.max(o.wall.as_secs_f64());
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
        row.cost_usd = cost;
        row.success = row.tickets_passed == row.tickets
            && row.conflicts == 0
            && row.empty_branches == 0
            && row.merge_check_ok;
        row.status = if row.success { "ok" } else { "failed" }.into();
        Ok(tickets)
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
                "  {}: {}/{} tickets passed, {} merged, {} conflicted [{}], merge check {}, helper in {} branch(es), {} hunk overlap(s), board {} call(s) {}, {:.0}s, cost {}  [{}]",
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
    fn board_switch_parses() {
        assert_eq!(Board::parse("off").unwrap(), Board::Off);
        assert_eq!(Board::parse("on").unwrap().name(), "on");
        assert!(Board::parse("yes").is_err());
    }
}
