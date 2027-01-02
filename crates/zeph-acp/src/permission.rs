// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Tool-call permission gate backed by IDE approval and a TOML persistence file.
//!
//! Before executing a tool call the agent asks the [`AcpPermissionGate`] whether
//! the IDE has approved it. The gate consults an in-memory cache first:
//!
//! - `AllowAlways` — approved at session start (from TOML or IDE "always allow")
//! - `RejectAlways` — denied at session start (from TOML or IDE "always deny")
//! - Cache miss — forwards the request to the IDE via `check_tool_call`
//!
//! `AllowAlways` / `RejectAlways` decisions are persisted atomically to a TOML file
//! so they survive agent restarts.
//!
//! The gate is asked by `write_file`, `bash` and `bash_stdin`. For the last two, the programs
//! denied in the file are looked for in everything the text may run, at every auto-approve level.
//! Reading a shell text this way is best effort: it is a guard rail, not a sandbox.
//!
//! When the file, or a part of it, cannot be read, the session is held at `suggest` and the file
//! is left as it is. The entries that can be read still apply.
//!
//! # TOML format
//!
//! ```toml
//! [tools]
//! web_scrape = "allow"
//! write_file = "deny"
//!
//! [tools.bash]
//! default = "ask"
//!
//! [tools.bash.patterns]
//! git = "allow"
//! cargo = "allow"
//! rm = "deny"
//! ```

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::RwLock;

use agent_client_protocol as acp;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};
use tracing::warn;
use zeph_config::AcpAutoApproveLevel;

use crate::error::AcpError;

mod rules;
use rules::Ruling;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PermissionDecision {
    AllowAlways,
    RejectAlways,
}

struct PermissionRequest {
    session_id: acp::v1::schema::SessionId,
    /// Where an "Allow always" for the exact text of the call is kept, see [`exact_text_key`].
    exact_key: Option<String>,
    tool_call: acp::v1::schema::ToolCallUpdate,
    reply: oneshot::Sender<Result<bool, AcpError>>,
}

#[derive(Debug, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct PersistedPermissions {
    #[serde(default)]
    tools: HashMap<String, ToolPermission>,
}

/// Per-tool permission entry in the persisted TOML file.
///
/// Simple variant: `tool_name = "allow"` or `tool_name = "deny"`.
/// Patterned variant: used for bash-like tools to grant/deny per command binary.
///
/// ```toml
/// [tools.bash]
/// default = "ask"
///
/// [tools.bash.patterns]
/// git = "allow"
/// cargo = "allow"
/// rm = "deny"
///
/// [tools]
/// web_scrape = "allow"
/// ```
#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum ToolPermission {
    Simple(String),
    Patterned {
        #[serde(default)]
        default: Option<String>,
        #[serde(default)]
        patterns: HashMap<String, String>,
    },
}

/// Transparent prefixes that wrap another command without changing its semantics.
const TRANSPARENT_PREFIXES: &[&str] = &["env", "command", "exec", "nice", "nohup", "time"];

/// Extract the effective command binary name from a shell command string.
///
/// Iteratively skips transparent prefixes (`env`, `command`, `exec`, etc.) and
/// env-var assignments (`FOO=bar`) to reach the real binary name.
/// Falls back to `"bash"` if the command is empty.
fn extract_command_binary_owned(command: &str) -> String {
    let mut tokens = command.split_whitespace().peekable();
    loop {
        match tokens.peek() {
            None => return "bash".to_owned(),
            Some(tok) => {
                if tok.contains('=') {
                    tokens.next();
                    continue;
                }
                let base = tok.rsplit('/').next().unwrap_or(tok);
                if TRANSPARENT_PREFIXES.contains(&base) {
                    tokens.next();
                    continue;
                }
                let binary = tok.rsplit('/').next().unwrap_or(tok);
                return binary.to_owned();
            }
        }
    }
}

/// The cache key of an "Allow always" for the exact text of a call, for the calls whose program
/// name does not say what they do: shell interpreters and terminal input. Such an approval holds
/// for the session even when the text cannot be analysed.
fn exact_text_key(
    session_id: &acp::v1::schema::SessionId,
    call: GatedCall<'_>,
    binary: Option<&str>,
) -> Option<String> {
    let (kind, text) = match call {
        GatedCall::TerminalInput { text } => ("stdin", text),
        GatedCall::Shell { text }
            if binary.is_some_and(|binary| {
                zeph_tools::SHELL_INTERPRETERS.contains(&binary.to_ascii_lowercase().as_str())
            }) =>
        {
            ("shell", text)
        }
        _ => return None,
    };
    // A title holds no '\0', so no title's session key looks like this one.
    let digest = zeph_common::hash::blake3_hex_str(text);
    Some(format!("{session_id}\0\0{kind}\0{digest}"))
}

/// Whether `level` runs `call` without asking the IDE.
fn level_approves(level: AcpAutoApproveLevel, call: GatedCall<'_>) -> bool {
    match level {
        AcpAutoApproveLevel::Suggest => false,
        AcpAutoApproveLevel::AutoEdit => matches!(call, GatedCall::FileWrite),
        AcpAutoApproveLevel::FullAuto => true,
    }
}

fn default_permission_file() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("zeph")
        .join("acp-permissions.toml")
}

/// `None` when the file exists and cannot be read as a whole.
fn load_persisted(path: &Path) -> Option<PersistedPermissions> {
    // path is trusted config input — no path traversal validation needed.
    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Some(PersistedPermissions::default());
        }
        Err(e) => {
            warn!("failed to read ACP permission file {}: {e}", path.display());
            return None;
        }
    };
    if content.len() > 1_048_576 {
        warn!("ACP permission file {} exceeds 1 MiB", path.display());
        return None;
    }
    toml::from_str(&content)
        .inspect_err(|e| {
            warn!(
                "failed to parse ACP permission file {}: {e}",
                path.display()
            );
        })
        .ok()
}

