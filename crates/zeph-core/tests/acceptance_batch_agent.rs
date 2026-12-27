// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for #7334 (empty reply notice), #7324 (recap framing) and #7326 (`/model`).
#![recursion_limit = "256"]

#[expect(dead_code, reason = "shared fixtures, only some are used here")]
mod billing_common;
mod capture_common;

use billing_common::{FakeClaude, reply};
use capture_common::{Capture, FakeApi, NoTools};
use serde_json::json;
use std::mem::DropGuard;
use zeph_config::{ProviderEntry, ProviderKind};
use zeph_core::{Agent, ProviderConfigSnapshot};
use zeph_llm::model_cache::{ModelCache, writer_slug};
use zeph_skills::registry::SkillRegistry;

fn text_reply(text: &str) -> serde_json::Value {
    reply(&json!([{"type": "text", "text": text}]), "end_turn")
}

fn registry() -> SkillRegistry {
    SkillRegistry::load(&[] as &[std::path::PathBuf])
}

#[tokio::test]
async fn empty_reply_shows_a_notice_and_is_not_kept_in_history() {
    let server = FakeClaude::start(vec![reply(&json!([]), "end_turn"), text_reply("second")]);
    let (channel, output) = Capture::new(&["hello", "again"]);
    let mut agent = Agent::new(server.provider(), channel, registry(), None, 5, NoTools);

    agent.run().await.unwrap();

    let sent = output.lock().unwrap().clone();
    assert!(
        sent.iter()
            .any(|s| !s.trim().is_empty() && !s.contains("second")),
        "the empty turn must tell the user something: {sent:?}"
    );
    let requests = server.requests();
    let history = requests.last().unwrap()["messages"].as_array().unwrap();
    assert!(
        history.iter().all(|m| m["role"] != "assistant"),
        "no empty assistant message may be replayed: {history:?}"
    );
}

#[tokio::test]
async fn recap_presents_history_as_own_session_without_untrusted_wrapper() {
    let server = FakeClaude::start(vec![text_reply("noted"), text_reply("recap text")]);
    let (channel, _output) = Capture::new(&["remember the blue door", "/recap"]);
    let mut agent = Agent::new(server.provider(), channel, registry(), None, 5, NoTools);

    agent.run().await.unwrap();

    let requests = server.requests();
    let recap = requests
        .iter()
        .map(|r| r["messages"].to_string())
        .find(|m| m.contains("session summarizer"))
        .expect("a recap request was sent");
    assert!(recap.contains("remember the blue door"), "{recap}");
    assert!(!recap.contains("<external-data"), "{recap}");
}

fn pool() -> (Vec<ProviderEntry>, ProviderConfigSnapshot) {
    let entry = |base_url: &str| ProviderEntry {
        provider_type: ProviderKind::OpenAi,
        name: Some("main".to_owned()),
        model: Some("old-model".to_owned()),
        base_url: Some(base_url.to_owned()),
        default: true,
        ..ProviderEntry::default()
    };
    let snapshot = ProviderConfigSnapshot {
        claude_api_key: None,
        openai_api_key: Some("k".to_owned()),
        gemini_api_key: None,
        compatible_api_keys: std::collections::HashMap::new(),
        llm_request_timeout_secs: 30,
        embedding_model: String::new(),
        gonka_private_key: None,
        gonka_address: None,
        cocoon_access_hash: None,
    };
    (vec![entry("")], snapshot)
}

/// The model list cache lives in the user cache directory and is keyed by the server port, which
/// a later run can get again: a test starts and ends without it.
#[expect(clippy::unwrap_used, reason = "test helper: a failure fails the test")]
fn isolated_model_cache(uri: &str) -> DropGuard<ModelCache, impl FnOnce(ModelCache)> {
    let cache = ModelCache::for_slug(&writer_slug(ProviderKind::OpenAi, Some(uri)).unwrap());
    cache.invalidate();
    DropGuard::new(cache, |cache| cache.invalidate())
}

/// Runs `/model new-model` then one turn against a fake endpoint, after `seed` prepared its
/// model list cache, and asserts the turn asked for the new model.
#[expect(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "test helper: a failure fails the test"
)]
async fn assert_model_switch_reaches_the_wire(seed: impl AsyncFnOnce(&ModelCache)) {
    let server = FakeApi::start(json!({
        "id": "x", "object": "chat.completion", "model": "old-model",
        "choices": [{"index": 0, "finish_reason": "stop",
            "message": {"role": "assistant", "content": "ok"}}],
        "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}
    }));
    let (channel, output) = Capture::new(&["/model new-model", "hello"]);
    let (mut entries, snapshot) = pool();
    entries[0].base_url = Some(server.uri.clone());
    let cache = isolated_model_cache(&server.uri);
    seed(&cache).await;
    let initial =
        zeph_core::provider_factory::build_provider_for_switch(&entries[0], &snapshot, None)
            .unwrap();
    let mut agent = Agent::new(initial, channel, registry(), None, 5, NoTools)
        .with_active_provider_name("main")
        .with_provider_pool(entries, snapshot);

    agent.run().await.unwrap();

    let requests = server.requests();
    assert_eq!(
        requests.last().unwrap()["model"],
        "new-model",
        "output: {:?}",
        output.lock().unwrap()
    );
}

#[tokio::test]
async fn model_switch_sends_later_requests_with_the_new_model() {
    Box::pin(assert_model_switch_reaches_the_wire(async |_| {})).await;
}

/// #7545: an empty cached list, as an earlier run leaves behind, rejects no model.
#[tokio::test]
async fn model_switch_is_not_blocked_by_an_empty_cached_list() {
    Box::pin(assert_model_switch_reaches_the_wire(async |cache| {
        cache.save(&[]).await.unwrap();
    }))
    .await;
}
