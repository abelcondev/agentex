//! Slash commands shared by the CLI and the app: `/help` (ZCode's
//! `formatSlashCommandHelp`), `/model`, `/effort` and `/mode`
//! (`handleModelCommand` / `handleEffortCommand` / `handleModeCommand`) and what `/resume` picks: the text to show, and what
//! to switch to.

use std::path::Path;

use crate::agent::Mode;
use crate::config::{Config, ProviderConfig};
use crate::session::{self, Session};

/// The front end a command list is for: not every command exists in both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Client {
    Cli,
    App,
}

/// A built-in slash command, as `/help` shows it.
pub struct Entry {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub usage: &'static str,
    pub summary: &'static str,
    pub details: &'static [&'static str],
    /// `None` when both front ends have it.
    pub only: Option<Client>,
}

/// The built-in commands, in the order `/help` lists them.
pub const COMMANDS: &[Entry] = &[
    Entry {
        name: "help",
        aliases: &[],
        usage: "/help [command]",
        summary: "Show this slash command help.",
        details: &[
            "Shows the help locally, without sending a prompt to the model.",
            "Pass a command name with or without the leading slash for command-specific help.",
        ],
        only: None,
    },
    Entry {
        name: "init",
        aliases: &[],
        usage: "/init [notes]",
        summary: "Create or update the workspace AGENTS.md.",
        details: &[
            "Runs a normal agent turn that inspects the workspace and creates or updates AGENTS.md.",
            "An existing AGENTS.md is edited rather than overwritten.",
        ],
        only: None,
    },
    Entry {
        name: "new",
        aliases: &["clear"],
        usage: "/new",
        summary: "Start a fresh session.",
        details: &["The current session stays saved; /resume opens it again."],
        only: None,
    },
    Entry {
        name: "resume",
        aliases: &["continue"],
        usage: "/resume [sessionId|latest]",
        summary: "Resume a saved session.",
        details: &[
            "Without arguments, opens a picker of this folder's saved sessions.",
            "Resumes a specific session id when provided.",
            "/continue resumes the latest other session for the current folder.",
        ],
        only: None,
    },
    Entry {
        name: "fork",
        aliases: &[],
        usage: "/fork [checkpointId|latest]",
        summary: "Go on in a copy of this session.",
        details: &[
            "Without arguments (or latest), copies the whole conversation.",
            "With a checkpoint id, as /rewind lists them, the copy ends before that prompt.",
        ],
        only: None,
    },
    Entry {
        name: "rewind",
        aliases: &[],
        usage: "/rewind [checkpointId]",
        summary: "Inspect or restore checkpoints.",
        details: &[
            "Without arguments, lists the checkpoints and asks which to go back to.",
            "Restores the conversation, the files, or both, to before that prompt.",
        ],
        only: Some(Client::Cli),
    },
    Entry {
        name: "compact",
        aliases: &[],
        usage: "/compact [instructions]",
        summary: "Compact the current conversation with optional instructions.",
        details: &[
            "Replaces the older history with a summary to free up context.",
            "Instructions after the command are passed to the summary, e.g. /compact keep the API decisions.",
        ],
        only: None,
    },
    Entry {
        name: "skill",
        aliases: &[],
        usage: "/skill [<skill-name> [task]]",
        summary: "List skills, or force the next prompt to load one.",
        details: &[
            "Without a name, lists discoverable skills for the current working directory.",
            "With a name, rewrites the next prompt so the Skill tool must load that skill first.",
        ],
        only: None,
    },
    Entry {
        name: "plugins",
        aliases: &["plugin"],
        usage: "/plugins [list|enable <plugin>|disable <plugin>]",
        summary: "List local plugins, or enable or disable one.",
        details: &[
            "Lists the plugins of ~/.config/agentex/plugins/ and of `[plugins] dirs` in the config file, with what each brings.",
            "Use enable or disable with a plugin id (or name) to persist the switch in the user config.",
            "Plugin changes apply to new sessions.",
        ],
        only: None,
    },
    Entry {
        name: "mode",
        aliases: &[],
        usage: MODE_USAGE,
        summary: "Show or switch the permission mode.",
        details: &[
            "Without arguments, shows the current mode and the available ones.",
            "ZCode's names (build, guarded, edit, yolo) work too.",
            "Runs while the agent works, too.",
        ],
        only: None,
    },
    Entry {
        name: "model",
        aliases: &[],
        usage: MODEL_USAGE,
        summary: "Show or switch the current session model.",
        details: &[
            "Without arguments (or list), shows the current model and the configured providers.",
            "A provider takes its configured model; provider/model another model; a bare model id keeps the provider.",
            "The session keeps its reasoning effort, or the nearest level the new provider takes.",
            "The switch is also saved as the default for new sessions.",
        ],
        only: None,
    },
    Entry {
        name: "effort",
        aliases: &["variant"],
        usage: EFFORT_USAGE,
        summary: "Show or switch the current session reasoning effort.",
        details: &[
            "Without arguments (or list), shows the current and selectable efforts.",
            "Use a listed level to switch the session's reasoning effort; it is also saved for the provider.",
            "Anthropic takes low, medium, high, xhigh and max; OpenAI-compatible APIs none, minimal, low, medium, high and xhigh.",
        ],
        only: None,
    },
    Entry {
        name: "mcp",
        aliases: &[],
        usage: "/mcp [approve NAME]",
        summary: "Show the MCP servers and their status.",
        details: &[
            "Lists agentex's servers and, on Claude Code, Codex and Antigravity, the CLI's own.",
            "approve NAME lets this project's server of that name run, with the definition it has now.",
        ],
        only: Some(Client::Cli),
    },
    Entry {
        name: "status",
        aliases: &[],
        usage: "/status",
        summary: "Show live repository, GitHub and task status.",
        details: &[
            "Computed locally by agentex: no model call, no tokens, no changes to the repository.",
            "Shows branch, ahead/behind, uncommitted changes, worktrees, open pull requests and CI, and open issues by P1/P2/P3 priority.",
            "Lists the running tasks of this session. Without gh, authentication or a GitHub remote, shows local status and a note.",
            "The app shows a local-only card; neither front end saves this output in the conversation.",
        ],
        only: None,
    },
    Entry {
        name: "exit",
        aliases: &[],
        usage: "/exit",
        summary: "Quit agentex.",
        details: &[],
        only: Some(Client::Cli),
    },
];

