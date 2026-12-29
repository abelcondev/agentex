//! Minimal terminal front end for agentex-core.
//!
//! agentex [--provider NAME] [--model ID] [--mode ask|edits|plan|bypass]
//!         [--continue | --resume [ID]] [-p PROMPT]
//! agentex --task TEXT        (a new worktree and branch for the task)
//! agentex --end-task [PATH] [--force]
//!
//! `@path/to.png` in a prompt attaches that image.

use std::collections::{HashMap, HashSet};
use std::io::{IsTerminal, Write};
use std::sync::Arc;

use agentex_core::agent::Prompt;
use agentex_core::checkpoint::Scope;
use agentex_core::image::{self, ImageSource};
use agentex_core::mcp::Mcp;
use agentex_core::message::{Block, Role};
use agentex_core::permissions::Permissions;
use agentex_core::plan::PlanReply;
use agentex_core::slash;
use agentex_core::{
    Agent, AgentEvent, Command, Config, Decision, Followup, Hooks, Mode, Session, SessionHandle,
    session,
};
use anyhow::{Result, bail};
use tokio::io::{AsyncBufReadExt, BufReader, Lines, Stdin};
use tokio::sync::mpsc;

const DIM: &str = "\x1b[2m";
const CYAN: &str = "\x1b[36m";
const RED: &str = "\x1b[31m";
const GREEN: &str = "\x1b[32m";
const RESET: &str = "\x1b[0m";

/// Stdin, read line by line, and Ctrl+C. Listening for Ctrl+C replaces the
/// default SIGINT handler for good, so one listener lives as long as the
/// process and every wait for input also stops on Ctrl+C.
struct Input {
    lines: Lines<BufReader<Stdin>>,
    interrupts: mpsc::UnboundedReceiver<()>,
    /// The last [`next_line`](Self::next_line) ended on Ctrl+C.
    interrupted: bool,
}

/// What [`Input::read`] got.
enum Read {
    Line(String),
    /// End of input (closed or redirected stdin, Ctrl+D).
    Eof,
    Interrupt,
}

impl Input {
    fn start() -> Self {
        let (tx, interrupts) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while tokio::signal::ctrl_c().await.is_ok() {
                if tx.send(()).is_err() {
                    break;
                }
            }
        });
        Self {
            lines: BufReader::new(tokio::io::stdin()).lines(),
            interrupts,
            interrupted: false,
        }
    }

    /// The next line or Ctrl+C; with `lines` false, only Ctrl+C.
    async fn read(&mut self, lines: bool) -> Result<Read> {
        tokio::select! {
            i = self.interrupts.recv() => match i {
                Some(()) => Ok(Read::Interrupt),
                // No listener: never interrupted.
                None => std::future::pending().await,
            },
            line = self.lines.next_line(), if lines => Ok(match line? {
                Some(l) => Read::Line(l),
                None => Read::Eof,
            }),
        }
    }

    /// The next line; `None` at end of input or on Ctrl+C, which
    /// [`take_interrupted`](Self::take_interrupted) tells apart.
    async fn next_line(&mut self) -> Result<Option<String>> {
        self.interrupted = false;
        Ok(match self.read(true).await? {
            Read::Line(l) => Some(l),
            Read::Eof => None,
            Read::Interrupt => {
                self.interrupted = true;
                println!();
                None
            }
        })
    }

    fn take_interrupted(&mut self) -> bool {
        std::mem::take(&mut self.interrupted)
    }

    /// Forgets Ctrl+C presses nobody was waiting for.
    fn clear(&mut self) {
        while self.interrupts.try_recv().is_ok() {}
        self.interrupted = false;
    }
}

/// `--end-task`: shows what would be lost, asks, then removes the worktree
/// and deletes its branch if merged.
fn end_task_in(path: &std::path::Path, force: bool) -> Result<()> {
    use agentex_core::worktree;
    let check = worktree::check_end(path).map_err(anyhow::Error::msg)?;
    let risks = check.risks();
    if !risks.is_empty() && !force {
        bail!(
            "{} has {}; commit it, or run again with --force to discard it",
            check.path.display(),
            risks.join(" and ")
        );
    }
    println!("Remove the worktree {}?", check.path.display());
    for risk in &risks {
        println!("{RED}  discards {risk} for good{RESET}");
    }
    if check.ignored > 0 {
        println!("  deletes the files git ignores there too (such as .env.local)");
    }
    match (check.branch.as_deref(), check.branch_to_delete()) {
        (Some(b), Some(_)) => println!(
            "  deletes the branch {b} (its work is in {})",
            check.base.as_deref().unwrap_or("the main branch")
        ),
        (Some(b), None) if !check.merged && check.unpushed > 0 => println!(
            "  keeps the branch {b}, with {} not pushed",
            if check.unpushed == 1 {
                "1 commit".to_string()
            } else {
                format!("{} commits", check.unpushed)
            }
        ),
        (Some(b), None) => println!("  keeps the branch {b}"),
        (None, _) => {}
    }
    print!("[y/N] ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    if !matches!(answer.trim(), "y" | "Y" | "yes") {
        println!("{DIM}kept{RESET}");
        return Ok(());
    }
    // The app groups the task under its project after the folder is gone.
    if let Some(branch) = &check.branch {
        worktree::record(&check.path, &check.main, branch);
    }
    let ended = worktree::end(&check, force).map_err(anyhow::Error::msg)?;
    println!("{DIM}removed {}{RESET}", check.path.display());
    if let Some(b) = ended.deleted_branch {
        println!("{DIM}deleted the branch {b}{RESET}");
    }
    Ok(())
}

/// The project's origin is empty, so a task has no branch to start from:
/// says what publishing the project would do and does it if the user agrees;
/// whether it was published.
fn publish_first(cwd: &std::path::Path) -> Result<bool> {
    use agentex_core::publish;
    let plan = publish::plan(cwd).map_err(anyhow::Error::msg)?;
    for line in plan.lines() {
        println!("{line}");
    }
    // Only a person can approve it.
    if !std::io::stdin().is_terminal() {
        bail!("nothing was published: run this in a terminal to approve it");
    }
    print!("Publish {}? [y/N] ", plan.branch);
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    if !matches!(answer.trim(), "y" | "Y" | "yes") {
        println!("{DIM}nothing was published, and no task was started{RESET}");
        return Ok(false);
    }
    let base = publish::publish(&plan).map_err(anyhow::Error::msg)?;
    println!("{DIM}published {}: {base} is ready{RESET}", plan.branch);
    Ok(true)
}

#[tokio::main]
async fn main() {
    end_on_termination();
    let result = run().await;
    let _ = std::io::stdout().flush();
    agentex_core::shell::end_processes();
    // Exit here rather than return: dropping the runtime would wait for the
    // stdin read still blocked in its thread (after Ctrl+C at the prompt).
    std::process::exit(match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("Error: {e:?}");
            1
        }
    });
}

