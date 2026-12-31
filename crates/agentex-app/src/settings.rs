//! The settings view, like ZCode's: a list of sections on the left and the
//! chosen one on the right. Providers, permission rules, plugins, memory
//! and appearance can be changed here, and which MCP servers of their own the
//! CLIs may run; agentex's MCP servers, skills and hooks are listed, with a
//! way to open the file that defines them. A chat's model is picked in the
//! chat, not here.

mod sensitivity;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use agentex_core::{
    Config, ProviderConfig, browser,
    config::{self, ApiKind, Appearance, Sounds},
    hooks::{Hook, Hooks},
    mcp::{Mcp, ServerConfig, ServerState},
    memory,
    own_mcp::{self, Access, Cli},
    permissions::{self, Behavior, Permissions, Rule, Saved},
    plugins::{self, Plugins},
    skills::{self, Catalog},
};
use gpui_kit::component::{
    ActiveTheme, Disableable, Icon, IconName, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, InputState},
    menu::{DropdownMenu, PopupMenuItem},
    switch::Switch,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;

use crate::icons::Lucide;
use crate::notify;
use crate::providers::{ProvidersEvent, ProvidersPage};
use crate::sidebar::folder_name;
use crate::style::{self, IconSize, Palette};
use crate::update::{self, State, Updater};
use crate::voice::{ModelState, Models, Which};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    Providers,
    Permissions,
    Mcp,
    Plugins,
    Skills,
    Hooks,
    Memory,
    Browser,
    Notifications,
    Voice,
    Appearance,
    About,
    Acknowledgments,
}

/// The groups the sections are listed under in the sidebar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Group {
    Agents,
    Code,
    App,
}

impl Group {
    const ALL: [Group; 3] = [Group::Agents, Group::Code, Group::App];

    fn label(self) -> &'static str {
        match self {
            Group::Agents => "Agents",
            Group::Code => "Code",
            Group::App => "App",
        }
    }

    /// Its sections, top to bottom. Hooks sit with permissions because both
    /// are read from the project's config and describe what it may run.
    fn sections(self) -> &'static [Section] {
        match self {
            Group::Agents => &[
                Section::Providers,
                Section::Skills,
                Section::Memory,
                Section::Browser,
                Section::Mcp,
                Section::Plugins,
            ],
            Group::Code => &[Section::Permissions, Section::Hooks],
            Group::App => &[
                Section::Appearance,
                Section::Voice,
                Section::Notifications,
                Section::About,
            ],
        }
    }
}

impl Section {
    pub fn label(self) -> &'static str {
        match self {
            Section::Providers => "Model settings",
            Section::Permissions => "Permissions",
            Section::Mcp => "MCP servers",
            Section::Plugins => "Plugins",
            Section::Skills => "Skills",
            Section::Hooks => "Hooks",
            Section::Memory => "Memory",
            Section::Browser => "Browser",
            Section::Notifications => "Notifications",
            Section::Voice => "Voice",
            Section::Appearance => "Appearance",
            Section::About => "About",
            Section::Acknowledgments => "Acknowledgments",
        }
    }

    fn icon(self) -> Icon {
        Icon::new(match self {
            Section::Providers => Lucide::Bot,
            Section::Permissions => Lucide::Shield,
            Section::Mcp => Lucide::Server,
            Section::Plugins => Lucide::Puzzle,
            Section::Skills => Lucide::Sparkles,
            Section::Hooks => Lucide::Webhook,
            Section::Memory => Lucide::Brain,
            Section::Browser => Lucide::Globe,
            Section::Notifications => Lucide::Bell,
            Section::Voice => Lucide::AudioLines,
            Section::Appearance => Lucide::Palette,
            Section::About | Section::Acknowledgments => Lucide::Info,
        })
    }

    fn description(self) -> &'static str {
        match self {
            Section::Providers => {
                "The model APIs agentex talks to, with keys kept in the macOS Keychain, and the subscriptions it runs through their own CLI."
            }
            Section::Permissions => {
                "How much agentex may do without asking, and the rules that allow, ask or deny tool calls."
            }
            Section::Mcp => "Model Context Protocol servers whose tools the agent can use.",
            Section::Plugins => {
                "Plugins bundle skills, commands, hooks and MCP servers. Changes apply to new sessions."
            }
            Section::Skills => "Instructions the agent loads when a task calls for them.",
            Section::Hooks => "Commands that run on agent events, such as before a tool call.",
            Section::Memory => {
                "Facts the agent saves about this project and loads into every session."
            }
            Section::Browser => {
                "A real browser for every agent, through ego lite: to test web apps and read pages that need one."
            }
            Section::Notifications => {
                "Sounds for tasks that finish, fail or need your approval while you look elsewhere."
            }
            Section::Voice => "Speech recognition and playback run on this Mac. Audio stays here.",
            Section::Appearance => "How agentex looks.",
            Section::Acknowledgments => "Voice downloads and their licenses.",
            Section::About => "The version you run, and updates from agentex's GitHub releases.",
        }
    }

    /// Whether its settings can be saved per project, in both the user's
    /// config file and the project's `.agentex/config.toml`.
    fn supports_scope(self) -> bool {
        matches!(self, Section::Permissions | Section::Hooks)
    }

    /// Whether its selector goes in the shared page header. Hooks has room
    /// there; Permissions puts it with the rules, after the local checkout setting.
    fn scope_in_header(self) -> bool {
        self.supports_scope() && matches!(self, Section::Hooks)
    }
}

pub enum SettingsEvent {
    /// A provider was saved: switch to it.
    Use(ProviderConfig),
    /// Whether an engine is signed in was checked.
    EngineChecked {
        api: ApiKind,
        signed_in: bool,
    },
    /// The saved permission rules changed.
    Permissions(Permissions),
    Appearance(Appearance),
    Memory(bool),
    Sounds(Sounds),
    Voice(config::Voice),
    /// One of the voice models was deleted.
    VoiceModelRemoved,
    /// Install the downloaded update.
    RestartToUpdate,
}

/// Where a setting that can be stored per project is read from and saved to:
/// the user's config file, or the project's `.agentex/config.toml`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scope {
    User,
    Project,
}

/// What the read-only sections show, read when the view opens and after a
/// change.
struct Data {
    user_rules: Result<Saved, String>,
    project_rules: Result<Saved, String>,
    /// Whether the user lets this project's main checkout change files
    /// ([`permissions::local_edits_allowed`]).
    local_edits: bool,
    plugins: Plugins,
    skills: Catalog,
    hooks: Result<Hooks, String>,
    memory_files: Vec<String>,
    /// The config file as it is now, for the providers page.
    config: Result<Config, String>,
}

impl Data {
    fn load(cwd: &Path) -> Self {
        let rules = |path: &Path| permissions::saved_rules(path).map_err(|e| format!("{e:#}"));
        let memory_root = memory::project_root(cwd);
        let mut memory_files: Vec<String> = std::fs::read_dir(&memory_root)
            .map(|entries| {
                entries
                    .flatten()
                    .filter_map(|e| {
                        let name = e.file_name().to_string_lossy().into_owned();
                        (name.ends_with(".md") && name != memory::INDEX).then_some(name)
                    })
                    .collect()
            })
            .unwrap_or_default();
        memory_files.sort();
        Data {
            user_rules: rules(&user_file()),
            project_rules: rules(&permissions::project_file(cwd)),
            local_edits: permissions::local_edits_allowed(&user_file(), cwd).unwrap_or(false),
            plugins: plugins::discover(),
            skills: skills::discover(cwd),
            hooks: Hooks::load(cwd).map_err(|e| format!("{e:#}")),
            memory_files,
            config: Config::load().map_err(|e| format!("{e:#}")),
        }
    }
}

/// A CLI's own MCP servers, or why they can't be told.
type OwnServers = Result<Vec<own_mcp::Server>, String>;

