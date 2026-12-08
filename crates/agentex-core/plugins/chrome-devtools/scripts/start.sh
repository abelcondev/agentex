#!/bin/sh
# Starts Chrome DevTools MCP on Chrome for Testing. When Chrome for Testing
# is missing, it is installed in the background, so the server starts at
# once; chrome.sh reports the download until it is done. Usage statistics
# and CrUX lookups (which send URLs to Google) are off.
CFT_DIR="${AGENTEX_CFT_DIR:-$HOME/.cache/chrome-for-testing}"
HERE=$(cd "$(dirname "$0")" && pwd)

if ! command -v npx >/dev/null 2>&1; then
    echo "chrome-devtools needs Node.js (npx was not found in PATH). Install Node.js 20 or later." >&2
    exit 1
fi

# ls fails when any pattern matches nothing, so its output tells.
installed() {
    [ -n "$(ls -d \
        "$CFT_DIR"/chrome/mac*/chrome-mac*/"Google Chrome for Testing.app" \
        "$CFT_DIR"/chrome/linux*/chrome-linux*/chrome \
        2>/dev/null)" ]
}

mkdir -p "$CFT_DIR"
# One download at a time: the lock is a folder; one older than an hour is
# from an install that died.
if ! installed; then
    find "$CFT_DIR" -maxdepth 1 -name .installing -mmin +60 -exec rm -rf {} + 2>/dev/null
    if mkdir "$CFT_DIR/.installing" 2>/dev/null; then
        (
            npx -y @puppeteer/browsers install chrome@stable --path "$CFT_DIR" \
                >"$CFT_DIR/install.log" 2>&1
            rm -rf "$CFT_DIR/.installing"
        ) </dev/null >/dev/null 2>&1 &
    fi
fi

exec npx -y chrome-devtools-mcp@latest \
    --executablePath "$HERE/chrome.sh" \
    --isolated \
    --viewport 1440x900 \
    --no-usage-statistics \
    --no-performance-crux
