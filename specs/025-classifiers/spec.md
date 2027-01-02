---
aliases:
  - ML Classifiers
  - Candle Classifiers
  - Injection Detection
tags:
  - sdd
  - spec
  - ml
  - security
created: 2026-04-08
status: approved
related:
  - "[[MOC-specs]]"
  - "[[010-security/spec]]"
  - "[[015-self-learning/spec]]"
---

# Spec: ML Classifiers

> [!info]
> Candle-backed ML classifiers for injection detection and PII detection;
> lazy-loaded and cached for the session; provides signals for [[010-security/spec|Security Framework]].

## Overview

Candle-backed ML classifiers for injection detection and PII detection (feature: `classifiers`, implies `candle`). There is no standalone `zeph-classifiers` crate — the classifier infrastructure lives in `crates/zeph-llm/src/classifier/` and is consumed by `zeph-sanitizer`'s `ContentSanitizer`. All classifiers are lazy-loaded on first use and cached for the session.

## Sources

| File | Contents |
|---|---|
| `crates/zeph-llm/src/classifier/mod.rs` | `ClassifierBackend` trait, shared types (`ClassificationResult`, `NerSpan`) |
| `crates/zeph-llm/src/classifier/candle.rs` | `CandleClassifier` — injection detection implementation |
| `crates/zeph-llm/src/classifier/ner.rs` | `CandleNerClassifier` — PII detection implementation, `download_pii_model` |
| `crates/zeph-core/src/agent/state/security.rs` | `SecurityState::scrub_pii` — regex and NER union, allowlist, circuit breaker |
| `crates/zeph-llm/src/classifier/llm.rs` | `LlmClassifier` wrapping `AnyProvider`, returns `FeedbackVerdict` |
| `crates/zeph-sanitizer/src/sanitizer.rs` | `ContentSanitizer::classify_injection()`, `sanitize()` — consumes the injection classifiers above |

## ClassifierBackend Trait

Object-safe async trait for ML classifiers:

```rust
trait ClassifierBackend: Send + Sync {
    async fn classify(&self, text: &str) -> Result<ClassificationResult, ClassifierError>;
}
```

## Injection Detection

`CandleClassifier` uses `deberta-v3-small-prompt-injection-v2`:
- Token-based chunking: 448-token chunks with 64-token overlap
- Every chunk framed with `[CLS]` at position 0 and `[SEP]` at end
- Special-token labels stripped from `token_labels` before BIO decode
- `ContentSanitizer::classify_injection()` — async path, separate from sync `sanitize()`

## PII Detection

`CandleNerClassifier` uses `iiiorg/piiranha-v1-detect-personal-information` (DeBERTa-v2 NER, `classifiers.pii_model`):
- BIO/BIOES span decoding with special-token stripping; tokens below `pii_threshold` count as `O`
- 448-token chunked inference; identical spans of overlapping chunks are deduplicated, higher score wins
- `NerSpan { label, score, start, end }` — character offsets
- With `pii_model_sha256` set, the weights are verified before they are loaded

It is attached only when `classifiers.enabled`, `classifiers.pii_enabled` and `security.pii_filter.enabled` are all `true`. `pii_enabled` defaults to `true`; setting only it to `false` logs a warning at startup. `migrate-config` removes a `false` written by the former wizard, recognised by the old `pii_ner_max_chars` key that the following step renames, so it happens once.

## Unified Sanitization Pipeline

`SecurityState::scrub_pii` runs on tool output while the regex `PiiFilter` is enabled:
1. Regex `PiiFilter::detect_spans()` → span list A
2. `CandleNerClassifier` → span list B; input is cut to `pii_ner_max_bytes` bytes. A NER span whose whole text equals a `pii_ner_allowlist` entry (case-insensitive) is dropped here
3. Merge with O(n) char→byte precompute, dedup overlapping spans
4. Single-pass redaction

This eliminates double-redaction offset corruption from independent-path design.

## LlmClassifier

`LlmClassifier` wrapping `AnyProvider` returns `FeedbackVerdict` for feedback/correction detection without implementing `ClassifierBackend`. Used by self-learning when `DetectorMode::Model` is set in `LearningConfig`.

`build_feedback_classifier()` in `AppBuilder` resolves the `feedback_provider` named reference from `[[llm.providers]]` and falls back gracefully if not found.

## Config

```toml
[classifiers]
enabled = false
pii_enabled = true
pii_threshold = 0.75
pii_ner_allowlist = ["Zeph", "Rust", "OpenAI", "Ollama", "Claude"]

[skills.learning]
detector_mode = "model"       # "model" uses LlmClassifier
feedback_provider = "fast"    # named provider reference
```

See [[015-self-learning/spec]] for the full `LearningConfig` schema (`crates/zeph-config/src/learning.rs`, nested under `SkillsConfig.learning`).

`--migrate-config` adds `[classifiers]` section with `enabled = false` to existing configs.

## CLI

```bash
zeph classifiers download             # pre-cache all models
zeph classifiers download --model pii|injection|all
```

`download` checks `pii_model_sha256` and fails on a mismatch when the repository is the configured `pii_model`. With another `--repo` it says that the digest was not checked. `injection_model_sha256` is checked only at load.

## Internal Tool Bypass

The ML injection classifier (DeBERTa) is bypassed for outputs from internal Zeph tools that produce only Zeph-generated text (#3384, #3394, #3396). The pattern-based sanitizer continues to run on these outputs for telemetry purposes.

**Bypassed tool names** (exact match on the tool name, `Native` provenance only, `INTERNAL_TOOLS` in
`crates/zeph-core/src/agent/tool_execution/sanitize.rs`):
`bash`, `shell`, `invoke_skill`, `load_skill`, `memory_save`, `memory_search`,
`compress_context`, `request_compaction`, `complete_focus`, `start_focus`,
`schedule_periodic`, `schedule_deferred`, `cancel_task`

**Adversarial-MCP guard**: only calls with `ToolProvenance::Native` can match the bypass allowlist; an MCP-served tool never does, whatever its id is. This prevents a malicious MCP server from registering a tool named like an internal tool (for example `invoke_skill`) to escape ML classification. The guard is provenance, not a name shape. A body replayed by `read_overflow` is classified by its stored source; `read_overflow` itself is never in the allowlist.

Unit test `skip_ml_fires_for_internal_tool_names` in `zeph-core` proves this invariant (#3396).

## Key Invariants

- Every NER chunk (including middle and last) must be framed with `[CLS]` at position 0 and `[SEP]` at end
- Special-token labels must be stripped before BIO decode — not after
- Regex and NER spans must be merged via union before single-pass redaction — never applied independently
- SHA-256 hash must be verified before loading safetensors
- `classify_injection()` is async and separate from sync `sanitize()` — never block the sync path
- Latency must be traced (`task`, `latency_ms`) on every classifier inference
- NEVER load models on startup — lazy-load on first use
- NEVER attach the NER PII model when `pii_enabled = false`; the regex filter is governed by `security.pii_filter` alone
- `pii_ner_allowlist` drops only NER spans, never regex spans
- NEVER load model weights whose digest differs from a configured `pii_model_sha256`
- NEVER emit a `WARN` security scan false-positive for `.bundled` skill content
- NEVER match an MCP-served tool against the internal tool bypass allowlist — only `Native` provenance may match it
