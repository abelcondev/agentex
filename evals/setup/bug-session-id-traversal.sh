#!/usr/bin/env bash
# path_for stops rejecting ids with separators or a leading dot.
set -euo pipefail
f=crates/agentex-core/src/session.rs
perl -pi -e 's{if id\.is_empty\(\) \|\| id\.contains\(.*\) \|\| id\.starts_with\(.\..\) \{}{if id.is_empty() \{}' "$f"
grep -q '    if id.is_empty() {$' "$f"