/// SIGTERM and SIGHUP end the process the way Ctrl+C does, and take the
/// engines and background shells with it: they run in their own process
/// groups, so nothing else would stop them.
fn end_on_termination() {
    #[cfg(unix)]
    for (kind, code) in [
        (tokio::signal::unix::SignalKind::terminate(), 143),
        (tokio::signal::unix::SignalKind::hangup(), 129),
    ] {
        if let Ok(mut signal) = tokio::signal::unix::signal(kind) {
            tokio::spawn(async move {
                signal.recv().await;
                agentex_core::shell::end_processes();
                std::process::exit(code);
            });
        }
    }
}

async fn run() -> Result<()> {
    let mut provider = None;
    let mut model = None;
    let mut mode = None;
    let mut one_shot = None;
    let mut resume: Option<Resume> = None;
    let mut task: Option<String> = None;
    let mut end_task: Option<std::path::PathBuf> = None;
    let mut force = false;
    let mut args = std::env::args().skip(1).peekable();
    while let Some(a) = args.next() {
        match a.as_str() {
            "-c" | "--continue" => resume = Some(Resume::Latest),
            "-r" | "--resume" => {
                resume = Some(match args.next_if(|n| !n.starts_with('-')) {
                    Some(id) => Resume::Id(id),
                    None => Resume::Pick,
                })
            }
            "--provider" => provider = args.next(),
            "--model" => model = args.next(),
            "--mode" => {
                let name = args.next();
                mode = Some(match name.as_deref().and_then(Mode::parse) {
                    Some(m) => m,
                    None => bail!("unknown mode {name:?}"),
                })
            }
            "-p" => one_shot = args.next(),
            "--task" => {
                task = Some(match args.next() {
                    Some(t) if t == "-" => std::io::read_to_string(std::io::stdin())?,
                    Some(t) => t,
                    None => bail!("--task needs the task's text (or - to read it from stdin)"),
                })
            }
            "--end-task" => {
                end_task = Some(match args.next_if(|n| !n.starts_with('-')) {
                    Some(path) => path.into(),
                    None => std::env::current_dir()?,
                })
            }
            "--force" => force = true,
            "-h" | "--help" => {
                println!(
                    "agentex [--provider NAME] [--model ID] [--mode ask|edits|plan|bypass]\n        \
                     [-c|--continue] [-r|--resume [ID]] [-p PROMPT]\n\
                     agentex --task TEXT | --end-task [PATH] [--force]\n\n\
                     --continue      resume the latest session in this folder\n\
                     --resume [ID]   resume a session (without ID: pick one for this folder)\n\
                     --task TEXT     start the task in a new git worktree, on a branch named\n                \
                     after it from origin/main (TEXT - reads stdin)\n\
                     --end-task      remove a task's worktree (this folder by default) and\n                \
                     its branch if merged; --force discards uncommitted changes\n\n\
                     @path/to.png in a prompt attaches that image (PNG, JPEG, GIF, WebP)\n\n\
                     lines typed while the agent works are sent as followup = \"queue\" (the\n\
                     default: next turn) or \"guide\" (into the running turn) says in the config\n\n\
                     commands: /help [command]  /status  /init [notes]  /new  /resume [ID|latest]\n          /continue  /fork [ID|latest]  /rewind  /compact [instructions]  /mcp  /exit\n          \
                     /skill [NAME [TASK]]\n          \
                     /model [list|provider|provider/model|model]  /effort [list|LEVEL]\n          \
                     /mode [ask|edits|plan|bypass]  /plugins [list|enable|disable ID]"
                );
                return Ok(());
            }
            other => bail!("unknown argument {other}"),
        }
    }

    if let Some(path) = end_task {
        return end_task_in(&path, force);
    }
    if force {
        bail!("--force goes with --end-task");
    }
    if task.is_some() && (one_shot.is_some() || resume.is_some()) {
        bail!("--task starts a new session: it can't go with -p, --continue or --resume");
    }
    let config = Config::load()?;
    let cwd = std::env::current_dir()?;
    let cwd = cwd.canonicalize().unwrap_or(cwd);
    // A task runs in its own worktree; its text is the first prompt.
    let cwd = match &task {
        Some(text) => {
            let root = agentex_core::config::worktrees_dir();
            let create = || agentex_core::worktree::create(&cwd, text, root.as_deref());
            let made = match create() {
                Err(agentex_core::worktree::CreateError::EmptyOrigin) => {
                    if !publish_first(&cwd)? {
                        return Ok(());
                    }
                    create()
                }
                made => made,
            }
            .map_err(anyhow::Error::msg)?;
            println!(
                "{DIM}worktree {} on branch {} from {}{RESET}",
                made.path.display(),
                made.branch,
                made.base
            );
            if let Some(note) = &made.note {
                println!("{DIM}{note}{RESET}");
            }
            if let Ok(main) = agentex_core::worktree::main_checkout(&made.path) {
                agentex_core::worktree::record(&made.path, &main, &made.branch);
            }
            made.path
        }
        None => cwd,
    };
    let mut stdin = Input::start();
    let saved = match resume {
        None => None,
        Some(Resume::Id(id)) => Some(Session::load(&id)?),
        Some(Resume::Latest) => match session::latest(&cwd) {
            Some(m) => Some(Session::load(&m.id)?),
            None => bail!("no saved sessions for {}", cwd.display()),
        },
        Some(Resume::Pick) => match pick_session(&cwd, &mut stdin).await? {
            Some(id) => Some(Session::load(&id)?),
            None => return Ok(()),
        },
    };

    // An explicit --provider wins; otherwise a resumed session keeps its own
    // provider and model when that provider still exists.
    let keep_saved = provider.is_none()
        && saved
            .as_ref()
            .is_some_and(|s| config.providers.contains_key(&s.provider));
    let mut cfg = match (&saved, keep_saved) {
        (Some(s), true) => {
            let mut p = config.provider(Some(&s.provider))?;
            if std::env::var("AGENTEX_MODEL").is_err() {
                p.model = s.model.clone();
            }
            if s.effort.is_some() {
                p.effort = s.effort.clone();
            }
            p
        }
        _ => config.provider(provider.as_deref())?,
    };
    if let Some(m) = model {
        cfg.model = m;
    }
    let agent = match saved {
        Some(s) => {
            print_recap(&s);
            Agent::resume(s, cfg)
        }
        None => Agent::new(cfg, cwd),
    };
    let mut mcp = None;
    let mut agent = equip(agent, &config, &mut mcp)?;
    if let Some(m) = mode {
        agent.set_mode(m);
    }
    print_banner(&agent);
    let mut cwd = agent.cwd.clone();
    let mut session_id = agent.session_id.clone();
    let one_shot_mode = one_shot.is_some();
    // Lines typed during a turn are sent as follow-ups, except in -p mode.
    let followup_mode = (!one_shot_mode).then_some(config.followup);
    let (mut session, mut events) = SessionHandle::spawn(&tokio::runtime::Handle::current(), agent);

    let mut first = task;
    loop {
        let prompt = match one_shot.take().or_else(|| first.take()) {
            Some(p) => p,
            None => {
                stdin.clear();
                print!("\n{CYAN}›{RESET} ");
                std::io::stdout().flush()?;
                // A background task can start a turn while this waits.
                // Ctrl+C here exits, as it did before any turn.
                let line = tokio::select! {
                    line = stdin.next_line() => line?,
                    ev = events.recv() => {
                        let Some(ev) = ev else { break };
                        println!();
                        show_events(
                            Some(ev),
                            &session,
                            &mut events,
                            &mut stdin,
                            followup_mode.map(|f| (f, cwd.as_path())),
                        )
                        .await?;
                        continue;
                    }
                };
                match line {
                    Some(l) if is_command(&l, "/help") => {
                        let text =
                            slash::help(slash::Client::Cli, &l.trim()["/help".len()..], &cwd);
                        println_status(&text);
                        continue;
                    }
                    Some(l) if slash::is_status(&l) => {
                        let text = cli_status_async(&cwd, &session).await;
                        println_status(&text);
                        continue;
                    }
                    Some(l) if is_command(&l, "/resume") || is_command(&l, "/continue") => {
                        let line = l.trim();
                        let (command, args) = line[1..].split_once(' ').unwrap_or((&line[1..], ""));
                        // The id may have changed since (/new, /fork).
                        let (reply, rx) = tokio::sync::oneshot::channel();
                        session.send(Command::Id(reply));
                        if let Ok(id) = rx.await {
                            session_id = id;
                        }
                        let target = slash::resume(command, args, &cwd, &session_id);
                        let id = match target {
                            Ok(slash::ResumeTarget::Id(id)) => id,
                            Ok(slash::ResumeTarget::Pick) => {
                                let sessions: Vec<_> = session::list(Some(&cwd))
                                    .into_iter()
                                    .filter(|m| m.id != session_id)
                                    .collect();
                                match pick_from(&cwd, sessions, &mut stdin).await? {
                                    Some(id) => id,
                                    None => continue,
                                }
                            }
                            Err(text) => {
                                println!("{DIM}{text}{RESET}");
                                continue;
                            }
                        };
                        match resume_session(&id, &session, &mut mcp).await {
                            Ok(agent) => {
                                print_banner(&agent);
                                cwd = agent.cwd.clone();
                                session_id = agent.session_id.clone();
                                (session, events) =
                                    SessionHandle::spawn(&tokio::runtime::Handle::current(), agent);
                            }
                            Err(e) => println!("{RED}error: {e:#}{RESET}"),
                        }
                        continue;
                    }
                    Some(l) if matches!(l.trim(), "/new" | "/clear") => {
                        session.send(Command::Clear);
                        println!("{DIM}[new session]{RESET}");
                        continue;
                    }
                    Some(l) if l.trim() == "/fork" || l.trim().starts_with("/fork ") => {
                        fork(
                            l.trim()["/fork".len()..].trim(),
                            &session,
                            &mut events,
                            &mut stdin,
                        )
                        .await?;
                        continue;
                    }
                    Some(l) if l.trim() == "/exit" => break,
                    Some(l)
                        if ["/mode", "/model", "/effort", "/variant"]
                            .iter()
                            .any(|c| is_command(&l, c)) =>
                    {
                        switch(l.trim(), &session).await;
                        continue;
                    }
                    Some(l) if is_command(&l, "/mcp") => {
                        if let Some(name) = l.trim()["/mcp".len()..].trim().strip_prefix("approve")
                        {
                            own_servers(&session, &mcp, &cwd, Some(name.trim()), &mut stdin)
                                .await?;
                            continue;
                        }
                        match &mcp {
                            None => println!("{DIM}no MCP servers configured{RESET}"),
                            Some(m) => {
                                for line in m.status().await {
                                    println!("{DIM}{line}{RESET}");
                                }
                            }
                        }
                        own_servers(&session, &mcp, &cwd, None, &mut stdin).await?;
                        continue;
                    }
                    Some(l) if is_command(&l, "/compact") => {
                        let args = l.trim()["/compact".len()..].trim();
                        session.send(Command::Compact(
                            (!args.is_empty()).then(|| args.to_string()),
                        ));
                        run_turn(
                            &session,
                            &mut events,
                            &mut stdin,
                            followup_mode.map(|f| (f, cwd.as_path())),
                        )
                        .await?;
                        continue;
                    }
                    Some(l) if l.trim() == "/rewind" || l.trim().starts_with("/rewind ") => {
                        let args = l.trim()["/rewind".len()..].trim().to_string();
                        rewind(&args, &session, &mut events, &mut stdin).await?;
                        continue;
                    }
                    Some(l) if l.trim().is_empty() => continue,
                    Some(l) => l,
                    None => break,
                }
            }
        };
        // Also with -p, like ZCode.
        if slash::is_status(&prompt) {
            let text = cli_status_async(&cwd, &session).await;
            println_status(&text);
            if one_shot_mode {
                break;
            }
            continue;
        }
        if let Some(args) = slash::plugins_args(&prompt) {
            println!("{DIM}{}{RESET}", agentex_core::plugins::command(args));
            if one_shot_mode {
                break;
            }
            continue;
        }
        if slash::is_skill_list(&prompt) {
            println!("{DIM}{}{RESET}", slash::skills(&cwd));
            if one_shot_mode {
                break;
            }
            continue;
        }
        let Some(images) = attach_images(&prompt, &cwd) else {
            if one_shot_mode {
                break;
            }
            continue;
        };
        session.send(Command::Prompt(Prompt {
            text: prompt,
            images,
        }));
        run_turn(
            &session,
            &mut events,
            &mut stdin,
            followup_mode.map(|f| (f, cwd.as_path())),
        )
        .await?;
        if one_shot_mode {
            if finish_background(&session, &mut events, &mut stdin).await? {
                // Ctrl+C: what still ran is stopped (main kills the shells).
                println!("\n{RED}[cancelled]{RESET}");
                session.cancel();
                let _ = std::io::stdout().flush();
                agentex_core::shell::end_processes();
                std::process::exit(130);
            }
            break;
        }
    }
    Ok(())
}

