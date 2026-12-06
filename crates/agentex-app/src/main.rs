//! agentex desktop app: a minimal GPUI front end for agentex-core.

use std::path::PathBuf;

use agentex_core::{
    Agent, AgentEvent, Command, Config, Decision, Mode, ProviderConfig, SessionHandle,
    message::Usage, tools::Todo,
};
use gpui_kit::assets::Assets;
use gpui_kit::component::{
    ActiveTheme, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::{InputEvent, Textarea, TextareaState},
    text::{TextView, TextViewState},
    v_flex,
};
use gpui_kit::*;
use gpui_kit::prelude::FluentBuilder;
use tokio::sync::oneshot;

enum Item {
    User(SharedString),
    Assistant(Entity<TextViewState>),
    Thinking(String),
    Tool {
        id: String,
        name: String,
        summary: String,
        output: Option<(String, bool)>,
        expanded: bool,
    },
    Error(String),
}

struct PendingPermission {
    tool: String,
    summary: String,
    reply: oneshot::Sender<Decision>,
}

struct AgentexApp {
    rt: tokio::runtime::Handle,
    config: Config,
    provider: ProviderConfig,
    cwd: PathBuf,
    mode: Mode,
    session: SessionHandle,
    items: Vec<Item>,
    todos: Vec<Todo>,
    usage: Usage,
    running: bool,
    pending: Option<PendingPermission>,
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
                .placeholder("Ask agentex to do something… (Enter to send, Shift+Enter for a newline)")
        });
        let subscription = cx.subscribe_in(&input, window, |this, _, ev: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { shift: false, .. } = ev {
                this.submit(window, cx);
            }
        });
        input.update(cx, |s, cx| s.focus(window, cx));

        let (session, events) = Self::start_session(&rt, &provider, &cwd, Mode::Default, cx);
        let mut this = Self {
            rt,
            config,
            provider,
            cwd,
            mode: Mode::Default,
            session,
            items: Vec::new(),
            todos: Vec::new(),
            usage: Usage::default(),
            running: false,
            pending: None,
            input,
            scroll: ScrollHandle::new(),
            _events: events,
            _subscriptions: vec![subscription],
        };
        if let Some(prompt) = initial_prompt {
            this.input.update(cx, |s, cx| s.set_value(prompt, window, cx));
            this.submit(window, cx);
        }
        this
    }

    fn start_session(
        rt: &tokio::runtime::Handle,
        provider: &ProviderConfig,
        cwd: &std::path::Path,
        mode: Mode,
        cx: &mut Context<Self>,
    ) -> (SessionHandle, Task<()>) {
        let mut agent = Agent::new(provider.clone(), cwd.to_path_buf());
        agent.mode = mode;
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
        self.session.cancel();
        let (session, events) = Self::start_session(&self.rt, &self.provider, &self.cwd, self.mode, cx);
        self.session = session;
        self._events = events;
        self.items.clear();
        self.todos.clear();
        self.usage = Usage::default();
        self.running = false;
        self.pending = None;
        cx.notify();
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.running {
            return;
        }
        let text = self.input.read(cx).value().trim().to_string();
        if text.is_empty() {
            return;
        }
        self.input.update(cx, |s, cx| s.set_value("", window, cx));
        self.items.push(Item::User(text.clone().into()));
        self.running = true;
        self.session.send(Command::Prompt(text));
        self.scroll.scroll_to_bottom();
        cx.notify();
    }

    fn on_event(&mut self, ev: AgentEvent, cx: &mut Context<Self>) {
        match ev {
            AgentEvent::TurnStarted => self.running = true,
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
            AgentEvent::ToolCall { id, name, summary, .. } => self.items.push(Item::Tool {
                id,
                name,
                summary,
                output: None,
                expanded: false,
            }),
            AgentEvent::ToolResult { id, content, is_error } => {
                for item in self.items.iter_mut().rev() {
                    if let Item::Tool { id: tid, output, expanded, .. } = item
                        && *tid == id {
                            *output = Some((content, is_error));
                            *expanded = is_error;
                            break;
                        }
                }
            }
            AgentEvent::PermissionRequest { tool, summary, reply } => {
                self.pending = Some(PendingPermission { tool, summary, reply });
            }
            AgentEvent::Todos(t) => self.todos = t,
            AgentEvent::Usage(u) => self.usage = u,
            AgentEvent::Error(e) => self.items.push(Item::Error(e)),
            AgentEvent::TurnEnded => {
                self.running = false;
                self.pending = None;
            }
        }
        self.scroll.scroll_to_bottom();
        cx.notify();
    }

    fn respond(&mut self, decision: Decision, cx: &mut Context<Self>) {
        if let Some(p) = self.pending.take() {
            let _ = p.reply.send(decision);
        }
        cx.notify();
    }

    fn cycle_mode(&mut self, cx: &mut Context<Self>) {
        self.mode = self.mode.next();
        self.session.send(Command::SetMode(self.mode));
        cx.notify();
    }

    fn cycle_provider(&mut self, cx: &mut Context<Self>) {
        let names: Vec<&String> = self.config.providers.keys().collect();
        let i = names.iter().position(|n| **n == self.provider.name).unwrap_or(0);
        let next = names[(i + 1) % names.len()].clone();
        if let Ok(p) = self.config.provider(Some(&next)) {
            self.provider = p.clone();
            self.session.send(Command::SetProvider(p));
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
                && let Some(dir) = paths.pop() {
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
                    .tooltip(self.cwd.display().to_string())
                    .on_click(cx.listener(|this, _, _, cx| this.open_folder(cx))),
            )
            .child(div().flex_1())
            .child(
                Button::new("provider")
                    .ghost()
                    .small()
                    .label(format!("{} · {}", self.provider.name, self.provider.model))
                    .on_click(cx.listener(|this, _, _, cx| this.cycle_provider(cx))),
            )
            .child(
                Button::new("mode")
                    .outline()
                    .small()
                    .label(self.mode.label())
                    .on_click(cx.listener(|this, _, _, cx| this.cycle_mode(cx))),
            )
            .child(
                Button::new("new")
                    .ghost()
                    .small()
                    .label("New")
                    .on_click(cx.listener(|this, _, _, cx| this.reset(cx))),
            )
    }

    fn render_item(&self, ix: usize, item: &Item, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        match item {
            Item::User(text) => h_flex()
                .w_full()
                .justify_end()
                .child(
                    div()
                        .max_w(relative(0.8))
                        .px_3()
                        .py_2()
                        .rounded_lg()
                        .bg(theme.secondary)
                        .child(text.clone()),
                )
                .into_any_element(),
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
            Item::Tool { name, summary, output, expanded, .. } => {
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
                        .child(div().font_weight(FontWeight::SEMIBOLD).child(name.clone()))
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
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(Item::Tool { expanded, .. }) = this.items.get_mut(ix) {
                                *expanded = !*expanded;
                                cx.notify();
                            }
                        })),
                );
                if let (Some((content, is_error)), true) = (output, *expanded) {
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
        }
    }

    fn render_permission(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let p = self.pending.as_ref()?;
        Some(
            v_flex()
                .w_full()
                .gap_2()
                .p_3()
                .rounded_lg()
                .border_1()
                .border_color(cx.theme().warning)
                .child(div().text_sm().child(format!("Allow {}?", p.tool)))
                .child(
                    div()
                        .text_xs()
                        .font_family(cx.theme().mono_font_family.clone())
                        .text_color(cx.theme().muted_foreground)
                        .child(first_lines(&p.summary, 12)),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("allow")
                                .primary()
                                .small()
                                .label("Allow")
                                .on_click(cx.listener(|this, _, _, cx| this.respond(Decision::Allow, cx))),
                        )
                        .child(
                            Button::new("always")
                                .outline()
                                .small()
                                .label(format!("Always allow {}", p.tool))
                                .on_click(cx.listener(|this, _, _, cx| this.respond(Decision::AllowAlways, cx))),
                        )
                        .child(
                            Button::new("deny")
                                .ghost()
                                .small()
                                .label("Deny")
                                .on_click(cx.listener(|this, _, _, cx| this.respond(Decision::Deny, cx))),
                        ),
                ),
        )
    }

    fn render_todos(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if self.todos.is_empty() || self.todos.iter().all(|t| t.status == "completed") {
            return None;
        }
        Some(v_flex().w_full().gap_0p5().text_xs().children(self.todos.iter().map(|t| {
            let (mark, color) = match t.status.as_str() {
                "completed" => ("✔", cx.theme().muted_foreground),
                "in_progress" => ("▸", cx.theme().foreground),
                _ => ("○", cx.theme().muted_foreground),
            };
            h_flex()
                .gap_2()
                .text_color(color)
                .child(mark)
                .child(t.content.clone())
        })))
    }
}

