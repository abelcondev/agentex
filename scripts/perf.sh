#!/usr/bin/env bash
# Each test process gets an empty store, including when run from a configured shell.
set -euo pipefail
cd "$(dirname "$0")/.."
case "${1:-}" in
  "") sizes=(50 200 1000) ;;
  --manual) sizes=(200) ;;
  *) echo "usage: scripts/perf.sh [--manual]" >&2; exit 2 ;;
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
  cargo test --locked --release -p agentex-app --bin agentex-app perf::baseline -- \
    --exact --ignored --nocapture
done
if [[ ${1:-} == --manual ]]; then
  cargo run --locked --release -p agentex-app -- "$root/project"
fi
