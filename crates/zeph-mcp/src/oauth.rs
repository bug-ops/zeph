// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! OAuth 2.1 callback listener used by `McpTransport::OAuth` connections.
//!
//! [`await_oauth_callback`] binds a TCP listener before the browser-based authorization
//! flow starts (so the callback port is known when registering the redirect URI), then
//! waits for the browser to redirect back with `?code=...&state=...` query params.
//!
//! [`OAuthIdentity`] is the client identity Zeph presents to the authorization server:
//! dynamic registration, a pre-registered client, or a client ID metadata document.

use std::sync::Arc;
use std::time::Duration;

use rmcp::transport::auth::{
    AuthorizationManager, AuthorizationMetadata, AuthorizationRequest, OAuthClientConfig,
    OAuthHttpClient, OAuthHttpClientError, OAuthHttpClientFuture, OAuthHttpRedirectPolicy,
    OAuthHttpRequest,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use url::Url;

use zeph_common::http::{BodyLimit, BodyReadError, EnvProxyOnly as _, read_capped};
use zeph_common::net::{is_loopback_host, resolve_and_validate};
use zeph_common::sanitize::strip_control_chars;
use zeph_common::secret::Secret;
use zeph_common::secret_redact::sanitize_upstream_text;
use zeph_common::text::truncate_to_chars;
use zeph_config::{
    ClientMetadataUrl, McpOAuthClient, OAuthClientId, OAuthIssuer, PreRegisteredAuth,
};

use crate::error::McpError;

/// Authentication state of a pre-registered OAuth client.
#[derive(Debug, Clone)]
pub enum OAuthClientAuth {
    /// Public client without a secret.
    Public {
        /// Authorization server the client is registered with, verified when set.
        issuer: Option<OAuthIssuer>,
    },
    /// Confidential client.
    Confidential {
        /// The client secret.
        secret: Arc<Secret>,
        /// The only authorization server the secret is sent to.
        issuer: OAuthIssuer,
    },
    /// The configured vault key does not exist, so the server must not be connected.
    MissingVaultKey(String),
}

/// Client identity of one OAuth MCP server, with the secret already resolved from the vault.
///
/// # Examples
///
/// ```
/// use zeph_mcp::{OAuthClientAuth, OAuthIdentity};
/// use zeph_config::{McpOAuthClient, OAuthClientId, OAuthIssuer, PreRegisteredAuth};
///
/// let client = McpOAuthClient::PreRegistered {
///     client_id: OAuthClientId::parse("zeph")?,
///     auth: PreRegisteredAuth::Confidential {
///         client_secret_key: "ZEPH_MCP_CLIENT_SECRET_EXAMPLE".into(),
///         issuer: OAuthIssuer::parse("https://auth.example.com")?,
///     },
/// };
/// let identity = OAuthIdentity::resolve(&client, |_| None);
/// assert!(matches!(
///     identity,
///     OAuthIdentity::PreRegistered { auth: OAuthClientAuth::MissingVaultKey(_), .. }
/// ));
/// # Ok::<_, zeph_config::OAuthIdentityError>(())
/// ```
#[derive(Debug, Clone, Default)]
pub enum OAuthIdentity {
    /// Dynamic Client Registration.
    #[default]
    Dynamic,
    /// A client registered out of band.
    PreRegistered {
        /// Identifier issued by the authorization server.
        client_id: OAuthClientId,
        /// How the client authenticates and which server it belongs to.
        auth: OAuthClientAuth,
    },
    /// Client ID Metadata Document.
    MetadataDocument {
        /// URL used as the client identifier.
        url: ClientMetadataUrl,
    },
}

impl OAuthIdentity {
    /// Build the runtime identity from config, reading the client secret through `lookup`.
    pub fn resolve(client: &McpOAuthClient, lookup: impl FnOnce(&str) -> Option<Secret>) -> Self {
        match client {
            McpOAuthClient::Dynamic => Self::Dynamic,
            McpOAuthClient::PreRegistered { client_id, auth } => Self::PreRegistered {
                client_id: client_id.clone(),
                auth: match auth {
                    PreRegisteredAuth::Public { issuer } => OAuthClientAuth::Public {
                        issuer: issuer.clone(),
                    },
                    PreRegisteredAuth::Confidential {
                        client_secret_key,
                        issuer,
                    } => lookup(client_secret_key).map_or_else(
                        || OAuthClientAuth::MissingVaultKey(client_secret_key.clone()),
                        |secret| OAuthClientAuth::Confidential {
                            secret: Arc::new(secret),
                            issuer: issuer.clone(),
                        },
                    ),
                },
            },
            McpOAuthClient::MetadataDocument { url } => Self::MetadataDocument { url: url.clone() },
        }
    }

    /// The client id tokens must have been issued to; `None` when registration decides it.
    pub(crate) fn client_id(&self) -> Option<&str> {
        match self {
            Self::Dynamic => None,
            Self::PreRegistered { client_id, .. } => Some(client_id.as_str()),
            Self::MetadataDocument { url } => Some(url.as_str()),
        }
    }

    /// The only authorization server this identity may be used with; `None` leaves the
    /// choice to the MCP server.
    fn pinned_issuer(&self) -> Option<&OAuthIssuer> {
        match self {
            Self::PreRegistered { auth, .. } => match auth {
                OAuthClientAuth::Public { issuer } => issuer.as_ref(),
                OAuthClientAuth::Confidential { issuer, .. } => Some(issuer),
                OAuthClientAuth::MissingVaultKey(_) => None,
            },
            Self::Dynamic | Self::MetadataDocument { .. } => None,
        }
    }

    /// Make a failure message safe to log and display; it may echo a server response.
    ///
    /// Control and invisible characters go first, so a secret split by them is still found, then
    /// the client secret, then known secret shapes.
    pub(crate) fn safe_reason(&self, raw: &str) -> String {
        let strip = |text: &str| strip_control_chars(&text.replace(['\u{2028}', '\u{2029}'], ""));
        let mut text = strip(raw);
        if let Self::PreRegistered {
            auth: OAuthClientAuth::Confidential { secret, .. },
            ..
        } = self
        {
            let secret = Secret::new(strip(secret.expose()));
            if !secret.expose().is_empty() {
                text = text.replace(secret.expose(), "[REDACTED]");
            }
        }
        sanitize_upstream_text(&text, usize::MAX)
    }

    /// Fail before the server is contacted when the configured secret is unavailable.
    pub(crate) fn require_secret(&self, server_id: &str) -> Result<(), McpError> {
        match self {
            Self::PreRegistered {
                auth: OAuthClientAuth::MissingVaultKey(key),
                ..
            } => Err(McpError::OAuthClientSecretMissing {
                server_id: server_id.to_owned(),
                key: key.clone(),
            }),
            _ => Ok(()),
        }
    }

    /// Check that the authorization server supports the way this identity is established.
    pub(crate) fn check_server_support(
        &self,
        server_id: &str,
        metadata: &AuthorizationMetadata,
    ) -> Result<(), McpError> {
        match self {
            Self::Dynamic if metadata.registration_endpoint.is_none() => {
                Err(McpError::OAuthRegistrationUnavailable {
                    server_id: server_id.to_owned(),
                })
            }
            Self::MetadataDocument { .. }
                if !metadata
                    .additional_fields
                    .get("client_id_metadata_document_supported")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false) =>
            {
                Err(McpError::OAuthCimdUnsupported {
                    server_id: server_id.to_owned(),
                })
            }
            _ => Ok(()),
        }
    }

    /// Add this identity to an authorization request.
    pub(crate) fn apply(&self, request: AuthorizationRequest) -> AuthorizationRequest {
        match self {
            Self::Dynamic => request,
            Self::PreRegistered { client_id, auth } => {
                let request = request.with_preregistered_client(client_id.as_str());
                match auth {
                    OAuthClientAuth::Confidential { secret, .. } => {
                        request.with_client_secret(secret.expose())
                    }
                    OAuthClientAuth::Public { .. } | OAuthClientAuth::MissingVaultKey(_) => request,
                }
            }
            Self::MetadataDocument { url } => request.with_client_metadata_url(url.as_str()),
        }
    }

    /// Client configuration a cached session needs on top of the stored client id.
    ///
    /// Stored credentials carry no secret, so only a confidential client needs one.
    pub(crate) fn confidential_client(&self, redirect_uri: &str) -> Option<OAuthClientConfig> {
        let (client_id, secret) = self.client_id().zip(self.confidential_secret())?;
        Some(OAuthClientConfig::new(client_id, redirect_uri).with_client_secret(secret.expose()))
    }

    fn confidential_secret(&self) -> Option<&Secret> {
        match self {
            Self::PreRegistered {
                auth: OAuthClientAuth::Confidential { secret, .. },
                ..
            } => Some(secret),
            _ => None,
        }
    }
}

