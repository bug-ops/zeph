// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for the #7324 contract: `ContentSanitizer::sanitize_unwrapped`.

use zeph_config::ContentIsolationConfig;
use zeph_sanitizer::ContentSanitizer;

fn sanitizer(max: usize) -> ContentSanitizer {
    ContentSanitizer::new(&ContentIsolationConfig {
        max_content_size: max,
        ..ContentIsolationConfig::default()
    })
}

#[test]
fn sanitize_unwrapped_truncates_on_a_char_boundary() {
    let out = sanitizer(5).sanitize_unwrapped("ééééé");
    assert!(out.len() <= 5, "{} bytes", out.len());
    assert!(out.starts_with("éé"), "{out}");
}
