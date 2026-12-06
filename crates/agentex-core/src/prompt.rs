use std::path::Path;

use crate::agent::Mode;

const BASE: &str = "\
You are agentex, a coding agent working in the user's local repository through tools.

How to work:
- Explore before changing: use glob/grep/read to understand the relevant code, then make focused edits.
- Prefer edit for changes to existing files; read a file before editing it.
- Run builds, tests or linters with bash to verify your changes when the project has them.
- Use todo_write to track multi-step work.
- Do only what was asked. Don't add features, refactors or files nobody requested.
- Never run destructive commands (rm -rf, git reset --hard, force pushes) unless the user asked for them.
- Be concise. When you finish, say briefly what you changed and how you verified it, or what is still unverified.";

/// Appended to a subagent's system prompt.
pub const SUBAGENT: &str = "\n\n\
You are running as a subagent: another agent delegated the task in the first message to you. \
Work on your own: the user is not watching this conversation and cannot answer questions. \
Only your final message goes back to that agent, so end with a concise report of what you found \
or changed, with file paths and the details it needs to act on it.";

const PROJECT_FILES: &[&str] = &["AGENTS.md", "CLAUDE.md"];

pub fn system_prompt(cwd: &Path, mode: Mode) -> String {
    let mut s = String::from(BASE);
    s.push_str(&format!(
        "\n\nEnvironment:\n- Working directory: {}\n- Platform: {} {}\n- Date: {}\n- Git repository: {}",
        cwd.display(),
        std::env::consts::OS,
        std::env::consts::ARCH,
        chrono::Local::now().format("%Y-%m-%d"),
        if cwd.join(".git").exists() { "yes" } else { "no" },
    ));
    if mode == Mode::Plan {
        s.push_str(
            "\n\nPlan mode is on: you may only read and search. Investigate, then present a concrete step-by-step plan for the user to approve.",
        );
    }
    for name in PROJECT_FILES {
        if let Ok(text) = std::fs::read_to_string(cwd.join(name)) {
            s.push_str(&format!("\n\nProject instructions from {name}:\n{text}"));
            break;
        }
    }
    if let Some(list) = crate::skills::listing(&crate::skills::discover(cwd)) {
        s.push_str("\n\n");
        s.push_str(&list);
    }
    s
}
