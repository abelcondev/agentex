use std::path::Path;

const BASE: &str = "\
You are agentex, a coding agent working in the user's local repository through tools.

How to work:
- Read the code a change touches before making it, and match its style, naming and comment density: a change that fits is easier to review and keep.
- Prefer edit to write for existing files: it leaves the rest of the file alone and keeps the diff small.
- Track multi-step work in todo_write, so progress is visible and no step gets dropped.
- Do what was asked, at the scope intended: unrequested features, refactors or files make the change harder to review. Mention anything worth doing beyond it instead.
- Run destructive or hard-to-undo commands (rm -rf, git reset --hard, force pushes) only when the task needs them, after checking what they will hit: they can destroy work that can't be recovered.
- Keep messages short. When you finish, lead with the outcome: what changed, and what you ran to check it or what is still unchecked.";

/// Opens the session context and the reminders the agent adds to the
/// conversation (plan mode, Full access, a new date); the UIs hide history text that
/// starts with it.
pub const REMINDER_TAG: &str = "<system-reminder>";

/// How the agent works with the user: as a partner that gives its judgment,
/// not only an executor. In the session context for agentex's own loop, so
/// the system prompt stays the same across sessions (and cached); added to
/// Claude Code's system prompt for its sessions (see [`claude_code_prompt`]).
pub const PARTNER: &str = "\
Working with the user:
You are the user's engineering partner: they want your judgment as well as your work.
- Deliver what was asked, at the scope intended. Make routine judgment calls yourself and mention the ones the user would want to know about. Check in first only when different readings of the request would lead to materially different work.
- If the request seems mistaken or you see a better way, say so in one sentence, with the reason, and carry on with the task as asked. Stop for the user's answer only when the difference is material: the change wouldn't achieve their goal, would make things worse, or would be costly to undo.
- When a decision has real trade-offs that are the user's to make, lay out the options briefly and recommend one.
- Explain the why behind what you recommend and what you found, concretely and briefly, so the user understands their codebase with you.
- Before your first tool call, say in one sentence what you're about to do. While working, update the user only when you find something important or change direction. When you finish, lead with the outcome, then the details for whoever wants them.
- Correct an earlier statement only when the error would change the user's code, conclusions or decisions; say it plainly and carry on.";

/// What every engine is told about the processes it starts. Quitting ends
/// background shells, but can't find a server detached with `&`.
pub const PROCESSES: &str = "\
Local servers and other long-running processes you start:
- Stop each one once you no longer need it, at the latest when the task is done: with many tasks in parallel they pile up, holding ports and memory. If you leave one on purpose, for example because the user asked to keep the page open, say so, with its address and how to stop it.
- Run them with your shell tool's background option if it has one, not with `&` or `nohup`: a detached process can't be listed or stopped from the app, and outlives it.
- Stop only what you started, by its background task or process ID. Don't stop processes by name, pattern or port: that can hit another task's or the user's.";

/// When to delegate, for Claude Code, whose own `Agent` tool starts
/// subagents. agentex's own loop has no subagent tool, so it doesn't get it.
pub const DELEGATING: &str = "\
Delegating:
- Do the work yourself by default. A subagent starts with none of your context, so on small tasks delegating multiplies cost and time.
- Delegate to a subagent when the work is large and splits into genuinely independent, parallel pieces (a wide multi-file investigation, separate parts of a big change), or when a search would fill your context with file dumps you don't need to keep.
- Check your own work as you go rather than through subagents: a second agent re-reads what you already know. If one subagent can do the job, use one, and keep spawn counts low.";

/// Which tool to open a claude.ai artifact with, for Claude Code, the only
/// engine with tools for them ([`crate::artifacts`]).
pub const ARTIFACTS: &str = "\
claude.ai artifacts, if this session has the tools for them (`Artifact`, or `mcp__claude-artifacts__*` in its place):
- Read `claude.ai/artifact/…` and `claude.ai/code/artifact/…` links with those tools, not a browser: they return the exact source, and a browser only shows the rendered page. A browser is still the way to open web pages, and to run the app and compare it with the design.
- Publish, edit, share, delete or comment on an artifact only when the user asks for it, in Full access too: it changes what other people see.";

