#!/usr/bin/env bash
# Check agentex-app and the two voice crates (agentex-voice-input and
# agentex-voice-output) in this worktree, then post the result to the PR head
# commit as the commit status `app (local)`. Stands in for the macOS CI job on
# PRs while the hosted runner is a bottleneck (#238).
#
# The PR's diff decides what runs (scripts/check-plan.py): everything unless it
# is recognized as smaller. A check that already passed on the same commit, base
# and environment is reused (scripts/check-evidence.py). See docs/performance.md.
#
# Usage: scripts/app-check.sh [--dry-run]   (--dry-run: run every check, post nothing)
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

plan_dir=$(mktemp -d)
trap 'rm -rf "$plan_dir"' EXIT
plan=$plan_dir/plan

# One tab-separated `stage NAME COMMAND...` line per check.
full_plan() {
  local crates=$'-p\tagentex-app\t-p\tagentex-voice-input\t-p\tagentex-voice-output'
  printf '%s\n' \
    $'plan\tfull' \
    $'stage\tfmt\tcargo\tfmt\t--all\t--check' \
    $'stage\tbuild\tcargo\tbuild\t'"$crates"$'\t--all-targets\t--locked' \
    $'stage\tclippy\tcargo\tclippy\t'"$crates"$'\t--all-targets\t--locked\t--\t-D\twarnings' \
    $'stage\ttest\tcargo\ttest\t'"$crates"$'\t--locked' \
    $'stage\tstress\tscripts/perf.sh\t--smoke'
}

# A smaller plan needs a live PR comparison and a diff that check-plan.py
# recognizes in full. Anything else runs everything.
if [ "$dry_run" = 1 ] || ! command -v python3 >/dev/null ||
  ! python3 scripts/check-plan.py "$base" "$sha" >"$plan"; then
  full_plan >"$plan"
fi
level=$(sed -n $'s/^plan\t//p' "$plan")
echo "app-check: plan: $level"

if ! command -v cmake >/dev/null; then
  echo "app-check: cmake is missing (agentex-voice-input builds transcribe.cpp); brew install cmake" >&2
  exit 1
fi

names=$(awk -F '\t' '$1 == "stage" { printf "%s%s", sep, $2; sep = ", " }' "$plan")
post pending "$level: running $names"

# The checks are about $sha, so it must still be what is checked out.
unchanged() {
  [ "$(git rev-parse HEAD)" = "$sha" ] && [ -z "$(git status --porcelain)" ]
}

ran=
reused=
run() { # name command...
  local name=$1 key= started=$SECONDS status=0; shift
  # A dry run neither trusts nor leaves evidence.
  if [ "$dry_run" = 0 ] && command -v python3 >/dev/null; then
    key=$(python3 scripts/check-evidence.py key "$base" "$sha" "$@") || key=
  fi
  if [ -n "$key" ] && python3 scripts/check-evidence.py passed "$key"; then
    echo "==> $name: reused, it passed on this commit, base and environment: $*"
    reused="$reused${reused:+, }$name"
    return
  fi
  echo "==> $name: $*"
  case "$name" in
    # A filter that matches no test would pass without checking anything.
    *" tests")
      "$@" </dev/null 2>&1 | tee "$plan_dir/output" || status=$?
      if [ "$status" = 0 ] && ! grep -Eq '^test result: ok\. [1-9]' "$plan_dir/output"; then
        echo "app-check: $name ran no tests" >&2
        status=1
      fi ;;
    *) "$@" </dev/null || status=$? ;;
  esac
  if [ "$status" != 0 ]; then
    post failure "$name failed ($level)"
    echo "app-check: $name failed" >&2
    exit 1
  fi
  if ! unchanged; then
    post error "The worktree changed while $name ran"
    echo "app-check: the worktree changed while $name ran; run it again" >&2
    exit 1
  fi
  # Only when nothing it depends on changed meanwhile.
  if [ -n "$key" ] && [ "$(python3 scripts/check-evidence.py key "$base" "$sha" "$@")" = "$key" ]; then
    python3 scripts/check-evidence.py record "$key" "$name" || true
  fi
  echo "app-check: $name passed in $((SECONDS - started))s"
  ran="$ran${ran:+, }$name"
}

while IFS=$'\t' read -r -u 3 -a step; do
  if [ "${step[0]}" = stage ]; then
    run "${step[@]:1}"
  fi
done 3<"$plan"

summary="$level: ran ${ran:-nothing}${reused:+; reused $reused}"
post success "$summary"
echo "app-check: passed in ${SECONDS}s. $summary"
