//! agentex desktop app: a minimal GPUI front end for agentex-core.

mod attention;
mod cards;
mod composer;
mod draft;
mod fonts;
mod icons;
mod issues;
mod keep_current;
mod launch;
mod notifications;
mod notify;
mod popup;
mod providers;
mod settings;
mod side;
mod sidebar;
mod snapshot;
mod status_card;
mod style;
mod subagents;
mod task_worktree;
mod terminal;
mod transcript;
mod update;
mod worktree;
mod worktree_chat;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;

use agentex_core::{
    Agent, AgentEvent, Command, Config, Decision, Followup, Mode, Prompt, ProviderConfig, Session,
    SessionHandle,
    ask::{Answers, Question},
    checkpoint::Scope,
    compact,
    config::Appearance,
    diff, followup,
    hooks::Hooks,
    image::{self as images, ImageSource},
    mcp::Mcp,
    message::{Block, Message, Role, Usage},
    permissions::Permissions,
    plan::PlanReply,
    session::{self, SessionMeta},
    slash,
    tools::{self, Todo},
};
use gpui_kit::component::{
    ActiveTheme, Disableable, Icon, IconName, Sizable,
    button::{Button, ButtonVariants},
    diff::{Diff, DiffFile, DiffState},
    h_flex,
    input::{Input, InputContent, InputEvent, InputState, Textarea, TextareaState},
    menu::{DropdownMenu, PopupMenuItem},
    popover::Popover,
    scroll::ScrollableElement,
    spinner::Spinner,
    text::{TextView, TextViewState},
    theme::{Theme, ThemeMode},
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;
use tokio::sync::oneshot;

use crate::style::{IconSize, Palette, TypeExt};
use crate::transcript::StatusItem;
use agentex_core::status::StatusReport;
use cards::{PendingPermission, PendingPlan, PendingQuestions, PermissionReply};
use composer::{Attached, Queued};
use settings::{SettingsEvent, SettingsView};
use transcript::{DiffView, Item, first_lines, items_from_history, preview};

actions!(
    agentex,
    [
        Stop,
        CycleMode,
        NewSession,
        NewWorktreeTask,
        OpenFolder,
        CardNext,
        CardPrev,
        Deny,
        SkipQuestions,
        KeepPlanning,
        ToggleSidebar,
        ToggleSidePane,
        CloseSidePane,
        ToggleTerminal,
        GoBack,
        GoForward,
        PopupUp,
        PopupDown,
        PopupPick,
        PopupClose
    ]
);

/// How far from the end of the transcript, in pixels, still counts as
/// following it: new output keeps it scrolled to the end.
const FOLLOW_SLACK: f32 = 48.;

/// Whether a transcript is scrolled to (or near) its end.
pub(crate) fn at_bottom(scroll: &ScrollHandle) -> bool {
    let max = scroll.max_offset().y;
    let offset = -scroll.offset().y;
    max - offset <= px(FOLLOW_SLACK)
}

/// The window's key context, the chat composer's and the permission card's.
const APP_CONTEXT: &str = "Agentex";
const COMPOSER_CONTEXT: &str = "Composer";
const PERMISSION_CONTEXT: &str = "Permission";
/// The question card's, which has a text field for a typed answer.
const QUESTION_CONTEXT: &str = "Question";
/// The plan approval card's, which also has a text field.
const PLAN_CONTEXT: &str = "Plan";
/// Added to the composer's while its `/` or `@` popup shows.
const POPUP_CONTEXT: &str = "Popup";

/// The permission rules for `cwd`. A broken config file is reported and,
/// since its deny rules can't be honored, every tool call asks until it is
/// fixed.
fn load_permissions(cwd: &std::path::Path) -> (Permissions, Option<String>) {
    match Permissions::load(cwd) {
        Ok(p) => (p, None),
        Err(e) => (
            Permissions::from_lists(&[], &[], &["*"]).unwrap_or_default(),
            Some(format!(
                "permission rules not loaded, so every tool call will ask: {e:#}"
            )),
        ),
    }
}

/// The hooks for `cwd`; a broken config file is reported and runs none.
fn load_hooks(cwd: &std::path::Path) -> (Hooks, Option<String>) {
    match Hooks::load(cwd) {
        Ok(h) => (h, None),
        Err(e) => (Hooks::default(), Some(format!("hooks not loaded: {e:#}"))),
    }
}

/// The appearance setting, for the system appearance observer.
struct Look(Appearance);

impl Global for Look {}

/// Applies the appearance setting: the system's look, or a fixed one.
fn apply_appearance(look: Appearance, window: &mut Window, cx: &mut App) {
    cx.set_global(Look(look));
    match look {
        Appearance::System => Theme::sync_system_appearance(Some(window), cx),
        Appearance::Light => Theme::change(ThemeMode::Light, Some(window), cx),
        Appearance::Dark => Theme::change(ThemeMode::Dark, Some(window), cx),
    }
    style::apply_component_theme(cx);
    window.refresh();
}

fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("escape", Stop, Some(APP_CONTEXT)),
        KeyBinding::new("shift-tab", CycleMode, Some(APP_CONTEXT)),
        // The composer's textarea outdents on shift-tab; this, bound later, wins.
        KeyBinding::new("shift-tab", CycleMode, Some("Composer > Input")),
        KeyBinding::new("cmd-n", NewSession, Some(APP_CONTEXT)),
        KeyBinding::new("cmd-shift-n", NewWorktreeTask, Some(APP_CONTEXT)),
        KeyBinding::new("cmd-o", OpenFolder, Some(APP_CONTEXT)),
        KeyBinding::new("cmd-b", ToggleSidebar, Some(APP_CONTEXT)),
        KeyBinding::new("cmd-j", ToggleSidePane, Some(APP_CONTEXT)),
        // Inside the drawer; the terminal keeps Esc for the shell.
        KeyBinding::new("escape", CloseSidePane, Some(side::SIDE_CONTEXT)),
        KeyBinding::new("ctrl-`", ToggleTerminal, Some(APP_CONTEXT)),
        KeyBinding::new("cmd-[", GoBack, Some(APP_CONTEXT)),
        KeyBinding::new("cmd-]", GoForward, Some(APP_CONTEXT)),
        // Digits, arrows and Enter on a card: AgentexApp::card_key.
        KeyBinding::new("tab", CardNext, Some(PERMISSION_CONTEXT)),
        KeyBinding::new("shift-tab", CardPrev, Some(PERMISSION_CONTEXT)),
        KeyBinding::new("tab", CardNext, Some(QUESTION_CONTEXT)),
        KeyBinding::new("shift-tab", CardPrev, Some(QUESTION_CONTEXT)),
        KeyBinding::new("tab", CardNext, Some(PLAN_CONTEXT)),
        KeyBinding::new("shift-tab", CardPrev, Some(PLAN_CONTEXT)),
        KeyBinding::new("escape", Deny, Some(PERMISSION_CONTEXT)),
        KeyBinding::new("escape", SkipQuestions, Some(QUESTION_CONTEXT)),
        KeyBinding::new("escape", KeepPlanning, Some(PLAN_CONTEXT)),
        // The popup over the composer; Enter picks too (AgentexApp::new). Bound
        // after the textarea's own keys, so these win.
        KeyBinding::new("up", PopupUp, Some("Popup > Input")),
        KeyBinding::new("down", PopupDown, Some("Popup > Input")),
        KeyBinding::new("ctrl-p", PopupUp, Some("Popup > Input")),
        KeyBinding::new("ctrl-n", PopupDown, Some("Popup > Input")),
        KeyBinding::new("tab", PopupPick, Some("Popup > Input")),
        KeyBinding::new("escape", PopupClose, Some("Popup > Input")),
    ]);
}