/// Background shells and tasks report in turns of their own: shows them
/// until the session is idle with nothing left to report, waiting for the
/// ones still running (as `claude -p` does). Returns true on Ctrl+C.
/// Checking between
/// turns isn't enough: the loop takes the notifications and starts their
/// turn without a pause, so the queue looks empty while that turn runs.
async fn finish_background(
    session: &SessionHandle,
    events: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEvent>,
    stdin: &mut Input,
) -> Result<bool> {
    loop {
        // Before reading the state: a Claude Code task that ends without a
        // turn changes it with no event.
        let mut changes = session.background_changes();
        // Read before draining: events are sent before the loop goes idle.
        let idle = !session.working();
        if let Ok(ev) = events.try_recv() {
            show_events(Some(ev), session, events, stdin, None).await?;
        } else if idle && !session.background_busy() && !session.shells_running() {
            return Ok(false);
        } else {
            // Working, or a background shell or task still runs: its end
            // starts a turn. Ctrl+C gives up on all of it.
            tokio::select! {
                ev = events.recv() => match ev {
                    Some(ev) => show_events(Some(ev), session, events, stdin, None).await?,
                    None => return Ok(false),
                },
                _ = session.idle(), if !idle => {}
                _ = changes.changed() => {}
                r = stdin.read(false) => {
                    if matches!(r?, Read::Interrupt) {
                        return Ok(true);
                    }
                }
            }
        }
    }
}

