//! Provider configuration. Built-in presets can be overridden or extended in
//! `~/.config/agentex/config.toml`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::followup::Followup;
use crate::mcp::ServerConfig;
use crate::session::LegacyMode;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ApiKind {
    /// Anthropic Messages API (`POST {base_url}/v1/messages`).
    Anthropic,
    /// OpenAI-compatible Chat Completions (`POST {base_url}/chat/completions`).
    Openai,
    /// The user's Claude subscription through the official `claude` CLI
    /// (see [`crate::claude_code`]): Claude Code runs the loop and its own
    /// tools. `base_url` is the executable (`claude` when empty); no key.
    ClaudeCode,
    /// The user's Google (Gemini) subscription through the official
    /// Antigravity CLI, `agy acp` (see [`crate::antigravity`]): Antigravity
    /// runs the loop and its own tools. `base_url` is the executable (`agy`
    /// when empty); no key.
    Antigravity,
    /// The user's ChatGPT subscription through the official Codex CLI,
    /// `codex app-server` (see [`crate::codex`]): Codex runs the loop and its
    /// own tools. `base_url` is the executable (`codex` when empty); no key.
    Codex,
}

impl ApiKind {
    /// Whether it is an engine: a CLI that runs the agent loop and its own
    /// tools on a subscription, rather than an API agentex calls.
    pub fn is_engine(self) -> bool {
        matches!(
            self,
            ApiKind::ClaudeCode | ApiKind::Antigravity | ApiKind::Codex
        )
    }

    /// Whether a message sent while a turn runs can join it
    /// ([`Followup::Guide`]). Antigravity (ACP) takes prompts between turns
    /// only, so there it starts the next one.
    pub fn joins_turns(self) -> bool {
        self != ApiKind::Antigravity
    }
}