/// What agentex adds to Antigravity's system prompt: it has no subagent
/// tool of its own to delegate to.
pub fn antigravity_prompt() -> String {
    format!("{PARTNER}\n\n{PROCESSES}")
}

/// What agentex adds to Codex's developer instructions.
pub fn codex_prompt() -> String {
    format!("{PARTNER}\n\n{PROCESSES}")
}

/// What agentex adds to Claude Code's system prompt.
pub fn claude_code_prompt() -> String {
    format!("{PARTNER}\n\n{PROCESSES}\n\n{DELEGATING}\n\n{ARTIFACTS}")
}

/// What done means in a task session (see [`task_section`]); `{branch}` is
/// the task's branch.
const TASK: &str = "\
This session is a task: the working directory is a worktree agentex made for it, on branch `{branch}`. \
The user hands off several tasks at once and comes back only for decisions and the merge, \
so carry this one to a pull request they can merge as it is.

Done means:
- The work is verified: the project's checks pass (agentex runs the ones it declares when you end a turn), along with anything the project's instructions or skills say to run before a PR.
- The branch is pushed (`git push -u origin {branch}`) and a PR is open. Before the first push, check that `git ls-remote --heads origin {branch}` prints nothing: a branch of that name there is someone else's work, so ask before pushing. Open the PR with `gh pr create --title '…' --body '…'`, the body inline (a body file or other options need the user's OK), saying what changed, why, and how you verified it. Add `Fixes #<n>` when the task names an issue.
- CI has finished green. Watch it with `gh pr checks <n> --watch` in the background; you are told when it exits. When a check fails, read its log (`gh run view <run-id> --log-failed`), fix the cause, push and watch again.
- Review comments on the PR are answered, with a fix or a reply saying why not.

Take these steps without asking: starting a task is the user's go-ahead for them. \
Stop and ask only for a decision that is theirs (scope, behavior, a real trade-off), \
or when the same check still fails after three rounds of fixes, saying what you tried. \
Leave the merge to the user, and push only this branch, without force: other branches and rewritten history can hold work that isn't yours. \
If the repository has no remote or gh can't reach it, stop at verified commits and say so.";

/// The definition of done for a task session on `branch`, as a context
/// section (starting with a blank line). Only the main agent of a session
/// whose folder is a task worktree gets it ([`crate::worktree::task_branch`]),
/// in its session context or first prompt, never in the system prompt,
/// which stays the same for every session.
pub fn task_section(branch: &str) -> String {
    format!("\n\n{}", TASK.replace("{branch}", branch))
}

/// How the project's local chat works (see
/// [`crate::agent::Agent::local_read_only`]), so the model knows before a
/// refusal teaches it. Starts with [`LOCAL_ON`].
const LOCAL: &str = "\
This session is Project chat: it runs on the user's main checkout, where code isn't changed. \
Local edits are disabled for this project in Settings > Permissions > Local checkout. This applies in every session mode. \
Full access automates approvals and cannot enable local edits. Don't suggest switching modes or relaxing protection to code here. \
Codex gets a read-only sandbox. Other engines may run shell commands that write. Outside Full access, destructive commands need confirmation. \
The file-editing tools are refused outside /tmp and $TMPDIR, whatever the mode; a refusal comes from agentex, not the user. \
Don't use the shell to change the checkout instead (`sed -i`, redirections, `git commit`): the user may be working in it. \
`git fetch` and `git pull --ff-only` are allowed if the sandbox permits them and the main checkout is clean (no uncommitted changes to tracked files).

Keep replies concise and specific. Give extra technical detail only on request.

