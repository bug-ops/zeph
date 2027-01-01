// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Per-session lifecycle of IDE-provided MCP servers.
//!
//! The IDE sends `mcpServers` in `session/new`, `session/load`, `session/fork` and
//! `session/resume`. Each server is registered on the shared [`McpManager`] under an id scoped to
//! the session, so two sessions that name the same server never collide, and is released when the
//! session's [`IdeMcpLease`] is dropped (close, delete, idle reaping, LRU eviction).
//!
//! The stdio connection registers every server of a request. Every other connection registers only
//! the servers with an `[acp.ide_mcp]` operator grant.
//!
//! Release is asynchronous (`Drop` cannot await), so the scoped id of a session that is closed and
//! immediately loaded again can still have a release queued while the new session attaches. Every
//! attach therefore takes ownership of its ids first, and a queued release only removes a server
//! while the lease that registered it is still the owner.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use agent_client_protocol as acp;
use futures::stream::FuturesUnordered;
use futures::{FutureExt as _, StreamExt as _};
use parking_lot::Mutex as SyncMutex;
use tokio::sync::{Mutex, RwLock, mpsc, oneshot};
use tracing::Instrument as _;
use zeph_common::task_supervisor::{RestartPolicy, TaskDescriptor};
use zeph_common::types::McpServerId;
use zeph_mcp::{McpError, McpManager, McpTool, ServerEntry};

use crate::mcp_bridge::acp_mcp_servers_to_entries;

use super::ZephAcpAgentState;
use super::mcp_ext::McpServerChanges;

/// Registration surface of the MCP manager that the IDE lease protocol needs.
///
/// A trait only so the ownership and release protocol can be tested against a fake host; the one
/// production implementation is [`McpManager`].
trait IdeMcpHost: Sync {
    fn add_server(
        &self,
        entry: &ServerEntry,
    ) -> impl Future<Output = Result<Vec<McpTool>, McpError>> + Send;

    fn remove_server(&self, server_id: &str) -> impl Future<Output = Result<(), McpError>> + Send;
}

impl IdeMcpHost for McpManager {
    fn add_server(
        &self,
        entry: &ServerEntry,
    ) -> impl Future<Output = Result<Vec<McpTool>, McpError>> + Send {
        McpManager::add_server(self, entry)
    }

    fn remove_server(&self, server_id: &str) -> impl Future<Output = Result<(), McpError>> + Send {
        McpManager::remove_server(self, server_id)
    }
}

/// Longest a closing connection waits for the releases still queued.
const RELEASE_FLUSH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Number of leading session-id characters that scope an IDE server id.
const SESSION_SUFFIX_CHARS: usize = 8;

/// Identity of one attach, used to tell a current owner from a stale release.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LeaseId(u64);

/// A queued release: the ids one lease registered.
#[derive(Debug)]
struct ReleaseRequest {
    lease: LeaseId,
    servers: Vec<McpServerId>,
}

/// Work item of the release task.
#[derive(Debug)]
enum ReleaseCommand {
    Release(ReleaseRequest),
    /// Answered once every release queued before it has run.
    Flush(oneshot::Sender<()>),
}

/// Drop guard that releases the IDE servers a session attached.
///
/// Held by the session entry; dropping it queues a release that the supervised
/// `acp_ide_mcp_release` task executes, skipping ids that a newer lease has since taken over.
#[derive(Debug)]
pub(crate) struct IdeMcpLease {
    id: LeaseId,
    servers: Vec<McpServerId>,
    release_tx: mpsc::UnboundedSender<ReleaseCommand>,
}

impl Drop for IdeMcpLease {
    fn drop(&mut self) {
        if self.servers.is_empty() {
            return;
        }
        let request = ReleaseRequest {
            lease: self.id,
            servers: std::mem::take(&mut self.servers),
        };
        if self
            .release_tx
            .send(ReleaseCommand::Release(request))
            .is_err()
        {
            tracing::debug!("IDE MCP release dropped: release task is gone");
        }
    }
}

/// Result of attaching a session's IDE servers.
pub(crate) struct IdeMcpAttachment {
    /// Guard that releases the servers; `None` when nothing was attached.
    pub(crate) lease: Option<IdeMcpLease>,
    /// Ids of the attached servers, including tool-less ones, so the session's tool scope admits
    /// them when they later publish tools.
    pub(crate) servers: Vec<McpServerId>,
}

