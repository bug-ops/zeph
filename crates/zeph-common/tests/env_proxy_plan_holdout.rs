// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Holdout acceptance tests for `zeph_common::http::env_proxy_plan` (hyper-util parity, #7277).

use std::collections::HashMap;

use zeph_common::http::env_proxy_plan;

fn plan(pairs: &[(&str, &str)]) -> zeph_common::http::EnvProxyPlan {
    let env: HashMap<String, String> = pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    env_proxy_plan(|k| env.get(k).cloned())
}

#[test]
fn env_proxy_plan_request_method_set_drops_every_proxy() {
    let p = plan(&[
        ("REQUEST_METHOD", "GET"),
        ("HTTP_PROXY", "http://p:1"),
        ("HTTPS_PROXY", "http://p:1"),
        ("ALL_PROXY", "http://p:1"),
        ("NO_PROXY", "x"),
    ]);
    assert_eq!((p.http, p.https, p.no), (None, None, None));
}

#[test]
fn env_proxy_plan_empty_upper_case_variable_shadows_lower_case() {
    let p = plan(&[("HTTPS_PROXY", ""), ("https_proxy", "http://p:1")]);
    assert_eq!(p.https, None);
}

#[test]
fn env_proxy_plan_unsupported_scheme_is_rejected_and_falls_back_to_all_proxy() {
    let p = plan(&[
        ("HTTP_PROXY", "ftp://p:1"),
        ("ALL_PROXY", "http://fallback:2"),
    ]);
    assert_eq!(p.http.as_deref(), Some("http://fallback:2"));
}

#[test]
fn env_proxy_plan_accepts_socks5h_scheme() {
    let p = plan(&[("HTTPS_PROXY", "socks5h://p:1080")]);
    assert_eq!(p.https.as_deref(), Some("socks5h://p:1080"));
}
