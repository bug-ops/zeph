// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Process termination signals of the server modes, which shut their sessions down before exiting.

use tokio_util::sync::CancellationToken;

/// Waits for SIGTERM (Unix) or Ctrl-C, whichever arrives first.
pub(crate) async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        let Ok(mut term) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        else {
            tracing::warn!("failed to install SIGTERM handler; only Ctrl-C will trigger shutdown");
            let _ = tokio::signal::ctrl_c().await;
            return;
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// How long a stopped HTTP server may take to finish its open requests.
#[cfg(any(feature = "acp-http", feature = "session"))]
const HTTP_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Completes [`HTTP_DRAIN_TIMEOUT`] after `stopping` fired: the time to give up on a graceful
/// shutdown that an unfinished request holds open.
#[cfg(any(feature = "acp-http", feature = "session"))]
pub(crate) async fn drain_deadline(stopping: &CancellationToken) {
    stopping.cancelled().await;
    tokio::time::sleep(HTTP_DRAIN_TIMEOUT).await;
    tracing::warn!("requests still open after the stop, closing the HTTP server");
}

/// The graceful-shutdown future of an ACP HTTP server: completes once `stopping` fired and every
/// agent connection has drained. Until then the client still posts the replies the drain asks
/// for, such as to `terminal/kill` (#7480).
#[cfg(feature = "acp-http")]
pub(crate) async fn acp_drained(state: zeph_acp::AcpHttpState, stopping: CancellationToken) {
    stopping.cancelled().await;
    state.shutdown_connections().await;
}

/// Completes on a SIGTERM or Ctrl-C sent after `stopping` fired: the request to stop waiting
/// for the shutdown.
#[cfg(feature = "session")]
pub(crate) async fn signal_after(stopping: &CancellationToken) {
    stopping.cancelled().await;
    wait_for_shutdown_signal().await;
    tracing::warn!("second shutdown signal, exiting at once");
}

/// Run the server built by `server`, cancelling its token on SIGTERM or Ctrl-C so that it shuts
/// down and returns by itself.
///
/// `None` when a second signal arrives before it has returned: the caller must then exit at
/// once, without waiting for the sessions to be saved.
#[cfg(feature = "acp")]
pub(crate) async fn run_until_signal<F: Future>(
    server: impl FnOnce(CancellationToken) -> F,
) -> Option<F::Output> {
    run_until(wait_for_shutdown_signal, server).await
}

#[cfg(feature = "acp")]
async fn run_until<S: Future<Output = ()>, F: Future>(
    signal: impl Fn() -> S,
    server: impl FnOnce(CancellationToken) -> F,
) -> Option<F::Output> {
    let shutdown = CancellationToken::new();
    let server = server(shutdown.clone());
    let signals = async {
        signal().await;
        tracing::info!("shutdown signal received, closing ACP sessions");
        shutdown.cancel();
        signal().await;
        tracing::warn!("second shutdown signal, exiting at once");
    };
    tokio::select! {
        output = server => Some(output),
        () = signals => None,
    }
}

#[cfg(all(test, feature = "acp"))]
mod tests {
    use tokio::sync::Notify;

    use super::*;

    /// #7453: a shutdown that does not end can be cut short by signalling again.
    #[tokio::test]
    async fn a_second_signal_gives_up_on_a_stuck_server() {
        let signal = Notify::new();
        let stopping = Notify::new();
        let server = run_until(
            || signal.notified(),
            |shutdown| async {
                shutdown.cancelled_owned().await;
                stopping.notify_one();
                std::future::pending::<()>().await;
            },
        );
        let operator = async {
            signal.notify_one();
            stopping.notified().await;
            signal.notify_one();
        };

        let (outcome, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(server, operator)
        })
        .await
        .expect("the second signal must end the wait");

        assert!(outcome.is_none());
    }
}
