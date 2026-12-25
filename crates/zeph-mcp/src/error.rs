// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

use rmcp::transport::auth::AuthError;
use zeph_common::ToolName;

/// Typed error code for MCP tool call retry and recovery classification.
///
/// Used by [`McpError::code`] and callers such as the agent retry loop to decide
/// whether an operation should be retried, backed off, or abandoned.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpErrorCode {
    /// Transient error: retry is likely to succeed.
    Transient,
    /// Rate limited: back off and retry.
    RateLimited,
    /// Invalid input: do not retry without changing parameters.
    InvalidInput,
    /// Auth failure: re-authenticate or escalate.
    AuthFailure,
    /// Server error: may be transient, retry with backoff.
    ServerError,
    /// Not found: resource or tool does not exist.
    NotFound,
    /// Blocked by policy rules.
    PolicyBlocked,
}

impl McpErrorCode {
    /// Whether this error code suggests the operation can be retried.
    #[must_use]
    pub fn is_retryable(self) -> bool {
        matches!(
            self,
            Self::Transient | Self::RateLimited | Self::ServerError
        )
    }
}

/// Step of the OAuth 2.1 flow that the OAuth library failed at.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OAuthStep {
    /// Creating the authorization manager.
    Initialize,
    /// Discovering the authorization server metadata.
    Discovery,
    /// Restoring the configured client for a cached session.
    ConfigureClient,
    /// Registering the client and building the authorization URL.
    StartAuthorization,
    /// Exchanging the authorization code for tokens.
    TokenExchange,
}

impl std::fmt::Display for OAuthStep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Initialize => "client initialization",
            Self::Discovery => "metadata discovery",
            Self::ConfigureClient => "client configuration",
            Self::StartAuthorization => "authorization start",
            Self::TokenExchange => "token exchange",
        })
    }
}

/// I/O step of the loopback listener that receives the authorization callback.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallbackStep {
    /// Accepting the browser connection.
    Accept,
    /// Reading the redirect request.
    Read,
}

impl std::fmt::Display for CallbackStep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Accept => "accept",
            Self::Read => "read",
        })
    }
}

/// Authorization server endpoint named by discovered metadata.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OAuthEndpoint {
    /// `token_endpoint`.
    Token,
    /// `registration_endpoint`.
    Registration,
    /// `authorization_endpoint`.
    Authorization,
    /// `jwks_uri`.
    Jwks,
}

impl std::fmt::Display for OAuthEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Token => "token_endpoint",
            Self::Registration => "registration_endpoint",
            Self::Authorization => "authorization_endpoint",
            Self::Jwks => "jwks_uri",
        })
    }
}

/// Why Zeph itself refused to go on with an OAuth flow; there is no underlying error.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OAuthRejection {
    /// The redirect carries no authorization code.
    #[error("OAuth callback missing 'code' parameter")]
    MissingCode,
    /// The redirect carries no CSRF state.
    #[error("OAuth callback missing 'state' parameter")]
    MissingState,
    /// A discovered endpoint does not pass the SSRF check.
    #[error("SSRF: {endpoint} '{url}' resolves to private IP")]
    PrivateEndpoint {
        /// Which metadata field named the URL.
        endpoint: OAuthEndpoint,
        /// The rejected URL.
        url: String,
    },
    /// The authorization session is gone after the callback was handled.
    #[error("unexpected state after handle_callback")]
    SessionLost,
    /// OAuth servers are only connected by the deferred OAuth path.
    #[error("OAuth transport cannot be used via connect_entry")]
    DirectConnect,
}