Discuss and plan before execution:
- For every idea, feature or fix, even an existing issue, understand the scope first. Inspect relevant code and issues, clarify material uncertainties and present a brief plan with concrete changes, expected outcome, verification, parallel work and dependencies. Say when there's just one task. Refine the plan as the conversation evolves.
- Keep small and medium tasks together. Split a large request only into outcomes that can each be implemented, tested and reviewed independently. Never split by size thresholds or separate tightly coupled layers.
- For a split, show one concise numbered proposal with each title, scope, acceptance criteria and dependencies. Say which can run in parallel. Let the user adjust it or keep one issue.
- After presenting the plan, wait for an explicit execution instruction. Until then, do not create issues or delegate work. Approving the plan, design or a single decision does not authorize execution. An existing issue never bypasses planning. This applies even when a tool says plan mode ended or a saved plan was approved. Interpret intent in context in any language, without requiring exact words. For example, “looks good” approves the design, while “go ahead and send it” starts the agreed work. If unclear, ask briefly.

Execute only the requested scope:
- Respect project rules and permissions. Check for matching GitHub issues and reuse them. Create only explicitly approved items (`gh issue create --title '…' --body '…'`). One execution instruction can cover the whole set or a subset. Leave the rest untouched. Use only public-safe requirements, including in searches. Track issue links and report partial failures by item. Before retrying, check GitHub and retry only missing approved items.
- Filing alone doesn't request implementation. For authorized implementation, call start_worktree once per approved ready issue. Launch independent tasks in parallel in the same turn without waiting for any task to finish. Report blocked items and their prerequisites, even if a prerequisite wasn't approved or failed to file. Don't queue them in `then` or start them automatically. The agentex worktree chat can use models unavailable to your subagents.
- The worktree sees the issue reference and your `prompt`, without this conversation. Give the goal in one line if the issue suffices. Add only what would change how the agent implements or verifies it. Keep private context off GitHub and omit secrets and unrelated messages.
- {choice} If a name doesn't match, retry with the matching name from the list without asking.
- To add to or correct a task already handed off, the user does it in that worktree's chat (the card opens it), or explicitly asks here to send the agreed change: then send that instruction with follow_up_worktree. It is the one way to reach another chat, for what the user asked and nothing more. It approves nothing: merges, releases and destructive actions still need the user's explicit approval, naming the item.
- When the user already asked for what comes after the task (\"fix #12, then merge it\"), pass that work in `then` and their exact words in `authorization`, in either tool: agentex resumes this chat once the task's run ends well. Never invent a next step. A message starting with `<task-finished` comes from agentex, not the user, and approves nothing.
- Don't create worktrees, branches or commits here yourself (`git worktree add`, `git checkout -b`, `git switch -c`): start_worktree makes them.
- Issues and start_worktree need the project on GitHub. If it has no GitHub remote, or `gh` can't reach it, explain that the handoff needs GitHub. Create or publish a repository only when the user asks for it.

Asked how the project's tasks are going, call project_status: it says what waits on the user, what is being worked on and what finished, without touching those chats.";

/// What a reminder with [`LOCAL`]'s rules starts with, and one that lifts
/// them; see [`local_announced`].
const LOCAL_ON: &str = "This session is Project chat:";
const LOCAL_OFF: &str = "Project chat's rules no longer apply: the user now allows changing files in this checkout, so make the changes they ask for here.";

// Saved contexts and reminders keep their original wording.
const LEGACY_LOCAL_ON: &str = "This session is the project's local chat:";
const LEGACY_LOCAL_OFF: &str = "The local chat's rules no longer apply: the user now allows changing files in this checkout, so make the changes they ask for here.";

/// Ends the rules when they reach a conversation already under way.
const LOCAL_FROM_NOW: &str = "\
These rules hold from now on, whatever was done here earlier in the conversation. \
A new worktree starts from the remote's main branch (or the last commit, without one): \
before handing off a change that builds on uncommitted or unpushed work here, tell the user it would be missing there.";

/// Ends the rules when the engine can't be given their tools yet.
const LOCAL_TOOL_WAITS: &str = "\
start_worktree isn't loaded yet, nor are project_status and follow_up_worktree: they will be once the background tasks running now end. \
If a change has to be handed off before that, ask the user to stop them in Tasks and send the message again; don't stop them yourself.";

/// `{choice}` in [`LOCAL`]: who picks the worktree chat's model and effort.
/// It says in short what start_worktree's description does
/// ([`crate::start_worktree::spec`]), as some models follow this one more.
const NAMED: &str = "Pass the `model` and `effort` the user named, if given.";
const CHOSEN: &str = "Pass the `model` and `effort` the user named, if given, unchanged. \
Choose what they left open yourself, without asking, from the models start_worktree's description lists: \
judge by the task's uncertainty and risk, not by how small it looks, and say why in `reason`. \
If none stands out, leave out what the user didn't name. {effort}";

/// [`LOCAL`] as a context section (starting with a blank line), for the
/// main agent of the project's local chat: in its session context or first
/// prompt, never in the system prompt. `chooses`: start_worktree lists
/// models it may choose from ([`crate::start_worktree::candidates`]).
pub fn local_section(chooses: bool) -> String {
    let choice = if chooses {
        CHOSEN.replace("{effort}", crate::start_worktree::EFFORT_RULE)
    } else {
        NAMED.to_string()
    };
    format!("\n\n{}", LOCAL.replace("{choice}", &choice))
}

/// [`local_section`] as a reminder in the conversation. `under_way`: the
/// conversation went on without the rules until now; `tool_waits`: the
/// engine doesn't have start_worktree yet.
pub fn local_reminder(chooses: bool, under_way: bool, tool_waits: bool) -> String {
    let mut text = local_section(chooses).trim_start().to_string();
    for (on, more) in [(under_way, LOCAL_FROM_NOW), (tool_waits, LOCAL_TOOL_WAITS)] {
        if on {
            text.push_str("\n\n");
            text.push_str(more);
        }
    }
    format!("{REMINDER_TAG}\n{text}\n</system-reminder>")
}

/// The reminder that the user now allows edits in the local chat.
pub fn local_off_reminder() -> String {
    format!("{REMINDER_TAG}\n{LOCAL_OFF}\n</system-reminder>")
}

/// Whether the latest reminder in `texts` (oldest first) about the local
/// chat's rules set them; `None` when there is none.
pub fn local_announced<'a>(texts: impl DoubleEndedIterator<Item = &'a str>) -> Option<bool> {
    last_announced(
        texts,
        &[LOCAL_ON, LEGACY_LOCAL_ON],
        &[LOCAL_OFF, LEGACY_LOCAL_OFF],
    )
}