/// One model of a provider: `id` as its API knows it (what requests send),
/// and the `name` to show for it, when the provider listed one or the user
/// set one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelEntry {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl ModelEntry {
    pub fn new(id: &str) -> Self {
        Self {
            id: id.to_string(),
            name: None,
        }
    }

    /// An entry with a display name; `None` when the name is blank.
    pub fn named(id: &str, name: Option<&str>) -> Self {
        Self {
            id: id.to_string(),
            name: name
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .map(str::to_string),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProviderConfig {
    #[serde(skip)]
    pub name: String,
    pub api: ApiKind,
    pub base_url: String,
    /// The provider's default model; one of [`Self::enabled_models`].
    pub model: String,
    /// The models enabled for this provider, in the order they are offered;
    /// see [`Self::enabled_models`]. Empty in a config file written before
    /// there was a list, which then offers `model` alone.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<ModelEntry>,
    /// Environment variables tried in order for the API key.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub api_key_env: Vec<String>,
    /// Read the key from the macOS Keychain (service `agentex`, account =
    /// provider name) when no environment variable has it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub keychain: bool,
    /// Shell command whose stdout is used as a bearer token when no key is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_cmd: Option<String>,
    /// A key held in memory only (e.g. typed in a form, not saved yet). Wins
    /// over every other source.
    #[serde(skip)]
    pub api_key: Option<String>,
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u32,
    /// Context window in tokens; history is compacted as it gets close.
    #[serde(default = "default_context_window")]
    pub context_window: u64,
    /// Anthropic only: send `thinking: {type: "adaptive", display: "summarized"}`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub thinking: bool,
    /// Reasoning effort: `output_config.effort` on the Anthropic API (low |
    /// medium | high | xhigh | max), `reasoning_effort` on OpenAI-compatible
    /// ones (none | minimal | low | medium | high | xhigh). Unset, none is
    /// sent and the model uses its default. `/effort` switches it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// Anthropic only: top-level automatic prompt caching.
    #[serde(default, skip_serializing_if = "is_false")]
    pub prompt_cache: bool,
    /// Anthropic only: `eager_input_streaming` on tool definitions.
    #[serde(default, skip_serializing_if = "is_false")]
    pub eager_tools: bool,
    /// Anthropic only: server-side refusal fallbacks (`fallbacks: "default"`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub fallbacks: bool,
    /// Whether the model takes images (ZCode's `supportsImage`). Unset, it
    /// is guessed from the model name; see [`ProviderConfig::supports_images`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images: Option<bool>,
    /// Anthropic only: run web_search calls through the API's server-side
    /// web search tool. Unset, it is on for api.anthropic.com; see
    /// [`ProviderConfig::native_web_search`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_search: Option<bool>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn default_max_tokens() -> u32 {
    32_000
}

fn default_context_window() -> u64 {
    128_000
}

#[derive(Debug, Default, Deserialize)]
struct FileConfig {
    default: Option<String>,
    #[serde(default)]
    providers: BTreeMap<String, ProviderConfig>,
    #[serde(default)]
    mcp_servers: BTreeMap<String, ServerConfig>,
    web_search: Option<SearchApi>,
    #[serde(default)]
    followup: Followup,
    memory: Option<bool>,
    #[serde(default)]
    appearance: Appearance,
    check_updates: Option<bool>,
    keep_tasks_current: Option<bool>,
    /// Legacy default mode from an older config file, kept only to migrate
    /// visibly to Full access.
    default_mode: Option<String>,
    #[serde(default)]
    sounds: Sounds,
    #[serde(default)]
    voice: Voice,
    /// Where task worktrees are made; see [`worktrees_dir`].
    worktrees_dir: Option<PathBuf>,
}

/// The app's sounds when a task in the background ends or needs the user
/// (`[sounds]` in the config file). Each sound is a macOS system sound's
/// name (`Glass`), a path to a sound file, or `none`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Sounds {
    /// Whether the app plays them at all.
    pub enabled: bool,
    /// A turn ended.
    pub done: String,
    /// A permission, question or plan waits on the user.
    pub attention: String,
    /// A turn ended with an error.
    pub failed: String,
}

impl Default for Sounds {
    fn default() -> Self {
        Self {
            enabled: true,
            done: "Glass".into(),
            attention: "Ping".into(),
            failed: "Basso".into(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VoiceLanguage {
    #[default]
    Auto,
    Spanish,
    English,
}

impl VoiceLanguage {
    pub fn key(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Spanish => "spanish",
            Self::English => "english",
        }
    }
}

/// The app's voice mode (`[voice]` in the config file); the CLI ignores it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Voice {
    pub language: VoiceLanguage,
    /// Whether replies are read aloud in a voice conversation.
    pub speak: bool,
    /// The silence, in milliseconds, that ends what the user is saying and
    /// sends it.
    pub end_silence_ms: u64,
    /// Minimum conversation level in dBFS.
    pub least_level_db: i32,
}

impl Voice {
    pub fn least_level(&self) -> i32 {
        self.least_level_db.clamp(-55, -25)
    }

    /// The range `end_silence_ms` is kept in: less cuts sentences in two,
    /// more feels like nobody is there.
    const END_SILENCE: std::ops::RangeInclusive<u64> = 300..=5000;

    pub fn end_silence(&self) -> std::time::Duration {
        let ms = self
            .end_silence_ms
            .clamp(*Self::END_SILENCE.start(), *Self::END_SILENCE.end());
        std::time::Duration::from_millis(ms)
    }
}

impl Default for Voice {
    fn default() -> Self {
        Self {
            language: VoiceLanguage::Auto,
            speak: true,
            end_silence_ms: 1500,
            least_level_db: -40,
        }
    }
}

/// The app's light or dark look (`appearance` in the config file).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Appearance {
    /// Follow the system.
    #[default]
    System,
    Light,
    Dark,
}

impl Appearance {
    pub const ALL: [Appearance; 3] = [Appearance::System, Appearance::Light, Appearance::Dark];

    pub fn label(self) -> &'static str {
        match self {
            Appearance::System => "system",
            Appearance::Light => "light",
            Appearance::Dark => "dark",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    pub default: String,
    pub providers: BTreeMap<String, ProviderConfig>,
    /// Providers defined in the config file (overridden presets included).
    pub in_file: BTreeSet<String>,
    /// MCP servers, from `[mcp_servers.<name>]`.
    pub mcp_servers: BTreeMap<String, ServerConfig>,
    /// The search API for web_search when the provider has no native search:
    /// `[web_search]`, else one whose key is in the environment.
    pub web_search: Option<SearchApi>,
    /// How messages sent while a turn runs are delivered (`followup`).
    pub followup: Followup,
    /// Persistent memory (`memory = false` turns it off); see
    /// [`crate::memory`].
    pub memory: bool,
    /// The app's look; the CLI ignores it.
    pub appearance: Appearance,
    /// Whether the app looks for new releases by itself
    /// (`check_updates = false` turns it off); the CLI ignores it.
    pub check_updates: bool,
    /// Whether the app merges main into idle task branches when it moves
    /// (`keep_tasks_current = false` turns it off); see
    /// [`crate::keep_current`]. The CLI ignores it.
    pub keep_tasks_current: bool,
    /// Whether the config file still had a legacy `default_mode` key.
    pub has_legacy_default_mode: bool,
    /// The restrictive legacy `default_mode` read from the config file, if any.
    pub migrated_default_mode: Option<LegacyMode>,
    /// The app's notification sounds; the CLI ignores them.
    pub sounds: Sounds,
    /// The app's voice mode; the CLI ignores it.
    pub voice: Voice,
}

/// A plain provider: no Anthropic-only extras.
fn basic(name: &str, api: ApiKind, base_url: &str, model: &str, key_env: &str) -> ProviderConfig {
    ProviderConfig {
        api_key_env: vec![key_env.into()],
        ..ProviderConfig::new(name, api, base_url, model)
    }
}

impl ProviderConfig {
    /// A provider with default limits and no key source yet.
    pub fn new(name: &str, api: ApiKind, base_url: &str, model: &str) -> Self {
        Self {
            name: name.into(),
            api,
            base_url: base_url.into(),
            model: model.into(),
            models: Vec::new(),
            api_key_env: Vec::new(),
            keychain: false,
            api_key_cmd: None,
            api_key: None,
            max_tokens: 32_000,
            context_window: default_context_window(),
            thinking: false,
            effort: None,
            prompt_cache: false,
            eager_tools: false,
            fallbacks: false,
            images: None,
            web_search: None,
        }
    }

    /// Whether images can be sent to this model: `images` when set, else
    /// yes except for the text-only model families agentex knows of
    /// (DeepSeek, and GLM models without a `v` for vision).
    pub fn supports_images(&self) -> bool {
        if let Some(v) = self.images {
            return v;
        }
        let model = self.model.to_ascii_lowercase();
        let model = model.rsplit('/').next().unwrap_or(&model);
        if model.starts_with("deepseek") {
            return false;
        }
        if let Some(version) = model.strip_prefix("glm-") {
            // glm-4.6v, glm-5v-turbo: vision; glm-5.4, glm-4.6: text only.
            let version = version.split('-').next().unwrap_or("");
            return version.ends_with('v');
        }
        true
    }
}

impl ProviderConfig {
    /// The reasoning efforts this provider's API takes, lowest first, as
    /// `/effort` lists them.
    pub fn efforts(&self) -> &'static [&'static str] {
        match self.api {
            ApiKind::Anthropic => &["low", "medium", "high", "xhigh", "max"],
            ApiKind::Openai => &["none", "minimal", "low", "medium", "high", "xhigh"],
            ApiKind::ClaudeCode => &["low", "medium", "high", "xhigh", "max"],
            ApiKind::Antigravity => &crate::antigravity::EFFORTS,
            ApiKind::Codex => &crate::codex::EFFORTS,
        }
    }

    /// This provider with the effort of the chat that switches to it: the
    /// chat's own, or the nearest level this API takes. A chat without one
    /// takes the provider's saved effort, as a new chat does.
    pub fn with_effort_of(mut self, chat: &ProviderConfig) -> Self {
        if let Some(effort) = &chat.effort {
            self.effort = if self.api == chat.api {
                Some(effort.clone())
            } else {
                nearest_effort(self.efforts(), effort).map(str::to_string)
            };
        }
        self
    }

    /// Whether web_search uses the provider's own search: `web_search` when
    /// set, else yes for the Anthropic API itself (compatible endpoints of
    /// other vendors don't run Anthropic's server tools).
    pub fn native_web_search(&self) -> bool {
        self.api == ApiKind::Anthropic
            && self.web_search.unwrap_or_else(|| {
                url::Url::parse(&self.base_url)
                    .is_ok_and(|u| u.host_str() == Some("api.anthropic.com"))
            })
    }
}

/// The level of `levels` nearest to `wanted`; `None` without levels, or for
/// a level no API has.
fn nearest_effort(levels: &[&'static str], wanted: &str) -> Option<&'static str> {
    const ORDER: [&str; 7] = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];
    let rank = |level: &str| ORDER.iter().position(|o| o.eq_ignore_ascii_case(level));
    let wanted = rank(wanted)?;
    levels
        .iter()
        .copied()
        .filter_map(|l| Some((rank(l)?.abs_diff(wanted), l)))
        .min_by_key(|(distance, _)| *distance)
        .map(|(_, level)| level)
}

/// A web search API, from `[web_search]` in the config file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchApi {
    pub backend: SearchBackend,
    /// Overrides the backend's endpoint; required for SearXNG.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// Environment variables tried in order for the key (default: the
    /// backend's usual one, e.g. `BRAVE_API_KEY`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub api_key_env: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SearchBackend {
    /// Brave Search API (`X-Subscription-Token`).
    Brave,
    /// Tavily (`POST /search`, bearer key).
    Tavily,
    /// A SearXNG instance with the JSON format enabled; no key.
    Searxng,
}

impl SearchBackend {
    /// The variable its key is read from unless `api_key_env` says otherwise.
    pub fn default_key_env(self) -> Option<&'static str> {
        match self {
            Self::Brave => Some("BRAVE_API_KEY"),
            Self::Tavily => Some("TAVILY_API_KEY"),
            Self::Searxng => None,
        }
    }
}

impl SearchApi {
    /// The first backend whose default key variable is set.
    fn detect() -> Option<Self> {
        [SearchBackend::Brave, SearchBackend::Tavily]
            .into_iter()
            .find(|b| {
                b.default_key_env()
                    .is_some_and(|v| std::env::var(v).is_ok_and(|k| !k.trim().is_empty()))
            })
            .map(|backend| Self {
                backend,
                base_url: None,
                api_key_env: Vec::new(),
            })
    }

    /// The key from the first set variable, if the backend takes one.
    pub fn key(&self) -> Result<Option<String>> {
        let vars: Vec<&str> = if self.api_key_env.is_empty() {
            self.backend.default_key_env().into_iter().collect()
        } else {
            self.api_key_env.iter().map(String::as_str).collect()
        };
        if vars.is_empty() {
            return Ok(None);
        }
        vars.iter()
            .find_map(|v| std::env::var(v).ok().filter(|k| !k.trim().is_empty()))
            .map(|k| Some(k.trim().to_string()))
            .ok_or_else(|| anyhow!("web search: no API key in {}", vars.join(", ")))
    }
}

/// Built-in providers: DeepSeek's API, the user's Claude subscription
/// through Claude Code and their Google one through Antigravity. Anything
/// else is added in the config file.
fn presets() -> Vec<ProviderConfig> {
    vec![
        basic(
            "deepseek",
            ApiKind::Openai,
            "https://api.deepseek.com",
            "deepseek-v4-pro",
            "DEEPSEEK_API_KEY",
        ),
        // The user's Claude subscription, through their own `claude` login.
        ProviderConfig {
            context_window: 1_000_000,
            ..ProviderConfig::new("claude-code", ApiKind::ClaudeCode, "claude", "default")
        },
        // The user's Google subscription, through their own `agy` login.
        ProviderConfig {
            context_window: 1_000_000,
            ..ProviderConfig::new("antigravity", ApiKind::Antigravity, "agy", "default")
        },
        // The user's ChatGPT subscription, through their own `codex` login.
        ProviderConfig {
            context_window: 400_000,
            ..ProviderConfig::new("codex", ApiKind::Codex, "codex", "default")
        },
    ]
}

/// The folder new task worktrees go in: `AGENTEX_WORKTREES_DIR`, else
/// `worktrees_dir` in the config file (`~/` is the home folder). `None`
/// means next to the project's own folder.
pub fn worktrees_dir() -> Option<PathBuf> {
    let raw = std::env::var_os("AGENTEX_WORKTREES_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            let text = std::fs::read_to_string(config_path()).ok()?;
            toml::from_str::<FileConfig>(&text).ok()?.worktrees_dir
        })?;
    match raw.strip_prefix("~") {
        Ok(rest) => dirs::home_dir().map(|home| home.join(rest)),
        Err(_) => Some(raw),
    }
}

