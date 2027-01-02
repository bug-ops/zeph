// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Acceptance tests for #7619: a network client cannot exceed `[acp] network_auto_approve`.

#![recursion_limit = "256"]

mod ceiling_common;

use ceiling_common::{Session, auto_approve, offered, serve};
use zeph_config::AcpAutoApproveLevel::{AutoEdit, FullAuto, Suggest};

#[tokio::test(flavor = "current_thread")]
async fn serve_connection_offers_and_accepts_only_levels_up_to_the_ceiling() {
    let db = ceiling_common::Db::new();
    for (ceiling, allowed, refused) in [
        (Suggest, vec!["suggest"], vec!["auto-edit", "full-auto"]),
        (AutoEdit, vec!["suggest", "auto-edit"], vec!["full-auto"]),
        (FullAuto, vec!["suggest", "auto-edit", "full-auto"], vec![]),
    ] {
        serve(&db, ceiling, async |cx, cwd| {
            let session = Session::new(&cx, &cwd).await;
            assert_eq!(
                offered(&session.options, "auto_approve"),
                allowed,
                "{ceiling:?}"
            );
            for value in &refused {
                assert!(
                    session.set(&cx, "auto_approve", value).await.is_err(),
                    "{value}"
                );
            }
            for value in &allowed {
                let options = session
                    .set(&cx, "auto_approve", value)
                    .await
                    .expect("allowed");
                assert_eq!(auto_approve(&options), *value);
            }
        })
        .await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn load_session_lowers_an_inherited_level_to_the_ceiling() {
    let db = ceiling_common::Db::new();
    let mut id = None;
    serve(&db, FullAuto, async |cx, cwd| {
        let session = Session::new(&cx, &cwd).await;
        session
            .set(&cx, "auto_approve", "full-auto")
            .await
            .expect("allowed");
        session.close(&cx).await;
        id = Some(session.id);
    })
    .await;
    let id = id.expect("session created");
    serve(&db, AutoEdit, async |cx, cwd| {
        assert_eq!(
            auto_approve(&ceiling_common::query(&cx, &cwd, &id).await),
            "auto-edit",
            "session/options reports what a load restores"
        );
        assert_eq!(
            auto_approve(&ceiling_common::load(&cx, &cwd, &id, None).await),
            "auto-edit"
        );
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn load_session_ignores_an_initial_level_above_the_ceiling() {
    let db = ceiling_common::Db::new();
    serve(&db, AutoEdit, async |cx, cwd| {
        let session = Session::new(&cx, &cwd).await;
        let options =
            ceiling_common::load(&cx, &cwd, &session.id, Some(("auto_approve", "full-auto"))).await;
        assert_eq!(auto_approve(&options), "suggest");
    })
    .await;
}
