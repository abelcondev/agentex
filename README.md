# agentex

A minimalist coding agent written in Rust, inspired by ZCode: just the coding
agent, without the browser, emulator, document or presentation plugins.

## Structure

| Crate | What it does |
|---|---|
| `crates/agentex-core` | Agent loop, providers (Anthropic Messages and OpenAI-compatible Chat Completions, both streaming), tools and permissions. No UI. |
| `crates/agentex-cli` | `agentex` binary: terminal REPL for using and testing the core. |
| `crates/agentex-app` | `agentex-app` binary: desktop interface built with GPUI ([gpui-kit](https://github.com/longbridge/gpui-kit)). |

### Tools

`bash` (with `bash_output`/`kill_shell` for background commands), `read`,
`write`, `edit`, `glob`, `grep`, `todo_write`, `web_fetch`,
[`web_search`](#web-search), `ask_user_question`, [`skill`](#skills), `agent` and
`send_message` ([subagents](#subagents)), the [session tools](#session-tools),
plus the tools of any configured
[MCP servers](#mcp-servers-optional). `glob` and
`grep` respect `.gitignore`. `edit` and `write` require the file to have been
read first.

`ask_user_question` (ZCode's AskUserQuestion) lets the model ask 1-4
multiple-choice questions; the answers go back as the tool result. It never
needs permission and works in every mode, plan mode included. The app shows a
card docked on the composer, one question at a time as ZCode does: numbered
options (click, or a digit; a single-choice pick moves on to the next
question), a last row to type your own answer, and Dismiss (Esc) to skip. The
CLI lists numbered options: type a number (comma-separated for a multi-choice
question) or your own answer; an empty line skips the question and end of
input skips the rest. Skipped questions are reported to the model as
unanswered, not as a refusal.

### Subagents

`agent` runs a subagent: a nested agent loop with its own context, the same
mode and permissions, which returns only its final report to the parent.
Several `agent` calls in one response run at the same time. Launching one
never asks; the subagent's own calls follow the usual permission rules, and
their prompts say which subagent is asking. Cancelling the turn cancels its
foreground subagents.

As in ZCode, `subagent_type` picks the kind of agent:

- `general-purpose` (the default): every tool but `agent`, `send_message`,
  `ask_user_question`, the plan mode tools and the session tools, and the
  main system prompt;
- `Explore`: a read-only search agent (`bash`, `read`, `glob`, `grep`,
  `web_fetch`, `web_search`, `todo_write`) with a prompt of its own and no
  AGENTS.md;
- custom agents: Markdown files in `~/.config/agentex/agents/` (yours) or
  `.agentex/agents/` in the working directory (the project's, which win over
  yours; both win over a built-in of the same name). The body is the system
  prompt, followed by the environment and the project's AGENTS.md:

  ```markdown
  ---
  name: reviewer
  description: Reviews a diff for bugs. Use after making changes.
  model: deepseek/deepseek-chat   # or a model of the current provider; default: inherit
  effort: low                     # reasoning effort, see /effort
  tools: Read, Grep, Bash         # default: all; also a YAML list
  disallowedTools: WebFetch
  color: purple
  maxTurns: 20
  ---
  You review code changes...
  ```

  Tool names match agentex's or ZCode's (`Read` = `read`, `WebFetch` =
  `web_fetch`); `Bash(git diff:*)` names `bash`, `mcp__github__*` the tools
  of one MCP server and `mcp` all of them. A file that can't be loaded is
  reported when the session starts; values a field doesn't take are ignored.

  The other fields, as in ZCode:

  - `color`: red, blue, green, yellow, purple, orange, pink or cyan, for the
    `agent` call in the app and the CLI (general-purpose is blue, Explore
    cyan).
  - `permissionMode`: `acceptEdits`, `plan`, or `bypassPermissions`
    (`dontAsk` is the same). Bypass doesn't apply while you are in Ask mode.
    As in ZCode, a declared mode applies even in plan mode; agents that
    declare none inherit the session's mode, plan included. Only your own
    agents can set it: a project's agent can't give itself permissions.
  - `maxTurns`: the most model requests a run makes; an agent stopped by it
    returns what it has, marked as partial.
  - `skills`: the only skills it may load (the others aren't listed to it).
  - `mcpServers`: the only MCP servers whose tools it gets; launching it
    fails while one of them isn't running.
  - `background: true`: it always runs in the background.
  - `injectAgentsMd: false`: leave the project's AGENTS.md out of its
    prompt.

  - `memory: user|project|local`: its own persistent memory (see
    [Memory](#memory)), in `~/.local/share/agentex/agent-memory/<name>/`,
    `.agentex/agent-memory/<name>/` or `.agentex/agent-memory-local/<name>/`.
    Its `MEMORY.md` goes into its prompt, and it gets write and edit even if
    `tools` leaves them out (not if `disallowedTools` names them).

The `agent` tool's description lists the types with their tools, so the model
picks one. With `run_in_background: true` the call returns at once with the
agent's id, and the agent works on while the conversation goes on; when it
stops, a `<task-notification>` with its report reaches the model: with the
next tool results if a turn is running, otherwise in a turn of its own (the
CLI shows it at its prompt; `-p` waits for background agents before
exiting). Its permission prompts still reach you. `/new` and closing the
session stop background agents.

With `isolation: "worktree"` (either engine) the agent works in a git worktree
of its own, on a new branch `agent-<description>` from the session's current
HEAD (committed work only), next to the project like a task's worktree, so
agents editing in parallel don't collide. It is not a task: no task rules,
keep-current or definition of done. When it stops having changed nothing, its
worktree and branch are removed. Otherwise both are kept and its result (or
notification) gives the path and branch; the Tasks panel shows the branch.
Removing a clean worktree also deletes the files git ignores in it (build
output). Its file edits outside the worktree are refused (memory files aside;
Claude Code in bypass mode doesn't ask, so it isn't checked), and its commands
run in the worktree. Its changes stay out of the session's working tree, so
the session's project checks neither run for them nor wait for the agent; the main agent reviews the
branch and merges or cherry-picks it, and the checks then run on that change
as on any other. Remove the worktree with `git worktree remove <path>` when
done. Continuing an agent whose worktree was removed makes it again from
the same commit; if its name was taken meanwhile, it gets a new one (a Claude
Code agent, which resumes only in its old folder, says so and stops instead).
Outside a git repository the call fails and says so.

#### A model and effort per agent

`[agents."<type>"]` in the config file sets the model and effort of a
subagent type, over what its agent file says; either may be left out. Keys
are type names: the built-ins, your and the project's agents, and plugin
agents (`<plugin>:<agent>`). `model` is a provider (its configured model),
`provider/model`, or a model of the session's provider:

```toml
[agents.general-purpose]          # the implementer
model = "deepseek/deepseek-v4-pro"
effort = "high"

[agents.reviewer]                 # the reviewer /review runs
model = "claude-code/opus"

[agents.Explore]
model = "deepseek/deepseek-flash"
effort = "low"
```

In the app, Settings › Agents sets them: the orchestrator (the provider,
model and effort new sessions start on), the explorer (`Explore`), the
implementer (`general-purpose`), then the
custom and plugin agents of the project, each with a model (or Inherit) and
an effort.

Unset, a subagent runs on the model its agent file names, else on the
session's. A Claude alias (`opus`, `sonnet`, `haiku`) or model id in an
agent file, on a provider that can't take it, runs on the session's model
instead: plugins written for Claude Code name them. A subagent on
`claude-code` runs on a `claude` process of its own, with its agent file's
prompt added to Claude Code's and its tools narrowed to the ones both have.

#### The orchestrator is a partner

The main agent (with any provider, Claude Code included) is told to work as
the user's engineering partner, not only an executor: it delivers what was
asked at the intended scope, says in one sentence when it sees a problem or a
better way and carries on (it stops for your answer only when the difference
is material), lays out real trade-offs and recommends one, and keeps you
posted only on findings and changes of direction. It does the work itself by
default and delegates only large, independent, parallel work or searches that
would bloat its context, never to check its own work.
Subagents don't get this: they report to the main
agent. It is part of the session context (and of Claude Code's system
prompt), not a setting. How well a model follows it varies: Claude does;
DeepSeek often goes straight to the change.

Every `agent` result carries the agent's id. `send_message` (`to`,
`message`) continues an agent that stopped, with its context, in the
background (a notification follows), or adds a message to a running
background agent's work at its next step.

#### /review

Review runs when you ask for it, not when the model decides: `reviewer` is
not one of the types the model picks. `/review [what to focus on]` starts one
read-only reviewer (Explore's tools) in the background on everything that
differs from the base branch (origin's default branch, else `main` or
`master`): the branch's commits, the uncommitted changes and new untracked
files. Its findings, ranked by severity with file and line, reach the main
agent as a notification, which relays them. It runs the same with Claude
Code sessions.

A `REVIEW.md` guides it, read from the base branch (`git show
<base>:REVIEW.md`), never from the working tree, so a change can't rewrite
the rules it is reviewed by. For the same reason a project's own reviewer
comes from the base branch's `.agentex/agents/reviewer.md`, else yours
(`~/.config/agentex/agents/` with `name: reviewer`) replaces the built-in
one; either way it stays read-only (write and edit are taken away).
`[agents.reviewer]` sets its model. Attached images are not passed on, and a
skill named `review` is not run by `/review` (load it with `/skill review`).

### Session tools

As in ZCode, the main agent can orchestrate the other sessions of its
workspace (the folder it runs in):

- `list_sessions` (`query` filters by title), `read_session` (`view`
  `summary` or `messages`; each message has an id like `m3`);
- `create_session` (`prompt`, optional `model`) and `send_to_session`
  (`sessionId`, `prompt`) start work in another session, and return an
  operation that `wait_sessions` (`operations`, `mode` `any` or `all`,
  `timeoutMs`, 30s by default) waits for;
- `fork_session` copies a session up to a message (an assistant reply that
  calls no tool) into a new one, without sending anything;
- `interrupt_session` stops the run `list_sessions` or `wait_sessions` reported
  (`expectedExecutionId`); `rename_session` sets a title.

Listing, reading and waiting never ask; the others follow the permission
rules like `bash` (they ask by default, and plan mode refuses them). A session
the agent creates or sends to runs in the background of the same process,
with its own mode (a new one gets the caller's) and its own permissions: its
permission prompts and questions come up in the calling session, saying
which session asks, and `wait_sessions` reports `needs_attention` meanwhile.
An agent can't send to or interrupt its own session. Subagents and the
sessions being controlled don't get these tools; the controlled sessions stop
with the session that started them.

### Web search

`web_search` (ZCode's WebSearch) takes a query and optional
`allowed_domains` or `blocked_domains`, and returns result links (with a
summary or snippets) for the model to cite. It is read-only: it never asks
and runs in plan mode, but deny and ask rules match its query, as in
`web_search(secret*)`. It needs a backend, else the tool is not offered:

- **Native**, as ZCode does: one internal request to the Anthropic API with
  its server-side `web_search` tool, run by the session's model (up to 8
  searches per call; the tokens count towards the session). On by default for
  `api.anthropic.com`; set `web_search = true` on a provider whose
  Anthropic-compatible endpoint supports it, or `false` to turn it off.
- **A search API** otherwise: Brave or Tavily, picked automatically when
  `BRAVE_API_KEY` or `TAVILY_API_KEY` is set, or configured:

  ```toml
  [web_search]
  backend = "searxng"                 # brave | tavily | searxng
  base_url = "http://localhost:8888"  # required for searxng (JSON format on)
  # api_key_env = ["MY_BRAVE_KEY"]    # default: BRAVE_API_KEY / TAVILY_API_KEY
  ```

### Permission modes

| Mode | Edits | Bash |
|---|---|---|
| Ask (default) | asks | asks |
| Accept edits | automatic | asks |
| Plan | refused (read-only) | refused |
| Bypass | automatic | automatic |

A prompt can also allow the tool for the rest of the session, or always
allow matching calls in this project (which saves a rule, see
[Permission rules](#permission-rules)).

In the CLI, an empty line at a prompt allows the call; end of input (stdin
closed or redirected, Ctrl+D) denies it, so a script running `agentex -p …`
without a terminal never runs edits or commands unasked. Pass `--mode edits`
or `--mode bypass` to run unattended on purpose.

## Usage

```sh
export DEEPSEEK_API_KEY=...       # DeepSeek, or
export ZAI_API_KEY=...            # Z.ai (GLM), or
export ANTHROPIC_API_KEY=...      # Anthropic (Claude)

cargo run -p agentex-cli -- --mode edits          # REPL in the current directory
cargo run -p agentex-cli -- --provider deepseek --model deepseek-flash
cargo run -p agentex-cli -- -p "explain src/main.rs"
cargo run -p agentex-app -- /path/to/project      # desktop app
```

The provider is chosen in this order: `--provider` / `AGENTEX_PROVIDER`,
`default` in the config file, then `deepseek` when `DEEPSEEK_API_KEY` is set,
else `claude-code`. `--model` / `AGENTEX_MODEL` overrides
the model.

Any provider with an OpenAI-compatible (`api = "openai"`) or
Anthropic-compatible (`api = "anthropic"`) API works: add it in the app or in
the config file as shown below.

In the app, Settings › Model settings lists the providers on the left (a
green dot when it has a key or is signed in, orange when it needs one) and
the chosen one on the right: its base URL and key, or for Claude Code its
login, and its **model list**, filled from the provider's `GET /models`
(OpenAI-compatible) or `GET /v1/models` (Anthropic); click a model to make
it the default, or **Add model** to type an id. **Add provider** creates a
custom OpenAI- or Anthropic-compatible one. **Save and use** writes the entry
to the config file (comments and other entries are kept), makes it the
default and switches the session to it. A key typed there goes to the macOS
Keychain (service `agentex`, account = the
provider name), never to the config file.

### /model, /effort and /mode

Like ZCode, both the CLI and the app switch model, reasoning effort and
permission mode mid-session:

- `/model` (or `/model list`) shows the current model and every configured
  provider with its model, marking those with no API key.
- `/model PROVIDER` switches to that provider's configured model,
  `/model PROVIDER/MODEL` to that provider with another model, and a bare
  `/model MODEL` keeps the provider. The choice is also saved as the default
  for new sessions (`default`, and the provider's `model` when it changed).
- `/effort` (alias `/variant`, or `/effort list`) shows the current reasoning
  effort and the levels the provider's API takes: `low|medium|high|xhigh|max`
  on Anthropic (`output_config.effort`), `none|minimal|low|medium|high|xhigh`
  on OpenAI-compatible APIs (`reasoning_effort`). `/effort LEVEL` switches it
  and saves it as the provider's `effort` for new sessions.
- `/mode` shows the mode; `/mode ask|edits|plan|bypass` switches it.
  ZCode's names work too: `build` and `guarded` are ask, `edit` is edits,
  `yolo` is bypass (`--mode` takes the same names).

In the app they also work while a turn runs and take effect once it ends
(like the mode button); in the CLI they wait for the turn to end.

### /help and /resume

- `/help` lists the slash commands with their usage, then the folder's
  skills (run as `/<name>`); `/help COMMAND` (slash optional, aliases too)
  shows one command's details. It shows text only, so it works mid-turn.
- `/resume` picks one of this folder's saved sessions (in the app it opens
  the History panel); `/resume ID` resumes that session, and `/continue` (or
  `/resume latest`) the most recent one other than the current. The resumed
  session keeps its own provider and model while that provider is
  configured. `--continue` / `--resume [ID]` do the same at startup.

### Images

Like ZCode, prompts can carry images for models with vision. In the app,
paste an image (or a copied image file) into the message box, or drop image
files on it; they show as thumbnails above the box until sent (hover one to
remove it). Other dropped files are typed in as paths. In the CLI, mention an
image as `@path/to.png` (or `@"path with spaces.png"`) and it is attached.
`read` returns PNG, JPEG, GIF and WebP files as images. Images over 2000 px or
3.75 MB are scaled down before sending; other formats a clipboard may hold
(TIFF, BMP) become PNG.

Whether a model takes images comes from `images = true|false` in its provider
entry; unset, every model is assumed to except DeepSeek and GLM models without
a `v` (like `glm-4.6v`). A prompt with images to a text-only model is refused
with an error, `read` of an image fails, and images already in the
conversation (after a model switch) are left out of the request with a note.

### Messages while the agent works

Like ZCode, you can keep typing while a turn runs. `followup` in the config
file says what happens to a message sent then:

- `followup = "queue"` (default): it waits and starts the next turn when the
  running one ends.
- `followup = "guide"`: it joins the running turn, sent to the model with the
  next tool results. If the turn ends first, it is queued instead. Messages
  with images and slash commands are always queued.

In the app, waiting messages show above the message box (**Edit** takes one
back into it), and **While working: queue/guide** under the box switches the
setting. In the CLI, a line typed during a turn is sent the same way;
`/new`, `/compact` and the like wait for the turn to end. Stopping a turn (Esc,
Ctrl+C), or a failed request, sends nothing more: the app puts the waiting
messages back into the message box, the CLI prints them.

### Rewind

Like ZCode, every prompt starts a checkpoint: the first time `write` or `edit`
changes a file during that turn, its previous content is kept (files over
2 MiB or not UTF-8 are noted but not kept). Rewinding to a prompt goes back to
just before it, with one of three scopes:

- **both**: truncate the conversation there and restore the files;
- **conversation**: truncate the conversation, leave the files as they are;
- **code**: restore the files, keep the conversation. The model is told which
  files were restored with the next prompt.

Changes made by `bash` or MCP tools are **not** undone; the rewind lists the
commands it could not undo. Checkpoints are saved with the session. A prompt
covered by a compaction summary can only have its code restored.

In the app, hover a message of yours and click **Rewind**; after a
conversation rewind the prompt goes back into the message box. In the CLI,
`/rewind` lists the checkpoints and asks, or use
`/rewind ID|latest [both|conversation|code]` directly.

### Tasks in their own worktree

To run several tasks at once without them touching each other or your
checkout, start each in its own git worktree:

- App: **New task in worktree** (⇧⌘N, or a project's ⋯ menu), paste the
  ticket or describe the task, **Start task** (⌘↵).
- CLI: `agentex --task "TEXT"` (`--task -` reads the text from stdin).

agentex fetches `origin`, adds a worktree on a new branch from the remote's
default branch (`origin/main`), named after the task's first line
(`Fix the login bug` → `fix-the-login-bug`, then `-2`, `-3`… if taken),
and starts a session there with the text as its first prompt. The branch
doesn't track `origin/main`, so pushing it makes a branch of its own. The
worktree goes next to the project (`~/src/app` → `~/src/app-fix-the-login-bug`),
or in `worktrees_dir` from the config file (or `AGENTEX_WORKTREES_DIR`).
In the sidebar the task is listed under its project, with its branch in the
row's hover card.

A task's agent carries it to a pull request you can merge: it verifies the
work (the project's checks, and whatever its `AGENTS.md` or skills ask for
before a PR), pushes the branch, opens the PR, watches CI with
`gh pr checks --watch` in the background, fixes what fails and answers review
comments. It stops for decisions that are yours, or when the same check still
fails after three rounds. It never merges and pushes only its own branch,
without force. This comes from a short definition of done the agent gets in
its session context (with the first prompt, in Claude Code sessions), on
either engine; normal sessions and subagents don't get it.

Tasks of the same repository can share a coordination board (opt-in while
issue #228 measures it: `AGENTEX_BOARD=on`): a SQLite database
at `<git common dir>/agentex/board.db`, outside the tree, so it is never
committed. A task's agent is told where it is and that other tasks may be
running, and uses it with the `sqlite3` CLI to say what it is changing,
leave findings and record where its PR stands, in tables of its own design.
agentex creates it in WAL mode, so several agents can write at once. After
14 days with no writes it is moved aside to `board-YYYYMMDD.db` and a new
one started; the last three are kept. There is no board without `sqlite3`
or where WAL isn't available (a network filesystem). Unset or `off`
means no board, and `AGENTEX_BOARD=PATH` puts it elsewhere.

So that it doesn't stop at every step, a task's main agent runs these without
asking, on either engine: `git push origin BRANCH`, with `-u` or
`--set-upstream`, for its own branch exactly (no refspec, no force, no other
remote); `git ls-remote --heads origin BRANCH`; `gh pr checks`, `gh pr view`
and `gh run view`; and `gh pr create`, as long as it reads no file, opens no
editor and targets no other repository or branch (no `-F`/`--body-file`,
`--attach`, `-R`/`--repo`, `-H`/`--head`, `-e`/`--editor`, `--recover`,
`-T`/`--template`). Your deny and ask [permission rules](#permission-rules)
still win, plan mode still refuses them, and a compound command runs without
asking only if every part is allowed, by your rules or these. Anything else
(`gh pr comment`, a PR body built with `$(...)`) asks as usual. `gh` must be
logged in for the PR steps. Before its first push the agent checks that no
branch of the same name exists on `origin`; one created between that check
and the push would still be fast-forwarded (never overwritten, since there
is no force).

Each task's row shows its state: working, has a question (a permission or
question card, or a last reply that asks you something), plan to approve,
blocked (the last turn failed, or the PR's checks fail), PR ready to merge
(open, no conflicts, every check green), or merged. The PR is read with your
own `gh`, every few minutes and again after each turn (until that read lands,
the task shows no PR state). **Needs you**, at the top of the task list, lists
the tasks waiting on you, and the bell gets a notice when a task you aren't
looking at starts waiting on you. The bell counts every task waiting on you,
so it stays on while a PR is ready to merge, until you merge it.

**End task…** in the task's menu (or `agentex --end-task [PATH]`) removes
the worktree after confirming, files git ignores there (such as
`.env.local`) included. What would be lost for good, uncommitted changes or
commits on no branch, is listed first; the app then asks to **Discard and
end**, the CLI refuses unless `--force`. The branch is deleted only when
agentex made it for the task and its work is in `origin/main` (merged,
rebased or squashed); otherwise it is kept, with any commits not pushed.
Ending refuses if the worktree changed since it was checked. The task's
conversation stays in the list.

### Keyboard shortcuts (app)

| Keys | Action |
|---|---|
| Esc | Stop the running turn |
| Shift+Tab | Cycle the permission mode |
| ⌘N | New session |
| ⇧⌘N | New task in its own worktree |
| ⌘O | Open a folder |
| ⌘J | Show or hide the side pane (Review, Files, Tasks) |
| 1–9 | On a permission, question or plan card: pick that option |
| ↑ ↓ / Tab / Shift+Tab | On a card: move between options |
| Enter | On a card: confirm the highlighted option (on a multiple-choice question: go on) |
| Space | On a multiple-choice question: toggle the highlighted option |
| Esc | On a card: deny / dismiss the questions / keep planning; in a card's text field, leave the field |

Permission, question and plan cards sit on top of the composer, numbered as
in ZCode: a permission card offers Allow, Allow for session, Always allow in
this project (when it applies) and Deny. A card takes focus when it appears,
so its keys answer it; focus goes back to the message box afterwards.

### Side pane (app)

⌘J, or the button at the right of the session header, opens a pane beside
the conversation (drag its edge to resize, or expand it over the
conversation):

- **Review**: the files write/edit changed in this session, with +/− counts;
  click one for its diff against how it was before the session changed it.
- **Files**: the project tree (respecting .gitignore); click a file to
  preview it with syntax highlighting. Clicking a path in a read/write/edit
  row of the transcript opens it here.
- **Tasks**: background shells, background agents and workflow runs, with
  their status, a shell's latest output, and Stop.

### / commands and @ mentions

Type `/` at the start of a prompt in the app and a list of the slash
commands and the project's skills opens over the message box, filtered as
you type; ↑ ↓ (or Ctrl+P / Ctrl+N) move, Enter or Tab picks, Esc closes it.
Picking a command that takes no arguments (like `/new`) runs it; the others
are put in the box for you to finish.

Type `@` at the start of a word and the list shows the project's files and
folders (respecting .gitignore) matching what follows, best name match first.
Picking one puts it in the prompt as a chip. In the app and the CLI alike, a
prompt that mentions an existing file or folder as `@path` (or
`@"path with spaces"`) shows the model its contents (up to 100 KB of a file,
200 entries of a folder) after the prompt, as ZCode does, so it doesn't need
to read them first; a mentioned file counts as read for write and edit.
Mentioned images go as images (see Images).

### macOS app bundle

```sh
scripts/bundle-macos.sh                      # target/release/bundle/agentex.app (+ agentex.dmg, agentex.zip)
scripts/bundle-macos.sh --sign "Developer ID Application: …"   # signed, hardened runtime
```

Open `agentex.dmg` and drag `agentex.app` to Applications. Without `--sign` the
bundle is ad-hoc signed: it opens on the Mac that built it; on another Mac,
after a download, macOS refuses it the first time: open System Settings ›
Privacy & Security and click **Open Anyway** (or run
`xattr -dr com.apple.quarantine /Applications/agentex.app`). Pushing a `v*` tag
builds the dmg and the zip on GitHub Actions and attaches them to a release.

To release, bump `version` in the root `Cargo.toml` (and run `cargo check` so
`Cargo.lock` follows), merge, then push the matching tag, e.g. `v0.2.0`; the
release workflow fails if the tag and `Cargo.toml` disagree.

**Updates.** The app checks GitHub for the latest release at launch and every
six hours (`check_updates = false` in `config.toml`, or the switch in
Settings › About, turns that off; **Check for updates** there checks now).
When there is a newer version the sidebar offers **Update to X.Y.Z**: it
downloads the release's zip for this Mac, checks the bundle's signature,
identifier and version, and **Restart to update** swaps it for the running
`agentex.app` and opens the new one. The app's folder must be writable, and it
must not run from the translocated copy macOS makes of a fresh download (move
it to Applications first). With ad-hoc signing, macOS may ask once per update
to let the new build read its Keychain items. `AGENTEX_UPDATE_FEED=<url>`
points the check at another latest-release JSON, for testing.

Launched from Finder or the Dock, the app opens the folder used last time (else
your home folder; ⌘O picks another) and loads your login shell's environment
(`$SHELL -l -i`), so `PATH` and API keys exported in `~/.zshrc` work just as in
a terminal. The icon is drawn by `scripts/make-icon.py`.

The app follows the system's light or dark appearance, and switches with it.
For visual checks without screen recording permission, start it with
`AGENTEX_SNAPSHOT=/path/shot.png`: it writes its own window to that PNG about
once a second (macOS lets a process capture its own windows).

## Configuration

`~/.config/agentex/config.toml` (optional). Built-in presets:

| Preset | API | Default model |
|---|---|---|
| `deepseek` | OpenAI-compatible | `deepseek-v4-pro` (also `deepseek-flash`) |
| `claude-code` | Claude Code (subscription) | `default` (also `opus`, `sonnet`, `haiku`) |

### Claude Code: your Claude subscription

The `claude-code` preset runs sessions on your own Claude subscription
through the official `claude` CLI, unmodified: install Claude Code and sign
in with `claude auth login`. agentex never reads or stores Claude
credentials; it drives the CLI over its stream-json protocol, so Claude Code
runs the agent loop and its own tools while agentex shows the transcript,
diffs and permission cards. `model = "default"` keeps Claude Code's own
choice; `base_url` is the executable (`claude`). Sessions resume Claude's
conversation (`--resume`). Claude's questions and plans use agentex's
question and plan cards (an approved plan goes back to the mode from before
plan mode), a subagent's tool calls show under its row, `/compact` runs
Claude Code's own compaction, and nearing a usage limit shows a notice. Fork
and rewind are not available in these sessions; agentex's hooks, skills and
memory don't apply. The project's [checks](#project-checks) do: agentex runs
them when a Claude Code turn changed files (in a git repository; outside one
it can't tell) and sends a failure back as the next message, 3 failing rounds
at most. `/review` works the same as in any session.

Claude Code starts clean: none of your Claude Code settings files are read
(`--setting-sources ""`), so your Claude Code plugins, hooks, permission
rules and MCP servers stay out; the only MCP servers it gets are agentex's
(`[mcp_servers]` and the enabled plugins', with `--strict-mcp-config`). Your
login, its built-in tools and the project's CLAUDE.md still apply. Your
Claude Code setup is untouched outside agentex.

Claude orchestrates with agentex's subagents. Its own `Agent` tool is off;
in its place agentex passes an in-process MCP server, `agentex`, with the
`agent` and `send_message` tools (an SDK server: its messages travel on the
same stdin/stdout as the rest, no port or extra process). An `agent` call
runs like agentex's own: the subagent types are agentex's (built-ins, yours,
the project's, plugins'), each on the model set for it in
[`[agents]`](#a-model-and-effort-per-agent), so Claude Opus can orchestrate
on your subscription while DeepSeek implements. Its tool calls show under
the call, its permission prompts reach you, several run at once, and a
background one's notification goes to Claude as the next message. A
subagent that runs on `claude-code` itself gets its own `claude` process,
without the bridge.

```sh
agentex --provider claude-code --model sonnet
```

Any entry can be overridden, and any other provider (Anthropic's API, Z.ai,
a local server…) added as a custom one, in the app (Settings › Model
settings › Add provider) or here:

```toml
default = "zai"

[providers.zai]
api = "anthropic"
base_url = "https://api.z.ai/api/anthropic"
model = "GLM-5.4"
api_key_env = ["ZAI_API_KEY"]

[providers.local]
api = "openai"                       # any OpenAI-compatible server
base_url = "http://localhost:11434/v1"
model = "qwen3-coder"
api_key_env = ["LOCAL_KEY"]
```

A key is looked up in this order: the variables in `api_key_env`, the Keychain
when `keychain = true`, then the output of `api_key_cmd`.

`images = false` marks a model without vision, `images = true` one with it
(see [Images](#images)).

`effort` sets the reasoning effort on both APIs (see `/effort`); unset, none
is sent.

Fields that only apply to the native Anthropic API: `thinking` (adaptive,
summarized), `prompt_cache`, `eager_tools`, `fallbacks`. The
`anthropic` preset enables them all with `claude-opus-5-5` and effort `high`.

`AGENTS.md` (or `CLAUDE.md`) in the project root is added to the session
context.

### Prompt caching

As in ZCode, the system prompt and the tool definitions are the same in every
session and project, so a provider's prompt cache keeps them from one session
to the next (OpenAI-compatible APIs such as DeepSeek put the tools after the
system prompt, so any change to it would re-bill them). What varies goes in the
**session context**, which opens the first user message and stays the same for
the session: the working directory, platform and date, `AGENTS.md`, memory and
the skills listing. Plan mode turning on or off, and a new date, are reminders
added to the conversation instead of changes to the prompt, so every request
only extends the previous one. With DeepSeek a session reads 97-99% of each
request's input from the cache.

### Limits on subagents

The harness, not the prompt, caps how many subagents run. `[limits]` in the
config file (all optional):

```toml
[limits]
max_concurrent_subagents = 4   # running at once (default 4, at least 1)
max_spawn_depth = 2            # how deep they nest (default 2; 0 turns subagents off)
max_turn_tokens = 2000000      # optional; unset means no cap
```

An `agent` call over a cap fails with a tool error that names the limit and
what to do instead (wait for a running agent, or do the work directly); so
does a `send_message` that would run a stopped agent again, which stays
stopped. Every running subagent counts toward `max_concurrent_subagents`:
background and foreground ones, and workflow agents. The limit is shared by
the session: workflow agents wait for a free slot, while the `agent` tool is
refused at once (saying when a workflow holds the slots). `max_turn_tokens` counts the
prompt tokens not read from the cache plus the output tokens of the turn,
its finished subagents' included; once a turn has spent it, no new subagent
starts (the turn itself goes on). A workflow's `agent()` calls follow the
same caps: workflows now run at most `max_concurrent_subagents` agents at
once (default 4, whatever their `max_concurrency`; a resumed run is capped by
the current limit), and a call past
the spawn depth or past `max_turn_tokens` spent by the run fails in the
script. agentex's own subagents don't start subagents, so depth only
matters as 0 (off) or more. Claude Code sessions use the same caps in
agentex's `agent` tool, and get them as `CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS`
and `CLAUDE_CODE_MAX_SUBAGENT_SPAWN_DEPTH` in the `claude` process's
environment.

On the native engines the model also sees resource signals, as reminders in
the conversation (never in the system prompt): how long a turn has run,
every 10 minutes of it, and the context left before automatic compaction
when it falls to 50%, 25% and 10%. The session context says once that the
history is compacted automatically, so the model doesn't cut long work short
to save context.

### MCP servers (optional)

Tools from [MCP](https://modelcontextprotocol.io) servers (stdio only) can be
added in the same file:

```toml
[mcp_servers.fs]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/path/to/project"]
env = { SOME_VAR = "value" }   # optional
```

Servers start in the background in the project folder when the CLI or app
opens it (and again when the app opens another folder); the first turn waits
for them, up to 60 s. The model sees each tool as `mcp__<server>__<tool>`.

Permissions work as in ZCode: an MCP server runs outside agentex, so every MCP
call asks, whatever the server's annotations say:

| Mode | MCP tools |
|---|---|
| Ask, Accept edits | ask, unless a [permission rule](#permission-rules) allows them |
| Plan | ask, without "always allow"; tools the server marks `destructiveHint` are refused |
| Bypass | run without asking |

A server that fails to start is
reported in the transcript and the session goes on without it. In the CLI,
`/mcp` lists the servers and their tools. Config changes apply on restart.

### Permission rules

As in ZCode, rules can allow, deny or always ask for calls, in
`[permissions]` of the user's config file and of the project's
`.agentex/config.toml` (the rules of both apply):

```toml
[permissions]
allow = ["bash(git status:*)", "bash(cargo test:*)", "edit(src/*)"]
deny = ["bash(rm:*)", "read(.env)"]
ask = ["mcp__github__*"]
```

A rule is a tool name (`*` is a wildcard; `edit` also covers `write`),
optionally with content matched against the call's main argument: the
command, URL, path, pattern or search query. `git status:*` matches `git status` and
`git status --short` but not `git statusx`; a `*` elsewhere matches anything;
otherwise the match is exact. Paths match as written or relative to the
project. A rule without content matches every call of the tool.

A shell command is split at `;`, `&&`, `||`, `|` and `&`: an allow rule must
match every part, a deny or ask rule any part. Commands with redirections,
`$`, backticks or subshells are allowed only by an exact rule.

Order, as in ZCode: bypass mode, then deny rules, ask rules, plan mode,
allow rules, and last the mode's defaults. So deny always wins, ask beats
allow (and asks even in plan mode), and allow rules never loosen plan mode.
Bypass mode ignores the rules.

"Always allow in this project" in a prompt adds the call's rule to the
project's `.agentex/config.toml`, keeping the rest of the file: for a command
its prefix, such as `bash(git status:*)` or `bash(npm run build:*)`, when it
has a clear one (never for shells, `rm`, `sudo` and the like), else the exact
command; for other tools the exact path or argument. Rules are read when a
session starts; a broken file is reported (the CLI stops, the app asks before
every call until it is fixed).

### Hooks

As in ZCode, hooks run shell commands on agent events. Declare them in the
user's config file or in the project's `.agentex/config.toml`:

```toml
[hooks]
timeout_ms = 60000   # default timeout for this file's hooks

[[hooks.PreToolUse]]
matcher = "bash"     # tool names (`bash|edit`), `*`, or a regex
hooks = [{ command = "./scripts/check-command.sh", timeout = 10, on_error = "deny" }]

[[hooks.UserPromptSubmit]]
hooks = [{ command = "echo '{\"additionalContext\": \"Branch: '$(git branch --show-current)'\"}'" }]
```

Events: `SessionStart` (matched against `startup`, `resume` or `clear`),
`UserPromptSubmit`, `PreToolUse`, `PermissionRequest`, `PostToolUse`,
`PostToolUseFailure` (matched against the tool name) and `Stop`.

A hook gets the event as JSON on stdin (`hook_event_name`, `session_id`,
`cwd`, `permission_mode`, plus `tool_name`, `tool_input`, `tool_response`,
`prompt`, `source` or `last_assistant_message` depending on the event), with
`AGENTEX_PROJECT_DIR` and `AGENTEX_SESSION_ID` (and the `CLAUDE_` names) set.
It answers with its exit code and stdout, in the format ZCode and Claude Code
use:

- exit 2 blocks: the tool call is refused (PreToolUse, PermissionRequest), the
  prompt is dropped (UserPromptSubmit), or the model goes on with stderr as
  its instructions (Stop, at most 3 times a turn);
- exit 0 with a JSON object on stdout can block (`"continue": false`,
  `"decision": "block"`, with a `reason`), add context for the model
  (`additionalContext`), or, in `hookSpecificOutput`, decide a PreToolUse call
  (`permissionDecision`: allow, ask or deny; `updatedInput`) or answer a
  PermissionRequest for the user (`decision: {"behavior": "allow"}`);
- any other failure, a timeout included, is shown and ignored, unless a
  PreToolUse hook has `on_error = "deny"`.

A hook's `allow` skips the permission prompt but never overrides a deny rule
or plan mode; its `ask` makes an allowed call ask.

Project hooks run only after a one-time trust prompt; the trust is kept in
`~/.config/agentex/trusted_hooks.json` per project and per exact hook, so
changing a hook asks again.

#### Project checks

A project can declare cheap checks (tests, build, lint) in its
`.agentex/config.toml`:

```toml
[verify]
checks = ["cargo test -q", "cargo clippy -q --all-targets -- -D warnings"]
timeout = 600   # seconds per check (default 600)
```

When the main agent ends a turn that changed files, agentex runs them in
order in the project directory. If one fails, its exit status and the end of
its output (stdout and stderr together) go back to the model and the turn
goes on; after 3 failing rounds in one turn agentex stops and shows you what
still fails, and the model is told with your next prompt. While background
agents are still working the checks wait, and run at the end of the turn
their notification starts, so they never see a half-written tree. A turn that changed
nothing runs no checks: in a git repository "changed" means `git status`
(ignored files left out), the listed files' sizes and times, or HEAD moved
since the turn started; outside git, that write or edit changed a file.
Checks are project hooks: they run only once you trust them, like the others.
They run in Claude Code sessions too (see [Claude Code](#claude-code-your-claude-subscription)).
Keep them fast; the slow end-to-end checks belong in a `verify` skill (see
[Skills](#skills)).

### Skills

Skills are packaged instructions in `SKILL.md` files, found as in ZCode:

- `~/.config/agentex/skills/` and `~/.agents/skills/` (yours),
- `.agentex/skills/` and `.agents/skills/` in the working directory and each
  parent up to the git root (the project's).

Each skill is a directory with a `SKILL.md` (or a `SKILL.md` right in the
skills directory). Its frontmatter names and describes it:

```markdown
---
name: deploy
description: Deploy the app to staging
when_to_use: the user asks to deploy or ship   # optional
---
Run `${AGENTEX_SKILL_DIR}/deploy.sh` and check the health endpoint.
```

The session context lists every skill (name and description) and the model
loads one with the `skill` tool when the task fits; it is read-only and never
asks. Typing `/<name> [args]` in the CLI or the app loads it yourself.
`${AGENTEX_SKILL_DIR}` (also `${ZCODE_SKILL_DIR}`, `${CLAUDE_SKILL_DIR}`)
becomes the skill's directory. When two skills share a name, yours wins over
the project's; a skill that fails to load is reported when the session starts.

**The `verify` skill.** A project skill named `verify` says how to check a
change end to end: how to start the app, what to exercise, what output means
it works. The listing points it out, and the model loads it before calling a
change finished when the change is one it covers; nothing forces it. Keep the
cheap checks (tests, build, lint) in [`[verify] checks`](#project-checks),
which agentex runs itself:

```markdown
---
name: verify
description: Start the app against a copy of the data and check a change end to end
---
1. `cargo build`, then run `AGENTEX_DATA_DIR=$(mktemp -d) target/debug/agentex -p "hi"`.
2. ...
```

### Plugins

As in ZCode, a plugin is a folder with a manifest in
`.zcode-plugin/plugin.json` (or `.claude-plugin/plugin.json`, or
`.codex-plugin/plugin.json`) bundling skills, commands, agents, hooks and MCP
servers. Only local plugins, no marketplace: agentex loads every folder in
`~/.config/agentex/plugins/` and the ones listed in the config:

```toml
[plugins]
dirs = ["~/code/my-plugin"]
# enabled = false            # turns every plugin off
```

```json
{ "name": "my-plugin", "version": "1.0.0", "description": "Review helpers" }
```

What it brings, from the same places as in ZCode and Claude Code:

- `skills/<name>/SKILL.md` (or the manifest's `skills` paths): skills named
  `my-plugin:<name>`;
- `commands/<name>.md` (and `commands` paths): `/my-plugin:<name> [args]`,
  loaded like a skill;
- `agents/<name>.md` (and `agents` paths): subagent types named
  `my-plugin:<name>` (their `permissionMode` is ignored);
- `hooks/hooks.json` (and the manifest's `hooks`): hooks in Claude Code's JSON
  format (`{"hooks": {"PreToolUse": [{"matcher": "Bash", "hooks": [{"type":
  "command", "command": "${CLAUDE_PLUGIN_ROOT}/check.sh"}]}]}}`); they run
  like your own, without asking for trust;
- `.mcp.json` (and the manifest's `mcpServers`): stdio MCP servers named
  `plugin:my-plugin:<server>`.

Hooks and MCP servers get `CLAUDE_PLUGIN_ROOT`/`ZCODE_PLUGIN_ROOT` (the plugin
folder) and `CLAUDE_PLUGIN_DATA`/`ZCODE_PLUGIN_DATA` (a data folder under
`~/.local/share/agentex/plugins/`), and `${...}` of them is replaced in MCP
commands, arguments and environment. `/plugins` lists the plugins with what
each brings; `/plugins disable <id>` and `/plugins enable <id>` (ids are
`<name>@inline`) save the switch in the config. Changes apply to new
sessions; a plugin that fails to load is reported when the session starts.


#### Built-in plugins

Some plugins ship with agentex. They are written to
`~/.local/share/agentex/plugins/builtin/<name>/`, named `<name>@builtin`, and
start off: turn them on in Settings › Plugins (the Built-in group) or with
`/plugins enable <name>`.

- **chrome-devtools**: [Chrome DevTools MCP](https://github.com/ChromeDevTools/chrome-devtools-mcp)
  on Chrome for Testing, with a skill for checking web UIs (snapshot first,
  screenshots to judge looks, console and network for errors). It runs
  through `npx`, so it needs Node.js 20 or later. Chrome for Testing is used
  from `~/.cache/chrome-for-testing` (the newest there; `AGENTEX_CFT_DIR`
  changes the folder) and, when missing, installed there in the background
  with `@puppeteer/browsers`: the first browser call may fail while it
  downloads. Each run gets a fresh profile (`--isolated`) at 1440x900, and
  the server's usage statistics and CrUX lookups are off.
- **agent-browser**: a skill for driving a web app through a real browser
  with the [agent-browser](https://agent-browser.dev/) CLI (log in, fill
  forms, click through flows, screenshots). It has no MCP server: the agent
  runs the CLI through bash, so the CLI must be installed
  (`brew install agent-browser`); agentex does not install it. Compact
  snapshots and several steps per bash call make it cheaper than
  chrome-devtools for flows; use chrome-devtools for debugging (console,
  network, performance, Lighthouse).

### Memory

As in ZCode, the agent keeps a persistent file-based memory per project in
`~/.local/share/agentex/memories/projects/<folder>-<hash>/memory/`: one
Markdown file per fact (frontmatter `name`, `description`, `metadata.type`:
user, feedback, project or reference) and a `MEMORY.md` index with one line
per memory. The session context explains how to use it and carries the index
(its first 200 lines and 25 KB), so what was saved in one session is known in
the next. The agent saves memories with the ordinary write and edit tools;
Markdown files in that directory are written without asking, even in plan
mode, unless a deny or ask rule matches. Subagents don't see the project's
memory; custom agents can have their own (`memory` in their frontmatter).

`memory = false` in the config turns it off.

## Development

```sh
cargo fmt --all --check
cargo build --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

CI (`.github/workflows/ci.yml`) runs exactly these on macOS for every push to
`main` and every pull request; unformatted code or a clippy warning fails the build (`cargo fmt --all` fixes the first).
