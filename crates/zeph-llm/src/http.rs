// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Shared HTTP client construction for consistent timeout and TLS configuration.

use std::time::Duration;

use zeph_common::http::{BodyLimit, BodyReadError, EnvProxyOnly as _, read_capped};

use crate::error::{LlmError, body_is_context_length_error};

/// Maximum accepted size of one provider response body.
///
/// Provider endpoints can be third-party (`compatible`, `cocoon`, `gonka`); the cap bounds memory
/// regardless of what the peer streams inside the request timeout.
pub(crate) const LLM_BODY_LIMIT: BodyLimit = BodyLimit::from_const(32 * 1024 * 1024);

/// Read a response body as text, failing once it exceeds [`LLM_BODY_LIMIT`].
///
/// Invalid UTF-8 is replaced lossily, matching `reqwest::Response::text`.
pub(crate) async fn read_body(response: reqwest::Response) -> Result<String, LlmError> {
    let bytes = read_capped(response, LLM_BODY_LIMIT)
        .await
        .map_err(|e| match e {
            BodyReadError::TooLarge { limit } => LlmError::ResponseTooLarge { limit },
            BodyReadError::Transport(e) => LlmError::Http(e),
        })?;
    Ok(String::from_utf8(bytes).unwrap_or_else(std::string::FromUtf8Error::into_utf8_lossy))
}

/// Read a response body through [`read_body`] and decode it as JSON.
///
/// Replaces `reqwest::Response::json`, which buffers the whole body without a size cap.
pub(crate) async fn read_json<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
) -> Result<T, LlmError> {
    let text = read_body(response).await?;
    serde_json::from_str(&text).map_err(LlmError::Json)
}

/// Map a non-2xx speech-to-text response to [`LlmError::TranscriptionFailed`].
///
/// The body is read through the capped reader, scrubbed of secret shapes, stripped of control
/// characters and cut on a character boundary at 500 characters. A body over the cap yields
/// [`LlmError::ResponseTooLarge`] instead.
pub(crate) async fn transcription_failure(response: reqwest::Response) -> LlmError {
    let status = response.status();
    match read_body(response).await {
        Ok(body) => LlmError::TranscriptionFailed(format!(
            "{status}: {}",
            crate::error::sanitize_provider_text(&body, 500)
        )),
        Err(e) => e,
    }
}

/// An HTTP client together with the time budget of one provider call.
///
/// The budget is the client's request timeout. `send_with_retry` spends it across
/// all attempts of one call, so retries can never multiply the configured timeout. Derefs to the
/// inner [`reqwest::Client`] for building requests.
///
/// # Examples
///
/// ```
/// use std::time::Duration;
/// use zeph_llm::http::LlmHttp;
///
/// let http = LlmHttp::new(reqwest::Client::new(), Duration::from_secs(30));
/// assert_eq!(http.request_timeout(), Duration::from_secs(30));
/// ```
#[derive(Debug, Clone)]
pub struct LlmHttp {
    client: reqwest::Client,
    request_timeout: Duration,
}

impl LlmHttp {
    /// Pair a client with the request timeout it was built with.
    #[must_use]
    pub fn new(client: reqwest::Client, request_timeout: Duration) -> Self {
        Self {
            client,
            request_timeout,
        }
    }

    /// Time budget of one provider call, retries included.
    #[must_use]
    pub fn request_timeout(&self) -> Duration {
        self.request_timeout
    }

    /// Replace this client with a non-redirecting one that has the same request timeout.
    pub(crate) fn into_no_redirect(self) -> NoRedirectClient {
        no_redirect_llm_client(self.request_timeout.as_secs())
    }
}

impl std::ops::Deref for LlmHttp {
    type Target = reqwest::Client;

    fn deref(&self) -> &reqwest::Client {
        &self.client
    }
}

