// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

#![cfg(all(test, feature = "acp-http"))]

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use agent_client_protocol;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt as _;
use zeph_core::channel::LoopbackChannel;

use crate::agent::{AcpContext, SendAgentSpawner, SessionContext};
use crate::transport::http::{AcpHttpState, ConnectionHandle};
use crate::transport::router::acp_router;
use crate::transport::{AcpServerConfig, SharedAvailableModels};

fn shared_models(models: Vec<String>) -> SharedAvailableModels {
    std::sync::Arc::new(parking_lot::RwLock::new(models))
}

fn noop_spawner() -> SendAgentSpawner {
    Arc::new(
        |_channel: LoopbackChannel, _ctx: Option<AcpContext>, _session_ctx: SessionContext| {
            Box::pin(async {}) as Pin<Box<dyn std::future::Future<Output = ()> + Send + 'static>>
        },
    )
}

fn test_state() -> AcpHttpState {
    AcpHttpState::new(
        noop_spawner(),
        AcpServerConfig {
            agent_name: "test".into(),
            agent_version: "0.0.1".into(),
            max_sessions: 4,
            session_idle_timeout_secs: 1800,
            permission_file: None,
            provider_factory: None,
            available_models: shared_models(vec![]),
            mcp_manager: None,
            auth_clients: Vec::new(),
            discovery_enabled: true,
            terminal_timeout_secs: 120,
            project_rules: vec![],
            title_max_chars: 60,
            max_history: 100,
            sqlite_path: None,
            ready_notification: None,
            ..Default::default()
        },
    )
    .with_ready(true)
}

fn test_state_with_session_data_dir(data_dir: std::path::PathBuf) -> AcpHttpState {
    AcpHttpState::new(
        noop_spawner(),
        AcpServerConfig {
            agent_name: "test".into(),
            agent_version: "0.0.1".into(),
            max_sessions: 4,
            session_idle_timeout_secs: 1800,
            permission_file: None,
            provider_factory: None,
            available_models: shared_models(vec![]),
            mcp_manager: None,
            auth_clients: Vec::new(),
            discovery_enabled: true,
            terminal_timeout_secs: 120,
            project_rules: vec![],
            title_max_chars: 60,
            max_history: 100,
            sqlite_path: None,
            session_data_dir: Some(data_dir),
            ready_notification: None,
            ..Default::default()
        },
    )
    .with_ready(true)
}

fn state_with_max_sessions(max: usize) -> AcpHttpState {
    AcpHttpState::new(
        noop_spawner(),
        AcpServerConfig {
            agent_name: "test".into(),
            agent_version: "0.0.1".into(),
            max_sessions: max,
            session_idle_timeout_secs: 1800,
            permission_file: None,
            provider_factory: None,
            available_models: shared_models(vec![]),
            mcp_manager: None,
            auth_clients: Vec::new(),
            discovery_enabled: true,
            terminal_timeout_secs: 120,
            project_rules: vec![],
            title_max_chars: 60,
            max_history: 100,
            sqlite_path: None,
            ready_notification: None,
            ..Default::default()
        },
    )
    .with_ready(true)
}

// ── POST /acp tests ──────────────────────────────────────────────────────────

#[tokio::test]
async fn post_without_session_id_creates_new_connection_and_returns_sse() {
    let router = acp_router(test_state());

    let req = Request::builder()
        .method("POST")
        .uri("/acp")
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#,
        ))
        .unwrap();

    let response = router.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers().contains_key("acp-session-id"));
    let ct = response
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(
        ct.contains("text/event-stream"),
        "expected SSE content-type, got: {ct}"
    );
}

#[tokio::test]
async fn post_with_existing_session_id_reuses_connection() {
    let state = test_state();
    let router = acp_router(state.clone());

    // First request — create session
    let req = Request::builder()
        .method("POST")
        .uri("/acp")
        .body(Body::from("{}"))
        .unwrap();
    let response = router.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let session_id = response
        .headers()
        .get("acp-session-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();

    // Second request — reuse session
    let router2 = acp_router(state);
    let req2 = Request::builder()
        .method("POST")
        .uri("/acp")
        .header("acp-session-id", &session_id)
        .body(Body::from("{}"))
        .unwrap();
    let response2 = router2.oneshot(req2).await.unwrap();
    assert_eq!(response2.status(), StatusCode::OK);
    assert_eq!(
        response2
            .headers()
            .get("acp-session-id")
            .unwrap()
            .to_str()
            .unwrap(),
        session_id
    );
}

/// agent-client-protocol 5.0.0 removed JSON-RPC batch support: an array body is one invalid
/// request answered with a single `-32600` error. `post_handler` relays the raw HTTP body into
/// the connection's duplex writer (`transport/http.rs`), so this test pins that the batch is
/// rejected as a whole rather than dispatched entry by entry.
#[tokio::test]
async fn post_batch_body_is_rejected_with_a_single_invalid_request_error() {
    use std::time::Duration;

    use futures::StreamExt as _;

    // Keep `state` alive: it owns the duplex-pipe writer and the broadcast sender the SSE
    // stream reads from.
    let state = test_state();
    let router = acp_router(state.clone());

    let batch = r#"[{"jsonrpc":"2.0","id":1,"method":"initialize"},{"jsonrpc":"2.0","id":2,"method":"initialize"}]"#;
    let req = Request::builder()
        .method("POST")
        .uri("/acp")
        .header("content-type", "application/json")
        .body(Body::from(batch))
        .unwrap();

    let response = router.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let mut stream = response.into_body().into_data_stream();
    let mut buf = String::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);

    let error_code = 'read: loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            remaining > Duration::ZERO,
            "timed out waiting for the batch rejection"
        );
        let chunk = tokio::time::timeout(remaining, stream.next())
            .await
            .expect("timed out waiting for next SSE chunk")
            .expect("SSE stream ended before the batch rejection arrived")
            .expect("SSE stream error");
        buf.push_str(&String::from_utf8_lossy(&chunk));

        while let Some(pos) = buf.find('\n') {
            let line = buf[..pos].to_owned();
            buf.drain(..=pos);
            let Some(data) = line.strip_prefix("data:") else {
                continue;
            };
            let Ok(json) = serde_json::from_str::<serde_json::Value>(data.trim()) else {
                continue;
            };
            assert!(
                !json.is_array(),
                "a batch must not be answered as a batch: {json}"
            );
            if let Some(code) = json
                .pointer("/error/code")
                .and_then(serde_json::Value::as_i64)
            {
                break 'read code;
            }
        }
    };

    assert_eq!(error_code, -32600);
}