pub struct SettingsView {
    pub section: Section,
    cwd: PathBuf,
    appearance: Appearance,
    memory_on: bool,
    browser_on: bool,
    /// What is installed; `None` while it is looked up.
    browser: Option<browser::Status>,
    sounds: Sounds,
    voice: config::Voice,
    check: sensitivity::Check,
    pub(crate) start_meter:
        Box<dyn Fn() -> Result<agentex_voice_input::meter::Meter, agentex_voice_input::Error>>,
    voice_models: Entity<Models>,
    /// The macOS system sounds, to pick from.
    system_sounds: Vec<String>,
    mcp: Option<Arc<Mcp>>,
    /// MCP servers of the config file, shown when none is running.
    mcp_config: Vec<(String, ServerConfig)>,
    rt: tokio::runtime::Handle,
    /// Which CLIs use their own MCP servers, and those servers; `None`
    /// while they are looked up.
    inherit_mcp: own_mcp::Inherit,
    own_mcp: Option<Vec<(Cli, OwnServers)>>,
    /// The last look-up, so an older one that ends later is dropped.
    own_mcp_look: usize,
    providers: Entity<ProvidersPage>,
    updater: Entity<Updater>,
    rule_input: Entity<InputState>,
    scope: Scope,
    data: Data,
    /// The last change's outcome: text and whether it failed.
    message: Option<(String, bool)>,
    /// The theme's monospace font, for commands and paths.
    mono: SharedString,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<SettingsEvent> for SettingsView {}

#[allow(clippy::too_many_arguments)]
impl SettingsView {
    pub fn new(
        rt: tokio::runtime::Handle,
        config: Config,
        current: String,
        cwd: PathBuf,
        mcp: Option<Arc<Mcp>>,
        updater: Entity<Updater>,
        voice_models: Entity<Models>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let appearance = config.appearance;
        let memory_on = config.memory;
        let sounds = config.sounds.clone();
        let voice = config.voice.clone();
        let mcp_config = config
            .mcp_servers
            .iter()
            .map(|(n, c)| (n.clone(), c.clone()))
            .collect();
        let providers = cx.new(|cx| ProvidersPage::new(rt.clone(), config, current, window, cx));
        let sub = cx.subscribe(&providers, |_, _, ev: &ProvidersEvent, cx| match ev {
            ProvidersEvent::Use(p) => cx.emit(SettingsEvent::Use((**p).clone())),
            &ProvidersEvent::Checked { api, signed_in } => {
                cx.emit(SettingsEvent::EngineChecked { api, signed_in })
            }
        });
        let updater_sub = cx.observe(&updater, |_, _, cx| cx.notify());
        let activation = cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() {
                this.check = Default::default();
                cx.notify();
            }
        });
        let models_sub = cx.observe(&voice_models, |_, _, cx| cx.notify());
        let rule_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Rule, like bash(git status:*) or read(.env)")
        });
        let cwd_for_data = cwd.clone();
        Self {
            section: Section::Providers,
            cwd,
            appearance,
            memory_on,
            browser_on: browser::enabled(),
            browser: None,
            sounds,
            voice,
            check: Default::default(),
            start_meter: Box::new(|| {
                agentex_voice_input::meter::Meter::start(
                    agentex_voice_input::EchoCancellingMicrophone,
                )
            }),
            voice_models,
            system_sounds: notify::system_sounds(),
            mcp,
            mcp_config,
            rt,
            inherit_mcp: own_mcp::Inherit::load(),
            own_mcp: None,
            own_mcp_look: 0,
            providers,
            updater,
            rule_input,
            scope: Scope::User,
            data: Data::load(&cwd_for_data),
            message: None,
            mono: SharedString::default(),
            _subscriptions: vec![sub, updater_sub, models_sub, activation],
        }
    }

    /// Re-reads everything the sections list from disk, and hands the
    /// providers page the config it now has.
    fn reload(&mut self, cx: &mut Context<Self>) {
        self.data = Data::load(&self.cwd);
        if let Ok(config) = &self.data.config {
            let config = config.clone();
            self.providers
                .update(cx, |page, cx| page.set_config(config, cx));
        }
    }

    pub fn show(&mut self, section: Section, cx: &mut Context<Self>) {
        self.check = Default::default();
        self.section = section;
        self.message = None;
        self.reload(cx);
        if section == Section::Browser {
            self.check_browser(cx);
        }
        if section == Section::Mcp {
            self.look_up_own_mcp(cx);
        }
        cx.notify();
    }

    /// Reads the CLIs' own MCP servers off the main thread: Codex is asked
    /// for its.
    fn look_up_own_mcp(&mut self, cx: &mut Context<Self>) {
        self.own_mcp_look += 1;
        let look = self.own_mcp_look;
        self.inherit_mcp = own_mcp::Inherit::load();
        let programs: Vec<(Cli, String)> =
            Cli::ALL
                .into_iter()
                .map(|cli| {
                    let provider =
                        self.data.config.as_ref().ok().and_then(|c| {
                            c.providers.values().find(|p| Cli::of(p.api) == Some(cli))
                        });
                    (
                        cli,
                        provider.map(|p| p.base_url.clone()).unwrap_or_default(),
                    )
                })
                .collect();
        let managed = own_mcp::managed_names(self.managed_servers().iter().map(|(n, ..)| n));
        let cwd = self.cwd.clone();
        let task = self.rt.spawn(async move {
            let setup = own_mcp::Setup::load();
            let mut out = Vec::new();
            for (cli, program) in programs {
                let found = own_mcp::list(cli, &setup, &program, &cwd, &managed).await;
                out.push((cli, found.map_err(|e| format!("{e:#}"))));
            }
            out
        });
        cx.spawn(async move |this, cx| {
            let Ok(found) = task.await else { return };
            let _ = this.update(cx, |this, cx| {
                if this.own_mcp_look == look {
                    this.own_mcp = Some(found);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn set_inherit_mcp(&mut self, cli: Cli, on: bool, cx: &mut Context<Self>) {
        self.message = Some(match own_mcp::Inherit::save(cli, on) {
            Ok(()) => (
                format!(
                    "{}'s own servers: {} from the next message.",
                    cli.label(),
                    if on { "on" } else { "off" }
                ),
                false,
            ),
            Err(e) => (format!("{e:#}"), true),
        });
        self.look_up_own_mcp(cx);
        cx.notify();
    }

    /// Approves a project's server as listed, or takes the approval back.
    fn approve_mcp(&mut self, server: &own_mcp::Server, on: bool, cx: &mut Context<Self>) {
        let setup = own_mcp::Setup::load();
        let result = if on {
            own_mcp::Approvals::approve(&setup, &self.cwd, server)
        } else {
            own_mcp::Approvals::revoke(&setup, &self.cwd, server)
        };
        self.message = Some(match result {
            Ok(()) if on => (
                format!(
                    "{} may run in this project and its worktrees.",
                    server.label()
                ),
                false,
            ),
            Ok(()) => (
                format!("{} needs your approval again.", server.label()),
                false,
            ),
            Err(e) => (format!("{e:#}"), true),
        });
        self.look_up_own_mcp(cx);
        cx.notify();
    }

    /// Looks at the browser off the main thread: it runs the CLI.
    fn check_browser(&mut self, cx: &mut Context<Self>) {
        self.browser = None;
        self.browser_on = browser::enabled();
        let look = cx.background_spawn(async { browser::status() });
        cx.spawn(async move |this, cx| {
            let status = look.await;
            let _ = this.update(cx, |this, cx| {
                this.browser = Some(status);
                cx.notify();
            });
        })
        .detach();
    }

    /// The config file a scope's settings live in.
    fn scope_path(&self, scope: Scope) -> PathBuf {
        match scope {
            Scope::User => user_file(),
            Scope::Project => permissions::project_file(&self.cwd),
        }
    }

    /// Reloads the rules after a change and hands them to the session.
    fn rules_changed(&mut self, result: anyhow::Result<()>, ok: String, cx: &mut Context<Self>) {
        self.reload(cx);
        match result.and_then(|()| Permissions::load(&self.cwd)) {
            Ok(p) => {
                self.message = Some((ok, false));
                cx.emit(SettingsEvent::Permissions(p));
            }
            Err(e) => self.message = Some((format!("{e:#}"), true)),
        }
        cx.notify();
    }

    fn add_rule(&mut self, behavior: Behavior, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.rule_input.read(cx).value().trim().to_string();
        if text.is_empty() {
            return;
        }
        let rule = match Rule::parse(&text) {
            Ok(r) => r,
            Err(e) => {
                self.message = Some((format!("{e:#}"), true));
                cx.notify();
                return;
            }
        };
        let path = self.scope_path(self.scope);
        let result = permissions::add_rules(&path, behavior, std::slice::from_ref(&rule));
        if result.is_ok() {
            self.rule_input
                .update(cx, |s, cx| s.set_value("", window, cx));
        }
        let ok = format!("Added {rule} to {}", behavior.key());
        self.rules_changed(result, ok, cx);
    }

    fn remove_rule(
        &mut self,
        scope: Scope,
        behavior: Behavior,
        text: String,
        cx: &mut Context<Self>,
    ) {
        let result = permissions::remove_rule(&self.scope_path(scope), behavior, &text);
        self.rules_changed(result, format!("Removed {text}"), cx);
    }

    fn toggle_plugin(&mut self, id: String, on: bool, cx: &mut Context<Self>) {
        self.message = Some(match plugins::set_plugin_enabled(&id, on) {
            Ok(id) => (
                format!(
                    "{} {id}. Changes apply to new sessions.",
                    if on { "Enabled" } else { "Disabled" }
                ),
                false,
            ),
            Err(e) => (format!("{e:#}"), true),
        });
        self.reload(cx);
        cx.notify();
    }

    fn set_memory(&mut self, on: bool, cx: &mut Context<Self>) {
        match Config::save_memory(on) {
            Ok(()) => {
                self.memory_on = on;
                self.message = Some(("Applies to new sessions.".into(), false));
                cx.emit(SettingsEvent::Memory(on));
            }
            Err(e) => self.message = Some((format!("{e:#}"), true)),
        }
        cx.notify();
    }

    fn set_browser(&mut self, on: bool, cx: &mut Context<Self>) {
        self.message = Some(match Config::save_browser(on) {
            Ok(()) => {
                self.browser_on = on;
                ("Applies from each chat's next message.".into(), false)
            }
            Err(e) => (format!("{e:#}"), true),
        });
        cx.notify();
    }

    fn set_sounds(&mut self, sounds: Sounds, cx: &mut Context<Self>) {
        match Config::save_sounds(&sounds) {
            Ok(()) => {
                self.sounds = sounds.clone();
                self.message = None;
                cx.emit(SettingsEvent::Sounds(sounds));
            }
            Err(e) => self.message = Some((format!("{e:#}"), true)),
        }
        cx.notify();
    }

    fn set_voice(&mut self, voice: config::Voice, cx: &mut Context<Self>) {
        match Config::save_voice(&voice) {
            Ok(()) => {
                self.voice = voice.clone();
                self.message = None;
                cx.emit(SettingsEvent::Voice(voice));
            }
            Err(e) => self.message = Some((format!("{e:#}"), true)),
        }
        cx.notify();
    }

    fn set_appearance(&mut self, look: Appearance, cx: &mut Context<Self>) {
        match Config::save_appearance(look) {
            Ok(()) => {
                self.appearance = look;
                self.message = None;
                cx.emit(SettingsEvent::Appearance(look));
            }
            Err(e) => self.message = Some((format!("{e:#}"), true)),
        }
        cx.notify();
    }

    fn render_nav(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .w(px(208.))
            .flex_none()
            .h_full()
            .p_2()
            .gap_0p5()
            .border_r_1()
            .border_color(p.hairline)
            .children(Group::ALL.into_iter().enumerate().map(|(gix, group)| {
                v_flex()
                    .w_full()
                    .when(gix > 0, |d| d.pt_4())
                    .child(
                        div()
                            .px_2()
                            .pb_1()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.muted)
                            .child(group.label()),
                    )
                    .children(group.sections().iter().map(|s| {
                        let s = *s;
                        let selected = s == self.section
                            || (s == Section::About && self.section == Section::Acknowledgments);
                        h_flex()
                            .id(("settings-section", s as usize))
                            .when(s == Section::About, |d| {
                                d.debug_selector(|| "settings-about".into())
                                    .focusable()
                                    .tab_stop(true)
                                    .role(accesskit::Role::Button)
                                    .aria_label(s.label())
                                    .focus_visible(|d| d.border_1().border_color(p.ink))
                            })
                            .w_full()
                            .h(style::ROW_HEIGHT)
                            .pl(px(8.))
                            .pr(px(10.))
                            .gap_2()
                            .rounded(style::RADIUS_SM)
                            .cursor_pointer()
                            .text_size(style::UI.size)
                            .text_color(if selected { p.ink } else { p.ink_2 })
                            .when(selected, |d| d.bg(p.selected))
                            .when(!selected, |d| d.hover(|d| d.bg(p.hover)))
                            .child(s.icon().medium().text_color(if selected {
                                p.ink
                            } else {
                                p.muted
                            }))
                            .child(
                                div()
                                    .flex_1()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .child(s.label()),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| this.show(s, cx)))
                    }))
            }))
    }

    /// What the scope selector shows: all projects, or the open one by name.
    fn scope_label(&self) -> SharedString {
        match self.scope {
            Scope::User => "All projects".into(),
            Scope::Project => folder_name(&self.cwd).into(),
        }
    }

    fn set_scope(&mut self, scope: Scope, cx: &mut Context<Self>) {
        self.scope = scope;
        self.message = None;
        cx.notify();
    }

    /// Which projects the section's settings apply to. Only the sections
    /// whose settings are stored per project show it.
    fn render_scope_selector(&self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let selected = self.scope;
        let project = folder_name(&self.cwd);
        let user_path = home_relative(&user_file());
        let project_path = format!("{project}/.agentex/config.toml");
        let this = cx.entity().downgrade();
        let faint = p.faint;
        h_flex()
            .gap_2()
            .child(
                div()
                    .text_sm()
                    .text_color(p.muted)
                    .child("Applying settings for"),
            )
            .child(
                Button::new("settings-scope")
                    .outline()
                    .small()
                    .label(self.scope_label())
                    .dropdown_caret(true)
                    .dropdown_menu(move |menu, _, _| {
                        let mut menu = menu.min_w(px(260.));
                        for (scope, title, detail) in [
                            (Scope::User, "All projects", user_path.clone()),
                            (Scope::Project, "This project", project_path.clone()),
                        ] {
                            let this = this.clone();
                            let checked = scope == selected;
                            menu = menu.item(
                                PopupMenuItem::element(move |_, _| {
                                    v_flex()
                                        .w_full()
                                        .py_0p5()
                                        .child(div().text_sm().truncate().child(title))
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(faint)
                                                .truncate()
                                                .child(detail.clone()),
                                        )
                                })
                                .checked(checked)
                                .on_click(move |_, _, cx| {
                                    let _ = this.update(cx, |this, cx| this.set_scope(scope, cx));
                                }),
                            );
                        }
                        menu
                    }),
            )
            .into_any_element()
    }

    fn render_permissions(&self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let scope = self.scope;

        let add_button = |behavior: Behavior| {
            Button::new(("add-rule", behavior as usize))
                .outline()
                .small()
                .label(match behavior {
                    Behavior::Allow => "Allow",
                    Behavior::Ask => "Ask",
                    Behavior::Deny => "Deny",
                })
                .on_click(
                    cx.listener(move |this, _, window, cx| this.add_rule(behavior, window, cx)),
                )
        };
        let add = h_flex()
            .gap_2()
            .child(div().flex_1().child(Input::new(&self.rule_input).small()))
            .children(Behavior::ALL.map(add_button));

        let rules = match scope {
            Scope::User => &self.data.user_rules,
            Scope::Project => &self.data.project_rules,
        };
        let body: AnyElement = match rules {
            Err(e) => error_text(e, p).into_any_element(),
            Ok(saved) if Behavior::ALL.iter().all(|b| saved.list(*b).is_empty()) => {
                empty("No saved rules.", p).into_any_element()
            }
            Ok(saved) => card(p)
                .children(
                    Behavior::ALL
                        .into_iter()
                        .flat_map(|b| saved.list(b).iter().map(move |text| (b, text)))
                        .enumerate()
                        .map(|(ix, (b, text))| {
                            let t = text.clone();
                            row(SharedString::from(format!("rule-{scope:?}-{ix}")), ix, p)
                                .child(behavior_tag(b, p))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_sm()
                                        .font_family(self.mono.clone())
                                        .overflow_hidden()
                                        .text_ellipsis()
                                        .whitespace_nowrap()
                                        .child(text.clone()),
                                )
                                .child(
                                    crate::sidebar::row_icon_button(
                                        SharedString::from(format!("remove-rule-{scope:?}-{ix}")),
                                        Lucide::Trash,
                                    )
                                    .tooltip("Remove")
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            this.remove_rule(scope, b, t.clone(), cx)
                                        },
                                    )),
                                )
                        }),
                )
                .into_any_element(),
        };

        let other_scope = match scope {
            Scope::User => Scope::Project,
            Scope::Project => Scope::User,
        };
        let other_rules = match other_scope {
            Scope::User => &self.data.user_rules,
            Scope::Project => &self.data.project_rules,
        };
        let (note, note_color) = match other_rules {
            Err(_) => (
                match other_scope {
                    Scope::User => "Rules for all projects couldn't be read.",
                    Scope::Project => "This project's rules couldn't be read.",
                }
                .to_string(),
                p.ember,
            ),
            Ok(saved) => {
                let n = saved_rule_count(saved);
                let note = match (scope, n) {
                    (Scope::User, 0) => "No rules in this project yet.".to_string(),
                    (Scope::User, 1) => {
                        "+1 rule in this project also applies (deny wins)".to_string()
                    }
                    (Scope::User, n) => {
                        format!("+{n} rules in this project also apply (deny wins)")
                    }
                    (Scope::Project, 0) => "No rules for all projects yet.".to_string(),
                    (Scope::Project, 1) => "1 rule for all projects also applies.".to_string(),
                    (Scope::Project, n) => format!("{n} rules for all projects also apply."),
                };
                (note, p.muted)
            }
        };
        let scope_note = div()
            .id("permissions-other-scope")
            .text_xs()
            .text_color(note_color)
            .cursor_pointer()
            .hover(|d| d.underline())
            .child(note)
            .on_click(cx.listener(move |this, _, _, cx| this.set_scope(other_scope, cx)));

        v_flex()
            .gap_6()
            .child(self.render_local_edits(p, cx))
            .child(self.render_scope_selector(p, cx))
            .child(
                v_flex()
                    .gap_2()
                    .child(subheading("Add a rule", None, p))
                    .child(add)
                    .child(div().text_xs().text_color(p.faint).child(
                        "A tool name, optionally with what its call must match: \
                         bash(npm test:*), edit(src/*), web_fetch(domain:docs.rs), mcp__github__*. \
                         Deny wins over ask, ask over allow.",
                    )),
            )
            .child(
                v_flex()
                    .gap_2()
                    .child(subheading(
                        if scope == Scope::User {
                            "All projects"
                        } else {
                            "This project"
                        },
                        Some(self.scope_path(scope)),
                        p,
                    ))
                    .child(body)
                    .child(scope_note),
            )
            .into_any_element()
    }

    /// Whether a session on this project's main checkout may change files:
    /// `local_edits` under the project's `[projects]` entry in the user's
    /// config file (never the project's own, which the repository could
    /// commit).
    fn render_local_edits(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let on = self.data.local_edits;
        v_flex()
            .gap_2()
            .child(subheading("Local checkout", None, p))
            .child(
                card(p).child(
                    row("local-edits-row", 0, p)
                        .child(Icon::new(Lucide::PencilOff).medium().text_color(p.muted))
                        .child(
                            v_flex()
                                .flex_1()
                                .child(div().text_sm().child("Allow edits in this project's local checkout"))
                                .child(div().text_xs().text_color(p.muted).child(
                                    "This project setting applies to Project chat. \
                                     When off, Codex uses a read-only sandbox. agentex blocks checkout edits through file tools, \
                                     but other engines can still run shell commands that write. Use a worktree for code changes. \
                                     Worktrees and folders outside Git are unaffected.",
                                )),
                        )
                        .child(
                            Switch::new("local-edits-switch")
                                .checked(on)
                                .small()
                                .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                    this.set_local_edits(*checked, cx)
                                })),
                        ),
                ),
            )
    }

    fn set_local_edits(&mut self, on: bool, cx: &mut Context<Self>) {
        let result = permissions::set_local_edits(&user_file(), &self.cwd, on);
        let ok = if on {
            "Project chat can change files in the local checkout."
        } else {
            "Local checkout protected. Use a worktree for code changes."
        };
        self.rules_changed(result, ok.into(), cx);
    }

    /// agentex's own servers: the config file's and the plugins'.
    fn managed_servers(&self) -> Vec<(String, ServerConfig, Option<ServerState>)> {
        match &self.mcp {
            Some(m) if m.cwd() == self.cwd => m
                .servers()
                .into_iter()
                .map(|(n, c, s)| (n, c, Some(s)))
                .collect(),
            _ => {
                let mut all = self.mcp_config.clone();
                all.extend(plugins::mcp_servers(&self.cwd));
                all.into_iter().map(|(n, c)| (n, c, None)).collect()
            }
        }
    }

    /// The MCP servers `cli` has of its own: its switch if available, and each server
    /// with its state.
    fn render_own_mcp(&self, cli: Cli, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let note = match cli {
            Cli::ClaudeCode => {
                "Servers you added with `claude mcp add`, and the project's .mcp.json. \
                 claude.ai connectors are never used."
            }
            Cli::Codex => {
                "Servers in Codex's config.toml, yours and the project's. \
                 Servers that Codex plugins bring are not covered by this switch."
            }
            Cli::Antigravity => {
                "Antigravity always loads its own servers and installed plugins. Manage them in Antigravity. \
                 It can't skip individual servers, so agentex waits for project approvals and blocks startup \
                 if a server uses a reserved name or a claude.ai connector."
            }
        };
        let native = cli == Cli::Antigravity;
        let header = row(SharedString::from(format!("own-mcp-{}", cli.key())), 0, p)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .when(!native, |col| {
                        col.child(
                            div()
                                .text_sm()
                                .child(format!("Use {}'s own servers", cli.label())),
                        )
                    })
                    .child(div().text_xs().text_color(p.muted).child(note)),
            )
            .when(!native, |row| {
                row.child(
                    Switch::new(SharedString::from(format!("own-mcp-switch-{}", cli.key())))
                        .checked(self.inherit_mcp.of(cli))
                        .small()
                        .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                            this.set_inherit_mcp(cli, *checked, cx)
                        })),
                )
            });
        let found = self
            .own_mcp
            .as_ref()
            .and_then(|all| all.iter().find(|(c, _)| *c == cli))
            .map(|(_, found)| found);
        let note_row = |text: String, color| {
            row(
                SharedString::from(format!("own-mcp-note-{}", cli.key())),
                1,
                p,
            )
            .child(div().text_xs().text_color(color).child(text))
        };
        let rows: Vec<AnyElement> = match found {
            None => vec![note_row("Looking for servers…".into(), p.muted).into_any_element()],
            Some(Err(e)) => vec![note_row(first_line(e), p.danger).into_any_element()],
            Some(Ok(servers)) => servers
                .iter()
                .enumerate()
                .map(|(ix, s)| self.render_own_server(cli, ix, s, p, cx))
                .collect(),
        };
        v_flex()
            .gap_2()
            .child(subheading(cli.label(), None, p))
            .child(card(p).child(header).children(rows))
            .into_any_element()
    }

    fn render_own_server(
        &self,
        cli: Cli,
        ix: usize,
        s: &own_mcp::Server,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = |what: &str| SharedString::from(format!("own-mcp-{what}-{}-{ix}", cli.key()));
        let dot = match (&s.access, own_mcp::status(s, &self.cwd)) {
            (Access::NeedsApproval { .. }, _) => p.ember,
            (Access::Ready, Some(own_mcp::Status::Connected)) => p.success,
            (Access::Ready, Some(own_mcp::Status::NeedsSignIn)) => p.ember,
            (Access::Ready, Some(own_mcp::Status::Failed(_))) => p.danger,
            _ => p.faint,
        };
        let approval = match (&s.access, s.scope) {
            (Access::NeedsApproval { .. }, _) => Some(true),
            (Access::Ready, own_mcp::Scope::Project) => Some(false),
            _ => None,
        };
        // What a project would run is read whole before it is approved.
        let summary = if approval == Some(true) {
            div()
                .text_xs()
                .font_family(self.mono.clone())
                .text_color(p.muted)
                .child(s.summary())
                .into_any_element()
        } else {
            mono_line(s.summary(), p, &self.mono).into_any_element()
        };
        row(id("row"), ix + 1, p)
            .child(div().size(px(8.)).flex_none().rounded_full().bg(dot))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        h_flex()
                            .gap_2()
                            .text_sm()
                            .child(s.label())
                            .child(div().text_xs().text_color(p.faint).child(s.scope.label())),
                    )
                    .child(summary)
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child(s.state(&self.cwd)),
                    ),
            )
            .children(approval.map(|on| {
                let server = s.clone();
                Button::new(id("approve"))
                    .outline()
                    .small()
                    .label(if on { "Approve" } else { "Revoke" })
                    .on_click(cx.listener(move |this, _, _, cx| this.approve_mcp(&server, on, cx)))
            }))
            .into_any_element()
    }

    fn render_mcp(&self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let servers = self.managed_servers();
        let list: AnyElement = if servers.is_empty() {
            empty(
                "No MCP servers. Add one to the config file as [mcp_servers.<name>] with a command.",
                p,
            )
            .into_any_element()
        } else {
            card(p)
                .children(
                    servers
                        .into_iter()
                        .enumerate()
                        .map(|(ix, (name, c, state))| {
                            let (dot, status) = match &state {
                                Some(ServerState::Running { tools }) => (
                                    p.success,
                                    format!("{tools} tool{}", if *tools == 1 { "" } else { "s" }),
                                ),
                                Some(ServerState::Starting) => (p.muted, "starting".into()),
                                Some(ServerState::Failed(e)) => (p.danger, first_line(e)),
                                None => (p.faint, "not started".into()),
                            };
                            let command = std::iter::once(c.command.as_str())
                                .chain(c.args.iter().map(String::as_str))
                                .collect::<Vec<_>>()
                                .join(" ");
                            row(("mcp", ix), ix, p)
                                .child(div().size(px(8.)).flex_none().rounded_full().bg(dot))
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .child(div().text_sm().child(name))
                                        .child(mono_line(command, p, &self.mono)),
                                )
                                .child(
                                    div()
                                        .max_w(px(220.))
                                        .text_xs()
                                        .text_color(p.muted)
                                        .overflow_hidden()
                                        .text_ellipsis()
                                        .whitespace_nowrap()
                                        .child(status),
                                )
                        }),
                )
                .into_any_element()
        };
        v_flex()
            .gap_6()
            .child(
                v_flex()
                    .gap_2()
                    .child(subheading("agentex", Some(user_file()), p))
                    .child(list),
            )
            .children(Cli::ALL.map(|cli| self.render_own_mcp(cli, p, cx)))
            .into_any_element()
    }

    fn render_plugins(&self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let plugins = &self.data.plugins;
        let list = |cx: &mut Context<Self>| {
            card(p).children(plugins.plugins.iter().enumerate().map(|(ix, plugin)| {
                let id = plugin.id.clone();
                let on = plugin.enabled;
                row(("plugin", ix), ix, p)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(
                                h_flex().gap_2().text_sm().child(plugin.name.clone()).child(
                                    div()
                                        .text_xs()
                                        .text_color(p.faint)
                                        .child(format!("v{}", plugin.version)),
                                ),
                            )
                            .children(plugin.description.clone().map(|d| {
                                div().text_xs().text_color(p.muted).line_clamp(2).child(d)
                            }))
                            .child(mono_line(home_relative(&plugin.root), p, &self.mono)),
                    )
                    .child(
                        Switch::new(("plugin-switch", ix))
                            .checked(on)
                            .small()
                            .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                                this.toggle_plugin(id.clone(), *checked, cx)
                            })),
                    )
            }))
        };
        let installed_list: AnyElement = if plugins.plugins.is_empty() {
            empty(
                "No plugins. Put a plugin folder in ~/.config/agentex/plugins/ or list it in [plugins] dirs.",
                p,
            )
            .into_any_element()
        } else {
            list(cx).into_any_element()
        };
        v_flex()
            .gap_2()
            .children(
                plugins
                    .warnings
                    .iter()
                    .map(|w| error_text(w, p).into_any_element()),
            )
            .child(subheading("Installed", Some(user_file()), p))
            .child(installed_list)
            .into_any_element()
    }

    fn render_skills(&self, p: &Palette) -> AnyElement {
        let skills = &self.data.skills;
        let list: AnyElement = if skills.skills.is_empty() {
            empty(
                "No skills. Add a folder with a SKILL.md to ~/.config/agentex/skills/ or the project's .agents/skills/.",
                p,
            )
            .into_any_element()
        } else {
            card(p)
                .children(skills.skills.iter().enumerate().map(|(ix, skill)| {
                    let path = skill.path.clone();
                    row(("skill", ix), ix, p)
                        .cursor_pointer()
                        .hover(|d| d.bg(p.hover))
                        .child(Icon::new(Lucide::Sparkles).medium().text_color(p.muted))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .child(div().text_sm().child(skill.name.clone()))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(p.muted)
                                        .line_clamp(2)
                                        .child(skill.description.clone()),
                                )
                                .child(mono_line(home_relative(&skill.path), p, &self.mono)),
                        )
                        .on_click(move |_, _, cx| cx.open_with_system(&path))
                }))
                .into_any_element()
        };
        v_flex()
            .gap_2()
            .child(subheading("Available", None, p))
            .children(
                skills
                    .warnings
                    .iter()
                    .map(|w| error_text(w, p).into_any_element()),
            )
            .child(list)
            .into_any_element()
    }

    fn render_hooks(&self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let scope = self.scope;
        let body: AnyElement = match &self.data.hooks {
            Err(e) => error_text(e, p).into_any_element(),
            Ok(h) => {
                let rows: Vec<(&Hook, &'static str, bool)> = match scope {
                    Scope::User => h
                        .active()
                        .iter()
                        .filter(|hook| !hook.project)
                        .map(|hook| (hook, hook_source(hook), true))
                        .collect(),
                    Scope::Project => h
                        .active()
                        .iter()
                        .filter(|hook| hook.project)
                        .map(|hook| (hook, "project", true))
                        .chain(h.untrusted().iter().map(|hook| (hook, "project", false)))
                        .collect(),
                };
                if rows.is_empty() {
                    empty(
                        match scope {
                            Scope::User => {
                                "No hooks for all projects. Add them to the config file under [hooks], as in Claude Code."
                            }
                            Scope::Project => {
                                "No hooks for this project. Add them to .agentex/config.toml under [hooks]."
                            }
                        },
                        p,
                    )
                    .into_any_element()
                } else {
                    card(p)
                        .children(rows.into_iter().enumerate().map(
                            |(ix, (hook, source, trusted))| {
                                row(("hook", ix), ix, p)
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .child(
                                                h_flex()
                                                    .gap_2()
                                                    .text_sm()
                                                    .child(hook.event.name())
                                                    .children(
                                                        hook.matcher
                                                            .as_ref()
                                                            .filter(|m| !m.is_empty() && *m != "*")
                                                            .map(|m| {
                                                                div()
                                                                    .text_xs()
                                                                    .text_color(p.muted)
                                                                    .child(m.clone())
                                                            }),
                                                    ),
                                            )
                                            .child(mono_line(hook.command.clone(), p, &self.mono)),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(if trusted { p.muted } else { p.ember })
                                            .child(if trusted {
                                                source.to_string()
                                            } else {
                                                "not trusted yet".to_string()
                                            }),
                                    )
                            },
                        ))
                        .into_any_element()
                }
            }
        };
        let untrusted = match (&self.data.hooks, scope) {
            (Ok(h), Scope::User) => h.untrusted().len(),
            _ => 0,
        };
        let untrusted_note = (untrusted > 0).then(|| {
            let (noun, verb) = if untrusted == 1 {
                ("hook", "isn't")
            } else {
                ("hooks", "aren't")
            };
            div()
                .id("hooks-untrusted")
                .text_xs()
                .text_color(p.ember)
                .cursor_pointer()
                .hover(|d| d.underline())
                .child(format!(
                    "{untrusted} project {noun} {verb} trusted yet — see This project"
                ))
                .on_click(cx.listener(|this, _, _, cx| this.set_scope(Scope::Project, cx)))
                .into_any_element()
        });
        v_flex()
            .gap_2()
            .child(subheading(
                if scope == Scope::User {
                    "All projects"
                } else {
                    "This project"
                },
                Some(self.scope_path(scope)),
                p,
            ))
            .child(body)
            .children(untrusted_note)
            .child(div().text_xs().text_color(p.faint).child(
                "Project hooks come from .agentex/config.toml and run once you trust them at the start of a session.",
            ))
            .into_any_element()
    }

    fn render_memory(&self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let root = memory::project_root(&self.cwd);
        let on = self.memory_on;
        let files: AnyElement = if self.data.memory_files.is_empty() {
            empty("Nothing remembered for this project yet.", p).into_any_element()
        } else {
            card(p)
                .children(self.data.memory_files.iter().enumerate().map(|(ix, name)| {
                    let path = root.join(name);
                    row(("memory", ix), ix, p)
                        .cursor_pointer()
                        .hover(|d| d.bg(p.hover))
                        .child(Icon::new(IconName::FileText).medium().text_color(p.muted))
                        .child(div().flex_1().min_w_0().text_sm().child(name.clone()))
                        .on_click(move |_, _, cx| cx.open_with_system(&path))
                }))
                .into_any_element()
        };
        let reveal = root.clone();
        v_flex()
            .gap_6()
            .child(
                card(p).child(
                    row("memory-switch-row", 0, p)
                        .child(
                            v_flex()
                                .flex_1()
                                .child(div().text_sm().child("Use memory"))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(p.muted)
                                        .child("Load the memory index into new sessions and let the agent save to it."),
                                ),
                        )
                        .child(
                            Switch::new("memory-switch")
                                .checked(on)
                                .small()
                                .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                    this.set_memory(*checked, cx)
                                })),
                        ),
                ),
            )
            .child(
                v_flex()
                    .gap_2()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.muted)
                                    .child("This project"),
                            )
                            .child(
                                Button::new("memory-reveal")
                                    .ghost()
                                    .xsmall()
                                    .child(crate::composer::chip_body(
                                        IconName::FolderOpen,
                                        Some("Show folder".into()),
                                    ))
                                    .on_click(move |_, _, cx| {
                                        memory::ensure(&reveal);
                                        cx.reveal_path(&reveal)
                                    }),
                            ),
                    )
                    .child(mono_line(home_relative(&root), p, &self.mono))
                    .child(files),
            )
            .into_any_element()
    }

    /// ego lite's status, a way to get or open it, and the switch.
    fn render_browser(&self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let state = self.browser.as_ref().map(|b| &b.state);
        let ready = matches!(state, Some(browser::State::Ready { .. }));
        let status = match state {
            None => "Checking…".to_string(),
            Some(browser::State::NotInstalled) => {
                "Not installed. Download it, open it and finish its setup.".into()
            }
            Some(browser::State::SetupUnfinished) => {
                "Setup not finished. Open ego lite and follow its steps.".into()
            }
            Some(browser::State::Ready { version, .. }) if version.is_empty() => "Ready.".into(),
            Some(browser::State::Ready { version, .. }) => format!("Ready, version {version}."),
        };
        let button = Button::new("browser-open").outline().small();
        let button = match self.browser.as_ref().map(|b| b.app.clone()) {
            None => None,
            Some(Some(app)) => Some(
                button
                    .label("Open ego lite")
                    .on_click(move |_, _, cx| cx.open_with_system(&app)),
            ),
            Some(None) => Some(
                button
                    .label("Download")
                    .on_click(|_, _, cx| cx.open_url(browser::DOWNLOAD_URL)),
            ),
        };
        card(p)
            .child(
                row("browser-status", 0, p)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().text_sm().child("ego lite"))
                            .child(div().text_xs().text_color(p.muted).child(status)),
                    )
                    .child(
                        Button::new("browser-check")
                            .ghost()
                            .small()
                            .label("Check again")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.check_browser(cx);
                                cx.notify();
                            })),
                    )
                    .children(button),
            )
            .child(
                row("browser-switch-row", 1, p)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().text_sm().child("Let agents use the browser"))
                            .child(div().text_xs().text_color(p.muted).child(
                                "They work in an \"agentex\" profile without your accounts, unless you ask for another. \
                                 Project chat can inspect and test pages. \
                                 Codex can't use ego in protected Project chat.",
                            )),
                    )
                    .child(
                        Switch::new("browser-switch")
                            .checked(ready && self.browser_on)
                            .disabled(!ready)
                            .small()
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.set_browser(*checked, cx)
                            })),
                    ),
            )
            .into_any_element()
    }

    fn render_notifications(&self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let on = self.sounds.enabled;
        let cues = [
            (
                notify::Cue::Done,
                "Task finished",
                "A turn ended while you looked at another task or app.",
            ),
            (
                notify::Cue::Attention,
                "Needs your approval",
                "A permission or question waits for you.",
            ),
            (
                notify::Cue::Failed,
                "Task failed",
                "A turn ended with an error.",
            ),
        ];
        card(p)
            .child(
                row("sounds-switch-row", 0, p)
                    .child(
                        v_flex()
                            .flex_1()
                            .child(div().text_sm().child("Play sounds"))
                            .child(
                                div().text_xs().text_color(p.muted).child(
                                    "The bell at the top right lists these tasks either way.",
                                ),
                            ),
                    )
                    .child(
                        Switch::new("sounds-switch")
                            .checked(on)
                            .small()
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                let sounds = Sounds {
                                    enabled: *checked,
                                    ..this.sounds.clone()
                                };
                                this.set_sounds(sounds, cx)
                            })),
                    ),
            )
            .children(
                cues.into_iter()
                    .enumerate()
                    .map(|(ix, (cue, title, hint))| {
                        let current = cue_sound(&self.sounds, cue).to_string();
                        let names = self.system_sounds.clone();
                        let this = cx.entity().downgrade();
                        let picked = current.clone();
                        let preview = notify::resolve(&current);
                        row(("sound-row", ix), ix + 1, p)
                            .child(
                                v_flex()
                                    .flex_1()
                                    .child(div().text_sm().child(title))
                                    .child(div().text_xs().text_color(p.muted).child(hint)),
                            )
                            .child(
                                crate::sidebar::row_icon_button(
                                    ("sound-preview", ix),
                                    Lucide::Volume2,
                                )
                                .tooltip("Play")
                                .disabled(!on || preview.is_none())
                                .on_click(move |_, _, _| {
                                    if let Some(path) = &preview {
                                        notify::play_file(path);
                                    }
                                }),
                            )
                            .child(
                                Button::new(("sound-pick", ix))
                                    .outline()
                                    .small()
                                    .w(px(132.))
                                    .label(if current.eq_ignore_ascii_case("none") {
                                        "None".to_string()
                                    } else {
                                        sound_label(&current)
                                    })
                                    .dropdown_caret(true)
                                    .disabled(!on)
                                    .dropdown_menu(move |menu, _, _| {
                                        let mut menu =
                                            menu.min_w(px(180.)).max_h(px(320.)).scrollable(true);
                                        for name in
                                            std::iter::once("None".to_string()).chain(names.clone())
                                        {
                                            let this = this.clone();
                                            let value = if name == "None" {
                                                "none".to_string()
                                            } else {
                                                name.clone()
                                            };
                                            let checked = value.eq_ignore_ascii_case(&picked);
                                            menu = menu.item(
                                                PopupMenuItem::new(name).checked(checked).on_click(
                                                    move |_, _, cx| {
                                                        if let Some(path) = notify::resolve(&value)
                                                        {
                                                            notify::play_file(&path);
                                                        }
                                                        let value = value.clone();
                                                        let _ = this.update(cx, |this, cx| {
                                                            let mut sounds = this.sounds.clone();
                                                            *cue_sound_mut(&mut sounds, cue) =
                                                                value;
                                                            this.set_sounds(sounds, cx)
                                                        });
                                                    },
                                                ),
                                            );
                                        }
                                        menu
                                    }),
                            )
                    }),
            )
            .into_any_element()
    }

    fn render_voice(&self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        const SILENCES: [(u64, &str); 4] = [
            (600, "0.6 seconds"),
            (1000, "1 second"),
            (1500, "1.5 seconds"),
            (2500, "2.5 seconds"),
        ];
        let models = card(p)
            .child(self.render_voice_model(Which::Hearing, 0, p, cx))
            .child(self.render_voice_model(Which::Speech, 1, p, cx))
            .child(self.render_voice_model(Which::English, 2, p, cx));
        let current = self.voice.end_silence().as_millis() as u64;
        let label = SILENCES
            .iter()
            .find(|(ms, _)| *ms == current)
            .map_or_else(|| format!("{current} ms"), |(_, label)| label.to_string());
        let this = cx.entity().downgrade();
        use config::VoiceLanguage::{Auto, English, Spanish};
        let languages = [
            (Auto, "Automatic"),
            (Spanish, "Spanish"),
            (English, "English"),
        ];
        let selected = self.voice.language;
        let language_label = languages
            .iter()
            .find(|(lang, _)| *lang == selected)
            .unwrap()
            .1;
        let owner = this.clone();
        let language_menu = Button::new("voice-language")
            .outline()
            .small()
            .w(px(148.))
            .label(language_label)
            .accessibility_label(format!("Conversation language, {language_label}"))
            .dropdown_caret(true)
            .dropdown_menu(move |menu, _, _| {
                let mut menu = menu.min_w(px(180.));
                for (language, label) in languages {
                    let owner = owner.clone();
                    menu = menu.item(
                        PopupMenuItem::new(label)
                            .checked(language == selected)
                            .on_click(move |_, _, cx| {
                                let _ = owner.update(cx, |this, cx| {
                                    this.set_voice(
                                        config::Voice {
                                            language,
                                            ..this.voice.clone()
                                        },
                                        cx,
                                    );
                                });
                            }),
                    );
                }
                menu
            });
        let voices = [
            (config::VoiceName::Default, "Lola and Alba"),
            (config::VoiceName::George, "George"),
        ];
        let name = self.voice.name;
        let name_label = voices.iter().find(|(n, _)| *n == name).unwrap().1;
        let owner = this.clone();
        let voice_menu = Button::new("voice-name")
            .outline()
            .small()
            .w(px(148.))
            .label(name_label)
            .accessibility_label(format!("Voice, {name_label}"))
            .dropdown_caret(true)
            .dropdown_menu(move |menu, _, _| {
                let mut menu = menu.min_w(px(180.));
                for (choice, label) in voices {
                    let owner = owner.clone();
                    menu = menu.item(PopupMenuItem::new(label).checked(choice == name).on_click(
                        move |_, _, cx| {
                            let _ = owner.update(cx, |this, cx| {
                                this.set_voice(
                                    config::Voice {
                                        name: choice,
                                        ..this.voice.clone()
                                    },
                                    cx,
                                );
                            });
                        },
                    ));
                }
                menu
            });
        let options = card(p)
            .child(
                row("voice-name-row", 0, p)
                    .child(setting(
                        "Voice",
                        "Lola reads Spanish and Alba reads English. George reads both.",
                        p,
                    ))
                    .child(voice_menu),
            )
            .child(
                row("voice-language-row", 1, p)
                    .child(setting(
                        "Conversation language",
                        "Automatic follows your speech and needs both voices for playback.",
                        p,
                    ))
                    .child(language_menu),
            )
            .child(
                row("voice-speak-row", 2, p)
                    .child(setting(
                        "Read replies aloud",
                        "Code, diffs and logs stay on screen.",
                        p,
                    ))
                    .child(
                        Switch::new("voice-speak")
                            .accessibility_label("Read replies aloud")
                            .checked(self.voice.speak)
                            .small()
                            .on_click(cx.listener(|this, on: &bool, _, cx| {
                                let voice = config::Voice {
                                    speak: *on,
                                    ..this.voice.clone()
                                };
                                this.set_voice(voice, cx)
                            })),
                    ),
            )
            .child(
                row("voice-silence-row", 3, p)
                    .child(div().flex_1().text_sm().child("Pause before sending"))
                    .child(
                        Button::new("voice-silence")
                            .accessibility_label(format!("Pause before sending, {label}"))
                            .outline()
                            .small()
                            .w(px(148.))
                            .label(label)
                            .dropdown_caret(true)
                            .dropdown_menu(move |menu, _, _| {
                                let mut menu = menu.min_w(px(180.));
                                for (ms, label) in SILENCES {
                                    let this = this.clone();
                                    menu = menu.item(
                                        PopupMenuItem::new(label).checked(ms == current).on_click(
                                            move |_, _, cx| {
                                                let _ = this.update(cx, |this, cx| {
                                                    let voice = config::Voice {
                                                        end_silence_ms: ms,
                                                        ..this.voice.clone()
                                                    };
                                                    this.set_voice(voice, cx)
                                                });
                                            },
                                        ),
                                    );
                                }
                                menu
                            }),
                    ),
            )
            .child(self.sensitivity(p, cx));
        v_flex()
            .gap_4()
            .child(models)
            .child(options)
            .child(div().text_xs().text_color(p.muted).child(
                "Conversations automatically send nearby speech as text to the agent. Pause before talking to someone else. To reduce background voices, use Voice Isolation in Control Center › Mic Mode.",
            ))
            .into_any_element()
    }

    fn render_voice_model(
        &self,
        which: Which,
        ix: usize,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let models = self.voice_models.read(cx);
        let voice = self.voice.name;
        let state = models.state(which, voice);
        let error = models.error(which);
        let title = which.label();
        let (status, label) = match &state {
            ModelState::Ready => (
                format!(
                    "Installed · {}",
                    update::megabytes(models.bytes(which, voice))
                ),
                "Remove",
            ),
            ModelState::Missing { kept: 0, total } => (
                format!("{} to download", update::megabytes(*total)),
                "Download",
            ),
            ModelState::Missing { kept, total } => (
                format!(
                    "{} of {} downloaded.",
                    update::megabytes(*kept),
                    update::megabytes(*total)
                ),
                "Resume",
            ),
            ModelState::Downloading { done, total } => (
                format!(
                    "Downloading… {} of {}",
                    update::megabytes(*done),
                    update::megabytes(*total)
                ),
                "Cancel",
            ),
            ModelState::Verifying => ("Checking the download…".into(), "Cancel"),
        };
        let label = if error.is_some() && label == "Download" {
            "Try again"
        } else {
            label
        };
        let button = Button::new(("voice-model", ix))
            .small()
            .label(label)
            .accessibility_label(format!("{label} · {title}, {status}"))
            .map(|b| match state {
                ModelState::Missing { .. } => b.primary(),
                _ => b.outline(),
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                let removed = this.voice_models.update(cx, |models, cx| {
                    match models.state(which, voice) {
                        ModelState::Missing { .. } => models.download(which, voice, cx),
                        ModelState::Downloading { .. } | ModelState::Verifying => {
                            models.cancel(which, cx)
                        }
                        ModelState::Ready => {
                            models.remove(which, cx);
                            return true;
                        }
                    }
                    false
                });
                if removed {
                    cx.emit(SettingsEvent::VoiceModelRemoved);
                }
            }));
        row(("voice-model-row", ix), ix, p)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(2.))
                    .child(div().text_sm().child(title))
                    .child(div().text_xs().text_color(p.muted).child(status))
                    .children(error.map(|e| div().text_xs().text_color(p.danger).child(e))),
            )
            .child(button)
            .into_any_element()
    }

    fn render_appearance(&self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        card(p)
            .child(
                row("appearance-row", 0, p)
                    .child(
                        v_flex()
                            .flex_1()
                            .child(div().text_sm().child("Theme"))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("System follows the macOS setting."),
                            ),
                    )
                    .child(
                        h_flex()
                            .p_0p5()
                            .gap_0p5()
                            .rounded(style::RADIUS_MD)
                            .shadow(p.control_shadow())
                            .children(Appearance::ALL.into_iter().map(|look| {
                                let (label, icon) = match look {
                                    Appearance::System => ("System", Lucide::Monitor),
                                    Appearance::Light => ("Light", Lucide::Sun),
                                    Appearance::Dark => ("Dark", Lucide::Moon),
                                };
                                let selected = look == self.appearance;
                                h_flex()
                                    .id(("appearance", look as usize))
                                    .h(px(28.))
                                    .px_3()
                                    .gap_1p5()
                                    .rounded(style::RADIUS_SM)
                                    .cursor_pointer()
                                    .text_size(style::UI.size)
                                    .text_color(if selected { p.ink } else { p.muted })
                                    .when(selected, |d| d.bg(p.selected))
                                    .when(!selected, |d| d.hover(|d| d.bg(p.hover)))
                                    .child(Icon::new(icon).small())
                                    .child(label)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.set_appearance(look, cx)
                                    }))
                            })),
                    ),
            )
            .into_any_element()
    }

    fn set_auto_update(&mut self, on: bool, cx: &mut Context<Self>) {
        let result = self.updater.update(cx, |u, cx| u.set_auto(on, cx));
        self.message = result.err().map(|e| (format!("{e:#}"), true));
        cx.notify();
    }

    fn render_about(&self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let updater = self.updater.read(cx);
        let installable = Updater::installable();
        let checked = updater
            .checked_at
            .map(|t| format!("Last checked at {}.", t.format("%H:%M")));
        // What the last check found, and the button that goes on from there.
        let (status, error, action): (String, bool, Option<Button>) = match &updater.state {
            State::Idle => (
                checked.unwrap_or_else(|| "Not checked yet.".into()),
                false,
                None,
            ),
            State::Checking => ("Checking…".into(), false, None),
            State::UpToDate => (
                format!(
                    "You have the latest version. {}",
                    checked.unwrap_or_default()
                ),
                false,
                None,
            ),
            State::Available(r) => (
                format!("agentex {} is available.", r.version),
                false,
                Some(
                    Button::new("update-download")
                        .primary()
                        .small()
                        .label(if installable { "Update" } else { "Download" })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.updater.update(cx, |u, cx| u.download(cx))
                        })),
                ),
            ),
            State::Downloading { release, got } => {
                let got = got.load(std::sync::atomic::Ordering::Relaxed);
                let total = release.asset.as_ref().map_or(0, |a| a.size);
                let size = if total > 0 {
                    format!("{} of {}", update::megabytes(got), update::megabytes(total))
                } else {
                    update::megabytes(got)
                };
                (
                    format!("Downloading agentex {}… {size}", release.version),
                    false,
                    None,
                )
            }
            State::Ready { release, .. } => (
                format!(
                    "agentex {} is ready. Restart to install it.",
                    release.version
                ),
                false,
                Some(
                    Button::new("update-restart")
                        .primary()
                        .small()
                        .label("Restart to update")
                        .on_click(
                            cx.listener(|_, _, _, cx| cx.emit(SettingsEvent::RestartToUpdate)),
                        ),
                ),
            ),
            State::Failed { error, release } => (
                error.clone(),
                true,
                release.as_ref().map(|_| {
                    Button::new("update-retry")
                        .outline()
                        .small()
                        .label("Try again")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.updater.update(cx, |u, cx| u.download(cx))
                        }))
                }),
            ),
        };
        let busy = matches!(
            updater.state,
            State::Checking | State::Downloading { .. } | State::Ready { .. }
        );
        let page = updater.offered().map(|r| r.page.clone());
        let auto = updater.auto;

        let version = row("about-version", 0, p)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_sm()
                            .child(format!("agentex {}", Updater::current())),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(if error { p.danger } else { p.muted })
                            .child(status),
                    ),
            )
            .children(page.map(|url| {
                Button::new("update-notes")
                    .ghost()
                    .small()
                    .label("What's new")
                    .on_click(move |_, _, cx| cx.open_url(&url))
            }))
            .children(action)
            .child(
                Button::new("update-check")
                    .outline()
                    .small()
                    .label("Check for updates")
                    .disabled(busy)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.updater.update(cx, |u, cx| u.check(true, cx))
                    })),
            );
        let auto_row = row("about-auto", 1, p)
            .child(
                v_flex()
                    .flex_1()
                    .child(div().text_sm().child("Check for updates automatically"))
                    .child(div().text_xs().text_color(p.muted).child(if installable {
                        "At launch and every few hours; nothing installs until you restart."
                    } else {
                        "Only agentex.app checks by itself; this copy isn't one."
                    })),
            )
            .child(
                Switch::new("about-auto-switch")
                    .checked(auto)
                    .small()
                    .on_click(cx.listener(|this, on: &bool, _, cx| this.set_auto_update(*on, cx))),
            );
        v_flex()
            .gap_4()
            .child(card(p).child(version).child(auto_row))
            .child(h_flex().child(self.credits_link(cx)))
            .into_any_element()
    }

    fn credits_link(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div().debug_selector(|| "voice-credits".into()).child(
            Button::new("voice-credits")
                .small()
                .link()
                .label(Section::Acknowledgments.label())
                .accessibility_label("Acknowledgments for voice downloads")
                .on_click(cx.listener(|this, _, _, cx| this.show(Section::Acknowledgments, cx))),
        )
    }

    fn render_acknowledgments(&self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let models = self.voice_models.read(cx);
        let link = |label: &'static str, url: &'static str| {
            Button::new(label)
                .small()
                .link()
                .label(label)
                .on_click(move |_, _, cx| cx.open_url(url))
        };
        let credit = |which: Which| setting(which.label(), models.credit(which), p);
        let note = |text: &'static str| {
            div()
                .flex_1()
                .min_w_0()
                .text_xs()
                .text_color(p.muted)
                .child(text)
        };
        let recognition = card(p)
            .child(row("recognition-credit", 0, p)
                .child(credit(Which::Hearing))
                .child(link("NVIDIA", "https://huggingface.co/nvidia/parakeet-tdt-0.6b-v3")))
            .child(row("conversion-credit", 1, p)
                .child(note("handy-computer repackaged and quantized the weights (Q8_0) for transcribe.cpp without retraining."))
                .child(link("Conversion notice", "https://huggingface.co/handy-computer/parakeet-tdt-0.6b-v3-gguf/blob/d8d8c32cb2017c57e5307767343e97870f8a7f53/NOTICE")));
        let playback = card(p)
            .child(
                row("spanish-credit", 0, p)
                    .child(credit(Which::Speech))
                    .child(link(
                        "CC0",
                        "https://creativecommons.org/publicdomain/zero/1.0/",
                    )),
            )
            .child(
                row("english-credit", 1, p)
                    .child(credit(Which::English))
                    .child(link(
                        "Voice credits",
                        "https://huggingface.co/kyutai/tts-voices",
                    )),
            )
            .child(
                row("george-credit", 2, p)
                    .child(setting(
                        "Voice for both languages",
                        agentex_voice_output::GEORGE_ATTRIBUTION,
                        p,
                    ))
                    .child(link("VCTK", "https://datashare.ed.ac.uk/handle/10283/3443")),
            )
            .child(
                row("speech-credit", 3, p)
                    .child(note(
                        "Kyutai prohibits unauthorized impersonation, deception and harmful use.",
                    ))
                    .child(link(
                        "Pocket TTS",
                        "https://huggingface.co/kyutai/pocket-tts-without-voice-cloning",
                    )),
            );
        v_flex().gap_4()
            .child(recognition)
            .child(playback)
            .child(h_flex().gap_2()
                .child(div().flex_1().min_w_0().text_sm().child("Models are downloaded without further changes and provided without warranty."))
                .child(link("CC BY 4.0", "https://creativecommons.org/licenses/by/4.0/")))
            .child(h_flex().child(Button::new("back-to-about").outline().small().label("Back to About")
                .on_click(cx.listener(|this, _, _, cx| this.show(Section::About, cx)))))
            .into_any_element()
    }
}

