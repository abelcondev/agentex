//! The `web_search` tool, as ZCode's WebSearch: a provider-native search
//! when the provider has one (an internal request to the Anthropic API with
//! its server-side `web_search` tool, answered by the session's model),
//! otherwise a search API from `[web_search]` (Brave, Tavily or SearXNG).
//! Without either, the tool is not offered.
//!
//! Read-only: it never asks, but deny and ask rules match its query, as in
//! `web_search(rust*)`.

use std::collections::HashSet;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::config::{ProviderConfig, SearchApi, SearchBackend};
use crate::message::Usage;
use crate::provider::{self, ToolSpec, truncate};

pub const TOOL: &str = "web_search";
const TIMEOUT: Duration = Duration::from_secs(60);
/// Searches the provider may run for one call (ZCode's default).
const MAX_USES: u32 = 8;
/// Results asked of a search API.
const API_RESULTS: usize = 10;
/// Links listed in the result (ZCode's cap).
const MAX_LINKS: usize = 20;

pub fn spec() -> ToolSpec {
    ToolSpec {
        name: TOOL.into(),
        description: "Search the web. Returns a summary and result links with titles and URLs.\n\n\
            - Use it for current information or anything past your training data; the date is given in the conversation.\n\
            - `allowed_domains` / `blocked_domains` filter results (not both in one call).\n\
            - After answering from results, end with a \"Sources:\" list of the URLs you used as markdown links."
            .into(),
        schema: json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "minLength": 2, "description": "The search query to use" },
                "allowed_domains": { "type": "array", "items": { "type": "string" }, "description": "Only include search results from these domains" },
                "blocked_domains": { "type": "array", "items": { "type": "string" }, "description": "Never include search results from these domains" }
            },
            "required": ["query"],
            "additionalProperties": false
        }),
    }
}

/// Whether web_search can run with this provider and search API.
pub fn available(provider: &ProviderConfig, api: Option<&SearchApi>) -> bool {
    provider.native_web_search() || api.is_some()
}

struct Query {
    query: String,
    allowed: Vec<String>,
    blocked: Vec<String>,
}

fn parse(input: &Value) -> Result<Query> {
    let query = input["query"]
        .as_str()
        .map(str::trim)
        .ok_or_else(|| anyhow!("missing or invalid string argument 'query'"))?;
    if query.chars().count() < 2 {
        bail!("query must be at least 2 characters");
    }
    let domains = |key: &str| -> Result<Vec<String>> {
        match &input[key] {
            Value::Null => Ok(Vec::new()),
            Value::Array(a) => a
                .iter()
                .map(|d| {
                    d.as_str()
                        .map(|d| d.trim().to_ascii_lowercase())
                        .filter(|d| !d.is_empty())
                        .ok_or_else(|| anyhow!("'{key}' must be a list of domains"))
                })
                .collect(),
            _ => bail!("'{key}' must be a list of domains"),
        }
    };
    let (allowed, blocked) = (domains("allowed_domains")?, domains("blocked_domains")?);
    if !allowed.is_empty() && !blocked.is_empty() {
        bail!("Cannot specify both allowed_domains and blocked_domains in the same request");
    }
    Ok(Query {
        query: query.to_string(),
        allowed,
        blocked,
    })
}

#[derive(Debug, Default, PartialEq)]
struct Link {
    title: String,
    url: String,
    snippet: String,
}

/// Runs a `web_search` call; the usage is what a native search cost.
pub async fn web_search(
    input: &Value,
    http: &reqwest::Client,
    provider: &ProviderConfig,
    api: Option<&SearchApi>,
    cancel: &CancellationToken,
) -> Result<(String, Usage)> {
    let q = parse(input)?;
    let search = async {
        if provider.native_web_search() {
            native(&q, http, provider, cancel).await
        } else if let Some(api) = api {
            Ok((
                None,
                search_api(&q, http, api, cancel).await?,
                Usage::default(),
            ))
        } else {
            bail!(
                "web search is not available: the provider has no native search and no [web_search] API is configured"
            )
        }
    };
    let (summary, links, usage) = tokio::select! {
        _ = cancel.cancelled() => bail!("cancelled"),
        r = tokio::time::timeout(TIMEOUT, search) => r.map_err(|_| anyhow!("web search timed out"))??,
    };
    Ok((format(&q.query, summary.as_deref(), links), usage))
}

