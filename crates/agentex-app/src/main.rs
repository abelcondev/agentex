//! agentex desktop app: a minimal GPUI front end for agentex-core.

mod activity;
mod attention;
mod cards;
mod composer;
mod composer_stack;
mod continuation;
mod conversation;
mod draft;
mod follow_up;
mod fonts;
mod icons;
mod issues;
mod keep_current;
mod launch;
mod mermaid;
mod notifications;
mod notify;
#[cfg(test)]
mod perf;
mod popup;
mod project_activity;
mod prose;
mod providers;
mod publish;
mod queue;
mod session_io;
mod settings;
mod side;
mod sidebar;
mod snapshot;
mod status_card;
mod streaming;
mod style;
mod subagents;
mod task_clock;
mod task_time;
mod task_worktree;
mod terminal;
mod titles;
mod transcript;
mod update;
mod usage;
mod workspace;
mod worktree;
mod worktree_chat;
mod worktrees_card;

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
    slash, tools,
};
use gpui_kit::component::{
    ActiveTheme, Disableable, Icon, IconName, Sizable,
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

use crate::style::{IconSize, Palette, TypeExt};
use crate::transcript::StatusItem;
use agentex_core::status::StatusReport;
use cards::{PendingPermission, PendingPlan, PendingQuestions, PermissionReply};
use composer::Attached;
use conversation::Conversation;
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
/// Overscan above and below the visible transcript viewport.
const TRANSCRIPT_OVERDRAW: Pixels = px(600.);
/// Estimated row height for unmeasured off-screen rows so the scrollbar thumb
/// starts proportional without measuring all items upfront.
const ESTIMATED_ROW_HEIGHT: Pixels = px(48.);
/// Window height the Branches & worktrees popover can't use: the panel inset
/// and session header above it, plus a margin below it.
const GIT_MENU_TOP_OFFSET: f32 = 96.;

fn new_transcript_list(row_count: usize) -> ListState {
    let state = ListState::new(row_count, ListAlignment::Top, TRANSCRIPT_OVERDRAW)
        .with_uniform_item_height(ESTIMATED_ROW_HEIGHT);
    state.set_follow_mode(FollowMode::Tail);
    state
}

/// Whether a transcript is scrolled to (or near) its end.
pub(crate) fn at_bottom(scroll: &ListState) -> bool {
    if scroll.is_following_tail() {
        return true;
    }
    let max = scroll.max_offset_for_scrollbar().y;
    let offset = -scroll.scroll_px_offset_for_scrollbar().y;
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
        KeyBinding::new("escape", Stop, Some("Composer > Input")),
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

/// Where app state shared across chats is saved.
fn app_state_dir() -> PathBuf {
    // Tests share a data directory, and one app at a time holds them.
    #[cfg(test)]
    return session::data_dir().join(session::new_id());
    #[cfg(not(test))]
    session::data_dir()
}

struct AgentexApp {
    rt: tokio::runtime::Handle,
    config: Config,
    /// Every live conversation (active and background), keyed by its stable
    /// runtime identity (`Conversation::token`).
    conversations: std::collections::BTreeMap<u64, Conversation>,
    /// The runtime identity of the currently open conversation.
    active: u64,
    /// Project, session catalog, worktree grouping, visibility, and navigation state.
    workspace: workspace::Workspace,
    session_io: session_io::SessionIo,
    sidebar_open: bool,
    sidebar_width: Pixels,
    /// Whether the sidebar's History section is open.
    history_open: bool,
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
    /// Per folder, whether it is its project's main checkout with history
    /// (see `local_read_only`); read once per folder, then with the git
    /// header until it is: a chat's folder can become a repository.
    main_checkout: std::cell::RefCell<std::collections::HashMap<PathBuf, bool>>,
    git_header_pending: bool,
    git_menu_pending: bool,
    /// "New worktree" picked in the open fresh task's composer.
    worktree_draft: Option<task_worktree::WorktreeDraft>,
    /// Issues being started from the Issues pane or start_worktree, by
    /// project and issue, with the calls waiting to hear of it.
    issue_starts: std::collections::HashMap<worktree::IssueKey, Vec<worktree_chat::StartReply>>,
    /// What Project chats do after the tasks they handed off.
    continuations: continuation::ContinuationState,
    /// What the local chats sent to worktree chats, and where it is.
    follow_ups: follow_up::FollowUps,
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
    /// A press on an empty part of a top row: moving now moves the window.
    window_drag: bool,
    clock: task_clock::Clock,
    activity_body: Entity<activity::ActivityBody>,
    activity: activity::Activity,
    side: side::SidePane,
    /// How the open Project chat's tasks are going, and the card that says it.
    activity_cache: project_activity::ActivityCache,
    runs: task_time::Runs,
    worktrees_card: worktrees_card::WorktreesCard,
    /// The `/` or `@` popup over the composer.
    popup: Option<popup::Popup>,
    popup_data: popup::PopupData,
    /// The settings view, shown instead of the conversation when `Some`.
    settings: Option<Entity<SettingsView>>,
    /// The composer's placeholder: it differs on the home screen.
    placeholder: &'static str,
    /// The unsent prompts of the chats that are neither open nor parked.
    drafts: draft::Drafts,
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
    /// Whether the todo panel shows the whole list.
    todos_open: bool,
    input: Entity<TextareaState>,
    scroll: ListState,
    transcript_view: Entity<transcript::TranscriptView>,
    status_card_id: u64,
    next_token: u64,
    idle_seq: u64,
    /// How much of each subscription is used.
    usage: usage::Usage,
    /// Finds and installs new releases; Settings › About shares it.
    updater: Entity<update::Updater>,
    /// Notification inbox, unread marks, attention tracking, PR cache, and sounds.
    notifications: notify::Notifications,
    /// Task branches kept current with main, and those that conflict.
    main_sync: keep_current::MainSync,
    _subscriptions: Vec<Subscription>,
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

        let usage = usage::Usage::default();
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
            .with_usage(usage.board.clone())
            .with_permissions(permissions)
            .with_hooks(hooks);
        let session_id = agent.session_id.clone();
        let (session, events) = Self::start_session(&rt, agent, 1, cx);
        let updater = {
            let (rt, auto) = (rt.clone(), config.check_updates);
            cx.new(|cx| update::Updater::new(rt, auto, cx))
        };
        let updater_sub = cx.observe(&updater, |_, _, cx| cx.notify());
        let activation = cx.observe_window_activation(window, |this, window, cx| {
            this.notifications
                .set_window_active(window.is_window_active());
            if this.notifications.window_active() {
                this.mark_open_read(cx);
            }
        });
        let items = rules_error
            .into_iter()
            .chain(hooks_error)
            .map(Item::Error)
            .collect();
        let conv = Conversation::new(
            1, session, events, session_id, provider, cwd, mcp, mode, items,
        );
        let mut this = Self {
            rt,
            config,
            conversations: std::collections::BTreeMap::from([(1, conv)]),
            active: 1,
            workspace: workspace::Workspace::new(sidebar::archived_sessions(), hidden_folders),
            session_io: session_io::SessionIo::startup(initial_prompt),
            sidebar_open: true,
            sidebar_width: style::SIDEBAR_WIDTH,
            history_open: false,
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
            worktree_draft: None,
            issue_starts: Default::default(),
            continuations: continuation::ContinuationState::open(&app_state_dir()),
            follow_ups: follow_up::FollowUps::load(),
            ending: Default::default(),
            subagent_worktrees: Vec::new(),
            subagent_tasks: Default::default(),
            subagent_watch: None,
            sidebar_search: None,
            renaming: None,
            window_drag: false,
            clock: task_clock::Clock::new(window.is_visible()),
            activity_body: activity::ActivityBody::new(cx),
            activity: Default::default(),
            side: Default::default(),
            activity_cache: Default::default(),
            runs: task_time::Runs::load(app_state_dir()),
            worktrees_card: worktrees_card::WorktreesCard::new(cx),
            settings: None,
            status_card_id: 0,
            placeholder: "",
            drafts: Default::default(),
            permission_focus: cx.focus_handle(),
            side_focus: cx.focus_handle(),
            root_focus: cx.focus_handle(),
            reveal_conversation: false,
            todos_open: false,
            popup: None,
            popup_data: Default::default(),
            input,
            scroll: new_transcript_list(0),
            transcript_view: transcript::TranscriptView::new(cx),
            next_token: 1,
            idle_seq: 0,
            usage,
            updater,
            notifications: Default::default(),
            main_sync: Default::default(),
            _subscriptions: vec![
                subscription,
                updater_sub,
                activation,
                cx.observe_window_visibility(window, |this, visibility, _, cx| {
                    this.clock.visible = visibility.is_visible();
                    this.sync_clock(true, cx);
                }),
                cx.observe_self(|this, cx| {
                    // Reply channels can close without another event in that chat.
                    let mut resolved = Vec::new();
                    for c in this.conversations_mut() {
                        if c.has_card() && c.drop_answered_cards() {
                            resolved.push(c.session_id.clone());
                        }
                    }
                    for id in resolved {
                        this.note_status(&id, id == this.conv().session_id, false);
                    }
                    // Answers and stops can happen without a provider event.
                    for c in this.conversations.values() {
                        this.runs.sync(c, &this.workspace);
                    }
                    this.sync_composer_stack(cx);
                    this.sync_clock(false, cx);
                }),
            ],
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
        this.refresh_sessions(cx);
        this.watch_subagents(cx);
        this.watch_activity(cx);
        this.watch_prs(cx);
        this.watch_usage(cx);
        let deferred = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let _ = deferred.update(cx, |this, cx| this.refresh_git_header(cx));
        })
        .detach();
        this
    }

    fn start_session(
        rt: &tokio::runtime::Handle,
        agent: Agent,
        token: u64,
        cx: &mut Context<Self>,
    ) -> (SessionHandle, Task<()>) {
        let (session, rx) = SessionHandle::spawn(rt, agent);
        (session, Self::forward_events(token, rx, cx))
    }

    fn forward_events(
        token: u64,
        mut rx: tokio::sync::mpsc::UnboundedReceiver<AgentEvent>,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        cx.spawn(async move |this, cx| {
            let executor = cx.background_executor().clone();
            while let Some(batch) = streaming::receive(&mut rx, || async {
                executor.timer(streaming::INTERVAL).await
            })
            .await
            {
                if this
                    .update(cx, |this, cx| this.dispatch_batch(token, batch, cx))
                    .is_err()
                {
                    break;
                }
                // Give input and other conversations a turn even under a backlog.
                tokio::task::yield_now().await;
            }
        })
    }

    /// The currently open conversation.
    pub(crate) fn conv(&self) -> &Conversation {
        self.conversations
            .get(&self.active)
            .expect("active conversation missing")
    }

    /// The currently open conversation, mutably.
    pub(crate) fn conv_mut(&mut self) -> &mut Conversation {
        self.conversations
            .get_mut(&self.active)
            .expect("active conversation missing")
    }

    /// Whether `token` is the currently open conversation.
    pub(crate) fn is_active(&self, token: u64) -> bool {
        token == self.active
    }

    /// All live conversations (active and background).
    pub(crate) fn conversations(&self) -> impl Iterator<Item = &Conversation> {
        self.conversations.values()
    }

    /// All live conversations mutably (active and background).
    pub(crate) fn conversations_mut(&mut self) -> impl Iterator<Item = &mut Conversation> {
        self.conversations.values_mut()
    }

    /// A live conversation (active or background) by session id.
    pub(crate) fn conversation(&self, id: &str) -> Option<&Conversation> {
        self.conversations().find(|c| c.session_id == id)
    }

    fn dispatch(&mut self, token: u64, ev: AgentEvent, cx: &mut Context<Self>) {
        self.dispatch_batch(token, vec![ev], cx);
    }

    /// Hands an ordered batch directly to the conversation it came from,
    /// without swapping or activating it. Events for closed or deleted
    /// conversations are dropped.
    fn dispatch_batch(&mut self, token: u64, batch: Vec<AgentEvent>, cx: &mut Context<Self>) {
        if !self.conversations.contains_key(&token) {
            return;
        }
        self.on_batch(token, batch, cx);
    }

    /// A live background conversation of a session, if it was left working.
    #[cfg(test)]
    pub(crate) fn parked(&self, id: &str) -> Option<&Conversation> {
        self.conversations
            .values()
            .find(|c| c.token != self.active && c.session_id == id)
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
        let cwd = cwd.unwrap_or_else(|| self.conv().cwd.clone());
        let mcp = self.mcp_for(&cwd);
        // The model last used, in any chat (see `Config::save_last_used`).
        let provider = provider.unwrap_or_else(|| {
            Config::load()
                .and_then(|c| c.provider(None))
                .unwrap_or_else(|_| self.conv().provider.clone())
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
        self.conversations()
            .filter_map(|c| c.mcp.as_ref())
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
        let token = self.open_agent(agent, provider, mcp, cx);
        let (key, draft) = (self.draft_key(), self.take_draft(cx));
        let old_token = self.active;
        self.active = token;
        self.leave(old_token, key, draft);
        self.load_draft();
        self.after_switch(cx);
    }

    /// Starts `agent` with the rules and hooks of its folder, as a
    /// conversation nobody has open yet; its token.
    fn open_agent(
        &mut self,
        agent: Agent,
        provider: ProviderConfig,
        mcp: Option<Arc<Mcp>>,
        cx: &mut Context<Self>,
    ) -> u64 {
        let (permissions, rules_error) = load_permissions(&agent.cwd);
        let (hooks, hooks_error) = load_hooks(&agent.cwd);
        let agent = agent
            .with_mcp(mcp.clone())
            .with_web_search(self.config.web_search.clone())
            .with_memory(self.config.memory)
            .with_usage(self.usage.board.clone())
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
        let mut conv = Conversation::new(
            token, session, events, session_id, provider, cwd, mcp, mode, items,
        );
        conv.todos = todos;
        conv.usage = usage;
        conv.context_tokens = context_tokens;
        self.conversations.insert(token, conv);
        token
    }

    /// Opens a saved chat in the background, as one left while it works.
    fn resume_saved(&mut self, saved: Session, cx: &mut Context<Self>) -> u64 {
        // Keep the session's provider and model if that provider still exists.
        let provider = slash::resumed_provider(&self.config, &saved, &self.conv().provider);
        let mcp = self.mcp_for(&saved.cwd);
        self.open_agent(Agent::resume(saved, provider.clone()), provider, mcp, cx)
    }

    /// Whether a provider/effort save is pending for a conversation that will
    /// actually write to disk.
    fn provider_save_pending(&self, conv: &Conversation) -> bool {
        conv.session.provider_save_pending()
            && (conv.session.is_persisted()
                || self.is_saved(&conv.session_id)
                || conv.items.iter().any(|i| matches!(i, Item::User { .. })))
    }

    /// Whether leaving or reclaiming `conv` would cut work short, drop a
    /// pending request, lose unsaved results, or kill a running background task.
    fn is_protected_background(&self, conv: &Conversation) -> bool {
        if conv.token == self.active {
            return true;
        }
        conv.busy()
            || !conv.recovered.is_empty()
            || conv.session.working()
            || conv.session.has_pending_followups()
            || conv.session.has_running_tasks()
            || conv.session.has_unsaved_changes()
            || conv.unseen_error
            || self.workspace.title_pending(&conv.session_id)
            || self.provider_save_pending(conv)
            || !conv.session.is_persisted()
    }

    /// Evicts an idle, safely persisted background conversation, preserving its
    /// draft and image attachments in `self.drafts` before releasing its
    /// `SessionHandle`, event task, transcript items, and MCP reference.
    fn evict_conversation(&mut self, token: u64) {
        let Some(conv) = self.conversations.remove(&token) else {
            return;
        };
        let draft = draft::Draft::background(conv.restore_input, conv.attachments);
        self.keep_draft(draft::DraftKey::Chat(conv.session_id), draft);
    }

    /// Enforces [`conversation::MAX_IDLE_BACKGROUND`] over idle, safely
    /// persisted background conversations (LRU eviction). Background
    /// conversations waiting only on tokio-side work (turn teardown, provider
    /// saves, or running background tasks) arm a watcher to re-check once clear.
    pub(crate) fn reclaim_idle_conversations(&mut self, cx: &mut Context<Self>) {
        let bg_tokens: Vec<u64> = self
            .conversations
            .keys()
            .copied()
            .filter(|&t| t != self.active)
            .collect();
        for token in bg_tokens {
            let protected = self
                .conversations
                .get(&token)
                .is_some_and(|c| self.is_protected_background(c));
            if protected {
                let needs_watch = self.conversations.get(&token).is_some_and(|c| {
                    c.reclaim_watch.is_none()
                        && !c.running
                        && !c.has_card()
                        && c.pending_attachments.is_empty()
                        && !c.unseen_error
                        && !c.session.has_unsaved_changes()
                        && c.session.is_persisted()
                        && !self.workspace.title_pending(&c.session_id)
                        && (c.session.working()
                            || self.provider_save_pending(c)
                            || c.session.background_busy()
                            || c.session.has_running_tasks())
                });
                let watch = if needs_watch {
                    self.watch_background_idle(token, cx)
                } else {
                    None
                };
                if let Some(conv) = self.conversations.get_mut(&token) {
                    conv.idle_seq = None;
                    if let Some(watch) = watch {
                        conv.reclaim_watch = Some(watch);
                    }
                }
            } else if let Some(conv) = self.conversations.get_mut(&token) {
                conv.reclaim_watch = None;
                if conv.idle_seq.is_none() {
                    self.idle_seq += 1;
                    conv.idle_seq = Some(self.idle_seq);
                }
            }
        }
        let mut idle: Vec<(u64, u64)> = self
            .conversations
            .values()
            .filter(|c| c.token != self.active)
            .filter_map(|c| c.idle_seq.map(|seq| (c.token, seq)))
            .collect();
        if idle.len() <= conversation::MAX_IDLE_BACKGROUND {
            return;
        }
        idle.sort_by_key(|&(_, seq)| seq);
        let evict_count = idle.len() - conversation::MAX_IDLE_BACKGROUND;
        for (token, _) in idle.into_iter().take(evict_count) {
            self.evict_conversation(token);
        }
    }

    /// Spawns a lightweight watcher for a background conversation whose only
    /// remaining eviction blocker is tokio-side work.
    fn watch_background_idle(&self, token: u64, cx: &mut Context<Self>) -> Option<Task<()>> {
        let conv = self.conversations.get(&token)?;
        let session = conv.session.clone();
        let wait_working = session.working();
        let wait_provider = self.provider_save_pending(conv);
        let wait_tasks = session.has_running_tasks() || session.background_busy();
        if !wait_working && !wait_provider && !wait_tasks {
            return None;
        }
        let mut tasks_rx = wait_tasks.then(|| session.tasks_changes());
        let mut bg_rx = wait_tasks.then(|| session.background_changes());
        Some(cx.spawn(async move |this, cx| {
            if wait_working {
                session.idle().await;
            }
            if wait_provider {
                session.wait_provider_saves().await;
            }
            if let (Some(tasks_rx), Some(bg_rx)) = (tasks_rx.as_mut(), bg_rx.as_mut())
                && (session.has_running_tasks() || session.background_busy())
            {
                futures::future::select(
                    std::pin::pin!(tasks_rx.changed()),
                    std::pin::pin!(bg_rx.changed()),
                )
                .await;
            }
            let _ = this.update(cx, |this, cx| {
                if let Some(conv) = this.conversations.get_mut(&token) {
                    conv.reclaim_watch = None;
                }
                this.reclaim_idle_conversations(cx);
            });
        }))
    }

    /// Keeps the conversation just left, with its draft, if it still works or
    /// holds unsaved/protected state; else cancels and removes it, and its
    /// draft waits under `key`.
    fn leave(&mut self, old_token: u64, key: draft::DraftKey, draft: draft::Draft) {
        let keep = self.conversations.get(&old_token).is_some_and(|old| {
            // Reopening from disk before a queued rename or provider save finishes
            // would start a second agent with stale metadata; unsaved results and
            // running background tasks must also stay live.
            old.busy()
                || !old.recovered.is_empty()
                || old.session.working()
                || old.session.has_pending_followups()
                || old.session.has_running_tasks()
                || old.session.has_unsaved_changes()
                || self.workspace.title_pending(&old.session_id)
                || self.provider_save_pending(old)
        });
        if keep {
            if let Some(old) = self.conversations.get_mut(&old_token) {
                old.restore_input = draft.content;
                old.attachments = draft.images;
                old.idle_seq = None;
            }
        } else if let Some(old) = self.conversations.remove(&old_token) {
            old.session.cancel();
            self.keep_draft(key, draft);
        }
    }

    /// What follows opening another conversation.
    fn after_switch(&mut self, cx: &mut Context<Self>) {
        self.session_io.cancel_open();
        {
            let conv = self.conv_mut();
            conv.idle_seq = None;
            conv.unseen_error = false;
            conv.reclaim_watch = None;
        }
        self.reclaim_idle_conversations(cx);
        let id = self.conv().session_id.clone();
        self.notifications.mark_open_read(&id, false);
        self.forget_popup_files();
        let has_card = self.conv().has_card();
        self.conv_mut().focus_permission = has_card;
        self.renaming = None;
        self.settings = None;
        self.git_menu_open = false;
        self.model_picker_open = false;
        self.git_snapshot = None;
        self.git_header = None;
        self.refresh_git_header(cx);
        self.watch_activity(cx);
        self.reveal_conversation = true;
        if self.side.tree_root.as_deref() != Some(self.conv().cwd.as_path()) {
            self.side.preview = None;
            self.side.open_dirs.clear();
        }
        if self.side.open {
            self.show_side_tab(self.side.tab, cx);
        }
        self.refresh_after_switch(cx);
        // Start pinned, independent of the previous transcript's offset and
        // any pending scroll requests on its handle.
        self.reset_transcript_scroll();
        cx.notify();
    }

    fn open_session(&mut self, id: &str, cx: &mut Context<Self>) {
        self.session_io.cancel_open();
        if id == self.conv().session_id {
            return;
        }
        // Left while it worked: it comes back as it is now.
        if let Some(target_token) = self
            .conversations
            .values()
            .find(|c| c.token != self.active && c.session_id == id)
            .map(|c| c.token)
        {
            // Opened again: its folder comes back to the list if it was removed.
            let cwd = self.conversations[&target_token].cwd.clone();
            self.unhide_project(&cwd, cx);
            let (key, draft) = (self.draft_key(), self.take_draft(cx));
            let old_token = self.active;
            self.active = target_token;
            self.leave(old_token, key, draft);
            // Never opened before (start_worktree made it): an empty composer.
            self.conv_mut()
                .restore_input
                .get_or_insert_with(|| "".into());
            self.after_switch(cx);
            return;
        }
        self.request_history(id, cx);
    }

    fn install_history(&mut self, result: anyhow::Result<Session>, cx: &mut Context<Self>) {
        let saved = match result {
            Ok(s) => s,
            Err(e) => {
                self.conv_mut().items.push(Item::Error(format!("{e:#}")));
                cx.notify();
                return;
            }
        };
        // Opened in the background while this was read, for a follow-up or
        // to go on after a task: one agent per chat.
        if self.conversation(&saved.id).is_some() {
            self.open_session(&saved.id, cx);
            return;
        }
        // Keep the session's provider and model if that provider still exists.
        let provider = slash::resumed_provider(&self.config, &saved, &self.conv().provider);
        let mcp = self.mcp_for(&saved.cwd);
        self.install(Agent::resume(saved, provider.clone()), provider, mcp, cx);
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.conv().stopping {
            return;
        }
        let text = self.input.read(cx).value().trim().to_string();
        if text.is_empty() && self.conv().attachments.is_empty() {
            return;
        }
        self.session_io.cancel_open();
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
            self.conv_mut().items.push(Item::Notice(why.into()));
            self.scroll_to_bottom();
            cx.notify();
            return;
        }
        // Said here, so the prompt and its images stay in the composer.
        if !self.conv().attachments.is_empty() && !self.conv().provider.supports_images() {
            let err = format!(
                "{} ({}/{}). Remove the images, or pick a model with vision; set `images = true` in the provider's config if this one has it.",
                images::UNSUPPORTED,
                self.conv().provider.name,
                self.conv().provider.model
            );
            self.conv_mut().items.push(Item::Error(err));
            self.scroll_to_bottom();
            cx.notify();
            return;
        }
        if self.conv().attachments.is_empty() && slash::is_status(&text) {
            self.input.update(cx, |s, cx| s.set_value("", window, cx));
            self.show_status(cx);
            return;
        }
        // /mode, /model and /effort only change settings, so they run mid-turn too;
        // /help, /plugins and /skill (without a name) only show or save text.
        let command = text.split_whitespace().next().unwrap_or("");
        let plugins = slash::plugins_args(&text).map(str::to_string);
        if self.conv().attachments.is_empty()
            && (command == "/help" || slash::is_skill_list(&text) || plugins.is_some())
        {
            let reply = if command == "/help" {
                slash::help(slash::Client::App, &text["/help".len()..], &self.conv().cwd)
            } else if let Some(args) = &plugins {
                agentex_core::plugins::command(args)
            } else {
                slash::skills(&self.conv().cwd)
            };
            self.input.update(cx, |s, cx| s.set_value("", window, cx));
            self.conv_mut().items.push(Item::Notice(reply));
            self.scroll_to_bottom();
            cx.notify();
            return;
        }
        if self.conv().attachments.is_empty()
            && matches!(command, "/mode" | "/model" | "/effort" | "/variant")
        {
            let args = &text[command.len()..];
            let reply = if command == "/mode" {
                let r = slash::mode(self.conv().mode, args);
                if let Some(m) = r.switch {
                    self.switch_mode(m);
                }
                r.text
            } else if command != "/model" {
                let r = slash::effort(&self.conv().provider, args);
                if let Some(p) = r.switch {
                    if let Ok(c) = Config::load() {
                        self.config = c;
                    }
                    self.conv_mut().provider = p.clone();
                    self.conv().session.send(Command::SetProvider(p));
                }
                r.text
            } else {
                if let Ok(c) = Config::load() {
                    self.config = c;
                }
                let r = slash::model(&self.config, &self.conv().provider, args);
                if let Some(p) = r.switch {
                    if let Ok(c) = Config::load() {
                        self.config = c;
                    }
                    self.conv_mut().provider = p.clone();
                    self.conv().session.send(Command::SetProvider(p));
                }
                r.text
            };
            self.input.update(cx, |s, cx| s.set_value("", window, cx));
            self.conv_mut().items.push(Item::Notice(reply));
            self.scroll_to_bottom();
            cx.notify();
            return;
        }
        if self.conv().turn_active() {
            if self.conv().attachments.is_empty()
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
                self.conv_mut().items.push(Item::Error(format!(
                    "{command} can't run while the agent works; wait for the turn to end, or Stop it"
                )));
                self.scroll_to_bottom();
                cx.notify();
                return;
            }
            let content = self.input.read(cx).content();
            self.set_composer("", window, cx);
            let cwd = self.conv().cwd.clone();
            self.unhide_project(&cwd, cx);
            let attachments = std::mem::take(&mut self.conv_mut().attachments);
            let pending = self.conv().session.follow_up(
                Prompt {
                    text,
                    images: attachments.iter().map(|a| a.source.clone()).collect(),
                },
                Followup::Guide,
            );
            self.note_asked(Some(pending.id));
            self.conv_mut().pending_attachments.push((
                pending.id,
                draft::Draft::background(Some(content), attachments),
            ));
            cx.notify();
            return;
        }
        if self.conv().attachments.is_empty() {
            if matches!(text.as_str(), "/new" | "/clear") {
                self.input.update(cx, |s, cx| s.set_value("", window, cx));
                self.clear_to_history(cx);
                return;
            }
            if matches!(command, "/resume" | "/continue") {
                let args = &text[command.len()..];
                if args.trim() == "latest" || (command == "/continue" && args.trim().is_empty()) {
                    self.session_io.resume_latest(text);
                    self.refresh_sessions(cx);
                    return;
                }
                match slash::resume(
                    &command[1..],
                    args,
                    &self.conv().cwd,
                    &self.conv().session_id,
                ) {
                    Ok(target) => {
                        self.input.update(cx, |s, cx| s.set_value("", window, cx));
                        match target {
                            slash::ResumeTarget::Pick => {
                                self.settings = None;
                                self.sidebar_open = true;
                                self.refresh_sessions(cx);
                                self.conv_mut().items.push(Item::Notice(
                                    "Pick a task in the sidebar to resume it".into(),
                                ));
                                cx.notify();
                            }
                            slash::ResumeTarget::Id(id) => self.open_session(&id, cx),
                        }
                    }
                    Err(text) => {
                        self.conv_mut().items.push(Item::Notice(text));
                        self.scroll_to_bottom();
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
                        let cwd = self.conv().cwd.clone();
                        self.unhide_project(&cwd, cx);
                        self.conv().session.send(Command::Fork(id));
                    }
                    Err(_) => self.conv_mut().items.push(Item::Error(
                        "usage: /fork [latest|ID]; or open a prompt's rewind menu and pick Fork from here"
                            .into(),
                    )),
                }
                self.scroll_to_bottom();
                cx.notify();
                return;
            }
        }
        self.input.update(cx, |s, cx| s.set_value("", window, cx));
        if command == "/compact" && self.conv().attachments.is_empty() {
            let args = text.trim()["/compact".len()..].trim();
            self.conv_mut().running = true;
            self.conv().session.send(Command::Compact(
                (!args.is_empty()).then(|| args.to_string()),
            ));
            cx.notify();
            return;
        }
        self.note_asked(None);
        let attached = std::mem::take(&mut self.conv_mut().attachments);
        // A task made in this folder: it comes back to the list if it was
        // removed from it.
        let cwd = self.conv().cwd.clone();
        self.unhide_project(&cwd, cx);
        self.conv_mut().items.push(Item::User {
            text: text.clone().into(),
            images: attached.iter().map(|a| a.preview.clone()).collect(),
            checkpoint: None,
            elapsed: None,
            show_work: false,
        });
        self.conv_mut().turn_started = Some(std::time::Instant::now());
        self.conv_mut().rewind_menu = None;
        self.conv_mut().running = true;
        self.conv().session.send(Command::Prompt(Prompt {
            text,
            images: attached.into_iter().map(|a| a.source).collect(),
        }));
        // New chats start on the model last used.
        if let Err(e) = Config::save_last_used(&self.conv().provider) {
            eprintln!("could not save the model last used: {e:#}");
        }
        // A new task shows in the sidebar at once, so it can be left and
        // gone back to while it works.
        self.refresh_sessions(cx);
        self.scroll_to_bottom();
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
                self.conv_mut().attachments.push(a);
                let num = self.conv().attachments.len();
                self.insert_image_reference(num, window, cx);
            }
            Err(e) => self
                .conv_mut()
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

    /// Synchronizes the active conversation's incremental transcript layout
    /// cache with `self.scroll` (`ListState`), applying only the minimal
    /// reset, splice, or per-row remeasurement.
    pub(crate) fn sync_active_transcript(&mut self) {
        let running = self.conv().running;
        let sync = {
            let conv = self.conv_mut();
            conv.transcript.sync(&conv.items, running)
        };
        if let Some(count) = sync.reset {
            let following = self.scroll.is_following_tail();
            self.scroll
                .reset_with_uniform_height(count, ESTIMATED_ROW_HEIGHT);
            if following {
                self.scroll.set_follow_mode(FollowMode::Tail);
            }
        } else if let Some((old_range, new_count)) = sync.splice {
            self.scroll.splice(old_range, new_count);
        } else if self.scroll.item_count() != self.conv().transcript.row_count() {
            let count = self.conv().transcript.row_count();
            let following = self.scroll.is_following_tail();
            self.scroll
                .reset_with_uniform_height(count, ESTIMATED_ROW_HEIGHT);
            if following {
                self.scroll.set_follow_mode(FollowMode::Tail);
            }
        }
        if sync.remeasure_all {
            self.scroll.remeasure();
        } else {
            for row_ix in sync.remeasure {
                self.scroll.remeasure_items(row_ix..row_ix + 1);
            }
        }
    }

    /// Replaces `self.scroll` with a fresh `ListState` pinned to the end of
    /// the active conversation.
    fn reset_transcript_scroll(&mut self) {
        let running = self.conv().running;
        let count = {
            let conv = self.conv_mut();
            conv.transcript.sync(&conv.items, running);
            conv.transcript.row_count()
        };
        self.scroll = new_transcript_list(count);
    }

    /// Snaps the transcript to its end and engages tail-following so
    /// `at_bottom()` updates on the same frame.
    pub(crate) fn scroll_to_bottom(&mut self) {
        self.sync_active_transcript();
        self.scroll.set_follow_mode(FollowMode::Tail);
    }

    /// Runs `f` on the tool row of call `id`, wherever it is now: the open
    /// transcript or a parked conversation's.
    pub(crate) fn with_tool_item(&mut self, id: &str, mut f: impl FnMut(&mut Item)) {
        let is_call = |item: &Item| matches!(item, Item::Tool { id: tid, .. } if tid == id);
        for c in self.conversations_mut() {
            if let Some((ix, item)) = c
                .items
                .iter_mut()
                .enumerate()
                .rev()
                .find(|(_, item)| is_call(item))
            {
                f(item);
                c.transcript.mark_item_changed(ix);
                return;
            }
        }
    }

    /// Applies a batch directly to conversation `token`. Window-owned effects
    /// (scroll, composer, activity watch, git header) only run when `token` is
    /// the active conversation.
    fn on_batch(&mut self, token: u64, batch: Vec<AgentEvent>, cx: &mut Context<Self>) {
        let open = self.is_active(token);
        let follow = open && at_bottom(&self.scroll);
        let mut redraw = open;
        let mut reclaim = false;
        for ev in batch {
            let changed = self.on_event(token, ev, cx);
            redraw |= changed;
            reclaim |= !open && changed;
        }
        if reclaim {
            self.reclaim_idle_conversations(cx);
        }
        if self.is_active(token) {
            self.sync_active_transcript();
            if follow {
                self.scroll.set_follow_mode(FollowMode::Tail);
            }
        }
        if redraw {
            cx.notify();
        }
    }

    /// Returns whether anything outside the transcript may need a redraw.
    fn on_event(&mut self, token: u64, ev: AgentEvent, cx: &mut Context<Self>) -> bool {
        let open = self.is_active(token);
        let mut restate = !streaming::is_delta(&ev);
        let ended = matches!(ev, AgentEvent::TurnEnded);
        {
            let Some(conv) = self.conversations.get_mut(&token) else {
                return false;
            };
            self.runs.event(conv, &ev, &self.workspace);
            let mut live = transcript::Live {
                running: conv.running,
                failed: conv.turn_failed,
                started: conv.turn_started.take(),
            };
            let change = transcript::apply(&mut conv.items, &mut live, &ev, cx);
            conv.transcript.note_change(change);
            (conv.running, conv.turn_failed, conv.turn_started) =
                (live.running, live.failed, live.started);
            match &ev {
                AgentEvent::TextDelta(_) | AgentEvent::ThinkingDelta(_) => conv.answering = true,
                AgentEvent::ToolCall { .. }
                | AgentEvent::PermissionRequest { .. }
                | AgentEvent::Question { .. }
                | AgentEvent::PlanApproval { .. } => (conv.answering, conv.acted) = (true, true),
                // The request starts over: what it streamed is dropped.
                AgentEvent::Retrying { .. } => conv.answering = conv.acted,
                _ => {}
            }
            // A mode switch may have answered a card: the call goes on.
            if conv.has_card() {
                restate |= conv.drop_answered_cards();
            }
            // A live row may have loaded before the tool created the file.
            if let transcript::TranscriptChange::ToolResult(ix) = change
                && let Some(path) = transcript::image_path(&conv.items[ix])
            {
                cx.remove_asset::<transcript::Thumbnail>(&conv.cwd.join(path));
            }
            if let transcript::TranscriptChange::ToolResult(ix) = change
                && issues::changed_issues(&conv.items[ix])
            {
                let cwd = conv.cwd.clone();
                self.invalidate_issues(&cwd, cx);
            }
        }
        match ev {
            AgentEvent::TurnStarted => {
                self.note_turn(token, true);
                // The agent looks again at what its folder is as a prompt
                // starts; so does what the chat shows.
                if open && !self.local_read_only() {
                    self.refresh_git_header(cx);
                }
            }
            AgentEvent::FollowupSent { id, text, guided } => {
                self.follow_up_sent(&text);
                if let Some(conv) = self.conversations.get_mut(&token) {
                    self.continuations.store.taken(&conv.session_id, id);
                    // A guide joins a turn that may have answered already.
                    conv.answering &= guided;
                    conv.acted &= guided;
                    // The work so far was for the message before; what
                    // follows counts for this one.
                    if guided && let Some(started) = conv.turn_started {
                        transcript::set_elapsed(&mut conv.items, started);
                        conv.turn_started = Some(std::time::Instant::now());
                    }
                    if let Some(at) = conv.asked_queued.remove(&id) {
                        // One edited meanwhile may be newer than those
                        // taken after it.
                        conv.asked = conv.asked.max(Some(at));
                    }
                    let images = conv
                        .take_pending(id)
                        .unwrap_or_default()
                        .images
                        .into_iter()
                        .map(|a| a.preview)
                        .collect();
                    conv.running = true;
                    conv.items.push(Item::user(text, images));
                    conv.rewind_menu = None;
                }
            }
            AgentEvent::FollowupUnfinished { text, why } => {
                self.follow_up_unfinished(token, &text, why)
            }
            AgentEvent::FollowupsDropped(dropped) => {
                for p in dropped {
                    let follow_up = self.follow_up_dropped(token, &p.prompt.text);
                    let Some(conv) = self.conversations.get_mut(&token) else {
                        break;
                    };
                    self.continuations.store.dropped(&conv.session_id, p.id);
                    let draft = conv.take_pending(p.id).unwrap_or_else(|| {
                        draft::Draft::background(Some(p.prompt.text.into()), Vec::new())
                    });
                    if !follow_up {
                        conv.recovered.push(draft);
                    }
                }
            }
            AgentEvent::FollowupRemoved { id } => {
                let removed = self.conversations.get_mut(&token).map(|conv| {
                    let task = conv.session_id.clone();
                    self.continuations.store.dropped(&task, id);
                    (task, conv.take_pending(id))
                });
                if let Some((task, Some(draft))) = removed {
                    self.follow_up_removed(&task, &draft);
                }
                self.queue_shrank(token);
            }
            AgentEvent::CancelConfirmed => {
                if let Some(conv) = self.conversations.get_mut(&token) {
                    conv.stopping = false;
                }
            }
            AgentEvent::Settled(outcome) => self.chat_settled(token, outcome, cx),
            AgentEvent::TextDelta(_)
            | AgentEvent::ThinkingDelta(_)
            | AgentEvent::ToolCall { .. }
            | AgentEvent::ToolOutput { .. }
            | AgentEvent::ToolResult { .. }
            | AgentEvent::Notice(_)
            | AgentEvent::Retrying { .. }
            | AgentEvent::Compacted { .. } => {}
            AgentEvent::Error(_) => {
                if !open && let Some(conv) = self.conversations.get_mut(&token) {
                    conv.unseen_error = true;
                }
            }
            AgentEvent::PermissionRequest {
                tool,
                summary,
                diff,
                allow_always,
                project_rules,
                reply,
            } => {
                let diff = diff.and_then(|d| DiffView::new(&d, true, cx));
                if let Some(conv) = self.conversations.get_mut(&token) {
                    self.notifications.new_request(&conv.session_id);
                    conv.pending.push_back(PendingPermission {
                        tool,
                        summary,
                        diff,
                        allow_always,
                        project_rules,
                        rules_file: if conv.provider.api
                            == agentex_core::config::ApiKind::ClaudeCode
                        {
                            cards::CLAUDE_RULES
                        } else {
                            cards::AGENTEX_RULES
                        },
                        reply: PermissionReply::Tool(reply),
                    });
                    if conv.pending.len() == 1 {
                        conv.card_row = 0;
                    }
                    conv.focus_permission = open;
                }
            }
            AgentEvent::HookReview { hooks, reply } => {
                if let Some(conv) = self.conversations.get_mut(&token) {
                    self.notifications.new_request(&conv.session_id);
                    conv.pending.push_back(PendingPermission {
                        tool: String::new(),
                        summary: hooks.join("\n"),
                        diff: None,
                        allow_always: false,
                        project_rules: Vec::new(),
                        rules_file: cards::AGENTEX_RULES,
                        reply: PermissionReply::HookTrust(reply),
                    });
                    if conv.pending.len() == 1 {
                        conv.card_row = 0;
                    }
                    conv.focus_permission = open;
                }
            }
            AgentEvent::Checkpoint { id } => {
                if let Some(conv) = self.conversations.get_mut(&token)
                    && let Some(Item::User { checkpoint, .. }) = conv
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
                if let Some(conv) = self.conversations.get_mut(&token) {
                    conv.items = items_from_history(&history, &marks, &conv.cwd, cx);
                    conv.transcript.invalidate_all();
                    conv.expanded_groups.clear();
                    conv.items.push(Item::Notice(report));
                    conv.todos = todos;
                    conv.rewind_menu = None;
                    if let Some(prompt) = prompt {
                        conv.restore_input = Some(follow_up::own_words(prompt).into());
                    }
                }
                self.end_rewound_continuations(token, cx);
            }
            AgentEvent::Forked {
                parent,
                session_id,
                report,
                prompt,
                history,
                marks,
                todos,
                ..
            } => {
                if let Some(conv) = self.conversations.get_mut(&token) {
                    self.follow_ups.forked(&conv.session_id, &session_id);
                    conv.session_id = session_id;
                    conv.items = items_from_history(&history, &marks, &conv.cwd, cx);
                    conv.transcript.invalidate_all();
                    conv.expanded_groups.clear();
                    conv.items.push(Item::Notice(report));
                    conv.todos = todos;
                    conv.rewind_menu = None;
                    if let Some(prompt) = prompt {
                        conv.restore_input = Some(follow_up::own_words(prompt).into());
                    }
                }
                if open {
                    self.watch_activity(cx);
                    self.reset_transcript_scroll();
                }
                self.end_continuations(&parent);
                self.refresh_sessions(cx);
            }
            AgentEvent::Question {
                questions, reply, ..
            } => {
                if let Some(conv) = self.conversations.get_mut(&token) {
                    self.notifications.new_request(&conv.session_id);
                    conv.questions = Some(PendingQuestions {
                        picked: vec![Vec::new(); questions.len()],
                        page: 0,
                        questions,
                        // Made in render, which has the window.
                        other: Vec::new(),
                        reply,
                    });
                    if conv.pending.is_empty() {
                        conv.card_row = 0;
                    }
                    conv.focus_permission = open;
                }
            }
            AgentEvent::PlanApproval { plan, reply, .. } => {
                let plan_view = cx.new(|cx| crate::prose::view(&plan, cx));
                if let Some(conv) = self.conversations.get_mut(&token) {
                    self.notifications.new_request(&conv.session_id);
                    conv.plan = Some(PendingPlan {
                        plan: plan_view,
                        feedback: None,
                        reply,
                    });
                    if conv.pending.is_empty() && conv.questions.is_none() {
                        conv.card_row = 0;
                    }
                    conv.focus_permission = open;
                }
            }
            AgentEvent::ModeChanged(m) => {
                if let Some(conv) = self.conversations.get_mut(&token) {
                    let was = std::mem::replace(&mut conv.mode, m);
                    conv.items.push(Item::Notice(match m {
                        Mode::Plan => {
                            "Plan mode on: the model will plan before changing anything".into()
                        }
                        m if was == Mode::Plan => {
                            format!("Plan approved; mode is back to {}", m.label())
                        }
                        m => format!("Mode is now {}", m.label()),
                    }));
                }
            }
            AgentEvent::StartWorktree {
                issue,
                prompt,
                model,
                effort,
                reason,
                then,
                reply,
                ..
            } => {
                let on = (model, effort, reason);
                self.start_issue_chat(token, issue, prompt, on, then, reply, cx)
            }
            AgentEvent::ProjectStatus { reply } => {
                // The asking chat's project, whichever chat is open.
                if let Some(conv) = self.conversations.get(&token) {
                    let _ = reply.send(self.activity_for(&conv.cwd).summary());
                }
            }
            AgentEvent::FollowUpWorktree { request, reply, .. } => {
                self.follow_up_worktree(token, request, reply, cx)
            }
            AgentEvent::Todos(t) => {
                if let Some(conv) = self.conversations.get_mut(&token) {
                    conv.todos = t;
                }
            }
            AgentEvent::Usage(u) => {
                if let Some(conv) = self.conversations.get_mut(&token) {
                    conv.usage = u;
                }
            }
            AgentEvent::ContextTokens(t) => {
                if let Some(conv) = self.conversations.get_mut(&token) {
                    conv.context_tokens = t;
                }
            }
            AgentEvent::ContextWindow(w) => {
                if let Some(conv) = self.conversations.get_mut(&token) {
                    conv.context_window = w;
                }
            }
            AgentEvent::ContextBreakdown(b) => {
                if let Some(conv) = self.conversations.get_mut(&token) {
                    conv.context_breakdown = b;
                }
            }
            AgentEvent::TurnEnded => {
                self.note_turn(token, false);
                if let Some(provider) = self.conversations.get(&token).map(|c| c.provider.clone()) {
                    self.usage_after_turn(&provider, cx);
                }
                // The agent may have merged main and resolved a conflict:
                // read before the restate below, so no stale "Blocked".
                self.recheck_main_trouble_after_turn(token, cx);
                // The turn may have added or removed files in the active folder.
                let same_cwd = open
                    || self
                        .conversations
                        .get(&token)
                        .is_some_and(|c| c.cwd == self.conv().cwd);
                if same_cwd {
                    self.forget_popup_files();
                }
                // The session was saved (and maybe titled).
                self.refresh_sessions(cx);
                if open {
                    self.refresh_git_header(cx);
                }
                // The main checkout's sync may have waited for this turn.
                self.retry_main_sync_after_turn(token, cx);
            }
        }
        if let Some(c) = self.conversations.get(&token) {
            self.runs.sync(c, &self.workspace);
        }
        if restate && let Some(id) = self.conversations.get(&token).map(|c| c.session_id.clone()) {
            self.note_status(&id, open, false);
        }
        if ended {
            self.turn_ended_unseen(token, cx);
            self.refresh_prs(cx);
        }
        restate || self.runs.changed
    }

    /// A turn ended: if the user didn't see it, it goes in the inbox and
    /// sounds, as finished unless it now needs the user (then
    /// [`Self::note_status`] told them).
    fn turn_ended_unseen(&mut self, token: u64, cx: &mut Context<Self>) {
        let open = self.is_active(token);
        let Some((id, cwd)) = self
            .conversations
            .get(&token)
            .map(|c| (c.session_id.clone(), c.cwd.clone()))
        else {
            return;
        };
        let status = self.status(&id);
        let branch = self.task_branch(&cwd);
        let outcome = self.notifications.notify_turn_finished(
            &id,
            status,
            open,
            self.settings.is_some(),
            branch
                .as_ref()
                .map(|t| (t.repo.as_path(), t.branch.as_str())),
            &self.config.sounds,
            std::time::Instant::now(),
            session::now_ms(),
        );
        if outcome == notify::FinishNotice::Held {
            self.spawn_hold_release(id, cx);
        }
    }

    /// The open conversation is in view again: its notice is read.
    fn mark_open_read(&mut self, cx: &mut Context<Self>) {
        let id = self.conv().session_id.clone();
        if self
            .notifications
            .mark_open_read(&id, self.settings.is_some())
        {
            cx.notify();
        }
    }

    fn respond(&mut self, decision: Decision, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(p) = self.conv_mut().pending.pop_front() {
            self.conv_mut().card_row = 0;
            self.conv_mut().focus_permission = !self.conv_mut().pending.is_empty()
                || self.conv().questions.is_some()
                || self.conv().plan.is_some();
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
        let Some(p) = self.conv_mut().questions.as_mut() else {
            return;
        };
        if p.questions[p.page].multi_select {
            return self.toggle_option(option, cx);
        }
        p.picked[p.page] = vec![option];
        self.advance_questions(window, cx);
    }

    fn toggle_option(&mut self, option: usize, cx: &mut Context<Self>) {
        if let Some(p) = self.conv_mut().questions.as_mut() {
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
        match &self.conv().questions {
            Some(p) if p.is_last_page() => self.answer_questions(true, window, cx),
            Some(_) => self.turn_question_page(1, window, cx),
            None => {}
        }
    }

    fn turn_question_page(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(p) = self.conv_mut().questions.as_mut() {
            let page = p.page as isize + delta;
            if (0..p.questions.len() as isize).contains(&page) {
                p.page = page as usize;
                self.conv_mut().card_row = 0;
                window.focus(&self.permission_focus, cx);
            }
        }
        cx.notify();
    }

    /// Sends the answers, or none when `submit` is false (skipped).
    fn answer_questions(&mut self, submit: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(p) = self.conv_mut().questions.take() {
            let answers = if submit { p.answers(cx) } else { Vec::new() };
            let _ = p.reply.send(answers);
        }
        self.after_card(window, cx);
    }

    /// Focus goes to the next card, or back to the composer.
    fn after_card(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.conv_mut().card_row = 0;
        if self.conv().pending.is_empty()
            && self.conv().questions.is_none()
            && self.conv().plan.is_none()
        {
            self.input.update(cx, |s, cx| s.focus(window, cx));
        } else {
            window.focus(&self.permission_focus, cx);
        }
        cx.notify();
    }

    /// Approves the plan, or keeps planning with the typed feedback.
    fn answer_plan(&mut self, approve: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(p) = self.conv_mut().plan.take() {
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
            .conv()
            .plan
            .as_ref()
            .and_then(|p| p.feedback.as_ref())
            .is_some_and(|f| !f.read(cx).value().trim().is_empty());
        let approve = cards::plan_confirm_approves(self.conv().card_row, typed);
        self.answer_plan(approve, window, cx);
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        if self.conv().turn_active() && !self.conv().stopping {
            self.conv_mut().stopping = true;
            self.stop_continuations();
            self.conv().session.cancel();
            let id = self.conv().session_id.clone();
            self.follow_ups.hold(&id);
            cx.notify();
        }
    }

    fn cycle_mode(&mut self, cx: &mut Context<Self>) {
        self.set_mode(self.conv().mode.next(), cx);
    }

    fn toggle_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings.take().is_none() {
            // Settings hides the drawer and the composer: their keys go to
            // the window, so shortcuts still work.
            window.focus(&self.root_focus, cx);
            let config = Config::load().unwrap_or_else(|_| self.config.clone());
            let current = self.conv().provider.name.clone();
            let rt = self.rt.clone();
            let (cwd, mcp) = (self.conv().cwd.clone(), self.conv().mcp.clone());
            let updater = self.updater.clone();
            let view =
                cx.new(|cx| SettingsView::new(rt, config, current, cwd, mcp, updater, window, cx));
            let sub = cx.subscribe_in(&view, window, |this, _, ev: &SettingsEvent, window, cx| {
                match ev {
                    SettingsEvent::Use(p) => {
                        if let Ok(c) = Config::load() {
                            this.config = c;
                        }
                        let p = p.clone().with_effort_of(&this.conv().provider);
                        this.conv_mut().provider = p.clone();
                        this.conv().session.send(Command::SetProvider(p));
                    }
                    &SettingsEvent::EngineChecked { api, signed_in } => {
                        this.usage_login_checked(api, signed_in, cx)
                    }
                    SettingsEvent::DefaultMode(m) => this.config.default_mode = *m,
                    SettingsEvent::Permissions(p) => {
                        this.local_edits.borrow_mut().clear();
                        this.conv().session.send(Command::SetPermissions(p.clone()))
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
            let id = self.conv().session_id.clone();
            self.notifications.mark_open_read(&id, false);
            self.focus_home(window, cx);
        }
        cx.notify();
    }

    /// Installs the downloaded update, after asking when a task would be cut
    /// short.
    fn restart_to_update(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let busy = self.conversations().any(Conversation::busy);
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

    fn fill_status_card_index(
        items: &mut [Item],
        card_id: u64,
        report: &StatusReport,
    ) -> Option<usize> {
        if let Some((ix, Item::Status(card))) = items
            .iter_mut()
            .enumerate()
            .find(|(_, item)| matches!(item, Item::Status(card) if card.id == card_id))
        {
            card.report = report.clone();
            Some(ix)
        } else {
            None
        }
    }

    #[cfg(test)]
    fn fill_status_card(items: &mut [Item], card_id: u64, report: &StatusReport) -> bool {
        Self::fill_status_card_index(items, card_id, report).is_some()
    }

    /// Computes `/status` off the UI thread. The report lives only in the
    /// transcript's local items: it is neither sent to the model nor saved in
    /// session history, so a later visit always asks the live sources again.
    fn show_status(&mut self, cx: &mut Context<Self>) {
        let cwd = self.conv().cwd.clone();
        let tasks = self.conv().session.tasks();
        let agents = self.worktree_agents();
        self.status_card_id = self.status_card_id.wrapping_add(1);
        let card_id = self.status_card_id;
        let report = StatusReport {
            cwd: cwd.clone(),
            rows: Vec::new(),
            note: Some("Reading status…".into()),
        };
        self.conv_mut().items.push(Item::Status(StatusItem {
            id: card_id,
            report,
        }));
        self.scroll_to_bottom();
        cx.notify();
        let task = cx
            .background_executor()
            .spawn(async move { agentex_core::status::collect_with_agents(&cwd, &tasks, &agents) });
        cx.spawn(async move |this, cx| {
            let report = task.await;
            let _ = this.update(cx, |this, cx| {
                let follow = at_bottom(&this.scroll);
                let mut updated = false;
                for conversation in this.conversations_mut() {
                    if let Some(ix) =
                        Self::fill_status_card_index(&mut conversation.items, card_id, &report)
                    {
                        conversation.transcript.mark_item_changed(ix);
                        updated = true;
                    }
                }
                if updated {
                    this.sync_active_transcript();
                    if follow {
                        this.scroll.set_follow_mode(FollowMode::Tail);
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn worktree_agents(&self) -> Vec<agentex_core::status::WorktreeAgent> {
        let mut agents = Vec::new();
        for c in self.conversations() {
            let label = self
                .workspace
                .session(&c.session_id)
                .map(sidebar::title_of)
                .unwrap_or_else(|| "New task".into());
            let tasks = c
                .session
                .tasks()
                .into_iter()
                .filter(|t| t.running)
                .map(|t| format!("{}: {}", t.kind.label(), t.title))
                .collect();
            agents.push(agentex_core::status::WorktreeAgent {
                cwd: c.cwd.clone(),
                label,
                tasks,
            });
        }
        agents
    }

    /// The current session's title, as the sidebar lists it.
    fn session_title(&self) -> String {
        self.workspace
            .session(&self.conv().session_id)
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
        let cwd = self.conv().cwd.clone();
        self.git_cwd = Some(cwd.clone());
        let known = self.main_checkout.borrow().get(&cwd) == Some(&true);
        let task = cx.background_executor().spawn(async move {
            let local = known || agentex_core::worktree::is_local_checkout(&cwd);
            (cwd.clone(), local, crate::worktree::git_state(&cwd, menu))
        });
        cx.spawn(async move |this, cx| {
            let (cwd, local, (header, snapshot)) = task.await;
            let _ = this.update(cx, |this, cx| {
                this.git_loading = false;
                // Never back to false: a git that failed says nothing.
                *this
                    .main_checkout
                    .borrow_mut()
                    .entry(cwd.clone())
                    .or_default() |= local;
                if this.conv().cwd == cwd {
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

    /// The Branches & worktrees popover: header, filter and the read-only
    /// line stay put; the sections scroll inside a height capped to both
    /// 420px and the window, so a long list never draws past the popover.
    fn render_git_menu(&self, p: &Palette, viewport: Pixels, cx: &Context<Self>) -> AnyElement {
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
        let top = v_flex()
            .flex_none()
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
        let mut body = v_flex()
            .id("git-menu-list")
            .flex_1()
            .min_h_0()
            .gap_1()
            .overflow_y_scroll()
            .child(section("Current branch"))
            .child(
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
        // The popover opens under the header button, roughly this far from
        // the window's top; keep its bottom edge inside the window too.
        let max_h = (viewport - px(GIT_MENU_TOP_OFFSET)).clamp(px(160.), px(420.));
        v_flex()
            .w(px(420.))
            .max_h(max_h)
            .p_2()
            .gap_1()
            .child(top)
            .child(body)
            .into_any_element()
    }

    /// The main panel's top row: the session's folder and title, its menu;
    /// laid out left of the drawer's `covered` width, so nothing of it goes
    /// under the drawer.
    fn render_header(
        &self,
        covered: Pixels,
        local_selected: bool,
        viewport: Pixels,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = style::palette(cx);
        let renaming = self
            .renaming
            .as_ref()
            .filter(|(id, _)| *id == self.conv().session_id && self.settings.is_none())
            .map(|(_, input)| input.clone());
        let title = if self.settings.is_some() {
            "Settings".to_string()
        } else {
            self.session_title()
        };
        let this = cx.entity().downgrade();
        let saved = self.workspace.is_saved(&self.conv().session_id);
        let (id, cwd) = (self.conv().session_id.clone(), self.conv().cwd.clone());
        let running = self.conv().running;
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
            .filter(|(cwd, _)| cwd == &self.conv().cwd)
            .map(|(_, h)| h);
        // The local chat's main checkout behind origin, as last fetched.
        let local_main = self
            .workspace
            .worktrees()
            .info(&self.conv().cwd)
            .is_some_and(|f| f.linked.is_none());
        let syncing = self.syncing_main();
        let behind = header
            .and_then(|h| h.behind)
            .filter(|n| *n > 0 && local_main);
        let sync_row = (behind.is_some() || syncing).then(|| {
            let branch = header.map(|h| h.branch.as_str()).unwrap_or("main");
            let held = (!syncing)
                .then(|| self.main_held().map(|h| h.describe(branch)))
                .flatten();
            h_flex()
                .flex_none()
                .gap(px(6.))
                .children(held.map(|line| {
                    div()
                        .id("header-sync-held")
                        .max_w(px(320.))
                        .truncate()
                        .text_size(px(12.))
                        .text_color(p.faint)
                        .child(line)
                }))
                .child(
                    Button::new("header-sync")
                        .ghost()
                        .small()
                        .rounded(style::RADIUS_SM)
                        .h(style::BUTTON_SM_HEIGHT)
                        .icon(icons::Lucide::RefreshCw)
                        .label(if syncing { "Syncing…" } else { "Sync" })
                        .disabled(syncing)
                        .tooltip("Fetch and fast-forward the main checkout (never forced)")
                        .on_click(cx.listener(|this, _, _, cx| this.sync_main_now(cx))),
                )
        });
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
                        })
                        .when_some(behind, |d, n| {
                            d.child(
                                div()
                                    .font_family(fonts::mono())
                                    .type_style(style::CODE_INLINE)
                                    .text_color(p.ink)
                                    .child(format!("↓{n}")),
                            )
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
                    .child(self.render_git_menu(&p, viewport, cx)),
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
                .when(!local_selected, |row| row.bg(p.panel))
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
            self.workspace
                .worktrees()
                .info(&self.conv().cwd)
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
                                Tooltip::new("Back to Project chat").build(window, cx)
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
                    let path = self.conv().cwd.display().to_string();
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
            let home = self.conv().items.is_empty() && !self.conv().running;
            row.child(menu)
                .when(!home || behind.is_some(), |row| row.children(git_popover))
                .children(sync_row)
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

/// Pre-rendered drawSaturn (dual, height 74, texture 73, softness 55),
/// composited at 28% over each panel color (#111112 Graphite, #ffffff
/// Paper) and then gaussian-blurred (radius 40px), so it reads as a faint
/// color wash rather than rings. Keep the same image identity for GPUI's
/// decode cache. Both axes use the same radial scale in the 1980 × 900
/// textures, with a fade to the panel at the top and sides.
fn local_background(
    dark: bool,
    covered: Pixels,
    width: Pixels,
    height: Pixels,
) -> impl IntoElement {
    use std::sync::LazyLock;
    static GRAPHITE: LazyLock<Arc<Image>> = LazyLock::new(|| {
        Arc::new(Image::from_bytes(
            ImageFormat::Png,
            include_bytes!("../assets/saturn-graphite.png").to_vec(),
        ))
    });
    static PAPER: LazyLock<Arc<Image>> = LazyLock::new(|| {
        Arc::new(Image::from_bytes(
            ImageFormat::Png,
            include_bytes!("../assets/saturn-paper.png").to_vec(),
        ))
    });
    let image = if dark { &GRAPHITE } else { &PAPER };
    // Keep the ring near full width in a tall chat, and below the top
    // quarter in a wide one. Only crop horizontally so the base stays put.
    let arc_height = (width / 1.8).min(height * 0.8);
    div()
        .absolute()
        .bottom_0()
        .left_0()
        .right(covered)
        .flex()
        .justify_center()
        .child(
            img(Arc::clone(image))
                .w(width.min(arc_height * 2.2))
                .h(arc_height)
                .object_fit(ObjectFit::Cover)
                .rounded(style::RADIUS_LG),
        )
}

impl Render for AgentexApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.finish_launch(window, cx);
        let needing = self.needing_user();
        self.notifications.set_needing(needing);
        if let Some(p) = self.conv_mut().questions.as_mut()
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
        if self
            .conv()
            .plan
            .as_ref()
            .is_some_and(|p| p.feedback.is_none())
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
                        this.conv_mut().card_row = 1;
                        cx.notify();
                    }
                    _ => {}
                }
            });
            self._subscriptions.push(sub);
            if let Some(p) = self.conv_mut().plan.as_mut() {
                p.feedback = Some(feedback);
            }
        }
        if let Some(content) = self.conv_mut().restore_input.take() {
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
        if std::mem::take(&mut self.conv_mut().focus_permission)
            && (!self.conv().pending.is_empty()
                || self.conv().questions.is_some()
                || self.conv().plan.is_some())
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
        let (sidebar, local_selected) = self.render_sidebar(window, cx);

        h_flex()
            .track_focus(&self.root_focus)
            .key_context(APP_CONTEXT)
            .on_action(cx.listener(|this, _: &Stop, _, cx| this.stop_or_fold(cx)))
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
            .on_action(cx.listener(|this, _: &PopupClose, _, cx| {
                this.close_popup(cx);
                this.stop(cx);
            }))
            .on_action(
                cx.listener(|this, _: &CardNext, window, cx| this.move_card_row(1, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &CardPrev, window, cx| this.move_card_row(-1, window, cx)),
            )
            .on_action(cx.listener(|this, _: &Deny, window, cx| {
                if this.conv().turn_active() {
                    this.stop(cx)
                } else {
                    this.respond(Decision::Deny, window, cx)
                }
            }))
            // During a turn Esc always stops, even when a card owns focus.
            .on_action(cx.listener(|this, _: &SkipQuestions, window, cx| {
                if this.conv().turn_active() {
                    this.stop(cx)
                } else if this.permission_focus.is_focused(window) {
                    this.answer_questions(false, window, cx)
                } else {
                    window.focus(&this.permission_focus, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &KeepPlanning, window, cx| {
                if this.conv().turn_active() {
                    this.stop(cx)
                } else if this.permission_focus.is_focused(window) {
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
                            .when(local_selected, |panel| {
                                panel.child(local_background(
                                    cx.theme().is_dark(),
                                    covered,
                                    px(self.panel_width(window)) - covered,
                                    window.viewport_size().height - style::PANEL_INSET * 2.0,
                                ))
                            })
                            .child(self.render_header(
                                covered,
                                local_selected,
                                window.viewport_size().height,
                                cx,
                            ))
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
            // macOS ends the process without running destructors.
            cx.on_app_quit(|_| {
                agentex_core::shell::end_processes();
                async {}
            })
            .detach();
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
