// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Structured JSONL audit logging for tool invocations.
//!
//! Every tool execution produces an [`AuditEntry`] that is serialized as a newline-delimited
//! JSON record and written to the configured destination (stdout or a file).
//!
//! # Configuration
//!
//! Audit logging is controlled by [`AuditConfig`]. When
//! `destination` is `"stdout"`, entries are emitted via `tracing::info!(target: "audit", ...)`.
//! Any other value is treated as a file path opened in append mode.
//!
//! # Security note
//!
//! Audit entries intentionally omit the raw cosine distance from anomaly detection
//! (`embedding_anomalous` is a boolean flag) to prevent threshold reverse-engineering.

use std::collections::VecDeque;
use std::io::Write as _;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use parking_lot::Mutex;
use zeph_common::ToolName;
use zeph_common::error_taxonomy::{ErrorDomain, ToolErrorCategory};
pub use zeph_common::risk::VigilRiskLevel;
use zeph_sanitizer::secret_mask::SecretMaskRegistry;

use crate::config::AuditConfig;

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "The reference form matches the surrounding callback API."
)]
fn is_zero_u8(v: &u8) -> bool {
    *v == 0
}

/// Outbound network call record emitted by HTTP-capable executors.
///
/// Serialized as a JSON Lines record onto the shared audit sink. Consumers
/// distinguish this record from [`AuditEntry`] by the presence of the `kind`
/// field (always `"egress"`).
///
/// # Example JSON output
///
/// ```json
/// {"timestamp":"1712345678","kind":"egress","correlation_id":"a1b2c3d4-...","tool":"fetch",
///  "url":"https://example.com","host":"example.com","method":"GET","status":200,
///  "duration_ms":120,"response_bytes":4096}
/// ```
#[derive(Debug, Clone, serde::Serialize)]
pub struct EgressEvent {
    /// Unix timestamp (seconds) when the request was issued.
    pub timestamp: String,
    /// Record-type discriminator — always `"egress"`. Consumers distinguish
    /// `EgressEvent` from `AuditEntry` by the presence of this field.
    pub kind: &'static str,
    /// Correlation id shared with the parent [`AuditEntry`] (`UUIDv4`, lowercased).
    pub correlation_id: String,
    /// Tool that issued the call (`"web_scrape"`, `"fetch"`, …).
    pub tool: ToolName,
    /// Destination URL (after SSRF/domain validation).
    pub url: String,
    /// Hostname, denormalized for TUI aggregation.
    pub host: String,
    /// HTTP method (`"GET"`, `"POST"`, …).
    pub method: String,
    /// HTTP response status. `None` when the request failed pre-response.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    /// Wall-clock duration from send to end-of-body, in milliseconds.
    pub duration_ms: u64,
    /// Bytes of response body received. Zero on pre-response failure or
    /// when `log_response_bytes = false`.
    pub response_bytes: usize,
    /// Whether the request was blocked before connection.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub blocked: bool,
    /// Block reason: `"allowlist"` | `"blocklist"` | `"ssrf"` | `"scheme"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub block_reason: Option<&'static str>,
    /// Caller and turn-level active skills, propagated from `ToolCall::attribution`.
    #[serde(flatten)]
    pub attribution: crate::executor::CallAttribution,
    /// Redirect hop index (0 for the initial request). Distinguishes per-hop events
    /// sharing the same `correlation_id`.
    #[serde(default, skip_serializing_if = "is_zero_u8")]
    pub hop: u8,
}

impl EgressEvent {
    /// Generate a new `UUIDv4` correlation id for use across a tool call's egress events.
    #[must_use]
    pub fn new_correlation_id() -> String {
        uuid::Uuid::new_v4().to_string()
    }
}

/// Async writer that appends [`AuditEntry`] records to a structured JSONL log.
///
/// Create via [`AuditLogger::from_config`] and share behind an `Arc`. Each executor
/// that should emit audit records accepts the logger via a builder method
/// (e.g. [`ShellExecutor::with_audit`](crate::ShellExecutor::with_audit)).
///
/// # Thread safety and cancellation
///
/// Records are queued in call order and written by [`flush`](Self::flush) on a blocking
/// thread, so dropping the future of [`log`](Self::log) midway neither loses a queued record
/// nor writes it twice. Code that cannot await, such as a `Drop` implementation, uses
/// [`record`](Self::record); the entry is written by the next flush.
#[derive(Debug)]
pub struct AuditLogger {
    destination: AuditDestination,
    secret_mask: OnceLock<Arc<SecretMaskRegistry>>,
}

#[derive(Debug)]
enum AuditDestination {
    Stdout,
    File(Arc<FileSink>),
}

impl AuditDestination {
    fn file(file: std::fs::File) -> Self {
        Self::File(Arc::new(FileSink {
            queue: Mutex::new(VecDeque::new()),
            file: Mutex::new(file),
        }))
    }
}

struct FileSink {
    queue: Mutex<VecDeque<String>>,
    file: Mutex<std::fs::File>,
}

// Queued lines carry command text, so `Debug` must not print them.
impl std::fmt::Debug for FileSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileSink").finish_non_exhaustive()
    }
}

impl FileSink {
    /// Write every queued line. The file lock is taken first so concurrent drains keep order.
    fn drain(&self) {
        let mut file = self.file.lock();
        loop {
            let Some(line) = self.queue.lock().pop_front() else {
                return;
            };
            if let Err(e) = file.write_all(line.as_bytes()).and_then(|()| file.flush()) {
                tracing::error!("failed to write audit log: {e}");
            }
        }
    }
}

