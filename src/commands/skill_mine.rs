// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `zeph skill mine` — automated skill mining from GitHub repositories.
//!
//! Replaces the standalone `zeph-skills-miner` binary: the generation/embedding providers are
//! resolved through the shared provider registry and the GitHub token (`ZEPH_GITHUB_TOKEN`) is
//! read from the vault, so no secret is ever piped or passed through the environment.

use std::path::{Path, PathBuf};

use anyhow::Context as _;
use zeph_core::config::{Config, SecretResolver as _};
use zeph_core::provider_factory::resolve_named_provider;
use zeph_core::vault::VaultProvider;
use zeph_llm::any::AnyProvider;
use zeph_skills::miner::{GithubToken, MiningConfig, SkillMiner};
use zeph_skills::registry::SkillRegistry;

use crate::commands::registry_client::open_vault;

/// Vault key holding the GitHub API token used for repository search.
const GITHUB_TOKEN_KEY: &str = "ZEPH_GITHUB_TOKEN";

/// Hard GitHub API ceiling for `per_page`.
const MAX_REPOS_PER_QUERY: usize = 100;

/// Arguments of `zeph skill mine`.
pub(crate) struct MineArgs {
    /// Search queries overriding `skills.mining.queries` (empty = use config).
    pub queries: Vec<String>,
    /// Output directory overriding `skills.mining.output_dir`.
    pub output: Option<PathBuf>,
    /// Generate and report without writing to disk.
    pub dry_run: bool,
}

/// The two providers of a mining run.
struct MiningProviders {
    generation: AnyProvider,
    embedding: AnyProvider,
}

/// Resolves `[skills.mining]` providers; each empty name falls back to the primary provider.
fn mining_providers(config: &Config, primary: &AnyProvider) -> MiningProviders {
    let resolve = |name: &str| resolve_named_provider(config, primary, name);
    MiningProviders {
        generation: resolve(config.skills.mining.generation_provider.as_str()),
        embedding: resolve(config.skills.mining.embedding_provider.as_str()),
    }
}

/// Runs the mining pipeline and prints one line per mined skill.
///
/// # Errors
///
/// Fails before any GitHub request when the vault cannot be opened, secrets cannot be
/// resolved, `ZEPH_GITHUB_TOKEN` is missing or invalid, no provider can be built, or no
/// output directory / queries are configured.
#[tracing::instrument(name = "skill.mine", skip_all, fields(dry_run = args.dry_run))]
pub(crate) async fn handle_mine(
    mut config: Config,
    args: MineArgs,
    vault_override: Option<&str>,
    vault_key_override: Option<&Path>,
    vault_path_override: Option<&Path>,
) -> anyhow::Result<()> {
    let vault = open_vault(
        &config,
        vault_override,
        vault_key_override,
        vault_path_override,
    )
    .await?;
    config
        .resolve_secrets(vault.as_ref())
        .await
        .context("failed to resolve secrets from the vault")?;
    let github_token = github_token_from_vault(vault.as_ref()).await?;

    let primary = crate::bootstrap::create_provider(&config)
        .map_err(|e| anyhow::anyhow!("failed to create primary provider: {e}"))?;
    let MiningProviders {
        generation,
        embedding,
    } = mining_providers(&config, &primary);

    let dry_run = args.dry_run;
    let mining_config = mining_config(&config, args)?;
    std::fs::create_dir_all(&mining_config.output_dir).with_context(|| {
        format!(
            "failed to create output dir {}",
            mining_config.output_dir.display()
        )
    })?;

    let skill_paths: Vec<PathBuf> = config
        .skills
        .paths
        .iter()
        .map(|p| expand_tilde(p))
        .collect();
    let existing: Vec<_> = SkillRegistry::load(&skill_paths)
        .all_meta()
        .into_iter()
        .cloned()
        .collect();
    tracing::info!(
        existing = existing.len(),
        "loaded existing skills for dedup"
    );

    let miner = SkillMiner::new(generation, embedding, github_token, mining_config)?;
    let results = miner.run(&existing).await?;
    tracing::info!(mined = results.len(), "mining complete");

    for mined in &results {
        println!(
            "[{}] {} (nearest_sim={:.2}{})",
            mined.repo,
            mined.skill.name(),
            mined.nearest_similarity,
            if dry_run { ", dry-run" } else { "" }
        );
        for w in &mined.skill.warnings {
            println!("  WARNING: {w}");
        }
    }
    Ok(())
}

/// Reads `ZEPH_GITHUB_TOKEN` from the vault and validates it as a [`GithubToken`].
///
/// The error text names the key, never its value.
async fn github_token_from_vault(vault: &dyn VaultProvider) -> anyhow::Result<GithubToken> {
    let value = zeph_core::vault::Secret::new(
        vault
            .get_secret(GITHUB_TOKEN_KEY)
            .await
            .map_err(|e| anyhow::anyhow!("vault error resolving {GITHUB_TOKEN_KEY}: {e}"))?
            .with_context(|| {
                format!("{GITHUB_TOKEN_KEY} not found in the vault; set it with `zeph vault set {GITHUB_TOKEN_KEY} --stdin < secret-file`")
            })?,
    );
    GithubToken::read_from(value.expose().as_bytes())
        .map_err(|e| anyhow::anyhow!("invalid {GITHUB_TOKEN_KEY} in the vault: {e}"))
}

