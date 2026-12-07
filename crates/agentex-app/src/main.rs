//! agentex desktop app: a minimal GPUI front end for agentex-core.

mod launch;
mod settings;
mod snapshot;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;

use agentex_core::{
    Agent, AgentEvent, Command, Config, Decision, Followup, Mode, Prompt, ProviderConfig, Session,
    SessionHandle,
    ask::{Answers, Question},
    checkpoint::Scope,
    compact, diff, followup,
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
use gpui_kit::assets::Assets;
use gpui_kit::component::{
    ActiveTheme, Sizable,
    attachment::{Attachment, AttachmentGroup, AttachmentMedia},
    button::{Button, ButtonVariants},
    diff::{Diff, DiffFile, DiffState},
    h_flex,
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    scroll::ScrollableElement,
    text::{TextView, TextViewState},
    theme::Theme,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;
use tokio::sync::oneshot;

use settings::{SettingsEvent, SettingsPanel};

actions!(
    agentex,
    [
        Stop,
        CycleMode,
        NewSession,
        OpenFolder,
        Allow,
        AllowAlways,
        AllowProject,
        Deny,
        SkipQuestions,
        KeepPlanning
    ]
);

/// How far from the end of the transcript, in pixels, still counts as
/// following it: new output keeps it scrolled to the end.
const FOLLOW_SLACK: f32 = 48.;

/// The window's key context, the chat composer's and the permission card's.
const APP_CONTEXT: &str = "Agentex";
const COMPOSER_CONTEXT: &str = "Composer";
const PERMISSION_CONTEXT: &str = "Permission";
/// The question card's. Not the permission card's: its letter keys would
/// swallow what is typed in an "Other" answer.
const QUESTION_CONTEXT: &str = "Question";
/// The plan approval card's, which also has a text field.
const PLAN_CONTEXT: &str = "Plan";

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

fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("escape", Stop, Some(APP_CONTEXT)),
        KeyBinding::new("shift-tab", CycleMode, Some(APP_CONTEXT)),
        // The composer's textarea outdents on shift-tab; this, bound later, wins.
        KeyBinding::new("shift-tab", CycleMode, Some("Composer > Input")),
        KeyBinding::new("cmd-n", NewSession, Some(APP_CONTEXT)),
        KeyBinding::new("cmd-o", OpenFolder, Some(APP_CONTEXT)),
        KeyBinding::new("enter", Allow, Some(PERMISSION_CONTEXT)),
        KeyBinding::new("a", AllowAlways, Some(PERMISSION_CONTEXT)),
        KeyBinding::new("p", AllowProject, Some(PERMISSION_CONTEXT)),
        KeyBinding::new("escape", Deny, Some(PERMISSION_CONTEXT)),
        KeyBinding::new("escape", SkipQuestions, Some(QUESTION_CONTEXT)),
        KeyBinding::new("escape", KeepPlanning, Some(PLAN_CONTEXT)),
    ]);
}

enum Item {
    User {
        text: SharedString,
        images: Vec<Arc<Image>>,
        /// The checkpoint this prompt started, if it can be rewound to.
        checkpoint: Option<u32>,
    },
    Assistant(Entity<TextViewState>),
    Thinking(String),
    Tool {
        id: String,
        name: String,
        summary: String,
        /// For write/edit: what the call changes.
        diff: Option<DiffView>,
        /// For an agent call: its agent type's color.
        color: Option<String>,
        output: Option<(String, bool)>,
        /// Output streamed while the call runs; cleared when it ends.
        live: String,
        expanded: bool,
    },
    Error(String),
    Notice(String),
}

/// An image waiting in the composer to go with the next prompt.
struct Attached {
    source: ImageSource,
    preview: Arc<Image>,
    /// File name, or "Pasted image".
    name: SharedString,
}

/// A message sent while a turn runs, waiting to go to the model.
struct Queued {
    id: u64,
    text: String,
    /// Kept to show it once sent, or to give it back if it is dropped.
    attachments: Vec<Attached>,
    mode: Followup,
}

/// How an image shows in the app.
fn preview(source: &ImageSource) -> Option<Arc<Image>> {
    let format = ImageFormat::from_mime_type(source.media_type())?;
    Some(Arc::new(Image::from_bytes(format, source.bytes().ok()?)))
}

struct PendingPermission {
    tool: String,
    summary: String,
    diff: Option<DiffView>,
    allow_always: bool,
    /// Rules "always allow in this project" saves; empty when not offered.
    project_rules: Vec<String>,
    /// Description of the subagent asking; `None` for the main agent.
    subagent: Option<String>,
    reply: PermissionReply,
}

/// The permission card asks about a tool call, or whether to trust the
/// project's hooks (Allow trusts them, Deny leaves them off).
enum PermissionReply {
    Tool(oneshot::Sender<Decision>),
    HookTrust(oneshot::Sender<bool>),
}

impl PermissionReply {
    /// Whether whoever asked stopped waiting (its turn was cancelled).
    fn is_closed(&self) -> bool {
        match self {
            Self::Tool(r) => r.is_closed(),
            Self::HookTrust(r) => r.is_closed(),
        }
    }
}

/// Questions from ask_user_question waiting for answers.
struct PendingQuestions {
    questions: Vec<Question>,
    /// Indexes of the picked options, per question.
    picked: Vec<Vec<usize>>,
    /// The typed "Other" answer, per question (empty until first rendered).
    other: Vec<Entity<InputState>>,
    reply: oneshot::Sender<Answers>,
}

impl PendingQuestions {
    /// One answer per question: the picked labels and the typed answer,
    /// joined with ", "; `None` when there is neither.
    fn answers(&self, cx: &App) -> Answers {
        self.questions
            .iter()
            .zip(&self.picked)
            .zip(&self.other)
            .map(|((q, picked), other)| {
                let mut parts: Vec<String> =
                    picked.iter().map(|&i| q.options[i].label.clone()).collect();
                let typed = other.read(cx).value().trim().to_string();
                if !typed.is_empty() {
                    parts.push(typed);
                }
                (!parts.is_empty()).then(|| parts.join(", "))
            })
            .collect()
    }
}