#[tokio::test]
async fn post_with_unknown_session_id_returns_not_found() {
    let router = acp_router(test_state());

    let req = Request::builder()
        .method("POST")
        .uri("/acp")
        .header("acp-session-id", "00000000-0000-0000-0000-000000000000")
        .body(Body::from("{}"))
        .unwrap();

    let response = router.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn post_with_malformed_session_id_returns_bad_request() {
    let router = acp_router(test_state());

    let req = Request::builder()
        .method("POST")
        .uri("/acp")
        .header("acp-session-id", "not-a-uuid!!!")
        .body(Body::from("{}"))
        .unwrap();

    let response = router.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn post_returns_503_when_max_sessions_reached() {
    let state = state_with_max_sessions(0);
    let router = acp_router(state);

    let req = Request::builder()
        .method("POST")
        .uri("/acp")
        .body(Body::from("{}"))
        .unwrap();

    let response = router.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn post_returns_500_when_writer_is_closed() {
    use tokio::sync::Mutex;
    use tokio::sync::broadcast;

    let state = test_state();

    // Inject a broken (closed) DuplexStream writer by creating a pair and
    // immediately dropping the reader half so writes will fail.
    let (_, dead_writer) = tokio::io::duplex(64);
    let (tx, _) = broadcast::channel::<String>(4);
    let session_id = uuid::Uuid::new_v4().to_string();
    let handle = Arc::new(ConnectionHandle {
        writer: Arc::new(Mutex::new(dead_writer)),
        output_tx: tx,
        last_activity: AtomicU64::new(0),
        idle_timeout_secs: 1800,
        output_ended: tokio_util::sync::CancellationToken::new(),
    });
    state.connections.insert(session_id.clone(), handle);

    let router = acp_router(state);

    let req = Request::builder()
        .method("POST")
        .uri("/acp")
        .header("acp-session-id", &session_id)
        .body(Body::from("{}"))
        .unwrap();

    let response = router.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

// ── GET /acp tests ───────────────────────────────────────────────────────────

#[tokio::test]
async fn get_without_session_id_returns_bad_request() {
    let router = acp_router(test_state());

    let req = Request::builder()
        .method("GET")
        .uri("/acp")
        .body(Body::empty())
        .unwrap();

    let response = router.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn get_with_unknown_session_id_returns_not_found() {
    let router = acp_router(test_state());

    let req = Request::builder()
        .method("GET")
        .uri("/acp")
        .header("acp-session-id", "00000000-0000-0000-0000-000000000000")
        .body(Body::empty())
        .unwrap();

    let response = router.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn get_with_malformed_session_id_returns_bad_request() {
    let router = acp_router(test_state());

    // "not-a-uuid" is a valid header value but fails UUID parsing.
    let req = Request::builder()
        .method("GET")
        .uri("/acp")
        .header("acp-session-id", "not-a-uuid-string")
        .body(Body::empty())
        .unwrap();

    let response = router.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

// ── GET /acp/ws tests ────────────────────────────────────────────────────────

/// Bind a real TCP listener, serve the router on it, and return the bound address.
async fn serve_on_random_port(router: axum::Router) -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    addr
}

#[tokio::test]
async fn ws_upgrade_returns_101_switching_protocols() {
    use tokio_tungstenite::connect_async;

    let router = acp_router(test_state());
    let addr = serve_on_random_port(router).await;

    let url = format!("ws://{addr}/acp/ws");
    let result = connect_async(&url).await;
    assert!(
        result.is_ok(),
        "WebSocket connect should succeed: {result:?}"
    );
}

#[tokio::test]
async fn ws_upgrade_returns_503_when_max_sessions_reached() {
    use tokio_tungstenite::connect_async;

    let router = acp_router(state_with_max_sessions(0));
    let addr = serve_on_random_port(router).await;

    let url = format!("ws://{addr}/acp/ws");
    let result = connect_async(&url).await;
    // Server returns 503, tungstenite yields a non-101 HTTP error.
    assert!(result.is_err(), "connect should fail with 503");
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("503") || err.contains("Service Unavailable"),
        "expected 503 in error, got: {err}"
    );
}

// ── Bearer auth tests ─────────────────────────────────────────────────────────

fn state_with_auth(token: &str) -> AcpHttpState {
    AcpHttpState::new(
        noop_spawner(),
        AcpServerConfig {
            agent_name: "test".into(),
            agent_version: "0.0.1".into(),
            max_sessions: 4,
            session_idle_timeout_secs: 1800,
            permission_file: None,
            provider_factory: None,
            available_models: shared_models(vec![]),
            mcp_manager: None,
            auth_clients: vec![crate::transport::AcpClientToken {
                id: "default".into(),
                token: (token).into(),
            }],
            discovery_enabled: true,
            terminal_timeout_secs: 120,
            project_rules: vec![],
            title_max_chars: 60,
            max_history: 100,
            sqlite_path: None,
            ready_notification: None,
            ..Default::default()
        },
    )
    .with_ready(true)
}

#[tokio::test]
async fn auth_valid_token_passes() {
    let router = acp_router(state_with_auth("secret"));

    let req = Request::builder()
        .method("POST")
        .uri("/acp")
        .header("content-type", "application/json")
        .header("authorization", "Bearer secret")
        .body(Body::from(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#,
        ))
        .unwrap();

    let response = router.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn auth_missing_token_returns_401() {
    let router = acp_router(state_with_auth("secret"));

    let req = Request::builder()
        .method("POST")
        .uri("/acp")
        .body(Body::from("{}"))
        .unwrap();

    let response = router.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn auth_wrong_token_returns_401() {
    let router = acp_router(state_with_auth("secret"));

    let req = Request::builder()
        .method("POST")
        .uri("/acp")
        .header("authorization", "Bearer wrong")
        .body(Body::from("{}"))
        .unwrap();

    let response = router.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn auth_none_mode_allows_all_requests() {
    // test_state() has auth_clients: Vec::new() — no auth layer applied.
    let router = acp_router(test_state());

    let req = Request::builder()
        .method("POST")
        .uri("/acp")
        .body(Body::from("{}"))
        .unwrap();

    let response = router.oneshot(req).await.unwrap();
    // Any non-401 status confirms auth is not enforced.
    assert_ne!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn health_is_public_even_when_bearer_auth_is_enabled() {
    let router = acp_router(state_with_auth("secret"));

    let req = Request::builder()
        .method("GET")
        .uri("/health")
        .body(Body::empty())
        .unwrap();

    let response = router.oneshot(req).await.unwrap();
    assert_ne!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn health_returns_200_when_ready() {
    use axum::body::to_bytes;

    let router = acp_router(test_state());
    let req = Request::builder()
        .method("GET")
        .uri("/health")
        .body(Body::empty())
        .unwrap();

    let response = router.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let body = to_bytes(response.into_body(), 65536).await.unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["status"], "ok");
    assert_eq!(json["version"], "0.0.1");
    assert!(json["uptime_secs"].is_u64());
}

#[tokio::test]
async fn health_returns_503_when_not_ready() {
    use axum::body::to_bytes;

    let state = AcpHttpState::new(
        noop_spawner(),
        AcpServerConfig {
            agent_name: "test".into(),
            agent_version: "0.0.1".into(),
            max_sessions: 4,
            session_idle_timeout_secs: 1800,
            permission_file: None,
            provider_factory: None,
            available_models: std::sync::Arc::new(parking_lot::RwLock::new(Vec::new())),
            mcp_manager: None,
            auth_clients: vec![crate::transport::AcpClientToken {
                id: "default".into(),
                token: ("secret").into(),
            }],
            discovery_enabled: true,
            terminal_timeout_secs: 120,
            project_rules: vec![],
            title_max_chars: 60,
            max_history: 100,
            sqlite_path: None,
            ready_notification: None,
            ..Default::default()
        },
    );
    let router = acp_router(state);

    let req = Request::builder()
        .method("GET")
        .uri("/health")
        .body(Body::empty())
        .unwrap();

    let response = router.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

    let body = to_bytes(response.into_body(), 65536).await.unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["status"], "starting");
}

#[tokio::test]
async fn acp_post_returns_503_when_server_not_ready() {
    let state = AcpHttpState::new(
        noop_spawner(),
        AcpServerConfig {
            agent_name: "test".into(),
            agent_version: "0.0.1".into(),
            max_sessions: 4,
            session_idle_timeout_secs: 1800,
            permission_file: None,
            provider_factory: None,
            available_models: std::sync::Arc::new(parking_lot::RwLock::new(Vec::new())),
            mcp_manager: None,
            auth_clients: Vec::new(),
            discovery_enabled: true,
            terminal_timeout_secs: 120,
            project_rules: vec![],
            title_max_chars: 60,
            max_history: 100,
            sqlite_path: None,
            ready_notification: None,
            ..Default::default()
        },
    );
    let router = acp_router(state);

    let req = Request::builder()
        .method("POST")
        .uri("/acp")
        .body(Body::from("{}"))
        .unwrap();

    let response = router.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
}

// ── Discovery endpoint tests ──────────────────────────────────────────────────

#[tokio::test]
async fn discovery_returns_expected_json_fields() {
    use axum::body::to_bytes;

    let router = acp_router(test_state());

    let req = Request::builder()
        .method("GET")
        .uri("/.well-known/acp.json")
        .body(Body::empty())
        .unwrap();

    let response = router.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let body = to_bytes(response.into_body(), 1_048_576).await.unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

    assert_eq!(json["name"], "test");
    assert_eq!(json["version"], "0.0.1");
    assert!(
        json["transports"].is_object(),
        "transports must be an object"
    );
    assert!(json["transports"]["http_sse"].is_object());
    assert!(json["transports"]["websocket"].is_object());
    assert!(json["transports"]["health"].is_object());
    assert!(
        json["authentication"].is_null(),
        "authentication must be null when no token"
    );
    assert_eq!(json["readiness"]["stdio_notification"], "zeph/ready");
    assert_eq!(json["readiness"]["http_health_endpoint"], "/health");
    // protocol_version must be the integer value of ProtocolVersion::LATEST (1).
    assert_eq!(
        json["protocol_version"],
        serde_json::json!(agent_client_protocol::schema::ProtocolVersion::LATEST)
    );
}

#[tokio::test]
async fn discovery_with_bearer_token_returns_bearer_auth_type() {
    use axum::body::to_bytes;

    let router = acp_router(state_with_auth("secret"));

    let req = Request::builder()
        .method("GET")
        .uri("/.well-known/acp.json")
        .body(Body::empty())
        .unwrap();

    let response = router.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let body = to_bytes(response.into_body(), 1_048_576).await.unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

    assert_eq!(json["authentication"]["type"], "bearer");
}

#[tokio::test]
async fn discovery_disabled_returns_404() {
    let state = AcpHttpState::new(
        noop_spawner(),
        AcpServerConfig {
            agent_name: "test".into(),
            agent_version: "0.0.1".into(),
            max_sessions: 4,
            session_idle_timeout_secs: 1800,
            permission_file: None,
            provider_factory: None,
            available_models: shared_models(vec![]),
            mcp_manager: None,
            auth_clients: Vec::new(),
            discovery_enabled: false,
            terminal_timeout_secs: 120,
            project_rules: vec![],
            title_max_chars: 60,
            max_history: 100,
            sqlite_path: None,
            ready_notification: None,
            ..Default::default()
        },
    );
    let router = acp_router(state);

    let req = Request::builder()
        .method("GET")
        .uri("/.well-known/acp.json")
        .body(Body::empty())
        .unwrap();

    let response = router.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

// ── agent.json endpoint tests ─────────────────────────────────────────────────

#[tokio::test]
async fn agent_json_returns_expected_fields() {
    use axum::body::to_bytes;

    let router = acp_router(test_state());

    let req = Request::builder()
        .method("GET")
        .uri("/agent.json")
        .body(Body::empty())
        .unwrap();

    let response = router.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let body = to_bytes(response.into_body(), 1_048_576).await.unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

    assert_eq!(json["id"], "zeph");
    assert_eq!(json["name"], "test");
    assert_eq!(json["version"], "0.0.1");
    assert!(
        json["description"].is_string(),
        "description must be a string"
    );
    assert!(
        json["distribution"].is_object(),
        "distribution must be an object"
    );
    assert_eq!(json["distribution"]["type"], "binary");
    assert!(
        json["distribution"]["platforms"].is_array(),
        "platforms must be an array"
    );
}

#[tokio::test]
async fn agent_json_disabled_returns_404() {
    let state = AcpHttpState::new(
        noop_spawner(),
        AcpServerConfig {
            agent_name: "test".into(),
            agent_version: "0.0.1".into(),
            max_sessions: 4,
            session_idle_timeout_secs: 1800,
            permission_file: None,
            provider_factory: None,
            available_models: shared_models(vec![]),
            mcp_manager: None,
            auth_clients: Vec::new(),
            discovery_enabled: false,
            terminal_timeout_secs: 120,
            project_rules: vec![],
            title_max_chars: 60,
            max_history: 100,
            sqlite_path: None,
            ready_notification: None,
            ..Default::default()
        },
    );
    let router = acp_router(state);

    let req = Request::builder()
        .method("GET")
        .uri("/agent.json")
        .body(Body::empty())
        .unwrap();

    let response = router.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

// ── Reaper test ───────────────────────────────────────────────────────────────

#[tokio::test(start_paused = true)]
async fn reaper_removes_expired_connections() {
    use std::time::Duration;
    use tokio::sync::Mutex;
    use tokio::sync::broadcast;

    let state = AcpHttpState::new(
        noop_spawner(),
        AcpServerConfig {
            agent_name: "test".into(),
            agent_version: "0.0.1".into(),
            max_sessions: 4,
            session_idle_timeout_secs: 30,
            permission_file: None,
            provider_factory: None,
            available_models: shared_models(vec![]),
            mcp_manager: None,
            auth_clients: Vec::new(),
            discovery_enabled: true,
            terminal_timeout_secs: 120,
            project_rules: vec![],
            title_max_chars: 60,
            max_history: 100,
            sqlite_path: None,
            ready_notification: None,
            ..Default::default()
        },
    );

    // Insert a connection with last_activity in the far past (expired).
    let (_, writer) = tokio::io::duplex(64);
    let (tx, _) = broadcast::channel::<String>(4);
    let expired_id = uuid::Uuid::new_v4().to_string();
    state.connections.insert(
        expired_id.clone(),
        Arc::new(ConnectionHandle {
            writer: Arc::new(Mutex::new(writer)),
            output_tx: tx,
            // Set last_activity to 0 (Unix epoch) so it's always expired.
            last_activity: AtomicU64::new(0),
            idle_timeout_secs: 30,
            output_ended: tokio_util::sync::CancellationToken::new(),
        }),
    );

    assert_eq!(state.connections.len(), 1);
    state.start_reaper();

    // Advance time past the reaper interval (60 s).
    tokio::time::advance(Duration::from_secs(61)).await;
    // Yield to let the reaper task run.
    tokio::task::yield_now().await;

    assert_eq!(
        state.connections.len(),
        0,
        "reaper should have removed the expired connection"
    );
}

// ── GET /sessions tests ───────────────────────────────────────────────────────

#[tokio::test]
async fn list_sessions_returns_503_when_store_is_none() {
    let router = acp_router(test_state());

    let req = Request::builder()
        .method("GET")
        .uri("/sessions")
        .body(Body::empty())
        .unwrap();

    let response = router.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn list_sessions_returns_empty_array_when_no_sessions() {
    use axum::body::to_bytes;

    let store = zeph_memory::store::SqliteStore::new(":memory:")
        .await
        .expect("SqliteStore::new");
    let state = test_state().with_store(store);
    let router = acp_router(state);

    let req = Request::builder()
        .method("GET")
        .uri("/sessions")
        .body(Body::empty())
        .unwrap();

    let response = router.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let body = to_bytes(response.into_body(), 65536).await.unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json, serde_json::json!([]));
}

#[tokio::test]
async fn list_sessions_returns_session_data() {
    use axum::body::to_bytes;

    let store = zeph_memory::store::SqliteStore::new(":memory:")
        .await
        .expect("SqliteStore::new");
    store
        .create_acp_session("sess-1", Some(crate::transport::OWNER_KEY_LOCAL))
        .await
        .unwrap();
    // Regression guard for the S1 false-green (spec-068 §12.3 / D-2): `list_acp_sessions`
    // now derives `message_count` from `acp_sessions.event_count`, so the fixture must drive
    // it through `zeph_session::SessionStore::update_seq` — the same primitive
    // `SessionSink::record_message` calls in production — not the retired `save_acp_event`,
    // which only ever populated the now-permanently-empty `acp_session_events` table.
    let session_store = zeph_session::SessionStore::new(store.pool().clone());
    session_store.update_seq("sess-1", 0, 1).await.unwrap();
    store
        .update_session_title("sess-1", "Test Session")
        .await
        .unwrap();

    let state = test_state().with_store(store);
    let router = acp_router(state);

    let req = Request::builder()
        .method("GET")
        .uri("/sessions")
        .body(Body::empty())
        .unwrap();

    let response = router.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let body = to_bytes(response.into_body(), 65536).await.unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let arr = json.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["id"], "sess-1");
    assert_eq!(arr[0]["title"], "Test Session");
    assert_eq!(arr[0]["message_count"], 1);
}

// ── Owner scoping tests (#5868) ───────────────────────────────────────────────

fn state_with_two_clients() -> AcpHttpState {
    AcpHttpState::new(
        noop_spawner(),
        AcpServerConfig {
            agent_name: "test".into(),
            agent_version: "0.0.1".into(),
            max_sessions: 4,
            session_idle_timeout_secs: 1800,
            permission_file: None,
            provider_factory: None,
            available_models: shared_models(vec![]),
            mcp_manager: None,
            auth_clients: vec![
                crate::transport::AcpClientToken {
                    id: "alice".into(),
                    token: "token-a".into(),
                },
                crate::transport::AcpClientToken {
                    id: "bob".into(),
                    token: "token-b".into(),
                },
            ],
            discovery_enabled: true,
            terminal_timeout_secs: 120,
            project_rules: vec![],
            title_max_chars: 60,
            max_history: 100,
            sqlite_path: None,
            ready_notification: None,
            ..Default::default()
        },
    )
    .with_ready(true)
}

#[tokio::test]
async fn list_sessions_isolates_distinct_token_clients() {
    use axum::body::to_bytes;

    let store = zeph_memory::store::SqliteStore::new(":memory:")
        .await
        .expect("SqliteStore::new");
    store
        .create_acp_session("alice-sess", Some("alice"))
        .await
        .unwrap();
    store
        .create_acp_session("bob-sess", Some("bob"))
        .await
        .unwrap();

    let state = state_with_two_clients().with_store(store);
    let router = acp_router(state);

    let req = Request::builder()
        .method("GET")
        .uri("/sessions")
        .header("authorization", "Bearer token-a")
        .body(Body::empty())
        .unwrap();
    let response = router.clone().oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 65536).await.unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let arr = json.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["id"], "alice-sess");

    let req2 = Request::builder()
        .method("GET")
        .uri("/sessions")
        .header("authorization", "Bearer token-b")
        .body(Body::empty())
        .unwrap();
    let response2 = router.oneshot(req2).await.unwrap();
    assert_eq!(response2.status(), StatusCode::OK);
    let body2 = to_bytes(response2.into_body(), 65536).await.unwrap();
    let json2: serde_json::Value = serde_json::from_slice(&body2).unwrap();
    let arr2 = json2.as_array().unwrap();
    assert_eq!(arr2.len(), 1);
    assert_eq!(arr2[0]["id"], "bob-sess");
}

#[tokio::test]
async fn session_messages_cross_owner_returns_404() {
    let store = zeph_memory::store::SqliteStore::new(":memory:")
        .await
        .expect("SqliteStore::new");
    let session_id = "00000000-0000-0000-0000-000000000002";
    store
        .create_acp_session(session_id, Some("alice"))
        .await
        .unwrap();

    let state = state_with_two_clients().with_store(store);
    let router = acp_router(state);

    let req = Request::builder()
        .method("GET")
        .uri(format!("/sessions/{session_id}/messages"))
        .header("authorization", "Bearer token-b")
        .body(Body::empty())
        .unwrap();

    let response = router.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

// ── GET /sessions/{id}/messages tests ────────────────────────────────────────

#[tokio::test]
async fn session_messages_returns_503_when_store_is_none() {
    let router = acp_router(test_state());

    let req = Request::builder()
        .method("GET")
        .uri("/sessions/00000000-0000-0000-0000-000000000001/messages")
        .body(Body::empty())
        .unwrap();

    let response = router.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn session_messages_returns_400_for_non_uuid() {
    let store = zeph_memory::store::SqliteStore::new(":memory:")
        .await
        .expect("SqliteStore::new");
    let state = test_state().with_store(store);
    let router = acp_router(state);

    let req = Request::builder()
        .method("GET")
        .uri("/sessions/not-a-uuid/messages")
        .body(Body::empty())
        .unwrap();

    let response = router.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn session_messages_returns_404_for_unknown_session() {
    let store = zeph_memory::store::SqliteStore::new(":memory:")
        .await
        .expect("SqliteStore::new");
    let state = test_state().with_store(store);
    let router = acp_router(state);

    let req = Request::builder()
        .method("GET")
        .uri("/sessions/00000000-0000-0000-0000-000000000099/messages")
        .body(Body::empty())
        .unwrap();

    let response = router.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn session_messages_returns_events_for_known_session() {
    use axum::body::to_bytes;

    let store = zeph_memory::store::SqliteStore::new(":memory:")
        .await
        .expect("SqliteStore::new");
    let session_id = "00000000-0000-0000-0000-000000000001";
    store
        .create_acp_session(session_id, Some(crate::transport::OWNER_KEY_LOCAL))
        .await
        .unwrap();

    // Regression guard for the S1-class false-green: message_messages_handler now reads the
    // durable JSONL event log (spec-068 §12.3 / D-2), not the legacy acp_session_events table —
    // seed the log directly instead of the retired save_acp_event write path.
    let dir = tempfile::tempdir().unwrap();
    let session_path = zeph_session::session_dir(dir.path(), session_id);
    let log = zeph_session::SessionEventLog::open(&session_path)
        .await
        .unwrap();
    log.append(
        None,
        None,
        zeph_session::SessionEvent::UserMessage {
            text: "hello".to_owned(),
            image_refs: Vec::new(),
        },
    )
    .await
    .unwrap();
    drop(log);

    let state = test_state_with_session_data_dir(dir.path().to_path_buf()).with_store(store);
    let router = acp_router(state);

    let req = Request::builder()
        .method("GET")
        .uri(format!("/sessions/{session_id}/messages"))
        .body(Body::empty())
        .unwrap();

    let response = router.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let body = to_bytes(response.into_body(), 65536).await.unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let arr = json.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["event_type"], "user_message");
    assert_eq!(arr[0]["payload"], "hello");
    assert!(arr[0]["created_at"].is_string());
}

/// A server stop must not wait for clients that keep an event stream open (#7416).
#[tokio::test]
async fn cancelling_the_shutdown_token_ends_the_open_event_streams() {
    use axum::body::to_bytes;

    let stop = tokio_util::sync::CancellationToken::new();
    // Held to the end of the test: dropping the connections would end the streams by itself.
    let state = test_state().with_shutdown(stop.clone());
    let router = acp_router(state.clone());
    let post = Request::builder()
        .method("POST")
        .uri("/acp")
        .body(Body::from(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}"#,
        ))
        .unwrap();
    let posted = router.clone().oneshot(post).await.unwrap();
    assert_eq!(posted.status(), StatusCode::OK);
    let get = Request::builder()
        .method("GET")
        .uri("/acp")
        .header("acp-session-id", &posted.headers()["acp-session-id"])
        .body(Body::empty())
        .unwrap();
    let listening = router.oneshot(get).await.unwrap();
    assert_eq!(listening.status(), StatusCode::OK);

    stop.cancel();

    let ended = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        to_bytes(posted.into_body(), 65536).await.unwrap();
        to_bytes(listening.into_body(), 65536).await.unwrap();
    })
    .await;
    assert!(ended.is_ok(), "an event stream stayed open after the stop");
    drop(state);
}

// ── Connection teardown (#7450) ───────────────────────────────────────────────

/// Initialize the connection and open one session, returning its id.
async fn open_one_session<R, W>(lines: &mut tokio::io::Lines<R>, write: &mut W) -> serde_json::Value
where
    R: tokio::io::AsyncBufRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::AsyncWriteExt as _;

    let requests = [
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": 1}}),
        serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "session/new",
            "params": {"cwd": std::env::temp_dir(), "mcpServers": []}}),
    ];
    let mut session_id = serde_json::Value::Null;
    for request in requests {
        write
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        // Each request waits for its answer: `session/new` is refused before the
        // initialization has completed.
        loop {
            let line = lines.next_line().await.unwrap().expect("a response");
            let message: serde_json::Value = serde_json::from_str(&line).unwrap();
            if message["id"] == request["id"] {
                assert!(message["error"].is_null(), "{message}");
                session_id = message["result"]["sessionId"].clone();
                break;
            }
        }
    }
    session_id
}

/// A spawner whose first agent loop reports the end of its input, then takes a while to drain.
/// The second receiver is filled once the loop ran to its end.
fn draining_spawner() -> (
    SendAgentSpawner,
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Receiver<()>,
) {
    let (ended_tx, ended_rx) = tokio::sync::oneshot::channel::<()>();
    let (drained_tx, drained_rx) = tokio::sync::oneshot::channel::<()>();
    let signals = Arc::new(parking_lot::Mutex::new(Some((ended_tx, drained_tx))));
    let spawner: SendAgentSpawner = Arc::new(move |mut channel: LoopbackChannel, _, _| {
        let signals = signals.lock().take();
        Box::pin(async move {
            use zeph_core::channel::Channel as _;
            while matches!(channel.recv().await, Ok(Some(_))) {}
            if let Some((ended, drained)) = signals {
                let _ = ended.send(());
                // Stands for the shutdown drain, which takes longer than the teardown.
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                let _ = drained.send(());
            }
        }) as Pin<Box<dyn std::future::Future<Output = ()> + 'static>>
    });
    (spawner, ended_rx, drained_rx)
}

/// Run `serve_connection` against a client that opens one session, then does `then` and hangs
/// up. Returns whether the agent loop ran its code after the input ended.
async fn serve_one_session_then_hang_up(close_before_hang_up: bool) -> bool {
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio_util::compat::{TokioAsyncReadCompatExt as _, TokioAsyncWriteCompatExt as _};

    let (spawner, ended_rx, mut drained_rx) = draining_spawner();
    let config = AcpServerConfig {
        max_sessions: 4,
        session_idle_timeout_secs: 1800,
        ..Default::default()
    };

    let (client, server) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server);
    let serve = crate::transport::stdio::serve_connection(
        spawner,
        config,
        server_write.compat_write(),
        server_read.compat(),
        crate::transport::OWNER_KEY_LOCAL.to_owned(),
    );
    let client = async move {
        let (read, mut write) = tokio::io::split(client);
        let mut lines = BufReader::new(read).lines();
        let session_id = open_one_session(&mut lines, &mut write).await;
        if close_before_hang_up {
            let close = serde_json::json!({"jsonrpc": "2.0", "id": 3, "method": "session/close",
                "params": {"sessionId": session_id}});
            write
                .write_all(format!("{close}\n").as_bytes())
                .await
                .unwrap();
            // The drain of the close is under way; hang up before it ends.
            ended_rx.await.expect("the close must end the input");
        }
    };

    let (outcome, ()) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        tokio::join!(serve, client)
    })
    .await
    .expect("the connection must end");
    // A notification still in flight when the client hangs up ends the connection with a broken
    // pipe, which is as much a connection close as EOF.
    if let Err(e) = outcome {
        tracing::debug!(error = %e, "connection ended with an error");
    }
    drained_rx.try_recv().is_ok()
}

#[tokio::test]
async fn connection_close_drains_the_open_sessions() {
    assert!(serve_one_session_then_hang_up(false).await);
}

#[tokio::test]
async fn connection_close_waits_for_a_session_close_in_flight() {
    assert!(serve_one_session_then_hang_up(true).await);
}

/// #7453: cancelling the shutdown token ends the connection of a client that stays attached,
/// after its sessions were drained.
#[tokio::test]
async fn shutdown_token_closes_the_connection_after_draining_it() {
    use tokio::io::{AsyncBufReadExt as _, BufReader};
    use tokio_util::compat::{TokioAsyncReadCompatExt as _, TokioAsyncWriteCompatExt as _};

    let (spawner, _ended_rx, mut drained_rx) = draining_spawner();
    let config = AcpServerConfig::default();
    let shutdown = config.shutdown.clone();
    let (client, server) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server);
    let serve = crate::transport::stdio::serve_connection(
        spawner,
        config,
        server_write.compat_write(),
        server_read.compat(),
        crate::transport::OWNER_KEY_LOCAL.to_owned(),
    );
    let (read, mut write) = tokio::io::split(client);
    let mut lines = BufReader::new(read).lines();
    let client = async {
        open_one_session(&mut lines, &mut write).await;
        shutdown.cancel();
    };

    let (outcome, ()) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        tokio::join!(serve, client)
    })
    .await
    .expect("the connection must end without a hang-up");

    outcome.unwrap();
    assert_eq!(drained_rx.try_recv(), Ok(()), "the session was not drained");
}

