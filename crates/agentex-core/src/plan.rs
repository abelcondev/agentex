//! The plan-mode tools, ZCode's EnterPlanMode and ExitPlanMode. With
//! enter_plan_mode the model switches itself into plan mode (allowed without
//! asking). With exit_plan_mode it shows the user its plan; once approved,
//! the session goes back to the mode it was in before plan mode and the plan
//! is saved to `.agentex/plans/plan-<session>.md`, which is shown to the
//! model again after compaction.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::provider::ToolSpec;

pub const ENTER_TOOL: &str = "enter_plan_mode";
pub const EXIT_TOOL: &str = "exit_plan_mode";

/// ZCode's limit on a plan's length, in characters.
const MAX_PLAN_CHARS: usize = 20_000;

/// The user's answer to a plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlanReply {
    /// Leave plan mode and implement it.
    Approve,
    /// Stay in plan mode; the text (may be empty) says what to change.
    KeepPlanning(String),
}

pub fn specs() -> [ToolSpec; 2] {
    [
        ToolSpec {
            name: ENTER_TOOL.into(),
            description: ENTER_DESCRIPTION.into(),
            schema: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        },
        ToolSpec {
            name: EXIT_TOOL.into(),
            description: EXIT_DESCRIPTION.into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "plan": { "type": "string", "description": "The implementation plan to present to the user for approval, in markdown." }
                },
                "required": ["plan"],
                "additionalProperties": false
            }),
        },
    ]
}

/// enter_plan_mode's result for the model.
pub const ENTERED: &str = "\
Entered plan mode. You should now focus on exploring the codebase and designing an implementation approach.

In plan mode, you should:
1. Thoroughly explore the codebase to understand existing patterns
2. Identify similar features and architectural approaches
3. Consider multiple approaches and their trade-offs
4. Use ask_user_question if you need to clarify the approach
5. Design a concrete implementation strategy
6. When ready, use exit_plan_mode to present your plan for approval

Don't write or edit files yet: this is a read-only phase, and the user approves the plan before anything changes.";

/// exit_plan_mode's error outside plan mode.
pub const NOT_IN_PLAN_MODE: &str = "You are not in plan mode. This tool is only for exiting plan mode after writing a plan. If your plan was already approved, continue with implementation.";

/// The plan in a call's input, checked as ZCode does.
pub fn parse(input: &Value) -> Result<String> {
    let Some(plan) = input["plan"].as_str() else {
        bail!("missing or invalid string argument 'plan'");
    };
    if plan.trim().is_empty() {
        bail!("the plan cannot be empty");
    }
    if plan.chars().count() > MAX_PLAN_CHARS {
        bail!("the plan is longer than {MAX_PLAN_CHARS} characters; make it more concise");
    }
    Ok(plan.to_string())
}

/// exit_plan_mode's result once the user approved, worded as ZCode's.
pub fn approved(plan: &str) -> String {
    format!(
        "User has approved your plan. You can now start coding. Start with updating your todo list if applicable.\n\n## Approved Plan:\n{}",
        plan.trim()
    )
}

/// exit_plan_mode's result when the user wants changes.
pub fn keep_planning(feedback: &str) -> String {
    let feedback = feedback.trim();
    let mut s = String::from(
        "The user did not approve the plan, so you are still in plan mode. Do not write or edit any files.",
    );
    if feedback.is_empty() {
        s.push_str(" Ask the user what they want changed, or revise the plan, then call exit_plan_mode again.");
    } else {
        s.push_str(&format!(
            " Revise the plan with the user's feedback, then call exit_plan_mode again.\n\nUser feedback:\n{feedback}"
        ));
    }
    s
}

/// Where an approved plan is kept: `.agentex/plans/plan-<session>.md` in the
/// workspace.
pub fn file(cwd: &Path, session_id: &str) -> PathBuf {
    let name: String = session_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._-".contains(c) {
                c
            } else {
                '-'
            }
        })
        .collect();
    cwd.join(".agentex")
        .join("plans")
        .join(format!("plan-{}.md", name.trim_matches('-')))
}

