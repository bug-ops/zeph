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

/// The time to give up on a graceful shutdown that an unfinished request holds open:
/// [`HTTP_DRAIN_TIMEOUT`] after `drained` completed, and never before `stopping` fired.
///
/// `drained` is what the open requests wait for, such as the agent connections of an ACP server
/// (#7504). It is waited for `max_drain` at most. A server with nothing to drain passes a
/// completed future.
#[cfg(any(feature = "acp-http", feature = "session"))]
pub(crate) async fn drain_deadline(
    stopping: &CancellationToken,
    drained: impl Future<Output = ()>,
    max_drain: std::time::Duration,
) {
    stopping.cancelled().await;
    if tokio::time::timeout(max_drain, drained).await.is_err() {
        tracing::warn!("connections did not drain in time");
    }
    tokio::time::sleep(HTTP_DRAIN_TIMEOUT).await;
    tracing::warn!("requests still open after the stop, closing the HTTP server");
}

/// The graceful-shutdown future of an ACP HTTP server: completes once `stopping` fired and every
/// agent connection has drained. Until then the client still posts the replies the drain asks
/// for, such as to `terminal/kill` (#7480). `drained` is cancelled at that point, for
/// [`drain_deadline`].
#[cfg(feature = "acp-http")]
pub(crate) async fn acp_drained(
    state: zeph_acp::AcpHttpState,
    stopping: CancellationToken,
    drained: CancellationToken,
) {
    let _drained = drained.drop_guard();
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

#[cfg(all(test, any(feature = "acp-http", feature = "session")))]
mod drain_tests {
    use std::time::Duration;

    use tokio::time::Instant;

    use super::*;

    const MAX_DRAIN: Duration = Duration::from_secs(35);

    /// How long after the stop the deadline completes when the drain takes `drain`.
    async fn deadline_after(drain: Option<Duration>) -> Duration {
        let stopping = CancellationToken::new();
        let drained = async move {
            match drain {
                Some(drain) => tokio::time::sleep(drain).await,
                None => std::future::pending().await,
            }
        };
        let started = Instant::now();
        stopping.cancel();
        drain_deadline(&stopping, drained, MAX_DRAIN).await;
        started.elapsed()
    }

    /// #7504: a drain longer than the request timeout is not cut.
    #[tokio::test(start_paused = true)]
    async fn the_listener_outlives_a_long_drain() {
        let long = Duration::from_secs(30);
        assert_eq!(deadline_after(Some(long)).await, long + HTTP_DRAIN_TIMEOUT);
    }

    #[tokio::test(start_paused = true)]
    async fn a_drained_server_only_waits_for_its_requests() {
        assert_eq!(
            deadline_after(Some(Duration::ZERO)).await,
            HTTP_DRAIN_TIMEOUT
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_stuck_drain_is_given_up_at_its_limit() {
        assert_eq!(deadline_after(None).await, MAX_DRAIN + HTTP_DRAIN_TIMEOUT);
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
