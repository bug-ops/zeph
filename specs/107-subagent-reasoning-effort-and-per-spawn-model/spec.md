---
aliases:
  - Subagent Effort and Per-Spawn Model
tags:
  - sdd
  - spec
  - subagent
  - llm
  - parity
created: 2026-11-10
status: approved
related:
  - "[[constitution]]"
  - "[[MOC-specs]]"
  - "[[044-subagent-lifecycle/spec]]"
---

# Feature: Subagent reasoning effort and per-spawn model override

> [!info] Metadata
> **Priority**: P3 (parity gap). **Issue**: #6917. **Related**: #6750. **References**: Claude Code (subagent `effort` frontmatter), Codex, Zed (`spawn_agent` model override)

## 1. Overview
**Problem**: `SubAgentDef` (`crates/zeph-subagent/src/def.rs`) has a per-definition `model` but no effort field, and a parent cannot override model or effort per spawn. Effort exists elsewhere (`ThinkingConfig` with `ThinkingEffort` low/medium/high; `reasoning_effort` on `[[llm.providers]]`) but is unusable by subagents, so cheap subtasks pay for deep reasoning and hard ones cannot escalate (Multi-Model Design Principle).

**Goal**: subagent model and effort come from definition defaults and optional per-spawn overrides, resolved via `[[llm.providers]]` with the existing effort vocabulary.

**Out of scope**: new effort semantics or provider mapping, main-agent thinking changes, compaction-model selection, #6750.

## 2. User Stories
- **US-001**: AS A subagent author I WANT `effort` in definition frontmatter SO THAT a triage agent runs low and a planner runs high. GIVEN `effort: low` WHEN spawned THEN requests use low effort on a supporting provider.
- **US-002**: AS A parent agent I WANT to override model/effort for one spawn SO THAT cost matches the task. GIVEN definition `low` and spawn `high` WHEN spawned THEN `high` applies for that run only.

## 3. Functional Requirements
| ID | Requirement | Priority |
|----|------------|----------|
| FR-001 | WHEN a definition declares `effort`, THE SYSTEM SHALL parse it as the existing `ThinkingEffort` enum; unknown values SHALL fail parsing. | must |
| FR-002 | WHEN a spawn supplies model/effort, THE SYSTEM SHALL prefer it over the definition, which SHALL prefer the parent setting. | must |
| FR-003 | THE SYSTEM SHALL resolve spawn-time models by `[[llm.providers]]` name only, never raw model strings. | must |
| FR-004 | WHEN the provider does not support effort, THE SYSTEM SHALL ignore it with a warning, not fail the spawn. | must |
| FR-007 | THE SYSTEM SHALL record the effective provider and effort in `TranscriptMeta` and SHALL reuse them on resume. | must |
| FR-008 | THE SYSTEM SHALL accept overrides only from `/agent spawn\|bg <name> [--model <provider>] [--effort low\|medium\|high] <prompt>`. | must |

> [!danger] Excluded (approved deviations, #6917)
> FR-005 (restricting overrides to providers allowed by grants) and its NFR-003, and FR-006 (config, `--init`, `--migrate-config` integration) are not implemented.

## 4. Non-Functional Requirements
| ID | Category | Requirement |
|----|----------|-------------|
| NFR-001 | Type safety | Effort is a closed enum; no stringly-typed effort in the subagent path. |
| NFR-002 | Compatibility | Definitions without `effort` behave identically. |
| NFR-004 | Observability | Effective provider and effort appear in spawn tracing spans. |

## 5. Edge Cases
| Scenario | Expected Behavior |
|----------|-------------------|
| Unknown provider name or effort value in override | Spawn rejected with typed error before any side effect |
| Effort on non-reasoning provider | Warning, ignored (FR-004) |

## 6. Acceptance Criteria
- [x] Parse tests: valid, missing, invalid `effort`.
- [x] Precedence test: spawn > definition > parent; unknown-provider and unsupported-provider cases.
- [x] Live spawn shows effective effort in debug dump; playbook and coverage row added.

## Resolved Decisions

- Only `low`/`medium`/`high`; no explicit thinking token budget
- There is no model-callable spawn tool, so only the slash command takes overrides
- On resume, a recorded provider that no longer resolves falls back to the definition instead of failing

## 7. See Also
- [[constitution]], [[MOC-specs]], [[044-subagent-lifecycle/spec]]; Multi-Model Design Principle (CLAUDE.md)
