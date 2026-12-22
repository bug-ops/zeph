// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Holdout for #7287: the `--json` wire form of a thinking summary.

use zeph_core::json_event_sink::JsonEvent;

#[test]
fn json_event_thinking_chunk_wire_form() {
    let event = JsonEvent::ThinkingChunk { text: "hmm" };
    assert_eq!(
        serde_json::to_value(&event).ok(),
        Some(serde_json::json!({"event": "thinking_chunk", "text": "hmm"}))
    );
}
