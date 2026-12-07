//! Settings › Models, laid out like ZCode's Model settings: the providers on
//! the left, the chosen one on the right with its connection, key or
//! subscription and its models. Saved to `~/.config/agentex/config.toml`,
//! keys to the Keychain.

use agentex_core::{
    Config, ProviderConfig, claude_code,
    config::{self, ApiKind, keychain},
    provider,
};
use gpui_kit::component::{
    ActiveTheme, Disableable, Icon, IconName, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, InputState},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;

use crate::icons::Lucide;
use crate::style::{self, Palette};

pub enum ProvidersEvent {
    /// The provider was saved: switch to it.
    Use(ProviderConfig),
}

enum Models {
    Idle,
    Loading,
    Loaded(Vec<String>),
    Failed(String),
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
    /// Provider in use by the session.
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
    model: Entity<InputState>,
    key: Entity<InputState>,
    /// The "Add model" field, open when `Some`.
    custom_model: Option<Entity<InputState>>,
    models_state: Models,
    /// Bumped on every fetch so a slow, outdated answer is ignored.
    fetch_gen: u64,
    /// Claude Code's install and login status; `None` while checking.
    engine_status: Option<claude_code::Status>,
    status_gen: u64,
    message: Option<(String, bool)>,
}

impl EventEmitter<ProvidersEvent> for ProvidersPage {}

