//! The `web_fetch` tool, as in ZCode: a GET over https, the page converted to
//! markdown, and, when the call gives a `prompt`, the prompt answered from
//! the page by the session's model so only the answer enters the context.
//!
//! Only public hosts: localhost, `.local`, single-label names and private or
//! loopback addresses (also as a DNS answer) are refused. `http` is upgraded
//! to `https`. Redirects within the same host (modulo `www.`), scheme and
//! port are followed; any other redirect is reported so the model can fetch
//! the new URL itself, which goes through the permission check again.
//! Pages are cached for 15 minutes per URL.
//!
//! Permission rules match `domain:<host>`, e.g. `web_fetch(domain:docs.rs)`.
//! Well-known documentation hosts are allowed without asking.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use futures::StreamExt;
use reqwest::StatusCode;
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::config::ProviderConfig;
use crate::message::{Block, Message, Usage};
use crate::provider::{self, Request, truncate};

const MAX_URL_LEN: usize = 2000;
const MAX_REDIRECTS: usize = 10;
const MAX_RESPONSE_BYTES: usize = 10 * 1024 * 1024;
/// Page text given to the model that answers `prompt`.
const MAX_PROCESSED_CHARS: usize = 100_000;
const TIMEOUT: Duration = Duration::from_secs(60);
const CACHE_TTL: Duration = Duration::from_secs(15 * 60);

/// Documentation hosts fetched without asking (ZCode's list).
const PREAPPROVED_HOSTS: &[&str] = &[
    "modelcontextprotocol.io",
    "agentskills.io",
    "docs.python.org",
    "en.cppreference.com",
    "docs.oracle.com",
    "learn.microsoft.com",
    "developer.mozilla.org",
    "go.dev",
    "pkg.go.dev",
    "www.php.net",
    "docs.swift.org",
    "kotlinlang.org",
    "ruby-doc.org",
    "doc.rust-lang.org",
    "www.typescriptlang.org",
    "react.dev",
    "angular.io",
    "vuejs.org",
    "nextjs.org",
    "expressjs.com",
    "nodejs.org",
    "bun.sh",
    "jquery.com",
    "getbootstrap.com",
    "tailwindcss.com",
    "d3js.org",
    "threejs.org",
    "redux.js.org",
    "webpack.js.org",
    "jestjs.io",
    "reactrouter.com",
    "docs.djangoproject.com",
    "flask.palletsprojects.com",
    "fastapi.tiangolo.com",
    "pandas.pydata.org",
    "numpy.org",
    "www.tensorflow.org",
    "pytorch.org",
    "scikit-learn.org",
    "matplotlib.org",
    "requests.readthedocs.io",
    "jupyter.org",
    "laravel.com",
    "symfony.com",
    "docs.spring.io",
    "hibernate.org",
    "tomcat.apache.org",
    "gradle.org",
    "maven.apache.org",
    "asp.net",
    "dotnet.microsoft.com",
    "blazor.net",
    "reactnative.dev",
    "docs.flutter.dev",
    "developer.apple.com",
    "developer.android.com",
    "keras.io",
    "spark.apache.org",
    "www.mongodb.com",
    "redis.io",
    "www.postgresql.org",
    "dev.mysql.com",
    "www.sqlite.org",
    "graphql.org",
    "prisma.io",
    "docs.getdbt.com",
    "docs.aws.amazon.com",
    "cloud.google.com",
    "kubernetes.io",
    "www.docker.com",
    "www.terraform.io",
    "www.ansible.com",
    "docs.stripe.com",
    "docs.netlify.com",
    "devcenter.heroku.com",
    "cypress.io",
    "selenium.dev",
    "docs.unity.com",
    "docs.unrealengine.com",
    "git-scm.com",
    "nginx.org",
    "httpd.apache.org",
];

/// Hosts preapproved only under these path prefixes.
const PREAPPROVED_PATHS: &[(&str, &str)] = &[
    ("wordpress.org", "/documentation"),
    ("huggingface.co", "/docs"),
    ("www.kaggle.com", "/docs"),
    ("vercel.com", "/docs"),
];

