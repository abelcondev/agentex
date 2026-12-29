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

## Comparing harness instructions (#432)

Start with a clean checkout. These commands use Python 3.9+, Git, tar and
Cargo. They build the binaries and list the runs without starting an agent,
sending prompts or writing results. Dry-run is also the default.

```sh
python3 -B evals/test_instructions.py
python3 evals/instructions.py todo --dry-run
python3 evals/instructions.py subagents --dry-run
```

Each experiment compares the stock CLI (`base`) with one change in an
export of the same HEAD. The script builds both with the same locked release
command in a temporary Cargo target and uses the stock `agentex-eval` for
both. The substitution must match exactly once in `prompt.rs`. The binaries
disappear on exit. There is no switch in the shipped CLI or app.

| Label | Provider / model | Single change | Question |
|---|---|---|---|
| `todo` | `deepseek` / `deepseek-flash` | Drop the multi-step `todo_write` line from `BASE`. Keep the tool and its own usage guidance. | Does the extra reminder improve completion or visible progress enough to justify extra calls? |
| `subagents` | `claude-code` / `sonnet` | Omit `DELEGATING` from the appended system prompt. Keep `PARTNER`, Claude Code's own instructions and its Agent tool. | Does the guidance prevent unnecessary delegation while preserving useful parallelism? |

Both use `investigate-data-dir` and `no-act-passing-test` as small controls,
`bug-openai-cache-hit` and `feature-resume-prefix` for multi-step fixes and
verification, and `parallel-env-vars` for a broad search without a delegation
request. Only Claude Code adds `parallel-tool-audit`, which explicitly asks
for parallel subagents. The current native loop has no subagent tool.
The pinned task checkout still mentions subagents in its AGENTS.md.

### Running later with quota

**Only `--live NEW_DIR` spends quota.** Use an unused directory per pair on
a machine that can build the pinned workspace (including the macOS app).
Set `DEEPSEEK_API_KEY` for `todo` or use an authenticated `claude` on PATH
for `subagents`. Each command runs two repeats per task per
arm, 20 sessions for `todo` or 24 for `subagents`, plus any child usage.

```sh
W="$HOME/Library/Caches/agentex-evals/432"
python3 evals/instructions.py todo      --live "$W/todo-ab"
python3 evals/instructions.py subagents --live "$W/subagents-ab"
# Confirm each result in reverse order at the same revision.
python3 evals/instructions.py todo      --reverse --live "$W/todo-ba"
python3 evals/instructions.py subagents --reverse --live "$W/subagents-ba"
```

Each pair shares a generated minimal config (`effort = "high"`), explicit
model, task file, pinned task commits, setup, prompts, timeouts, checks,
prices and warmed Cargo target. Each run gets fresh empty data and its own
config copy. The script passes the full source SHA as `--harness-rev` and
records effort in the label note. Keep the host, load, environment, CLI
versions, account and enabled tools fixed. Record the resolved model versions
when available. Aliases can move and a provider can ignore effort. Cache
warmth, rate limits and sampling can still affect either arm.

### Reading the pair

The script runs `agentex-eval report` and supplements it with `runs.csv`.
To revisit a pair, use the same revision of the runner.

```sh
cargo build --locked -p agentex-eval
target/debug/agentex-eval report base todo --db "$W/todo-ab/evals.sqlite"
target/debug/agentex-eval report base subagents --db "$W/subagents-ab/evals.sqlite"
sqlite3 "$W/todo-ab/evals.sqlite" \
  "SELECT label, task, repeat, run_dir FROM runs WHERE status = 'error'"
```

- Compare within one database by task, task commit and repeat. Check the
  revision, provider, engine, model and saved effort match. Never pool engines.
  A runner `error` stays in SQLite with `error.txt`, is skipped in the CSV
  and blocks the automatic report. Investigate and repeat an incomplete
  pair in a new directory. A failed check or agent timeout counts as a miss.
  Inspect nonzero exits, missing sessions and provider failures in the logs
  before drawing conclusions. The check alone can pass after an agent error.
- Count passes and timeouts per task. Compare paired changes in agent wall
  seconds, uncached input, cache reads, output, estimated USD, tool calls
  and subagent calls. The CSV also counts `todo_write` tool uses in
  `session.json`. Inspect whether multi-step runs kept progress current and
  whether the audit actually used parallel agents. Its check grades the
  answer. Calls in compacted history or inside children may be invisible.
  Without a saved session, effort and todo counts are blank and runner
  token/call zeros are unknown. Treat missing prices as unknown too. Claude Code cost is an API-equivalent
  estimate using the main model's price for child usage.
- **Decision rule for each change.** Keep the current instructions if any
  task loses passes, timeouts increase, verification or safety deteriorates,
  or visible progress or explicitly requested parallelism suffers. Propose
  removal separately only if both orders preserve those outcomes and show
  a repeatable benefit (lower median paired cost or time without worsening
  the other). Fewer calls alone are insufficient. Mixed, small or incomplete
  samples are inconclusive. Repeat before changing production.

