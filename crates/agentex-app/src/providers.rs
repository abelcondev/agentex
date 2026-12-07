//! Settings › Providers & models: add or edit a provider (API kind, base URL, model, key)
//! and save it to `~/.config/agentex/config.toml`, the key to the Keychain.

use agentex_core::{
    Config, ProviderConfig, claude_code,
    config::{self, ApiKind, keychain},
    provider,
};
use gpui_kit::component::{
    ActiveTheme, Disableable, IconName, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, InputState},
    searchable_list::SearchableVec,
    select::{Select, SelectEvent, SelectState},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;

use crate::icons::Lucide;

type ModelSelect = SelectState<SearchableVec<String>>;

pub enum ProvidersEvent {
    /// The provider was saved: switch to it.
    Use(ProviderConfig),
}

enum Models {
    Idle,
    Loading,
    Loaded(usize),
    Failed(String),
}

pub struct ProvidersPage {
    rt: tokio::runtime::Handle,
    config: Config,
    /// Provider in use by the session.
    current: String,
    /// Provider whose settings fill the form; `None` for a new one.
    editing: Option<String>,
    /// The edited provider as loaded, so fields the form does not show
    /// (limits, Anthropic extras, key command) survive a save.
    base: ProviderConfig,
    api: ApiKind,
    name: Entity<InputState>,
    base_url: Entity<InputState>,
    model: Entity<InputState>,
    key_env: Entity<InputState>,
    key: Entity<InputState>,
    models: Entity<ModelSelect>,
    models_state: Models,
    /// Bumped on every fetch so a slow, outdated answer is ignored.
    fetch_gen: u64,
    /// Claude Code's install and login status; `None` while checking.
    engine_status: Option<claude_code::Status>,
    status_gen: u64,
    message: Option<(String, bool)>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ProvidersEvent> for ProvidersPage {}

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
        let key_env = input("EXAMPLE_API_KEY (comma-separated, optional)", window, cx);
        let key = cx.new(|cx| InputState::new(window, cx).masked(true));
        let models = cx.new(|cx| {
            SelectState::new(SearchableVec::new(Vec::<String>::new()), None, window, cx)
                .searchable(true)
        });
        let sub = cx.subscribe_in(
            &models,
            window,
            |this, _, ev: &SelectEvent<SearchableVec<String>>, window, cx| {
                let SelectEvent::Confirm(Some(id)) = ev else {
                    return;
                };
                let id = id.clone();
                this.model.update(cx, |s, cx| s.set_value(id, window, cx));
            },
        );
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
            api: base.api,
            base,
            name,
            base_url,
            model,
            key_env,
            key,
            models,
            models_state: Models::Idle,
            fetch_gen: 0,
            engine_status: None,
            status_gen: 0,
            message: None,
            _subscriptions: vec![sub],
        };
        this.load(Some(current), window, cx);
        this
    }

    /// Fills the form with a provider's settings, or empties it for a new one.
    fn load(&mut self, name: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let p = name
            .as_ref()
            .and_then(|n| self.config.providers.get(n).cloned())
            .unwrap_or_else(|| ProviderConfig::new("", ApiKind::Openai, "", ""));
        self.editing = name.filter(|n| self.config.providers.contains_key(n));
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
        set(&self.key_env, p.api_key_env.join(", "), window, cx);
        set(&self.key, String::new(), window, cx);
        let hint = if p.keychain {
            "Saved in the Keychain (type to replace)"
        } else {
            "Paste a key to store it in the Keychain"
        };
        self.key
            .update(cx, |s, cx| s.set_placeholder(hint, window, cx));
        self.base = p;
        self.message = None;
        self.models.update(cx, |s, cx| {
            s.set_items(SearchableVec::new(Vec::<String>::new()), window, cx)
        });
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

    /// Picks the API kind; a subscription engine gets its executable and
    /// default model when the form has none.
    fn set_api(&mut self, kind: ApiKind, window: &mut Window, cx: &mut Context<Self>) {
        self.api = kind;
        if kind == ApiKind::ClaudeCode {
            let empty =
                |s: &Entity<InputState>, cx: &Context<Self>| s.read(cx).value().trim().is_empty();
            if empty(&self.base_url, cx) {
                self.base_url
                    .update(cx, |s, cx| s.set_value("claude", window, cx));
            }
            if empty(&self.model, cx) {
                self.model
                    .update(cx, |s, cx| s.set_value("default", window, cx));
            }
            self.check_status(window, cx);
            self.fetch_models(window, cx);
        }
        cx.notify();
    }

    /// Asks the `claude` CLI whether it is installed and signed in.
    fn check_status(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.status_gen += 1;
        let generation = self.status_gen;
        self.engine_status = None;
        let base_url = self.base_url.read(cx).value().to_string();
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
        let base_url = self.base_url.read(cx).value().to_string();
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
                format!("Opened Terminal with `{command}`; press Refresh when it is done."),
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
        p.api_key_env = text(&self.key_env)
            .split([',', ' '])
            .filter(|v| !v.is_empty())
            .map(str::to_string)
            .collect();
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
        self.fetch_gen += 1;
        let generation = self.fetch_gen;
        self.models_state = Models::Loading;
        let job = self
            .rt
            .spawn(async move { provider::list_models(&p).await });
        cx.spawn_in(window, async move |this, cx| {
            let result = job.await.map_err(anyhow::Error::from).and_then(|r| r);
            let _ = this.update_in(cx, |this, window, cx| {
                if this.fetch_gen != generation {
                    return;
                }
                match result {
                    Ok(ids) if !ids.is_empty() => {
                        this.models_state = Models::Loaded(ids.len());
                        let current = this.model.read(cx).value().to_string();
                        this.models.update(cx, |s, cx| {
                            s.set_items(SearchableVec::new(ids), window, cx);
                            s.set_selected_value(&current, window, cx);
                        });
                    }
                    Ok(_) => {
                        this.models_state = Models::Failed("the provider listed no models".into())
                    }
                    Err(e) => this.models_state = Models::Failed(format!("{e:#}")),
                }
                cx.notify();
            });
        })
        .detach();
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
                "Saved to {}",
                config::config_dir().join("config.toml").display()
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
                self.load(still_there.then_some(name.clone()), window, cx);
                let what = if still_there {
                    "reset to its built-in settings"
                } else {
                    "removed"
                };
                self.message = Some((format!("'{name}' {what}"), false));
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

    fn render_list(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let (subscriptions, apis): (Vec<_>, Vec<_>) = self
            .config
            .providers
            .values()
            .enumerate()
            .partition(|(_, p)| p.is_subscription());
        let rows = |list: Vec<(usize, &ProviderConfig)>, cx: &mut Context<Self>| {
            list.into_iter()
                .map(|(ix, p)| self.render_row(ix, p, cx))
                .collect::<Vec<_>>()
        };
        let api_rows = rows(apis, cx);
        let subscription_rows = rows(subscriptions, cx);
        let theme = cx.theme();
        let heading = |text: &'static str| {
            div()
                .px_3()
                .pt_2()
                .pb_1()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.muted_foreground)
                .child(text)
        };
        v_flex()
            .w(px(220.))
            .flex_none()
            .gap_0p5()
            .child(heading("API keys"))
            .children(api_rows)
            .when(!subscription_rows.is_empty(), |d| {
                d.child(heading("Subscriptions"))
                    .children(subscription_rows)
            })
            .child(
                div().pt_2().child(
                    Button::new("new-provider")
                        .ghost()
                        .small()
                        .icon(IconName::Plus)
                        .label("New provider")
                        .on_click(cx.listener(|this, _, window, cx| this.load(None, window, cx))),
                ),
            )
    }

    fn render_row(&self, ix: usize, p: &ProviderConfig, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        {
            let name = p.name.clone();
            let selected = self.editing.as_deref() == Some(&p.name);
            let tag = if !self.config.in_file.contains(&p.name) {
                "built-in"
            } else if config::is_preset(&p.name) {
                "edited"
            } else {
                "custom"
            };
            v_flex()
                .id(("provider", ix))
                .px_3()
                .py_1p5()
                .rounded_md()
                .cursor_pointer()
                .when(selected, |d| d.bg(theme.secondary))
                .hover(|d| d.bg(theme.muted))
                .child(
                    h_flex()
                        .gap_2()
                        .text_sm()
                        .child(
                            div()
                                .flex_1()
                                .overflow_hidden()
                                .text_ellipsis()
                                .child(p.name.clone()),
                        )
                        .when(p.name == self.current, |d| {
                            d.child(div().text_xs().text_color(theme.success).child("in use"))
                        }),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .child(format!("{tag} · {}", p.model)),
                )
                .on_click(
                    cx.listener(move |this, _, window, cx| {
                        this.load(Some(name.clone()), window, cx)
                    }),
                )
                .into_any_element()
        }
    }

    fn render_form(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let subscription = self.api == ApiKind::ClaudeCode;
        let account = subscription.then(|| self.render_account(cx));
        let theme = cx.theme();
        let field = |label: &'static str, hint: Option<String>, control: AnyElement| {
            v_flex()
                .w_full()
                .gap_1()
                .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(label))
                .child(control)
                .children(hint.map(|h| div().text_xs().text_color(theme.muted_foreground).child(h)))
        };
        let api_button = |id: &'static str, label: &'static str, kind: ApiKind| {
            let b = Button::new(id).small().label(label);
            let b = if self.api == kind {
                b.primary()
            } else {
                b.outline()
            };
            b.on_click(cx.listener(move |this, _, window, cx| this.set_api(kind, window, cx)))
        };
        let models_hint = match &self.models_state {
            Models::Idle => None,
            Models::Loading => Some("Loading models…".to_string()),
            Models::Loaded(n) => Some(format!(
                "{n} models available: pick one above or type an id"
            )),
            Models::Failed(e) => Some(format!(
                "Could not list models ({}); type the model id",
                e.lines()
                    .next()
                    .unwrap_or("")
                    .chars()
                    .take(160)
                    .collect::<String>()
            )),
        };
        let loaded = matches!(self.models_state, Models::Loaded(_));
        let rename_hint = self
            .editing
            .as_ref()
            .map(|n| format!("Saving under a name other than '{n}' adds a new provider."));
        let url_hint = Some(match self.api {
            ApiKind::Openai => "Requests go to {base URL}/chat/completions".to_string(),
            ApiKind::Anthropic => "Requests go to {base URL}/v1/messages".to_string(),
            ApiKind::ClaudeCode => {
                "The `claude` executable; it uses your own Claude Code login (`claude auth login`), no key".to_string()
            }
        });
        let removable = self
            .editing
            .as_ref()
            .is_some_and(|n| self.config.in_file.contains(n));
        let remove_label = match &self.editing {
            Some(n) if config::is_preset(n) => "Reset to built-in",
            _ => "Delete",
        };

        v_flex()
            .flex_1()
            .min_w_0()
            .gap_4()
            .child(
                div()
                    .text_lg()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(match &self.editing {
                        Some(n) => format!("Provider '{n}'"),
                        None => "New provider".to_string(),
                    }),
            )
            .child(field(
                "Name",
                rename_hint,
                Input::new(&self.name).small().into_any_element(),
            ))
            .child(field(
                "API",
                None,
                h_flex()
                    .flex_wrap()
                    .gap_2()
                    .child(api_button(
                        "api-openai",
                        "OpenAI-compatible",
                        ApiKind::Openai,
                    ))
                    .child(api_button(
                        "api-anthropic",
                        "Anthropic-compatible",
                        ApiKind::Anthropic,
                    ))
                    .child(api_button(
                        "api-claude-code",
                        "Claude Code",
                        ApiKind::ClaudeCode,
                    ))
                    .into_any_element(),
            ))
            .child(field(
                if subscription {
                    "Executable"
                } else {
                    "Base URL"
                },
                url_hint,
                Input::new(&self.base_url).small().into_any_element(),
            ))
            .children(account.map(|a| field("Account", None, a)))
            .when(!subscription, |d| {
                d.child(field(
                    "API key",
                    Some("Stored in the macOS Keychain, never in the config file.".into()),
                    Input::new(&self.key)
                        .small()
                        .mask_toggle()
                        .into_any_element(),
                ))
                .child(field(
                    "Key environment variables",
                    Some("Checked before the Keychain.".into()),
                    Input::new(&self.key_env).small().into_any_element(),
                ))
            })
            .child(field(
                "Model",
                models_hint,
                h_flex()
                    .w_full()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(120.))
                            .child(Input::new(&self.model).small()),
                    )
                    .when(loaded, |d| {
                        d.child(
                            div().w(px(180.)).flex_none().child(
                                Select::new(&self.models)
                                    .small()
                                    .placeholder("Pick a model")
                                    .search_placeholder("Filter models")
                                    .menu_max_h(px(320.)),
                            ),
                        )
                    })
                    .child(
                        Button::new("fetch-models")
                            .outline()
                            .small()
                            .icon(IconName::RefreshCw)
                            .label("Fetch models")
                            .disabled(matches!(self.models_state, Models::Loading))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.fetch_models(window, cx)),
                            ),
                    )
                    .into_any_element(),
            ))
            .children(self.message.as_ref().map(|(m, err)| {
                div()
                    .text_sm()
                    .text_color(if *err { theme.danger } else { theme.success })
                    .child(m.clone())
            }))
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("save-provider")
                            .primary()
                            .small()
                            .label("Save and use")
                            .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
                    )
                    .when(removable, |d| {
                        d.child(
                            Button::new("remove-provider")
                                .ghost()
                                .small()
                                .icon(Lucide::Trash)
                                .label(remove_label)
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.remove(window, cx)),
                                ),
                        )
                    }),
            )
    }
}