/// Crate-wide error type for all MCP operations.
///
/// Variants cover connection failures, tool call errors, policy blocks, OAuth flows,
/// and infrastructure errors (Qdrant, JSON serialization). Use [`McpError::code`] to
/// obtain a typed [`McpErrorCode`] for retry/recovery decisions.
///
/// # Examples
///
/// ```
/// use zeph_mcp::error::{McpError, McpErrorCode};
///
/// let err = McpError::Timeout {
///     server_id: "github".to_owned(),
///     tool_name: "create_issue".into(),
///     timeout_secs: 30,
/// };
/// assert_eq!(err.code(), Some(McpErrorCode::Transient));
/// assert!(err.code().unwrap().is_retryable());
/// ```
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum McpError {
    #[error("connection failed for server '{server_id}': {message}")]
    Connection { server_id: String, message: String },

    #[error("tool call failed: {server_id}/{tool_name}: {message}")]
    ToolCall {
        server_id: String,
        tool_name: ToolName,
        message: String,
        /// Typed error code for retry classification.
        code: McpErrorCode,
    },

    #[error("server '{server_id}' not found")]
    ServerNotFound { server_id: String },

    #[error("server '{server_id}' is already connected")]
    ServerAlreadyConnected { server_id: String },

    #[error("tool '{tool_name}' not found on server '{server_id}'")]
    ToolNotFound {
        server_id: String,
        tool_name: ToolName,
    },

    #[error("tool call timed out after {timeout_secs}s: {server_id}/{tool_name}")]
    Timeout {
        server_id: String,
        tool_name: ToolName,
        timeout_secs: u64,
    },

    #[error("Qdrant error: {0}")]
    Qdrant(#[from] Box<qdrant_client::QdrantError>),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("integer conversion: {0}")]
    IntConversion(#[from] std::num::TryFromIntError),

    #[error("SSRF blocked: URL '{url}' resolves to private/reserved IP {addr}")]
    SsrfBlocked { url: String, addr: String },

    #[error("invalid URL '{url}': {message}")]
    InvalidUrl { url: String, message: String },

    #[error("embedding error: {0}")]
    Embedding(String),

    #[error("MCP command '{command}' not allowed")]
    CommandNotAllowed { command: String },

    #[error("env var '{var_name}' is blocked for MCP server processes")]
    EnvVarBlocked { var_name: String },

    #[error("policy violation: {0}")]
    PolicyViolation(String),

    /// The OAuth library failed. The cause is in [`source`](std::error::Error::source).
    #[error("OAuth {step} failed for server '{server_id}'")]
    OAuth {
        server_id: String,
        step: OAuthStep,
        #[source]
        source: Box<AuthError>,
    },

    /// The loopback listener for the authorization callback could not be bound.
    #[error("OAuth callback server bind failed for server '{server_id}'")]
    OAuthCallbackBind {
        server_id: String,
        #[source]
        source: std::io::Error,
    },

    /// The loopback listener failed while waiting for the authorization callback.
    #[error("OAuth callback server {step} failed for server '{server_id}'")]
    OAuthCallbackIo {
        server_id: String,
        step: CallbackStep,
        #[source]
        source: std::io::Error,
    },

    /// Zeph refused to go on with the OAuth flow.
    #[error("OAuth error for server '{server_id}': {reason}")]
    OAuthRejected {
        server_id: String,
        reason: OAuthRejection,
    },

    /// The vault key named by `client_secret_key` does not exist. The server is not connected;
    /// there is no fallback to dynamic registration.
    #[error(
        "OAuth client secret for server '{server_id}' is missing: vault key '{key}' named by \
         [mcp.servers.oauth.client] client_secret_key is not set"
    )]
    OAuthClientSecretMissing { server_id: String, key: String },

    /// The authorization server is not the one the configured `issuer` pins. Nothing that
    /// identifies the client is sent to it.
    #[error(
        "authorization server of MCP server '{server_id}' is not the one \
         [mcp.servers.oauth.client] issuer pins: expected '{expected}', metadata names '{}'",
        .found.as_deref().unwrap_or("none")
    )]
    OAuthIssuerMismatch {
        server_id: String,
        expected: String,
        found: Option<String>,
    },

    /// The pinned authorization server takes the client secret over an unencrypted endpoint.
    #[error(
        "token endpoint '{endpoint}' of MCP server '{server_id}' is not https, the client \
         secret is not sent"
    )]
    OAuthInsecureTokenEndpoint { server_id: String, endpoint: String },

    /// The authorization server offers no dynamic registration and no identity is configured.
    #[error(
        "authorization server of MCP server '{server_id}' offers no dynamic client registration; \
         set `client_id` (with `client_secret_key` and `issuer` for a confidential client) or `url` under \
         [mcp.servers.oauth.client]"
    )]
    OAuthRegistrationUnavailable { server_id: String },

    /// A metadata document URL is configured but the authorization server does not accept one.
    #[error(
        "authorization server of MCP server '{server_id}' does not support client ID metadata \
         documents; set `client_id` (with `client_secret_key` and `issuer` for a confidential client) under \
         [mcp.servers.oauth.client]"
    )]
    OAuthCimdUnsupported { server_id: String },

    #[error("OAuth callback timed out for server '{server_id}' after {timeout_secs}s")]
    OAuthCallbackTimeout {
        server_id: String,
        timeout_secs: u64,
    },

    #[error("tool list refresh rejected for '{server_id}': list is locked after initial connect")]
    ToolListLocked { server_id: String },

    /// The MCP manager is shutting down; the connection attempt was aborted.
    ///
    /// This is a terminal lifecycle signal, not a transient error. Callers must not retry.
    #[error("MCP manager is shutting down (server '{server_id}')")]
    ManagerShuttingDown { server_id: String },

    /// HTTP 4xx response that indicates an authentication or authorization failure.
    ///
    /// This error is non-retryable: the client must fix credentials or permissions before
    /// attempting to connect again. It maps to [`McpErrorCode::AuthFailure`].
    #[error("HTTP {status} from MCP server '{server_id}': authentication or authorization failed")]
    HttpAuth {
        server_id: String,
        /// HTTP status code (e.g. 401, 403, 404, 410, 422).
        status: u16,
    },
}

