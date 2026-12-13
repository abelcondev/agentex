//! The settings view, like ZCode's: a list of sections on the left and the
//! chosen one on the right. Providers, the model of each agent, permission
//! rules, plugins, memory and appearance can be changed here; MCP servers, skills and hooks are listed,
//! with a way to open the file that defines them.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use agentex_core::{
    Config, Mode, ProviderConfig,
    config::{self, AgentModel, Appearance, Sounds},
    hooks::{Hook, Hooks},
    mcp::{Mcp, ServerConfig, ServerState},
    memory,
    model_name::{format_model_id, model_display_name},
    permissions::{self, Behavior, Permissions, Rule, Saved},
    plugins::{self, Plugins},
    skills::{self, Catalog},
    subagents::{self, Profile, Source},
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

use crate::composer::{MODE_MENU, mode_info};
use crate::icons::Lucide;
use crate::notify;
use crate::providers::{ProvidersEvent, ProvidersPage, display_name};
use crate::sidebar::folder_name;
use crate::style::{self, Palette};
use crate::update::{self, State, Updater};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    Providers,
    Agents,
    Permissions,
    Mcp,
    Plugins,
    Skills,
    Hooks,
    Memory,
    Notifications,
    Appearance,
    About,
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
                Section::Agents,
                Section::Skills,
                Section::Memory,
                Section::Mcp,
                Section::Plugins,
            ],
            Group::Code => &[Section::Permissions, Section::Hooks],
            Group::App => &[Section::Appearance, Section::Notifications, Section::About],
        }
    }
}

impl Section {
    pub fn label(self) -> &'static str {
        match self {
            Section::Providers => "Model settings",
            Section::Agents => "Agents",
            Section::Permissions => "Permissions",
            Section::Mcp => "MCP servers",
            Section::Plugins => "Plugins",
            Section::Skills => "Skills",
            Section::Hooks => "Hooks",
            Section::Memory => "Memory",
            Section::Notifications => "Notifications",
            Section::Appearance => "Appearance",
            Section::About => "About",
        }
    }

    fn icon(self) -> Icon {
        Icon::new(match self {
            Section::Providers => Lucide::Bot,
            Section::Agents => Lucide::Users,
            Section::Permissions => Lucide::Shield,
            Section::Mcp => Lucide::Server,
            Section::Plugins => Lucide::Puzzle,
            Section::Skills => Lucide::Sparkles,
            Section::Hooks => Lucide::Webhook,
            Section::Memory => Lucide::Brain,
            Section::Notifications => Lucide::Bell,
            Section::Appearance => Lucide::Palette,
            Section::About => Lucide::Info,
        })
    }

    fn description(self) -> &'static str {
        match self {
            Section::Providers => {
                "The model APIs agentex talks to, with keys kept in the macOS Keychain, and the subscriptions it runs through their own CLI."
            }
            Section::Agents => {
                "The model and reasoning effort of each agent: the main agent you talk to, and the subagents it delegates to."
            }
            Section::Permissions => {
                "How much agentex may do without asking, and the rules that allow, ask or deny tool calls."
            }
            Section::Mcp => "Model Context Protocol servers whose tools the agent can use.",
            Section::Plugins => {
                "Plugins bundle skills, commands, agents, hooks and MCP servers. Built-in ones ship with agentex and start off. Changes apply to new sessions."
            }
            Section::Skills => "Instructions the agent loads when a task calls for them.",
            Section::Hooks => "Commands that run on agent events, such as before a tool call.",
            Section::Memory => {
                "Facts the agent saves about this project and loads into every session."
            }
            Section::Notifications => {
                "Sounds for tasks that finish, fail or need your approval while you look elsewhere."
            }
            Section::Appearance => "How agentex looks.",
            Section::About => "The version you run, and updates from agentex's GitHub releases.",
        }
    }

    /// Whether its settings can be saved per project, in both the user's
    /// config file and the project's `.agentex/config.toml`.
    fn supports_scope(self) -> bool {
        matches!(self, Section::Permissions | Section::Hooks)
    }

    /// Whether its selector goes in the shared page header. Hooks has room
    /// there; Permissions puts it with the rules, after the default mode.
    fn scope_in_header(self) -> bool {
        self.supports_scope() && matches!(self, Section::Hooks)
    }
}