/// Resolve the authorization server metadata a session with `identity` must use.
///
/// Discovery starts at the MCP server, which thereby chooses the authorization server. With a
/// pinned issuer that choice is only checked, and the endpoints are read again from the issuer
/// itself: metadata supplied by the MCP server can name any issuer next to its own endpoints.
///
/// # Errors
///
/// Returns `McpError::OAuthIssuerMismatch` when either document names another issuer,
/// `McpError::OAuthInsecureTokenEndpoint` when a client secret would travel unencrypted, and
/// `McpError::OAuthError` when discovery fails.
pub(crate) async fn resolve_session_metadata(
    server_id: &str,
    trusted: bool,
    identity: &OAuthIdentity,
    manager: &AuthorizationManager,
) -> Result<AuthorizationMetadata, McpError> {
    let discovered = discover_metadata(server_id, manager).await?;
    let Some(pinned) = identity.pinned_issuer() else {
        return Ok(discovered);
    };
    require_issuer(server_id, pinned, &discovered)?;

    let issuer = AuthorizationManager::new_with_oauth_http_client(
        pinned.as_str(),
        pinning_oauth_http_client(server_id, trusted),
    )
    .await
    .map_err(|e| McpError::OAuthError {
        server_id: server_id.to_owned(),
        message: e.to_string(),
    })?;
    let metadata = discover_metadata(server_id, &issuer).await?;
    require_issuer(server_id, pinned, &metadata)?;

    if identity.confidential_secret().is_some()
        && !may_receive_secret(&metadata.token_endpoint, trusted)
    {
        return Err(McpError::OAuthInsecureTokenEndpoint {
            server_id: server_id.to_owned(),
            endpoint: printable(&metadata.token_endpoint),
        });
    }
    Ok(metadata)
}

async fn discover_metadata(
    server_id: &str,
    manager: &AuthorizationManager,
) -> Result<AuthorizationMetadata, McpError> {
    manager
        .resolve_metadata()
        .await
        .map(|resolution| resolution.metadata)
        .map_err(|e| McpError::OAuthError {
            server_id: server_id.to_owned(),
            message: format!("metadata discovery failed: {e}"),
        })
}

fn require_issuer(
    server_id: &str,
    pinned: &OAuthIssuer,
    metadata: &AuthorizationMetadata,
) -> Result<(), McpError> {
    match metadata.issuer.as_deref() {
        Some(found) if found == pinned.as_str() => Ok(()),
        found => Err(McpError::OAuthIssuerMismatch {
            server_id: server_id.to_owned(),
            expected: pinned.as_str().to_owned(),
            found: found.map(printable),
        }),
    }
}

/// Whether a client secret may be sent to `endpoint`: over TLS, or over loopback for a
/// trusted server.
fn may_receive_secret(endpoint: &str, trusted: bool) -> bool {
    Url::parse(endpoint).is_ok_and(|url| match url.scheme() {
        "https" => true,
        "http" => trusted && url.host_str().is_some_and(is_loopback_host),
        _ => false,
    })
}

/// Bound a server-supplied value before it reaches an error message.
fn printable(value: &str) -> String {
    let visible: String = value.chars().filter(|c| !c.is_control()).collect();
    truncate_to_chars(&visible, 200)
}

/// Timeout applied to an OAuth HTTP request when rmcp does not specify one.
const DEFAULT_OAUTH_HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// Response body cap mirroring rmcp's internal `ReqwestOAuthHttpClient` limit (not
/// exported by rmcp, so re-declared here to match).
const MAX_OAUTH_HTTP_RESPONSE_BODY: BodyLimit = BodyLimit::from_const(1024 * 1024);

/// Maximum redirect hops [`PinningOAuthHttpClient::execute`] follows for a single
/// `OAuthHttpRedirectPolicy::Follow` request before giving up.
///
/// OAuth flows have no legitimate reason to redirect more than a handful of times;
/// this bounds the manual redirect loop against a malicious or misconfigured server
/// that redirects indefinitely.
const MAX_OAUTH_REDIRECT_HOPS: usize = 10;

/// [`OAuthHttpClient`] that validates and DNS-pins every outbound OAuth HTTP request
/// at the moment it is executed, rather than once up front.
///
/// `AuthorizationManager` may issue requests to hosts that differ from the MCP
/// server's own host — the discovered `token_endpoint`, `authorization_endpoint`,
/// `jwks_uri`, and `registration_endpoint` can legitimately live on a separate OAuth
/// issuer per SEP-985. A single `reqwest::Client` pinned via `resolve_to_addrs` to the
/// MCP server's host (as used for the MCP transport itself) cannot pin those other
/// hosts, so rmcp would fall back to its own independent, unpinned DNS resolution for
/// them — reopening the DNS-rebinding TOCTOU window that pinning closes for the MCP
/// transport. Implementing [`OAuthHttpClient`] lets every OAuth HTTP call — regardless
/// of which host it targets — be resolved, SSRF-validated, and pinned individually,
/// immediately before it is sent. See #6074.
///
/// The same reasoning applies to redirects: a `3xx` response to an
/// `OAuthHttpRedirectPolicy::Follow` request (dynamic client registration is rmcp's
/// only current caller) can point at yet another host. [`Self::build_client`] always
/// disables reqwest's own redirect-following, and [`Self::execute_with_policy`]
/// follows `Follow`-policy redirects manually, re-running the same validate-and-pin
/// step for each hop via [`Self::execute_single`], bounded by
/// [`MAX_OAUTH_REDIRECT_HOPS`]. See #6089.
pub(crate) struct PinningOAuthHttpClient {
    server_id: String,
    trusted: bool,
}

