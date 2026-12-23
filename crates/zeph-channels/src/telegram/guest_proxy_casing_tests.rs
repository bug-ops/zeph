// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Acceptance tests for #7322: teloxide spells the method `GetUpdates`.
//!
//! Registered from `telegram.rs` with `#[cfg(test)] mod guest_proxy_casing_tests;`.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::State;
use axum::http::Request;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::{
    BodyLimit, GuestProxyState, IncomingMessage, TelegramAllowlist, TelegramUserId, proxy_handler,
};

const BOT: &str = "bot123:ABC";

async fn proxied(method_name: &str) -> (Value, Option<IncomingMessage>) {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": [{"update_id": 1, "guest_message": {
                "guest_query_id": "q1",
                "guest_bot_caller_user": {"id": 7, "is_bot": false, "first_name": "a"},
                "guest_bot_caller_chat": {"id": -5, "type": "group"},
                "text": "hi bot"
            }}]
        })))
        .mount(&server)
        .await;
    let (tx, mut rx) = mpsc::channel(4);
    let state = GuestProxyState {
        upstream_origin: server.uri(),
        bot_segment: BOT.to_owned(),
        client: reqwest::Client::new(),
        tx,
        allowlist: Arc::new(TelegramAllowlist::new(vec![TelegramUserId(7)], Vec::new())),
        body_limit: BodyLimit::from_const(64 * 1024),
    };
    let request = Request::builder()
        .method("POST")
        .uri(format!("/{BOT}/{BOT}/{method_name}"))
        .header("content-type", "application/json")
        .body(Body::from("{}"))
        .expect("valid request");
    proxy_handler(State(state), request).await;
    let upstream = server.received_requests().await.expect("recording is on");
    let body = serde_json::from_slice(&upstream[0].body).expect("JSON body");
    (body, rx.try_recv().ok())
}

#[tokio::test]
async fn proxy_handler_teloxide_get_updates_requests_guest_messages() {
    let (body, _) = proxied("GetUpdates").await;
    assert_eq!(
        body["allowed_updates"],
        json!(["message", "guest_message"]),
        "{body}"
    );
}

#[tokio::test]
async fn proxy_handler_teloxide_get_updates_forwards_guest_message() {
    let (_, forwarded) = proxied("GetUpdates").await;
    let message = forwarded.expect("guest message reaches the agent");
    assert_eq!(message.text, "hi bot");
    assert_eq!(message.guest_query_id.as_deref(), Some("q1"));
}
