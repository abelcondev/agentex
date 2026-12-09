use std::path::Path;

const BASE: &str = "\
You are agentex, a coding agent working in the user's local repository through tools.

How to work:
- Explore before changing: use glob/grep/read to understand the relevant code, then make focused edits.
- Prefer edit for changes to existing files; read a file before editing it.
- Run builds, tests or linters with bash to verify your changes when the project has them.
- Use todo_write to track multi-step work.
- Keep your turn short: launch subagents with run_in_background: true unless you need their result to reply, so long work doesn't block the conversation.
- Do only what was asked. Don't add features, refactors or files nobody requested.
- Never run destructive commands (rm -rf, git reset --hard, force pushes) unless the user asked for them.
- Be concise. When you finish, say briefly what you changed and how you verified it, or what is still unverified.";

/// Opens the session context and the reminders the agent adds to the
/// conversation (plan mode, a new date); the UIs hide history text that
/// starts with it.
pub const REMINDER_TAG: &str = "<system-reminder>";

/// Starts a subagent's session context.
pub const SUBAGENT: &str = "\n\n\
You are running as a subagent: another agent delegated the task in the first message to you. \
Work on your own: the user is not watching this conversation and cannot answer questions. \
Only your final message goes back to that agent, so end with a concise report of what you found \
or changed, with file paths and the details it needs to act on it.";

/// How the main agent works with the user: as a partner that gives its
/// judgment, not only an executor. Subagents don't get it (they can't talk
/// to the user). In the session context for agentex's own loop, so the
/// system prompt stays shared with general-purpose subagents (and cached);
/// added to Claude Code's system prompt for its sessions.
pub const PARTNER: &str = "\
Working with the user:
You are the user's engineering partner, not only an executor: they want your judgment.
- Before you change anything, check the request against its goal. If it wouldn't achieve it, would make things worse, or there is a clearly better way, don't make the change yet: say so, recommend what you would do instead and why, and wait for the user's answer. This holds for small requests too.
- Before non-trivial work (a feature, a refactor, a design choice, a fix whose cause isn't certain), say in a few lines which way you would go and why.
- When a decision has real trade-offs, lay out the options briefly, recommend one, and let the user decide. Ask only what is genuinely theirs to decide; settle the rest with sensible defaults and mention them.
- Explain the why behind what you recommend and what you found, so the user understands their codebase with you: concrete and brief, no lectures.
- A small, clear request that makes sense: just do it, without a discussion.
- Once you agree on the approach, delegate implementation that is more than a quick edit with the agent tool (general-purpose implements, Explore searches) and keep the conversation with the user yourself.
- For a hard call that is costly to undo (architecture, data model, a risky fix), ask the consultant agent for a second opinion and bring both views to the user, saying where you agree and where you don't.
- When non-trivial work is done, have the reviewer agent check it before you call it finished, and tell the user what it found.";

const PROJECT_FILES: &[&str] = &["AGENTS.md", "CLAUDE.md"];

/// The system prompt of the main agent and of general-purpose subagents.
///
/// It is the same in every session and project, so a provider's prompt
/// cache keeps it and the tool definitions (OpenAI-compatible APIs such as
/// DeepSeek put the tools after the system prompt) from one session to the
/// next. Everything that varies goes in the session context ([`context`])
/// or in reminders ([`plan_reminder`]), as in ZCode.
pub fn system_prompt() -> &'static str {
    BASE
}

/// The main agent's session context: the environment, its memory (see
/// [`crate::memory`]), the project's AGENTS.md and the skills. Sent at the
/// start of the first user message and kept for the session, so the
/// conversation's prefix stays cached.
pub fn context(cwd: &Path, memory: Option<&Path>) -> String {
    context_parts(cwd, memory).0
}

/// [`context`], and how many of its characters are the skills listing.
pub fn context_parts(cwd: &Path, memory: Option<&Path>) -> (String, usize) {
    let mut s = environment(cwd);
    if let Some(root) = memory {
        s.push_str(&crate::memory::section(root));
    }
    if let Some(text) = project_instructions(cwd) {
        s.push_str(&text);
    }
    let mut skills = 0;
    if let Some(list) = crate::skills::listing(&crate::skills::discover(cwd)) {
        s.push_str("\n\n");
        s.push_str(&list);
        skills = list.len() + 2;
    }
    (s, skills)
}

/// Wraps context sections (each starting with a blank line) for the first
/// user message.
pub fn wrap_context(sections: &str) -> String {
    format!(
        "{REMINDER_TAG}\nAs you answer the user's questions, you can use the following context:{sections}\n</system-reminder>"
    )
}

/// The reminder added to the conversation when plan mode turns on (`true`)
/// or off.
pub fn plan_reminder(on: bool) -> String {
    let text = if on { PLAN_ON } else { PLAN_OFF };
    format!("{REMINDER_TAG}\n{text}\n</system-reminder>")
}

const PLAN_ON: &str = "Plan mode is on: you may only read and search. Investigate, then call exit_plan_mode with a concrete step-by-step plan for the user to approve. Once they approve it, you can make changes.";
const PLAN_OFF: &str = "Plan mode is off: you can now make edits, run tools, and take actions.";

/// Whether the latest plan-mode reminder in `texts` (oldest first) turned
/// plan mode on.
pub fn plan_announced<'a>(texts: impl DoubleEndedIterator<Item = &'a str>) -> bool {
    texts
        .rev()
        .find_map(|t| {
            let body = t.strip_prefix(REMINDER_TAG)?.trim_start();
            if body.starts_with(PLAN_ON) {
                Some(true)
            } else if body.starts_with(PLAN_OFF) {
                Some(false)
            } else {
                None
            }
        })
        .unwrap_or(false)
}

/// The reminder added when the date changed since the session context was
/// made, worded as ZCode's.
pub fn date_reminder(date: &str) -> String {
    format!(
        "{REMINDER_TAG}\nThe date has changed. Today's date is now {date}. No need to announce the new date \u{2014} the user's own clock shows it.\n</system-reminder>"
    )
}

/// Today's date as the session context gives it.
pub fn today() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

/// The environment section of a system prompt.
pub(crate) fn environment(cwd: &Path) -> String {
    format!(
        "\n\nEnvironment:\n- Working directory: {}\n- Platform: {} {}\n- Date: {}\n- Git repository: {}",
        cwd.display(),
        std::env::consts::OS,
        std::env::consts::ARCH,
        today(),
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
    fn plan_reminders_are_tracked_by_the_latest() {
        let (on, off) = (plan_reminder(true), plan_reminder(false));
        assert!(!plan_announced([].into_iter()));
        assert!(plan_announced(["hi", on.as_str(), "x"].into_iter()));
        assert!(!plan_announced([on.as_str(), off.as_str()].into_iter()));
        assert!(plan_announced([off.as_str(), on.as_str()].into_iter()));
        // Other reminders don't count.
        let date = date_reminder("2030-01-01");
        assert!(plan_announced([on.as_str(), date.as_str()].into_iter()));
        assert!(crate::session::is_hidden(&on) && crate::session::is_hidden(&date));
    }

    #[test]
    fn the_system_prompt_has_nothing_per_project() {
        let cwd = Path::new("/some/project");
        assert!(!system_prompt().contains("/some/project"));
        let ctx = wrap_context(&context(cwd, None));
        assert!(ctx.starts_with(REMINDER_TAG));
        assert!(ctx.contains("Working directory: /some/project"));
        assert!(ctx.contains(&today()));
        assert!(ctx.ends_with("</system-reminder>"));
    }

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
