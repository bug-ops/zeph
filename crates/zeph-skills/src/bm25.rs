// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! In-memory BM25 inverted index over skill descriptions with pluggable fusion strategies.
//!
//! BM25 (Okapi BM25) is a bag-of-words ranking function that outperforms TF-IDF for
//! short descriptions by normalizing term frequency against document length.
//!
//! This module provides three components:
//!
//! 1. **[`Bm25Index`]** — an inverted index built from skill descriptions that can be
//!    queried for lexical matches.
//! 2. **[`linear_fuse`]** — linear interpolation fusion (default path used by `assembly.rs`):
//!    `score = alpha * cosine_clamped + (1 - alpha) * bm25_norm`. Controlled by `bm25_alpha`
//!    in `SkillsConfig`.
//! 3. **[`rrf_fuse`]** — Reciprocal Rank Fusion (rank-based, parameter-free). Retained as a
//!    public utility; not used in the default matching pipeline.
//!
//! # Tokenization
//!
//! Text is lower-cased and split on all non-alphanumeric characters. Tokens shorter than
//! 3 characters are discarded to reduce noise from articles, prepositions, and abbreviations.
//!
//! # Examples
//!
//! ```rust
//! use zeph_skills::bm25::Bm25Index;
//!
//! let index = Bm25Index::build(&[
//!     "run git commands and manage repositories",
//!     "manage docker containers and compose files",
//! ]);
//!
//! let results = index.search("git commit", 5);
//! assert!(!results.is_empty());
//! assert_eq!(results[0].0, 0); // git doc ranks first
//! ```

use std::collections::{HashMap, HashSet};

use crate::matcher::ScoredMatch;

/// In-memory BM25 index over skill descriptions.
///
/// Built once at skill-load time with `k1 = 1.2` and `b = 0.75` (standard BM25 defaults).
/// The index is read-only after construction; rebuild via [`Bm25Index::build`] after a reload.
#[derive(Debug)]
pub struct Bm25Index {
    inverted: HashMap<String, Vec<(usize, f32)>>,
    doc_lengths: Vec<f32>,
    avg_doc_length: f32,
    doc_count: usize,
    k1: f32,
    b: f32,
}

impl Bm25Index {
    /// Build a BM25 index from a slice of document strings.
    ///
    /// Documents are indexed positionally — `descriptions[i]` corresponds to skill index `i`
    /// in the caller's skill slice, which must remain stable across the index lifetime.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use zeph_skills::bm25::Bm25Index;
    ///
    /// let index = Bm25Index::build(&["fetch weather data", "run docker containers"]);
    /// assert!(!index.search("weather", 3).is_empty());
    /// ```
    #[must_use]
    pub fn build(descriptions: &[&str]) -> Self {
        let k1 = 1.2_f32;
        let b = 0.75_f32;
        let doc_count = descriptions.len();
        let mut inverted: HashMap<String, Vec<(usize, f32)>> = HashMap::new();
        let mut doc_lengths = Vec::with_capacity(doc_count);

        for (i, desc) in descriptions.iter().enumerate() {
            let tokens = tokenize(desc);
            #[expect(
                clippy::cast_precision_loss,
                reason = "len uses approximate floating-point values for ranking, display, or telemetry, where integer precision is not part of the contract"
            )]
            let len = tokens.len() as f32;
            doc_lengths.push(len);

