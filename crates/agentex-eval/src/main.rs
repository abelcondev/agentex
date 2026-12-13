//! `agentex-eval`: see `docs/evals.md`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use agentex_eval::{db, group, run, verify};
use anyhow::{Context, Result, bail};

const HELP: &str = "agentex-eval: eval runner for the agentex harness (docs/evals.md)

agentex-eval run --provider NAME --label LABEL [--model ID] [--repeat N]
                 [--only ID,ID] [--tasks FILE] [--note TEXT] [--agentex BIN]
                 [--harness-rev REV] [--repo DIR] [--work DIR] [--data-source DIR]
                 [--config-source DIR] [--keep-agent-models] [--keep] [--dry-run]
agentex-eval group --provider NAME --label LABEL [--board on|off] [--arm e1|e2] [--only GROUP,GROUP]
                 and the same other flags as run
agentex-eval report BASE_LABEL OTHER_LABEL      tasks, and groups when there are group runs
agentex-eval labels
agentex-eval verified COMMIT --by tests|verify|review|none [--detail TEXT] [--repo DIR]
agentex-eval scan [RANGE] [--repo DIR]         record Verified-by: trailers (default HEAD~50..HEAD)
agentex-eval unverified [RANGE] [--repo DIR]   commits with no verification (default HEAD~50..HEAD)

every command takes --db FILE (default $AGENTEX_EVAL_DB or ~/.local/share/agentex-evals/evals.sqlite)";

const SWITCHES: [&str; 3] = ["--keep-agent-models", "--keep", "--dry-run"];

struct Args {
    flags: HashMap<String, String>,
    switches: Vec<String>,
    positional: Vec<String>,
}

impl Args {
    fn parse(args: impl Iterator<Item = String>) -> Result<Self> {
        let mut out = Args {
            flags: HashMap::new(),
            switches: Vec::new(),
            positional: Vec::new(),
        };
        let mut args = args.peekable();
        while let Some(a) = args.next() {
            if SWITCHES.contains(&a.as_str()) {
                out.switches.push(a);
            } else if let Some(name) = a.strip_prefix("--") {
                let Some(v) = args.next() else {
                    bail!("--{name} needs a value");
                };
                out.flags.insert(name.to_string(), v);
            } else {
                out.positional.push(a);
            }
        }
        Ok(out)
    }

    fn get(&self, name: &str) -> Option<&str> {
        self.flags.get(name).map(String::as_str)
    }

    fn path(&self, name: &str) -> Option<PathBuf> {
        self.get(name).map(PathBuf::from)
    }

    fn has(&self, name: &str) -> bool {
        self.switches.iter().any(|s| s == name)
    }

    fn require(&self, name: &str) -> Result<&str> {
        self.get(name)
            .with_context(|| format!("--{name} is required"))
    }
}

fn repo_root(dir: &Path) -> Result<PathBuf> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--show-toplevel"])
        .output()?;
    if !out.status.success() {
        bail!("{} is not in a git repository (pass --repo)", dir.display());
    }
    Ok(PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
}

fn main() {
    if let Err(e) = real_main() {
        eprintln!("Error: {e:#}");
        std::process::exit(1);
    }
}

