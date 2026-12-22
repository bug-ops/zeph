---
tags:
  - sdd
  - delta
  - prompt-caching
created: 2026-12-22
status: merged
related:
  - "[[088-prompt-cache-prefix-stability/spec]]"
---

# Delta: wire baseline after the Anthropic SDK migration (#7277)

## ADDED

- Section 6a, wire baseline after the SDK migration

## MODIFIED

| Item | Old | New |
|------|-----|-----|
| `replace` layout and its invariant | byte-identical to the pre-change baseline | identical to the SDK serialization of the same request |
| FR-006 | strict byte extension in `append` | unchanged |

## REMOVED

- Nothing
