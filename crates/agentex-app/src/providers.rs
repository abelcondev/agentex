//! Settings › Models, laid out like ZCode's Model settings: the providers on
//! the left, the chosen one on the right with its connection, key or
//! subscription and its models. Saved to `~/.config/agentex/config.toml`,
//! keys to the Keychain.

use agentex_core::{
    Config, ProviderConfig, antigravity, claude_code, codex,
    config::{self, ApiKind, ModelEntry, keychain},
    model_name::model_display_name,
    provider,
};
use gpui_kit::component::{
    ActiveTheme, Disableable, Icon, IconName, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, InputState},
    switch::Switch,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;

use crate::icons::Lucide;
use crate::style::{self, IconSize, Palette};

pub enum ProvidersEvent {
    /// The provider was saved and became the default: switch to it.
    Use(Box<ProviderConfig>),
    /// Whether an engine is signed in was checked.
    Checked { api: ApiKind, signed_in: bool },
}

enum Models {
    Idle,
    Loading,
    Loaded,
    Failed(String),
}

/// A model the form knows about: one the provider lists (or that was added
/// by hand), and whether the user enables it for agentex.
#[derive(Clone)]
struct FormModel {
    id: String,
    /// The name the user set.
    name: Option<String>,
    /// The name the provider listed it under.
    listed: Option<String>,
    enabled: bool,
}

/// A subscription engine's install and login status, as Settings shows it,
/// whichever engine it is.
#[derive(Clone, Debug, Default)]
struct EngineStatus {
    installed: bool,
    logged_in: bool,
    /// One line for the user.
    summary: String,
    /// How much of the account's limits is used, one line each.
    limits: Vec<String>,
}

impl From<claude_code::Status> for EngineStatus {
    fn from(s: claude_code::Status) -> Self {
        Self {
            installed: s.version.is_some(),
            logged_in: s.logged_in,
            summary: s.summary(),
            limits: Vec::new(),
        }
    }
}

impl From<antigravity::Status> for EngineStatus {
    fn from(s: antigravity::Status) -> Self {
        Self {
            installed: s.version.is_some(),
            logged_in: s.logged_in,
            summary: s.summary(),
            limits: s.limits.iter().map(|w| w.summary()).collect(),
        }
    }
}

impl From<codex::Status> for EngineStatus {
    fn from(s: codex::Status) -> Self {
        Self {
            installed: s.version.is_some(),
            logged_in: s.logged_in,
            summary: s.summary(),
            limits: Vec::new(),
        }
    }
}

/// The engines Settings checks, in the order of the list.
const ENGINES: [ApiKind; 3] = [ApiKind::ClaudeCode, ApiKind::Antigravity, ApiKind::Codex];

/// An engine's executable when the config names none.
fn default_program(api: ApiKind) -> &'static str {
    match api {
        ApiKind::Antigravity => "agy",
        ApiKind::Codex => "codex",
        _ => "claude",
    }
}

/// What the right-hand pane shows.
#[derive(Clone, Copy, PartialEq)]
enum Pane {
    Provider,
    Add,
}

pub struct ProvidersPage {
    rt: tokio::runtime::Handle,
    config: Config,
    /// The session's provider; it falls back to the default when removed.
    current: String,
    /// Provider whose settings fill the form; `None` for a new one.
    editing: Option<String>,
    pane: Pane,
    /// The edited provider as loaded, so fields the form does not show
    /// (limits, Anthropic extras, key sources) survive a save.
    base: ProviderConfig,
    api: ApiKind,
    name: Entity<InputState>,
    base_url: Entity<InputState>,
    key: Entity<InputState>,
    /// The models to offer, enabled ones included.
    models: Vec<FormModel>,
    /// The model new chats start on; one of `models`.
    default_model: String,
    /// The "Add model" field, open when `Some`.
    custom_model: Option<Entity<InputState>>,
    /// The model whose name is being edited: its id and the field.
    renaming: Option<(String, Entity<InputState>)>,
    /// Narrows a long model list by id or name.
    model_filter: Entity<InputState>,
    models_state: Models,
    /// Bumped on every fetch so a slow, outdated answer is ignored.
    fetch_gen: u64,
    /// The engines' install and login status (Claude Code, Antigravity,
    /// Codex, as in [`ENGINES`]); `None` while checking.
    engine_status: [Option<EngineStatus>; 3],
    status_gen: [u64; 3],
    message: Option<(String, bool)>,
}

impl EventEmitter<ProvidersEvent> for ProvidersPage {}

/// Lists longer than this get a filter field.
const FILTER_FROM: usize = 8;

/// How a provider is shown: built-ins by their brand name.
pub(crate) fn display_name(name: &str) -> String {
    match name {
        "deepseek" => "DeepSeek".into(),
        "claude-code" => "Claude Code".into(),
        "antigravity" => "Antigravity".into(),
        "codex" => "Codex".into(),
        _ => name.into(),
    }
}

/// Where to get a key for a provider, when we know.
fn key_url(base_url: &str) -> Option<&'static str> {
    base_url
        .contains("api.deepseek.com")
        .then_some("https://platform.deepseek.com/api_keys")
}

