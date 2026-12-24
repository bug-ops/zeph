// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Shared retry rule and the single transport-retry layer for LLM providers.
//!
//! [`RetryPolicy`] is the pure decision (which statuses retry and for how long); [`send_with_retry`]
//! applies it around a request closure under one per-call time budget, so a call can never wait
//! longer than the provider's request timeout plus the time already spent before its last attempt.

use std::future::Future;
use std::time::{Duration, Instant, SystemTime};

use reqwest::StatusCode;
use reqwest::header::HeaderMap;

use crate::error::LlmError;
use crate::status::StatusSender;
use crate::usage::UsageTracker;

/// Upper bound on any single wait between attempts, whatever the server asks for.
pub(crate) const MAX_RETRY_DELAY: Duration = Duration::from_secs(60);

const BASE_BACKOFF: Duration = Duration::from_millis(500);
const MAX_BACKOFF: Duration = Duration::from_secs(8);
/// Largest fraction of the backoff removed by jitter.
const JITTER_FRACTION: f64 = 0.25;

/// What to do after a response with a given status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RetryDecision {
    /// Send the request again after `delay`.
    Retry { delay: Duration },
    /// Hand the response to the caller.
    Stop,
}

/// Pure retry rule shared by every provider.
pub(crate) struct RetryPolicy;

impl RetryPolicy {
    /// Backoff for `attempt` (0-based): `0.5 s * 2^attempt` capped at 8 s, minus up to 25% jitter.
    ///
    /// `unit_jitter` is a sample in `[0, 1]`; it is clamped.
    pub(crate) fn backoff(attempt: u32, unit_jitter: f64) -> Duration {
        let base = BASE_BACKOFF
            .saturating_mul(1u32.checked_shl(attempt).unwrap_or(u32::MAX))
            .min(MAX_BACKOFF);
        base.mul_f64(1.0 - JITTER_FRACTION * unit_jitter.clamp(0.0, 1.0))
    }

    /// Whether `status` is retried, honouring an explicit `x-should-retry` header.
    pub(crate) fn is_retryable(status: StatusCode, headers: &HeaderMap) -> bool {
        if status.is_success() {
            return false;
        }
        match headers.get("x-should-retry").and_then(|v| v.to_str().ok()) {
            Some("true") => true,
            Some("false") => false,
            _ => matches!(status.as_u16(), 408 | 409 | 429 | 500..=599),
        }
    }

    /// Server-requested delay: `retry-after-ms`, then `retry-after` as seconds or HTTP-date.
    fn server_delay(headers: &HeaderMap) -> Option<Duration> {
        let text = |name: &str| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
        };
        if let Some(ms) = text("retry-after-ms").and_then(|v| v.parse::<u64>().ok()) {
            return Some(Duration::from_millis(ms));
        }
        let value = text("retry-after")?;
        if let Ok(secs) = value.parse::<u64>() {
            return Some(Duration::from_secs(secs));
        }
        httpdate::parse_http_date(value)
            .ok()
            .map(|at| at.duration_since(SystemTime::now()).unwrap_or_default())
    }

    /// Decide what to do after a response. The delay never exceeds [`MAX_RETRY_DELAY`].
    pub(crate) fn classify(
        status: StatusCode,
        headers: &HeaderMap,
        attempt: u32,
        unit_jitter: f64,
    ) -> RetryDecision {
        if !Self::is_retryable(status, headers) {
            return RetryDecision::Stop;
        }
        let delay = Self::server_delay(headers)
            .unwrap_or_else(|| Self::backoff(attempt, unit_jitter))
            .min(MAX_RETRY_DELAY);
        RetryDecision::Retry { delay }
    }
}

/// Whether a send failure is a transient transport error worth retrying.
///
/// Timeouts and errors after the connection was established (reset mid-request) are retried.
/// Connect-phase failures are not: they are far more likely a permanent misconfiguration
/// (nothing listening) than a blip, and retrying would delay the common failure case.
pub(crate) fn is_transient_transport_error(e: &reqwest::Error) -> bool {
    e.is_timeout() || (e.is_request() && !e.is_connect())
}