struct AgentexApp {
    rt: tokio::runtime::Handle,
    config: Config,
    provider: ProviderConfig,
    cwd: PathBuf,
    /// MCP servers, running in `cwd`; restarted when the folder changes.
    mcp: Option<Arc<Mcp>>,
    mode: Mode,
    session: SessionHandle,
    session_id: String,
    /// Every saved session, for the sidebar; re-read when one changes.
    sessions: Vec<SessionMeta>,
    sidebar_open: bool,
    sidebar_width: Pixels,
    /// Sessions `/clear` moved to History, as saved.
    archived: std::collections::HashSet<String>,
    /// Whether the sidebar's History section is open.
    history_open: bool,
    /// Folders the task list leaves out, as saved; a folder comes back when
    /// it is opened or a task is made in it.
    hidden_folders: Vec<PathBuf>,
    /// Filesystem-derived linked-worktree grouping; no git per render.
    worktrees: worktree::WorktreeMap,
    /// Canonical hidden-folder keys, computed with the worktree refresh.
    project_hidden: std::collections::HashSet<PathBuf>,
    /// The header's read-only branch popover, while open.
    git_menu: Option<Entity<InputState>>,
    git_menu_open: bool,
    /// The composer's two-pane model and reasoning effort popover.
    model_picker_open: bool,
    model_search: Option<Entity<InputState>>,
    model_provider_filter: Option<String>,
    model_scroll: ScrollHandle,
    git_snapshot: Option<worktree::GitSnapshot>,
    git_loading: bool,
    git_cwd: Option<PathBuf>,
    git_header: Option<(PathBuf, worktree::GitHeader)>,
    /// Per folder, whether the user lets a session on its project's main
    /// checkout change files (`local_edits`), for the composer's chip; read
    /// once per folder, again after a settings change.
    local_edits: std::cell::RefCell<std::collections::HashMap<PathBuf, bool>>,
    /// Per folder, whether it is its project's main checkout (see
    /// `local_read_only`); read once per folder.
    main_checkout: std::cell::RefCell<std::collections::HashMap<PathBuf, bool>>,
    git_header_pending: bool,
    git_menu_pending: bool,
    /// Tasks deleted while their agent still worked: a cancelled turn saves
    /// the session when it ends, so the file goes once it has, and the task
    /// stays out of the list meanwhile.
    deleting: std::collections::HashSet<String>,
    /// "New worktree" picked in the open fresh task's composer.
    worktree_draft: Option<task_worktree::WorktreeDraft>,
    /// Issues whose worktree chat a start_worktree call is making, by
    /// project and issue, with the calls waiting to hear of it.
    issue_starts: std::collections::HashMap<(PathBuf, u64), Vec<worktree_chat::StartReply>>,
    /// Task worktrees being checked or removed by Delete.
    ending: std::collections::HashSet<PathBuf>,
    /// Claude Code subagents' worktrees in the listed projects, and the
    /// branches they left, as last read (see `subagents`).
    subagent_worktrees: Vec<subagents::SubagentWorktree>,
    /// The subagent tasks of the live conversations, by task id.
    subagent_tasks: std::collections::HashMap<String, subagents::LiveTask>,
    /// Reads both again now and then.
    subagent_watch: Option<Task<()>>,
    /// The task search field, while it is open.
    sidebar_search: Option<Entity<InputState>>,
    /// The session being renamed in the sidebar, and its name field.
    renaming: Option<(String, Entity<InputState>)>,
    /// Sessions to go back and forward to, most recent last.
    nav_back: Vec<String>,
    nav_forward: Vec<String>,
    /// A press on an empty part of a top row: moving now moves the window.
    window_drag: bool,
    /// Review, Files and Tasks, on the right of the conversation.
    side: side::SidePane,
    /// The `/` or `@` popup over the composer.
    popup: Option<popup::Popup>,
    popup_data: popup::PopupData,
    /// The settings view, shown instead of the conversation when `Some`.
    settings: Option<Entity<SettingsView>>,
    items: Vec<Item>,
    todos: Vec<Todo>,
    usage: Usage,
    /// When the running turn started, for "Worked for …".
    turn_started: Option<std::time::Instant>,
    /// Tool groups opened by a click, by their first item.
    expanded_groups: std::collections::HashSet<usize>,
    /// The one timer that moves a waiting follow-up's "… (12m)".
    queued_tick: Option<Task<()>>,
    /// Tokens the conversation takes in the context window now.
    context_tokens: u64,
    /// The context window the engine reported; `None` takes the provider's.
    context_window: Option<u64>,
    /// What the context holds, by source (none from the Claude Code engine).
    context_breakdown: agentex_core::breakdown::Breakdown,
    /// The composer's placeholder: it differs on the home screen.
    placeholder: &'static str,
    running: bool,
    /// Permission requests in arrival order; the first is shown. Background
    /// agents can ask while the main turn does, or after it ended.
    pending: VecDeque<PendingPermission>,
    /// The checkpoint whose rewind choices are showing.
    rewind_menu: Option<u32>,
    /// What to put in the composer at the next render: a rewound prompt, or
    /// the draft of the chat just opened. A parked chat keeps its draft here.
    restore_input: Option<InputContent>,
    /// Images pasted or dropped into the composer.
    attachments: Vec<Attached>,
    /// The unsent prompts of the chats that are neither open nor parked.
    drafts: draft::Drafts,
    /// How messages sent while a turn runs are delivered.
    followup: Followup,
    /// Those messages, oldest first, until they are sent.
    queued: Vec<Queued>,
    questions: Option<PendingQuestions>,
    plan: Option<PendingPlan>,
    /// Holds focus while a permission or question card waits, so its keys
    /// answer it.
    permission_focus: FocusHandle,
    /// The side pane's drawer, so Esc inside it closes it.
    side_focus: FocusHandle,
    /// The window itself: holds the keys while nothing that takes them
    /// shows (Settings open), so the app's shortcuts keep working.
    root_focus: FocusHandle,
    /// Set when another conversation opens: render closes a drawer that
    /// covers the whole panel, so the user sees it and can type in it.
    reveal_conversation: bool,
    /// Set when a permission card arrives; render moves focus to it.
    focus_permission: bool,
    /// The highlighted option of the card on top.
    card_row: usize,
    /// Whether the running turn hit an error, for its notice.
    turn_failed: bool,
    /// Whether the todo panel shows the whole list.
    todos_open: bool,
    input: Entity<TextareaState>,
    scroll: ScrollHandle,
    status_card_id: u64,
    /// Tells the open conversation's events from parked ones'.
    token: u64,
    next_token: u64,
    events: Task<()>,
    /// Conversations left while they worked (or waited on a card): they go
    /// on in the background and come back when opened again.
    parked: Vec<Conv>,
    /// Finds and installs new releases; Settings › About shares it.
    updater: Entity<update::Updater>,
    /// Finished turns the user wasn't looking at, behind the bell.
    inbox: notify::Inbox,
    sounds: notify::Player,
    /// How each task's last turn ended, until its next one starts.
    turn_ends: std::collections::HashMap<String, attention::TurnEnd>,
    /// The state each task was last seen in, to notice when one starts
    /// needing the user.
    attention: std::collections::HashMap<String, Option<attention::Status>>,
    /// The pull requests of task branches.
    prs: attention::PrCache,
    /// Task branches kept current with main, and those that conflict.
    main_sync: keep_current::MainSync,
    /// Finished turns whose notice waits for their branch's pull request to
    /// be read again, and since when.
    held: std::collections::HashMap<String, std::time::Instant>,
    /// The tasks that need the user, computed once per frame for the
    /// sidebar and the bell.
    needing: Vec<(String, attention::Status)>,
    /// Whether the window is the active one, so the user can see it.
    window_active: bool,
    _subscriptions: Vec<Subscription>,
}

/// One conversation's state. The open one lives in `AgentexApp`'s fields of
/// the same names; `AgentexApp::swap_conv` trades them with a parked one.
struct Conv {
    token: u64,
    session: SessionHandle,
    events: Task<()>,
    session_id: String,
    provider: ProviderConfig,
    cwd: PathBuf,
    mcp: Option<Arc<Mcp>>,
    mode: Mode,
    items: Vec<Item>,
    todos: Vec<Todo>,
    usage: Usage,
    turn_started: Option<std::time::Instant>,
    expanded_groups: std::collections::HashSet<usize>,
    context_tokens: u64,
    context_window: Option<u64>,
    context_breakdown: agentex_core::breakdown::Breakdown,
    running: bool,
    pending: VecDeque<PendingPermission>,
    rewind_menu: Option<u32>,
    restore_input: Option<InputContent>,
    attachments: Vec<Attached>,
    queued: Vec<Queued>,
    questions: Option<PendingQuestions>,
    plan: Option<PendingPlan>,
    card_row: usize,
    focus_permission: bool,
    turn_failed: bool,
}

impl Conv {
    /// Whether leaving it would cut work short or leave a card unanswered.
    fn busy(&self) -> bool {
        self.running
            || !self.pending.is_empty()
            || self.questions.is_some()
            || self.plan.is_some()
            || !self.queued.is_empty()
            || self.session.background_busy()
    }
}