/// Initialize a client that has terminals, open one session and serve its command until the
/// agent waits for it to exit. Returns the session id.
async fn run_until_a_terminal_command_waits<R, W>(
    lines: &mut tokio::io::Lines<R>,
    write: &mut W,
) -> serde_json::Value
where
    R: tokio::io::AsyncBufRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::AsyncWriteExt as _;

    let initialize = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": 1, "clientCapabilities": {"terminal": true}}});
    write
        .write_all(format!("{initialize}\n").as_bytes())
        .await
        .unwrap();
    let mut session_id = serde_json::Value::Null;
    loop {
        let line = lines.next_line().await.unwrap().expect("a message");
        let message: serde_json::Value = serde_json::from_str(&line).unwrap();
        let answer = match message["method"].as_str() {
            Some("session/request_permission") => {
                serde_json::json!({"jsonrpc": "2.0", "id": message["id"],
                    "result": {"outcome": {"outcome": "selected", "optionId": "allow_once"}}})
            }
            Some("terminal/create") => serde_json::json!({"jsonrpc": "2.0",
                "id": message["id"], "result": {"terminalId": "term-1"}}),
            // The command never exits by itself.
            Some("terminal/wait_for_exit") => return session_id,
            // Refused before the initialization has completed.
            None if message["id"] == 1 => serde_json::json!({"jsonrpc": "2.0", "id": 2,
                "method": "session/new",
                "params": {"cwd": std::env::temp_dir(), "mcpServers": []}}),
            None if message["id"] == 2 => {
                session_id = message["result"]["sessionId"].clone();
                continue;
            }
            _ => continue,
        };
        write
            .write_all(format!("{answer}\n").as_bytes())
            .await
            .unwrap();
    }
}

