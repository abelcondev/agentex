#!/usr/bin/env bash
# Each test process gets an empty store, including when run from a configured shell.
set -euo pipefail
cd "$(dirname "$0")/.."
profile=release
test=perf::baseline
case "${1:-}" in
  "") sizes=(50 200 1000) ;;
  --manual) sizes=(200) ;;
  --smoke|--soak)
    sizes=(1000)
    test=perf::stress
    export AGENTEX_PERF_MODE="$1"
    if [[ $1 == --smoke ]]; then profile=test; fi ;;
  *) echo "usage: scripts/perf.sh [--manual|--smoke|--soak]" >&2; exit 2 ;;
esac

root=$(mktemp -d "${TMPDIR:-/tmp}/agentex-perf.XXXXXXXX")
trap 'rm -rf "$root"' EXIT
export AGENTEX_CONFIG_DIR="$root"
cat > "$root/config.toml" <<'CONFIG'
default = "mock"
check_updates = false

[providers.mock]
api = "openai"
base_url = "http://127.0.0.1:1"
model = "m"
api_key_cmd = "echo mock"
CONFIG

for size in "${sizes[@]}"; do
  export AGENTEX_PERF_SIZE="$size" AGENTEX_DATA_DIR="$root/data-$size"
  cargo test --locked --profile "$profile" -p agentex-app --bin agentex-app "$test" -- \
    --exact --ignored --nocapture --color never | tee "$root/result"
  grep -q "^test result: ok. 1 passed" "$root/result"
done
if [[ ${1:-} == --manual ]]; then
  cargo run --locked --release -p agentex-app -- "$root/project"
fi
