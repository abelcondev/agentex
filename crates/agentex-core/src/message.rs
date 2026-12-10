//! Provider-neutral conversation types. The serde shape matches the Anthropic
//! Messages API, so history can be sent there with minimal conversion.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;

use crate::image::ImageSource;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Block {
    Text {
        text: String,
    },
    Image {
        source: ImageSource,
    },
    Thinking {
        thinking: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    RedactedThinking {
        data: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    ToolResult {
        tool_use_id: String,
        content: String,
        #[serde(default)]
        is_error: bool,
        /// Images the tool returned (read of an image file). Sent as part of
        /// the result to Anthropic, as a following user message to OpenAI.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageSource>,
        /// UI-only saved transcript metadata; never sent to providers.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<ToolOutputMetadata>,
    },
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ToolOutputMetadata {
    pub full_output: Option<PathBuf>,
    pub total_lines: Option<usize>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: Vec<Block>,
}

impl Message {
    pub fn user_text(text: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: vec![Block::Text { text: text.into() }],
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StopReason {
    #[default]
    EndTurn,
    ToolUse,
    MaxTokens,
    Refusal,
    Other,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// Prompt tokens not read from the cache (cache writes included).
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
}

impl Usage {
    /// Share of the prompt tokens read from the provider's cache, ZCode's
    /// "average cache hit rate"; `None` before any request.
    pub fn cache_hit_rate(&self) -> Option<f64> {
        let total = self.input_tokens + self.cache_read_tokens;
        (total > 0).then(|| self.cache_read_tokens as f64 / total as f64)
    }

    pub fn add(&mut self, other: Usage) {
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
        self.cache_read_tokens += other.cache_read_tokens;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn output_metadata_round_trips_in_history() {
        let message = Message {
            role: Role::User,
            content: vec![Block::ToolResult {
                tool_use_id: "t1".into(),
                content: "result".into(),
                is_error: false,
                images: Vec::new(),
                output: Some(ToolOutputMetadata {
                    full_output: Some(PathBuf::from("/tmp/output.txt")),
                    total_lines: Some(123),
                }),
            }],
        };
        let json = serde_json::to_string(&message).unwrap();
        let decoded: Message = serde_json::from_str(&json).unwrap();
        let Block::ToolResult {
            output: Some(metadata),
            ..
        } = &decoded.content[0]
        else {
            panic!("metadata missing");
        };
        assert_eq!(metadata.total_lines, Some(123));
        assert_eq!(
            metadata.full_output.as_deref(),
            Some(Path::new("/tmp/output.txt"))
        );
    }
}