impl ProvidersPage {
    pub fn new(
        rt: tokio::runtime::Handle,
        config: Config,
        current: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = |placeholder: &str, window: &mut Window, cx: &mut Context<Self>| {
            let placeholder = placeholder.to_string();
            cx.new(|cx| InputState::new(window, cx).placeholder(placeholder))
        };
        let name = input("my-provider", window, cx);
        let base_url = input("https://api.example.com/v1", window, cx);
        let key = cx.new(|cx| InputState::new(window, cx).masked(true));
        let model_filter = input("Filter models", window, cx);
        cx.observe(&model_filter, |_, _, cx| cx.notify()).detach();
        let base = config
            .providers
            .get(&current)
            .cloned()
            .unwrap_or_else(|| ProviderConfig::new("", ApiKind::Openai, "", ""));
        let mut this = Self {
            rt,
            config,
            current: current.clone(),
            editing: None,
            pane: Pane::Provider,
            api: base.api,
            base,
            name,
            base_url,
            key,
            models: Vec::new(),
            default_model: String::new(),
            custom_model: None,
            renaming: None,
            model_filter,
            models_state: Models::Idle,
            fetch_gen: 0,
            engine_status: [None, None, None],
            status_gen: [0, 0, 0],
            message: None,
        };
        this.load(Some(current), window, cx);
        // The list shows whether each engine is signed in, whatever is open
        // (the open one was checked by `load`).
        for api in ENGINES {
            if this.api != api {
                this.check_engine(api, window, cx);
            }
        }
        this
    }

    /// Fills the form with a provider's settings, or empties it for a new
    /// one of the given API format.
    fn load(&mut self, name: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        self.load_as(name, ApiKind::Openai, window, cx);
    }

    fn load_as(
        &mut self,
        name: Option<String>,
        api: ApiKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let p = name
            .as_ref()
            .and_then(|n| self.config.providers.get(n).cloned())
            .unwrap_or_else(|| ProviderConfig::new("", api, "", ""));
        self.editing = name.filter(|n| self.config.providers.contains_key(n));
        self.pane = Pane::Provider;
        self.api = p.api;
        let set = |state: &Entity<InputState>,
                   value: String,
                   window: &mut Window,
                   cx: &mut Context<Self>| {
            state.update(cx, |s, cx| s.set_value(value, window, cx));
        };
        set(&self.name, p.name.clone(), window, cx);
        set(&self.base_url, p.base_url.clone(), window, cx);
        set(&self.key, String::new(), window, cx);
        set(&self.model_filter, String::new(), window, cx);
        let hint = if p.keychain {
            "Saved in the Keychain (type to replace)"
        } else {
            "Enter API key"
        };
        self.key
            .update(cx, |s, cx| s.set_placeholder(hint, window, cx));
        self.models = p
            .enabled_models()
            .into_iter()
            .map(|m| FormModel {
                id: m.id,
                name: m.name,
                listed: None,
                enabled: true,
            })
            .collect();
        self.default_model = p.model.clone();
        self.base = p;
        self.message = None;
        self.custom_model = None;
        self.renaming = None;
        self.models_state = Models::Idle;
        self.fetch_gen += 1;
        if self.api.is_engine() {
            self.check_status(window, cx);
        }
        cx.notify();
    }

    /// Takes a freshly loaded config (after the orchestrator changed in
    /// Settings › Agents, say), so the list shows what is in use now.
    pub fn set_config(&mut self, config: Config, cx: &mut Context<Self>) {
        self.config = config;
        cx.notify();
    }

    fn set_api(&mut self, kind: ApiKind, cx: &mut Context<Self>) {
        self.api = kind;
        cx.notify();
    }

    /// An engine's executable: the form's while it is open, else the
    /// configured one.
    fn engine_program(&self, api: ApiKind, cx: &App) -> String {
        if self.api == api {
            return self.base_url.read(cx).value().to_string();
        }
        self.config
            .providers
            .values()
            .find(|p| p.api == api)
            .map_or_else(|| default_program(api).into(), |p| p.base_url.clone())
    }

    /// The status of engine `api`; `None` while checking.
    fn status_of(&self, api: ApiKind) -> Option<&EngineStatus> {
        let ix = ENGINES.iter().position(|e| *e == api)?;
        self.engine_status[ix].as_ref()
    }

    /// Checks the open engine again, or every engine when none is open.
    fn check_status(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.api.is_engine() {
            self.check_engine(self.api, window, cx);
        } else {
            for api in ENGINES {
                self.check_engine(api, window, cx);
            }
        }
    }

