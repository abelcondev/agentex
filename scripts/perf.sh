#!/usr/bin/env bash
# Each test process gets an empty store, including when run from a configured shell.
set -euo pipefail
cd "$(dirname "$0")/.."
profile=release
test=perf::baseline
case "${1:-}" in
  "") cases=(50 200 1000) ;;
  --manual) cases=(200) ;;
  --navigation)
    cases=(disk memory)
    test=perf::navigation
    # Git must work only in the fixtures, even when invoked from a hook.
    for name in "${!GIT_@}"; do unset "$name"; done
    export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null
    unset GH_REPO GH_TOKEN GITHUB_TOKEN ;;
  --smoke|--soak)
    cases=(1000)
    test=perf::stress
    export AGENTEX_PERF_MODE="$1"
    if [[ $1 == --smoke ]]; then profile=test; fi ;;
  *) echo "usage: scripts/perf.sh [--manual|--navigation|--smoke|--soak]" >&2; exit 2 ;;
esac

min_open_files=8192
open_files=$(ulimit -Sn)
if [ "$open_files" != "unlimited" ] && [ "$open_files" -lt "$min_open_files" ]; then
  if ! ulimit -Sn "$min_open_files" 2>/dev/null; then
    echo "perf.sh: cannot raise open-file limit from $open_files to $min_open_files (hard limit: $(ulimit -Hn))" >&2
    exit 1
  fi
fi

root=$(mktemp -d "${TMPDIR:-/tmp}/agentex-perf.XXXXXXXX")
trap 'rm -rf "$root"' EXIT
export AGENTEX_CONFIG_DIR="$root" AGENTEX_EGO_BROWSER=
cat > "$root/config.toml" <<'CONFIG'
default = "mock"
check_updates = false

[providers.mock]
api = "openai"
base_url = "http://127.0.0.1:1"
model = "m"
api_key_cmd = "echo mock"
CONFIG

for scenario in "${cases[@]}"; do
  if [[ $test == perf::navigation ]]; then
    export AGENTEX_PERF_MODE="$scenario" AGENTEX_CONFIG_DIR="$root/$scenario"
    export GH_CONFIG_DIR="$AGENTEX_CONFIG_DIR/gh"
    mkdir "$AGENTEX_CONFIG_DIR"
    cp "$root/config.toml" "$AGENTEX_CONFIG_DIR/"
    size=1000
  else
    size=$scenario
  fi
  export AGENTEX_PERF_SIZE="$size" AGENTEX_DATA_DIR="$AGENTEX_CONFIG_DIR/data-$size"
  cargo test --locked --profile "$profile" -p agentex-app --bin agentex-app "$test" -- \
    --exact --ignored --nocapture --color never | tee "$root/result"
  grep -q "^test result: ok. 1 passed" "$root/result"
done
if [[ ${1:-} == --manual ]]; then
  cargo run --locked --release -p agentex-app -- "$root/project"
fi