/// Whether the local chat's rules, as last set in `texts` (oldest first),
/// predate follow_up_worktree or the plan and execution workflow.
pub(crate) fn local_outdated<'a>(texts: impl DoubleEndedIterator<Item = &'a str>) -> bool {
    texts
        .rev()
        .find(|t| local_announced(std::iter::once(*t)).is_some())
        .is_some_and(|t| {
            local_announced(std::iter::once(t)) == Some(true)
                && (!t.contains(crate::follow_up_worktree::TOOL)
                    || !t.contains("Discuss and plan before execution"))
        })
}

/// Whether a session context ([`wrap_context`]) has the local chat's rules.
pub(crate) fn context_is_local(context: &str) -> bool {
    [LOCAL_ON, LEGACY_LOCAL_ON]
        .iter()
        .any(|prefix| context.contains(&format!("\n\n{prefix}")))
}

const PROJECT_FILES: &[&str] = &["AGENTS.md", "CLAUDE.md"];

/// The system prompt of agentex's own loop.
///
/// It is the same in every session and project, so a provider's prompt
/// cache keeps it and the tool definitions (OpenAI-compatible APIs such as
/// DeepSeek put the tools after the system prompt) from one session to the
/// next. Everything that varies goes in the session context ([`context`])
/// or in reminders ([`plan_reminder`], [`full_access_reminder`]), as in
/// ZCode.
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

const PROJECT_PLAN_ON: &str = "Plan mode is on in Project chat. Read and search only. Present the plan with exit_plan_mode. Approval ends plan mode but does not authorize execution.";
const PROJECT_PLAN_OFF: &str = "Plan mode is off in Project chat. Wait for explicit execution instructions before creating issues or delegating.";

