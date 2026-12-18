mod anthropic;
mod models;
mod openai;
mod retry;

use std::time::Duration;

use anyhow::{Result, bail};
use futures::StreamExt;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::config::{ApiKind, Credential, ProviderConfig};
use crate::message::{Block, Message, StopReason, Usage};

pub(crate) use anthropic::post as anthropic_post;
pub use models::list_models;
pub use retry::MAX_RETRIES;
pub(crate) use retry::{retryable_stream_error, transient};

#[derive(Clone)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub schema: Value,
}

pub struct Request<'a> {
    pub system: &'a str,
    /// The session context: sent at the start of the first user message,
    /// so the system prompt and tools stay the same across sessions and
    /// stay in the provider's prompt cache.
    pub context: Option<&'a str>,
    pub messages: &'a [Message],
    pub tools: &'a [ToolSpec],
}

/// Incremental output while a response streams in.
#[derive(Clone, Debug)]
pub enum StreamEvent {
    TextDelta(String),
    ThinkingDelta(String),
    /// The request failed with a transient error and is sent again after
    /// `delay`. Anything streamed for it so far is discarded.
    Retrying {
        attempt: u32,
        max: u32,
        delay: Duration,
        reason: String,
    },
}

#[derive(Debug, Default)]
pub struct TurnOutput {
    pub blocks: Vec<Block>,
    pub stop_reason: StopReason,
    pub usage: Usage,
    /// Size of the prompt that was sent, cached part included.
    pub context_tokens: u64,
}

/// Sends one request, retrying transient failures (rate limits, overload,
/// 5xx, network errors, a stream cut short) with backoff. A retry starts the
/// response over, so a partial response is never mixed into the next one.
pub async fn complete(
    http: &reqwest::Client,
    cfg: &ProviderConfig,
    req: &Request<'_>,
    on_event: &mut (dyn FnMut(StreamEvent) + Send),
    cancel: &CancellationToken,
) -> Result<TurnOutput> {
    // History may hold images from before a switch to a text-only model.
    let stripped;
    let req = if !cfg.supports_images() && has_images(req.messages) {
        stripped = without_images(req.messages);
        &Request {
            context: req.context,
            system: req.system,
            messages: &stripped,
            tools: req.tools,
        }
    } else {
        req
    };
    let mut attempt = 0;
    loop {
        let result = match cfg.api {
            ApiKind::Anthropic => anthropic::complete(http, cfg, req, on_event, cancel).await,
            ApiKind::Openai => openai::complete(http, cfg, req, on_event, cancel).await,
            ApiKind::ClaudeCode | ApiKind::Antigravity | ApiKind::Codex => Err(anyhow::anyhow!(
                "{} runs its own requests; this needs an API provider",
                cfg.name
            )),
        };
        let err = match result {
            Ok(out) => return Ok(out),
            Err(e) => e,
        };
        let Some(t) = err.downcast_ref::<retry::Transient>() else {
            return Err(err);
        };
        if cancel.is_cancelled() {
            return Err(err);
        }
        if attempt == MAX_RETRIES {
            return Err(err.context(format!("gave up after {MAX_RETRIES} retries")));
        }
        let Some(delay) = retry::delay(attempt + 1, t.retry_after) else {
            return Err(err);
        };
        attempt += 1;
        on_event(StreamEvent::Retrying {
            attempt,
            max: MAX_RETRIES,
            delay,
            reason: t.message.clone(),
        });
        tokio::select! {
            _ = cancel.cancelled() => bail!("cancelled"),
            _ = tokio::time::sleep(delay) => {}
        }
    }
}

fn has_images(messages: &[Message]) -> bool {
    messages.iter().flat_map(|m| &m.content).any(|b| match b {
        Block::Image { .. } => true,
        Block::ToolResult { images, .. } => !images.is_empty(),
        _ => false,
    })
}

/// What stands for an image a text-only model can't take, in ZCode's words.
const OMITTED: &str = "[Media omitted from provider request because the selected model does not support image input.]";

/// `messages` with every image replaced by a note saying it was left out.
fn without_images(messages: &[Message]) -> Vec<Message> {
    messages
        .iter()
        .map(|m| Message {
            role: m.role,
            content: m
                .content
                .iter()
                .map(|b| match b {
                    Block::Image { .. } => Block::Text {
                        text: OMITTED.into(),
                    },
                    Block::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                        images,
                        ..
                    } if !images.is_empty() => Block::ToolResult {
                        tool_use_id: tool_use_id.clone(),
                        content: format!("{content}\n{OMITTED}"),
                        is_error: *is_error,
                        images: Vec::new(),
                        output: None,
                    },
                    b => b.clone(),
                })
                .collect(),
        })
        .collect()
}

