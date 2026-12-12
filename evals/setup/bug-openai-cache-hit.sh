#!/usr/bin/env bash
# OpenAI-compatible usage stops taking the cached tokens out of the prompt
# tokens, so cache reads are counted twice (and the comment saying so goes).
set -euo pipefail
f=crates/agentex-core/src/provider/openai.rs
perl -0pi -e 's{\n\s*// prompt_tokens counts the cached part too; Usage keeps them\n\s*// apart, as Anthropic reports them\.}{}' "$f"
perl -pi -e 's{out\.usage\.input_tokens = prompt - cached;}{out.usage.input_tokens = prompt;}' "$f"
grep -q 'out.usage.input_tokens = prompt;' "$f"
! grep -q 'Usage keeps them' "$f"