/// ZCode's result text: summary, links, and a reminder to cite them.
fn format(query: &str, summary: Option<&str>, links: Vec<Link>) -> String {
    let mut seen = HashSet::new();
    let links: Vec<Link> = links
        .into_iter()
        .filter(|l| seen.insert(l.url.to_ascii_lowercase()))
        .take(MAX_LINKS)
        .collect();
    let mut out = format!("Web search results for query: \"{query}\"\n\n");
    if let Some(s) = summary.map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str(&format!("Summary:\n{s}\n\n"));
    }
    out.push_str("Links:\n");
    if links.is_empty() {
        out.push_str("- No links found.\n");
    }
    for l in &links {
        let title = if l.title.is_empty() { &l.url } else { &l.title };
        out.push_str(&format!("- [{title}]({})\n", l.url));
        if !l.snippet.is_empty() {
            out.push_str(&format!("  {}\n", truncate(&l.snippet, 400)));
        }
    }
    out.push_str(
        "\nCite the sources above in your reply to the user as markdown links, so they can check them.",
    );
    out
}

/// One request to the Anthropic API with its `web_search` server tool.
async fn native(
    q: &Query,
    http: &reqwest::Client,
    provider: &ProviderConfig,
    cancel: &CancellationToken,
) -> Result<(Option<String>, Vec<Link>, Usage)> {
    let mut tool = json!({
        "type": "web_search_20250305",
        "name": "web_search",
        "max_uses": MAX_USES,
    });
    if !q.allowed.is_empty() {
        tool["allowed_domains"] = json!(q.allowed);
    }
    if !q.blocked.is_empty() {
        tool["blocked_domains"] = json!(q.blocked);
    }
    let body = json!({
        "model": provider.model,
        "max_tokens": provider.max_tokens.min(4096),
        "system": "You are an assistant for performing a web search tool use.",
        "messages": [{
            "role": "user",
            "content": format!("Perform a web search for the query: {}", q.query),
        }],
        "tools": [tool],
    });
    let rb = provider::anthropic_post(http, provider, cancel)
        .await?
        .json(&body);
    let resp: Value = provider::send(rb, cancel)
        .await?
        .json()
        .await
        .context("reading the web search response")?;
    parse_native(&resp)
}

fn parse_native(resp: &Value) -> Result<(Option<String>, Vec<Link>, Usage)> {
    let mut summary = String::new();
    let mut links = Vec::new();
    let mut errors = Vec::new();
    let mut searched = false;
    for b in resp["content"].as_array().into_iter().flatten() {
        match b["type"].as_str().unwrap_or("") {
            "text" => summary.push_str(b["text"].as_str().unwrap_or("")),
            "web_search_tool_result" => match &b["content"] {
                Value::Array(results) => {
                    searched = true;
                    links.extend(results.iter().filter_map(|r| {
                        Some(Link {
                            url: r["url"].as_str()?.to_string(),
                            title: r["title"].as_str().unwrap_or("").to_string(),
                            snippet: r["page_age"]
                                .as_str()
                                .map(|a| format!("Page age: {a}"))
                                .unwrap_or_default(),
                        })
                    }));
                }
                e => errors.push(e["error_code"].as_str().unwrap_or("unknown").to_string()),
            },
            _ => {}
        }
    }
    if !searched && !errors.is_empty() {
        bail!("web search failed: {}", errors.join(", "));
    }
    let u = &resp["usage"];
    let usage = Usage {
        input_tokens: u["input_tokens"].as_u64().unwrap_or(0)
            + u["cache_creation_input_tokens"].as_u64().unwrap_or(0),
        cache_read_tokens: u["cache_read_input_tokens"].as_u64().unwrap_or(0),
        output_tokens: u["output_tokens"].as_u64().unwrap_or(0),
    };
    Ok((Some(summary), links, usage))
}

