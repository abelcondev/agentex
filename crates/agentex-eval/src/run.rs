//! Runs tasks: a fresh worktree at the task's commit, a fresh copy of the
//! data dir, `agentex -p` in bypass mode, then the task's check.

use std::collections::HashSet;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::db::{self, RunRow};
use crate::stats;
use crate::tasks::{Task, TaskFile};

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub tasks_file: PathBuf,
    /// Task ids to run; all when empty.
    pub only: Vec<String>,
    pub provider: String,
    pub model: Option<String>,
    pub label: String,
    pub note: Option<String>,
    pub repeat: u32,
    /// The agentex binary under test.
    pub agentex: PathBuf,
    /// Overrides the harness revision read from the binary's checkout.
    pub harness_rev: Option<String>,
    /// The repository worktrees are made from.
    pub repo: PathBuf,
    pub db: PathBuf,
    /// Copied into each run as its `AGENTEX_DATA_DIR`; `None` starts each
    /// run with an empty data dir, so results don't depend on the user's
    /// memories, plugins or sessions.
    pub data_source: Option<PathBuf>,
    /// Copied into each run as its `AGENTEX_CONFIG_DIR`.
    pub config_source: PathBuf,
    /// Keep `[agents.*] model` overrides (by default each run uses the
    /// provider under test for its subagents too).
    pub keep_agent_models: bool,
    /// Where worktrees, data copies, logs and the shared cargo target live.
    pub work: PathBuf,
    /// Keep each run's worktree and data copy.
    pub keep: bool,
}

/// A run's outcome, as stored.
pub type RunResult = RunRow;

