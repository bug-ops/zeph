// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for #7351: `serving_model` never reports the router placeholder label.

use zeph_llm::any::AnyProvider;
use zeph_llm::ollama::OllamaProvider;
use zeph_llm::router::RouterProvider;

fn ollama() -> AnyProvider {
    AnyProvider::Ollama(OllamaProvider::new(
        "http://127.0.0.1:1",
        "chat-model".to_owned(),
        "embed-model".to_owned(),
    ))
}

#[test]
fn serving_model_of_a_direct_provider_is_its_model() {
    assert_eq!(ollama().serving_model(), Some("chat-model"));
}

#[test]
fn serving_model_of_a_router_is_none_before_any_child_served() {
    let router = AnyProvider::Router(Box::new(RouterProvider::new(vec![ollama()])));
    assert_eq!(router.serving_model(), None);
}
