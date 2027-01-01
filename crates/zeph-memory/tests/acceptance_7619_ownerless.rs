// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

#![expect(clippy::expect_used, reason = "a failed fixture step fails the test")]

//! Acceptance tests for #7619: a session without an owner never hands out a stored level.

#![cfg(all(feature = "sqlite", not(feature = "postgres")))]

use zeph_memory::store::{AcpSessionConfigSnapshot, SqliteStore};

fn snapshot(level: &str) -> AcpSessionConfigSnapshot {
    AcpSessionConfigSnapshot {
        current_model: "a:one".to_owned(),
        temperature_preset: "precise".to_owned(),
        thinking_enabled: true,
        auto_approve_level: level.to_owned(),
    }
}

async fn unowned(level: &str) -> SqliteStore {
    let store = SqliteStore::new(":memory:").await.expect("store");
    store.create_acp_session("s", None).await.expect("create");
    store
        .save_session_config("s", &snapshot(level))
        .await
        .expect("save");
    store
}

async fn level(store: &SqliteStore) -> String {
    store
        .get_session_config("s")
        .await
        .expect("read")
        .expect("snapshot")
        .auto_approve_level
}

#[tokio::test]
async fn get_session_config_unowned_row_reports_suggest() {
    for stored in ["auto-edit", "full-auto"] {
        let store = unowned(stored).await;
        assert_eq!(level(&store).await, "suggest", "{stored}");
    }
}

#[tokio::test]
async fn claim_acp_session_for_owner_resets_the_level_of_a_newly_claimed_row_only() {
    for stored in ["auto-edit", "full-auto"] {
        let store = unowned(stored).await;
        assert!(
            store
                .claim_acp_session_for_owner("s", "a")
                .await
                .expect("claim")
        );
        let claimed = store
            .get_session_config("s")
            .await
            .expect("read")
            .expect("snapshot");
        assert_eq!(claimed.auto_approve_level, "suggest", "{stored}");
        assert_eq!(claimed.current_model, "a:one", "only the level is reset");

        store
            .save_session_config("s", &snapshot(stored))
            .await
            .expect("save");
        assert!(
            store
                .claim_acp_session_for_owner("s", "a")
                .await
                .expect("claim")
        );
        assert_eq!(level(&store).await, stored, "an owned row keeps its level");
    }
}
