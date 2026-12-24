// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Handler for `session/delete`.

use std::sync::Arc;

use agent_client_protocol as acp;

use crate::agent::ZephAcpAgentState;
use crate::custom;

/// Handle an ACP `session/delete` request.
///
/// The session leaves the live set before this returns; stopping its agent takes seconds, so that
/// part and the store delete run in a supervised task and the response follows them.
pub(crate) async fn handle_delete_session(
    req: acp::v1::schema::DeleteSessionRequest,
    responder: acp::v1::Responder<acp::v1::schema::DeleteSessionResponse>,
    cx: acp::v1::ConnectionTo<acp::Client>,
    state: Arc<ZephAcpAgentState>,
) -> acp::Result<()> {
    let deleting = state.begin_delete_session(&req)?;
    let delete = state.finish_delete_session(deleting);
    cx.spawn(async move {
        let deleted = delete.await;
        answer(
            responder,
            deleted.map(|_| acp::v1::schema::DeleteSessionResponse::default()),
        );
        Ok(())
    })
}

/// Handle the deprecated `_session/delete` extension request: the removal of
/// [`handle_delete_session`], answered with `{"deleted": bool}`.
pub(crate) fn handle_ext_session_delete(
    params: serde_json::Value,
    responder: acp::v1::Responder<serde_json::Value>,
    cx: &acp::v1::ConnectionTo<acp::Client>,
    state: &ZephAcpAgentState,
) -> acp::Result<()> {
    tracing::warn!("_session/delete is deprecated, use session/delete instead");
    let begun = custom::parse_session_delete(params).and_then(|session_id| {
        state.begin_delete_session(&acp::v1::schema::DeleteSessionRequest::new(session_id))
    });
    let deleting = match begun {
        Ok(deleting) => deleting,
        Err(e) => return responder.respond_with_error(e),
    };
    let delete = state.finish_delete_session(deleting);
    cx.spawn(async move {
        // A store failure is logged by the delete itself and answered as "not deleted".
        let deleted = delete.await.unwrap_or(false);
        answer(
            responder,
            Ok(serde_json::json!(custom::SessionDeleteResponse { deleted })),
        );
        Ok(())
    })
}

/// Respond from a connection task. A failed send is only logged: an `Err` from the task would tear
/// down the whole connection (`ConnectionTo::spawn`).
fn answer<T: acp::JsonRpcResponse>(responder: acp::v1::Responder<T>, result: acp::Result<T>) {
    let sent = match result {
        Ok(response) => responder.respond(response),
        Err(e) => responder.respond_with_error(e),
    };
    if let Err(e) = sent {
        tracing::debug!(error = %e, "failed to send session delete response");
    }
}
