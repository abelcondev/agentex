//! Context compaction: when a conversation nears the provider's context
//! window, older messages are summarized into one user message and only the
//! recent tail is kept verbatim. Works the same for every provider.

use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::config::{ApiKind, ProviderConfig};
use crate::message::{Block, Message, Role, Usage};
use crate::provider::{self, Request};
use crate::tools::{self, Todo};

/// Fraction of the window the recent tail may take (estimated).
const KEEP_FRACTION: u64 = 5;
/// Tool outputs longer than this are cut in the transcript sent for summary.
const TOOL_OUTPUT_CHARS: usize = 1500;
/// Leading marker of a summary message, so later compactions can spot it.
pub const SUMMARY_MARKER: &str = "[Summary of the earlier conversation]";

const SYSTEM: &str = "\
You compress the history of a coding session between a user and a coding agent, \
so the agent can continue the work with only your summary and the most recent messages.

Write a dense summary with these sections:
- Goal: what the user asked for, in their words where it matters, including constraints and preferences.
- Done so far: changes made (files and what changed), commands run and their outcome, decisions taken and why.
- Current state: what works, what fails (exact error messages), what was being attempted last.
- Next steps: what remains, in order.
- Key facts: file paths, function names, APIs, config values and other details the agent will need.

Be specific; keep names and paths exact. Do not invent anything not in the transcript.";

/// Should the history be compacted before the next request? `context_tokens`
/// is the prompt size of the last request.
pub fn needed(cfg: &ProviderConfig, context_tokens: u64) -> bool {
    context_tokens > 0 && context_tokens > limit(cfg)
}

/// The prompt size past which the history is compacted before the next
/// request: room for a full response within 90% of the window.
pub fn limit(cfg: &ProviderConfig) -> u64 {
    (cfg.context_window / 10 * 9).saturating_sub(u64::from(cfg.max_tokens))
}

/// What an image counts as, in chars: about 1600 tokens, the most a
/// scaled-down image costs.
const IMAGE_CHARS: usize = 6400;

/// Rough token estimate for a message (about 4 chars per token).
fn estimate(m: &Message) -> u64 {
    let chars: usize = m
        .content
        .iter()
        .map(|b| match b {
            Block::Text { text } => text.len(),
            Block::Image { .. } => IMAGE_CHARS,
            Block::Thinking { thinking, .. } => thinking.len(),
            Block::RedactedThinking { data } => data.len(),
            Block::ToolUse { input, .. } => input.to_string().len(),
            Block::ToolResult {
                content, images, ..
            } => content.len() + images.len() * IMAGE_CHARS,
        })
        .sum();
    chars as u64 / 4 + 1
}

/// Index of the first message to keep verbatim, or `None` if there is nothing
/// worth summarizing. The tail always starts at an assistant message, so no
/// tool result is separated from its call; the summary goes before it.
pub fn split_point(history: &[Message], context_window: u64) -> Option<usize> {
    let budget = context_window / KEEP_FRACTION;
    let mut used = 0;
    let mut cut = None;
    for (i, m) in history.iter().enumerate().rev() {
        used += estimate(m);
        if used > budget && cut.is_some() {
            break;
        }
        if m.role == Role::Assistant {
            cut = Some(i);
        }
    }
    // Need at least two messages before the tail to make a summary worthwhile.
    cut.filter(|&i| i >= 2)
}

/// Plain-text rendering of messages for the summarizer, with long tool output
/// cut. Keeps the end if the whole thing exceeds `max_chars`.
pub(crate) fn transcript(messages: &[Message], max_chars: usize) -> String {
    let mut out = String::new();
    for m in messages {
        for b in &m.content {
            match (m.role, b) {
                (Role::User, Block::Text { text }) => out.push_str(&format!("\n## User\n{text}\n")),
                (_, Block::Image { .. }) => out.push_str("\n[image]\n"),
                (Role::Assistant, Block::Text { text }) => {
                    out.push_str(&format!("\n## Assistant\n{text}\n"))
                }
                (_, Block::ToolUse { name, input, .. }) => out.push_str(&format!(
                    "\n## Tool call: {name}\n{}\n",
                    tool_input(name, input)
                )),
                (
                    _,
                    Block::ToolResult {
                        content, is_error, ..
                    },
                ) => {
                    let label = if *is_error {
                        "Tool error"
                    } else {
                        "Tool result"
                    };
                    let cut = provider::truncate(content, TOOL_OUTPUT_CHARS);
                    let more = if cut.len() < content.len() {
                        "\n… [cut]"
                    } else {
                        ""
                    };
                    out.push_str(&format!("\n## {label}\n{cut}{more}\n"));
                }
                _ => {}
            }
        }
    }
    if out.len() > max_chars {
        let mut start = out.len() - max_chars;
        while !out.is_char_boundary(start) {
            start += 1;
        }
        out = format!("[… earliest part omitted]\n{}", &out[start..]);
    }
    out
}

