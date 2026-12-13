//! The results database: one row per eval run, one per group run (its
//! tickets are runs too), plus how agent commits were verified.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS runs (
    id INTEGER PRIMARY KEY,
    started_at TEXT NOT NULL,
    task TEXT NOT NULL,
    kind TEXT NOT NULL,
    provider TEXT NOT NULL,
    engine TEXT NOT NULL,
    model TEXT NOT NULL,
    label TEXT NOT NULL,
    harness_rev TEXT NOT NULL,
    task_commit TEXT NOT NULL,
    repeat INTEGER NOT NULL,
    -- ok | failed | timeout | error
    status TEXT NOT NULL,
    success INTEGER NOT NULL,
    agent_exit INTEGER,
    cost_usd REAL,
    input_tokens INTEGER NOT NULL,
    output_tokens INTEGER NOT NULL,
    cache_read_tokens INTEGER NOT NULL,
    cache_hit_rate REAL,
    wall_secs REAL NOT NULL,
    subagents INTEGER NOT NULL,
    tool_calls INTEGER NOT NULL,
    session_id TEXT,
    run_dir TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS runs_label ON runs(label, task, provider);
CREATE TABLE IF NOT EXISTS labels (
    label TEXT PRIMARY KEY,
    note TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS group_runs (
    id INTEGER PRIMARY KEY,
    started_at TEXT NOT NULL,
    group_id TEXT NOT NULL,
    -- always 'e1': one session per ticket, all at once
    arm TEXT NOT NULL,
    -- unused: the coordination board was tried and removed (#228); rows
    -- since then have 'off' here and 0 or '' in the board_* columns
    board TEXT NOT NULL,
    provider TEXT NOT NULL,
    engine TEXT NOT NULL,
    model TEXT NOT NULL,
    label TEXT NOT NULL,
    harness_rev TEXT NOT NULL,
    group_commit TEXT NOT NULL,
    repeat INTEGER NOT NULL,
    -- ok | failed | error
    status TEXT NOT NULL,
    -- every ticket check, every merge and merge_check passed
    success INTEGER NOT NULL,
    tickets INTEGER NOT NULL,
    tickets_passed INTEGER NOT NULL,
    -- branches merged cleanly / that conflicted / with no commit
    merged INTEGER NOT NULL,
    conflicts INTEGER NOT NULL,
    empty_branches INTEGER NOT NULL,
    -- comma-separated, as ticket:path
    conflicted_files TEXT NOT NULL,
    merge_check_ok INTEGER NOT NULL,
    -- branches whose added lines match the group's duplicate_pattern
    helper_branches INTEGER NOT NULL,
    -- files changed by two branches or more, and overlapping or adjacent
    -- hunk pairs between branches (against the base)
    shared_files INTEGER NOT NULL,
    hunk_overlaps INTEGER NOT NULL,
    input_tokens INTEGER NOT NULL,
    output_tokens INTEGER NOT NULL,
    cache_read_tokens INTEGER NOT NULL,
    cost_usd REAL,
    -- the longest session
    wall_secs REAL NOT NULL,
    -- unused since the board was removed (#228), see `board`
    board_calls INTEGER NOT NULL,
    board_tables INTEGER NOT NULL,
    board_rows INTEGER NOT NULL,
    -- table:rows, comma-separated
    board_summary TEXT NOT NULL,
    run_dir TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS group_runs_label ON group_runs(label, group_id, provider);
CREATE TABLE IF NOT EXISTS commit_verifications (
    id INTEGER PRIMARY KEY,
    repo TEXT NOT NULL,
    commit_sha TEXT NOT NULL,
    method TEXT NOT NULL CHECK (method IN ('tests', 'verify', 'review', 'none')),
    detail TEXT NOT NULL DEFAULT '',
    source TEXT NOT NULL DEFAULT 'manual',
    recorded_at TEXT NOT NULL,
    UNIQUE (repo, commit_sha, method)
);
";

pub const METHODS: [&str; 4] = ["tests", "verify", "review", "none"];

/// `$AGENTEX_EVAL_DB`, or `~/.local/share/agentex-evals/evals.sqlite`
/// (beside agentex's data dir, never inside it).
pub fn default_path() -> PathBuf {
    std::env::var_os("AGENTEX_EVAL_DB")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            dirs::home_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".local/share/agentex-evals/evals.sqlite")
        })
}

pub fn open(path: &Path) -> Result<Connection> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let db = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
    db.execute_batch(SCHEMA)?;
    migrate(&db)?;
    Ok(db)
}

