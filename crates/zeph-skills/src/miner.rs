// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Automated skill mining from GitHub repositories.
//!
//! The mining pipeline:
//! 1. Search GitHub for repositories matching configured queries.
//! 2. Fetch README content for each candidate repo.
//! 3. Generate a SKILL.md candidate via LLM from the README.
//! 4. Deduplicate against existing skills using cosine similarity on embeddings.
//! 5. Write novel skills to `output_dir`.

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use zeph_llm::any::AnyProvider;
use zeph_llm::provider::{LlmProvider, Message, Role};

use zeph_common::http::{BodyLimit, read_capped, read_prefix};
use zeph_common::secret::Secret;
use zeph_common::secret_redact::sanitize_upstream_text;
use zeroize::Zeroizing;

use crate::embedding::{SkillEmbedding, embed_skills_with_timeout};
use crate::error::SkillError;
use crate::generator::{
    GeneratedSkill, SkillGenerator, extract_skill_md_pub, parse_and_validate_pub,
};
use crate::loader::SkillMeta;
use crate::merge_prompts::build_merge_messages;
use crate::merger::{MergeDecision, decide, find_nearest};
use crate::scanner::scan_skill_body;

/// Maximum README bytes to pass to the LLM (prevents context overflow).
const MAX_README_BYTES: usize = 32_768;

/// Upper bound on one GitHub search response body; a search page is well under 1 MiB.
const GITHUB_JSON_LIMIT: BodyLimit = BodyLimit::from_const(4 * 1024 * 1024);

/// Bytes of a README kept; the rest of the body is never read.
const README_BODY_LIMIT: BodyLimit = BodyLimit::from_const(MAX_README_BYTES);

/// Bytes of a GitHub error body kept for the diagnostic message.
const GITHUB_ERROR_BODY_LIMIT: BodyLimit = BodyLimit::from_const(4096);

/// Characters of the scrubbed GitHub error body kept in the error message.
const GITHUB_ERROR_MESSAGE_CHARS: usize = 500;

/// Build the error for a non-success GitHub search response from its scrubbed body prefix.
async fn github_search_error(status: reqwest::StatusCode, resp: reqwest::Response) -> SkillError {
    let body = read_prefix(resp, GITHUB_ERROR_BODY_LIMIT).await;
    let text = sanitize_upstream_text(&String::from_utf8_lossy(&body), GITHUB_ERROR_MESSAGE_CHARS);
    SkillError::Other(format!("GitHub search returned {status}: {text}"))
}

/// Read a GitHub JSON response through the capped reader and decode it.
async fn read_github_json(resp: reqwest::Response) -> Result<serde_json::Value, SkillError> {
    let bytes = read_capped(resp, GITHUB_JSON_LIMIT)
        .await
        .map_err(|e| SkillError::Other(format!("GitHub search response read failed: {e}")))?;
    serde_json::from_slice(&bytes)
        .map_err(|e| SkillError::Other(format!("GitHub search JSON parse failed: {e}")))
}

/// System prompt for mining: generate SKILL.md from a GitHub repository README.
const MINING_SYSTEM_PROMPT: &str = "\
You are an expert at creating SKILL.md files for the Zeph AI agent. \
Given a GitHub repository name and its README, generate a SKILL.md that captures \
the repository's primary use case as an agent skill. \
\n\nRules:\n\
- name: lowercase letters, digits, and hyphens only (1-64 chars); derive from the repo name\n\
- description: one or two sentences describing what the tool does and when to use it\n\
- Use only tools that are appropriate for the skill (e.g. bash for CLI tools)\n\
- Body: max 3 ## sections, practical examples from the README\n\
- Body size: keep under 15000 bytes\n\
- Output ONLY the raw SKILL.md content, no explanation, no code fences\n";

/// Maximum accepted GitHub token length in bytes, excluding a trailing line ending.
pub const MAX_TOKEN_BYTES: usize = 4096;

