use anyhow::{Result, bail};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{
    Request, StreamEvent, TurnOutput, parse_tool_input, read_sse, retryable_stream_error, send,
    transient,
};
use crate::config::{Credential, ProviderConfig};
use crate::message::{Block, Role, StopReason};

fn build_body(cfg: &ProviderConfig, req: &Request<'_>) -> Value {
    let mut messages = vec![json!({ "role": "system", "content": req.system })];
    let mut context = req.context.filter(|c| !c.is_empty());
    if req.messages.first().is_none_or(|m| m.role != Role::User)
        && let Some(c) = context.take()
    {
        messages.push(json!({ "role": "user", "content": c }));
    }
    for m in req.messages {
        match m.role {
            Role::User => {
                // The session context opens the first user message.
                let mut text = context.take().map(str::to_string).unwrap_or_default();
                // Tool messages take text only, so a tool's images follow
                // in a user message, with the prompt's own.
                let mut images = Vec::new();
                for b in &m.content {
                    match b {
                        Block::ToolResult {
                            tool_use_id,
                            content,
                            images: shown,
                            ..
                        } => {
                            messages.push(json!({
                                "role": "tool",
                                "tool_call_id": tool_use_id,
                                "content": content,
                            }));
                            images.extend(shown);
                        }
                        Block::Text { text: t } => {
                            if !text.is_empty() {
                                text.push('\n');
                            }
                            text.push_str(t);
                        }
                        Block::Image { source } => images.push(source),
                        _ => {}
                    }
                }
                if !images.is_empty() {
                    let mut parts = Vec::new();
                    if !text.is_empty() {
                        parts.push(json!({ "type": "text", "text": text }));
                    }
                    parts.extend(images.iter().map(
                        |i| json!({ "type": "image_url", "image_url": { "url": i.data_url() } }),
                    ));
                    messages.push(json!({ "role": "user", "content": parts }));
                } else if !text.is_empty() {
                    messages.push(json!({ "role": "user", "content": text }));
                }
            }
            Role::Assistant => {
                let mut text = String::new();
                let mut reasoning = String::new();
                let mut calls = Vec::new();
                for b in &m.content {
                    match b {
                        Block::Text { text: t } => text.push_str(t),
                        Block::Thinking { thinking, .. } => reasoning.push_str(thinking),
                        Block::ToolUse { id, name, input } => calls.push(json!({
                            "id": id,
                            "type": "function",
                            "function": { "name": name, "arguments": input.to_string() },
                        })),
                        _ => {}
                    }
                }
                let mut msg = json!({ "role": "assistant", "content": text });
                // DeepSeek and GLM thinking modes require the reasoning back
                // on assistant turns that made tool calls.
                if !reasoning.is_empty() {
                    msg["reasoning_content"] = json!(reasoning);
                }
                if !calls.is_empty() {
                    msg["tool_calls"] = json!(calls);
                }
                messages.push(msg);
            }
        }
    }
    let tools: Vec<Value> = req
        .tools
        .iter()
        .map(|t| {
            json!({
                "type": "function",
                "function": { "name": t.name, "description": t.description, "parameters": t.schema },
            })
        })
        .collect();
    let mut body = json!({
        "model": cfg.model,
        "max_tokens": cfg.max_tokens,
        "messages": messages,
        "stream": true,
        "stream_options": { "include_usage": true },
    });
    if !tools.is_empty() {
        body["tools"] = json!(tools);
    }
    if let Some(effort) = &cfg.effort {
        body["reasoning_effort"] = json!(effort);
    }
    body
}

#[derive(Default)]
struct Call {
    id: String,
    name: String,
    args: String,
}