            let mut term_counts: HashMap<&str, u32> = HashMap::new();
            for token in &tokens {
                *term_counts.entry(token.as_str()).or_default() += 1;
            }
            for (term, count) in term_counts {
                #[expect(
                    clippy::cast_precision_loss,
                    reason = "avg_doc_length uses approximate floating-point values for ranking, display, or telemetry, where integer precision is not part of the contract"
                )]
                inverted
                    .entry(term.to_owned())
                    .or_default()
                    .push((i, count as f32));
            }
        }

        #[expect(
            clippy::cast_precision_loss,
            reason = "avg_doc_length uses approximate floating-point values for ranking, display, or telemetry, where integer precision is not part of the contract"
        )]
        let avg_doc_length = if doc_count == 0 {
            0.0
        } else {
            doc_lengths.iter().sum::<f32>() / doc_count as f32
        };

        Self {
            inverted,
            doc_lengths,
            avg_doc_length,
            doc_count,
            k1,
            b,
        }
    }

    /// Score all documents against the query, returning up to `limit` `(index, score)` pairs.
    ///
    /// Documents with a score of zero (no query terms match) are excluded. Results are
    /// sorted by score descending.
    ///
    /// Returns an empty `Vec` when the index is empty or the query contains no known terms.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use zeph_skills::bm25::Bm25Index;
    ///
    /// let index = Bm25Index::build(&["git version control", "docker container orchestration"]);
    /// let results = index.search("git", 5);
    /// assert_eq!(results.len(), 1);
    /// assert_eq!(results[0].0, 0);
    /// ```
    #[cfg_attr(
        feature = "profiling",
        tracing::instrument(name = "skill.bm25_search", skip_all, fields(query_len = %query.len(), limit = %limit))
    )]
    #[must_use]
    pub fn search(&self, query: &str, limit: usize) -> Vec<(usize, f32)> {
        if self.doc_count == 0 || self.avg_doc_length == 0.0 {
            return vec![];
        }
        let query_tokens = tokenize(query);
        let unique_terms: HashSet<&str> = query_tokens.iter().map(String::as_str).collect();
        let mut scores = vec![0.0_f32; self.doc_count];

        #[expect(
            clippy::cast_precision_loss,
            reason = "Some uses approximate floating-point values for ranking, display, or telemetry, where integer precision is not part of the contract"
        )]
        for term in unique_terms {
            let Some(postings) = self.inverted.get(term) else {
                continue;
            };
            let df = postings.len() as f32;
            let idf = ((self.doc_count as f32 - df + 0.5) / (df + 0.5) + 1.0).ln();

            #[expect(
                clippy::indexing_slicing,
                reason = "`build` posts only ids of the documents counted in `doc_lengths`, and `scores` has that length"
            )]
            for &(doc_idx, tf) in postings {
                let dl = self.doc_lengths[doc_idx];
                let norm_tf = (tf * (self.k1 + 1.0))
                    / (tf + self.k1 * (1.0 - self.b + self.b * dl / self.avg_doc_length));
                scores[doc_idx] += idf * norm_tf;
            }
        }

        let mut results: Vec<(usize, f32)> = scores
            .into_iter()
            .enumerate()
            .filter(|(_, s)| *s > 0.0)
            .collect();
        results.sort_unstable_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        results.truncate(limit);
        results
    }
}

fn tokenize(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| s.len() >= 3)
        .map(String::from)
        .collect()
}