/// Gives a new or resumed agent the MCP servers (restarted when its folder
/// differs from theirs), permission rules and hooks of its folder.
fn equip(agent: Agent, config: &Config, mcp: &mut Option<Arc<Mcp>>) -> Result<Agent> {
    if mcp.as_ref().is_none_or(|m| m.cwd() != agent.cwd) {
        *mcp = Mcp::start(
            &tokio::runtime::Handle::current(),
            &config.mcp_servers,
            &agent.cwd,
        );
    }
    let permissions = Permissions::load(&agent.cwd)?;
    let hooks = Hooks::load(&agent.cwd)?;
    Ok(agent
        .with_mcp(mcp.clone())
        .with_web_search(config.web_search.clone())
        .with_memory(config.memory)
        .with_permissions(permissions)
        .with_hooks(hooks))
}

fn print_banner(agent: &Agent) {
    println!(
        "{DIM}agentex · {} · {}{} · mode {} · session {}{RESET}",
        agent.provider.name,
        agent.provider.model,
        agent
            .provider
            .effort
            .as_deref()
            .map(|e| format!(" · effort {e}"))
            .unwrap_or_default(),
        agent.mode.label(),
        agent.session_id
    );
}

/// `/resume`: the agent for saved session `id`, keeping its provider and
/// model while that provider is configured (the current one otherwise).
async fn resume_session(
    id: &str,
    session: &SessionHandle,
    mcp: &mut Option<Arc<Mcp>>,
) -> Result<Agent> {
    let saved = Session::load(id)?;
    let config = Config::load()?;
    let (reply, rx) = tokio::sync::oneshot::channel();
    session.send(Command::Current(reply));
    let current = match rx.await {
        Ok((_, p)) => p,
        Err(_) => config.provider(None)?,
    };
    let provider = slash::resumed_provider(&config, &saved, &current);
    print_recap(&saved);
    equip(Agent::resume(saved, provider), &config, mcp)
}

/// `/mcp` on a CLI engine: lists its own MCP servers, or shows what the
/// project's `approve` runs and asks whether it may.
async fn own_servers(
    session: &SessionHandle,
    mcp: &Option<Arc<Mcp>>,
    cwd: &std::path::Path,
    approve: Option<&str>,
    stdin: &mut Input,
) -> Result<()> {
    use agentex_core::own_mcp::{Access, Approvals, Cli, Scope, Setup, list, managed_names};
    let (reply, rx) = tokio::sync::oneshot::channel();
    session.send(Command::Current(reply));
    let Some((cli, provider)) = rx.await.ok().and_then(|(_, p)| Some((Cli::of(p.api)?, p))) else {
        if approve.is_some() {
            println!("{DIM}this provider has no MCP servers of its own{RESET}");
        }
        return Ok(());
    };
    let setup = Setup::load();
    let managed = managed_names(mcp.iter().flat_map(|m| m.configs().keys()));
    let servers = match list(cli, &setup, &provider.base_url, cwd, &managed).await {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{RED}{e:#}{RESET}");
            return Ok(());
        }
    };
    let Some(name) = approve else {
        if !servers.is_empty() {
            println!("{DIM}{}'s own:{RESET}", cli.label());
        }
        for s in &servers {
            println!(
                "{DIM}{} ({}): {} · {}{RESET}",
                s.label(),
                s.scope.label(),
                s.state(cwd),
                s.summary()
            );
        }
        return Ok(());
    };
    let mut found = false;
    for s in servers.iter().filter(|s| {
        s.name == name
            && s.scope == Scope::Project
            && matches!(s.access, Access::NeedsApproval { .. })
    }) {
        found = true;
        println!("{CYAN}? this project's {name}, from {:?}:{RESET}", s.source);
        println!("  {}", s.summary());
        print!("{CYAN}let {} run it? [y]es / [n]o:{RESET} ", cli.label());
        std::io::stdout().flush()?;
        // No input, or anything but yes: it stays off.
        let answer = stdin.next_line().await?.unwrap_or_default();
        if !matches!(answer.trim(), "y" | "yes") {
            println!("{DIM}not approved{RESET}");
            continue;
        }
        match Approvals::approve(&setup, cwd, s) {
            Ok(()) => println!("{DIM}approved {name}{RESET}"),
            Err(e) => eprintln!("{RED}{e:#}{RESET}"),
        }
    }
    if !found {
        println!("{DIM}no server of this project named '{name}' waits for approval{RESET}");
    }
    Ok(())
}

/// Whether `line` is `name`, alone or followed by arguments.
fn is_command(line: &str, name: &str) -> bool {
    let line = line.trim();
    line == name || line.strip_prefix(name).is_some_and(|r| r.starts_with(' '))
}

/// `/mode [MODE]`, `/model [ARG]` and `/effort [LEVEL]`: shows or switches.
async fn switch(line: &str, session: &SessionHandle) {
    let (reply, rx) = tokio::sync::oneshot::channel();
    session.send(Command::Current(reply));
    let Ok((mode, provider)) = rx.await else {
        return;
    };
    let effort = line
        .strip_prefix("/effort")
        .or_else(|| line.strip_prefix("/variant"));
    let text = if let Some(args) = effort {
        let r = slash::effort(&provider, args);
        if let Some(p) = r.switch {
            session.send(Command::SetProvider(p));
        }
        r.text
    } else if let Some(args) = line.strip_prefix("/model") {
        let config = match Config::load() {
            Ok(c) => c,
            Err(e) => {
                println!("{RED}error: {e:#}{RESET}");
                return;
            }
        };
        let r = slash::model(&config, &provider, args);
        if let Some(p) = r.switch {
            session.send(Command::SetProvider(p));
        }
        r.text
    } else {
        let r = slash::mode(mode, line.strip_prefix("/mode").unwrap_or(""));
        if let Some(m) = r.switch {
            session.send(Command::SetMode(m));
        }
        r.text
    };
    println!("{DIM}{text}{RESET}");
}

