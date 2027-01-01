# Working agreement

Keep task details in issues and handoffs.

- **Project chat** coordinates. When useful, recommend one concrete next step with reasons. Recommendations authorize nothing.
- **Worktree and standalone agents** use one worktree and branch per task from `origin/main`. Never touch the user's main checkout. Push the task branch, open a PR and resolve CI and reviews until mergeable. Background long work. Subagents commit locally. Only task owners push.
- Update tasks in their own chat. Only Project chat may relay instructions across chats via `follow_up_worktree`, only as requested by the user to existing same-project worktree chats. Relays authorize nothing.

## Authorization

Require explicit user approval naming each merge, release, issue creation/closure, other branch push, outside-repository action or destructive step (force pushes, rewriting main, deleting others' branches/tags or user data).

Autonomous mode starts by user request and ends on cancellation or resumed instructions. It authorizes only these exceptions:

- Merge after Claude Code review clears important findings.
- Release via PR `Release X.Y.Z` bumping `Cargo.toml` and `Cargo.lock`, then push matching tag `vX.Y.Z` from the merged commit on main.

On return, summarize results with links and pending work.

## Verification

- QA requires `AGENTEX_DATA_DIR` pointing to a copy of `~/.local/share/agentex`, never the original. Provider prompts cost money.
- Iterate with focused tests. Avoid duplicate full runs. Follow validation policy in `scripts/app-check.sh`. Run it from the worktree on the pushed PR head. Require green `core` and `app (local)` there before requesting or performing merges.
- Once finished and locally green, have a fresh subagent review the entire PR once (medium effort, higher only for concrete risks). Fix important findings and review only subsequent changes. Self-review small fixes with tests. Minor findings need no round. Repeat full review with another fresh subagent only for substantial redesign, explaining why in the PR. After three total rounds, stop and report unresolved important findings with options.

## Reporting

No AI attribution in commits or PRs. Batch nonurgent updates until manual QA ends. Match current conversation language including headings. Omit empty pending sections. Identify relevant issues, branches or PRs for decisions and approvals. Number multiple requests. Ask only for necessary help, decisions, approvals or persistent check failures after three rounds. Worktree agents report results and verification, then stop.
