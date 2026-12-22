---
aliases:
  - MCP OAuth Pre-registered Client and CIMD
tags:
  - sdd
  - spec
  - mcp
  - oauth
created: 2026-11-10
status: approved
related:
  - "[[constitution]]"
  - "[[MOC-specs]]"
  - "[[008-mcp/spec]]"
  - "[[038-vault/spec]]"
---

# Feature: MCP OAuth for servers without Dynamic Client Registration

> [!info] Metadata
> **Priority**: P3 (research, parity gap). **Issues**: #6348, #3693; closed #6064/#6069/#6074/#6089/#6118 (SSRF/timeout only)
> **Reference agents**: Goose v1.48.0 (pre-registered client), pi v1.0.0/v1.5.0 (CIMD), OpenCode v2.2.7

## 1. Overview

### Problem Statement
Zeph's MCP OAuth (`crates/zeph-mcp/src/client.rs`, `oauth.rs`) supports Dynamic Client Registration (DCR) only. `McpOAuthConfig` (`crates/zeph-config/src/channels.rs`) has no client_id, client_secret, or CIMD URL field, so servers that disable DCR (increasingly common in the MCP auth spec direction) cannot be used. Refresh-token rotation resilience is unverified.

### Goal
An MCP server without DCR can be authorized with a pre-registered client or a CIMD client identifier, with secrets held only in the age vault.

### Out of Scope

Hosting a CIMD document for the user, non-OAuth auth schemes, new token storage backends, changes to existing SSRF/timeout guards.

## 2. User Stories

- **US-001**: AS A user of a DCR-less server I WANT to configure the provider-issued client_id (and optional secret) SO THAT I can authorize without registration.
- **US-002**: AS A user I WANT to set an HTTPS client metadata URL as my client identity SO THAT CIMD-capable servers accept Zeph without prior registration.
- **US-003**: AS A user I WANT tokens to survive refresh-token rotation SO THAT I am not forced to re-authorize.

## 3. Functional Requirements

| ID | Requirement | Priority |
|----|------------|----------|
| FR-001 | WHEN a client_id is configured THE SYSTEM SHALL skip DCR and use the configured identity | must |
| FR-002 | WHEN a client_secret is needed THE SYSTEM SHALL resolve it only from the age vault via a named key reference | must |
| FR-003 | WHEN a CIMD URL is configured THE SYSTEM SHALL use it as client_id only if the server advertises CIMD support, else return a typed error | must |
| FR-004 | WHEN no identity is configured THE SYSTEM SHALL keep current DCR behavior unchanged | must |
| FR-005 | WHEN DCR is unavailable and no identity is configured THE SYSTEM SHALL fail with a message naming the missing config fields | must |
| FR-006 | WHEN a refresh returns a rotated refresh token THE SYSTEM SHALL persist it atomically before discarding the old one | must |
| FR-007 | THE SYSTEM SHALL expose the new fields in config, the `--init` wizard, and a `--migrate-config` step (no-op for existing configs) | must |
| FR-008 | THE SYSTEM SHALL add a playbook under `.local/testing/playbooks/` and a coverage-status row | must |
| FR-009 | WHEN a pre-registered client has a `client_secret_key` THE SYSTEM SHALL require `issuer` (parse error otherwise) and SHALL send the secret only to endpoints read from that issuer | must |
| FR-010 | WHEN the authorization callback is received THE SYSTEM SHALL check its `iss` parameter against the authorization server (RFC 9207) | must |

## 4. Non-Functional Requirements

| ID | Category | Requirement |
|----|----------|-------------|
| NFR-001 | Security | Secrets never in config plaintext, env, logs, or `Debug` output; CIMD URL must be HTTPS and pass existing SSRF guards |
| NFR-002 | Type safety | Client identity is a sum type (dynamic / pre-registered / CIMD); both id and CIMD set is unrepresentable or a config error |
| NFR-003 | Responsiveness | Auth flow never blocks the agent loop or TUI; visible status spinner; spans via `tracing` |

## 5. Acceptance Criteria

- [x] Mock authorization server without DCR completes the flow with a pre-registered client (public and confidential)
- [x] CIMD succeeds against a mock advertising support and errors against one that does not
- [x] Two consecutive refreshes with rotated tokens succeed; a failed token write keeps the old token
- [x] Missing vault key yields a typed error, never a DCR fallback
- [ ] Existing DCR tests unchanged; config round-trips; migration idempotent; full CI gate green

> [!note] Verification
> Flow, CIMD and rotation criteria are covered by wiremock and unit tests only (a loopback mock server is rejected live); the missing-key error was also checked live. The last criterion stays open: a repeated `--migrate-config` run appends commented lines again (values stay stable, pre-existing).

## 6. Design Decisions

- Identity is a sum type, `McpOAuthClient { Dynamic, PreRegistered { client_id, auth: PreRegisteredAuth }, MetadataDocument { url: ClientMetadataUrl } }` with `PreRegisteredAuth { Public { issuer: Option<OAuthIssuer> }, Confidential { client_secret_key, issuer: OAuthIssuer } }` (the TOML keys stay flat), default `Dynamic`, under `[mcp.servers.oauth.client]`; "both set" cannot be written. `ClientMetadataUrl` is HTTPS with a non-root path; values are validated while parsing
- The secret is a vault key name, never a value. A missing key means the server is not connected, with an ERROR naming the key; other servers start; never a DCR fallback
- CIMD support and DCR availability are read from the resolved authorization server metadata (`client_id_metadata_document_supported`, `registration_endpoint`, rmcp 3.11.0). The no-DCR error names `client_id`, `client_secret_key` and `url`
- Cached tokens: a confidential client is configured with its secret after `initialize_from_store()`; tokens issued to a different client id are ignored
- The refresh-guard and rejected-token hooks are forwarded by the credential store wrapper; a failed disk write restores the previous in-memory entry
- `Debug`/`Serialize` of the transport redact the secret; the identity field is not settable over ACP `mcp/add`
- Issuer pinning: rmcp 3.11.0 skips its own issuer check for some advertised authorization server URLs, so comparing the discovered `issuer` string is not enough. With a pinned issuer the MCP server's metadata must name it, and the endpoints are then fetched again from the issuer itself, on the cached-token and interactive paths, before the secret is configured. Comparison is byte for byte. `issuer` is optional for a public client and enforced when set
- `OAuthIssuer` is an `https` URL (`http` only for a loopback host) without user info, query, fragment or whitespace. A secret is sent only over TLS, or over loopback `http` for a `trusted` server
- A mismatch is the typed error `McpError::OAuthIssuerMismatch`; no fallback
- Known limit: the interactive flow rejects private or loopback authorization server endpoints even for `trusted` servers (pre-existing SSRF guard)
- Integration: config, `--init` prompt (including `issuer`), advisory `--migrate-config` step

## 7. See Also
- [[constitution]], [[MOC-specs]], [[008-mcp/spec]], [[039-background-task-supervisor/spec]]
