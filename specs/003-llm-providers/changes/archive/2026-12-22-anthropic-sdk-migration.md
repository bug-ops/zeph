---
tags:
  - sdd
  - delta
  - llm
created: 2026-12-22
status: merged
related:
  - "[[003-llm-providers/spec]]"
  - "[[114-claude-api-version-2026-10-21-migration/spec]]"
---

# Delta: Anthropic SDK migration (#7277, #7276, #7275, #7034)

## ADDED

- Claude Transport: Anthropic SDK
- Shared Retry Policy (`RetryPolicy`, per-call budget, 60 s cap)
- Env-Only Proxies
- Claude Opus 5.6 and Sonnet 5.6; capability `summarized_thinking_display`
- Invariants: no second backoff rule; `env_proxies_only()` clients; no Claude sampling parameters; a lossy Claude stream never succeeds

## MODIFIED

| Item | Old | New |
|------|-----|-----|
| Claude implementation | `claude.rs`, hand-written HTTP client | `claude/`, `anthropic =0.4.0`, API `2026-10-21` |
| Ollama retry | two layers, `send_with_retry` on 429/503 plus `send_with_transport_retry`; auxiliary endpoints MUST NOT call `send_with_retry` | one layer, `send_with_retry` everywhere; auxiliary endpoints record no usage |
| Connect failures | never retried (Ollama) | fail fast everywhere except Claude, which retries them |
| Retired-model replacement and shipped default | `claude-sonnet-5-5` | `claude-sonnet-5-6` |
| `structured_outputs` text | joined text | last text block; `schema_enforcement_failed` resent once |
| `debug_request_json` | exact wire JSON | Claude adds a top-level `anthropic-beta` key |

## REMOVED

- Capability `rejects_sampling`
- `send_with_transport_retry` as a separate layer

## Deviations

- Exhausted retries for 408, 409 and other 5xx return the response with its body (429 is `RateLimited`, 503 is `Unavailable`)
- `env_proxy_plan` takes one lookup argument
- `x-api-key` is sent through the SDK `default_header`
- Internal request DTOs stay as the guard and cache representation, converted to SDK types at the boundary (full replacement is #7280)
- `ApiUsage`, `ResponseSpeed` and `StreamUsage` stay as domain projections
- Connection errors are retried on the Claude path only
- The Claude SDK client follows no redirects
- The Claude stream fails closed when text or tool input is lost
- The debug request dump carries an extra `anthropic-beta` key
- The 200k default context window stays for all 1M models
- No migrate-config step
- Known gaps: #7283 (usage of failed calls not billed), #7284 (OpenAI `chat_typed` not retried)

Cross-spec notes applied in the same change: 001 (debug dump key), 013, 034, 041 (Claude ignores sampling parameters).

Not verified live: the vault key was rejected with 401.

**Update 2026-12-22**: the vault key was later accepted and the live Claude gate passed on HEAD `9fe35592` (PR #7285). Observed there: thinking summaries are sent but not shown to users (#7287), and tool-path plain-text history is sent as strings.