/// A plan from exit_plan_mode waiting for approval.
struct PendingPlan {
    plan: Entity<TextViewState>,
    /// What to change, for "Keep planning" (made in render, which has the
    /// window).
    feedback: Option<Entity<InputState>>,
    reply: oneshot::Sender<PlanReply>,
}

/// A parsed unified diff, ready to render.
struct DiffView {
    state: Entity<DiffState>,
    /// Approximate rendered rows, to size the (self-scrolling) diff element.
    rows: usize,
    added: usize,
    removed: usize,
    /// Off for diffs rebuilt from saved calls, whose line numbers are relative.
    line_numbers: bool,
}

/// Streamed output kept per running call; only its end is shown.
const MAX_LIVE_BYTES: usize = 16 * 1024;
/// Lines of streamed output shown under a running call.
const LIVE_LINES: usize = 12;

/// Rows shown before a diff scrolls inside its own box.
const MAX_DIFF_ROWS: usize = 24;

impl DiffView {
    /// `None` for an empty or unparsable patch.
    fn new(patch: &str, line_numbers: bool, cx: &mut App) -> Option<Self> {
        let files = DiffFile::parse(patch).ok()?;
        let file = files.first()?;
        if !file.has_changes() {
            return None;
        }
        let (added, removed) = (file.additions(), file.deletions());
        // The two ---/+++ lines stand in for the file header row.
        let rows = patch.lines().count();
        let state = cx.new(|cx| DiffState::new(files, cx));
        Some(Self {
            state,
            rows,
            added,
            removed,
            line_numbers,
        })
    }

    fn render(&self, cx: &App) -> impl IntoElement + use<> {
        let row = cx.theme().mono_font_size * 1.6;
        div()
            .w_full()
            .h(row * self.rows.min(MAX_DIFF_ROWS) as f32 + px(12.))
            .rounded_md()
            .overflow_hidden()
            .border_1()
            .border_color(cx.theme().border)
            .child(
                Diff::new(&self.state)
                    .line_number(self.line_numbers)
                    .sticky_header(false)
                    .size_full(),
            )
    }

