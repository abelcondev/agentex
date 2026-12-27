//! The start_worktree tool, offered only in a project's local chat (see
//! [`crate::agent::Agent::local_read_only`]): it hands a GitHub issue to a
//! worktree chat, as the Issues pane's "Work on it in a worktree" does, with
//! the prompt the local chat wrote. The UI makes the worktree and starts its
//! chat (or finds the issue's worktree, if it has one), and answers with
//! where it is ([`Started`]). Fire and forget: the local chat doesn't watch
//! that chat afterwards. It can send it one more instruction when the user
//! asks for that ([`crate::follow_up_worktree`]). Only when the user asked for
//! work after it does agentex resume the local chat once the task is done
//! ([`crate::continuation`]).

use std::path::PathBuf;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::{ApiKind, Config, ProviderConfig};
use crate::continuation::{self, Plan};
use crate::model_name::{format_model_id, model_display_name};
use crate::provider::ToolSpec;
use crate::usage::Subscription;

pub const TOOL: &str = "start_worktree";

/// What the tool is asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    /// The GitHub issue's number.
    pub issue: u64,
    /// The worktree chat's first prompt.
    pub prompt: String,
    /// The model to start it on, as the user named it or the local chat
    /// chose it ([`Candidate`]); `None`, the model last used. See [`choose`].
    pub model: Option<String>,
    /// The reasoning effort to start it with; `None`, [`choose`]'s.
    pub effort: Option<String>,
    /// Why the local chat chose that model and effort, in one line.
    pub reason: Option<String>,
    /// The work the user asked for after it.
    pub then: Option<Plan>,
}

/// The worktree chat the call started, or found.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Started {
    pub issue: u64,
    /// The issue's title, when it was read.
    #[serde(default)]
    pub title: String,
    /// The worktree's branch.
    pub branch: String,
    /// The worktree's folder.
    pub path: PathBuf,
    /// The id of its chat (its session).
    pub session_id: String,
    /// The issue already had a worktree: it was not made again, and the
    /// prompt was not sent.
    pub existing: bool,
    /// The model its chat started on (or, when `existing`, is on), by its
    /// display name; `None` when unknown, and in results saved before it
    /// was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The reasoning effort it started with, when one was set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// Why the local chat chose them, when it said; `None` when `existing`,
    /// as the choice wasn't applied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The id of what this chat does once the task is done, when registered
    /// ([`crate::continuation`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuation: Option<String>,
    /// Its subscription's limit is reached or nearly so
    /// ([`crate::usage::Board::warning`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

impl Started {
    /// The card's model badge: `GPT-6.3 Astra · high`, or just the model
    /// without an effort; `None` without a model.
    pub fn model_label(&self) -> Option<String> {
        let model = self.model.as_deref().filter(|m| !m.is_empty())?;
        Some(match self.effort.as_deref().filter(|e| !e.is_empty()) {
            Some(effort) => format!("{model} · {effort}"),
            None => model.to_string(),
        })
    }

    /// Why the model and effort were chosen, for the card; `None` when they
    /// weren't applied (`existing`).
    pub fn shown_reason(&self) -> Option<&str> {
        self.reason
            .as_deref()
            .filter(|r| !self.existing && !r.trim().is_empty())
    }
}

/// A family of models the local chat may choose for a task without the user
/// naming it.
struct Family {
    /// The word of a model's id that names it.
    word: &'static str,
    /// The other words its ids may have. An id with any more is another
    /// model (`gpt-6.3-astra-mini`, `gemini-pro-orchestrator-neon`).
    vendor: &'static [&'static str],
    /// The tasks it suits.
    suits: &'static str,
}

/// The families offered, strong models only. The rest stay available by
/// name.
const FAMILIES: [Family; 3] = [
    Family {
        word: "opus",
        vendor: &["claude"],
        suits: "unclear cause, concurrency, changes that cross many parts",
    },
    Family {
        word: "astra",
        vendor: &["gpt"],
        suits: "well-defined implementation with clear tests",
    },
    Family {
        word: "neon",
        vendor: &["gemini"],
        suits: "bounded, independent tasks",
    },
];

/// A model the local chat may choose by itself: the newest of its family
/// that the user has enabled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    /// `provider/model`, as [`choose`] takes it.
    pub name: String,
    /// Its display name (`Opus 5.6`).
    pub display: String,
    /// The reasoning efforts it takes, lowest first.
    pub efforts: &'static [&'static str],
    /// The tasks it suits.
    suits: &'static str,
    /// The subscription it runs on, whose usage the chat hears of.
    pub(crate) subscription: Option<Subscription>,
    /// It runs on Antigravity, where a message can't join a running turn.
    waits: bool,
}

/// The candidates `config` has, in the order of [`FAMILIES`].
pub fn candidates(config: &Config) -> Vec<Candidate> {
    candidates_with(config, crate::claude_code::resolved_model)
}