    /// Asks engine `api`'s CLI whether it is installed and signed in.
    fn check_engine(&mut self, api: ApiKind, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = ENGINES.iter().position(|e| *e == api) else {
            return;
        };
        self.status_gen[ix] += 1;
        let generation = self.status_gen[ix];
        self.engine_status[ix] = None;
        let base_url = self.engine_program(api, cx);
        let job = self.rt.spawn(async move {
            match api {
                ApiKind::Antigravity => EngineStatus::from(antigravity::status(&base_url).await),
                ApiKind::Codex => EngineStatus::from(codex::status(&base_url).await),
                _ => EngineStatus::from(claude_code::status(&base_url).await),
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let status = job.await.unwrap_or_default();
            let _ = this.update(cx, |this, cx| {
                if this.status_gen[ix] == generation {
                    cx.emit(ProvidersEvent::Checked {
                        api,
                        signed_in: status.logged_in,
                    });
                    this.engine_status[ix] = Some(status);
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// Runs the open engine's own sign-in or sign-out (`claude auth login`,
    /// `agy login`) in a Terminal window: the CLI's own, interactive
    /// sign-in; agentex never sees the credentials.
    fn run_auth(&mut self, action: &str, cx: &mut Context<Self>) {
        let base_url = self.engine_program(self.api, cx);
        let command = match self.api {
            ApiKind::Antigravity => {
                format!("{} {action}", shell_quote(antigravity::program(&base_url)))
            }
            ApiKind::Codex => {
                format!("{} {action}", shell_quote(codex::program(&base_url)))
            }
            _ => format!(
                "{} auth {action}",
                shell_quote(claude_code::program(&base_url))
            ),
        };
        let script = format!(
            "tell application \"Terminal\"\nactivate\ndo script \"{}\"\nend tell",
            command.replace('\\', "\\\\").replace('"', "\\\"")
        );
        let result = std::process::Command::new("osascript")
            .args(["-e", &script])
            .status();
        self.message = Some(match result {
            Ok(s) if s.success() => (
                format!("Opened Terminal with `{command}`; press refresh when it is done."),
                false,
            ),
            _ => (
                format!("Could not open Terminal; run `{command}` yourself."),
                true,
            ),
        });
        cx.notify();
    }

    /// The provider as the form describes it. A typed key is kept in memory only.
    fn form_provider(&self, cx: &App) -> ProviderConfig {
        let text = |s: &Entity<InputState>| s.read(cx).value().trim().to_string();
        let mut p = self.base.clone();
        p.name = text(&self.name);
        p.api = self.api;
        p.base_url = text(&self.base_url);
        p.model = self.default_model.clone();
        p.models = self
            .models
            .iter()
            .filter(|m| m.enabled)
            .map(|m| ModelEntry::named(&m.id, self.saved_name(m)))
            .collect();
        let key = text(&self.key);
        p.api_key = (!key.is_empty()).then_some(key);
        p
    }

    fn fetch_models(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let p = self.form_provider(cx);
        if p.base_url.is_empty() && !p.api.is_engine() {
            self.models_state = Models::Failed("set a base URL first".into());
            cx.notify();
            return;
        }
        if !p.has_key_source() {
            self.models_state = Models::Failed("add an API key to list the models".into());
            cx.notify();
            return;
        }
        self.fetch_gen += 1;
        let generation = self.fetch_gen;
        self.models_state = Models::Loading;
        let job = self
            .rt
            .spawn(async move { provider::list_models(&p).await });
        cx.spawn_in(window, async move |this, cx| {
            let result = job.await.map_err(anyhow::Error::from).and_then(|r| r);
            let _ = this.update(cx, |this, cx| {
                if this.fetch_gen != generation {
                    return;
                }
                this.models_state = match result {
                    Ok(listed) if !listed.is_empty() => {
                        this.merge_models(listed);
                        Models::Loaded
                    }
                    Ok(_) => Models::Failed("the provider listed no models".into()),
                    Err(e) => Models::Failed(format!("{e:#}")),
                };
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Adds what the provider lists to the form's models: the ones already
    /// known keep their place, their names and whether they are enabled; a
    /// new one comes last, disabled, with the name the provider gave it.
    fn merge_models(&mut self, listed: Vec<ModelEntry>) {
        for m in listed {
            if let Some(known) = self.models.iter_mut().find(|k| k.id == m.id) {
                if known.listed.is_none() {
                    known.listed = m.name;
                }
            } else {
                self.models.push(FormModel {
                    id: m.id,
                    name: None,
                    listed: m.name,
                    enabled: false,
                });
            }
        }
    }

    /// The name to keep for a model: the user's, and for an API the one the
    /// provider listed it under. An engine's listed names are not kept: they
    /// would freeze and outrank the names Claude Code itself gives.
    fn saved_name<'a>(&self, m: &'a FormModel) -> Option<&'a str> {
        if self.api.is_engine() {
            m.name.as_deref()
        } else {
            m.name.as_deref().or(m.listed.as_deref())
        }
    }

    /// Re-checks what the open provider offers: its models, and the login
    /// for a subscription.
    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.fetch_models(window, cx);
        self.check_status(window, cx);
    }

    /// Enables or disables a model for agentex; the default moves to the
    /// first enabled model when it was the one turned off.
    fn toggle_model(&mut self, id: &str, on: bool, cx: &mut Context<Self>) {
        if let Some(m) = self.models.iter_mut().find(|m| m.id == id) {
            m.enabled = on;
        }
        self.ensure_default();
        cx.notify();
    }

    /// Keeps the default on an enabled model: the first one, when it is
    /// not (or none is enabled, when it is empty).
    fn ensure_default(&mut self) {
        let enabled = |m: &FormModel| m.enabled;
        if !self
            .models
            .iter()
            .any(|m| enabled(m) && m.id == self.default_model)
        {
            self.default_model = self
                .models
                .iter()
                .find(|m| enabled(m))
                .map_or_else(String::new, |m| m.id.clone());
        }
    }

    /// Makes a model the one new chats start on, and enables it.
    fn pick_model(&mut self, id: String, cx: &mut Context<Self>) {
        if let Some(m) = self.models.iter_mut().find(|m| m.id == id) {
            m.enabled = true;
        }
        self.default_model = id;
        cx.notify();
    }

    fn open_custom_model(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state = cx.new(|cx| InputState::new(window, cx).placeholder("model id"));
        state.update(cx, |s, cx| s.focus(window, cx));
        self.custom_model = Some(state);
        cx.notify();
    }

    /// Adds a model by hand and enables it; it becomes the default when
    /// there is none.
    fn add_custom_model(&mut self, cx: &mut Context<Self>) {
        let Some(state) = self.custom_model.take() else {
            return;
        };
        let id = state.read(cx).value().trim().to_string();
        if !id.is_empty() {
            self.merge_models(vec![ModelEntry::new(&id)]);
            if let Some(m) = self.models.iter_mut().find(|m| m.id == id) {
                m.enabled = true;
            }
            self.ensure_default();
        }
        cx.notify();
    }

    /// Opens the field that renames a model.
    fn open_rename(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let current = self
            .models
            .iter()
            .find(|m| m.id == id)
            .and_then(|m| self.saved_name(m))
            .unwrap_or_default()
            .to_string();
        let state = cx.new(|cx| InputState::new(window, cx).placeholder("display name"));
        state.update(cx, |s, cx| s.set_value(current, window, cx));
        state.update(cx, |s, cx| s.focus(window, cx));
        self.renaming = Some((id, state));
        cx.notify();
    }

    /// Keeps the name typed for a model; an empty one shows the id again.
    fn finish_rename(&mut self, cx: &mut Context<Self>) {
        let Some((id, state)) = self.renaming.take() else {
            return;
        };
        let name = state.read(cx).value().trim().to_string();
        if let Some(m) = self.models.iter_mut().find(|m| m.id == id) {
            m.name = (!name.is_empty()).then_some(name);
        }
        cx.notify();
    }

    /// Saves the form to the config file (and the key to the Keychain).
    /// The orchestrator (the config's `default`) is left alone; only when
    /// there is none does the saved provider become it and the session
    /// switch to it.
    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // A name still being typed counts.
        self.finish_rename(cx);
        let mut p = self.form_provider(cx);
        let make_default = !self.config.has_default();
        let result = (|| -> anyhow::Result<()> {
            if p.name.is_empty() {
                anyhow::bail!("the provider needs a name");
            }
            if p.models.is_empty() {
                anyhow::bail!("enable at least one model");
            }
            if let Some(key) = p.api_key.take() {
                keychain::set(&p.name, &key)?;
                p.keychain = true;
            } else if p.keychain && p.name != self.base.name {
                // Saved under a new name: the Keychain has the key under the
                // old one only, so copy it.
                match keychain::get(&self.base.name)? {
                    Some(key) => keychain::set(&p.name, &key)?,
                    None => p.keychain = false,
                }
            }
            Config::save_provider(&p, make_default)?;
            self.config = Config::load()?;
            Ok(())
        })();
        if let Err(e) = result {
            self.message = Some((format!("{e:#}"), true));
            cx.notify();
            return;
        }
        let saved = self.config.providers.get(&p.name).cloned().unwrap_or(p);
        self.load(Some(saved.name.clone()), window, cx);
        if make_default {
            // No provider was the default: the session has none to run on.
            self.current = saved.name.clone();
            self.message = Some((
                format!(
                    "Saved; new chats use {} · {}",
                    display_name(&saved.name),
                    saved.model
                ),
                false,
            ));
            cx.emit(ProvidersEvent::Use(Box::new(saved)));
        } else {
            self.message = Some((
                format!(
                    "Saved {}. The main agent stays on {}; change it in Settings › Agents.",
                    display_name(&saved.name),
                    display_name(&self.config.default)
                ),
                false,
            ));
        }
        cx.notify();
    }

    /// Removes the edited provider from the config file and the Keychain.
    fn remove(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(name) = self.editing.clone() else {
            return;
        };
        let result = Config::remove_provider(&name).and_then(|()| Config::load());
        match result {
            Ok(c) => {
                self.config = c;
                let still_there = self.config.providers.contains_key(&name);
                let open = if still_there {
                    name.clone()
                } else {
                    self.config.default.clone()
                };
                self.load(Some(open), window, cx);
                let what = if still_there {
                    "reset to its built-in settings"
                } else {
                    "removed"
                };
                self.message = Some((format!("{} {what}", display_name(&name)), false));
                if name == self.current
                    && let Some(p) = self.config.providers.get(&self.config.default).cloned()
                {
                    // The removed provider was in use: fall back to the default.
                    let p = if still_there {
                        self.config.providers[&name].clone()
                    } else {
                        p
                    };
                    self.current = p.name.clone();
                    cx.emit(ProvidersEvent::Use(Box::new(p)));
                }
            }
            Err(e) => self.message = Some((format!("{e:#}"), true)),
        }
        cx.notify();
    }

    /// Green when the provider can be used, ember when it needs a key or a
    /// sign-in, grey while that is unknown.
    fn status_color(&self, p: &ProviderConfig, pal: &Palette) -> Hsla {
        if p.is_subscription() {
            match self.status_of(p.api) {
                None => pal.faint,
                Some(s) if s.logged_in => pal.success,
                Some(_) => pal.ember,
            }
        } else if p.has_key_source() {
            pal.success
        } else {
            pal.ember
        }
    }

    fn render_list(&self, pal: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let (built_in, custom): (Vec<_>, Vec<_>) = self
            .config
            .providers
            .values()
            .enumerate()
            .partition(|(_, p)| config::is_preset(&p.name));
        let heading = |text: &'static str| {
            div()
                .px_2()
                .pt_2()
                .pb_1()
                .text_xs()
                .text_color(pal.faint)
                .child(text)
        };
        let rows = |list: Vec<(usize, &ProviderConfig)>, cx: &mut Context<Self>| {
            list.into_iter()
                .map(|(ix, p)| self.render_row(ix, p, pal, cx))
                .collect::<Vec<_>>()
        };
        let built_in = rows(built_in, cx);
        let custom = rows(custom, cx);
        v_flex()
            .w(px(210.))
            .flex_none()
            .p_2()
            .gap_0p5()
            .border_r_1()
            .border_color(pal.hairline)
            .child(heading("Providers"))
            .children(built_in)
            .when(!custom.is_empty(), |d| {
                d.child(div().h_2())
                    .child(heading("Custom providers"))
                    .children(custom)
            })
            .into_any_element()
    }

    fn render_row(
        &self,
        ix: usize,
        p: &ProviderConfig,
        pal: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let name = p.name.clone();
        let selected = self.pane == Pane::Provider && self.editing.as_deref() == Some(&p.name);
        h_flex()
            .id(("provider", ix))
            .gap_2()
            .px_2()
            .py_1p5()
            .rounded_md()
            .border_1()
            .border_color(if selected {
                pal.hairline_strong
            } else {
                transparent_black()
            })
            .cursor_pointer()
            .when(selected, |d| d.bg(pal.selected))
            .when(!selected, |d| d.hover(|d| d.bg(pal.hover)))
            .child(badge(&p.name, pal))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_sm()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(display_name(&p.name)),
                    )
                    .when(p.name == self.config.default, |d| {
                        d.child(div().text_xs().text_color(pal.faint).child("In use"))
                    }),
            )
            .child(
                div()
                    .size(px(7.))
                    .flex_none()
                    .rounded_full()
                    .bg(self.status_color(p, pal)),
            )
            .on_click(
                cx.listener(move |this, _, window, cx| this.load(Some(name.clone()), window, cx)),
            )
            .into_any_element()
    }

    fn render_add(&self, pal: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let card = |id: &'static str,
                    api: ApiKind,
                    label: &'static str,
                    detail: &'static str,
                    cx: &mut Context<Self>| {
            h_flex()
                .id(id)
                .gap_3()
                .p_3()
                .rounded(style::RADIUS_LG)
                .bg(pal.raised)
                .shadow(pal.raised_shadow())
                .cursor_pointer()
                .hover(|d| d.border_color(pal.hairline_strong))
                .child(plus_badge(pal))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(div().text_sm().child(label))
                        .child(div().text_xs().text_color(pal.muted).child(detail)),
                )
                .child(
                    Icon::new(IconName::ChevronRight)
                        .small()
                        .text_color(pal.faint),
                )
                .on_click(
                    cx.listener(move |this, _, window, cx| this.load_as(None, api, window, cx)),
                )
        };
        let custom = [
            card(
                "add-openai",
                ApiKind::Openai,
                "OpenAI-compatible API",
                "Requests go to {base URL}/chat/completions",
                cx,
            ),
            card(
                "add-anthropic",
                ApiKind::Anthropic,
                "Anthropic-compatible API",
                "Requests go to {base URL}/v1/messages",
                cx,
            ),
        ];
        v_flex()
            .gap_4()
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("add-back")
                            .ghost()
                            .small()
                            .icon(IconName::ArrowLeft)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.pane = Pane::Provider;
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .text_base()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Add provider"),
                    ),
            )
            .child(
                div().text_sm().text_color(pal.muted).child(
                    "Create a custom provider for any API that speaks one of these formats.",
                ),
            )
            .child(v_flex().gap_3().children(custom))
            .into_any_element()
    }

    fn render_detail(&self, pal: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let subscription = self.api.is_engine();
        let built_in = self.editing.as_deref().is_some_and(config::is_preset);
        let removable = self
            .editing
            .as_ref()
            .is_some_and(|n| self.config.in_file.contains(n));
        let remove_label = if built_in {
            "Reset to built-in"
        } else {
            "Delete"
        };
        let title = match &self.editing {
            Some(n) => display_name(n),
            None => "New provider".into(),
        };
        let label = |text: &'static str| div().text_sm().text_color(pal.muted).child(text);
        let field = |label_el: AnyElement, control: AnyElement, hint: Option<String>| {
            v_flex()
                .w_full()
                .gap_1p5()
                .child(label_el)
                .child(control)
                .children(hint.map(|h| div().text_xs().text_color(pal.faint).child(h)))
        };

        let header = h_flex()
            .gap_2()
            .child(match self.editing.as_deref() {
                Some(n) => badge(n, pal),
                None => plus_badge(pal),
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_base()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title),
            )
            .when(
                self.editing.as_deref() == Some(self.config.default.as_str()),
                |d| d.child(chip("In use", pal)),
            )
            .when(removable, |d| {
                d.child(
                    Button::new("remove-provider")
                        .ghost()
                        .small()
                        .icon(Lucide::Trash)
                        .tooltip(remove_label)
                        .on_click(cx.listener(|this, _, window, cx| this.remove(window, cx))),
                )
            });

        let mut body = v_flex().gap_5().child(header);
        if subscription {
            body = body.child(self.render_account(pal, cx));
        } else {
            if !built_in {
                body = body.child(field(
                    label("Name").into_any_element(),
                    Input::new(&self.name).into_any_element(),
                    self.editing.as_ref().map(|n| {
                        format!("Saving under a name other than '{n}' adds a new provider.")
                    }),
                ));
            }
            body = body.child(field(
                label("Base URL").into_any_element(),
                Input::new(&self.base_url).into_any_element(),
                None,
            ));
            if !built_in {
                let format_button = |id: &'static str, text: &'static str, kind: ApiKind| {
                    let b = Button::new(id).small().label(text);
                    let b = if self.api == kind {
                        b.primary()
                    } else {
                        b.outline()
                    };
                    b.on_click(cx.listener(move |this, _, _, cx| this.set_api(kind, cx)))
                };
                body = body.child(field(
                    label("API format").into_any_element(),
                    h_flex()
                        .flex_wrap()
                        .gap_2()
                        .child(format_button(
                            "api-openai",
                            "OpenAI (/chat/completions)",
                            ApiKind::Openai,
                        ))
                        .child(format_button(
                            "api-anthropic",
                            "Anthropic (/v1/messages)",
                            ApiKind::Anthropic,
                        ))
                        .into_any_element(),
                    None,
                ));
            }
            let get_key = key_url(&self.base_url.read(cx).value()).map(|url| {
                div()
                    .id("get-api-key")
                    .text_sm()
                    .text_color(pal.ink)
                    .cursor_pointer()
                    .hover(|d| d.underline())
                    .child("Get API key")
                    .on_click(move |_, _, cx| cx.open_url(url))
            });
            let env_hint = (!self.base.api_key_env.is_empty()).then(|| {
                format!(
                    "Kept in the macOS Keychain. Also read from ${}.",
                    self.base.api_key_env.join(", $")
                )
            });
            body = body.child(field(
                h_flex()
                    .child(label("API key"))
                    .child(div().flex_1())
                    .children(get_key)
                    .into_any_element(),
                Input::new(&self.key).mask_toggle().into_any_element(),
                Some(env_hint.unwrap_or_else(|| "Kept in the macOS Keychain.".into())),
            ));
        }
        body = body.child(self.render_models(pal, cx));
        if subscription {
            body = body.child(field(
                label("Executable").into_any_element(),
                Input::new(&self.base_url).into_any_element(),
                Some(format!(
                    "The `{}` CLI that runs the sessions, found in your PATH.",
                    default_program(self.api)
                )),
            ));
        }
        body = body.child(
            h_flex()
                .gap_3()
                .child(
                    Button::new("save-provider")
                        .primary()
                        .label("Save")
                        .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
                )
                .children(self.message.as_ref().map(|(m, err)| {
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_sm()
                        .text_color(if *err { pal.danger } else { pal.success })
                        .child(m.clone())
                })),
        );
        body.into_any_element()
    }

    /// The name to show for a model of the form: the one set or fetched
    /// here, else what the core makes of the id.
    fn model_name(&self, m: &FormModel) -> String {
        let mut p = self.base.clone();
        p.api = self.api;
        p.models = self
            .saved_name(m)
            .map(|n| vec![ModelEntry::named(&m.id, Some(n))])
            .unwrap_or_default();
        model_display_name(&p, &m.id)
    }

    /// The models agentex offers for this provider: every model the
    /// provider lists (or that was added by hand) with a switch to include
    /// it, the default one marked, and its name editable.
    fn render_models(&self, pal: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let status = match &self.models_state {
            Models::Loading => Some("Loading models…".to_string()),
            Models::Failed(e) => Some(format!(
                "Could not list the models: {}",
                e.lines()
                    .next()
                    .unwrap_or("")
                    .chars()
                    .take(160)
                    .collect::<String>()
            )),
            _ => None,
        };
        let mono = cx.theme().mono_font_family.clone();
        // A filter only once the list is long; the list itself grows with
        // the page, since a scroll area nested in the scrolling page fights
        // it for the wheel.
        let filterable = self.models.len() > FILTER_FROM;
        let query = if filterable {
            self.model_filter.read(cx).value().trim().to_lowercase()
        } else {
            String::new()
        };
        let rows: Vec<AnyElement> = self
            .models
            .iter()
            .enumerate()
            .filter(|(_, m)| {
                query.is_empty()
                    || m.id.to_lowercase().contains(&query)
                    || self.model_name(m).to_lowercase().contains(&query)
            })
            .enumerate()
            .map(|(shown, (ix, m))| {
                let id = m.id.clone();
                let is_default = m.enabled && m.id == self.default_model;
                let renaming = self
                    .renaming
                    .as_ref()
                    .filter(|(renamed, _)| *renamed == m.id)
                    .map(|(_, state)| state.clone());
                let name = if renaming.is_some() {
                    String::new()
                } else {
                    self.model_name(m)
                };
                let pick = id.clone();
                let rename = id.clone();
                let toggle = id.clone();
                h_flex()
                    .id(("model", ix))
                    .gap_2()
                    .px_3()
                    .py_2()
                    .when(shown > 0, |d| d.border_t_1().border_color(pal.hairline))
                    .hover(|d| d.bg(pal.hover))
                    .child(
                        Switch::new(("model-switch", ix))
                            .checked(m.enabled)
                            .small()
                            .on_click(cx.listener(move |this, on: &bool, _, cx| {
                                this.toggle_model(&toggle, *on, cx)
                            })),
                    )
                    .child(match &renaming {
                        Some(state) => div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(state).small())
                            .into_any_element(),
                        // Only the name is clickable: the switch and the
                        // buttons beside it handle their own clicks.
                        None => {
                            v_flex()
                                .id(("model-name", ix))
                                .flex_1()
                                .min_w_0()
                                .cursor_pointer()
                                .hover(|d| d.underline())
                                .child(
                                    div()
                                        .text_sm()
                                        .overflow_hidden()
                                        .text_ellipsis()
                                        .whitespace_nowrap()
                                        .child(name),
                                )
                                .child(
                                    div()
                                        .font_family(mono.clone())
                                        .text_xs()
                                        .text_color(pal.faint)
                                        .overflow_hidden()
                                        .text_ellipsis()
                                        .whitespace_nowrap()
                                        .child(m.id.clone()),
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.pick_model(pick.clone(), cx)
                                }))
                                .into_any_element()
                        }
                    })
                    .when(is_default, |d| {
                        d.child(chip("Default", pal))
                            .child(Icon::new(IconName::Check).small().text_color(pal.success))
                    })
                    .when(renaming.is_some(), |d| {
                        d.child(
                            Button::new(("rename-model-ok", ix))
                                .small()
                                .primary()
                                .label("Done")
                                .on_click(cx.listener(|this, _, _, cx| this.finish_rename(cx))),
                        )
                        .child(
                            Button::new(("rename-model-cancel", ix))
                                .small()
                                .ghost()
                                .label("Cancel")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.renaming = None;
                                    cx.notify();
                                })),
                        )
                    })
                    .when(renaming.is_none() && m.enabled, |d| {
                        d.child(
                            crate::sidebar::row_icon_button(("rename-model", ix), Lucide::Pencil)
                                .tooltip("Rename")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_rename(rename.clone(), window, cx)
                                })),
                        )
                    })
                    .into_any_element()
            })
            .collect();
        let adding = self.custom_model.as_ref().map(|state| {
            h_flex()
                .gap_2()
                .child(div().flex_1().child(Input::new(state).small()))
                .child(
                    Button::new("add-model-ok")
                        .small()
                        .primary()
                        .label("Add")
                        .on_click(cx.listener(|this, _, _, cx| this.add_custom_model(cx))),
                )
                .child(
                    Button::new("add-model-cancel")
                        .small()
                        .ghost()
                        .label("Cancel")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.custom_model = None;
                            cx.notify();
                        })),
                )
        });
        v_flex()
            .gap_1p5()
            .child(
                h_flex()
                    .gap_2()
                    .child(div().text_sm().text_color(pal.muted).child("Models"))
                    .child(div().flex_1())
                    .child(
                        Button::new("add-model")
                            .ghost()
                            .small()
                            .icon(IconName::Plus)
                            .label("Add model")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_custom_model(window, cx)
                            })),
                    )
                    .child(
                        Button::new("fetch-models")
                            .outline()
                            .small()
                            .icon(IconName::RefreshCw)
                            .label("Fetch models")
                            .disabled(matches!(self.models_state, Models::Loading))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.fetch_models(window, cx)
                            })),
                    ),
            )
            .children(adding)
            .when(filterable, |d| {
                d.child(
                    Input::new(&self.model_filter)
                        .small()
                        .prefix(Icon::new(IconName::Search).small()),
                )
            })
            .when(filterable && rows.is_empty(), |d| {
                d.child(
                    div()
                        .text_sm()
                        .text_color(pal.faint)
                        .px_3()
                        .py_2()
                        .child("No model matches the filter."),
                )
            })
            .when(!rows.is_empty(), |d| {
                d.child(
                    v_flex()
                        .rounded(style::RADIUS_LG)
                        .overflow_hidden()
                        .bg(pal.raised)
                        .shadow(pal.raised_shadow())
                        .children(rows),
                )
            })
            .child(
                div()
                    .text_xs()
                    .text_color(pal.faint)
                    .child(status.unwrap_or_else(|| {
                        "Fetch the models the provider serves and switch on the ones agentex may use; click one to make it the default, and switch any time from the chat's model menu.".into()
                    })),
            )
            .into_any_element()
    }

    /// The open engine's install and login status (and for Antigravity,
    /// how much of the account's limits is used), with Sign in / Sign out, as a
    /// card like ZCode's Coding Plan.
    fn render_account(&self, pal: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let status = self.status_of(self.api);
        let (engine, title, how) = match self.api {
            ApiKind::Antigravity => (
                "Antigravity",
                "Google subscription",
                "Signing in runs Antigravity's own `agy login` in Terminal; agentex never sees your credentials.",
            ),
            ApiKind::Codex => (
                "Codex",
                "ChatGPT subscription",
                "Signing in runs Codex's own `codex login` in Terminal; agentex never sees your credentials.",
            ),
            _ => (
                "Claude Code",
                "Claude subscription",
                "Signing in runs Claude Code's own `claude auth login` in Terminal; agentex never sees your credentials.",
            ),
        };
        let (text, ok) = match status {
            None => (format!("Checking {engine}…"), true),
            Some(s) => (s.summary.clone(), s.logged_in),
        };
        let installed = status.is_some_and(|s| s.installed);
        let logged_in = status.is_some_and(|s| s.logged_in);
        let limits = status.map(|s| s.limits.clone()).unwrap_or_default();
        h_flex()
            .gap_3()
            .p_4()
            .rounded(style::RADIUS_LG)
            .bg(pal.raised)
            .shadow(pal.raised_shadow())
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(
                        div()
                            .text_base()
                            .font_weight(FontWeight::MEDIUM)
                            .child(title),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_start()
                            .child(div().mt(px(6.)).size(px(7.)).flex_none().rounded_full().bg(
                                match status {
                                    None => pal.faint,
                                    Some(_) if ok => pal.success,
                                    Some(_) => pal.ember,
                                },
                            ))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_sm()
                                    .text_color(if ok { pal.muted } else { pal.ember })
                                    .child(text),
                            ),
                    )
                    .children(
                        limits
                            .into_iter()
                            .map(|l| div().text_xs().text_color(pal.muted).child(l)),
                    )
                    .child(div().text_xs().text_color(pal.faint).child(how)),
            )
            .child(
                Button::new("claude-refresh")
                    .ghost()
                    .small()
                    .icon(IconName::RefreshCw)
                    .tooltip("Check again")
                    .disabled(status.is_none())
                    .on_click(cx.listener(|this, _, window, cx| this.check_status(window, cx))),
            )
            .when(installed && !logged_in, |d| {
                d.child(
                    Button::new("claude-sign-in")
                        .primary()
                        .label("Sign in")
                        .on_click(cx.listener(|this, _, _, cx| this.run_auth("login", cx))),
                )
            })
            .when(logged_in, |d| {
                d.child(
                    Button::new("claude-sign-out")
                        .outline()
                        .label("Sign out")
                        .on_click(cx.listener(|this, _, _, cx| this.run_auth("logout", cx))),
                )
            })
            .into_any_element()
    }
}

