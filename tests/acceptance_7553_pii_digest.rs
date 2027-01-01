// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for #7553: `classifiers download` checks the configured PII model digest.

#![cfg(feature = "classifiers")]
use std::path::Path;

use wiremock::matchers::{method, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// A Hub that serves the same small body for every file of every repository.
async fn hub() -> MockServer {
    let server = MockServer::start().await;
    let file = ResponseTemplate::new(200)
        .insert_header("etag", "\"0123456789abcdef\"")
        .insert_header("x-repo-commit", "0123456789abcdef0123456789abcdef01234567")
        .set_body_string("{}");
    for verb in ["HEAD", "GET"] {
        Mock::given(method(verb))
            .and(path_regex("/resolve/main/"))
            .respond_with(file.clone())
            .mount(&server)
            .await;
    }
    server
}

/// Runs `classifiers download --model pii` with a wrong pinned digest and returns its output.
async fn download(dir: &Path, extra: &[&str]) -> (bool, String) {
    let server = hub().await;
    let mut doc: toml_edit::DocumentMut = zeph_core::config::Config::dump_defaults()
        .expect("defaults")
        .parse()
        .expect("toml");
    doc["classifiers"]["pii_model"] = toml_edit::value("org/pinned");
    doc["classifiers"]["pii_model_sha256"] = toml_edit::value("0".repeat(64));
    doc["vault"]["backend"] = toml_edit::value("env");
    doc["logging"]["file"] = toml_edit::value(dir.join("zeph.log").display().to_string());
    std::fs::write(dir.join("config.toml"), doc.to_string()).expect("config");

    let bin = std::env::var("NEXTEST_BIN_EXE_zeph")
        .or_else(|_| std::env::var("CARGO_BIN_EXE_zeph"))
        .expect("the test runner sets the zeph binary path");
    let mut command = tokio::process::Command::new(bin);
    command
        .arg("--config")
        .arg(dir.join("config.toml"))
        .args([
            "classifiers",
            "download",
            "--model",
            "pii",
            "--timeout-secs",
            "60",
        ])
        .args(extra)
        .current_dir(dir)
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir)
        .env("XDG_DATA_HOME", dir)
        .env("HF_HOME", dir.join("hf"))
        .env_remove("HF_HUB_CACHE")
        .env_remove("HUGGINGFACE_HUB_CACHE")
        .env("HF_ENDPOINT", server.uri());
    let output = command.output().await.expect("run zeph");
    let shown = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    (output.status.success(), shown)
}

#[tokio::test(flavor = "multi_thread")]
async fn classifiers_download_pii_model_digest_mismatch_fails() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (success, shown) = download(dir.path(), &[]).await;
    assert!(!success, "{shown}");
    assert!(shown.contains("SHA-256 mismatch"), "{shown}");
}

#[tokio::test(flavor = "multi_thread")]
async fn classifiers_download_other_repo_says_the_digest_was_not_checked() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (_, shown) = download(dir.path(), &["--repo", "org/other"]).await;
    assert!(!shown.contains("SHA-256 mismatch"), "{shown}");
    assert!(shown.to_lowercase().contains("not checked"), "{shown}");
}