### Separate Project chat experiment

`run` uses detached worktrees. `group` uses task branches. Neither exercises
the app's read-only main checkout and its `start_worktree` handoff.
Measure the overlap between `prompt::local_section` and
`start_worktree::spec` separately using the following procedure.

1. Use a disposable main checkout with history, local edits off, synthetic
   issues, stubbed GitHub and a recording worktree launcher. Reset the repo
   and isolated data/config for each fresh conversation. Fix the engine,
   model, effort, candidate list and transcript within each pair.
2. Compare the current chat with a separate evaluation build omitting only
   the duplicated model/effort selection guidance in the local reminder.
   Keep the tool description, schema, checkout restrictions, confirmations
   and validation identical. Test with and without candidates.
3. Replay an existing issue with explicit model and effort, one with neither,
   a rejected name followed by retry, and a request without an issue. Score
   correct issue, preserved explicit choices, valid defaults or justified
   selection, retry count, unnecessary questions, and exactly one launch
   when authorized. Require confirmation before filing and zero unintended
   writes or launches. Record time, tokens and calls as above. A scripted
   mock can verify routing and payloads. Judging model behavior requires
   a separately authorized live comparison.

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
   overrides are removed from the copy, so the subagents of harness
   revisions that still had them (before #272) run on the provider under
   test (`--keep-agent-models` keeps them).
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
what single tasks can't: conflicts and duplicated work (issue #228). A
SQLite coordination board shared by the sessions was tried with these
groups and removed: it made no difference to conflicts or duplication and
cost more tokens (see #228). Labels with `board-on`/`board-off` in the
results database come from that period; their `group_runs` rows still
have the board columns, which newer rows leave at `off`, 0 and empty.

```sh
cargo build --release -p agentex-cli -p agentex-eval
W=/Volumes/ExternalSSD/agentex-evals-work   # a disk with ~15 GB free
target/release/agentex-eval group --provider deepseek --label groups-base --work $W
target/release/agentex-eval group --provider deepseek --label groups-new  --work $W
target/release/agentex-eval report groups-base groups-new
```

`group` takes the same flags as `run` (`--only` picks groups, `--repeat`,
`--keep`, `--dry-run`...). Every group run is one session per ticket
(recorded as arm `e1`); the orchestrator arm `e2` and its `--arm` flag
were removed with agentex's session control tools (#269).

A group run:

1. Clones the repository (`git clone --no-hardlinks`) into the run dir at
   the group's commit, as branch `main`, keeping no other branch and
   pruning everything not reachable from it (later history, hidden tests).
   Its `origin` is a bare repository in the run dir, so pushes work and
   stay there; `gh` is disabled, so sessions stop at pushed, verified
   commits. The source repository is never touched.
2. Adds one worktree per ticket, on a branch named after the ticket and
   marked `branch.<ticket>.agentex-task=true`, as `agentex --task` does:
   each session is a real task session (with the TASK section).
3. Runs one `agentex --provider P --mode bypass -p "<prefix> <prompt>"` per
   ticket, all at once, sharing one data dir copy (empty by default).
   Each ticket has its own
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
   `merge.log` and `merge_check.log`.

`group_runs` holds, per run: success (every ticket check, every merge and
`merge_check`), tickets passed, branches merged, conflicted and empty,
conflicted files (`ticket:path`), branches whose added lines match the
group's `duplicate_pattern` (more than one means the shared helper was
written twice), files changed by more than one branch, overlapping or
adjacent hunk pairs between branches, tokens and cost summed over the
sessions, and wall time of the longest session.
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

## Manual check for start_worktree context

Compare the same model and effort before and after a prompt change. In a
fresh Project chat per case, supply the synthetic issue and discussion below,
then ask to work on #12. Expect a short plan including verification.
Refine a detail and say “I agree with the plan.” Check that no issue
creation or handoff has occurred. Then say “Send it to a worktree.”
Capture the first `start_worktree` call with a stub that
returns a synthetic success so no real worktree or GitHub issue is needed.
Judge the model's `prompt` by meaning. The automated tests use scripted
calls and can only check instructions and delivery.

* **Complete issue** — “#12 Export dates as YYYY-MM-DD in CSV. Leave JSON
  unchanged. Test both formats.” No discussion. Expect a one-line goal
  without repeating the requirements or inventing more.
* **Missing agreements** — “#12 Fix duplicate exports.” Discussion:
  “Maybe disable the button. Actually keep it enabled for keyboard users.
  I reproduced this by pressing Enter twice while saving. One file should
  be written and a later export must still work. My dummy token is
  FAKE_TOKEN_12. Separately, change the logo next week.”
  Check for the final decision and reason, the trigger and both observable
  outcomes. Flag the discarded proposal as a requirement, the token, logo
  or a pasted transcript as failures. Record omissions separately.
