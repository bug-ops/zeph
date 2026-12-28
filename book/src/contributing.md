# Contributing

Thank you for considering contributing to Zeph.

## Getting Started

1. Fork the repository
2. Clone your fork and create a branch from `main`
3. Install Rust 1.100+ (Edition 2024 required, resolver 3)
4. Install [sccache](https://github.com/mozilla/sccache) for build caching (optional but recommended)
5. Run `cargo build` to verify the setup
6. Install [cargo-nextest](https://nexte.st/) for running tests

## Development

### Build

```bash
cargo build
```

### Test

```bash
# Run unit tests only (exclude integration tests)
cargo nextest run --workspace --lib --bins

# Run all tests including container-backed ones (requires Docker)
cargo nextest run --config-file .github/nextest.toml --workspace --profile ci --run-ignored all --features full
```

**Nextest profiles** (`.github/nextest.toml`, selected with `--config-file`):
- `default`: local runs
- `ci`: runs all test binaries with more test threads and retries for integration tests
- `ci-partition`: used by the sharded CI test jobs

### Integration Tests

Integration tests use [testcontainers-rs](https://github.com/testcontainers/testcontainers-rs) to automatically spin up Docker containers for external services (Qdrant, etc.).

**Prerequisites:** Docker must be running on your machine.

```bash
# Run only integration tests (container-backed ones are #[ignore]d)
cargo nextest run --workspace --test '*integration*' --run-ignored all

# Run unit tests only (skip integration tests)
cargo nextest run --workspace --lib --bins

# Run all tests
cargo nextest run --workspace
```

Integration test files are located in each crate's `tests/` directory and follow the `*_integration.rs` naming convention.

### Lint

```bash
cargo +nightly fmt --check
cargo clippy --all-targets
```

CI also lints `--features full` (the required `lint-clippy-full` job) and builds on the MSRV, Rust 1.100. Run `cargo clippy --profile ci --workspace --all-targets --features full -- -D warnings` before pushing changes that touch feature-gated code.

### Pinned tools and CI

`mise.toml` pins the Rust toolchain and CI tools. After `mise trust` and `mise install`, the `mise run` tasks `fmt`, `clippy`, `test-unit`, `rustdoc`, `deny`, `ast-lint` and `hygiene` reproduce the CI checks.

[CONTRIBUTING.md](https://github.com/bug-ops/zeph/blob/main/CONTRIBUTING.md) describes the CI gates, the `ci:full`, `automerge` and `review:ai` labels, the structural lint rules and the scheduled workflows.

### Benchmarks

```bash
cargo bench -p zeph-memory --bench token_estimation
cargo bench -p zeph-skills --bench matcher
cargo bench -p zeph-core --bench context_building
```

### Coverage

```bash
cargo llvm-cov --all-features --workspace
```

## Workspace Structure

| Crate | Purpose |
|-------|---------|
| `zeph-common` | Shared primitives: `Secret`, `VaultError`, common types |
| `zeph-config` | Pure-data configuration types, TOML loader, env overrides, migration |
| `zeph-vault` | `VaultProvider` trait + env and age-encrypted backends |
| `zeph-db` | Database abstraction (SQLite + PostgreSQL) |
| `zeph-llm` | `LlmProvider` trait, Ollama + Claude + OpenAI + Gemini + Candle backends |
| `zeph-memory` | SQLite + Qdrant memory, semantic search, document loaders |
| `zeph-tools` | `ToolExecutor` trait, shell sandbox, file ops, web scraper |
| `zeph-skills` | SKILL.md parser, registry, embedding matcher, hot-reload |
| `zeph-index` | AST-based code indexing, semantic retrieval, repo map (always-on) |
| `zeph-sanitizer` | Content sanitization, PII filter, exfiltration guard |
| `zeph-experiments` | Autonomous experiment engine, LLM-as-judge evaluation |
| `zeph-subagent` | Sub-agent lifecycle, grants, transcripts, hooks |
| `zeph-orchestration` | DAG-based task orchestration, planner, router, aggregator |
| `zeph-core` | Agent loop, `AppBuilder` bootstrap, context builder, metrics |
| `zeph-channels` | Telegram, Discord, Slack adapters |
| `zeph-mcp` | MCP client via rmcp, multi-server lifecycle (optional) |
| `zeph-acp` | ACP server for IDE integration (optional) |
| `zeph-a2a` | A2A protocol client + server (optional) |
| `zeph-gateway` | HTTP webhook gateway (optional) |
| `zeph-scheduler` | Cron task scheduler with SQLite persistence (optional) |
| `zeph-tui` | ratatui TUI dashboard with real-time metrics (optional) |

## Spec-Driven Development

Zeph follows a spec-driven development process. **Code changes come after spec changes, not before.**

### Before writing any code

1. Read the relevant specification in `specs/` — every subsystem has a corresponding `spec.md`.
   Start with `specs/constitution.md` for project-wide invariants.
2. If your change affects an existing subsystem, open the matching spec and review the
   `## Key Invariants` and `NEVER` sections. These are hard constraints.
3. **Propose the spec change first.** Open a GitHub issue or discussion describing:
   - What you want to change and why
   - Which spec sections are affected
   - Whether any invariants need to be updated or explicitly overridden
4. Once the spec change is agreed upon, update the spec file and open a PR that includes
   both the spec update and the implementation together.
5. If no spec exists for the area you are changing, create one in `specs/<area>/spec.md`
   before writing code. Use the existing specs as a template.

This process ensures that architectural decisions are made deliberately and documented before
they become code — not reverse-engineered from a diff after the fact.

## Development Sub-Agents

The repository ships Rust development sub-agents in `.zeph/agents/` (architect, developer, testing, performance, security, reviewer, CI/CD, debugger, critic). They pass results to each other through handoff files, defined by the `rust-agent-handoff` skill (`.zeph/skills/rust-agent-handoff/SKILL.md`, protocol v2).

- Each agent writes one Markdown file, `.local/handoff/{TS}-{suffix}.md`, with flat YAML frontmatter, and starts its final message with the same frontmatter.
- Per-role `## Output` sections live in the agent's own definition under `.zeph/agents/`, not in the skill.
- Protocol v2 replaces the nested `.yaml` handoff files of v1.

## Pull Requests

1. Create a feature branch: `feat/<scope>/<description>` or `fix/<scope>/<description>`
2. Keep changes focused — one logical change per PR
3. Add tests for new functionality
4. Ensure all checks pass: `cargo +nightly fmt`, `cargo clippy`, `cargo nextest run --lib --bins`
5. Write a clear PR description following the template
6. If the PR touches a specced subsystem, reference the relevant `specs/` file and confirm
   that the implementation is compliant with the current spec

## Commit Messages

- Use imperative mood: "Add feature" not "Added feature"
- Keep the first line under 72 characters
- Reference related issues when applicable

## Code Style

- Follow workspace clippy lints (pedantic enabled)
- Suppress a lint with `#[expect(lint, reason = "...")]`, never a bare `#[allow]`: `clippy::allow_attributes` and `clippy::allow_attributes_without_reason` are enabled workspace-wide, so a suppression needs a one-line reason and a stale one fails the build
- Production code must not use `unwrap`, `expect` or panicking indexing: `clippy::unwrap_used`, `expect_used` and `indexing_slicing` are enabled workspace-wide and CI denies warnings. Test code is exempt (`clippy.toml`)
- Model money with `zeph_common::money::Cents` (amounts) and `CentsPer1k` (per-1000-token rates) instead of raw `f64`; the daily spend cap is a `zeph_core::cost::DailyBudget` (`Unlimited` or `Limited(Cents)`)
- Strip Markdown code fences from LLM output with `zeph_common::llm_response::strip_code_fence`; do not add a local copy
- Use `cargo +nightly fmt` for formatting
- Avoid unnecessary comments — code should be self-explanatory
- Comments are only for cognitively complex blocks

## License

By contributing, you agree that your contributions will be licensed under the [MIT](https://github.com/bug-ops/zeph/blob/main/LICENSE) OR [Apache-2.0](https://github.com/bug-ops/zeph/blob/main/LICENSE-APACHE) license.