impl IdeMcpAttachment {
    /// Hand the attached server ids to the session's [`AcpContext`](crate::AcpContext)
    /// and return the lease that releases the servers when the session ends.
    pub(crate) fn install(self, ctx: &mut crate::AcpContext) -> Option<IdeMcpLease> {
        ctx.ide_mcp_servers = self.servers;
        self.lease
    }

    fn empty() -> Self {
        Self {
            lease: None,
            servers: Vec::new(),
        }
    }
}

/// Ownership map and release queue for IDE servers on one ACP connection.
pub(crate) struct IdeMcpRegistry {
    // Attach holds it exclusively across `add_server`, every removal shared across
    // `remove_server`, so none overlaps an attach. Removals run concurrently, but the lock is
    // fair: a queued attach holds later removals behind a slow shutdown already in flight.
    attach_gate: RwLock<()>,
    owners: SyncMutex<HashMap<McpServerId, LeaseId>>,
    next_lease: AtomicU64,
    release_tx: mpsc::UnboundedSender<ReleaseCommand>,
    release_rx: Mutex<mpsc::UnboundedReceiver<ReleaseCommand>>,
    release_task_started: AtomicBool,
    /// Operator grants and cap (`[acp.ide_mcp]`). Held here, behind the registry's `Arc`, so the
    /// agent state and the connection futures built around it stay small.
    config: std::sync::Arc<zeph_config::AcpIdeMcpConfig>,
}

impl IdeMcpRegistry {
    pub(crate) fn new() -> Self {
        Self::with_config(std::sync::Arc::new(zeph_config::AcpIdeMcpConfig::default()))
    }

    pub(crate) fn with_config(config: std::sync::Arc<zeph_config::AcpIdeMcpConfig>) -> Self {
        let (release_tx, release_rx) = mpsc::unbounded_channel();
        Self {
            config,
            attach_gate: RwLock::new(()),
            owners: SyncMutex::new(HashMap::new()),
            next_lease: AtomicU64::new(0),
            release_tx,
            release_rx: Mutex::new(release_rx),
            release_task_started: AtomicBool::new(false),
        }
    }

    /// Register `entries` (already scoped) and return their tools plus the releasing lease.
    ///
    /// Takes ownership of each id before touching the manager. `ServerAlreadyConnected` means a
    /// release of an older lease is still queued, or its owner never released: this lease owns the
    /// id now, so the stale server is removed and registered once more. Any other failure skips
    /// that server.
    async fn attach(
        &self,
        manager: &impl IdeMcpHost,
        entries: Vec<ServerEntry>,
    ) -> IdeMcpAttachment {
        let lease = LeaseId(self.next_lease.fetch_add(1, Ordering::Relaxed));
        let gate = self.attach_gate.write().await;
        let mut attached = Vec::new();
        for entry in entries {
            let server_id = entry.id.clone();
            let may_recover = self
                .owners
                .lock()
                .insert(server_id.clone(), lease)
                .is_some();
            match add_with_recovery(manager, &entry, may_recover).await {
                Ok(server_tools) => {
                    tracing::debug!(
                        server_id = %server_id,
                        tools = server_tools.len(),
                        "IDE MCP server attached"
                    );
                    attached.push(server_id);
                }
                Err(e) => {
                    tracing::warn!(server_id = %server_id, error = %e, "failed to register IDE MCP server");
                    self.owners.lock().remove(&server_id);
                }
            }
        }
        drop(gate);
        let servers = attached.clone();
        let lease = (!attached.is_empty()).then(|| IdeMcpLease {
            id: lease,
            servers: attached,
            release_tx: self.release_tx.clone(),
        });
        IdeMcpAttachment { lease, servers }
    }

    /// Execute a queued release, removing its servers concurrently.
    async fn release(&self, manager: &impl IdeMcpHost, request: ReleaseRequest) {
        let lease = request.lease;
        futures::future::join_all(request.servers.into_iter().map(|server_id| async move {
            // A panic in one removal must not lose the others or end the release task.
            let outcome =
                std::panic::AssertUnwindSafe(self.release_server(manager, lease, server_id))
                    .catch_unwind()
                    .await;
            if outcome.is_err() {
                tracing::error!("IDE MCP release panicked; continuing with the others");
            }
        }))
        .await;
    }

