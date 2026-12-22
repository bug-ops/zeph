---
aliases:
  - Claude API Version 2026-10-21 Migration
tags:
  - sdd
  - spec
  - llm
created: 2026-11-12
status: approved
related:
  - "[[constitution]]"
  - "[[MOC-specs]]"
  - "[[001-system-invariants/spec]]"
  - "[[003-llm-providers/spec]]"
  - "[[088-prompt-cache-prefix-stability/spec]]"
---

# Feature: Claude API Version 2026-10-21 Migration

> [!info] Metadata
> **Issues**: #7277, #7034
> **Scope**: `crates/zeph-llm/src/claude/`
> **History**: promoted on 2026-12-22 from the research draft of 2026-11-12, which only tracked the bump. The SDK migration (#7277) adopted the version.

> [!note]
> Live Claude gate passed on 2026-12-22 (HEAD `9fe35592`, PR #7285): multi-turn with tool calls on the streaming and non-streaming paths, `anthropic-version: 2026-10-21`, no `400`/`422` outside deliberate error cases. Thinking summaries are requested but not shown to users (#7287).

## Sources

- [Migration guide to API version 2026-10-21 (Anthropic)](https://platform.claude.com/docs/en/api/migration-2026-10-21)
- Anthropic API release notes, 2026-10-21

## 1. Overview

API version 2026-10-21 breaks raw-HTTP clients of `/v1/messages`: `document` blocks directly inside `assistant` messages return 400, non-empty `citations` on `text` blocks in `user` messages return 400, and any request carrying `temperature`, `top_p` or `top_k` returns 400. Zeph moved from a hand-written client on `2023-06-01` to the official `anthropic` SDK (`=0.4.0`), which pins `2026-10-21`. The client design is in [[003-llm-providers/spec]].

### Out of Scope

Bedrock and Vertex routing, any change to other providers, replacing the internal request DTOs with SDK types (#7280), a `--migrate-config` step (user decision).

## 2. Functional Requirements

| ID | Requirement | Priority | Status |
|----|-------------|----------|--------|
| FR-001 | WHEN a request is sent to Claude THE SYSTEM SHALL NOT serialize `temperature`, `top_p` or `top_k` for any model; a configured override is ignored with one warning | must | met (offline tests; live wire bodies carry no sampling fields, the ignored override checked through a harness over `zeph-llm`) |
| FR-002 | Sampling behavior on `2023-06-01` gated by `ModelCapabilities::rejects_sampling` | must | obsolete: no `2023-06-01` path remains, the capability is removed |
| FR-003 | WHEN building messages THE SYSTEM SHALL NOT place `document` blocks directly in `assistant` messages | must | met by construction: the request projection has no `document` block; no dedicated test |
| FR-004 | WHEN building messages THE SYSTEM SHALL NOT send non-empty `citations` on `text` blocks in `user` messages, including inside `search_result` blocks | must | met by construction: replies keep only the text of a text block and no `search_result` block is built; no dedicated test |
| FR-005 | WHEN the version is used THE SYSTEM SHALL derive it from one typed source used by every request site | should | met: `anthropic::Client::API_VERSION`; Zeph has no token-counting or batch request site |
| FR-006 | WHEN the API rejects the version with a 400 THE SYSTEM SHALL surface a classified error naming the version | should | met: `LlmError::InvalidInput` (offline test) |

## 3. Success Criteria

| ID | Metric | Target | Status |
|----|--------|--------|--------|
| SC-001 | Live Claude round-trip on 2026-10-21 (multi-turn plus tool call) per the LLM serialization gate in `.claude/rules/branching.md` | No 400/422; debug dump shows a well-formed payload without sampling fields | met on 2026-12-22 (HEAD `9fe35592`) |
| SC-002 | Offline request-body tests for every request shape | No `temperature`/`top_p`/`top_k` keys | partial: chat and stream wire tests and a warn-once test; not one test per request DTO |
| SC-003 | Unresolved `[NEEDS CLARIFICATION]` markers | 0 | not met: see section 6 |

## 4. Risks

| Risk | Impact | Mitigation |
|---|---|---|
| A live-only rejection of the new wire shape | High | Run SC-001 before relying on the migration |
| Users relying on temperature, ACP presets, experiments or bench determinism on Claude | Medium | CHANGELOG marks it breaking; one warning per provider |
| Third-party gateway without 2026-10-21 | Medium | `base_url` override exists only for tests |
| Prompt cache miss on upgrade (key order follows the SDK) | Low | One-time; see [[088-prompt-cache-prefix-stability/spec]] section 6a |

## 5. Agent Boundaries

- **Always**: run the LLM serialization gate for any change under `crates/zeph-llm/src/claude/`.
- **Ask First**: upgrading the pinned SDK version; changing sampling-related config semantics.
- **Never**: send sampling parameters to Claude; select the version anywhere but the SDK constant.

## 6. Open Questions

> [!question]
> - [NEEDS CLARIFICATION: deprecation timeline of 2023-06-01 not stated.]
> - [NEEDS CLARIFICATION: do Bedrock, Vertex or proxy backends accept 2026-10-21 for the configured models?]

## 7. See Also

- [[003-llm-providers/spec]] — Claude transport, retries, proxies
- [[MOC-specs]] — all specifications