/// Summary plus the edit's full content for write/edit, so the summary can
/// mention what changed.
fn tool_input(name: &str, input: &Value) -> String {
    let summary = tools::summarize(name, input);
    match name {
        "write" | "edit" => {
            let s = input.to_string();
            format!("{summary}\n{}", provider::truncate(&s, TOOL_OUTPUT_CHARS))
        }
        _ => summary,
    }
}

fn todo_list(todos: &[Todo]) -> String {
    todos
        .iter()
        .map(|t| format!("- [{}] {}", t.status, t.content))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The request for the summary; the user's `/compact` instructions, if any,
/// go after it as in ZCode ("Additional Instructions:").
fn summary_prompt(transcript: &str, instructions: Option<&str>) -> String {
    let mut prompt = format!(
        "Summarize this coding session transcript.\n\n<transcript>{transcript}\n</transcript>"
    );
    if let Some(extra) = instructions.map(str::trim).filter(|s| !s.is_empty()) {
        prompt.push_str(&format!("\n\nAdditional Instructions:\n{extra}"));
    }
    prompt
}

pub struct Compacted {
    pub history: Vec<Message>,
    pub usage: Usage,
    /// Messages replaced by the summary.
    pub summarized: usize,
    /// For each old message index, its index in the new history; `None` if
    /// it was summarized or left empty.
    pub new_index: Vec<Option<usize>>,
}

/// What started a compaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger<'a> {
    /// The context is nearly full: the recent tail is kept verbatim.
    Auto,
    /// `/compact [instructions]`: as in ZCode, the whole history is
    /// summarized, following the instructions if given.
    Manual(Option<&'a str>),
}

/// Summarizes everything before the split point ([`Trigger::Auto`]) or the
/// whole history ([`Trigger::Manual`]). See [`rebuild`] for what happens to
/// thinking in the kept tail.
pub async fn compact(
    http: &reqwest::Client,
    cfg: &ProviderConfig,
    history: &[Message],
    todos: &[Todo],
    trigger: Trigger<'_>,
    cancel: &CancellationToken,
) -> anyhow::Result<Option<Compacted>> {
    let (cut, instructions) = match trigger {
        Trigger::Auto => (split_point(history, cfg.context_window), None),
        Trigger::Manual(instructions) => {
            ((!history.is_empty()).then_some(history.len()), instructions)
        }
    };
    let Some(cut) = cut else {
        return Ok(None);
    };
    // About 3 chars per token, using at most half the window for the input.
    let max_chars = (cfg.context_window / 2 * 3) as usize;
    let prompt = summary_prompt(&transcript(&history[..cut], max_chars), instructions);
    let messages = [Message::user_text(prompt)];
    let req = Request {
        context: None,
        system: SYSTEM,
        messages: &messages,
        tools: &[],
    };
    let mut cfg = cfg.clone();
    cfg.max_tokens = cfg.max_tokens.min(8192);
    let out = provider::complete(http, &cfg, &req, &mut |_| {}, cancel).await?;
    let summary: String = out
        .blocks
        .iter()
        .filter_map(|b| match b {
            Block::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    if summary.trim().is_empty() {
        anyhow::bail!("the model returned an empty summary");
    }

    let mut text = format!("{SUMMARY_MARKER}\n\n{}", summary.trim());
    if !todos.is_empty() {
        text.push_str(&format!("\n\nCurrent todo list:\n{}", todo_list(todos)));
    }
    let (new, new_index) = rebuild(Message::user_text(text), history, cut, cfg.api);
    Ok(Some(Compacted {
        history: new,
        usage: out.usage,
        summarized: cut,
        new_index,
    }))
}

/// The new history: `summary`, then the messages from `cut` on, with where
/// each old message went.
///
/// On the Anthropic API thinking blocks in the kept tail are dropped: their
/// signatures are bound to the original conversation, which no longer exists
/// after the rewrite. OpenAI-compatible reasoning (DeepSeek, GLM) has no
/// signature, and those APIs require it back on assistant turns that made
/// tool calls, which a compaction in the middle of a turn keeps; so it stays.
fn rebuild(
    summary: Message,
    history: &[Message],
    cut: usize,
    api: ApiKind,
) -> (Vec<Message>, Vec<Option<usize>>) {
    let mut new = vec![summary];
    let mut new_index = vec![None; history.len()];
    for (i, m) in history.iter().enumerate().skip(cut) {
        let content: Vec<Block> = m
            .content
            .iter()
            .filter(|b| {
                api == ApiKind::Openai
                    || !matches!(b, Block::Thinking { .. } | Block::RedactedThinking { .. })
            })
            .cloned()
            .collect();
        if !content.is_empty() {
            new_index[i] = Some(new.len());
            new.push(Message {
                role: m.role,
                content,
            });
        }
    }
    (new, new_index)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn assistant_tool(id: &str) -> Message {
        Message {
            role: Role::Assistant,
            content: vec![
                Block::Thinking {
                    thinking: "t".into(),
                    signature: Some("s".into()),
                },
                Block::ToolUse {
                    id: id.into(),
                    name: "read".into(),
                    input: json!({"path": "a"}),
                },
            ],
        }
    }

    fn result(id: &str, size: usize) -> Message {
        Message {
            role: Role::User,
            content: vec![Block::ToolResult {
                tool_use_id: id.into(),
                content: "x".repeat(size),
                is_error: false,
                images: Vec::new(),
                output: None,
            }],
        }
    }

    #[test]
    fn split_starts_at_assistant_and_respects_budget() {
        let mut h = vec![Message::user_text("do it")];
        for i in 0..10 {
            h.push(assistant_tool(&i.to_string()));
            h.push(result(&i.to_string(), 4000)); // ~1000 tokens each
        }
        // Budget 2500 tokens (window/5): keeps the last two exchanges.
        let cut = split_point(&h, 12_500).unwrap();
        assert_eq!(h[cut].role, Role::Assistant);
        assert_eq!(cut, h.len() - 4);
        // Small histories are left alone.
        assert_eq!(split_point(&h[..3], 12_500), None);
    }

    #[test]
    fn kept_tail_keeps_reasoning_only_for_openai_apis() {
        let h = vec![
            Message::user_text("do it"),
            assistant_tool("1"),
            result("1", 10),
            assistant_tool("2"),
            result("2", 10),
        ];
        let thinking = |m: &Message| {
            m.content
                .iter()
                .any(|b| matches!(b, Block::Thinking { .. }))
        };
        let (new, index) = rebuild(Message::user_text("summary"), &h, 3, ApiKind::Openai);
        assert_eq!(new.len(), 3);
        assert!(
            thinking(&new[1]),
            "DeepSeek and GLM need the reasoning back"
        );
        assert_eq!(index, [None, None, None, Some(1), Some(2)]);
        let (new, _) = rebuild(Message::user_text("summary"), &h, 3, ApiKind::Anthropic);
        assert!(!thinking(&new[1]), "signatures don't survive the rewrite");
        assert_eq!(new[1].content.len(), 1);
    }

    #[test]
    fn transcript_cuts_tool_output_and_keeps_the_end() {
        let h = vec![
            Message::user_text("start"),
            assistant_tool("1"),
            result("1", 5000),
        ];
        let t = transcript(&h, 100_000);
        assert!(t.contains("## User\nstart") && t.contains("… [cut]"));
        assert!(t.len() < 2000);
        let short = transcript(&h, 300);
        assert!(short.starts_with("[… earliest part omitted]"));
    }

    #[test]
    fn instructions_go_after_the_transcript() {
        let plain = summary_prompt("T", None);
        assert!(!plain.contains("Additional Instructions"));
        assert_eq!(summary_prompt("T", Some("  ")), plain);
        let p = summary_prompt("T", Some(" keep the API notes "));
        assert!(p.ends_with("</transcript>\n\nAdditional Instructions:\nkeep the API notes"));
    }

    #[test]
    fn threshold() {
        let cfg: ProviderConfig = serde_json::from_value(json!({
            "api": "openai", "base_url": "http://x", "model": "m",
            "max_tokens": 10_000, "context_window": 100_000,
        }))
        .unwrap();
        assert!(!needed(&cfg, 79_000));
        assert!(needed(&cfg, 81_000));
        assert!(!needed(&cfg, 0));
    }
}
