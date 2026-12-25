// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! How a process stops: the signals a CLI or TUI session stops on, and the release of what an
//! entry point started before the process exits.
//!
//! A signal travels up to `main`, which drops the runtime and only then ends the process, so that
//! every child process still alive is killed by its owner's `Drop` (#7495). A watcher task that
//! receives the signal ends the process itself only when `run` cannot or does not do so in time.

use std::fmt::Arguments;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use zeph_common::TaskSupervisor;
use zeph_mcp::McpManager;
use zeph_tools::AuditLogger;

use crate::tracing_init::TracingGuards;
#[cfg(feature = "tui")]
use crate::tui_bridge::TuiStopper;

const AUDIT_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);

/// How long the supervised tasks of a CLI or TUI session may take to stop.
const TASK_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

/// Time for stopping the TUI, dropping the session and flushing the traces, on top of the release
/// steps.
const RELEASE_MARGIN: Duration = Duration::from_secs(5);

/// The longest a stop waits for an acknowledged release before the process is ended without it.
const RELEASE_DEADLINE: Duration = Duration::from_secs(
    McpManager::SHUTDOWN_TIMEOUT.as_secs()
        + TASK_SHUTDOWN_TIMEOUT.as_secs()
        + AUDIT_FLUSH_TIMEOUT.as_secs()
        + RELEASE_MARGIN.as_secs(),
);

/// How long `run` may take to react to a stop: a session blocked in synchronous code, such as a
/// prompt waiting for input, never does.
const STOP_ACK_TIMEOUT: Duration = Duration::from_secs(2);

/// A signal that stops a CLI or TUI session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StopSignal {
    /// `SIGTERM`.
    #[cfg(unix)]
    Terminate,
    /// `SIGHUP`: the terminal is gone.
    #[cfg(unix)]
    Hangup,
    /// Ctrl-C pressed while the session was still starting.
    Interrupt,
}

impl StopSignal {
    /// Restores the terminal and ends the process: by the signal itself, so that a supervisor
    /// sees it died of it, or with status 130 for Ctrl-C.
    ///
    /// Runs no destructors: the caller has either dropped the runtime or given up on it.
    pub(crate) fn end_process(self) -> ! {
        restore_terminal();
        let code = match self {
            #[cfg(unix)]
            Self::Terminate => reraise(signal_hook::consts::SIGTERM),
            #[cfg(unix)]
            Self::Hangup => reraise(signal_hook::consts::SIGHUP),
            Self::Interrupt => 130,
        };
        std::process::exit(code)
    }
}

/// Dies by `signal`; returns the conventional exit code if that fails.
#[cfg(unix)]
fn reraise(signal: i32) -> i32 {
    if let Err(e) = signal_hook::low_level::emulate_default_handler(signal) {
        warn_to_stderr(format_args!("failed to re-raise signal {signal}: {e}"));
    }
    128 + signal
}

/// Ending a process by hand runs no destructors, so the raw mode and alternate screen are left
/// here.
fn restore_terminal() {
    #[cfg(feature = "tui")]
    zeph_tui::restore_terminal_on_exit();
    if let Err(e) = zeph_channels::restore_terminal_mode() {
        warn_to_stderr(format_args!("failed to restore the terminal: {e}"));
    }
}

/// Writes a warning of the exit path to stderr, which may be gone.
pub(crate) fn warn_to_stderr(message: Arguments<'_>) {
    zeph_channels::console::err_line(format_args!("[zeph] {message}"));
}

/// The channel between the tasks that receive stop signals and `run`.
pub(crate) fn stop_channel() -> (StopPublisher, StopListener) {
    let signal = watch::Sender::new(None);
    let acknowledged = CancellationToken::new();
    let listener = StopListener {
        signal: signal.subscribe(),
        acknowledged: acknowledged.clone(),
    };
    (
        StopPublisher {
            signal,
            acknowledged,
        },
        listener,
    )
}

/// The side of a task that receives a stop signal.
#[derive(Clone)]
pub(crate) struct StopPublisher {
    signal: watch::Sender<Option<StopSignal>>,
    acknowledged: CancellationToken,
}

/// Why the receiver of a signal has to end the process itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GiveUp {
    /// `run` did not react.
    Unacknowledged,
    /// The stop was requested again.
    SecondSignal,
    /// The release did not finish in time.
    Deadline,
}