/// Headers that describe a request body — must not be forwarded once
/// [`PinningOAuthHttpClient::next_hop_request`] empties the body on a redirect
/// downgrade, or the next hop would advertise content that isn't there.
fn is_body_describing_header(name: &http::HeaderName) -> bool {
    *name == http::header::CONTENT_LENGTH
        || *name == http::header::CONTENT_TYPE
        || *name == http::header::CONTENT_ENCODING
}

/// Headers that must never be forwarded to a redirect target on a different origin —
/// matches reqwest's own `redirect::remove_sensitive_headers` set. A redirect target
/// passing SSRF validation only proves it isn't a private address; it says nothing
/// about who controls it, so credentials must not follow a cross-origin hop.
fn is_cross_origin_sensitive_header(name: &http::HeaderName) -> bool {
    *name == http::header::AUTHORIZATION
        || *name == http::header::COOKIE
        || *name == http::header::PROXY_AUTHORIZATION
        || *name == http::header::WWW_AUTHENTICATE
}

impl PinningOAuthHttpClient {
    /// Create a client that validates and pins every OAuth HTTP request by host,
    /// unless `trusted` is `true` — matching the bypass semantics already applied to
    /// the MCP transport connection for operator-controlled static config.
    pub(crate) fn new(server_id: impl Into<String>, trusted: bool) -> Self {
        Self {
            server_id: server_id.into(),
            trusted,
        }
    }

    /// Resolve and SSRF-validate `host:port` (skipped when `trusted`), then build a
    /// `reqwest::Client` pinned to the result via `resolve_to_addrs`, honoring the
    /// request's timeout.
    ///
    /// Redirects are always disabled on the returned client (`Policy::none()`),
    /// regardless of the request's [`OAuthHttpRedirectPolicy`] — a client that followed
    /// redirects itself would re-resolve the target host independently and unpinned,
    /// reopening the exact DNS-rebinding TOCTOU this type exists to close. Every hop of
    /// an `OAuthHttpRedirectPolicy::Follow` request is instead executed by a fresh call
    /// to this method (see [`PinningOAuthHttpClient::execute_single`] and the redirect
    /// loop in [`OAuthHttpClient::execute`]), so a redirect target gets the same
    /// independent validate-and-pin treatment as the original request (#6089).
    ///
    /// # Errors
    ///
    /// Returns [`OAuthHttpClientError`] if `host` resolves to a private, loopback, or
    /// link-local address, or if the client cannot be built.
    async fn build_client(
        &self,
        host: &str,
        port: u16,
        timeout: Option<Duration>,
    ) -> Result<reqwest::Client, OAuthHttpClientError> {
        let mut builder = reqwest::Client::builder()
            .env_proxies_only()
            .timeout(timeout.unwrap_or(DEFAULT_OAUTH_HTTP_TIMEOUT))
            .redirect(reqwest::redirect::Policy::none());

        if self.trusted {
            tracing::debug!(
                server_id = %self.server_id,
                host,
                "oauth http client: trusted connection, skipping SSRF validation"
            );
        } else {
            let addrs = resolve_and_validate(host, port).await.map_err(|e| {
                tracing::warn!(
                    server_id = %self.server_id,
                    host,
                    error = %e,
                    "oauth http client: blocked SSRF-unsafe request target"
                );
                OAuthHttpClientError::from(e.to_string())
            })?;
            tracing::debug!(
                server_id = %self.server_id,
                host,
                addr_count = addrs.len(),
                "oauth http client: pinning request to validated addresses"
            );
            builder = builder.resolve_to_addrs(host, &addrs);
        }

        builder.build().map_err(|e| {
            OAuthHttpClientError::from(format!("failed to build OAuth HTTP client: {e}"))
        })
    }

    /// Validate, DNS-pin, and execute a single HTTP hop — the original request, or one
    /// redirect target reached via [`Self::next_hop_request`]. Called fresh for every
    /// hop so each one gets its own [`Self::build_client`] validate-and-pin cycle.
    async fn execute_single(
        &self,
        request: &http::Request<Vec<u8>>,
        timeout: Option<Duration>,
    ) -> Result<http::Response<Vec<u8>>, OAuthHttpClientError> {
        let uri = request.uri();
        let host = uri
            .host()
            .ok_or_else(|| OAuthHttpClientError::from("OAuth request URI missing host"))?
            .to_owned();
        let port = uri
            .port_u16()
            .unwrap_or(if uri.scheme_str() == Some("http") {
                80
            } else {
                443
            });

        let client = self.build_client(&host, port, timeout).await?;

        let mut builder = client.request(request.method().clone(), uri.to_string());
        for (name, value) in request.headers() {
            builder = builder.header(name, value);
        }
        builder = builder.body(request.body().clone());

        let response = builder
            .send()
            .await
            .map_err(|e| OAuthHttpClientError::from(e.to_string()))?;

        let mut resp_builder = http::Response::builder()
            .status(response.status())
            .version(response.version());
        for (name, value) in response.headers() {
            resp_builder = resp_builder.header(name, value);
        }

        let body = read_capped(response, MAX_OAUTH_HTTP_RESPONSE_BODY)
            .await
            .map_err(|e| match e {
                BodyReadError::TooLarge { limit } => OAuthHttpClientError::from(format!(
                    "OAuth HTTP response body exceeds {limit} bytes"
                )),
                BodyReadError::Transport(e) => OAuthHttpClientError::from(e.to_string()),
            })?;

        resp_builder
            .body(body)
            .map_err(|e| OAuthHttpClientError::from(e.to_string()))
    }

    /// Build the request for the next redirect hop from the previous request/response
    /// pair.
    ///
    /// Mirrors reqwest's own default redirect semantics (the behavior a `Follow`-policy
    /// request had before redirects were disabled at the client level): `303` always
    /// downgrades to `GET` with no body; `301`/`302` downgrade a `POST` to `GET`; every
    /// other redirect status (notably `307`/`308`) preserves the original method and
    /// body. Content-describing headers (`Content-Length`/`Content-Type`/
    /// `Content-Encoding`) are dropped when the body is emptied, and sensitive headers
    /// (`Authorization`/`Cookie`/`Proxy-Authorization`/`WWW-Authenticate`) are dropped
    /// whenever the redirect target's origin (scheme, host, or port) differs from the
    /// original request's — a validated, SSRF-safe *public* redirect target can still be
    /// attacker-controlled, so credentials must never follow it across origins.
    fn next_hop_request(
        prev: &http::Request<Vec<u8>>,
        response: &http::Response<Vec<u8>>,
    ) -> Result<http::Request<Vec<u8>>, OAuthHttpClientError> {
        let location = response
            .headers()
            .get(http::header::LOCATION)
            .ok_or_else(|| OAuthHttpClientError::from("redirect response missing Location header"))?
            .to_str()
            .map_err(|e| OAuthHttpClientError::from(format!("invalid Location header: {e}")))?;

        let base = Url::parse(&prev.uri().to_string())
            .map_err(|e| OAuthHttpClientError::from(format!("invalid request URI: {e}")))?;
        let next_url = base.join(location).map_err(|e| {
            OAuthHttpClientError::from(format!("invalid redirect target '{location}': {e}"))
        })?;

        let downgrade_to_get = response.status() == http::StatusCode::SEE_OTHER
            || ((response.status() == http::StatusCode::MOVED_PERMANENTLY
                || response.status() == http::StatusCode::FOUND)
                && prev.method() == http::Method::POST);
        let (method, body) = if downgrade_to_get {
            (http::Method::GET, Vec::new())
        } else {
            (prev.method().clone(), prev.body().clone())
        };

        let cross_origin = (base.scheme(), base.host_str(), base.port_or_known_default())
            != (
                next_url.scheme(),
                next_url.host_str(),
                next_url.port_or_known_default(),
            );
        let body_dropped = body.is_empty();

        let mut builder = http::Request::builder()
            .method(method)
            .uri(next_url.as_str());
        for (name, value) in prev.headers() {
            if body_dropped && is_body_describing_header(name) {
                continue;
            }
            if cross_origin && is_cross_origin_sensitive_header(name) {
                continue;
            }
            builder = builder.header(name, value);
        }
        builder
            .body(body)
            .map_err(|e| OAuthHttpClientError::from(e.to_string()))
    }

