use anyhow::{Result, bail};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{
    Request, StreamEvent, TurnOutput, parse_tool_input, read_sse, retryable_stream_error, send,
    transient,
};
use crate::config::{Credential, ProviderConfig};
use crate::message::{Block, StopReason};

enum Partial {
    Text(String),
    Thinking {
        text: String,
        signature: Option<String>,
    },
    Redacted(String),
    ToolUse {
        id: String,
        name: String,
        json: String,
    },
}

/// A history block as the API takes it: as saved, except that a tool result
/// with images carries them in a content array.
fn block_json(b: &Block) -> Value {
    match b {
        Block::ToolResult {
            tool_use_id,
            content,
            is_error,
            images,
            ..
        } => {
            let mut value = json!({
                "type": "tool_result",
                "tool_use_id": tool_use_id,
                "content": content,
                "is_error": is_error,
            });
            if !images.is_empty() {
                let mut parts = vec![json!({ "type": "text", "text": content })];
                parts.extend(
                    images
                        .iter()
                        .map(|source| json!({ "type": "image", "source": source })),
                );
                value["content"] = json!(parts);
            }
            value
        }
        b => json!(b),
    }
}

fn build_body(cfg: &ProviderConfig, req: &Request<'_>) -> Value {
    // Thinking blocks without a signature (e.g. produced by an OpenAI-compatible
    // provider earlier in the session) cannot be replayed to Anthropic.
    let mut messages: Vec<Value> = req
        .messages
        .iter()
        .map(|m| {
            let content: Vec<Value> = m
                .content
                .iter()
                .filter(|b| {
                    !matches!(
                        b,
                        Block::Thinking {
                            signature: None,
                            ..
                        }
                    )
                })
                .map(block_json)
                .collect();
            json!({ "role": m.role, "content": content })
        })
        .collect();
    // The session context opens the first user message.
    if let Some(c) = req.context.filter(|c| !c.is_empty()) {
        let block = json!({ "type": "text", "text": c });
        match messages.first_mut() {
            Some(first) if first["role"] == "user" => {
                if let Some(content) = first["content"].as_array_mut() {
                    content.insert(0, block);
                }
            }
            _ => messages.insert(0, json!({ "role": "user", "content": [block] })),
        }
    }

    let tools: Vec<Value> = req
        .tools
        .iter()
        .map(|t| {
            let mut v = json!({
                "name": t.name,
                "description": t.description,
                "input_schema": t.schema,
            });
            if cfg.eager_tools {
                v["eager_input_streaming"] = json!(true);
            }
            v
        })
        .collect();

    let mut body = json!({
        "model": cfg.model,
        "max_tokens": cfg.max_tokens,
        "system": req.system,
        "messages": messages,
        "stream": true,
    });
    if !tools.is_empty() {
        body["tools"] = json!(tools);
    }
    if cfg.thinking {
        body["thinking"] = json!({ "type": "adaptive", "display": "summarized" });
    }
    if let Some(effort) = &cfg.effort {
        body["output_config"] = json!({ "effort": effort });
    }
    if cfg.prompt_cache {
        body["cache_control"] = json!({ "type": "ephemeral" });
    }
    if cfg.fallbacks {
        body["fallbacks"] = json!("default");
    }
    body
}

/// A `POST /v1/messages` with the version header and credentials set.
pub(crate) async fn post(
    http: &reqwest::Client,
    cfg: &ProviderConfig,
    cancel: &CancellationToken,
) -> Result<reqwest::RequestBuilder> {
    let url = format!("{}/v1/messages", cfg.base_url.trim_end_matches('/'));
    let rb = http.post(url).header("anthropic-version", "2023-06-01");
    Ok(match super::credential(cfg, cancel).await? {
        Credential::ApiKey(k) => rb.header("x-api-key", k),
        Credential::Bearer(t) => rb.bearer_auth(t),
    })
}