/// A client with terminals whose command outlives it until the server is stopped. During the
/// stop it asks for a session and a turn, and answers the kill only once both are refused.
///
/// Returns the requests that ended the command, and how many of the two were refused.
async fn stop_during_a_terminal_command<R, W>(
    lines: &mut tokio::io::Lines<R>,
    write: &mut W,
    shutdown: &tokio_util::sync::CancellationToken,
) -> (Vec<String>, usize)
where
    R: tokio::io::AsyncBufRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::AsyncWriteExt as _;

    let session_id = run_until_a_terminal_command_waits(lines, write).await;
    shutdown.cancel();
    let mut ended = Vec::new();
    // The kill stays unanswered, so that the stop is under way while the two requests sent
    // during it are answered.
    let mut kill_id = None;
    let mut refused = 0;
    while let Ok(Some(line)) = lines.next_line().await {
        let message: serde_json::Value = serde_json::from_str(&line).unwrap();
        if message["method"].is_null() && matches!(message["id"].as_u64(), Some(3 | 4)) {
            assert!(message["error"].is_object(), "{message}");
            refused += 1;
            if refused == 2 {
                let response = serde_json::json!({"jsonrpc": "2.0",
                    "id": kill_id.take(), "result": {}});
                write
                    .write_all(format!("{response}\n").as_bytes())
                    .await
                    .unwrap();
            }
        }
        match message["method"].as_str() {
            Some("terminal/kill") => {
                ended.push("terminal/kill".to_owned());
                kill_id = Some(message["id"].clone());
                let session = serde_json::json!({"jsonrpc": "2.0", "id": 3,
                    "method": "session/new",
                    "params": {"cwd": std::env::temp_dir(), "mcpServers": []}});
                let prompt = serde_json::json!({"jsonrpc": "2.0", "id": 4,
                    "method": "session/prompt",
                    "params": {"sessionId": session_id,
                        "prompt": [{"type": "text", "text": "hi"}]}});
                write
                    .write_all(format!("{session}\n{prompt}\n").as_bytes())
                    .await
                    .unwrap();
                continue;
            }
            Some("terminal/release") => ended.push("terminal/release".to_owned()),
            Some("terminal/wait_for_exit") => {}
            _ => continue,
        }
        let response = serde_json::json!({"jsonrpc": "2.0", "id": message["id"], "result": {}});
        write
            .write_all(format!("{response}\n").as_bytes())
            .await
            .unwrap();
    }
    (ended, refused)
}

