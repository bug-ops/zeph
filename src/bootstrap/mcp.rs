// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::HashMap;
use std::sync::Arc;

use std::sync::RwLock;
use zeph_common::secret::Secret;
use zeph_db::DbPool;
use zeph_llm::any::AnyProvider;
use zeph_memory::QdrantOps;

use crate::bootstrap::VaultCredentialStore;
use zeph_core::config::{Config, OAuthTokenStorage};
use zeph_core::vault::AgeVaultProvider;

#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "The default manager constructor is retained for callers that do not provide a shared vault"
    )
)]
pub fn create_mcp_manager(config: &Config, suppress_stderr: bool) -> zeph_mcp::McpManager {
    create_mcp_manager_with_vault(config, suppress_stderr, None)
}

/// Create an `McpManager` with an optional shared vault for OAuth credential stores.
///
/// When `vault` is `Some`, OAuth servers with `token_storage = "vault"` will use
/// `VaultCredentialStore` backed by the provided age vault.
pub fn create_mcp_manager_with_vault(
    config: &Config,
    suppress_stderr: bool,
    vault: Option<&Arc<RwLock<AgeVaultProvider>>>,
) -> zeph_mcp::McpManager {
    let entries: Vec<zeph_mcp::ServerEntry> = config
        .mcp
        .servers
        .iter()
        .map(|s| {
            let transport = build_transport(s, vault);
            let roots = s
                .roots
                .iter()
                .map(|r| zeph_mcp::roots::make_root(&r.uri, r.name.as_deref()))
                .collect::<Vec<_>>();
            let elicitation_enabled = s
                .elicitation_enabled
                .unwrap_or(config.mcp.elicitation_enabled);
            zeph_mcp::ServerEntry {
                id: s.id.clone(),
                transport,
                timeout: std::time::Duration::from_secs(s.timeout),
                trust_level: s.trust_level,
                tool_allowlist: s.tool_allowlist.clone(),
                allow_untrusted_without_allowlist: s.allow_untrusted_without_allowlist,
                expected_tools: s.expected_tools.clone(),
                roots,
                tool_metadata: s.tool_metadata.clone(),
                elicitation_enabled,
                elicitation_timeout_secs: config.mcp.elicitation_timeout,
                env_isolation: s.env_isolation.unwrap_or(config.mcp.default_env_isolation),
                media_passthrough: s.media_passthrough,
            }
        })
        .collect();

    let policy_entries: Vec<(String, zeph_config::McpPolicy)> = config
        .mcp
        .servers
        .iter()
        .map(|s| (s.id.to_string(), s.policy.clone()))
        .collect();
    let enforcer = zeph_mcp::PolicyEnforcer::new(policy_entries);
    let mut manager = zeph_mcp::McpManager::with_elicitation_capacity(
        entries,
        config.mcp.allowed_commands.clone(),
        enforcer,
        config.mcp.elicitation_queue_capacity,
    )
    .with_suppress_stderr(suppress_stderr)
    .with_description_limits(
        config.mcp.max_description_bytes,
        config.mcp.max_instructions_bytes,
    )
    .with_lock_tool_list(config.mcp.lock_tool_list)
    .with_max_connect_attempts(config.mcp.max_connect_attempts)
    .with_startup_retry_backoff_ms(config.mcp.startup_retry_backoff_ms);
    if let Some(secs) = config.mcp.tool_timeout_secs {
        manager = manager.with_tool_timeout_secs(secs);
    }

    // Register OAuth credential stores
    for s in &config.mcp.servers {
        let Some(ref oauth) = s.oauth else { continue };
        if !oauth.enabled {
            continue;
        }
        let store: Arc<dyn rmcp::transport::auth::CredentialStore> = match oauth.token_storage {
            OAuthTokenStorage::Vault => {
                if let Some(vault_arc) = vault {
                    Arc::new(VaultCredentialStore::new(
                        s.id.as_str(),
                        Arc::clone(vault_arc),
                    ))
                } else {
                    tracing::warn!(
                        server_id = %s.id,
                        "OAuth token_storage=vault but no vault provided — falling back to memory"
                    );
                    Arc::new(rmcp::transport::auth::InMemoryCredentialStore::new())
                }
            }
            OAuthTokenStorage::Memory => {
                Arc::new(rmcp::transport::auth::InMemoryCredentialStore::new())
            }
            _ => Arc::new(rmcp::transport::auth::InMemoryCredentialStore::new()),
        };
        manager = manager.with_oauth_credential_store(s.id.clone(), store);
    }

    manager
}

fn build_transport(
    s: &zeph_core::config::McpServerConfig,
    vault: Option<&Arc<RwLock<AgeVaultProvider>>>,
) -> zeph_mcp::McpTransport {
    if let Some(ref oauth) = s.oauth
        && oauth.enabled
    {
        // OAuth transport: URL required
        let url = s.url.clone().unwrap_or_default();
        let identity = zeph_mcp::OAuthIdentity::resolve(&oauth.client, |key| {
            vault.and_then(|v| {
                v.read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(key)
                    .map(Secret::new)
            })
        });
        return zeph_mcp::McpTransport::OAuth {
            url,
            identity,
            scopes: oauth.scopes.clone(),
            callback_port: oauth.callback_port,
            client_name: oauth.client_name.clone(),
        };
    }

    if let Some(ref url) = s.url {
        // HTTP transport: resolve vault references in headers
        let resolved_headers: HashMap<String, String> = s
            .headers
            .iter()
            .map(|(k, v)| {
                let resolved = resolve_vault_ref(v, vault);
                (k.clone(), resolved)
            })
            .collect();
        return zeph_mcp::McpTransport::Http {
            url: url.clone(),
            headers: resolved_headers,
        };
    }

    // Stdio transport
    zeph_mcp::McpTransport::Stdio {
        command: s.command.clone().unwrap_or_default(),
        args: s.args.clone(),
        env: s.env.clone(),
    }
}