/// Outcome once a retryable response can no longer be retried.
///
/// `429` and `503` keep their dedicated errors; any other status goes back to the caller so its
/// error body still reaches the status mapping.
fn exhausted(response: reqwest::Response) -> Result<reqwest::Response, LlmError> {
    match response.status() {
        StatusCode::TOO_MANY_REQUESTS => Err(LlmError::RateLimited),
        StatusCode::SERVICE_UNAVAILABLE => Err(LlmError::Unavailable),
        _ => Ok(response),
    }
}

/// Send an HTTP request under a time `budget`, retrying per [`RetryPolicy`] and on transient
/// transport errors, at most `max_retries` times.
///
/// Each attempt runs under the remaining budget, and a retry starts only when its delay still
/// fits (`elapsed + delay < budget`). An attempt that used the whole budget is therefore never
/// re-sent. Wall time is bounded by `budget` plus the time already spent before the last attempt;
/// reading the response body happens after this function returns and is bounded by the caller's
/// own timeout.
///
/// When `usage` is `Some`, records a time-to-first-byte sample (milliseconds, measured around each
/// attempt's `f().await`); retried attempts overwrite the previous sample so the value left behind
/// belongs to the attempt whose response was used (issue #6549).
///
/// `usage` is the chat usage slot: a `Some` also drops the previous response's usage, so only a
/// chat request may pass it (issue #7439).
///
/// # Errors
///
/// Returns [`LlmError::RateLimited`] when the last response was `429` and [`LlmError::Unavailable`]
/// when it was `503`, once attempts or budget are exhausted; any other retryable status is returned
/// as the response so the caller maps its body. [`LlmError::Timeout`] when
/// an attempt exceeds the remaining budget, and [`LlmError::Http`] for transport failures.
pub(crate) async fn send_with_retry<F, Fut>(
    provider_name: &str,
    max_retries: u32,
    budget: Duration,
    status_tx: Option<&StatusSender>,
    usage: Option<&UsageTracker>,
    mut f: F,
) -> Result<reqwest::Response, LlmError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<reqwest::Response, reqwest::Error>>,
{
    if let Some(tracker) = usage {
        // A new request must never inherit the previous response's usage.
        tracker.clear_response();
    }
    let started = Instant::now();
    for attempt in 0..=max_retries {
        let send_start = Instant::now();
        let remaining = budget.saturating_sub(started.elapsed());
        let sent = tokio::time::timeout(remaining, f())
            .await
            .map_err(|_| LlmError::Timeout)?;
        let response = match sent {
            Ok(response) => response,
            Err(e) => {
                let delay = RetryPolicy::backoff(attempt, rand::random());
                if attempt < max_retries
                    && is_transient_transport_error(&e)
                    && started.elapsed() + delay < budget
                {
                    wait_before_retry(
                        provider_name,
                        status_tx,
                        delay,
                        attempt,
                        max_retries,
                        &e.to_string(),
                    )
                    .await;
                    continue;
                }
                return Err(LlmError::Http(e));
            }
        };
        if let Some(tracker) = usage {
            let ms = u64::try_from(send_start.elapsed().as_millis()).unwrap_or(u64::MAX);
            tracker.record_ttft(ms);
        }
        let status = response.status();
        let RetryDecision::Retry { delay } =
            RetryPolicy::classify(status, response.headers(), attempt, rand::random())
        else {
            return Ok(response);
        };
        if attempt == max_retries || started.elapsed() + delay >= budget {
            return exhausted(response);
        }
        wait_before_retry(
            provider_name,
            status_tx,
            delay,
            attempt,
            max_retries,
            status.as_str(),
        )
        .await;
    }
    Err(LlmError::RateLimited)
}