/// Whether agents may use the browser ([`crate::browser`]) when it is
/// installed: `browser` in the config file, on when it doesn't say. Off when
/// the file can't be read: it may be what it says.
pub fn browser_enabled() -> bool {
    browser_enabled_in(&config_path())
}

fn browser_enabled_in(path: &Path) -> bool {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) => return e.kind() == std::io::ErrorKind::NotFound,
    };
    // Only this key: a mistake in another one doesn't matter here.
    match toml::from_str::<toml::Table>(&text) {
        Ok(file) => file
            .get("browser")
            .is_none_or(|on| on.as_bool() == Some(true)),
        Err(_) => false,
    }
}

/// Whether `name` is a built-in preset.
pub fn is_preset(name: &str) -> bool {
    presets().iter().any(|p| p.name == name)
}

/// `~/.config/agentex`, or `AGENTEX_CONFIG_DIR` when set (tests use it to
/// keep the user's config out).
pub fn config_dir() -> PathBuf {
    std::env::var_os("AGENTEX_CONFIG_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            dirs::home_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".config")
                .join("agentex")
        })
}

impl Config {
    pub fn load() -> Result<Self> {
        Self::load_from(&config_path())
    }

    fn load_from(path: &Path) -> Result<Self> {
        let presets = presets();
        // DeepSeek when its key is in the environment, else the Claude subscription.
        let detected = presets
            .iter()
            .find(|p| {
                p.api_key_env
                    .iter()
                    .any(|v| std::env::var(v).is_ok_and(|k| !k.is_empty()))
            })
            .map_or_else(|| "claude-code".to_string(), |p| p.name.clone());
        let mut providers: BTreeMap<String, ProviderConfig> =
            presets.into_iter().map(|p| (p.name.clone(), p)).collect();
        let file: FileConfig = if path.exists() {
            let text = std::fs::read_to_string(path)?;
            toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?
        } else {
            FileConfig::default()
        };
        let in_file = file.providers.keys().cloned().collect();
        for (name, mut p) in file.providers {
            p.name = name.clone();
            providers.insert(name, p);
        }
        for p in providers.values_mut() {
            p.normalize_models();
        }
        let default = std::env::var("AGENTEX_PROVIDER")
            .ok()
            .or(file.default)
            .unwrap_or(detected);
        Ok(Self {
            default,
            providers,
            in_file,
            mcp_servers: file.mcp_servers,
            web_search: file.web_search.or_else(SearchApi::detect),
            followup: file.followup,
            memory: file.memory.unwrap_or(true),
            check_updates: file.check_updates.unwrap_or(true),
            keep_tasks_current: file.keep_tasks_current.unwrap_or(true),
            has_legacy_default_mode: file.default_mode.is_some(),
            migrated_default_mode: file.default_mode.as_deref().and_then(LegacyMode::parse),
            appearance: file.appearance,
            sounds: file.sounds,
            voice: file.voice,
        })
    }

    /// Notice shown when an older config file had a restrictive `default_mode`.
    pub fn migration_notice(&self) -> Option<String> {
        self.migrated_default_mode.map(LegacyMode::config_notice)
    }

    /// Removes the obsolete `default_mode` key from the user's config file,
    /// keeping the rest of the file and its comments.
    pub fn clear_legacy_default_mode() -> Result<()> {
        clear_legacy_default_mode_in(&config_path())
    }

    /// Writes `followup = "<mode>"` to the config file, keeping the rest.
    pub fn save_followup(mode: Followup) -> Result<()> {
        let path = config_path();
        let mut doc = read_doc(&path)?;
        doc["followup"] = toml_edit::value(mode.label());
        write_doc(&path, &doc)
    }

    /// Writes `memory = <on>` to the config file, keeping the rest.
    pub fn save_memory(on: bool) -> Result<()> {
        let path = config_path();
        let mut doc = read_doc(&path)?;
        doc["memory"] = toml_edit::value(on);
        write_doc(&path, &doc)
    }

    /// Writes `browser = <on>` to the config file, keeping the rest.
    pub fn save_browser(on: bool) -> Result<()> {
        save_browser_to(&config_path(), on)
    }

    /// Writes `check_updates = <on>` to the config file, keeping the rest.
    pub fn save_check_updates(on: bool) -> Result<()> {
        let path = config_path();
        let mut doc = read_doc(&path)?;
        doc["check_updates"] = toml_edit::value(on);
        write_doc(&path, &doc)
    }

    /// Writes the `[sounds]` table to the config file, keeping the rest.
    pub fn save_sounds(sounds: &Sounds) -> Result<()> {
        save_sounds_to(&config_path(), sounds)
    }

    /// Writes the `[voice]` table to the config file, keeping the rest.
    pub fn save_voice(voice: &Voice) -> Result<()> {
        save_voice_to(&config_path(), voice)
    }

    /// Writes `appearance = "<look>"` to the config file, keeping the rest.
    pub fn save_appearance(look: Appearance) -> Result<()> {
        let path = config_path();
        let mut doc = read_doc(&path)?;
        doc["appearance"] = toml_edit::value(look.label());
        write_doc(&path, &doc)
    }