impl Render for SettingsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = style::palette(cx);
        self.mono = cx.theme().mono_font_family.clone();
        let section = self.section;
        let body = match section {
            Section::Providers => self.providers.clone().into_any_element(),
            Section::Permissions => self.render_permissions(&p, cx),
            Section::Mcp => self.render_mcp(&p, cx),
            Section::Plugins => self.render_plugins(&p, cx),
            Section::Skills => self.render_skills(&p),
            Section::Hooks => self.render_hooks(&p, cx),
            Section::Memory => self.render_memory(&p, cx),
            Section::Browser => self.render_browser(&p, cx),
            Section::Notifications => self.render_notifications(&p, cx),
            Section::Voice => self.render_voice(&p, cx),
            Section::Appearance => self.render_appearance(&p, cx),
            Section::About => self.render_about(&p, cx),
            Section::Acknowledgments => self.render_acknowledgments(&p, cx),
        };
        let scope = section.scope_in_header().then(|| {
            div()
                .pt_2()
                .child(self.render_scope_selector(&p, cx))
                .into_any_element()
        });
        h_flex().size_full().child(self.render_nav(&p, cx)).child(
            div()
                .id("settings-content")
                .flex_1()
                .min_w_0()
                .h_full()
                .overflow_y_scroll()
                .child(
                    v_flex()
                        .w_full()
                        .max_w(px(if section == Section::Providers {
                            1000.
                        } else {
                            760.
                        }))
                        .mx_auto()
                        .px_8()
                        .py_6()
                        .gap_6()
                        .child(
                            v_flex()
                                .gap_1()
                                .child(
                                    h_flex()
                                        .gap_4()
                                        .child(
                                            div()
                                                .flex_none()
                                                .text_xl()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .child(section.label()),
                                        )
                                        .child(div().flex_1())
                                        // Beside the title, so it never moves what is below.
                                        .children(
                                            self.message
                                                .as_ref()
                                                .filter(|_| section != Section::Providers)
                                                .map(|(m, err)| {
                                                    div()
                                                        .min_w_0()
                                                        .text_sm()
                                                        .text_color(if *err {
                                                            p.danger
                                                        } else {
                                                            p.success
                                                        })
                                                        .overflow_hidden()
                                                        .text_ellipsis()
                                                        .whitespace_nowrap()
                                                        .child(m.clone())
                                                }),
                                        ),
                                )
                                // The providers page writes its own, beside its buttons.
                                .when(section != Section::Providers, |d| {
                                    d.child(
                                        div()
                                            .text_sm()
                                            .text_color(p.muted)
                                            .child(section.description()),
                                    )
                                })
                                .children(scope),
                        )
                        .child(body),
                ),
        )
    }
}

