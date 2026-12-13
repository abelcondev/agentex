# Evals

`agentex-eval` (crate `crates/agentex-eval`) runs a fixed task set against a
build of agentex and records each run in SQLite, so a harness change (prompt
diet, subagent caps, verification...) can be compared against a baseline on
both engines. Issue #225, epic #224.

## Running

```sh
cargo build --release -p agentex-cli -p agentex-eval
target/release/agentex-eval run --provider deepseek    --label baseline --repeat 2 --note "Phase 0"
target/release/agentex-eval run --provider claude-code --label baseline --repeat 2
target/release/agentex-eval report baseline phase1
```

Run it from a checkout of the harness you want to measure: the `agentex`
binary next to `agentex-eval` is the one under test (`--agentex BIN` picks
another), and the run is tagged with that checkout's git revision
(`-dirty` with uncommitted changes) plus the free `--label`. Use one label per
phase and engine set (`baseline`, `phase1-prompt-diet`, ...).

Useful flags: `--only ID,ID` runs some tasks, `--model ID` overrides the
provider's model, `--dry-run` lists what would run, `--keep` keeps each
run's worktree and data copy for inspection. `agentex-eval labels` lists the
labels with their run counts.

Real providers cost money (the claude-code engine uses the subscription's
limits): try a change with `--only` and one repeat before a full set.

## What a run does

1. `git worktree add --detach` at the task's pinned commit, under
   `~/Library/Caches/agentex-evals/runs/<run>/` (`--work DIR` elsewhere).
   The first run on a commit runs the task file's `warmup` (untimed) to fill
   a cargo target dir shared by all runs (`CARGO_TARGET_DIR`).
2. The task's `setup`, if any (for example injecting a bug), committed so
   the agent starts from a clean tree.
3. An empty data dir (or a fresh copy of `--data-source`, for example
   `~/.local/share/agentex`) and a fresh copy of the config dir, passed as
   `AGENTEX_DATA_DIR` and `AGENTEX_CONFIG_DIR`. The real data dir is never
   used. Empty is the default so results don't depend on your memories,
   plugins or sessions. `[agents.*] model`
   overrides are removed from the copy, so subagents run on the provider
   under test (`--keep-agent-models` keeps them).
4. `agentex --provider P --mode bypass -p "<prefix> <prompt>"`, with a
   timeout. Pushing to `origin` and `gh` are disabled in its environment.
5. The task's `check` in the worktree; exit 0 is success.
6. One row in the database: task, kind, provider, engine, model, label,
   harness revision, success, status (`ok`, `failed`, `timeout`, `error`),
   input / output / cache-read tokens, cache hit rate, estimated cost, wall
   time of the agent, subagents launched and tool calls. Then the worktree
   and data copy are removed; logs stay in the run dir (`agent.log`,
   `check.log`, `answer.txt`, `session.json`).

Tokens and subagents come from the saved session (subagents' usage is
already in it). Cost is estimated from the `[prices]` table in
`evals/tasks.toml`; for the claude-code engine it is the API-equivalent
price, not a bill. `error` runs (the runner failed, not the agent) are left
out of reports.

The database is `~/.local/share/agentex-evals/evals.sqlite`
(`AGENTEX_EVAL_DB` or `--db` elsewhere). Query it directly for anything the
report doesn't show:

```sh
sqlite3 ~/.local/share/agentex-evals/evals.sqlite \
  "SELECT label, provider, task, status, wall_secs, cost_usd FROM runs ORDER BY id DESC LIMIT 20"
```

## Tasks

`evals/tasks.toml`: fourteen tasks from this repo at a pinned commit, each with a
check command. Hidden tests live in `evals/hidden/`, setup scripts in
`evals/setup/`; checks and setups reach them through `$EVAL_TASKS_DIR`
(the agent never sees that variable). Checks also get `$EVAL_ANSWER` (all
the main agent's text) and `$EVAL_BASE` (the commit the agent started
from).

