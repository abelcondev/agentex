# UI copy and component audit

Audit of the agentex app at 0.9.0 (`1f20b34`), for
[#521](https://github.com/abelcondev/agentex/issues/521). It recommends; it
changes nothing in the UI. Each finding can be accepted or rejected by its ID.

**In short:** the app has too much explanatory text, but the most harmful
problems are different: text that says something untrue, deletes that don't say
what goes, and text or controls cut off the screen. Fix those first (P1), then
remove repeated text (P2), then align the vocabulary (P3).

## Method

- Reviewed with the [UX Writing skill](https://github.com/kinantid/skills/blob/main/skills/ux-writing/SKILL.md)
  (source commit `d4fa960a`): remove before rewriting, back every claim about
  behavior with code or the running app, one term per concept. The skill has no
  product guide for agentex, so tone follows the app's existing calm, direct copy.
- Ran a release build of `1f20b34` at 1180x780 in light mode, with a sample
  project, a scripted model and a stand-in `gh`. All screenshots show that
  sample data.
- Paths are under `crates/agentex-app/src` unless they start with `core/`
  (`crates/agentex-core/src`). Line numbers are for `1f20b34`.
- "Seen" means observed in the running app. "Code" means read in the source only.

## Coverage

| Area | Seen | Code only |
|---|---|---|
| Settings | All 12 sections, populated or in their default state | Add provider form, provider sign-in results, update download and restart, trusted project hooks, browser ready |
| Navigation, projects | Sidebar, project switcher, project menu, Delete all dialog | Empty project list, search with no results |
| Chats | New task, Project chat, worktree chat, read-only History chat, failed turn, finished turn with a hook error | Compaction, retry and rewind notices, continuation strips |
| Composer | Idle, running, pending message, unsent message, `/` list, model menu | Attachments, dictation, `@` list, context usage popover |
| Worktrees, task cards | Rows, ⋯ menu, tooltips, first delete dialog, git popover, card header | Expanded card, delete with uncommitted work, update from main, subagent rows |
| Issues | Missing `gh`, list, issue dialog | Signed out, not a GitHub repository, cached list, no results, closed list |
| Terminal, Files | Panel header, file list | Ended shell, file previews |
| Approvals | Hook trust, question | Tool permission, publish to origin, MCP server approval |
| Notifications | Empty, with entries | Sounds, macOS notifications |
| Voice | Settings only | Conversation view, listening, errors |

**Gaps.** Not checked: a microphone or spoken conversation, a real provider
sign-in, a real update, real GitHub data, VoiceOver, dark mode, other window
sizes. Accessible names were checked only by reading the code.

## P1: misleading, unreachable or destructive

### P1-1. The switch that allows local edits is off the screen

![Permissions page with the first card cut off and no switch](ui-copy-audit/permissions.png)

- **Where:** Settings › Permissions, `settings.rs:887`. Seen.
- **Now:** "Allow edits in this project's local checkout", then four sentences
  on one line that leave the card. The switch sits after them, out of view.
- **Impact:** nobody can find or use the setting at the default window size.
- **Change:** add `min_w_0()` to the text column so it wraps, and shorten it.
- **Text:** "When off, Project chat can't edit files here. Agents other than
  Codex can still write through shell commands."
- **Keep:** the shell limit. It is a real hole in the protection.

### P1-2. Permission rules promise what the app doesn't do

- **Where:** `settings.rs:141`, `:858`, `:825`. Seen and code.
- **Now:** "How much agentex may do without asking, and the rules that allow, ask
  or deny tool calls." / "Deny wins over ask, ask over allow."
- **Actual:** `core/agent.rs:2546` applies only deny rules, and only in Project
  chat while its checkout is protected. In the sample, `git push` had an Ask
  rule and ran in a worktree without asking. The README says the same.
- **Impact:** someone can add a Deny or Ask rule, trust it, and have the call run.
- **Change:** a product decision (see [Decisions](#decisions-for-the-owner)).
  If the behavior stays, remove the Allow and Ask buttons and the precedence
  sentence, and mark saved allow and ask rules as unused.
- **Text, if the behavior stays:**
  - Intro: "Deny rules apply only in Project chat while its checkout is
    protected. Everywhere else, tools run without asking, unless a hook asks."
  - Footer: "1 deny rule in this project also applies." / "{n} deny rules in this
    project also apply." The count (`saved_rule_count`) must then skip allow and ask
    rules, which it includes today.

### P1-3. The broken-rules error says the opposite of what happens

- **Where:** `main.rs:171`; the README repeats it under Permissions. Code.
- **Now:** "permission rules not loaded, so every tool call will ask: {error}"
- **Actual:** nothing asks. The fallback is an Ask list, which is never applied
  (P1-2), and the deny rules are lost.
- **Text:** "Couldn't read your permission rules, so your deny rules are off. Fix
  the config file, then start a new chat. {error}"

### P1-4. Deleting or resetting a provider also deletes its key, with no warning

- **Where:** Settings › Model settings, trash icon, `providers.rs:653` and `:885`;
  `core/config.rs:734`. Code.
- **Now:** a tooltip, "Delete" or "Reset to built-in". One click does it.
- **Impact:** the API key leaves the Keychain and must be found or issued again.
- **Change:** use the app's existing confirm dialog.
- **Text:**
  - "Delete {name}?" / "This removes the provider and any API key saved in the
    Keychain. This can't be undone." / **Delete provider**
  - "Reset {name}?" / "This restores its built-in settings and removes any API key
    saved in the Keychain. This can't be undone." / **Reset provider**

### P1-5. "Delete all tasks" doesn't say what it includes

![Dialog that says 5 tasks while the sidebar shows 3 worktrees, 1 History chat and Project chat](ui-copy-audit/delete-all.png)

- **Where:** project menu, `sidebar.rs:1003`. Seen.
- **Now:** "This deletes 5 tasks in this folder, the open one and any still working
  included. The folder and its files stay. This can't be undone."
- **Actual:** the 5 are Project chat, 3 worktree chats and 1 History chat. The
  worktrees and branches stay on disk but lose their sidebar rows.
- **Impact:** people lose their history, and leftover worktrees become hard to find.
- **Text:** "Delete all chats in {name}?" / "This deletes {n} chats: Project chat,
  worktree chats and History. Working agents stop. Worktrees and files stay on
  disk but leave the sidebar. This can't be undone." / **Delete {n} chats**

### P1-6. History chats are deleted on one click

- **Where:** History row ⋯ menu, `sidebar.rs:2060`; also a chat with no worktree,
  `sidebar.rs:2177`. Seen: the chat disappeared with no dialog and no undo.
- **Impact:** a chat is lost to one wrong click, beside a tooltip that covers the
  menu (P2-1). Worktree rows do confirm, so the difference is surprising.
- **Text:** "Delete this chat?" / "This deletes {title}. This can't be undone." /
  **Delete chat**. The menu item becomes "Delete…".

### P1-7. A warning marks finished work as failed

![A finished reply whose sidebar row shows a red cross](ui-copy-audit/finished-marked-failed.png)

- **Where:** `transcript.rs:283`, `attention.rs:564`. Seen.
- **Now:** "Blocked: the last turn failed", with a red cross, on a task whose agent
  finished and replied. A project hook could not run; the command still ran.
- **Actual:** any error event during a turn marks the whole turn as failed.
- **Impact:** the sidebar and the bell send people to fix work that is done, and
  hide "PR ready to merge".
- **Change:** stop ignored hook errors, and similar warnings, from marking the turn as
  failed. Keep the failed state for everything else, including project checks that
  still fail after the last round: that turn ends normally but needs the user
  (`core/agent.rs:2287`).
- **Text:** ignored hook error: "{event} hook `{command}` failed and was ignored.
  {error}". Real failure: "Failed: the last turn ended with an error".
- **Keep:** the event name, and separate text for a hook with `on_error = "deny"`,
  which does block the call.

### P1-8. The trust card can hide part of what it asks to trust

![Hook trust card](ui-copy-audit/hook-trust.png)

- **Where:** `cards.rs:385`, `:392`, `:67`. Short list seen; long list in code.
- **Now:** only the first 12 lines show, then a count of the rest. "Don't trust /
  Leave them off" doesn't say for how long: it lasts for this chat only
  (`core/agent.rs`, `review_hooks`).
- **Impact:** someone can approve commands they never saw.
- **Change:** show every command in a scrolling block. Never truncate here.
- **Text:** "Trust this project's hooks?" / "These commands come from the project's
  `.agentex/config.toml`:" / **Trust hooks**, "Run them in this project" /
  **Keep hooks off**, "For this chat only"

### P1-9. Recovery steps are cut off

![MCP servers page with an error cut at the card's edge](ui-copy-audit/mcp-clipped.png)

- **Where:** seen in the Codex row in MCP servers (`settings.rs:995`), the MCP
  server status (`settings.rs:1117`) and the missing `gh` message in Issues
  (`issues.rs:1343`). The Settings result line beside the title is also a single
  truncated line (`settings.rs:2140`, code).
- **Impact:** the end of the message is the part that says how to recover. In
  Issues, "then sign in with `gh auth login`" is lost.
- **Change:** let error text wrap (`min_w_0()`), and put a failed MCP server's error
  on its own line under the command. Keep the full text.
- **Text:** `issues.rs:27`: "Install the GitHub CLI with `brew install gh`. Then run
  `gh auth login` in Terminal."

### P1-10. Directions to places that don't exist

| Where | Now | Replace with |
|---|---|---|
| `providers.rs:638` | "Saved {name}. The main agent stays on {default}; change it in Settings › Agents." (no such section) | "Saved {name}. New chats still use {default}. Switch in a chat's model menu." |
| `core/claude_code.rs:61`, `core/codex.rs:58`, `core/antigravity.rs:55` | "Sign in to Codex in Settings › Providers, or run `codex login`." (labelled "Model settings") | "Sign in to Codex in Settings › Model settings, or run `codex login`." Same for the others. |
| `voice.rs:377` | "This chat is only read: restore it to talk to it." (nothing restores a chat) | "This chat is read only. Open Project chat to talk." |
| `settings.rs:1545` | "The bell at the top right lists these tasks either way." (it is at the bottom right) | "The bell lists these tasks even when sounds are off." |
| `providers.rs:390` | "Opened Terminal with `{command}`; press refresh when it is done." (the button is "Check again") | "Finish `{command}` in Terminal, then select Check again." |

![Notifications settings, with the bell at the bottom right](ui-copy-audit/notifications.png)

### P1-11. Deleting a worktree can remove `.env.local` without saying so

- **Where:** worktree row ⋯ › Delete…, `task_worktree.rs:846`, `:864`, and
  `core/worktree.rs:625`. First dialog seen; the rest in code.
- **Now:** "Removes the worktree {name} and deletes its chat.", plus, when they apply,
  "Its agent is stopped first." and "Its older chat stays in History, read-only."
- **Actual:** the app checks the worktree after that dialog. A second one, which names
  the branch and "Files git ignores there (such as .env.local) are deleted with it",
  opens only when there are uncommitted changes or commits on no branch. Ignored files
  don't count, so with a clean tree they are deleted and nobody was told.
- **Impact:** local secrets and settings can be lost, with no copy in Git.
- **Text for the first dialog:** "Delete this worktree?" / "This deletes {name}, its chat
  and files Git ignores, such as .env.local. A merged task branch is deleted too. You'll
  be asked again before uncommitted work is lost." / **Delete worktree**
- **Keep:** the lines about the working agent and older chats, after the new text; the
  second dialog, its consequences and **Discard and delete**.

## P2: gets in the way

### P2-1. Row tooltips cover the row's own menu

![A tooltip covering the first item of a worktree menu](ui-copy-audit/menu-tooltip.png)

- **Where:** worktree, History and project rows, `sidebar.rs:1866`, `:1958`, `:2070`.
  Seen in all three. In History it covers the only item, Delete.
- **Change:** hide the row tooltip while its menu is open. Remove the line that
  only repeats the project path when the row already names the project.

### P2-2. The ⋯ buttons have no name

- **Where:** `sidebar.rs:1860`, `:2013`, `:2106`; `subagents.rs:834`. Code.
- **Impact:** no tooltip, and probably nothing useful for a screen reader.
- **Text:** "More actions for {name}", as tooltip and accessible name.

### P2-3. Decision cards explain keys instead of the choice

- **Where:** `cards.rs:441`, `:626`, `:76`, `:96`. Question and trust cards seen.
- **Now:** "Use Tab / arrow keys or a number to choose, then press Enter to confirm",
  plus "Confirm". But a click or a number acts at once, with no Enter.
- **Impact:** pressing 1 to look at an option approves it.
- **Change:** remove the hint and "Confirm" from permission cards; the numbered rows
  are the buttons. Keep the button on multiple-choice questions.
- **Text:** "Allow" and "Deny" with no description. For questions, "Submit" →
  **Send answers**, "Continue" → **Next question**, "Dismiss" → **Skip questions**.
- **Keep:** the full command, the file that a saved rule goes to, focus order.

### P2-4. Composer placeholders ask for the wrong thing

![New task draft saying "New worktree" twice and "new branch"](ui-copy-audit/draft.png)

- **Where:** `composer.rs:648`, `:656`. Seen.

| State | Now | Replace with |
|---|---|---|
| New worktree task | "Ask agentex anything, / for commands" | "Describe the task. Its branch is named after it." |
| Protected Project chat | "Ask for follow-up changes" (it can't change files) | "Ask, plan, or hand work to a worktree" |
| Worktree chat | "Ask for follow-up changes" | No change |

### P2-5. The same fact appears up to four times

| Screen | Repeated | Keep |
|---|---|---|
| New task | "New worktree" row, "new branch" chip, "New worktree" label | The row and the branch menu. Remove the right-hand label (`composer_stack.rs:307`). |
| Worktree chat | Branch in the row, header and composer, plus a "Worktree" label | Header and composer. The header button is the only way into the git popover and shows the uncommitted changes dot, so it stays. The row shows the task name instead (P2-14). Remove the "Worktree" label. |
| Project chat | "Protected checkout" and three tooltips with different words (`composer_stack.rs:318`, `task_worktree.rs:323`, `sidebar.rs:1869`) | One label, "Protected checkout", and one tooltip: "Project chat can't edit files here. Use a worktree for code changes." |
| Settings scope | "Applying settings for [All projects]", then the heading "All projects" (`settings.rs:693`, `:866`) | The menu. Replace the second heading with "Rules" or "Hooks" and keep the file link. |

For Codex, keep "Protected · Codex read-only": it is a different limit.

### P2-6. The git popover describes itself

![Git popover header](ui-copy-audit/git-popover.png)

- **Where:** `main.rs:2295`, `:2393`, `:2425`. Seen.
- **Remove:** "Read only — no branches or worktrees will be changed" (it offers no
  action that could), the "Current branch" section (the list marks "this task"), and
  the "worktree" badge on every row under "Worktrees".
- **Rewrite:** the title to "Branches and worktrees"; "Reveal in Finder" to "Open
  folder", which is what it does; the main folder's badge to "local checkout".

### P2-7. Settings intros that repeat the page

An intro should stay only when it says something the controls don't. All in
`settings.rs:135`, seen.

| Section | Now | Recommendation |
|---|---|---|
| About | "The version you run, and updates from agentex's GitHub releases." | Remove. Version and update controls are right below. |
| Appearance | "How agentex looks." | Remove. |
| Plugins | "Plugins bundle skills, commands, hooks and MCP servers. Changes apply to new sessions." | "Changes apply to new chats." Keep the definition only in the empty state. |
| MCP servers | "Model Context Protocol servers whose tools the agent can use." | "Servers that give agents more tools." |
| Skills | "Instructions the agent loads when a task calls for them." | Keep. Remove the "Available" heading (`:1232`). |
| Hooks | "Commands that run on agent events, such as before a tool call." | Keep. |
| Memory | "Facts the agent saves about this project and loads into every session." | Keep, with "every new chat". Shorten the helper under "Use memory" (`:1393`) to what the intro doesn't say: "Changes apply to new chats." |
| Notifications | "Sounds for tasks that finish, fail or need your approval while you look elsewhere." | Remove. Each row says when it plays. |
| Browser | "A real browser for every agent, through ego lite: to test web apps and read pages that need one." | "Lets agents test web apps and read pages with ego lite." |
| Permissions | See P1-2 | See P1-2 |
| Voice | See P2-9 | See P2-9 |

### P2-8. Model settings leaves states unexplained

![Model settings with colored dots, In use, Default and a check mark](ui-copy-audit/model-settings.png)

- **Where:** `providers.rs`. Seen, except where noted.
- **"In use"** (`providers.rs:782`, `:919`) means the default for new chats, not the open chat's
  provider. Replace with "Default" in the list and remove it from the detail.
- **Status dots** carry meaning by color alone. Add text: "Ready", "Needs an API
  key", "Not signed in".
- **"Default" chip and check mark** on a model (`:1157`) say the same thing. Keep the chip.
- **"Fetch models"** (`:1235`) → **Find models**. Helper (`:1275`), now 32 words: "Turn
  on the models you want in the model menu. Select one to make it the default."
- **Name helper** (`:941`): "Saving under a name other than 'demo' adds a new
  provider." → "A new name saves a copy as another provider."
- **Errors** (`:423`, `:596`, `:599`): "Enter a base URL first." / "Enter a provider
  name." / "Turn on at least one model."
- **Unsaved edits** are dropped when another provider is selected (code). Ask first:
  "Discard your changes to {name}?" / **Discard changes** / **Keep editing**

### P2-9. Voice mixes languages and buries its warning

![Voice settings with a Spanish menu value and a dense last paragraph](ui-copy-audit/voice.png)

- **Where:** `settings.rs:1654` to `:1793`. Seen.
- **Language menu** (`:1682`): "Automático", "Español", "Inglés" in an English screen
  → "Automatic", "Spanish", "English".
- **Voices:** titles "Lola" and "Alba" → "Spanish voice", "English voice". Keep the
  names in the credit line, which the licenses need.
- **Three "Download" buttons:** add accessible names, such as "Download Spanish voice".
- **"Silence that sends"** (`:1755`) → "Pause before sending" / "How long to wait after
  you stop talking."
- **Intro:** "Speech is recognized and spoken on this Mac. Your audio never leaves it."
- **Last paragraph** (`:1793`): split it. The warning goes first, on its own: "A
  conversation hears and sends everyone near the microphone. Pause it to talk to
  someone else." Shortcuts go in the button tooltips; keep the Voice Isolation tip.
- **Microphone with no model** opens Settings with no reason (`voice.rs:446`, code).
  Show there: "Download speech recognition to dictate." For a
  conversation, name exactly what is missing. Automatic needs both voices, and no voice
  is needed when "Read replies aloud" is off: "Download these to talk: {models}."

### P2-10. "Stopped" describes tasks nobody stopped

- **Where:** `sidebar.rs:1956`, `project_activity.rs:108`. Seen on idle tasks and on a
  new draft.
- **Text:** "Idle". For a draft, "Not started". Keep "Stopped" for work the user stopped.

### P2-11. Provider errors are raw

- **Where:** `core/provider/mod.rs:234`. Seen.
- **Now:** `HTTP 401 Unauthorized: {"error":{"message":"key not accepted"}}`
- **Text for 401:** "{provider} rejected the API key. Update it in Settings › Model
  settings." Keep the raw response below it for support.

### P2-12. Issue actions differ by chat, and don't say how

- **Where:** `issues.rs:1494`, `:687`, `:689`. Seen in a worktree chat.
- **Now:** "Work on this" fills the open chat's composer. In Project chat the same
  place says "Work on it in a worktree" or "Open its worktree". In the sample, an
  issue that has its own worktree still offered "Work on this" in another chat.
- **Text:** **Add to this chat**, **Start in a worktree**, **Open worktree**. When the
  issue has a worktree, offer **Open worktree** first in every chat.
- **`issues.rs:536`:** "gh failed without saying why." → "Couldn't load issues, and `gh`
  gave no reason. Refresh to try again."
- **`issues.rs:1326`:** "Showing cached issues ({n}m old). {error}" → "Showing issues from
  {n} min ago. {error}" Keep the error: it often holds the recovery step.

### P2-13. Settings that can't work look usable

- **About** (`settings.rs:2063`): "Only agentex.app checks by itself; this copy isn't
  one." beside a live switch. Disable the switch: "Automatic checks work only in
  the installed app."
- **Browser** (`:1501`): the switch is disabled with no reason beside it. Add "Set up
  ego lite first." Rewrite the limit: "Codex can't use the browser in a protected
  Project chat."

### P2-14. Renaming a worktree task doesn't change its row

- **Where:** `sidebar.rs:1922`. Code. The row shows the branch; the new name shows only
  in the header and tooltip, so Rename looks broken.
- **Change:** show the name in the row and leave the branch to the header and
  composer, and to the row's tooltip for chats that aren't open.

## P3: consistency and polish

| ID | Where | Now | Replace with |
|---|---|---|---|
| P3-1 | `sidebar.rs:1636` | "From History: read only. Continue in Project chat." + "Project chat" | "This chat is read only." + **Open Project chat** |
| P3-2 | `sidebar.rs:1794` | "Remove from list" | "Remove project from list" |
| P3-3 | `sidebar.rs:1559`, `main.rs:2077` | "Open folder" opens a dialog titled "Open project" | "Open project" in both |
| P3-4 | `settings.rs:1426`, `main.rs:2535` | "Show folder", "Open in Finder" | "Show in Finder" when it selects the item, "Open folder" when it opens it |
| P3-5 | `settings.rs:1527` | "Needs your approval" / "A permission or question waits for you." | "Needs you" / "An approval or question is waiting." |
| P3-6 | `settings.rs:1522`, `:1532` | "A turn ended while you looked at another task or app." / "A turn ended with an error." | "An agent finished while you were elsewhere." / "An agent stopped on an error." |
| P3-7 | `settings.rs:1337` | "1 project hook isn't trusted yet — see This project" | "1 project hook isn't trusted yet. Review it" |
| P3-8 | `settings.rs:1099` | "starting", "not started" | "Starting…", "Not started" |
| P3-9 | `core/slash.rs:35`, `popup.rs:467` | "Show this slash command help." / "Commands and capabilities · Use @ to add context" | "List the commands." / "Type @ to add files" |
| P3-10 | `queue.rs:131`, `:162` | "Pending 1", "Unsent"; the label sits lower than the message | "Queued", "Not sent"; align the baselines |
| P3-11 | Settings, MCP servers | Backticks shown as characters | Render as code, as the transcript does |
| P3-12 | Sidebar | "History" stays with an arrow and nothing inside after its last chat goes | Hide the header when it is empty |

## Recurring causes

1. **Flex text without `min_w_0()`** hides controls and recovery steps (P1-1, P1-9).
   One shared "title, helper, control" row would fix them together.
2. **Explaining the implementation**, not the choice (P1-2, P2-3, P2-6, P2-8).
3. **The same status in several vocabularies** (P2-5, P2-10, the table below).
4. **Deletes that don't share a dialog** (P1-4, P1-5, P1-6) or say too little (P1-11). `open_confirm_danger`
   already exists in `style.rs:604`.
5. **Directions written as free text**, which break when a section is renamed (P1-10).
   Build them from the section's own label.

## Terminology

| Concept | Terms today | Use |
|---|---|---|
| A thread of messages | chat, conversation, session, task | **chat**. Keep "conversation" for voice only. Retire "session" in the app. |
| Work handed to an agent | task, worktree, chat | **task** for the work, **worktree** for its folder |
| The protected chat | Project chat, local chat, main agent | **Project chat** |
| The project's main folder | local checkout, main checkout, this checkout, folder | **local checkout** |
| Waiting on an answer | Has a question, Asks a question, Asks you a question | **Has a question** |
| Pull request can merge | PR ready to merge, Ready to merge, PR #52 ready to merge | **PR ready to merge** |
| Work that hit a problem | Blocked, Failed, Checks fail | **Failed** for a turn, **Checks failed** for a pull request, **Conflicts with main** |
| AI service | provider, model settings, engine | **provider** |

`attention.rs:58`, `worktrees_card.rs:66` and `project_activity.rs:108` each define
their own status labels. One shared function would keep them aligned.

## Keep as it is

- Worktree delete, second dialog: branch, unpushed commits, ignored files, and
  **Discard and delete**.
- Publish approval that names `origin`, and MCP approval that shows the whole command.
- "At launch and every few hours; nothing installs until you restart."
- Where API keys are kept: "Kept in the macOS Keychain."
- `gh auth login` and `brew install gh` recovery steps, once they are visible.
- "Changes apply to new …" in Plugins, and its confirmation after a change.
- First-use steps in the empty states of Plugins, Skills and MCP servers.
- Notifications when empty: "You're all caught up" / "Tasks that finish or need you
  show up here."
- Tooltips on icon-only buttons. They are also the visible name of the control.

## Decisions for the owner

1. **Permission rules (P1-2):** should Deny and Ask apply in worktrees? The audit
   recommends enforcing Deny everywhere, since people add it as a safety limit, and
   removing Allow and Ask. The alternative is only to correct the text.
2. **"Allow for session" and "Always allow in this project"** (`cards.rs:81`) look
   unreachable now that Full access is the only mode. If so, remove them. Confirm for
   every engine first.
3. **`/new`** (`core/slash.rs:58`) says "/resume opens it again". In Project chat the
   old chat goes to History, which is read only. Confirm what `/resume` does there
   before rewriting it.

## Suggested order

1. Truth and safety: P1-2, P1-3, P1-4, P1-5, P1-6, P1-8, P1-11.
2. Visibility and status: P1-1, P1-7, P1-9, P1-10, P2-1, P2-2.
3. Removal in Settings: P2-7, P2-8, P2-9, P2-13.
4. Chat, composer and issues: P2-3, P2-4, P2-5, P2-6, P2-10 to P2-12, P2-14.
5. Terminology and P3 in one pass, so a term changes everywhere at once.