/// The commands `client` has.
pub fn commands(client: Client) -> impl Iterator<Item = &'static Entry> {
    COMMANDS
        .iter()
        .filter(move |e| e.only.is_none_or(|c| c == client))
}

/// The command `name` (or one of its aliases) names, leading slash optional.
pub fn find(client: Client, name: &str) -> Option<&'static Entry> {
    let name = name.trim().trim_start_matches('/').to_lowercase();
    commands(client).find(|e| e.name == name || e.aliases.contains(&name.as_str()))
}

/// `/help [command]`: every command with its usage and summary, then the
/// skills of `cwd` (run as `/<name>`); or one command's details.
pub fn help(client: Client, args: &str, cwd: &Path) -> String {
    let catalog = crate::skills::discover(cwd);
    if let Some(target) = args.split_whitespace().next() {
        if let Some(e) = find(client, target) {
            let mut lines = vec![e.usage.to_string(), e.summary.to_string()];
            if !e.aliases.is_empty() {
                let aliases: Vec<String> = e.aliases.iter().map(|a| format!("/{a}")).collect();
                lines.push(format!("Aliases: {}", aliases.join(", ")));
            }
            lines.extend(e.details.iter().map(|d| d.to_string()));
            return lines.join("\n");
        }
        let name = target.trim_start_matches('/');
        if let Some(s) = catalog.find(name) {
            return format!(
                "/{} [task]\n{}\nA skill: runs as a normal turn that loads it first.",
                s.name, s.description
            );
        }
        let mut names: Vec<String> = commands(client).map(|e| format!("/{}", e.name)).collect();
        names.extend(catalog.skills.iter().map(|s| format!("/{}", s.name)));
        return format!(
            "Unknown slash command: /{name}. Available commands: {}.",
            names.join(", ")
        );
    }
    let mut lines = vec!["Slash commands:".to_string()];
    lines.extend(commands(client).map(|e| format!("- {}: {}", e.usage, e.summary)));
    if !catalog.skills.is_empty() {
        lines.push(String::new());
        lines.push("Skills:".into());
        lines.extend(
            catalog
                .skills
                .iter()
                .map(|s| format!("- /{} [task]: {}", s.name, s.description)),
        );
    }
    lines.push(String::new());
    if client == Client::App {
        lines.push("During a turn, Enter sends a message into it: the agent reads it at its next step, without being interrupted (Antigravity, when the turn ends). Until then, edit or remove it above the composer. Stop (Esc) cancels the turn and keeps unsent messages there for recovery.".into());
    }
    lines.push("Use /help <command> for details.".into());
    lines.join("\n")
}

