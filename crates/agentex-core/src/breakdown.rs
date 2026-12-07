//! What the context window holds, by source, as ZCode's context usage card
//! shows it: the share of the last request's characters that came from the
//! system prompt, the session context and reminders, the skills listing,
//! the built-in and MCP tool definitions, and the conversation itself.

use serde::{Deserialize, Serialize};

use crate::message::{Block, Message};
use crate::prompt::REMINDER_TAG;
use crate::provider::ToolSpec;

/// Where a part of the context came from (ZCode's context sources).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Messages,
    SystemPrompt,
    MetaContext,
    Skills,
    SystemTools,
    McpTools,
}

impl Source {
    /// ZCode's label for the source.
    pub fn label(self) -> &'static str {
        match self {
            Source::Messages => "Messages",
            Source::SystemPrompt => "System prompt",
            Source::MetaContext => "Meta context",
            Source::Skills => "Skills",
            Source::SystemTools => "System tools",
            Source::McpTools => "MCP tools",
        }
    }
}

/// Characters per source in one request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Breakdown {
    pub system_prompt: usize,
    /// The session context (environment, memory, AGENTS.md) and the
    /// reminders in the conversation.
    pub meta_context: usize,
    pub skills: usize,
    pub system_tools: usize,
    pub mcp_tools: usize,
    pub messages: usize,
}

impl Breakdown {
    /// Measures a request: `context` is the session context, of which
    /// `skills` characters are the skills listing.
    pub fn measure(
        system: &str,
        context: Option<&str>,
        skills: usize,
        tools: &[ToolSpec],
        messages: &[Message],
    ) -> Self {
        let context = context.map_or(0, str::len);
        let mut b = Breakdown {
            system_prompt: system.len(),
            meta_context: context.saturating_sub(skills),
            skills: skills.min(context),
            ..Default::default()
        };
        for t in tools {
            let n = t.name.len() + t.description.len() + t.schema.to_string().len();
            if t.name.starts_with("mcp__") {
                b.mcp_tools += n;
            } else {
                b.system_tools += n;
            }
        }
        for block in messages.iter().flat_map(|m| &m.content) {
            match block {
                Block::Text { text } if text.starts_with(REMINDER_TAG) => {
                    b.meta_context += text.len()
                }
                Block::Text { text } => b.messages += text.len(),
                Block::Thinking { thinking, .. } => b.messages += thinking.len(),
                Block::RedactedThinking { data } => b.messages += data.len(),
                Block::ToolUse { name, input, .. } => {
                    b.messages += name.len() + input.to_string().len()
                }
                Block::ToolResult { content, .. } => b.messages += content.len(),
                Block::Image { .. } => {}
            }
        }
        b
    }

    /// The sources with something in them and their share of the total,
    /// largest first (ties in ZCode's order).
    pub fn shares(&self) -> Vec<(Source, f32)> {
        let parts = [
            (Source::Messages, self.messages),
            (Source::SystemPrompt, self.system_prompt),
            (Source::MetaContext, self.meta_context),
            (Source::Skills, self.skills),
            (Source::SystemTools, self.system_tools),
            (Source::McpTools, self.mcp_tools),
        ];
        let total: usize = parts.iter().map(|p| p.1).sum();
        if total == 0 {
            return Vec::new();
        }
        let mut out: Vec<(Source, usize)> = parts.into_iter().filter(|p| p.1 > 0).collect();
        // A stable sort keeps ZCode's order among equal sizes.
        out.sort_by_key(|p| std::cmp::Reverse(p.1));
        out.into_iter()
            .map(|(s, n)| (s, n as f32 / total as f32))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn spec(name: &str) -> ToolSpec {
        ToolSpec {
            name: name.into(),
            description: "d".into(),
            schema: json!({}),
        }
    }

    #[test]
    fn sources_are_measured_and_shared() {
        let history = vec![
            Message::user_text("hello"),
            Message::user_text(format!("{REMINDER_TAG}x")),
        ];
        let b = Breakdown::measure(
            "sys",
            Some("ctx+skills"),
            6,
            &[spec("read"), spec("mcp__a__b")],
            &history,
        );
        assert_eq!(b.system_prompt, 3);
        assert_eq!(b.skills, 6);
        assert_eq!(b.meta_context, 4 + REMINDER_TAG.len() + 1);
        assert_eq!(b.system_tools, "read".len() + 1 + 2);
        assert_eq!(b.mcp_tools, "mcp__a__b".len() + 1 + 2);
        assert_eq!(b.messages, 5);
        let shares = b.shares();
        assert_eq!(shares[0].0, Source::MetaContext);
        let sum: f32 = shares.iter().map(|s| s.1).sum();
        assert!((sum - 1.).abs() < 1e-5);
        assert!(Breakdown::default().shares().is_empty());
    }
}
