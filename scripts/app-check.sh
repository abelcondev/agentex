#!/usr/bin/env bash
# Build, lint and test agentex-app and the two voice crates (agentex-voice-input
# and agentex-voice-output) in this worktree, then post the result to the PR head
# commit as the commit status `app (local)`. Stands in for the macOS CI job on
# PRs while the hosted runner is a bottleneck (#238).
#
# Usage: scripts/app-check.sh [--dry-run]   (--dry-run: run the checks, post nothing)
set -euo pipefail

dry_run=0
case "${1:-}" in
  --dry-run) dry_run=1 ;;
  "") ;;
  *) echo "usage: $0 [--dry-run]" >&2; exit 2 ;;
esac

# macOS defaults to a soft limit of 256 open files in Finder-launched shells,
# which makes parallel `cargo test` fail with EMFILE. Raise it for this process.
min_open_files=8192
open_files=$(ulimit -Sn)
if [ "$open_files" != "unlimited" ] && [ "$open_files" -lt "$min_open_files" ]; then
  if ! ulimit -Sn "$min_open_files" 2>/dev/null; then
    echo "app-check: cannot raise open-file limit from $open_files to $min_open_files (hard limit: $(ulimit -Hn))" >&2
    exit 1
  fi
fi

cd "$(git rev-parse --show-toplevel)"

if [ -n "$(git status --porcelain)" ]; then
  echo "app-check: worktree is dirty; commit or stash first" >&2
  exit 1
fi

sha=$(git rev-parse HEAD)
context='app (local)'

post() { # state description
  if [ "$dry_run" = 1 ]; then
    echo "app-check: (dry run) would post $1: $2"
    return
  fi
  gh api "repos/{owner}/{repo}/statuses/$sha" \
    -f state="$1" -f context="$context" -f description="${2:0:140}" >/dev/null
}

if [ "$dry_run" = 0 ]; then
  if ! pr=$(gh pr view --json number,headRefOid,baseRefOid -q '"\(.number) \(.headRefOid) \(.baseRefOid)"'); then
    echo "app-check: no PR found for this branch" >&2
    exit 1
  fi
  read -r number head base <<< "$pr"
  if [ "$sha" != "$head" ]; then
    echo "app-check: HEAD $sha is not the PR head $head; push or pull first" >&2
    exit 1
  fi
  echo "app-check: PR #$number at $sha"
fi

# A dry run always exercises the full gate. Only trust a live PR comparison
# for the same pushed head. Missing metadata or history means full checks.
if [ "$dry_run" = 0 ] && command -v python3 >/dev/null; then
  if python3 scripts/check-docs.py "$base" "$sha"; then
    echo "app-check: docs only, skipping fmt, build, clippy, test and stress"
    post success "Docs only: nonempty UTF-8 Markdown, no NUL and git diff --check passed. Rust checks skipped."
    exit 0
  elif [ "$?" = 1 ]; then
    post failure "Documentation validation failed"
    exit 1
  fi
fi
echo "app-check: running full macOS validation"

if ! command -v cmake >/dev/null; then
  echo "app-check: cmake is missing (agentex-voice-input builds transcribe.cpp); brew install cmake" >&2
  exit 1
fi

post pending "Running fmt, build, clippy, test for the macOS crates"

run() { # name command...
  local name=$1; shift
  echo "==> $name: $*"
  if ! "$@"; then
    post failure "$name failed"
    echo "app-check: $name failed" >&2
    exit 1
  fi
}

run fmt    cargo fmt --all --check
run build  cargo build -p agentex-app -p agentex-voice-input -p agentex-voice-output --all-targets --locked
run clippy cargo clippy -p agentex-app -p agentex-voice-input -p agentex-voice-output --all-targets --locked -- -D warnings
run test   cargo test -p agentex-app -p agentex-voice-input -p agentex-voice-output --locked

run stress scripts/perf.sh --smoke

post success "fmt, build, clippy -D warnings, test and stress passed for the macOS crates"
echo "app-check: passed"