/// Reason a GitHub token read from a byte stream was rejected.
#[derive(Debug, thiserror::Error)]
pub enum GithubTokenError {
    /// The stream held no token after the trailing line ending was removed.
    #[error("GitHub token is empty")]
    Empty,
    /// The token exceeds [`MAX_TOKEN_BYTES`].
    #[error("GitHub token exceeds {MAX_TOKEN_BYTES} bytes")]
    TooLong,
    /// The token is not valid UTF-8.
    #[error("GitHub token is not valid UTF-8")]
    InvalidUtf8,
    /// The token contains a control character other than one trailing line ending.
    #[error("GitHub token contains a control character")]
    ControlChar,
    /// Reading the stream failed.
    #[error("failed to read GitHub token: {0}")]
    Io(#[from] std::io::Error),
}

/// A validated GitHub API token read from a byte stream.
///
/// Construction through [`GithubToken::read_from`] is the only way to obtain one, so a
/// value is always non-empty, bounded, valid UTF-8 and free of control characters.
pub struct GithubToken(Secret);

impl GithubToken {
    /// Reads, validates and normalizes a token from `reader`.
    ///
    /// At most [`MAX_TOKEN_BYTES`] + 1 bytes are consumed. Exactly one trailing `\n` or
    /// `\r\n` is stripped.
    ///
    /// # Errors
    ///
    /// Returns [`GithubTokenError`] when the stream is empty, too long, not UTF-8,
    /// contains control characters, or fails to read.
    ///
    /// # Examples
    ///
    /// ```
    /// use zeph_skills::miner::{GithubToken, GithubTokenError};
    ///
    /// let token = GithubToken::read_from(&b"ghp_abc123\r\n"[..])?;
    /// assert_eq!(token.expose(), "ghp_abc123");
    ///
    /// let err = GithubToken::read_from(&b"a\nb"[..]).err();
    /// assert!(matches!(err, Some(GithubTokenError::ControlChar)));
    /// # Ok::<(), GithubTokenError>(())
    /// ```
    pub fn read_from(reader: impl std::io::Read) -> Result<Self, GithubTokenError> {
        // Room for the token plus a CRLF, and one byte more to detect an oversized token.
        const READ_LIMIT: usize = MAX_TOKEN_BYTES + 3;

        // Preallocated so the buffer never reallocates and leaves token copies behind.
        let mut bytes = Zeroizing::new(Vec::with_capacity(READ_LIMIT));
        reader.take(READ_LIMIT as u64).read_to_end(&mut bytes)?;

        let ending_len = if bytes.ends_with(b"\r\n") {
            2
        } else {
            usize::from(bytes.ends_with(b"\n"))
        };
        let kept = bytes.len() - ending_len;
        bytes.truncate(kept);

        if bytes.len() > MAX_TOKEN_BYTES {
            return Err(GithubTokenError::TooLong);
        }
        let text = std::str::from_utf8(&bytes).map_err(|_| GithubTokenError::InvalidUtf8)?;
        if text.chars().any(char::is_control) {
            return Err(GithubTokenError::ControlChar);
        }
        if text.is_empty() {
            return Err(GithubTokenError::Empty);
        }
        // Validated above, so this conversion reuses the buffer without copying it.
        let token = String::from_utf8(std::mem::take(&mut *bytes))
            .map_err(|_| GithubTokenError::InvalidUtf8)?;
        Ok(Self(Secret::new(token)))
    }

    /// Builds the `Authorization: Bearer` header value, marked sensitive so `reqwest` and
    /// `hyper` keep it out of `Debug` output and HPACK indexing.
    fn bearer_header(&self) -> Result<reqwest::header::HeaderValue, SkillError> {
        let text = Zeroizing::new(format!("Bearer {}", self.expose()));
        let mut value = reqwest::header::HeaderValue::from_str(&text)
            .map_err(|_| SkillError::Other("GitHub token is not a valid header value".into()))?;
        value.set_sensitive(true);
        Ok(value)
    }

    /// Returns the token text for use in an `Authorization` header.
    #[must_use]
    pub fn expose(&self) -> &str {
        self.0.expose()
    }
}

/// A GitHub repository candidate for skill extraction.
pub struct RepoCandidate {
    /// Full repository name in `owner/repo` format.
    pub full_name: String,
    /// Repository description from GitHub metadata.
    pub description: String,
    /// Raw README content (truncated to `MAX_README_BYTES`).
    pub readme_content: String,
    /// GitHub star count at search time.
    pub stars: u32,
}

/// A skill candidate that was successfully mined from a GitHub repository.
pub struct MinedSkill {
    /// Full repository name (`owner/repo`) that this skill was mined from.
    pub repo: String,
    /// Generated SKILL.md candidate before approval and disk write.
    pub skill: GeneratedSkill,
    /// Cosine similarity to the nearest existing skill embedding.
    ///
    /// `0.0` when there are no existing skills to compare against.
    /// Higher values indicate a potential duplicate and should prompt user confirmation.
    pub nearest_similarity: f32,
}

/// Configuration for a single GitHub skill mining run.
pub struct MiningConfig {
    /// GitHub search queries to run (e.g. `["cli tool rust"]`).
    pub queries: Vec<String>,
    /// Maximum number of repository candidates to evaluate per query.
    pub max_repos_per_query: usize,
    /// Cosine similarity threshold above which a new skill is considered a duplicate. Default: 0.85.
    pub dedup_threshold: f32,
    /// Minimum similarity to trigger a merge with the nearest skill. Default: 0.75.
    ///
    /// Must be strictly less than `dedup_threshold`.
    pub merge_threshold: f32,
    /// When `false`, the merge zone collapses to Discard. Default: `true`.
    pub merge_enabled: bool,
    /// Directory where approved SKILL.md files are written.
    pub output_dir: PathBuf,
    /// GitHub API rate limit in requests per minute.
    pub rate_limit_rpm: u32,
    /// When `true`, generate and report but do not write skills to disk.
    pub dry_run: bool,
    /// Timeout in milliseconds for each LLM skill generation call. Default: 30 000.
    pub generation_timeout_ms: u64,
}

/// Orchestrates the automated skill mining pipeline.
pub struct SkillMiner {
    generator: SkillGenerator,
    embed_provider: AnyProvider,
    github_token: GithubToken,
    config: MiningConfig,
    http: reqwest::Client,
}

impl SkillMiner {
    /// Create a new `SkillMiner`.
    ///
    /// # Errors
    ///
    /// Returns `SkillError::Other` if the HTTP client cannot be built.
    pub fn new(
        generation_provider: AnyProvider,
        embed_provider: AnyProvider,
        github_token: GithubToken,
        config: MiningConfig,
    ) -> Result<Self, SkillError> {
        let http = reqwest::Client::builder()
            .user_agent(concat!("zeph/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| SkillError::Other(format!("HTTP client build failed: {e}")))?;

        let generator = SkillGenerator::new(generation_provider, config.output_dir.clone());

        Ok(Self {
            generator,
            embed_provider,
            github_token,
            config,
            http,
        })
    }

    /// Run the full mining pipeline.
    ///
    /// Returns the list of novel skills that were written to `output_dir`.
    /// Repos that fail or are deduped are skipped with a warning log.
    ///
    /// # Errors
    ///
    /// Returns `SkillError::Other` on unrecoverable pipeline failures.
    #[cfg_attr(
        feature = "profiling",
        tracing::instrument(name = "skills.miner.run", skip(self, existing_skills), fields(query_count = self.config.queries.len(), existing_skills_count = existing_skills.len()))
    )]
    pub async fn run(&self, existing_skills: &[SkillMeta]) -> Result<Vec<MinedSkill>, SkillError> {
        // Pre-compute embeddings for all existing skill descriptions once.
        let existing_embeddings = self.embed_existing(existing_skills).await;

        let delay_between_requests = self.request_delay();
        let mut results: Vec<MinedSkill> = Vec::new();

        for query in &self.config.queries {
            tracing::info!(query = %query, "mining: searching GitHub");
            let repos = match self.search_repos(query).await {
                Ok(r) => r,
                Err(e) => {
                    tracing::warn!(query = %query, error = %e, "GitHub search failed, skipping");
                    continue;
                }
            };
            tokio::time::sleep(delay_between_requests).await;

            for repo in repos {
                match self
                    .process_repo(&repo, &existing_embeddings, self.config.dry_run)
                    .await
                {
                    Ok(Some(mined)) => {
                        results.push(mined);
                    }
                    Ok(None) => {} // deduped or dry-run
                    Err(e) => {
                        tracing::warn!(repo = %repo.full_name, error = %e, "failed to process repo");
                    }
                }
                tokio::time::sleep(delay_between_requests).await;
            }
        }

        Ok(results)
    }