    /// Redirect-following loop shared by [`OAuthHttpClient::execute`] and tests.
    ///
    /// Decoupled from rmcp's `OAuthHttpRequest` wrapper (which has no public
    /// constructor, so it cannot be built outside rmcp) so the redirect-pinning
    /// behavior can be exercised directly with plain `http::Request` values.
    async fn execute_with_policy(
        &self,
        mut request: http::Request<Vec<u8>>,
        redirect_policy: OAuthHttpRedirectPolicy,
        timeout: Option<Duration>,
    ) -> Result<http::Response<Vec<u8>>, OAuthHttpClientError> {
        let mut hops = 0usize;
        loop {
            let response = self.execute_single(&request, timeout).await?;
            if redirect_policy != OAuthHttpRedirectPolicy::Follow
                || !response.status().is_redirection()
            {
                return Ok(response);
            }

            hops += 1;
            if hops > MAX_OAUTH_REDIRECT_HOPS {
                return Err(OAuthHttpClientError::from(format!(
                    "OAuth request exceeded max redirect hops ({MAX_OAUTH_REDIRECT_HOPS})"
                )));
            }
            request = Self::next_hop_request(&request, &response)?;
        }
    }
}

impl OAuthHttpClient for PinningOAuthHttpClient {
    fn execute(&self, request: OAuthHttpRequest) -> OAuthHttpClientFuture<'_> {
        Box::pin(async move {
            let OAuthHttpRequest {
                request,
                redirect_policy,
                timeout,
                ..
            } = request;
            self.execute_with_policy(request, redirect_policy, timeout)
                .await
        })
    }
}

/// Build an [`OAuthHttpClient`] that per-request validates and pins the target host,
/// for use with `OAuthState::new_with_oauth_http_client` / `AuthorizationManager::
/// new_with_oauth_http_client`.
pub(crate) fn pinning_oauth_http_client(
    server_id: &str,
    trusted: bool,
) -> std::sync::Arc<dyn OAuthHttpClient> {
    std::sync::Arc::new(PinningOAuthHttpClient::new(server_id, trusted))
}

/// Parameters of the authorization server's redirect to the loopback listener.
///
/// Not `Debug`: the code is a credential.
pub struct OAuthCallback {
    /// Authorization code.
    pub code: String,
    /// CSRF token of the authorization request.
    pub state: String,
    /// Issuer the response claims to come from (RFC 9207 `iss`), when the server sends it.
    pub issuer: Option<String>,
}

/// Await an OAuth callback on the given pre-bound listener.
///
/// Reads one HTTP GET request, extracts the `code`, `state` and `iss` query parameters,
/// writes a minimal success response, and returns them.
///
/// The listener must already be bound (so the port is known before client registration).
///
/// # Errors
///
/// Returns `McpError::OAuthCallbackTimeout` if no callback arrives within `timeout`,
/// or `McpError::OAuthError` on parse failures.
#[cfg_attr(
    feature = "profiling",
    tracing::instrument(
        name = "mcp.oauth.await_oauth_callback",
        skip(listener),
        fields(server_id)
    )
)]
pub async fn await_oauth_callback(
    listener: tokio::net::TcpListener,
    timeout: Duration,
    server_id: &str,
) -> Result<OAuthCallback, McpError> {
    let accept_fut = async {
        let (mut stream, _) = listener.accept().await.map_err(|e| McpError::OAuthError {
            server_id: server_id.to_owned(),
            message: format!("callback server accept failed: {e}"),
        })?;

        // Read in a loop until the HTTP header terminator (\r\n\r\n) is found or the
        // buffer reaches the cap. A single read() may return a partial TCP segment.
        let mut buf = Vec::with_capacity(4096);
        let cap: usize = 8192;
        loop {
            let mut chunk = [0u8; 512];
            let n = stream
                .read(&mut chunk)
                .await
                .map_err(|e| McpError::OAuthError {
                    server_id: server_id.to_owned(),
                    message: format!("callback read failed: {e}"),
                })?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.array_windows::<4>().any(|w| w == b"\r\n\r\n") || buf.len() >= cap {
                break;
            }
        }
        let request = String::from_utf8_lossy(&buf);

        // Extract request line: "GET /callback?code=...&state=... HTTP/1.1"
        let first_line = request.lines().next().unwrap_or_default();
        let path = first_line.split_whitespace().nth(1).unwrap_or_default();

        let query = path.split_once('?').map_or_default(|(_, q)| q);

        let callback = parse_callback_params(query, server_id)?;

        let response = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\nAuthorization successful. You can close this tab.";
        let _ = stream.write_all(response.as_bytes()).await;

        Ok::<OAuthCallback, McpError>(callback)
    };

    tokio::time::timeout(timeout, accept_fut)
        .await
        .map_err(|_| McpError::OAuthCallbackTimeout {
            server_id: server_id.to_owned(),
            timeout_secs: timeout.as_secs(),
        })?
}

fn parse_callback_params(query: &str, server_id: &str) -> Result<OAuthCallback, McpError> {
    let mut code = None;
    let mut state = None;
    let mut issuer = None;

    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            let v = urlencoding_decode(v);
            match k {
                "code" => code = Some(v),
                "state" => state = Some(v),
                "iss" => issuer = Some(v),
                _ => {}
            }
        }
    }

    let code = code.ok_or_else(|| McpError::OAuthError {
        server_id: server_id.to_owned(),
        message: "OAuth callback missing 'code' parameter".into(),
    })?;
    let state = state.ok_or_else(|| McpError::OAuthError {
        server_id: server_id.to_owned(),
        message: "OAuth callback missing 'state' parameter".into(),
    })?;

    Ok(OAuthCallback {
        code,
        state,
        issuer,
    })
}

