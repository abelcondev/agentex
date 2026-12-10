# Working agreement for agents

How coding agents (agentex, Claude Code, others) work in this repo. The orchestrator is the agent the user talks to; it passes the rules that apply to every subagent it launches.

## Modes

### Supervised (default)

An agent working on a task may, without asking, carry it to a mergeable PR: push the task's own branch, open its PR, and push new commits to that PR to fix CI or answer review. The user steps in only for real decisions, or when something fails three times. This lets the user hand off several tasks at once instead of finishing one before starting the next.

Each of these still needs the user's explicit OK, naming the item ("fusiona #191"):

- merging a PR
- cutting a release
- creating or closing issues
- pushing anything other than the task's own branch

### Autonomous

Starts when the user says so (e.g. "me voy, modo autónomo") and ends when they say so or come back and start giving instructions. In this mode the orchestrator may push, open PRs, merge and release without asking, under these conditions:

- **Merge** only when every CI check has passed (`gh pr checks <n> --watch`) and an independent review has no unresolved important findings.
- **Release** only by the repo's process: a PR that bumps `version` in `Cargo.toml` (and `Cargo.lock`), titled `Release X.Y.Z`; once merged, push the tag `vX.Y.Z` from that commit on `main`. `.github/workflows/release.yml` builds and publishes it and fails if the tag and `Cargo.toml` disagree.
- **Stop and wait for the user** when:
  - CI fails twice on the same PR;
  - a review finds something serious that can't be fixed confidently;
  - the next step is destructive or hard to undo: force push, rewriting `main`, deleting branches or tags that aren't the agent's own, deleting user data, anything outside this repo.
- When the user is back, give a summary of everything done, with links to PRs, merges, releases and issues, plus what is left pending.

## Always, in both modes

- **One git worktree per task**, on its own branch from `origin/main`. The user's main checkout is theirs: agents don't switch its branch or work in it.
- **Subagents run in the background**, so the user can keep talking to the orchestrator. Subagents commit locally only; the orchestrator does pushes, PRs and merges.
- **Wait for CI to pass before any merge**, in both modes.
- **Run `scripts/app-check.sh` before asking to merge a PR**: the task agent runs it from its worktree once the PR's head is pushed. It builds, lints and tests `agentex-app` locally and posts the `app (local)` status on the PR, since CI only runs the macOS `app` job on `main`. A merge needs both `core` and `app (local)` green.
- **QA with a copy of the user's data**: run the app with `AGENTEX_DATA_DIR` pointing at a copy of `~/.local/share/agentex`, never the real one. Prompts sent during QA still reach real providers.
- **No agent attribution**: no `Co-Authored-By` for an AI, no "Generated with …" lines in commits or PRs.
- **Messages to the user end with a "Pendiente de ti" block**: numbered decisions, each naming its PR, branch or issue, so they can answer "1 sí, 2 no".
- While the user is doing manual QA, batch non-urgent updates until they're done.