impl StopPublisher {
    /// Hands `signal` to `run`, which releases and leaves ending the process to `main`.
    ///
    /// Returns only when the caller has to end the process itself; `second` completes when the
    /// stop is requested again. A signal published earlier is not replaced.
    pub(crate) async fn escalate(
        &self,
        signal: StopSignal,
        second: impl Future<Output = ()>,
    ) -> GiveUp {
        self.signal.send_if_modified(|slot| {
            let first = slot.is_none();
            slot.get_or_insert(signal);
            first
        });
        tokio::pin!(second);
        tokio::select! {
            () = &mut second => return GiveUp::SecondSignal,
            () = self.acknowledged.cancelled() => {}
            () = tokio::time::sleep(STOP_ACK_TIMEOUT) => return GiveUp::Unacknowledged,
        }
        tokio::select! {
            () = second => GiveUp::SecondSignal,
            () = tokio::time::sleep(RELEASE_DEADLINE) => GiveUp::Deadline,
        }
    }
}

/// The side of `run`.
pub(crate) struct StopListener {
    signal: watch::Receiver<Option<StopSignal>>,
    acknowledged: CancellationToken,
}

impl StopListener {
    /// Waits for a stop. Pends forever once no publisher is left, because then nothing watches
    /// for signals.
    async fn requested(&mut self) -> StopSignal {
        let published = self
            .signal
            .wait_for(Option::is_some)
            .await
            .ok()
            .and_then(|slot| *slot);
        match published {
            Some(signal) => signal,
            None => std::future::pending().await,
        }
    }

    fn published(&self) -> Option<StopSignal> {
        *self.signal.borrow()
    }
}

/// How `run` ended, for `main` to act on once the runtime is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunEnd {
    /// The session ended by itself.
    Finished,
    /// A signal stopped it: `main` ends the process by it.
    Signalled(StopSignal),
}

/// What a session registered for release. An empty slot is skipped.
#[derive(Default)]
pub(crate) struct ExitResources {
    tracing: Option<TracingGuards>,
    supervisor: Option<TaskSupervisor>,
    audit_logger: Option<Arc<AuditLogger>>,
    mcp: Option<Arc<McpManager>>,
    oauth: Option<tokio::task::AbortHandle>,
    #[cfg(feature = "tui")]
    tui: Option<TuiStopper>,
}

impl ExitResources {
    /// Keeps the tracing writers alive until after the release, so that it is logged.
    pub(crate) fn hold_tracing(&mut self, guards: TracingGuards) {
        self.tracing = Some(guards);
    }

    pub(crate) fn hold_supervisor(&mut self, supervisor: TaskSupervisor) {
        self.supervisor = Some(supervisor);
    }

    pub(crate) fn hold_tools(
        &mut self,
        mcp: Arc<McpManager>,
        audit_logger: Option<Arc<AuditLogger>>,
    ) {
        self.mcp = Some(mcp);
        self.audit_logger = audit_logger;
    }

    /// The TUI, stopped before anything else: a dropped session no longer serves what is typed.
    #[cfg(feature = "tui")]
    pub(crate) fn hold_tui(&mut self, tui: TuiStopper) {
        self.tui = Some(tui);
    }

    /// The deferred OAuth connect, aborted before the MCP teardown so that they do not race.
    pub(crate) fn hold_oauth_task(&mut self, task: tokio::task::AbortHandle) {
        self.oauth = Some(task);
    }

    /// Releases everything but the tracing writers. A second call does nothing.
    pub(crate) async fn release(&mut self) {
        #[cfg(feature = "tui")]
        if let Some(tui) = self.tui.take() {
            tui.stop().await;
        }
        if let Some(oauth) = self.oauth.take() {
            oauth.abort();
        }
        release(
            self.mcp.take().as_deref(),
            self.supervisor.take().as_ref(),
            TASK_SHUTDOWN_TIMEOUT,
            self.audit_logger.take().as_ref(),
        )
        .await;
    }

    /// Flushes the tracing writers and exits, for a command that sets its own exit status.
    ///
    /// `std::process::exit` runs no destructors, so the log and trace files would be truncated
    /// without the flush (#6696).
    pub(crate) fn exit(&mut self, code: i32) -> ! {
        drop(self.tracing.take());
        std::process::exit(code)
    }
}

