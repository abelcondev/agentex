#!/usr/bin/env bash
# Minutes are divided by 6 instead of 60.
set -euo pipefail
f=crates/agentex-core/src/session.rs
perl -pi -e 's{"\{\}m ago", secs / 60\)}{"{}m ago", secs / 6)}' "$f"
grep -q 'secs / 6)' "$f"