/// [`candidates`], where `resolve` gives the model a Claude Code alias
/// stands for, if known.
fn candidates_with(config: &Config, resolve: impl Fn(&str) -> Option<String>) -> Vec<Candidate> {
    // The built-in providers list models before the user ever sets them up:
    // only one they saved, or the default, counts as enabled. One without a
    // key can't run.
    let providers = config
        .providers
        .values()
        .filter(|p| config.in_file.contains(&p.name) || p.name == config.default)
        .filter(|p| p.has_key_source());
    let offered: Vec<(&ProviderConfig, String, String)> = providers
        .flat_map(|p| p.offered_models().into_iter().map(move |m| (p, m)))
        .map(|(p, id)| {
            let alias = if p.api == ApiKind::ClaudeCode {
                resolve(&id).or_else(|| resolve(without_window(&id)))
            } else {
                None
            };
            let model = alias.unwrap_or_else(|| id.clone());
            (p, id, model)
        })
        .collect();
    FAMILIES
        .iter()
        .filter_map(|f| {
            let (_, p, id) = offered
                .iter()
                // Of equals, `max_by` keeps the last: the first listed.
                .rev()
                .filter_map(|(p, id, model)| {
                    let named = family_version(f, id);
                    let mut version = family_version(f, model).or(named.clone())?;
                    // Claude Code's bare alias is the family's latest.
                    if version.is_empty() && p.api == ApiKind::ClaudeCode {
                        version = vec![u32::MAX];
                    }
                    // Of the same version, the id that names the family (not
                    // `default`, which may become another), and one on a
                    // subscription rather than paid by use.
                    Some(((version, named.is_some(), p.is_subscription()), p, id))
                })
                .max_by(|a, b| a.0.cmp(&b.0))?;
            Some(Candidate {
                name: format!("{}/{id}", p.name),
                display: model_display_name(p, id),
                efforts: p.efforts(),
                suits: f.suits,
                subscription: Subscription::of(p),
                waits: p.api == ApiKind::Antigravity,
            })
        })
        .collect()
}

/// Model `id` without Claude Code's suffix for its context window
/// (`opus[1m]` → `opus`).
fn without_window(id: &str) -> &str {
    id.split('[').next().unwrap_or(id)
}

/// The version of model `id` when it is one of family `f`, as numbers to
/// compare (`claude-opus-5-6` → 5, 6); empty when its id has none.
fn family_version(f: &Family, id: &str) -> Option<Vec<u32>> {
    // Without the vendor's prefix an API may give it (`anthropic/…`).
    let id = id.rsplit('/').next().unwrap_or(id);
    let id = without_window(id).to_lowercase();
    let (mut found, mut version) = (false, Vec::new());
    // The formatted name joins a version's parts and drops date stamps.
    for word in tokens(&format_model_id(&id)) {
        if word == f.word {
            found = true;
        } else if word.starts_with(|c: char| c.is_ascii_digit()) && version.is_empty() {
            version = word
                .split('.')
                .map(|n| n.parse().ok())
                .collect::<Option<_>>()?;
        } else if !f.vendor.contains(&word.as_str()) {
            return None;
        }
    }
    found.then_some(version)
}

/// The effort a chat starts at when the call names its model alone.
const DEFAULT_EFFORT: &str = "medium";

/// How the local chat picks the effort, in the tool's description and in the
/// chat's rules ([`crate::prompt::local_section`]).
pub(crate) const EFFORT_RULE: &str = "\
Effort: `medium` by default on every model, Opus included; choosing Opus is not in itself a reason for `high`. \
Use `high` only for a concrete risk you name in `reason`: money or tax calculations, possible data loss, security, hard concurrency, or an earlier attempt at `medium` that failed. \
Never pick `xhigh` or `max` unless the user names them.";

/// How the local chat picks a model and effort among `candidates`, for the
/// tool's description.
fn guide(candidates: &[Candidate]) -> String {
    let mut s = String::from(
        "\
- `model` and `effort`: a model or effort the user names is passed as they named it, never replaced. Choose what they left open yourself, without asking, from what you know of the task, and say why in `reason`. Don't choose one whose subscription is at 90% of a limit or more, as the reminders with the user's messages say: take another and say so in `reason`. The models to choose from (use any other only when the user names it):
",
    );
    for c in candidates {
        s.push_str(&format!("  - `{}` ({}): {}.", c.name, c.display, c.suits));
        if c.waits {
            s.push_str(
                " Messages the user sends while it works wait for its turn to end, so not for a task they will want to steer.",
            );
        }
        s.push_str(&format!(" Efforts: {}.\n", c.efforts.join(", ")));
    }
    s.push_str(&format!(
        "\
- Judge by uncertainty and risk, not by how small the change looks. If no model stands out, leave out whatever the user didn't name: the chat starts on the model last used.
- {EFFORT_RULE}
- A model or effort that isn't available fails with the valid ones, and nothing is started; when retrying, copy a name from that list exactly."
    ));
    s
}