/// A credential command can itself be waiting for user input. Give it a
/// private process group, just like shell tools, even for nested web searches.
async fn credential(cfg: &ProviderConfig, cancel: &CancellationToken) -> Result<Credential> {
    let stored = if cfg.keychain {
        let cfg = cfg.clone();
        tokio::select! {
            _ = cancel.cancelled() => bail!("cancelled"),
            r = tokio::task::spawn_blocking(move || cfg.stored_credential()) => r??,
        }
    } else {
        cfg.stored_credential()?
    };
    if let Some(value) = stored {
        return Ok(value);
    }
    let Some(command) = &cfg.api_key_cmd else {
        return cfg.missing_credential();
    };
    use std::process::Stdio;
    use tokio::io::AsyncReadExt;
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c")
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = crate::acp::ProviderChild::spawn(&mut cmd)?;
    let mut output = Vec::new();
    let status = tokio::select! {
        _ = cancel.cancelled() => {
            child.terminate().await?;
            bail!("cancelled");
        },
        r = async {
            child.0.stdout.take().unwrap().read_to_end(&mut output).await?;
            child.0.wait().await
        } => r?,
    };
    let token = String::from_utf8_lossy(&output).trim().to_owned();
    if status.success() && !token.is_empty() {
        Ok(Credential::Bearer(token))
    } else {
        cfg.missing_credential()
    }
}

/// Sends the request and checks the status. Errors worth retrying come back
/// as [`retry::Transient`].
pub(crate) async fn send(
    rb: reqwest::RequestBuilder,
    cancel: &CancellationToken,
) -> Result<reqwest::Response> {
    let resp = tokio::select! {
        _ = cancel.cancelled() => bail!("cancelled"),
        r = rb.send() => r.map_err(retry::network_error)?,
    };
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let retry_after = retry::retry_after(resp.headers());
    let body = tokio::select! {
        _ = cancel.cancelled() => bail!("cancelled"),
        body = resp.text() => body.unwrap_or_default(),
    };
    let message = format!("HTTP {status}: {}", truncate(&body, 2000));
    if retry::retryable_status(status.as_u16(), &body) {
        return Err(retry::Transient {
            message,
            retry_after,
        }
        .into());
    }
    bail!(message)
}

/// Reads a server-sent-events response and calls `on_data` with each `data:`
/// payload. Stops early when `on_data` returns `false` or on cancellation.
pub(crate) async fn read_sse(
    resp: reqwest::Response,
    cancel: &CancellationToken,
    mut on_data: impl FnMut(&str) -> Result<bool>,
) -> Result<()> {
    let mut stream = resp.bytes_stream();
    let mut decoder = SseDecoder::default();
    loop {
        let chunk = tokio::select! {
            _ = cancel.cancelled() => bail!("cancelled"),
            c = stream.next() => c,
        };
        let Some(chunk) = chunk else { break };
        for data in decoder.push(&chunk.map_err(retry::network_error)?) {
            if !on_data(&data)? {
                return Ok(());
            }
        }
    }
    Ok(())
}

/// Splits a byte stream into the `data:` payloads of its events. Works on
/// bytes and whole lines, so a character or a `\r\n` split across network
/// chunks arrives intact.
#[derive(Default)]
struct SseDecoder {
    pending: Vec<u8>,
    data: Vec<String>,
}

impl SseDecoder {
    /// Feeds a chunk; returns the payloads of the events it completed.
    fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        self.pending.extend_from_slice(chunk);
        let mut out = Vec::new();
        let mut start = 0;
        while let Some(i) = self.pending[start..].iter().position(|&b| b == b'\n') {
            let mut line = &self.pending[start..start + i];
            start += i + 1;
            if let [rest @ .., b'\r'] = line {
                line = rest;
            }
            if line.is_empty() {
                if !self.data.is_empty() {
                    out.push(std::mem::take(&mut self.data).join("\n"));
                }
                continue;
            }
            if let Some(d) = line.strip_prefix(b"data:") {
                let d = d.strip_prefix(b" ").unwrap_or(d);
                self.data.push(String::from_utf8_lossy(d).into_owned());
            }
        }
        self.pending.drain(..start);
        out
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn sse_survives_any_chunk_split() {
        let stream = "data: {\"t\":\"日本語 é 🎉\"}\r\n\r\n: comment\r\nevent: x\r\ndata: a\r\ndata: b\r\n\r\ndata: [DONE]\n\n";
        let bytes = stream.as_bytes();
        let expected = ["{\"t\":\"日本語 é 🎉\"}", "a\nb", "[DONE]"];
        // Every split point, including inside a character and inside `\r\n`.
        for cut in 0..=bytes.len() {
            let mut d = SseDecoder::default();
            let mut got = d.push(&bytes[..cut]);
            got.extend(d.push(&bytes[cut..]));
            assert_eq!(got, expected, "split at byte {cut}");
        }
        // One byte at a time.
        let mut d = SseDecoder::default();
        let got: Vec<String> = bytes.iter().flat_map(|b| d.push(&[*b])).collect();
        assert_eq!(got, expected);
    }