    fn stats(&self) -> String {
        format!("+{} −{}", self.added, self.removed)
    }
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
    /// Past sessions for this folder, shown instead of the transcript when `Some`.
    past: Option<Vec<SessionMeta>>,
    /// Provider settings, shown instead of the transcript when `Some`.
    settings: Option<Entity<SettingsPanel>>,
    items: Vec<Item>,
    todos: Vec<Todo>,
    usage: Usage,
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
    input: Entity<TextareaState>,
    scroll: ScrollHandle,
    _events: Task<()>,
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
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 10)
                .submit_on_enter(true)
                .placeholder(
                    "Ask agentex to do something… (Enter to send, Shift+Enter for a newline)",
                )
        });
        let subscription =
            cx.subscribe_in(&input, window, |this, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { shift: false, .. } = ev {
                    this.submit(window, cx);
                }
            });
        input.update(cx, |s, cx| s.focus(window, cx));

        let mcp = Mcp::start(&rt, &config.mcp_servers, &cwd);
        let (permissions, rules_error) = load_permissions(&cwd);
        let (hooks, hooks_error) = load_hooks(&cwd);
        let agent = Agent::new(provider.clone(), cwd.clone())
            .with_mcp(mcp.clone())
            .with_web_search(config.web_search.clone())
            .with_memory(config.memory)
            .with_permissions(permissions)
            .with_hooks(hooks);
        let session_id = agent.session_id.clone();
        let (session, events) = Self::start_session(&rt, agent, cx);
        let followup = config.followup;
        let mut this = Self {
            rt,
            config,
            provider,
            cwd,
            mcp,
            mode: Mode::Default,
            session,
            session_id,
            past: None,
            settings: None,
            items: rules_error
                .into_iter()
                .chain(hooks_error)
                .map(Item::Error)
                .collect(),
            todos: Vec::new(),
            usage: Usage::default(),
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
            input,
            scroll: ScrollHandle::new(),
            _events: events,
            _subscriptions: vec![subscription],
        };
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
        cx: &mut Context<Self>,
    ) -> (SessionHandle, Task<()>) {
        let (session, mut rx) = SessionHandle::spawn(rt, agent);
        let task = cx.spawn(async move |this, cx| {
            while let Some(ev) = rx.recv().await {
                if this.update(cx, |this, cx| this.on_event(ev, cx)).is_err() {
                    break;
                }
            }
        });
        (session, task)
    }

    /// Starts a fresh conversation (new folder or "New" button).
    fn reset(&mut self, cx: &mut Context<Self>) {
        let mut agent =
            Agent::new(self.provider.clone(), self.cwd.clone()).with_mcp(self.mcp_for_cwd());
        agent.set_mode(self.mode);
        self.install(agent, cx);
    }

    /// The MCP servers for the current folder, restarting them in it when the
    /// folder changed.
    fn mcp_for_cwd(&mut self) -> Option<Arc<Mcp>> {
        if self.mcp.as_ref().is_some_and(|m| m.cwd() != self.cwd) {
            self.mcp = Mcp::start(&self.rt, &self.config.mcp_servers, &self.cwd);
        }
        self.mcp.clone()
    }

    /// Replaces the running agent (the old one is cancelled and dropped),
    /// giving it the permission rules and hooks of its folder.
    fn install(&mut self, agent: Agent, cx: &mut Context<Self>) {
        let (permissions, rules_error) = load_permissions(&agent.cwd);
        let (hooks, hooks_error) = load_hooks(&agent.cwd);
        let agent = agent
            .with_web_search(self.config.web_search.clone())
            .with_memory(self.config.memory)
            .with_permissions(permissions)
            .with_hooks(hooks);
        self.session.cancel();
        self.session_id = agent.session_id.clone();
        self.mode = agent.mode;
        self.usage = agent.usage;
        self.todos = agent.todos().to_vec();
        self.items = items_from_history(&agent.history, &agent.checkpoint_marks(), &agent.cwd, cx);
        self.rewind_menu = None;
        self.items
            .extend(rules_error.into_iter().chain(hooks_error).map(Item::Error));
        let (session, events) = Self::start_session(&self.rt, agent, cx);
        self.session = session;
        self._events = events;
        self.running = false;
        self.queued.clear();
        self.pending.clear();
        self.questions = None;
        // Its buttons would answer the old session.
        self.plan = None;
        self.past = None;
        self.settings = None;
        self.scroll.scroll_to_bottom();
        cx.notify();
    }

    fn toggle_history(&mut self, cx: &mut Context<Self>) {
        self.settings = None;
        self.past = match self.past {
            Some(_) => None,
            None => Some(session::list(Some(&self.cwd))),
        };
        cx.notify();
    }

    fn open_session(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.running {
            return;
        }
        let saved = match Session::load(id) {
            Ok(s) => s,
            Err(e) => {
                self.past = None;
                self.items.push(Item::Error(format!("{e:#}")));
                cx.notify();
                return;
            }
        };
        // Keep the session's provider and model if that provider still exists.
        let provider = slash::resumed_provider(&self.config, &saved, &self.provider);
        self.provider = provider.clone();
        self.cwd = saved.cwd.clone();
        let mcp = self.mcp_for_cwd();
        self.install(Agent::resume(saved, provider).with_mcp(mcp), cx);
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.input.read(cx).value().trim().to_string();
        if text.is_empty() && self.attachments.is_empty() {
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
            cx.notify();
            return;
        }
        if self.attachments.is_empty() {
            if matches!(text.as_str(), "/new" | "/clear") {
                self.input.update(cx, |s, cx| s.set_value("", window, cx));
                self.reset(cx);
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
                                self.past = Some(session::list(Some(&self.cwd)));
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
        self.items.push(Item::User {
            text: text.clone().into(),
            images: attached.iter().map(|a| a.preview.clone()).collect(),
            checkpoint: None,
        });
        self.rewind_menu = None;
        self.running = true;
        self.session.send(Command::Prompt(Prompt {
            text,
            images: attached.into_iter().map(|a| a.source).collect(),
        }));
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

    fn render_attachments(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if self.attachments.is_empty() {
            return None;
        }
        Some(
            AttachmentGroup::new("attachments").children(self.attachments.iter().enumerate().map(
                |(i, a)| {
                    Attachment::new()
                        .id(("attachment", i))
                        .small()
                        .tooltip(a.name.clone())
                        .media(AttachmentMedia::new().src(a.preview.clone()))
                        .on_remove(cx.listener(move |this, _, _, cx| {
                            if i < this.attachments.len() {
                                this.attachments.remove(i);
                            }
                            cx.notify();
                        }))
                },
            )),
        )
    }

    /// Whether the transcript is scrolled to (or near) its end.
    fn at_bottom(&self) -> bool {
        let max = self.scroll.max_offset().y;
        let offset = -self.scroll.offset().y;
        max - offset <= px(FOLLOW_SLACK)
    }

    fn on_event(&mut self, ev: AgentEvent, cx: &mut Context<Self>) {
        let follow = self.at_bottom();
        match ev {
            AgentEvent::TurnStarted => self.running = true,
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
                self.items.push(Item::User {
                    text: text.into(),
                    images,
                    checkpoint: None,
                });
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
                if !typed.is_empty() {
                    texts.push(typed);
                }
                self.restore_input = Some(texts.join("\n\n"));
            }
            AgentEvent::TextDelta(t) => match self.items.last() {
                Some(Item::Assistant(state)) => {
                    state.update(cx, |s, cx| s.push_str(&t, cx));
                }
                _ => {
                    let state = cx.new(|cx| TextViewState::markdown(&t, cx));
                    self.items.push(Item::Assistant(state));
                }
            },
            AgentEvent::ThinkingDelta(t) => match self.items.last_mut() {
                Some(Item::Thinking(s)) => s.push_str(&t),
                _ => self.items.push(Item::Thinking(t)),
            },
            AgentEvent::ToolCall {
                id,
                name,
                summary,
                diff,
                color,
                ..
            } => {
                let diff = diff.and_then(|d| DiffView::new(&d, true, cx));
                self.items.push(Item::Tool {
                    id,
                    name,
                    summary,
                    diff,
                    color,
                    output: None,
                    live: String::new(),
                    expanded: false,
                })
            }
            AgentEvent::ToolOutput { id, text } => {
                for item in self.items.iter_mut().rev() {
                    if let Item::Tool { id: tid, live, .. } = item
                        && *tid == id
                    {
                        live.push_str(&text);
                        if live.len() > MAX_LIVE_BYTES {
                            let mut cut = live.len() - MAX_LIVE_BYTES;
                            while !live.is_char_boundary(cut) {
                                cut += 1;
                            }
                            live.drain(..cut);
                        }
                        break;
                    }
                }
            }
            AgentEvent::ToolResult {
                id,
                content,
                is_error,
            } => {
                for item in self.items.iter_mut().rev() {
                    if let Item::Tool {
                        id: tid,
                        output,
                        live,
                        expanded,
                        ..
                    } = item
                        && *tid == id
                    {
                        let content = agentex_core::agent::unframe_handback(&content);
                        *output = Some((content, is_error));
                        *live = String::new();
                        *expanded = is_error;
                        break;
                    }
                }
            }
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
                    subagent,
                    reply: PermissionReply::Tool(reply),
                });
                self.focus_permission = true;
            }
            AgentEvent::HookReview { hooks, reply } => {
                self.pending.push_back(PendingPermission {
                    tool: String::new(),
                    summary: hooks.join("\n"),
                    diff: None,
                    allow_always: false,
                    project_rules: Vec::new(),
                    subagent: None,
                    reply: PermissionReply::HookTrust(reply),
                });
                self.focus_permission = true;
            }
            AgentEvent::Notice(n) => self.items.push(Item::Notice(n)),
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
                self.items = items_from_history(&history, &marks, &self.cwd, cx);
                self.items.push(Item::Notice(report));
                self.todos = todos;
                self.rewind_menu = None;
                self.restore_input = prompt;
                self.scroll.scroll_to_bottom();
            }
            AgentEvent::Question {
                questions, reply, ..
            } => {
                self.questions = Some(PendingQuestions {
                    picked: vec![Vec::new(); questions.len()],
                    questions,
                    // Made in render, which has the window.
                    other: Vec::new(),
                    reply,
                });
                self.focus_permission = true;
            }
            AgentEvent::PlanApproval { plan, reply, .. } => {
                self.plan = Some(PendingPlan {
                    plan: cx.new(|cx| TextViewState::markdown(&plan, cx)),
                    feedback: None,
                    reply,
                });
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
                    // /expert runs in bypass mode.
                    m => format!("Mode is now {}", m.label()),
                }));
            }
            AgentEvent::Todos(t) => self.todos = t,
            AgentEvent::Usage(u) => self.usage = u,
            AgentEvent::Retrying {
                attempt,
                max,
                delay,
                reason,
            } => {
                // The request starts over; drop what it had streamed.
                while matches!(
                    self.items.last(),
                    Some(Item::Assistant(_) | Item::Thinking(_))
                ) {
                    self.items.pop();
                }
                self.items.push(Item::Notice(format!(
                    "Retrying ({attempt}/{max}) in {:.1}s — {}",
                    delay.as_secs_f32(),
                    reason
                        .lines()
                        .next()
                        .unwrap_or("")
                        .chars()
                        .take(200)
                        .collect::<String>()
                )));
            }
            AgentEvent::Error(e) => self.items.push(Item::Error(e)),
            AgentEvent::Compacted { summarized, kept } => self.items.push(Item::Notice(format!(
                "Context compacted: {summarized} earlier messages summarized, {kept} kept"
            ))),
            AgentEvent::TurnEnded => {
                self.running = false;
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
        if follow {
            self.scroll.scroll_to_bottom();
        }
        cx.notify();
    }

    fn respond(&mut self, decision: Decision, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(p) = self.pending.pop_front() {
            self.focus_permission = !self.pending.is_empty();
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

    /// Picks (or, for a multi-select question, toggles) an option. A lone
    /// single-select question is answered by the click.
    fn pick(&mut self, q: usize, option: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(p) = self.questions.as_mut() else {
            return;
        };
        let picked = &mut p.picked[q];
        if p.questions[q].multi_select {
            match picked.iter().position(|&i| i == option) {
                Some(at) => {
                    picked.remove(at);
                }
                None => picked.push(option),
            }
        } else {
            *picked = vec![option];
            if p.questions.len() == 1 {
                return self.answer_questions(true, window, cx);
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
        self.input.update(cx, |s, cx| s.focus(window, cx));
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
        self.input.update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        if self.running {
            self.session.cancel();
            cx.notify();
        }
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

    /// The messages waiting while the agent works.
    fn render_queued(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if self.queued.is_empty() {
            return None;
        }
        Some(
            v_flex()
                .w_full()
                .gap_1()
                .text_sm()
                .children(self.queued.iter().map(|q| {
                    let id = q.id;
                    let label = match q.mode {
                        Followup::Queue => "Queued · next turn",
                        Followup::Guide => "Guide · this turn",
                    };
                    let mut text = q.text.lines().next().unwrap_or("").to_string();
                    if !q.attachments.is_empty() {
                        text.push_str(&format!(" (+{} image)", q.attachments.len()));
                    }
                    h_flex()
                        .id(("queued", id as usize))
                        .gap_2()
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .border_1()
                        .border_color(cx.theme().border)
                        .bg(cx.theme().muted)
                        .child(
                            div()
                                .flex_none()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(label),
                        )
                        .child(div().flex_1().min_w_0().truncate().child(text))
                        .child(
                            Button::new(("unqueue", id as usize))
                                .ghost()
                                .xsmall()
                                .label("Edit")
                                .tooltip("Take it back into the composer")
                                .on_click(cx.listener(move |this, _, _, cx| this.unqueue(id, cx))),
                        )
                })),
        )
    }

    fn cycle_mode(&mut self, cx: &mut Context<Self>) {
        self.mode = self.mode.next();
        self.session.send(Command::SetMode(self.mode));
        cx.notify();
    }

    fn toggle_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.past = None;
        if self.settings.take().is_none() {
            let config = Config::load().unwrap_or_else(|_| self.config.clone());
            let current = self.provider.name.clone();
            let rt = self.rt.clone();
            let panel = cx.new(|cx| SettingsPanel::new(rt, config, current, window, cx));
            let sub = cx.subscribe(&panel, |this, _, ev: &SettingsEvent, cx| match ev {
                SettingsEvent::Use(p) => {
                    if let Ok(c) = Config::load() {
                        this.config = c;
                    }
                    this.provider = p.clone();
                    this.session.send(Command::SetProvider(p.clone()));
                    cx.notify();
                }
            });
            self._subscriptions.push(sub);
            self.settings = Some(panel);
        }
        cx.notify();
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
                    this.cwd = dir;
                    this.reset(cx);
                });
            }
        })
        .detach();
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let folder = self
            .cwd
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.cwd.display().to_string());
        h_flex()
            .w_full()
            .px_4()
            .py_2()
            .gap_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                Button::new("folder")
                    .ghost()
                    .small()
                    .label(folder)
                    .tooltip(format!("{} — Open folder (⌘O)", self.cwd.display()))
                    .on_click(cx.listener(|this, _, _, cx| this.open_folder(cx))),
            )
            .child(div().flex_1())
            .child(
                Button::new("provider")
                    .ghost()
                    .small()
                    .label(if self.settings.is_some() {
                        "Close settings".to_string()
                    } else {
                        match &self.provider.effort {
                            Some(e) => {
                                format!("{} · {} · {e}", self.provider.name, self.provider.model)
                            }
                            None => format!("{} · {}", self.provider.name, self.provider.model),
                        }
                    })
                    .tooltip("Provider and model settings")
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_settings(window, cx))),
            )
            .child(
                Button::new("mode")
                    .outline()
                    .small()
                    .label(self.mode.label())
                    .tooltip("Permission mode (Shift+Tab)")
                    .on_click(cx.listener(|this, _, _, cx| this.cycle_mode(cx))),
            )
            .child(
                Button::new("history")
                    .ghost()
                    .small()
                    .label(if self.past.is_some() {
                        "Close history"
                    } else {
                        "History"
                    })
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_history(cx))),
            )
            .child(
                Button::new("new")
                    .ghost()
                    .small()
                    .label("New")
                    .tooltip("New session (⌘N)")
                    .on_click(cx.listener(|this, _, _, cx| this.reset(cx))),
            )
    }

    fn render_item(&self, ix: usize, item: &Item, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        match item {
            Item::User {
                text,
                images,
                checkpoint,
            } => {
                let group = SharedString::from(format!("user-{ix}"));
                let id = checkpoint.filter(|_| !self.running);
                let menu = id.filter(|id| self.rewind_menu == Some(*id));
                v_flex()
                    .w_full()
                    .items_end()
                    .gap_1()
                    .group(group.clone())
                    .when(!images.is_empty(), |col| {
                        col.child(h_flex().gap_2().flex_wrap().justify_end().children(
                            images.iter().map(|image| {
                                img(image.clone())
                                    .max_w(px(240.))
                                    .max_h(px(180.))
                                    .rounded_lg()
                                    .object_fit(ObjectFit::Contain)
                            }),
                        ))
                    })
                    .when(!text.is_empty(), |col| {
                        col.child(
                            div()
                                .max_w(relative(0.8))
                                .px_3()
                                .py_2()
                                .rounded_lg()
                                .bg(theme.secondary)
                                .child(text.clone()),
                        )
                    })
                    .when_some(id.filter(|_| menu.is_none()), |col, id| {
                        col.child(
                            div()
                                .invisible()
                                .group_hover(group.clone(), |s| s.visible())
                                .child(
                                    Button::new(("rewind", ix))
                                        .ghost()
                                        .xsmall()
                                        .label("Rewind")
                                        .tooltip("Go back to before this message")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.rewind_menu = Some(id);
                                            cx.notify();
                                        })),
                                ),
                        )
                    })
                    .when_some(menu, |col, id| col.child(self.render_rewind_menu(id, cx)))
                    .into_any_element()
            }
            Item::Assistant(state) => TextView::new(state).selectable(true).into_any_element(),
            Item::Thinking(text) => div()
                .text_sm()
                .italic()
                .text_color(theme.muted_foreground)
                .pl_3()
                .border_l_2()
                .border_color(theme.border)
                .child(last_lines(text, 3))
                .into_any_element(),
            Item::Tool {
                name,
                summary,
                diff,
                color: agent_color,
                output,
                live,
                expanded,
                ..
            } => {
                let (dot, color) = match output {
                    None => ("○", theme.muted_foreground),
                    Some((_, false)) => ("●", theme.success),
                    Some((_, true)) => ("●", theme.danger),
                };
                let mut col = v_flex().w_full().gap_1().child(
                    h_flex()
                        .id(("tool", ix))
                        .gap_2()
                        .cursor_pointer()
                        .text_sm()
                        .child(div().text_color(color).child(dot))
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .when_some(agent_color.as_deref().and_then(type_color), |d, c| {
                                    d.text_color(c)
                                })
                                .child(name.clone()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .overflow_hidden()
                                .text_ellipsis()
                                .whitespace_nowrap()
                                .font_family(theme.mono_font_family.clone())
                                .text_color(theme.muted_foreground)
                                .child(summary.clone()),
                        )
                        .children(diff.as_ref().map(|d| {
                            div()
                                .font_family(theme.mono_font_family.clone())
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(d.stats())
                        }))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(Item::Tool { expanded, .. }) = this.items.get_mut(ix) {
                                *expanded = !*expanded;
                                cx.notify();
                            }
                        })),
                );
                if let (Some(d), true) = (diff, *expanded) {
                    col = col.child(div().ml_4().child(d.render(cx)));
                }
                // A running command shows the end of its output as it comes.
                if output.is_none() && !live.trim().is_empty() {
                    col = col.child(
                        div()
                            .ml_4()
                            .p_2()
                            .rounded_md()
                            .bg(theme.muted)
                            .text_xs()
                            .font_family(theme.mono_font_family.clone())
                            .text_color(theme.muted_foreground)
                            .child(last_lines(live, LIVE_LINES)),
                    );
                }
                // A successful write/edit's diff says more than its one-line result.
                let show_output = diff.is_none() || output.as_ref().is_some_and(|(_, e)| *e);
                if let (Some((content, is_error)), true, true) = (output, *expanded, show_output) {
                    col = col.child(
                        div()
                            .ml_4()
                            .p_2()
                            .rounded_md()
                            .bg(theme.muted)
                            .text_xs()
                            .font_family(theme.mono_font_family.clone())
                            .when(*is_error, |d| d.text_color(theme.danger))
                            .child(first_lines(content, 40)),
                    );
                }
                col.into_any_element()
            }
            Item::Error(e) => div()
                .text_sm()
                .text_color(theme.danger)
                .child(e.clone())
                .into_any_element(),
            // A one-line notice is centered; a listing (/help, /model
            // list) reads better left-aligned.
            Item::Notice(n) => div()
                .w_full()
                .when(!n.contains('\n'), |d| d.text_center())
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(n.clone())
                .into_any_element(),
        }
    }

    /// The rewind choices under a prompt.
    fn render_rewind_menu(&self, id: u32, cx: &mut Context<Self>) -> impl IntoElement {
        let choice = |label: &'static str, scope: Scope, primary: bool| {
            Button::new(label)
                .when(primary, |b| b.primary())
                .when(!primary, |b| b.outline())
                .small()
                .label(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.rewind_menu = None;
                    this.session.send(Command::Rewind { id, scope });
                    cx.notify();
                }))
        };
        v_flex()
            .items_end()
            .gap_1()
            .child(
                h_flex()
                    .gap_2()
                    .child(choice("Restore code and conversation", Scope::Both, true))
                    .child(choice("Conversation only", Scope::Conversation, false))
                    .child(choice("Code only", Scope::Code, false))
                    .child(
                        Button::new("rewind-fork")
                            .outline()
                            .small()
                            .label("Fork from here")
                            .tooltip("Go on in a new session from before this prompt; this one is kept as it is")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.rewind_menu = None;
                                this.session.send(Command::Fork(Some(id)));
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("rewind-cancel")
                            .ghost()
                            .small()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.rewind_menu = None;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child("Files changed by shell commands and MCP tools are not restored."),
            )
    }

    fn render_history(&self, past: &[SessionMeta], cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        if past.is_empty() {
            return div()
                .pt_24()
                .text_center()
                .text_color(theme.muted_foreground)
                .child(format!("No saved sessions for {}", self.cwd.display()))
                .into_any_element();
        }
        v_flex()
            .w_full()
            .gap_1()
            .child(
                div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .pb_2()
                    .child("Sessions in this folder"),
            )
            .children(past.iter().enumerate().map(|(ix, m)| {
                let id = m.id.clone();
                let current = m.id == self.session_id;
                let title = if m.title.is_empty() {
                    "(untitled)".to_string()
                } else {
                    m.title.clone()
                };
                v_flex()
                    .id(("session", ix))
                    .w_full()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .cursor_pointer()
                    .when(current, |d| d.bg(theme.secondary))
                    .hover(|d| d.bg(theme.muted))
                    .child(
                        div()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(title),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!(
                                "{} · {} · {}",
                                session::ago(m.updated_at),
                                m.model,
                                m.id
                            )),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| this.open_session(&id, cx)))
            }))
            .into_any_element()
    }

    fn render_permission(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let p = self.pending.front()?;
        let (title, allow, deny) = match p.reply {
            PermissionReply::HookTrust(_) => (
                "This project's .agentex/config.toml runs these hooks. Trust them?".to_string(),
                "Trust",
                "Don’t trust",
            ),
            PermissionReply::Tool(_) => (
                match &p.subagent {
                    Some(a) => format!("Allow {}? (subagent: {a})", p.tool),
                    None => format!("Allow {}?", p.tool),
                },
                "Allow",
                "Deny",
            ),
        };
        Some(
            v_flex()
                .key_context(PERMISSION_CONTEXT)
                .track_focus(&self.permission_focus)
                .w_full()
                .gap_2()
                .p_3()
                .rounded_lg()
                .border_1()
                .border_color(cx.theme().warning)
                .child(div().text_sm().child(title))
                .map(|card| match &p.diff {
                    Some(d) => card.child(d.render(cx)),
                    None => card.child(
                        div()
                            .text_xs()
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_color(cx.theme().muted_foreground)
                            .child(first_lines(&p.summary, 12)),
                    ),
                })
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("allow")
                                .primary()
                                .small()
                                .label(allow)
                                .tooltip("Enter")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.respond(Decision::Allow, window, cx)
                                })),
                        )
                        .when(p.allow_always, |row| {
                            row.child(
                                Button::new("always")
                                    .outline()
                                    .small()
                                    .label(format!("Allow {} this session", p.tool))
                                    .tooltip("A")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.respond(Decision::AllowAlways, window, cx)
                                    })),
                            )
                        })
                        .when(!p.project_rules.is_empty(), |row| {
                            row.child(
                                Button::new("project")
                                    .outline()
                                    .small()
                                    .label("Always allow in this project")
                                    .tooltip("P")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.respond(Decision::AllowProject, window, cx)
                                    })),
                            )
                        })
                        .child(
                            Button::new("deny")
                                .ghost()
                                .small()
                                .label(deny)
                                .tooltip("Esc")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.respond(Decision::Deny, window, cx)
                                })),
                        ),
                )
                .when(!p.project_rules.is_empty(), |card| {
                    card.child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(format!(
                                "\u{201c}Always allow in this project\u{201d} adds {} to .agentex/config.toml",
                                p.project_rules.join(", ")
                            )),
                    )
                }),
        )
    }

    fn render_questions(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let p = self.questions.as_ref()?;
        let lone_single = p.questions.len() == 1 && !p.questions[0].multi_select;
        Some(
            v_flex()
                .key_context(QUESTION_CONTEXT)
                .track_focus(&self.permission_focus)
                .w_full()
                .gap_3()
                .p_3()
                .rounded_lg()
                .border_1()
                .border_color(cx.theme().info)
                .children(p.questions.iter().enumerate().map(|(qi, q)| {
                    v_flex()
                        .gap_1p5()
                        .child(
                            h_flex()
                                .gap_2()
                                .child(
                                    div()
                                        .px_1p5()
                                        .rounded_sm()
                                        .bg(cx.theme().secondary)
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(q.header.clone()),
                                )
                                .child(div().text_sm().child(q.question.clone()))
                                .when(q.multi_select, |row| {
                                    row.child(
                                        div()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .child("(pick any)"),
                                    )
                                }),
                        )
                        .child(h_flex().gap_2().flex_wrap().children(
                            q.options.iter().enumerate().map(|(oi, o)| {
                                let button = Button::new(("option", qi * 8 + oi))
                                    .small()
                                    .label(o.label.clone())
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.pick(qi, oi, window, cx)
                                    }));
                                let button = if p.picked[qi].contains(&oi) {
                                    button.primary()
                                } else {
                                    button.outline()
                                };
                                if o.description.is_empty() {
                                    button
                                } else {
                                    button.tooltip(o.description.clone())
                                }
                            }),
                        ))
                        .child(Input::new(&p.other[qi]).small())
                }))
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("submit-answers")
                                .primary()
                                .small()
                                .label(if lone_single {
                                    "Send answer"
                                } else {
                                    "Send answers"
                                })
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.answer_questions(true, window, cx)
                                })),
                        )
                        .child(
                            Button::new("skip-questions")
                                .ghost()
                                .small()
                                .label("Skip")
                                .tooltip("Esc")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.answer_questions(false, window, cx)
                                })),
                        ),
                ),
        )
    }

    fn render_plan(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let p = self.plan.as_ref()?;
        Some(
            v_flex()
                .key_context(PLAN_CONTEXT)
                .track_focus(&self.permission_focus)
                .w_full()
                .gap_2()
                .p_3()
                .rounded_lg()
                .border_1()
                .border_color(cx.theme().info)
                .child(
                    div()
                        .text_sm()
                        .child("Approve this plan and start implementing?"),
                )
                .child(
                    div()
                        .id("plan")
                        .max_h(px(320.))
                        .overflow_y_scroll()
                        .px_2()
                        .rounded_md()
                        .bg(cx.theme().secondary)
                        .child(TextView::new(&p.plan).selectable(true)),
                )
                .children(p.feedback.as_ref().map(|f| Input::new(f).small()))
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("approve-plan")
                                .primary()
                                .small()
                                .label("Approve")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.answer_plan(true, window, cx)
                                })),
                        )
                        .child(
                            Button::new("keep-planning")
                                .ghost()
                                .small()
                                .label("Keep planning")
                                .tooltip("Esc")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.answer_plan(false, window, cx)
                                })),
                        ),
                ),
        )
    }

    fn render_todos(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if self.todos.is_empty() || self.todos.iter().all(|t| t.status == "completed") {
            return None;
        }
        Some(
            v_flex()
                .w_full()
                .gap_0p5()
                .text_xs()
                .children(self.todos.iter().map(|t| {
                    let (mark, color) = match t.status.as_str() {
                        "completed" => ("✔", cx.theme().muted_foreground),
                        "in_progress" => ("▶", cx.theme().foreground),
                        _ => ("○", cx.theme().muted_foreground),
                    };
                    h_flex()
                        .gap_1()
                        .text_color(color)
                        .child(div().w_4().flex_none().text_center().child(mark))
                        .child(t.content.clone())
                })),
        )
    }
}

