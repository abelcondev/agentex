#!/usr/bin/env bash
# Runs the hidden test $1 (evals/hidden/$1.rs) against agentex-core in the
# current worktree, with a throwaway data dir.
set -euo pipefail
name="$1"
dest="crates/agentex-core/tests/eval_hidden_${name}.rs"
cp "$EVAL_TASKS_DIR/hidden/${name}.rs" "$dest"
trap 'rm -f "$dest"' EXIT
AGENTEX_DATA_DIR="$(mktemp -d)" cargo test -q -p agentex-core --test "eval_hidden_${name}"