    /// Writes `p` to the config file as `[providers.<name>]`, replacing any
    /// entry of that name, and makes it the default when `make_default`.
    /// The rest of the file, comments included, is kept. A default model
    /// that is not enabled becomes the first enabled one (see
    /// [`Unlisted::Coerce`]): this is the provider form's save, where the
    /// user picks from the enabled list.
    pub fn save_provider(p: &ProviderConfig, make_default: bool) -> Result<()> {
        save_provider_to(&config_path(), p, make_default, Unlisted::Coerce)
    }

    /// Saves `effort` as provider `name`'s reasoning effort, keeping its
    /// configured model and everything else of the entry.
    pub fn save_effort(name: &str, effort: Option<&str>) -> Result<()> {
        save_effort_to(&config_path(), name, effort)
    }

    /// Makes `p` (with its model) the default for new sessions: writes
    /// `default`, and the provider's entry only when its model changed. The
    /// provider's saved effort stays: only [`Self::save_effort`] changes it.
    pub fn save_selection(p: &ProviderConfig) -> Result<()> {
        save_selection_to(&config_path(), p)
    }

    /// Makes a chat's provider and model what new chats start on: the last
    /// model used. Its effort is the chat's alone. Writes only what changed, and nothing while
    /// `AGENTEX_PROVIDER` or `AGENTEX_MODEL` override the file.
    pub fn save_last_used(p: &ProviderConfig) -> Result<()> {
        if ["AGENTEX_PROVIDER", "AGENTEX_MODEL"]
            .iter()
            .any(|v| std::env::var_os(v).is_some_and(|v| !v.is_empty()))
        {
            return Ok(());
        }
        save_last_used_to(&config_path(), p)
    }

    /// Removes `[providers.<name>]` from the config file and its Keychain
    /// key. A preset goes back to its built-in settings.
    pub fn remove_provider(name: &str) -> Result<()> {
        remove_provider_from(&config_path(), name)?;
        keychain::delete(name)
    }

    /// Whether `default` names a provider that exists: without one, a
    /// provider that is saved becomes the default for new sessions.
    pub fn has_default(&self) -> bool {
        self.providers.contains_key(&self.default)
    }

    /// Looks up a provider; `AGENTEX_MODEL` overrides its model.
    pub fn provider(&self, name: Option<&str>) -> Result<ProviderConfig> {
        let name = name.unwrap_or(&self.default);
        let mut p = self.providers.get(name).cloned().ok_or_else(|| {
            let known: Vec<&str> = self.providers.keys().map(String::as_str).collect();
            anyhow!("unknown provider '{name}' (known: {})", known.join(", "))
        })?;
        if let Ok(model) = std::env::var("AGENTEX_MODEL")
            && !model.is_empty()
        {
            p.model = model;
        }
        Ok(p)
    }
}

/// How a request authenticates.
pub enum Credential {
    ApiKey(String),
    Bearer(String),
}

impl ProviderConfig {
    /// Whether it runs on a subscription engine (Claude Code, Antigravity),
    /// which signs in on its own, rather than an API with a key.
    pub fn is_subscription(&self) -> bool {
        self.api.is_engine()
    }

    /// The models enabled for this provider, in order. A provider with no
    /// list (a config file written before there was one) offers its default
    /// model alone; an engine offers its own aliases.
    pub fn enabled_models(&self) -> Vec<ModelEntry> {
        if !self.models.is_empty() {
            return self.models.clone();
        }
        if self.api == ApiKind::ClaudeCode {
            return crate::claude_code::MODELS
                .iter()
                .map(|id| ModelEntry::new(id))
                .collect();
        }
        if self.api == ApiKind::Antigravity {
            return crate::antigravity::MODELS
                .iter()
                .map(|id| ModelEntry::new(id))
                .collect();
        }
        if self.api == ApiKind::Codex {
            return crate::codex::MODELS
                .iter()
                .map(|id| ModelEntry::new(id))
                .collect();
        }
        if self.model.trim().is_empty() {
            return Vec::new();
        }
        vec![ModelEntry::new(&self.model)]
    }

    /// Whether `id` is enabled for this provider.
    pub fn has_model(&self, id: &str) -> bool {
        self.enabled_models().iter().any(|m| m.id == id)
    }

    /// Drops blank and repeated entries from the enabled list.
    pub fn clean_models(&mut self) {
        let mut seen = BTreeSet::new();
        self.models
            .retain(|m| !m.id.trim().is_empty() && seen.insert(m.id.clone()));
    }

    /// Makes the default model agree with the enabled list: blank and
    /// repeated entries go, and a default that is not enabled becomes the
    /// first enabled model. The list itself is left to
    /// [`Self::enabled_models`], so a provider that has none stays without.
    pub fn normalize_models(&mut self) {
        self.clean_models();
        if !self.models.is_empty() && !self.models.iter().any(|m| m.id == self.model) {
            self.model = self.models[0].id.clone();
        }
    }

    /// The models to offer for it: the ones the user enabled (see
    /// [`Self::enabled_models`]).
    pub fn offered_models(&self) -> Vec<String> {
        self.enabled_models().into_iter().map(|m| m.id).collect()
    }

    /// Whether a key could come from somewhere, without running a command
    /// or reading the Keychain. A subscription needs none.
    pub fn has_key_source(&self) -> bool {
        self.is_subscription()
            || self.api_key.as_ref().is_some_and(|k| !k.trim().is_empty())
            || self.keychain
            || self.api_key_cmd.is_some()
            || self
                .api_key_env
                .iter()
                .any(|v| std::env::var(v).is_ok_and(|k| !k.trim().is_empty()))
    }

    pub(crate) fn stored_credential(&self) -> Result<Option<Credential>> {
        if let Some(k) = self.api_key.as_ref().filter(|k| !k.trim().is_empty()) {
            return Ok(Some(Credential::ApiKey(k.trim().to_string())));
        }
        for var in &self.api_key_env {
            if let Ok(v) = std::env::var(var)
                && !v.trim().is_empty()
            {
                // ANTHROPIC_AUTH_TOKEN is a bearer token, everything else is a key.
                return Ok(Some(if var.ends_with("AUTH_TOKEN") {
                    Credential::Bearer(v)
                } else {
                    Credential::ApiKey(v)
                }));
            }
        }
        if self.keychain
            && let Some(k) = keychain::get(&self.name)?
        {
            return Ok(Some(Credential::ApiKey(k)));
        }
        Ok(None)
    }

    pub fn credential(&self) -> Result<Credential> {
        if let Some(credential) = self.stored_credential()? {
            return Ok(credential);
        }
        if let Some(cmd) = &self.api_key_cmd
            && let Ok(out) = std::process::Command::new("sh").arg("-c").arg(cmd).output()
        {
            let token = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if out.status.success() && !token.is_empty() {
                return Ok(Credential::Bearer(token));
            }
        }
        self.missing_credential()
    }

    pub(crate) fn missing_credential(&self) -> Result<Credential> {
        let mut sources: Vec<String> = self.api_key_env.clone();
        if self.keychain {
            sources.push("a key in the Keychain".into());
        }
        if sources.is_empty() {
            bail!(
                "no credentials for provider '{}': add an API key in Settings",
                self.name
            )
        }
        bail!(
            "no credentials for provider '{}': set {}",
            self.name,
            sources.join(" or ")
        )
    }
}

fn config_path() -> PathBuf {
    config_dir().join("config.toml")
}

