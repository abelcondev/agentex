//! `/model` and `/mode`, shared by the CLI and the app (ZCode's
//! `handleModelCommand` / `handleModeCommand`): the text to show, and what
//! to switch to.

use crate::agent::Mode;
use crate::config::{Config, ProviderConfig};

/// What a `/model` or `/mode` command says, and the switch it asks for.
#[derive(Debug)]
pub struct Reply<T> {
    pub text: String,
    /// What to switch the session to; `None` only shows `text`.
    pub switch: Option<T>,
}

impl<T> Reply<T> {
    fn show(text: String) -> Self {
        Self { text, switch: None }
    }
}

pub const MODE_USAGE: &str = "/mode [ask|edits|plan|bypass]";
pub const MODEL_USAGE: &str = "/model [list|provider|provider/model|model]";

/// `/mode [MODE]`: without arguments shows the current mode; with one,
/// switches to it. ZCode's names (build, guarded, edit, yolo) work too.
pub fn mode(current: Mode, args: &str) -> Reply<Mode> {
    let available = Mode::ALL.map(Mode::id).join(", ");
    let arg = args.trim();
    if arg.is_empty() {
        return Reply::show(format!(
            "Current mode: {} ({}). Available modes: {available}.",
            current.id(),
            current.label()
        ));
    }
    match Mode::parse(arg) {
        Some(m) => Reply {
            text: format!("Mode switched to {} ({}).", m.id(), m.label()),
            switch: Some(m),
        },
        None => Reply::show(format!(
            "Unsupported mode: {arg}. Available modes: {available}."
        )),
    }
}

/// `/model [list|provider|provider/model|model]`: without arguments (or
/// `list`) shows the current model and the configured providers; otherwise
/// switches. `provider` takes that provider's configured model,
/// `provider/model` that provider with another model, and a bare model id
/// (one with a slash included, when the part before it is no provider)
/// keeps the current provider. Like ZCode, a switch is also saved as the
/// default for new sessions.
pub fn model(config: &Config, current: &ProviderConfig, args: &str) -> Reply<ProviderConfig> {
    let arg = args.trim();
    if arg.is_empty() || arg == "list" {
        return Reply::show(model_list(config, current));
    }
    let next = resolve(config, current, arg);
    let mut text = format!("Model switched to {}/{}.", next.name, next.model);
    if let Err(e) = Config::save_selection(&next) {
        text.push_str(&format!(
            "\nWarning: the model is active, but could not be saved as the default for new sessions: {e:#}"
        ));
    }
    if !next.has_key_source() {
        text.push_str(&format!(
            "\nWarning: no API key for '{}' yet; add one in Settings or set {}.",
            next.name,
            next.api_key_env.join(" or ")
        ));
    }
    Reply {
        text,
        switch: Some(next),
    }
}

/// The provider and model `arg` names; see [`model`].
fn resolve(config: &Config, current: &ProviderConfig, arg: &str) -> ProviderConfig {
    if let Some(p) = config.providers.get(arg) {
        return p.clone();
    }
    if let Some((name, model)) = arg.split_once('/')
        && let Some(p) = config.providers.get(name)
        && !model.trim().is_empty()
    {
        return ProviderConfig {
            model: model.trim().to_string(),
            ..p.clone()
        };
    }
    ProviderConfig {
        model: arg.to_string(),
        ..current.clone()
    }
}

fn model_list(config: &Config, current: &ProviderConfig) -> String {
    let mut lines = vec![format!(
        "Current model: {}/{}.",
        current.name, current.model
    )];
    lines.push("Available models:".into());
    for p in config.providers.values() {
        let mark = if p.name == current.name { "*" } else { "-" };
        let note = if p.has_key_source() {
            ""
        } else {
            " — no API key"
        };
        lines.push(format!(
            "{mark} {}/{} ({}){note}",
            p.name, p.model, p.base_url
        ));
    }
    lines.push(
        "Use /model <provider> or /model <provider/model> to switch; a bare model id keeps the provider."
            .into(),
    );
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ApiKind;
    use std::collections::{BTreeMap, BTreeSet};

    fn config() -> Config {
        let mut providers = BTreeMap::new();
        for (name, model) in [("deepseek", "deepseek-chat"), ("openrouter", "x/y")] {
            providers.insert(
                name.to_string(),
                ProviderConfig::new(name, ApiKind::Openai, "http://h", model),
            );
        }
        Config {
            default: "deepseek".into(),
            providers,
            in_file: BTreeSet::new(),
            mcp_servers: BTreeMap::new(),
            web_search: None,
            followup: Default::default(),
        }
    }

    #[test]
    fn mode_shows_switches_and_takes_zcode_names() {
        let r = mode(Mode::Default, "");
        assert!(r.switch.is_none());
        assert!(r.text.starts_with("Current mode: ask"), "{}", r.text);
        assert_eq!(mode(Mode::Default, "plan").switch, Some(Mode::Plan));
        assert_eq!(mode(Mode::Default, " YOLO ").switch, Some(Mode::Bypass));
        assert_eq!(mode(Mode::Plan, "edit").switch, Some(Mode::AcceptEdits));
        assert_eq!(mode(Mode::Plan, "build").switch, Some(Mode::Default));
        let bad = mode(Mode::Default, "nope");
        assert!(bad.switch.is_none());
        assert!(bad.text.starts_with("Unsupported mode: nope"));
    }

    #[test]
    fn model_resolves_provider_provider_model_and_bare_ids() {
        let c = config();
        let cur = c.providers["deepseek"].clone();
        let p = resolve(&c, &cur, "openrouter");
        assert_eq!((p.name.as_str(), p.model.as_str()), ("openrouter", "x/y"));
        let p = resolve(&c, &cur, "openrouter/anthropic/claude");
        assert_eq!(
            (p.name.as_str(), p.model.as_str()),
            ("openrouter", "anthropic/claude")
        );
        let p = resolve(&c, &cur, "deepseek-reasoner");
        assert_eq!(
            (p.name.as_str(), p.model.as_str()),
            ("deepseek", "deepseek-reasoner")
        );
        // A slash whose prefix is no provider is part of the model id.
        let p = resolve(&c, &cur, "meta/llama");
        assert_eq!(
            (p.name.as_str(), p.model.as_str()),
            ("deepseek", "meta/llama")
        );
    }

    #[test]
    fn model_list_marks_the_current_provider() {
        let c = config();
        let r = model(&c, &c.providers["openrouter"], "list");
        assert!(r.switch.is_none());
        assert!(r.text.starts_with("Current model: openrouter/x/y."));
        assert!(r.text.contains("* openrouter/x/y"));
        assert!(r.text.contains("- deepseek/deepseek-chat"));
        assert!(r.text.contains("no API key"));
    }
}