/// Columns added to `runs` after its first release. Databases from before
/// the board's removal (#228) also have `board_calls`, unused, with a
/// default.
const RUN_COLUMNS: [(&str, &str); 1] = [
    // The group run a ticket's run belongs to; NULL for tasks.
    ("group_run_id", "INTEGER"),
];

/// Columns added to `group_runs` after its first release. Databases from
/// before the orchestrator arm's removal (#269) also have
/// `orchestrator_output_tokens`, `wait_calls`, `main_commits` and
/// `main_check_ok`, unused, with defaults.
const GROUP_COLUMNS: [(&str, &str); 1] = [
    // Sessions the run saved: one per ticket.
    ("sessions", "INTEGER NOT NULL DEFAULT 0"),
];

fn migrate(db: &Connection) -> Result<()> {
    for (table, columns) in [
        ("runs", &RUN_COLUMNS[..]),
        ("group_runs", &GROUP_COLUMNS[..]),
    ] {
        let have: Vec<String> = db
            .prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for (name, kind) in columns {
            if !have.iter().any(|h| h == name) {
                db.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {name} {kind}"))?;
            }
        }
    }
    Ok(())
}

pub fn now() -> String {
    chrono::Local::now()
        .format("%Y-%m-%dT%H:%M:%S%z")
        .to_string()
}

#[derive(Debug, Clone, PartialEq)]
pub struct RunRow {
    pub started_at: String,
    pub task: String,
    pub kind: String,
    pub provider: String,
    pub engine: String,
    pub model: String,
    pub label: String,
    pub harness_rev: String,
    pub task_commit: String,
    pub repeat: u32,
    pub status: String,
    pub success: bool,
    pub agent_exit: Option<i32>,
    pub cost_usd: Option<f64>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_hit_rate: Option<f64>,
    pub wall_secs: f64,
    pub subagents: u64,
    pub tool_calls: u64,
    pub session_id: Option<String>,
    pub run_dir: String,
    pub group_run_id: Option<i64>,
}

pub fn insert_run(db: &Connection, r: &RunRow) -> Result<i64> {
    db.execute(
        "INSERT INTO runs (started_at, task, kind, provider, engine, model, label, harness_rev,
            task_commit, repeat, status, success, agent_exit, cost_usd, input_tokens,
            output_tokens, cache_read_tokens, cache_hit_rate, wall_secs, subagents, tool_calls,
            session_id, run_dir, group_run_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
            ?18, ?19, ?20, ?21, ?22, ?23, ?24)",
        params![
            r.started_at,
            r.task,
            r.kind,
            r.provider,
            r.engine,
            r.model,
            r.label,
            r.harness_rev,
            r.task_commit,
            r.repeat,
            r.status,
            r.success,
            r.agent_exit,
            r.cost_usd,
            r.input_tokens as i64,
            r.output_tokens as i64,
            r.cache_read_tokens as i64,
            r.cache_hit_rate,
            r.wall_secs,
            r.subagents as i64,
            r.tool_calls as i64,
            r.session_id,
            r.run_dir,
            r.group_run_id,
        ],
    )?;
    Ok(db.last_insert_rowid())
}

/// One run of a group, as stored in `group_runs`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GroupRow {
    pub started_at: String,
    pub group_id: String,
    pub arm: String,
    pub provider: String,
    pub engine: String,
    pub model: String,
    pub label: String,
    pub harness_rev: String,
    pub group_commit: String,
    pub repeat: u32,
    pub status: String,
    pub success: bool,
    pub tickets: u64,
    pub tickets_passed: u64,
    pub merged: u64,
    pub conflicts: u64,
    pub empty_branches: u64,
    pub conflicted_files: Vec<String>,
    pub merge_check_ok: bool,
    pub helper_branches: u64,
    pub shared_files: u64,
    pub hunk_overlaps: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cost_usd: Option<f64>,
    pub wall_secs: f64,
    pub run_dir: String,
    pub sessions: u64,
}

