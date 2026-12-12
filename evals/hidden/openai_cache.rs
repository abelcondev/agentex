//! Cache reads reported by OpenAI-compatible providers are kept apart from
//! the uncached prompt tokens, as for Anthropic.

use std::time::Duration;

use agentex_core::config::ApiKind;
use agentex_core::message::Usage;
use agentex_core::{Agent, Mode, ProviderConfig};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Serves one SSE body per connection, in order.
async fn mock(bodies: Vec<String>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        for body in bodies {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 8192];
            loop {
                let n = sock.read(&mut chunk).await.unwrap();
                buf.extend_from_slice(&chunk[..n]);
                if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&buf[..i]).to_ascii_lowercase();
                    let len: usize = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .and_then(|v| v.trim().parse().ok())
                        .unwrap_or(0);
                    if buf.len() >= i + 4 + len || n == 0 {
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            let head =
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
            sock.write_all(head.as_bytes()).await.unwrap();
            sock.write_all(body.as_bytes()).await.unwrap();
            let _ = sock.shutdown().await;
        }
    });
    url
}

fn openai_reply(text: &str, usage: Value) -> String {
    let chunks = [
        json!({ "choices": [{ "index": 0, "delta": { "content": text }, "finish_reason": null }] }),
        json!({ "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }] }),
        json!({ "choices": [], "usage": usage }),
    ];
    let mut s: String = chunks.iter().map(|c| format!("data: {c}\n\n")).collect();
    s.push_str("data: [DONE]\n\n");
    s
}

async fn usage_after_one_turn(usage: Value) -> Usage {
    let url = mock(vec![openai_reply("ok", usage)]).await;
    let dir = std::env::temp_dir().join(format!("agentex-eval-cwd-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut cfg = ProviderConfig::new("mock", ApiKind::Openai, &url, "mock-model");
    cfg.api_key = Some("test-key".into());
    let mut agent = Agent::new(cfg, dir.canonicalize().unwrap());
    agent.mode = Mode::Default;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
    let cancel = CancellationToken::new();
    tokio::time::timeout(Duration::from_secs(30), agent.run_turn("hi", &tx, &cancel))
        .await
        .expect("turn finished");
    drop(tx);
    let _ = drain.await;
    agent.usage
}

#[tokio::test]
async fn cached_prompt_tokens_are_not_counted_twice() {
    // SAFETY: the only test in this binary, before anything reads them.
    unsafe {
        let base = std::env::temp_dir().join(format!("agentex-eval-cfg-{}", std::process::id()));
        std::env::set_var("AGENTEX_CONFIG_DIR", &base);
        if std::env::var_os("AGENTEX_DATA_DIR").is_none() {
            std::env::set_var("AGENTEX_DATA_DIR", base.join("data"));
        }
    }

    // The rate itself: cache reads over all prompt tokens (Anthropic's
    // numbers are already apart and must keep reading the same).
    let anthropic_like = Usage {
        input_tokens: 50,
        output_tokens: 10,
        cache_read_tokens: 950,
    };
    assert_eq!(anthropic_like.cache_hit_rate(), Some(0.95));
    let cold = Usage {
        input_tokens: 1000,
        output_tokens: 10,
        cache_read_tokens: 0,
    };
    assert_eq!(cold.cache_hit_rate(), Some(0.0));
    assert_eq!(Usage::default().cache_hit_rate(), None);

    // OpenAI's form: prompt_tokens includes prompt_tokens_details.cached_tokens.
    let u = usage_after_one_turn(json!({
        "prompt_tokens": 1000, "completion_tokens": 7,
        "prompt_tokens_details": { "cached_tokens": 950 }
    }))
    .await;
    assert_eq!(
        (u.input_tokens, u.cache_read_tokens, u.output_tokens),
        (50, 950, 7)
    );
    assert_eq!(u.cache_hit_rate(), Some(0.95));

    // DeepSeek's form: prompt_cache_hit_tokens / prompt_cache_miss_tokens.
    let u = usage_after_one_turn(json!({
        "prompt_tokens": 2000, "completion_tokens": 3,
        "prompt_cache_hit_tokens": 1900, "prompt_cache_miss_tokens": 100
    }))
    .await;
    assert_eq!(
        (u.input_tokens, u.cache_read_tokens, u.output_tokens),
        (100, 1900, 3)
    );

    // No cache information: everything is uncached.
    let u = usage_after_one_turn(json!({ "prompt_tokens": 300, "completion_tokens": 2 })).await;
    assert_eq!((u.input_tokens, u.cache_read_tokens), (300, 0));
}