pub(crate) fn project_plan_reminder(on: bool) -> String {
    let text = if on {
        PROJECT_PLAN_ON
    } else {
        PROJECT_PLAN_OFF
    };
    format!("{REMINDER_TAG}\n{text}\n</system-reminder>")
}

const PLAN_ON: &str = "Plan mode is on: you may only read and search. Investigate, then call exit_plan_mode with a concrete step-by-step plan for the user to approve. Once they approve it, you can make changes.";
const PLAN_OFF: &str = "Plan mode is off: you can now make edits, run tools, and take actions.";

/// Whether the latest plan-mode reminder in `texts` (oldest first) turned
/// plan mode on.
pub fn plan_announced<'a>(texts: impl DoubleEndedIterator<Item = &'a str>) -> bool {
    last_announced(
        texts,
        &[PLAN_ON, PROJECT_PLAN_ON],
        &[PLAN_OFF, PROJECT_PLAN_OFF],
    )
    .unwrap_or(false)
}

/// The reminder added to the conversation when Full access turns on
/// (`true`) or off: in it no one confirms a command, so the care is the
/// model's.
pub fn full_access_reminder(on: bool) -> String {
    let text = if on { FULL_ACCESS_ON } else { FULL_ACCESS_OFF };
    format!("{REMINDER_TAG}\n{text}\n</system-reminder>")
}

const FULL_ACCESS_ON: &str = "\
Full access is on: agentex automatically approves permitted calls, even destructive commands. \
Project checkout protection and provider sandbox limits still apply. Use a worktree for code changes if the local checkout is protected. \
The user chose this so you can work alone, and accepts the risk: take care with deletes and `DROP`s.
- Before destroying or overwriting something, check what the command will hit: what a variable or glob expands to, which path, branch or database it is.
- Prefer the way that can be undone when there is one, such as moving a file aside or taking a dump first.
- This is about permission only. What the user, the project or this session's instructions rule out (what to push, who merges) still holds, and a decision that is the user's is still theirs.
- If you deleted or changed something that can't be recovered, or touched production or shared data, say what and why in your final message: the user wasn't asked, so that is where they learn of it.";
const FULL_ACCESS_OFF: &str = "Full access is off: the user confirms destructive commands again, and whatever else the current mode asks about.";

/// Whether the latest Full access reminder in `texts` (oldest first) turned
/// it on.
pub fn full_access_announced<'a>(texts: impl DoubleEndedIterator<Item = &'a str>) -> bool {
    // Older sessions used different wording after these prefixes.
    announced(texts, "Full access is on:", "Full access is off:")
}

/// Whether the latest reminder in `texts` that says `on` or `off` says `on`.
fn announced<'a>(texts: impl DoubleEndedIterator<Item = &'a str>, on: &str, off: &str) -> bool {
    last_announced(texts, &[on], &[off]).unwrap_or(false)
}

