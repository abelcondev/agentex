#!/usr/bin/env bash
# Drops the date-stamp skip (and its comment) from format_segment.
set -euo pipefail
f=crates/agentex-core/src/model_name.rs
perl -0pi -e 's{\n[ \t]*// A date stamp[^\n]*\n[ \t]*if part\.len\(\) > 4[^\n]*\n[ \t]*continue;\n[ \t]*\}}{}' "$f"
! grep -q 'part.len() > 4' "$f"
