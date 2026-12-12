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