fn save_browser_to(path: &Path, on: bool) -> Result<()> {
    let mut doc = read_doc(path)?;
    doc["browser"] = toml_edit::value(on);
    write_doc(path, &doc)
}

fn save_sounds_to(path: &Path, sounds: &Sounds) -> Result<()> {
    let mut doc = read_doc(path)?;
    if !doc.contains_table("sounds") {
        doc["sounds"] = toml_edit::table();
    }
    let t = &mut doc["sounds"];
    t["enabled"] = toml_edit::value(sounds.enabled);
    t["done"] = toml_edit::value(sounds.done.as_str());
    t["attention"] = toml_edit::value(sounds.attention.as_str());
    t["failed"] = toml_edit::value(sounds.failed.as_str());
    write_doc(path, &doc)
}

fn save_voice_to(path: &Path, voice: &Voice) -> Result<()> {
    let mut doc = read_doc(path)?;
    if !doc.contains_table("voice") {
        doc["voice"] = toml_edit::table();
    }
    let t = &mut doc["voice"];
    t["speak"] = toml_edit::value(voice.speak);
    t["language"] = toml_edit::value(voice.language.key());
    if let Some(t) = t.as_table_like_mut() {
        // Who read the replies, when there was a choice.
        t.remove("name");
    }
    t["least_level_db"] = toml_edit::value(voice.least_level() as i64);
    t["end_silence_ms"] = toml_edit::value(voice.end_silence_ms as i64);
    write_doc(path, &doc)
}

/// Keys and tables older versions wrote that nothing reads any more:
/// per-agent models (`[agents]`), subagent caps (`[limits]`), and
/// `default_mode` (Full access is now the only mode). A config that has them
/// loads (they are ignored, and a restrictive `default_mode` surfaces a
/// migration notice), and the next save drops them.
const OBSOLETE: &[&str] = &["agents", "limits", "default_mode"];

fn clear_legacy_default_mode_in(path: &Path) -> Result<()> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .with_context(|| format!("parsing {}", path.display()))?;
    if doc.remove("default_mode").is_some() {
        write_doc(path, &doc)?;
    }
    Ok(())
}

fn save_effort_to(path: &Path, name: &str, effort: Option<&str>) -> Result<()> {
    let mut p = Config::load_from(path)?
        .providers
        .get(name)
        .cloned()
        .ok_or_else(|| anyhow!("unknown provider '{name}'"))?;
    p.effort = effort.map(str::to_string);
    save_provider_to(path, &p, false, Unlisted::Keep)
}

fn save_selection_to(path: &Path, p: &ProviderConfig) -> Result<()> {
    let configured = Config::load_from(path)?.providers.remove(&p.name);
    if configured.as_ref().is_some_and(|c| c.model == p.model) {
        let mut doc = read_doc(path)?;
        doc["default"] = toml_edit::value(p.name.as_str());
        write_doc(path, &doc)
    } else {
        // `/model provider/other-id` may name a model the list does not
        // have: it is kept and enabled, not replaced.
        let p = ProviderConfig {
            effort: configured.and_then(|c| c.effort),
            ..p.clone()
        };
        save_provider_to(path, &p, true, Unlisted::Keep)
    }
}

fn save_last_used_to(path: &Path, p: &ProviderConfig) -> Result<()> {
    let config = Config::load_from(path)?;
    let saved = config.providers.get(&p.name);
    if config.default != p.name || saved.is_none_or(|s| s.model != p.model) {
        save_selection_to(path, p)?;
    }
    Ok(())
}

/// Reads a config file for editing, without the [`OBSOLETE`] tables.
pub(crate) fn read_doc(path: &Path) -> Result<toml_edit::DocumentMut> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .with_context(|| format!("parsing {}", path.display()))?;
    for key in OBSOLETE {
        doc.remove(key);
    }
    Ok(doc)
}

/// Writes through a temporary file so a crash never leaves half a config.
pub(crate) fn write_doc(path: &Path, doc: &toml_edit::DocumentMut) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, doc.to_string())?;
    std::fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))
}

/// What a save does with a default model that is not among the enabled
/// ones. A provider without a list is never touched: it offers its model
/// alone (or an engine's aliases), which is what it always did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unlisted {
    /// Make the first enabled model the default: the provider form, where
    /// the user picks from the enabled list.
    Coerce,
    /// Keep the model and enable it: a `/model` or effort switch, which
    /// may name a model the list does not have.
    Keep,
}

fn save_provider_to(
    path: &Path,
    p: &ProviderConfig,
    make_default: bool,
    unlisted: Unlisted,
) -> Result<()> {
    if p.name.trim().is_empty() {
        bail!("the provider needs a name");
    }
    if p.base_url.trim().is_empty() {
        bail!("the provider needs a base URL");
    }
    let mut p = p.clone();
    p.clean_models();
    if p.models.is_empty() {
        // No list: the model is what the provider offers.
        if p.model.trim().is_empty() {
            bail!("the provider needs at least one enabled model");
        }
    } else {
        let listed = p.models.iter().any(|m| m.id == p.model);
        match (listed, unlisted) {
            (true, _) => {}
            (false, Unlisted::Coerce) => p.model = p.models[0].id.clone(),
            (false, Unlisted::Keep) => p.models.push(ModelEntry::new(&p.model)),
        }
    }
    let p = &p;
    let mut doc = read_doc(path)?;
    let entry: toml_edit::DocumentMut = toml::to_string(p)?.parse()?;
    let mut table = entry.as_table().clone();
    table.set_implicit(false);
    let providers = doc
        .entry("providers")
        .or_insert_with(|| {
            let mut t = toml_edit::Table::new();
            t.set_implicit(true);
            toml_edit::Item::Table(t)
        })
        .as_table_mut()
        .ok_or_else(|| anyhow!("`providers` in {} is not a table", path.display()))?;
    match providers
        .get_mut(&p.name)
        .and_then(toml_edit::Item::as_table_mut)
    {
        // Keep the entry's place and comments; replace its values.
        Some(existing) => {
            existing.retain(|k, _| table.contains_key(k));
            for (k, v) in table.iter() {
                match existing.get_mut(k) {
                    Some(old) => *old = v.clone(),
                    None => {
                        existing.insert(k, v.clone());
                    }
                }
            }
        }
        None => {
            providers.insert(&p.name, toml_edit::Item::Table(table));
        }
    }
    if make_default {
        doc["default"] = toml_edit::value(p.name.as_str());
    }
    write_doc(path, &doc)
}

fn remove_provider_from(path: &Path, name: &str) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let mut doc = read_doc(path)?;
    if let Some(providers) = doc
        .get_mut("providers")
        .and_then(toml_edit::Item::as_table_mut)
    {
        providers.remove(name);
    }
    if doc.get("default").and_then(toml_edit::Item::as_str) == Some(name) && !is_preset(name) {
        doc.remove("default");
    }
    write_doc(path, &doc)
}

/// API keys in the macOS Keychain, service `agentex`, account = provider name.
pub mod keychain {
    use anyhow::{Context, Result};

    const SERVICE: &str = "agentex";

