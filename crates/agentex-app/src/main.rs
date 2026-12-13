//! agentex desktop app: a minimal GPUI front end for agentex-core.

mod agent_view;
mod attention;
mod bell;
mod cards;
mod composer;
mod icons;
mod issues;
mod keep_current;
mod launch;
mod notify;
mod popup;
mod providers;
mod settings;
mod side;
mod sidebar;
mod snapshot;
mod status_card;
mod style;
mod task_worktree;
mod terminal;
mod transcript;
mod update;
mod worktree;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;

use agentex_core::{
    Agent, AgentEvent, Command, Config, Decision, Followup, Mode, Prompt, ProviderConfig, Session,
    SessionHandle, StartedSession,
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
    attachment::{Attachment, AttachmentGroup, AttachmentMedia},
    button::{Button, ButtonVariants},
    diff::{Diff, DiffFile, DiffState},
    h_flex,
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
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

use crate::style::Palette;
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
        ToggleTerminal,
        GoBack,
        GoForward,
        PopupUp,
        PopupDown,
        PopupPick,
        PopupClose
    ]
);

/// The conversations whose subagent transcripts are kept after they are left.
const MAX_SAVED_VIEWS: usize = 10;

/// How far from the end of the transcript, in pixels, still counts as
/// following it: new output keeps it scrolled to the end.
const FOLLOW_SLACK: f32 = 48.;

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
    /// Projects whose sessions the sidebar hides.
    collapsed_projects: std::collections::HashSet<PathBuf>,
    /// Folders the task list leaves out, as saved; a folder comes back when
    /// it is opened or a task is made in it.
    hidden_folders: Vec<PathBuf>,
    /// Filesystem-derived linked-worktree grouping; no git per render.
    worktrees: worktree::WorktreeMap,
    /// Canonical hidden-folder keys, computed with the worktree refresh.
    project_hidden: std::collections::HashSet<PathBuf>,
    /// The task row whose hover card stays closed until the pointer leaves it:
    /// the row's ⋯ button and its menu own that space.
    hover_off: Option<String>,
    /// The task row whose menu is open: it shows no hover card either.
    menu_open: Option<String>,
    /// The header's read-only branch popover, while open.
    git_menu: Option<Entity<InputState>>,
    git_menu_open: bool,
    git_snapshot: Option<worktree::GitSnapshot>,
    git_loading: bool,
    git_cwd: Option<PathBuf>,
    git_header: Option<(PathBuf, worktree::GitHeader)>,
    git_header_pending: bool,
    git_menu_pending: bool,
    /// Tasks deleted while their agent still worked: a cancelled turn saves
    /// the session when it ends, so the file goes once it has, and the task
    /// stays out of the list meanwhile.
    deleting: std::collections::HashSet<String>,
    /// The "New task in worktree" dialog, while it is open or working.
    task_form: Option<task_worktree::TaskForm>,
    /// Task worktrees being checked or removed by End task.
    ending: std::collections::HashSet<PathBuf>,
    /// Which of the app's dialogs is on top; every dialog marks itself.
    dialog_top: task_worktree::DialogTop,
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
    /// The subagents seen and the one open, if any.
    views: agent_view::Views,
    /// The views of conversations left while idle, to come back with them;
    /// the newest last.
    saved_views: VecDeque<(String, agent_view::Views)>,
    /// The one timer that moves an open agent's elapsed time.
    agent_tick: Option<Task<()>>,
    /// The one timer that moves a waiting follow-up's "… (12m)".
    queued_tick: Option<Task<()>>,
    /// When Esc last left an agent: another one right after is not a Stop.
    esc_back: Option<std::time::Instant>,
    /// Tokens the conversation takes in the context window now.
    context_tokens: u64,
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
    /// A rewound prompt to put back in the composer at the next render.
    restore_input: Option<String>,
    /// Images pasted or dropped into the composer.
    attachments: Vec<Attached>,
    /// How messages sent while a turn runs are delivered.
    followup: Followup,
    /// Those messages, oldest first, until they are sent.
    queued: Vec<Queued>,
    questions: Option<PendingQuestions>,
    plan: Option<PendingPlan>,
    /// Holds focus while a permission or question card waits, so its keys
    /// answer it.
    permission_focus: FocusHandle,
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
    /// Whether the bell's popover is open.
    bell_open: bool,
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
    views: agent_view::Views,
    context_tokens: u64,
    context_breakdown: agentex_core::breakdown::Breakdown,
    running: bool,
    pending: VecDeque<PendingPermission>,
    rewind_menu: Option<u32>,
    restore_input: Option<String>,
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
                _ => {}
            },
        );
        input.update(cx, |s, cx| s.focus(window, cx));

        let mcp = Mcp::start(&rt, &config.mcp_servers, &cwd);
        let (permissions, rules_error) = load_permissions(&cwd);
        let (hooks, hooks_error) = load_hooks(&cwd);
        let agent = Agent::new(provider.clone(), cwd.clone())
            .with_mcp(mcp.clone())
            .with_web_search(config.web_search.clone())
            .with_memory(config.memory)
            .with_limits(config.limits)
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
            mode: Mode::Default,
            session,
            session_id,
            sessions: session::list(None),
            sidebar_open: true,
            sidebar_width: style::SIDEBAR_WIDTH,
            collapsed_projects: Default::default(),
            hidden_folders,
            worktrees: Default::default(),
            project_hidden: Default::default(),
            hover_off: None,
            menu_open: None,
            git_menu: None,
            git_menu_open: false,
            git_snapshot: None,
            git_loading: false,
            git_cwd: None,
            git_header: None,
            git_header_pending: false,
            git_menu_pending: false,
            deleting: Default::default(),
            task_form: None,
            ending: Default::default(),
            dialog_top: Default::default(),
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
            context_breakdown: Default::default(),
            turn_started: None,
            expanded_groups: Default::default(),
            views: Default::default(),
            saved_views: VecDeque::new(),
            agent_tick: None,
            queued_tick: None,
            esc_back: None,
            placeholder: "",
            running: false,
            pending: VecDeque::new(),
            rewind_menu: None,
            restore_input: None,
            attachments: Vec::new(),
            followup,
            queued: Vec::new(),
            questions: None,
            plan: None,
            permission_focus: cx.focus_handle(),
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
            bell_open: false,
            window_active: true,
            _subscriptions: vec![subscription, updater_sub, activation],
        };
        let git_menu =
            cx.new(|cx| InputState::new(window, cx).placeholder("Filter branches and paths"));
        let sub = cx.subscribe(&git_menu, |_, _, _: &InputEvent, cx| cx.notify());
        this._subscriptions.push(sub);
        this.git_menu = Some(git_menu);
        this.refresh_sessions();
        let current = this.cwd.clone();
        this.unhide_project(&current, cx);
        this.watch_prs(cx);
        let deferred = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let _ = deferred.update(cx, |this, cx| this.refresh_git_header(cx));
        })
        .detach();
        if let Some(prompt) = initial_prompt {
            this.input
                .update(cx, |s, cx| s.set_value(prompt, window, cx));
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
        let (session, rx) = SessionHandle::spawn(rt, agent);
        (session, Self::follow(rx, token, cx))
    }

    /// Hands a session's events to its conversation, `token`.
    fn follow(
        mut rx: tokio::sync::mpsc::UnboundedReceiver<AgentEvent>,
        token: u64,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        cx.spawn(async move |this, cx| {
            while let Some(ev) = rx.recv().await {
                if this
                    .update(cx, |this, cx| this.dispatch(token, ev, cx))
                    .is_err()
                {
                    break;
                }
            }
        })
    }

    /// Shows a session the session tools started (create_session,
    /// send_to_session) as a conversation of its own, working in the
    /// background like one the user left: its turns stream into it and the
    /// sidebar and Tasks panel see it run. A conversation of that session
    /// already here goes on with it instead of its own agent.
    fn adopt(&mut self, started: StartedSession, cx: &mut Context<Self>) {
        let StartedSession {
            session_id,
            cwd,
            provider,
            mode,
            history,
            marks,
            todos,
            usage,
            handle,
            events,
            ..
        } = started;
        self.next_token += 1;
        let token = self.next_token;
        let task = Self::follow(events, token, cx);
        if self.session_id == session_id {
            self.token = token;
            self.session = handle;
            self.events = task;
        } else if let Some(c) = self.parked.iter_mut().find(|c| c.session_id == session_id) {
            c.token = token;
            c.session = handle;
            c.events = task;
        } else {
            let items = items_from_history(&history, &marks, &cwd, cx);
            self.parked.push(Conv {
                token,
                session: handle,
                events: task,
                session_id,
                provider,
                cwd,
                mcp: None,
                mode,
                items,
                todos,
                usage,
                turn_started: None,
                expanded_groups: Default::default(),
                views: Default::default(),
                context_tokens: 0,
                context_breakdown: Default::default(),
                running: false,
                pending: VecDeque::new(),
                rewind_menu: None,
                restore_input: None,
                queued: Vec::new(),
                questions: None,
                plan: None,
                card_row: 0,
                focus_permission: false,
                turn_failed: false,
            });
        }
        self.refresh_sessions();
        cx.notify();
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
            views,
            context_tokens,
            context_breakdown,
            running,
            pending,
            rewind_menu,
            restore_input,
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
        // A subagent's events only touch its views: no swap for a parked
        // conversation, and a redraw only when something shows.
        if let AgentEvent::Subagent {
            agent_id,
            call_id,
            event,
        } = ev
        {
            let views = if token == self.token {
                Some(&mut self.views)
            } else {
                self.parked
                    .iter_mut()
                    .find(|c| c.token == token)
                    .map(|c| &mut c.views)
            };
            if let Some(views) = views
                && views.on_subagent(agent_id, call_id, None, *event, cx)
                && token == self.token
            {
                cx.notify();
            }
            return;
        }
        // Not an event of the conversation it came through.
        if let AgentEvent::SessionStarted(started) = ev {
            return self.adopt(*started, cx);
        }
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
        let cwd = cwd.unwrap_or_else(|| self.cwd.clone());
        self.collapsed_projects.remove(&cwd);
        let mcp = self.mcp_for(&cwd);
        let mut agent = Agent::new(self.provider.clone(), cwd);
        agent.set_mode(self.mode);
        self.install(agent, self.provider.clone(), mcp, cx);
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
            .with_limits(self.config.limits)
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
            views: Default::default(),
            context_tokens,
            context_breakdown: Default::default(),
            running: false,
            pending: VecDeque::new(),
            rewind_menu: None,
            restore_input: None,
            queued: Vec::new(),
            questions: None,
            plan: None,
            card_row: 0,
            focus_permission: false,
            turn_failed: false,
        };
        self.swap_conv(&mut conv);
        self.leave(conv);
        self.restore_views();
        self.after_switch(cx);
    }

    /// Parks the conversation just left if it still works; else ends it.
    fn leave(&mut self, old: Conv) {
        if old.busy() {
            self.parked.push(old);
        } else {
            old.session.cancel();
            // Its subagents' transcripts wait for the session to come back.
            if !old.views.agents.is_empty() {
                self.saved_views.retain(|(id, _)| *id != old.session_id);
                self.saved_views.push_back((old.session_id, old.views));
                while self.saved_views.len() > MAX_SAVED_VIEWS {
                    self.saved_views.pop_front();
                }
            }
        }
    }

    /// Gives the open conversation the transcripts it had when it was left.
    /// Its agents are gone (the session started again), so they are only
    /// to read.
    fn restore_views(&mut self) {
        if let Some(at) = self
            .saved_views
            .iter()
            .position(|(id, _)| *id == self.session_id)
        {
            let (_, mut views) = self.saved_views.remove(at).expect("found");
            views.path.clear();
            views.news = false;
            for v in views.agents.values_mut() {
                v.detached = true;
            }
            self.views = views;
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
        self.git_snapshot = None;
        self.git_header = None;
        self.refresh_git_header(cx);
        self.side.changes.clear();
        self.side.open_changes.clear();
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
            self.swap_conv(&mut c);
            self.leave(c);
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
        // Main is being merged into this task's branch: the prompt stays in
        // the composer until that's done (a second or so).
        if let Some(why) = self.submit_blocked_by_main() {
            self.items.push(Item::Notice(why.into()));
            self.scroll.scroll_to_bottom();
            cx.notify();
            return;
        }
        // The composer always talks to the orchestrator: back to the main
        // conversation, where its reply shows.
        self.close_agents(0, window, cx);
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
                    self.mode = m;
                    self.session.send(Command::SetMode(m));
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
                self.reset(None, cx);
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
        // A new task shows in the sidebar at once, so it can be left and
        // gone back to while it works.
        self.refresh_sessions();
        self.scroll.scroll_to_bottom();
        cx.notify();
    }

    /// Adds an image to the composer, or says why it can't be.
    fn attach(&mut self, image: anyhow::Result<ImageSource>, name: String, cx: &mut Context<Self>) {
        match image.and_then(|source| {
            let preview = preview(&source).ok_or_else(|| anyhow::anyhow!("cannot show it"))?;
            Ok(Attached {
                source,
                preview,
                name: name.clone().into(),
            })
        }) {
            Ok(a) => self.attachments.push(a),
            Err(e) => self
                .items
                .push(Item::Error(format!("Could not attach {name}: {e:#}"))),
        }
        cx.notify();
    }

    /// Takes a paste holding images or image files; `false` leaves the rest
    /// (text, other files) to the composer.
    fn paste(&mut self, item: &ClipboardItem, cx: &mut Context<Self>) -> bool {
        let mut took = false;
        for entry in item.entries() {
            match entry {
                ClipboardEntry::Image(image) => {
                    let source = images::from_bytes(image.bytes.clone());
                    self.attach(source, "Pasted image".into(), cx);
                    took = true;
                }
                ClipboardEntry::ExternalPaths(paths) => {
                    for path in paths.paths() {
                        if images::is_image_path(path) {
                            self.attach_file(path, cx);
                            took = true;
                        }
                    }
                }
                ClipboardEntry::String(_) => {}
            }
        }
        took
    }

    fn attach_file(&mut self, path: &std::path::Path, cx: &mut Context<Self>) {
        let name = path.file_name().map_or_else(
            || path.display().to_string(),
            |n| n.to_string_lossy().into(),
        );
        self.attach(images::load(path), name, cx);
    }

    /// Files dropped on the composer: images are attached, other paths are
    /// typed in.
    fn drop_paths(&mut self, paths: &ExternalPaths, window: &mut Window, cx: &mut Context<Self>) {
        let mut typed = Vec::new();
        for path in paths.paths() {
            if images::is_image_path(path) {
                self.attach_file(path, cx);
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
        agent_view::at_bottom(self.shown_scroll())
    }

    /// Applies an event to the open conversation's state. `open` is false for
    /// a parked one swapped in: the view on screen is another's, so it keeps
    /// its scroll, composer and side pane.
    fn on_event(&mut self, ev: AgentEvent, open: bool, cx: &mut Context<Self>) {
        // The main conversation's own scroll, which stays where it was while
        // an agent shows.
        let follow = open && agent_view::at_bottom(&self.scroll);
        if matches!(
            ev,
            AgentEvent::TextDelta(_) | AgentEvent::TurnEnded | AgentEvent::Error(_)
        ) && !self.views.path.is_empty()
        {
            self.views.news = true;
        }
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
            stale: false,
        };
        transcript::apply(&mut self.items, &mut live, &ev, false, cx);
        (self.running, self.turn_failed, self.turn_started) =
            (live.running, live.failed, live.started);
        match ev {
            AgentEvent::TurnStarted => self.note_turn(true),
            // Handled in `dispatch`; the others only inside `Subagent`.
            AgentEvent::Subagent { .. }
            | AgentEvent::SessionStarted(_)
            | AgentEvent::SubagentStarted { .. }
            | AgentEvent::SubagentEnded { .. } => {}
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
                let typed = self.input.read(cx).value().trim().to_string();
                if open && !typed.is_empty() {
                    texts.push(typed);
                }
                self.restore_input = Some(texts.join("\n\n"));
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
                subagent,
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
                    subagent,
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
                    subagent: None,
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
                self.restore_input = prompt;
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
                self.refresh_sessions();
                self.items = items_from_history(&history, &marks, &self.cwd, cx);
                self.expanded_groups.clear();
                self.items.push(Item::Notice(report));
                self.todos = todos;
                self.rewind_menu = None;
                self.restore_input = prompt;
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
            AgentEvent::Todos(t) => self.todos = t,
            AgentEvent::Usage(u) => self.usage = u,
            AgentEvent::ContextTokens(t) => self.context_tokens = t,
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
                if open && self.side.open {
                    self.refresh_review(cx);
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
    /// one, shown (not Settings, not inside an agent's transcript), in the
    /// active window.
    fn seen(&self, open: bool) -> bool {
        open && self.window_active && self.settings.is_none() && self.views.path.is_empty()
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
        if self.settings.is_none()
            && self.views.path.is_empty()
            && self.inbox.mark_read(&self.session_id)
        {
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
            let typed = self.input.read(cx).value().trim().to_string();
            self.restore_input = Some(if typed.is_empty() {
                q.text
            } else {
                format!("{}\n\n{typed}", q.text)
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
        self.mode = self.mode.next();
        self.session.send(Command::SetMode(self.mode));
        cx.notify();
    }

    fn toggle_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings.take().is_none() {
            let config = Config::load().unwrap_or_else(|_| self.config.clone());
            let current = self.provider.name.clone();
            let rt = self.rt.clone();
            let (cwd, mode, mcp) = (self.cwd.clone(), self.mode, self.mcp.clone());
            let updater = self.updater.clone();
            let view = cx.new(|cx| {
                SettingsView::new(rt, config, current, cwd, mode, mcp, updater, window, cx)
            });
            let sub = cx.subscribe_in(&view, window, |this, _, ev: &SettingsEvent, window, cx| {
                match ev {
                    SettingsEvent::Use(p) => {
                        if let Ok(c) = Config::load() {
                            this.config = c;
                        }
                        this.provider = p.clone();
                        this.session.send(Command::SetProvider(p.clone()));
                    }
                    SettingsEvent::SetMode(m) => this.set_mode(*m, cx),
                    SettingsEvent::Permissions(p) => {
                        this.session.send(Command::SetPermissions(p.clone()))
                    }
                    SettingsEvent::Appearance(look) => {
                        this.config.appearance = *look;
                        apply_appearance(*look, window, cx);
                    }
                    SettingsEvent::Memory(on) => this.config.memory = *on,
                    SettingsEvent::KeepTasksCurrent(on) => {
                        this.config.keep_tasks_current = *on;
                        if *on {
                            this.refresh_main(cx);
                        } else {
                            this.forget_main_trouble();
                        }
                    }
                    SettingsEvent::Sounds(s) => this.config.sounds = s.clone(),
                    SettingsEvent::RestartToUpdate => this.restart_to_update(window, cx),
                }
                cx.notify();
            });
            self._subscriptions.push(sub);
            self.settings = Some(view);
        } else {
            self.inbox.mark_read(&self.session_id);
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

    fn open_folder(&mut self, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Open project".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(mut paths))) = paths.await
                && let Some(dir) = paths.pop()
            {
                launch::remember_folder(&dir);
                let _ = this.update(cx, |this, cx| {
                    this.reset(Some(dir), cx);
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
                let follow = agent_view::at_bottom(&this.scroll);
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
                    .child(Icon::new(icons::Lucide::GitBranch).small())
                    .child(
                        div()
                            .flex_1()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Branches & worktrees"),
                    )
                    .when(self.git_loading, |d| d.child(Spinner::new().xsmall())),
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
                            .small()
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
                                    .bg(p.warning)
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
                                            .small()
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
                        .xsmall()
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
                        .xsmall()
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
                    .child(Icon::new(icons::Lucide::GitBranch).xsmall())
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

    /// The main panel's top row: the session's folder and title, its menu.
    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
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
        let menu = Button::new("session-menu")
            .ghost()
            .small()
            .icon(IconName::Ellipsis)
            .dropdown_menu(move |menu, _, _| {
                let (rename, fork) = (this.clone(), this.clone());
                let (rename_id, fork_id, copy_id) = (id.clone(), id.clone(), id.clone());
                let cwd = cwd.clone();
                menu.item(
                    PopupMenuItem::new("Rename")
                        .icon(icons::Lucide::Pencil)
                        .disabled(!saved)
                        .on_click(move |_, window, cx| {
                            let _ = rename.update(cx, |this, cx| {
                                this.start_rename(rename_id.clone(), window, cx)
                            });
                        }),
                )
                .item(
                    PopupMenuItem::new("Fork")
                        .icon(icons::Lucide::GitFork)
                        .disabled(!saved || running)
                        .on_click(move |_, _, cx| {
                            let _ = fork.update(cx, |this, cx| this.fork_session(&fork_id, cx));
                        }),
                )
                .separator()
                .item(
                    PopupMenuItem::new("Open in Finder")
                        .icon(IconName::FolderOpen)
                        .on_click(move |_, _, cx| cx.open_with_system(&cwd)),
                )
                .item(
                    PopupMenuItem::new("Copy session ID")
                        .icon(IconName::Copy)
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy_id.clone()))
                        }),
                )
            });
        let header = self
            .git_header
            .as_ref()
            .filter(|(cwd, _)| cwd == &self.cwd)
            .map(|(_, h)| h);
        let git_button = header.map(|header| {
            Button::new("header-git")
                .ghost()
                .small()
                .child(
                    h_flex()
                        .gap_1()
                        .child(Icon::new(icons::Lucide::GitBranch).xsmall())
                        .child(
                            div()
                                .text_xs()
                                .max_w(px(220.))
                                .truncate()
                                .child(header.branch.clone()),
                        )
                        .when(header.dirty == Some(true), |d| {
                            d.child(div().size(px(6.)).rounded_full().bg(p.warning))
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
                .px_4()
                .gap_2()
                .border_b_1()
                .border_color(p.border),
            cx,
        )
        .when(!self.sidebar_open, |row| {
            row.pl(style::TRAFFIC_LIGHTS).child(
                sidebar::icon_button("show-sidebar", IconName::PanelLeft, "Toggle sidebar (⌘B)")
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_sidebar(cx))),
            )
        })
        .child(
            div()
                .id("header-folder")
                .flex_none()
                .text_color(p.muted)
                .child(
                    Icon::new(if self.settings.is_some() {
                        IconName::Settings
                    } else {
                        IconName::Folder
                    })
                    .small(),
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
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title),
            ),
        })
        .when(self.settings.is_none(), |row| {
            let home = !self.shown_agent().is_some() && self.items.is_empty() && !self.running;
            row.child(menu).when(!home, |row| row.children(git_popover))
        })
        .child(div().flex_1())
        .child(self.render_bell("bell", cx))
        .when(self.settings.is_none(), |row| {
            row.child(
                sidebar::icon_button(
                    "toggle-side",
                    if self.side.open {
                        IconName::PanelRightClose
                    } else {
                        IconName::PanelRightOpen
                    },
                    "Tasks, review and files (⌘J)",
                )
                .on_click(cx.listener(|this, _, _, cx| this.toggle_side(cx))),
            )
        })
    }
}

/// Keep the conversation wide enough for the composer's fixed icons and
/// send/stop control. Its labels shrink before the pane is reduced below 180.
fn side_split(window: f32, sidebar: f32, requested: f32) -> (f32, f32) {
    const MIN_CONVERSATION: f32 = 270.;
    const MIN_PANE: f32 = 180.;
    let available = (window - sidebar - 6.).max(MIN_CONVERSATION + MIN_PANE);
    let pane = requested.clamp(MIN_PANE, available - MIN_CONVERSATION);
    (pane, available - pane)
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
                if let InputEvent::PressEnter { .. } = ev {
                    this.answer_plan(false, window, cx);
                }
            });
            self._subscriptions.push(sub);
            p.feedback = Some(feedback);
        }
        if let Some(prompt) = self.restore_input.take() {
            self.input.update(cx, |s, cx| {
                s.set_value(prompt, window, cx);
                s.focus(window, cx);
            });
        }
        if std::mem::take(&mut self.focus_permission)
            && (!self.pending.is_empty() || self.questions.is_some() || self.plan.is_some())
        {
            window.focus(&self.permission_focus, cx);
        }
        let p = style::palette(cx);
        let main: AnyElement = match &self.settings {
            Some(view) => {
                if view.read(cx).mode != self.mode {
                    let mode = self.mode;
                    view.update(cx, |v, _| v.mode = mode);
                }
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .border_t_1()
                    .border_color(p.border)
                    .child(view.clone())
                    .into_any_element()
            }
            None if self.side.open => {
                let expanded = self.side.expanded;
                let (pane, _) = side_split(
                    window.bounds().size.width / px(1.),
                    if self.sidebar_open {
                        self.sidebar_width
                    } else {
                        px(0.)
                    } / px(1.),
                    self.side.width / px(1.),
                );
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .when(!expanded, |row| {
                        row.child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .h_full()
                                .child(self.render_conversation(window, cx)),
                        )
                        .child(
                            div()
                                .id("side-resize")
                                .w(px(6.))
                                .ml(px(-3.))
                                .mr(px(-3.))
                                .h_full()
                                .flex_none()
                                .cursor_col_resize()
                                .on_drag(side::SideResize, |_, _, _, cx| {
                                    cx.new(|_| sidebar::NoDragImage)
                                }),
                        )
                    })
                    .child(self.render_side(window, cx, Some(px(pane))))
                    .into_any_element()
            }
            None => self.render_conversation(window, cx).into_any_element(),
        };
        let sidebar = self.sidebar_open.then(|| self.render_sidebar(window, cx));

        h_flex()
            .key_context(APP_CONTEXT)
            .on_action(cx.listener(|this, _: &Stop, window, cx| {
                // Esc leaves an open agent; the Stop button stops the turn.
                if this.views.shown().is_some() {
                    this.esc_back = Some(std::time::Instant::now());
                    this.close_agents(0, window, cx)
                } else if this
                    .esc_back
                    .is_none_or(|t| t.elapsed() > std::time::Duration::from_millis(500))
                {
                    this.stop(cx)
                }
            }))
            .on_action(cx.listener(|this, _: &CycleMode, _, cx| this.cycle_mode(cx)))
            .on_action(
                cx.listener(|this, _: &NewSession, window, cx| this.new_task_in(None, window, cx)),
            )
            .on_action(cx.listener(|this, _: &NewWorktreeTask, window, cx| {
                this.open_task_form(None, window, cx)
            }))
            .on_action(cx.listener(|this, _: &OpenFolder, _, cx| this.open_folder(cx)))
            .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| this.toggle_sidebar(cx)))
            .on_action(cx.listener(|this, _: &ToggleSidePane, _, cx| this.toggle_side(cx)))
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
            .bg(p.window)
            .text_color(p.text)
            .children(sidebar)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .py(style::PANEL_INSET)
                    .pr(style::PANEL_INSET)
                    .when(!self.sidebar_open, |d| d.pl(style::PANEL_INSET))
                    .child(
                        v_flex()
                            .size_full()
                            .bg(p.panel)
                            .rounded(px(12.))
                            .border_1()
                            .border_color(p.border)
                            .overflow_hidden()
                            .child(self.render_header(cx))
                            .child(main),
                    ),
            )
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
    use super::{AgentexApp, Item, StatusItem, side_split};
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

    #[test]
    fn narrow_window_keeps_the_composer_usable_beside_the_pane() {
        for width in [720., 800., 900., 1000., 1180.] {
            let (pane, conversation) = side_split(width, 264., 420.);
            assert!(conversation >= 270., "{width}: {conversation}");
            assert!(pane >= 180., "{width}: {pane}");
            let available = (width - 264. - 6.).max(270. + 180.);
            assert!(
                (pane + conversation - available).abs() < 0.01,
                "{width}: {pane} + {conversation} != {available}"
            );
        }
    }

    #[test]
    fn wide_window_keeps_the_requested_pane_width() {
        assert_eq!(side_split(1180., 264., 420.), (420., 490.));
        assert_eq!(side_split(1180., 0., 420.), (420., 754.));
    }
}
