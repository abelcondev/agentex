---
name: verify-web-ui
description: Use when a change to a web UI should be checked in a real browser, or when asked to open, inspect, click through, screenshot or debug a web page or local dev server with the chrome-devtools MCP tools.
---

# Verify a web UI with Chrome DevTools

The `mcp__plugin_chrome-devtools_chrome-devtools__*` tools drive Chrome for Testing in a fresh profile (no logins, no extensions) at 1440x900.

1. Make sure the app is running (start the dev server in the background if needed) and open its URL with `new_page` or `navigate_page`.
2. Read the page with `take_snapshot`: it lists the elements with the `uid`s that `click`, `fill` and `hover` take. Prefer it to screenshots for finding and checking things; it costs far fewer tokens.
3. Act like a user: click, fill forms, wait for the text you expect (`wait_for`), then snapshot again to check the result.
4. Take a screenshot only to judge how something looks (layout, colors, spacing) or to show the user. Use `emulate`/`resize_page` for other viewports when it matters.
5. Check for errors: `list_console_messages` for exceptions and warnings, `list_network_requests` for failed or slow requests.
6. Report what you checked and what you saw, with the evidence (console errors, failed requests, screenshot paths). Say plainly what you could not verify.

Right after the plugin is turned on, Chrome for Testing may still be downloading to `~/.cache/chrome-for-testing` (the folder `.installing` is there meanwhile): the first browser call then fails, often with "Target closed". Wait a minute and retry; `install.log` in that folder says what went wrong if it keeps failing. If the server says Node.js is missing, tell the user: the plugin needs Node.js 20 or later.