    #[tokio::test]
    async fn cancel_stalled_credential_command() {
        let mut cfg = config("http://127.0.0.1:1");
        cfg.api_key_cmd = Some("sleep 30".into());
        let cancel = CancellationToken::new();
        let stop = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel.cancel();
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(credential(&cfg, &cancel), stop)
        })
        .await
        .unwrap();
        assert_eq!(result.err().unwrap().to_string(), "cancelled");
    }

    #[tokio::test]
    async fn cancel_while_error_body_stalls() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let cancel = CancellationToken::new();
        let request = send(reqwest::Client::new().get(url), &cancel);
        let server = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0; 1024];
            socket.read_exact(&mut buf[..4]).await.unwrap();
            socket
                .write_all(b"HTTP/1.1 500 Error\r\nContent-Length: 200\r\n\r\nx")
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel.cancel();
            socket
        };
        let (result, _socket) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(request, server)
        })
        .await
        .unwrap();
        assert_eq!(result.unwrap_err().to_string(), "cancelled");
    }

    /// Serves `responses` in order, one per connection.
    async fn mock_server(responses: Vec<String>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for r in responses {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0; 64 * 1024];
                let _ = sock.read(&mut buf).await;
                sock.write_all(r.as_bytes()).await.unwrap();
                let _ = sock.shutdown().await;
            }
        });
        format!("http://{addr}")
    }

    fn http(status: &str, headers: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn sse(events: &[&str]) -> String {
        let body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
        http("200 OK", "content-type: text/event-stream\r\n", &body)
    }

    fn config(base_url: &str) -> ProviderConfig {
        let mut cfg: ProviderConfig = toml::from_str(
            "api = \"openai\"\nbase_url = \"\"\nmodel = \"m\"\napi_key_cmd = \"echo test\"",
        )
        .unwrap();
        cfg.base_url = base_url.to_string();
        cfg
    }

    async fn run(responses: Vec<String>) -> (Result<TurnOutput>, Vec<String>) {
        let cfg = config(&mock_server(responses).await);
        let req = Request {
            context: None,
            system: "s",
            messages: &[Message::user_text("hi".to_string())],
            tools: &[],
        };
        let mut events = Vec::new();
        let out = complete(
            &reqwest::Client::new(),
            &cfg,
            &req,
            &mut |ev| {
                events.push(match ev {
                    StreamEvent::TextDelta(t) => format!("text:{t}"),
                    StreamEvent::ThinkingDelta(t) => format!("thinking:{t}"),
                    StreamEvent::Retrying {
                        attempt, reason, ..
                    } => format!("retry {attempt}: {reason}"),
                })
            },
            &CancellationToken::new(),
        )
        .await;
        (out, events)
    }

    const PARTIAL: &str = r#"{"choices":[{"delta":{"content":"Hel"}}]}"#;
    const DONE: &str = r#"{"choices":[{"delta":{"content":"Hello"},"finish_reason":"stop"}]}"#;

    #[tokio::test]
    async fn retries_overload_and_cut_stream_then_succeeds() {
        let (out, events) = run(vec![
            http("529 Overloaded", "retry-after-ms: 10\r\n", "busy"),
            sse(&[PARTIAL]),
            sse(&[DONE, "[DONE]"]),
        ])
        .await;
        let out = out.unwrap();
        assert!(matches!(&out.blocks[..], [Block::Text { text }] if text == "Hello"));
        assert_eq!(
            events,
            [
                "retry 1: HTTP 529 <unknown status code>: busy",
                "text:Hel",
                "retry 2: the response stream ended early",
                "text:Hello",
            ]
        );
    }

    #[tokio::test]
    async fn client_errors_are_not_retried() {
        let (out, events) = run(vec![http("400 Bad Request", "", "nope")]).await;
        assert_eq!(
            format!("{:#}", out.unwrap_err()),
            "HTTP 400 Bad Request: nope"
        );
        assert!(events.is_empty());
    }

    #[tokio::test]
    async fn gives_up_after_max_retries() {
        let busy = || http("503 Service Unavailable", "retry-after: 0\r\n", "");
        let (out, events) = run(vec![busy(), busy(), busy(), busy()]).await;
        assert_eq!(
            format!("{:#}", out.unwrap_err()),
            "gave up after 3 retries: HTTP 503 Service Unavailable: "
        );
        assert_eq!(events.len(), 3);
    }

    #[tokio::test]
    async fn long_retry_after_is_not_waited_for() {
        let (out, events) = run(vec![http(
            "429 Too Many Requests",
            "retry-after: 3600\r\n",
            "slow down",
        )])
        .await;
        assert!(out.is_err());
        assert!(events.is_empty());
    }
}