/// Runs `session` until it ends by itself or a stop is requested, which drops it. Whatever the
/// outcome, what it registered is released and the tracing writers are flushed.
///
/// A stop wins over the session's own result, also when the session ended first: a closed
/// terminal ends the input as well as sending `SIGHUP`.
///
/// # Errors
///
/// Returns the error of a session that ended without a stop.
pub(crate) async fn run_until_stopped(
    mut stop: StopListener,
    session: impl AsyncFnOnce(&mut ExitResources) -> anyhow::Result<()>,
) -> anyhow::Result<RunEnd> {
    let mut resources = ExitResources::default();
    let outcome = {
        let mut session = Box::pin(session(&mut resources));
        tokio::select! {
            biased;
            signal = stop.requested() => Err(signal),
            outcome = &mut session => Ok(outcome),
        }
    };
    // The release is under way from here on, so a stop that arrives during it waits for it.
    stop.acknowledged.cancel();
    resources.release().await;
    drop(resources.tracing.take());

    let (result, signal) = match outcome {
        Ok(result) => (result, stop.published()),
        Err(signal) => (Ok(()), Some(signal)),
    };
    match signal {
        Some(signal) => {
            if let Err(e) = result {
                warn_to_stderr(format_args!("the session failed while stopping: {e:#}"));
            }
            Ok(RunEnd::Signalled(signal))
        }
        None => result.map(|()| RunEnd::Finished),
    }
}

/// Releases what an entry point started, in the order that loses nothing: MCP servers while the
/// runtime still runs (#2693), then the supervised tasks, then the audit entries those tasks
/// queued while they stopped (#7459).
///
/// Every entry point calls this on its way out, so that neither MCP child processes nor the
/// audit entries of running background shells are left behind (#7473, #7474).
#[tracing::instrument(name = "exit.release", skip_all)]
pub(crate) async fn release<'a>(
    mcp: Option<&McpManager>,
    supervisor: Option<&TaskSupervisor>,
    task_timeout: Duration,
    audit_loggers: impl IntoIterator<Item = &'a Arc<AuditLogger>>,
) {
    // The OAuth task goes first so that it does not race with the MCP teardown.
    #[cfg(any(feature = "a2a", feature = "acp"))]
    if let Some(supervisor) = supervisor {
        supervisor.abort(crate::agent_setup::MCP_OAUTH_TASK);
    }
    if let Some(mcp) = mcp {
        mcp.shutdown_all_shared().await;
    }
    if let Some(supervisor) = supervisor {
        supervisor.shutdown_all(task_timeout).await;
    }
    for logger in audit_loggers {
        if tokio::time::timeout(AUDIT_FLUSH_TIMEOUT, logger.flush())
            .await
            .is_err()
        {
            tracing::warn!("audit log flush timed out on exit");
        }
    }
}

#[cfg(test)]
mod tests {
    use zeph_tools::executor::ToolExecutor as _;

    use super::*;
    use crate::agent_setup::execution_fixture::bash_call;