/// Loads the images a prompt mentions as `@path`; `None`, after saying why,
/// when one can't be read.
fn attach_images(prompt: &str, cwd: &std::path::Path) -> Option<Vec<ImageSource>> {
    let mut images = Vec::new();
    for path in image::mentions(prompt, cwd) {
        match image::load(&path) {
            Ok(img) => {
                println!(
                    "{DIM}[image {} · {}]{RESET}",
                    path.strip_prefix(cwd).unwrap_or(&path).display(),
                    img.size_label()
                );
                images.push(img);
            }
            Err(e) => {
                println!("{RED}error: {e:#}{RESET}");
                return None;
            }
        }
    }
    Some(images)
}

/// `/rewind [ID|latest] [both|conversation|code]`: goes back to before a
/// prompt. Without arguments, lists the checkpoints and asks.
async fn rewind(
    args: &str,
    session: &SessionHandle,
    events: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEvent>,
    stdin: &mut Input,
) -> Result<()> {
    let (reply, rx) = tokio::sync::oneshot::channel();
    session.send(Command::Checkpoints(reply));
    let checkpoints = rx.await.unwrap_or_default();
    if checkpoints.is_empty() {
        println!("{DIM}nothing to rewind yet{RESET}");
        return Ok(());
    }
    let mut words = args.split_whitespace();
    let target = match words.next() {
        Some("latest") => checkpoints.last(),
        Some(id) => match id.parse::<u32>() {
            Ok(id) => checkpoints.iter().find(|c| c.id == id),
            Err(_) => {
                println!("{RED}usage: /rewind [ID|latest] [both|conversation|code]{RESET}");
                return Ok(());
            }
        },
        None => {
            for c in &checkpoints {
                let mut info = vec![session::ago(c.created_at)];
                if c.files > 0 {
                    info.push(format!(
                        "{} file{}",
                        c.files,
                        if c.files == 1 { "" } else { "s" }
                    ));
                }
                if c.untracked > 0 {
                    info.push(format!("{} not undoable", c.untracked));
                }
                if !c.conversation {
                    info.push("summarized: code only".into());
                }
                println!(
                    "{CYAN}{:>3}{RESET}  {}  {DIM}{}{RESET}",
                    c.id,
                    agentex_core::checkpoint::short_prompt(&c.prompt),
                    info.join(" · ")
                );
            }
            print!("rewind to before which prompt? (empty cancels) ");
            std::io::stdout().flush()?;
            let answer = stdin.next_line().await?.unwrap_or_default();
            let Ok(id) = answer.trim().parse::<u32>() else {
                return Ok(());
            };
            checkpoints.iter().find(|c| c.id == id)
        }
    };
    let Some(target) = target else {
        println!("{RED}no such checkpoint{RESET}");
        return Ok(());
    };
    let scope = match words.next() {
        Some(w) => match Scope::parse(w) {
            Some(s) => s,
            None => {
                println!("{RED}scope must be both, conversation or code{RESET}");
                return Ok(());
            }
        },
        None if !target.conversation => Scope::Code,
        None if !args.is_empty() => Scope::Both,
        None => {
            print!(
                "restore [b]oth conversation and code / [c]onversation only / co[d]e only? [b] "
            );
            std::io::stdout().flush()?;
            match stdin.next_line().await?.unwrap_or_default().trim() {
                "" | "b" | "both" => Scope::Both,
                "c" | "conversation" => Scope::Conversation,
                "d" | "code" => Scope::Code,
                _ => return Ok(()),
            }
        }
    };
    session.send(Command::Rewind {
        id: target.id,
        scope,
    });
    loop {
        let ev = tokio::select! {
            ev = events.recv() => ev,
            r = stdin.read(false) => {
                r?;
                println!("{DIM}[stopped waiting]{RESET}");
                break;
            }
        };
        let Some(ev) = ev else { break };
        match ev {
            AgentEvent::Rewound { report, prompt, .. } => {
                println!("{DIM}{report}{RESET}");
                if let Some(p) = prompt {
                    println!(
                        "{DIM}the prompt was:{RESET}
{p}"
                    );
                }
                break;
            }
            AgentEvent::Error(e) => {
                println!("{RED}error: {e}{RESET}");
                break;
            }
            _ => {}
        }
    }
    Ok(())
}

/// `/fork [ID|latest]`: goes on in a copy of the session, of all of it or
/// of what came before prompt ID.
async fn fork(
    args: &str,
    session: &SessionHandle,
    events: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEvent>,
    stdin: &mut Input,
) -> Result<()> {
    let id = match args {
        "" | "latest" => None,
        a => match a.parse::<u32>() {
            Ok(id) => Some(id),
            Err(_) => {
                println!("{RED}usage: /fork [ID|latest] (IDs as /rewind lists them){RESET}");
                return Ok(());
            }
        },
    };
    session.send(Command::Fork(id));
    loop {
        let ev = tokio::select! {
            ev = events.recv() => ev,
            r = stdin.read(false) => {
                r?;
                println!("{DIM}[stopped waiting]{RESET}");
                break;
            }
        };
        let Some(ev) = ev else { break };
        match ev {
            AgentEvent::Forked { report, prompt, .. } => {
                println!("{DIM}{report}{RESET}");
                if let Some(p) = prompt {
                    println!("{DIM}the prompt was:{RESET}\n{p}");
                }
                break;
            }
            AgentEvent::Error(e) => {
                println!("{RED}error: {e}{RESET}");
                break;
            }
            _ => {}
        }
    }
    Ok(())
}

enum Resume {
    Latest,
    Pick,
    Id(String),
}

/// Lists this folder's sessions and reads a choice. `None` if there are none
/// or the user picks nothing.
async fn pick_session(cwd: &std::path::Path, stdin: &mut Input) -> Result<Option<String>> {
    pick_from(cwd, session::list(Some(cwd)), stdin).await
}

/// Lists `sessions` and reads a choice; `None` if there are none or the
/// user picks nothing.
async fn pick_from(
    cwd: &std::path::Path,
    sessions: Vec<session::SessionMeta>,
    stdin: &mut Input,
) -> Result<Option<String>> {
    if sessions.is_empty() {
        println!("no saved sessions for {}", cwd.display());
        return Ok(None);
    }
    for (i, s) in sessions.iter().take(20).enumerate() {
        println!(
            "{CYAN}{:>2}{RESET}  {}  {DIM}{} · {} · {}{RESET}",
            i + 1,
            if s.title.is_empty() {
                "(untitled)"
            } else {
                &s.title
            },
            session::ago(s.updated_at),
            s.model,
            s.id
        );
    }
    print!("resume which? [1] ");
    std::io::stdout().flush()?;
    // Ctrl+C or end of input picks nothing.
    let Some(answer) = stdin.next_line().await? else {
        return Ok(None);
    };
    let answer = answer.trim();
    let n: usize = if answer.is_empty() {
        1
    } else {
        answer.parse().unwrap_or(0)
    };
    Ok(sessions
        .get(n.wrapping_sub(1))
        .filter(|_| n <= 20)
        .map(|s| s.id.clone()))
}