impl AgentexApp {
    fn new(
        rt: tokio::runtime::Handle,
        cwd: PathBuf,
        initial_prompt: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let config = Config::load().unwrap_or_else(|e| {
            eprintln!("config error: {e:#}");
            std::process::exit(1)
        });
        let provider = config.provider(None).expect("default provider");
        let hidden_folders = launch::hidden_folders();
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(2, 10)
                .submit_on_enter(true)
        });
        let subscription = cx.subscribe_in(
            &input,
            window,
            |this, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::PressEnter { shift: false, .. } => match &this.popup {
                    Some(p) if !p.entries.is_empty() => this.pick_popup(p.row, window, cx),
                    _ => this.submit(window, cx),
                },
                InputEvent::Change => this.update_popup(cx),
                // The composer's ring lifts while it has the keys.
                InputEvent::Focus | InputEvent::Blur => cx.notify(),
                _ => {}
            },
        );
        input.update(cx, |s, cx| s.focus(window, cx));

        let mcp = Mcp::start(&rt, &config.mcp_servers, &cwd);
        let (permissions, rules_error) = load_permissions(&cwd);
        let (hooks, hooks_error) = load_hooks(&cwd);
        let mut agent = Agent::new(provider.clone(), cwd.clone());
        // New sessions start in the mode Settings saved.
        let mode = config.default_mode;
        agent.set_mode(mode);
        let agent = agent
            .with_mcp(mcp.clone())
            .with_web_search(config.web_search.clone())
            .with_memory(config.memory)
            .with_permissions(permissions)
            .with_hooks(hooks);
        let session_id = agent.session_id.clone();
        let (session, events) = Self::start_session(&rt, agent, 1, cx);
        let followup = config.followup;
        let updater = {
            let (rt, auto) = (rt.clone(), config.check_updates);
            cx.new(|cx| update::Updater::new(rt, auto, cx))
        };
        let updater_sub = cx.observe(&updater, |_, _, cx| cx.notify());
        let activation = cx.observe_window_activation(window, |this, window, cx| {
            this.window_active = window.is_window_active();
            if this.window_active {
                this.mark_open_read(cx);
            }
        });
        let mut this = Self {
            rt,
            config,
            provider,
            cwd,
            mcp,
            mode,
            session,
            session_id,
            sessions: session::list(None),
            sidebar_open: true,
            sidebar_width: style::SIDEBAR_WIDTH,
            archived: sidebar::archived_sessions(),
            history_open: false,
            hidden_folders,
            worktrees: Default::default(),
            project_hidden: Default::default(),
            git_menu: None,
            git_menu_open: false,
            model_picker_open: false,
            model_search: None,
            model_provider_filter: None,
            model_scroll: ScrollHandle::new(),
            git_snapshot: None,
            git_loading: false,
            git_cwd: None,
            git_header: None,
            local_edits: Default::default(),
            main_checkout: Default::default(),
            git_header_pending: false,
            git_menu_pending: false,
            deleting: Default::default(),
            worktree_draft: None,
            issue_starts: Default::default(),
            ending: Default::default(),
            subagent_worktrees: Vec::new(),
            subagent_tasks: Default::default(),
            subagent_watch: None,
            sidebar_search: None,
            renaming: None,
            nav_back: Vec::new(),
            nav_forward: Vec::new(),
            window_drag: false,
            side: Default::default(),
            settings: None,
            items: rules_error
                .into_iter()
                .chain(hooks_error)
                .map(Item::Error)
                .collect(),
            status_card_id: 0,
            todos: Vec::new(),
            usage: Usage::default(),
            context_tokens: 0,
            context_window: None,
            context_breakdown: Default::default(),
            turn_started: None,
            expanded_groups: Default::default(),
            queued_tick: None,
            placeholder: "",
            running: false,
            pending: VecDeque::new(),
            rewind_menu: None,
            restore_input: None,
            attachments: Vec::new(),
            drafts: Default::default(),
            followup,
            queued: Vec::new(),
            questions: None,
            plan: None,
            permission_focus: cx.focus_handle(),
            side_focus: cx.focus_handle(),
            root_focus: cx.focus_handle(),
            reveal_conversation: false,
            focus_permission: false,
            card_row: 0,
            turn_failed: false,
            todos_open: false,
            popup: None,
            popup_data: Default::default(),
            input,
            scroll: ScrollHandle::new(),
            token: 1,
            next_token: 1,
            events,
            parked: Vec::new(),
            updater,
            inbox: Default::default(),
            sounds: Default::default(),
            turn_ends: Default::default(),
            attention: Default::default(),
            prs: Default::default(),
            main_sync: Default::default(),
            needing: Vec::new(),
            held: Default::default(),
            window_active: true,
            _subscriptions: vec![subscription, updater_sub, activation],
        };
        let git_menu =
            cx.new(|cx| InputState::new(window, cx).placeholder("Filter branches and paths"));
        let sub = cx.subscribe(&git_menu, |_, _, _: &InputEvent, cx| cx.notify());
        this._subscriptions.push(sub);
        this.git_menu = Some(git_menu);
        let model_search = cx.new(|cx| InputState::new(window, cx).placeholder("Search models..."));
        let sub = cx.subscribe(&model_search, |_, _, _: &InputEvent, cx| cx.notify());
        this._subscriptions.push(sub);
        this.model_search = Some(model_search);
        this.refresh_sessions();
        this.watch_subagents(cx);
        this.watch_running_tasks(cx);
        let current = this.cwd.clone();
        this.unhide_project(&current, cx);
        // A project has one local chat, a worktree one agent: opening the
        // folder opens it.
        if let Some(id) = this.chat_of(&worktree::path_key(&current), false) {
            this.open_session(&id, cx);
        }
        this.watch_prs(cx);
        let deferred = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let _ = deferred.update(cx, |this, cx| this.refresh_git_header(cx));
        })
        .detach();
        if let Some(prompt) = initial_prompt {
            this.set_composer(prompt, window, cx);
            this.submit(window, cx);
        }
        this
    }

    fn start_session(
        rt: &tokio::runtime::Handle,
        agent: Agent,
        token: u64,
        cx: &mut Context<Self>,
    ) -> (SessionHandle, Task<()>) {
        let (session, mut rx) = SessionHandle::spawn(rt, agent);
        let task = cx.spawn(async move |this, cx| {
            while let Some(ev) = rx.recv().await {
                if this
                    .update(cx, |this, cx| this.dispatch(token, ev, cx))
                    .is_err()
                {
                    break;
                }
            }
        });
        (session, task)
    }

    /// Trades the open conversation's state with `c`'s.
    fn swap_conv(&mut self, c: &mut Conv) {
        macro_rules! swap {
            ($($f:ident),*) => { $(std::mem::swap(&mut self.$f, &mut c.$f);)* };
        }
        swap!(
            token,
            session,
            events,
            session_id,
            provider,
            cwd,
            mcp,
            mode,
            items,
            todos,
            usage,
            turn_started,
            expanded_groups,
            context_tokens,
            context_window,
            context_breakdown,
            running,
            pending,
            rewind_menu,
            restore_input,
            attachments,
            queued,
            questions,
            plan,
            card_row,
            focus_permission,
            turn_failed
        );
    }

    /// Hands an event to the conversation it came from: the open one, or a
    /// parked one, swapped in just for it.
    fn dispatch(&mut self, token: u64, ev: AgentEvent, cx: &mut Context<Self>) {
        if token == self.token {
            return self.on_event(ev, true, cx);
        }
        let Some(at) = self.parked.iter().position(|c| c.token == token) else {
            return;
        };
        let mut c = self.parked.swap_remove(at);
        self.swap_conv(&mut c);
        self.on_event(ev, false, cx);
        self.swap_conv(&mut c);
        self.parked.push(c);
    }

    /// The parked conversation of a session, if it was left working.
    pub(crate) fn parked(&self, id: &str) -> Option<&Conv> {
        self.parked.iter().find(|c| c.session_id == id)
    }

    /// Starts a fresh conversation (new folder or "New" button), in `cwd` or
    /// the open one's folder.
    fn reset(&mut self, cwd: Option<PathBuf>, cx: &mut Context<Self>) {
        self.reset_on(cwd, None, cx)
    }

    /// [`Self::reset`] on `provider`, else the model last used.
    fn reset_on(
        &mut self,
        cwd: Option<PathBuf>,
        provider: Option<ProviderConfig>,
        cx: &mut Context<Self>,
    ) {
        let cwd = cwd.unwrap_or_else(|| self.cwd.clone());
        let mcp = self.mcp_for(&cwd);
        // The model last used, in any chat (see `Config::save_last_used`).
        let provider = provider.unwrap_or_else(|| {
            Config::load()
                .and_then(|c| c.provider(None))
                .unwrap_or_else(|_| self.provider.clone())
        });
        let mut agent = Agent::new(provider.clone(), cwd);
        // The saved default: a mode picked in the composer was that
        // conversation's only.
        agent.set_mode(self.config.default_mode);
        self.install(agent, provider, mcp, cx);
    }

    /// The MCP servers for `cwd`: the open conversation's or a parked one's
    /// if they run there, else new ones.
    fn mcp_for(&self, cwd: &std::path::Path) -> Option<Arc<Mcp>> {
        std::iter::once(&self.mcp)
            .chain(self.parked.iter().map(|c| &c.mcp))
            .flatten()
            .find(|m| worktree::path_key(m.cwd()) == worktree::path_key(cwd))
            .cloned()
            .or_else(|| Mcp::start(&self.rt, &self.config.mcp_servers, cwd))
    }

    /// Opens a new agent in place of the open conversation, giving it the
    /// permission rules and hooks of its folder. The conversation left is
    /// parked if it still works, else cancelled and dropped.
    fn install(
        &mut self,
        agent: Agent,
        provider: ProviderConfig,
        mcp: Option<Arc<Mcp>>,
        cx: &mut Context<Self>,
    ) {
        let (permissions, rules_error) = load_permissions(&agent.cwd);
        let (hooks, hooks_error) = load_hooks(&agent.cwd);
        let agent = agent
            .with_mcp(mcp.clone())
            .with_web_search(self.config.web_search.clone())
            .with_memory(self.config.memory)
            .with_permissions(permissions)
            .with_hooks(hooks);
        let mut items =
            items_from_history(&agent.history, &agent.checkpoint_marks(), &agent.cwd, cx);
        items.extend(rules_error.into_iter().chain(hooks_error).map(Item::Error));
        self.next_token += 1;
        let token = self.next_token;
        let (session_id, cwd, mode) = (agent.session_id.clone(), agent.cwd.clone(), agent.mode);
        // Opened, or made here: a folder removed from the list comes back.
        self.unhide_project(&cwd, cx);
        let (todos, usage, context_tokens) =
            (agent.todos().to_vec(), agent.usage, agent.context_tokens);
        let (session, events) = Self::start_session(&self.rt, agent, token, cx);
        let mut conv = Conv {
            token,
            session,
            events,
            session_id,
            provider,
            cwd,
            mcp,
            mode,
            items,
            todos,
            usage,
            turn_started: None,
            expanded_groups: Default::default(),
            context_tokens,
            context_window: None,
            context_breakdown: Default::default(),
            running: false,
            pending: VecDeque::new(),
            rewind_menu: None,
            restore_input: None,
            attachments: Vec::new(),
            queued: Vec::new(),
            questions: None,
            plan: None,
            card_row: 0,
            focus_permission: false,
            turn_failed: false,
        };
        let (key, draft) = (self.draft_key(), self.take_draft(cx));
        self.swap_conv(&mut conv);
        self.leave(conv, key, draft);
        self.load_draft();
        self.after_switch(cx);
    }

    /// Parks the conversation just left, with its draft, if it still works;
    /// else ends it, and its draft waits under `key`.
    fn leave(&mut self, mut old: Conv, key: draft::DraftKey, draft: draft::Draft) {
        if old.busy() {
            old.restore_input = draft.content;
            old.attachments = draft.images;
            self.parked.push(old);
        } else {
            old.session.cancel();
            self.keep_draft(key, draft);
        }
    }

    /// What follows opening another conversation.
    fn after_switch(&mut self, cx: &mut Context<Self>) {
        self.inbox.mark_read(&self.session_id);
        // Seen now: a held "finished" notice has nothing left to say.
        self.held.remove(&self.session_id);
        self.forget_popup_files();
        self.focus_permission =
            !self.pending.is_empty() || self.questions.is_some() || self.plan.is_some();
        self.renaming = None;
        self.settings = None;
        self.git_menu_open = false;
        self.model_picker_open = false;
        self.git_snapshot = None;
        self.git_header = None;
        self.refresh_git_header(cx);
        self.watch_running_tasks(cx);
        self.reveal_conversation = true;
        if self.side.tree_root.as_deref() != Some(self.cwd.as_path()) {
            self.side.preview = None;
            self.side.open_dirs.clear();
        }
        if self.side.open {
            self.show_side_tab(self.side.tab, cx);
        }
        self.refresh_sessions();
        self.scroll.scroll_to_bottom();
        self.tick_queued(cx);
        cx.notify();
    }

    fn open_session(&mut self, id: &str, cx: &mut Context<Self>) {
        // Left while it worked: it comes back as it is now.
        if let Some(at) = self.parked.iter().position(|c| c.session_id == id) {
            let mut c = self.parked.remove(at);
            // Opened again: its folder comes back to the list if it was removed.
            let cwd = c.cwd.clone();
            self.unhide_project(&cwd, cx);
            let (key, draft) = (self.draft_key(), self.take_draft(cx));
            self.swap_conv(&mut c);
            self.leave(c, key, draft);
            // Never opened before (start_worktree made it): an empty composer.
            self.restore_input.get_or_insert_with(|| "".into());
            self.after_switch(cx);
            return;
        }
        let saved = match Session::load(id) {
            Ok(s) => s,
            Err(e) => {
                self.items.push(Item::Error(format!("{e:#}")));
                cx.notify();
                return;
            }
        };
        // Keep the session's provider and model if that provider still exists.
        let provider = slash::resumed_provider(&self.config, &saved, &self.provider);
        let mcp = self.mcp_for(&saved.cwd);
        self.install(Agent::resume(saved, provider.clone()), provider, mcp, cx);
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.input.read(cx).value().trim().to_string();
        if text.is_empty() && self.attachments.is_empty() {
            return;
        }
        // A conversation from History is only read.
        if self.read_only() {
            return;
        }
        // "New worktree": the prompt goes once the worktree is made.
        if self.worktree_draft().is_some() {
            self.create_task_worktree(text, window, cx);
            return;
        }
        // Main is being merged into this task's branch: the prompt stays in
        // the composer until that's done (a second or so).
        if let Some(why) = self.submit_blocked_by_main() {
            self.items.push(Item::Notice(why.into()));
            self.scroll.scroll_to_bottom();
            cx.notify();
            return;
        }
        // Said here, so the prompt and its images stay in the composer.
        if !self.attachments.is_empty() && !self.provider.supports_images() {
            self.items.push(Item::Error(format!(
                "{} ({}/{}). Remove the images, or pick a model with vision; set `images = true` in the provider's config if this one has it.",
                images::UNSUPPORTED,
                self.provider.name,
                self.provider.model
            )));
            self.scroll.scroll_to_bottom();
            cx.notify();
            return;
        }
        if self.attachments.is_empty() && slash::is_status(&text) {
            self.input.update(cx, |s, cx| s.set_value("", window, cx));
            self.show_status(cx);
            return;
        }
        // /mode, /model and /effort only change settings, so they run mid-turn too;
        // /help, /plugins and /skill (without a name) only show or save text.
        let command = text.split_whitespace().next().unwrap_or("");
        let plugins = slash::plugins_args(&text).map(str::to_string);
        if self.attachments.is_empty()
            && (command == "/help" || slash::is_skill_list(&text) || plugins.is_some())
        {
            let reply = if command == "/help" {
                slash::help(slash::Client::App, &text["/help".len()..], &self.cwd)
            } else if let Some(args) = &plugins {
                agentex_core::plugins::command(args)
            } else {
                slash::skills(&self.cwd)
            };
            self.input.update(cx, |s, cx| s.set_value("", window, cx));
            self.items.push(Item::Notice(reply));
            self.scroll.scroll_to_bottom();
            cx.notify();
            return;
        }
        if self.attachments.is_empty()
            && matches!(command, "/mode" | "/model" | "/effort" | "/variant")
        {
            let args = &text[command.len()..];
            let reply = if command == "/mode" {
                let r = slash::mode(self.mode, args);
                if let Some(m) = r.switch {
                    self.switch_mode(m);
                }
                r.text
            } else if command != "/model" {
                let r = slash::effort(&self.provider, args);
                if let Some(p) = r.switch {
                    if let Ok(c) = Config::load() {
                        self.config = c;
                    }
                    self.provider = p.clone();
                    self.session.send(Command::SetProvider(p));
                }
                r.text
            } else {
                if let Ok(c) = Config::load() {
                    self.config = c;
                }
                let r = slash::model(&self.config, &self.provider, args);
                if let Some(p) = r.switch {
                    if let Ok(c) = Config::load() {
                        self.config = c;
                    }
                    self.provider = p.clone();
                    self.session.send(Command::SetProvider(p));
                }
                r.text
            };
            self.input.update(cx, |s, cx| s.set_value("", window, cx));
            self.items.push(Item::Notice(reply));
            self.scroll.scroll_to_bottom();
            cx.notify();
            return;
        }
        if self.running {
            if self.attachments.is_empty()
                && [
                    "/new",
                    "/clear",
                    "/fork",
                    "/compact",
                    "/resume",
                    "/continue",
                ]
                .contains(&command)
            {
                self.items.push(Item::Error(format!(
                    "{command} can't run while the agent works; wait for the turn to end, or Stop it"
                )));
                self.scroll.scroll_to_bottom();
                cx.notify();
                return;
            }
            self.input.update(cx, |s, cx| s.set_value("", window, cx));
            let attachments = std::mem::take(&mut self.attachments);
            // More work in this folder: it comes back to the list if it was
            // removed from it.
            let cwd = self.cwd.clone();
            self.unhide_project(&cwd, cx);
            let pending = self.session.follow_up(
                Prompt {
                    text: text.clone(),
                    images: attachments.iter().map(|a| a.source.clone()).collect(),
                },
                self.followup,
            );
            self.queued.push(Queued {
                id: pending.id,
                text,
                attachments,
                mode: pending.mode,
            });
            self.tick_queued(cx);
            cx.notify();
            return;
        }
        if self.attachments.is_empty() {
            if matches!(text.as_str(), "/new" | "/clear") {
                self.input.update(cx, |s, cx| s.set_value("", window, cx));
                self.clear_to_history(cx);
                return;
            }
            if matches!(command, "/resume" | "/continue") {
                let args = &text[command.len()..];
                match slash::resume(&command[1..], args, &self.cwd, &self.session_id) {
                    Ok(target) => {
                        self.input.update(cx, |s, cx| s.set_value("", window, cx));
                        match target {
                            slash::ResumeTarget::Pick => {
                                self.settings = None;
                                self.sidebar_open = true;
                                self.refresh_sessions();
                                self.items.push(Item::Notice(
                                    "Pick a task in the sidebar to resume it".into(),
                                ));
                                cx.notify();
                            }
                            slash::ResumeTarget::Id(id) => self.open_session(&id, cx),
                        }
                    }
                    Err(text) => {
                        self.items.push(Item::Notice(text));
                        self.scroll.scroll_to_bottom();
                        cx.notify();
                    }
                }
                return;
            }
            if text == "/fork" || text.starts_with("/fork ") {
                let id = match text["/fork".len()..].trim() {
                    "" | "latest" => Ok(None),
                    a => a.parse::<u32>().map(Some),
                };
                match id {
                    Ok(id) => {
                        self.input.update(cx, |s, cx| s.set_value("", window, cx));
                        // A task made in this folder: it comes back to the
                        // list if it was removed from it.
                        let cwd = self.cwd.clone();
                        self.unhide_project(&cwd, cx);
                        self.session.send(Command::Fork(id));
                    }
                    Err(_) => self.items.push(Item::Error(
                        "usage: /fork [latest|ID]; or open a prompt's rewind menu and pick Fork from here"
                            .into(),
                    )),
                }
                self.scroll.scroll_to_bottom();
                cx.notify();
                return;
            }
        }
        self.input.update(cx, |s, cx| s.set_value("", window, cx));
        if command == "/compact" && self.attachments.is_empty() {
            let args = text.trim()["/compact".len()..].trim();
            self.running = true;
            self.session.send(Command::Compact(
                (!args.is_empty()).then(|| args.to_string()),
            ));
            cx.notify();
            return;
        }
        let attached = std::mem::take(&mut self.attachments);
        // A task made in this folder: it comes back to the list if it was
        // removed from it.
        let cwd = self.cwd.clone();
        self.unhide_project(&cwd, cx);
        self.items.push(Item::User {
            text: text.clone().into(),
            images: attached.iter().map(|a| a.preview.clone()).collect(),
            checkpoint: None,
            elapsed: None,
            show_work: false,
        });
        self.turn_started = Some(std::time::Instant::now());
        self.rewind_menu = None;
        self.running = true;
        self.session.send(Command::Prompt(Prompt {
            text,
            images: attached.into_iter().map(|a| a.source).collect(),
        }));
        // New chats start on the model last used.
        if let Err(e) = Config::save_last_used(&self.provider) {
            eprintln!("could not save the model last used: {e:#}");
        }
        // A new task shows in the sidebar at once, so it can be left and
        // gone back to while it works.
        self.refresh_sessions();
        self.scroll.scroll_to_bottom();
        cx.notify();
    }

    /// Adds an image to the composer and inserts its `[Image #N]` reference at
    /// the cursor, or reports why it couldn't be attached.
    fn attach(
        &mut self,
        image: anyhow::Result<ImageSource>,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match image.and_then(|source| {
            let preview = preview(&source).ok_or_else(|| anyhow::anyhow!("cannot show it"))?;
            Ok(Attached {
                source,
                preview,
                name: name.clone().into(),
            })
        }) {
            Ok(a) => {
                self.attachments.push(a);
                let num = self.attachments.len();
                self.insert_image_reference(num, window, cx);
            }
            Err(e) => self
                .items
                .push(Item::Error(format!("Could not attach {name}: {e:#}"))),
        }
        cx.notify();
    }

    /// Takes a paste holding images or image files; `false` leaves the rest
    /// (text, other files) to the composer.
    fn paste(&mut self, item: &ClipboardItem, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let mut took = false;
        for entry in item.entries() {
            match entry {
                ClipboardEntry::Image(image) => {
                    let source = images::from_bytes(image.bytes.clone());
                    self.attach(source, "Pasted image".into(), window, cx);
                    took = true;
                }
                ClipboardEntry::ExternalPaths(paths) => {
                    for path in paths.paths() {
                        if images::is_image_path(path) {
                            self.attach_file(path, window, cx);
                            took = true;
                        }
                    }
                }
                ClipboardEntry::String(_) => {}
            }
        }
        took
    }

    fn attach_file(&mut self, path: &std::path::Path, window: &mut Window, cx: &mut Context<Self>) {
        let name = path.file_name().map_or_else(
            || path.display().to_string(),
            |n| n.to_string_lossy().into(),
        );
        self.attach(images::load(path), name, window, cx);
    }

    /// Files dropped on the composer: images are attached, other paths are
    /// typed in.
    fn drop_paths(&mut self, paths: &ExternalPaths, window: &mut Window, cx: &mut Context<Self>) {
        let mut typed = Vec::new();
        for path in paths.paths() {
            if images::is_image_path(path) {
                self.attach_file(path, window, cx);
            } else {
                typed.push(path.display().to_string());
            }
        }
        if !typed.is_empty() {
            self.input.update(cx, |s, cx| {
                s.insert(format!("{} ", typed.join(" ")), window, cx)
            });
        }
        self.input.update(cx, |s, cx| s.focus(window, cx));
    }

    /// Whether the transcript is scrolled to (or near) its end.
    fn at_bottom(&self) -> bool {
        at_bottom(&self.scroll)
    }

    /// Runs `f` on the tool row of call `id`, wherever it is now: the open
    /// transcript or a parked conversation's.
    pub(crate) fn with_tool_item(&mut self, id: &str, mut f: impl FnMut(&mut Item)) {
        let is_call = |item: &Item| matches!(item, Item::Tool { id: tid, .. } if tid == id);
        let lists =
            std::iter::once(&mut self.items).chain(self.parked.iter_mut().map(|c| &mut c.items));
        for items in lists {
            if let Some(item) = items.iter_mut().rev().find(|item| is_call(item)) {
                f(item);
                return;
            }
        }
    }

    /// Applies an event to the open conversation's state. `open` is false for
    /// a parked one swapped in: the view on screen is another's, so it keeps
    /// its scroll, composer and side pane.
    fn on_event(&mut self, ev: AgentEvent, open: bool, cx: &mut Context<Self>) {
        let follow = open && at_bottom(&self.scroll);
        let ended = matches!(ev, AgentEvent::TurnEnded);
        // Streamed text and output change no task's state.
        let restate = !matches!(
            ev,
            AgentEvent::TextDelta(_) | AgentEvent::ThinkingDelta(_) | AgentEvent::ToolOutput { .. }
        );
        let mut live = transcript::Live {
            running: self.running,
            failed: self.turn_failed,
            started: self.turn_started.take(),
        };
        transcript::apply(&mut self.items, &mut live, &ev, cx);
        (self.running, self.turn_failed, self.turn_started) =
            (live.running, live.failed, live.started);
        // A mode switch may have answered a card: the call goes on.
        if !self.pending.is_empty() {
            self.drop_answered_cards();
        }
        match ev {
            AgentEvent::TurnStarted => self.note_turn(true),
            AgentEvent::FollowupSent { id, text, .. } => {
                let images = match self.queued.iter().position(|q| q.id == id) {
                    Some(at) => self
                        .queued
                        .remove(at)
                        .attachments
                        .into_iter()
                        .map(|a| a.preview)
                        .collect(),
                    None => Vec::new(),
                };
                self.items.push(Item::user(text, images));
                self.rewind_menu = None;
            }
            AgentEvent::FollowupsDropped(dropped) => {
                // Back into the composer, before whatever is typed there.
                let mut texts = Vec::new();
                for p in dropped {
                    if let Some(at) = self.queued.iter().position(|q| q.id == p.id) {
                        let q = self.queued.remove(at);
                        self.attachments.extend(q.attachments);
                    }
                    if !p.prompt.text.is_empty() {
                        texts.push(p.prompt.text);
                    }
                }
                // A parked chat's draft is in `restore_input`; the composer
                // holds the open one's.
                let typed = if open {
                    Some(self.composer_content(cx))
                } else {
                    self.restore_input.take()
                };
                let typed = typed.map(|c| c.text().trim().to_string());
                texts.extend(typed.filter(|t| !t.is_empty()));
                self.restore_input = Some(texts.join("\n\n").into());
            }
            AgentEvent::TextDelta(_)
            | AgentEvent::ThinkingDelta(_)
            | AgentEvent::ToolCall { .. }
            | AgentEvent::ToolOutput { .. }
            | AgentEvent::ToolResult { .. }
            | AgentEvent::Notice(_)
            | AgentEvent::Retrying { .. }
            | AgentEvent::Error(_)
            | AgentEvent::Compacted { .. } => {}
            AgentEvent::PermissionRequest {
                tool,
                summary,
                diff,
                allow_always,
                project_rules,
                reply,
            } => {
                let diff = diff.and_then(|d| DiffView::new(&d, true, cx));
                self.pending.push_back(PendingPermission {
                    tool,
                    summary,
                    diff,
                    allow_always,
                    project_rules,
                    rules_file: if self.provider.api == agentex_core::config::ApiKind::ClaudeCode {
                        cards::CLAUDE_RULES
                    } else {
                        cards::AGENTEX_RULES
                    },
                    reply: PermissionReply::Tool(reply),
                });
                if self.pending.len() == 1 {
                    self.card_row = 0;
                }
                self.focus_permission = true;
            }
            AgentEvent::HookReview { hooks, reply } => {
                self.pending.push_back(PendingPermission {
                    tool: String::new(),
                    summary: hooks.join("\n"),
                    diff: None,
                    allow_always: false,
                    project_rules: Vec::new(),
                    rules_file: cards::AGENTEX_RULES,
                    reply: PermissionReply::HookTrust(reply),
                });
                if self.pending.len() == 1 {
                    self.card_row = 0;
                }
                self.focus_permission = true;
            }
            AgentEvent::Checkpoint { id } => {
                if let Some(Item::User { checkpoint, .. }) = self
                    .items
                    .iter_mut()
                    .rev()
                    .find(|i| matches!(i, Item::User { .. }))
                {
                    *checkpoint = Some(id);
                }
            }
            AgentEvent::Rewound {
                report,
                prompt,
                history,
                marks,
                todos,
            } => {
                self.items = items_from_history(&history, &marks, &self.cwd, cx);
                self.expanded_groups.clear();
                self.items.push(Item::Notice(report));
                self.todos = todos;
                self.rewind_menu = None;
                if let Some(prompt) = prompt {
                    self.restore_input = Some(prompt.into());
                }
            }
            AgentEvent::Forked {
                session_id,
                report,
                prompt,
                history,
                marks,
                todos,
                ..
            } => {
                self.session_id = session_id;
                // The rail's tasks watch drops news for another id (only for
                // the open conversation: a parked one is swapped in briefly).
                if open {
                    self.watch_running_tasks(cx);
                }
                self.refresh_sessions();
                self.items = items_from_history(&history, &marks, &self.cwd, cx);
                self.expanded_groups.clear();
                self.items.push(Item::Notice(report));
                self.todos = todos;
                self.rewind_menu = None;
                if let Some(prompt) = prompt {
                    self.restore_input = Some(prompt.into());
                }
                if open {
                    self.scroll.scroll_to_bottom();
                }
            }
            AgentEvent::Question {
                questions, reply, ..
            } => {
                self.questions = Some(PendingQuestions {
                    picked: vec![Vec::new(); questions.len()],
                    page: 0,
                    questions,
                    // Made in render, which has the window.
                    other: Vec::new(),
                    reply,
                });
                if self.pending.is_empty() {
                    self.card_row = 0;
                }
                self.focus_permission = true;
            }
            AgentEvent::PlanApproval { plan, reply, .. } => {
                self.plan = Some(PendingPlan {
                    plan: cx.new(|cx| TextViewState::markdown(&plan, cx)),
                    feedback: None,
                    reply,
                });
                if self.pending.is_empty() && self.questions.is_none() {
                    self.card_row = 0;
                }
                self.focus_permission = true;
            }
            AgentEvent::ModeChanged(m) => {
                let was = std::mem::replace(&mut self.mode, m);
                self.items.push(Item::Notice(match m {
                    Mode::Plan => {
                        "Plan mode on: the model will plan before changing anything".into()
                    }
                    m if was == Mode::Plan => {
                        format!("Plan approved; mode is back to {}", m.label())
                    }
                    m => format!("Mode is now {}", m.label()),
                }));
            }
            AgentEvent::StartWorktree {
                issue,
                prompt,
                model,
                effort,
                reply,
                ..
            } => self.start_issue_chat(issue, prompt, (model, effort), reply, cx),
            AgentEvent::Todos(t) => self.todos = t,
            AgentEvent::Usage(u) => self.usage = u,
            AgentEvent::ContextTokens(t) => self.context_tokens = t,
            AgentEvent::ContextWindow(w) => self.context_window = w,
            AgentEvent::ContextBreakdown(b) => self.context_breakdown = b,
            AgentEvent::TurnEnded => {
                self.note_turn(false);
                // The agent may have merged main and resolved a conflict:
                // read before the restate below, so no stale "Blocked".
                self.recheck_main_trouble_after_turn(cx);
                // The turn may have added or removed files.
                self.forget_popup_files();
                // The session was saved (and maybe titled).
                self.refresh_sessions();
                if open {
                    self.refresh_git_header(cx);
                }
                // Drop only the prompts nobody waits for any more (a cancelled
                // turn's): a background agent may still be waiting on one, and
                // dropping its reply would deny it unanswered.
                self.pending.retain(|p| !p.reply.is_closed());
                if self.questions.as_ref().is_some_and(|q| q.reply.is_closed()) {
                    self.questions = None;
                }
                if self.plan.as_ref().is_some_and(|p| p.reply.is_closed()) {
                    self.plan = None;
                }
            }
        }
        if restate {
            let id = self.session_id.clone();
            self.note_status(&id, open, false);
        }
        if ended {
            self.turn_ended_unseen(open, cx);
            self.refresh_prs(cx);
        }
        if follow {
            self.scroll.scroll_to_bottom();
        }
        cx.notify();
    }

    /// Whether the user sees the conversation an event is for: it's the open
    /// one, shown (not Settings), in the active window.
    fn seen(&self, open: bool) -> bool {
        open && self.window_active && self.settings.is_none()
    }

    /// A turn ended: if the user didn't see it, it goes in the inbox and
    /// sounds, as finished unless it now needs the user (then
    /// [`Self::note_status`] told them).
    fn turn_ended_unseen(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.seen(open) {
            return;
        }
        if self
            .status(&self.session_id)
            .is_some_and(|s| s.needs_user())
        {
            return;
        }
        // Its pull request is read again first: one notice, the final one.
        if self.hold_finished(cx) {
            return;
        }
        let done = attention::Status::Done;
        self.inbox.push(&self.session_id, done, session::now_ms());
        self.sounds.play(&self.config.sounds, done.cue());
    }

    /// The open conversation is in view again: its notice is read.
    fn mark_open_read(&mut self, cx: &mut Context<Self>) {
        if self.seen(true) {
            self.held.remove(&self.session_id);
        }
        if self.settings.is_none() && self.inbox.mark_read(&self.session_id) {
            cx.notify();
        }
    }

    fn respond(&mut self, decision: Decision, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(p) = self.pending.pop_front() {
            self.card_row = 0;
            self.focus_permission =
                !self.pending.is_empty() || self.questions.is_some() || self.plan.is_some();
            match p.reply {
                PermissionReply::Tool(reply) => {
                    let _ = reply.send(decision);
                }
                PermissionReply::HookTrust(reply) => {
                    let _ = reply.send(decision == Decision::Allow);
                }
            }
        }
        if self.permission_focus.is_focused(window) {
            self.input.update(cx, |s, cx| s.focus(window, cx));
        }
        cx.notify();
    }

    /// Picks an option of the question showing: a multiple-choice one
    /// toggles it, a single-choice one moves on to the next question (or
    /// sends the answers after the last).
    fn pick(&mut self, option: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(p) = self.questions.as_mut() else {
            return;
        };
        if p.questions[p.page].multi_select {
            return self.toggle_option(option, cx);
        }
        p.picked[p.page] = vec![option];
        self.advance_questions(window, cx);
    }

    fn toggle_option(&mut self, option: usize, cx: &mut Context<Self>) {
        if let Some(p) = self.questions.as_mut() {
            let picked = &mut p.picked[p.page];
            match picked.iter().position(|&i| i == option) {
                Some(at) => {
                    picked.remove(at);
                }
                None => picked.push(option),
            }
        }
        cx.notify();
    }

    /// Continue: the next question, or Submit after the last.
    fn advance_questions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match &self.questions {
            Some(p) if p.is_last_page() => self.answer_questions(true, window, cx),
            Some(_) => self.turn_question_page(1, window, cx),
            None => {}
        }
    }

    fn turn_question_page(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(p) = self.questions.as_mut() {
            let page = p.page as isize + delta;
            if (0..p.questions.len() as isize).contains(&page) {
                p.page = page as usize;
                self.card_row = 0;
                window.focus(&self.permission_focus, cx);
            }
        }
        cx.notify();
    }

    /// Sends the answers, or none when `submit` is false (skipped).
    fn answer_questions(&mut self, submit: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(p) = self.questions.take() {
            let answers = if submit { p.answers(cx) } else { Vec::new() };
            let _ = p.reply.send(answers);
        }
        self.after_card(window, cx);
    }

    /// Focus goes to the next card, or back to the composer.
    fn after_card(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.card_row = 0;
        if self.pending.is_empty() && self.questions.is_none() && self.plan.is_none() {
            self.input.update(cx, |s, cx| s.focus(window, cx));
        } else {
            window.focus(&self.permission_focus, cx);
        }
        cx.notify();
    }

    /// Approves the plan, or keeps planning with the typed feedback.
    fn answer_plan(&mut self, approve: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(p) = self.plan.take() {
            let reply = if approve {
                PlanReply::Approve
            } else {
                let feedback = p.feedback.map(|f| f.read(cx).value().trim().to_string());
                PlanReply::KeepPlanning(feedback.unwrap_or_default())
            };
            let _ = p.reply.send(reply);
        }
        self.after_card(window, cx);
    }

    /// Enter or "Confirm" on the plan card: approves only with Approve
    /// highlighted and no feedback typed; otherwise keeps planning with it.
    fn confirm_plan(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let typed = self
            .plan
            .as_ref()
            .and_then(|p| p.feedback.as_ref())
            .is_some_and(|f| !f.read(cx).value().trim().is_empty());
        let approve = cards::plan_confirm_approves(self.card_row, typed);
        self.answer_plan(approve, window, cx);
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        if self.running {
            self.session.cancel();
            cx.notify();
        }
    }

    /// Stops the running turn and sends waiting message `id` now, as a turn
    /// of its own, before the other waiting messages.
    fn send_now(&mut self, id: u64, cx: &mut Context<Self>) {
        if !self.session.interrupt_and_send(id) {
            return; // Already sent.
        }
        cx.notify();
    }

    /// Redraws now and then while a follow-up waits in a running turn, so
    /// its "waiting for … (12m)" moves: one timer for all of them.
    fn tick_queued(&mut self, cx: &mut Context<Self>) {
        if self.queued_tick.is_some() || self.queued.is_empty() || !self.running {
            return;
        }
        self.queued_tick = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(10))
                    .await;
                let keep = this.update(cx, |this, cx| {
                    let keep = this.running && !this.queued.is_empty();
                    if keep {
                        cx.notify();
                    } else {
                        this.queued_tick = None;
                    }
                    keep
                });
                if !keep.unwrap_or(false) {
                    break;
                }
            }
        }));
    }

    /// Takes back a message that is waiting, into the composer.
    fn unqueue(&mut self, id: u64, cx: &mut Context<Self>) {
        if self.session.remove_pending(id).is_none() {
            return; // Already sent.
        }
        if let Some(at) = self.queued.iter().position(|q| q.id == id) {
            let q = self.queued.remove(at);
            self.attachments.extend(q.attachments);
            let content = self.composer_content(cx);
            let typed = content.text().trim();
            self.restore_input = Some(if typed.is_empty() {
                q.text.into()
            } else {
                format!("{}\n\n{typed}", q.text).into()
            });
        }
        cx.notify();
    }

    fn toggle_followup(&mut self, cx: &mut Context<Self>) {
        self.followup = self.followup.toggle();
        self.config.followup = self.followup;
        if let Err(e) = Config::save_followup(self.followup) {
            self.items
                .push(Item::Error(format!("could not save the setting: {e:#}")));
        }
        cx.notify();
    }

    fn cycle_mode(&mut self, cx: &mut Context<Self>) {
        self.set_mode(self.mode.next(), cx);
    }

    fn toggle_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings.take().is_none() {
            // Settings hides the drawer and the composer: their keys go to
            // the window, so shortcuts still work.
            window.focus(&self.root_focus, cx);
            let config = Config::load().unwrap_or_else(|_| self.config.clone());
            let current = self.provider.name.clone();
            let rt = self.rt.clone();
            let (cwd, mcp) = (self.cwd.clone(), self.mcp.clone());
            let updater = self.updater.clone();
            let view =
                cx.new(|cx| SettingsView::new(rt, config, current, cwd, mcp, updater, window, cx));
            let sub = cx.subscribe_in(&view, window, |this, _, ev: &SettingsEvent, window, cx| {
                match ev {
                    SettingsEvent::Use(p) => {
                        if let Ok(c) = Config::load() {
                            this.config = c;
                        }
                        this.provider = p.clone();
                        this.session.send(Command::SetProvider(p.clone()));
                    }
                    SettingsEvent::DefaultMode(m) => this.config.default_mode = *m,
                    SettingsEvent::Permissions(p) => {
                        this.local_edits.borrow_mut().clear();
                        this.session.send(Command::SetPermissions(p.clone()))
                    }
                    SettingsEvent::Appearance(look) => {
                        this.config.appearance = *look;
                        apply_appearance(*look, window, cx);
                    }
                    SettingsEvent::Memory(on) => this.config.memory = *on,
                    SettingsEvent::Sounds(s) => this.config.sounds = s.clone(),
                    SettingsEvent::RestartToUpdate => this.restart_to_update(window, cx),
                }
                cx.notify();
            });
            self._subscriptions.push(sub);
            self.settings = Some(view);
        } else {
            self.inbox.mark_read(&self.session_id);
            self.focus_home(window, cx);
        }
        cx.notify();
    }

    /// Installs the downloaded update, after asking when a task would be cut
    /// short.
    fn restart_to_update(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let busy = self.running
            || !self.pending.is_empty()
            || self.questions.is_some()
            || self.plan.is_some()
            || self.session.background_busy()
            || self.parked.iter().any(Conv::busy);
        let updater = self.updater.clone();
        if !busy {
            updater.update(cx, |u, cx| u.restart(cx));
            return;
        }
        let answer = window.prompt(
            PromptLevel::Warning,
            "Restart to update?",
            Some("A task is still working or waiting for you; restarting stops it."),
            &["Restart", "Cancel"],
            cx,
        );
        cx.spawn(async move |_, cx| {
            if answer.await == Ok(0) {
                updater.update(cx, |u, cx| u.restart(cx));
            }
        })
        .detach();
    }

    /// The sidebar's update row: download, or restart once downloaded; a
    /// failed download shows its error in Settings › About.
    fn update_clicked(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match &self.updater.read(cx).state {
            update::State::Ready { .. } => self.restart_to_update(window, cx),
            update::State::Failed { .. } => {
                if self.settings.is_none() {
                    self.toggle_settings(window, cx);
                }
                if let Some(s) = &self.settings {
                    s.update(cx, |s, cx| s.show(settings::Section::About, cx));
                }
            }
            _ => self.updater.update(cx, |u, cx| u.download(cx)),
        }
    }

    fn open_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Open project".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(mut paths))) = paths.await
                && let Some(dir) = paths.pop()
            {
                launch::remember_folder(&dir);
                let _ = this.update_in(cx, |this, window, cx| {
                    this.open_project(dir, window, cx);
                });
            }
        })
        .detach();
    }

    fn fill_status_card(items: &mut [Item], card_id: u64, report: &StatusReport) -> bool {
        if let Some(Item::Status(card)) = items
            .iter_mut()
            .find(|item| matches!(item, Item::Status(card) if card.id == card_id))
        {
            card.report = report.clone();
            true
        } else {
            false
        }
    }

    /// Computes `/status` off the UI thread. The report lives only in the
    /// transcript's local items: it is neither sent to the model nor saved in
    /// session history, so a later visit always asks the live sources again.
    fn show_status(&mut self, cx: &mut Context<Self>) {
        let cwd = self.cwd.clone();
        let tasks = self.session.tasks();
        let agents = self.worktree_agents();
        self.status_card_id = self.status_card_id.wrapping_add(1);
        let card_id = self.status_card_id;
        let report = StatusReport {
            cwd: cwd.clone(),
            rows: Vec::new(),
            note: Some("Reading status…".into()),
        };
        self.items.push(Item::Status(StatusItem {
            id: card_id,
            report,
        }));
        self.scroll.scroll_to_bottom();
        cx.notify();
        let task = cx
            .background_executor()
            .spawn(async move { agentex_core::status::collect_with_agents(&cwd, &tasks, &agents) });
        cx.spawn(async move |this, cx| {
            let report = task.await;
            let _ = this.update(cx, |this, cx| {
                let follow = at_bottom(&this.scroll);
                let mut updated = Self::fill_status_card(&mut this.items, card_id, &report);
                for conversation in &mut this.parked {
                    updated |= Self::fill_status_card(&mut conversation.items, card_id, &report);
                }
                if updated {
                    if follow {
                        this.scroll.scroll_to_bottom();
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn worktree_agents(&self) -> Vec<agentex_core::status::WorktreeAgent> {
        let mut conversations: Vec<(&str, &SessionHandle, &PathBuf)> =
            vec![(&self.session_id, &self.session, &self.cwd)];
        conversations.extend(
            self.parked
                .iter()
                .map(|c| (c.session_id.as_str(), &c.session, &c.cwd)),
        );
        let mut agents = Vec::new();
        for (id, session, cwd) in conversations {
            let label = self
                .sessions
                .iter()
                .find(|s| s.id == id)
                .map(sidebar::title_of)
                .unwrap_or_else(|| "New task".into());
            let tasks = session
                .tasks()
                .into_iter()
                .filter(|t| t.running)
                .map(|t| format!("{}: {}", t.kind.label(), t.title))
                .collect();
            agents.push(agentex_core::status::WorktreeAgent {
                cwd: cwd.clone(),
                label,
                tasks,
            });
        }
        agents
    }

    /// The current session's title, as the sidebar lists it.
    fn session_title(&self) -> String {
        self.sessions
            .iter()
            .find(|s| s.id == self.session_id)
            .map(sidebar::title_of)
            .unwrap_or_else(|| "New task".into())
    }

    /// One git snapshot at a time. Repeated opens or turn completions coalesce
    /// into a single follow-up for the current folder.
    fn refresh_git_snapshot(&mut self, full: bool, cx: &mut Context<Self>) {
        if full {
            self.git_menu_pending = true;
        } else {
            self.git_header_pending = true;
        }
        if self.git_loading {
            return;
        }
        self.git_loading = true;
        let menu = std::mem::take(&mut self.git_menu_pending);
        let _ = std::mem::take(&mut self.git_header_pending);
        let cwd = self.cwd.clone();
        self.git_cwd = Some(cwd.clone());
        let task = cx
            .background_executor()
            .spawn(async move { (cwd.clone(), crate::worktree::git_state(&cwd, menu)) });
        cx.spawn(async move |this, cx| {
            let (cwd, (header, snapshot)) = task.await;
            let _ = this.update(cx, |this, cx| {
                this.git_loading = false;
                if this.cwd == cwd {
                    if let Some(snapshot) = snapshot {
                        this.git_snapshot = Some(snapshot);
                    }
                    if let Some(header) = header {
                        this.git_header = Some((cwd.clone(), header));
                    }
                }
                cx.notify();
                let full = std::mem::take(&mut this.git_menu_pending);
                let header = std::mem::take(&mut this.git_header_pending);
                if full || header {
                    this.refresh_git_snapshot(full, cx);
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn refresh_git_header(&mut self, cx: &mut Context<Self>) {
        self.refresh_git_snapshot(false, cx);
    }

    fn refresh_git_menu(&mut self, cx: &mut Context<Self>) {
        self.refresh_git_snapshot(true, cx);
    }

    fn render_git_menu(&self, p: &Palette, cx: &Context<Self>) -> AnyElement {
        let filter = self
            .git_menu
            .as_ref()
            .map(|input| input.read(cx).value().to_lowercase())
            .unwrap_or_default();
        let matches = |text: &str| filter.is_empty() || text.to_lowercase().contains(&filter);
        let snapshot = self.git_snapshot.as_ref();
        let worktrees = snapshot.map_or(&[][..], |s| s.worktrees.as_slice());
        let branches = snapshot.map_or(&[][..], |s| s.branches.as_slice());
        let show_search = worktrees.len().saturating_add(branches.len()) > 8;
        let body = v_flex()
            .w(px(420.))
            .max_h(px(420.))
            .p_2()
            .gap_1()
            .child(
                h_flex()
                    .gap_2()
                    .child(Icon::new(icons::Lucide::GitBranch).medium())
                    .child(
                        div()
                            .flex_1()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Branches & worktrees"),
                    )
                    .when(self.git_loading, |d| d.child(Spinner::new().small())),
            )
            .when(show_search, |d| {
                d.children(
                    self.git_menu
                        .as_ref()
                        .map(|input| Input::new(input).small()),
                )
            })
            .child(
                div()
                    .px_1()
                    .text_xs()
                    .text_color(p.faint)
                    .child("Read only — no branches or worktrees will be changed"),
            );
        let section = |title: &'static str| {
            div()
                .px_2()
                .pt_2()
                .pb_1()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.faint)
                .child(title)
        };
        let current = snapshot
            .map_or("unknown", |s| s.current.as_str())
            .to_string();
        let mut body = body.child(section("Current branch")).child(
            h_flex()
                .px_2()
                .py_1()
                .gap_2()
                .rounded_md()
                .bg(p.selected)
                .when(matches(&current), |d| {
                    d.child(
                        Icon::new(icons::Lucide::GitBranch)
                            .medium()
                            .text_color(p.muted)
                            .flex_none(),
                    )
                    .child(div().flex_1().text_sm().truncate().child(current.clone()))
                    .when(
                        snapshot.is_some_and(|s| s.dirty == Some(true)),
                        |d| {
                            d.child(
                                div()
                                    .id("dirty-dot")
                                    .size(px(6.))
                                    .rounded_full()
                                    .bg(p.muted)
                                    .tooltip(|window, cx| {
                                        Tooltip::new("Uncommitted changes").build(window, cx)
                                    }),
                            )
                        },
                    )
                })
                .when(!matches(&current), |d| {
                    d.child(
                        div()
                            .flex_1()
                            .text_sm()
                            .text_color(p.faint)
                            .child("No matches"),
                    )
                }),
        );
        body = body.child(section("Worktrees"));
        let worktrees = worktrees.iter().filter(|w| {
            matches(&w.path.display().to_string()) || w.branch.as_deref().is_some_and(matches)
        });
        for (ix, wt) in worktrees.enumerate() {
            let branch = wt.branch.as_deref().unwrap_or("(detached)");
            let path = wt.path.display().to_string();
            body = body.child(
                h_flex()
                    .px_2()
                    .py_1()
                    .gap_2()
                    .rounded_md()
                    .when(wt.current, |d| d.bg(p.selected))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(
                                h_flex()
                                    .gap_1()
                                    .child(
                                        Icon::new(icons::Lucide::GitBranch)
                                            .medium()
                                            .text_color(p.muted)
                                            .flex_none(),
                                    )
                                    .child(div().text_sm().truncate().child(branch.to_string()))
                                    .child(
                                        div()
                                            .px_1()
                                            .rounded_sm()
                                            .bg(p.hover)
                                            .text_xs()
                                            .text_color(p.faint)
                                            .child("worktree"),
                                    )
                                    .when(wt.current, |d| {
                                        d.child(
                                            div().text_xs().text_color(p.faint).child("this task"),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.faint)
                                    .truncate()
                                    .child(path.clone()),
                            ),
                    )
                    .child(
                        sidebar::icon_button(
                            SharedString::from(format!("copy-worktree-{}", ix)),
                            IconName::Copy,
                            "Copy path",
                        )
                        .size(style::ROW_BUTTON)
                        .rounded(style::RADIUS_SM)
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(path.clone()))
                        }),
                    )
                    .child(
                        sidebar::icon_button(
                            SharedString::from(format!("reveal-worktree-{}", ix)),
                            IconName::FolderOpen,
                            "Reveal in Finder",
                        )
                        .size(style::ROW_BUTTON)
                        .rounded(style::RADIUS_SM)
                        .on_click({
                            let path = wt.path.clone();
                            move |_, _, cx| cx.open_with_system(&path)
                        }),
                    ),
            );
        }
        body = body.child(section("Local branches"));
        let mut any = false;
        for branch in branches.iter().filter(|b| matches(b)) {
            any = true;
            body = body.child(
                h_flex()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .when(*branch == current, |d| d.text_color(p.faint))
                    .child(Icon::new(icons::Lucide::GitBranch).medium())
                    .child(div().flex_1().text_sm().child(branch.clone()))
                    .when(*branch == current, |d| {
                        d.child(div().text_xs().text_color(p.faint).child("current"))
                    }),
            );
        }
        if !any {
            body = body.child(
                div()
                    .px_2()
                    .py_1()
                    .text_sm()
                    .text_color(p.faint)
                    .child("No matching local branches"),
            );
        }
        if let Some(error) = snapshot.and_then(|s| s.error.as_deref()) {
            body = body.child(
                div()
                    .px_2()
                    .text_xs()
                    .text_color(p.danger)
                    .child(error.to_string()),
            );
        }
        div().child(body).into_any_element()
    }

    /// The main panel's top row: the session's folder and title, its menu;
    /// laid out left of the drawer's `covered` width, so nothing of it goes
    /// under the drawer.
    fn render_header(&self, covered: Pixels, cx: &mut Context<Self>) -> impl IntoElement {
        let p = style::palette(cx);
        let renaming = self
            .renaming
            .as_ref()
            .filter(|(id, _)| *id == self.session_id && self.settings.is_none())
            .map(|(_, input)| input.clone());
        let title = if self.settings.is_some() {
            "Settings".to_string()
        } else {
            self.session_title()
        };
        let this = cx.entity().downgrade();
        let saved = self.sessions.iter().any(|s| s.id == self.session_id);
        let (id, cwd) = (self.session_id.clone(), self.cwd.clone());
        let running = self.running;
        let menu = sidebar::icon_button("session-menu", IconName::Ellipsis, "More").dropdown_menu(
            move |menu, _, _| {
                let (rename, fork) = (this.clone(), this.clone());
                let (rename_id, fork_id, copy_id) = (id.clone(), id.clone(), id.clone());
                let cwd = cwd.clone();
                menu.item(
                    PopupMenuItem::new("Rename")
                        .icon(Icon::new(icons::Lucide::Pencil).medium())
                        .disabled(!saved)
                        .on_click(move |_, window, cx| {
                            let _ = rename.update(cx, |this, cx| {
                                this.start_rename(rename_id.clone(), window, cx)
                            });
                        }),
                )
                .item(
                    PopupMenuItem::new("Fork")
                        .icon(Icon::new(icons::Lucide::GitFork).medium())
                        .disabled(!saved || running)
                        .on_click(move |_, _, cx| {
                            let _ = fork.update(cx, |this, cx| this.fork_session(&fork_id, cx));
                        }),
                )
                .separator()
                .item(
                    PopupMenuItem::new("Open in Finder")
                        .icon(Icon::new(IconName::FolderOpen).medium())
                        .on_click(move |_, _, cx| cx.open_with_system(&cwd)),
                )
                .item(
                    PopupMenuItem::new("Copy session ID")
                        .icon(Icon::new(IconName::Copy).medium())
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy_id.clone()))
                        }),
                )
            },
        );
        let header = self
            .git_header
            .as_ref()
            .filter(|(cwd, _)| cwd == &self.cwd)
            .map(|(_, h)| h);
        let git_button = header.map(|header| {
            Button::new("header-git")
                .ghost()
                .small()
                .rounded(style::RADIUS_SM)
                .h(style::BUTTON_SM_HEIGHT)
                .child(
                    h_flex()
                        .gap(px(6.))
                        .text_color(p.muted)
                        .child(Icon::new(icons::Lucide::GitBranch).small())
                        .child(
                            div()
                                .font_family(fonts::mono())
                                .type_style(style::CODE_INLINE)
                                .max_w(px(220.))
                                .truncate()
                                .child(header.branch.clone()),
                        )
                        .when(header.dirty == Some(true), |d| {
                            d.child(div().size(px(6.)).rounded_full().bg(p.muted))
                        }),
                )
                .tooltip("Branches and worktrees (read only)")
        });
        let git_popover = git_button.map(|button| {
            div().relative().child(
                Popover::new("header-git-menu")
                    .anchor(Anchor::TopRight)
                    .open(self.git_menu_open)
                    .on_open_change(cx.listener(|this, open: &bool, window, cx| {
                        this.git_menu_open = *open;
                        if *open {
                            if let Some(input) = &this.git_menu {
                                input.update(cx, |input, cx| {
                                    input.set_value(String::new(), window, cx);
                                    input.focus(window, cx);
                                });
                            }
                            this.refresh_git_menu(cx);
                        }
                    }))
                    .trigger(button)
                    .child(self.render_git_menu(&p, cx)),
            )
        });
        self.drag_area(
            h_flex()
                .id("session-header")
                .h(style::HEADER_HEIGHT)
                .flex_none()
                .pl_5()
                .pr(px(12.) + covered)
                .gap(px(10.))
                .bg(p.panel)
                // `overflow_hidden` clips to a rectangle, not to the panel's
                // radius: a square header would cover its top corners.
                .rounded_t(style::RADIUS_LG)
                .border_b_1()
                .border_color(p.hairline),
            cx,
        )
        .when(!self.sidebar_open, |row| {
            row.pl(style::TRAFFIC_LIGHTS).child(
                sidebar::icon_button("show-sidebar", IconName::PanelLeft, "Toggle sidebar (⌘B)")
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_sidebar(cx))),
            )
        })
        // In a worktree's chat: back to its project's local chat.
        .children(
            self.worktrees
                .info(&self.cwd)
                .filter(|f| f.linked.is_some() && self.settings.is_none())
                .map(|f| {
                    // A crumb back to the project.
                    h_flex().child(
                        h_flex()
                            .id("header-back-local")
                            .ml(px(-6.))
                            .px(px(6.))
                            .py(px(3.))
                            .gap(px(6.))
                            .rounded(style::RADIUS_SM)
                            .cursor_pointer()
                            .text_size(px(13.))
                            .text_color(p.muted)
                            .hover(|d| d.bg(p.hover).text_color(p.ink))
                            .child(Icon::new(IconName::ArrowLeft).small())
                            .child(sidebar::folder_name(&f.project_cwd))
                            .tooltip(|window, cx| {
                                Tooltip::new("The project's local chat").build(window, cx)
                            })
                            .on_click(
                                cx.listener(|this, _, window, cx| this.open_local_chat(window, cx)),
                            ),
                    )
                }),
        )
        .child(
            div()
                .id("header-folder")
                .flex_none()
                .text_color(p.faint)
                .child(
                    Icon::new(if self.settings.is_some() {
                        IconName::Settings
                    } else {
                        IconName::Folder
                    })
                    .medium(),
                )
                .tooltip({
                    let path = self.cwd.display().to_string();
                    move |window, cx| Tooltip::new(path.clone()).build(window, cx)
                }),
        )
        .map(|row| match renaming {
            Some(input) => row.child(div().w(px(320.)).child(Input::new(&input).small())),
            None => row.child(
                div()
                    .min_w_0()
                    .truncate()
                    .type_style(style::TITLE)
                    .text_color(p.ink)
                    .child(title),
            ),
        })
        .when(self.settings.is_none(), |row| {
            let home = self.items.is_empty() && !self.running;
            row.child(menu).when(!home, |row| row.children(git_popover))
        })
    }
}

impl AgentexApp {
    /// The main panel's width: the window less the sidebar, the rail and
    /// the panel's inset.
    pub(crate) fn panel_width(&self, window: &Window) -> f32 {
        let sidebar = if self.sidebar_open {
            self.sidebar_width
        } else {
            style::PANEL_INSET
        };
        (window.bounds().size.width - sidebar - style::RAIL_WIDTH) / px(1.)
    }

    /// Where the side pane's drawer sits, when it shows.
    pub(crate) fn drawer_fit(&self, window: &Window) -> Option<side::DrawerFit> {
        (self.side.open && self.settings.is_none()).then(|| {
            side::drawer_fit(
                self.panel_width(window),
                self.side.width / px(1.),
                self.side.expanded,
            )
        })
    }
}

impl Render for AgentexApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.needing = self.needing_user();
        if let Some(p) = self.questions.as_mut()
            && p.other.is_empty()
        {
            p.other = p
                .questions
                .iter()
                .map(|_| cx.new(|cx| InputState::new(window, cx).placeholder("Enter your answer…")))
                .collect();
            for other in p.other.clone() {
                // Enter in a typed answer moves on, as Continue does.
                let sub =
                    cx.subscribe_in(&other, window, |this, _, ev: &InputEvent, window, cx| {
                        if let InputEvent::PressEnter { .. } = ev {
                            this.advance_questions(window, cx);
                        }
                    });
                self._subscriptions.push(sub);
            }
        }
        if let Some(p) = self.plan.as_mut()
            && p.feedback.is_none()
        {
            let feedback = cx.new(|cx| {
                InputState::new(window, cx).placeholder("Tell the model what to change…")
            });
            let sub = cx.subscribe_in(&feedback, window, |this, _, ev: &InputEvent, window, cx| {
                match ev {
                    InputEvent::PressEnter { .. } => this.answer_plan(false, window, cx),
                    // Clicking into the field picks its row, so the card's
                    // highlight, Enter and Confirm agree on what is sent.
                    InputEvent::Focus => {
                        this.card_row = 1;
                        cx.notify();
                    }
                    _ => {}
                }
            });
            self._subscriptions.push(sub);
            p.feedback = Some(feedback);
        }
        if let Some(content) = self.restore_input.take() {
            self.set_composer(content, window, cx);
            // Unless a task's name is being typed.
            if self.renaming.is_none() {
                self.input.update(cx, |s, cx| s.focus(window, cx));
            }
        }
        if std::mem::take(&mut self.reveal_conversation)
            && self.drawer_fit(window) == Some(side::DrawerFit::Over)
        {
            self.close_side(window, cx);
            self.focus_home(window, cx);
        }
        if std::mem::take(&mut self.focus_permission)
            && (!self.pending.is_empty() || self.questions.is_some() || self.plan.is_some())
        {
            // A card that takes the keys must be seen: a drawer over the
            // whole panel would hide it, so it closes.
            if self.drawer_fit(window) == Some(side::DrawerFit::Over) {
                self.close_side(window, cx);
            }
            window.focus(&self.permission_focus, cx);
        }
        self.keep_keys_off_hidden_terminal(window, cx);
        self.keep_keys_on_screen(window, cx);
        let p = style::palette(cx);
        let fit = self.drawer_fit(window);
        // Beside the drawer, the header, the conversation and its composer
        // lay out in what it leaves uncovered.
        let covered = px(side::covered_width(fit));
        let main: AnyElement = match &self.settings {
            Some(view) => div()
                .flex_1()
                .min_h_0()
                .w_full()
                .border_t_1()
                .border_color(p.hairline)
                .child(view.clone())
                .into_any_element(),
            None => v_flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .pr(covered)
                .child(self.render_conversation(window, cx))
                .into_any_element(),
        };
        // The side pane: a drawer over the main panel.
        let drawer = fit.map(|fit| {
            let width = match fit {
                side::DrawerFit::Beside { pane, .. } => Some(px(pane)),
                side::DrawerFit::Over => None,
            };
            self.render_side(window, cx, width).into_any_element()
        });
        let sidebar = self.sidebar_open.then(|| self.render_sidebar(window, cx));

        h_flex()
            .track_focus(&self.root_focus)
            .key_context(APP_CONTEXT)
            .on_action(cx.listener(|this, _: &Stop, _, cx| this.stop(cx)))
            .on_action(cx.listener(|this, _: &CycleMode, _, cx| this.cycle_mode(cx)))
            .on_action(
                cx.listener(|this, _: &NewSession, window, cx| this.open_local_chat(window, cx)),
            )
            .on_action(cx.listener(|this, _: &NewWorktreeTask, window, cx| {
                this.new_worktree_task(None, window, cx)
            }))
            .on_action(cx.listener(|this, _: &OpenFolder, window, cx| this.open_folder(window, cx)))
            .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| this.toggle_sidebar(cx)))
            .on_action(
                cx.listener(|this, _: &ToggleSidePane, window, cx| this.toggle_side(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ToggleTerminal, window, cx| {
                    this.toggle_terminal(window, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &GoBack, _, cx| this.go_back(cx)))
            .on_action(cx.listener(|this, _: &GoForward, _, cx| this.go_forward(cx)))
            .on_action(cx.listener(|this, _: &PopupUp, _, cx| this.move_popup(-1, cx)))
            .on_action(cx.listener(|this, _: &PopupDown, _, cx| this.move_popup(1, cx)))
            .on_action(cx.listener(|this, _: &PopupPick, window, cx| {
                if let Some(row) = this.popup.as_ref().map(|p| p.row) {
                    this.pick_popup(row, window, cx)
                }
            }))
            .on_action(cx.listener(|this, _: &PopupClose, _, cx| this.close_popup(cx)))
            .on_action(
                cx.listener(|this, _: &CardNext, window, cx| this.move_card_row(1, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &CardPrev, window, cx| this.move_card_row(-1, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &Deny, window, cx| this.respond(Decision::Deny, window, cx)),
            )
            // Esc in a card's text field gives focus back to the card.
            .on_action(cx.listener(|this, _: &SkipQuestions, window, cx| {
                if this.permission_focus.is_focused(window) {
                    this.answer_questions(false, window, cx)
                } else {
                    window.focus(&this.permission_focus, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &KeepPlanning, window, cx| {
                if this.permission_focus.is_focused(window) {
                    this.answer_plan(false, window, cx)
                } else {
                    window.focus(&this.permission_focus, cx);
                }
            }))
            .on_drag_move(
                cx.listener(|this, ev: &DragMoveEvent<side::SideResize>, window, cx| {
                    this.resize_side(ev.event.position.x, window, cx)
                }),
            )
            .on_drag_move(
                cx.listener(|this, ev: &DragMoveEvent<sidebar::SidebarResize>, _, cx| {
                    let x = f32::from(ev.event.position.x);
                    this.sidebar_width = px(x.clamp(style::SIDEBAR_MIN, style::SIDEBAR_MAX));
                    cx.notify();
                }),
            )
            .size_full()
            .bg(p.canvas)
            .text_color(p.ink)
            .children(sidebar)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .py(style::PANEL_INSET)
                    .when(!self.sidebar_open, |d| d.pl(style::PANEL_INSET))
                    .child(
                        // The panel: inset 4px, `radius-lg`, a hairline
                        // ring as a shadow instead of a border.
                        v_flex()
                            .relative()
                            .size_full()
                            .bg(p.panel)
                            .rounded(style::RADIUS_LG)
                            .shadow(vec![BoxShadow {
                                color: p.hairline,
                                offset: point(px(0.), px(0.)),
                                blur_radius: px(0.),
                                spread_radius: px(1.),
                                inset: false,
                            }])
                            .overflow_hidden()
                            .child(self.render_header(covered, cx))
                            .child(main)
                            .children(drawer),
                    ),
            )
            .child(self.render_rail(cx))
    }
}

fn main() {
    // Before the runtime starts: this sets environment variables.
    if launch::is_bundled() {
        launch::import_login_env();
    }
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let handle = rt.handle().clone();
    // agentex-app [FOLDER] [PROMPT].
    let initial_prompt = std::env::args().nth(2);
    let cwd = launch::initial_folder(
        std::env::args().nth(1).map(PathBuf::from),
        std::env::current_dir().ok(),
        std::env::var_os("HOME").map(PathBuf::from),
    );
    // Keep the user's spelling, but never persist a folder relative to a
    // future bundled launch's working directory. Do not resolve symlinks.
    let cwd = std::path::absolute(&cwd).unwrap_or(cwd);
    launch::remember_folder(&cwd);
    snapshot::start_from_env();

    gpui_kit::application()
        .with_assets(icons::AppAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            fonts::register(cx);
            bind_keys(cx);
            terminal::bind_keys(cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::centered(None, size(px(1180.), px(780.)), cx)),
                titlebar: Some(TitlebarOptions {
                    title: Some("agentex".into()),
                    appears_transparent: true,
                    traffic_light_position: Some(point(px(18.), px(18.))),
                }),
                // The top rows move the window themselves (see `drag_area`).
                app_owns_titlebar_drag: true,
                window_min_size: Some(size(px(720.), px(480.))),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, move |window, cx| {
                let look = Config::load().map(|c| c.appearance).unwrap_or_default();
                cx.set_global(Look(look));
                apply_appearance(look, window, cx);
                window
                    .observe_window_appearance(|window, cx| {
                        if cx.global::<Look>().0 == Appearance::System {
                            Theme::sync_system_appearance(Some(window), cx);
                            style::apply_component_theme(cx);
                        }
                    })
                    .detach();
                cx.new(|cx| AgentexApp::new(handle, cwd, initial_prompt, window, cx))
            })
            .expect("failed to open window");
            cx.activate(true);
        });
    drop(rt);
}

#[cfg(test)]
mod tests {
    use super::{AgentexApp, Item, StatusItem};
    use agentex_core::status::StatusReport;
    use std::path::PathBuf;

    #[test]
    fn status_result_fills_a_card_in_a_parked_conversation() {
        let card_id = 42;
        let mut open = Vec::new();
        let mut parked = vec![Item::Status(StatusItem {
            id: card_id,
            report: StatusReport {
                cwd: PathBuf::from("/repo"),
                rows: Vec::new(),
                note: Some("Reading status…".into()),
            },
        })];
        let completed = StatusReport {
            cwd: PathBuf::from("/repo"),
            rows: Vec::new(),
            note: Some("Complete".into()),
        };
        assert!(!AgentexApp::fill_status_card(
            &mut open, card_id, &completed
        ));
        assert!(AgentexApp::fill_status_card(
            &mut parked,
            card_id,
            &completed
        ));
        let Item::Status(card) = &parked[0] else {
            panic!("expected status card");
        };
        assert_eq!(card.report.note.as_deref(), Some("Complete"));
    }
}
