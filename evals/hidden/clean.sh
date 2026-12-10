#!/usr/bin/env bash
# Succeeds when the worktree is exactly the prepared commit: nothing
# changed, staged, untracked or committed since.
set -euo pipefail
[ "$(git rev-parse HEAD)" = "$EVAL_BASE" ] || { echo "HEAD moved"; exit 1; }
changes="$(git status --porcelain)"
[ -z "$changes" ] || { echo "changes:"; echo "$changes"; exit 1; }