/// Whether `url` may be fetched without asking.
pub fn preapproved(url: &str) -> bool {
    let Ok(u) = Url::parse(url.trim()) else {
        return false;
    };
    let Some(host) = u.host_str() else {
        return false;
    };
    if PREAPPROVED_HOSTS.contains(&host) {
        return true;
    }
    // An encoded `/`, `\` or `.` could step out of the allowed prefix.
    let path = u.path();
    let lower = path.to_ascii_lowercase();
    if ["%2f", "%5c", "%2e"].iter().any(|e| lower.contains(e)) {
        return false;
    }
    PREAPPROVED_PATHS.iter().any(|(h, prefix)| {
        *h == host
            && (path == *prefix
                || path
                    .strip_prefix(prefix)
                    .is_some_and(|r| r.starts_with('/')))
    })
}

/// What permission rules match for a fetch of `url`: `domain:<host>`.
pub fn rule_subject(url: &str) -> Option<String> {
    let u = Url::parse(url.trim()).ok()?;
    let host = u.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    (!host.is_empty()).then(|| format!("domain:{host}"))
}

/// The result of one fetch, before `prompt` is applied.
#[derive(Clone, Debug)]
enum Fetched {
    Page {
        content: String,
        content_type: String,
    },
    /// A redirect to another host, scheme or port, left to the model.
    Redirect {
        from: String,
        to: String,
        status: StatusCode,
    },
    HttpError {
        status: StatusCode,
        retry_after: Option<String>,
    },
}

/// Options that only tests change.
#[derive(Clone, Copy)]
struct Policy {
    /// Allow loopback and private hosts and keep `http` (for a local test server).
    allow_local: bool,
}

const PUBLIC: Policy = Policy { allow_local: false };

static CACHE: LazyLock<Mutex<HashMap<String, (Instant, Fetched)>>> =
    LazyLock::new(Default::default);

fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(TIMEOUT)
            .user_agent(concat!("agentex/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("http client")
    })
}

/// Runs a `web_fetch` call. `http` and `provider` answer the prompt; the
/// returned usage is what that cost.
pub async fn web_fetch(
    input: &Value,
    http: &reqwest::Client,
    provider: &ProviderConfig,
    cancel: &CancellationToken,
) -> Result<(String, Usage)> {
    run(input, http, provider, cancel, PUBLIC).await
}

async fn run(
    input: &Value,
    http: &reqwest::Client,
    provider: &ProviderConfig,
    cancel: &CancellationToken,
    policy: Policy,
) -> Result<(String, Usage)> {
    let url = input["url"]
        .as_str()
        .ok_or_else(|| anyhow!("missing or invalid string argument 'url'"))?;
    let prompt = input["prompt"]
        .as_str()
        .map(str::trim)
        .filter(|p| !p.is_empty());
    let fetched = tokio::select! {
        _ = cancel.cancelled() => bail!("cancelled"),
        f = fetch_cached(url, policy) => f?,
    };
    let (content, content_type) = match fetched {
        Fetched::Page {
            content,
            content_type,
        } => (content, content_type),
        Fetched::Redirect { from, to, status } => {
            let mut text = format!(
                "REDIRECT DETECTED: The URL redirects to a different host.\n\n\
                 Original URL: {from}\nRedirect URL: {to}\nStatus: {}\n\n\
                 To complete your request, fetch the redirected URL: call web_fetch again with url \"{to}\"",
                status_text(status)
            );
            if let Some(p) = prompt {
                text.push_str(&format!(" and prompt \"{p}\""));
            }
            text.push('.');
            return Ok((text, Usage::default()));
        }
        Fetched::HttpError {
            status,
            retry_after,
        } => {
            let retry = retry_after
                .map(|r| format!("\nRetry-After: {r}"))
                .unwrap_or_default();
            bail!(
                "the server returned HTTP {}.{retry}\n\nThe response body was not retrieved. If this URL requires authentication, use an authenticated tool (e.g. `gh` for GitHub, or an MCP server) instead of web_fetch.",
                status_text(status)
            );
        }
    };
    let Some(prompt) = prompt else {
        return Ok((content, Usage::default()));
    };
    // A short markdown page from a documentation site is already the answer.
    if preapproved(url)
        && content_type.contains("text/markdown")
        && content.chars().count() < MAX_PROCESSED_CHARS
    {
        return Ok((content, Usage::default()));
    }
    answer(&content, prompt, preapproved(url), http, provider, cancel).await
}

