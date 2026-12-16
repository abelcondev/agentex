//! Display names for models: what the user or the provider called them,
//! else a readable form of the id. The id itself is always what requests
//! send and what a selection stores.

use crate::claude_code;
use crate::config::{ApiKind, ProviderConfig};

/// The name to show for model `id` of provider `p`, in order of preference:
/// the name the user set or the provider gave it (a [`ModelEntry`]'s
/// `name`), Claude Code's own name for one of its aliases, and
/// [`format_model_id`] for anything else.
///
/// [`ModelEntry`]: crate::config::ModelEntry
pub fn model_display_name(p: &ProviderConfig, id: &str) -> String {
    if let Some(name) = p
        .models
        .iter()
        .find(|m| m.id == id)
        .and_then(|m| m.name.as_deref())
        .map(str::trim)
        .filter(|n| !n.is_empty())
    {
        return name.to_string();
    }
    if p.api == ApiKind::ClaudeCode
        && let Some(name) = claude_code::model_name(id)
    {
        return name;
    }
    if p.api == ApiKind::Antigravity
        && let Some(name) = crate::antigravity::model_name(id)
    {
        return name;
    }
    if p.api == ApiKind::Codex
        && let Some(name) = crate::codex::model_name(id)
    {
        return name;
    }
    format_model_id(id)
}

/// How a vendor's name is written, by its id token; `gpt` keeps its hyphen
/// so `gpt-5` reads `GPT-5`.
fn brand(token: &str) -> Option<&'static str> {
    Some(match token {
        "gpt" => "GPT-",
        "deepseek" => "DeepSeek",
        "minimax" => "MiniMax",
        "glm" => "GLM",
        "qwen" => "Qwen",
        "kimi" => "Kimi",
        "claude" => "Claude",
        "gemini" => "Gemini",
        "llama" => "Llama",
        "mistral" => "Mistral",
        _ => return None,
    })
}

/// One piece of a formatted id.
enum Piece {
    /// A word, shown after a space.
    Word(String),
    /// A word that keeps its hyphen and takes no space after it (`GPT-`).
    Tight(String),
    /// Version digits, joined with dots (`5.5`).
    Version(String),
}

/// A readable form of a model id: `claude-opus-5-5` → `Claude Opus 5.5`,
/// `glm-4.6` → `GLM 4.6`, `gpt-5` → `GPT-5`. An id that already has
/// capitals in it (`MiniMax-M2`) is left as it is.
pub fn format_model_id(id: &str) -> String {
    if id.chars().any(char::is_uppercase) {
        return id.to_string();
    }
    id.split('/')
        .map(format_segment)
        .collect::<Vec<_>>()
        .join("/")
}

fn format_segment(segment: &str) -> String {
    let mut pieces: Vec<Piece> = Vec::new();
    for part in segment.split(['-', '_']).filter(|p| !p.is_empty()) {
        if is_version(part) {
            // A date stamp (`claude-haiku-4-5-20251001`) says nothing.
            if part.len() > 4 && part.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            match pieces.last_mut() {
                Some(Piece::Version(v)) => {
                    v.push('.');
                    v.push_str(part);
                }
                _ => pieces.push(Piece::Version(part.to_string())),
            }
        } else if let Some(b) = brand(part) {
            if b.ends_with('-') {
                pieces.push(Piece::Tight(b.to_string()));
            } else {
                pieces.push(Piece::Word(b.to_string()));
            }
        } else {
            pieces.push(Piece::Word(title_case(part)));
        }
    }
    let mut out = String::new();
    for (ix, piece) in pieces.iter().enumerate() {
        if ix > 0 && !matches!(pieces[ix - 1], Piece::Tight(_)) {
            out.push(' ');
        }
        out.push_str(match piece {
            Piece::Word(w) | Piece::Tight(w) | Piece::Version(w) => w,
        });
    }
    out
}

/// Whether `part` is version digits (`5`, `4.6`).
fn is_version(part: &str) -> bool {
    part.starts_with(|c: char| c.is_ascii_digit())
        && part.chars().all(|c| c.is_ascii_digit() || c == '.')
}

fn title_case(part: &str) -> String {
    let mut chars = part.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ApiKind, ModelEntry};

    #[test]
    fn ids_are_formatted_by_brand_and_version() {
        assert_eq!(format_model_id("claude-opus-5-5"), "Claude Opus 5.5");
        assert_eq!(format_model_id("glm-4.6"), "GLM 4.6");
        assert_eq!(format_model_id("gpt-5"), "GPT-5");
        assert_eq!(format_model_id("gpt-4o-mini"), "GPT-4o Mini");
        assert_eq!(format_model_id("deepseek-v4-pro"), "DeepSeek V4 Pro");
        assert_eq!(format_model_id("minimax-m2"), "MiniMax M2");
        assert_eq!(
            format_model_id("claude-haiku-4-5-20251001"),
            "Claude Haiku 4.5"
        );
        assert_eq!(format_model_id("qwen3_235b"), "Qwen3 235b");
        assert_eq!(
            format_model_id("anthropic/claude-3.5-sonnet"),
            "Anthropic/Claude 3.5 Sonnet"
        );
        // The engine's aliases, before Claude Code has named them.
        assert_eq!(format_model_id("default"), "Default");
        assert_eq!(format_model_id("opus"), "Opus");
        assert_eq!(format_model_id("sonnet"), "Sonnet");
        assert_eq!(format_model_id("haiku"), "Haiku");
        // A vendor's own casing is kept.
        assert_eq!(format_model_id("MiniMax-M2"), "MiniMax-M2");
        assert_eq!(format_model_id(""), "");
    }

    #[test]
    fn a_name_from_the_entry_wins() {
        let mut p = ProviderConfig::new("x", ApiKind::Openai, "u", "glm-4.6");
        assert_eq!(model_display_name(&p, "glm-4.6"), "GLM 4.6");
        p.models = vec![
            ModelEntry::named("glm-4.6", Some("GLM 4.6 (vision)")),
            ModelEntry::named("glm-4.5", Some("  ")),
        ];
        assert_eq!(model_display_name(&p, "glm-4.6"), "GLM 4.6 (vision)");
        // A blank name falls back to the id.
        assert_eq!(model_display_name(&p, "glm-4.5"), "GLM 4.5");
        assert_eq!(model_display_name(&p, "other"), "Other");
    }
}