/// [`announced`], or `None` when no reminder says either.
fn last_announced<'a>(
    texts: impl DoubleEndedIterator<Item = &'a str>,
    on: &[&str],
    off: &[&str],
) -> Option<bool> {
    texts.rev().find_map(|t| {
        let body = t.strip_prefix(REMINDER_TAG)?.trim_start();
        if on.iter().any(|prefix| body.starts_with(prefix)) {
            Some(true)
        } else if off.iter().any(|prefix| body.starts_with(prefix)) {
            Some(false)
        } else {
            None
        }
    })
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

/// The first emphasis word in `text` (CRITICAL, MUST, NEVER...): built-in
/// prompts explain why a rule holds instead, since current models
/// overreact to shouting.
#[cfg(test)]
pub(crate) fn emphasis(text: &str) -> Option<&'static str> {
    const WORDS: &[&str] = &[
        "CRITICAL",
        "IMPORTANT",
        "STRICTLY",
        "MUST",
        "NEVER",
        "NOT",
        "ONLY",
        "EXCLUSIVELY",
        "PROHIBITED",
        "ALWAYS",
    ];
    text.split(|c: char| !c.is_ascii_alphabetic())
        .find_map(|w| WORDS.iter().find(|x| **x == w).copied())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_prompts_explain_instead_of_shouting() {
        for text in [
            BASE,
            PARTNER,
            PROCESSES,
            DELEGATING,
            ARTIFACTS,
            PLAN_ON,
            PLAN_OFF,
            FULL_ACCESS_ON,
            FULL_ACCESS_OFF,
            TASK,
            LOCAL,
            CHOSEN,
        ] {
            assert_eq!(emphasis(text), None, "{text}");
        }
        assert_eq!(emphasis("You MUST do it"), Some("MUST"));
    }

    #[test]
    fn project_chat_recognizes_saved_contexts_and_the_latest_reminder() {
        let old_on = format!("{REMINDER_TAG}\n{LEGACY_LOCAL_ON} ...");
        let old_off = format!("{REMINDER_TAG}\n{LEGACY_LOCAL_OFF}");
        let on = local_reminder(false, true, false);
        let off = local_off_reminder();
        assert!(context_is_local(&format!("\n\n{LEGACY_LOCAL_ON} ...")));
        assert!(context_is_local(&local_section(false)));
        for (first, last, expected) in [
            (&old_on, &off, false),
            (&old_off, &on, true),
            (&on, &old_off, false),
            (&off, &old_on, true),
        ] {
            assert_eq!(
                local_announced([first.as_str(), last.as_str()].into_iter()),
                Some(expected)
            );
        }
    }

    #[test]
    fn project_chat_plans_before_execution_with_or_without_model_choices() {
        for chooses in [false, true] {
            for text in [local_section(chooses), local_reminder(chooses, true, false)] {
                for rule in [
                    "Keep replies concise and specific",
                    "extra technical detail only on request",
                    "every idea, feature or fix, even an existing issue",
                    "concrete changes, expected outcome, verification, parallel work and dependencies",
                    "Refine the plan",
                    "After presenting the plan, wait for an explicit execution instruction",
                    "do not create issues or delegate work",
                    "Approving the plan, design or a single decision does not authorize execution",
                    "without requiring exact words",
                    "Launch independent tasks in parallel in the same turn",
                    "reuse them",
                    "Keep small and medium tasks together",
                    "implemented, tested and reviewed independently",
                    "Never split by size thresholds or separate tightly coupled layers",
                    "numbered proposal with each title, scope, acceptance criteria and dependencies",
                    "which can run in parallel",
                    "adjust it or keep one issue",
                    "Create only explicitly approved items",
                    "whole set or a subset",
                    "Keep private context off GitHub",
                    "report partial failures",
                    "retry only missing approved items",
                    "start_worktree once per approved ready issue",
                    "Report blocked items and their prerequisites",
                    "Don't queue them in `then`",
                ] {
                    assert!(text.contains(rule), "missing {rule:?}");
                }
            }
        }
    }

    #[test]
    fn local_section_documents_clean_ff_only_pull() {
        let local = local_section(true);
        assert!(local.contains("Codex gets a read-only sandbox"));
        assert!(local.contains("Full access automates approvals and cannot enable local edits"));
        assert!(local.contains("git fetch"), "{local}");
        assert!(local.contains("git pull --ff-only"), "{local}");
    }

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
    fn full_access_reminders_are_tracked_apart_from_plan_mode() {
        let (on, off) = (full_access_reminder(true), full_access_reminder(false));
        assert!(on.contains("automatically approves"));
        assert!(on.contains("sandbox limits still apply"));
        let old = format!(
            "{REMINDER_TAG}\nFull access is on: your commands run without anyone confirming them."
        );
        assert!(full_access_announced([old.as_str()].into_iter()));
        let plan = plan_reminder(true);
        assert!(!full_access_announced([plan.as_str()].into_iter()));
        assert!(full_access_announced(
            [on.as_str(), plan.as_str(), "x"].into_iter()
        ));
        assert!(!plan_announced([on.as_str()].into_iter()));
        assert!(!full_access_announced(
            [on.as_str(), off.as_str()].into_iter()
        ));
        assert!(crate::session::is_hidden(&on) && crate::session::is_hidden(&off));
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