pub async fn complete(
    http: &reqwest::Client,
    cfg: &ProviderConfig,
    req: &Request<'_>,
    on_event: &mut (dyn FnMut(StreamEvent) + Send),
    cancel: &CancellationToken,
) -> Result<TurnOutput> {
    let url = format!("{}/chat/completions", cfg.base_url.trim_end_matches('/'));
    let token = match super::credential(cfg, cancel).await? {
        Credential::ApiKey(k) | Credential::Bearer(k) => k,
    };
    let rb = http
        .post(url)
        .bearer_auth(token)
        .json(&build_body(cfg, req));
    let resp = send(rb, cancel).await?;

    let mut out = TurnOutput::default();
    // A finish_reason or [DONE] means the stream ended on purpose.
    let mut finished = false;
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut calls: Vec<Call> = Vec::new();

    read_sse(resp, cancel, |data| {
        if data.trim() == "[DONE]" {
            finished = true;
            return Ok(false);
        }
        let ev: Value = serde_json::from_str(data)?;
        if let Some(err) = ev.get("error") {
            if retryable_stream_error(err) {
                return Err(transient(format!("API error: {err}")));
            }
            bail!("API error: {err}");
        }
        if let Some(u) = ev.get("usage").filter(|u| u.is_object()) {
            // prompt_tokens counts the cached part too; Usage keeps them
            // apart, as Anthropic reports them.
            let prompt = u["prompt_tokens"].as_u64().unwrap_or(0);
            let cached = u["prompt_tokens_details"]["cached_tokens"]
                .as_u64()
                .or_else(|| u["prompt_cache_hit_tokens"].as_u64())
                .unwrap_or(0)
                .min(prompt);
            out.context_tokens = prompt;
            out.usage.input_tokens = prompt - cached;
            out.usage.output_tokens = u["completion_tokens"].as_u64().unwrap_or(0);
            out.usage.cache_read_tokens = cached;
        }
        let Some(choice) = ev["choices"].get(0) else {
            return Ok(true);
        };
        let d = &choice["delta"];
        if let Some(t) = d["reasoning_content"].as_str().filter(|t| !t.is_empty()) {
            reasoning.push_str(t);
            on_event(StreamEvent::ThinkingDelta(t.into()));
        }
        if let Some(t) = d["content"].as_str().filter(|t| !t.is_empty()) {
            text.push_str(t);
            on_event(StreamEvent::TextDelta(t.into()));
        }
        if let Some(tcs) = d["tool_calls"].as_array() {
            for tc in tcs {
                let idx = tc["index"].as_u64().unwrap_or(calls.len() as u64) as usize;
                if calls.len() <= idx {
                    calls.resize_with(idx + 1, Call::default);
                }
                let c = &mut calls[idx];
                if let Some(id) = tc["id"].as_str() {
                    c.id = id.into();
                }
                if let Some(n) = tc["function"]["name"].as_str() {
                    c.name.push_str(n);
                }
                if let Some(a) = tc["function"]["arguments"].as_str() {
                    c.args.push_str(a);
                }
            }
        }
        if let Some(fr) = choice["finish_reason"].as_str() {
            finished = true;
            out.stop_reason = match fr {
                "stop" => StopReason::EndTurn,
                "tool_calls" => StopReason::ToolUse,
                "length" => StopReason::MaxTokens,
                "content_filter" => StopReason::Refusal,
                _ => StopReason::Other,
            };
        }
        Ok(true)
    })
    .await?;
    if !finished {
        return Err(transient("the response stream ended early"));
    }

    if !reasoning.is_empty() {
        out.blocks.push(Block::Thinking {
            thinking: reasoning,
            signature: None,
        });
    }
    if !text.is_empty() {
        out.blocks.push(Block::Text { text });
    }
    for (i, c) in calls.into_iter().enumerate() {
        out.blocks.push(Block::ToolUse {
            id: if c.id.is_empty() {
                format!("call_{i}")
            } else {
                c.id
            },
            name: c.name,
            input: parse_tool_input(&c.args),
        });
    }
    // Some providers report "stop" even when tool calls are present.
    if out
        .blocks
        .iter()
        .any(|b| matches!(b, Block::ToolUse { .. }))
        && out.stop_reason == StopReason::EndTurn
    {
        out.stop_reason = StopReason::ToolUse;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ApiKind;

    #[test]
    fn reasoning_effort_is_sent_only_when_set() {
        let mut cfg = ProviderConfig::new("p", ApiKind::Openai, "http://h", "m");
        let req = Request {
            context: None,
            system: "s",
            messages: &[],
            tools: &[],
        };
        assert!(build_body(&cfg, &req).get("reasoning_effort").is_none());
        cfg.effort = Some("minimal".into());
        assert_eq!(build_body(&cfg, &req)["reasoning_effort"], "minimal");
    }

    #[test]
    fn the_session_context_opens_the_first_user_message() {
        use crate::message::Message;
        let cfg = ProviderConfig::new("p", ApiKind::Openai, "http://h", "m");
        let messages = [Message::user_text("hi"), Message::user_text("more")];
        let req = Request {
            context: Some("CTX"),
            system: "s",
            messages: &messages,
            tools: &[],
        };
        let body = build_body(&cfg, &req);
        assert_eq!(
            body["messages"][0],
            json!({ "role": "system", "content": "s" })
        );
        assert_eq!(
            body["messages"][1],
            json!({ "role": "user", "content": "CTX\nhi" })
        );
        assert_eq!(
            body["messages"][2],
            json!({ "role": "user", "content": "more" })
        );
        // Before a conversation that doesn't start with the user, on its own.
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
            body["messages"][1],
            json!({ "role": "user", "content": "CTX" })
        );
        assert_eq!(body["messages"][2]["role"], "assistant");
    }
}