pub enum SettingsEvent {
    /// A provider was saved: switch to it.
    Use(ProviderConfig),
    /// The mode new sessions start in was saved.
    DefaultMode(Mode),
    /// The saved permission rules changed.
    Permissions(Permissions),
    Appearance(Appearance),
    Memory(bool),
    KeepTasksCurrent(bool),
    Sounds(Sounds),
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
    plugins: Plugins,
    skills: Catalog,
    hooks: Result<Hooks, String>,
    memory_files: Vec<String>,
    /// The config file as it is now, for the agents' models.
    config: Result<Config, String>,
    /// The subagent types of the project.
    agent_types: Vec<Profile>,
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
            plugins: plugins::discover(),
            skills: skills::discover(cwd),
            hooks: Hooks::load(cwd).map_err(|e| format!("{e:#}")),
            memory_files,
            config: Config::load().map_err(|e| format!("{e:#}")),
            agent_types: subagents::discover(cwd).profiles,
        }
    }
}

pub struct SettingsView {
    pub section: Section,
    cwd: PathBuf,
    /// The mode new sessions start in (`default_mode`).
    default_mode: Mode,
    appearance: Appearance,
    memory_on: bool,
    /// `keep_tasks_current`: main merged into idle task branches.
    keep_current_on: bool,
    sounds: Sounds,
    /// The macOS system sounds, to pick from.
    system_sounds: Vec<String>,
    mcp: Option<Arc<Mcp>>,
    /// MCP servers of the config file, shown when none is running.
    mcp_config: Vec<(String, ServerConfig)>,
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
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let appearance = config.appearance;
        let memory_on = config.memory;
        let default_mode = config.default_mode;
        let keep_current_on = config.keep_tasks_current;
        let sounds = config.sounds.clone();
        let mcp_config = config
            .mcp_servers
            .iter()
            .map(|(n, c)| (n.clone(), c.clone()))
            .collect();
        let providers = cx.new(|cx| ProvidersPage::new(rt.clone(), config, current, window, cx));
        let sub = cx.subscribe(&providers, |_, _, ev: &ProvidersEvent, cx| match ev {
            ProvidersEvent::Use(p) => cx.emit(SettingsEvent::Use(p.clone())),
        });
        let updater_sub = cx.observe(&updater, |_, _, cx| cx.notify());
        let rule_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Rule, like bash(git status:*) or read(.env)")
        });
        let cwd_for_data = cwd.clone();
        Self {
            section: Section::Providers,
            cwd,
            default_mode,
            appearance,
            memory_on,
            keep_current_on,
            sounds,
            system_sounds: notify::system_sounds(),
            mcp,
            mcp_config,
            providers,
            updater,
            rule_input,
            scope: Scope::User,
            data: Data::load(&cwd_for_data),
            message: None,
            mono: SharedString::default(),
            _subscriptions: vec![sub, updater_sub],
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
        self.section = section;
        self.message = None;
        self.reload(cx);
        cx.notify();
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

    fn set_default_mode(&mut self, mode: Mode, cx: &mut Context<Self>) {
        match Config::save_default_mode(mode) {
            Ok(()) => {
                self.default_mode = mode;
                self.message = Some(("Applies to new sessions.".into(), false));
                cx.emit(SettingsEvent::DefaultMode(mode));
            }
            Err(e) => self.message = Some((format!("{e:#}"), true)),
        }
        cx.notify();
    }

    fn set_keep_current(&mut self, on: bool, cx: &mut Context<Self>) {
        match Config::save_keep_tasks_current(on) {
            Ok(()) => {
                self.keep_current_on = on;
                self.message = None;
                cx.emit(SettingsEvent::KeepTasksCurrent(on));
            }
            Err(e) => self.message = Some((format!("{e:#}"), true)),
        }
        cx.notify();
    }

    /// Saves the model and effort of subagent type `name`.
    fn set_agent(&mut self, name: String, agent: AgentModel, cx: &mut Context<Self>) {
        self.message = Some(match Config::save_agent(&name, &agent) {
            Ok(()) => (
                format!("Saved {name}. It applies to the next agent launched."),
                false,
            ),
            Err(e) => (format!("{e:#}"), true),
        });
        self.reload(cx);
        cx.notify();
    }

    /// Makes `provider/model` the orchestrator's: the default for new
    /// sessions.
    fn set_orchestrator(&mut self, value: String, cx: &mut Context<Self>) {
        let result = self
            .data
            .config
            .as_ref()
            .map_err(|e| anyhow::anyhow!("{e}"))
            .and_then(|config| {
                let (name, model) = value.split_once('/').unwrap_or((&value, ""));
                let mut p = config
                    .providers
                    .get(name)
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("unknown provider '{name}'"))?;
                if !model.is_empty() {
                    p.model = model.to_string();
                }
                Config::save_selection(&p)
            });
        self.message = Some(match result {
            Ok(()) => (
                format!("New sessions start on {value}. The composer switches the current one."),
                false,
            ),
            Err(e) => (format!("{e:#}"), true),
        });
        self.reload(cx);
        cx.notify();
    }

    fn set_orchestrator_effort(&mut self, effort: Option<String>, cx: &mut Context<Self>) {
        let result = match &self.data.config {
            Ok(config) => Config::save_effort(&config.default, effort.as_deref()),
            Err(e) => Err(anyhow::anyhow!("{e}")),
        };
        self.message = match result {
            Ok(()) => None,
            Err(e) => Some((format!("{e:#}"), true)),
        };
        self.reload(cx);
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
            .border_color(p.border)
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
                        let selected = s == self.section;
                        h_flex()
                            .id(("settings-section", s as usize))
                            .w_full()
                            .h(px(32.))
                            .px_2()
                            .gap_2()
                            .rounded_lg()
                            .cursor_pointer()
                            .text_sm()
                            .when(selected, |d| d.bg(p.selected))
                            .when(!selected, |d| d.hover(|d| d.bg(p.hover)))
                            .child(s.icon().small().text_color(if selected {
                                p.text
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
        let modes = card(p).children(MODE_MENU.into_iter().enumerate().map(|(ix, m)| {
            let (title, text, icon) = mode_info(m);
            let selected = m == self.default_mode;
            row(("mode", ix), ix, p)
                .cursor_pointer()
                .hover(|d| d.bg(p.hover))
                .child(Icon::new(icon).small().text_color(p.muted))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(div().text_sm().child(title))
                        .child(div().text_xs().text_color(p.muted).child(text)),
                )
                .when(selected, |r| {
                    r.child(Icon::new(IconName::Check).small().text_color(p.text))
                })
                .on_click(cx.listener(move |this, _, _, cx| this.set_default_mode(m, cx)))
        }));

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
                                    Button::new(SharedString::from(format!(
                                        "remove-rule-{scope:?}-{ix}"
                                    )))
                                    .ghost()
                                    .xsmall()
                                    .icon(Lucide::Trash)
                                    .tooltip("Remove")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.remove_rule(scope, b, t.clone(), cx)
                                    })),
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
                p.warning,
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
            .child(
                v_flex()
                    .gap_2()
                    .child(subheading("Default mode", None, p))
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.faint)
                            .child("New sessions start in it. The composer's mode menu changes only its own session."),
                    )
                    .child(modes),
            )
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

    fn render_mcp(&self, p: &Palette) -> AnyElement {
        let servers: Vec<(String, ServerConfig, Option<ServerState>)> = match &self.mcp {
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
        };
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
                                Some(ServerState::Starting) => (p.warning, "starting".into()),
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
            .gap_2()
            .child(subheading("Servers", Some(user_file()), p))
            .child(list)
            .into_any_element()
    }

    fn render_plugins(&self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let plugins = &self.data.plugins;
        let (builtin, installed): (Vec<_>, Vec<_>) = plugins
            .plugins
            .iter()
            .enumerate()
            .partition(|(_, p)| p.builtin);
        let list = |items: Vec<(usize, &plugins::Plugin)>, cx: &mut Context<Self>| {
            card(p).children(items.into_iter().enumerate().map(|(row_ix, (ix, plugin))| {
                let id = plugin.id.clone();
                let on = plugin.enabled;
                row(("plugin", ix), row_ix, p)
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
                            .when(!plugin.builtin, |d| {
                                d.child(mono_line(home_relative(&plugin.root), p, &self.mono))
                            }),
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
        let installed_list: AnyElement = if installed.is_empty() {
            empty(
                "No plugins. Put a plugin folder in ~/.config/agentex/plugins/ or list it in [plugins] dirs.",
                p,
            )
            .into_any_element()
        } else {
            list(installed, cx).into_any_element()
        };
        let builtin_list = (!builtin.is_empty()).then(|| list(builtin, cx));
        v_flex()
            .gap_2()
            .children(
                plugins
                    .warnings
                    .iter()
                    .map(|w| error_text(w, p).into_any_element()),
            )
            .when_some(builtin_list, |d, l| {
                d.child(subheading("Built-in", None, p))
                    .child(l)
                    .child(div().h_2())
            })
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
                        .child(Icon::new(Lucide::Sparkles).small().text_color(p.muted))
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
                                            .text_color(if trusted { p.muted } else { p.warning })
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
                .text_color(p.warning)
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
                        .child(Icon::new(IconName::FileText).small().text_color(p.muted))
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
                                    .icon(IconName::FolderOpen)
                                    .label("Show folder")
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

    fn render_agents(&self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let config = match &self.data.config {
            Ok(c) => c.clone(),
            Err(e) => {
                return div()
                    .text_sm()
                    .text_color(p.danger)
                    .child(e.clone())
                    .into_any_element();
            }
        };
        // Every model enabled for a provider, as `provider/model`, with the
        // name to show for it and its raw id.
        let models: Vec<(String, String, String)> = config
            .providers
            .values()
            .flat_map(|p| {
                p.offered_models().into_iter().map(move |m| {
                    let label =
                        format!("{} · {}", model_display_name(p, &m), display_name(&p.name));
                    (format!("{}/{m}", p.name), label, m)
                })
            })
            .collect();
        let default = config.providers.get(&config.default).cloned();
        let provider_of = |value: Option<&str>| {
            value
                .and_then(|v| config.providers.get(v.split('/').next().unwrap_or(v)))
                .or(default.as_ref())
                .cloned()
        };
        // A `provider/model` that is not enabled anywhere (a model turned
        // off since, or a provider that is gone): its name, by the provider
        // it names or, without one, by the id alone.
        let off_list = |value: &str| -> (String, String) {
            let (name, id) = value.split_once('/').unwrap_or((&config.default, value));
            let label = config
                .providers
                .get(name)
                .map_or_else(|| format_model_id(id), |p| model_display_name(p, id));
            (format!("{label} · {}", display_name(name)), id.to_string())
        };

        // The orchestrator: the default provider, model and effort.
        let mut rows: Vec<AnyElement> = Vec::new();
        if let Some(d) = &default {
            let current = format!("{}/{}", d.name, d.model);
            // The orchestrator's own model, when it is not enabled: shown
            // checked, so what new sessions start on stays visible.
            let unlisted =
                (!models.iter().any(|(value, _, _)| *value == current)).then(|| off_list(&current));
            let label = models
                .iter()
                .find(|(value, _, _)| *value == current)
                .map_or_else(
                    || {
                        unlisted
                            .as_ref()
                            .map_or_else(|| current.clone(), |(l, _)| l.clone())
                    },
                    |(_, label, _)| label.clone(),
                );
            let options: Vec<(String, String, bool)> = models
                .iter()
                .map(|(value, label, id)| (label.clone(), id.clone(), *value == current))
                .chain(unlisted.iter().map(|(l, id)| (l.clone(), id.clone(), true)))
                .collect();
            let values: Vec<String> = models
                .iter()
                .map(|(value, _, _)| value.clone())
                .chain(unlisted.iter().map(|_| current.clone()))
                .collect();
            let model = picker(
                "agent-model-orchestrator",
                label,
                options,
                move |this: &mut Self, ix, cx| this.set_orchestrator(values[ix].clone(), cx),
                cx,
            );
            let efforts: Vec<Option<String>> = std::iter::once(None)
                .chain(d.efforts().iter().map(|e| Some(e.to_string())))
                .collect();
            let effort = picker(
                "agent-effort-orchestrator",
                effort_label(d.effort.as_deref(), "Default"),
                efforts
                    .iter()
                    .map(|e| {
                        (
                            effort_label(e.as_deref(), "Default"),
                            String::new(),
                            *e == d.effort,
                        )
                    })
                    .collect(),
                move |this: &mut Self, ix, cx| {
                    this.set_orchestrator_effort(efforts[ix].clone(), cx)
                },
                cx,
            );
            rows.push(
                agent_row(
                    "orchestrator",
                    0,
                    "Main agent",
                    "Talks with you and delegates; new sessions start on it.",
                    model,
                    effort,
                    p,
                )
                .into_any_element(),
            );
        }

        let roles = [
            (
                subagents::EXPLORE,
                "Explorer",
                "Searches the code; read-only.",
            ),
            (
                subagents::GENERAL,
                "Implementer",
                "Implements what you agree on.",
            ),
        ];
        let custom = self
            .data
            .agent_types
            .iter()
            .filter(|t| t.source != Source::BuiltIn);
        let types: Vec<(String, String, String, Option<String>)> = roles
            .iter()
            .map(|(name, title, hint)| {
                let file = self
                    .data
                    .agent_types
                    .iter()
                    .find(|t| t.name == *name)
                    .and_then(|t| t.model.clone());
                (name.to_string(), title.to_string(), hint.to_string(), file)
            })
            .chain(custom.map(|t| {
                let hint = t.description.lines().next().unwrap_or("").to_string();
                (t.name.clone(), t.name.clone(), hint, t.model.clone())
            }))
            .collect();
        // A custom agent that replaces a built-in shows once, as its role.
        let mut seen = std::collections::HashSet::new();
        for (name, title, hint, file_model) in types {
            if !seen.insert(name.clone()) {
                continue;
            }
            let ix = rows.len();
            let set = config.agents.get(&name).cloned().unwrap_or_default();
            // A model the agent is set to that is not enabled anywhere:
            // shown checked, by the name it would have, so the choice in
            // force is visible and can be changed.
            let unlisted = set
                .model
                .as_ref()
                .filter(|m| !models.iter().any(|(value, _, _)| value == *m))
                .map(|m| off_list(m));
            let label = match (&set.model, &file_model) {
                (Some(m), _) => models.iter().find(|(value, _, _)| value == m).map_or_else(
                    || {
                        unlisted
                            .as_ref()
                            .map_or_else(|| m.clone(), |(l, _)| l.clone())
                    },
                    |(_, label, _)| label.clone(),
                ),
                (None, Some(m)) => format!("{m} (agent file)"),
                (None, None) => "Inherit".to_string(),
            };
            let values: Vec<Option<String>> = std::iter::once(None)
                .chain(models.iter().map(|(value, _, _)| Some(value.clone())))
                .chain(
                    set.model
                        .iter()
                        .filter(|_| unlisted.is_some())
                        .cloned()
                        .map(Some),
                )
                .collect();
            let options: Vec<(String, String, bool)> = values
                .iter()
                .map(|v| match v {
                    None => ("Inherit".to_string(), String::new(), set.model.is_none()),
                    Some(m) => match models.iter().find(|(value, _, _)| value == m) {
                        Some((_, label, id)) => {
                            (label.clone(), id.clone(), set.model.as_ref() == Some(m))
                        }
                        None => {
                            let (label, id) = off_list(m);
                            (label, id, set.model.as_ref() == Some(m))
                        }
                    },
                })
                .collect();
            let (n, s) = (name.clone(), set.clone());
            let model = picker(
                ("agent-model", ix),
                label,
                options,
                move |this: &mut Self, i, cx| {
                    let agent = AgentModel {
                        model: values[i].clone(),
                        ..s.clone()
                    };
                    this.set_agent(n.clone(), agent, cx)
                },
                cx,
            );
            let efforts: Vec<Option<String>> = std::iter::once(None)
                .chain(
                    provider_of(set.model.as_deref().or(file_model.as_deref()))
                        .map(|p| p.efforts().iter().map(|e| Some(e.to_string())).collect())
                        .unwrap_or_else(Vec::new),
                )
                .collect();
            let (n, s) = (name.clone(), set.clone());
            let effort = picker(
                ("agent-effort", ix),
                effort_label(set.effort.as_deref(), "Inherit"),
                efforts
                    .iter()
                    .map(|e| {
                        (
                            effort_label(e.as_deref(), "Inherit"),
                            String::new(),
                            *e == set.effort,
                        )
                    })
                    .collect(),
                move |this: &mut Self, i, cx| {
                    let agent = AgentModel {
                        effort: efforts[i].clone(),
                        ..s.clone()
                    };
                    this.set_agent(n.clone(), agent, cx)
                },
                cx,
            );
            rows.push(
                agent_row(
                    SharedString::from(format!("agent-{name}")),
                    ix,
                    title,
                    hint,
                    model,
                    effort,
                    p,
                )
                .into_any_element(),
            );
        }
        let keep_on = self.keep_current_on;
        let keep_row = card(p).child(
            row("keep-current-row", 0, p)
                .child(
                    v_flex()
                        .flex_1()
                        .child(div().text_sm().child("Keep tasks current with main"))
                        .child(div().text_xs().text_color(p.muted).child(
                            "When origin's main moves, merge it into each idle task branch (pushed when it has an open pull request). A conflict is undone and goes to the task's agent.",
                        )),
                )
                .child(
                    Switch::new("keep-current-switch")
                        .checked(keep_on)
                        .small()
                        .on_click(cx.listener(|this, on: &bool, _, cx| {
                            this.set_keep_current(*on, cx)
                        })),
                ),
        );
        v_flex()
            .gap_2()
            .child(card(p).children(rows))
            .child(div().text_xs().text_color(p.muted).child(
                "Inherit runs a subagent on its agent file's model, else on the session's. Saved in [agents] of ~/.config/agentex/config.toml; a change applies to the next agent launched.",
            ))
            .child(div().pt_4().child(keep_row))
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
                "A permission, question or plan waits for you.",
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
                                Button::new(("sound-preview", ix))
                                    .ghost()
                                    .xsmall()
                                    .icon(Lucide::Volume2)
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
                            .rounded_lg()
                            .bg(p.raised)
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
                                    .rounded_md()
                                    .cursor_pointer()
                                    .text_sm()
                                    .text_color(if selected { p.text } else { p.muted })
                                    .when(selected, |d| {
                                        d.bg(p.panel).border_1().border_color(p.border)
                                    })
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
        card(p).child(version).child(auto_row).into_any_element()
    }
}

impl Render for SettingsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = style::palette(cx);
        self.mono = cx.theme().mono_font_family.clone();
        let section = self.section;
        let body = match section {
            Section::Providers => self.providers.clone().into_any_element(),
            Section::Agents => self.render_agents(&p, cx),
            Section::Permissions => self.render_permissions(&p, cx),
            Section::Mcp => self.render_mcp(&p),
            Section::Plugins => self.render_plugins(&p, cx),
            Section::Skills => self.render_skills(&p),
            Section::Hooks => self.render_hooks(&p, cx),
            Section::Memory => self.render_memory(&p, cx),
            Section::Notifications => self.render_notifications(&p, cx),
            Section::Appearance => self.render_appearance(&p, cx),
            Section::About => self.render_about(&p, cx),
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

/// An effort for a picker: `fallback` when unset.
fn effort_label(effort: Option<&str>, fallback: &str) -> String {
    match effort {
        Some(e) => {
            let mut c = e.chars();
            c.next()
                .map(|f| f.to_uppercase().chain(c).collect())
                .unwrap_or_default()
        }
        None => fallback.to_string(),
    }
}

/// A dropdown of `options` (`title`, `detail`, `checked`): the detail (the
/// raw model id, say) shows under the title when there is one; `on_pick`
/// gets the index.
fn picker(
    id: impl Into<ElementId>,
    label: String,
    options: Vec<(String, String, bool)>,
    on_pick: impl Fn(&mut SettingsView, usize, &mut Context<SettingsView>) + 'static,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let this = cx.entity().downgrade();
    let on_pick = std::rc::Rc::new(on_pick);
    Button::new(id)
        .outline()
        .small()
        .w_full()
        .label(label)
        .dropdown_caret(true)
        .dropdown_menu(move |menu, _, cx| {
            let faint = style::palette(cx).faint;
            let mut menu = menu.min_w(px(220.)).max_h(px(360.)).scrollable(true);
            for (ix, (title, detail, checked)) in options.iter().enumerate() {
                let this = this.clone();
                let on_pick = on_pick.clone();
                let (title, detail) = (title.clone(), detail.clone());
                menu = menu.item(
                    PopupMenuItem::element(move |_, _| {
                        v_flex()
                            .w_full()
                            .py_0p5()
                            .child(div().text_sm().truncate().child(title.clone()))
                            .when(!detail.is_empty(), |d| {
                                d.child(
                                    div()
                                        .text_xs()
                                        .text_color(faint)
                                        .truncate()
                                        .child(detail.clone()),
                                )
                            })
                    })
                    .checked(*checked)
                    .on_click(move |_, _, cx| {
                        let _ = this.update(cx, |this, cx| on_pick(this, ix, cx));
                    }),
                );
            }
            menu
        })
        .into_any_element()
}

/// A row of the Agents section: the agent, then its model and effort.
fn agent_row(
    id: impl Into<ElementId>,
    ix: usize,
    title: impl Into<SharedString>,
    hint: impl Into<SharedString>,
    model: AnyElement,
    effort: AnyElement,
    p: &Palette,
) -> Stateful<Div> {
    row(id, ix, p)
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(div().text_sm().child(title.into()))
                .child(
                    div()
                        .text_xs()
                        .text_color(p.muted)
                        .truncate()
                        .child(hint.into()),
                ),
        )
        .child(div().w(px(240.)).child(model))
        .child(div().w(px(104.)).child(effort))
}

fn card(p: &Palette) -> Div {
    v_flex()
        .w_full()
        .rounded(px(12.))
        .border_1()
        .border_color(p.border)
        .overflow_hidden()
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
        .when(ix > 0, |d| d.border_t_1().border_color(p.border))
}

/// A list's title, with a button that opens the file it is saved in.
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
                .icon(IconName::ExternalLink)
                .label(label)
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
        .rounded(px(12.))
        .border_1()
        .border_color(p.border)
        .text_sm()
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
        Behavior::Ask => ("ask", p.warning),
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