pub fn insert_group_run(db: &Connection, g: &GroupRow) -> Result<i64> {
    // The board columns are NOT NULL without a default in existing
    // databases, so they get fixed values.
    db.execute(
        "INSERT INTO group_runs (started_at, group_id, arm, board, provider, engine, model, label,
            harness_rev, group_commit, repeat, status, success, tickets, tickets_passed, merged,
            conflicts, empty_branches, conflicted_files, merge_check_ok, helper_branches,
            shared_files, hunk_overlaps, input_tokens, output_tokens, cache_read_tokens, cost_usd,
            wall_secs, board_calls, board_tables, board_rows, board_summary, run_dir, sessions)
         VALUES (?1, ?2, ?3, 'off', ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16,
            ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, 0, 0, 0, '', ?28, ?29)",
        params![
            g.started_at,
            g.group_id,
            g.arm,
            g.provider,
            g.engine,
            g.model,
            g.label,
            g.harness_rev,
            g.group_commit,
            g.repeat,
            g.status,
            g.success,
            g.tickets as i64,
            g.tickets_passed as i64,
            g.merged as i64,
            g.conflicts as i64,
            g.empty_branches as i64,
            g.conflicted_files.join(","),
            g.merge_check_ok,
            g.helper_branches as i64,
            g.shared_files as i64,
            g.hunk_overlaps as i64,
            g.input_tokens as i64,
            g.output_tokens as i64,
            g.cache_read_tokens as i64,
            g.cost_usd,
            g.wall_secs,
            g.run_dir,
            g.sessions as i64,
        ],
    )?;
    Ok(db.last_insert_rowid())
}

/// Records `label` the first time it is used; a later note replaces it.
pub fn touch_label(db: &Connection, label: &str, note: Option<&str>) -> Result<()> {
    db.execute(
        "INSERT INTO labels (label, note, created_at) VALUES (?1, ?2, ?3)
         ON CONFLICT(label) DO UPDATE SET note = CASE WHEN ?2 = '' THEN note ELSE ?2 END",
        params![label, note.unwrap_or(""), now()],
    )?;
    Ok(())
}

/// Averages of one label's runs of one task on one provider.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Summary {
    pub runs: u64,
    pub successes: u64,
    pub cost_usd: Option<f64>,
    pub output_tokens: f64,
    pub wall_secs: f64,
    pub cache_hit_rate: Option<f64>,
    pub subagents: f64,
    pub revs: String,
}

/// One line of a comparison: (task, provider) and both labels' summaries.
pub type Comparison = Vec<(String, String, Option<Summary>, Option<Summary>)>;

fn summaries(db: &Connection, label: &str) -> Result<Vec<(String, String, Summary)>> {
    let mut stmt = db.prepare(
        "SELECT task, provider, COUNT(*), SUM(success), AVG(cost_usd), AVG(output_tokens),
            AVG(wall_secs),
            CASE WHEN SUM(input_tokens + cache_read_tokens) > 0
                THEN CAST(SUM(cache_read_tokens) AS REAL) / SUM(input_tokens + cache_read_tokens)
            END,
            AVG(subagents), GROUP_CONCAT(DISTINCT harness_rev)
         FROM runs WHERE label = ?1 AND status != 'error' AND group_run_id IS NULL
         GROUP BY task, provider ORDER BY task, provider",
    )?;
    let rows = stmt.query_map([label], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            Summary {
                runs: r.get::<_, i64>(2)? as u64,
                successes: r.get::<_, i64>(3)? as u64,
                cost_usd: r.get(4)?,
                output_tokens: r.get(5)?,
                wall_secs: r.get(6)?,
                cache_hit_rate: r.get(7)?,
                subagents: r.get(8)?,
                revs: r.get(9)?,
            },
        ))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Per task and provider: `base` against `other`.