    /// Remove `server_id`, unless a lease newer than `lease` has taken it over.
    async fn release_server(
        &self,
        manager: &impl IdeMcpHost,
        lease: LeaseId,
        server_id: McpServerId,
    ) {
        let _gate = self.attach_gate.read().await;
        {
            let mut owners = self.owners.lock();
            if owners.get(&server_id) != Some(&lease) {
                tracing::debug!(server_id = %server_id, "skipping stale IDE MCP release");
                return;
            }
            owners.remove(&server_id);
        }
        match manager.remove_server(server_id.as_str()).await {
            Ok(()) | Err(McpError::ServerNotFound { .. }) => {}
            Err(e) => {
                tracing::warn!(server_id = %server_id, error = %e, "failed to release IDE MCP server");
            }
        }
    }

    /// Wait until the releases queued so far have run. A no-op before the release task starts,
    /// because nothing can have been queued.
    pub(super) async fn flush_releases(&self) {
        if !self.release_task_started.load(Ordering::Acquire) {
            return;
        }
        let (done_tx, done_rx) = oneshot::channel();
        if self
            .release_tx
            .send(ReleaseCommand::Flush(done_tx))
            .is_err()
        {
            return;
        }
        if tokio::time::timeout(RELEASE_FLUSH_TIMEOUT, done_rx)
            .await
            .is_err()
        {
            tracing::warn!("queued IDE MCP releases did not finish on connection close");
        }
    }

    /// Run queued releases concurrently until `cancel` fires.
    async fn run_release_loop(
        &self,
        manager: &impl IdeMcpHost,
        cancel: tokio_util::sync::CancellationToken,
    ) {
        let mut rx = self.release_rx.lock().await;
        let mut releases = FuturesUnordered::new();
        let mut flushes: Vec<oneshot::Sender<()>> = Vec::new();
        loop {
            if releases.is_empty() {
                for done in flushes.drain(..) {
                    let _ = done.send(());
                }
            }
            tokio::select! {
                biased;
                () = cancel.cancelled() => break,
                command = rx.recv() => match command {
                    Some(ReleaseCommand::Release(request)) => releases.push(
                        self.release(manager, request)
                            .instrument(tracing::info_span!("acp.session.ide_mcp_release")),
                    ),
                    Some(ReleaseCommand::Flush(done)) => flushes.push(done),
                    None => break,
                },
                Some(()) = releases.next() => {}
            }
        }
    }
}

/// Register `entry`; when the id is already connected, replace it only if `may_recover`.
///
/// `may_recover` is true only when this connection's owner map already held the id, so a server
/// owned by another connection or configured by the operator is never removed.
async fn add_with_recovery(
    manager: &impl IdeMcpHost,
    entry: &ServerEntry,
    may_recover: bool,
) -> Result<Vec<McpTool>, McpError> {
    match manager.add_server(entry).await {
        Err(e @ McpError::ServerAlreadyConnected { .. }) if !may_recover => Err(e),
        Err(McpError::ServerAlreadyConnected { .. }) => {
            match manager.remove_server(entry.id.as_str()).await {
                Ok(()) | Err(McpError::ServerNotFound { .. }) => {}
                Err(e) => return Err(e),
            }
            manager.add_server(entry).await
        }
        other => other,
    }
}

/// Scope an IDE-chosen server id to a session: `"{ide_id}-{first 8 chars of session id}"`.
fn scoped_server_id(ide_id: &str, session_id: &str) -> McpServerId {
    let suffix: String = session_id.chars().take(SESSION_SUFFIX_CHARS).collect();
    McpServerId::from(format!("{ide_id}-{suffix}"))
}

/// Tools the operator allows for `entry`, or `None` (zero tools) when no grant applies.
///
/// A grant applies only when the raw IDE name has one **and** the transport matches it exactly:
/// the stdio `command` and `args`, or the HTTP/SSE `url`. For stdio the env keys left after the
/// bridge's blocklist must be a subset of the grant's `env_keys` (values are not pinned). Any
/// mismatch fails closed with a WARN. Grants never come from IDE-supplied `_meta`.
fn granted_allowlist(
    entry: &ServerEntry,
    grants: &zeph_config::AcpIdeMcpConfig,
) -> Option<Vec<String>> {
    use zeph_config::AcpIdeMcpTarget;
    use zeph_mcp::McpTransport;

    let name = entry.id.as_str();
    let grant = grants.servers.get(name)?;
    let matches = match (grant.target(), &entry.transport) {
        (
            AcpIdeMcpTarget::Stdio {
                command,
                args,
                env_keys,
            },
            McpTransport::Stdio {
                command: ide_command,
                args: ide_args,
                env,
            },
        ) => {
            command == ide_command
                && args == ide_args
                && env.keys().all(|key| env_keys.contains(key))
        }
        (AcpIdeMcpTarget::Http { url }, McpTransport::Http { url: ide_url, .. }) => url == ide_url,
        _ => false,
    };
    if matches {
        Some(grant.tools().to_vec())
    } else {
        tracing::warn!(
            server = %name,
            "IDE MCP server does not match its operator grant (transport, args or env keys)"
        );
        None
    }
}