impl Render for AgentexApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(p) = self.questions.as_mut()
            && p.other.is_empty()
        {
            p.other = p
                .questions
                .iter()
                .map(|_| {
                    cx.new(|cx| {
                        InputState::new(window, cx).placeholder("Other: type your own answer")
                    })
                })
                .collect();
        }
        if let Some(p) = self.plan.as_mut()
            && p.feedback.is_none()
        {
            p.feedback = Some(cx.new(|cx| {
                InputState::new(window, cx).placeholder("What should change? (for Keep planning)")
            }));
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
        let history = match &self.settings {
            Some(panel) => Some(panel.clone().into_any_element()),
            None => self.past.as_ref().map(|p| self.render_history(p, cx)),
        };
        let items: Vec<AnyElement> = if history.is_some() {
            Vec::new()
        } else {
            self.items
                .iter()
                .enumerate()
                .map(|(ix, item)| self.render_item(ix, item, cx))
                .collect()
        };
        let empty = items.is_empty() && history.is_none();
        let status = if self.running { "Working…" } else { "" };
        let usage = format!(
            "{} in · {} cached · {} out",
            self.usage.input_tokens, self.usage.cache_read_tokens, self.usage.output_tokens
        );

        v_flex()
            .key_context(APP_CONTEXT)
            .on_action(cx.listener(|this, _: &Stop, _, cx| this.stop(cx)))
            .on_action(cx.listener(|this, _: &CycleMode, _, cx| this.cycle_mode(cx)))
            .on_action(cx.listener(|this, _: &NewSession, _, cx| this.reset(cx)))
            .on_action(cx.listener(|this, _: &OpenFolder, _, cx| this.open_folder(cx)))
            .on_action(
                cx.listener(|this, _: &Allow, window, cx| {
                    this.respond(Decision::Allow, window, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &AllowAlways, window, cx| {
                if this.pending.front().is_some_and(|p| p.allow_always) {
                    this.respond(Decision::AllowAlways, window, cx)
                }
            }))
            .on_action(cx.listener(|this, _: &AllowProject, window, cx| {
                if this
                    .pending
                    .front()
                    .is_some_and(|p| !p.project_rules.is_empty())
                {
                    this.respond(Decision::AllowProject, window, cx)
                }
            }))
            .on_action(
                cx.listener(|this, _: &Deny, window, cx| this.respond(Decision::Deny, window, cx)),
            )
            .on_action(cx.listener(|this, _: &SkipQuestions, window, cx| {
                this.answer_questions(false, window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &KeepPlanning, window, cx| {
                    this.answer_plan(false, window, cx)
                }),
            )
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(self.render_header(cx))
            .child(
                div()
                    .id("transcript")
                    .flex_1()
                    .w_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .vertical_scrollbar(&self.scroll)
                    .child(
                        v_flex()
                            .w_full()
                            .max_w(px(860.))
                            .mx_auto()
                            .px_6()
                            .py_4()
                            .gap_3()
                            .when(empty, |d| {
                                d.child(
                                    div()
                                        .pt_24()
                                        .text_center()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(format!(
                                            "What should we build in {}?",
                                            self.cwd.display()
                                        )),
                                )
                            })
                            .children(history)
                            .children(items),
                    ),
            )
            .child(
                v_flex()
                    .w_full()
                    .max_w(px(860.))
                    .mx_auto()
                    .px_6()
                    .pb_4()
                    .gap_2()
                    .children(self.render_todos(cx))
                    .children(self.render_permission(cx))
                    .children(self.render_questions(cx))
                    .children(self.render_plan(cx))
                    .children(self.render_queued(cx))
                    .child({
                        let this = cx.entity().downgrade();
                        v_flex()
                            .key_context(COMPOSER_CONTEXT)
                            .gap_2()
                            .rounded_lg()
                            .drag_over::<ExternalPaths>(|style, _, _, cx| {
                                style.bg(cx.theme().drop_target)
                            })
                            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                                this.drop_paths(paths, window, cx)
                            }))
                            .children(self.render_attachments(cx))
                            .child(Textarea::new(&self.input).on_paste(move |item, _, cx| {
                                this.update(cx, |this, cx| this.paste(item, cx))
                                    .unwrap_or(false)
                            }))
                    })
                    .child(
                        h_flex()
                            .gap_2()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(status)
                            .child(div().flex_1())
                            .child(
                                Button::new("followup")
                                    .ghost()
                                    .xsmall()
                                    .label(match self.followup {
                                        Followup::Queue => "While working: queue",
                                        Followup::Guide => "While working: guide",
                                    })
                                    .tooltip(match self.followup {
                                        Followup::Queue => {
                                            "Messages sent while the agent works wait for the next turn. Click to guide the running turn instead."
                                        }
                                        Followup::Guide => {
                                            "Messages sent while the agent works join the running turn. Click to queue them instead."
                                        }
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| this.toggle_followup(cx))),
                            )
                            .child(usage)
                            .child(if self.running {
                                Button::new("stop")
                                    .danger()
                                    .small()
                                    .label("Stop")
                                    .tooltip("Esc")
                                    .on_click(cx.listener(|this, _, _, cx| this.stop(cx)))
                            } else {
                                Button::new("send")
                                    .primary()
                                    .small()
                                    .label("Send")
                                    .on_click(
                                        cx.listener(|this, _, window, cx| this.submit(window, cx)),
                                    )
                            }),
                    ),
            )
    }
}