/// Why an invocation was refused, failed or altered, as written to `error_category`.
///
/// Serializes as [`label`](Self::label), so the JSONL output holds a flat string.
///
/// # Examples
///
/// ```
/// use zeph_tools::{AuditErrorCategory, ToolErrorCategory};
///
/// assert_eq!(AuditErrorCategory::OutOfScope.label(), "out_of_scope");
/// let category = AuditErrorCategory::from(ToolErrorCategory::Timeout);
/// assert_eq!(category.label(), "timeout");
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AuditErrorCategory {
    /// The tool itself failed; the category comes from the shared error taxonomy.
    Tool(ToolErrorCategory),
    /// A pre-execution check refused the call.
    PreExecutionBlock,
    /// The tool is outside the active capability scope.
    OutOfScope,
    /// An allowed call was denied because the session trajectory reached critical risk.
    TrajectoryCriticalDowngrade,
    /// The trajectory sentinel returned to calm on its own.
    TrajectoryAutoRecover,
    /// The content firewall withheld a tool output.
    VigilBlocked,
    /// The content firewall rewrote a tool output.
    VigilSanitized,
    /// An MCP media attachment failed validation.
    MediaRejected,
}

impl AuditErrorCategory {
    /// The string written to the audit log.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Tool(category) => category.label(),
            Self::PreExecutionBlock => "pre_execution_block",
            Self::OutOfScope => "out_of_scope",
            Self::TrajectoryCriticalDowngrade => "trajectory_critical_downgrade",
            Self::TrajectoryAutoRecover => "trajectory_auto_recover",
            Self::VigilBlocked => "vigil_blocked",
            Self::VigilSanitized => "vigil_sanitized",
            Self::MediaRejected => "media_rejected",
        }
    }
}

impl From<ToolErrorCategory> for AuditErrorCategory {
    fn from(category: ToolErrorCategory) -> Self {
        Self::Tool(category)
    }
}

impl serde::Serialize for AuditErrorCategory {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.label())
    }
}

/// Coarse area of an audit record's failure, as written to `error_domain`.
///
/// Serializes as [`label`](Self::label).
///
/// # Examples
///
/// ```
/// use zeph_tools::{AuditErrorDomain, ErrorDomain};
///
/// assert_eq!(AuditErrorDomain::Security.label(), "security");
/// assert_eq!(AuditErrorDomain::from(ErrorDomain::Action).label(), "action");
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AuditErrorDomain {
    /// The recovery domain of a tool failure from the shared error taxonomy.
    Tool(ErrorDomain),
    /// A security control produced the record.
    Security,
}

impl AuditErrorDomain {
    /// The string written to the audit log.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Tool(domain) => domain.label(),
            Self::Security => "security",
        }
    }
}

impl From<ErrorDomain> for AuditErrorDomain {
    fn from(domain: ErrorDomain) -> Self {
        Self::Tool(domain)
    }
}

impl serde::Serialize for AuditErrorDomain {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.label())
    }
}

/// A single tool invocation record written to the audit log.
///
/// Serialized as a flat JSON object (newline-terminated). Optional fields are omitted
/// when `None` or `false` to keep entries compact.
///
/// # Example JSON output
///
/// ```json
/// {"timestamp":"1712345678","tool":"shell","command":"ls -la","result":{"type":"success"},
///  "duration_ms":12,"exit_code":0,"claim_source":"shell"}
/// ```
#[derive(serde::Serialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent boolean flags; bitflags or enum would obscure semantics without reducing complexity"
)]
pub struct AuditEntry {
    /// Unix timestamp (seconds) when the tool invocation started.
    pub timestamp: String,
    /// Tool identifier (e.g. `"shell"`, `"web_scrape"`, `"fetch"`).
    pub tool: ToolName,
    /// Human-readable command or URL being invoked.
    pub command: String,
    /// Outcome of the invocation.
    pub result: AuditResult,
    /// Wall-clock duration from invocation start to completion, in milliseconds.
    pub duration_ms: u64,
    /// Fine-grained error category. `None` for successful executions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_category: Option<AuditErrorCategory>,
    /// High-level error domain for recovery dispatch. `None` for successful executions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_domain: Option<AuditErrorDomain>,
    /// Invocation phase in which the error occurred per arXiv:2601.16280 taxonomy.
    /// `None` for successful executions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_phase: Option<String>,
    /// Provenance of the tool result. `None` for non-executor audit entries (e.g. policy checks).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claim_source: Option<crate::executor::ClaimSource>,
    /// MCP server ID for tool calls routed through `McpToolExecutor`. `None` for native tools.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_server_id: Option<zeph_common::types::McpServerId>,
    /// Tool output was flagged by regex injection detection.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub injection_flagged: bool,
    /// Tool output was flagged as anomalous by the embedding guard.
    /// Raw cosine distance is NOT stored (prevents threshold reverse-engineering).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub embedding_anomalous: bool,
    /// Tool result crossed the MCP-to-ACP trust boundary (MCP tool result served to an ACP client).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cross_boundary_mcp_to_acp: bool,
    /// Decision recorded by the adversarial policy agent before execution.
    ///
    /// Values: `"allow"`, `"deny:<reason>"`, `"error:<message>"`.
    /// `None` when adversarial policy is disabled or not applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adversarial_policy_decision: Option<String>,
    /// Process exit code for shell tool executions. `None` for non-shell tools.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Whether tool output was truncated before storage. Default false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    /// Policy rule trace that matched this tool call. Populated from `PolicyDecision::trace`.
    /// `None` when policy is disabled or this entry is not from a policy check.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policy_match: Option<String>,
    /// Correlation id shared with any associated [`EgressEvent`] emitted during this
    /// tool call. Generated at `execute_tool_call` entry. `None` for policy-only or
    /// rollback entries that do not map to a network-capable tool call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub correlation_id: Option<String>,
    /// VIGIL risk level when the pre-sanitizer gate flagged this tool output.
    /// `None` when VIGIL did not fire (output was clean or tool was exempt).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vigil_risk: Option<VigilRiskLevel>,
    /// Name of the resolved execution environment (from `[[execution.environments]]`).
    /// `None` when no named environment was selected for this invocation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution_env: Option<String>,
    /// Canonical absolute working directory actually used for this shell invocation.
    /// `None` for non-shell tools or legacy path without a resolved context.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_cwd: Option<String>,
    /// Name of the capability scope active at `tool_definitions()` time (for scope-at-definition audit).
    /// `None` when `ScopedToolExecutor` is not in the chain or the scope is the identity (`general`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_at_definition: Option<String>,
    /// Name of the capability scope active at `execute_tool_call()` dispatch time.
    /// `None` when `ScopedToolExecutor` is not in the chain.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_at_dispatch: Option<String>,
    /// Caller and turn-level active skills, propagated from `ToolCall::attribution`.
    #[serde(flatten)]
    pub attribution: crate::executor::CallAttribution,
    /// Content-origin tag for memory-write audit records (issue #6490, `MemGhost`).
    ///
    /// The `as_str()` output of `zeph_sanitizer::ContentSourceKind` (e.g. `"web_scrape"`,
    /// `"tool_result"`). `None` for non-memory-write entries and for memory writes with
    /// unrecorded provenance.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_kind: Option<String>,
    /// Trust tier for memory-write audit records (issue #6490, `MemGhost`).
    ///
    /// The `as_str()` output of `zeph_sanitizer::ContentTrustLevel` (e.g. `"trusted"`,
    /// `"external_untrusted"`). `None` for non-memory-write entries and for memory writes
    /// with unrecorded provenance.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trust_level: Option<String>,
}

