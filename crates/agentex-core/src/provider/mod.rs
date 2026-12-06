mod anthropic;
mod openai;

use anyhow::{Result, bail};
use futures::StreamExt;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::config::{ApiKind, ProviderConfig};
use crate::message::{Block, Message, StopReason, Usage};

pub struct ToolSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub schema: Value,
}

pub struct Request<'a> {
    pub system: &'a str,
    pub messages: &'a [Message],
    pub tools: &'a [ToolSpec],
}

/// Incremental output while a response streams in.
#[derive(Clone, Debug)]
pub enum StreamEvent {
    TextDelta(String),
    ThinkingDelta(String),
}

#[derive(Debug, Default)]
pub struct TurnOutput {
    pub blocks: Vec<Block>,
    pub stop_reason: StopReason,
    pub usage: Usage,
    /// Size of the prompt that was sent, cached part included.
    pub context_tokens: u64,
}

pub async fn complete(
    http: &reqwest::Client,
    cfg: &ProviderConfig,
    req: &Request<'_>,
    on_event: &mut (dyn FnMut(StreamEvent) + Send),
    cancel: &CancellationToken,
) -> Result<TurnOutput> {
    match cfg.api {
        ApiKind::Anthropic => anthropic::complete(http, cfg, req, on_event, cancel).await,
        ApiKind::Openai => openai::complete(http, cfg, req, on_event, cancel).await,
    }
}

/// Reads a server-sent-events response and calls `on_data` with each `data:`
/// payload. Stops early when `on_data` returns `false` or on cancellation.
pub(crate) async fn read_sse(
    resp: reqwest::Response,
    cancel: &CancellationToken,
    mut on_data: impl FnMut(&str) -> Result<bool>,
) -> Result<()> {
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        bail!("HTTP {status}: {}", truncate(&body, 2000));
    }
    let mut stream = resp.bytes_stream();
    let mut buf = String::new();
    loop {
        let chunk = tokio::select! {
            _ = cancel.cancelled() => bail!("cancelled"),
            c = stream.next() => c,
        };
        let Some(chunk) = chunk else { break };
        buf.push_str(&String::from_utf8_lossy(&chunk?).replace("\r\n", "\n"));
        while let Some(pos) = buf.find("\n\n") {
            let event: String = buf.drain(..pos + 2).collect();
            let data: Vec<&str> = event
                .lines()
                .filter_map(|l| l.strip_prefix("data:"))
                .map(|d| d.strip_prefix(' ').unwrap_or(d))
                .collect();
            if data.is_empty() {
                continue;
            }
            if !on_data(&data.join("\n"))? {
                return Ok(());
            }
        }
    }
    Ok(())
}

pub(crate) fn truncate(s: &str, max: usize) -> &str {
    match s.char_indices().nth(max) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

/// Parses accumulated tool-call JSON. Invalid or truncated JSON becomes an
/// object the tool layer rejects, so the model sees an error and can retry.
pub(crate) fn parse_tool_input(raw: &str) -> Value {
    if raw.trim().is_empty() {
        return Value::Object(Default::default());
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(v @ Value::Object(_)) => v,
        _ => serde_json::json!({ "__invalid_json": raw }),
    }
}