async fn search_api(
    q: &Query,
    http: &reqwest::Client,
    api: &SearchApi,
    cancel: &CancellationToken,
) -> Result<Vec<Link>> {
    let key = api.key()?;
    let base = api.base_url.as_deref().map(|u| u.trim_end_matches('/'));
    // Brave and SearXNG take the allowed domains as site: operators.
    let with_sites = if q.allowed.is_empty() {
        q.query.clone()
    } else {
        let sites: Vec<String> = q.allowed.iter().map(|d| format!("site:{d}")).collect();
        format!("{} ({})", q.query, sites.join(" OR "))
    };
    let rb = match api.backend {
        SearchBackend::Brave => http
            .get(format!(
                "{}/res/v1/web/search",
                base.unwrap_or("https://api.search.brave.com")
            ))
            .query(&[
                ("q", with_sites.as_str()),
                ("count", &API_RESULTS.to_string()),
            ])
            .header("Accept", "application/json")
            .header("X-Subscription-Token", key.unwrap_or_default()),
        SearchBackend::Tavily => {
            let mut body = json!({ "query": q.query, "max_results": API_RESULTS });
            if !q.allowed.is_empty() {
                body["include_domains"] = json!(q.allowed);
            }
            if !q.blocked.is_empty() {
                body["exclude_domains"] = json!(q.blocked);
            }
            http.post(format!(
                "{}/search",
                base.unwrap_or("https://api.tavily.com")
            ))
            .bearer_auth(key.unwrap_or_default())
            .json(&body)
        }
        SearchBackend::Searxng => {
            let base =
                base.ok_or_else(|| anyhow!("[web_search] backend \"searxng\" needs base_url"))?;
            let mut rb = http
                .get(format!("{base}/search"))
                .query(&[("q", with_sites.as_str()), ("format", "json")]);
            if let Some(k) = key {
                rb = rb.bearer_auth(k);
            }
            rb
        }
    };
    let resp: Value = provider::send(rb, cancel)
        .await
        .context("web search request")?
        .json()
        .await
        .context("reading the web search response")?;
    let links = parse_api(api.backend, &resp);
    Ok(links
        .into_iter()
        .filter(|l| keep(&l.url, &q.allowed, &q.blocked))
        .collect())
}

fn parse_api(backend: SearchBackend, resp: &Value) -> Vec<Link> {
    let (results, snippet_key) = match backend {
        SearchBackend::Brave => (&resp["web"]["results"], "description"),
        SearchBackend::Tavily | SearchBackend::Searxng => (&resp["results"], "content"),
    };
    results
        .as_array()
        .into_iter()
        .flatten()
        .take(API_RESULTS)
        .filter_map(|r| {
            Some(Link {
                url: r["url"].as_str()?.to_string(),
                title: strip_tags(r["title"].as_str().unwrap_or("")),
                snippet: strip_tags(r[snippet_key].as_str().unwrap_or("")),
            })
        })
        .collect()
}