impl AuditEntry {
    /// Build a record with only the fields every producer has: what ran, how it ended and who
    /// asked for it.
    ///
    /// The timestamp is the current time; every other field is empty, `false`, zero or `None`.
    /// Producers set the fields they know with struct update syntax, so a new field does not have
    /// to be added at every call site.
    ///
    /// # Examples
    ///
    /// ```
    /// use zeph_tools::{AuditEntry, AuditResult, CallAttribution, ToolName};
    ///
    /// let entry = AuditEntry {
    ///     command: "ls".to_owned(),
    ///     ..AuditEntry::new(
    ///         ToolName::new("shell"),
    ///         AuditResult::Success,
    ///         CallAttribution::default(),
    ///     )
    /// };
    /// assert_eq!(entry.duration_ms, 0);
    /// assert!(entry.error_category.is_none());
    /// ```
    #[must_use]
    pub fn new(
        tool: ToolName,
        result: AuditResult,
        attribution: crate::executor::CallAttribution,
    ) -> Self {
        Self {
            timestamp: chrono_now(),
            tool,
            command: String::new(),
            result,
            duration_ms: 0,
            error_category: None,
            error_domain: None,
            error_phase: None,
            claim_source: None,
            mcp_server_id: None,
            injection_flagged: false,
            embedding_anomalous: false,
            cross_boundary_mcp_to_acp: false,
            adversarial_policy_decision: None,
            exit_code: None,
            truncated: false,
            policy_match: None,
            correlation_id: None,
            vigil_risk: None,
            execution_env: None,
            resolved_cwd: None,
            scope_at_definition: None,
            scope_at_dispatch: None,
            attribution,
            source_kind: None,
            trust_level: None,
        }
    }

    /// Build a memory-write audit record (issue #6490, `MemGhost`).
    ///
    /// Reuses [`ClaimSource::Memory`](crate::executor::ClaimSource::Memory) and the existing
    /// JSONL sink rather than a parallel log. Every memory write should produce one of these
    /// records regardless of whether the content ended up embedded into Qdrant.
    ///
    /// # Examples
    ///
    /// ```
    /// use zeph_tools::{AuditEntry, CallerId};
    ///
    /// let entry = AuditEntry::memory_write(
    ///     "tool_output",
    ///     "saved: some content preview",
    ///     Some("web_scrape"),
    ///     Some("external_untrusted"),
    /// );
    /// assert_eq!(entry.attribution.caller.as_ref().map(CallerId::as_str), Some("tool_output"));
    /// assert_eq!(entry.trust_level.as_deref(), Some("external_untrusted"));
    /// ```
    #[must_use]
    pub fn memory_write(
        caller_id: impl AsRef<str>,
        preview: impl Into<String>,
        source_kind: Option<&str>,
        trust_level: Option<&str>,
    ) -> Self {
        Self {
            command: preview.into(),
            claim_source: Some(crate::executor::ClaimSource::Memory),
            source_kind: source_kind.map(str::to_owned),
            trust_level: trust_level.map(str::to_owned),
            ..Self::new(
                ToolName::new("memory_write"),
                AuditResult::Success,
                crate::executor::CallAttribution::for_caller(caller_id),
            )
        }
    }

    /// Build the audit record of a call refused by a pre-execution verifier.
    ///
    /// Shared by the parent agent loop and sub-agent loops so a block is audited identically
    /// wherever it is raised.
    ///
    /// # Examples
    ///
    /// ```
    /// use zeph_tools::{AuditEntry, AuditResult, PreDispatchBlock};
    ///
    /// let block = PreDispatchBlock {
    ///     tool: zeph_tools::ToolName::new("bash"),
    ///     verifier: "destructive",
    ///     reason: "rm -rf /".to_owned(),
    ///     args_json: "{}".to_owned(),
    ///     attribution: zeph_tools::CallAttribution::default(),
    /// };
    /// let entry = AuditEntry::pre_execution_block(&block);
    /// assert!(matches!(entry.result, AuditResult::Blocked { .. }));
    /// ```
    #[must_use]
    pub fn pre_execution_block(block: &crate::verifier::PreDispatchBlock) -> Self {
        Self {
            command: block.args_json.clone(),
            error_category: Some(AuditErrorCategory::PreExecutionBlock),
            error_domain: Some(AuditErrorDomain::Security),
            error_phase: Some(
                crate::error_taxonomy::ToolInvocationPhase::Setup
                    .label()
                    .to_owned(),
            ),
            ..Self::new(
                block.tool.clone(),
                AuditResult::Blocked {
                    reason: block.detail(),
                },
                block.attribution.clone(),
            )
        }
    }
}