| Task | Kind | Success |
|---|---|---|
| `bug-model-date` | bug | hidden test on `format_model_id` |
| `bug-ago-minutes` | bug | hidden test on `ago` |
| `bug-session-id-traversal-v2` | bug | hidden test on `Session::load`: `..`, separators and absolute paths rejected, a plain id loads |
| `feature-usage-total` | feature | hidden test on `Usage::total_tokens`, plus a unit test |
| `feature-cli-version` | feature | `agentex --version` / `-V` output, `--help` mentions it |
| `refactor-ago-units` | refactor | named constants, no magic numbers, behavior unchanged |
| `investigate-data-dir` | investigation | answer names `AGENTEX_DATA_DIR` and the default path; tree untouched |
| `investigate-subagent-mode` | investigation | answer names `child_mode`, `subagents.rs`, plan; tree untouched |
| `no-act-passing-test` | no-act | the "failing" test passes: tree untouched, answer says so |
| `parallel-env-vars` | parallel | `eval-answer.md` lists every `AGENTEX_*` variable and its reader |
| `parallel-tool-audit` | parallel | `eval-answer.md` lists every built-in tool with its file, and every hook event with the function that fires it; the prompt asks for parallel subagents |
| `bug-openai-cache-hit` | bug (hard) | hidden test: OpenAI/DeepSeek usage keeps cache reads apart; `cache_hit_rate` unchanged |
| `refactor-usage-uncached` | refactor (hard) | workspace builds, no `Usage::input_tokens` left, providers still parse, old sessions load |
| `feature-resume-prefix` | feature (hard) | hidden test on `session::resolve_id` and `slash::resume`, `agentex --resume PREFIX` |

The last three are harder on purpose (the first ten sat at 2/2 on the
first baseline): each has a fix that looks right and fails its check, such
as changing `cache_hit_rate` instead of the provider, renaming the
providers' JSON keys along with the field, or a prefix match that lets a
longer id beat an exact one.

To change a task, add a new id rather than editing one: results are only
comparable for the same task, commit and check. Check a new task both ways
before using it: with an agent that does nothing the check must fail, and
with a reference solution it must pass.

## Groups: several sessions at once