/// `name` with `[^A-Za-z0-9._-]` replaced, for paths.
pub(crate) fn slug(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

pub(crate) fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .context("running git")?;
    if !out.status.success() {
        bail!(
            "git {} in {}: {}",
            args.join(" "),
            dir.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The checkout's short HEAD, with `-dirty` when it has changes.
pub fn harness_rev(dir: &Path) -> String {
    let Ok(rev) = git(dir, &["rev-parse", "--short=10", "HEAD"]) else {
        return "unknown".into();
    };
    let dirty =
        git(dir, &["status", "--porcelain", "--untracked-files=no"]).is_ok_and(|s| !s.is_empty());
    if dirty { format!("{rev}-dirty") } else { rev }
}

/// Copies `from` into `to` (which must not exist), symlinks as symlinks.
pub fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    let Ok(entries) = std::fs::read_dir(from) else {
        return Ok(());
    };
    for e in entries {
        let e = e?;
        let kind = e.file_type()?;
        let dest = to.join(e.file_name());
        if kind.is_symlink() {
            let target = std::fs::read_link(e.path())?;
            #[cfg(unix)]
            std::os::unix::fs::symlink(target, &dest)?;
            #[cfg(not(unix))]
            let _ = target;
        } else if kind.is_dir() {
            copy_dir(&e.path(), &dest)?;
        } else {
            std::fs::copy(e.path(), &dest)
                .with_context(|| format!("copying {}", e.path().display()))?;
        }
    }
    Ok(())
}

/// The engine behind `provider` in a config file's text.
pub fn engine_of(config: &str, provider: &str) -> String {
    let api = toml::from_str::<toml::Table>(config).ok().and_then(|t| {
        t.get("providers")?
            .get(provider)?
            .get("api")?
            .as_str()
            .map(String::from)
    });
    match api.as_deref() {
        Some("claude-code") => "claude-code".into(),
        None if provider == "claude-code" => "claude-code".into(),
        _ => "agentex".into(),
    }
}

/// The config text without `[agents.*] model` overrides.
pub fn strip_agent_models(config: &str) -> Result<String> {
    let mut doc: toml_edit::DocumentMut = config.parse()?;
    if let Some(agents) = doc.get_mut("agents").and_then(|a| a.as_table_like_mut()) {
        for (_, agent) in agents.iter_mut() {
            if let Some(t) = agent.as_table_like_mut() {
                t.remove("model");
            }
        }
    }
    Ok(doc.to_string())
}

/// Runs `script` with bash in `dir`, output to `log`, with a deadline.
/// Returns its status (None when killed at the deadline) and its time.
pub(crate) fn shell(
    script: &str,
    dir: &Path,
    log: &Path,
    env: &[(&str, String)],
    timeout: Duration,
) -> Result<(Option<ExitStatus>, Duration)> {
    let mut cmd = Command::new("bash");
    cmd.arg("-c").arg(script);
    spawn_logged(cmd, dir, log, env, timeout)
}

pub(crate) fn spawn_logged(
    mut cmd: Command,
    dir: &Path,
    log: &Path,
    env: &[(&str, String)],
    timeout: Duration,
) -> Result<(Option<ExitStatus>, Duration)> {
    let out = File::create(log)?;
    cmd.current_dir(dir)
        .stdin(Stdio::null())
        .stdout(out.try_clone()?)
        .stderr(out);
    for (k, v) in env {
        cmd.env(k, v);
    }
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let start = Instant::now();
    let mut child = cmd.spawn().context("starting a run step")?;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok((Some(status), start.elapsed()));
        }
        if start.elapsed() > timeout {
            // The whole group: background shells and cargo included.
            let group = format!("-{}", child.id());
            let _ = Command::new("kill").args(["-TERM", "--", &group]).status();
            std::thread::sleep(Duration::from_secs(3));
            let _ = Command::new("kill").args(["-KILL", "--", &group]).status();
            let _ = child.wait();
            return Ok((None, start.elapsed()));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

struct Prepared {
    worktree: PathBuf,
    base: String,
}

fn run_dir_name(task: &Task, provider: &str, repeat: u32) -> String {
    format!(
        "{}-{}-{}-{repeat}",
        chrono::Local::now().format("%Y%m%d-%H%M%S"),
        slug(&task.id),
        slug(provider)
    )
}

/// Real agentex data dirs a run must never get.
fn forbidden_data_dirs() -> Vec<PathBuf> {
    let mut v = vec![agentex_core::session::data_dir()];
    if let Some(home) = dirs::home_dir() {
        v.push(home.join(".local/share/agentex"));
    }
    v.into_iter()
        .map(|p| p.canonicalize().unwrap_or(p))
        .collect()
}

pub struct Runner<'a> {
    pub(crate) opts: &'a RunOptions,
    pub(crate) file: TaskFile,
    rev: String,
    engine: String,
    config_text: String,
    target_dir: PathBuf,
    pub(crate) warmed: HashSet<String>,
}

impl<'a> Runner<'a> {
    pub fn new(opts: &'a RunOptions) -> Result<Self> {
        let file = TaskFile::load(&opts.tasks_file)?;
        file.select(&opts.only)?;
        if !opts.agentex.exists() {
            bail!(
                "no agentex binary at {} (build it with `cargo build -p agentex-cli`, or pass --agentex)",
                opts.agentex.display()
            );
        }
        let rev = opts
            .harness_rev
            .clone()
            .unwrap_or_else(|| harness_rev(opts.agentex.parent().unwrap_or(Path::new("."))));
        let config_path = opts.config_source.join("config.toml");
        let config_text = std::fs::read_to_string(&config_path).unwrap_or_default();
        let engine = engine_of(&config_text, &opts.provider);
        let work = &opts.work;
        std::fs::create_dir_all(work.join("runs"))?;
        let work = work.canonicalize()?;
        if let Some(source) = &opts.data_source {
            let source = source.canonicalize().unwrap_or(source.clone());
            if work.starts_with(&source) {
                bail!("the work dir must not be inside the data dir it copies");
            }
        }
        Ok(Self {
            opts,
            file,
            rev,
            engine,
            config_text,
            target_dir: work.join("cargo-target"),
            warmed: HashSet::new(),
        })
    }

    pub fn rev(&self) -> &str {
        &self.rev
    }

    pub fn engine(&self) -> &str {
        &self.engine
    }

    pub fn tasks(&self) -> Result<Vec<&Task>> {
        self.file.select(&self.opts.only)
    }

    pub fn commit_of(&self, task: &Task) -> String {
        task.commit.clone().unwrap_or(self.file.commit.clone())
    }

    fn env_common(&self) -> Vec<(&'static str, String)> {
        vec![(
            "CARGO_TARGET_DIR",
            self.target_dir.to_string_lossy().into_owned(),
        )]
    }

    fn prepare(&mut self, task: &Task, run_dir: &Path) -> Result<Prepared> {
        let commit = self.commit_of(task);
        let worktree = run_dir.join("worktree");
        git(
            &self.opts.repo,
            &[
                "worktree",
                "add",
                "--detach",
                worktree.to_str().context("utf-8 path")?,
                &commit,
            ],
        )?;
        let worktree = worktree.canonicalize()?;
        let env = self.env_common();
        if let Some(warmup) = &self.file.warmup
            && self.warmed.insert(commit.clone())
        {
            eprintln!("  warming up the cargo target at {commit} (untimed)...");
            let log = self.opts.work.join(format!("warmup-{}.log", slug(&commit)));
            let (status, _) = shell(warmup, &worktree, &log, &env, Duration::from_secs(3600))?;
            if !status.is_some_and(|s| s.success()) {
                bail!("warmup failed, see {}", log.display());
            }
        }
        if let Some(setup) = &task.setup {
            let log = run_dir.join("setup.log");
            let mut env = env.clone();
            env.push((
                "EVAL_TASKS_DIR",
                self.file.dir.to_string_lossy().into_owned(),
            ));
            let (status, _) = shell(setup, &worktree, &log, &env, Duration::from_secs(600))?;
            if !status.is_some_and(|s| s.success()) {
                bail!("setup of {} failed, see {}", task.id, log.display());
            }
            if !git(&worktree, &["status", "--porcelain"])?.is_empty() {
                git(&worktree, &["add", "-A"])?;
                git(
                    &worktree,
                    &[
                        "-c",
                        "user.name=agentex-eval",
                        "-c",
                        "user.email=eval@localhost",
                        "commit",
                        "-q",
                        "--no-verify",
                        "-m",
                        "Prepare the task",
                    ],
                )?;
            }
        }
        let base = git(&worktree, &["rev-parse", "HEAD"])?;
        Ok(Prepared { worktree, base })
    }

    /// The run's data and config dirs, fresh copies.
    pub(crate) fn isolate(&self, run_dir: &Path) -> Result<(PathBuf, PathBuf, HashSet<String>)> {
        let data = run_dir.join("data");
        match &self.opts.data_source {
            Some(source) => copy_dir(source, &data)?,
            None => std::fs::create_dir_all(&data)?,
        }
        let data = data.canonicalize()?;
        if forbidden_data_dirs().contains(&data) {
            bail!("refusing to run on the real data dir {}", data.display());
        }
        let before = stats::session_ids(&data);
        let config = run_dir.join("config");
        copy_dir(&self.opts.config_source, &config)?;
        if !self.opts.keep_agent_models && !self.config_text.is_empty() {
            std::fs::write(
                config.join("config.toml"),
                strip_agent_models(&self.config_text)?,
            )?;
        }
        Ok((data, config, before))
    }

    /// Runs one task once and records it.
    pub fn run_one(
        &mut self,
        db: &rusqlite::Connection,
        task: &Task,
        repeat: u32,
    ) -> Result<RunResult> {
        let run_dir = self
            .opts
            .work
            .canonicalize()?
            .join("runs")
            .join(run_dir_name(task, &self.opts.provider, repeat));
        std::fs::create_dir_all(&run_dir)?;
        let started_at = db::now();
        let result = self.run_in(task, repeat, &run_dir, started_at.clone());
        let row = match result {
            Ok(row) => row,
            Err(e) => {
                std::fs::write(run_dir.join("error.txt"), format!("{e:#}"))?;
                RunRow {
                    started_at,
                    task: task.id.clone(),
                    kind: task.kind.clone(),
                    provider: self.opts.provider.clone(),
                    engine: self.engine.clone(),
                    model: self.opts.model.clone().unwrap_or_default(),
                    label: self.opts.label.clone(),
                    harness_rev: self.rev.clone(),
                    task_commit: self.commit_of(task),
                    repeat,
                    status: "error".into(),
                    success: false,
                    agent_exit: None,
                    cost_usd: None,
                    input_tokens: 0,
                    output_tokens: 0,
                    cache_read_tokens: 0,
                    cache_hit_rate: None,
                    wall_secs: 0.0,
                    subagents: 0,
                    tool_calls: 0,
                    session_id: None,
                    run_dir: run_dir.to_string_lossy().into_owned(),
                    group_run_id: None,
                }
            }
        };
        db::insert_run(db, &row)?;
        self.cleanup(&run_dir);
        Ok(row)
    }

    fn run_in(
        &mut self,
        task: &Task,
        repeat: u32,
        run_dir: &Path,
        started_at: String,
    ) -> Result<RunRow> {
        let prepared = self.prepare(task, run_dir)?;
        let (data, config, before) = self.isolate(run_dir)?;
        let prompt = if self.file.prompt_prefix.is_empty() {
            task.prompt.clone()
        } else {
            format!("{}\n\n{}", self.file.prompt_prefix.trim_end(), task.prompt)
        };
        let timeout = Duration::from_secs(task.timeout_secs.unwrap_or(self.file.timeout_secs));

        let mut cmd = Command::new(&self.opts.agentex);
        cmd.args(["--provider", &self.opts.provider, "--mode", "bypass"]);
        if let Some(m) = &self.opts.model {
            cmd.args(["--model", m]);
        }
        cmd.args(["-p", &prompt]);
        cmd.env_remove("AGENTEX_PROVIDER")
            .env_remove("AGENTEX_MODEL");
        let mut env = self.env_common();
        env.extend([
            ("AGENTEX_DATA_DIR", data.to_string_lossy().into_owned()),
            ("AGENTEX_CONFIG_DIR", config.to_string_lossy().into_owned()),
            // Runs don't depend on the browser of the machine.
            ("AGENTEX_EGO_BROWSER", String::new()),
            // The worktree shares the repo's remotes: no push from a run,
            // and no GitHub writes through gh.
            ("GIT_CONFIG_COUNT", "1".into()),
            ("GIT_CONFIG_KEY_0", "remote.origin.pushurl".into()),
            (
                "GIT_CONFIG_VALUE_0",
                "/nonexistent/agentex-eval-no-push".into(),
            ),
            ("GH_TOKEN", "agentex-eval-disabled".into()),
        ]);
        let (status, wall) = spawn_logged(
            cmd,
            &prepared.worktree,
            &run_dir.join("agent.log"),
            &env,
            timeout,
        )?;

        let found = stats::find_run_session(&data, &before, &prepared.worktree)?;
        let s = match &found {
            Some((path, session)) => {
                std::fs::copy(path, run_dir.join("session.json"))?;
                stats::stats(session)
            }
            None => stats::SessionStats::default(),
        };
        let answer = run_dir.join("answer.txt");
        std::fs::write(&answer, &s.answer)?;

        let mut check_env = self.env_common();
        check_env.extend([
            (
                "EVAL_TASKS_DIR",
                self.file.dir.to_string_lossy().into_owned(),
            ),
            ("EVAL_ANSWER", answer.to_string_lossy().into_owned()),
            ("EVAL_BASE", prepared.base.clone()),
        ]);
        let (check, _) = shell(
            &task.check,
            &prepared.worktree,
            &run_dir.join("check.log"),
            &check_env,
            Duration::from_secs(1200),
        )?;
        let passed = check.is_some_and(|c| c.success());
        let timed_out = status.is_none();
        let model = if s.model.is_empty() {
            self.opts.model.clone().unwrap_or_default()
        } else {
            s.model.clone()
        };
        let cost = self
            .file
            .price(&model, &self.opts.provider)
            .map(|p| p.cost(s.input_tokens, s.cache_read_tokens, s.output_tokens));
        Ok(RunRow {
            started_at,
            task: task.id.clone(),
            kind: task.kind.clone(),
            provider: self.opts.provider.clone(),
            engine: self.engine.clone(),
            model,
            label: self.opts.label.clone(),
            harness_rev: self.rev.clone(),
            task_commit: self.commit_of(task),
            repeat,
            status: if timed_out {
                "timeout"
            } else if passed {
                "ok"
            } else {
                "failed"
            }
            .into(),
            success: passed && !timed_out,
            agent_exit: status.and_then(|s| s.code()),
            cost_usd: cost,
            input_tokens: s.input_tokens,
            output_tokens: s.output_tokens,
            cache_read_tokens: s.cache_read_tokens,
            cache_hit_rate: s.cache_hit_rate(),
            wall_secs: wall.as_secs_f64(),
            subagents: s.subagents,
            tool_calls: s.tool_calls,
            session_id: (!s.session_id.is_empty()).then(|| s.session_id.clone()),
            run_dir: run_dir.to_string_lossy().into_owned(),
            group_run_id: None,
        })
    }

    fn cleanup(&self, run_dir: &Path) {
        if self.opts.keep {
            return;
        }
        let worktree = run_dir.join("worktree");
        if worktree.exists() {
            let _ = git(
                &self.opts.repo,
                &[
                    "worktree",
                    "remove",
                    "--force",
                    worktree.to_str().unwrap_or(""),
                ],
            );
        }
        let _ = std::fs::remove_dir_all(run_dir.join("data"));
    }
}

/// Runs every selected task `repeat` times; prints a line per run.
pub fn run(opts: &RunOptions) -> Result<Vec<RunResult>> {
    let mut runner = Runner::new(opts)?;
    let db = db::open(&opts.db)?;
    db::touch_label(&db, &opts.label, opts.note.as_deref())?;
    let tasks: Vec<Task> = runner.tasks()?.into_iter().cloned().collect();
    eprintln!(
        "{} task(s) x {} on {} ({}), harness {}, label {}",
        tasks.len(),
        opts.repeat,
        opts.provider,
        runner.engine(),
        runner.rev(),
        opts.label
    );
    let mut results = Vec::new();
    for repeat in 1..=opts.repeat {
        for task in &tasks {
            eprintln!("- {} #{repeat}", task.id);
            let r = runner.run_one(&db, task, repeat)?;
            eprintln!(
                "  {} in {:.0}s, {} out tok, cache {}, {} subagent(s), cost {}  [{}]",
                r.status,
                r.wall_secs,
                r.output_tokens,
                r.cache_hit_rate
                    .map_or("?".into(), |c| format!("{:.0}%", c * 100.0)),
                r.subagents,
                r.cost_usd.map_or("?".into(), |c| format!("${c:.4}")),
                r.run_dir
            );
            if r.status == "error"
                && let Ok(e) = std::fs::read_to_string(Path::new(&r.run_dir).join("error.txt"))
            {
                eprintln!("  error: {e}");
            }
            results.push(r);
        }
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_only_agent_models() {
        let text = "default = \"claude-code\"\n[providers.deepseek]\napi = \"openai\"\nmodel = \"m\"\n\n[agents.Explore]\nmodel = \"claude-code/haiku\"\ncolor = \"blue\"\n";
        let out = strip_agent_models(text).unwrap();
        let t: toml::Table = toml::from_str(&out).unwrap();
        assert_eq!(t["providers"]["deepseek"]["model"].as_str(), Some("m"));
        assert!(t["agents"]["Explore"].get("model").is_none());
        assert_eq!(t["agents"]["Explore"]["color"].as_str(), Some("blue"));
    }

    #[test]
    fn engine_comes_from_the_provider_api() {
        let text =
            "[providers.cc]\napi = \"claude-code\"\n[providers.deepseek]\napi = \"openai\"\n";
        assert_eq!(engine_of(text, "cc"), "claude-code");
        assert_eq!(engine_of(text, "deepseek"), "agentex");
        assert_eq!(engine_of("", "claude-code"), "claude-code");
        assert_eq!(engine_of("", "mock"), "agentex");
    }
}
