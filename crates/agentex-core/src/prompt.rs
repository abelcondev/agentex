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

/// The main agent's system prompt; `memory` is its memory directory, if any
/// (see [`crate::memory`]).
pub fn system_prompt(cwd: &Path, mode: Mode, memory: Option<&Path>) -> String {
    let mut s = String::from(BASE);
    s.push_str(&environment(cwd));
    if mode == Mode::Plan {
        s.push_str(
            "\n\nPlan mode is on: you may only read and search. Investigate, then call exit_plan_mode with a concrete step-by-step plan for the user to approve. Once they approve it, you can make changes.",
        );
    }
    if let Some(root) = memory {
        s.push_str(&crate::memory::section(root));
    }
    if let Some(text) = project_instructions(cwd) {
        s.push_str(&text);
    }
    if let Some(list) = crate::skills::listing(&crate::skills::discover(cwd)) {
        s.push_str("\n\n");
        s.push_str(&list);
    }
    s
}

/// The environment section of a system prompt.
pub(crate) fn environment(cwd: &Path) -> String {
    format!(
        "\n\nEnvironment:\n- Working directory: {}\n- Platform: {} {}\n- Date: {}\n- Git repository: {}",
        cwd.display(),
        std::env::consts::OS,
        std::env::consts::ARCH,
        chrono::Local::now().format("%Y-%m-%d"),
        if cwd.join(".git").exists() {
            "yes"
        } else {
            "no"
        },
    )
}

/// The project's AGENTS.md (or CLAUDE.md), as a system prompt section.
pub(crate) fn project_instructions(cwd: &Path) -> Option<String> {
    PROJECT_FILES.iter().find_map(|name| {
        let text = std::fs::read_to_string(cwd.join(name)).ok()?;
        Some(format!("\n\nProject instructions from {name}:\n{text}"))
    })
}

/// Starts the text `/init` adds to its prompt, and the text skills add.
pub const COMMAND_TAG: &str = "<command-name>/";

/// For a prompt `/init [notes]`: the instructions that make the turn create
/// or update the workspace's AGENTS.md, worded as ZCode's /init.
pub fn init_command(prompt: &str, cwd: &Path) -> Option<String> {
    let rest = prompt.trim().strip_prefix("/init")?;
    if !(rest.is_empty() || rest.starts_with(char::is_whitespace)) {
        return None;
    }
    let notes = rest.trim();
    let target = cwd.join("AGENTS.md");
    let mut lines = vec![
        format!("{COMMAND_TAG}init</command-name>"),
        "You are running agentex's built-in /init command.".into(),
        String::new(),
        "Your task is to create or update a concise workspace instruction file for future agentex agents.".into(),
        String::new(),
        "Target:".into(),
        format!("- Workspace directory: {}", cwd.display()),
        format!("- Instruction file: {}", target.display()),
        "- File name must be exactly AGENTS.md.".into(),
        "- This command targets the current workspace only. Do not write files outside it.".into(),
    ];
    if !notes.is_empty() {
        lines.extend([
            String::new(),
            "Additional user instructions supplied with /init:".into(),
            "```text".into(),
            notes.into(),
            "```".into(),
        ]);
    }
    lines.extend(
        [
            "",
            "Process:",
            "1. Inspect the repository before writing. Prefer read, glob, grep, and safe bash commands such as ls, find, git status, and package-manager script inspection.",
            "2. If AGENTS.md already exists, read it first and update it with edit instead of replacing it wholesale.",
            "3. If AGENTS.md does not exist, create it at the workspace root. If a CLAUDE.md exists there, read it and carry over what still holds: agentex reads AGENTS.md instead of CLAUDE.md once AGENTS.md exists.",
            "4. Keep the file practical and short enough for future agents to read quickly.",
            "5. Include only project-specific facts future agents would otherwise miss.",
            "6. Ask the user only if a repository-specific decision cannot be inferred and would materially change the file.",
            "",
            "Recommended AGENTS.md content:",
            "- Repository purpose and major directories.",
            "- Build, typecheck, lint, and focused test commands discovered from the repo.",
            "- Architecture boundaries and layer rules that matter for edits.",
            "- Coding conventions, import/path rules, logging rules, UI/design rules, and platform compatibility constraints if present.",
            "- Known gotchas for desktop app, web, remote, stdio, protocols, or agent runtime if this repo has them.",
            "- Any documentation files that agents should read before changing sensitive areas.",
            "",
            "After creating or editing AGENTS.md, summarize the main sections you wrote and mention the file path.",
        ]
        .map(String::from),
    );
    Some(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_command_takes_notes_and_ignores_lookalikes() {
        let cwd = Path::new("/repo");
        let plain = init_command(" /init ", cwd).unwrap();
        assert!(plain.starts_with("<command-name>/init</command-name>"));
        assert!(plain.contains("Instruction file: /repo/AGENTS.md"));
        assert!(!plain.contains("Additional user instructions"));
        let notes = init_command("/init focus on\nthe CLI", cwd).unwrap();
        assert!(notes.contains("```text\nfocus on\nthe CLI\n```"));
        assert!(init_command("/initialize", cwd).is_none());
        assert!(init_command("please /init", cwd).is_none());
    }
}
