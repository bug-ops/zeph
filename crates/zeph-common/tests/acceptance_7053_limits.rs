// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Acceptance tests for #7053: byte and char limits are distinct types.

use zeph_common::text::{ByteLimit, CharLimit, truncate_to_bytes, truncate_to_chars};

#[test]
fn truncate_to_bytes_ends_on_a_character_boundary_within_the_limit() {
    for (limit, want) in [(0, ""), (1, "a"), (2, "a"), (3, "aé"), (100, "aé€")] {
        assert_eq!(
            truncate_to_bytes("aé€", ByteLimit::new(limit)),
            want,
            "{limit}"
        );
    }
}

#[test]
fn truncate_to_chars_counts_characters_not_bytes() {
    assert_eq!(truncate_to_chars("ééé", CharLimit::new(3)), "ééé");
    let cut = truncate_to_chars("éééééé", CharLimit::new(3));
    assert!(cut.starts_with("ééé") && cut.ends_with('\u{2026}'), "{cut}");
}