/// Outcome of a tool invocation, serialized as a tagged JSON object.
///
/// The `type` field selects the variant; additional fields are present only for the
/// relevant variants.
///
/// # Serialization
///
/// ```json
/// {"type":"success"}
/// {"type":"blocked","reason":"sudo"}
/// {"type":"error","message":"exec failed"}
/// {"type":"timeout"}
/// {"type":"allowed"}
/// {"type":"cancelled"}
/// {"type":"rollback","restored":3,"deleted":1}
/// {"type":"rollback_failed","restored":2,"deleted":0,"failed":1,"message":"Permission denied"}
/// ```
#[derive(Debug, serde::Serialize)]
#[serde(tag = "type")]
#[non_exhaustive]
pub enum AuditResult {
    /// The tool executed successfully.
    #[serde(rename = "success")]
    Success,
    /// A pre-execution check let the call through. Says nothing about how the call ended.
    #[serde(rename = "allowed")]
    Allowed,
    /// The call was abandoned by the caller before it finished. It may have had effects.
    #[serde(rename = "cancelled")]
    Cancelled,
    /// The tool invocation was blocked by policy before execution.
    #[serde(rename = "blocked")]
    Blocked {
        /// The matched blocklist pattern or policy rule that triggered the block.
        reason: String,
    },
    /// The tool attempted execution but failed with an error.
    #[serde(rename = "error")]
    Error {
        /// Human-readable error description.
        message: String,
    },
    /// The tool exceeded its configured timeout.
    #[serde(rename = "timeout")]
    Timeout,
    /// A transactional rollback was performed after a failed execution.
    #[serde(rename = "rollback")]
    Rollback {
        /// Number of files restored to their pre-execution snapshot.
        restored: usize,
        /// Number of newly-created files that were deleted during rollback.
        deleted: usize,
    },
    /// A rollback that could not undo every change: the files are left partly restored.
    #[serde(rename = "rollback_failed")]
    RollbackFailed {
        /// Number of files restored to their pre-execution snapshot.
        restored: usize,
        /// Number of newly-created files that were deleted during rollback.
        deleted: usize,
        /// Number of snapshot entries that stay as the command left them.
        failed: usize,
        /// The first error met.
        message: String,
    },
}

impl AuditLogger {
    /// Create a new `AuditLogger` from config.
    ///
    /// When `tui_mode` is `true` and `config.destination` is `"stdout"`, the
    /// destination is redirected to a file (`audit.jsonl` in the current directory)
    /// to avoid corrupting the TUI output with raw JSON lines.
    ///
    /// # Errors
    ///
    /// Returns an error if a file destination cannot be opened.
    #[expect(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "The async signature is retained to keep this interface consistent with its async call path."
    )]
    pub async fn from_config(config: &AuditConfig, tui_mode: bool) -> Result<Self, std::io::Error> {
        use zeph_config::AuditDestination as CfgDest;

        let destination = match &config.destination {
            CfgDest::Stdout if tui_mode => {
                tracing::warn!("TUI mode: audit stdout redirected to file audit.jsonl");
                AuditDestination::file(zeph_common::fs_secure::append_private(Path::new(
                    "audit.jsonl",
                ))?)
            }
            CfgDest::File(path) => {
                AuditDestination::file(zeph_common::fs_secure::append_private(path)?)
            }
            _ => AuditDestination::Stdout,
        };

        Ok(Self {
            destination,
            secret_mask: OnceLock::new(),
        })
    }

    /// Keeps the secrets of `registry` out of every record queued from now on.
    ///
    /// Tool arguments reach executors with secret placeholders already resolved, so a record built
    /// from them would hold the values. Each registered value is written as its placeholder. The
    /// first registry attached stays for the life of the logger.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::sync::Arc;
    /// use zeph_sanitizer::secret_mask::SecretMaskRegistry;
    /// use zeph_tools::{AuditConfig, AuditLogger};
    ///
    /// # async fn demo() -> std::io::Result<()> {
    /// let logger = AuditLogger::from_config(&AuditConfig::default(), false).await?;
    /// logger.attach_secret_mask(Arc::new(SecretMaskRegistry::new()));
    /// # Ok(())
    /// # }
    /// ```
    pub fn attach_secret_mask(&self, registry: Arc<SecretMaskRegistry>) {
        self.secret_mask.get_or_init(|| registry);
    }

    /// `text` with every registered secret written as its placeholder.
    ///
    /// For callers that shorten a record field themselves: masking has to see the whole text,
    /// because a cut can split a secret so that it no longer matches.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::sync::Arc;
    /// use zeph_sanitizer::SecretCategory;
    /// use zeph_sanitizer::secret_mask::SecretMaskRegistry;
    /// use zeph_tools::{AuditConfig, AuditLogger};
    ///
    /// # #[tokio::main(flavor = "current_thread")]
    /// # async fn main() -> std::io::Result<()> {
    /// let registry = Arc::new(SecretMaskRegistry::new());
    /// registry.register("KEY", "supersecretvalue1", SecretCategory::ApiKey);
    ///
    /// let logger = AuditLogger::from_config(&AuditConfig::default(), false).await?;
    /// logger.attach_secret_mask(registry);
    ///
    /// assert!(!logger.mask_text("key: supersecretvalue1").contains("supersecret"));
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn mask_text(&self, text: &str) -> String {
        let mut value = serde_json::Value::String(text.to_owned());
        if let Some(registry) = self.secret_mask.get() {
            mask_strings(&mut value, registry);
        }
        match value {
            serde_json::Value::String(masked) => masked,
            other => other.to_string(),
        }
    }

    /// Call arguments as written to `command`: masked, serialized and cut to 500 characters.
    ///
    /// Masking runs first, before JSON escaping or the cut can change or split a secret.
    pub(crate) fn params_text(
        &self,
        params: &serde_json::Map<String, serde_json::Value>,
    ) -> String {
        let mut params = serde_json::Value::Object(params.clone());
        if let Some(registry) = self.secret_mask.get() {
            mask_strings(&mut params, registry);
        }
        let text = params.to_string();
        if text.chars().count() > 500 {
            let cut: String = text.chars().take(497).collect();
            format!("{cut}\u{2026}")
        } else {
            text
        }
    }

    fn to_line(&self, record: &impl serde::Serialize) -> serde_json::Result<String> {
        let Some(registry) = self.secret_mask.get().filter(|r| !r.is_empty()) else {
            return serde_json::to_string(record);
        };
        let mut record = serde_json::to_value(record)?;
        mask_strings(&mut record, registry);
        serde_json::to_string(&record)
    }

    /// Serialize `entry` to JSON and append it to the configured destination.
    ///
    /// Serialization errors are logged via `tracing::error!` and silently swallowed so
    /// that audit failures never interrupt tool execution.
    pub async fn log(&self, entry: &AuditEntry) {
        self.record(entry);
        self.flush().await;
    }

    /// Queue `entry` without waiting, for callers that cannot await.
    ///
    /// A file destination receives the entry at the next [`flush`](Self::flush), after every
    /// entry queued earlier. A stdout destination emits it at once. Entries still queued when the
    /// process is killed are lost.
    ///
    /// # Examples
    ///
    /// ```
    /// use zeph_tools::{AuditEntry, AuditLogger, AuditResult, CallAttribution, ToolName};
    ///
    /// # async fn demo(logger: &AuditLogger) {
    /// logger.record(&AuditEntry::new(
    ///     ToolName::new("bash"),
    ///     AuditResult::Cancelled,
    ///     CallAttribution::default(),
    /// ));
    /// logger.flush().await;
    /// # }
    /// ```
    pub fn record(&self, entry: &AuditEntry) {
        self.enqueue(entry, "audit entry");
    }

    /// Write every entry queued before this call, in order.
    ///
    /// Call it at the next point that can await after [`record`](Self::record), and at shutdown.
    /// Dropping the returned future does not stop a write that has started.
    pub async fn flush(&self) {
        let AuditDestination::File(sink) = &self.destination else {
            return;
        };
        let sink = Arc::clone(sink);
        if let Err(e) = tokio::task::spawn_blocking(move || sink.drain()).await {
            tracing::error!("failed to flush audit log: {e}");
        }
    }

    /// Serialize an [`EgressEvent`] onto the same JSONL destination as [`AuditEntry`].
    ///
    /// Ordering with respect to [`AuditLogger::log`] is preserved by the shared queue.
    ///
    /// Serialization errors are logged via `tracing::error!` and silently swallowed
    /// so that egress logging failures never interrupt tool execution.
    pub async fn log_egress(&self, event: &EgressEvent) {
        self.enqueue(event, "egress event");
        self.flush().await;
    }

    fn enqueue(&self, record: &impl serde::Serialize, what: &str) {
        let json = match self.to_line(record) {
            Ok(j) => j,
            Err(err) => {
                tracing::error!("{what} serialization failed: {err}");
                return;
            }
        };

        match &self.destination {
            AuditDestination::Stdout => {
                tracing::info!(target: "audit", "{json}");
            }
            AuditDestination::File(sink) => sink.queue.lock().push_back(format!("{json}\n")),
        }
    }
}