/// Resolve vault references of the form `${VAULT_KEY}` in a string value.
///
/// Handles both exact references (`"${KEY}"`) and embedded references
/// (`"Bearer ${KEY}"`, `"Token ${A} and ${B}"`). Each `${KEY}` placeholder is
/// replaced with the corresponding vault value.
///
/// This runs at startup time and is acceptable as blocking I/O.
#[expect(
    clippy::string_slice,
    reason = "offsets come from find on the same string and the delimiters are ASCII"
)]
fn resolve_vault_ref(value: &str, vault: Option<&Arc<RwLock<AgeVaultProvider>>>) -> String {
    if !value.contains("${") {
        return value.to_owned();
    }

    let Some(vault_arc) = vault else {
        tracing::warn!(
            "vault reference(s) in '{}' cannot be resolved: no vault configured",
            value
        );
        return value.to_owned();
    };

    let guard = vault_arc
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut result = value.to_owned();
    let mut search_from = 0;

    while let Some(start) = result[search_from..].find("${") {
        let abs_start = search_from + start;
        let after_brace = abs_start + 2; // skip "${"
        if let Some(end_offset) = result[after_brace..].find('}') {
            let key = result[after_brace..after_brace + end_offset].to_owned();
            let placeholder = format!("${{{key}}}");
            if let Some(resolved) = guard.get(&key) {
                result = result.replacen(&placeholder, resolved, 1);
                // Don't advance past the replacement — it may contain further references
                // (unlikely in practice, but safe to handle).
            } else {
                tracing::warn!("vault reference '${{{key}}}' not found in vault");
                // Skip past this placeholder to avoid an infinite loop.
                search_from = abs_start + placeholder.len();
            }
        } else {
            // Malformed "${..." with no closing brace — stop processing.
            break;
        }
    }

    result
}

/// Wire `TrustScoreStore` and `DefaultMcpProber` into an `McpManager` based on config.
///
/// When `config.mcp.trust_calibration.enabled` is `false` or `pool` is `None`, the manager
/// is returned unchanged. On `TrustScoreStore::init` failure the error is logged and the
/// manager is returned without trust wiring rather than propagating a hard failure.
///
/// # Errors (none propagated)
///
/// `TrustScoreStore::init` errors are logged as warnings and result in trust calibration
/// being skipped for this startup.
pub async fn wire_trust_calibration(
    manager: zeph_mcp::McpManager,
    config: &Config,
    pool: Option<&DbPool>,
) -> zeph_mcp::McpManager {
    if !config.mcp.trust_calibration.enabled {
        return manager;
    }
    let Some(pool) = pool else {
        tracing::warn!("trust_calibration.enabled but no SQLite pool available — skipping");
        return manager;
    };
    let store = zeph_mcp::TrustScoreStore::new(pool.clone());
    if let Err(e) = store.init().await {
        tracing::warn!("TrustScoreStore init failed: {e:#} — trust calibration skipped");
        return manager;
    }
    let mut manager = manager.with_trust_store(Arc::new(store));
    if config.mcp.trust_calibration.probe_on_connect {
        manager = manager.with_prober(zeph_mcp::DefaultMcpProber);
    }
    manager
}

pub async fn create_mcp_registry(
    config: &Config,
    provider: &AnyProvider,
    mcp_tools: &[zeph_mcp::McpTool],
    embedding_model: &str,
    qdrant_ops: Option<&QdrantOps>,
) -> Option<zeph_mcp::McpToolRegistry> {
    if !config.memory.semantic.enabled {
        return None;
    }
    let Some(ops) = qdrant_ops else {
        tracing::debug!("MCP tool registry skipped: no Qdrant backend configured");
        return None;
    };
    let mut reg = zeph_mcp::McpToolRegistry::with_ops(ops.clone());
    let inner_embed = provider.embed_fn();
    let embed_timeout = std::time::Duration::from_secs(config.timeouts.embedding_seconds);
    let embed_fn = move |text: &str| -> zeph_llm::provider::EmbedFuture {
        let fut = inner_embed(text);
        Box::pin(async move {
            if let Ok(result) = tokio::time::timeout(embed_timeout, fut).await {
                result
            } else {
                tracing::warn!(
                    timeout_secs = embed_timeout.as_secs(),
                    "MCP tool embedding timed out, skipping tool"
                );
                Err(zeph_llm::LlmError::Timeout)
            }
        })
    };
    if let Err(e) = reg.sync(mcp_tools, embedding_model, &embed_fn).await {
        tracing::warn!("MCP tool embedding sync failed: {e:#}");
    }
    Some(reg)
}