/// Minimal percent-decode for OAuth callback params (replace `%XX` and `+`).
fn urlencoding_decode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push(char::from(h * 16 + l));
                i += 3;
                continue;
            }
        } else if bytes[i] == b'+' {
            out.push(' ');
            i += 1;
            continue;
        }
        out.push(char::from(bytes[i]));
        i += 1;
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Fail-fast pre-check: validate that OAuth metadata endpoints don't resolve to
/// private IPs before starting the (user-interactive) authorization flow.
///
/// Called after `resolve_metadata()`, before using any of the discovered URLs.
///
/// This is no longer the security boundary for SSRF on these endpoints — every
/// actual OAuth HTTP request (token exchange, refresh, dynamic client registration)
/// is independently resolved, validated, and DNS-pinned at execution time by
/// `PinningOAuthHttpClient`, which closes the cross-origin TOCTOU that a
/// validate-then-discard pre-check like this one cannot (see #6074). This function is
/// kept purely so a misconfigured/malicious endpoint is rejected before opening a
/// browser tab for the user, rather than after they complete the authorization dance.
///
/// # Errors
///
/// Returns `McpError::OAuthError` if any endpoint resolves to a private/reserved IP.
#[cfg_attr(
    feature = "profiling",
    tracing::instrument(
        name = "mcp.oauth.validate_oauth_metadata_urls",
        skip(metadata),
        fields(server_id)
    )
)]
pub async fn validate_oauth_metadata_urls(
    server_id: &str,
    metadata: &rmcp::transport::auth::AuthorizationMetadata,
) -> Result<(), McpError> {
    use crate::client::validate_url_ssrf;

    validate_url_ssrf(&metadata.token_endpoint)
        .await
        .map_err(|_| McpError::OAuthError {
            server_id: server_id.to_owned(),
            message: format!(
                "SSRF: token_endpoint '{}' resolves to private IP",
                metadata.token_endpoint
            ),
        })?;

    if let Some(ref reg_url) = metadata.registration_endpoint {
        validate_url_ssrf(reg_url)
            .await
            .map_err(|_| McpError::OAuthError {
                server_id: server_id.to_owned(),
                message: format!("SSRF: registration_endpoint '{reg_url}' resolves to private IP"),
            })?;
    }

    validate_url_ssrf(&metadata.authorization_endpoint)
        .await
        .map_err(|_| McpError::OAuthError {
            server_id: server_id.to_owned(),
            message: format!(
                "SSRF: authorization_endpoint '{}' resolves to private IP",
                metadata.authorization_endpoint
            ),
        })?;

    if let Some(ref jwks) = metadata.jwks_uri {
        validate_url_ssrf(jwks)
            .await
            .map_err(|_| McpError::OAuthError {
                server_id: server_id.to_owned(),
                message: format!("SSRF: jwks_uri '{jwks}' resolves to private IP"),
            })?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::transport::auth::OAuthState;
    use std::assert_matches;

    #[test]
    fn urlencoding_decode_basic() {
        assert_eq!(urlencoding_decode("hello+world"), "hello world");
        assert_eq!(urlencoding_decode("foo%20bar"), "foo bar");
        assert_eq!(urlencoding_decode("abc%2F"), "abc/");
    }

    #[test]
    fn parse_callback_params_ok() {
        let callback = parse_callback_params("code=abc123&state=xyz", "srv").unwrap();
        assert_eq!(callback.code, "abc123");
        assert_eq!(callback.state, "xyz");
        assert_eq!(callback.issuer, None);
    }

    #[test]
    fn parse_callback_params_decodes_the_issuer() {
        let query = "code=a&state=b&iss=https%3A%2F%2Fauth.example.com%2Ftenant";
        let callback = parse_callback_params(query, "srv").unwrap();
        assert_eq!(
            callback.issuer.as_deref(),
            Some("https://auth.example.com/tenant")
        );
    }

    #[test]
    fn parse_callback_params_missing_code() {
        let result = parse_callback_params("state=xyz", "srv");
        assert_matches!(result.err(), Some(McpError::OAuthError { .. }));
    }

    #[test]
    fn parse_callback_params_missing_state() {
        let result = parse_callback_params("code=abc", "srv");
        assert_matches!(result.err(), Some(McpError::OAuthError { .. }));
    }

    #[test]
    fn oauth_error_variants_display() {
        let err = McpError::OAuthError {
            server_id: "todoist".into(),
            message: "metadata discovery failed".into(),
        };
        assert!(err.to_string().contains("todoist"));
        assert!(err.to_string().contains("metadata discovery failed"));

        let timeout = McpError::OAuthCallbackTimeout {
            server_id: "todoist".into(),
            timeout_secs: 300,
        };
        assert!(timeout.to_string().contains("300"));
    }

    // TC-07: validate_oauth_metadata_urls blocks private IPs on all three endpoints.
    // Uses 8.8.8.8 as a "public" IP literal (no DNS) to avoid network dependency in passing fields.
    #[tokio::test]
    async fn validate_oauth_metadata_urls_blocks_private_token_endpoint() {
        let mut metadata = rmcp::transport::auth::AuthorizationMetadata::default();
        // token_endpoint is private — must be rejected
        metadata.token_endpoint = "http://10.0.0.1/token".into();
        // other endpoints use a literal public IP so DNS is not required
        metadata.authorization_endpoint = "http://8.8.8.8/auth".into();
        let err = validate_oauth_metadata_urls("srv", &metadata)
            .await
            .unwrap_err();
        assert_matches!(err, McpError::OAuthError { .. });
        assert!(err.to_string().contains("token_endpoint"));
    }

    #[tokio::test]
    async fn validate_oauth_metadata_urls_blocks_private_authorization_endpoint() {
        let mut metadata = rmcp::transport::auth::AuthorizationMetadata::default();
        // token_endpoint uses literal public IP so it passes
        metadata.token_endpoint = "http://8.8.8.8/token".into();
        // authorization_endpoint is private — must be rejected
        metadata.authorization_endpoint = "http://192.168.1.1/auth".into();
        let err = validate_oauth_metadata_urls("srv", &metadata)
            .await
            .unwrap_err();
        assert_matches!(err, McpError::OAuthError { .. });
        assert!(err.to_string().contains("authorization_endpoint"));
    }

    #[tokio::test]
    async fn validate_oauth_metadata_urls_blocks_private_jwks_uri() {
        let mut metadata = rmcp::transport::auth::AuthorizationMetadata::default();
        // token_endpoint and authorization_endpoint use literal public IPs
        metadata.token_endpoint = "http://8.8.8.8/token".into();
        metadata.authorization_endpoint = "http://8.8.8.8/auth".into();
        // jwks_uri is private — must be rejected
        metadata.jwks_uri = Some("http://127.0.0.1:9000/jwks".into());
        let err = validate_oauth_metadata_urls("srv", &metadata)
            .await
            .unwrap_err();
        assert_matches!(err, McpError::OAuthError { .. });
        assert!(err.to_string().contains("jwks_uri"));
    }

    // #6074: PinningOAuthHttpClient validates and pins each OAuth HTTP request by its
    // own target host at execution time, not just once up front against the MCP
    // server's host. `build_client` is the per-request validate+pin step `execute()`
    // calls for every outbound request — exercising it directly proves the request-time
    // enforcement without needing rmcp's private `OAuthHttpRequest` constructor.

    #[tokio::test]
    async fn pinning_oauth_http_client_blocks_private_cross_origin_host() {
        // Simulates a discovered `token_endpoint` on a different (private) host than
        // the already-validated MCP server — exactly the SEP-985 cross-origin case a
        // single MCP-transport-pinned client cannot catch.
        let client = PinningOAuthHttpClient::new("srv", false);
        let err = client.build_client("10.0.0.1", 80, None).await.unwrap_err();
        assert!(err.to_string().contains("SSRF protection"));
    }

    #[tokio::test]
    async fn pinning_oauth_http_client_blocks_private_loopback_host() {
        let client = PinningOAuthHttpClient::new("srv", false);
        let err = client
            .build_client("127.0.0.1", 443, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("SSRF protection"));
    }

    #[tokio::test]
    async fn pinning_oauth_http_client_allows_public_ip_literal() {
        let client = PinningOAuthHttpClient::new("srv", false);
        client
            .build_client("8.8.8.8", 443, None)
            .await
            .expect("public IP literal must not be blocked");
    }

    #[tokio::test]
    async fn pinning_oauth_http_client_trusted_mode_skips_validation() {
        // Trusted connections bypass SSRF validation entirely, matching the same
        // bypass already applied to the MCP transport's own pinning for
        // operator-controlled static config.
        let client = PinningOAuthHttpClient::new("srv", true);
        client
            .build_client("127.0.0.1", 443, None)
            .await
            .expect("trusted client must skip SSRF validation");
    }

    // #6089: a `Follow`-policy request that hits a redirect must have the redirect
    // target independently validated and DNS-pinned too, not just the original host.
    // `build_client` now always disables reqwest's own redirect-following
    // (`Policy::none()` unconditionally), so these tests double as a regression check:
    // if the manual redirect loop below were missing or broken, a `Follow` request
    // would come back with the raw, unfollowed 3xx instead of the final response.

    // --- next_hop_request (pure logic, no network) ---

    #[test]
    fn next_hop_request_resolves_relative_location_against_request_uri() {
        let prev = http::Request::builder()
            .method("GET")
            .uri("http://origin.example/start")
            .body(Vec::new())
            .unwrap();
        let response = http::Response::builder()
            .status(302)
            .header("Location", "/next")
            .body(Vec::new())
            .unwrap();

        let next = PinningOAuthHttpClient::next_hop_request(&prev, &response).unwrap();
        assert_eq!(next.uri(), "http://origin.example/next");
        assert_eq!(next.method(), http::Method::GET);
    }

    #[test]
    fn next_hop_request_downgrades_post_to_get_on_302() {
        let prev = http::Request::builder()
            .method("POST")
            .uri("http://origin.example/register")
            .body(b"{}".to_vec())
            .unwrap();
        let response = http::Response::builder()
            .status(302)
            .header("Location", "http://other.example/next")
            .body(Vec::new())
            .unwrap();

        let next = PinningOAuthHttpClient::next_hop_request(&prev, &response).unwrap();
        assert_eq!(next.method(), http::Method::GET);
        assert_eq!(next.body().len(), 0);
        assert_eq!(next.uri(), "http://other.example/next");
    }

    #[test]
    fn next_hop_request_preserves_method_and_body_on_307() {
        let prev = http::Request::builder()
            .method("POST")
            .uri("http://origin.example/register")
            .body(br#"{"x":1}"#.to_vec())
            .unwrap();
        let response = http::Response::builder()
            .status(307)
            .header("Location", "http://other.example/next")
            .body(Vec::new())
            .unwrap();

        let next = PinningOAuthHttpClient::next_hop_request(&prev, &response).unwrap();
        assert_eq!(next.method(), http::Method::POST);
        assert_eq!(next.body(), br#"{"x":1}"#);
    }

    #[test]
    fn next_hop_request_rejects_missing_location_header() {
        let prev = http::Request::builder()
            .method("GET")
            .uri("http://origin.example/start")
            .body(Vec::new())
            .unwrap();
        let response = http::Response::builder()
            .status(302)
            .body(Vec::new())
            .unwrap();

        let err = PinningOAuthHttpClient::next_hop_request(&prev, &response).unwrap_err();
        assert!(err.to_string().contains("Location"));
    }

    #[test]
    fn next_hop_request_strips_sensitive_headers_on_cross_origin_redirect() {
        let prev = http::Request::builder()
            .method("GET")
            .uri("http://origin.example/start")
            .header(http::header::AUTHORIZATION, "Bearer secret")
            .header(http::header::COOKIE, "session=abc")
            .body(Vec::new())
            .unwrap();
        let response = http::Response::builder()
            .status(302)
            .header("Location", "http://other.example/next")
            .body(Vec::new())
            .unwrap();

        let next = PinningOAuthHttpClient::next_hop_request(&prev, &response).unwrap();
        assert!(next.headers().get(http::header::AUTHORIZATION).is_none());
        assert!(next.headers().get(http::header::COOKIE).is_none());
    }

    #[test]
    fn next_hop_request_preserves_sensitive_headers_on_same_origin_redirect() {
        let prev = http::Request::builder()
            .method("GET")
            .uri("http://origin.example/start")
            .header(http::header::AUTHORIZATION, "Bearer secret")
            .body(Vec::new())
            .unwrap();
        let response = http::Response::builder()
            .status(307)
            .header("Location", "/next")
            .body(Vec::new())
            .unwrap();

        let next = PinningOAuthHttpClient::next_hop_request(&prev, &response).unwrap();
        assert_eq!(
            next.headers().get(http::header::AUTHORIZATION).unwrap(),
            "Bearer secret"
        );
    }

    #[test]
    fn next_hop_request_strips_sensitive_headers_on_scheme_change_same_host() {
        // Same host, but http -> https is still a different origin per the fetch spec
        // and reqwest's own redirect handling — must be treated as cross-origin.
        let prev = http::Request::builder()
            .method("GET")
            .uri("http://origin.example/start")
            .header(http::header::AUTHORIZATION, "Bearer secret")
            .body(Vec::new())
            .unwrap();
        let response = http::Response::builder()
            .status(302)
            .header("Location", "https://origin.example/next")
            .body(Vec::new())
            .unwrap();

        let next = PinningOAuthHttpClient::next_hop_request(&prev, &response).unwrap();
        assert!(next.headers().get(http::header::AUTHORIZATION).is_none());
    }

    #[test]
    fn next_hop_request_drops_content_headers_when_body_downgraded() {
        let prev = http::Request::builder()
            .method("POST")
            .uri("http://origin.example/register")
            .header(http::header::CONTENT_TYPE, "application/json")
            .header(http::header::CONTENT_ENCODING, "gzip")
            .body(b"{}".to_vec())
            .unwrap();
        let response = http::Response::builder()
            .status(302)
            .header("Location", "http://other.example/next")
            .body(Vec::new())
            .unwrap();

        let next = PinningOAuthHttpClient::next_hop_request(&prev, &response).unwrap();
        assert!(next.headers().get(http::header::CONTENT_TYPE).is_none());
        assert!(next.headers().get(http::header::CONTENT_ENCODING).is_none());
        assert_eq!(next.body().len(), 0);
    }

    // --- execute_with_policy / execute_single (network, wiremock) ---

    /// `Stop` policy behavior is unchanged by this fix: the raw redirect response is
    /// returned unfollowed. Metadata discovery, token exchange, and token refresh all
    /// use `Stop`, so this is the regression check for those existing flows.
    #[tokio::test]
    async fn pinning_oauth_http_client_stop_policy_returns_redirect_unfollowed() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(302)
                    .insert_header("Location", "http://redirect-target.invalid/next"),
            )
            .mount(&server)
            .await;

        let client = PinningOAuthHttpClient::new("srv", true);
        let request = http::Request::builder()
            .method("GET")
            .uri(format!("{}/start", server.uri()))
            .body(Vec::new())
            .unwrap();

        let response = client
            .execute_with_policy(request, OAuthHttpRedirectPolicy::Stop, None)
            .await
            .unwrap();
        assert_eq!(response.status(), http::StatusCode::FOUND);
    }

    /// A `Follow`-policy redirect to a different host is actually followed by the
    /// manual loop — not by reqwest's own redirect-following, which `build_client` now
    /// disables unconditionally. Reaching the second, distinct mock server proves the
    /// loop re-invokes `build_client`/`execute_single` for the new target rather than
    /// silently returning the unfollowed 3xx (which is what would happen if the manual
    /// loop were missing).
    ///
    /// This uses `trusted: true`, so it does *not* by itself prove the redirect target
    /// gets SSRF-revalidated — both hosts here are loopback, which strict validation
    /// would reject regardless of whether the redirect target is handled correctly, so
    /// there is no way to drive this end-to-end under `trusted: false` with a local
    /// mock server. That the identical `execute_single` validate-and-pin step used for
    /// the initial hop also runs for every redirect hop is proven separately by
    /// `pinning_oauth_http_client_execute_single_blocks_ssrf_unsafe_target`; composing
    /// the two properties (this test's "different host is reached" +
    /// that test's "this exact function rejects an unsafe target") establishes the
    /// #6089 guarantee.
    #[tokio::test]
    async fn pinning_oauth_http_client_follows_redirect_to_different_host() {
        let target = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_string("final"))
            .mount(&target)
            .await;

        let origin = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(302)
                    .insert_header("Location", format!("{}/next", target.uri())),
            )
            .mount(&origin)
            .await;

        let client = PinningOAuthHttpClient::new("srv", true);
        let request = http::Request::builder()
            .method("GET")
            .uri(format!("{}/start", origin.uri()))
            .body(Vec::new())
            .unwrap();

        let response = client
            .execute_with_policy(request, OAuthHttpRedirectPolicy::Follow, None)
            .await
            .unwrap();
        assert_eq!(response.status(), http::StatusCode::OK);
        assert_eq!(response.body(), b"final");
    }

    /// End-to-end version of the 302 POST->GET downgrade for dynamic client
    /// registration (the one current `Follow`-policy caller): if the redirected
    /// request incorrectly kept POST, the target mock (which only matches GET) would
    /// not fire and the response would be wiremock's default 404 instead of 200.
    #[tokio::test]
    async fn pinning_oauth_http_client_post_redirect_downgrades_to_get() {
        let target = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_string("got-get"))
            .mount(&target)
            .await;

        let origin = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(
                wiremock::ResponseTemplate::new(302)
                    .insert_header("Location", format!("{}/next", target.uri())),
            )
            .mount(&origin)
            .await;

        let client = PinningOAuthHttpClient::new("srv", true);
        let request = http::Request::builder()
            .method("POST")
            .uri(format!("{}/register", origin.uri()))
            .body(b"{}".to_vec())
            .unwrap();

        let response = client
            .execute_with_policy(request, OAuthHttpRedirectPolicy::Follow, None)
            .await
            .unwrap();
        assert_eq!(response.status(), http::StatusCode::OK);
        assert_eq!(response.body(), b"got-get");
    }

    /// A server that redirects forever must not hang the caller — bounded by
    /// `MAX_OAUTH_REDIRECT_HOPS`.
    #[tokio::test]
    async fn pinning_oauth_http_client_bounds_redirect_hops() {
        let server = wiremock::MockServer::start().await;
        let loop_url = format!("{}/loop", server.uri());
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(302).insert_header("Location", loop_url.as_str()),
            )
            .mount(&server)
            .await;

        let client = PinningOAuthHttpClient::new("srv", true);
        let request = http::Request::builder()
            .method("GET")
            .uri(loop_url)
            .body(Vec::new())
            .unwrap();

        let err = client
            .execute_with_policy(request, OAuthHttpRedirectPolicy::Follow, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("max redirect hops"));
    }

    /// `execute_single` is the exact function the redirect loop calls for *every* hop,
    /// including redirect targets (see `execute_with_policy`). Proving it rejects a
    /// private-IP target with `trusted: false` shows a malicious redirect to an
    /// internal address would be rejected exactly like a private initial host would —
    /// the core #6089 security property — without needing an actually-reachable public
    /// first hop to drive a full end-to-end redirect chain under strict SSRF
    /// validation.
    #[tokio::test]
    async fn pinning_oauth_http_client_execute_single_blocks_ssrf_unsafe_target() {
        let client = PinningOAuthHttpClient::new("srv", false);
        let request = http::Request::builder()
            .method("GET")
            .uri("http://127.0.0.1:9/register")
            .body(Vec::new())
            .unwrap();

        let err = client.execute_single(&request, None).await.unwrap_err();
        assert!(err.to_string().contains("SSRF protection"));
    }

    const URL_IDENTITY: &str = "https://client.example.com/client.json";

    fn confidential() -> McpOAuthClient {
        McpOAuthClient::PreRegistered {
            client_id: OAuthClientId::parse("zeph").unwrap(),
            auth: PreRegisteredAuth::Confidential {
                client_secret_key: "MY_SECRET_KEY".into(),
                issuer: OAuthIssuer::parse("https://auth.example.com").unwrap(),
            },
        }
    }

    fn metadata_document() -> McpOAuthClient {
        McpOAuthClient::MetadataDocument {
            url: ClientMetadataUrl::parse(URL_IDENTITY).unwrap(),
        }
    }

    fn server_metadata(extra: serde_json::Value) -> AuthorizationMetadata {
        let mut json = serde_json::json!({
            "authorization_endpoint": "https://auth.example.com/authorize",
            "token_endpoint": "https://auth.example.com/token",
        });
        let serde_json::Value::Object(extra) = extra else {
            panic!("metadata fields must be an object");
        };
        json.as_object_mut().unwrap().extend(extra);
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn resolve_reports_a_missing_secret_by_key_name() {
        let identity = OAuthIdentity::resolve(&confidential(), |_| None);
        let err = identity.require_secret("srv").unwrap_err();
        assert_matches!(&err, McpError::OAuthClientSecretMissing { key, .. } if key == "MY_SECRET_KEY");
        assert!(err.to_string().contains("MY_SECRET_KEY"));
    }

    #[test]
    fn safe_reason_redacts_the_client_secret_split_by_invisible_characters() {
        let identity = OAuthIdentity::resolve(&confidential(), |_| Some(Secret::new("hunter2")));
        for split in ["", "\u{0}", "\n", "\u{200B}", "\u{2028}", "\u{1b}"] {
            let raw = format!("invalid_client: hun{split}ter2 rejected");
            assert_eq!(
                identity.safe_reason(&raw),
                "invalid_client: [REDACTED] rejected",
                "split by {split:?}"
            );
        }
        assert_eq!(identity.safe_reason("timed out"), "timed out");
        assert_eq!(OAuthIdentity::Dynamic.safe_reason("hunter2"), "hunter2");
    }

    #[test]
    fn transport_debug_and_serialize_redact_the_client_secret() {
        let transport = crate::McpTransport::OAuth {
            url: "https://mcp.example.com".into(),
            scopes: Vec::new(),
            callback_port: 0,
            client_name: "Zeph".into(),
            identity: OAuthIdentity::resolve(&confidential(), |_| Some(Secret::new("hunter2"))),
        };
        let debug = format!("{transport:?}");
        assert!(debug.contains("[REDACTED]"), "{debug}");
        assert!(!debug.contains("hunter2"), "{debug}");
        let json = serde_json::to_string(&transport).unwrap();
        assert!(!json.contains("hunter2"), "{json}");
    }

    #[test]
    fn transport_identity_cannot_be_deserialized() {
        let transport: crate::McpTransport = serde_json::from_value(serde_json::json!({
            "OAuth": {
                "url": "https://mcp.example.com",
                "scopes": [],
                "callback_port": 0,
                "client_name": "Zeph",
                "identity": {"MetadataDocument": {"url": URL_IDENTITY}},
            }
        }))
        .unwrap();
        assert_matches!(
            transport,
            crate::McpTransport::OAuth {
                identity: OAuthIdentity::Dynamic,
                ..
            }
        );
    }

    #[test]
    fn missing_registration_endpoint_names_the_fields_to_set() {
        let err = OAuthIdentity::Dynamic
            .check_server_support("srv", &server_metadata(serde_json::json!({})))
            .unwrap_err();
        assert_matches!(err, McpError::OAuthRegistrationUnavailable { .. });
        let message = err.to_string();
        for field in [
            "[mcp.servers.oauth.client]",
            "`client_id`",
            "`client_secret_key`",
            "`url`",
        ] {
            assert!(message.contains(field), "{field} missing from: {message}");
        }
    }

    #[test]
    fn server_support_depends_on_the_identity() {
        let bare = server_metadata(serde_json::json!({}));
        let registering = server_metadata(serde_json::json!({
            "registration_endpoint": "https://auth.example.com/register",
        }));
        let cimd = server_metadata(serde_json::json!({
            "client_id_metadata_document_supported": true,
        }));
        let preregistered = OAuthIdentity::resolve(&confidential(), |_| Some(Secret::new("s")));
        let document = OAuthIdentity::resolve(&metadata_document(), |_| None);

        assert!(preregistered.check_server_support("srv", &bare).is_ok());
        assert!(
            OAuthIdentity::Dynamic
                .check_server_support("srv", &registering)
                .is_ok()
        );
        assert!(document.check_server_support("srv", &cimd).is_ok());
        assert_matches!(
            document.check_server_support("srv", &registering),
            Err(McpError::OAuthCimdUnsupported { .. })
        );
    }

    /// Serves metadata of an authorization server without dynamic client registration.
    async fn authorization_server_without_dcr(cimd: bool) -> wiremock::MockServer {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/.well-known/oauth-authorization-server",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "issuer": server.uri(),
                    "authorization_endpoint": format!("{}/authorize", server.uri()),
                    "token_endpoint": format!("{}/token", server.uri()),
                    "code_challenge_methods_supported": ["S256"],
                    "client_id_metadata_document_supported": cimd,
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/token"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "access_token": "access",
                    "token_type": "Bearer",
                    "expires_in": 3600,
                    "refresh_token": "refresh",
                })),
            )
            .mount(&server)
            .await;
        server
    }

    /// Runs the authorization code flow against `server`, returning the client id sent in the
    /// authorization URL and the token request.
    async fn authorize(
        server: &wiremock::MockServer,
        identity: &OAuthIdentity,
    ) -> (String, wiremock::Request) {
        let mut state = OAuthState::new_with_oauth_http_client(
            server.uri(),
            pinning_oauth_http_client("srv", true),
        )
        .await
        .unwrap();
        let request =
            AuthorizationRequest::new("http://127.0.0.1:1/callback").with_client_name("Zeph");
        state
            .start_authorization(identity.apply(request))
            .await
            .unwrap();
        let auth_url = Url::parse(&state.get_authorization_url().await.unwrap()).unwrap();
        let query = |name: &str| {
            auth_url
                .query_pairs()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.into_owned())
                .unwrap()
        };
        state
            .handle_callback("code", &query("state"))
            .await
            .unwrap();
        let token_request = server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .find(|r| r.url.path() == "/token")
            .unwrap();
        (query("client_id"), token_request)
    }

    #[test]
    fn a_secret_needs_tls_or_a_trusted_loopback_endpoint() {
        for (endpoint, trusted, allowed) in [
            ("https://auth.example.com/token", false, true),
            ("http://auth.example.com/token", true, false),
            ("http://127.0.0.1:8080/token", true, true),
            ("http://[::1]:8080/token", true, true),
            ("http://127.0.0.1:8080/token", false, false),
            ("http://127.0.0.1.example.com/token", true, false),
            ("ftp://auth.example.com/token", true, false),
            ("not a url", true, false),
        ] {
            assert_eq!(
                may_receive_secret(endpoint, trusted),
                allowed,
                "{endpoint} trusted={trusted}"
            );
        }
    }

    #[test]
    fn a_server_supplied_issuer_is_bounded_in_the_error() {
        let pinned = OAuthIssuer::parse("https://auth.example.com").unwrap();
        let metadata = server_metadata(serde_json::json!({
            "issuer": format!("https://a\n{}", "b".repeat(1000)),
        }));

        let message = require_issuer("srv", &pinned, &metadata)
            .unwrap_err()
            .to_string();

        assert!(!message.contains('\n'), "{message}");
        assert!(message.len() < 500, "{message}");
    }

    #[tokio::test]
    async fn public_client_with_a_pinned_issuer_is_verified_too() {
        let server = authorization_server_without_dcr(false).await;
        let identity = |issuer: &str| OAuthIdentity::PreRegistered {
            client_id: OAuthClientId::parse("zeph").unwrap(),
            auth: OAuthClientAuth::Public {
                issuer: Some(OAuthIssuer::parse(issuer).unwrap()),
            },
        };
        let manager = AuthorizationManager::new_with_oauth_http_client(
            server.uri(),
            pinning_oauth_http_client("srv", true),
        )
        .await
        .unwrap();

        let pinned =
            resolve_session_metadata("srv", true, &identity(&server.uri()), &manager).await;
        let foreign =
            resolve_session_metadata("srv", true, &identity("https://auth.example.com"), &manager)
                .await;

        assert!(pinned.is_ok(), "{pinned:?}");
        assert_matches!(foreign, Err(McpError::OAuthIssuerMismatch { .. }));
    }

    #[tokio::test]
    async fn confidential_client_completes_the_flow_without_registration() {
        let server = authorization_server_without_dcr(false).await;
        let identity = OAuthIdentity::resolve(&confidential(), |_| Some(Secret::new("hunter2")));

        let (client_id, token_request) = authorize(&server, &identity).await;

        assert_eq!(client_id, "zeph");
        let basic = token_request.headers.get("authorization").unwrap();
        assert!(basic.to_str().unwrap().starts_with("Basic "));
    }

    #[tokio::test]
    async fn public_client_completes_the_flow_without_a_secret() {
        let server = authorization_server_without_dcr(false).await;
        let identity = OAuthIdentity::PreRegistered {
            client_id: OAuthClientId::parse("zeph").unwrap(),
            auth: OAuthClientAuth::Public { issuer: None },
        };

        let (client_id, token_request) = authorize(&server, &identity).await;

        assert_eq!(client_id, "zeph");
        assert!(token_request.headers.get("authorization").is_none());
    }

    #[tokio::test]
    async fn metadata_document_url_is_the_client_id() {
        let server = authorization_server_without_dcr(true).await;
        let identity = OAuthIdentity::resolve(&metadata_document(), |_| None);

        let (client_id, _) = authorize(&server, &identity).await;

        assert_eq!(client_id, URL_IDENTITY);
    }
}