/// An agent in the middle of a `bash` call when its input ends.
fn bash_in_flight_spawner() -> SendAgentSpawner {
    Arc::new(|mut channel: LoopbackChannel, ctx: Option<AcpContext>, _| {
        Box::pin(async move {
            use zeph_core::channel::Channel as _;
            use zeph_tools::ToolExecutor as _;
            let executor = ctx
                .and_then(|ctx| ctx.shell_executor)
                .expect("the client has terminals");
            let call = zeph_tools::ToolCall {
                tool_id: zeph_tools::ToolName::new("bash"),
                params: serde_json::Map::from_iter([("command".to_owned(), "sleep 44".into())]),
                attribution: zeph_tools::CallAttribution::default(),
                context: None,
                tool_call_id: None,
            };
            tokio::select! {
                _ = executor.execute_tool_call(&call) => {}
                () = async { while matches!(channel.recv().await, Ok(Some(_))) {} } => {}
            }
        }) as Pin<Box<dyn std::future::Future<Output = ()> + 'static>>
    })
}

/// #7453: a terminal command still running when the server is stopped is killed and released
/// while the connection can still carry the requests, and no new work is taken by then.
#[tokio::test]
async fn shutdown_kills_the_running_terminal_command_before_the_connection_closes() {
    use tokio::io::{AsyncBufReadExt as _, BufReader};
    use tokio_util::compat::{TokioAsyncReadCompatExt as _, TokioAsyncWriteCompatExt as _};

    let spawner = bash_in_flight_spawner();
    let config = AcpServerConfig::default();
    let shutdown = config.shutdown.clone();
    let (client, server) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server);
    let serve = crate::transport::stdio::serve_connection(
        spawner,
        config,
        server_write.compat_write(),
        server_read.compat(),
        crate::transport::OWNER_KEY_LOCAL.to_owned(),
    );
    let (read, mut write) = tokio::io::split(client);
    let mut lines = BufReader::new(read).lines();
    let client = stop_during_a_terminal_command(&mut lines, &mut write, &shutdown);

    let (outcome, (ended, refused)) =
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            tokio::join!(serve, client)
        })
        .await
        .expect("the connection must end");

    outcome.unwrap();
    assert_eq!(ended, ["terminal/kill", "terminal/release"]);
    assert_eq!(refused, 2, "session/new and session/prompt during the stop");
}