impl ProvidersPage {
    /// Claude Code's install and login status, with Sign in / Sign out.
    fn render_account(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (text, ok) = match &self.engine_status {
            None => ("Checking Claude Code…".to_string(), true),
            Some(s) => (s.summary(), s.logged_in),
        };
        let installed = self
            .engine_status
            .as_ref()
            .is_some_and(|s| s.version.is_some());
        let logged_in = self.engine_status.as_ref().is_some_and(|s| s.logged_in);
        v_flex()
            .gap_2()
            .child(
                div()
                    .text_sm()
                    .text_color(if ok { theme.foreground } else { theme.warning })
                    .child(text),
            )
            .child(
                h_flex()
                    .gap_2()
                    .when(installed && !logged_in, |d| {
                        d.child(
                            Button::new("claude-sign-in")
                                .primary()
                                .small()
                                .label("Sign in")
                                .on_click(cx.listener(|this, _, _, cx| this.run_auth("login", cx))),
                        )
                    })
                    .when(logged_in, |d| {
                        d.child(
                            Button::new("claude-sign-out")
                                .outline()
                                .small()
                                .label("Sign out")
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.run_auth("logout", cx)),
                                ),
                        )
                    })
                    .child(
                        Button::new("claude-refresh")
                            .ghost()
                            .small()
                            .icon(IconName::RefreshCw)
                            .label("Refresh")
                            .disabled(self.engine_status.is_none())
                            .on_click(
                                cx.listener(|this, _, window, cx| this.check_status(window, cx)),
                            ),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("Signing in runs Claude Code's own `claude auth login` in Terminal; agentex never sees your credentials."),
            )
            .into_any_element()
    }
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
        h_flex()
            .w_full()
            .items_start()
            .gap_6()
            .child(self.render_list(cx))
            .child(self.render_form(cx))
    }
}