/// The tool, for a local chat that may choose among `candidates` (see
/// [`candidates`]). Without any, only the user picks the model.
pub fn spec(candidates: &[Candidate]) -> ToolSpec {
    let choice = if candidates.is_empty() {
        "- `model` and `effort`: set them only when the user names a model or a reasoning effort for that chat (\"hand it to a worktree on Opus, high effort\"); without a model, it starts on the one last used; a model without an effort starts at `medium`. A model or effort that isn't available fails with the valid ones, and nothing is started; when retrying, copy a name from that list exactly.".to_string()
    } else {
        guide(candidates)
    };
    let (model, effort) = if candidates.is_empty() {
        (
            "Only when the user names one: the model to start the worktree chat on, like \"opus\" or \"deepseek/deepseek-chat\"",
            "Only when the user names one: the reasoning effort, like \"high\"",
        )
    } else {
        (
            "The model to start the worktree chat on: the one the user names, else the one you choose from the listed ones, by its exact name",
            "The reasoning effort: the one the user names, else the one you choose, like \"medium\"",
        )
    };
    let mut properties = json!({
        "issue": { "type": "integer", "minimum": 1, "description": "The GitHub issue's number" },
        "prompt": { "type": "string", "description": "Goal and any relevant agreements missing from the issue" },
        "model": { "type": "string", "description": model },
        "effort": { "type": "string", "description": effort }
    });
    if !candidates.is_empty() {
        properties["reason"] = json!({
            "type": "string",
            "description": "When you chose the model or the effort: why they suit this task, in one short sentence, in the user's language. The card shows it to the user"
        });
    }
    for (key, schema) in continuation::properties() {
        properties[key] = schema;
    }
    let after = continuation::GUIDE;
    ToolSpec {
        name: TOOL.into(),
        description: format!(
            "\
Hand a GitHub issue to its own worktree chat: agentex makes a git worktree for the issue on a new branch and starts a chat there whose agent works on it, with `prompt` as its first message. Use it when the user asks to work on, implement or fix an issue (\"work on #12\"): code isn't changed in this chat, so the work is done there. When a change has no issue, propose filing one; once the user agrees, file it with `gh issue create` and hand it off here. Never make the worktree or branch yourself.

- Write `prompt` for an agent who can read the issue but cannot see this conversation. The app supplies the issue number. If the issue suffices, one line like \"Fix the login bug.\" is enough.
- Ask what the agent might do differently given this conversation. Add only those details missing from the issue: current decisions and why, constraints, observed reproduction steps or acceptance checks. For example, \"Keep the old cookie name so existing sessions survive. Reproduced only after restart. Verify that a signed-in user stays signed in.\" Omit superseded ideas, secrets, chat logs and unrelated messages. Keep private details out of GitHub.
- One agent per worktree: if the issue already has one, it is returned instead and the prompt isn't sent.
- Fire and forget, except for `then`: you aren't told how that chat goes, so don't wait for it or report on its work. To change the task later, the user does it in that worktree's chat (the card here opens it), or asks here and you send it with follow_up_worktree, the one way to reach another chat.
- The user stays in this chat. Once the call succeeds, tell them in one short sentence that you handed the issue off (its number and the worktree's branch), and that the card here opens that chat; then end your turn.
- The user asking for the work is the go-ahead; don't ask for confirmation first.
{after}
{choice}"
        ),
        schema: json!({
            "type": "object",
            "properties": properties,
            "required": ["issue", "prompt"],
            "additionalProperties": false
        }),
    }
}

/// An issue's number as a call gives it: 12, "12" or "#12".
pub(crate) fn issue_number(value: &Value) -> Option<u64> {
    match value {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().trim_start_matches('#').parse().ok(),
        _ => None,
    }
    .filter(|n| *n > 0)
}

/// Reads a call's input. The issue may come as a number or as text
/// (`"12"`, `"#12"`).
pub fn parse(input: &Value) -> Result<Request> {
    let Some(issue) = issue_number(&input["issue"]) else {
        bail!("'issue' must be the issue's number, like 12");
    };
    let prompt = input["prompt"].as_str().unwrap_or("").trim().to_string();
    if prompt.is_empty() {
        bail!("'prompt' is empty: write the worktree agent's first message");
    }
    let text = |key: &str| {
        input[key]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
    };
    Ok(Request {
        issue,
        prompt,
        model: text("model"),
        effort: text("effort"),
        // One line, whatever it was written as.
        reason: text("reason").map(|r| r.split_whitespace().collect::<Vec<_>>().join(" ")),
        then: continuation::parse(input)?,
    })
}

/// The provider a worktree chat starts on: `last` (the model last used)
/// unless the call names a `model` or an `effort`.
///
/// `model` is one the composer's picker offers: `provider/model`, a model
/// id or its display name (any case). Failing that, it may be written
/// loosely: its words ([`tokens`]) all in one model's names, in any order
/// (`gpt astra 6.3` for `codex/gpt-6.3-astra`). When it names several,
/// the one whose name has no other words wins, else `last`'s provider if
/// it offers just one of them; otherwise it is ambiguous. `effort` must be one
/// the chosen model's API takes; a `model` without one starts at
/// [`DEFAULT_EFFORT`] if it takes it, whatever effort its provider has saved.
/// A wrong one fails with the valid options.
pub fn choose(
    config: &Config,
    last: &ProviderConfig,
    model: Option<&str>,
    effort: Option<&str>,
) -> Result<ProviderConfig> {
    let mut chosen = match model.map(str::trim).filter(|m| !m.is_empty()) {
        None => last.clone(),
        Some(wanted) => {
            let offered: Vec<(&ProviderConfig, String)> = config
                .providers
                .values()
                .flat_map(|p| p.offered_models().into_iter().map(move |m| (p, m)))
                .collect();
            let full = |(p, m): &(&ProviderConfig, String)| format!("{}/{m}", p.name);
            let exact: Vec<_> = offered
                .iter()
                .filter(|o| full(o).eq_ignore_ascii_case(wanted))
                .collect();
            let named: Vec<_> = if exact.is_empty() {
                offered
                    .iter()
                    .filter(|(p, m)| {
                        m.eq_ignore_ascii_case(wanted)
                            || model_display_name(p, m).eq_ignore_ascii_case(wanted)
                    })
                    .collect()
            } else {
                exact
            };
            // Loosely written ("gpt astra 6.3"): every word of it is in the
            // model's names, in any order.
            // When it names several, one with no other words wins ("gpt
            // 6.3" is gpt-6.3, not gpt-6.3-astra).
            let named: Vec<_> = if named.is_empty() {
                let mut words = tokens(wanted);
                words.sort();
                words.dedup();
                let names = |o: &(&ProviderConfig, String)| {
                    [full(o), o.1.clone(), model_display_name(o.0, &o.1)].map(|n| {
                        let mut t = tokens(&n);
                        t.sort();
                        t.dedup();
                        t
                    })
                };
                let loose: Vec<_> = offered
                    .iter()
                    .filter(|o| {
                        !words.is_empty()
                            && words.iter().all(|w| names(o).iter().any(|n| n.contains(w)))
                    })
                    .collect();
                let just: Vec<_> = loose
                    .iter()
                    .copied()
                    .filter(|o| names(o).contains(&words))
                    .collect();
                if loose.len() > 1 && just.len() == 1 {
                    just
                } else {
                    loose
                }
            } else {
                named
            };
            let pick = match named.as_slice() {
                [] => bail!(
                    "unknown model '{wanted}'. Valid models: {}",
                    offered.iter().map(full).collect::<Vec<_>>().join(", ")
                ),
                [one] => *one,
                many => {
                    let lasts: Vec<_> = many.iter().filter(|(p, _)| p.name == last.name).collect();
                    match lasts.as_slice() {
                        [one] => **one,
                        _ => bail!(
                            "'{wanted}' matches more than one model; name one of: {}",
                            many.iter().map(|o| full(o)).collect::<Vec<_>>().join(", ")
                        ),
                    }
                }
            };
            let default = pick.0.efforts().iter().find(|e| **e == DEFAULT_EFFORT);
            ProviderConfig {
                model: pick.1.clone(),
                effort: default.map(|e| e.to_string()),
                ..pick.0.clone()
            }
        }
    };
    if let Some(wanted) = effort.map(str::trim).filter(|e| !e.is_empty()) {
        let levels = chosen.efforts();
        let Some(level) = levels.iter().find(|l| l.eq_ignore_ascii_case(wanted)) else {
            bail!(
                "{}/{} doesn't take the reasoning effort '{wanted}'. Valid efforts: {}",
                chosen.name,
                chosen.model,
                levels.join(", ")
            );
        };
        chosen.effort = Some(level.to_string());
    }
    Ok(chosen)
}

/// The words of a model's name, for [`choose`]'s loose match: lowercase,
/// split on anything but letters, digits and dots, so a version (`6.3`)
/// stays one word. `GPT-6.3 Astra` → `gpt`, `6.3`, `astra`.
pub(crate) fn tokens(name: &str) -> Vec<String> {
    name.split(|c: char| !(c.is_alphanumeric() || c == '.'))
        .map(|t| t.trim_matches('.').to_lowercase())
        .filter(|t| !t.is_empty())
        .collect()
}

/// A call's one-line summary: the issue.
pub fn summarize(input: &Value) -> String {
    match parse(input) {
        Ok(r) => format!("#{}", r.issue),
        Err(_) => String::new(),
    }
}

/// The call's result, for the model and the UI's card: [`Started`] as JSON,
/// with a note for the model. `continues`: the call said what comes after it.
pub fn result_text(started: &Started, continues: bool) -> String {
    let note = if started.continuation.is_some() {
        "The worktree chat started with the prompt. agentex resumes this chat with a message once its run ends well; if it fails or is stopped, nothing continues and the card says so. Tell the user in one short sentence that you handed the issue off (number and branch) and what you'll do after it, then end your turn: don't wait, poll or do that work now."
    } else if continues && !started.existing {
        "The worktree chat started with the prompt, but what comes after it couldn't be registered: this chat won't resume by itself. Tell the user in one or two short sentences that you handed the issue off (number and branch) and that they must ask here for the next step once it is done. Then end your turn."
    } else if continues {
        "The issue already had this worktree chat; nothing new was started, the prompt was not sent, and this chat won't resume by itself. If the user asked for something new on it, send that with follow_up_worktree (`task` is this session_id), with the same `then` and `authorization`. Otherwise tell them in one or two short sentences that the issue is already being worked on in that worktree, which the card here opens, and that they must ask here for the next step once it is done. Then end your turn."
    } else if started.existing {
        "The issue already had this worktree chat; nothing new was started and the prompt was not sent. If the user asked for something new on it, send that with follow_up_worktree (`task` is this session_id). Otherwise tell them in one short sentence that the issue is already being worked on in that worktree, which the card here opens; then end your turn."
    } else {
        "The worktree chat started with the prompt. Tell the user in one short sentence that you handed the issue off to it (number and branch), and that the card here opens it; you don't follow up on it unless they ask. Then end your turn."
    };
    let mut note = note.to_string();
    if started.warning.is_some() {
        note.push_str(" Also tell the user what `warning` says, with the reset time.");
    }
    let mut v = serde_json::to_value(started).unwrap_or_default();
    v["note"] = json!(note);
    serde_json::to_string_pretty(&v).unwrap_or_default()
}

/// The [`Started`] of a successful call's result ([`result_text`]).
pub fn parse_result(content: &str) -> Option<Started> {
    first_json(content)
}

/// The JSON a tool's result starts with: a PostToolUse hook may add its
/// context after it.
pub(crate) fn first_json<T: serde::de::DeserializeOwned>(content: &str) -> Option<T> {
    let mut values = serde_json::Deserializer::from_str(content).into_iter();
    values.next()?.ok()
}

/// What the model is told when it calls the tool outside the local chat.
pub const NOT_LOCAL: &str =
    "start_worktree only runs in Project chat; this chat can do the work itself.";

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn parses_the_issue_as_a_number_or_text() {
        let r = parse(&json!({ "issue": 12, "prompt": " Fix it " })).unwrap();
        assert_eq!(
            r,
            Request {
                issue: 12,
                prompt: "Fix it".into(),
                model: None,
                effort: None,
                reason: None,
                then: None,
            }
        );
        assert_eq!(
            parse(&json!({ "issue": "#7", "prompt": "x" }))
                .unwrap()
                .issue,
            7
        );
        assert!(parse(&json!({ "issue": 0, "prompt": "x" })).is_err());
        assert!(parse(&json!({ "issue": "abc", "prompt": "x" })).is_err());
        assert!(parse(&json!({ "issue": 3, "prompt": "  " })).is_err());
        assert_eq!(summarize(&json!({ "issue": 3, "prompt": "x" })), "#3");
    }

    #[test]
    fn parses_the_model_and_effort_when_given() {
        let r = parse(&json!({ "issue": 1, "prompt": "x", "model": " opus ", "effort": "high" }))
            .unwrap();
        assert_eq!(r.model.as_deref(), Some("opus"));
        assert_eq!(r.effort.as_deref(), Some("high"));
        let blank =
            parse(&json!({ "issue": 1, "prompt": "x", "model": " ", "effort": "" })).unwrap();
        assert_eq!((blank.model, blank.effort), (None, None));
        for spec in [spec(&[]), spec(&found())] {
            let props = &spec.schema["properties"];
            assert!(props["model"].is_object() && props["effort"].is_object());
            assert_eq!(spec.schema["required"], json!(["issue", "prompt"]));
        }
    }

    #[test]
    fn parses_the_reason_as_one_line() {
        let reason = |v: Value| {
            parse(&json!({ "issue": 1, "prompt": "x", "reason": v }))
                .unwrap()
                .reason
        };
        assert_eq!(
            reason(json!(" Clear scope,\n  with tests. ")).as_deref(),
            Some("Clear scope, with tests.")
        );
        assert_eq!(reason(json!(" ")), None);
        assert_eq!(reason(json!(3)), None);
    }

    /// Claude Code's aliases, as its catalog resolves them.
    fn latest(id: &str) -> Option<String> {
        ["default", "opus"]
            .contains(&id)
            .then(|| "claude-opus-5-6".to_string())
    }

    /// A config where the user enabled `models` of each provider.
    fn enabled(providers: &[(&str, ApiKind, &[&str])]) -> Config {
        let mut c = config();
        c.default = "none".into();
        c.providers.clear();
        for (name, api, models) in providers {
            let mut p = ProviderConfig::new(name, *api, "http://h", models[0]);
            p.models = models
                .iter()
                .map(|m| crate::config::ModelEntry::new(m))
                .collect();
            p.api_key = Some("k".into());
            c.providers.insert(name.to_string(), p);
            c.in_file.insert(name.to_string());
        }
        c
    }

    fn strong() -> Config {
        enabled(&[
            (
                "claude-code",
                ApiKind::ClaudeCode,
                &["default", "opus", "sonnet", "haiku"],
            ),
            (
                "codex",
                ApiKind::Codex,
                &["gpt-6.3-astra", "gpt-6.1-terra", "gpt-6.2-astra"],
            ),
            (
                "antigravity",
                ApiKind::Antigravity,
                &[
                    "default",
                    "gemini-pro-orchestrator-neon",
                    "gemini-4-neon",
                    "gemini-4-carbon",
                    "claude-opus-5-5",
                ],
            ),
            ("deepseek", ApiKind::Openai, &["deepseek-flash"]),
        ])
    }

    /// A candidate of each family.
    pub(crate) fn found() -> Vec<Candidate> {
        candidates_with(&strong(), latest)
    }

    fn names(c: &Config) -> Vec<String> {
        candidates_with(c, latest)
            .into_iter()
            .map(|c| c.name)
            .collect()
    }

    #[test]
    fn the_candidates_are_the_enabled_strong_models_once_each() {
        let c = strong();
        assert_eq!(
            names(&c),
            [
                "claude-code/opus",
                "codex/gpt-6.3-astra",
                "antigravity/gemini-4-neon"
            ]
        );
        // Each name and effort is one `choose` takes.
        let last = c.providers["deepseek"].clone();
        for k in candidates_with(&c, latest) {
            for e in k.efforts {
                let p = choose(&c, &last, Some(&k.name), Some(e)).unwrap();
                assert_eq!(format!("{}/{}", p.name, p.model), k.name);
            }
            assert!(k.efforts.contains(&"medium") && k.efforts.contains(&"high"));
        }
        // One turned off goes.
        let c = enabled(&[("codex", ApiKind::Codex, &["gpt-6.1-terra"])]);
        assert_eq!(names(&c), [""; 0]);
    }

    #[test]
    fn the_newest_of_a_family_is_the_candidate() {
        let only = |api, models: &[&str]| names(&enabled(&[("p", api, models)]));
        // Compared as numbers, whatever their order in the list.
        assert_eq!(
            only(
                ApiKind::Codex,
                &["gpt-6.9-astra", "gpt-6.10-astra", "gpt-6-astra"]
            ),
            ["p/gpt-6.10-astra"]
        );
        assert_eq!(
            only(ApiKind::Codex, &["gpt-7-astra", "gpt-6.3-astra"]),
            ["p/gpt-7-astra"]
        );
        // Another model with the family's name in it isn't one.
        assert_eq!(
            only(ApiKind::Codex, &["gpt-7-astra-mini", "gpt-6.3-astra"]),
            ["p/gpt-6.3-astra"]
        );
        // The alias, over an older version and over `default`.
        assert_eq!(
            only(
                ApiKind::ClaudeCode,
                &["claude-opus-5-5", "default", "opus", "opus[1m]"]
            ),
            ["p/opus"]
        );
        // `default` alone, while it is Opus.
        assert_eq!(only(ApiKind::ClaudeCode, &["default"]), ["p/default"]);
        // A version newer than the alias resolves to.
        assert_eq!(
            only(ApiKind::ClaudeCode, &["opus", "claude-opus-6"]),
            ["p/claude-opus-6"]
        );
        // Before Claude Code said what its aliases are, `opus` is the latest
        // and `default` unknown.
        let c = enabled(&[(
            "p",
            ApiKind::ClaudeCode,
            &["default", "claude-opus-5-6", "opus"],
        )]);
        let found = candidates_with(&c, |_| None);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "p/opus");
        // The same model on an API and on a subscription: the latter.
        let c = enabled(&[
            ("a", ApiKind::ClaudeCode, &["claude-opus-5-6"]),
            ("b", ApiKind::Anthropic, &["anthropic/claude-opus-5.6"]),
        ]);
        assert_eq!(names(&c), ["a/claude-opus-5-6"]);
    }

    #[test]
    fn a_provider_the_user_never_set_up_has_no_candidates() {
        let mut c = strong();
        c.in_file.clear();
        assert_eq!(names(&c), [""; 0]);
        // The default is in use without being saved.
        c.default = "claude-code".into();
        assert_eq!(names(&c), ["claude-code/opus"]);
        // An API without a key can't run.
        let mut c = enabled(&[("b", ApiKind::Anthropic, &["claude-opus-5-6"])]);
        assert_eq!(names(&c).len(), 1);
        c.providers.get_mut("b").unwrap().api_key = None;
        assert_eq!(names(&c), [""; 0]);
    }

    #[test]
    fn the_tool_and_the_prompt_agree_on_who_chooses() {
        let found = found();
        let tool = spec(&found);
        let prompt = crate::prompt::local_section(true);
        for text in [&tool.description, &prompt] {
            for rule in [
                "Choose what they left open yourself, without asking",
                "uncertainty and risk",
                "say why in `reason`",
                "stands out, leave out wh",
                EFFORT_RULE,
            ] {
                assert!(text.contains(rule), "missing {rule:?} in {text}");
            }
            assert!(!text.contains("only when the user names a model or"));
            assert!(!text.contains("doubt or risk") && !text.contains("{effort}"));
            assert_eq!(crate::prompt::emphasis(text), None, "{text}");
        }
        assert!(tool.description.contains("never replaced"));
        assert!(prompt.contains("the user named, if given, unchanged"));
        for c in &found {
            let line = format!("`{}` ({}): {}.", c.name, c.display, c.suits);
            assert!(tool.description.contains(&line), "{}", tool.description);
            assert!(tool.description.contains(&c.efforts.join(", ")));
        }
        assert_eq!(tool.description.matches("wait for its turn").count(), 1);
        assert!(tool.schema["properties"]["reason"].is_object());

        // With none, only the user picks, as before there were any.
        let tool = spec(&[]);
        let prompt = crate::prompt::local_section(false);
        assert!(
            tool.description
                .contains("set them only when the user names")
        );
        assert!(prompt.contains("Pass the `model` and `effort` the user named, if given. If a"));
        for text in [&tool.description, &prompt] {
            assert!(!text.contains("reason`") && !text.contains("yourself, without asking"));
        }
        assert!(tool.schema["properties"]["reason"].is_null());
    }

    fn config() -> Config {
        let mut providers = std::collections::BTreeMap::new();
        for (name, api, model) in [
            ("claude", ApiKind::ClaudeCode, "default"),
            ("deepseek", ApiKind::Openai, "deepseek-chat"),
            ("other", ApiKind::Openai, "deepseek-chat"),
            ("third", ApiKind::Anthropic, "shared"),
            ("fourth", ApiKind::Anthropic, "shared"),
        ] {
            providers.insert(
                name.to_string(),
                ProviderConfig::new(name, api, "http://h", model),
            );
        }
        Config {
            default: "deepseek".into(),
            providers,
            in_file: Default::default(),
            mcp_servers: Default::default(),
            web_search: None,
            followup: Default::default(),
            memory: true,
            appearance: Default::default(),
            check_updates: true,
            keep_tasks_current: true,
            default_mode: crate::agent::Mode::Default,
            sounds: Default::default(),
        }
    }

    #[test]
    fn without_a_model_or_effort_it_is_the_last_used() {
        let c = config();
        let last = ProviderConfig {
            effort: Some("low".into()),
            ..c.providers["deepseek"].clone()
        };
        let key = |p: ProviderConfig| (p.name, p.model, p.effort);
        let want = key(last.clone());
        assert_eq!(key(choose(&c, &last, None, None).unwrap()), want);
        assert_eq!(key(choose(&c, &last, Some(" "), Some("")).unwrap()), want);
    }

    #[test]
    fn a_valid_model_and_effort_are_taken() {
        let c = config();
        let last = c.providers["deepseek"].clone();
        let p = choose(&c, &last, Some("Opus"), Some("HIGH")).unwrap();
        assert_eq!(
            (p.name.as_str(), p.model.as_str(), p.effort.as_deref()),
            ("claude", "opus", Some("high"))
        );
        let p = choose(&c, &last, Some("other/deepseek-chat"), None).unwrap();
        assert_eq!(p.name, "other");
        // Offered by two providers: the last used one's.
        let p = choose(&c, &last, Some("deepseek-chat"), Some("minimal")).unwrap();
        assert_eq!(
            (p.name.as_str(), p.effort.as_deref()),
            ("deepseek", Some("minimal"))
        );
        // Only the effort: on the last used model.
        let p = choose(&c, &last, None, Some("medium")).unwrap();
        assert_eq!(
            (p.name.as_str(), p.model.as_str()),
            ("deepseek", "deepseek-chat")
        );
    }

    #[test]
    fn a_model_without_an_effort_starts_at_medium() {
        let mut c = config();
        for p in c.providers.values_mut() {
            p.effort = Some("high".into());
        }
        let last = c.providers["deepseek"].clone();
        let effort = |model, effort| choose(&c, &last, model, effort).unwrap().effort;
        // Not the provider's saved one, nor the last chat's.
        for model in ["opus", "deepseek/deepseek-chat"] {
            assert_eq!(effort(Some(model), None).as_deref(), Some("medium"));
        }
        // One the user names is used as is.
        for named in ["low", "high", "max"] {
            assert_eq!(effort(Some("opus"), Some(named)).as_deref(), Some(named));
        }
        // Without either, the model last used as it was.
        assert_eq!(effort(None, None).as_deref(), Some("high"));
    }

    #[test]
    fn an_invalid_model_or_effort_names_the_valid_ones() {
        let c = config();
        let last = c.providers["deepseek"].clone();
        let e = choose(&c, &last, Some("gpt-9"), None)
            .unwrap_err()
            .to_string();
        assert!(e.contains("unknown model 'gpt-9'"), "{e}");
        assert!(
            e.contains("claude/opus") && e.contains("deepseek/deepseek-chat"),
            "{e}"
        );
        let e = choose(&c, &last, Some("opus"), Some("minimal"))
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("Valid efforts: low, medium, high, xhigh, max"),
            "{e}"
        );
        let e = choose(&c, &last, Some("shared"), None)
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("fourth/shared") && e.contains("third/shared"),
            "{e}"
        );
    }

    #[test]
    fn the_result_reads_back() {
        let s = Started {
            issue: 9,
            title: String::new(),
            branch: "fix-login-9".into(),
            path: "/w/fix-login-9".into(),
            session_id: "abc".into(),
            existing: true,
            model: Some("GPT-6.3 Astra".into()),
            effort: Some("high".into()),
            reason: None,
            continuation: None,
            warning: None,
        };
        let text = result_text(&s, false);
        assert!(!text.contains("\"reason\""));
        assert!(text.contains("already had"));
        assert_eq!(s.model_label().as_deref(), Some("GPT-6.3 Astra · high"));
        assert_eq!(parse_result(&text), Some(s));
        assert_eq!(parse_result("Refused: no"), None);
    }

    #[test]
    fn the_reason_is_saved_and_shown_only_when_the_choice_was_applied() {
        let s = Started {
            issue: 9,
            title: String::new(),
            branch: "b".into(),
            path: "/w/b".into(),
            session_id: "abc".into(),
            existing: false,
            model: None,
            effort: None,
            reason: Some("Well-defined, with tests.".into()),
            continuation: None,
            warning: None,
        };
        let read = parse_result(&result_text(&s, false)).unwrap();
        assert_eq!(read, s);
        assert_eq!(read.shown_reason(), Some("Well-defined, with tests."));
        let found = Started {
            existing: true,
            ..s
        };
        assert_eq!(found.shown_reason(), None);
    }

    #[test]
    fn a_result_saved_without_a_model_still_reads() {
        let old = r#"{"issue":9,"title":"","branch":"b","path":"/w/b","session_id":"abc","existing":false}"#;
        let s = parse_result(old).unwrap();
        assert_eq!((s.model.as_deref(), s.effort.as_deref()), (None, None));
        assert_eq!(s.model_label(), None);
        assert_eq!(s.shown_reason(), None);
        let no_effort = Started {
            model: Some("Opus".into()),
            ..s
        };
        assert_eq!(no_effort.model_label().as_deref(), Some("Opus"));
    }

    fn with_codex() -> Config {
        use crate::config::ModelEntry;
        let mut c = config();
        let mut codex = ProviderConfig::new("codex", ApiKind::Codex, "http://h", "gpt-6.3-astra");
        codex.models = vec![
            ModelEntry::named("gpt-6.3-astra", Some("GPT-6.3 Astra")),
            ModelEntry::named("gpt-6.3", Some("GPT-6.3")),
            ModelEntry::named("gpt-5.5", Some("GPT-5.5")),
        ];
        c.providers.insert("codex".into(), codex);
        c
    }

    #[test]
    fn a_loosely_written_model_matches_in_any_order() {
        let c = with_codex();
        let last = c.providers["deepseek"].clone();
        for wanted in [
            "gpt astra 6.3",
            "astra 6.3",
            "GPT-6.3 Astra",
            "gpt 6.3 astra",
            "codex astra",
        ] {
            let p = choose(&c, &last, Some(wanted), None).unwrap();
            assert_eq!(
                (p.name.as_str(), p.model.as_str()),
                ("codex", "gpt-6.3-astra"),
                "{wanted}"
            );
        }
        // Of several, the one with no other words.
        let p = choose(&c, &last, Some("gpt 6.3"), None).unwrap();
        assert_eq!(p.model, "gpt-6.3");
        // Words match whole: "6" isn't "6.3".
        assert!(choose(&c, &last, Some("astra 6"), None).is_err());
    }

    #[test]
    fn a_loose_name_of_several_models_is_ambiguous_or_unknown() {
        let c = with_codex();
        let last = c.providers["deepseek"].clone();
        let e = choose(&c, &last, Some("gpt"), None)
            .unwrap_err()
            .to_string();
        assert!(e.contains("more than one model"), "{e}");
        assert!(
            e.contains("codex/gpt-6.3-astra") && e.contains("codex/gpt-5.5"),
            "{e}"
        );
        // Several providers offer it: the last used one's.
        let p = choose(&c, &last, Some("chat deepseek"), None).unwrap();
        assert_eq!(p.name, "deepseek");
        let e = choose(&c, &last, Some("astra 7"), None)
            .unwrap_err()
            .to_string();
        assert!(e.contains("unknown model 'astra 7'"), "{e}");
    }

    #[test]
    fn what_comes_after_the_task_needs_the_users_words() {
        let call = |v: Value| parse(&v).map(|r| r.then);
        assert_eq!(call(json!({ "issue": 3, "prompt": "x" })).unwrap(), None);
        assert!(call(json!({ "issue": 3, "prompt": "x", "then": "merge it" })).is_err());
        let then = call(json!({
            "issue": 3, "prompt": "x", "then": "Merge it.", "authorization": "then merge it",
        }))
        .unwrap()
        .unwrap();
        assert_eq!(then.then, "Merge it.");
        assert_eq!(then.authorization, "then merge it");
    }

    #[test]
    fn the_result_says_whether_the_chat_resumes() {
        let s = |existing, continuation: Option<&str>| Started {
            issue: 3,
            title: "T".into(),
            branch: "t-3".into(),
            path: "/w/t-3".into(),
            session_id: "s".into(),
            existing,
            model: None,
            effort: None,
            reason: None,
            continuation: continuation.map(String::from),
            warning: None,
        };
        let registered = result_text(&s(false, Some("then-1")), true);
        assert!(registered.contains("agentex resumes this chat"));
        assert_eq!(
            parse_result(&registered).unwrap().continuation.as_deref(),
            Some("then-1")
        );
        for existing in [false, true] {
            assert!(result_text(&s(existing, None), true).contains("won't resume by itself"));
            assert!(!result_text(&s(existing, None), false).contains("resume"));
        }
    }
}