/// Shows the tail of a resumed conversation.
fn print_recap(s: &Session) {
    println!(
        "{DIM}resumed {} · {} · {} messages{RESET}",
        s.id,
        s.cwd.display(),
        s.history.len()
    );
    let texts: Vec<(Role, &str)> = s
        .history
        .iter()
        .flat_map(|m| m.content.iter().map(move |b| (m.role, b)))
        .filter_map(|(role, b)| match b {
            Block::Text { text } if !session::is_hidden(text) => Some((
                role,
                agentex_core::followup::unwrap_guide(text).unwrap_or(text),
            )),
            _ => None,
        })
        .collect();
    for (role, text) in &texts[texts.len().saturating_sub(4)..] {
        let text: String = text.lines().take(8).collect::<Vec<_>>().join("\n");
        match role {
            Role::User => println!("\n{CYAN}›{RESET} {text}"),
            Role::Assistant => println!("{text}"),
        }
    }
}

/// Shows a turn, and the turns of the follow-ups queued during it, until
/// the agent is idle. With `followup` (how to send them, and the folder for
/// `@path` images), lines typed meanwhile are sent as follow-ups.
async fn run_turn(
    session: &SessionHandle,
    events: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEvent>,
    stdin: &mut Input,
    followup: Option<(Followup, &std::path::Path)>,
) -> Result<()> {
    show_events(None, session, events, stdin, followup).await
}