impl Render for AgentexApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let items: Vec<AnyElement> = self
            .items
            .iter()
            .enumerate()
            .map(|(ix, item)| self.render_item(ix, item, cx))
            .collect();
        let empty = items.is_empty();
        let status = if self.running { "Working…" } else { "" };
        let usage = format!(
            "{} in · {} cached · {} out",
            self.usage.input_tokens, self.usage.cache_read_tokens, self.usage.output_tokens
        );

        v_flex()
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
                                        .child(format!("What should we build in {}?", self.cwd.display())),
                                )
                            })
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
                    .child(Textarea::new(&self.input))
                    .child(
                        h_flex()
                            .gap_2()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(status)
                            .child(div().flex_1())
                            .child(usage)
                            .child(if self.running {
                                Button::new("stop")
                                    .danger()
                                    .small()
                                    .label("Stop")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.session.cancel();
                                        cx.notify();
                                    }))
                            } else {
                                Button::new("send")
                                    .primary()
                                    .small()
                                    .label("Send")
                                    .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx)))
                            }),
                    ),
            )
    }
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
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let handle = rt.handle().clone();
    // agentex-app [FOLDER] [PROMPT]. A bundled .app starts in "/", so fall back to $HOME.
    let initial_prompt = std::env::args().nth(2);
    let cwd = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok().filter(|d| d != &PathBuf::from("/")))
        .or_else(dirs_home)
        .unwrap_or_else(|| PathBuf::from("."));
    let cwd = cwd.canonicalize().unwrap_or(cwd);

    gpui_kit::application().with_assets(Assets).run(move |cx| {
        gpui_kit::init(cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::centered(None, size(px(980.), px(760.)), cx)),
            ..Default::default()
        };
        gpui_kit::open_window(options, cx, move |window, cx| {
            cx.new(|cx| AgentexApp::new(handle, cwd, initial_prompt, window, cx))
        })
        .expect("failed to open window");
        cx.activate(true);
    });
    drop(rt);
}

fn dirs_home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}
