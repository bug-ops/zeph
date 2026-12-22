// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Entry points for the `fuzz/` targets; not a stable API.

use crate::handlers::WebhookPayload;

/// Decode and validate `data` as a `POST /webhook` body, discarding the result.
pub fn webhook_payload(data: &[u8]) {
    if let Ok(payload) = serde_json::from_slice::<WebhookPayload>(data) {
        let _ = payload.validate();
    }
}