pub fn compare(db: &Connection, base: &str, other: &str) -> Result<Comparison> {
    let a = summaries(db, base)?;
    let b = summaries(db, other)?;
    if a.is_empty() && b.is_empty() {
        bail!("no runs labeled {base} or {other}");
    }
    let mut keys: Vec<(String, String)> = a
        .iter()
        .chain(&b)
        .map(|(t, p, _)| (t.clone(), p.clone()))
        .collect();
    keys.sort();
    keys.dedup();
    let find = |v: &[(String, String, Summary)], t: &str, p: &str| {
        v.iter()
            .find(|(vt, vp, _)| vt == t && vp == p)
            .map(|(_, _, s)| s.clone())
    };
    Ok(keys
        .into_iter()
        .map(|(t, p)| {
            let sa = find(&a, &t, &p);
            let sb = find(&b, &t, &p);
            (t, p, sa, sb)
        })
        .collect())
}

/// Totals of a comparison per provider, as one more summary per label.
fn totals(rows: &Comparison) -> Vec<(String, Summary, Summary)> {
    let mut providers: Vec<String> = rows.iter().map(|r| r.1.clone()).collect();
    providers.sort();
    providers.dedup();
    providers
        .into_iter()
        .map(|p| {
            let pick = |second: bool| {
                let list: Vec<&Summary> = rows
                    .iter()
                    .filter(|r| r.1 == p)
                    .filter_map(|r| if second { r.3.as_ref() } else { r.2.as_ref() })
                    .collect();
                sum(&list)
            };
            (p.clone(), pick(false), pick(true))
        })
        .collect()
}

/// Run-weighted totals: success count, mean per run of the rest.
fn sum(list: &[&Summary]) -> Summary {
    let runs: u64 = list.iter().map(|s| s.runs).sum();
    if runs == 0 {
        return Summary::default();
    }
    let w = |f: &dyn Fn(&Summary) -> f64| {
        list.iter().map(|s| f(s) * s.runs as f64).sum::<f64>() / runs as f64
    };
    let opt = |f: &dyn Fn(&Summary) -> Option<f64>| {
        let have: Vec<_> = list
            .iter()
            .filter_map(|s| f(s).map(|v| (v, s.runs)))
            .collect();
        let n: u64 = have.iter().map(|h| h.1).sum();
        (n > 0).then(|| have.iter().map(|(v, r)| v * *r as f64).sum::<f64>() / n as f64)
    };
    Summary {
        runs,
        successes: list.iter().map(|s| s.successes).sum(),
        cost_usd: opt(&|s| s.cost_usd),
        output_tokens: w(&|s| s.output_tokens),
        wall_secs: w(&|s| s.wall_secs),
        cache_hit_rate: opt(&|s| s.cache_hit_rate),
        subagents: w(&|s| s.subagents),
        revs: String::new(),
    }
}

fn cell(s: &Option<Summary>, f: impl Fn(&Summary) -> String) -> String {
    s.as_ref().map_or("-".into(), f)
}

fn pair(a: &Option<Summary>, b: &Option<Summary>, f: impl Fn(&Summary) -> String) -> String {
    format!("{} → {}", cell(a, &f), cell(b, &f))
}

fn line(name: &str, provider: &str, a: &Option<Summary>, b: &Option<Summary>) -> String {
    format!(
        "{name:<28} {provider:<12} {:>11} {:>17} {:>15} {:>13} {:>11} {:>9}",
        pair(a, b, |s| format!("{}/{}", s.successes, s.runs)),
        pair(a, b, |s| s
            .cost_usd
            .map_or("?".into(), |c| format!("${c:.3}"))),
        pair(a, b, |s| format!("{:.0}", s.output_tokens)),
        pair(a, b, |s| format!("{:.0}s", s.wall_secs)),
        pair(a, b, |s| s
            .cache_hit_rate
            .map_or("?".into(), |c| format!("{:.0}%", c * 100.0))),
        pair(a, b, |s| format!("{:.1}", s.subagents)),
    )
}