async fn wait_before_retry(
    provider_name: &str,
    status_tx: Option<&StatusSender>,
    delay: Duration,
    attempt: u32,
    max_retries: u32,
    cause: &str,
) {
    let msg = format!(
        "{provider_name} request failed ({cause}), retrying in {}s ({}/{max_retries})",
        delay.as_secs(),
        attempt + 1,
    );
    let _backoff_status = status_tx.map(|tx| tx.scope(msg.clone()));
    tracing::warn!("{msg}");
    tokio::time::sleep(delay).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::assert_matches;

    const TEST_BUDGET: Duration = Duration::from_secs(30);

    /// Spawn a minimal HTTP server that returns a fixed response for each connection.
    /// Returns `(port, join_handle)`.
    async fn spawn_mock_server(responses: Vec<&'static str>) -> (u16, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server_loop = async move {
            for resp in responses {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let conn = async move {
                    let (reader, mut writer) = stream.split();
                    let mut buf_reader = BufReader::new(reader);
                    // Drain headers
                    let mut line = String::new();
                    loop {
                        line.clear();
                        buf_reader.read_line(&mut line).await.unwrap_or(0);
                        if line == "\r\n" || line == "\n" || line.is_empty() {
                            break;
                        }
                    }
                    writer.write_all(resp.as_bytes()).await.ok();
                };
                tokio::spawn(conn); // EXEMPT: test-only per-connection handler inside mock server
            }
        };
        let handle = tokio::spawn(server_loop); // EXEMPT: test-only mock server; handle returned to caller

        (port, handle)
    }

    #[tokio::test]
    async fn send_with_retry_success_on_first_attempt() {
        let ok_response = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
        let (port, _handle) = spawn_mock_server(vec![ok_response]).await;

        let client = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{port}/test");

        let result = send_with_retry("test", 3, TEST_BUDGET, None, None, || {
            let req = client.get(&url).build().unwrap();
            let c = client.clone();
            async move { c.execute(req).await }
        })
        .await;

        assert!(result.is_ok(), "expected Ok, got: {result:?}");
        assert_eq!(result.unwrap().status(), 200);
    }

    #[tokio::test]
    async fn send_with_retry_exhausts_retries_returns_rate_limited() {
        // All responses are 429 with Retry-After: 0 to not slow down the test
        let rate_limit_response =
            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: 0\r\n\r\n";
        let (port, _handle) =
            spawn_mock_server(vec![rate_limit_response, rate_limit_response]).await;

        let client = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{port}/test");

        // max_retries=1 means: attempt 0 (429 → retry), attempt 1 (429 → fail)
        let result = send_with_retry("test", 1, TEST_BUDGET, None, None, || {
            let req = client.get(&url).build().unwrap();
            let c = client.clone();
            async move { c.execute(req).await }
        })
        .await;

        assert_matches!(
            result,
            Err(LlmError::RateLimited),
            "expected RateLimited, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn send_with_retry_exhausts_retries_returns_unavailable() {
        // All responses are 503 with Retry-After: 0 to not slow down the test
        let unavailable_response =
            "HTTP/1.1 503 Service Unavailable\r\nRetry-After: 0\r\nContent-Length: 0\r\n\r\n";
        let (port, _handle) =
            spawn_mock_server(vec![unavailable_response, unavailable_response]).await;

        let client = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{port}/test");

        // max_retries=1 means: attempt 0 (503 → retry), attempt 1 (503 → fail)
        let result = send_with_retry("test", 1, TEST_BUDGET, None, None, || {
            let req = client.get(&url).build().unwrap();
            let c = client.clone();
            async move { c.execute(req).await }
        })
        .await;

        assert_matches!(
            result,
            Err(LlmError::Unavailable),
            "expected Unavailable, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn send_with_retry_mixed_429_then_503_returns_unavailable() {
        // attempt 0: 429 (retry), attempt 1: 503 (retry), attempt 2: 503 (exhausted).
        // The LAST status seen (503), not the first (429), must decide the error variant.
        let rate_limit_response =
            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: 0\r\n\r\n";
        let unavailable_response =
            "HTTP/1.1 503 Service Unavailable\r\nRetry-After: 0\r\nContent-Length: 0\r\n\r\n";
        let (port, _handle) = spawn_mock_server(vec![
            rate_limit_response,
            unavailable_response,
            unavailable_response,
        ])
        .await;

        let client = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{port}/test");

        let result = send_with_retry("test", 2, TEST_BUDGET, None, None, || {
            let req = client.get(&url).build().unwrap();
            let c = client.clone();
            async move { c.execute(req).await }
        })
        .await;

        assert_matches!(
            result,
            Err(LlmError::Unavailable),
            "last status (503) must win over the earlier 429, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn send_with_retry_mixed_503_then_429_returns_rate_limited() {
        // attempt 0: 503 (retry), attempt 1: 429 (retry), attempt 2: 429 (exhausted).
        // The LAST status seen (429), not the first (503), must decide the error variant.
        let rate_limit_response =
            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: 0\r\n\r\n";
        let unavailable_response =
            "HTTP/1.1 503 Service Unavailable\r\nRetry-After: 0\r\nContent-Length: 0\r\n\r\n";
        let (port, _handle) = spawn_mock_server(vec![
            unavailable_response,
            rate_limit_response,
            rate_limit_response,
        ])
        .await;

        let client = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{port}/test");

        let result = send_with_retry("test", 2, TEST_BUDGET, None, None, || {
            let req = client.get(&url).build().unwrap();
            let c = client.clone();
            async move { c.execute(req).await }
        })
        .await;

        assert_matches!(
            result,
            Err(LlmError::RateLimited),
            "last status (429) must win over the earlier 503, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn send_with_retry_succeeds_after_one_429() {
        let rate_limit_response =
            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: 0\r\n\r\n";
        let ok_response = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";

        let (port, _handle) = spawn_mock_server(vec![rate_limit_response, ok_response]).await;

        let client = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{port}/test");

        let result = send_with_retry("test", 2, TEST_BUDGET, None, None, || {
            let req = client.get(&url).build().unwrap();
            let c = client.clone();
            async move { c.execute(req).await }
        })
        .await;

        assert!(
            result.is_ok(),
            "expected Ok after one retry, got: {result:?}"
        );
        assert_eq!(result.unwrap().status(), 200);
    }

    /// D-S2 (issue #6549): a retried call's `ttft_ms` must reflect only the successful
    /// attempt's send time, never the earlier failed attempt plus the backoff sleep between
    /// them. Uses a 1-second `Retry-After` so a caller-side (outside-the-loop) measurement
    /// would be forced to at least ~1000ms; the fix must stay far below that.
    ///
    /// #6737: NOT converted to `start_paused` — `send_start` in `send_with_retry` (this file,
    /// above) is `std::time::Instant`, which does not track the paused virtual clock. Under a
    /// paused clock the 1s backoff costs ~0 real time regardless of whether ttft is measured
    /// inside or outside the retry loop, so a reintroduction of the #6549 bug would still read
    /// `ttft < 500` and this assertion would pass either way — vacuous. Left on real time.
    #[tokio::test]
    async fn send_with_retry_ttft_reflects_final_attempt_not_backoff_delay() {
        let rate_limit_response =
            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Length: 0\r\n\r\n";
        let ok_response = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";

        let (port, _handle) = spawn_mock_server(vec![rate_limit_response, ok_response]).await;

        let client = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{port}/test");
        let usage = UsageTracker::default();

        let result = send_with_retry("test", 1, TEST_BUDGET, None, Some(&usage), || {
            let req = client.get(&url).build().unwrap();
            let c = client.clone();
            async move { c.execute(req).await }
        })
        .await;

        assert!(
            result.is_ok(),
            "expected Ok after one retry, got: {result:?}"
        );
        let ttft = usage
            .last_ttft_ms()
            .expect("send_with_retry must record a ttft sample when usage is Some");
        assert!(
            ttft < 500,
            "ttft_ms={ttft} must reflect only the final attempt's send time, not the \
             1000ms Retry-After backoff sleep between attempts"
        );
    }

    /// D-S2: every attempt overwrites the tracker, so a call that fails on attempt 0 and
    /// succeeds on attempt 1 must still leave a `Some` value (never lost, never stale-`None`).
    #[tokio::test]
    async fn send_with_retry_records_ttft_on_first_attempt_success_too() {
        let ok_response = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
        let (port, _handle) = spawn_mock_server(vec![ok_response]).await;

        let client = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{port}/test");
        let usage = UsageTracker::default();

        assert!(usage.last_ttft_ms().is_none());
        let result = send_with_retry("test", 3, TEST_BUDGET, None, Some(&usage), || {
            let req = client.get(&url).build().unwrap();
            let c = client.clone();
            async move { c.execute(req).await }
        })
        .await;

        assert!(result.is_ok());
        assert!(usage.last_ttft_ms().is_some());
    }

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (k, v) in pairs {
            map.insert(
                reqwest::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                v.parse().unwrap(),
            );
        }
        map
    }

    #[test]
    fn classify_retries_documented_statuses_only() {
        for code in [408, 409, 429, 500, 502, 503, 599] {
            let status = StatusCode::from_u16(code).unwrap();
            assert_matches!(
                RetryPolicy::classify(status, &HeaderMap::new(), 0, 0.0),
                RetryDecision::Retry { .. },
                "{code}"
            );
        }
        for code in [200, 400, 401, 404, 422] {
            let status = StatusCode::from_u16(code).unwrap();
            assert_eq!(
                RetryPolicy::classify(status, &HeaderMap::new(), 0, 0.0),
                RetryDecision::Stop,
                "{code}"
            );
        }
    }

    #[test]
    fn success_is_never_retried_even_with_x_should_retry() {
        let yes = headers(&[("x-should-retry", "true")]);
        for code in [200, 201, 204] {
            let status = StatusCode::from_u16(code).unwrap();
            assert_eq!(
                RetryPolicy::classify(status, &yes, 0, 0.0),
                RetryDecision::Stop,
                "{code}"
            );
        }
    }

    #[test]
    fn classify_x_should_retry_overrides_status() {
        let yes = headers(&[("x-should-retry", "true")]);
        let no = headers(&[("x-should-retry", "false")]);
        assert_matches!(
            RetryPolicy::classify(StatusCode::BAD_REQUEST, &yes, 0, 0.0),
            RetryDecision::Retry { .. }
        );
        assert_eq!(
            RetryPolicy::classify(StatusCode::SERVICE_UNAVAILABLE, &no, 0, 0.0),
            RetryDecision::Stop
        );
    }

    #[test]
    fn classify_prefers_retry_after_ms_then_seconds() {
        let both = headers(&[("retry-after-ms", "1500"), ("retry-after", "9")]);
        assert_eq!(
            RetryPolicy::classify(StatusCode::TOO_MANY_REQUESTS, &both, 0, 0.0),
            RetryDecision::Retry {
                delay: Duration::from_millis(1500)
            }
        );
        let secs = headers(&[("retry-after", "7")]);
        assert_eq!(
            RetryPolicy::classify(StatusCode::TOO_MANY_REQUESTS, &secs, 0, 0.0),
            RetryDecision::Retry {
                delay: Duration::from_secs(7)
            }
        );
    }

    #[test]
    fn classify_caps_server_delay_at_sixty_seconds() {
        for h in [
            headers(&[("retry-after", "86400")]),
            headers(&[("retry-after-ms", "99999999")]),
        ] {
            assert_eq!(
                RetryPolicy::classify(StatusCode::TOO_MANY_REQUESTS, &h, 0, 0.0),
                RetryDecision::Retry {
                    delay: MAX_RETRY_DELAY
                }
            );
        }
    }

    #[test]
    fn classify_reads_http_date_retry_after() {
        let future = httpdate::fmt_http_date(SystemTime::now() + Duration::from_secs(3600));
        let past = httpdate::fmt_http_date(SystemTime::now() - Duration::from_secs(3600));
        assert_eq!(
            RetryPolicy::classify(
                StatusCode::SERVICE_UNAVAILABLE,
                &headers(&[("retry-after", &future)]),
                0,
                0.0
            ),
            RetryDecision::Retry {
                delay: MAX_RETRY_DELAY
            }
        );
        assert_eq!(
            RetryPolicy::classify(
                StatusCode::SERVICE_UNAVAILABLE,
                &headers(&[("retry-after", &past)]),
                0,
                0.0
            ),
            RetryDecision::Retry {
                delay: Duration::ZERO
            }
        );
    }

    #[test]
    fn classify_unparsable_headers_fall_back_to_backoff() {
        let h = headers(&[("retry-after", "soon"), ("retry-after-ms", "x")]);
        assert_eq!(
            RetryPolicy::classify(StatusCode::TOO_MANY_REQUESTS, &h, 0, 0.0),
            RetryDecision::Retry {
                delay: BASE_BACKOFF
            }
        );
    }

    #[test]
    fn backoff_stays_in_jitter_band_and_is_capped() {
        for attempt in [0u32, 1, 2, 3, 4, 10, 31, 32, 63, u32::MAX] {
            let full = RetryPolicy::backoff(attempt, 0.0);
            let low = RetryPolicy::backoff(attempt, 1.0);
            assert!(full <= MAX_BACKOFF, "attempt {attempt}");
            assert!(
                low + Duration::from_micros(1) >= full.mul_f64(0.75),
                "attempt {attempt}"
            );
            assert!(low <= full);
        }
        assert_eq!(RetryPolicy::backoff(0, 0.0), BASE_BACKOFF);
        assert_eq!(RetryPolicy::backoff(2, 0.0), Duration::from_secs(2));
        assert_eq!(RetryPolicy::backoff(10, 0.0), MAX_BACKOFF);
    }

    #[tokio::test]
    async fn retry_is_skipped_when_the_delay_does_not_fit_the_budget() {
        let rate_limited =
            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 30\r\nContent-Length: 0\r\n\r\n";
        let (port, _handle) = spawn_mock_server(vec![rate_limited, rate_limited]).await;
        let client = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{port}/test");
        let calls = std::sync::atomic::AtomicU32::new(0);

        let started = Instant::now();
        let result = send_with_retry("test", 3, Duration::from_secs(5), None, None, || {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            client.get(&url).send()
        })
        .await;

        assert_matches!(result, Err(LlmError::RateLimited));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn an_attempt_longer_than_the_budget_times_out_and_is_not_resent() {
        let calls = std::sync::atomic::AtomicU32::new(0);
        let result = send_with_retry("test", 3, Duration::from_millis(50), None, None, || {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::future::pending::<Result<reqwest::Response, reqwest::Error>>()
        })
        .await;

        assert_matches!(result, Err(LlmError::Timeout));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn connect_failures_are_not_retried() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let client = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{port}/test");
        let calls = std::sync::atomic::AtomicU32::new(0);

        let result = send_with_retry("test", 3, TEST_BUDGET, None, None, || {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            client.get(&url).send()
        })
        .await;

        assert_matches!(result, Err(LlmError::Http(_)));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_500_is_retried_then_succeeds() {
        let server_error =
            "HTTP/1.1 500 Internal Server Error\r\nRetry-After: 0\r\nContent-Length: 0\r\n\r\n";
        let ok = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
        let (port, _handle) = spawn_mock_server(vec![server_error, ok]).await;
        let client = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{port}/test");

        let result = send_with_retry("test", 2, TEST_BUDGET, None, None, || {
            client.get(&url).send()
        })
        .await
        .unwrap();
        assert_eq!(result.status(), 200);
    }
}
