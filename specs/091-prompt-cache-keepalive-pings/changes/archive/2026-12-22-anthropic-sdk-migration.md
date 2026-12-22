---
tags:
  - sdd
  - delta
  - prompt-cache
created: 2026-12-22
status: merged
related:
  - "[[091-prompt-cache-keepalive-pings/spec]]"
---

# Delta: keepalive on the Anthropic SDK (#7277)

## MODIFIED

| Item | Old | New |
|------|-----|-----|
| Ping transport | non-streaming request of the hand-written client | SDK `keepalive` client, `max_retries(0)`, no middleware |

The live acceptance criterion stays open.
