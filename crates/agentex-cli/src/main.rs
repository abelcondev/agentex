//! Minimal terminal front end for agentex-core.
//!
//! agentex [--provider NAME] [--mode ask|edits|plan|bypass] [-p PROMPT]

use std::io::Write;

use agentex_core::{Agent, AgentEvent, Command, Config, Decision, Mode, SessionHandle};
use anyhow::{Result, bail};
use tokio::io::{AsyncBufReadExt, BufReader, Lines, Stdin};

const DIM: &str = "\x1b[2m";
const CYAN: &str = "\x1b[36m";
const RED: &str = "\x1b[31m";
const RESET: &str = "\x1b[0m";

#[tokio::main]
async fn main() -> Result<()> {
    let mut provider = None;
    let mut model = None;
    let mut mode = Mode::Default;
    let mut one_shot = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--provider" => provider = args.next(),
            "--model" => model = args.next(),
            "--mode" => {
                mode = match args.next().as_deref() {
                    Some("ask") => Mode::Default,
                    Some("edits") => Mode::AcceptEdits,
                    Some("plan") => Mode::Plan,
                    Some("bypass") => Mode::Bypass,
                    other => bail!("unknown mode {other:?}"),
                }
            }
            "-p" => one_shot = args.next(),
            "-h" | "--help" => {
                println!("agentex [--provider NAME] [--model ID] [--mode ask|edits|plan|bypass] [-p PROMPT]");
                return Ok(());
            }
            other => bail!("unknown argument {other}"),
        }
    }

    let config = Config::load()?;
    let mut provider = config.provider(provider.as_deref())?;
    if let Some(m) = model {
        provider.model = m;
    }
    println!("{DIM}agentex · {} · {} · mode {}{RESET}", provider.name, provider.model, mode.label());
    let mut agent = Agent::new(provider, std::env::current_dir()?);
    agent.mode = mode;
    let (session, mut events) = SessionHandle::spawn(&tokio::runtime::Handle::current(), agent);
    let mut stdin = BufReader::new(tokio::io::stdin()).lines();

    loop {
        let prompt = match one_shot.take() {
            Some(p) => p,
            None => {
                print!("\n{CYAN}›{RESET} ");
                std::io::stdout().flush()?;
                match stdin.next_line().await? {
                    Some(l) if l.trim() == "/clear" => {
                        session.send(Command::Clear);
                        continue;
                    }
                    Some(l) if l.trim() == "/exit" => break,
                    Some(l) if l.trim().is_empty() => continue,
                    Some(l) => l,
                    None => break,
                }
            }
        };
        session.send(Command::Prompt(prompt));
        run_turn(&session, &mut events, &mut stdin).await?;
        if std::env::args().any(|a| a == "-p") {
            break;
        }
    }
    Ok(())
}

async fn run_turn(
    session: &SessionHandle,
    events: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEvent>,
    stdin: &mut Lines<BufReader<Stdin>>,
) -> Result<()> {
    let mut thinking = false;
    let mut usage = None;
    loop {
        let ev = tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                session.cancel();
                println!("\n{RED}[cancelled]{RESET}");
                continue;
            }
            ev = events.recv() => ev,
        };
        let Some(ev) = ev else { return Ok(()) };
        if thinking && !matches!(ev, AgentEvent::ThinkingDelta(_)) {
            println!("{RESET}");
            thinking = false;
        }
        match ev {
            AgentEvent::TurnStarted => {}
            AgentEvent::TextDelta(t) => print!("{t}"),
            AgentEvent::ThinkingDelta(t) => {
                if !thinking {
                    print!("{DIM}");
                    thinking = true;
                }
                print!("{t}");
            }
            AgentEvent::ToolCall { name, summary, .. } => {
                println!("\n{CYAN}● {name}{RESET} {summary}");
            }
            AgentEvent::ToolResult { content, is_error, .. } => {
                let color = if is_error { RED } else { DIM };
                let lines: Vec<&str> = content.lines().collect();
                for l in lines.iter().take(6) {
                    println!("{color}  │ {l}{RESET}");
                }
                if lines.len() > 6 {
                    println!("{DIM}  │ … {} more lines{RESET}", lines.len() - 6);
                }
            }
            AgentEvent::PermissionRequest { tool, summary, reply } => {
                print!("{CYAN}? allow {tool}: {summary}{RESET}  [y]es / [a]lways / [n]o: ");
                std::io::stdout().flush()?;
                let answer = stdin.next_line().await?.unwrap_or_default();
                let _ = reply.send(match answer.trim() {
                    "y" | "yes" | "" => Decision::Allow,
                    "a" | "always" => Decision::AllowAlways,
                    _ => Decision::Deny,
                });
            }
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
            AgentEvent::Usage(u) => usage = Some(u),
            AgentEvent::Error(e) => println!("\n{RED}error: {e}{RESET}"),
            AgentEvent::TurnEnded => {
                println!();
                if let Some(u) = usage {
                    println!(
                        "{DIM}[tokens in {} (cached {}) · out {}]{RESET}",
                        u.input_tokens, u.cache_read_tokens, u.output_tokens
                    );
                }
                return Ok(());
            }
        }
        std::io::stdout().flush()?;
    }
}