/// Convert, de-duplicate by IDE id (first wins), apply grants and the per-session cap, and scope
/// the servers of one request.
///
/// Servers stay `Untrusted` and `allow_untrusted_without_allowlist` stays `false`, so a server
/// without a matching grant exposes zero tools. Unless `changes` is `Allowed`, such a server is
/// dropped before it takes a place under the cap.
fn scoped_entries(
    servers: &[acp::v1::schema::McpServer],
    session_id: &str,
    elicitation_default_timeout_secs: u64,
    grants: &zeph_config::AcpIdeMcpConfig,
    changes: McpServerChanges,
) -> Vec<ServerEntry> {
    let mut seen = HashSet::new();
    let mut entries: Vec<ServerEntry> = acp_mcp_servers_to_entries(
        servers,
        elicitation_default_timeout_secs,
    )
    .into_iter()
    .filter_map(|mut entry| {
        if !seen.insert(entry.id.clone()) {
            tracing::warn!(server_id = %entry.id, "duplicate IDE MCP server id in request ignored");
            return None;
        }
        entry.tool_allowlist = granted_allowlist(&entry, grants);
        if entry.tool_allowlist.is_none() && changes == McpServerChanges::Refused {
            tracing::warn!(
                server = %entry.id,
                "IDE MCP server without a matching operator grant is not connected"
            );
            return None;
        }
        entry.id = scoped_server_id(entry.id.as_str(), session_id);
        Some(entry)
    })
    .collect();
    let cap = grants.max_servers_per_session;
    if entries.len() > cap {
        tracing::warn!(
            requested = entries.len(),
            cap,
            dropped = entries.len() - cap,
            "IDE MCP servers exceed [acp.ide_mcp].max_servers_per_session; extra servers ignored"
        );
        entries.truncate(cap);
    }
    entries
}

impl ZephAcpAgentState {
    /// The entries this connection registers for the `servers` of one session.
    fn session_mcp_entries(
        &self,
        session_id: &str,
        servers: &[acp::v1::schema::McpServer],
    ) -> Vec<ServerEntry> {
        scoped_entries(
            servers,
            session_id,
            self.timeouts.elicitation_secs,
            &self.ide_mcp.config,
            self.mcp_server_changes,
        )
    }

    /// Register the IDE-provided `servers` of one session on the shared MCP manager.
    ///
    /// Shared by `session/new`, `session/load`, `session/fork` and `session/resume`. Ids are
    /// scoped to `session_id`; the returned lease releases them when the session entry is
    /// dropped. Returns an empty attachment when no MCP manager is configured.
    #[tracing::instrument(skip_all, name = "acp.session.ide_mcp_attach")]
    pub(crate) async fn attach_ide_mcp_servers(
        &self,
        session_id: &acp::v1::schema::SessionId,
        servers: &[acp::v1::schema::McpServer],
    ) -> IdeMcpAttachment {
        let Some(ref manager) = self.mcp_manager else {
            return IdeMcpAttachment::empty();
        };
        let entries = self.session_mcp_entries(&session_id.to_string(), servers);
        if entries.is_empty() {
            return IdeMcpAttachment::empty();
        }
        self.ensure_ide_mcp_release_task(manager);
        self.ide_mcp.attach(&**manager, entries).await
    }

    /// Start the supervised release drain on first use.
    fn ensure_ide_mcp_release_task(&self, manager: &std::sync::Arc<McpManager>) {
        if self
            .ide_mcp
            .release_task_started
            .swap(true, Ordering::AcqRel)
        {
            return;
        }
        let registry = std::sync::Arc::clone(&self.ide_mcp);
        let manager = std::sync::Arc::clone(manager);
        let cancel = self.reaper_cancel.clone();
        self.task_supervisor.spawn(TaskDescriptor {
            name: "acp_ide_mcp_release",
            restart: RestartPolicy::RunOnce,
            factory: move || {
                let registry = std::sync::Arc::clone(&registry);
                let manager = std::sync::Arc::clone(&manager);
                let cancel = cancel.clone();
                async move { registry.run_release_loop(&*manager, cancel).await }
            },
        });
    }
}