/// [`run_turn`], starting with an event that arrived while the agent was
/// idle: a background task that ended (its turn follows) or asks for a
/// permission.
async fn show_events(
    mut first: Option<AgentEvent>,
    session: &SessionHandle,
    events: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEvent>,
    stdin: &mut Input,
    followup: Option<(Followup, &std::path::Path)>,
) -> Result<()> {
    let mut reading = followup.is_some();
    // An event that arrived while idle and is not a turn (a background
    // agent asking for a permission): answer it and go back to the prompt.
    let once = first
        .as_ref()
        .is_some_and(|e| !matches!(e, AgentEvent::TurnStarted));
    let mut running = !once;
    // Follow-ups typed here and not sent or dropped yet.
    let mut waiting: HashSet<u64> = HashSet::new();
    let mut thinking = false;
    // Whether the current response has printed text that a retry would discard.
    let mut streamed = false;
    // Calls that printed their output live.
    let mut live: HashSet<String> = HashSet::new();
    // Headers of calls not finished yet. Read-only calls run in parallel, so
    // their headers all come first and each result names its call again.
    let mut open_calls: HashMap<String, String> = HashMap::new();
    // Id of the call whose header is the last thing printed.
    let mut last_header: Option<String> = None;
    let mut usage = None;
    let mut status_tasks = StatusTaskSet::new();
    loop {
        let ev = if let Some(ev) = first.take() {
            Some(ev)
        } else {
            tokio::select! {
            result = status_tasks.join_next(), if !status_tasks.is_empty() => {
                if let Some(result) = result {
                    print_status_result(result?)?;
                }
                continue;
            }
            r = stdin.read(reading) => {
                match r? {
                    Read::Interrupt => {
                        session.cancel();
                        println!("\n{RED}[cancelled]{RESET}");
                    }
                    Read::Eof => reading = false,
                    Read::Line(line) => {
                        if let Some((mode, cwd)) = followup {
                            match send_followup(session, line.trim(), mode, cwd) {
                                Some(FollowupAction::Sent(id)) => { waiting.insert(id); }
                                Some(FollowupAction::Status(task)) => queue_status(&mut status_tasks, task),
                                None => {}
                            }
                        }
                    }
                }
                std::io::stdout().flush()?;
                continue;
            }
            ev = events.recv() => ev,
            }
        };
        let Some(ev) = ev else {
            return Ok(finish_status_tasks(&mut status_tasks).await?);
        };
        if thinking && !matches!(ev, AgentEvent::ThinkingDelta(_)) {
            println!("{RESET}");
            thinking = false;
        }
        match ev {
            AgentEvent::CancelConfirmed | AgentEvent::Settled(_) => {}
            AgentEvent::TurnStarted => running = true,
            AgentEvent::FollowupSent { id, text, guided } => {
                waiting.remove(&id);
                let how = if guided { " [guide]" } else { "" };
                println!("\n{CYAN}›{RESET} {text}{DIM}{how}{RESET}");
            }
            AgentEvent::FollowupsDropped(dropped) => {
                for p in dropped {
                    waiting.remove(&p.id);
                    println!("{RED}[not sent: {}]{RESET}", p.prompt.text);
                }
                if !running && waiting.is_empty() {
                    return Ok(finish_status_tasks(&mut status_tasks).await?);
                }
            }
            AgentEvent::FollowupRemoved { id } => {
                waiting.remove(&id);
            }
            AgentEvent::Checkpoint { .. }
            | AgentEvent::FollowupUnfinished { .. }
            | AgentEvent::Rewound { .. }
            | AgentEvent::Forked { .. } => {}
            AgentEvent::TextDelta(t) => {
                streamed = true;
                print!("{t}");
            }
            AgentEvent::ThinkingDelta(t) => {
                streamed = true;
                if !thinking {
                    print!("{DIM}");
                    thinking = true;
                }
                print!("{t}");
            }
            AgentEvent::ToolCall {
                id,
                name,
                summary,
                diff,
                ..
            } => {
                streamed = false;
                let header = format!("{CYAN}● {name}{RESET} {summary}");
                println!("\n{header}");
                open_calls.insert(id.clone(), header);
                last_header = Some(id);
                if let Some(d) = diff {
                    print_diff(&d);
                }
            }
            AgentEvent::ToolOutput { id, text } => {
                live.insert(id);
                for l in text.lines() {
                    println!("{DIM}  │ {l}{RESET}");
                }
            }
            AgentEvent::ToolResult {
                id,
                content,
                is_error,
                ..
            } => {
                let header = open_calls.remove(&id);
                if last_header.take().as_ref() != Some(&id)
                    && let Some(h) = header
                {
                    println!("{h}");
                }
                let color = if is_error { RED } else { DIM };
                let content = agentex_core::agent::unframe_handback(&content);
                let lines: Vec<&str> = content.lines().collect();
                if live.remove(&id) {
                    // Already shown as it came; only say how it ended
                    // ("[exit code 1]", "[timed out …]") or why it failed.
                    let last = lines.last().copied().unwrap_or("");
                    if is_error || last.starts_with('[') {
                        println!("{color}  │ {last}{RESET}");
                    }
                } else {
                    for l in lines.iter().take(6) {
                        println!("{color}  │ {l}{RESET}");
                    }
                    if lines.len() > 6 {
                        println!("{DIM}  │ … {} more lines{RESET}", lines.len() - 6);
                    }
                }
            }
            AgentEvent::PermissionRequest {
                tool,
                summary,
                allow_always,
                project_rules,
                reply,
                ..
            } => {
                let always = if allow_always {
                    "[a]lways this session / "
                } else {
                    ""
                };
                let project = if project_rules.is_empty() {
                    String::new()
                } else {
                    format!("[p]roject: always allow {} / ", project_rules.join(", "))
                };
                print!("{CYAN}? allow {tool}: {summary}{RESET}  [y]es / {always}{project}[n]o: ");
                std::io::stdout().flush()?;
                // End of input (closed or redirected stdin, Ctrl+D) means
                // nobody can answer: deny. Only an empty line allows.
                // Ctrl+C denies and stops the turn.
                match stdin.next_line().await? {
                    None => {
                        let why = if interrupt(stdin, session, running) {
                            "cancelled"
                        } else {
                            "no input"
                        };
                        println!("{RED}denied ({why}){RESET}");
                        let _ = reply.send(Decision::Deny);
                    }
                    Some(answer) => {
                        let _ = reply.send(match answer.trim() {
                            "y" | "yes" | "" => Decision::Allow,
                            "a" | "always" if allow_always => Decision::AllowAlways,
                            "p" | "project" if !project_rules.is_empty() => Decision::AllowProject,
                            _ => Decision::Deny,
                        });
                    }
                }
            }
            AgentEvent::Question {
                questions, reply, ..
            } => {
                let mut answers = Vec::with_capacity(questions.len());
                for q in &questions {
                    println!("{CYAN}? [{}] {}{RESET}", q.header, q.question);
                    for (i, o) in q.options.iter().enumerate() {
                        if o.description.is_empty() {
                            println!("  {}. {}", i + 1, o.label);
                        } else {
                            println!("  {}. {} {DIM}— {}{RESET}", i + 1, o.label, o.description);
                        }
                    }
                    let pick = if q.multi_select {
                        "numbers, comma-separated"
                    } else {
                        "a number"
                    };
                    print!("{CYAN}answer ({pick}, or type your own; empty skips):{RESET} ");
                    std::io::stdout().flush()?;
                    // End of input: nobody can answer the rest.
                    let Some(line) = stdin.next_line().await? else {
                        if !interrupt(stdin, session, running) {
                            println!("{RED}no answer (no input){RESET}");
                        }
                        break;
                    };
                    answers.push(agentex_core::ask::parse_typed(q, &line));
                }
                let _ = reply.send(answers);
            }
            // Unanswered, the call says it needs the app: only it knows the
            // project's tasks.
            AgentEvent::ProjectStatus { reply } => drop(reply),
            // The same: the other chats are the app's.
            AgentEvent::FollowUpWorktree { reply, .. } => drop(reply),
            AgentEvent::StartWorktree { issue, reply, .. } => {
                // The CLI has no chats to start: the app does that.
                println!(
                    "{DIM}start_worktree #{issue}: only the agentex app starts worktree chats{RESET}"
                );
                let _ = reply.send(Err(
                    "worktree chats are started from the agentex app, not the CLI; tell the user to work on the issue there".into(),
                ));
            }
            AgentEvent::PlanApproval { plan, reply, .. } => {
                println!("{CYAN}? the model's plan:{RESET}");
                for l in plan.lines() {
                    println!("  {l}");
                }
                print!(
                    "{CYAN}approve and exit plan mode? [y]es / [n]o, keep planning / or type what to change:{RESET} "
                );
                std::io::stdout().flush()?;
                // End of input: nobody can approve, so it stays a plan.
                let answer = stdin.next_line().await?.unwrap_or_else(|| "n".into());
                interrupt(stdin, session, running);
                let _ = reply.send(match answer.trim() {
                    // Like a permission prompt, an empty line says yes.
                    "y" | "yes" | "" => PlanReply::Approve,
                    "n" | "no" => PlanReply::KeepPlanning(String::new()),
                    feedback => PlanReply::KeepPlanning(feedback.into()),
                });
            }
            AgentEvent::ModeChanged(m) => println!("\n{DIM}[mode: {}]{RESET}", m.label()),
            AgentEvent::HookReview { hooks, reply } => {
                println!("{CYAN}? this project's .agentex/config.toml runs these hooks:{RESET}");
                for h in &hooks {
                    println!("  {h}");
                }
                print!("{CYAN}trust them? [y]es / [n]o:{RESET} ");
                std::io::stdout().flush()?;
                // No input, or anything but yes: leave them off.
                let answer = stdin.next_line().await?.unwrap_or_default();
                interrupt(stdin, session, running);
                let _ = reply.send(matches!(answer.trim(), "y" | "yes"));
            }
            AgentEvent::Notice(n) => println!("\n{DIM}[{n}]{RESET}"),
            AgentEvent::Todos(todos) => {
                for t in todos {
                    let mark = match t.status.as_str() {
                        "completed" => "✔",
                        "in_progress" => "▸",
                        _ => "○",
                    };
                    println!("{DIM}  {mark} {}{RESET}", t.content);
                }
            }
            AgentEvent::Retrying {
                attempt,
                max,
                delay,
                reason,
            } => {
                let discarded = if streamed {
                    "; partial response discarded"
                } else {
                    ""
                };
                println!(
                    "\n{DIM}[retrying ({attempt}/{max}) in {:.1}s{discarded}: {}]{RESET}",
                    delay.as_secs_f32(),
                    reason
                        .lines()
                        .next()
                        .unwrap_or("")
                        .chars()
                        .take(200)
                        .collect::<String>()
                );
                streamed = false;
            }
            AgentEvent::Usage(u) => usage = Some(u),
            AgentEvent::ContextTokens(_)
            | AgentEvent::ContextWindow(_)
            | AgentEvent::ContextBreakdown(_) => {}
            AgentEvent::Compacted { summarized, kept } => {
                println!(
                    "{DIM}[compacted: {summarized} earlier messages summarized, {kept} kept]{RESET}"
                );
            }
            AgentEvent::Error(e) => println!("\n{RED}error: {e}{RESET}"),
            AgentEvent::TurnEnded => {
                println!();
                if let Some(u) = usage {
                    println!(
                        "{DIM}[tokens in {} (cached {}) · out {}]{RESET}",
                        u.input_tokens, u.cache_read_tokens, u.output_tokens
                    );
                }
                running = false;
                // A follow-up still waiting starts the next turn or is
                // dropped; either way an event for it follows.
                if waiting.is_empty() {
                    return Ok(finish_status_tasks(&mut status_tasks).await?);
                }
            }
        }
        std::io::stdout().flush()?;
        if once && !running {
            return Ok(finish_status_tasks(&mut status_tasks).await?);
        }
    }
}