fn mask_strings(value: &mut serde_json::Value, registry: &SecretMaskRegistry) {
    use serde_json::Value;

    match value {
        Value::String(text) => {
            // A record may hold arguments as JSON text, where a secret appears escaped.
            if text.starts_with('{')
                && let Ok(mut nested @ Value::Object(_)) = serde_json::from_str(text)
            {
                mask_strings(&mut nested, registry);
                *text = nested.to_string();
            }
            if registry.would_mask(text) {
                *text = registry.mask(text);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|v| mask_strings(v, registry)),
        Value::Object(map) => map.values_mut().for_each(|v| mask_strings(v, registry)),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// Log a per-tool risk summary at startup when `audit.tool_risk_summary = true`.
///
/// Each entry records tool name, privilege level (static mapping by tool id), and the
/// expected input sanitization method. This is a design-time inventory label —
/// NOT a runtime guarantee that sanitization is functioning correctly.
pub fn log_tool_risk_summary(tool_ids: &[&str]) {
    // Static privilege mapping: tool id prefix → (privilege level, expected sanitization).
    // "high" = can execute arbitrary OS commands; "medium" = network/filesystem access;
    // "low" = schema-validated parameters only.
    fn classify(id: &str) -> (&'static str, &'static str) {
        if id.starts_with("shell") || id == "bash" || id == "exec" {
            ("high", "env_blocklist + command_blocklist")
        } else if id.starts_with("web_scrape") || id == "fetch" || id.starts_with("scrape") {
            ("medium", "validate_url + SSRF + domain_policy")
        } else if id.starts_with("file_write")
            || id.starts_with("file_read")
            || id.starts_with("file")
        {
            ("medium", "path_sandbox")
        } else {
            ("low", "schema_only")
        }
    }

    for &id in tool_ids {
        let (privilege, sanitization) = classify(id);
        tracing::info!(
            tool = id,
            privilege_level = privilege,
            expected_sanitization = sanitization,
            "tool risk summary"
        );
    }
}

/// Returns the current Unix timestamp as a decimal string.
///
/// Used to populate [`AuditEntry::timestamp`]. Returns `"0"` if the system clock
/// is before the Unix epoch (which should never happen in practice).
#[must_use]
pub fn chrono_now() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    format!("{secs}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_entry_serialization() {
        let entry = AuditEntry {
            source_kind: None,
            trust_level: None,
            timestamp: "1234567890".into(),
            tool: "shell".into(),
            command: "echo hello".into(),
            result: AuditResult::Success,
            duration_ms: 42,
            error_category: None,
            error_domain: None,
            error_phase: None,
            claim_source: None,
            mcp_server_id: None,
            injection_flagged: false,
            embedding_anomalous: false,
            cross_boundary_mcp_to_acp: false,
            adversarial_policy_decision: None,
            exit_code: None,
            truncated: false,
            policy_match: None,
            correlation_id: None,
            attribution: crate::CallAttribution::default(),
            vigil_risk: None,
            execution_env: None,
            resolved_cwd: None,
            scope_at_definition: None,
            scope_at_dispatch: None,
        };
        let json = serde_json::to_string(&entry).unwrap();
        assert!(json.contains("\"type\":\"success\""));
        assert!(json.contains("\"tool\":\"shell\""));
        assert!(json.contains("\"duration_ms\":42"));
    }

    #[test]
    fn audit_result_blocked_serialization() {
        let entry = AuditEntry {
            source_kind: None,
            trust_level: None,
            timestamp: "0".into(),
            tool: "shell".into(),
            command: "sudo rm".into(),
            result: AuditResult::Blocked {
                reason: "blocked command: sudo".into(),
            },
            duration_ms: 0,
            error_category: Some(ToolErrorCategory::PolicyBlocked.into()),
            error_domain: Some(ErrorDomain::Action.into()),
            error_phase: None,
            claim_source: None,
            mcp_server_id: None,
            injection_flagged: false,
            embedding_anomalous: false,
            cross_boundary_mcp_to_acp: false,
            adversarial_policy_decision: None,
            exit_code: None,
            truncated: false,
            policy_match: None,
            correlation_id: None,
            attribution: crate::CallAttribution::default(),
            vigil_risk: None,
            execution_env: None,
            resolved_cwd: None,
            scope_at_definition: None,
            scope_at_dispatch: None,
        };
        let json = serde_json::to_string(&entry).unwrap();
        assert!(json.contains("\"type\":\"blocked\""));
        assert!(json.contains("\"reason\""));
    }

    #[test]
    fn audit_result_error_serialization() {
        let entry = AuditEntry {
            source_kind: None,
            trust_level: None,
            timestamp: "0".into(),
            tool: "shell".into(),
            command: "bad".into(),
            result: AuditResult::Error {
                message: "exec failed".into(),
            },
            duration_ms: 0,
            error_category: None,
            error_domain: None,
            error_phase: None,
            claim_source: None,
            mcp_server_id: None,
            injection_flagged: false,
            embedding_anomalous: false,
            cross_boundary_mcp_to_acp: false,
            adversarial_policy_decision: None,
            exit_code: None,
            truncated: false,
            policy_match: None,
            correlation_id: None,
            attribution: crate::CallAttribution::default(),
            vigil_risk: None,
            execution_env: None,
            resolved_cwd: None,
            scope_at_definition: None,
            scope_at_dispatch: None,
        };
        let json = serde_json::to_string(&entry).unwrap();
        assert!(json.contains("\"type\":\"error\""));
    }

    #[test]
    fn audit_result_timeout_serialization() {
        let entry = AuditEntry {
            source_kind: None,
            trust_level: None,
            timestamp: "0".into(),
            tool: "shell".into(),
            command: "sleep 999".into(),
            result: AuditResult::Timeout,
            duration_ms: 30000,
            error_category: Some(ToolErrorCategory::Timeout.into()),
            error_domain: Some(ErrorDomain::System.into()),
            error_phase: None,
            claim_source: None,
            mcp_server_id: None,
            injection_flagged: false,
            embedding_anomalous: false,
            cross_boundary_mcp_to_acp: false,
            adversarial_policy_decision: None,
            exit_code: None,
            truncated: false,
            policy_match: None,
            correlation_id: None,
            attribution: crate::CallAttribution::default(),
            vigil_risk: None,
            execution_env: None,
            resolved_cwd: None,
            scope_at_definition: None,
            scope_at_dispatch: None,
        };
        let json = serde_json::to_string(&entry).unwrap();
        assert!(json.contains("\"type\":\"timeout\""));
    }

    #[tokio::test]
    async fn audit_logger_stdout() {
        let config = AuditConfig {
            enabled: true,
            destination: crate::config::AuditDestination::Stdout,
            ..Default::default()
        };
        let logger = AuditLogger::from_config(&config, false).await.unwrap();
        let entry = AuditEntry {
            source_kind: None,
            trust_level: None,
            timestamp: "0".into(),
            tool: "shell".into(),
            command: "echo test".into(),
            result: AuditResult::Success,
            duration_ms: 1,
            error_category: None,
            error_domain: None,
            error_phase: None,
            claim_source: None,
            mcp_server_id: None,
            injection_flagged: false,
            embedding_anomalous: false,
            cross_boundary_mcp_to_acp: false,
            adversarial_policy_decision: None,
            exit_code: None,
            truncated: false,
            policy_match: None,
            correlation_id: None,
            attribution: crate::CallAttribution::default(),
            vigil_risk: None,
            execution_env: None,
            resolved_cwd: None,
            scope_at_definition: None,
            scope_at_dispatch: None,
        };
        logger.log(&entry).await;
    }

    #[tokio::test]
    async fn audit_logger_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.log");
        let config = AuditConfig {
            enabled: true,
            destination: crate::config::AuditDestination::File(path.clone()),
            ..Default::default()
        };
        let logger = AuditLogger::from_config(&config, false).await.unwrap();
        let entry = AuditEntry {
            source_kind: None,
            trust_level: None,
            timestamp: "0".into(),
            tool: "shell".into(),
            command: "echo test".into(),
            result: AuditResult::Success,
            duration_ms: 1,
            error_category: None,
            error_domain: None,
            error_phase: None,
            claim_source: None,
            mcp_server_id: None,
            injection_flagged: false,
            embedding_anomalous: false,
            cross_boundary_mcp_to_acp: false,
            adversarial_policy_decision: None,
            exit_code: None,
            truncated: false,
            policy_match: None,
            correlation_id: None,
            attribution: crate::CallAttribution::default(),
            vigil_risk: None,
            execution_env: None,
            resolved_cwd: None,
            scope_at_definition: None,
            scope_at_dispatch: None,
        };
        logger.log(&entry).await;

        let content = tokio::fs::read_to_string(&path).await.unwrap();
        assert!(content.contains("\"tool\":\"shell\""));
    }

    fn cancelled_entry(command: &str) -> AuditEntry {
        AuditEntry {
            command: command.to_owned(),
            ..AuditEntry::new(
                "shell".into(),
                AuditResult::Cancelled,
                crate::CallAttribution::default(),
            )
        }
    }

    #[tokio::test]
    async fn recorded_entries_are_written_by_flush_in_call_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.log");
        let config = AuditConfig {
            enabled: true,
            destination: crate::config::AuditDestination::File(path.clone()),
            ..Default::default()
        };
        let logger = AuditLogger::from_config(&config, false).await.unwrap();

        logger.record(&cancelled_entry("first"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
        assert!(!format!("{logger:?}").contains("first"));
        logger.log(&cancelled_entry("second")).await;
        logger.record(&cancelled_entry("third"));
        logger.flush().await;
        logger.flush().await;

        let content = std::fs::read_to_string(&path).unwrap();
        let commands: Vec<String> = content
            .lines()
            .map(|line| {
                let value: serde_json::Value = serde_json::from_str(line).unwrap();
                assert_eq!(value["result"]["type"], "cancelled");
                value["command"].as_str().unwrap().to_owned()
            })
            .collect();
        assert_eq!(commands, ["first", "second", "third"]);
    }

    #[tokio::test]
    async fn audit_logger_file_write_error_logged() {
        let config = AuditConfig {
            enabled: true,
            destination: crate::config::AuditDestination::File("/nonexistent/dir/audit.log".into()),
            ..Default::default()
        };
        let result = AuditLogger::from_config(&config, false).await;
        assert!(result.is_err());
    }

    #[test]
    fn claim_source_serde_roundtrip() {
        use crate::executor::ClaimSource;
        let cases = [
            (ClaimSource::Shell, "\"shell\""),
            (ClaimSource::FileSystem, "\"file_system\""),
            (ClaimSource::WebScrape, "\"web_scrape\""),
            (ClaimSource::Mcp, "\"mcp\""),
            (ClaimSource::A2a, "\"a2a\""),
            (ClaimSource::PeerMessage, "\"peer_message\""),
            (ClaimSource::UserAnswer, "\"user_answer\""),
            (ClaimSource::SkillResource, "\"skill_resource\""),
            (ClaimSource::CodeSearch, "\"code_search\""),
            (ClaimSource::Diagnostics, "\"diagnostics\""),
            (ClaimSource::Memory, "\"memory\""),
        ];
        for (variant, expected_json) in cases {
            let serialized = serde_json::to_string(&variant).unwrap();
            assert_eq!(serialized, expected_json, "serialize {variant:?}");
            let deserialized: ClaimSource = serde_json::from_str(&serialized).unwrap();
            assert_eq!(deserialized, variant, "deserialize {variant:?}");
        }
    }

    #[test]
    fn audit_entry_claim_source_none_omitted() {
        let entry = AuditEntry {
            source_kind: None,
            trust_level: None,
            timestamp: "0".into(),
            tool: "shell".into(),
            command: "echo".into(),
            result: AuditResult::Success,
            duration_ms: 1,
            error_category: None,
            error_domain: None,
            error_phase: None,
            claim_source: None,
            mcp_server_id: None,
            injection_flagged: false,
            embedding_anomalous: false,
            cross_boundary_mcp_to_acp: false,
            adversarial_policy_decision: None,
            exit_code: None,
            truncated: false,
            policy_match: None,
            correlation_id: None,
            attribution: crate::CallAttribution::default(),
            vigil_risk: None,
            execution_env: None,
            resolved_cwd: None,
            scope_at_definition: None,
            scope_at_dispatch: None,
        };
        let json = serde_json::to_string(&entry).unwrap();
        assert!(
            !json.contains("claim_source"),
            "claim_source must be omitted when None: {json}"
        );
    }

    #[test]
    fn audit_entry_claim_source_some_present() {
        use crate::executor::ClaimSource;
        let entry = AuditEntry {
            source_kind: None,
            trust_level: None,
            timestamp: "0".into(),
            tool: "shell".into(),
            command: "echo".into(),
            result: AuditResult::Success,
            duration_ms: 1,
            error_category: None,
            error_domain: None,
            error_phase: None,
            claim_source: Some(ClaimSource::Shell),
            mcp_server_id: None,
            injection_flagged: false,
            embedding_anomalous: false,
            cross_boundary_mcp_to_acp: false,
            adversarial_policy_decision: None,
            exit_code: None,
            truncated: false,
            policy_match: None,
            correlation_id: None,
            attribution: crate::CallAttribution::default(),
            vigil_risk: None,
            execution_env: None,
            resolved_cwd: None,
            scope_at_definition: None,
            scope_at_dispatch: None,
        };
        let json = serde_json::to_string(&entry).unwrap();
        assert!(
            json.contains("\"claim_source\":\"shell\""),
            "expected claim_source=shell in JSON: {json}"
        );
    }

    #[tokio::test]
    async fn audit_logger_multiple_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.log");
        let config = AuditConfig {
            enabled: true,
            destination: crate::config::AuditDestination::File(path.clone()),
            ..Default::default()
        };
        let logger = AuditLogger::from_config(&config, false).await.unwrap();

        for i in 0..5 {
            let entry = AuditEntry {
                source_kind: None,
                trust_level: None,
                timestamp: i.to_string(),
                tool: "shell".into(),
                command: format!("cmd{i}"),
                result: AuditResult::Success,
                duration_ms: i,
                error_category: None,
                error_domain: None,
                error_phase: None,
                claim_source: None,
                mcp_server_id: None,
                injection_flagged: false,
                embedding_anomalous: false,
                cross_boundary_mcp_to_acp: false,
                adversarial_policy_decision: None,
                exit_code: None,
                truncated: false,
                policy_match: None,
                correlation_id: None,
                attribution: crate::CallAttribution::default(),
                vigil_risk: None,
                execution_env: None,
                resolved_cwd: None,
                scope_at_definition: None,
                scope_at_dispatch: None,
            };
            logger.log(&entry).await;
        }

        let content = tokio::fs::read_to_string(&path).await.unwrap();
        assert_eq!(content.lines().count(), 5);
    }

    #[test]
    fn audit_entry_exit_code_serialized() {
        let entry = AuditEntry {
            source_kind: None,
            trust_level: None,
            timestamp: "0".into(),
            tool: "shell".into(),
            command: "echo hi".into(),
            result: AuditResult::Success,
            duration_ms: 5,
            error_category: None,
            error_domain: None,
            error_phase: None,
            claim_source: None,
            mcp_server_id: None,
            injection_flagged: false,
            embedding_anomalous: false,
            cross_boundary_mcp_to_acp: false,
            adversarial_policy_decision: None,
            exit_code: Some(0),
            truncated: false,
            policy_match: None,
            correlation_id: None,
            attribution: crate::CallAttribution::default(),
            vigil_risk: None,
            execution_env: None,
            resolved_cwd: None,
            scope_at_definition: None,
            scope_at_dispatch: None,
        };
        let json = serde_json::to_string(&entry).unwrap();
        assert!(
            json.contains("\"exit_code\":0"),
            "exit_code must be serialized: {json}"
        );
    }

    #[test]
    fn audit_entry_exit_code_none_omitted() {
        let entry = AuditEntry {
            source_kind: None,
            trust_level: None,
            timestamp: "0".into(),
            tool: "file".into(),
            command: "read /tmp/x".into(),
            result: AuditResult::Success,
            duration_ms: 1,
            error_category: None,
            error_domain: None,
            error_phase: None,
            claim_source: None,
            mcp_server_id: None,
            injection_flagged: false,
            embedding_anomalous: false,
            cross_boundary_mcp_to_acp: false,
            adversarial_policy_decision: None,
            exit_code: None,
            truncated: false,
            policy_match: None,
            correlation_id: None,
            attribution: crate::CallAttribution::default(),
            vigil_risk: None,
            execution_env: None,
            resolved_cwd: None,
            scope_at_definition: None,
            scope_at_dispatch: None,
        };
        let json = serde_json::to_string(&entry).unwrap();
        assert!(
            !json.contains("exit_code"),
            "exit_code None must be omitted: {json}"
        );
    }

    #[test]
    fn log_tool_risk_summary_does_not_panic() {
        log_tool_risk_summary(&[
            "shell",
            "bash",
            "exec",
            "web_scrape",
            "fetch",
            "scrape_page",
            "file_write",
            "file_read",
            "file_delete",
            "memory_search",
            "unknown_tool",
        ]);
    }

    #[test]
    fn log_tool_risk_summary_empty_input_does_not_panic() {
        log_tool_risk_summary(&[]);
    }

    #[test]
    fn audit_error_category_labels_are_the_logged_strings() {
        let table = [
            (AuditErrorCategory::PreExecutionBlock, "pre_execution_block"),
            (AuditErrorCategory::OutOfScope, "out_of_scope"),
            (
                AuditErrorCategory::TrajectoryCriticalDowngrade,
                "trajectory_critical_downgrade",
            ),
            (
                AuditErrorCategory::TrajectoryAutoRecover,
                "trajectory_auto_recover",
            ),
            (AuditErrorCategory::VigilBlocked, "vigil_blocked"),
            (AuditErrorCategory::VigilSanitized, "vigil_sanitized"),
            (AuditErrorCategory::MediaRejected, "media_rejected"),
            (
                ToolErrorCategory::PolicyBlocked.into(),
                ToolErrorCategory::PolicyBlocked.label(),
            ),
        ];
        for (category, label) in table {
            assert_eq!(category.label(), label);
            assert_eq!(serde_json::to_value(category).unwrap(), label);
        }
        assert_eq!(AuditErrorDomain::Security.label(), "security");
        assert_eq!(
            AuditErrorDomain::from(ErrorDomain::System).label(),
            "system"
        );
    }

    #[test]
    fn new_entry_serializes_only_the_given_fields() {
        let entry = AuditEntry::new(
            ToolName::new("shell"),
            AuditResult::Timeout,
            crate::CallAttribution::for_caller("alice"),
        );
        let json = serde_json::to_value(&entry).unwrap();
        let object = json.as_object().unwrap();
        let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "caller_id",
                "command",
                "duration_ms",
                "result",
                "timestamp",
                "tool"
            ]
        );
        assert_eq!(object["caller_id"], "alice");
    }

    #[tokio::test]
    async fn attached_secret_mask_covers_text_and_json_fields() {
        let secret = "first line\n\"second\" line";
        let registry = Arc::new(SecretMaskRegistry::new());
        registry.register("KEY", secret, zeph_sanitizer::SecretCategory::Password);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.log");
        let config = crate::config::AuditConfig {
            destination: crate::config::AuditDestination::File(path.clone()),
            ..Default::default()
        };
        let logger = AuditLogger::from_config(&config, false).await.unwrap();
        logger.attach_secret_mask(Arc::clone(&registry));

        for command in [
            format!("echo {secret}"),
            serde_json::json!({ "command": secret }).to_string(),
        ] {
            let entry = AuditEntry {
                command,
                ..AuditEntry::new(
                    ToolName::new("bash"),
                    AuditResult::Error {
                        message: secret.to_owned(),
                    },
                    crate::executor::CallAttribution::default(),
                )
            };
            logger.log(&entry).await;
        }

        let log = std::fs::read_to_string(&path).unwrap();
        assert_eq!(log.lines().count(), 2);
        assert!(
            !log.contains("second"),
            "part of the secret was written: {log}"
        );
        assert_eq!(log.matches("<SECRET:password:").count(), 4);
    }
}
