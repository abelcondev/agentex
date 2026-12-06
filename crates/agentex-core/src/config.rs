//! Provider configuration. Built-in presets can be overridden or extended in
//! `~/.config/agentex/config.toml`.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ApiKind {
    /// Anthropic Messages API (`POST {base_url}/v1/messages`).
    Anthropic,
    /// OpenAI-compatible Chat Completions (`POST {base_url}/chat/completions`).
    Openai,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProviderConfig {
    #[serde(skip)]
    pub name: String,
    pub api: ApiKind,
    pub base_url: String,
    pub model: String,
    /// Environment variables tried in order for the API key.
    #[serde(default)]
    pub api_key_env: Vec<String>,
    /// Shell command whose stdout is used as a bearer token when no key is set.
    #[serde(default)]
    pub api_key_cmd: Option<String>,
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u32,
    /// Context window in tokens; history is compacted as it gets close.
    #[serde(default = "default_context_window")]
    pub context_window: u64,
    /// Anthropic only: send `thinking: {type: "adaptive", display: "summarized"}`.
    #[serde(default)]
    pub thinking: bool,
    /// Anthropic only: `output_config.effort` (low | medium | high | xhigh | max).
    #[serde(default)]
    pub effort: Option<String>,
    /// Anthropic only: top-level automatic prompt caching.
    #[serde(default)]
    pub prompt_cache: bool,
    /// Anthropic only: `eager_input_streaming` on tool definitions.
    #[serde(default)]
    pub eager_tools: bool,
    /// Anthropic only: server-side refusal fallbacks (`fallbacks: "default"`).
    #[serde(default)]
    pub fallbacks: bool,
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
}

#[derive(Clone, Debug)]
pub struct Config {
    pub default: String,
    pub providers: BTreeMap<String, ProviderConfig>,
}

/// A plain provider: no Anthropic-only extras.
fn basic(name: &str, api: ApiKind, base_url: &str, model: &str, key_env: &str) -> ProviderConfig {
    ProviderConfig {
        name: name.into(),
        api,
        base_url: base_url.into(),
        model: model.into(),
        api_key_env: vec![key_env.into()],
        api_key_cmd: None,
        max_tokens: 32_000,
        context_window: default_context_window(),
        thinking: false,
        effort: None,
        prompt_cache: false,
        eager_tools: false,
        fallbacks: false,
    }
}

/// Built-in providers, in the order used to pick a default from available keys.
fn presets() -> Vec<ProviderConfig> {
    use ApiKind::{Anthropic, Openai};
    vec![
        ProviderConfig {
            api_key_env: vec!["ANTHROPIC_API_KEY".into(), "ANTHROPIC_AUTH_TOKEN".into()],
            api_key_cmd: Some("ant auth print-credentials --access-token".into()),
            max_tokens: 64_000,
            context_window: 1_000_000,
            thinking: true,
            effort: Some("high".into()),
            prompt_cache: true,
            eager_tools: true,
            fallbacks: true,
            ..basic("anthropic", Anthropic, "https://api.anthropic.com", "claude-opus-5-5", "")
        },
        basic("deepseek", Openai, "https://api.deepseek.com", "deepseek-v4-pro", "DEEPSEEK_API_KEY"),
        basic("deepseek-anthropic", Anthropic, "https://api.deepseek.com/anthropic", "deepseek-v4-pro", "DEEPSEEK_API_KEY"),
        basic("zai", Anthropic, "https://api.z.ai/api/anthropic", "GLM-5.4", "ZAI_API_KEY"),
        basic("zai-openai", Openai, "https://api.z.ai/api/paas/v4", "GLM-5.4", "ZAI_API_KEY"),
    ]
}

pub fn config_dir() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".config")
        .join("agentex")
}

impl Config {
    pub fn load() -> Result<Self> {
        let presets = presets();
        // First preset whose key is in the environment, else anthropic.
        let detected = presets
            .iter()
            .find(|p| p.api_key_env.iter().any(|v| std::env::var(v).is_ok_and(|k| !k.is_empty())))
            .map_or_else(|| "anthropic".to_string(), |p| p.name.clone());
        let mut providers: BTreeMap<String, ProviderConfig> =
            presets.into_iter().map(|p| (p.name.clone(), p)).collect();
        let path = config_dir().join("config.toml");
        let file: FileConfig = if path.exists() {
            let text = std::fs::read_to_string(&path)?;
            toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?
        } else {
            FileConfig::default()
        };
        for (name, mut p) in file.providers {
            p.name = name.clone();
            providers.insert(name, p);
        }
        let default = std::env::var("AGENTEX_PROVIDER")
            .ok()
            .or(file.default)
            .unwrap_or(detected);
        Ok(Self { default, providers })
    }

    /// Looks up a provider; `AGENTEX_MODEL` overrides its model.
    pub fn provider(&self, name: Option<&str>) -> Result<ProviderConfig> {
        let name = name.unwrap_or(&self.default);
        let mut p = self.providers.get(name).cloned().ok_or_else(|| {
            let known: Vec<&str> = self.providers.keys().map(String::as_str).collect();
            anyhow!("unknown provider '{name}' (known: {})", known.join(", "))
        })?;
        if let Ok(model) = std::env::var("AGENTEX_MODEL") {
            if !model.is_empty() {
                p.model = model;
            }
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
    pub fn credential(&self) -> Result<Credential> {
        for var in &self.api_key_env {
            if let Ok(v) = std::env::var(var)
                && !v.trim().is_empty() {
                    // ANTHROPIC_AUTH_TOKEN is a bearer token, everything else is a key.
                    return Ok(if var.ends_with("AUTH_TOKEN") {
                        Credential::Bearer(v)
                    } else {
                        Credential::ApiKey(v)
                    });
                }
        }
        if let Some(cmd) = &self.api_key_cmd
            && let Ok(out) = std::process::Command::new("sh").arg("-c").arg(cmd).output() {
                let token = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if out.status.success() && !token.is_empty() {
                    return Ok(Credential::Bearer(token));
                }
            }
        bail!(
            "no credentials for provider '{}': set {}",
            self.name,
            self.api_key_env.join(" or ")
        )
    }
}