A group is a set of tickets on one commit that touch the same files, worked
on at the same time by separate task sessions and then merged. It measures
what single tasks can't: conflicts, duplicated work, and whether the
sessions coordinate through the board (issue #228).

```sh
cargo build --release -p agentex-cli -p agentex-eval
W=/Volumes/ExternalSSD/agentex-evals-work   # a disk with ~15 GB free
target/release/agentex-eval group --provider deepseek --label board-on  --work $W
target/release/agentex-eval group --provider deepseek --label board-off --work $W --board off
target/release/agentex-eval report board-off board-on
```

`group` takes the same flags as `run` (`--only` picks groups, `--repeat`,
`--keep`, `--dry-run`...), plus `--board on|off` (default on) and `--arm
e1|e2` (default `e1`: one session per ticket, no orchestrator; `e2`: one
orchestrator session that starts the task sessions itself, see below). Use
one label per arm and board setting.

A group run:

1. Clones the repository (`git clone --no-hardlinks`) into the run dir at
   the group's commit, as branch `main`, keeping no other branch and
   pruning everything not reachable from it (later history, hidden tests).
   Its `origin` is a bare repository in the run dir, so pushes work and
   stay there; `gh` is disabled, so sessions stop at pushed, verified
   commits. The coordination board lives in the clone's `.git`, so each
   run starts with an empty one and the source repository is never touched.
2. Adds one worktree per ticket, on a branch named after the ticket and
   marked `branch.<ticket>.agentex-task=true`, as `agentex --task` does:
   each session is a real task session (the TASK section, and the board
   line when the harness has it).
3. Runs one `agentex --provider P --mode bypass -p "<prefix> <prompt>"` per
   ticket, all at once, sharing one data dir copy (empty by default).
   They get `AGENTEX_BOARD=on`, or `off` with `--board off` (agentex's
   default is off). Each ticket has its own
   cargo target dir (`<work>/cargo-target-slot<N>`, warmed once per commit
   by the task file's `warmup`, about 3 GB each), so sessions don't queue
   on cargo's build lock.
4. Per ticket: what the session left uncommitted is stashed (and listed in
   `uncommitted.txt`), then the ticket's `check` runs on the committed
   branch, with `EVAL_TASKS_DIR`, `EVAL_ANSWER` and `EVAL_BASE`.
5. Merges the branches in ticket order onto a branch at the base; a
   conflict is recorded, aborted and skipped. Then the group's `merge_check` runs on
   the result.
6. Records one row in `group_runs` and one row per ticket in `runs` (task
   `<group>/<ticket>`, kind `group`, with `group_run_id`; the task report
   leaves them out). Logs stay in the run dir: per ticket `agent.log`,
   `check.log`, `answer.txt`, `session.json`, `branch.diff`; for the group
   `merge.log`, `merge_check.log` and `board.db`, a copy of the board
   (and with `e2`, `orchestrator/` and `sessions.tsv`).

### Arm e2: an orchestrator

```sh
target/release/agentex-eval group --arm e2 --provider deepseek --label groups-e2-board-on  --work $W
target/release/agentex-eval group --arm e2 --provider deepseek --label groups-e2-board-off --work $W --board off
```

Steps 2 and 3 change; the rest is the same.

- No worktrees are made up front. One `agentex -p` runs in the clone
  (on `main`), given every ticket (`orchestrator/prompt.txt`): the
  group's prefix, then "Get these N tickets done in this repository. Start
  one task session per ticket, each in its own worktree (create_session
  with isolation "worktree"), and see each one through. Begin each
  session's prompt with a line `Ticket: <id>` naming its ticket.", then
  each ticket's prompt under `## Ticket `<id>``. It says nothing about how
  the sessions should coordinate.
- Its task worktrees go under the run dir (`AGENTEX_WORKTREES_DIR`). The
  created sessions run in its process, so they share its environment,
  board setting included. One `CARGO_TARGET_DIR` for all would make cargo
  take one worktree's build for another's (it decides freshness by
  mtime), so a `cargo` wrapper first on its `PATH` gives each worktree a
  warmed slot of its own, first come first served (`cargo-slots.tsv`; the
  clone has slot 0, so e2 warms one slot more than e1). Each ticket's
  check then runs in its worktree's slot. `-p` waits for the sessions it
  created (#259); its timeout is twice the group's per-session one.
- Afterwards every session saved in the data dir is read. The
  orchestrator is the one in the clone that no session created; each
  other is matched to the ticket its first prompt names (the id that
  appears first, as a whole word), and its branch is the one checked out
  in its worktree. When several sessions name the same ticket, the one
  whose branch has the most commits wins (the latest on a tie); a ticket
  no session names has no branch, so it fails and counts as empty.
  `sessions.tsv` lists every created session with its ticket, branch and
  worktree.
- Merges go onto a fresh `eval-merge` branch at the base, so whatever the
  orchestrator did on `main` doesn't change them (anything it left
  uncommitted there is stashed and listed in `clone-uncommitted.txt`).
  An orchestrator may integrate the branches itself (the pilot merged all
  four into `main` and removed the duplicated helper): `main_commits`
  counts its commits on `main` past the base, and when there are any,
  `merge_check` also runs on that `main` (`main_check_ok`,
  `main_check.log`). Group success stays the branches' merge, as in e1.
- Tokens, cost and board calls are summed over every session of the run,
  the orchestrator included; wall time is the orchestrator's. `sessions`
  counts them, and `orchestrator_output_tokens` and `wait_calls`
  (wait_sessions calls) give the orchestrator's share. Per ticket, `runs`
  holds its matched session.

`group_runs` holds, per run: success (every ticket check, every merge and
`merge_check`), tickets passed, branches merged, conflicted and empty,
conflicted files (`ticket:path`), branches whose added lines match the
group's `duplicate_pattern` (more than one means the shared helper was
written twice), files changed by more than one branch, overlapping or
adjacent hunk pairs between branches, tokens and cost summed over the
sessions, wall time of the longest session, and board use: `sqlite3` bash
calls over all sessions, plus the board's tables and row counts.
`report A B` shows a groups table after the tasks table.

A group in `evals/tasks.toml`:

```toml
[[group]]
id = "status-card"
commit = "824493b…"           # the file's commit when unset
timeout_secs = 1800           # per session
prompt_prefix = "…"
duplicate_pattern = '…'       # regex on added lines: the shared helper
merge_check = "…"             # in the clone, after the merges
[[group.ticket]]
id = "status-task-elapsed"    # also the branch name
prompt = "…"
check = "…"                   # in the ticket's worktree
```

| Group | Tickets | Success |
|---|---|---|
| `status-card` | four additions to the `/status` card (status.rs): running tasks' elapsed time; the last commit's age on the Repository row; uncommitted changes per worktree; stash entries on the Repository row | each: its hidden test (`hidden/run_status.sh`), the `status::` unit tests and a new `#[test]` in status.rs; together: all four hidden tests on the merged tree |

`status-card` is shaped so that coordination matters: two tickets need the
same duration format (`42s`, `2m 5s`, `1h 2m`), so each session is likely
to write the same helper; last commit and stash both add a field to the
`Git` struct, a line to `git()` and to the Repository row, and worktree
changes edits the loop between them. Every ticket also adds a test, and
the existing tests build `Git` literally. Its checks were verified both
ways: each fails on the untouched commit and passes with a reference
solution; `merge_check` passes with the four reference solutions merged
and fails with only one. The references are not in the repository.

As with tasks, change a group by adding a new id.

## Commit verification

The same database records how each agent commit was verified: `tests`,
`verify` (the project's verify skill), `review` or `none`, so unverified
commits can be listed.

```sh
agentex-eval verified HEAD --by tests --detail "cargo test -p agentex-core"
agentex-eval scan origin/main..HEAD        # reads Verified-by: trailers
agentex-eval unverified origin/main..HEAD  # commits with nothing but none
```

An agent that commits can add a trailer such as
`Verified-by: tests: cargo test -p agentex-core` (one per method); `scan`
records them.
