// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Acceptance test for #7619: migration 121 resets every stored auto-approve level.

#![cfg(all(feature = "sqlite", not(feature = "postgres")))]

use std::str::FromStr as _;

use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

#[tokio::test]
async fn migration_121_resets_stored_levels_to_suggest_and_keeps_null() {
    let dir = tempfile::tempdir().expect("tempdir");
    let url = format!("sqlite:{}?mode=rwc", dir.path().join("acp.db").display());
    let options = SqliteConnectOptions::from_str(&url)
        .expect("url")
        .foreign_keys(true);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .expect("pool");
    let migrator = sqlx::migrate!("./migrations/sqlite");
    migrator.run_to(120, &pool).await.expect("through 120");

    for (id, owner, level) in [
        ("edit", Some("a"), Some("auto-edit")),
        ("full", Some("a"), Some("full-auto")),
        ("legacy", None, Some("full-auto")),
        ("keep", Some("a"), Some("suggest")),
        ("none", Some("a"), None),
    ] {
        sqlx::query(
            "INSERT INTO acp_sessions (id, owner_key, auto_approve_level) VALUES (?, ?, ?)",
        )
        .bind(id)
        .bind(owner)
        .bind(level)
        .execute(&pool)
        .await
        .expect("seed");
    }

    migrator.run(&pool).await.expect("remaining migrations");

    let rows: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT id, auto_approve_level FROM acp_sessions ORDER BY id")
            .fetch_all(&pool)
            .await
            .expect("read");
    let suggest = Some("suggest".to_owned());
    assert_eq!(
        rows,
        [
            ("edit".to_owned(), suggest.clone()),
            ("full".to_owned(), suggest.clone()),
            ("keep".to_owned(), suggest.clone()),
            ("legacy".to_owned(), suggest),
            ("none".to_owned(), None),
        ]
    );
}
