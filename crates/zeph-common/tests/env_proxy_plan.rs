// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Acceptance tests (tests-first) for `zeph_common::http::env_proxy_plan`: the pure routing core
//! that mirrors hyper-util 0.1.22 `Builder::from_env` (#7277, user decision 2). Requires the
//! `http` feature. `EnvProxyPlan { http, https, no }` is assumed to hold `Option<String>` fields.

use std::collections::HashMap;

use zeph_common::http::{EnvProxyPlan, env_proxy_plan};

fn plan(pairs: &[(&str, &str)]) -> EnvProxyPlan {
    let env: HashMap<String, String> = pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    env_proxy_plan(|k| env.get(k).cloned())
}

#[test]
fn env_proxy_plan_empty_environment_is_direct() {
    let p = plan(&[]);
    assert_eq!((p.http, p.https, p.no), (None, None, None));
}

#[test]
fn env_proxy_plan_http_proxy_applies_to_http_only() {
    let p = plan(&[("HTTP_PROXY", "http://p:3128")]);
    assert_eq!(p.http.as_deref(), Some("http://p:3128"));
    assert_eq!(p.https, None);
}

#[test]
fn env_proxy_plan_all_proxy_is_fallback_for_both_schemes() {
    let p = plan(&[("ALL_PROXY", "http://all:1")]);
    assert_eq!(p.http.as_deref(), Some("http://all:1"));
    assert_eq!(p.https.as_deref(), Some("http://all:1"));
}

#[test]
fn env_proxy_plan_specific_variable_wins_over_all_proxy() {
    let p = plan(&[("HTTP_PROXY", "http://h:1"), ("ALL_PROXY", "http://all:2")]);
    assert_eq!(p.http.as_deref(), Some("http://h:1"));
}

#[test]
fn env_proxy_plan_upper_case_wins_over_lower_case() {
    let p = plan(&[
        ("HTTPS_PROXY", "http://up:1"),
        ("https_proxy", "http://low:2"),
    ]);
    assert_eq!(p.https.as_deref(), Some("http://up:1"));
}

#[test]
fn env_proxy_plan_lower_case_used_when_upper_case_unset() {
    let p = plan(&[("http_proxy", "http://low:2")]);
    assert_eq!(p.http.as_deref(), Some("http://low:2"));
}

#[test]
fn env_proxy_plan_no_proxy_upper_case_wins() {
    let p = plan(&[("NO_PROXY", "a.example"), ("no_proxy", "b.example")]);
    assert_eq!(p.no.as_deref(), Some("a.example"));
}