pub async fn complete(
    http: &reqwest::Client,
    cfg: &ProviderConfig,
    req: &Request<'_>,
    on_event: &mut (dyn FnMut(StreamEvent) + Send),
    cancel: &CancellationToken,
) -> Result<TurnOutput> {
    let mut rb = post(http, cfg, cancel).await?.json(&build_body(cfg, req));
    if cfg.fallbacks {
        rb = rb.header("anthropic-beta", "server-side-fallback-2026-07-01");
    }
    let resp = send(rb, cancel).await?;

    let mut out = TurnOutput::default();
    let mut finished = false;
    let mut parts: Vec<Option<Partial>> = Vec::new();

    read_sse(resp, cancel, |data| {
        let ev: Value = serde_json::from_str(data)?;
        match ev["type"].as_str().unwrap_or("") {
            "message_start" => {
                let u = &ev["message"]["usage"];
                out.usage.input_tokens = u["input_tokens"].as_u64().unwrap_or(0)
                    + u["cache_creation_input_tokens"].as_u64().unwrap_or(0);
                out.usage.cache_read_tokens = u["cache_read_input_tokens"].as_u64().unwrap_or(0);
                out.context_tokens = out.usage.input_tokens + out.usage.cache_read_tokens;
            }
            "content_block_start" => {
                let idx = ev["index"].as_u64().unwrap_or(0) as usize;
                let cb = &ev["content_block"];
                let part = match cb["type"].as_str().unwrap_or("") {
                    "text" => Some(Partial::Text(cb["text"].as_str().unwrap_or("").into())),
                    "thinking" => Some(Partial::Thinking {
                        text: String::new(),
                        signature: None,
                    }),
                    "redacted_thinking" => {
                        Some(Partial::Redacted(cb["data"].as_str().unwrap_or("").into()))
                    }
                    "tool_use" => Some(Partial::ToolUse {
                        id: cb["id"].as_str().unwrap_or("").into(),
                        name: cb["name"].as_str().unwrap_or("").into(),
                        json: String::new(),
                    }),
                    _ => None,
                };
                if parts.len() <= idx {
                    parts.resize_with(idx + 1, || None);
                }
                parts[idx] = part;
            }
            "content_block_delta" => {
                let idx = ev["index"].as_u64().unwrap_or(0) as usize;
                let d = &ev["delta"];
                match (
                    parts.get_mut(idx).and_then(|p| p.as_mut()),
                    d["type"].as_str(),
                ) {
                    (Some(Partial::Text(s)), Some("text_delta")) => {
                        let t = d["text"].as_str().unwrap_or("");
                        s.push_str(t);
                        on_event(StreamEvent::TextDelta(t.into()));
                    }
                    (Some(Partial::Thinking { text, .. }), Some("thinking_delta")) => {
                        let t = d["thinking"].as_str().unwrap_or("");
                        text.push_str(t);
                        on_event(StreamEvent::ThinkingDelta(t.into()));
                    }
                    (Some(Partial::Thinking { signature, .. }), Some("signature_delta")) => {
                        signature
                            .get_or_insert_with(String::new)
                            .push_str(d["signature"].as_str().unwrap_or(""));
                    }
                    (Some(Partial::ToolUse { json, .. }), Some("input_json_delta")) => {
                        json.push_str(d["partial_json"].as_str().unwrap_or(""));
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                out.stop_reason = match ev["delta"]["stop_reason"].as_str() {
                    Some("end_turn") | Some("stop_sequence") => StopReason::EndTurn,
                    Some("tool_use") => StopReason::ToolUse,
                    Some("max_tokens") => StopReason::MaxTokens,
                    Some("refusal") => StopReason::Refusal,
                    _ => StopReason::Other,
                };
                if let Some(n) = ev["usage"]["output_tokens"].as_u64() {
                    out.usage.output_tokens = n;
                }
            }
            "message_stop" => {
                finished = true;
                return Ok(false);
            }
            "error" if retryable_stream_error(&ev["error"]) => {
                return Err(transient(format!("API error: {}", ev["error"])));
            }
            "error" => bail!("API error: {}", ev["error"]),
            _ => {}
        }
        Ok(true)
    })
    .await?;
    if !finished {
        return Err(transient("the response stream ended early"));
    }

    out.blocks = parts
        .into_iter()
        .flatten()
        .map(|p| match p {
            Partial::Text(text) => Block::Text { text },
            Partial::Thinking { text, signature } => Block::Thinking {
                thinking: text,
                signature,
            },
            Partial::Redacted(data) => Block::RedactedThinking { data },
            Partial::ToolUse { id, name, json } => Block::ToolUse {
                id,
                name,
                input: parse_tool_input(&json),
            },
        })
        .collect();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ApiKind;
    use crate::message::{Message, Role};

    #[test]
    fn tool_result_metadata_is_not_sent_to_the_provider() {
        let result = Block::ToolResult {
            tool_use_id: "t1".into(),
            content: "result".into(),
            is_error: false,
            images: Vec::new(),
            output: Some(crate::message::ToolOutputMetadata {
                full_output: Some("/tmp/private.txt".into()),
                total_lines: Some(123),
            }),
        };
        let json = block_json(&result);
        assert!(json.get("output").is_none());
        assert_eq!(json["content"], "result");
    }

    #[test]
    fn the_session_context_opens_the_first_user_message() {
        let cfg = ProviderConfig::new("p", ApiKind::Anthropic, "http://h", "m");
        let messages = [Message::user_text("hi")];
        let req = Request {
            context: Some("CTX"),
            system: "s",
            messages: &messages,
            tools: &[],
        };
        let body = build_body(&cfg, &req);
        assert_eq!(body["system"], "s");
        assert_eq!(
            body["messages"],
            json!([{ "role": "user", "content": [
                { "type": "text", "text": "CTX" },
                { "type": "text", "text": "hi" },
            ]}])
        );
        let messages = [Message {
            role: Role::Assistant,
            content: vec![Block::Text { text: "a".into() }],
        }];
        let body = build_body(
            &cfg,
            &Request {
                messages: &messages,
                ..req
            },
        );
        assert_eq!(
            body["messages"][0],
            json!({ "role": "user", "content": [{ "type": "text", "text": "CTX" }] })
        );
        assert_eq!(body["messages"][1]["role"], "assistant");
    }
}