/// The decisions read from a permission file.
struct StoredRules {
    decisions: HashMap<String, PermissionDecision>,
    /// `false` when a part of the file could not be read.
    complete: bool,
}

impl StoredRules {
    fn load(path: &Path) -> Self {
        let mut rules = Self {
            decisions: HashMap::new(),
            complete: true,
        };
        let Some(persisted) = load_persisted(path) else {
            rules.complete = false;
            return rules;
        };
        for (tool_name, perm) in &persisted.tools {
            match perm {
                // Stored without session prefix — `check_permission` looks up the tool name.
                ToolPermission::Simple(value) => rules.insert(tool_name.clone(), value),
                ToolPermission::Patterned { default, patterns } => {
                    // Per-binary patterns are "tool_name\x01binary" cache keys.
                    for (binary, value) in patterns {
                        rules.insert(format!("{tool_name}\x01{binary}"), value);
                    }
                    if let Some(value) = default {
                        rules.insert(tool_name.clone(), value);
                    }
                }
            }
        }
        rules
    }

    fn insert(&mut self, key: String, value: &str) {
        let decision = match value {
            "allow" => PermissionDecision::AllowAlways,
            "deny" | "reject" => PermissionDecision::RejectAlways,
            "ask" => return,
            other => {
                warn!("unknown persisted permission '{other}' for '{key}'");
                self.complete = false;
                return;
            }
        };
        self.decisions.insert(key, decision);
    }
}

fn save_persisted(path: &Path, perms: &PersistedPermissions) {
    let content = match toml::to_string(perms) {
        Ok(c) => c,
        Err(e) => {
            warn!("failed to serialize ACP permissions: {e}");
            return;
        }
    };
    if let Some(parent) = path.parent()
        && let Err(e) = std::fs::create_dir_all(parent)
    {
        warn!(
            "failed to create ACP permission dir {}: {e}",
            parent.display()
        );
        return;
    }
    if let Err(e) = zeph_common::fs_secure::atomic_write_private(path, content.as_bytes()) {
        warn!("failed to write ACP permission file: {e}");
    }
}

/// The operation a permission check is about, so the gate can apply the auto-approve level and
/// the deny rules to it.
#[derive(Debug, Clone, Copy)]
pub enum GatedCall<'a> {
    /// A file is written.
    FileWrite,
    /// A shell command runs.
    Shell {
        /// The command line, arguments included.
        text: &'a str,
    },
    /// Data is written to a running terminal.
    TerminalInput {
        /// The data sent to the terminal.
        text: &'a str,
    },
}

/// Permission gate that routes tool-call permission requests to the IDE via ACP.
///
/// Uses an in-memory cache to short-circuit `AllowAlways` / `RejectAlways` decisions
/// without a round-trip to the IDE on every call. Decisions from `AcpPermissionGate::new`
/// (loaded from the TOML file) seed the cache at startup.
///
/// Construct with [`AcpPermissionGate::new`] and spawn the returned future inside the
/// `LocalSet` that owns the ACP connection. The `Clone` impl gives each capability
/// (filesystem, shell) its own handle to the same underlying channel.
#[derive(Clone)]
pub struct AcpPermissionGate {
    request_tx: mpsc::Sender<PermissionRequest>,
    cache: Arc<RwLock<HashMap<String, PermissionDecision>>>,
    /// The session's auto-approve level.
    level: Arc<RwLock<AcpAutoApproveLevel>>,
    /// `false` when the permission file could not be read as a whole.
    rules_complete: bool,
}

impl AcpPermissionGate {
    /// A gate with no IDE behind it, for tests of code that only needs one to exist.
    #[cfg(test)]
    pub(crate) fn detached() -> Self {
        Self {
            request_tx: mpsc::channel(1).0,
            cache: Arc::default(),
            level: Arc::default(),
            rules_complete: true,
        }
    }

    /// Create the gate and the `LocalSet`-side handler future.
    ///
    /// Spawn the returned future inside a `LocalSet` that owns `conn`. `level` is the session's
    /// auto-approve cell.
    pub fn new(
        conn: std::sync::Arc<acp::v1::ConnectionTo<acp::Client>>,
        permission_file: Option<PathBuf>,
        level: Arc<RwLock<AcpAutoApproveLevel>>,
    ) -> (Self, impl std::future::Future<Output = ()> + Send + 'static) {
        let file = permission_file.unwrap_or_else(default_permission_file);
        let rules = StoredRules::load(&file);
        if !rules.complete {
            warn!(
                "ACP permission file {} is not fully readable: sessions are held at `suggest`, the \
                 entries that can be read still apply and the file is not written",
                file.display()
            );
        }
        let writable_file = rules.complete.then_some(file);

        // Bounded: each permission check is request-response; 64 slots are sufficient
        // for concurrent tool calls. Excess is backpressured via the async send below.
        let (tx, rx) = mpsc::channel::<PermissionRequest>(64);
        let cache: Arc<RwLock<HashMap<String, PermissionDecision>>> =
            Arc::new(RwLock::new(rules.decisions));
        let cache_clone = Arc::clone(&cache);

        let handler =
            async move { run_permission_handler(conn, rx, cache_clone, writable_file).await };

        (
            Self {
                request_tx: tx,
                cache,
                level,
                rules_complete: rules.complete,
            },
            handler,
        )
    }