    pub fn get(provider: &str) -> Result<Option<String>> {
        match keyring::Entry::new(SERVICE, provider)?.get_password() {
            Ok(k) => Ok(Some(k)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(e).with_context(|| format!("reading the Keychain key for '{provider}'")),
        }
    }

    pub fn set(provider: &str, key: &str) -> Result<()> {
        keyring::Entry::new(SERVICE, provider)?
            .set_password(key)
            .with_context(|| format!("saving the Keychain key for '{provider}'"))
    }

    pub fn delete(provider: &str) -> Result<()> {
        match keyring::Entry::new(SERVICE, provider)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(e).with_context(|| format!("deleting the Keychain key for '{provider}'")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("agentex-config-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("config.toml")
    }

    #[test]
    fn an_old_config_with_agents_and_limits_loads_and_drops_them_on_save() {
        let old = "# mine\nmemory = false\n[agents.general-purpose]\nmodel = \"deepseek/deepseek-v4-pro\"\neffort = \"high\"\n[agents.reviewer]\nmodel = \"claude-code/opus\"\n[limits]\nmax_concurrent_subagents = 2\n";
        let file: FileConfig = toml::from_str(old).unwrap();
        assert_eq!(file.memory, Some(false));
        let path = tmp("obsolete");
        std::fs::write(&path, old).unwrap();
        let mut doc = read_doc(&path).unwrap();
        doc["memory"] = toml_edit::value(true);
        write_doc(&path, &doc).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "# mine\nmemory = true\n"
        );
    }

    #[test]
    fn sounds_default_and_round_trip() {
        let file: FileConfig = toml::from_str("").unwrap();
        assert_eq!(file.sounds, Sounds::default());
        let file: FileConfig = toml::from_str("[sounds]\ndone = \"Hero\"\n").unwrap();
        assert_eq!(file.sounds.done, "Hero");
        assert!(file.sounds.enabled);
        assert_eq!(file.sounds.attention, "Ping");

        let path = tmp("sounds");
        std::fs::write(&path, "# mine\nmemory = false\n").unwrap();
        let sounds = Sounds {
            enabled: false,
            failed: "none".into(),
            ..Sounds::default()
        };
        save_sounds_to(&path, &sounds).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("# mine") && text.contains("memory = false"),
            "{text}"
        );
        let file: FileConfig = toml::from_str(&text).unwrap();
        assert_eq!(file.sounds, sounds);
    }

    #[test]
    fn voice_defaults_only_fill_missing_fields() {
        for (text, level, pause) in [
            ("", -40, 1500),
            ("[voice]\nleast_level_db = -45", -45, 1500),
            ("[voice]\nend_silence_ms = 1000", -40, 1000),
            (
                "[voice]\nleast_level_db = -45\nend_silence_ms = 1000",
                -45,
                1000,
            ),
        ] {
            let file: FileConfig = toml::from_str(text).unwrap();
            assert_eq!(file.voice.least_level(), level, "{text}");
            assert_eq!(file.voice.end_silence().as_millis(), pause, "{text}");
        }
    }

    #[test]
    fn voice_round_trip() {
        let path = tmp("voice");
        std::fs::write(&path, "# mine\nmemory = false\n").unwrap();
        let voice = Voice {
            language: VoiceLanguage::English,
            speak: false,
            end_silence_ms: 2500,
            least_level_db: -38,
        };
        save_voice_to(&path, &voice).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("# mine") && text.contains("memory = false"),
            "{text}"
        );
        let file: FileConfig = toml::from_str(&text).unwrap();
        assert_eq!(file.voice, voice);

        // Typed by hand, it stays usable.
        let typed = |ms| Voice {
            end_silence_ms: ms,
            ..Voice::default()
        };
        assert_eq!(typed(0).end_silence().as_millis(), 300);
        assert_eq!(typed(60_000).end_silence().as_millis(), 5000);
    }

    #[test]
    fn a_leftover_voice_name_is_ignored_and_dropped() {
        for name in ["\"default\"", "\"george\"", "\"nobody\"", "3", "[]"] {
            let path = tmp("voice-name");
            let text = format!("[voice]\nname = {name}\nspeak = false # quiet\n");
            std::fs::write(&path, text).unwrap();
            let voice = Config::load_from(&path).unwrap().voice;
            assert_eq!(
                voice,
                Voice {
                    speak: false,
                    ..Voice::default()
                }
            );
            save_voice_to(&path, &voice).unwrap();
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(!text.contains("name"), "{text}");
            assert_eq!(Config::load_from(&path).unwrap().voice, voice);
        }
    }

    #[test]
    fn image_support_by_model() {
        let supports =
            |model: &str| ProviderConfig::new("p", ApiKind::Openai, "u", model).supports_images();
        assert!(supports("claude-opus-5-5"));
        assert!(supports("gpt-5"));
        assert!(!supports("deepseek-v4-pro"));
        assert!(!supports("deepseek/deepseek-chat"));
        assert!(!supports("GLM-5.4"));
        assert!(supports("glm-4.6v"));
        assert!(supports("GLM-5V-Turbo"));
        let mut p = ProviderConfig::new("p", ApiKind::Openai, "u", "deepseek-v4-pro");
        p.images = Some(true);
        assert!(p.supports_images());
        let p: ProviderConfig =
            toml::from_str("api = \"openai\"\nbase_url = \"u\"\nmodel = \"m\"\nimages = false\n")
                .unwrap();
        assert!(!p.supports_images());
    }

    #[test]
    fn web_search_settings() {
        let native = |api, url: &str| ProviderConfig::new("p", api, url, "m").native_web_search();
        assert!(native(ApiKind::Anthropic, "https://api.anthropic.com"));
        assert!(!native(
            ApiKind::Anthropic,
            "https://api.deepseek.com/anthropic"
        ));
        assert!(!native(ApiKind::Openai, "https://api.anthropic.com"));
        let mut p = ProviderConfig::new("p", ApiKind::Anthropic, "http://proxy", "m");
        p.web_search = Some(true);
        assert!(p.native_web_search());

        let file: FileConfig = toml::from_str(
            "[web_search]\nbackend = \"searxng\"\nbase_url = \"http://localhost:8888\"\n",
        )
        .unwrap();
        let api = file.web_search.unwrap();
        assert_eq!(api.backend, SearchBackend::Searxng);
        assert_eq!(api.key().unwrap(), None);
        let brave = SearchApi {
            backend: SearchBackend::Brave,
            base_url: None,
            api_key_env: vec!["AGENTEX_TEST_UNSET_KEY".into()],
        };
        assert!(brave.key().is_err());
    }

    #[test]
    fn save_keeps_comments_and_other_entries() {
        let path = tmp("save");
        std::fs::write(
            &path,
            "# my config\ndefault = \"zai\"\n\n[providers.zai]\n# keep me\napi = \"anthropic\"\nbase_url = \"u\"\nmodel = \"old\"\n",
        )
        .unwrap();
        let mut p = ProviderConfig::new("zai", ApiKind::Anthropic, "u", "new");
        p.api_key_env = vec!["ZAI_API_KEY".into()];
        save_provider_to(&path, &p, false, Unlisted::Coerce).unwrap();
        let mut local = ProviderConfig::new("local", ApiKind::Openai, "http://localhost:1/v1", "m");
        local.keychain = true;
        local.api_key = Some("secret".into());
        save_provider_to(&path, &local, true, Unlisted::Coerce).unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.starts_with("# my config\ndefault = \"local\""),
            "{text}"
        );
        assert!(text.contains("# keep me"), "{text}");
        assert!(
            !text.contains("secret"),
            "the in-memory key must never be written: {text}"
        );
        let file: FileConfig = toml::from_str(&text).unwrap();
        assert_eq!(file.default.as_deref(), Some("local"));
        assert_eq!(file.providers["zai"].model, "new");
        assert_eq!(file.providers["zai"].api_key_env, ["ZAI_API_KEY"]);
        assert!(file.providers["local"].keychain);
        assert_eq!(file.providers["local"].api, ApiKind::Openai);