/// The comparison as plain-text tables (means per run): tasks, then
/// groups when either label has group runs.
pub fn report(db: &Connection, base: &str, other: &str) -> Result<String> {
    let groups = group_report(db, base, other)?;
    let tasks = match compare(db, base, other) {
        Ok(_) => Some(task_report(db, base, other)?),
        Err(e) if groups.is_none() => return Err(e),
        Err(_) => None,
    };
    Ok([tasks, groups]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n\n"))
}

/// Means of one label's runs of one group on one provider.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GroupSummary {
    pub runs: u64,
    pub successes: u64,
    pub tickets: f64,
    pub tickets_passed: f64,
    pub conflicts: f64,
    /// Runs where more than one branch wrote the shared helper.
    pub duplicated: u64,
    pub hunk_overlaps: f64,
    pub cost_usd: Option<f64>,
    pub output_tokens: f64,
    pub wall_secs: f64,
}

fn group_summaries(db: &Connection, label: &str) -> Result<Vec<(String, String, GroupSummary)>> {
    let mut stmt = db.prepare(
        "SELECT group_id, provider, COUNT(*), SUM(success), AVG(tickets), AVG(tickets_passed),
            AVG(conflicts), SUM(helper_branches > 1), AVG(hunk_overlaps), AVG(cost_usd),
            AVG(output_tokens), AVG(wall_secs)
         FROM group_runs WHERE label = ?1 AND status != 'error'
         GROUP BY group_id, provider ORDER BY group_id, provider",
    )?;
    let rows = stmt.query_map([label], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            GroupSummary {
                runs: r.get::<_, i64>(2)? as u64,
                successes: r.get::<_, i64>(3)? as u64,
                tickets: r.get(4)?,
                tickets_passed: r.get(5)?,
                conflicts: r.get(6)?,
                duplicated: r.get::<_, i64>(7)? as u64,
                hunk_overlaps: r.get(8)?,
                cost_usd: r.get(9)?,
                output_tokens: r.get(10)?,
                wall_secs: r.get(11)?,
            },
        ))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Groups of `base` against `other`; `None` when neither has a group run.
pub fn group_report(db: &Connection, base: &str, other: &str) -> Result<Option<String>> {
    let a = group_summaries(db, base)?;
    let b = group_summaries(db, other)?;
    if a.is_empty() && b.is_empty() {
        return Ok(None);
    }
    let mut keys: Vec<(String, String)> = a
        .iter()
        .chain(&b)
        .map(|(g, p, _)| (g.clone(), p.clone()))
        .collect();
    keys.sort();
    keys.dedup();
    let find = |v: &[(String, String, GroupSummary)], g: &str, p: &str| {
        v.iter()
            .find(|(vg, vp, _)| vg == g && vp == p)
            .map(|(_, _, s)| s.clone())
    };
    let mut out = vec![
        format!("groups: {base} → {other} (means per group run)"),
        format!(
            "{:<20} {:<10} {:>9} {:>13} {:>13} {:>9} {:>11} {:>17} {:>15} {:>13}",
            "group",
            "provider",
            "success",
            "tickets ok",
            "conflicts",
            "dup",
            "overlaps",
            "cost",
            "output tok",
            "wall"
        ),
    ];
    for (g, p) in keys {
        let (sa, sb) = (find(&a, &g, &p), find(&b, &g, &p));
        let pair = |f: &dyn Fn(&GroupSummary) -> String| {
            format!(
                "{} → {}",
                sa.as_ref().map_or("-".into(), f),
                sb.as_ref().map_or("-".into(), f)
            )
        };
        out.push(format!(
            "{g:<20} {p:<10} {:>9} {:>13} {:>13} {:>9} {:>11} {:>17} {:>15} {:>13}",
            pair(&|s| format!("{}/{}", s.successes, s.runs)),
            pair(&|s| format!("{:.1}/{:.0}", s.tickets_passed, s.tickets)),
            pair(&|s| format!("{:.1}", s.conflicts)),
            pair(&|s| format!("{}/{}", s.duplicated, s.runs)),
            pair(&|s| format!("{:.1}", s.hunk_overlaps)),
            pair(&|s| s.cost_usd.map_or("?".into(), |c| format!("${c:.3}"))),
            pair(&|s| format!("{:.0}", s.output_tokens)),
            pair(&|s| format!("{:.0}s", s.wall_secs)),
        ));
    }
    out.push(
        "conflicts: branches that conflicted on merge; dup: runs where several branches wrote the shared helper; overlaps: overlapping hunk pairs between branches".into(),
    );
    for label in [base, other] {
        let errors: i64 = db.query_row(
            "SELECT COUNT(*) FROM group_runs WHERE label = ?1 AND status = 'error'",
            [label],
            |r| r.get(0),
        )?;
        if errors > 0 {
            out.push(format!(
                "{label}: {errors} group run(s) left out: the runner failed (see error.txt in their run dirs)"
            ));
        }
    }
    Ok(Some(out.join("\n")))
}