/// Whether the last line read ended on Ctrl+C; then the turn, if one is
/// `running`, is cancelled (an idle prompt from a background task only gets
/// its "no").
fn interrupt(stdin: &mut Input, session: &SessionHandle, running: bool) -> bool {
    let hit = stdin.take_interrupted();
    if hit && running {
        session.cancel();
        println!("{RED}[cancelled]{RESET}");
    }
    hit
}

/// Handles a line typed during a turn; its action, or `None` when nothing was
/// sent (empty, a command that can't run now, an image that can't be read).
fn send_followup(
    session: &SessionHandle,
    line: &str,
    mode: Followup,
    cwd: &std::path::Path,
) -> Option<FollowupAction> {
    if line.is_empty() {
        return None;
    }
    let command = line.split_whitespace().next().unwrap_or("");
    if command == "/help" {
        let text = slash::help(slash::Client::Cli, &line["/help".len()..], cwd);
        println!("\n{DIM}{text}{RESET}");
        return None;
    }
    if slash::is_status(line) {
        return Some(FollowupAction::Status(start_cli_status(cwd, session)));
    }
    if slash::is_skill_list(line) {
        println!("\n{DIM}{}{RESET}", slash::skills(cwd));
        return None;
    }
    if let Some(args) = slash::plugins_args(line) {
        println!("\n{DIM}{}{RESET}", agentex_core::plugins::command(args));
        return None;
    }
    if [
        "/new",
        "/clear",
        "/fork",
        "/exit",
        "/mcp",
        "/compact",
        "/rewind",
        "/mode",
        "/model",
        "/effort",
        "/variant",
        "/resume",
        "/continue",
    ]
    .contains(&command)
    {
        println!(
            "\n{DIM}[{command} can't run while the agent works; wait for the turn to end, or Ctrl+C]{RESET}"
        );
        return None;
    }
    let images = attach_images(line, cwd)?;
    let p = session.follow_up(
        Prompt {
            text: line.to_string(),
            images,
        },
        mode,
    );
    let how = match p.mode {
        Followup::Queue => "queued for the next turn",
        Followup::Guide => "will join this turn",
    };
    println!("\n{DIM}[{how}]{RESET}");
    Some(FollowupAction::Sent(p.id))
}

enum FollowupAction {
    Sent(u64),
    Status(tokio::task::JoinHandle<String>),
}

fn start_cli_status(
    cwd: &std::path::Path,
    session: &SessionHandle,
) -> tokio::task::JoinHandle<String> {
    let cwd = cwd.to_path_buf();
    let session = session.clone();
    tokio::task::spawn_blocking(move || cli_status(&cwd, &session))
}

async fn cli_status_async(cwd: &std::path::Path, session: &SessionHandle) -> String {
    match start_cli_status(cwd, session).await {
        Ok(text) => text,
        Err(error) => format!("Could not read status: {error}"),
    }
}

fn cli_status(cwd: &std::path::Path, session: &SessionHandle) -> String {
    let tasks = session.tasks();
    let agents = vec![agentex_core::status::WorktreeAgent {
        cwd: cwd.to_path_buf(),
        label: "Current session".into(),
        tasks: tasks
            .iter()
            .filter(|t| t.running)
            .map(|t| format!("{}: {}", t.kind.label(), t.title))
            .collect(),
    }];
    agentex_core::status::collect_with_agents(cwd, &tasks, &agents).text()
}

type StatusTaskSet = tokio::task::JoinSet<Result<String, tokio::task::JoinError>>;

fn queue_status(tasks: &mut StatusTaskSet, task: tokio::task::JoinHandle<String>) {
    tasks.spawn(task);
}

async fn collect_status_results(
    tasks: &mut StatusTaskSet,
) -> Vec<Result<String, tokio::task::JoinError>> {
    let mut results = Vec::new();
    while let Some(result) = tasks.join_next().await {
        results.push(result.expect("status task panicked"));
    }
    results
}

async fn finish_status_tasks(tasks: &mut StatusTaskSet) -> std::io::Result<()> {
    for result in collect_status_results(tasks).await {
        print_status_result(result)?;
    }
    std::io::stdout().flush()
}

fn print_status_result(result: Result<String, tokio::task::JoinError>) -> std::io::Result<()> {
    match result {
        Ok(text) => println_status(&text),
        Err(error) => println!("\nCould not read status: {error}"),
    }
    std::io::stdout().flush()
}

fn println_status(text: &str) {
    if std::io::stdout().is_terminal() {
        println!("\n{DIM}{text}{RESET}");
    } else {
        println!("\n{text}");
    }
}

const MAX_DIFF_LINES: usize = 80;

/// Prints a unified diff with +/- lines colored, skipping the file headers.
fn print_diff(diff: &str) {
    let lines: Vec<&str> = diff
        .lines()
        .filter(|l| !l.starts_with("--- ") && !l.starts_with("+++ "))
        .collect();
    if lines.is_empty() {
        println!("{DIM}  │ (no changes){RESET}");
        return;
    }
    for l in lines.iter().take(MAX_DIFF_LINES) {
        let color = match l.as_bytes().first() {
            Some(b'+') => GREEN,
            Some(b'-') => RED,
            Some(b'@') => CYAN,
            _ => DIM,
        };
        println!("{color}  │ {l}{RESET}");
    }
    if lines.len() > MAX_DIFF_LINES {
        println!(
            "{DIM}  │ … {} more lines{RESET}",
            lines.len() - MAX_DIFF_LINES
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{StatusTaskSet, collect_status_results, queue_status};

    #[tokio::test]
    async fn pending_status_survives_another_select_branch_and_is_drained() {
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move { release_rx.await.unwrap() });
        let mut tasks = StatusTaskSet::new();
        queue_status(&mut tasks, task);

        let (other_tx, other_rx) = tokio::sync::oneshot::channel();
        other_tx.send(()).unwrap();
        tokio::select! {
            result = tasks.join_next(), if !tasks.is_empty() => {
                panic!("pending status unexpectedly completed: {result:?}");
            }
            _ = other_rx => {}
        }
        assert_eq!(
            tasks.len(),
            1,
            "losing select branch dropped the status task"
        );

        release_tx.send("status report".into()).unwrap();
        let results = collect_status_results(&mut tasks).await;
        assert_eq!(results.len(), 1);
        assert_eq!(
            results.into_iter().next().unwrap().unwrap(),
            "status report"
        );
    }
}