fn real_main() -> Result<()> {
    let mut raw = std::env::args().skip(1);
    let Some(command) = raw.next() else {
        println!("{HELP}");
        return Ok(());
    };
    let args = Args::parse(raw)?;
    let db_path = args.path("db").unwrap_or_else(db::default_path);
    let cwd = std::env::current_dir()?;
    let repo = match args.path("repo") {
        Some(r) => r,
        None => repo_root(&cwd).unwrap_or(cwd.clone()),
    };
    match command.as_str() {
        "run" => cmd_run(&args, &repo, db_path, false),
        "group" => cmd_run(&args, &repo, db_path, true),
        "report" => {
            let [base, other] = args.positional.as_slice() else {
                bail!("usage: agentex-eval group --provider NAME --label LABEL [--board on|off] [--arm e1|e2] [--only GROUP,GROUP]
                 and the same other flags as run
agentex-eval report BASE_LABEL OTHER_LABEL      tasks, and groups when there are group runs");
            };
            println!("{}", db::report(&db::open(&db_path)?, base, other)?);
            Ok(())
        }
        "labels" => {
            for line in db::labels(&db::open(&db_path)?)? {
                println!("{line}");
            }
            Ok(())
        }
        "verified" => {
            let [commit] = args.positional.as_slice() else {
                bail!("usage: agentex-eval verified COMMIT --by METHOD");
            };
            let method = args.require("by")?;
            let sha = verify::resolve(&repo, commit)?;
            db::record_verification(
                &db::open(&db_path)?,
                &verify::repo_id(&repo)?,
                &sha,
                method,
                args.get("detail").unwrap_or(""),
                "manual",
            )?;
            println!("{sha}: {method}");
            Ok(())
        }
        "scan" => {
            let range = args
                .positional
                .first()
                .map_or("HEAD~50..HEAD", String::as_str);
            let n = verify::scan(&db::open(&db_path)?, &repo, range)?;
            println!(
                "recorded {n} verification(s) from {} trailers",
                verify::TRAILER
            );
            Ok(())
        }
        "unverified" => {
            let range = args
                .positional
                .first()
                .map_or("HEAD~50..HEAD", String::as_str);
            for line in verify::unverified(&db::open(&db_path)?, &repo, range)? {
                println!("{line}");
            }
            Ok(())
        }
        "-h" | "--help" | "help" => {
            println!("{HELP}");
            Ok(())
        }
        other => bail!("unknown command {other} (see agentex-eval --help)"),
    }
}

/// `run` (tasks) or, with `groups`, `group`.
fn cmd_run(args: &Args, repo: &Path, db_path: PathBuf, groups: bool) -> Result<()> {
    let repeat = match args.get("repeat") {
        Some(n) => n.parse().context("--repeat")?,
        None => 1,
    };
    let exe = std::env::current_exe()?;
    let only: Vec<String> = args
        .get("only")
        .map(|s| s.split(',').map(|t| t.trim().to_string()).collect())
        .unwrap_or_default();
    let group_opts = group::GroupOptions {
        only: if groups { only.clone() } else { Vec::new() },
        board: group::Board::parse(args.get("board").unwrap_or("on"))?,
        arm: args.get("arm").unwrap_or("e1").to_string(),
    };
    if !groups && (args.get("board").is_some() || args.get("arm").is_some()) {
        bail!("--board and --arm are for `agentex-eval group`");
    }
    if groups && !group::ARMS.contains(&group_opts.arm.as_str()) {
        bail!(
            "arm {} is not supported (only {})",
            group_opts.arm,
            group::ARMS.join(", ")
        );
    }
    let opts = run::RunOptions {
        tasks_file: args
            .path("tasks")
            .unwrap_or_else(|| repo.join("evals/tasks.toml")),
        only: if groups { Vec::new() } else { only },
        provider: args.require("provider")?.to_string(),
        model: args.get("model").map(String::from),
        label: args.require("label")?.to_string(),
        note: args.get("note").map(String::from),
        repeat,
        agentex: args
            .path("agentex")
            .unwrap_or_else(|| exe.with_file_name("agentex")),
        harness_rev: args.get("harness-rev").map(String::from),
        repo: repo.to_path_buf(),
        db: db_path,
        data_source: args.path("data-source"),
        config_source: args
            .path("config-source")
            .unwrap_or_else(agentex_core::config::config_dir),
        keep_agent_models: args.has("--keep-agent-models"),
        work: args.path("work").unwrap_or_else(|| {
            dirs::cache_dir()
                .unwrap_or_else(std::env::temp_dir)
                .join("agentex-evals")
        }),
        keep: args.has("--keep"),
    };
    if groups {
        return cmd_group(&opts, &group_opts, args.has("--dry-run"));
    }
    if args.has("--dry-run") {
        let runner = run::Runner::new(&opts)?;
        println!(
            "provider {} ({}), harness {}, label {}, agentex {}",
            opts.provider,
            runner.engine(),
            runner.rev(),
            opts.label,
            opts.agentex.display()
        );
        for t in runner.tasks()? {
            println!(
                "  {:<28} {:<14} x{} at {}",
                t.id,
                t.kind,
                opts.repeat,
                runner.commit_of(t)
            );
        }
        return Ok(());
    }
    let results = run::run(&opts)?;
    let ok = results.iter().filter(|r| r.success).count();
    let cost: f64 = results.iter().filter_map(|r| r.cost_usd).sum();
    println!(
        "{ok}/{} succeeded, ${cost:.4} estimated, label {}",
        results.len(),
        opts.label
    );
    Ok(())
}

fn cmd_group(opts: &run::RunOptions, g: &group::GroupOptions, dry_run: bool) -> Result<()> {
    if dry_run {
        let runner = run::Runner::new(opts)?;
        println!(
            "provider {} ({}), arm {}, board {}, harness {}, label {}, agentex {}",
            opts.provider,
            runner.engine(),
            g.arm,
            g.board.name(),
            runner.rev(),
            opts.label,
            opts.agentex.display()
        );
        let file = agentex_eval::tasks::TaskFile::load(&opts.tasks_file)?;
        for group in file.select_groups(&g.only)? {
            println!(
                "  {:<28} {} ticket(s) x{} at {}",
                group.id,
                group.tickets.len(),
                opts.repeat,
                file.group_commit(group)
            );
            for t in &group.tickets {
                println!("    {}", t.id);
            }
        }
        return Ok(());
    }
    let results = group::run_groups(opts, g)?;
    let ok = results.iter().filter(|r| r.success).count();
    let cost: f64 = results.iter().filter_map(|r| r.cost_usd).sum();
    println!(
        "{ok}/{} group run(s) succeeded, ${cost:.4} estimated, label {}",
        results.len(),
        opts.label
    );
    Ok(())
}
