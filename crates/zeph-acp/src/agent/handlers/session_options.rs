// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Handler for `session/options`.

use std::sync::Arc;

use agent_client_protocol as acp;

use crate::agent::ZephAcpAgentState;

/// Handle an ACP `session/options` request.
pub(crate) async fn handle_session_options(
    req: acp::v1::schema::SessionOptionsRequest,
    responder: acp::v1::Responder<acp::v1::schema::SessionOptionsResponse>,
    _cx: acp::v1::ConnectionTo<acp::Client>,
    state: Arc<ZephAcpAgentState>,
) -> acp::Result<()> {
    let resp = state.do_session_options(req).await?;
    responder.respond(resp)
}
