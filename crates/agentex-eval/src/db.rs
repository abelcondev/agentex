//! The results database: one row per eval run, plus how agent commits were
//! verified.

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
    Ok(db)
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
}

pub fn insert_run(db: &Connection, r: &RunRow) -> Result<i64> {
    db.execute(
        "INSERT INTO runs (started_at, task, kind, provider, engine, model, label, harness_rev,
            task_commit, repeat, status, success, agent_exit, cost_usd, input_tokens,
            output_tokens, cache_read_tokens, cache_hit_rate, wall_secs, subagents, tool_calls,
            session_id, run_dir)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
            ?18, ?19, ?20, ?21, ?22, ?23)",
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
         FROM runs WHERE label = ?1 AND status != 'error'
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

/// The comparison as a plain-text table (means per run).
pub fn report(db: &Connection, base: &str, other: &str) -> Result<String> {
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
            "SELECT COUNT(*) FROM runs WHERE label = ?1 AND status = 'error'",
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