/// A provider's mark: a mono monogram, never a brand colour or logo.
fn badge(name: &str, pal: &Palette) -> AnyElement {
    let letters = crate::composer::provider_monogram(name);
    crate::sidebar::provider_badge(name, px(22.), pal)
        .debug_selector(move || format!("provider-monogram-{letters}"))
        .into_any_element()
}

fn plus_badge(pal: &Palette) -> AnyElement {
    div()
        .size(px(22.))
        .flex_none()
        .rounded_md()
        .bg(pal.sunken)
        .flex()
        .items_center()
        .justify_center()
        .child(Icon::new(IconName::Plus).medium().text_color(pal.ink))
        .into_any_element()
}

fn chip(text: &'static str, pal: &Palette) -> impl IntoElement {
    div()
        .flex_none()
        .px_1p5()
        .rounded(style::RADIUS_SM)
        .shadow(pal.hairline_ring())
        .text_size(style::LABEL.size)
        .text_color(pal.ink_2)
        .child(text)
}

/// `s` quoted for a POSIX shell.
fn shell_quote(s: &str) -> String {
    if s.chars()
        .all(|c| c.is_ascii_alphanumeric() || "/._-".contains(c))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

impl Render for ProvidersPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pal = style::palette(cx);
        let list = self.render_list(&pal, cx);
        let pane = match self.pane {
            Pane::Provider => self.render_detail(&pal, cx),
            Pane::Add => self.render_add(&pal, cx),
        };
        v_flex()
            .w_full()
            .gap_4()
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_sm()
                            .text_color(pal.muted)
                            .child("Manage the model providers. Once configured, you can pick them in the chat's model menu."),
                    )
                    .child(
                        Button::new("providers-refresh")
                            .outline()
                            .small()
                            .icon(IconName::RefreshCw)
                            .tooltip("Refresh models and sign-in status")
                            .on_click(cx.listener(|this, _, window, cx| this.refresh(window, cx))),
                    )
                    .child(
                        Button::new("add-provider")
                            .primary()
                            .small()
                            .icon(IconName::Plus)
                            .label("Add provider")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.pane = Pane::Add;
                                this.message = None;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .items_stretch()
                    .min_h(px(520.))
                    .rounded(style::RADIUS_LG)
                    .bg(pal.raised)
                    .shadow(pal.raised_shadow())
                    .child(list)
                    .child(div().flex_1().min_w_0().p_5().child(pane)),
            )
    }
}