/// Linear interpolation fusion: combine cosine-similarity and BM25 scores.
///
/// Formula: `fused = alpha * cosine_clamped + (1 - alpha) * bm25_norm`
///
/// - Cosine scores are clamped to `[0.0, 1.0]` (negative similarity is treated as 0).
/// - BM25 scores are min-max normalized to `[0.0, 1.0]`. When all BM25 scores are equal
///   (including the single-result case), all are set to `0.5` (neutral signal) to avoid
///   artificially inflating or deflating skills matched only by BM25.
/// - Skills absent from one list receive `0.0` for that signal.
/// - Results are sorted descending and truncated to `limit`.
///
/// # Examples
///
/// ```rust
/// use zeph_skills::bm25::{linear_fuse, Bm25Index};
/// use zeph_skills::matcher::ScoredMatch;
///
/// let emb = vec![ScoredMatch { index: 0, score: 0.9 }, ScoredMatch { index: 1, score: 0.4 }];
/// let bm25 = vec![(1usize, 3.0f32), (2usize, 1.0f32)];
/// let fused = linear_fuse(&emb, &bm25, 0.7, 5);
/// assert_eq!(fused.len(), 3);
/// ```
#[must_use]
pub fn linear_fuse(
    embedding_results: &[ScoredMatch],
    bm25_results: &[(usize, f32)],
    alpha: f32,
    limit: usize,
) -> Vec<ScoredMatch> {
    use std::collections::HashMap;

    // Clamp alpha to valid range; callers should clamp at config load, but be defensive.
    let alpha = alpha.clamp(0.0, 1.0);

    // Collect all involved skill indices.
    let mut cosine_map: HashMap<usize, f32> = HashMap::new();
    for m in embedding_results {
        // Clamp to [0, 1]: negative cosine = anti-correlated, treat as 0 (MF-2).
        // Clamp to [0, 1]: negative = anti-correlated (→ 0); fp rounding can push above 1.0.
        cosine_map.insert(m.index, m.score.clamp(0.0, 1.0));
    }

    // Normalize BM25 scores to [0, 1] via min-max.
    let bm25_norm_map: HashMap<usize, f32> = if bm25_results.is_empty() {
        HashMap::new()
    } else {
        let min = bm25_results
            .iter()
            .map(|(_, s)| *s)
            .fold(f32::INFINITY, f32::min);
        let max = bm25_results
            .iter()
            .map(|(_, s)| *s)
            .fold(f32::NEG_INFINITY, f32::max);

        // When min == max (single result or all identical), use 0.5 (neutral) (MF-1).
        let range = max - min;
        bm25_results
            .iter()
            .map(|&(idx, score)| {
                let norm = if range < f32::EPSILON {
                    0.5
                } else {
                    (score - min) / range
                };
                (idx, norm)
            })
            .collect()
    };

    // Union all skill indices and compute fused score.
    let all_indices: std::collections::HashSet<usize> = cosine_map
        .keys()
        .chain(bm25_norm_map.keys())
        .copied()
        .collect();

    let mut fused: Vec<ScoredMatch> = all_indices
        .into_iter()
        .map(|idx| {
            let cosine = cosine_map.get(&idx).copied().unwrap_or(0.0);
            let bm25 = bm25_norm_map.get(&idx).copied().unwrap_or(0.0);
            ScoredMatch {
                index: idx,
                score: alpha * cosine + (1.0 - alpha) * bm25,
            }
        })
        .collect();

    fused.sort_unstable_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    fused.truncate(limit);
    fused
}

