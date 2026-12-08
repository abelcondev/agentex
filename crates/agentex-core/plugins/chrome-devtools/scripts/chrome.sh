#!/bin/sh
# The browser chrome-devtools-mcp launches: the newest Chrome for Testing in
# $CFT_DIR (the @puppeteer/browsers layout), found when the browser starts,
# so a download that finished after the server started is used.
CFT_DIR="${AGENTEX_CFT_DIR:-$HOME/.cache/chrome-for-testing}"
exe=$(ls -d \
    "$CFT_DIR"/chrome/mac*/chrome-mac*/"Google Chrome for Testing.app"/Contents/MacOS/"Google Chrome for Testing" \
    "$CFT_DIR"/chrome/linux*/chrome-linux*/chrome \
    2>/dev/null | sort -V | tail -n 1)
if [ -z "$exe" ]; then
    if [ -d "$CFT_DIR/.installing" ]; then
        echo "Chrome for Testing is still downloading to $CFT_DIR; try again in a minute." >&2
    else
        echo "Chrome for Testing is not installed in $CFT_DIR; see $CFT_DIR/install.log." >&2
    fi
    exit 1
fi
exec "$exe" "$@"