/// The client configuration both constructors share; they differ only in the redirect policy.
#[expect(
    clippy::expect_used,
    reason = "the builder takes only a timeout and a redirect policy, so it fails only when TLS cannot initialize at all"
)]
fn build_client(request_timeout: Duration, redirect: reqwest::redirect::Policy) -> reqwest::Client {
    reqwest::Client::builder()
        .env_proxies_only()
        .connect_timeout(Duration::from_secs(30))
        .timeout(request_timeout)
        .user_agent(concat!("zeph/", env!("CARGO_PKG_VERSION")))
        .redirect(redirect)
        .build()
        .expect("LLM HTTP client construction must not fail")
}

/// Create an HTTP client for LLM inference providers.
///
/// Connect timeout is fixed at 30s. `request_timeout_secs` is a hard backstop
/// for the full HTTP round-trip and the budget of one call across retries; it should be set larger
/// than the agent-level `TimeoutConfig.llm_seconds` so the tokio-layer fires first in normal
/// operation and this only catches runaway requests.
///
/// # Panics
///
/// Panics if the underlying TLS configuration cannot be initialized, which
/// should never happen in a correctly compiled binary.
#[must_use]
pub fn llm_client(request_timeout_secs: u64) -> LlmHttp {
    let request_timeout = Duration::from_secs(request_timeout_secs);
    let client = build_client(request_timeout, reqwest::redirect::Policy::limited(10));
    LlmHttp::new(client, request_timeout)
}

/// An HTTP client that never follows redirects, for providers that authenticate with a custom
/// header.
///
/// reqwest drops only the standard credential headers on a cross-host redirect, so a following
/// client would forward `x-api-key` (Claude) or `x-goog-api-key` (Gemini) to another host. The
/// Anthropic SDK follows redirects itself and drops the key; Gemini, Cocoon and Gonka report a
/// `3xx` as an API error. Only [`no_redirect_llm_client`] builds one.
#[derive(Debug, Clone)]
pub struct NoRedirectClient {
    client: reqwest::Client,
    request_timeout: Duration,
}

impl NoRedirectClient {
    /// The wrapped client, for building requests or handing to the SDK.
    pub(crate) fn client(&self) -> &reqwest::Client {
        &self.client
    }

    /// Time budget of one provider call, retries included.
    #[must_use]
    pub fn request_timeout(&self) -> Duration {
        self.request_timeout
    }
}

/// Create a non-redirecting HTTP client; see [`llm_client`] for the timeout.
///
/// # Examples
///
/// ```
/// let client = zeph_llm::http::no_redirect_llm_client(60);
/// assert_eq!(client.request_timeout().as_secs(), 60);
/// ```
///
/// # Panics
///
/// Panics if the underlying TLS configuration cannot be initialized.
#[must_use]
pub fn no_redirect_llm_client(request_timeout_secs: u64) -> NoRedirectClient {
    let request_timeout = Duration::from_secs(request_timeout_secs);
    NoRedirectClient {
        client: build_client(request_timeout, reqwest::redirect::Policy::none()),
        request_timeout,
    }
}

/// Read the response body text and check the HTTP status code in one step.
///
/// Returns the body text on success. On non-2xx responses, logs the error at
/// `error` level and returns the appropriate [`LlmError`] via [`map_error_response`].
///
/// Use this for call sites where the only error action is returning
/// `map_error_response(status, text, provider)` — i.e. no retry logic or
/// custom error variant selection based on the status.
pub(crate) async fn check_response(
    response: reqwest::Response,
    provider: &str,
) -> Result<String, LlmError> {
    let status = response.status();
    let text = read_body(response).await?;
    if !status.is_success() {
        log_api_error_body(provider, status, &text);
        return Err(map_error_response(status, &text, provider));
    }
    Ok(text)
}

/// Redact an API error body for logging with the same sanitizer as the user-visible error text,
/// so secrets echoed over several lines do not survive in the log.
fn redact_error_body_for_log(body: &str) -> String {
    zeph_common::secret_redact::sanitize_upstream_text(body, usize::MAX)
}