/// Reciprocal Rank Fusion: combine two ranked result lists into one.
///
/// Uses constant `k=60` from the original RRF paper (Cormack et al., 2009).
/// Results are sorted by fused score, highest first, and truncated to `limit`.
///
/// Scores in the returned `Vec` are normalized to `[0, 1]`: a rank-0 hit in both lists
/// scores `1.0`; a rank-0 hit in one list scores `0.5`. This makes fused scores
/// comparable to raw cosine similarity scores used by downstream consumers such as
/// `min_injection_score`.
#[must_use]
pub fn rrf_fuse(
    embedding_results: &[ScoredMatch],
    bm25_results: &[(usize, f32)],
    limit: usize,
) -> Vec<ScoredMatch> {
    const K: f32 = 60.0;
    let mut scores: HashMap<usize, f32> = HashMap::new();

    #[expect(
        clippy::cast_precision_loss,
        reason = "max_rrf_score uses approximate floating-point values for ranking, display, or telemetry, where integer precision is not part of the contract"
    )]
    for (rank, m) in embedding_results.iter().enumerate() {
        *scores.entry(m.index).or_default() += 1.0 / (K + rank as f32 + 1.0);
    }
    #[expect(
        clippy::cast_precision_loss,
        reason = "max_rrf_score uses approximate floating-point values for ranking, display, or telemetry, where integer precision is not part of the contract"
    )]
    for (rank, (idx, _)) in bm25_results.iter().enumerate() {
        *scores.entry(*idx).or_default() += 1.0 / (K + rank as f32 + 1.0);
    }

    // Normalize RRF scores to [0, 1] so they are comparable to cosine similarity scores.
    // Theoretical maximum for two lists: 2 / (K + 1). Dividing by this makes the best
    // possible score (rank 0 in both lists) equal to 1.0 and a single-list rank-0 hit
    // equal to 0.5, preserving rank order while matching the scale expected by downstream
    // consumers such as `min_injection_score`.
    let max_rrf_score = 2.0 / (K + 1.0);
    let mut fused: Vec<ScoredMatch> = scores
        .into_iter()
        .map(|(index, score)| ScoredMatch {
            index,
            score: score / max_rrf_score,
        })
        .collect();
    fused.sort_unstable_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    fused.truncate(limit);
    fused
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_empty() {
        let idx = Bm25Index::build(&[]);
        assert_eq!(idx.search("anything", 5), [] as [(usize, f32); 0]);
    }

    #[test]
    fn search_no_match() {
        let idx = Bm25Index::build(&["run git commands", "manage docker containers"]);
        let results = idx.search("zzzyyyxxx", 5);
        assert_eq!(results, [] as [(usize, f32); 0]);
    }

    #[test]
    fn search_exact_term_ranks_highest() {
        let idx = Bm25Index::build(&[
            "manage docker containers",
            "git commit push pull",
            "web search browsing",
        ]);
        let results = idx.search("git", 3);
        assert_ne!(results, [] as [(usize, f32); 0]);
        assert_eq!(results[0].0, 1, "git doc should rank first");
    }

    #[test]
    fn search_multi_word_query() {
        let idx = Bm25Index::build(&["run shell commands bash", "git version control commit"]);
        let results = idx.search("git commit", 5);
        assert_ne!(results, [] as [(usize, f32); 0]);
        assert_eq!(results[0].0, 1);
    }

    #[test]
    fn tokenize_filters_short_tokens() {
        let tokens = super::tokenize("a ab abc");
        assert!(!tokens.contains(&"a".to_string()));
        assert!(!tokens.contains(&"ab".to_string()));
        assert!(tokens.contains(&"abc".to_string()));
    }

    #[test]
    fn tokenize_splits_on_non_alphanumeric() {
        let tokens = super::tokenize("foo-bar baz_qux");
        assert!(tokens.contains(&"foo".to_string()));
        assert!(tokens.contains(&"bar".to_string()));
        assert!(tokens.contains(&"baz".to_string()));
        assert!(tokens.contains(&"qux".to_string()));
    }

    #[test]
    fn rrf_fuse_merges_lists() {
        let emb = vec![
            ScoredMatch {
                index: 0,
                score: 0.9,
            },
            ScoredMatch {
                index: 1,
                score: 0.5,
            },
        ];
        let bm25 = vec![(1, 2.0_f32), (2, 1.5_f32)];
        let fused = rrf_fuse(&emb, &bm25, 5);
        // index 1 appears in both lists — should score highest
        assert_eq!(fused[0].index, 1);
    }

    #[test]
    fn rrf_fuse_disjoint_lists() {
        let emb = vec![ScoredMatch {
            index: 0,
            score: 0.9,
        }];
        let bm25 = vec![(1, 1.0_f32)];
        let fused = rrf_fuse(&emb, &bm25, 5);
        assert_eq!(fused.len(), 2);
    }

    #[test]
    fn rrf_fuse_empty_embedding() {
        let bm25 = vec![(0, 1.0_f32)];
        let fused = rrf_fuse(&[], &bm25, 5);
        assert_eq!(fused.len(), 1);
        assert_eq!(fused[0].index, 0);
    }

    #[test]
    fn rrf_fuse_empty_bm25() {
        let emb = vec![ScoredMatch {
            index: 0,
            score: 0.9,
        }];
        let fused = rrf_fuse(&emb, &[], 5);
        assert_eq!(fused.len(), 1);
    }

    #[test]
    fn rrf_fuse_respects_limit() {
        let emb = vec![
            ScoredMatch {
                index: 0,
                score: 0.9,
            },
            ScoredMatch {
                index: 1,
                score: 0.8,
            },
            ScoredMatch {
                index: 2,
                score: 0.7,
            },
        ];
        let fused = rrf_fuse(&emb, &[], 2);
        assert_eq!(fused.len(), 2);
    }

    #[test]
    fn search_limit_zero_returns_empty() {
        let idx = Bm25Index::build(&["run git commands"]);
        let results = idx.search("git", 0);
        assert_eq!(results, [] as [(usize, f32); 0]);
    }

    /// Rank-0 in one list must normalize to 0.5, which is well above
    /// the default `min_injection_score = 0.20` threshold. This is the
    /// regression test for issue #3435: before normalization, the score
    /// was ~0.016 and every skill candidate was silently dropped.
    #[test]
    fn rrf_fuse_single_list_rank0_passes_min_injection_threshold() {
        let emb = vec![ScoredMatch {
            index: 0,
            score: 0.85,
        }];
        let fused = rrf_fuse(&emb, &[], 5);
        assert_eq!(fused.len(), 1);
        // Normalized: 1/(K+1) / (2/(K+1)) = 0.5 exactly.
        assert!(
            (fused[0].score - 0.5).abs() < 1e-4,
            "expected normalized RRF score 0.5 for rank-0 single-list hit, got {:.6}",
            fused[0].score,
        );
    }

    /// Rank-0 in both lists must normalize to exactly 1.0.
    #[test]
    fn rrf_fuse_both_lists_rank0_normalizes_to_one() {
        let emb = vec![ScoredMatch {
            index: 0,
            score: 0.9,
        }];
        let bm25 = vec![(0, 2.0_f32)];
        let fused = rrf_fuse(&emb, &bm25, 5);
        assert_eq!(fused.len(), 1);
        assert!(
            (fused[0].score - 1.0).abs() < 1e-4,
            "expected ~1.0 for rank-0 in both lists, got {:.4}",
            fused[0].score,
        );
    }

    /// All normalized scores must stay in [0, 1].
    #[expect(
        clippy::cast_precision_loss,
        reason = "rrf_fuse_scores_bounded_zero_to_one uses approximate floating-point values for ranking, display, or telemetry, where integer precision is not part of the contract"
    )]
    #[test]
    fn rrf_fuse_scores_bounded_zero_to_one() {
        let emb: Vec<ScoredMatch> = (0..10)
            .map(|i| ScoredMatch {
                index: i,
                score: 1.0 - i as f32 * 0.05,
            })
            .collect();
        let bm25: Vec<(usize, f32)> = (5..15).map(|i| (i, 1.0)).collect();
        let fused = rrf_fuse(&emb, &bm25, 20);
        for m in &fused {
            assert!(
                m.score >= 0.0 && m.score <= 1.0,
                "score {:.4} is outside [0, 1]",
                m.score,
            );
        }
    }

    #[test]
    fn search_single_doc_hit() {
        let idx = Bm25Index::build(&["run git commands"]);
        let results = idx.search("git", 5);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0, 0);
        assert!(results[0].1 > 0.0);
    }

    #[test]
    fn rrf_fuse_both_empty_returns_empty() {
        let fused = rrf_fuse(&[], &[], 5);
        assert!(fused.is_empty());
    }

    #[test]
    fn tokenize_all_short_returns_empty() {
        let tokens = super::tokenize("a bb cc");
        assert!(
            tokens.is_empty(),
            "all tokens shorter than 3 chars should be filtered"
        );
    }

    #[test]
    fn rrf_fuse_rank_matters_first_beats_second() {
        // Both lists have same two items; item at rank 0 scores higher than rank 1
        let emb = vec![
            ScoredMatch {
                index: 0,
                score: 0.9,
            },
            ScoredMatch {
                index: 1,
                score: 0.8,
            },
        ];
        let bm25 = vec![(0, 2.0_f32), (1, 1.0_f32)];
        let fused = rrf_fuse(&emb, &bm25, 5);
        // index 0 is rank-1 in both lists → higher RRF score than index 1
        assert_eq!(fused[0].index, 0);
        assert!(fused[0].score > fused[1].score);
    }

    #[test]
    fn search_scores_positive_for_matching_term() {
        let idx = Bm25Index::build(&["database query optimization", "network protocol handling"]);
        let results = idx.search("database", 5);
        assert_eq!(results.len(), 1);
        assert!(results[0].1 > 0.0, "BM25 score should be positive");
    }

    // --- linear_fuse tests ---

    #[test]
    fn linear_fuse_empty_both_returns_empty() {
        let fused = linear_fuse(&[], &[], 0.7, 5);
        assert!(fused.is_empty());
    }

    #[test]
    fn linear_fuse_bm25_only_returns_midpoint_score() {
        // BM25-only hit: single result → min==max → normalized to 0.5.
        // With alpha=0.7: score = 0.7*0 + 0.3*0.5 = 0.15.
        let fused = linear_fuse(&[], &[(0, 5.0_f32)], 0.7, 5);
        assert_eq!(fused.len(), 1);
        let expected = 0.3_f32 * 0.5;
        assert!(
            (fused[0].score - expected).abs() < 1e-5,
            "expected {expected}, got {}",
            fused[0].score,
        );
    }

    #[test]
    fn linear_fuse_negative_cosine_clamped_to_zero() {
        // Cosine of -0.5 should be clamped to 0.
        let emb = vec![ScoredMatch {
            index: 0,
            score: -0.5,
        }];
        let fused = linear_fuse(&emb, &[], 0.7, 5);
        assert_eq!(fused.len(), 1);
        // With no BM25 and clamped cosine=0: score = 0.7*0 + 0.3*0 = 0.
        assert!(
            fused[0].score.abs() < 1e-6,
            "expected 0.0, got {}",
            fused[0].score
        );
    }

    #[test]
    fn linear_fuse_scores_bounded_zero_to_one() {
        #[expect(
            clippy::cast_precision_loss,
            reason = "emb uses approximate floating-point values for ranking, display, or telemetry, where integer precision is not part of the contract"
        )]
        let emb: Vec<ScoredMatch> = (0..5)
            .map(|i| ScoredMatch {
                index: i,
                score: 1.0 - i as f32 * 0.2,
            })
            .collect();
        #[expect(
            clippy::cast_precision_loss,
            reason = "bm25 uses approximate floating-point values for ranking, display, or telemetry, where integer precision is not part of the contract"
        )]
        let bm25: Vec<(usize, f32)> = (3..8).map(|i| (i, (i as f32) * 2.0)).collect();
        let fused = linear_fuse(&emb, &bm25, 0.7, 20);
        for m in &fused {
            assert!(
                m.score >= 0.0 && m.score <= 1.0,
                "score {:.4} out of [0,1]",
                m.score,
            );
        }
    }

    /// Vocabulary mismatch: skill 0 has high cosine score but no keyword match;
    /// skill 1 has low cosine score but exact keyword match via BM25.
    /// With alpha=0.3 (BM25-dominant), skill 1 should rank higher.
    #[test]
    fn linear_fuse_bm25_helps_lexical_keyword_match() {
        // skill 0: high cosine (0.9), no BM25 hit
        let emb = vec![
            ScoredMatch {
                index: 0,
                score: 0.9,
            },
            ScoredMatch {
                index: 1,
                score: 0.3,
            },
        ];
        // skill 1: has a BM25 score of 5.0 (exact term match), skill 0 not in BM25
        let bm25 = vec![(1usize, 5.0_f32)];
        // alpha=0.3 means BM25 has 0.7 weight — lexical signal dominates.
        let fused = linear_fuse(&emb, &bm25, 0.3, 5);
        // skill 1: 0.3*0.3 + 0.7*1.0 = 0.09 + 0.7 = 0.79
        // skill 0: 0.3*0.9 + 0.7*0.0 = 0.27
        assert_eq!(
            fused[0].index, 1,
            "BM25-matched skill should rank first with low alpha"
        );
    }
}
