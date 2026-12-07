//! Lists the models a provider serves, for the model picker.

use std::time::Duration;

use anyhow::{Result, bail};
use serde_json::Value;

use crate::config::{ApiKind, Credential, ProviderConfig};

/// Model ids from `GET {base_url}/models` (OpenAI-compatible) or
/// `GET {base_url}/v1/models` (Anthropic, all pages), sorted. Fails when the
/// provider has no such endpoint; callers then let the user type a model.
pub async fn list_models(cfg: &ProviderConfig) -> Result<Vec<String>> {
    if cfg.api == ApiKind::ClaudeCode {
        return Ok(crate::claude_code::MODELS.map(String::from).to_vec());
    }
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()?;
    let base = cfg.base_url.trim_end_matches('/');
    let credential = cfg.credential()?;
    let mut ids = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let rb = match cfg.api {
            ApiKind::ClaudeCode => unreachable!("listed above"),
            ApiKind::Openai => http
                .get(format!("{base}/models"))
                .bearer_auth(match &credential {
                    Credential::ApiKey(k) | Credential::Bearer(k) => k,
                }),
            ApiKind::Anthropic => {
                let mut rb = http
                    .get(format!("{base}/v1/models"))
                    .header("anthropic-version", "2023-06-01")
                    .query(&[("limit", "1000")]);
                if let Some(id) = &after {
                    rb = rb.query(&[("after_id", id)]);
                }
                match &credential {
                    Credential::ApiKey(k) => rb.header("x-api-key", k),
                    Credential::Bearer(t) => rb.bearer_auth(t),
                }
            }
        };
        let resp = rb.send().await?;
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!("HTTP {status}: {}", super::truncate(&body, 300));
        }
        let page: Value = serde_json::from_str(&body)
            .map_err(|_| anyhow::anyhow!("not a model list: {}", super::truncate(&body, 300)))?;
        let Some(data) = page["data"].as_array() else {
            bail!("not a model list: {}", super::truncate(&body, 300));
        };
        ids.extend(
            data.iter()
                .filter_map(|m| m["id"].as_str().map(str::to_string)),
        );
        // Only the Anthropic API pages its list.
        after = match (
            cfg.api,
            page["has_more"].as_bool(),
            page["last_id"].as_str(),
        ) {
            (ApiKind::Anthropic, Some(true), Some(last)) if after.as_deref() != Some(last) => {
                Some(last.to_string())
            }
            _ => break,
        };
    }
    ids.sort();
    ids.dedup();
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Serves `bodies` in order, one per connection, and returns the request lines seen.
    async fn server(
        bodies: Vec<(&'static str, &'static str)>,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let mut seen = Vec::new();
            for (status, body) in bodies {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0; 16 * 1024];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                seen.push(req);
                let resp = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
            seen
        });
        (url, task)
    }

    fn cfg(api: ApiKind, url: &str) -> ProviderConfig {
        let mut c = ProviderConfig::new("t", api, url, "m");
        c.api_key = Some("k".into());
        c
    }

    #[tokio::test]
    async fn openai_models() {
        let (url, seen) = server(vec![(
            "200 OK",
            r#"{"object":"list","data":[{"id":"b"},{"id":"a"}]}"#,
        )])
        .await;
        assert_eq!(
            list_models(&cfg(ApiKind::Openai, &url)).await.unwrap(),
            ["a", "b"]
        );
        let seen = seen.await.unwrap();
        assert!(seen[0].starts_with("GET /models "), "{}", seen[0]);
        assert!(seen[0].to_lowercase().contains("authorization: bearer k"));
    }

    #[tokio::test]
    async fn anthropic_models_follow_pages() {
        let (url, seen) = server(vec![
            (
                "200 OK",
                r#"{"data":[{"id":"claude-a"}],"has_more":true,"last_id":"claude-a"}"#,
            ),
            (
                "200 OK",
                r#"{"data":[{"id":"claude-b"}],"has_more":false,"last_id":"claude-b"}"#,
            ),
        ])
        .await;
        assert_eq!(
            list_models(&cfg(ApiKind::Anthropic, &url)).await.unwrap(),
            ["claude-a", "claude-b"]
        );
        let seen = seen.await.unwrap();
        assert!(
            seen[0].starts_with("GET /v1/models?limit=1000 "),
            "{}",
            seen[0]
        );
        assert!(seen[0].contains("x-api-key: k"));
        assert!(
            seen[1].starts_with("GET /v1/models?limit=1000&after_id=claude-a "),
            "{}",
            seen[1]
        );
    }

    #[tokio::test]
    async fn errors_are_reported() {
        let (url, _) = server(vec![("404 Not Found", "nope")]).await;
        let err = list_models(&cfg(ApiKind::Openai, &url)).await.unwrap_err();
        assert_eq!(err.to_string(), "HTTP 404 Not Found: nope");
    }
}