/// Log a raw API error body at `debug` level with secret shapes scrubbed.
///
/// The user-visible cause travels in [`LlmError::ApiError`]; the raw body is diagnostic only, so
/// it must not add an ERROR line per layer.
pub(crate) fn log_api_error_body(provider: &str, status: reqwest::StatusCode, body: &str) {
    log_api_error_body_with(provider, status, body, redact_error_body_for_log);
}

/// The `tracing` macro evaluates field expressions only when the `debug` callsite is enabled, so
/// `redact` costs nothing while debug logging is off.
fn log_api_error_body_with(
    provider: &str,
    status: reqwest::StatusCode,
    body: &str,
    redact: impl FnOnce(&str) -> String,
) {
    tracing::debug!(%provider, %status, body = %redact(body), "API error response");
}

/// Log the scrubbed `body` at debug level and map the non-2xx `status` through
/// [`map_error_response`].
///
/// The full capped body is classified and sanitized by [`LlmError::api_error`]; callers must not
/// pre-truncate it, or a secret straddling the cut escapes the redaction pattern.
pub(crate) fn api_failure(provider: &str, status: reqwest::StatusCode, body: &str) -> LlmError {
    log_api_error_body(provider, status, body);
    map_error_response(status, body, provider)
}

/// Extract the HTTP status code and response body text together.
///
/// Use when the caller needs to inspect both `status` and `text` before
/// deciding the error path — for example, retry logic, `InvalidInput`
/// variants based on status code, or custom error messages.
pub(crate) async fn read_response_body(
    response: reqwest::Response,
) -> Result<(reqwest::StatusCode, String), LlmError> {
    let status = response.status();
    let text = read_body(response).await?;
    Ok((status, text))
}

/// Map an HTTP 400 body to the matching [`LlmError`], logging the scrubbed body at debug level.
///
/// Context-length bodies become [`LlmError::ContextLengthExceeded`]; everything else becomes a
/// sanitized [`LlmError::InvalidInput`].
pub(crate) fn map_bad_request(provider: &str, body: &str) -> LlmError {
    log_api_error_body(provider, reqwest::StatusCode::BAD_REQUEST, body);
    if body_is_context_length_error(body) {
        LlmError::ContextLengthExceeded
    } else {
        LlmError::invalid_input_from_body(provider, body)
    }
}

