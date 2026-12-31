#!/bin/sh
# Leave workspace edits, build scripts and Cargo's compiler probes to rustc.
case " $* " in
    *" --crate-name build_script_"*|*" incremental="*) exec "$@" ;;
    *" --crate-type lib "*|*" --crate-type rlib "*) ;;
    *) exec "$@" ;;
esac
[ -z "${CARGO_PRIMARY_PACKAGE:-}" ] || exec "$@"

# Resolve from the wrapper, even when rustc runs in a dependency directory.
# The common Git directory survives removal of any linked worktree.
if common=$(git -C "${0%/*}" rev-parse --path-format=absolute --git-common-dir 2>/dev/null); then
    tools=$common/agentex-sccache
    if [ -x "$tools/sccache" ] && [ -f "$tools/sccache" ]; then
        export SCCACHE_DIR="$tools/cache" SCCACHE_SERVER_UDS="$tools/server.sock"
        exec "$tools/sccache" "$@"
    fi
fi
if command -v sccache >/dev/null 2>&1; then
    exec sccache "$@"
fi
exec "$@"