/// #7485: a client that stops sending in the middle of a `bash` call is still told to kill it.
#[tokio::test]
async fn a_client_that_stops_sending_is_told_to_kill_its_terminal_command() {
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio_util::compat::{TokioAsyncReadCompatExt as _, TokioAsyncWriteCompatExt as _};

    let (client, server) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server);
    let serve = crate::transport::stdio::serve_connection(
        bash_in_flight_spawner(),
        AcpServerConfig::default(),
        server_write.compat_write(),
        server_read.compat(),
        crate::transport::OWNER_KEY_LOCAL.to_owned(),
    );
    let client = async move {
        let (read, mut write) = tokio::io::split(client);
        let mut lines = BufReader::new(read).lines();
        run_until_a_terminal_command_waits(&mut lines, &mut write).await;
        write.shutdown().await.unwrap();
        let mut methods = Vec::new();
        while let Ok(Some(line)) = lines.next_line().await {
            let message: serde_json::Value = serde_json::from_str(&line).unwrap();
            methods.extend(message["method"].as_str().map(str::to_owned));
        }
        methods
    };

    let (outcome, methods) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        tokio::join!(serve, client)
    })
    .await
    .expect("the connection must end");

    outcome.unwrap();
    assert!(
        methods.iter().any(|method| method == "terminal/kill"),
        "{methods:?}"
    );
}

