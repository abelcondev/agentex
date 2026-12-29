# agentex

A minimalist coding agent written in Rust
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
[`web_search`](#web-search), `ask_user_question`, [`skill`](#skills), plus
the tools of any configured [MCP servers](#mcp-servers-optional). `glob` and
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

agentex has no subagents of its own: on API providers (DeepSeek, Z.ai,
Anthropic's API…) there is no subagent tool, and the agent does the work
itself. In [Claude Code](#claude-code-your-claude-subscription) sessions
Claude delegates with its own `Agent` tool, as in Claude Code: a subagent's
tool calls show under its row, and its run is listed in the Tasks panel while
it works. Agent files (`.agentex/agents/`, `~/.config/agentex/agents/`) are
not read, and a plugin's agents are ignored with a warning.

#### The agent is a partner

The agent (with any provider, Claude Code included) is told to work as the
user's engineering partner, not only an executor: it delivers what was asked
at the intended scope, says in one sentence when it sees a problem or a
better way and carries on (it stops for your answer only when the difference
is material), lays out real trade-offs and recommends one, and keeps you
posted only on findings and changes of direction. Claude Code is also told
to do the work itself by default and delegate only large, independent,
parallel work or searches that would bloat its context, never to check its
own work. It is part of the session context (and of Claude Code's system
prompt), not a setting. How well a model follows it varies: Claude does;
DeepSeek often goes straight to the change.

### Browser

Agents can use a real browser through
[ego lite](https://lite.ego.app/): to test a web app, check how it looks, read
console and network errors, or read a page that needs one. Install ego lite and
finish its setup; agentex doesn't download or install it. Settings › Browser
shows whether it is ready and has the switch, on by default (`browser = false`
in the config turns it off). agentex finds `ego-browser` in `PATH` or
`~/.local/bin`; `AGENTEX_EGO_BROWSER` names another one, or none when empty.

When it is on and ready, the agent is told so with the chat's next message, and
learns the rest from `ego-browser skill`. When you turn it off, agentex tells
every engine to ignore any skill recommending ego unless you explicitly ask
for ego by name for that task. This instruction leaves other browsers
available and does not change sandbox permissions.

- Agents work in a browser profile named "agentex", without your accounts. They
  use another one only when you ask for it in that chat.
- Each chat has its own task space: `<project>-<id>/<branch>` in its worktree
  (the id tells apart two projects with the same folder name),
  `<project>/<session>` elsewhere. Deleting the worktree from agentex closes its
  chats' spaces if ego lite is open.
- For a login, CAPTCHA or two-factor step the agent hands you the space and ends
  its turn with a question.
- Outside Full access, `ego-browser nodejs` asks every time, as its scripts can
  read and write any file. `ego-browser skill`, `help` and `--version` don't ask.
- With checkout protection on, Project chat can inspect pages and test apps.
  Code changes go to a worktree. Like other shell commands, scripts can write
  files, so keeping the checkout untouched relies on the agent following instructions.
- Codex needs Full access and a writable sandbox. In protected Project chat
  its sandbox stays read-only in every mode, even if you ask for ego by name.
  Use a worktree for browser tasks there.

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
| Ask (the CLI's default) | asks | asks |
| Accept edits | automatic | asks |
| Plan | refused (read-only) | refused |
| Bypass / Full access (the app's default) | automatic | automatic, destructive commands too |

**Full access automatically approves permitted tool calls**, and the app's new sessions
start in it: an agent can delete files outside its worktree, force-push or
`DROP` a table, and you won't see a card first. To be asked, pick **Ask before
changes** (edits and commands) or **Accept edits** (commands only) in the
composer, or make one the default for new sessions (`default_mode` in the
config file, or Settings). In Full access the model is told that the care is
its own: to check what a command will hit before destroying something, to
prefer a way that can be undone, and to say in its final message if it deleted
or changed something that can't be recovered, or touched production or shared
data. Switching to Full access also allows the call a card is open for. A
[hook](#hooks) of yours that asks still does.

In the other modes that run commands, a
**destructive command** asks every time, without "always allow": `rm -r`,
`rmdir` or `find -delete` outside build and cache dirs (`target/`,
`node_modules/`, `dist/`, `build/`, `.cache/`…) and temp dirs (`/tmp`,
`$TMPDIR`); `git push` that forces or deletes a branch other than the
session's own; `git reset --hard`; `git clean -f`; `git checkout -- .` or
`git restore .` over uncommitted changes; `git branch -D` and
`git worktree remove` of another branch or worktree; `DROP`, `TRUNCATE` or
`DELETE` without `WHERE` sent to a database client, `dropdb`,
`docker volume rm|prune`, `docker system prune`; `gh repo delete` and
`gh release delete`. So does a script for the [browser](#browser)
(`ego-browser nodejs`). The same list applies on every engine. In Full access
Claude Code and Antigravity run as `default`, so every call still reaches
agentex, which allows it, and leaving Full access takes effect at once.

**Project chat** runs on the project's local checkout, whatever the branch.
Once the repository has a commit, Project chat doesn't edit files by default: whatever the mode, the file-editing tools are
refused (but in a temp dir or the memory directory), and so are MCP tools their server marks as
writing (`readOnlyHint: false` or `destructiveHint: true`). The model is
told to propose a worktree for changes. Full access cannot override this project setting
(Settings → Permissions → Local checkout). Codex receives a read-only sandbox
in every mode. Other engines can still run shell commands, including
[browser](#browser) scripts, that write files. agentex
instructs the model to leave the checkout alone, checks deny rules and asks
about destructive commands outside Full access.
The model hears these rules once, with its first prompt. A folder can also become
a repository during the chat (`git init` and a first commit): the turn that does
it finishes as it began, and the next prompt makes it Project chat, with the
rules and the `start_worktree`, `project_status` and `follow_up_worktree` tools,
in the same conversation. Handing work off
needs the project on GitHub: without it the agent says so, and creates or
publishes a repository only if you ask. Antigravity ends its
prompt at every refused call, and its permission replies carry no text, so
agentex sends the note for the refused call in a prompt of its own, in the
same turn, and the model carries on. Allowing edits in the local checkout (Settings) makes it
a normal session.

### From discussion to execution

Across projects and engines, Project chat starts with a brief plan for
every idea, feature or fix, including an existing issue like #12. It checks
the scope, describes what will change and how to verify the result, and
identifies dependencies and work that can run in parallel. Ask for more
technical detail when you want it.

Refine the plan in conversation. “Use the filtered rows” updates the
scope. “That design looks good” or approving the plan in Plan mode leaves
execution pending. No issues are filed and no work is delegated yet.

When ready, say what to execute in your own words, such as “Go ahead
and send it” or “Start all three.” Project chat reuses matching issues
and files only the agreed items, subject to project rules. It keeps
private chat context off GitHub. If filing partly succeeds, it reports
links and failures and checks for duplicates before retrying. Asking
only to file issues leaves implementation pending.

For each authorized, ready task, Project chat calls `start_worktree` and
the app makes a worktree on the issue's
branch and starts a chat there with the prompt the agent wrote, as the
Issues pane's "Work on it in a worktree" does, or finds the issue's
worktree if it has one (never two agents in one worktree). The app records
the project and issue number in the worktree's local Git metadata. Renaming
the chat or mentioning a dependency like #13 leaves it linked to #12.

You can adjust a proposed split or keep one issue.

**Medium request.** “Let me export filtered results as CSV” stays together.
The button, filter handling and tests all deliver the same outcome.

**Large request.** “Add CSV export, printable reports and scheduled CSV
emails” could get this proposal. Items 1 and 2 can run in parallel.

1. **Export CSV** — Download filtered results. The file must contain
   exactly the matching rows. No dependencies.
2. **Print reports** — Add a print view. Print preview must show the
   report without navigation controls. No dependencies.
3. **Schedule CSV emails** — Send a daily export. A test delivery must
   attach the same CSV as a manual download. Requires item 1.

**Execute all.** “Go ahead with the whole plan” starts 1 and 2 in parallel.
Project chat lists 3 as blocked on 1.

**Partial execution.** “File and implement 1 and 3” leaves 2 untouched.
Project chat hands off 1 with `start_worktree` and reports 3 as blocked
until 1 is ready. Ask to start 3 when its prerequisite is met. Approving
the proposal doesn't schedule future work or authorize a merge.

Of the strong models you have enabled (the newest Claude
Opus, GPT Astra and Gemini Neon), the agent picks the one that suits the task,
and an effort, and the card says why. The effort is `medium` unless the task
has a concrete risk, such as possible data loss or security. A model or effort
you name is used as is, and other models only when you name them. The worktree chat runs in the
background; a card in Project chat opens it. Project chat doesn't watch it
afterwards.

When you authorize a plan and request a later step ("start #12, then merge it once
its checks pass"), the agent hands it off, or sends the follow-up described
below, with that work and your exact words for it, and agentex resumes Project chat once the task is done. agentex checks
that the words are in what you wrote in that chat, and starts nothing if they
aren't. A task is done when its run ends without an error, with no message
queued, no command in the background and no question for you. If it fails or you
stop it, nothing continues. Project chat then gets one short message from
agentex: the issue, branch and pull request, what was left to do, and a
reminder to check the current state first. It never has the task's own words,
and it approves nothing: permissions, and what needs your OK, stay the same.
If Project chat is busy or asked you something, the message waits. What is
pending shows over the composer of both chats, with **Cancel**; the card says
how it ended. Stopping Project chat, clearing it, or going back to before the
hand-off cancels it too. After a restart, a task that was still working no
longer continues Project chat; one that was already done does, once.

`start_worktree` is offered only in
Project chat, on every engine: Claude Code and Antigravity reach it
through a small MCP server agentex serves on `127.0.0.1` at a secret path.

Asked how the tasks are going, Project chat's agent calls `project_status`,
offered the same way. It returns every task of the project as a short text:
what waits on you, what works and results, those the
[Worktrees card](#tasks-in-their-own-worktree) no longer lists included. It only reads: it asks the app, not the
tasks' chats or GitHub, and never sees another project. It runs in every
mode without asking; a deny rule still refuses it. The CLI has no app to
answer it, so it fails there.

When you explicitly ask to send an agreed change to a task already handed
off, Project chat sends that one instruction to the task's
chat with `follow_up_worktree`, offered the same way. The task is named by its
id, issue or branch; if that fits none or several of the project's tasks,
or one archived in History, nothing is sent. The chat gets the
instruction, not Project chat's conversation, as a message marked "From
Project chat". It keeps its own worktree, model, conversation and
permissions. If it is working, the message waits in its queue; if it is idle,
it starts on it. A follow-up approves nothing: a permission, question or
plan the task waits on is still yours to answer there, and so are merges,
releases and destructive actions. Both chats show whether it is queued, was
delivered, or why it wasn't. "Delivered" means the task's agent took it, not that
it finished: Project chat is told when it does only if you asked for work after
it, as above. The same request isn't
sent twice, and once you stop the task or remove the message from its queue, it
isn't sent again unless you ask again. The queue doesn't outlive the app:
what was still waiting when agentex closed is shown as not delivered.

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
  The chat keeps its reasoning effort, or the nearest level the new provider
  takes.
- `/effort` (alias `/variant`, or `/effort list`) shows the current reasoning
  effort and the levels the provider's API takes: `low|medium|high|xhigh|max`
  on Anthropic (`output_config.effort`), `none|minimal|low|medium|high|xhigh`
  on OpenAI-compatible APIs (`reasoning_effort`). `/effort LEVEL` switches it
  and saves it as the provider's `effort` for new sessions; nothing else
  changes the saved one.
- `/mode` shows the mode; `/mode ask|edits|plan|bypass` switches it.
  ZCode's names work too: `build` and `guarded` are ask, `edit` is edits,
  `yolo` is bypass (`--mode` takes the same names).

In the app they also work while a turn runs and take effect once it ends
(like the mode button); in the CLI they wait for the turn to end.

The model and effort belong to the chat: the composer's model picker,
`/model` and `/effort` switch the open chat only, mid-session, and the
conversation goes on on the new model, on any provider. Switching between
Claude Code models resumes Claude's own conversation (`--resume`); switching
from an API provider to Claude Code starts a Claude conversation that gets
the chat so far (its end, up to 120,000 characters) with the next message,
and switching from Claude Code to an API provider sends the chat's history
as usual. The chat is saved with its model and effort, and reopening it
picks them up again. A new chat starts on the model last used: the one of
the last chat you sent a message in, or the last one picked.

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

### Mermaid diagrams (app)

A closed ```` ```mermaid ```` block in an answer or a plan shows as the diagram
it describes, in the app's light or dark colors, with **Diagram** / **Code** to
switch and a button to copy its code. Click it to enlarge: ⌘ and the wheel, a
pinch or `+` / `-` zoom, dragging or scrolling moves it, `0` fits it to the
view. A block still being written, or one that can't be drawn, shows its code.

Diagrams are drawn on your machine by [merman](https://github.com/Latias94/merman),
with no browser and no network.

### Messages while the agent works

Like ZCode, you can keep typing while a turn runs. In the app, a message sent
then joins the running turn: the model reads it at its next step, with the
next tool results, and the work isn't interrupted. A single long tool call has
to end first; Stop cuts it short. If the turn ends before taking the message,
it starts the next one.

- API providers and Claude Code take it with the next tool results, Codex
  through its `turn/steer`. Antigravity takes prompts between turns only, so
  there it waits for the turn to end.
- Images go along, unless an API model takes none: then the message waits for
  a turn of its own. Slash commands always do.

Until the agent takes a message it shows above the message box, where **Edit**
and **Remove** still change it; one being edited is not sent. Codex takes
messages at once, so there is rarely time for that there.

In the CLI, `followup` in the config file says what happens to a line typed
during a turn: `"queue"` (default) starts the next turn with it, `"guide"`
sends it into the running one. `/new`, `/compact` and the like wait for the
turn to end.

Stopping a turn (Esc, Ctrl+C), or a failed request, sends nothing more: the app
keeps the waiting messages above the message box to restore or discard, the CLI
prints them.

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

- App: pick **New worktree** instead of **Project chat** above the home composer
  (or open a chat with it picked: **New task in worktree**, ⇧⌘N, or a
  project's ⋯ menu), then paste the ticket or describe the task and send.
  The worktree is made when you send; leaving the chat before it's ready
  removes it again.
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

A new GitHub repository is empty, so there is no `origin/main` to start from
yet. The first time you start a task there, agentex asks to publish the
project: a dialog (in the CLI, a `[y/N]` question) shows the address, the
branch and its commits, and what stays out. Nothing is published unless you
press **Publish**, and then:

- Only commits go: the local `main` (or `master`, else the branch checked
  out in the project's folder), up to the commit shown. Uncommitted and
  untracked files, other branches and tags stay out, and your files and index
  aren't touched. Project chat stays as it is: publishing doesn't allow it
  edits.
- Without any commit, an empty folder gets an empty first commit. With files
  in it, agentex asks you to commit the ones to publish first.
- It never overwrites: if someone else publishes to origin meanwhile, it
  stops, and the next try starts from what they published.
- The task starts once `origin/main` is fetched back.

An origin that can't be reached, or that refuses your credentials, isn't taken
for an empty one: without a base branch already fetched, the task doesn't
start and the error says which of the two it is.

A task's agent carries it to a pull request you can merge: it verifies the
work (the project's checks, and whatever its `AGENTS.md` or skills ask for
before a PR), pushes the branch, opens the PR, watches CI with
`gh pr checks --watch` in the background, fixes what fails and answers review
comments. It stops for decisions that are yours, or when the same check still
fails after three rounds. It never merges and pushes only its own branch,
without force. This comes from a short definition of done the agent gets in
its session context (with the first prompt, in Claude Code sessions), on
either engine; normal sessions don't get it.

So that it doesn't stop at every step, a task's agent runs these without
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

**Worktrees**, a card tucked behind Project chat's composer, shows how the
project's tasks are going without opening their chats. Its header counts what
is new, what is being worked on and what is ready to merge; a click opens the
list upward. Each task takes a line: its issue's title (or its chat's, when it
has no issue), how it is going, and its PR. A click opens its chat, or the PR
in the browser on its number. What is new comes first, then what works, then
the rest, with what is ready to merge last. "Ready to merge" means open, no
conflicts and every check green: merging is still yours to decide.

The clock adds time across turns in the same chat. It pauses for permission,
question and plan cards and stops between turns. Overlapping agents count
once. Activity follows engine events such as tool calls and streamed replies.
After a restart only recorded intervals count. A missing clock means no
interval is known, including for older chats.

Worktrees and Background tasks show seconds for the first minute, then whole
minutes, then hours and minutes. Hover over a duration for hours, minutes
and seconds. The shared clock sleeps until the next displayed value changes
and pauses visual updates while the panel is closed or the window is hidden.

Hover over the worktree title for reported input, output and cache-read tokens.
Coverage is partial. Engines differ in when they report totals, how they
classify cached input and whether they include subagents. The card uses the
engine's session totals as reported and never adds separate agent counts
whose inclusion is uncertain. Missing or all-zero reports show as unavailable.

An ember dot marks what is new: a question, a plan, a permission request, a
failure or a finished turn you haven't seen. It is the sidebar's unread mark,
so opening the chat clears both. After that, a task waiting for your answer
stays listed until you give it, and one with an open PR until the PR is merged
or closed. A last reply that only asks something, once seen, gives way to a PR
that is ready, merged or closed. The others leave the card and stay in the sidebar, and with nothing to
list there is no card. Seeing a task never answers or approves anything.

The card uses what the app already knows, so it is as fresh as the PR reads
above: opening it asks GitHub for no PR. If the last read failed, a line says
that PR states may be out of date. After a turn, a task's PR shows only as
open until the next read lands. Only the branches of the repository's 60
latest PRs are known. Issue titles are read with `gh` too, once each while the
app runs.

**Delete…** in a worktree's menu (or `agentex --end-task [PATH]`) removes
the worktree after confirming, files git ignores there (such as
`.env.local`) included, and in the app its chat with it: the two are one
action. An agent still working there is stopped first. What would be lost
for good, uncommitted changes or commits on no branch, is listed first; the
app then asks to **Discard and delete**, the CLI refuses unless `--force`.
The branch is deleted only when agentex made it for the task and its work is
in `origin/main` (merged, rebased or squashed); otherwise it is kept, with
any commits not pushed. Removing refuses if the worktree changed since it
was checked, and then the chat stays too. The worktree's older chats stay in
History, read-only, as do the chats of any worktree removed outside the app.

In the app, task branches are kept current with `main`: when `origin/main`
moves, agentex merges it into each idle task branch (and pushes it when it
has an open pull request); a merge that conflicts is undone and goes to the
task's agent. It never rewrites history and only touches branches agentex
made for a task. `keep_tasks_current = false` in `config.toml` turns it off
(read when the app starts); **Update from main** in a task's menu does the
same at once either way.

### Keyboard shortcuts (app)

| Keys | Action |
|---|---|
| Esc | Stop the running turn; with none, close the composer's open card |
| Shift+Tab | Cycle the permission mode |
| ⌘N | New session |
| ⇧⌘N | New task in its own worktree |
| ⌘O | Open a folder |
| ⌘J | Show or hide the side pane (Files, Terminal, Issues, Notifications, Usage) |
| 1–9 | On a permission, question or plan card: pick that option |
| ↑ ↓ / Tab / Shift+Tab | On a card: move between options |
| Enter | On a card: confirm the highlighted option (on a multiple-choice question: go on) |
| Space | On a multiple-choice question: toggle the highlighted option |
| Esc | On a card: deny / dismiss the questions / keep planning; in a card's text field, leave the field |

### Composer (app)

The prompt's field is set into a panel whose top strip says where the chat
works: the project and its branch on the left (the branch's menu opens or
copies the folder; in a new chat it picks Project chat or a new worktree), and
on the right where edits land (a worktree, the local checkout, or a protected
checkout, where code goes in a worktree) and how full the context is.

Two cards tuck in behind it while they have something to say: **Worktrees**,
in Project chat (see [Tasks in their own worktree](#tasks-in-their-own-worktree)),
and **Background tasks**, in any chat: the background shells of this
conversation and its subagents and workflows, with their status, latest
output, and Stop. Quitting agentex ends them. Agents are told to stop the local
servers they start, and to say when they leave one on; a server a command
detached with `&` isn't in the list, and quitting can't stop it. A click, or Tab and Enter, opens one at a time, upward; the
prompt keeps its place and the keyboard. In a low window, the closed cards make way
for a permission, question or plan until it is answered.

Permission, question and plan cards sit on top of the composer, numbered as
in ZCode: a permission card offers Allow, Allow for session, Always allow in
this project (when it applies) and Deny. A card takes focus when it appears,
so its keys answer it; focus goes back to the message box afterwards.

### Side pane (app)

⌘J, or an icon of the rail on the window's right edge, opens a pane beside
the conversation (drag its edge to resize, or double-click its title to
expand it over the conversation):

- **Files**: the project tree (respecting .gitignore); click a file to
  preview it with syntax highlighting. Clicking a path in a read/write/edit
  row of the transcript opens it here.
- **Terminal**: your shell, in the chat's folder.
- **Issues**: the project's GitHub issues.
- **Notifications**: what finished or started waiting on you while you
  weren't looking.
- **Usage**: opened from the sidebar instead; see
  [Subscription usage](#subscription-usage-app).

### Subscription usage (app)

A row at the foot of the sidebar shows, for each subscription you are signed
in to (Claude Code, Codex, Antigravity), the percentage **used** of its most
constrained limit, with a small dot from 90% on. A click opens **Usage** in
the side pane: every limit (5-hour, weekly, and those of a group of models)
with its percentage used, when it resets and when it was read, and a button
to read it again. When a read fails, or a limit started over since the last
one, the last value stays, marked as out of date.

agentex asks the official CLIs only (`claude`'s `get_usage`, `codex
app-server`'s `account/rateLimits/read`, `agy usage`): no prompt is sent, no
credentials are read, and the process ends with its answer. It asks when the
app starts, when the view opens, after a turn, and every 5 minutes while the
window is active; running Claude Code and Codex chats also report changes.

Project chat is told the usage of the models it may hand work to. It doesn't
choose one at 90% or more by itself, and says so in its reason. A model you
name is started as you asked, with a warning that gives the reset time.
Usage that isn't known never stops a hand-off, and a running chat is never
moved to another provider.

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
| `antigravity` | Antigravity (Google subscription) | `default` (also `gemini-4-neon`, `gemini-4-carbon`, `gemini-4-hydrogen`) |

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
plan mode), Claude's own subagents (its `Agent` tool) run as in Claude Code
with their tool calls under their row, `/compact` runs
Claude Code's own compaction, and nearing a usage limit shows a notice. Fork
and rewind are not available in these sessions; agentex's hooks, skills and
memory don't apply. The project's [checks](#project-checks) do: agentex runs
them when a Claude Code turn changed files (in a git repository; outside one
it can't tell) and sends a failure back as the next message, 3 failing rounds
at most.

Claude Code starts clean: none of your Claude Code settings files are read
(`--setting-sources ""`), so your Claude Code plugins, hooks and permission
rules stay out. The MCP servers it gets are agentex's (`[mcp_servers]` and
the enabled plugins', with `--strict-mcp-config`) and, if you turn them on,
[its own](#the-clis-own-mcp-servers); never claude.ai's connectors. Your
login, its built-in tools and the project's CLAUDE.md still apply. Your
Claude Code setup is untouched outside agentex.

Given a `claude.ai/artifact/…` link, Claude reads the design's exact source
with Claude Code's own artifact tools, in Project chat and in worktrees;
the [browser](#browser) stays for web pages and for checking the app against
the design. Reading and listing artifacts never asks. Anything else
(publishing, editing, sharing, deleting, commenting) shows a permission card
each time outside Full access, and Claude is told to do it only when you ask.
Saving an artifact's files outside a temp dir asks too, and Project chat
refuses it while its checkout is protected. The tools need a claude.ai login
that has artifacts; `CLAUDE_CODE_DISABLE_ARTIFACT=1` turns them off.

```sh
agentex --provider claude-code --model sonnet
```

### Antigravity: your Google subscription

The `antigravity` preset runs sessions on your Google (Gemini) subscription
through the official Antigravity CLI, `agy`, unmodified: install it and sign
in with `agy login` (your default profile; one Google account). agentex
never reads or stores Google credentials; it drives `agy acp` over the
[Agent Client Protocol](https://agentclientprotocol.com) (a generic ACP
client other ACP agents can reuse), so Antigravity runs the agent loop and
its own tools while agentex shows the transcript, diffs and permission
cards. `model = "default"` keeps Antigravity's own choice; the effort is its
thinking level (`low` to `xhigh`), and both switch mid-session without a
restart. More models (Orchestrator, Claude on the Google quota) can be
listed and enabled in Settings. `base_url` is the executable (`agy`).
Sessions resume Antigravity's conversation (`session/load`); one it no
longer has starts afresh with the chat's history. Full access runs `agy` in
its `default` mode so agentex answers every request, allowing them all;
agentex's MCP servers are passed to it next to
[its own](#the-clis-own-mcp-servers), `/compact`
runs its own compaction, and the project's checks run as for Claude Code.
Fork and rewind are not available. Settings › Models shows whether `agy` is
installed and signed in, and how much of the account's 5-hour and weekly
limits is used (`agy usage`).

```sh
agentex --provider antigravity --model gemini-4-carbon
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

### Resource signals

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

#### The CLIs' own MCP servers

Claude Code, Codex and Antigravity can also use the MCP servers you set up
in them (stdio and HTTP), next to agentex's, in Project chat and in
worktrees. Each CLI only gets its own, connects to them itself and keeps
their credentials: agentex has no sign-in or token storage for them. The
other engines use agentex's servers only.

```toml
[inherit_mcp]          # also in Settings › MCP servers; these are the defaults
claude_code = false
codex = true
```

These switches apply to Claude Code and Codex from the next message on.
Antigravity always loads its own configuration and installed plugins.
Manage those servers in Antigravity. agentex starts `agy acp` with its
usual data directory and never links or synchronizes files in `~/.gemini`.

| | Your servers | The project's servers | Sign in |
|---|---|---|---|
| Claude Code | `claude mcp add` (user and local scope) | `.mcp.json` | `claude mcp login <name>` |
| Codex | `~/.codex/config.toml` | `.codex/config.toml`, if Codex trusts the project | `codex mcp login <name>` |
| Antigravity | `~/.gemini/config/mcp_config.json` | `mcp_config.json` in `.agents/`, and its plugins | `/mcp` in `agy` |

**A project's servers wait for your approval**, in Settings › MCP servers or
with `/mcp approve <name>` in the terminal (both show what it would run), even if the CLI trusts the
folder: a checkout's files must not start commands or use credentials on
their own. An approval is for that exact definition and CLI, and holds in
all of the project's worktrees; if a branch changes the definition, that one
waits again. It covers the definition, not the scripts it runs. Approvals are
kept in `~/.local/share/agentex/mcp-approvals.json`.

Servers disabled in Claude Code or Codex stay off. agentex's servers win a name both
have, and `agentex` and `claude-artifacts` are reserved. In Claude Code, a
local server wins over the project's, and that one, once approved, over a
user's.

Calls follow the chat's mode and [permission rules](#permission-rules) like
those to agentex's servers, whatever the CLI's own settings approve
beforehand (Codex's `approval_mode` included). Project chat refuses the
tools their server marks as writing. The ones a Codex server marks
`readOnlyHint` run without asking, unless a rule says otherwise.

Settings and `/mcp` show the servers with their status. One that is down or
needs you to sign in is reported once and doesn't stop the chat; Claude Code
tries it again with each message (every 10 minutes one that doesn't answer),
Codex when its process starts again. Secrets in definitions aren't logged or
passed in arguments, and what looks like one isn't shown. A project's
definition is shown whole for you to decide, but for literal values of
variables and headers named like secrets.

What each CLI doesn't allow:

- **claude.ai connectors** are never loaded, and there is no setting for it.
  Claude Code's artifact tools keep working.
- **Claude Code** doesn't say when a tool has `readOnlyHint: false` alone, so
  Project chat refuses only the ones marked `destructiveHint`. A server that
  accepts the connection and never answers holds the first message for 30 s.
- **Codex** servers that come from Codex's plugins are not covered by the
  switch. A Codex too old to list its servers doesn't start if some must be
  left out.
- **Antigravity** can't skip individual servers. agentex blocks startup until
  you approve every project server and resolve any blocked entries, including
  reserved names and claude.ai connectors. Antigravity also starts servers
  marked `disabled`, hiding their tools, and reports
  neither their status nor which tools write, so Project chat can't refuse
  those.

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

When the agent ends a turn that changed files, agentex runs them in
order in the project directory. If one fails, its exit status and the end of
its output (stdout and stderr together) go back to the model and the turn
goes on; after 3 failing rounds in one turn agentex stops and shows you what
still fails, and the model is told with your next prompt. A turn that changed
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
`.codex-plugin/plugin.json`) bundling skills, commands, hooks and MCP
servers (agents in a plugin are ignored, with a warning). Only local plugins, no marketplace: agentex loads every folder in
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

### Memory

As in ZCode, the agent keeps a persistent file-based memory per project in
`~/.local/share/agentex/memories/projects/<folder>-<hash>/memory/`: one
Markdown file per fact (frontmatter `name`, `description`, `metadata.type`:
user, feedback, project or reference) and a `MEMORY.md` index with one line
per memory. The session context explains how to use it and carries the index
(its first 200 lines and 25 KB), so what was saved in one session is known in
the next. The agent saves memories with the ordinary write and edit tools;
Markdown files in that directory are written without asking, even in plan
mode, unless a deny or ask rule matches.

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