/// `/skill` without a name: the skills of `cwd`, like ZCode's
/// `formatCommandCenterSkillList`.
pub fn skills(cwd: &Path) -> String {
    let catalog = crate::skills::discover(cwd);
    if catalog.skills.is_empty() {
        return "No skills found.".into();
    }
    let mut lines = vec![format!("Available skills ({})", catalog.skills.len())];
    for s in &catalog.skills {
        lines.push(format!("- {}", s.name));
        lines.push(match &s.when_to_use {
            Some(w) => format!("  {} {w}", s.description),
            None => format!("  {}", s.description),
        });
        lines.push(format!("  {}", s.path.display()));
    }
    lines.push(String::new());
    lines.push("Use /skill <name> [task] to load one.".into());
    lines.join("\n")
}

/// For `/plugins [args]` (or `/plugin`): the arguments.
pub fn plugins_args(line: &str) -> Option<&str> {
    let line = line.trim();
    let rest = line
        .strip_prefix("/plugins")
        .or_else(|| line.strip_prefix("/plugin"))?;
    (rest.is_empty() || rest.starts_with(char::is_whitespace)).then_some(rest.trim())
}

/// Whether `line` is `/skill` without a skill name: it lists the skills.
pub fn is_skill_list(line: &str) -> bool {
    line.trim() == "/skill"
}

/// Whether `line` is `/status` without arguments: a local-only report.
pub fn is_status(line: &str) -> bool {
    line.trim() == "/status"
}

/// What `/resume` or `/continue` asks for.
#[derive(Debug, PartialEq, Eq)]
pub enum ResumeTarget {
    /// Choose among this folder's sessions.
    Pick,
    Id(String),
}

/// What `/<command> [args]` (`resume` or `continue`) resumes, or the text
/// saying why nothing can be: `latest` and `/continue` take this folder's
/// most recent session other than `current`.
pub fn resume(
    command: &str,
    args: &str,
    cwd: &Path,
    current: &str,
) -> Result<ResumeTarget, String> {
    let arg = args.trim();
    if arg.is_empty() && command == "resume" {
        return Ok(ResumeTarget::Pick);
    }
    if arg.is_empty() || arg == "latest" {
        return session::list(Some(cwd))
            .into_iter()
            .find(|m| m.id != current)
            .map(|m| ResumeTarget::Id(m.id))
            .ok_or_else(|| format!("No other saved sessions for {}.", cwd.display()));
    }
    if arg == current {
        return Err(format!("Already in session {arg}."));
    }
    Ok(ResumeTarget::Id(arg.to_string()))
}

/// The provider a resumed session goes on with: its own, with its model,
/// while that provider is still configured; otherwise `current`.
pub fn resumed_provider(
    config: &Config,
    saved: &Session,
    current: &ProviderConfig,
) -> ProviderConfig {
    match config.provider(Some(&saved.provider)) {
        Ok(mut p) => {
            p.model = saved.model.clone();
            if saved.effort.is_some() {
                p.effort = saved.effort.clone();
            }
            p
        }
        Err(_) => current.clone(),
    }
}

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
pub const EFFORT_USAGE: &str = "/effort [list|<level>]";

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
/// keeps the current provider. The chat keeps its effort, or the nearest
/// the new provider takes. Like ZCode, a switch is also saved as the default
/// for new sessions (the model, not the effort).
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

/// `/effort [list|LEVEL]` (alias `/variant`): without arguments (or
/// `list`) shows the current effort and the ones the provider's API takes;
/// with a level, switches to it. Like ZCode's `setThoughtLevel`, the
/// switch also becomes the provider's effort for new sessions.
pub fn effort(current: &ProviderConfig, args: &str) -> Reply<ProviderConfig> {
    let levels = current.efforts();
    let arg = args.trim();
    if arg.is_empty() || arg.eq_ignore_ascii_case("list") {
        return Reply::show(effort_list(current.effort.as_deref(), levels));
    }
    let Some(level) = levels.iter().find(|l| l.eq_ignore_ascii_case(arg)) else {
        return Reply::show(format!(
            "Unable to switch reasoning effort: Unsupported reasoning effort: {arg}. Available efforts: {}.",
            levels.join(", ")
        ));
    };
    let next = ProviderConfig {
        effort: Some(level.to_string()),
        ..current.clone()
    };
    let mut text = format!("Reasoning effort switched to {level}.");
    if let Err(e) = Config::save_effort(&next.name, next.effort.as_deref()) {
        text.push_str(&format!(
            "\nWarning: the effort is active, but could not be saved for new sessions: {e:#}"
        ));
    }
    Reply {
        text,
        switch: Some(next),
    }
}