fn task_report(db: &Connection, base: &str, other: &str) -> Result<String> {
    let rows = compare(db, base, other)?;
    let mut out = vec![
        format!("{base} → {other} (means per run)"),
        format!(
            "{:<28} {:<12} {:>11} {:>17} {:>15} {:>13} {:>11} {:>9}",
            "task", "provider", "success", "cost", "output tok", "wall", "cache hit", "subagents"
        ),
    ];
    for (task, provider, a, b) in &rows {
        out.push(line(task, provider, a, b));
    }
    for (provider, a, b) in totals(&rows) {
        out.push(line("TOTAL", &provider, &Some(a), &Some(b)));
    }
    let revs = |label: &str, second: bool| {
        let mut v: Vec<String> = rows
            .iter()
            .filter_map(|r| if second { r.3.as_ref() } else { r.2.as_ref() })
            .flat_map(|s| s.revs.split(',').map(String::from).collect::<Vec<_>>())
            .collect();
        v.sort();
        v.dedup();
        format!("{label}: harness {}", v.join(", "))
    };
    out.push(revs(base, false));
    out.push(revs(other, true));
    for label in [base, other] {
        let errors: i64 = db.query_row(
            "SELECT COUNT(*) FROM runs WHERE label = ?1 AND status = 'error'
             AND group_run_id IS NULL",
            [label],
            |r| r.get(0),
        )?;
        if errors > 0 {
            out.push(format!(
                "{label}: {errors} run(s) left out: the runner failed before or after the agent (see error.txt in their run dirs)"
            ));
        }
    }
    Ok(out.join("\n"))
}