        remove_provider_from(&path, "local").unwrap();
        let file: FileConfig = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(file.default, None);
        assert!(!file.providers.contains_key("local"));
        assert!(file.providers.contains_key("zai"));
    }

    #[test]
    fn save_creates_the_file() {
        let path = tmp("create");
        let _ = std::fs::remove_file(&path);
        let p = ProviderConfig::new("x", ApiKind::Openai, "http://h", "m");
        save_provider_to(&path, &p, true, Unlisted::Coerce).unwrap();
        let file: FileConfig = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(file.default.as_deref(), Some("x"));
        assert_eq!(file.providers["x"].base_url, "http://h");
    }

    #[test]
    fn the_browser_is_on_until_turned_off() {
        let path = tmp("browser");
        let _ = std::fs::remove_file(&path);
        assert!(browser_enabled_in(&path));
        std::fs::write(&path, "# mine\nmemory = false\n").unwrap();
        assert!(browser_enabled_in(&path));
        save_browser_to(&path, false).unwrap();
        assert!(!browser_enabled_in(&path));
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, "# mine\nmemory = false\nbrowser = false\n");
        // A mistake elsewhere doesn't turn it back on.
        for text in ["browser = false\nmemory = 3\n", "browser = false\nx = \n"] {
            std::fs::write(&path, text).unwrap();
            assert!(!browser_enabled_in(&path), "{text}");
        }
        std::fs::write(&path, "").unwrap();
        save_browser_to(&path, true).unwrap();
        assert!(browser_enabled_in(&path));
    }

    #[test]
    fn in_memory_key_wins() {
        let mut p = ProviderConfig::new("x", ApiKind::Openai, "http://h", "m");
        assert!(p.credential().is_err());
        p.api_key = Some(" k ".into());
        assert!(matches!(p.credential().unwrap(), Credential::ApiKey(k) if k == "k"));
    }

    #[test]
    fn models_round_trip() {
        let path = tmp("models");
        let _ = std::fs::remove_file(&path);
        let mut p = ProviderConfig::new("x", ApiKind::Openai, "http://h", "b");
        p.models = vec![
            ModelEntry::named("b", Some(" B model ")),
            ModelEntry::new("a"),
            ModelEntry::named("c", Some("  ")),
            ModelEntry::new("a"),
            ModelEntry::new(" "),
        ];
        save_provider_to(&path, &p, false, Unlisted::Coerce).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let file: FileConfig = toml::from_str(&text).unwrap();
        let saved = &file.providers["x"];
        assert_eq!(
            saved.models,
            [
                ModelEntry::named("b", Some("B model")),
                ModelEntry::new("a"),
                ModelEntry::new("c"),
            ],
            "{text}"
        );
        assert_eq!(saved.model, "b", "the default stays the configured one");
        assert_eq!(saved.offered_models(), ["b", "a", "c"]);
        assert!(saved.has_model("c") && !saved.has_model("z"));

        // A default that is not enabled becomes the first enabled model.
        p.model = "gone".into();
        save_provider_to(&path, &p, false, Unlisted::Coerce).unwrap();
        let file: FileConfig = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(file.providers["x"].model, "b");

        // Nothing enabled: no provider.
        let mut empty = ProviderConfig::new("y", ApiKind::Openai, "http://h", "");
        empty.models = vec![ModelEntry::new(" ")];
        assert_eq!(
            save_provider_to(&path, &empty, false, Unlisted::Coerce)
                .unwrap_err()
                .to_string(),
            "the provider needs at least one enabled model"
        );
        assert!(
            !std::fs::read_to_string(&path)
                .unwrap()
                .contains("providers.y")
        );
    }

    #[test]
    fn a_config_without_models_offers_its_model() {
        let p: ProviderConfig =
            toml::from_str("api = \"openai\"\nbase_url = \"u\"\nmodel = \"m\"\n").unwrap();
        assert!(p.models.is_empty());
        assert_eq!(p.enabled_models(), [ModelEntry::new("m")]);
        assert_eq!(p.offered_models(), ["m"]);

        // An engine without a list offers its own aliases.
        let mut p: ProviderConfig =
            toml::from_str("api = \"claude-code\"\nbase_url = \"claude\"\nmodel = \"opus\"\n")
                .unwrap();
        p.name = "claude-code".into();
        assert_eq!(p.offered_models(), crate::claude_code::MODELS);

        // Saving such a provider leaves the file without a list.
        let path = tmp("legacy");
        let _ = std::fs::remove_file(&path);
        save_provider_to(&path, &p, false, Unlisted::Coerce).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("models"), "{text}");
        assert_eq!(
            toml::from_str::<FileConfig>(&text).unwrap().providers["claude-code"].model,
            "opus"
        );
    }

    #[test]
    fn saving_a_provider_leaves_the_default_alone() {
        let path = tmp("default-provider");
        std::fs::write(
            &path,
            "default = \"zai\"\n\n[providers.zai]\napi = \"anthropic\"\nbase_url = \"u\"\nmodel = \"m\"\n",
        )
        .unwrap();
        let p = ProviderConfig::new("new", ApiKind::Openai, "http://h", "m");

        // A default provider exists: saving another one keeps it.
        save_provider_to(&path, &p, false, Unlisted::Coerce).unwrap();
        let file: FileConfig = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(file.default.as_deref(), Some("zai"));
        assert!(file.providers.contains_key("new"));

        // None exists: the saved provider becomes the default.
        save_provider_to(&path, &p, true, Unlisted::Coerce).unwrap();
        let file: FileConfig = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(file.default.as_deref(), Some("new"));

        let config = |default: &str| Config {
            default: default.into(),
            providers: [(
                "zai".to_string(),
                ProviderConfig::new("zai", ApiKind::Anthropic, "u", "m"),
            )]
            .into_iter()
            .collect(),
            in_file: BTreeSet::new(),
            mcp_servers: BTreeMap::new(),
            web_search: None,
            followup: Default::default(),
            memory: true,
            appearance: Default::default(),
            check_updates: true,
            keep_tasks_current: true,
            has_legacy_default_mode: false,
            migrated_default_mode: None,
            sounds: Default::default(),
            voice: Default::default(),
        };
        assert!(config("zai").has_default());
        assert!(!config("gone").has_default());
    }

    #[test]
    fn legacy_default_mode_migrates_and_clears_cleanly() {
        let path = tmp("legacy-default-mode");
        std::fs::write(
            &path,
            "default_mode = \"ask\"\n# keep comment\nmemory = false\n",
        )
        .unwrap();
        let loaded = Config::load_from(&path).unwrap();
        assert!(loaded.has_legacy_default_mode);
        assert_eq!(loaded.migrated_default_mode, Some(LegacyMode::Ask));
        let notice = loaded.migration_notice().unwrap();
        assert!(
            notice.contains("Ask before changes") && notice.contains("Full access"),
            "{notice}"
        );

        clear_legacy_default_mode_in(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# keep comment"), "{text}");
        assert!(text.contains("memory = false"), "{text}");
        assert!(!text.contains("default_mode"), "{text}");

        let reloaded = Config::load_from(&path).unwrap();
        assert!(!reloaded.has_legacy_default_mode);
        assert_eq!(reloaded.migrated_default_mode, None);
        assert!(reloaded.migration_notice().is_none());

        // Bypass does not report an access expansion.
        std::fs::write(&path, "default_mode = \"bypass\"\n").unwrap();
        let bypass = Config::load_from(&path).unwrap();
        assert!(bypass.has_legacy_default_mode);
        assert_eq!(bypass.migrated_default_mode, None);
        assert!(bypass.migration_notice().is_none());
    }

    #[test]
    fn the_last_model_used_is_what_new_chats_start_on() {
        let path = tmp("last-used");
        let _ = std::fs::remove_file(&path);
        let mut a = ProviderConfig::new("a", ApiKind::Openai, "http://a", "a1");
        a.models = vec![ModelEntry::new("a1")];
        let mut b = ProviderConfig::new("b", ApiKind::Anthropic, "http://b", "b1");
        b.models = vec![ModelEntry::new("b1"), ModelEntry::new("b2")];
        save_provider_to(&path, &a, true, Unlisted::Keep).unwrap();
        save_provider_to(&path, &b, false, Unlisted::Keep).unwrap();
        let start = |path: &Path| Config::load_from(path).unwrap().provider(None).unwrap();
        assert_eq!(start(&path).name, "a");

        // A chat on b's other model, with an effort of its own.
        let chat = ProviderConfig {
            model: "b2".into(),
            effort: Some("high".into()),
            ..b.clone()
        };
        save_last_used_to(&path, &chat).unwrap();
        let next = start(&path);
        assert_eq!(
            (
                next.name.as_str(),
                next.model.as_str(),
                next.effort.as_deref()
            ),
            ("b", "b2", None),
            "the chat's effort isn't saved"
        );
        // Used again as it is: nothing to write.
        let text = std::fs::read_to_string(&path).unwrap();
        save_last_used_to(&path, &chat).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);

        // Back to a chat on a.
        save_last_used_to(&path, &a).unwrap();
        assert_eq!(start(&path).model, "a1");
        assert_eq!(Config::load_from(&path).unwrap().providers["b"].model, "b2");
    }

    #[test]
    fn only_an_explicit_change_saves_the_effort() {
        let path = tmp("saved-effort");
        let _ = std::fs::remove_file(&path);
        let mut p = ProviderConfig::new("a", ApiKind::Codex, "codex", "a1");
        p.models = vec![ModelEntry::new("a1"), ModelEntry::new("a2")];
        save_provider_to(&path, &p, true, Unlisted::Keep).unwrap();
        // `/effort medium`.
        save_effort_to(&path, "a", Some("medium")).unwrap();
        let saved = || Config::load_from(&path).unwrap().provider(None).unwrap();
        assert_eq!(saved().effort.as_deref(), Some("medium"));
        // A prompt in an old `high` chat, or a switch of model there: on the
        // saved model, then on another.
        for model in ["a1", "a2"] {
            let chat = ProviderConfig {
                model: model.into(),
                effort: Some("high".into()),
                ..p.clone()
            };
            save_last_used_to(&path, &chat).unwrap();
            save_selection_to(&path, &chat).unwrap();
            let next = saved();
            assert_eq!(
                (next.model.as_str(), next.effort.as_deref()),
                (model, Some("medium"))
            );
        }
    }

    #[test]
    fn a_switch_keeps_the_chats_effort_or_the_nearest() {
        let to = |api, from, effort: Option<&str>| {
            let mut chat = ProviderConfig::new("from", from, "x", "m");
            chat.effort = effort.map(String::from);
            let mut next = ProviderConfig::new("to", api, "x", "m");
            next.effort = Some("high".into());
            next.with_effort_of(&chat).effort
        };
        use ApiKind::{Antigravity, ClaudeCode, Codex};
        for (from, api, effort, want) in [
            (Codex, ClaudeCode, "medium", "medium"),
            (Codex, ClaudeCode, "none", "low"),
            (Codex, ClaudeCode, "minimal", "low"),
            (Codex, Antigravity, "minimal", "low"),
            (ClaudeCode, Codex, "max", "xhigh"),
            (ClaudeCode, Antigravity, "max", "xhigh"),
            (ClaudeCode, Codex, "low", "low"),
            (Antigravity, ClaudeCode, "medium", "medium"),
            (Antigravity, Codex, "xhigh", "xhigh"),
        ] {
            assert_eq!(
                to(api, from, Some(effort)).as_deref(),
                Some(want),
                "{from:?} {effort} to {api:?}"
            );
        }
        // None to keep: the provider's saved one.
        assert_eq!(to(ClaudeCode, Codex, None).as_deref(), Some("high"));
        // One set by hand that no API is known to take goes no further.
        assert_eq!(to(Codex, Codex, Some("ultra")).as_deref(), Some("ultra"));
        assert_eq!(to(ClaudeCode, Codex, Some("ultra")), None);
        // A provider without effort levels gets none.
        assert_eq!(nearest_effort(&[], "high"), None);
    }

    #[test]
    fn a_switch_keeps_and_enables_an_unlisted_model() {
        // What `/model x/other-id` saves: `save_selection`'s write.
        let path = tmp("unlisted");
        let _ = std::fs::remove_file(&path);
        let mut p = ProviderConfig::new("x", ApiKind::Openai, "http://h", "a");
        p.models = vec![ModelEntry::new("a"), ModelEntry::named("b", Some("B"))];
        p.model = "other-id".into();
        save_provider_to(&path, &p, true, Unlisted::Keep).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let file: FileConfig = toml::from_str(&text).unwrap();
        let saved = &file.providers["x"];
        assert_eq!(
            saved.model, "other-id",
            "the selected model is kept: {text}"
        );
        assert_eq!(
            saved.models,
            [
                ModelEntry::new("a"),
                ModelEntry::named("b", Some("B")),
                ModelEntry::new("other-id"),
            ],
            "it is enabled, not replaced: {text}"
        );
        assert_eq!(file.default.as_deref(), Some("x"));

        // The form's save still takes the first enabled model instead.
        save_provider_to(&path, &p, false, Unlisted::Coerce).unwrap();
        let file: FileConfig = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(file.providers["x"].model, "a");
    }

    #[test]
    fn a_provider_without_a_list_keeps_its_model() {
        // What `/effort` (and an Agents effort change) saves for a legacy
        // provider: an engine's full model id is not one of its aliases, and
        // must not become one.
        let path = tmp("no-list");
        let _ = std::fs::remove_file(&path);
        let mut p: ProviderConfig = toml::from_str(
            "api = \"claude-code\"\nbase_url = \"claude\"\nmodel = \"claude-opus-4-5\"\n",
        )
        .unwrap();
        p.name = "claude-code".into();
        p.effort = Some("high".into());
        for unlisted in [Unlisted::Keep, Unlisted::Coerce] {
            save_provider_to(&path, &p, false, unlisted).unwrap();
            let text = std::fs::read_to_string(&path).unwrap();
            let saved = &toml::from_str::<FileConfig>(&text).unwrap().providers["claude-code"];
            assert_eq!(saved.model, "claude-opus-4-5", "{text}");
            assert!(saved.models.is_empty(), "{text}");
            assert_eq!(saved.effort.as_deref(), Some("high"));
        }
    }
}