    /// A supervisor with a task that runs until it is cancelled.
    fn busy_supervisor() -> (TaskSupervisor, CancellationToken) {
        let cancel = CancellationToken::new();
        let supervisor = TaskSupervisor::new(cancel.clone());
        supervisor.spawn_oneshot(Arc::from("parked"), std::future::pending::<()>);
        (supervisor, cancel)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_stop_drops_the_session_and_releases_what_it_registered() {
        let (publisher, listener) = stop_channel();
        let (supervisor, cancelled) = busy_supervisor();
        let dropped = CancellationToken::new();
        let guard = dropped.clone().drop_guard();
        let registered = CancellationToken::new();
        let holds = registered.clone();

        let run = run_until_stopped(listener, async move |resources| {
            let _guard = guard;
            resources.hold_supervisor(supervisor);
            holds.cancel();
            std::future::pending().await
        });
        let stop = async {
            registered.cancelled().await;
            publisher
                .escalate(StopSignal::Terminate, std::future::pending())
                .await
        };
        tokio::select! {
            ended = run => assert_eq!(ended.unwrap(), RunEnd::Signalled(StopSignal::Terminate)),
            why = stop => panic!("the process was given up: {why:?}"),
        }

        assert!(dropped.is_cancelled());
        assert!(cancelled.is_cancelled());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_signal_wins_over_the_result_of_a_session_that_ended_first() {
        let (publisher, listener) = stop_channel();

        let ended = run_until_stopped(listener, async |_| {
            publisher.signal.send_replace(Some(StopSignal::Hangup));
            anyhow::bail!("input ended")
        })
        .await;

        assert_eq!(ended.unwrap(), RunEnd::Signalled(StopSignal::Hangup));
    }

    #[cfg(all(unix, feature = "tui"))]
    #[tokio::test]
    async fn a_stop_ends_the_tui_before_anything_is_released() {
        let (publisher, listener) = stop_channel();
        let (supervisor, released) = busy_supervisor();
        let (agent_tx, mut agent_rx) = tokio::sync::mpsc::channel(1);
        let exited = CancellationToken::new();
        let stopper = TuiStopper::new(agent_tx, exited.clone());
        let registered = CancellationToken::new();
        let holds = registered.clone();

        let run = run_until_stopped(listener, async move |resources| {
            resources.hold_supervisor(supervisor);
            resources.hold_tui(stopper);
            holds.cancel();
            std::future::pending().await
        });
        let tui = async {
            let event = agent_rx.recv().await;
            assert!(matches!(event, Some(zeph_tui::AgentEvent::Shutdown)));
            assert!(!released.is_cancelled(), "released while the TUI ran");
            exited.cancel();
        };
        let stop = async {
            registered.cancelled().await;
            publisher
                .escalate(StopSignal::Terminate, std::future::pending())
                .await
        };
        tokio::select! {
            why = stop => panic!("the process was given up: {why:?}"),
            (ended, ()) = async { tokio::join!(run, tui) } => {
                assert_eq!(ended.unwrap(), RunEnd::Signalled(StopSignal::Terminate));
            }
        }

        assert!(released.is_cancelled());
    }

    #[tokio::test]
    async fn without_a_publisher_the_session_runs_to_its_end() {
        let (publisher, listener) = stop_channel();
        drop(publisher);

        let ended = run_until_stopped(listener, async |_| {
            tokio::task::yield_now().await;
            Ok(())
        })
        .await;

        assert_eq!(ended.unwrap(), RunEnd::Finished);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_stop_during_the_release_is_acknowledged_and_reported() {
        let (publisher, listener) = stop_channel();
        let (supervisor, cancelled) = busy_supervisor();

        let run = run_until_stopped(listener, async move |resources| {
            resources.hold_supervisor(supervisor);
            Ok(())
        });
        let stop = async {
            cancelled.cancelled().await;
            publisher
                .escalate(StopSignal::Terminate, std::future::pending())
                .await
        };
        tokio::select! {
            biased;
            why = stop => panic!("the process was given up: {why:?}"),
            ended = run => assert_eq!(ended.unwrap(), RunEnd::Signalled(StopSignal::Terminate)),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_unacknowledged_stop_is_given_up() {
        let (publisher, _listener) = stop_channel();
        let started = tokio::time::Instant::now();

        let why = publisher
            .escalate(StopSignal::Interrupt, std::future::pending())
            .await;

        assert_eq!(why, GiveUp::Unacknowledged);
        assert_eq!(started.elapsed(), STOP_ACK_TIMEOUT);
    }

    #[tokio::test(start_paused = true)]
    async fn an_acknowledged_stop_is_given_up_at_the_deadline() {
        let (publisher, listener) = stop_channel();
        listener.acknowledged.cancel();
        let started = tokio::time::Instant::now();

        let why = publisher
            .escalate(StopSignal::Interrupt, std::future::pending())
            .await;

        assert_eq!(why, GiveUp::Deadline);
        assert_eq!(started.elapsed(), RELEASE_DEADLINE);
    }

    #[tokio::test]
    async fn a_second_signal_is_given_up_at_once() {
        let (publisher, _listener) = stop_channel();

        let why = publisher
            .escalate(StopSignal::Interrupt, std::future::ready(()))
            .await;

        assert_eq!(why, GiveUp::SecondSignal);
    }

    /// #7473: a background run that is still alive at exit is recorded as `cancelled`.
    #[tokio::test]
    async fn release_records_the_background_runs_it_stops() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("audit.jsonl");
        let logger = Arc::new(
            AuditLogger::from_config(
                &zeph_config::tools::AuditConfig {
                    destination: zeph_config::AuditDestination::File(log.clone()),
                    ..Default::default()
                },
                false,
            )
            .await
            .unwrap(),
        );
        let supervisor = TaskSupervisor::new(tokio_util::sync::CancellationToken::new());
        let shell = zeph_tools::ShellExecutor::new(&zeph_tools::ShellConfig::default())
            .with_permissions(
                zeph_tools::PermissionPolicy::default()
                    .with_autonomy(zeph_tools::AutonomyLevel::Full),
            )
            .with_audit(Arc::clone(&logger))
            .with_task_supervisor(supervisor.clone());
        let mut call = bash_call("sleep 30");
        call.params.insert("background".into(), true.into());
        shell.execute_tool_call(&call).await.unwrap();

        release(None, Some(&supervisor), Duration::from_secs(10), [&logger]).await;

        let entries = std::fs::read_to_string(&log).unwrap();
        assert!(
            entries
                .lines()
                .any(|line| line.contains("sleep 30") && line.contains("cancelled")),
            "the stopped run has no audit entry: {entries}"
        );
    }
}