fn effort_list(current: Option<&str>, levels: &[&str]) -> String {
    let mut lines = vec![
        format!(
            "Current reasoning effort: {}.",
            current.unwrap_or("not selected")
        ),
        "Available reasoning efforts:".into(),
    ];
    lines.extend(levels.iter().map(|l| {
        let mark = if Some(*l) == current {
            " (current)"
        } else {
            ""
        };
        format!("- {l}{mark}")
    }));
    lines.push("Use /effort <level>, /variant <level>, or /effort list.".into());
    lines.join("\n")
}

/// The provider and model `arg` names; see [`model`].
pub(crate) fn resolve(config: &Config, current: &ProviderConfig, arg: &str) -> ProviderConfig {
    if let Some(p) = config.providers.get(arg) {
        return p.clone().with_effort_of(current);
    }
    if let Some((name, model)) = arg.split_once('/')
        && let Some(p) = config.providers.get(name)
        && !model.trim().is_empty()
    {
        return ProviderConfig {
            model: model.trim().to_string(),
            ..p.clone().with_effort_of(current)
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
    let (subscriptions, apis): (Vec<_>, Vec<_>) =
        config.providers.values().partition(|p| p.is_subscription());
    lines.push("API keys:".into());
    for p in apis {
        let note = if p.has_key_source() {
            ""
        } else {
            " — no API key"
        };
        for m in p.offered_models() {
            let mark = if p.name == current.name && m == current.model {
                "*"
            } else {
                "-"
            };
            let display = crate::model_name::model_display_name(p, &m);
            let display = if display == m {
                String::new()
            } else {
                format!(" — {display}")
            };
            lines.push(format!(
                "{mark} {}/{m} ({}){display}{note}",
                p.name, p.base_url
            ));
        }
    }
    if !subscriptions.is_empty() {
        lines.push("Subscriptions (sign in with the engine's own CLI):".into());
        for p in subscriptions {
            for m in p.offered_models() {
                let mark = if p.name == current.name && m == current.model {
                    "*"
                } else {
                    "-"
                };
                let display = crate::model_name::model_display_name(p, &m);
                let display = if display == m {
                    String::new()
                } else {
                    format!(" — {display}")
                };
                lines.push(format!("{mark} {}/{m}{display}", p.name));
            }
        }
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
            memory: true,
            appearance: Default::default(),
            check_updates: true,
            keep_tasks_current: true,
            default_mode: Mode::Default,
            sounds: Default::default(),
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
    fn help_lists_per_client_and_explains_one_command() {
        let dir = std::env::temp_dir().join("agentex-help-test-empty");
        let cli = help(Client::Cli, "", &dir);
        assert!(cli.starts_with("Slash commands:"));
        assert!(cli.contains("- /resume [sessionId|latest]: Resume a saved session."));
        assert!(cli.contains("- /exit: Quit agentex."));
        assert!(cli.ends_with("Use /help <command> for details."));
        let app = help(Client::App, "", &dir);
        assert!(!app.contains("/exit") && !app.contains("/mcp"));
        let one = help(Client::Cli, "/continue", &dir);
        assert!(one.starts_with("/resume [sessionId|latest]\nResume a saved session."));
        assert!(one.contains("Aliases: /continue"));
        assert_eq!(
            help(Client::Cli, "CLEAR", &dir).lines().next(),
            Some("/new")
        );
        let bad = help(Client::App, "exit", &dir);
        assert!(bad.starts_with("Unknown slash command: /exit."), "{bad}");
        assert!(bad.contains("/help, /init"));
    }

    #[test]
    fn skill_list_and_help() {
        let dir = std::env::temp_dir().join(format!("agentex-skill-list-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        assert!(is_skill_list(" /skill "));
        assert!(!is_skill_list("/skill deploy") && !is_skill_list("/skills"));
        let skill = dir.join(".agentex/skills/deploy/SKILL.md");
        std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
        std::fs::write(
            &skill,
            "---\nname: deploy\ndescription: Ship it.\nwhen_to_use: After tests pass.\n---\nGo",
        )
        .unwrap();
        let list = skills(&dir);
        assert!(
            list.starts_with("Available skills (")
                && list.contains("- deploy\n  Ship it. After tests pass.\n  ")
                && list.contains(&skill.display().to_string())
                && list.ends_with("\n\nUse /skill <name> [task] to load one."),
            "{list}"
        );
        let one = help(Client::App, "skill", &dir);
        assert!(
            one.starts_with("/skill [<skill-name> [task]]\nList skills"),
            "{one}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plugins_args_take_both_spellings() {
        assert_eq!(plugins_args("/plugins"), Some(""));
        assert_eq!(plugins_args(" /plugin disable kit "), Some("disable kit"));
        assert_eq!(plugins_args("/pluginsx"), None);
        assert_eq!(plugins_args("/skill"), None);
        assert!(find(Client::App, "plugin").is_some_and(|e| e.name == "plugins"));
    }

    #[test]
    fn resume_targets() {
        crate::session::test_data_dir();
        let dir = std::env::temp_dir().join("agentex-resume-test-nowhere");
        assert_eq!(resume("resume", " ", &dir, "a"), Ok(ResumeTarget::Pick));
        assert_eq!(
            resume("resume", "b", &dir, "a"),
            Ok(ResumeTarget::Id("b".into()))
        );
        assert_eq!(
            resume("continue", "b", &dir, "a"),
            Ok(ResumeTarget::Id("b".into()))
        );
        assert!(
            resume("resume", "a", &dir, "a")
                .unwrap_err()
                .starts_with("Already in")
        );
        assert!(
            resume("continue", "", &dir, "a")
                .unwrap_err()
                .starts_with("No other saved")
        );
        assert!(resume("resume", "latest", &dir, "a").is_err());
    }

    #[test]
    fn effort_lists_levels_per_api_and_rejects_unknown_ones() {
        let c = config();
        let mut cur = c.providers["deepseek"].clone();
        cur.effort = Some("high".into());
        for args in ["", " list ", "LIST"] {
            let r = effort(&cur, args);
            assert!(r.switch.is_none());
            assert!(r.text.starts_with("Current reasoning effort: high.\nAvailable reasoning efforts:\n- none\n- minimal"), "{}", r.text);
            assert!(r.text.contains("- high (current)\n- xhigh\n"));
        }
        cur.effort = None;
        assert!(
            effort(&cur, "")
                .text
                .starts_with("Current reasoning effort: not selected.")
        );
        let bad = effort(&cur, "max");
        assert!(bad.switch.is_none());
        assert!(
            bad.text
                .ends_with("Available efforts: none, minimal, low, medium, high, xhigh."),
            "{}",
            bad.text
        );
        cur.api = ApiKind::Anthropic;
        assert!(
            effort(&cur, "")
                .text
                .contains("- low\n- medium\n- high\n- xhigh\n- max\n")
        );
        assert!(effort(&cur, "minimal").switch.is_none());
    }

    #[test]
    fn switching_models_keeps_the_effort() {
        let mut c = config();
        for (name, api) in [
            ("claude-code", ApiKind::ClaudeCode),
            ("codex", ApiKind::Codex),
        ] {
            let mut p = ProviderConfig::new(name, api, name, "m");
            p.effort = Some("high".into());
            c.providers.insert(name.into(), p);
        }
        let with = |name: &str, effort: &str| ProviderConfig {
            effort: Some(effort.into()),
            ..c.providers[name].clone()
        };
        for (current, arg, want) in [
            (with("codex", "medium"), "claude-code", "medium"),
            (with("codex", "medium"), "claude-code/opus", "medium"),
            (with("claude-code", "max"), "codex/gpt", "xhigh"),
            // Its own provider, by name or with a bare model.
            (with("codex", "low"), "codex", "low"),
            (with("codex", "low"), "gpt", "low"),
        ] {
            let p = resolve(&c, &current, arg);
            assert_eq!(p.effort.as_deref(), Some(want), "{arg}");
        }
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

    #[test]
    fn model_list_puts_subscriptions_apart() {
        let mut c = config();
        c.providers.insert(
            "claude-code".into(),
            ProviderConfig::new("claude-code", ApiKind::ClaudeCode, "claude", "default"),
        );
        let current = ProviderConfig {
            model: "opus".into(),
            ..c.providers["claude-code"].clone()
        };
        let text = model(&c, &current, "list").text;
        let subs = text.find("Subscriptions").unwrap();
        assert!(text.find("- deepseek/deepseek-chat").unwrap() < subs);
        assert!(text[subs..].contains("* claude-code/opus"), "{text}");
        assert!(text[subs..].contains("- claude-code/haiku"));
        assert!(!text[subs..].contains("no API key"));
    }
}
