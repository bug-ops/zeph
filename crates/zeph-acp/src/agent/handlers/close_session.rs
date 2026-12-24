// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Handler for `session/close`.

use std::sync::Arc;

use agent_client_protocol as acp;

use crate::agent::ZephAcpAgentState;

/// Handle an ACP `session/close` request.
///
/// The session leaves the live set before this returns; draining its agent loop takes seconds,
/// so that part runs in a supervised task and the response follows it from a connection task, while
/// the dispatch loop keeps serving other sessions.
pub(crate) async fn handle_close_session(
    req: acp::v1::schema::CloseSessionRequest,
    responder: acp::v1::Responder<acp::v1::schema::CloseSessionResponse>,
    cx: acp::v1::ConnectionTo<acp::Client>,
    state: Arc<ZephAcpAgentState>,
) -> acp::Result<()> {
    let drain = state
        .begin_close_session(&req)
        .await
        .map(|closing| state.finish_close_session(closing));
    cx.spawn(async move {
        if let Some(drain) = drain {
            drain.await;
        }
        // Never returns `Err`: that would tear down the whole connection (`ConnectionTo::spawn`).
        if let Err(e) = responder.respond(acp::v1::schema::CloseSessionResponse::default()) {
            tracing::debug!(error = %e, "failed to send session/close response");
        }
        Ok(())
    })
}
