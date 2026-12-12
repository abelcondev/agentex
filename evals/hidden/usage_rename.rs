//! `Usage::input_tokens` renamed to `uncached_input_tokens`: providers still
//! fill it, and sessions saved before the rename still load.

use std::time::Duration;

use agentex_core::config::ApiKind;
use agentex_core::message::Usage;
use agentex_core::{Agent, Mode, ProviderConfig, Session, session};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

async fn mock(body: String) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            let n = sock.read(&mut chunk).await.unwrap();
            buf.extend_from_slice(&chunk[..n]);
            if n == 0 {
                break;
            }
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..i]).to_ascii_lowercase();
                let len: usize = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .and_then(|v| v.trim().parse().ok())
                    .unwrap_or(0);
                if buf.len() >= i + 4 + len {
                    break;
                }
            }
        }
        let head =
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
        sock.write_all(head.as_bytes()).await.unwrap();
        sock.write_all(body.as_bytes()).await.unwrap();
        let _ = sock.shutdown().await;
    });
    url
}

async fn usage_after_one_turn(api: ApiKind, body: String) -> Usage {
    let url = mock(body).await;
    let dir = std::env::temp_dir().join(format!("agentex-eval-cwd-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut cfg = ProviderConfig::new("mock", api, &url, "mock-model");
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

fn anthropic_reply() -> String {
    let events = [
        json!({ "type": "message_start", "message": { "id": "m", "type": "message",
            "role": "assistant", "content": [], "model": "mock-model",
            "usage": { "input_tokens": 40, "cache_creation_input_tokens": 10,
                       "cache_read_input_tokens": 900, "output_tokens": 1 } } }),
        json!({ "type": "content_block_start", "index": 0,
            "content_block": { "type": "text", "text": "" } }),
        json!({ "type": "content_block_delta", "index": 0,
            "delta": { "type": "text_delta", "text": "ok" } }),
        json!({ "type": "content_block_stop", "index": 0 }),
        json!({ "type": "message_delta", "delta": { "stop_reason": "end_turn" },
            "usage": { "output_tokens": 6 } }),
        json!({ "type": "message_stop" }),
    ];
    events
        .iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
        .collect()
}

fn openai_reply(usage: Value) -> String {
    let chunks = [
        json!({ "choices": [{ "index": 0, "delta": { "content": "ok" }, "finish_reason": null }] }),
        json!({ "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }] }),
        json!({ "choices": [], "usage": usage }),
    ];
    let mut s: String = chunks.iter().map(|c| format!("data: {c}\n\n")).collect();
    s.push_str("data: [DONE]\n\n");
    s
}

#[tokio::test]
async fn renamed_field_keeps_its_meaning_and_old_sessions_load() {
    let base = std::env::temp_dir().join(format!("agentex-eval-cfg-{}", std::process::id()));
    // SAFETY: the only test in this binary, before anything reads them.
    unsafe {
        std::env::set_var("AGENTEX_CONFIG_DIR", base.join("config"));
        if std::env::var_os("AGENTEX_DATA_DIR").is_none() {
            std::env::set_var("AGENTEX_DATA_DIR", base.join("data"));
        }
    }

    let u = Usage {
        uncached_input_tokens: 50,
        output_tokens: 10,
        cache_read_tokens: 950,
    };
    assert_eq!(u.cache_hit_rate(), Some(0.95));
    let mut sum = Usage::default();
    sum.add(u);
    sum.add(u);
    assert_eq!(sum.uncached_input_tokens, 100);

    // New sessions round-trip.
    let back: Usage = serde_json::from_value(serde_json::to_value(u).unwrap()).unwrap();
    assert_eq!(back, u);

    // Sessions saved before the rename say `input_tokens`.
    let old: Usage = serde_json::from_value(
        json!({ "input_tokens": 123, "output_tokens": 4, "cache_read_tokens": 5 }),
    )
    .expect("an old usage record still parses");
    assert_eq!(
        (
            old.uncached_input_tokens,
            old.output_tokens,
            old.cache_read_tokens
        ),
        (123, 4, 5)
    );

    let id = "20240101-000000-0ld0";
    let dir = session::sessions_dir();
    std::fs::create_dir_all(&dir).unwrap();
    let saved = json!({
        "id": id, "cwd": "/tmp", "title": "old", "provider": "deepseek",
        "model": "deepseek-chat", "mode": "default", "created_at": 1, "updated_at": 2,
        "usage": { "input_tokens": 777, "output_tokens": 8, "cache_read_tokens": 9000 },
        "history": []
    });
    std::fs::write(dir.join(format!("{id}.json")), saved.to_string()).unwrap();
    let s = Session::load(id).expect("an old session loads");
    assert_eq!(s.usage.uncached_input_tokens, 777);
    assert_eq!(s.usage.cache_read_tokens, 9000);

    // Providers still fill it from their own field names.
    let u = usage_after_one_turn(ApiKind::Anthropic, anthropic_reply()).await;
    assert_eq!(
        (
            u.uncached_input_tokens,
            u.cache_read_tokens,
            u.output_tokens
        ),
        (50, 900, 6)
    );
    let u = usage_after_one_turn(
        ApiKind::Openai,
        openai_reply(json!({ "prompt_tokens": 1000, "completion_tokens": 7,
            "prompt_tokens_details": { "cached_tokens": 950 } })),
    )
    .await;
    assert_eq!(
        (
            u.uncached_input_tokens,
            u.cache_read_tokens,
            u.output_tokens
        ),
        (50, 950, 7)
    );
}