/// How many rules a config file holds, across the three behaviors.
fn saved_rule_count(saved: &Saved) -> usize {
    Behavior::ALL.iter().map(|b| saved.list(*b).len()).sum()
}

/// The user's config file.
fn user_file() -> PathBuf {
    config::config_dir().join("config.toml")
}

/// `~/...` for a path in the home folder.
fn home_relative(path: &Path) -> String {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    match home.and_then(|h| path.strip_prefix(h).ok().map(Path::to_path_buf)) {
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

fn first_line(text: &str) -> String {
    text.lines()
        .next()
        .unwrap_or("")
        .chars()
        .take(160)
        .collect()
}

/// Where a hook comes from: a plugin, the project or the user's config.
fn hook_source(hook: &Hook) -> &'static str {
    if hook.project {
        "project"
    } else if hook.env.iter().any(|(k, _)| k == "CLAUDE_PLUGIN_ROOT") {
        "plugin"
    } else {
        "user"
    }
}

/// A bordered list of rows.
/// The sound setting `cue` plays.
fn cue_sound(sounds: &Sounds, cue: notify::Cue) -> &str {
    match cue {
        notify::Cue::Done => &sounds.done,
        notify::Cue::Failed => &sounds.failed,
        notify::Cue::Attention => &sounds.attention,
    }
}

fn cue_sound_mut(sounds: &mut Sounds, cue: notify::Cue) -> &mut String {
    match cue {
        notify::Cue::Done => &mut sounds.done,
        notify::Cue::Failed => &mut sounds.failed,
        notify::Cue::Attention => &mut sounds.attention,
    }
}

/// A sound setting as shown: a system sound's name, or a file's name.
fn sound_label(value: &str) -> String {
    Path::new(value)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| value.to_string())
}