/// An agent that still has output to send once its input has ended, as a turn that is cut off
/// does. The first receiver reports the start of the turn, the second how many sends failed.
fn mid_turn_spawner() -> (
    SendAgentSpawner,
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Receiver<usize>,
) {
    let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
    let (failed_tx, failed_rx) = tokio::sync::oneshot::channel::<usize>();
    let signals = Arc::new(parking_lot::Mutex::new(Some((started_tx, failed_tx))));
    let spawner: SendAgentSpawner = Arc::new(move |mut channel: LoopbackChannel, _, _| {
        let signals = signals.lock().take();
        Box::pin(async move {
            use zeph_core::channel::Channel as _;
            let _ = channel.recv().await;
            let Some((started, failed)) = signals else {
                return;
            };
            let _ = started.send(());
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let mut refused = 0;
            for _ in 0..8 {
                refused += usize::from(channel.send_chunk("late").await.is_err());
            }
            refused += usize::from(channel.flush_chunks().await.is_err());
            let _ = failed.send(refused);
            while matches!(channel.recv().await, Ok(Some(_))) {}
        }) as Pin<Box<dyn std::future::Future<Output = ()> + 'static>>
    });
    (spawner, started_rx, failed_rx)
}

/// Serve a client that leaves in the middle of a turn: it stops sending, and unless
/// `keeps_reading` it stops reading too.
async fn leave_mid_turn(keeps_reading: bool) {
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio_util::compat::{TokioAsyncReadCompatExt as _, TokioAsyncWriteCompatExt as _};

    let (spawner, started_rx, failed_rx) = mid_turn_spawner();
    let (client, server) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server);
    let serve = crate::transport::stdio::serve_connection(
        spawner,
        AcpServerConfig::default(),
        server_write.compat_write(),
        server_read.compat(),
        crate::transport::OWNER_KEY_LOCAL.to_owned(),
    );
    let client = async move {
        let (read, mut write) = tokio::io::split(client);
        let mut lines = BufReader::new(read).lines();
        let session_id = open_one_session(&mut lines, &mut write).await;
        let prompt = serde_json::json!({"jsonrpc": "2.0", "id": 3, "method": "session/prompt",
            "params": {"sessionId": session_id,
                "prompt": [{"type": "text", "text": "hello"}]}});
        write
            .write_all(format!("{prompt}\n").as_bytes())
            .await
            .unwrap();
        started_rx.await.expect("the turn starts");
        if keeps_reading {
            write.shutdown().await.unwrap();
            while let Ok(Some(_)) = lines.next_line().await {}
        }
    };

    let (outcome, ()) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        tokio::join!(serve, client)
    })
    .await
    .expect("the connection must end");

    outcome.expect("a client that leaves is not a transport error");
    assert_eq!(failed_rx.await, Ok(0), "the agent found its output closed");
}

/// #7485: the end of the input in the middle of a turn refuses the agent none of its output.
#[tokio::test]
async fn a_turn_cut_off_by_the_end_of_the_input_can_still_send() {
    leave_mid_turn(true).await;
}

/// #7479: neither does a client that drops the connection, as a closed WebSocket does.
#[tokio::test]
async fn a_turn_cut_off_by_a_dropped_client_can_still_send() {
    leave_mid_turn(false).await;
}

/// Serve a client that stops sending in the middle of a turn and keeps its reading end open
/// without reading, with more output queued than the pipe holds. With `stop`, the server is
/// stopped while the connection still tries to write it out. Returns how long serving then took
/// to end, counted from the stop or else from the end of the input.
async fn serve_a_client_that_stops_reading(stop: bool) -> std::time::Duration {
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio_util::compat::{TokioAsyncReadCompatExt as _, TokioAsyncWriteCompatExt as _};

    let spawner: SendAgentSpawner = Arc::new(|mut channel: LoopbackChannel, _, _| {
        Box::pin(async move {
            use zeph_core::channel::Channel as _;
            let _ = channel.recv().await;
            for _ in 0..64 {
                let _ = channel.send_chunk(&"x".repeat(1024)).await;
                let _ = channel.flush_chunks().await;
            }
            while matches!(channel.recv().await, Ok(Some(_))) {}
        }) as Pin<Box<dyn std::future::Future<Output = ()> + 'static>>
    });
    let config = AcpServerConfig::default();
    let shutdown = config.shutdown.clone();
    let (client, server) = tokio::io::duplex(8 * 1024);
    let (server_read, server_write) = tokio::io::split(server);
    let serve = crate::transport::stdio::serve_connection(
        spawner,
        config,
        server_write.compat_write(),
        server_read.compat(),
        crate::transport::OWNER_KEY_LOCAL.to_owned(),
    );
    let (read, mut write) = tokio::io::split(client);
    let mut lines = BufReader::new(read).lines();
    let client = async {
        let session_id = open_one_session(&mut lines, &mut write).await;
        let prompt = serde_json::json!({"jsonrpc": "2.0", "id": 3, "method": "session/prompt",
            "params": {"sessionId": session_id,
                "prompt": [{"type": "text", "text": "hello"}]}});
        write
            .write_all(format!("{prompt}\n").as_bytes())
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        write.shutdown().await.unwrap();
        if stop {
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            shutdown.cancel();
        }
        tokio::time::Instant::now()
    };

    tokio::time::timeout(std::time::Duration::from_mins(1), async {
        let mut serve = std::pin::pin!(serve);
        let since = tokio::select! {
            result = &mut serve => panic!("serving ended too early: {result:?}"),
            since = client => since,
        };
        serve.await.unwrap();
        since.elapsed()
    })
    .await
    .expect("the connection must end")
}

/// A client that left and reads nothing cannot keep the connection open.
#[tokio::test(start_paused = true)]
async fn a_client_that_stops_reading_does_not_hold_its_connection() {
    let took = serve_a_client_that_stops_reading(false).await;
    assert!(took <= std::time::Duration::from_secs(10), "{took:?}");
}

/// #7453: nor can it keep a stopped server from ending.
#[tokio::test(start_paused = true)]
async fn a_stop_ends_the_wait_for_a_client_that_stops_reading() {
    let took = serve_a_client_that_stops_reading(true).await;
    assert!(took < std::time::Duration::from_secs(1), "{took:?}");
}

/// #7448: a `session/cancel` that arrives in the same write as its prompt ends it, so the prompt
/// is registered before the dispatch loop reads the next message.
#[tokio::test]
async fn cancel_sent_right_after_a_prompt_ends_it() {
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio_util::compat::{TokioAsyncReadCompatExt as _, TokioAsyncWriteCompatExt as _};

    // The agent takes prompts and never answers them.
    let spawner: SendAgentSpawner = Arc::new(|mut channel: LoopbackChannel, _, _| {
        Box::pin(async move {
            use zeph_core::channel::Channel as _;
            while matches!(channel.recv().await, Ok(Some(_))) {}
        }) as Pin<Box<dyn std::future::Future<Output = ()> + 'static>>
    });
    let (client, server) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server);
    let serve = crate::transport::stdio::serve_connection(
        spawner,
        AcpServerConfig {
            max_sessions: 4,
            session_idle_timeout_secs: 1800,
            ..Default::default()
        },
        server_write.compat_write(),
        server_read.compat(),
        crate::transport::OWNER_KEY_LOCAL.to_owned(),
    );
    let client = async move {
        let (read, mut write) = tokio::io::split(client);
        let mut lines = BufReader::new(read).lines();
        let session_id = open_one_session(&mut lines, &mut write).await;
        let prompt = serde_json::json!({"jsonrpc": "2.0", "id": 3, "method": "session/prompt",
            "params": {"sessionId": session_id,
                "prompt": [{"type": "text", "text": "hello"}]}});
        let cancel = serde_json::json!({"jsonrpc": "2.0", "method": "session/cancel",
            "params": {"sessionId": session_id}});
        write
            .write_all(format!("{prompt}\n{cancel}\n").as_bytes())
            .await
            .unwrap();
        loop {
            let line = lines.next_line().await.unwrap().expect("a response");
            let message: serde_json::Value = serde_json::from_str(&line).unwrap();
            if message["id"] == 3 {
                return message["result"]["stopReason"].clone();
            }
        }
    };

    let (_, stop_reason) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        tokio::join!(serve, client)
    })
    .await
    .expect("the prompt must be answered");
    assert_eq!(stop_reason, "cancelled");
}