    /// Decide whether the given tool call is permitted.
    ///
    /// A shell command or terminal input that a deny rule covers is refused. Otherwise a stored
    /// decision wins; else the session's auto-approve level allows the call (`auto-edit` for
    /// [`GatedCall::FileWrite`], `full-auto` for every call), and else the IDE is asked. An
    /// approval given by the level is not remembered. When deny rules exist and the text cannot
    /// be analysed, the client is asked, and `full-auto` refuses. At `full-auto` a text on the
    /// default blocklist is refused, and one that cannot be checked against it is asked.
    ///
    /// Returns `true` if allowed, `false` if rejected, `Err` on protocol failure.
    ///
    /// # Errors
    ///
    /// Returns `AcpError::ChannelClosed` when the `LocalSet` handler has exited,
    /// or `AcpError::ClientError` when the IDE returns a protocol error.
    #[tracing::instrument(skip_all, name = "acp.permission.check", fields(session_id = %session_id))]
    pub async fn check_permission(
        &self,
        session_id: acp::v1::schema::SessionId,
        call: GatedCall<'_>,
        tool_call: acp::v1::schema::ToolCallUpdate,
    ) -> Result<bool, AcpError> {
        // Key on session + tool title for AllowAlways/RejectAlways caching. When title is absent,
        // fall back to tool_call_id so distinct untitled tools never share the same cache entry.
        let fallback = tool_call.tool_call_id.to_string();
        let tool_name_raw = tool_call
            .fields
            .title
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&fallback);
        let tool_name_owned;
        let tool_name = if tool_name_raw.contains('\0') {
            tool_name_owned = tool_name_raw.replace('\0', "");
            &tool_name_owned
        } else {
            tool_name_raw
        };
        let session_cache_key = format!("{session_id}\0{tool_name}");

        // Extract the binary from raw_input for the patterned lookup and the deny rules.
        let binary = tool_call
            .fields
            .raw_input
            .as_ref()
            .and_then(|v| v.get("command"))
            .and_then(|c| c.as_str())
            .map(extract_command_binary_owned);
        let level = if self.rules_complete {
            *self.level.read()
        } else {
            AcpAutoApproveLevel::Suggest
        };
        let exact_key = exact_text_key(&session_id, call, binary.as_deref());
        // Read before the cache is locked: a long text takes time.
        let reading = rules::Reading::of(call, binary.as_deref());

        // Fast path: deny rules, then the session-scoped key, the per-binary pattern key
        // ("tool_name\x01binary") and the tool name alone (persisted default).
        let ruling = {
            let guard = self.cache.read();
            let ruling = rules::rule(&guard, level, reading.as_ref(), tool_name);
            if ruling == Ruling::Refuse {
                tracing::debug!(tool = tool_name, "refused by a deny rule or the blocklist");
                return Ok(false);
            }
            let stored = guard
                .get(session_cache_key.as_str())
                .or_else(|| {
                    let bin = binary.as_ref()?;
                    guard.get(format!("{tool_name}\x01{bin}").as_str())
                })
                .or_else(|| guard.get(tool_name));
            match stored {
                Some(PermissionDecision::RejectAlways) => return Ok(false),
                Some(PermissionDecision::AllowAlways) if ruling == Ruling::Pass => return Ok(true),
                _ => {}
            }
            if ruling == Ruling::Ask && exact_key.as_ref().is_some_and(|k| guard.contains_key(k)) {
                return Ok(true);
            }
            ruling
        };

        if ruling == Ruling::Pass && level_approves(level, call) {
            return Ok(true);
        }

        let (reply_tx, reply_rx) = oneshot::channel();
        self.request_tx
            .send(PermissionRequest {
                session_id,
                exact_key,
                tool_call,
                reply: reply_tx,
            })
            .await
            .map_err(|_| AcpError::ChannelClosed)?;

        reply_rx.await.map_err(|_| AcpError::ChannelClosed)?
    }
}

async fn run_permission_handler(
    conn: std::sync::Arc<acp::v1::ConnectionTo<acp::Client>>,
    mut rx: mpsc::Receiver<PermissionRequest>,
    cache: Arc<RwLock<HashMap<String, PermissionDecision>>>,
    permission_file: Option<PathBuf>,
) {
    while let Some(req) = rx.recv().await {
        let options = vec![
            acp::v1::schema::PermissionOption::new(
                "allow_once",
                "Allow once",
                acp::v1::schema::PermissionOptionKind::AllowOnce,
            ),
            acp::v1::schema::PermissionOption::new(
                "allow_always",
                "Allow always",
                acp::v1::schema::PermissionOptionKind::AllowAlways,
            ),
            acp::v1::schema::PermissionOption::new(
                "reject_once",
                "Reject once",
                acp::v1::schema::PermissionOptionKind::RejectOnce,
            ),
            acp::v1::schema::PermissionOption::new(
                "reject_always",
                "Reject always",
                acp::v1::schema::PermissionOptionKind::RejectAlways,
            ),
        ];

        let fallback = req.tool_call.tool_call_id.to_string();
        let tool_name = req
            .tool_call
            .fields
            .title
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&fallback)
            .replace('\0', "");
        // Extract command binary for patterned tools (e.g. "bash" -> "git", "cargo").
        let cmd_binary = req
            .tool_call
            .fields
            .raw_input
            .as_ref()
            .and_then(|v| v.get("command"))
            .and_then(|c| c.as_str())
            .map(extract_command_binary_owned);
        let session_id = &req.session_id;
        let session_cache_key = format!("{session_id}\0{tool_name}");
        let perm_req =
            acp::v1::schema::RequestPermissionRequest::new(req.session_id, req.tool_call, options);

        let result = conn.send_request(perm_req).block_task().await;

        let reply = match result {
            Err(e) => Err(AcpError::ClientError(e.to_string())),
            Ok(resp) => match resp.outcome {
                acp::v1::schema::RequestPermissionOutcome::Cancelled => Err(AcpError::ClientError(
                    "permission request cancelled".to_owned(),
                )),
                acp::v1::schema::RequestPermissionOutcome::Selected(selected) => {
                    let option_id = selected.option_id.0.as_ref();
                    let allowed = matches!(option_id, "allow_once" | "allow_always");

                    let decision = match option_id {
                        "allow_always" => Some(PermissionDecision::AllowAlways),
                        "reject_always" => Some(PermissionDecision::RejectAlways),
                        _ => None,
                    };
                    if let Some(d) = decision {
                        let persisted = {
                            let mut guard = cache.write();
                            if matches!(d, PermissionDecision::AllowAlways)
                                && let Some(exact_key) = req.exact_key
                            {
                                guard.insert(exact_key, d);
                            }
                            // Insert session-scoped key for fast in-process lookup.
                            guard.insert(session_cache_key, d);
                            // For patterned tools, cache at binary granularity.
                            if let Some(ref bin) = cmd_binary {
                                guard.insert(format!("{tool_name}\x01{bin}"), d);
                            } else {
                                // Simple tool — cache at tool-name level.
                                guard.insert(tool_name.clone(), d);
                            }
                            rebuild_persisted(guard.iter())
                        };
                        if let Some(file) = permission_file.clone() {
                            tokio::task::spawn_blocking(move || save_persisted(&file, &persisted));
                        }
                    }

                    Ok(allowed)
                }
                _ => Err(AcpError::ClientError(
                    "unknown permission outcome".to_owned(),
                )),
            },
        };

        req.reply.send(reply).ok();
    }
}

