//! Which provider errors are worth retrying, and how long to wait.

use std::fmt;
use std::hash::BuildHasher;
use std::time::{Duration, SystemTime};

use reqwest::header::HeaderMap;

/// Retries after the first attempt, so a request is sent at most 4 times.
pub const MAX_RETRIES: u32 = 3;
const BASE_DELAY: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// A server asking for a longer wait than this is not retried.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

/// An error that may go away if the same request is sent again.
#[derive(Debug)]
pub(crate) struct Transient {
    pub message: String,
    /// What the server asked for in `retry-after` / `retry-after-ms`.
    pub retry_after: Option<Duration>,
}

impl fmt::Display for Transient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Transient {}

pub(crate) fn transient(message: impl Into<String>) -> anyhow::Error {
    Transient {
        message: message.into(),
        retry_after: None,
    }
    .into()
}

/// Rate limits, timeouts, server errors and Anthropic's 529 "overloaded".
/// An exhausted quota also comes as a 429, but waiting will not fix it.
pub(crate) fn retryable_status(status: u16, body: &str) -> bool {
    matches!(status, 408 | 429 | 500 | 502 | 503 | 504 | 529)
        && !body.contains("insufficient_quota")
}

/// An `error` object sent inside the stream (Anthropic `{type}`, OpenAI-style `{type, code}`).
pub(crate) fn retryable_stream_error(err: &serde_json::Value) -> bool {
    ["type", "code"]
        .iter()
        .filter_map(|k| err[*k].as_str())
        .any(|t| {
            [
                "overloaded",
                "rate_limit",
                "server_error",
                "api_error",
                "timeout",
            ]
            .iter()
            .any(|p| t.contains(p))
        })
}

/// Failures to connect or to read the body. Building the request is not one.
pub(crate) fn network_error(e: reqwest::Error) -> anyhow::Error {
    if e.is_builder() {
        return e.into();
    }
    transient(format!("network error: {:#}", anyhow::Error::new(e)))
}

/// Parses `retry-after-ms`, then `retry-after` as seconds or an HTTP date.
pub(crate) fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let get = |name: &str| headers.get(name)?.to_str().ok().map(str::trim);
    if let Some(ms) = get("retry-after-ms").and_then(|v| v.parse::<f64>().ok()) {
        return secs(ms / 1000.0);
    }
    let v = get("retry-after")?;
    if let Ok(s) = v.parse::<f64>() {
        return secs(s);
    }
    let at = chrono::DateTime::parse_from_rfc2822(v).ok()?;
    let ms = at.timestamp_millis() - chrono::Utc::now().timestamp_millis();
    secs(ms.max(0) as f64 / 1000.0)
}

fn secs(s: f64) -> Option<Duration> {
    (s.is_finite() && s >= 0.0).then(|| Duration::from_secs_f64(s))
}

/// Wait before retry number `attempt` (1-based): the server's `retry-after`
/// when given, else exponential backoff with jitter (50–100% of 1s, 2s, 4s…).
/// `None` when the server asks to wait too long.
pub(crate) fn delay(attempt: u32, retry_after: Option<Duration>) -> Option<Duration> {
    if let Some(ra) = retry_after {
        return (ra <= MAX_RETRY_AFTER).then_some(ra);
    }
    let backoff = BASE_DELAY
        .saturating_mul(1 << attempt.saturating_sub(1).min(16))
        .min(MAX_BACKOFF);
    Some(backoff.mul_f64(0.5 + 0.5 * jitter()))
}

/// A number in [0, 1); good enough to spread out retries.
fn jitter() -> f64 {
    let h = std::collections::hash_map::RandomState::new().hash_one(SystemTime::now());
    (h >> 11) as f64 / (1u64 << 53) as f64
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderValue;

    #[test]
    fn statuses() {
        for s in [408, 429, 500, 502, 503, 504, 529] {
            assert!(retryable_status(s, ""), "{s}");
        }
        for s in [400, 401, 403, 404, 413, 422, 501] {
            assert!(!retryable_status(s, ""), "{s}");
        }
        assert!(!retryable_status(
            429,
            r#"{"error":{"code":"insufficient_quota"}}"#
        ));
    }

    #[test]
    fn stream_errors() {
        let e = |v: &str| retryable_stream_error(&serde_json::from_str(v).unwrap());
        assert!(e(r#"{"type":"overloaded_error","message":"Overloaded"}"#));
        assert!(e(r#"{"type":"api_error"}"#));
        assert!(e(r#"{"code":"rate_limit_exceeded"}"#));
        assert!(!e(r#"{"type":"invalid_request_error"}"#));
        assert!(!e(r#"{"message":"bad"}"#));
    }

    #[test]
    fn parses_retry_after() {
        let mut h = HeaderMap::new();
        assert_eq!(retry_after(&h), None);
        h.insert("retry-after", HeaderValue::from_static("7"));
        assert_eq!(retry_after(&h), Some(Duration::from_secs(7)));
        h.insert("retry-after-ms", HeaderValue::from_static("1500"));
        assert_eq!(retry_after(&h), Some(Duration::from_millis(1500)));

        let mut h = HeaderMap::new();
        let at = (chrono::Utc::now() + chrono::Duration::seconds(30)).to_rfc2822();
        h.insert("retry-after", HeaderValue::from_str(&at).unwrap());
        let d = retry_after(&h).unwrap();
        assert!(
            d > Duration::from_secs(25) && d <= Duration::from_secs(30),
            "{d:?}"
        );
        h.insert(
            "retry-after",
            HeaderValue::from_static("Mon, 01 Jan 2001 00:00:00 GMT"),
        );
        assert_eq!(retry_after(&h), Some(Duration::ZERO));
        h.insert("retry-after", HeaderValue::from_static("soon"));
        assert_eq!(retry_after(&h), None);
    }

    #[test]
    fn backoff() {
        for (attempt, full) in [(1, 1), (2, 2), (3, 4), (6, 30), (40, 30)] {
            let full = Duration::from_secs(full);
            let d = delay(attempt, None).unwrap();
            assert!(d >= full / 2 && d <= full, "attempt {attempt}: {d:?}");
        }
        assert_eq!(
            delay(1, Some(Duration::from_secs(5))),
            Some(Duration::from_secs(5))
        );
        assert_eq!(delay(1, Some(Duration::from_secs(600))), None);
    }
}