/// Brave marks matches with `<strong>`; the model wants plain text.
fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            c if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether `url`'s host passes the domain filters (a domain covers its
/// subdomains).
fn keep(url: &str, allowed: &[String], blocked: &[String]) -> bool {
    let Some(host) = url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
    else {
        return allowed.is_empty();
    };
    let host = host.strip_prefix("www.").unwrap_or(&host);
    let covers = |d: &String| {
        let d = d.strip_prefix("www.").unwrap_or(d);
        host == d || host.ends_with(&format!(".{d}"))
    };
    (allowed.is_empty() || allowed.iter().any(covers)) && !blocked.iter().any(covers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_results_reminder_does_not_shout() {
        let text = format("q", None, Vec::new());
        assert_eq!(crate::prompt::emphasis(&text), None, "{text}");
    }

    #[test]
    fn validates_input() {
        assert!(parse(&json!({ "query": "x" })).is_err());
        assert!(parse(&json!({})).is_err());
        let both = parse(&json!({
            "query": "rust",
            "allowed_domains": ["a.com"],
            "blocked_domains": ["b.com"],
        }));
        assert!(format!("{:#}", both.err().unwrap()).contains("Cannot specify both"));
        let q = parse(&json!({ "query": " rust ", "allowed_domains": ["Docs.rs"] })).unwrap();
        assert_eq!(
            (q.query.as_str(), q.allowed),
            ("rust", vec!["docs.rs".into()])
        );
    }

    #[test]
    fn filters_domains() {
        let a = vec!["docs.rs".to_string()];
        assert!(keep("https://docs.rs/x", &a, &[]));
        assert!(keep("https://www.docs.rs/x", &a, &[]));
        assert!(keep("https://sub.docs.rs/x", &a, &[]));
        assert!(!keep("https://notdocs.rs/x", &a, &[]));
        assert!(!keep("https://sub.docs.rs/x", &[], &a));
        assert!(keep("https://crates.io", &[], &a));
    }

    #[test]
    fn parses_native_response() {
        let resp = json!({
            "content": [
                { "type": "server_tool_use", "id": "s1", "name": "web_search", "input": { "query": "rust" } },
                { "type": "web_search_tool_result", "tool_use_id": "s1", "content": [
                    { "type": "web_search_result", "url": "https://www.rust-lang.org/", "title": "Rust", "page_age": "1 day", "encrypted_content": "x" },
                    { "type": "web_search_result", "url": "https://doc.rust-lang.org/", "title": "Docs", "encrypted_content": "y" }
                ]},
                { "type": "text", "text": "Rust is ", "citations": [] },
                { "type": "text", "text": "a language." }
            ],
            "usage": { "input_tokens": 100, "cache_read_input_tokens": 5, "output_tokens": 20, "server_tool_use": { "web_search_requests": 1 } }
        });
        let (summary, links, usage) = parse_native(&resp).unwrap();
        assert_eq!(summary.as_deref(), Some("Rust is a language."));
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].snippet, "Page age: 1 day");
        assert_eq!(
            (
                usage.input_tokens,
                usage.cache_read_tokens,
                usage.output_tokens
            ),
            (100, 5, 20)
        );

        let failed = json!({ "content": [
            { "type": "web_search_tool_result", "tool_use_id": "s1", "content": { "type": "web_search_tool_result_error", "error_code": "max_uses_exceeded" } }
        ]});
        assert_eq!(
            format!("{:#}", parse_native(&failed).unwrap_err()),
            "web search failed: max_uses_exceeded"
        );
    }

    #[test]
    fn parses_api_responses() {
        let brave = json!({ "web": { "results": [
            { "title": "The <strong>Rust</strong> Book", "url": "https://doc.rust-lang.org/book/", "description": "Learn <strong>Rust</strong> &amp; more" }
        ]}});
        assert_eq!(
            parse_api(SearchBackend::Brave, &brave),
            [Link {
                title: "The Rust Book".into(),
                url: "https://doc.rust-lang.org/book/".into(),
                snippet: "Learn Rust & more".into(),
            }]
        );
        let tavily = json!({ "results": [{ "title": "T", "url": "https://t.com", "content": "c" }, { "title": "no url" }] });
        assert_eq!(parse_api(SearchBackend::Tavily, &tavily).len(), 1);
    }

    #[test]
    fn formats_like_zcode() {
        let links = vec![
            Link {
                title: "A".into(),
                url: "https://a.com".into(),
                snippet: "about a".into(),
            },
            Link {
                title: String::new(),
                url: "https://A.com".into(),
                snippet: String::new(),
            },
            Link {
                title: String::new(),
                url: "https://b.com".into(),
                snippet: String::new(),
            },
        ];
        assert_eq!(
            format("q", Some("sum"), links),
            "Web search results for query: \"q\"\n\nSummary:\nsum\n\nLinks:\n- [A](https://a.com)\n  about a\n- [https://b.com](https://b.com)\n\nCite the sources above in your reply to the user as markdown links, so they can check them."
        );
        assert!(format("q", None, Vec::new()).contains("Links:\n- No links found.\n"));
    }
}