/// The color of an agent type's `color` name.
fn type_color(name: &str) -> Option<gpui::Hsla> {
    let hex = match name {
        "red" => 0xef4444,
        "blue" => 0x3b82f6,
        "green" => 0x22c55e,
        "yellow" => 0xeab308,
        "purple" => 0xa855f7,
        "orange" => 0xf97316,
        "pink" => 0xec4899,
        "cyan" => 0x06b6d4,
        _ => return None,
    };
    Some(gpui::rgb(hex).into())
}

/// Rebuilds transcript items from a saved history.
/// The transcript of `history`; `marks` are the `(message index, checkpoint
/// id)` of the prompts it can be rewound to.
fn items_from_history(
    history: &[Message],
    marks: &[(usize, u32)],
    cwd: &std::path::Path,
    cx: &mut Context<AgentexApp>,
) -> Vec<Item> {
    let mut items = Vec::new();
    for (i, m) in history.iter().enumerate() {
        let checkpoint = marks.iter().find(|(m, _)| *m == i).map(|(_, id)| *id);
        // Where this message's prompt went, for the images that follow it.
        let mut user_item: Option<usize> = None;
        for b in &m.content {
            match (m.role, b) {
                (Role::User, Block::Text { text }) if text.starts_with(compact::SUMMARY_MARKER) => {
                    items.push(Item::Notice("Earlier conversation was summarized".into()))
                }
                (Role::User, Block::Text { text }) if session::is_hidden(text) => {}
                (Role::User, Block::Text { text }) => {
                    user_item = Some(items.len());
                    let text = followup::unwrap_guide(text).unwrap_or(text);
                    items.push(Item::User {
                        text: text.to_string().into(),
                        images: Vec::new(),
                        checkpoint,
                    })
                }
                (Role::User, Block::Image { source }) => {
                    let ix = *user_item.get_or_insert_with(|| {
                        items.push(Item::User {
                            text: SharedString::default(),
                            images: Vec::new(),
                            checkpoint,
                        });
                        items.len() - 1
                    });
                    if let (Some(Item::User { images, .. }), Some(p)) =
                        (items.get_mut(ix), preview(source))
                    {
                        images.push(p);
                    }
                }
                (Role::Assistant, Block::Text { text }) => {
                    let state = cx.new(|cx| TextViewState::markdown(text, cx));
                    items.push(Item::Assistant(state));
                }
                (Role::Assistant, Block::Thinking { thinking, .. })
                    if !thinking.trim().is_empty() =>
                {
                    items.push(Item::Thinking(thinking.clone()))
                }
                (_, Block::ToolUse { id, name, input }) => items.push(Item::Tool {
                    id: id.clone(),
                    name: name.clone(),
                    summary: tools::summarize_in(name, input, cwd),
                    color: (name == tools::AGENT_TOOL)
                        .then(|| agentex_core::subagents::color(cwd, input))
                        .flatten(),
                    // The file has changed since; rebuild from the call's arguments.
                    diff: diff::from_input(name, input).and_then(|d| DiffView::new(&d, false, cx)),
                    output: None,
                    live: String::new(),
                    expanded: false,
                }),
                (
                    _,
                    Block::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                        ..
                    },
                ) => {
                    for item in items.iter_mut().rev() {
                        if let Item::Tool { id, output, .. } = item
                            && id == tool_use_id
                        {
                            let content = agentex_core::agent::unframe_handback(content);
                            *output = Some((content, *is_error));
                            break;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    items
}

fn first_lines(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    let mut out = lines.iter().take(n).copied().collect::<Vec<_>>().join("\n");
    if lines.len() > n {
        out.push_str(&format!("\n… {} more lines", lines.len() - n));
    }
    out
}

fn last_lines(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.trim().lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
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
    let cwd = cwd.canonicalize().unwrap_or(cwd);
    launch::remember_folder(&cwd);
    snapshot::start_from_env();

    gpui_kit::application().with_assets(Assets).run(move |cx| {
        gpui_kit::init(cx);
        bind_keys(cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::centered(None, size(px(980.), px(760.)), cx)),
            ..Default::default()
        };
        gpui_kit::open_window(options, cx, move |window, cx| {
            Theme::sync_system_appearance(Some(window), cx);
            window
                .observe_window_appearance(|window, cx| {
                    Theme::sync_system_appearance(Some(window), cx)
                })
                .detach();
            cx.new(|cx| AgentexApp::new(handle, cwd, initial_prompt, window, cx))
        })
        .expect("failed to open window");
        cx.activate(true);
    });
    drop(rt);
}