/// Builds the [`MiningConfig`] from `[skills.mining]` and the CLI overrides.
fn mining_config(config: &Config, args: MineArgs) -> anyhow::Result<MiningConfig> {
    let mining = &config.skills.mining;
    let output_dir = if let Some(dir) = args.output {
        dir
    } else if let Some(dir) = &mining.output_dir {
        expand_tilde(dir)
    } else if let Some(first) = config.skills.paths.first() {
        expand_tilde(first)
    } else {
        anyhow::bail!(
            "no output directory configured; set skills.mining.output_dir or skills.paths"
        );
    };

    let queries = if args.queries.is_empty() {
        mining.queries.clone()
    } else {
        args.queries
    };
    if queries.is_empty() {
        anyhow::bail!("no search queries configured; set skills.mining.queries or pass --query");
    }

    Ok(MiningConfig {
        queries,
        max_repos_per_query: mining.max_repos_per_query.min(MAX_REPOS_PER_QUERY),
        dedup_threshold: mining.dedup_threshold.get(),
        merge_threshold: mining.merge_threshold.get(),
        merge_enabled: mining.merge_enabled,
        output_dir,
        rate_limit_rpm: mining.rate_limit_rpm,
        dry_run: args.dry_run,
        generation_timeout_ms: mining.generation_timeout_ms,
    })
}

fn expand_tilde(path: &str) -> PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => dirs::home_dir().map_or_else(|| PathBuf::from(path), |h| h.join(rest)),
        None => PathBuf::from(path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// In-memory vault; the `zeph-core` `mock` feature is not enabled for this binary's tests.
    struct TestVault(Option<String>);

    impl VaultProvider for TestVault {
        fn get_secret(
            &self,
            _key: &str,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<Option<String>, zeph_core::vault::VaultError>,
                    > + Send
                    + '_,
            >,
        > {
            let value = self.0.clone();
            Box::pin(async move { Ok(value) })
        }
    }

    fn args(queries: &[&str], output: Option<&str>) -> MineArgs {
        MineArgs {
            queries: queries.iter().map(|q| (*q).to_owned()).collect(),
            output: output.map(PathBuf::from),
            dry_run: true,
        }
    }

    /// #7273: an empty `embedding_provider` means the primary, not the generation provider.
    #[test]
    fn empty_embedding_provider_falls_back_to_primary() {
        let mut config = Config::default();
        config.llm.providers = vec![zeph_core::config::ProviderEntry {
            provider_type: zeph_core::config::ProviderKind::Ollama,
            name: Some("gen".into()),
            model: Some("qwen3:8b".into()),
            ..zeph_core::config::ProviderEntry::default()
        }];
        config.skills.mining.generation_provider = zeph_common::ProviderName::new("gen");
        let primary = AnyProvider::Mock(zeph_llm::mock::MockProvider::default());

        let providers = mining_providers(&config, &primary);

        assert!(matches!(providers.generation, AnyProvider::Ollama(_)));
        assert!(matches!(providers.embedding, AnyProvider::Mock(_)));
    }

    #[test]
    fn mining_config_requires_queries() {
        let mut config = Config::default();
        config.skills.mining.output_dir = Some("/tmp/out".into());
        let err = mining_config(&config, args(&[], None)).err().unwrap();
        assert!(err.to_string().contains("no search queries"));
    }

    #[test]
    fn mining_config_cli_overrides_config() {
        let mut config = Config::default();
        config.skills.mining.queries = vec!["cfg".into()];
        config.skills.mining.output_dir = Some("/tmp/cfg".into());
        config.skills.mining.max_repos_per_query = 500;
        let cfg = mining_config(&config, args(&["cli"], Some("/tmp/cli"))).unwrap();
        assert_eq!(cfg.queries, vec!["cli".to_owned()]);
        assert_eq!(cfg.output_dir, PathBuf::from("/tmp/cli"));
        assert_eq!(cfg.max_repos_per_query, MAX_REPOS_PER_QUERY);
        assert!(cfg.dry_run);
    }

    #[tokio::test]
    async fn github_token_missing_is_error_naming_key() {
        let vault = TestVault(None);
        let err = github_token_from_vault(&vault).await.err().unwrap();
        assert!(err.to_string().contains(GITHUB_TOKEN_KEY));
    }

    #[tokio::test]
    async fn github_token_valid_is_returned() {
        let vault = TestVault(Some("ghp_abc".into()));
        let token = github_token_from_vault(&vault).await.unwrap();
        assert_eq!(token.expose(), "ghp_abc");
    }

    #[tokio::test]
    async fn github_token_invalid_error_hides_value() {
        let vault = TestVault(Some("bad\ntoken".into()));
        let err = github_token_from_vault(&vault).await.err().unwrap();
        assert!(!err.to_string().contains("bad"));
    }
}
