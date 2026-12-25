// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The stdio transport of a server process that does not outlive its owner.

use rmcp::service::{RoleClient, RxJsonRpcMessage, TxJsonRpcMessage};
use rmcp::transport::{TokioChildProcess, Transport};

/// A [`TokioChildProcess`] whose process group is killed synchronously when it is dropped.
///
/// rmcp kills a dropped child from a spawned task, which never runs when the drop happens because
/// the runtime is shutting down, so the server would outlive the process that started it (#7474).
pub(crate) struct ServerProcess(Option<TokioChildProcess>);

impl ServerProcess {
    pub(crate) fn new(process: TokioChildProcess) -> Self {
        Self(Some(process))
    }
}

impl Transport<RoleClient> for ServerProcess {
    type Error = std::io::Error;

    fn send(
        &mut self,
        item: TxJsonRpcMessage<RoleClient>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        let send = self.0.as_mut().map(|process| process.send(item));
        async move {
            match send {
                Some(send) => send.await,
                None => Err(std::io::ErrorKind::NotConnected.into()),
            }
        }
    }

    async fn receive(&mut self) -> Option<RxJsonRpcMessage<RoleClient>> {
        self.0.as_mut()?.receive().await
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        match self.0.as_mut() {
            Some(process) => process.close().await,
            None => Ok(()),
        }
    }
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        // `into_inner` yields nothing once a graceful shutdown has seen the child exit.
        if let Some(mut child) = self.0.take().and_then(TokioChildProcess::into_inner)
            && let Err(e) = child.start_kill()
        {
            tracing::debug!(error = %e, "failed to kill a dropped MCP server process");
        }
    }
}