/// A settings group: `raised` with `shadow-raised` and `radius-lg`, rows
/// split by hairlines inside.
fn card(p: &Palette) -> Div {
    v_flex()
        .w_full()
        .rounded(style::RADIUS_LG)
        .overflow_hidden()
        .bg(p.raised)
        .shadow(p.raised_shadow())
}

/// Row `ix` of a card; rows after the first have a line above them.
fn row(id: impl Into<ElementId>, ix: usize, p: &Palette) -> Stateful<Div> {
    h_flex()
        .id(id)
        .w_full()
        .min_h(px(44.))
        .px_3()
        .py_2()
        .gap_3()
        .when(ix > 0, |d| d.border_t_1().border_color(p.hairline))
}

/// A list's title, with a button that opens the file it is saved in.
/// A setting's name and what it does, at the left of its row.
fn setting(title: &'static str, hint: &'static str, p: &Palette) -> impl IntoElement {
    v_flex()
        .flex_1()
        .min_w_0()
        .child(div().text_sm().child(title))
        .child(div().text_xs().text_color(p.muted).child(hint))
}

fn subheading(title: &'static str, file: Option<PathBuf>, p: &Palette) -> impl IntoElement {
    h_flex()
        .gap_2()
        .child(
            div()
                .flex_1()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.muted)
                .child(title),
        )
        .children(file.map(|path| {
            // The project's file reads best relative to the project.
            let label = match path.strip_prefix(path.ancestors().nth(2).unwrap_or(Path::new(""))) {
                Ok(rest) if path.ends_with(".agentex/config.toml") => rest.display().to_string(),
                _ => home_relative(&path),
            };
            Button::new(SharedString::from(format!("open-{title}")))
                .ghost()
                .xsmall()
                .child(crate::composer::chip_body(
                    IconName::ExternalLink,
                    Some(label.into()),
                ))
                .tooltip("Open the file")
                .on_click(move |_, _, cx| {
                    if !path.exists() {
                        if let Some(dir) = path.parent() {
                            let _ = std::fs::create_dir_all(dir);
                        }
                        let _ = std::fs::write(&path, "");
                    }
                    cx.open_with_system(&path)
                })
        }))
}

fn empty(text: &'static str, p: &Palette) -> impl IntoElement {
    div()
        .w_full()
        .px_3()
        .py_4()
        .rounded(style::RADIUS_LG)
        .shadow(p.hairline_ring())
        .text_size(style::UI.size)
        .text_color(p.muted)
        .child(text)
}

fn error_text(text: &str, p: &Palette) -> impl IntoElement {
    div().text_sm().text_color(p.danger).child(text.to_string())
}

fn mono_line(text: String, p: &Palette, mono: &SharedString) -> impl IntoElement {
    div()
        .text_xs()
        .font_family(mono.clone())
        .text_color(p.faint)
        .overflow_hidden()
        .text_ellipsis()
        .whitespace_nowrap()
        .child(text)
}

fn behavior_tag(b: Behavior, p: &Palette) -> impl IntoElement {
    let (label, color) = match b {
        Behavior::Allow => ("allow", p.success),
        Behavior::Ask => ("ask", p.ember),
        Behavior::Deny => ("deny", p.danger),
    };
    div()
        .w(px(44.))
        .flex_none()
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .text_color(color)
        .child(label)
}