/// Labels with their run counts and notes.
pub fn labels(db: &Connection) -> Result<Vec<String>> {
    let mut stmt = db.prepare(
        "SELECT l.label, l.note, COUNT(r.id), SUM(r.success), GROUP_CONCAT(DISTINCT r.provider)
         FROM labels l LEFT JOIN runs r ON r.label = l.label
         GROUP BY l.label ORDER BY l.created_at",
    )?;
    let rows = stmt.query_map([], |r| {
        let label: String = r.get(0)?;
        let note: String = r.get(1)?;
        let runs: i64 = r.get(2)?;
        let ok: Option<i64> = r.get(3)?;
        let providers: Option<String> = r.get(4)?;
        Ok(format!(
            "{label:<24} {runs:>4} runs, {:>4} ok  {:<24} {note}",
            ok.unwrap_or(0),
            providers.unwrap_or_default()
        ))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn record_verification(
    db: &Connection,
    repo: &str,
    commit: &str,
    method: &str,
    detail: &str,
    source: &str,
) -> Result<()> {
    if !METHODS.contains(&method) {
        bail!(
            "unknown verification {method:?}: use {}",
            METHODS.join(", ")
        );
    }
    db.execute(
        "INSERT INTO commit_verifications (repo, commit_sha, method, detail, source, recorded_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(repo, commit_sha, method) DO UPDATE SET detail = ?4, source = ?5",
        params![repo, commit, method, detail, source, now()],
    )?;
    Ok(())
}

/// How `commit` was verified: its methods, `none` included.
pub fn verifications(db: &Connection, repo: &str, commit: &str) -> Result<Vec<String>> {
    let mut stmt = db.prepare(
        "SELECT method FROM commit_verifications WHERE repo = ?1 AND commit_sha = ?2
         ORDER BY method",
    )?;
    let rows = stmt.query_map(params![repo, commit], |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Whether `commit` has a verification other than `none`.
pub fn is_verified(db: &Connection, repo: &str, commit: &str) -> Result<bool> {
    Ok(db
        .query_row(
            "SELECT 1 FROM commit_verifications
             WHERE repo = ?1 AND commit_sha = ?2 AND method != 'none' LIMIT 1",
            params![repo, commit],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(task: &str, label: &str, success: bool, cost: f64, cache: u64) -> RunRow {
        RunRow {
            started_at: now(),
            task: task.into(),
            kind: "bug".into(),
            provider: "deepseek".into(),
            engine: "agentex".into(),
            model: "deepseek-flash".into(),
            label: label.into(),
            harness_rev: "abc".into(),
            task_commit: "def".into(),
            repeat: 1,
            status: if success { "ok" } else { "failed" }.into(),
            success,
            agent_exit: Some(0),
            cost_usd: Some(cost),
            input_tokens: 100,
            output_tokens: 10,
            cache_read_tokens: cache,
            cache_hit_rate: None,
            wall_secs: 5.0,
            subagents: 1,
            tool_calls: 3,
            session_id: None,
            run_dir: "/tmp".into(),
            group_run_id: None,
        }
    }

    #[test]
    fn compares_two_labels_per_task_and_provider() {
        let db = open(Path::new(":memory:")).unwrap();
        touch_label(&db, "base", Some("baseline")).unwrap();
        insert_run(&db, &row("t1", "base", true, 0.01, 300)).unwrap();
        insert_run(&db, &row("t1", "base", false, 0.03, 100)).unwrap();
        insert_run(&db, &row("t1", "new", true, 0.01, 900)).unwrap();
        insert_run(&db, &row("t2", "new", true, 0.02, 0)).unwrap();
        let mut broken = row("t2", "new", false, 0.0, 0);
        broken.status = "error".into();
        insert_run(&db, &broken).unwrap();
        let rows = compare(&db, "base", "new").unwrap();
        assert_eq!(rows.len(), 2);
        let (_, _, a, b) = &rows[0];
        let a = a.as_ref().unwrap();
        assert_eq!((a.runs, a.successes), (2, 1));
        assert!((a.cost_usd.unwrap() - 0.02).abs() < 1e-9);
        // Token-weighted: 400 cached of 600.
        assert!((a.cache_hit_rate.unwrap() - 400.0 / 600.0).abs() < 1e-9);
        assert_eq!(b.as_ref().unwrap().successes, 1);
        assert!(rows[1].2.is_none());
        let text = report(&db, "base", "new").unwrap();
        assert!(text.contains("1/2 → 1/1"), "{text}");
        assert!(text.contains("TOTAL"), "{text}");
        assert!(text.contains("new: 1 run(s) left out"), "{text}");
        assert!(compare(&db, "x", "y").is_err());
        assert_eq!(labels(&db).unwrap().len(), 1);
    }

    fn group(label: &str, success: bool, helper_branches: u64) -> GroupRow {
        GroupRow {
            started_at: now(),
            group_id: "g".into(),
            arm: "e1".into(),
            provider: "deepseek".into(),
            label: label.into(),
            status: if success { "ok" } else { "failed" }.into(),
            success,
            tickets: 4,
            tickets_passed: if success { 4 } else { 3 },
            conflicts: if success { 0 } else { 1 },
            helper_branches,
            hunk_overlaps: 2,
            cost_usd: Some(0.5),
            output_tokens: 1000,
            wall_secs: 60.0,
            ..Default::default()
        }
    }

    #[test]
    fn group_runs_report_beside_tasks_and_stay_out_of_task_totals() {
        let db = open(Path::new(":memory:")).unwrap();
        let off = insert_group_run(&db, &group("off", false, 2)).unwrap();
        insert_group_run(&db, &group("on", true, 1)).unwrap();
        insert_group_run(&db, &group("on", true, 1)).unwrap();
        let mut ticket = row("g/t1", "off", true, 0.1, 0);
        ticket.group_run_id = Some(off);
        insert_run(&db, &ticket).unwrap();
        // Only group runs: the task table is left out, the group one shows.
        let text = report(&db, "off", "on").unwrap();
        assert!(!text.contains("TOTAL"), "{text}");
        assert!(text.contains("0/1 → 2/2"), "{text}");
        assert!(text.contains("1/1 → 0/2"), "{text}"); // duplicated helper
        assert!(text.contains("3.0/4 → 4.0/4"), "{text}");
        // With task runs too, both tables.
        insert_run(&db, &row("t1", "on", true, 0.01, 0)).unwrap();
        let text = report(&db, "off", "on").unwrap();
        assert!(text.contains("TOTAL") && text.contains("groups:"), "{text}");
        assert!(!text.contains("g/t1"), "{text}");
        assert!(report(&db, "x", "y").is_err());
    }

    #[test]
    fn old_databases_get_the_new_columns() {
        let dir = std::env::temp_dir().join(format!("agentex-eval-migrate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("old.sqlite");
        let _ = std::fs::remove_file(&path);
        {
            let old = Connection::open(&path).unwrap();
            let first = SCHEMA.split("CREATE INDEX").next().unwrap();
            old.execute_batch(first).unwrap();
        }
        let db = open(&path).unwrap();
        insert_run(&db, &row("t1", "x", true, 0.0, 0)).unwrap();
        drop(db);
        open(&path).unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A database written while the board existed (#228): `runs` has
    /// `board_calls`, `group_runs` its NOT NULL board columns. It still
    /// opens, takes new rows of both kinds and reports.
    #[test]
    fn databases_from_the_board_era_still_open_and_take_rows() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(SCHEMA).unwrap();
        db.execute_batch(
            "ALTER TABLE runs ADD COLUMN group_run_id INTEGER;
             ALTER TABLE runs ADD COLUMN board_calls INTEGER NOT NULL DEFAULT 0;",
        )
        .unwrap();
        migrate(&db).unwrap();
        let id = insert_group_run(&db, &group("g", true, 1)).unwrap();
        let mut ticket = row("g/t1", "g", true, 0.1, 0);
        ticket.group_run_id = Some(id);
        insert_run(&db, &ticket).unwrap();
        let (board, calls, summary): (String, i64, String) = db
            .query_row(
                "SELECT board, board_calls, board_summary FROM group_runs",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((board.as_str(), calls, summary.as_str()), ("off", 0, ""));
        let calls: i64 = db
            .query_row("SELECT board_calls FROM runs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(calls, 0);
        assert!(report(&db, "g", "g").unwrap().contains("groups:"));
    }

    /// A database written while the orchestrator arm existed (#269):
    /// `group_runs` has `orchestrator_output_tokens`, `wait_calls`,
    /// `main_commits` and `main_check_ok`. It still opens and takes rows,
    /// with those columns at their defaults.
    #[test]
    fn databases_from_the_orchestrator_era_still_open_and_take_rows() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(SCHEMA).unwrap();
        db.execute_batch(
            "ALTER TABLE group_runs ADD COLUMN sessions INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE group_runs ADD COLUMN orchestrator_output_tokens INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE group_runs ADD COLUMN wait_calls INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE group_runs ADD COLUMN main_commits INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE group_runs ADD COLUMN main_check_ok INTEGER NOT NULL DEFAULT 0;",
        )
        .unwrap();
        migrate(&db).unwrap();
        let mut g = group("g", true, 1);
        g.sessions = 4;
        insert_group_run(&db, &g).unwrap();
        let row: (String, i64, i64, i64, i64, i64) = db
            .query_row(
                "SELECT arm, sessions, orchestrator_output_tokens, wait_calls, main_commits,
                    main_check_ok FROM group_runs",
                [],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(row, ("e1".into(), 4, 0, 0, 0, 0));
        assert!(report(&db, "g", "g").unwrap().contains("groups:"));
    }

    #[test]
    fn verifications_are_recorded_once_per_method() {
        let db = open(Path::new(":memory:")).unwrap();
        record_verification(&db, "r", "c1", "none", "", "manual").unwrap();
        assert!(!is_verified(&db, "r", "c1").unwrap());
        record_verification(&db, "r", "c1", "tests", "cargo test", "manual").unwrap();
        record_verification(&db, "r", "c1", "tests", "cargo test -p x", "trailer").unwrap();
        assert!(is_verified(&db, "r", "c1").unwrap());
        assert_eq!(verifications(&db, "r", "c1").unwrap(), ["none", "tests"]);
        assert!(record_verification(&db, "r", "c1", "vibes", "", "manual").is_err());
    }
}