/// Initialize the HTTP connection of `handle` and open one session on it.
async fn open_session_over(handle: &ConnectionHandle) {
    use tokio::io::AsyncWriteExt as _;

    let mut output = handle.output_tx.subscribe();
    for (request_id, request) in [
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": 1}}),
        serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "session/new",
            "params": {"cwd": std::env::temp_dir(), "mcpServers": []}}),
    ]
    .into_iter()
    .enumerate()
    {
        handle
            .writer
            .lock()
            .await
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        loop {
            let line = output.recv().await.unwrap();
            let message: serde_json::Value = serde_json::from_str(&line).unwrap();
            if message["id"] == request_id + 1 {
                break;
            }
        }
    }
}

/// #7453: the HTTP server's stop waits until the agents of its connections have saved.
#[tokio::test]
async fn shutdown_connections_waits_for_the_agents_to_end() {
    let (spawner, _ended_rx, mut drained_rx) = draining_spawner();
    let state = AcpHttpState::new(spawner, AcpServerConfig::default());
    let (_id, handle) = crate::transport::http::create_connection(&state, "owner").unwrap();
    open_session_over(&handle).await;

    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        state.shutdown_connections(),
    )
    .await
    .expect("the attached client must not block the stop");

    assert_eq!(drained_rx.try_recv(), Ok(()), "the session was not drained");
}

/// A disconnected connection keeps its `max_sessions` slot until its agent thread ends, so
/// reconnecting cannot pile up agents that are still saving.
#[tokio::test]
async fn a_disconnected_agent_keeps_its_slot_until_it_ends() {
    let ended = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let spawner: SendAgentSpawner = {
        let ended = Arc::clone(&ended);
        Arc::new(move |mut channel: LoopbackChannel, _, _| {
            let ended = Arc::clone(&ended);
            Box::pin(async move {
                use zeph_core::channel::Channel as _;
                while matches!(channel.recv().await, Ok(Some(_))) {}
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                ended.store(true, std::sync::atomic::Ordering::Release);
            }) as Pin<Box<dyn std::future::Future<Output = ()> + 'static>>
        })
    };
    let state = AcpHttpState::new(
        spawner,
        AcpServerConfig {
            max_sessions: 1,
            session_idle_timeout_secs: 1800,
            ..Default::default()
        },
    );

    let (id, handle) = crate::transport::http::create_connection(&state, "owner").unwrap();
    open_session_over(&handle).await;

    state.remove_connection(&id);
    drop(handle);
    assert!(
        matches!(
            crate::transport::http::create_connection(&state, "owner"),
            Err(StatusCode::SERVICE_UNAVAILABLE)
        ),
        "the slot is still taken while the agent saves"
    );

    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while crate::transport::http::create_connection(&state, "owner").is_err() {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the slot must be freed when the agent thread ends");
    assert!(ended.load(std::sync::atomic::Ordering::Acquire));
}

/// The data of the next event of an SSE `body` whose lines are JSON-RPC messages.
async fn next_sse_line<S>(body: &mut S, seen: &mut String) -> Option<String>
where
    S: futures::Stream<Item = Result<axum::body::Bytes, axum::Error>> + Unpin,
{
    use futures::StreamExt as _;

    loop {
        if let Some((event, rest)) = seen.split_once("\n\n") {
            let data = event
                .lines()
                .find_map(|line| line.strip_prefix("data: "))
                .map(str::to_owned);
            *seen = rest.to_owned();
            if data.is_some() {
                return data;
            }
            continue;
        }
        let chunk = tokio::time::timeout(std::time::Duration::from_secs(10), body.next())
            .await
            .expect("the stream neither sent anything nor ended")?;
        seen.push_str(std::str::from_utf8(&chunk.unwrap()).unwrap());
    }
}

/// #7480: what the drain of a stopping server asks of the client still reaches it.
#[tokio::test]
async fn an_event_stream_carries_what_the_agent_sends_while_it_drains() {
    use axum::http::header;
    use tokio::sync::Mutex;
    use tokio_util::sync::CancellationToken;

    let shutdown = CancellationToken::new();
    let state = test_state().with_shutdown(shutdown.clone());
    let session_id = uuid::Uuid::new_v4().to_string();
    // The agent side of this connection is driven by the test.
    let (writer, _agent_reader) = tokio::io::duplex(1024);
    let (tx, _) = tokio::sync::broadcast::channel(16);
    let output_ended = CancellationToken::new();
    state.connections.insert(
        session_id.clone(),
        Arc::new(ConnectionHandle {
            writer: Arc::new(Mutex::new(writer)),
            output_tx: tx.clone(),
            last_activity: AtomicU64::new(u64::MAX),
            idle_timeout_secs: 1800,
            output_ended: output_ended.clone(),
        }),
    );

    let request = Request::builder()
        .method("GET")
        .uri("/acp")
        .header(header::ACCEPT, "text/event-stream")
        .header("acp-session-id", session_id)
        .body(Body::empty())
        .unwrap();
    let response = acp_router(state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body().into_data_stream();
    let mut seen = String::new();

    shutdown.cancel();
    tx.send("terminal/kill".to_owned()).unwrap();
    assert_eq!(
        next_sse_line(&mut body, &mut seen).await.as_deref(),
        Some("terminal/kill"),
        "the stop must not end the stream while the agent drains"
    );

    // What the agent wrote before it ended is delivered, then the stream ends.
    tx.send("terminal/release".to_owned()).unwrap();
    output_ended.cancel();
    assert_eq!(
        next_sse_line(&mut body, &mut seen).await.as_deref(),
        Some("terminal/release")
    );
    assert_eq!(next_sse_line(&mut body, &mut seen).await, None);
}

/// #7479: the socket is closed once the agent side of the connection ends.
#[tokio::test]
async fn a_websocket_is_closed_when_its_agent_ends() {
    use futures::StreamExt as _;
    use tokio_tungstenite::tungstenite::Message;

    let shutdown = tokio_util::sync::CancellationToken::new();
    let state = test_state().with_shutdown(shutdown.clone());
    let addr = serve_on_random_port(acp_router(state)).await;
    let (mut socket, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/acp/ws"))
        .await
        .unwrap();

    // Stopping the server ends the connection's agent while the client stays attached.
    shutdown.cancel();
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                Some(Ok(_)) => {}
            }
        }
    })
    .await
    .expect("the socket must be closed once the agent has ended");
}