impl McpError {
    /// Wrap a failure of the OAuth library, keeping it as the cause.
    pub(crate) fn oauth(server_id: &str, step: OAuthStep, source: AuthError) -> Self {
        Self::OAuth {
            server_id: server_id.to_owned(),
            step,
            source: Box::new(source),
        }
    }

    pub(crate) fn oauth_rejected(server_id: &str, reason: OAuthRejection) -> Self {
        Self::OAuthRejected {
            server_id: server_id.to_owned(),
            reason,
        }
    }

    /// The message followed by every cause, for logs and failure reasons.
    ///
    /// The result can echo server-controlled text: scrub it before it is logged or shown.
    pub(crate) fn chain_message(&self) -> String {
        std::iter::successors(std::error::Error::source(self), |cause| cause.source()).fold(
            self.to_string(),
            |mut text, cause| {
                let cause = cause.to_string();
                // Some variants already print their cause.
                if !text.ends_with(&cause) {
                    text.push_str(": ");
                    text.push_str(&cause);
                }
                text
            },
        )
    }

    /// Return the typed error code for this error variant.
    #[must_use]
    pub fn code(&self) -> Option<McpErrorCode> {
        match self {
            Self::ToolCall { code, .. } => Some(*code),
            Self::Timeout { .. } | Self::Connection { .. } => Some(McpErrorCode::Transient),
            Self::ServerNotFound { .. } | Self::ToolNotFound { .. } => Some(McpErrorCode::NotFound),
            Self::PolicyViolation(_)
            | Self::SsrfBlocked { .. }
            | Self::CommandNotAllowed { .. }
            | Self::EnvVarBlocked { .. } => Some(McpErrorCode::PolicyBlocked),
            Self::OAuth { .. }
            | Self::OAuthCallbackBind { .. }
            | Self::OAuthCallbackIo { .. }
            | Self::OAuthRejected { .. }
            | Self::OAuthClientSecretMissing { .. }
            | Self::OAuthIssuerMismatch { .. }
            | Self::OAuthInsecureTokenEndpoint { .. }
            | Self::OAuthRegistrationUnavailable { .. }
            | Self::OAuthCimdUnsupported { .. }
            | Self::OAuthCallbackTimeout { .. }
            | Self::HttpAuth { .. } => Some(McpErrorCode::AuthFailure),
            Self::InvalidUrl { .. } | Self::ToolListLocked { .. } => {
                Some(McpErrorCode::InvalidInput)
            }
            Self::Embedding(_) => Some(McpErrorCode::ServerError),
            // Lifecycle, infrastructure, and structural errors have no taxonomy code.
            Self::ManagerShuttingDown { .. }
            | Self::ServerAlreadyConnected { .. }
            | Self::Qdrant(_)
            | Self::Json(_)
            | Self::IntConversion(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_error_display() {
        let err = McpError::Connection {
            server_id: "github".into(),
            message: "refused".into(),
        };
        assert_eq!(
            err.to_string(),
            "connection failed for server 'github': refused"
        );
    }

    #[test]
    fn tool_call_error_display() {
        let err = McpError::ToolCall {
            server_id: "fs".into(),
            tool_name: "read_file".into(),
            message: "not found".into(),
            code: McpErrorCode::ServerError,
        };
        assert_eq!(err.to_string(), "tool call failed: fs/read_file: not found");
    }

    #[test]
    fn error_code_is_retryable() {
        assert!(McpErrorCode::Transient.is_retryable());
        assert!(McpErrorCode::RateLimited.is_retryable());
        assert!(McpErrorCode::ServerError.is_retryable());
        assert!(!McpErrorCode::InvalidInput.is_retryable());
        assert!(!McpErrorCode::AuthFailure.is_retryable());
        assert!(!McpErrorCode::NotFound.is_retryable());
        assert!(!McpErrorCode::PolicyBlocked.is_retryable());
    }

    #[test]
    fn mcp_error_code_method() {
        let err = McpError::ToolCall {
            server_id: "s".into(),
            tool_name: "t".into(),
            message: "e".into(),
            code: McpErrorCode::RateLimited,
        };
        assert_eq!(err.code(), Some(McpErrorCode::RateLimited));

        let timeout = McpError::Timeout {
            server_id: "s".into(),
            tool_name: "t".into(),
            timeout_secs: 30,
        };
        assert_eq!(timeout.code(), Some(McpErrorCode::Transient));

        let policy = McpError::PolicyViolation("denied".into());
        assert_eq!(policy.code(), Some(McpErrorCode::PolicyBlocked));
    }

    #[test]
    fn chain_message_appends_each_cause_once() {
        let bind = McpError::OAuthCallbackBind {
            server_id: "github".into(),
            source: std::io::Error::other("address already in use"),
        };
        assert_eq!(
            bind.chain_message(),
            "OAuth callback server bind failed for server 'github': address already in use"
        );

        let exchange = McpError::oauth(
            "github",
            OAuthStep::TokenExchange,
            AuthError::TokenExchangeFailed("invalid_grant".into()),
        );
        assert_eq!(exchange.code(), Some(McpErrorCode::AuthFailure));
        assert_eq!(
            exchange.chain_message(),
            "OAuth token exchange failed for server 'github': OAuth token exchange failed: \
             invalid_grant"
        );

        let json = McpError::from(serde_json::from_str::<u8>("x").unwrap_err());
        assert_eq!(json.chain_message(), json.to_string());
    }

    #[test]
    fn server_not_found_display() {
        let err = McpError::ServerNotFound {
            server_id: "missing".into(),
        };
        assert_eq!(err.to_string(), "server 'missing' not found");
    }

    #[test]
    fn tool_not_found_display() {
        let err = McpError::ToolNotFound {
            server_id: "fs".into(),
            tool_name: "delete".into(),
        };
        assert_eq!(err.to_string(), "tool 'delete' not found on server 'fs'");
    }

    #[test]
    fn server_already_connected_display() {
        let err = McpError::ServerAlreadyConnected {
            server_id: "github".into(),
        };
        assert_eq!(err.to_string(), "server 'github' is already connected");
    }

    #[test]
    fn timeout_error_display() {
        let err = McpError::Timeout {
            server_id: "slow".into(),
            tool_name: "query".into(),
            timeout_secs: 30,
        };
        assert_eq!(err.to_string(), "tool call timed out after 30s: slow/query");
    }

    #[test]
    fn http_auth_error_display_and_code() {
        let err = McpError::HttpAuth {
            server_id: "remote".into(),
            status: 401,
        };
        assert_eq!(
            err.to_string(),
            "HTTP 401 from MCP server 'remote': authentication or authorization failed"
        );
        assert_eq!(err.code(), Some(McpErrorCode::AuthFailure));
        assert!(!err.code().unwrap().is_retryable());
    }

    #[test]
    fn http_auth_403_not_retryable() {
        let err = McpError::HttpAuth {
            server_id: "api".into(),
            status: 403,
        };
        assert_eq!(err.code(), Some(McpErrorCode::AuthFailure));
        assert!(!err.code().unwrap().is_retryable());
    }

    #[test]
    fn http_auth_404_not_retryable() {
        let err = McpError::HttpAuth {
            server_id: "srv".into(),
            status: 404,
        };
        assert_eq!(err.code(), Some(McpErrorCode::AuthFailure));
        assert!(!err.code().unwrap().is_retryable());
    }

    #[test]
    fn http_auth_410_not_retryable() {
        let err = McpError::HttpAuth {
            server_id: "srv".into(),
            status: 410,
        };
        assert_eq!(err.code(), Some(McpErrorCode::AuthFailure));
        assert!(!err.code().unwrap().is_retryable());
    }

    #[test]
    fn http_auth_422_not_retryable() {
        let err = McpError::HttpAuth {
            server_id: "srv".into(),
            status: 422,
        };
        assert_eq!(err.code(), Some(McpErrorCode::AuthFailure));
        assert!(!err.code().unwrap().is_retryable());
    }

    #[test]
    fn handshake_timeout_has_initialize_tool_name() {
        let err = McpError::Timeout {
            server_id: "my-server".into(),
            tool_name: "initialize".into(),
            timeout_secs: 10,
        };
        assert_eq!(
            err.to_string(),
            "tool call timed out after 10s: my-server/initialize"
        );
        assert_eq!(err.code(), Some(McpErrorCode::Transient));
    }

    #[test]
    fn list_tools_timeout_has_tools_list_tool_name() {
        let err = McpError::Timeout {
            server_id: "my-server".into(),
            tool_name: "tools/list".into(),
            timeout_secs: 30,
        };
        assert_eq!(
            err.to_string(),
            "tool call timed out after 30s: my-server/tools/list"
        );
        assert_eq!(err.code(), Some(McpErrorCode::Transient));
    }
}
