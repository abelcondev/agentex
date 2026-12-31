#!/bin/sh
# Leave workspace edits, build scripts and Cargo's compiler probes to rustc.
case " $* " in
    *" --crate-name build_script_"*|*" incremental="*) exec "$@" ;;
    *" --crate-type lib "*|*" --crate-type rlib "*) ;;
    *) exec "$@" ;;
esac
if [ -z "${CARGO_PRIMARY_PACKAGE:-}" ] && command -v sccache >/dev/null 2>&1; then
    exec sccache "$@"
fi
exec "$@"
