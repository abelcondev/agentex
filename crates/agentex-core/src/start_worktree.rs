//! The start_worktree tool, offered only in a project's local chat (see
//! [`crate::agent::Agent::local_read_only`]): it hands a GitHub issue to a
//! worktree chat, as the Issues pane's "Work on it in a worktree" does, with
//! the prompt the local chat wrote. The UI makes the worktree and starts its
//! chat (or finds the issue's worktree, if it has one), and answers with
//! where it is ([`Started`]). Fire and forget: the local chat neither
//! messages nor watches that chat afterwards; the user talks to it.

use std::path::PathBuf;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::{Config, ProviderConfig};
use crate::model_name::model_display_name;
use crate::provider::ToolSpec;

pub const TOOL: &str = "start_worktree";

/// What the tool is asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    /// The GitHub issue's number.
    pub issue: u64,
    /// The worktree chat's first prompt.
    pub prompt: String,
    /// The model to start it on, as the user named it; `None`, the model
    /// last used. See [`choose`].
    pub model: Option<String>,
    /// The reasoning effort to start it with; `None`, the model's own.
    pub effort: Option<String>,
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
}

pub fn spec() -> ToolSpec {
    ToolSpec {
        name: TOOL.into(),
        description: "\
Hand a GitHub issue to its own worktree chat: agentex makes a git worktree for the issue on a new branch and starts a chat there whose agent works on it, with `prompt` as its first message. Use it when the user asks to work on, implement or fix an issue (\"work on #12\"): code isn't changed in this chat, so the work is done there. When a change has no issue, propose filing one; once the user agrees, file it with `gh issue create` and hand it off here. Never make the worktree or branch yourself.

- `prompt` is all that agent gets; it doesn't see this conversation. Start with what to do and the issue's number, then add what was settled here that the issue doesn't say (decisions, constraints, findings). It can read the issue itself with `gh issue view`.
- One agent per worktree: if the issue already has one, it is returned instead and the prompt isn't sent.
- Fire and forget: you can't message or watch that chat afterwards; the user talks to it from now on. Don't wait for it or report on its work. To correct or add to the task later, comment on its issue (`gh issue comment`): agentex ends the prompt with a line telling that agent to re-read the issue's comments before each commit and before opening the PR.
- The user stays in this chat. Once the call succeeds, tell them in one short sentence that you handed the issue off (its number and the worktree's branch), and that the card here opens that chat; then end your turn.
- The user asking for the work is the go-ahead; don't ask for confirmation first.
- `model` and `effort`: set them only when the user names a model or a reasoning effort for that chat (\"hand it to a worktree on Opus, high effort\"); left out, it starts on the model last used. A model or effort that isn't available fails with the valid ones, and nothing is started; when retrying, copy a name from that list exactly."
            .into(),
        schema: json!({
            "type": "object",
            "properties": {
                "issue": { "type": "integer", "minimum": 1, "description": "The GitHub issue's number" },
                "prompt": { "type": "string", "description": "The first message of the worktree chat's agent" },
                "model": { "type": "string", "description": "Only when the user names one: the model to start the worktree chat on, like \"opus\" or \"deepseek/deepseek-chat\"" },
                "effort": { "type": "string", "description": "Only when the user names one: the reasoning effort, like \"high\"" }
            },
            "required": ["issue", "prompt"],
            "additionalProperties": false
        }),
    }
}

/// Reads a call's input. The issue may come as a number or as text
/// (`"12"`, `"#12"`).
pub fn parse(input: &Value) -> Result<Request> {
    let issue = match &input["issue"] {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().trim_start_matches('#').parse().ok(),
        _ => None,
    };
    let Some(issue) = issue.filter(|n| *n > 0) else {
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
/// the chosen model's API takes. A wrong one fails with the valid options.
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
            ProviderConfig {
                model: pick.1.clone(),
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
fn tokens(name: &str) -> Vec<String> {
    name.split(|c: char| !(c.is_alphanumeric() || c == '.'))
        .map(|t| t.trim_matches('.').to_lowercase())
        .filter(|t| !t.is_empty())
        .collect()
}

/// The line that closes the first prompt of a worktree chat started from
/// issue `issue`: corrections reach it as the issue's comments (the local
/// chat posts them; there is no messaging between chats), so it re-reads
/// them before committing and before opening the PR.
pub fn corrections_line(issue: u64) -> String {
    format!(
        "Before each commit and before opening the PR, run `gh issue view {issue} --comments`: \
         a comment that corrects the issue overrides its body."
    )
}

/// `prompt` ending with [`corrections_line`], added once: the first prompt
/// of issue `issue`'s worktree chat, however it was started.
pub fn with_corrections(issue: u64, prompt: &str) -> String {
    let line = corrections_line(issue);
    let prompt = prompt.trim_end();
    if prompt.ends_with(&line) {
        prompt.to_string()
    } else if prompt.is_empty() {
        line
    } else {
        format!("{prompt}\n\n{line}")
    }
}

/// A call's one-line summary: the issue.
pub fn summarize(input: &Value) -> String {
    match parse(input) {
        Ok(r) => format!("#{}", r.issue),
        Err(_) => String::new(),
    }
}

/// The call's result, for the model and the UI's card: [`Started`] as JSON,
/// with a note for the model.
pub fn result_text(started: &Started) -> String {
    let note = if started.existing {
        "The issue already had this worktree chat; nothing new was started and the prompt was not sent. Tell the user in one short sentence that the issue is already being worked on in that worktree, which the card here opens; then end your turn."
    } else {
        "The worktree chat started with the prompt. Tell the user in one short sentence that you handed the issue off to it (number and branch), and that the card here opens it; they talk to it from now on and you don't follow up on it. Then end your turn."
    };
    let mut v = serde_json::to_value(started).unwrap_or_default();
    v["note"] = json!(note);
    serde_json::to_string_pretty(&v).unwrap_or_default()
}

/// The [`Started`] of a successful call's result ([`result_text`]).
pub fn parse_result(content: &str) -> Option<Started> {
    serde_json::from_str(content.trim()).ok()
}

/// What the model is told when it calls the tool outside the local chat.
pub const NOT_LOCAL: &str =
    "start_worktree only runs in the project's local chat; this chat can do the work itself.";

#[cfg(test)]
mod tests {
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
    fn the_prompt_ends_with_the_corrections_line_once() {
        let line = corrections_line(12);
        assert!(line.contains("`gh issue view 12 --comments`"), "{line}");
        let p = with_corrections(12, "Fix the login bug (#12)\n");
        assert_eq!(p, format!("Fix the login bug (#12)\n\n{line}"));
        assert_eq!(with_corrections(12, &p), p);
        assert_eq!(with_corrections(12, ""), line);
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
        let props = &spec().schema["properties"];
        assert!(props["model"].is_object() && props["effort"].is_object());
        assert_eq!(spec().schema["required"], json!(["issue", "prompt"]));
    }

    fn config() -> Config {
        use crate::config::ApiKind;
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
        };
        let text = result_text(&s);
        assert!(text.contains("already had"));
        assert_eq!(s.model_label().as_deref(), Some("GPT-6.3 Astra · high"));
        assert_eq!(parse_result(&text), Some(s));
        assert_eq!(parse_result("Refused: no"), None);
    }

    #[test]
    fn a_result_saved_without_a_model_still_reads() {
        let old = r#"{"issue":9,"title":"","branch":"b","path":"/w/b","session_id":"abc","existing":false}"#;
        let s = parse_result(old).unwrap();
        assert_eq!((s.model.as_deref(), s.effort.as_deref()), (None, None));
        assert_eq!(s.model_label(), None);
        let no_effort = Started {
            model: Some("Opus".into()),
            ..s
        };
        assert_eq!(no_effort.model_label().as_deref(), Some("Opus"));
    }

    fn with_codex() -> Config {
        use crate::config::{ApiKind, ModelEntry};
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
}