/// How a provider is shown: built-ins by their brand name.
fn display_name(name: &str) -> String {
    match name {
        "deepseek" => "DeepSeek".into(),
        "claude-code" => "Claude Code".into(),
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
        let model = input("model id", window, cx);
        let key = cx.new(|cx| InputState::new(window, cx).masked(true));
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
            model,
            key,
            custom_model: None,
            models_state: Models::Idle,
            fetch_gen: 0,
            engine_status: None,
            status_gen: 0,
            message: None,
        };
        this.load(Some(current), window, cx);
        // The list shows whether Claude Code is signed in, whatever is open.
        if this.api != ApiKind::ClaudeCode {
            this.check_status(window, cx);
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
        set(&self.model, p.model.clone(), window, cx);
        set(&self.key, String::new(), window, cx);
        let hint = if p.keychain {
            "Saved in the Keychain (type to replace)"
        } else {
            "Enter API key"
        };
        self.key
            .update(cx, |s, cx| s.set_placeholder(hint, window, cx));
        self.base = p;
        self.message = None;
        self.custom_model = None;
        self.models_state = Models::Idle;
        self.fetch_gen += 1;
        if self.editing.is_some() {
            self.fetch_models(window, cx);
        }
        if self.api == ApiKind::ClaudeCode {
            self.check_status(window, cx);
        }
        cx.notify();
    }

    fn set_api(&mut self, kind: ApiKind, cx: &mut Context<Self>) {
        self.api = kind;
        cx.notify();
    }

    /// The Claude Code executable: the form's while it is open, else the
    /// configured one.
    fn claude_program(&self, cx: &App) -> String {
        if self.api == ApiKind::ClaudeCode {
            return self.base_url.read(cx).value().to_string();
        }
        self.config
            .providers
            .values()
            .find(|p| p.is_subscription())
            .map_or_else(|| "claude".into(), |p| p.base_url.clone())
    }

    /// Asks the `claude` CLI whether it is installed and signed in.
    fn check_status(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.status_gen += 1;
        let generation = self.status_gen;
        self.engine_status = None;
        let base_url = self.claude_program(cx);
        let job = self
            .rt
            .spawn(async move { claude_code::status(&base_url).await });
        cx.spawn_in(window, async move |this, cx| {
            let status = job.await.unwrap_or_default();
            let _ = this.update(cx, |this, cx| {
                if this.status_gen == generation {
                    this.engine_status = Some(status);
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// Runs `claude auth <action>` in a Terminal window: the CLI's own,
    /// interactive sign-in; agentex never sees the credentials.
    fn run_auth(&mut self, action: &str, cx: &mut Context<Self>) {
        let base_url = self.claude_program(cx);
        let program = claude_code::program(&base_url);
        let command = format!("{} auth {action}", shell_quote(program));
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
        p.model = text(&self.model);
        let key = text(&self.key);
        p.api_key = (!key.is_empty()).then_some(key);
        p
    }

    fn fetch_models(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let p = self.form_provider(cx);
        if p.base_url.is_empty() {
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
                    Ok(ids) if !ids.is_empty() => Models::Loaded(ids),
                    Ok(_) => Models::Failed("the provider listed no models".into()),
                    Err(e) => Models::Failed(format!("{e:#}")),
                };
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Re-checks what the open provider offers: its models, and the login
    /// for a subscription.
    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.fetch_models(window, cx);
        self.check_status(window, cx);
    }

    fn pick_model(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        self.model.update(cx, |s, cx| s.set_value(id, window, cx));
        cx.notify();
    }

    fn open_custom_model(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state = cx.new(|cx| InputState::new(window, cx).placeholder("model id"));
        state.update(cx, |s, cx| s.focus(window, cx));
        self.custom_model = Some(state);
        cx.notify();
    }

    fn add_custom_model(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(state) = self.custom_model.take() else {
            return;
        };
        let id = state.read(cx).value().trim().to_string();
        if !id.is_empty() {
            self.pick_model(id, window, cx);
        }
        cx.notify();
    }

    /// Saves the form to the config file (and the key to the Keychain),
    /// makes it the default and switches the session to it.
    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut p = self.form_provider(cx);
        let result = (|| -> anyhow::Result<()> {
            if p.name.is_empty() {
                anyhow::bail!("the provider needs a name");
            }
            if p.model.is_empty() {
                anyhow::bail!("pick a model first");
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
            Config::save_provider(&p, true)?;
            self.config = Config::load()?;
            Ok(())
        })();
        if let Err(e) = result {
            self.message = Some((format!("{e:#}"), true));
            cx.notify();
            return;
        }
        let saved = self.config.providers.get(&p.name).cloned().unwrap_or(p);
        self.current = saved.name.clone();
        self.load(Some(saved.name.clone()), window, cx);
        self.message = Some((
            format!(
                "Saved; new chats use {} · {}",
                display_name(&saved.name),
                saved.model
            ),
            false,
        ));
        cx.emit(ProvidersEvent::Use(saved));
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
                    cx.emit(ProvidersEvent::Use(p));
                }
            }
            Err(e) => self.message = Some((format!("{e:#}"), true)),
        }
        cx.notify();
    }

    /// Green when the provider can be used, orange when it needs a key or a
    /// sign-in, grey while that is unknown.
    fn status_color(&self, p: &ProviderConfig, pal: &Palette) -> Hsla {
        if p.is_subscription() {
            match &self.engine_status {
                None => pal.faint,
                Some(s) if s.logged_in => pal.success,
                Some(_) => pal.warning,
            }
        } else if p.has_key_source() {
            pal.success
        } else {
            pal.warning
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
            .border_color(pal.border)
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
                pal.border_hover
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
                    .when(p.name == self.current, |d| {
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
                .rounded_lg()
                .border_1()
                .border_color(pal.border)
                .bg(pal.raised)
                .cursor_pointer()
                .hover(|d| d.border_color(pal.border_hover))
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
        let subscription = self.api == ApiKind::ClaudeCode;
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
                self.editing.as_deref() == Some(self.current.as_str()),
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
                    .text_color(pal.text)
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
                Some("The `claude` CLI that runs the sessions, found in your PATH.".into()),
            ));
        }
        body = body.child(
            h_flex()
                .gap_3()
                .child(
                    Button::new("save-provider")
                        .primary()
                        .label("Save and use")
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

    /// The models to pick from, the chosen one marked as the default.
    fn render_models(&self, pal: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let chosen = self.model.read(cx).value().trim().to_string();
        let mut ids = match &self.models_state {
            Models::Loaded(ids) => ids.clone(),
            _ if self.api == ApiKind::ClaudeCode => claude_code::MODELS.map(String::from).to_vec(),
            _ => Vec::new(),
        };
        if !chosen.is_empty() && !ids.contains(&chosen) {
            ids.insert(0, chosen.clone());
        }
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
        let rows: Vec<AnyElement> = ids
            .into_iter()
            .enumerate()
            .map(|(ix, id)| {
                let selected = id == chosen;
                let pick = id.clone();
                h_flex()
                    .id(("model", ix))
                    .gap_2()
                    .px_3()
                    .py_2()
                    .when(ix > 0, |d| d.border_t_1().border_color(pal.border))
                    .cursor_pointer()
                    .hover(|d| d.bg(pal.hover))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .font_family(mono.clone())
                            .text_sm()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(id),
                    )
                    .when(selected, |d| {
                        d.child(chip("Default", pal))
                            .child(Icon::new(IconName::Check).small().text_color(pal.success))
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.pick_model(pick.clone(), window, cx)
                    }))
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
                        .on_click(
                            cx.listener(|this, _, window, cx| this.add_custom_model(window, cx)),
                        ),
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
                    .child(div().text_sm().text_color(pal.muted).child("Model list"))
                    .child(div().flex_1())
                    .when(self.api != ApiKind::ClaudeCode, |d| {
                        d.child(
                            Button::new("add-model")
                                .ghost()
                                .small()
                                .icon(IconName::Plus)
                                .label("Add model")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_custom_model(window, cx)
                                })),
                        )
                    }),
            )
            .children(adding)
            .when(!rows.is_empty(), |d| {
                d.child(
                    v_flex()
                        .id("model-list")
                        .max_h(px(320.))
                        .overflow_y_scroll()
                        .rounded_lg()
                        .border_1()
                        .border_color(pal.border)
                        .children(rows),
                )
            })
            .child(
                div()
                    .text_xs()
                    .text_color(pal.faint)
                    .child(status.unwrap_or_else(|| {
                        "Click a model to make it the default; switch any time from the chat's model menu.".into()
                    })),
            )
            .into_any_element()
    }

    /// Claude Code's install and login status, with Sign in / Sign out,
    /// as a card like ZCode's Coding Plan.
    fn render_account(&self, pal: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let (text, ok) = match &self.engine_status {
            None => ("Checking Claude Code…".to_string(), true),
            Some(s) => (s.summary(), s.logged_in),
        };
        let installed = self
            .engine_status
            .as_ref()
            .is_some_and(|s| s.version.is_some());
        let logged_in = self.engine_status.as_ref().is_some_and(|s| s.logged_in);
        h_flex()
            .gap_3()
            .p_4()
            .rounded_lg()
            .border_1()
            .border_color(pal.border)
            .bg(pal.raised)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(
                        div()
                            .text_base()
                            .font_weight(FontWeight::MEDIUM)
                            .child("Claude subscription"),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_start()
                            .child(
                                div()
                                    .mt(px(6.))
                                    .size(px(7.))
                                    .flex_none()
                                    .rounded_full()
                                    .bg(match &self.engine_status {
                                        None => pal.faint,
                                        Some(_) if ok => pal.success,
                                        Some(_) => pal.warning,
                                    }),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_sm()
                                    .text_color(if ok { pal.muted } else { pal.warning })
                                    .child(text),
                            ),
                    )
                    .child(div().text_xs().text_color(pal.faint).child(
                        "Signing in runs Claude Code's own `claude auth login` in Terminal; agentex never sees your credentials.",
                    )),
            )
            .child(
                Button::new("claude-refresh")
                    .ghost()
                    .small()
                    .icon(IconName::RefreshCw)
                    .tooltip("Check again")
                    .disabled(self.engine_status.is_none())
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

/// A provider's mark: its initial on a tile, in the brand's color for the
/// built-ins.
fn badge(name: &str, pal: &Palette) -> AnyElement {
    let white: Hsla = hsla(0., 0., 1., 1.);
    let (bg, fg): (Hsla, Hsla) = match name {
        "deepseek" => (rgb(0x4d6bfe).into(), white),
        "claude-code" => (rgb(0xd97757).into(), white),
        _ => (pal.surface, pal.text),
    };
    let initial = name
        .chars()
        .next()
        .map_or_else(|| "?".to_string(), |c| c.to_uppercase().to_string());
    div()
        .size(px(22.))
        .flex_none()
        .rounded_md()
        .bg(bg)
        .text_color(fg)
        .text_xs()
        .font_weight(FontWeight::BOLD)
        .flex()
        .items_center()
        .justify_center()
        .child(initial)
        .into_any_element()
}

fn plus_badge(pal: &Palette) -> AnyElement {
    div()
        .size(px(22.))
        .flex_none()
        .rounded_md()
        .bg(pal.surface)
        .flex()
        .items_center()
        .justify_center()
        .child(Icon::new(IconName::Plus).xsmall().text_color(pal.text))
        .into_any_element()
}

fn chip(text: &'static str, pal: &Palette) -> impl IntoElement {
    div()
        .flex_none()
        .px_1p5()
        .rounded_sm()
        .border_1()
        .border_color(pal.border)
        .text_xs()
        .text_color(pal.muted)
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
                    .rounded_xl()
                    .border_1()
                    .border_color(pal.border)
                    .child(list)
                    .child(div().flex_1().min_w_0().p_5().child(pane)),
            )
    }
}
