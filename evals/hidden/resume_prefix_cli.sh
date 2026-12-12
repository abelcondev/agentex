#!/usr/bin/env bash
# `agentex --resume PREFIX`: an ambiguous prefix fails naming the matches; a
# unique one loads the session (the run then stops at the unknown provider,
# before any request).
set -euo pipefail
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/data/sessions" "$tmp/config"
for id in 20990101-000000-aaaa 20990101-000000-aaab 20990102-120000-beef; do
  printf '{"id":"%s","cwd":"/tmp","title":"t","provider":"mock","model":"m","mode":"default","created_at":1,"updated_at":2,"history":[]}' \
    "$id" > "$tmp/data/sessions/$id.json"
done
cargo build -q -p agentex-cli
bin="${CARGO_TARGET_DIR:-target}/debug/agentex"
run() {
  AGENTEX_DATA_DIR="$tmp/data" AGENTEX_CONFIG_DIR="$tmp/config" \
    "$bin" --provider eval-no-such-provider --resume "$1" -p hi </dev/null 2>&1 || true
}
out="$(run 20990101-000000-aa)"
echo "ambiguous: $out"
grep -q ambiguous <<<"$out"
grep -q 20990101-000000-aaaa <<<"$out"
grep -q 20990101-000000-aaab <<<"$out"
out="$(run 20990102)"
echo "unique: $out"
! grep -qi 'no session' <<<"$out"
! grep -q ambiguous <<<"$out"
grep -q eval-no-such-provider <<<"$out"