    /// Pre-compute embeddings for existing skill descriptions.
    #[cfg_attr(
        feature = "profiling",
        tracing::instrument(name = "skills.miner.embed_existing", skip(self, skills), fields(count = skills.len()))
    )]
    async fn embed_existing(&self, skills: &[SkillMeta]) -> Vec<(SkillMeta, SkillEmbedding)> {
        let timeout = Duration::from_millis(self.config.generation_timeout_ms);
        embed_skills_with_timeout(skills, &self.embed_provider, timeout).await
    }

    /// Process a single repo: generate skill, dedup, write.
    #[expect(
        clippy::too_many_lines,
        reason = "process_repo keeps ordered steps together because they share state and control flow"
    )]
    #[cfg_attr(
        feature = "profiling",
        tracing::instrument(name = "skills.miner.process_repo", skip(self, repo, existing_embeddings), fields(repo = %repo.full_name, is_dry_run))
    )]
    async fn process_repo(
        &self,
        repo: &RepoCandidate,
        existing_embeddings: &[(SkillMeta, SkillEmbedding)],
        is_dry_run: bool,
    ) -> Result<Option<MinedSkill>, SkillError> {
        // Generate skill from repo.
        let skill = match self.generate_from_repo(repo).await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(repo = %repo.full_name, error = %e, "skill generation failed");
                return Ok(None);
            }
        };

        // Embed the candidate for dedup decision.
        let (nearest_meta, nearest_sim) = if existing_embeddings.is_empty() {
            (None, 0.0_f32)
        } else {
            let candidate_emb = self.embed_candidate(&skill).await?;
            match find_nearest(&candidate_emb, existing_embeddings) {
                Some((meta, sim)) => (Some(meta), sim),
                None => (None, 0.0_f32),
            }
        };

        // Three-way Add/Merge/Discard decision.
        let decision = match nearest_meta {
            None => MergeDecision::Add,
            Some(meta) => decide(
                nearest_sim,
                self.config.merge_threshold,
                self.config.dedup_threshold,
                self.config.merge_enabled,
                meta,
            ),
        };

        match decision {
            MergeDecision::Discard => {
                tracing::info!(
                    repo = %repo.full_name,
                    skill = %skill.name(),
                    similarity = nearest_sim,
                    "skipping duplicate skill"
                );
                Ok(None)
            }
            MergeDecision::Add => {
                if is_dry_run {
                    tracing::info!(
                        repo = %repo.full_name,
                        skill = %skill.name(),
                        "dry-run: would write skill"
                    );
                    return Ok(Some(MinedSkill {
                        repo: repo.full_name.clone(),
                        skill,
                        nearest_similarity: nearest_sim,
                    }));
                }
                self.generator.approve_and_save(&skill).await?;
                Ok(Some(MinedSkill {
                    repo: repo.full_name.clone(),
                    skill,
                    nearest_similarity: nearest_sim,
                }))
            }
            MergeDecision::Merge {
                ref nearest_name,
                nearest_version,
            } => {
                if is_dry_run {
                    tracing::info!(
                        repo = %repo.full_name,
                        skill = %skill.name(),
                        nearest = nearest_name,
                        "dry-run: would merge skill"
                    );
                    return Ok(Some(MinedSkill {
                        repo: repo.full_name.clone(),
                        skill,
                        nearest_similarity: nearest_sim,
                    }));
                }
                #[expect(
                    clippy::expect_used,
                    reason = "`decide` runs only for a `Some` nearest_meta; `None` maps to `Add` above"
                )]
                let nearest_dir = nearest_meta
                    .expect("nearest_meta is Some whenever decide() returns Merge")
                    .skill_dir
                    .clone();
                tracing::debug!(
                    repo = %repo.full_name,
                    skill = %skill.name(),
                    nearest = nearest_name,
                    similarity = nearest_sim,
                    next_version = nearest_version + 1,
                    "miner: merging candidate with nearest skill"
                );
                match self
                    .merge_candidate(&skill, nearest_name, nearest_version, &nearest_dir)
                    .await
                {
                    Ok(()) => Ok(Some(MinedSkill {
                        repo: repo.full_name.clone(),
                        skill,
                        nearest_similarity: nearest_sim,
                    })),
                    Err(e) => {
                        tracing::warn!(
                            repo = %repo.full_name,
                            skill = %skill.name(),
                            error = %e,
                            "miner: merge failed, discarding candidate"
                        );
                        Ok(None)
                    }
                }
            }
        }
    }

    /// Compute the inter-request delay from the rate limit config.
    fn request_delay(&self) -> Duration {
        let rpm = self.config.rate_limit_rpm.max(1);
        Duration::from_millis(u64::from(60_000 / rpm))
    }

    /// Embed a candidate skill description for similarity check.
    ///
    /// # Errors
    ///
    /// Returns `SkillError::Other` on timeout or provider failure.
    #[cfg_attr(
        feature = "profiling",
        tracing::instrument(name = "skills.miner.embed_candidate", skip(self, skill), fields(candidate = %skill.name()))
    )]
    async fn embed_candidate(&self, skill: &GeneratedSkill) -> Result<SkillEmbedding, SkillError> {
        tokio::time::timeout(
            Duration::from_millis(self.config.generation_timeout_ms),
            self.embed_provider.embed(&skill.meta.description),
        )
        .await
        .map_err(|_| SkillError::Timeout(self.config.generation_timeout_ms))?
        .map(SkillEmbedding::from_raw)
        .map_err(|e| SkillError::Other(format!("embed failed: {e}")))
    }

    /// Call the LLM merge prompt and write the merged skill to disk.
    ///
    /// # Errors
    ///
    /// Returns `SkillError` when the merge LLM call fails, the result fails to parse,
    /// or injection is detected in the merged output.
    #[cfg_attr(
        feature = "profiling",
        tracing::instrument(name = "skills.miner.merge_candidate", skip(self, candidate, existing_skill_dir), fields(existing = existing_name, next_version = existing_version + 1))
    )]
    async fn merge_candidate(
        &self,
        candidate: &GeneratedSkill,
        existing_name: &str,
        existing_version: u32,
        existing_skill_dir: &Path,
    ) -> Result<(), SkillError> {
        let existing_body = tokio::fs::read_to_string(existing_skill_dir.join("SKILL.md"))
            .await
            .unwrap_or_else(|_| {
                format!("---\nname: {existing_name}\nversion: {existing_version}\n---\n")
            });

        let messages = build_merge_messages(
            &existing_body,
            &candidate.content,
            existing_name,
            existing_version + 1,
        );

        let timeout = Duration::from_millis(self.config.generation_timeout_ms);
        let raw = tokio::time::timeout(timeout, self.generator.provider.chat(&messages))
            .await
            .map_err(|_| SkillError::Timeout(self.config.generation_timeout_ms))?
            .map_err(|e| SkillError::Other(format!("merge LLM failed: {e}")))?;

        let content = extract_skill_md_pub(raw.trim());

        let scan = scan_skill_body(&content);
        if scan.has_matches() {
            return Err(SkillError::Invalid(format!(
                "merged skill '{}' failed injection scan: {}",
                existing_name,
                scan.matched_patterns.join(", ")
            )));
        }

        let merged = parse_and_validate_pub(&content)?;
        self.generator.approve_and_save(&merged).await?;

        tracing::info!(
            existing = existing_name,
            next_version = existing_version + 1,
            "miner: merged skill written to disk"
        );

        Ok(())
    }

    /// Search GitHub for repositories matching `query`.
    ///
    /// # Errors
    ///
    /// Returns `SkillError::Other` on network or rate-limit errors.
    #[cfg_attr(
        feature = "profiling",
        tracing::instrument(name = "skills.miner.search_repos", skip(self), fields(query_len = query.len(), max_repos = self.config.max_repos_per_query))
    )]
    pub async fn search_repos(&self, query: &str) -> Result<Vec<RepoCandidate>, SkillError> {
        let per_page = self.config.max_repos_per_query.min(100);
        // Build URL manually to avoid needing reqwest's query param serialization feature.
        let encoded_query: String = query
            .chars()
            .flat_map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' || c == '~' {
                    vec![c]
                } else {
                    format!("%{:02X}", c as u32).chars().collect()
                }
            })
            .collect();
        let url = format!(
            "https://api.github.com/search/repositories?q={encoded_query}&sort=stars&per_page={per_page}"
        );

        let resp = self
            .http
            .get(&url)
            .header(
                reqwest::header::AUTHORIZATION,
                self.github_token.bearer_header()?,
            )
            .header("Accept", "application/vnd.github.v3+json")
            .send()
            .await
            .map_err(|e| SkillError::Other(format!("GitHub search request failed: {e}")))?;

        if resp.status() == reqwest::StatusCode::FORBIDDEN
            || resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS
        {
            return Err(SkillError::Other(format!(
                "GitHub rate limit exceeded ({})",
                resp.status()
            )));
        }

        if !resp.status().is_success() {
            let status = resp.status();
            return Err(github_search_error(status, resp).await);
        }

        let json = read_github_json(resp).await?;

        let items = json
            .get("items")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut candidates = Vec::with_capacity(items.len());

        for item in &items {
            let full_name = item["full_name"].as_str().unwrap_or_default().to_string();
            let description = item["description"].as_str().unwrap_or_default().to_string();
            let stars =
                u32::try_from(item["stargazers_count"].as_u64().unwrap_or(0)).unwrap_or(u32::MAX);

            if full_name.is_empty() {
                continue;
            }

            let readme = match self.fetch_readme(&full_name).await {
                Ok(r) => r,
                Err(e) => {
                    tracing::debug!(repo = %full_name, error = %e, "README fetch failed, skipping");
                    continue;
                }
            };

            candidates.push(RepoCandidate {
                full_name,
                description,
                readme_content: readme,
                stars,
            });
        }

        Ok(candidates)
    }

    /// Fetch and truncate the README for a repository.
    ///
    /// # Errors
    ///
    /// Returns `SkillError::Invalid` if `repo` does not match `owner/name` format.
    /// Returns `SkillError::Other` on HTTP or parse errors.
    async fn fetch_readme(&self, repo: &str) -> Result<String, SkillError> {
        // SSRF guard: repo must be exactly "owner/name" with safe characters.
        {
            let mut parts = repo.splitn(2, '/');
            let owner = parts.next().unwrap_or("");
            let name = parts.next().unwrap_or("");
            let is_safe = |s: &str| {
                !s.is_empty()
                    && s.chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_')
            };
            if !is_safe(owner) || !is_safe(name) || parts.next().is_some() {
                return Err(SkillError::Invalid(format!(
                    "invalid repository name: {repo:?}"
                )));
            }
        }
        let url = format!("https://api.github.com/repos/{repo}/readme");
        let resp = self
            .http
            .get(&url)
            .header(
                reqwest::header::AUTHORIZATION,
                self.github_token.bearer_header()?,
            )
            .header("Accept", "application/vnd.github.raw")
            .send()
            .await
            .map_err(|e| SkillError::Other(format!("README fetch failed: {e}")))?;

        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(SkillError::NotFound(format!("no README for {repo}")));
        }
        if !resp.status().is_success() {
            return Err(SkillError::Other(format!(
                "README fetch returned {}",
                resp.status()
            )));
        }

        let bytes = read_prefix(resp, README_BODY_LIMIT).await;
        Ok(String::from_utf8_lossy_owned(bytes))
    }

    /// Generate a SKILL.md candidate from a `RepoCandidate`.
    async fn generate_from_repo(&self, repo: &RepoCandidate) -> Result<GeneratedSkill, SkillError> {
        let user_prompt = format!(
            "Repository: {}\nDescription: {}\n\nREADME (truncated to 32KB):\n\n{}",
            repo.full_name, repo.description, repo.readme_content
        );
        let messages = vec![
            Message::from_legacy(Role::System, MINING_SYSTEM_PROMPT),
            Message::from_legacy(Role::User, &user_prompt),
        ];

        let timeout_ms = self.config.generation_timeout_ms;
        let raw = tokio::time::timeout(
            std::time::Duration::from_millis(timeout_ms),
            self.generator.provider.chat(&messages),
        )
        .await
        .map_err(|_| {
            tracing::warn!(timeout_ms, "mining LLM generation timed out");
            SkillError::Timeout(timeout_ms)
        })?
        .map_err(|e| SkillError::Other(format!("LLM generation failed: {e}")))?;

        crate::generator::parse_and_validate_pub(&crate::generator::extract_skill_md_pub(&raw))
    }

    /// Check whether a candidate skill is novel (below the dedup threshold).
    ///
    /// Returns `(is_novel, nearest_similarity)`.
    ///
    /// # Note
    ///
    /// This method uses only `dedup_threshold` for the binary novel/duplicate decision.
    /// Candidates whose similarity falls in the merge zone
    /// (`merge_threshold <= sim < dedup_threshold`) are reported as novel (`true`) here,
    /// because `is_novel` does not have access to merge routing logic.
    /// `process_repo` applies the full three-way `Add/Merge/Discard` decision via
    /// [`crate::merger::decide`] and will route such candidates to `MergeDecision::Merge`
    /// rather than `Add`. Direct callers of `is_novel` should be aware of this divergence.
    ///
    /// # Errors
    ///
    /// Returns `SkillError::Other` if the embedding call fails.
    #[cfg_attr(
        feature = "profiling",
        tracing::instrument(name = "skills.miner.is_novel", skip(self, candidate, existing_embeddings), fields(candidate_name = %candidate.name(), existing_count = existing_embeddings.len()))
    )]
    pub async fn is_novel(
        &self,
        candidate: &GeneratedSkill,
        existing_embeddings: &[(SkillMeta, SkillEmbedding)],
    ) -> Result<(bool, f32), SkillError> {
        if existing_embeddings.is_empty() {
            return Ok((true, 0.0));
        }

        let candidate_emb = self.embed_candidate(candidate).await?;

        let max_sim =
            find_nearest(&candidate_emb, existing_embeddings).map_or(0.0_f32, |(_, sim)| sim);

        Ok((max_sim < self.config.dedup_threshold, max_sim))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeph_common::math::cosine_similarity;

    #[test]
    fn request_delay_25rpm() {
        let config = MiningConfig {
            queries: vec![],
            max_repos_per_query: 20,
            dedup_threshold: 0.85,
            merge_threshold: 0.75,
            merge_enabled: true,
            output_dir: PathBuf::from("/tmp"),
            rate_limit_rpm: 25,
            dry_run: false,
            generation_timeout_ms: 30_000,
        };
        let miner = SkillMiner {
            generator: SkillGenerator::new(
                zeph_llm::any::AnyProvider::Mock(zeph_llm::mock::MockProvider::default()),
                PathBuf::from("/tmp"),
            ),
            embed_provider: zeph_llm::any::AnyProvider::Mock(
                zeph_llm::mock::MockProvider::default(),
            ),
            github_token: GithubToken(Secret::new(String::new())),
            config,
            http: reqwest::Client::new(),
        };
        let delay = miner.request_delay();
        assert_eq!(delay, Duration::from_millis(2400));
    }

    #[test]
    fn mining_config_defaults() {
        let config = MiningConfig {
            queries: vec![],
            max_repos_per_query: 20,
            dedup_threshold: 0.85,
            merge_threshold: 0.75,
            merge_enabled: true,
            output_dir: PathBuf::from("/tmp"),
            rate_limit_rpm: 25,
            dry_run: false,
            generation_timeout_ms: 30_000,
        };
        assert!((config.dedup_threshold - 0.85_f32).abs() < f32::EPSILON);
        assert!((config.merge_threshold - 0.75_f32).abs() < f32::EPSILON);
        assert!(config.merge_enabled);
        assert_eq!(config.max_repos_per_query, 20);
        assert_eq!(config.rate_limit_rpm, 25);
    }

    #[tokio::test]
    async fn is_novel_empty_existing() {
        let miner = make_test_miner("/tmp");
        let skill = make_test_skill();
        let (novel, sim) = miner.is_novel(&skill, &[]).await.unwrap();
        assert!(novel);
        assert!(sim.abs() < f32::EPSILON);
    }

    fn make_test_miner(output_dir: &str) -> SkillMiner {
        let mock = zeph_llm::any::AnyProvider::Mock(zeph_llm::mock::MockProvider::default());
        let config = MiningConfig {
            queries: vec![],
            max_repos_per_query: 20,
            dedup_threshold: 0.85,
            merge_threshold: 0.75,
            merge_enabled: true,
            output_dir: PathBuf::from(output_dir),
            rate_limit_rpm: 25,
            dry_run: false,
            generation_timeout_ms: 30_000,
        };
        SkillMiner {
            generator: SkillGenerator::new(mock.clone(), PathBuf::from(output_dir)),
            embed_provider: mock,
            github_token: GithubToken(Secret::new(String::new())),
            config,
            http: reqwest::Client::new(),
        }
    }

    fn make_test_skill() -> GeneratedSkill {
        use crate::loader::load_skill_meta_from_str;
        let content =
            "---\nname: test-skill\ndescription: A test skill.\n---\n\n## Usage\n\nDo stuff.\n";
        let (meta, _) = load_skill_meta_from_str(content).unwrap();
        GeneratedSkill {
            content: content.into(),
            meta,
            warnings: vec![],
            has_injection_patterns: false,
        }
    }

    // Tests for is_novel use a custom miner with a MockEmbedProvider that returns a controlled
    // vector so we can exercise the dedup threshold logic without a real LLM.
    struct FixedEmbedMiner {
        embed_vec: Vec<f32>,
        threshold: f32,
    }

    fn make_skill_meta(name: &str) -> SkillMeta {
        use crate::loader::load_skill_meta_from_str;
        let content = format!(
            "---\nname: {name}\ndescription: A test skill.\n---\n\n## Usage\n\nDo stuff.\n"
        );
        let (meta, _) = load_skill_meta_from_str(&content).unwrap();
        meta
    }

    impl FixedEmbedMiner {
        // Directly invoke the dedup logic that is_novel implements, bypassing LLM calls.
        fn is_novel_direct(
            &self,
            candidate_emb: &SkillEmbedding,
            existing: &[(SkillMeta, SkillEmbedding)],
        ) -> (bool, f32) {
            if existing.is_empty() {
                return (true, 0.0);
            }
            let max_sim = existing
                .iter()
                .map(|(_, emb)| cosine_similarity(candidate_emb.as_ref(), emb.as_ref()))
                .fold(0.0_f32, f32::max);
            (max_sim < self.threshold, max_sim)
        }
    }

    #[test]
    fn is_novel_rejects_similar_skill() {
        // Two identical unit vectors → cosine_similarity == 1.0 >= threshold 0.85 → not novel.
        let helper = FixedEmbedMiner {
            embed_vec: vec![1.0, 0.0, 0.0],
            threshold: 0.85,
        };
        let candidate = SkillEmbedding::from_raw(helper.embed_vec.clone());
        let existing = vec![(
            make_skill_meta("existing"),
            SkillEmbedding::from_raw(vec![1.0, 0.0, 0.0]),
        )];
        let (novel, sim) = helper.is_novel_direct(&candidate, &existing);
        assert!(!novel, "identical vectors should not be novel");
        assert!(
            (sim - 1.0_f32).abs() < 1e-5,
            "expected similarity ~1.0, got {sim}"
        );
    }

    #[test]
    fn is_novel_accepts_dissimilar_skill() {
        // Orthogonal vectors → cosine_similarity == 0.0 < threshold 0.85 → novel.
        let helper = FixedEmbedMiner {
            embed_vec: vec![1.0, 0.0, 0.0],
            threshold: 0.85,
        };
        let candidate = SkillEmbedding::from_raw(helper.embed_vec.clone());
        let existing = vec![(
            make_skill_meta("other"),
            SkillEmbedding::from_raw(vec![0.0, 1.0, 0.0]),
        )];
        let (novel, sim) = helper.is_novel_direct(&candidate, &existing);
        assert!(novel, "orthogonal vectors should be novel, sim={sim}");
        assert!(sim < 0.85);
    }

    #[tokio::test]
    async fn dry_run_does_not_write_files() {
        let dir = tempfile::tempdir().unwrap();
        let mock = zeph_llm::any::AnyProvider::Mock(zeph_llm::mock::MockProvider::default());
        let config = MiningConfig {
            queries: vec![],
            max_repos_per_query: 20,
            dedup_threshold: 0.85,
            merge_threshold: 0.75,
            merge_enabled: true,
            output_dir: dir.path().to_path_buf(),
            rate_limit_rpm: 25,
            dry_run: true,
            generation_timeout_ms: 30_000,
        };
        let miner = SkillMiner {
            generator: SkillGenerator::new(mock.clone(), dir.path().to_path_buf()),
            embed_provider: mock,
            github_token: GithubToken(Secret::new(String::new())),
            config,
            http: reqwest::Client::new(),
        };

        let skill = make_test_skill();
        // process_repo with dry_run=true should return Some(MinedSkill) but NOT write to disk.
        let result = miner
            .process_repo(
                &RepoCandidate {
                    full_name: "test/repo".into(),
                    description: "A test repo.".into(),
                    // Empty README: MockProvider will return a fixed skill from chat() regardless.
                    readme_content: String::new(),
                    stars: 100,
                },
                &[],
                true,
            )
            .await;

        // The mock LLM may or may not produce a valid SKILL.md (depends on MockProvider output).
        // What we assert is: even if a skill was produced, the skill directory was NOT created.
        let skill_dir = dir.path().join(skill.name().as_str());
        assert!(
            !skill_dir.exists(),
            "dry-run must not write skill directory to disk"
        );
        // Confirm the output dir has no subdirectories written.
        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(std::result::Result::ok)
            .collect();
        assert!(
            entries.is_empty(),
            "dry-run must not create any files in output_dir, found: {:?}",
            entries
                .iter()
                .map(std::fs::DirEntry::file_name)
                .collect::<Vec<_>>()
        );
        let _ = result; // result may be Ok(None) if mock LLM output is not a valid SKILL.md
    }

    #[test]
    fn request_delay_zero_rpm_uses_minimum() {
        // rate_limit_rpm=0 must not divide by zero; max(1) guard applies.
        let config = MiningConfig {
            queries: vec![],
            max_repos_per_query: 20,
            dedup_threshold: 0.85,
            merge_threshold: 0.75,
            merge_enabled: true,
            output_dir: PathBuf::from("/tmp"),
            rate_limit_rpm: 0,
            dry_run: false,
            generation_timeout_ms: 30_000,
        };
        let miner = SkillMiner {
            generator: SkillGenerator::new(
                zeph_llm::any::AnyProvider::Mock(zeph_llm::mock::MockProvider::default()),
                PathBuf::from("/tmp"),
            ),
            embed_provider: zeph_llm::any::AnyProvider::Mock(
                zeph_llm::mock::MockProvider::default(),
            ),
            github_token: GithubToken(Secret::new(String::new())),
            config,
            http: reqwest::Client::new(),
        };
        // rpm=0 → max(1) → delay = 60_000ms (1 per minute)
        assert_eq!(miner.request_delay(), Duration::from_mins(1));
    }

    #[tokio::test]
    async fn embed_existing_skips_skills_on_timeout() {
        use crate::loader::load_skill_meta_from_str;

        // MockProvider delays embed by 200ms; generation_timeout_ms=1ms forces a timeout.
        // embed_existing must return an empty vec (all skills skipped) without panicking.
        let slow_mock = zeph_llm::any::AnyProvider::Mock(
            zeph_llm::mock::MockProvider::default().with_embed_delay(200),
        );
        let config = MiningConfig {
            queries: vec![],
            max_repos_per_query: 20,
            dedup_threshold: 0.85,
            merge_threshold: 0.75,
            merge_enabled: true,
            output_dir: PathBuf::from("/tmp"),
            rate_limit_rpm: 25,
            dry_run: false,
            generation_timeout_ms: 1,
        };
        let miner = SkillMiner {
            generator: SkillGenerator::new(
                zeph_llm::any::AnyProvider::Mock(zeph_llm::mock::MockProvider::default()),
                PathBuf::from("/tmp"),
            ),
            embed_provider: slow_mock,
            github_token: GithubToken(Secret::new(String::new())),
            config,
            http: reqwest::Client::new(),
        };
        let content = "---\nname: slow-skill\ndescription: Slow skill.\n---\n\n## Usage\n\nSlow.\n";
        let (meta, _) = load_skill_meta_from_str(content).unwrap();
        let result = miner.embed_existing(&[meta]).await;
        assert!(
            result.is_empty(),
            "timed-out embeds must be skipped; got {result:?}"
        );
    }

    // Regression test for #4277: is_novel must return Err when embed provider exceeds timeout.
    #[tokio::test]
    async fn is_novel_returns_error_on_embed_timeout() {
        let mut mock = zeph_llm::mock::MockProvider::default();
        mock.supports_embeddings = true;
        // Sleep longer than the configured generation_timeout_ms (50 ms).
        mock.embed_delay_ms = 200;
        let embed_provider = zeph_llm::any::AnyProvider::Mock(mock.clone());
        let llm_provider = zeph_llm::any::AnyProvider::Mock(mock);
        let config = MiningConfig {
            queries: vec![],
            max_repos_per_query: 20,
            dedup_threshold: 0.85,
            merge_threshold: 0.75,
            merge_enabled: true,
            output_dir: PathBuf::from("/tmp"),
            rate_limit_rpm: 25,
            dry_run: false,
            generation_timeout_ms: 50, // much shorter than embed_delay_ms
        };
        let miner = SkillMiner {
            generator: SkillGenerator::new(llm_provider, PathBuf::from("/tmp")),
            embed_provider,
            github_token: GithubToken(Secret::new(String::new())),
            config,
            http: reqwest::Client::new(),
        };
        let skill = make_test_skill();
        // Provide a non-empty existing list so the embed is actually attempted.
        let dummy_existing = vec![(
            make_skill_meta("dummy"),
            SkillEmbedding::from_raw(vec![1.0, 0.0, 0.0]),
        )];
        let result = miner.is_novel(&skill, &dummy_existing).await;
        assert!(
            result.is_err(),
            "is_novel must return Err when embed times out, got: {result:?}"
        );
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("timed out"),
            "error message must mention timeout, got: {err}"
        );
    }

    async fn github_response(body: Vec<u8>) -> reqwest::Response {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body))
            .mount(&server)
            .await;
        reqwest::get(server.uri()).await.unwrap()
    }

    #[tokio::test]
    async fn github_json_over_limit_is_rejected() {
        let resp = github_response(vec![b' '; GITHUB_JSON_LIMIT.get() + 1]).await;
        let err = read_github_json(resp).await.unwrap_err().to_string();
        assert!(err.contains("exceeded"), "got: {err}");
    }

    #[tokio::test]
    async fn github_json_under_limit_is_decoded() {
        let resp = github_response(br#"{"items":[]}"#.to_vec()).await;
        let json = read_github_json(resp).await.unwrap();
        assert_eq!(json["items"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn readme_body_is_cut_at_the_limit_without_reading_the_rest() {
        let resp = github_response(vec![b'r'; MAX_README_BYTES * 4]).await;
        let bytes = read_prefix(resp, README_BODY_LIMIT).await;
        assert_eq!(bytes.len(), MAX_README_BYTES);
    }

    #[tokio::test]
    async fn github_search_error_scrubs_strips_and_caps_body() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let token = "ghp_0123456789abcdefghijklmnopqrstuvwxyz";
        let (head, tail) = token.split_at(10);
        let mut body = format!("bad {token} {head}\u{200B}{tail} \u{1b}[31m\u{7}").into_bytes();
        body.resize(GITHUB_ERROR_BODY_LIMIT.get() * 2, b'x');
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500).set_body_bytes(body))
            .mount(&server)
            .await;
        let resp = reqwest::get(server.uri()).await.unwrap();
        let status = resp.status();

        let SkillError::Other(msg) = github_search_error(status, resp).await else {
            panic!("expected SkillError::Other");
        };
        let text = msg.strip_prefix("GitHub search returned 500 Internal Server Error: ");
        let text = text.unwrap_or_else(|| panic!("unexpected prefix: {msg}"));
        assert!(!text.contains("ghp_") && !text.contains(tail), "{text}");
        assert!(!text.contains('\u{200B}') && !text.contains('\u{1b}') && !text.contains('\u{7}'));
        assert_eq!(text.chars().count(), GITHUB_ERROR_MESSAGE_CHARS);
    }
}