/// Maps a non-2xx HTTP status and response body to the appropriate [`LlmError`].
///
/// Returns [`LlmError::ContextLengthExceeded`] when `status` is `400 Bad Request`
/// and `body` matches known context-length-exceeded error patterns.
///
/// Returns [`LlmError::ApiError`] for all other non-2xx responses. This covers
/// authentication errors, server errors, and unexpected 4xx codes that are not
/// context-length failures.
///
/// Only call this function after confirming the response is not a 2xx success.
pub(crate) fn map_error_response(
    status: reqwest::StatusCode,
    body: &str,
    provider: &str,
) -> LlmError {
    if status == reqwest::StatusCode::BAD_REQUEST && body_is_context_length_error(body) {
        LlmError::ContextLengthExceeded
    } else {
        LlmError::api_error(provider, status.as_u16(), body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::assert_matches;

    #[test]
    fn error_body_log_redacts_secret_split_across_lines() {
        let body =
            "bad creds aws_secret_access_key = wJalrXUtnFEMI/K7MDENG\n/bPxRfiCYEXAMPLEKEY12 end";
        let out = redact_error_body_for_log(body);
        assert!(!out.contains("wJalrXUtnFEMI"), "{out}");
        assert!(!out.contains("bPxRfiCYEXAMPLEKEY12"), "{out}");
    }

    #[test]
    fn error_body_redaction_runs_only_when_debug_is_enabled() {
        use std::cell::Cell;
        let calls = Cell::new(0_u32);
        let redact = |body: &str| {
            calls.set(calls.get() + 1);
            body.to_uppercase()
        };

        let info_only = tracing_subscriber::fmt()
            .with_writer(std::io::sink)
            .with_max_level(tracing::Level::INFO)
            .finish();
        tracing::subscriber::with_default(info_only, || {
            log_api_error_body_with("p", reqwest::StatusCode::BAD_REQUEST, "quiet", redact);
        });
        assert_eq!(calls.get(), 0);

        let capture = crate::testing::LogCapture::start();
        log_api_error_body_with("p", reqwest::StatusCode::BAD_REQUEST, "loud", redact);
        assert_eq!(calls.get(), 1);
        assert!(
            capture.contents().contains("LOUD"),
            "{}",
            capture.contents()
        );
    }

    #[tokio::test]
    async fn read_body_rejects_body_over_limit() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200).set_body_bytes(vec![b'a'; LLM_BODY_LIMIT.get() + 1]),
            )
            .mount(&server)
            .await;
        let response = reqwest::get(server.uri()).await.unwrap();
        assert_matches!(
            read_body(response).await,
            Err(LlmError::ResponseTooLarge { limit }) if limit == LLM_BODY_LIMIT.get()
        );
    }

    #[tokio::test]
    async fn read_body_returns_text_under_limit() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string("hello"))
            .mount(&server)
            .await;
        let response = reqwest::get(server.uri()).await.unwrap();
        assert_eq!(read_body(response).await.unwrap(), "hello");
    }

    #[test]
    fn map_bad_request_sanitizes_body() {
        let body = format!(
            "key sk-abcdef0123456789abcdef0123456789abcdef \x1b[31m{}",
            "x".repeat(5000)
        );
        let LlmError::InvalidInput { message, .. } = map_bad_request("p", &body) else {
            panic!("expected InvalidInput");
        };
        assert!(!message.contains("sk-abcdef"));
        assert!(!message.chars().any(char::is_control));
        assert!(message.chars().count() <= crate::error::ApiErrorDetail::MAX_MESSAGE_CHARS);
    }

    #[test]
    fn map_bad_request_keeps_context_length_classification() {
        assert_matches!(
            map_bad_request("p", "maximum context length exceeded"),
            LlmError::ContextLengthExceeded
        );
    }

    #[test]
    fn bad_request_with_context_length_body_returns_exceeded() {
        let err = map_error_response(
            reqwest::StatusCode::BAD_REQUEST,
            "context length exceeded",
            "p",
        );
        assert_matches!(err, LlmError::ContextLengthExceeded);
    }

    #[test]
    fn bad_request_without_context_body_returns_api_error() {
        let err = map_error_response(
            reqwest::StatusCode::BAD_REQUEST,
            "invalid parameter",
            "myprovider",
        );
        assert_matches!(
            err,
            LlmError::ApiError { ref provider, status: 400, .. } if provider == "myprovider"
        );
    }

    #[test]
    fn server_error_returns_api_error() {
        let err = map_error_response(reqwest::StatusCode::INTERNAL_SERVER_ERROR, "", "svc");
        assert_matches!(
            err,
            LlmError::ApiError { ref provider, status: 500, .. } if provider == "svc"
        );
    }

    #[test]
    fn unauthorized_returns_api_error() {
        let err = map_error_response(reqwest::StatusCode::UNAUTHORIZED, "", "claude");
        assert_matches!(
            err,
            LlmError::ApiError { ref provider, status: 401, .. } if provider == "claude"
        );
    }

    #[test]
    fn too_many_requests_returns_api_error() {
        let err = map_error_response(reqwest::StatusCode::TOO_MANY_REQUESTS, "", "openai");
        assert_matches!(
            err,
            LlmError::ApiError { ref provider, status: 429, .. } if provider == "openai"
        );
    }
}