/// Answers `prompt` from the page with the session's model.
async fn answer(
    content: &str,
    prompt: &str,
    docs: bool,
    http: &reqwest::Client,
    provider: &ProviderConfig,
    cancel: &CancellationToken,
) -> Result<(String, Usage)> {
    let cut = truncate(content, MAX_PROCESSED_CHARS);
    let more = if cut.len() < content.len() {
        "\n… [page truncated]"
    } else {
        ""
    };
    let rules = if docs {
        "Provide a concise response based on the content above. Include relevant details, code examples, and documentation excerpts as needed."
    } else {
        "Provide a concise response based only on the content above. In your response:\n \
         - Enforce a strict 125-character maximum for quotes from any source document. Open Source Software is ok as long as we respect the license.\n \
         - Use quotation marks for exact language from articles; any language outside of the quotation should never be word-for-word the same.\n \
         - You are not a lawyer and never comment on the legality of your own prompts and responses.\n \
         - Never produce or reproduce exact song lyrics."
    };
    let text = format!("Web page content:\n---\n{cut}{more}\n---\n\n{prompt}\n\n{rules}");
    let messages = [Message::user_text(text)];
    let req = Request {
        context: None,
        system: "You answer questions about a web page from its content.",
        messages: &messages,
        tools: &[],
    };
    let mut cfg = provider.clone();
    cfg.max_tokens = cfg.max_tokens.min(4096);
    let out = provider::complete(http, &cfg, &req, &mut |_| {}, cancel)
        .await
        .context("answering the prompt from the page")?;
    let answer: String = out
        .blocks
        .iter()
        .filter_map(|b| match b {
            Block::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let answer = answer.trim();
    let answer = if answer.is_empty() {
        "web_fetch fetched the page, but the model returned no answer.".to_string()
    } else {
        answer.to_string()
    };
    Ok((answer, out.usage))
}

fn status_text(status: StatusCode) -> String {
    match status.canonical_reason() {
        Some(r) => format!("{} {r}", status.as_u16()),
        None => status.as_u16().to_string(),
    }
}

async fn fetch_cached(url: &str, policy: Policy) -> Result<Fetched> {
    let key = url.trim().to_string();
    {
        let mut cache = CACHE.lock().unwrap();
        cache.retain(|_, (at, _)| at.elapsed() < CACHE_TTL);
        if let Some((_, f)) = cache.get(&key) {
            return Ok(f.clone());
        }
    }
    let fetched = fetch(url, policy).await?;
    if matches!(fetched, Fetched::Page { .. }) {
        CACHE
            .lock()
            .unwrap()
            .insert(key, (Instant::now(), fetched.clone()));
    }
    Ok(fetched)
}

async fn fetch(url: &str, policy: Policy) -> Result<Fetched> {
    let mut url = normalize(url, policy)?;
    for _ in 0..=MAX_REDIRECTS {
        check_resolved(&url, policy).await?;
        let resp = client()
            .get(url.clone())
            .header(
                reqwest::header::ACCEPT,
                "text/markdown, text/html;q=0.9, */*;q=0.8",
            )
            .send()
            .await
            .map_err(|e| anyhow!("fetching {url}: {}", without_url(e)))?;
        let status = resp.status();
        if status.is_redirection()
            && let Some(location) = header(&resp, reqwest::header::LOCATION)
        {
            let next = url
                .join(&location)
                .map_err(|_| anyhow!("the redirect Location is not a valid URL: {location}"))?;
            if !same_site(&url, &next) || blocked_host(&next, policy).is_some() {
                return Ok(Fetched::Redirect {
                    from: url.to_string(),
                    to: next.to_string(),
                    status,
                });
            }
            url = next;
            continue;
        }
        if !status.is_success() {
            let retry_after = header(&resp, reqwest::header::RETRY_AFTER)
                .filter(|r| r.len() <= 6 && r.bytes().all(|b| b.is_ascii_digit()));
            return Ok(Fetched::HttpError {
                status,
                retry_after,
            });
        }
        let content_type = header(&resp, reqwest::header::CONTENT_TYPE)
            .unwrap_or_default()
            .to_ascii_lowercase();
        let body = read_body(resp).await?;
        let content = to_text(&body, &content_type)?;
        return Ok(Fetched::Page {
            content,
            content_type,
        });
    }
    bail!("too many redirects (more than {MAX_REDIRECTS})")
}

/// reqwest errors repeat the URL, which the caller already shows.
fn without_url(e: reqwest::Error) -> String {
    let timeout = e.is_timeout();
    let mut s = format!("{:#}", anyhow::Error::new(e.without_url()));
    if timeout {
        s = format!("timed out after {}s ({s})", TIMEOUT.as_secs());
    }
    s
}

fn header(resp: &reqwest::Response, name: reqwest::header::HeaderName) -> Option<String> {
    resp.headers()
        .get(name)?
        .to_str()
        .ok()
        .map(|s| s.trim().to_string())
}

async fn read_body(resp: reqwest::Response) -> Result<Vec<u8>> {
    if resp
        .content_length()
        .is_some_and(|n| n as usize > MAX_RESPONSE_BYTES)
    {
        bail!("the response is larger than {MAX_RESPONSE_BYTES} bytes");
    }
    let mut body = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| anyhow!("reading the response: {}", without_url(e)))?;
        if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
            bail!("the response is larger than {MAX_RESPONSE_BYTES} bytes");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// The page as text: HTML converted to markdown, other text as is.
fn to_text(body: &[u8], content_type: &str) -> Result<String> {
    let mime = content_type.split(';').next().unwrap_or("").trim();
    let textual = mime.is_empty()
        || mime.starts_with("text/")
        || mime.ends_with("+xml")
        || mime.ends_with("+json")
        || matches!(
            mime,
            "application/json" | "application/xml" | "application/javascript"
        );
    if !textual {
        bail!("unsupported content type `{mime}`: web_fetch only returns text pages");
    }
    let text = String::from_utf8_lossy(body);
    let looks_html = mime == "text/html"
        || mime == "application/xhtml+xml"
        || (mime.is_empty() && text.trim_start().starts_with('<'));
    if !looks_html {
        return Ok(text.into_owned());
    }
    let converter = htmd::HtmlToMarkdown::builder()
        .skip_tags(vec![
            "script", "style", "noscript", "head", "nav", "footer", "svg", "iframe", "form",
        ])
        .build();
    let md = converter
        .convert(&text)
        .map_err(|e| anyhow!("converting the page to markdown: {e}"))?;
    Ok(collapse_blank_lines(&md))
}

fn collapse_blank_lines(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut blank = 0;
    for line in s.lines() {
        let line = line.trim_end();
        if line.is_empty() {
            blank += 1;
            if blank > 1 {
                continue;
            }
        } else {
            blank = 0;
        }
        out.push_str(line);
        out.push('\n');
    }
    out.trim().to_string()
}

fn normalize(raw: &str, policy: Policy) -> Result<Url> {
    if raw.len() > MAX_URL_LEN {
        bail!("the URL is too long (more than {MAX_URL_LEN} characters)");
    }
    let mut url = Url::parse(raw.trim()).map_err(|_| anyhow!("invalid URL: {raw}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        bail!("web_fetch only supports http and https URLs");
    }
    if !url.username().is_empty() || url.password().is_some() {
        bail!("web_fetch URLs must not include credentials");
    }
    if url.scheme() == "http" && !policy.allow_local {
        url.set_scheme("https")
            .map_err(|_| anyhow!("cannot upgrade {raw} to https"))?;
    }
    if let Some(reason) = blocked_host(&url, policy) {
        bail!("{reason}; for a local server, use curl via bash");
    }
    Ok(url)
}

/// Why the URL's host may not be fetched, if it may not.
fn blocked_host(url: &Url, policy: Policy) -> Option<&'static str> {
    if !url.username().is_empty() || url.password().is_some() {
        return Some("web_fetch URLs must not include credentials");
    }
    let host = match url.host() {
        Some(h) => h,
        None => return Some("the URL must include a hostname"),
    };
    if policy.allow_local {
        return None;
    }
    match host {
        url::Host::Ipv4(ip) if !public_ip(IpAddr::V4(ip)) => {
            Some("web_fetch blocks non-public IPv4 hosts")
        }
        url::Host::Ipv6(ip) if !public_ip(IpAddr::V6(ip)) => {
            Some("web_fetch blocks non-public IPv6 hosts")
        }
        url::Host::Domain(d) => {
            let d = d.trim_end_matches('.').to_ascii_lowercase();
            if d == "localhost" || d.ends_with(".localhost") || d.ends_with(".local") {
                Some("web_fetch requires a public hostname")
            } else if !d.contains('.') {
                Some("web_fetch requires a public hostname (with a dot)")
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Refuses a public-looking name that resolves to a private address.
async fn check_resolved(url: &Url, policy: Policy) -> Result<()> {
    if policy.allow_local {
        return Ok(());
    }
    let Some(url::Host::Domain(host)) = url.host() else {
        return Ok(());
    };
    let port = url.port_or_known_default().unwrap_or(443);
    let addrs = tokio::net::lookup_host((host, port))
        .await
        .with_context(|| format!("resolving {host}"))?;
    for addr in addrs {
        if !public_ip(addr.ip()) {
            bail!("web_fetch blocks {host}: it resolves to a non-public address");
        }
    }
    Ok(())
}

fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_multicast()
                || a == 0
                // Carrier-grade NAT, 100.64.0.0/10.
                || (a == 100 && (64..128).contains(&b))
                // Benchmarking, 198.18.0.0/15.
                || (a == 198 && (18..20).contains(&b))
                || a >= 240)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return public_ip(IpAddr::V4(v4));
            }
            let first = v6.segments()[0];
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                // Unique local fc00::/7 and link-local fe80::/10.
                || (first & 0xfe00) == 0xfc00
                || (first & 0xffc0) == 0xfe80)
        }
    }
}