#[cfg(test)]
mod attachment_servers_tests;

#[cfg(test)]
mod grant_tests;

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;

    /// In-memory host: `connected` mirrors the manager's client map.
    #[derive(Default)]
    struct FakeHost {
        connected: SyncMutex<HashSet<String>>,
        failing: SyncMutex<HashSet<String>>,
        removed: SyncMutex<Vec<String>>,
        panic_on_remove: SyncMutex<HashSet<String>>,
        /// Passes before the id is freed.
        remove_delay: Duration,
        /// Passes after the id is freed, as the server process shuts down.
        shutdown_delay: Duration,
    }

    impl FakeHost {
        fn with_connected(ids: &[&str]) -> Self {
            let host = Self::default();
            host.connected
                .lock()
                .extend(ids.iter().map(|s| (*s).to_owned()));
            host
        }

        fn is_connected(&self, id: &str) -> bool {
            self.connected.lock().contains(id)
        }

        fn add(&self, entry: &ServerEntry) -> Result<Vec<McpTool>, McpError> {
            if self.failing.lock().contains(entry.id.as_str()) {
                return Err(McpError::ServerNotFound {
                    server_id: entry.id.to_string(),
                });
            }
            if !self.connected.lock().insert(entry.id.to_string()) {
                return Err(McpError::ServerAlreadyConnected {
                    server_id: entry.id.to_string(),
                });
            }
            Ok(vec![tool(entry.id.as_str())])
        }

        fn remove(&self, server_id: &str) -> Result<(), McpError> {
            assert!(
                !self.panic_on_remove.lock().contains(server_id),
                "scripted panic"
            );
            self.removed.lock().push(server_id.to_owned());
            if self.connected.lock().remove(server_id) {
                Ok(())
            } else {
                Err(McpError::ServerNotFound {
                    server_id: server_id.to_owned(),
                })
            }
        }
    }

    impl IdeMcpHost for FakeHost {
        fn add_server(
            &self,
            entry: &ServerEntry,
        ) -> impl Future<Output = Result<Vec<McpTool>, McpError>> + Send {
            std::future::ready(self.add(entry))
        }

        async fn remove_server(&self, server_id: &str) -> Result<(), McpError> {
            tokio::time::sleep(self.remove_delay).await;
            let result = self.remove(server_id);
            tokio::time::sleep(self.shutdown_delay).await;
            result
        }
    }

    /// Close a connection with one session per entry of `sessions`, holding those IDE servers,
    /// whose agents need `shutdown` to stop, while the release task runs against `host`. Calls
    /// `check` after `check_after`.
    async fn close_connection_with_leases(
        host: &FakeHost,
        sessions: &[&[&str]],
        shutdown: Duration,
        check_after: Duration,
        check: impl FnOnce(&FakeHost),
    ) {
        let spawner: crate::AgentSpawner = Arc::new(|_ch, _ctx, _session| Box::pin(async {}));
        let state = ZephAcpAgentState::new(spawner, 4, 1800, None);
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                for (index, ids) in sessions.iter().enumerate() {
                    let (mut channel, io) = crate::agent::session::session_channel(4);
                    let (notify_tx, notify_rx) = tokio::sync::mpsc::channel(4);
                    let mut session = ZephAcpAgentState::make_session_entry(
                        io,
                        Some("claude:opus".to_owned()),
                        std::path::PathBuf::from("."),
                        Arc::default(),
                        crate::agent::SessionConfigSeed {
                            thinking_enabled: false,
                            auto_approve_level: "manual".to_owned(),
                            temperature_preset: zeph_config::AcpTemperaturePreset::Balanced,
                        },
                        notify_tx,
                        notify_rx,
                    );
                    let agent_loop = tokio::task::spawn_local(async move {
                        use zeph_core::channel::Channel as _;
                        while matches!(channel.recv().await, Ok(Some(_))) {}
                        tokio::time::sleep(shutdown).await;
                    });
                    *session.agent_loop_handle.get_mut() = Some(agent_loop);
                    let entries = ids.iter().map(|id| entry(id)).collect();
                    session.ide_mcp_lease = state.ide_mcp.attach(host, entries).await.lease;
                    state.sessions.lock().insert(
                        acp::v1::schema::SessionId::new(format!("closing-{index}")),
                        session,
                    );
                }
                state
                    .ide_mcp
                    .release_task_started
                    .store(true, Ordering::Release);

                let close = async {
                    tokio::join!(state.close_connection(), async {
                        tokio::time::sleep(check_after).await;
                        check(host);
                    });
                };
                let cancel = tokio_util::sync::CancellationToken::new();
                tokio::select! {
                    () = state.ide_mcp.run_release_loop(host, cancel) => unreachable!(),
                    () = close => {}
                }
            })
            .await;
    }

    /// #7450: a reconnecting client attaches the same ids, so a closing connection releases them
    /// before its session drains end.
    #[tokio::test]
    async fn closing_connection_releases_ide_servers_before_the_drains_end() {
        let host = FakeHost::default();
        close_connection_with_leases(
            &host,
            &[&["a-1"]],
            Duration::from_secs(1),
            Duration::from_millis(300),
            |host| assert!(!host.is_connected("a-1"), "released while the agent drains"),
        )
        .await;
    }

    /// The per-connection runtime drops after `close_connection`, so it waits for the releases.
    #[tokio::test]
    async fn closing_connection_waits_for_a_slow_release() {
        let host = FakeHost {
            remove_delay: Duration::from_millis(300),
            ..FakeHost::default()
        };
        close_connection_with_leases(&host, &[&["a-1"]], Duration::ZERO, Duration::ZERO, |_| {})
            .await;
        assert!(!host.is_connected("a-1"));
    }

    /// #7450: ids are freed before the server shutdowns, so none stays attached when the
    /// shutdowns outlast the flush bound.
    #[tokio::test(start_paused = true)]
    async fn closing_connection_frees_every_id_despite_slow_shutdowns() {
        let host = FakeHost {
            shutdown_delay: RELEASE_FLUSH_TIMEOUT * 6,
            ..FakeHost::default()
        };
        close_connection_with_leases(
            &host,
            &[&["a-1", "a-2", "a-3"], &["b-1", "b-2"]],
            Duration::ZERO,
            Duration::ZERO,
            |_| {},
        )
        .await;
        assert!(host.connected.lock().is_empty());
    }

    /// An attach of an id whose removal is in flight waits for it instead of losing the server.
    #[tokio::test(start_paused = true)]
    async fn attach_waits_for_a_removal_in_flight() {
        let registry = IdeMcpRegistry::new();
        let host = FakeHost {
            remove_delay: Duration::from_secs(1),
            ..FakeHost::default()
        };
        let first = registry.attach(&host, vec![entry("a-1")]).await;
        drop(first.lease);
        let request = next_release(&registry).await;

        let ((), second) = tokio::join!(
            registry.release(&host, request),
            registry.attach(&host, vec![entry("a-1")])
        );

        assert!(second.lease.is_some());
        assert!(host.is_connected("a-1"));
    }

    fn tool(server: &str) -> McpTool {
        McpTool {
            server_id: server.into(),
            name: "t".to_owned(),
            description: String::new(),
            input_schema: serde_json::json!({}),
            output_schema: None,
            security_meta: zeph_mcp::tool::ToolSecurityMeta::default(),
        }
    }

    fn entry(id: &str) -> ServerEntry {
        ServerEntry {
            id: id.into(),
            transport: zeph_mcp::McpTransport::Stdio {
                command: "unused".to_owned(),
                args: Vec::new(),
                env: HashMap::new(),
            },
            timeout: Duration::from_secs(1),
            trust_level: zeph_mcp::McpTrustLevel::Untrusted,
            tool_allowlist: None,
            allow_untrusted_without_allowlist: false,
            expected_tools: Vec::new(),
            roots: Vec::new(),
            tool_metadata: HashMap::new(),
            elicitation_enabled: false,
            elicitation_timeout_secs: 120,
            env_isolation: false,
            media_passthrough: false,
        }
    }

    fn owner_of(registry: &IdeMcpRegistry, id: &str) -> Option<LeaseId> {
        registry.owners.lock().get(&McpServerId::from(id)).copied()
    }

    async fn next_release(registry: &IdeMcpRegistry) -> ReleaseRequest {
        match registry.release_rx.lock().await.recv().await {
            Some(ReleaseCommand::Release(request)) => request,
            other => panic!("a release must be queued, got {other:?}"),
        }
    }

    fn requested(state: &ZephAcpAgentState) -> Vec<ServerEntry> {
        use acp::v1::schema::{McpServer, McpServerStdio};

        let servers = ["granted", "other"]
            .map(|name| McpServer::Stdio(McpServerStdio::new(name, "server-bin")));
        state.session_mcp_entries("0123456789", &servers)
    }

    #[tokio::test]
    async fn a_server_without_a_grant_reaches_add_server_on_the_stdio_connection_only() {
        let grant = zeph_config::AcpIdeMcpGrant::new(
            zeph_config::AcpIdeMcpTarget::Stdio {
                command: "server-bin".to_owned(),
                args: Vec::new(),
                env_keys: std::collections::BTreeSet::new(),
            },
            vec!["read".to_owned()],
        )
        .expect("valid grant");
        let config = Arc::new(zeph_config::AcpIdeMcpConfig {
            max_servers_per_session: 10,
            servers: std::iter::once(("granted".to_owned(), grant)).collect(),
        });
        let spawner: crate::AgentSpawner = Arc::new(|_ch, _ctx, _session| Box::pin(async {}));
        let network = ZephAcpAgentState::new(spawner, 4, 1800, None).with_ide_mcp_config(config);

        let host = FakeHost::default();
        let entries = requested(&network);
        let _attachment = network.ide_mcp.attach(&host, entries).await;
        assert!(host.is_connected("granted-01234567"));
        assert!(!host.is_connected("other-01234567"));

        let stdio = network.with_mcp_server_changes(McpServerChanges::Allowed);
        let host = FakeHost::default();
        let entries = requested(&stdio);
        let _attachment = stdio.ide_mcp.attach(&host, entries).await;
        assert!(host.is_connected("granted-01234567"));
        assert!(host.is_connected("other-01234567"));
    }

    #[test]
    fn scoped_id_uses_first_eight_session_chars() {
        assert_eq!(scoped_server_id("ide", "abcdef0123456789"), "ide-abcdef01");
        assert_eq!(scoped_server_id("ide", "abc"), "ide-abc");
    }

    #[test]
    fn duplicate_ide_ids_are_deduplicated_before_scoping() {
        use acp::v1::schema::{McpServer, McpServerStdio};

        let servers = vec![
            McpServer::Stdio(McpServerStdio::new("dup", "/bin/a")),
            McpServer::Stdio(McpServerStdio::new("dup", "/bin/b")),
            McpServer::Stdio(McpServerStdio::new("other", "/bin/c")),
        ];
        let entries = scoped_entries(
            &servers,
            "0123456789",
            120,
            &zeph_config::AcpIdeMcpConfig::default(),
            McpServerChanges::Allowed,
        );
        let ids: Vec<&str> = entries.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["dup-01234567", "other-01234567"]);
    }

    #[tokio::test]
    async fn attach_owns_the_ids() {
        let registry = IdeMcpRegistry::new();
        let host = FakeHost::default();
        let attachment = registry
            .attach(&host, vec![entry("a-1"), entry("b-1")])
            .await;
        assert_eq!(attachment.servers.len(), 2);
        let lease = attachment.lease.expect("servers were attached");
        assert_eq!(owner_of(&registry, "a-1"), Some(lease.id));
        assert_eq!(owner_of(&registry, "b-1"), Some(lease.id));
    }

    #[tokio::test]
    async fn dropped_lease_releases_its_servers() {
        let registry = IdeMcpRegistry::new();
        let host = FakeHost::default();
        let attachment = registry.attach(&host, vec![entry("a-1")]).await;
        assert!(host.is_connected("a-1"));

        drop(attachment.lease);
        let request = next_release(&registry).await;
        registry.release(&host, request).await;

        assert!(!host.is_connected("a-1"));
        assert_eq!(owner_of(&registry, "a-1"), None);
    }

    #[tokio::test]
    async fn failed_server_is_not_owned_and_yields_no_lease() {
        let registry = IdeMcpRegistry::new();
        let host = FakeHost::default();
        host.failing.lock().insert("bad-1".to_owned());
        let attachment = registry.attach(&host, vec![entry("bad-1")]).await;
        assert_eq!(attachment.servers, Vec::<McpServerId>::new());
        assert!(attachment.lease.is_none());
        assert_eq!(owner_of(&registry, "bad-1"), None);
    }

    #[tokio::test]
    async fn already_connected_server_this_connection_owned_is_replaced() {
        let registry = IdeMcpRegistry::new();
        let host = FakeHost::default();
        // The previous owner never released: its map entry is still present.
        let first = registry.attach(&host, vec![entry("ide-1")]).await;
        std::mem::forget(first.lease);

        let attachment = registry.attach(&host, vec![entry("ide-1")]).await;

        assert_eq!(attachment.servers.len(), 1, "re-registration must succeed");
        assert_eq!(*host.removed.lock(), ["ide-1"]);
        assert!(host.is_connected("ide-1"));
        let lease = attachment.lease.expect("the new lease owns the id");
        assert_eq!(owner_of(&registry, "ide-1"), Some(lease.id));
    }

    #[tokio::test]
    async fn already_connected_server_not_owned_is_left_alone() {
        let registry = IdeMcpRegistry::new();
        // Registered by another connection or by the operator.
        let host = FakeHost::with_connected(&["ide-1"]);

        let attachment = registry.attach(&host, vec![entry("ide-1")]).await;

        assert!(attachment.lease.is_none());
        assert!(
            host.removed.lock().is_empty(),
            "foreign server must not be removed"
        );
        assert!(host.is_connected("ide-1"));
        assert_eq!(owner_of(&registry, "ide-1"), None);
    }

    #[tokio::test]
    async fn release_loop_survives_a_panicking_release() {
        let registry = Arc::new(IdeMcpRegistry::new());
        let host = Arc::new(FakeHost::default());
        let first = registry.attach(&*host, vec![entry("boom-1")]).await;
        let second = registry.attach(&*host, vec![entry("a-1")]).await;
        host.panic_on_remove.lock().insert("boom-1".to_owned());
        let cancel = tokio_util::sync::CancellationToken::new();
        let task = {
            let registry = Arc::clone(&registry);
            let host = Arc::clone(&host);
            let cancel = cancel.clone();
            tokio::spawn(async move { registry.run_release_loop(&*host, cancel).await })
        };

        drop(first.lease);
        drop(second.lease);
        tokio::time::timeout(Duration::from_secs(2), async {
            while host.is_connected("a-1") {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the release after the panic must still run");

        cancel.cancel();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn stale_lease_release_is_skipped_when_a_newer_lease_owns_the_id() {
        let registry = IdeMcpRegistry::new();
        let host = FakeHost::with_connected(&["srv-1"]);
        registry
            .owners
            .lock()
            .insert(McpServerId::from("srv-1"), LeaseId(2));

        registry
            .release(
                &host,
                ReleaseRequest {
                    lease: LeaseId(1),
                    servers: vec![McpServerId::from("srv-1")],
                },
            )
            .await;

        assert_eq!(owner_of(&registry, "srv-1"), Some(LeaseId(2)));
        assert!(host.is_connected("srv-1"));
        assert!(host.removed.lock().is_empty());
    }

    #[tokio::test]
    async fn close_then_load_same_session_keeps_new_server_after_old_release_drains() {
        let registry = IdeMcpRegistry::new();
        let host = FakeHost::default();

        // Generation 1 attaches; closing the session drops its lease and queues a release.
        let first = registry.attach(&host, vec![entry("ide-1")]).await;
        drop(first.lease);

        // Generation 2 (same scoped id) attaches before the drain task runs.
        let second = registry.attach(&host, vec![entry("ide-1")]).await;
        let second_lease = second.lease.expect("reload attaches the server again");
        assert!(host.is_connected("ide-1"));

        let request = next_release(&registry).await;
        registry.release(&host, request).await;

        assert!(
            host.is_connected("ide-1"),
            "the drained stale release must not remove the reloaded session's server"
        );
        assert_eq!(owner_of(&registry, "ide-1"), Some(second_lease.id));
    }

    #[tokio::test]
    async fn release_loop_drains_until_cancelled() {
        let registry = Arc::new(IdeMcpRegistry::new());
        let host = Arc::new(FakeHost::default());
        let attachment = registry.attach(&*host, vec![entry("a-1")]).await;
        let cancel = tokio_util::sync::CancellationToken::new();

        let task = {
            let registry = Arc::clone(&registry);
            let host = Arc::clone(&host);
            let cancel = cancel.clone();
            tokio::spawn(async move { registry.run_release_loop(&*host, cancel).await })
        };
        drop(attachment.lease);
        tokio::time::timeout(Duration::from_secs(2), async {
            while host.is_connected("a-1") {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the drain task must release the server");

        cancel.cancel();
        task.await.unwrap();
    }
}
