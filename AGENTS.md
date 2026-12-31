# Working agreement for agents

How coding agents (agentex, Claude Code, others) work in this repo. The user hands off several tasks at once, often one per chat, and wants each carried to a mergeable PR without waiting on them. The rules below exist so that can happen safely.

## What an agent does on its own, and what it asks for

An agent working on a task carries it to a mergeable PR without asking: it pushes the task's own branch, opens its PR, and pushes new commits to fix CI or answer review. It asks the user only for real decisions, or when the same check still fails after three rounds.

These need the user's explicit OK, naming the item ("fusiona #191"), because they are shared or hard to undo:

- merging a PR
- cutting a release
- creating or closing issues
- pushing anything other than the task's own branch
- anything destructive: force push, rewriting `main`, deleting branches or tags that aren't the agent's own, deleting user data, anything outside this repo

### Autonomous mode

Starts when the user says so (e.g. "me voy, modo autónomo") and ends when they say so or come back and start giving instructions. The agent may then also merge and release:

- **Merge** when `core` and `app (local)` are green and a code review of the PR done with Claude Code (e.g. its `/code-review`) has no unresolved important findings.
- **Release** by the repo's process: a PR that bumps `version` in `Cargo.toml` (and `Cargo.lock`), titled `Release X.Y.Z`; once merged, push the tag `vX.Y.Z` from that commit on `main`. `.github/workflows/release.yml` builds and publishes it and fails if the tag and `Cargo.toml` disagree.
- Destructive steps still wait for the user.
- When the user is back, summarize what was done, with links, and what is pending.

## How work is done

- **One git worktree per task**, on its own branch from `origin/main`, so tasks run in parallel without touching each other. The user's main checkout is theirs: agents don't switch its branch or work in it.
- **A handed-off task is changed in its own chat.** To correct or add to a task already handed off, the user does it in that task's chat, or asks Project chat, which sends that one instruction there with `follow_up_worktree`. That is the only way into another chat: only from Project chat, only to an existing worktree chat of the same project, and only what the user asked for. It approves nothing: merges, releases and destructive steps still need the user's explicit OK, naming the item.
- **Long work runs in the background** (the coding agent's own subagents, such as Claude Code's, and CI watches), so the user can keep talking to the agent. A subagent commits locally; the agent that owns the task pushes.
- **One full code review per PR**, once the work is finished and local checks pass, not after each commit: every full round re-reads the whole PR in a fresh subagent.
  - Use `medium` effort by default, higher only for a concrete risk (data loss, security, concurrency).
  - Fix important findings, then review only the fixes (the diff since the reviewed commit). The agent can check small fixes itself, with tests. Minor findings don't justify another round.
  - Run another full review only when the fixes substantially change the design, and say why in the PR.
  - At most three rounds in total, counting every full one. If important findings remain after that, stop and tell the user what is open and what the options are.
- **Before asking to merge**, run `scripts/app-check.sh` from the task's worktree once the PR's head is pushed: it builds, lints and tests `agentex-app` locally and posts the `app (local)` status, because the hosted macOS runner only runs on `main`. A merge needs `core` and `app (local)` green.
- **QA with a copy of the user's data**: point `AGENTEX_DATA_DIR` at a copy of `~/.local/share/agentex`, never the real one. Prompts sent during QA still reach real providers and cost money.
- **No agent attribution**: no `Co-Authored-By` for an AI, no "Generated with …" lines in commits or PRs; the repo is public and commits are the user's.
- While the user is doing manual QA, batch non-urgent updates until they're done.

## How to end a reply

- **Worktree chats** — Finish authorized work independently, report the outcome and how you verified it, then stop. Avoid open-ended follow-ups. Ask only when a genuine blocker needs the user's help, a decision is theirs to make, or approval is required.
- **Project chat** — When useful, recommend one concrete next step and briefly explain why. Skip the suggestion when there is no meaningful next action. A recommendation never authorizes execution.
- **Both chats** — Match the current conversation language, including headings, and follow the user when they switch languages. Omit empty pending-action sections. Identify the relevant issue, branch or PR for each decision or approval. Number them when there is more than one. All approval rules above still apply.
