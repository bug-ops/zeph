// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The release of what an entry point started, before the process exits.

use std::sync::Arc;
use std::time::Duration;

use zeph_common::TaskSupervisor;
use zeph_mcp::McpManager;
use zeph_tools::AuditLogger;

const AUDIT_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);

/// Releases what an entry point started, in the order that loses nothing: MCP servers while the
/// runtime still runs (#2693), then the supervised tasks, then the audit entries those tasks
/// queued while they stopped (#7459).
///
/// Every entry point calls this on its way out, so that neither MCP child processes nor the
/// audit entries of running background shells are left behind (#7473, #7474).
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