/// Rebuild the persisted TOML structure from the in-memory cache.
///
/// Keys without `\0` (session separator) and without `\x01` (pattern separator) are simple tool
/// entries. Keys with `\x01` are per-binary patterns: `"tool_name\x01binary"`.
fn rebuild_persisted<'a>(
    decisions: impl IntoIterator<Item = (&'a String, &'a PermissionDecision)>,
) -> PersistedPermissions {
    let mut result: PersistedPermissions = PersistedPermissions::default();
    for (k, v) in decisions {
        // Skip session-scoped keys (contain '\0').
        if k.contains('\0') {
            continue;
        }
        let decision_str = match v {
            PermissionDecision::AllowAlways => "allow",
            PermissionDecision::RejectAlways => "deny",
        }
        .to_owned();
        // A tool with both a plain decision and patterns keeps the plain one as `default`.
        if let Some((tool, binary)) = k.split_once('\x01') {
            let entry =
                result
                    .tools
                    .entry(tool.to_owned())
                    .or_insert_with(|| ToolPermission::Patterned {
                        default: None,
                        patterns: HashMap::new(),
                    });
            if let ToolPermission::Simple(plain) = entry {
                *entry = ToolPermission::Patterned {
                    default: Some(std::mem::take(plain)),
                    patterns: HashMap::new(),
                };
            }
            if let ToolPermission::Patterned { patterns, .. } = entry {
                patterns.insert(binary.to_owned(), decision_str);
            }
        } else {
            match result.tools.entry(k.clone()) {
                Entry::Vacant(entry) => {
                    entry.insert(ToolPermission::Simple(decision_str));
                }
                Entry::Occupied(mut entry) => {
                    if let ToolPermission::Patterned { default, .. } = entry.get_mut() {
                        *default = Some(decision_str);
                    }
                }
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::v1::Responder;
    use agent_client_protocol::{self as acp_proto, ByteStreams};
    use std::assert_matches;
    use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

    /// Build an in-memory ACP agent↔client connection.
    ///
    /// `option_id` is the permission option the mock client returns for every
    /// `session/request_permission` request (e.g. `"allow_once"`, `"reject_always"`).
    /// Returns `ConnectionTo<acp::Client>` for use with `AcpPermissionGate::new`.
    async fn make_conn_async(
        option_id: &'static str,
    ) -> std::sync::Arc<acp::v1::ConnectionTo<acp::Client>> {
        make_conn_counting(option_id, Arc::default()).await
    }

    /// [`make_conn_async`] that counts the requests the client gets.
    async fn make_conn_counting(
        option_id: &'static str,
        prompts: Arc<std::sync::atomic::AtomicUsize>,
    ) -> std::sync::Arc<acp::v1::ConnectionTo<acp::Client>> {
        let (agent_writer, client_reader) = tokio::io::duplex(64 * 1024);
        let (client_writer, agent_reader) = tokio::io::duplex(64 * 1024);

        let client_transport =
            ByteStreams::new(client_writer.compat_write(), client_reader.compat());
        tokio::task::spawn_local(async move {
            let _ = acp::Client
                .v1()
                .on_receive_request(
                    async move |_req: acp::v1::schema::RequestPermissionRequest,
                                responder: Responder<
                        acp::v1::schema::RequestPermissionResponse,
                    >,
                                _cx| {
                        prompts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        responder.respond(acp::v1::schema::RequestPermissionResponse::new(
                            acp::v1::schema::RequestPermissionOutcome::Selected(
                                acp::v1::schema::SelectedPermissionOutcome::new(option_id),
                            ),
                        ))
                    },
                    acp_proto::on_receive_request!(),
                )
                .connect_to(client_transport)
                .await;
        });

        let (conn_tx, conn_rx) = tokio::sync::oneshot::channel();
        let agent_transport = ByteStreams::new(agent_writer.compat_write(), agent_reader.compat());
        tokio::task::spawn_local(async move {
            let _ = acp::Agent
                .v1()
                .connect_with(
                    agent_transport,
                    async |cx: acp::v1::ConnectionTo<acp::Client>| {
                        let _ = conn_tx.send(std::sync::Arc::new(cx));
                        std::future::pending::<Result<(), acp_proto::Error>>().await
                    },
                )
                .await;
        });

        conn_rx.await.expect("agent connection not established")
    }

    /// Async `make_conn` variant that responds with Cancelled outcome.
    async fn make_conn_cancelled() -> std::sync::Arc<acp::v1::ConnectionTo<acp::Client>> {
        let (agent_writer, client_reader) = tokio::io::duplex(64 * 1024);
        let (client_writer, agent_reader) = tokio::io::duplex(64 * 1024);

        let client_transport =
            ByteStreams::new(client_writer.compat_write(), client_reader.compat());
        tokio::task::spawn_local(async move {
            let _ = acp::Client
                .v1()
                .on_receive_request(
                    async |_req: acp::v1::schema::RequestPermissionRequest,
                           responder: Responder<acp::v1::schema::RequestPermissionResponse>,
                           _cx| {
                        responder.respond(acp::v1::schema::RequestPermissionResponse::new(
                            acp::v1::schema::RequestPermissionOutcome::Cancelled,
                        ))
                    },
                    acp_proto::on_receive_request!(),
                )
                .connect_to(client_transport)
                .await;
        });

        let (conn_tx, conn_rx) = tokio::sync::oneshot::channel();
        let agent_transport = ByteStreams::new(agent_writer.compat_write(), agent_reader.compat());
        tokio::task::spawn_local(async move {
            let _ = acp::Agent
                .v1()
                .connect_with(
                    agent_transport,
                    async |cx: acp::v1::ConnectionTo<acp::Client>| {
                        let _ = conn_tx.send(std::sync::Arc::new(cx));
                        std::future::pending::<Result<(), acp_proto::Error>>().await
                    },
                )
                .await;
        });

        conn_rx.await.expect("agent connection not established")
    }

    fn make_tool_call(id: &str) -> acp::v1::schema::ToolCallUpdate {
        acp::v1::schema::ToolCallUpdate::new(
            id.to_owned(),
            acp::v1::schema::ToolCallUpdateFields::default(),
        )
    }

    fn make_tool_call_with_command(
        id: &str,
        title: &str,
        command: &str,
    ) -> acp::v1::schema::ToolCallUpdate {
        let fields = acp::v1::schema::ToolCallUpdateFields::new()
            .title(title.to_owned())
            .raw_input(serde_json::json!({ "command": command }));
        acp::v1::schema::ToolCallUpdate::new(id.to_owned(), fields)
    }

    /// A fresh, isolated `acp-permissions.toml` path for one test.
    ///
    /// `AcpPermissionGate::new(conn, None)` falls back to the real
    /// `~/Library/Application Support/zeph/acp-permissions.toml` (or platform
    /// equivalent) — sharing that path across test runs violates the "unique
    /// per-test path" testing rule and pollutes the developer's real permission
    /// file with test-injected `AllowAlways`/`RejectAlways` decisions (#6512).
    /// Every gate constructed in this module must use its own tempdir-backed
    /// path instead of `None`.
    fn temp_perm_path() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("acp-permissions.toml");
        (dir, path)
    }

    #[tokio::test]
    async fn allow_once_returns_true() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let conn = make_conn_async("allow_once").await;
                let (_tmp, perm_path) = temp_perm_path();
                let (gate, handler) = AcpPermissionGate::new(conn, Some(perm_path), Arc::default());
                tokio::task::spawn_local(handler);

                let sid = acp::v1::schema::SessionId::new("s1");
                let tc = make_tool_call("tc1");
                let result = gate
                    .check_permission(sid, GatedCall::FileWrite, tc)
                    .await
                    .unwrap();
                assert!(result);
            })
            .await;
    }

    #[tokio::test]
    async fn reject_once_returns_false() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let conn = make_conn_async("reject_once").await;
                let (_tmp, perm_path) = temp_perm_path();
                let (gate, handler) = AcpPermissionGate::new(conn, Some(perm_path), Arc::default());
                tokio::task::spawn_local(handler);

                let sid = acp::v1::schema::SessionId::new("s1");
                let tc = make_tool_call("tc2");
                let result = gate
                    .check_permission(sid, GatedCall::FileWrite, tc)
                    .await
                    .unwrap();
                assert!(!result);
            })
            .await;
    }

    #[tokio::test]
    async fn allow_always_is_cached() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let conn = make_conn_async("allow_always").await;
                let (_tmp, perm_path) = temp_perm_path();
                let (gate, handler) = AcpPermissionGate::new(conn, Some(perm_path), Arc::default());
                tokio::task::spawn_local(handler);

                let sid = acp::v1::schema::SessionId::new("s1");
                let tc = make_tool_call("tc-aa");
                let first = gate
                    .check_permission(sid.clone(), GatedCall::FileWrite, tc.clone())
                    .await
                    .unwrap();
                assert!(first);
                let second = gate
                    .check_permission(sid, GatedCall::FileWrite, tc)
                    .await
                    .unwrap();
                assert!(second);
            })
            .await;
    }

    #[tokio::test]
    async fn reject_always_is_cached() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let conn = make_conn_async("reject_always").await;
                let (_tmp, perm_path) = temp_perm_path();
                let (gate, handler) = AcpPermissionGate::new(conn, Some(perm_path), Arc::default());
                tokio::task::spawn_local(handler);

                let sid = acp::v1::schema::SessionId::new("s1");
                let tc = make_tool_call("tc-ra");
                let first = gate
                    .check_permission(sid.clone(), GatedCall::FileWrite, tc.clone())
                    .await
                    .unwrap();
                assert!(!first);
                let second = gate
                    .check_permission(sid, GatedCall::FileWrite, tc)
                    .await
                    .unwrap();
                assert!(!second);
            })
            .await;
    }

    #[tokio::test]
    async fn cancelled_returns_error() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let conn = make_conn_cancelled().await;
                let (_tmp, perm_path) = temp_perm_path();
                let (gate, handler) = AcpPermissionGate::new(conn, Some(perm_path), Arc::default());
                tokio::task::spawn_local(handler);

                let sid = acp::v1::schema::SessionId::new("s1");
                let tc = make_tool_call("tc-cancel");
                let result = gate.check_permission(sid, GatedCall::FileWrite, tc).await;
                assert!(result.is_err());
                assert!(result.unwrap_err().to_string().contains("cancelled"));
            })
            .await;
    }

    #[test]
    fn persist_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("acp-permissions.toml");

        let mut perms = PersistedPermissions::default();
        perms.tools.insert(
            "shell_execute".to_owned(),
            ToolPermission::Simple("allow".to_owned()),
        );
        perms.tools.insert(
            "web_scrape".to_owned(),
            ToolPermission::Simple("reject".to_owned()),
        );
        save_persisted(&file, &perms);

        let loaded = load_persisted(&file).unwrap();
        assert_matches!(
            loaded.tools.get("shell_execute"),
            Some(ToolPermission::Simple(s)) if s == "allow"
        );
        assert_matches!(
            loaded.tools.get("web_scrape"),
            Some(ToolPermission::Simple(s)) if s == "reject"
        );
    }

    #[test]
    fn load_missing_file_returns_empty() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("nonexistent.toml");
        let loaded = load_persisted(&file).unwrap();
        assert!(loaded.tools.is_empty());
    }

    #[test]
    fn load_corrupt_toml_is_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("acp-permissions.toml");
        std::fs::write(&file, "this is not valid [[[ toml").unwrap();
        assert!(load_persisted(&file).is_none());
    }

    #[test]
    fn load_empty_file_returns_empty() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("acp-permissions.toml");
        std::fs::write(&file, "").unwrap();
        let loaded = load_persisted(&file).unwrap();
        assert!(loaded.tools.is_empty());
    }

    #[test]
    fn load_oversized_file_is_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("acp-permissions.toml");
        let content = "a".repeat(1_048_577);
        std::fs::write(&file, &content).unwrap();
        assert!(load_persisted(&file).is_none());
    }

    #[tokio::test]
    async fn unknown_decision_string_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("acp-permissions.toml");
        std::fs::write(
            &file,
            "[tools]\nshell_execute = \"allow\"\nbad_tool = \"unknown_value\"\n",
        )
        .unwrap();

        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let conn = make_conn_async("reject_once").await;
                let (gate, handler) = AcpPermissionGate::new(conn, Some(file), Arc::default());
                tokio::task::spawn_local(handler);

                // shell_execute should be allowed from persisted "allow".
                let sid = acp::v1::schema::SessionId::new("s1");
                let tc = make_tool_call("shell_execute");
                assert!(
                    gate.check_permission(sid, GatedCall::FileWrite, tc)
                        .await
                        .unwrap()
                );

                // bad_tool should NOT be in cache — falls through to reject_once client.
                let sid2 = acp::v1::schema::SessionId::new("s1");
                let tc2 = make_tool_call("bad_tool");
                assert!(
                    !gate
                        .check_permission(sid2, GatedCall::FileWrite, tc2)
                        .await
                        .unwrap()
                );
            })
            .await;
    }

    #[tokio::test]
    async fn null_byte_in_tool_name_does_not_collide() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let conn = make_conn_async("allow_always").await;
                let (_tmp, perm_path) = temp_perm_path();
                let (gate, handler) = AcpPermissionGate::new(conn, Some(perm_path), Arc::default());
                tokio::task::spawn_local(handler);

                // First call with tool_name "b" under session "a" — gets AllowAlways cached.
                let sid = acp::v1::schema::SessionId::new("a");
                let tc = make_tool_call("b");
                assert!(
                    gate.check_permission(sid, GatedCall::FileWrite, tc)
                        .await
                        .unwrap()
                );

                // A call with tool_name "a\0b" — after stripping \0 becomes "ab",
                // which is a different cache key.
                let conn2 = make_conn_async("reject_once").await;
                let (_tmp2, perm_path2) = temp_perm_path();
                let (gate2, handler2) =
                    AcpPermissionGate::new(conn2, Some(perm_path2), Arc::default());
                tokio::task::spawn_local(handler2);

                let sid2 = acp::v1::schema::SessionId::new("s2");
                let mut tc2 = make_tool_call("tc-null");
                tc2.fields.title = Some("a\0b".to_owned());
                // AllowAlways was cached for "b", not "ab", so gate2 (reject) should reject.
                assert!(
                    !gate2
                        .check_permission(sid2, GatedCall::FileWrite, tc2)
                        .await
                        .unwrap()
                );
            })
            .await;
    }

    #[tokio::test]
    async fn persisted_decision_applied_on_new_gate() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("acp-permissions.toml");

        let mut perms = PersistedPermissions::default();
        perms.tools.insert(
            "tc-persisted".to_owned(),
            ToolPermission::Simple("allow".to_owned()),
        );
        save_persisted(&file, &perms);

        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                // Would reject if asked — but persisted "allow" must short-circuit.
                let conn = make_conn_async("reject_once").await;
                let (gate, handler) =
                    AcpPermissionGate::new(conn, Some(file.clone()), Arc::default());
                tokio::task::spawn_local(handler);

                let sid = acp::v1::schema::SessionId::new("s-new");
                let tc = make_tool_call("tc-persisted");
                let result = gate
                    .check_permission(sid, GatedCall::FileWrite, tc)
                    .await
                    .unwrap();
                assert!(result);
            })
            .await;
    }

    #[test]
    fn patterned_permission_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("acp-permissions.toml");

        let mut patterns = HashMap::new();
        patterns.insert("git".to_owned(), "allow".to_owned());
        patterns.insert("rm".to_owned(), "deny".to_owned());
        let mut perms = PersistedPermissions::default();
        perms.tools.insert(
            "bash".to_owned(),
            ToolPermission::Patterned {
                default: Some("ask".to_owned()),
                patterns,
            },
        );
        save_persisted(&file, &perms);

        let loaded = load_persisted(&file).unwrap();
        match loaded.tools.get("bash") {
            Some(ToolPermission::Patterned { patterns, default }) => {
                assert_eq!(patterns.get("git").map(String::as_str), Some("allow"));
                assert_eq!(patterns.get("rm").map(String::as_str), Some("deny"));
                assert_eq!(default.as_deref(), Some("ask"));
            }
            other => panic!("expected Patterned, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn per_binary_pattern_allow_is_cached() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("acp-permissions.toml");

        let mut patterns = HashMap::new();
        patterns.insert("git".to_owned(), "allow".to_owned());
        let mut perms = PersistedPermissions::default();
        perms.tools.insert(
            "git".to_owned(),
            ToolPermission::Patterned {
                default: None,
                patterns,
            },
        );
        save_persisted(&file, &perms);

        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let conn = make_conn_async("reject_once").await;
                let (gate, handler) = AcpPermissionGate::new(conn, Some(file), Arc::default());
                tokio::task::spawn_local(handler);

                let sid = acp::v1::schema::SessionId::new("s1");
                let tc = make_tool_call_with_command("tc1", "git", "git status");
                assert!(
                    gate.check_permission(sid, GatedCall::Shell { text: "git status" }, tc)
                        .await
                        .unwrap()
                );
            })
            .await;
    }

    #[tokio::test]
    async fn per_binary_pattern_deny_short_circuits() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("acp-permissions.toml");

        let mut patterns = HashMap::new();
        patterns.insert("rm".to_owned(), "deny".to_owned());
        let mut perms = PersistedPermissions::default();
        perms.tools.insert(
            "rm".to_owned(),
            ToolPermission::Patterned {
                default: None,
                patterns,
            },
        );
        save_persisted(&file, &perms);

        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                // allow_always client would allow — but pattern cache must short-circuit.
                let conn = make_conn_async("allow_always").await;
                let (gate, handler) = AcpPermissionGate::new(conn, Some(file), Arc::default());
                tokio::task::spawn_local(handler);

                let sid = acp::v1::schema::SessionId::new("s1");
                let tc = make_tool_call_with_command("tc1", "rm", "rm -rf /tmp/test");
                assert!(
                    !gate
                        .check_permission(
                            sid,
                            GatedCall::Shell {
                                text: "rm -rf /tmp/test"
                            },
                            tc
                        )
                        .await
                        .unwrap()
                );
            })
            .await;
    }

    #[test]
    fn extract_command_binary_owned_basic() {
        assert_eq!(extract_command_binary_owned("git status"), "git");
        assert_eq!(extract_command_binary_owned("cargo build"), "cargo");
        assert_eq!(extract_command_binary_owned("env FOO=bar git log"), "git");
        assert_eq!(extract_command_binary_owned("/usr/bin/git push"), "git");
        assert_eq!(extract_command_binary_owned("FOO=bar baz"), "baz");
        assert_eq!(extract_command_binary_owned(""), "bash");
    }

    #[tokio::test]
    async fn allow_always_for_git_does_not_auto_allow_rm() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let conn = make_conn_async("allow_always").await;
                let (_tmp, perm_path) = temp_perm_path();
                let (gate, handler) = AcpPermissionGate::new(conn, Some(perm_path), Arc::default());
                tokio::task::spawn_local(handler);

                let sid = acp::v1::schema::SessionId::new("s1");
                let tc_git = make_tool_call_with_command("tc1", "git", "git status");
                assert!(
                    gate.check_permission(
                        sid.clone(),
                        GatedCall::Shell { text: "git status" },
                        tc_git
                    )
                    .await
                    .unwrap()
                );

                // Different binary in a new gate backed by reject_once — must not inherit "git" cache.
                let conn2 = make_conn_async("reject_once").await;
                let (_tmp2, perm_path2) = temp_perm_path();
                let (gate2, handler2) =
                    AcpPermissionGate::new(conn2, Some(perm_path2), Arc::default());
                tokio::task::spawn_local(handler2);

                let sid2 = acp::v1::schema::SessionId::new("s2");
                let tc_rm = make_tool_call_with_command("tc2", "rm", "rm /tmp/test");
                assert!(
                    !gate2
                        .check_permission(
                            sid2,
                            GatedCall::Shell {
                                text: "rm /tmp/test"
                            },
                            tc_rm
                        )
                        .await
                        .unwrap()
                );
            })
            .await;
    }

    #[test]
    fn rebuild_persisted_simple_deny_not_lost_when_patterned_present() {
        let mut cache: HashMap<String, PermissionDecision> = HashMap::new();
        cache.insert("web_scrape".to_owned(), PermissionDecision::RejectAlways);
        cache.insert("bash\x01git".to_owned(), PermissionDecision::AllowAlways);
        cache.insert("bash\x01rm".to_owned(), PermissionDecision::RejectAlways);

        let persisted = rebuild_persisted(&cache);

        assert_matches!(persisted.tools.get("web_scrape"), Some(ToolPermission::Simple(s)) if s == "deny",
            "Simple deny for web_scrape was lost: {:?}",
            persisted.tools
        );
        match persisted.tools.get("bash") {
            Some(ToolPermission::Patterned { patterns, .. }) => {
                assert_eq!(patterns.get("git").map(String::as_str), Some("allow"));
                assert_eq!(patterns.get("rm").map(String::as_str), Some("deny"));
            }
            other => panic!("expected Patterned for bash, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn within_gate_allow_git_does_not_allow_rm() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let dir = tempfile::tempdir().unwrap();
                let perm_file = dir.path().join("perms.toml");

                let conn1 = make_conn_async("allow_always").await;
                let (gate1, handler1) =
                    AcpPermissionGate::new(conn1, Some(perm_file.clone()), Arc::default());
                tokio::task::spawn_local(handler1);

                let sid = acp::v1::schema::SessionId::new("s1");
                let tc_git = make_tool_call_with_command("tc1", "git", "git status");
                assert!(
                    gate1
                        .check_permission(
                            sid.clone(),
                            GatedCall::Shell { text: "git status" },
                            tc_git
                        )
                        .await
                        .unwrap()
                );

                tokio::task::yield_now().await;

                let conn2 = make_conn_async("reject_always").await;
                let (gate2, handler2) =
                    AcpPermissionGate::new(conn2, Some(perm_file), Arc::default());
                tokio::task::spawn_local(handler2);

                let sid2 = acp::v1::schema::SessionId::new("s2");
                let tc_rm = make_tool_call_with_command("tc2", "rm", "rm /tmp/test");
                assert!(
                    !gate2
                        .check_permission(
                            sid2,
                            GatedCall::Shell {
                                text: "rm /tmp/test"
                            },
                            tc_rm
                        )
                        .await
                        .unwrap()
                );
            })
            .await;
    }

    #[test]
    fn permission_tmp_uses_pid_suffix() {
        let path = std::path::PathBuf::from("/tmp/perms.toml");
        let pid = std::process::id();
        let tmp = path.with_added_extension(format!("{pid}.tmp"));
        let name = tmp.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("perms.toml."), "unexpected prefix: {name}");
        assert!(name.ends_with(".tmp"), "unexpected suffix: {name}");
    }

    /// With a deny rule present, "Allow always" for an interpreter call or for terminal input
    /// that cannot be analysed still holds for that exact text, and for no other text.
    #[tokio::test(flavor = "current_thread")]
    async fn allow_always_holds_for_the_exact_text_that_cannot_be_analysed() {
        tokio::task::LocalSet::new()
            .run_until(async {
                for level in [AcpAutoApproveLevel::Suggest, AcpAutoApproveLevel::AutoEdit] {
                    let (_dir, path) = temp_perm_path();
                    std::fs::write(&path, "[tools.bash.patterns]\nrm = \"deny\"\n").unwrap();
                    let prompts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                    let conn = make_conn_counting("allow_always", Arc::clone(&prompts)).await;
                    let level = Arc::new(RwLock::new(level));
                    let (gate, handler) = AcpPermissionGate::new(conn, Some(path), level);
                    tokio::task::spawn_local(handler);
                    let session = acp::v1::schema::SessionId::new("s");
                    let prompts_after = async |call: GatedCall<'_>, title: &str, command: &str| {
                        let tool_call = make_tool_call_with_command("tc", title, command);
                        let allowed = gate.check_permission(session.clone(), call, tool_call);
                        assert!(allowed.await.unwrap());
                        prompts.load(std::sync::atomic::Ordering::SeqCst)
                    };

                    for (count, interpreter) in [(1, "ksh"), (3, "fish")] {
                        let first = format!("{interpreter} -c a");
                        let first_call = GatedCall::Shell { text: &first };
                        assert_eq!(prompts_after(first_call, interpreter, &first).await, count);
                        assert_eq!(prompts_after(first_call, interpreter, &first).await, count);
                        let other = format!("{interpreter} -c b");
                        let other_call = GatedCall::Shell { text: &other };
                        assert_eq!(
                            prompts_after(other_call, interpreter, &other).await,
                            count + 1
                        );
                    }
                    let input = GatedCall::TerminalInput {
                        text: "eval \"$X\"\n",
                    };
                    assert_eq!(prompts_after(input, "bash_stdin", "").await, 5);
                    assert_eq!(prompts_after(input, "bash_stdin", "").await, 5);
                }
            })
            .await;
    }

    #[test]
    fn saving_keeps_a_default_beside_patterns() {
        let (_dir, path) = temp_perm_path();
        std::fs::write(
            &path,
            "[tools.bash]\ndefault = \"deny\"\n[tools.bash.patterns]\ngit = \"allow\"\n",
        )
        .unwrap();
        let loaded = StoredRules::load(&path);
        let mut decisions: Vec<_> = loaded.decisions.iter().collect();
        decisions.sort_by_key(|(key, _)| key.as_str());
        for order in [decisions.clone(), decisions.into_iter().rev().collect()] {
            save_persisted(&path, &rebuild_persisted(order));
            let again = StoredRules::load(&path);
            assert!(again.complete);
            assert_eq!(again.decisions, loaded.decisions);
        }
    }

    #[test]
    fn a_file_that_cannot_be_read_as_a_whole_is_marked_incomplete() {
        for (text, readable) in [
            ("this is not valid [[[ toml", 0),
            ("[tool]\nrm = \"deny\"\n", 0),
            ("[tools.bash]\nDefault = \"deny\"\n", 0),
            ("[tools]\nrm = \"Deny\"\n", 0),
            ("[tools]\nrm = \"deny\"\ncurl = \"nope\"\n", 1),
        ] {
            let (_dir, path) = temp_perm_path();
            std::fs::write(&path, text).unwrap();
            let rules = StoredRules::load(&path);
            assert!(!rules.complete, "{text:?}");
            assert_eq!(rules.decisions.len(), readable, "{text:?}");
        }
        let (_dir, path) = temp_perm_path();
        std::fs::write(&path, "[tools.bash]\ndefault = \"ask\"\n").unwrap();
        assert!(StoredRules::load(&path).complete);
    }

    #[tokio::test]
    async fn an_unreadable_file_holds_the_session_at_suggest_and_is_not_written() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let text = "[tools]\nrm = \"Deny\"\n";
                let (_dir, path) = temp_perm_path();
                std::fs::write(&path, text).unwrap();
                let prompts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let conn = make_conn_counting("allow_always", Arc::clone(&prompts)).await;
                let level = Arc::new(RwLock::new(AcpAutoApproveLevel::FullAuto));
                let (gate, handler) = AcpPermissionGate::new(conn, Some(path.clone()), level);
                tokio::task::spawn_local(handler);
                let tool_call = make_tool_call_with_command("tc", "rm", "rm y");
                let session = acp::v1::schema::SessionId::new("s");
                let call = GatedCall::Shell { text: "rm y" };
                let allowed = gate.check_permission(session, call, tool_call).await;
                assert!(allowed.unwrap());
                assert_eq!(prompts.load(std::sync::atomic::Ordering::SeqCst), 1);
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
            })
            .await;
    }
}