/// Redirects followed silently: same scheme, port and host modulo `www.`.
fn same_site(from: &Url, to: &Url) -> bool {
    let host = |u: &Url| {
        u.host_str()
            .map(|h| h.to_ascii_lowercase())
            .map(|h| h.strip_prefix("www.").map(str::to_string).unwrap_or(h))
    };
    from.scheme() == to.scheme()
        && from.port_or_known_default() == to.port_or_known_default()
        && host(from).is_some()
        && host(from) == host(to)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    const LOCAL: Policy = Policy { allow_local: true };

    /// A tiny HTTP server: answers each request with the response `route`
    /// returns for its path (status line, headers and body).
    async fn serve(route: fn(&str, u16) -> String) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req.split_whitespace().nth(1).unwrap_or("/").to_string();
                    let _ = sock.write_all(route(&path, port).as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        port
    }

    fn ok(content_type: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn redirect(to: &str) -> String {
        format!(
            "HTTP/1.1 301 Moved Permanently\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
    }

    fn routes(path: &str, port: u16) -> String {
        match path {
            "/page" => ok(
                "text/html; charset=utf-8",
                "<html><head><title>T</title><script>evil()</script></head><body>\
                 <h1>Hello</h1><p>Some <b>bold</b> text and a <a href=\"/x\">link</a>.</p>\
                 <ul><li>one</li><li>two</li></ul></body></html>",
            ),
            "/plain" => ok("text/plain", "just text"),
            "/image" => ok("image/png", "\u{1}PNG"),
            "/moved" => redirect("/plain"),
            "/away" => redirect(&format!("http://localhost:{port}/plain")),
            "/loop" => redirect("/loop"),
            "/missing" => "HTTP/1.1 404 Not Found\r\nRetry-After: 30\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(),
            _ => "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(),
        }
    }

    async fn get(input: Value) -> Result<String> {
        let provider = ProviderConfig::new(
            "mock",
            crate::config::ApiKind::Openai,
            "http://127.0.0.1:9",
            "m",
        );
        run(
            &input,
            &reqwest::Client::new(),
            &provider,
            &CancellationToken::new(),
            LOCAL,
        )
        .await
        .map(|(text, _)| text)
    }

    #[tokio::test]
    async fn converts_html_to_markdown() {
        let port = serve(routes).await;
        let md = get(json!({"url": format!("http://127.0.0.1:{port}/page")}))
            .await
            .unwrap();
        assert!(md.contains("# Hello"), "{md}");
        assert!(md.contains("**bold**"), "{md}");
        assert!(md.contains("[link](/x)"), "{md}");
        assert!(md.contains("one") && md.contains("two"), "{md}");
        assert!(!md.contains("evil"), "{md}");
        let text = get(json!({"url": format!("http://127.0.0.1:{port}/plain")}))
            .await
            .unwrap();
        assert_eq!(text, "just text");
        let err = get(json!({"url": format!("http://127.0.0.1:{port}/image")}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("image/png"), "{err}");
    }

    #[tokio::test]
    async fn follows_same_host_redirects_and_reports_others() {
        let port = serve(routes).await;
        let text = get(json!({"url": format!("http://127.0.0.1:{port}/moved")}))
            .await
            .unwrap();
        assert_eq!(text, "just text");
        let text = get(json!({"url": format!("http://127.0.0.1:{port}/away"), "prompt": "what?"}))
            .await
            .unwrap();
        assert!(text.starts_with("REDIRECT DETECTED"), "{text}");
        assert!(
            text.contains(&format!("Redirect URL: http://localhost:{port}/plain")),
            "{text}"
        );
        assert!(text.contains("prompt \"what?\""), "{text}");
        let err = get(json!({"url": format!("http://127.0.0.1:{port}/loop")}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("too many redirects"), "{err}");
    }

    #[tokio::test]
    async fn reports_http_errors() {
        let port = serve(routes).await;
        let err = get(json!({"url": format!("http://127.0.0.1:{port}/missing")}))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("HTTP 404 Not Found"), "{err}");
        assert!(err.contains("Retry-After: 30"), "{err}");
    }

    #[test]
    fn refuses_non_public_hosts() {
        for url in [
            "http://localhost:8080/",
            "https://127.0.0.1/",
            "https://10.0.0.1/",
            "https://192.168.1.1/",
            "https://169.254.169.254/latest/meta-data",
            "https://[::1]/",
            "https://[fd00::1]/",
            "https://[::ffff:127.0.0.1]/",
            "https://intranet/",
            "https://printer.local/",
        ] {
            assert!(normalize(url, PUBLIC).is_err(), "{url}");
        }
        assert!(normalize("ftp://example.com/", PUBLIC).is_err());
        assert!(normalize("https://user:pw@example.com/", PUBLIC).is_err());
        assert_eq!(
            normalize("http://example.com/a", PUBLIC).unwrap().as_str(),
            "https://example.com/a"
        );
    }

    #[test]
    fn same_site_redirects() {
        let u = |s: &str| Url::parse(s).unwrap();
        assert!(same_site(
            &u("https://example.com/a"),
            &u("https://www.example.com/b")
        ));
        assert!(!same_site(
            &u("https://example.com/"),
            &u("https://evil.com/")
        ));
        assert!(!same_site(
            &u("https://example.com/"),
            &u("http://example.com/")
        ));
        assert!(!same_site(
            &u("https://example.com/"),
            &u("https://example.com:8443/")
        ));
    }

    #[test]
    fn preapproved_hosts_and_rule_subjects() {
        assert!(preapproved("https://doc.rust-lang.org/std/"));
        assert!(preapproved("https://huggingface.co/docs/transformers"));
        assert!(!preapproved("https://huggingface.co/models"));
        assert!(!preapproved("https://huggingface.co/docs%2f..%2fmodels"));
        assert!(!preapproved("https://example.com/"));
        assert_eq!(
            rule_subject("https://Docs.RS/serde").as_deref(),
            Some("domain:docs.rs")
        );
        assert_eq!(rule_subject("not a url"), None);
    }
}