pub fn save(cwd: &Path, session_id: &str, plan: &str) -> Result<PathBuf> {
    let path = file(cwd, session_id);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    std::fs::write(&path, plan).with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

/// The note added after compaction when the session has an approved plan,
/// worded as ZCode's.
pub fn reference(cwd: &Path, session_id: &str) -> Option<String> {
    let path = file(cwd, session_id);
    let plan = std::fs::read_to_string(&path).ok()?;
    if plan.trim().is_empty() {
        return None;
    }
    Some(format!(
        "A plan file exists from plan mode at: {}\n\nPlan contents:\n\n{plan}\n\nIf this plan is relevant to the current work and not already complete, continue working on it.",
        path.display()
    ))
}

const ENTER_DESCRIPTION: &str = "\
Use this tool when you're about to start a non-trivial implementation task. Getting user sign-off on your approach before writing code prevents wasted effort and ensures alignment. This tool transitions you into plan mode where you can explore the codebase and design an implementation approach for user approval.

## When to Use This Tool

Use it for implementation tasks that aren't simple, when any of these conditions apply:

1. **New Feature Implementation**: Adding meaningful new functionality
   - Example: \"Add a logout button\" - where should it go? What should happen on click?
   - Example: \"Add form validation\" - what rules? What error messages?

2. **Multiple Valid Approaches**: The task can be solved in several different ways
   - Example: \"Add caching to the API\" - could use Redis, in-memory, file-based, etc.
   - Example: \"Improve performance\" - many optimization strategies possible

3. **Code Modifications**: Changes that affect existing behavior or structure
   - Example: \"Update the login flow\" - what exactly should change?
   - Example: \"Refactor this component\" - what's the target architecture?

4. **Architectural Decisions**: The task requires choosing between patterns or technologies
   - Example: \"Add real-time updates\" - WebSockets vs SSE vs polling
   - Example: \"Implement state management\" - Redux vs Context vs custom solution

5. **Multi-File Changes**: The task will likely touch more than 2-3 files
   - Example: \"Refactor the authentication system\"
   - Example: \"Add a new API endpoint with tests\"

6. **Unclear Requirements**: You need to explore before understanding the full scope
   - Example: \"Make the app faster\" - need to profile and identify bottlenecks
   - Example: \"Fix the bug in checkout\" - need to investigate root cause

7. **User Preferences Matter**: The implementation could reasonably go multiple ways
   - If you would use ask_user_question to clarify the approach, use enter_plan_mode instead
   - Plan mode lets you explore first, then present options with context

## When to Skip It

Skip enter_plan_mode for simple tasks:
- Single-line or few-line fixes (typos, obvious bugs, small tweaks)
- Adding a single function with clear requirements
- Tasks where the user has given very specific, detailed instructions
- Pure research/exploration tasks (use the agent tool instead)

## What Happens in Plan Mode

In plan mode, you'll:
1. Thoroughly explore the codebase using glob, grep, and read
2. Understand existing patterns and architecture
3. Design an implementation approach
4. Present your plan to the user for approval
5. Use ask_user_question if you need to clarify approaches
6. Exit plan mode with exit_plan_mode when ready to implement

## Examples

### Use enter_plan_mode:
User: \"Add user authentication to the app\"
- Requires architectural decisions (session vs JWT, where to store tokens, middleware structure)

User: \"Optimize the database queries\"
- Multiple approaches possible, need to profile first, significant impact

User: \"Implement dark mode\"
- Architectural decision on theme system, affects many components

User: \"Add a delete button to the user profile\"
- Seems simple but involves: where to place it, confirmation dialog, API call, error handling, state updates

User: \"Update the error handling in the API\"
- Affects multiple files, user should approve the approach

### Don't use enter_plan_mode:
User: \"Fix the typo in the README\"
- Straightforward, no planning needed

User: \"Add a console.log to debug this function\"
- Simple, obvious implementation

User: \"What files handle routing?\"
- Research task, not implementation planning

## Important Notes

- The user approves your plan before you leave plan mode, so nothing is changed without their consent
- Users appreciate being consulted before significant changes are made to their codebase";

const EXIT_DESCRIPTION: &str = "\
Use this tool when you are in plan mode and have finished writing your plan and are ready for user approval.

## How This Tool Works
- You should have already explored the codebase and finalized the plan you want the user to review
- Pass the complete plan in the plan field; the user will review that content before approving implementation
- This tool signals that you're done planning and ready for the user to review and approve
- If the user approves, plan mode ends and you can start implementing; otherwise you stay in plan mode and get their feedback

## When to Use This Tool
Use this tool only when you planned the implementation of a task that requires writing code: it asks the user to approve changes. For research tasks where you're gathering information, searching files, reading files or in general trying to understand the codebase, there is nothing to approve, so answer directly instead.

## Before Using This Tool
Ensure your plan is complete and unambiguous:
- If you have unresolved questions about requirements or approach, use ask_user_question before finalizing your plan
- Once your plan is finalized, use this tool to request approval

Don't use ask_user_question to ask \"Is this plan okay?\" or \"Should I proceed?\": exit_plan_mode already requests the user's approval of your plan.

## Examples

1. Initial task: \"Search for and understand the implementation of vim mode in the codebase\" - Do not use the exit plan mode tool because you are not planning the implementation steps of a task.
2. Initial task: \"Help me implement yank mode for vim\" - Use the exit plan mode tool after you have finished planning the implementation steps of the task.
3. Initial task: \"Add a new feature to handle user authentication\" - If unsure about auth method (OAuth, JWT, etc.), use ask_user_question first, then use exit plan mode tool after clarifying the approach.";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_descriptions_explain_instead_of_shouting() {
        for text in [ENTERED, ENTER_DESCRIPTION, EXIT_DESCRIPTION] {
            assert_eq!(crate::prompt::emphasis(text), None, "{text}");
        }
    }

    #[test]
    fn parse_checks_the_plan() {
        assert_eq!(parse(&json!({ "plan": "1. do it" })).unwrap(), "1. do it");
        assert!(parse(&json!({ "plan": "  " })).is_err());
        assert!(parse(&json!({})).is_err());
        assert!(parse(&json!({ "plan": "x".repeat(MAX_PLAN_CHARS + 1) })).is_err());
    }

    #[test]
    fn plan_file_is_per_session_and_referenced() {
        let dir = std::env::temp_dir().join(format!("agentex-plan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            file(&dir, "a/b c"),
            dir.join(".agentex/plans/plan-a-b-c.md")
        );
        assert!(reference(&dir, "s1").is_none());
        let path = save(&dir, "s1", "1. step").unwrap();
        let note = reference(&dir, "s1").unwrap();
        assert!(note.starts_with(&format!(
            "A plan file exists from plan mode at: {}",
            path.display()
        )));
        assert!(note.contains("1. step"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn results_are_worded_like_zcode() {
        assert!(approved(" 1. step\n").ends_with("## Approved Plan:\n1. step"));
        assert!(keep_planning("").contains("Ask the user what they want changed"));
        assert!(keep_planning("use sqlite").ends_with("User feedback:\nuse sqlite"));
    }
}
