#!/usr/bin/env bash
# Runs the status_* hidden tests named in $@ (evals/hidden/<name>.rs, each
# wrapped in a module, after status_common.rs) as one agentex-core test, in
# the current worktree, with a throwaway data dir.
set -euo pipefail
dest="crates/agentex-core/tests/eval_hidden_status_group.rs"
trap 'rm -f "$dest"' EXIT
{
  cat "$EVAL_TASKS_DIR/hidden/status_common.rs"
  for name in "$@"; do
    printf '\nmod %s {\n' "$name"
    cat "$EVAL_TASKS_DIR/hidden/${name}.rs"
    printf '}\n'
  done
} > "$dest"
AGENTEX_DATA_DIR="$(mktemp -d)" cargo test -q -p agentex-core --test eval_hidden_status_group
