# Contributing to Zeph

Thank you for considering contributing to Zeph. By participating, you are expected to uphold our [Code of Conduct](CODE_OF_CONDUCT.md).

## Getting Started

1. Fork the repository
2. Clone your fork and create a branch from `main`
3. Install Rust 1.100+ (Edition 2024 included)
4. Run `cargo build` to verify the setup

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

### Pinned tools with mise

`mise.toml` pins the Rust toolchain, the dated nightly used for `rustfmt`, and the CI tools (nextest, cargo-deny, cargo-hack, cargo-llvm-cov, mdBook, lychee, ast-grep). Install them once and run the same checks as CI:

```bash
mise install
mise run fmt         # cargo +$NIGHTLY fmt --check (fmt-fix rewrites files)
mise run clippy      # CI feature set; clippy-full uses --features full
mise run test-unit   # unit and binary tests
mise run rustdoc     # rustdoc gate
mise run deny        # cargo-deny advisories, licenses, bans
mise run ast-lint    # structural rules in .github/ast-grep
mise run hygiene     # repo-hygiene guards
```

The first time you use mise in a cloned repository, run `mise trust` once; otherwise the tool shims fail with "config not trusted".

`mise run docs` builds the mdBook. The `repo-hygiene` CI job fails when the toolchain pins in the workflows drift from `mise.toml`.

### Other CI checks

The `repo-hygiene` job runs on every PR and fails on:

- an added or modified file that looks like a runtime artifact or key file (`audit.jsonl`, `key.txt`, `*.db`, `*.sqlite`, `*.pem` and similar) or is larger than 1 MiB, unless `.github/blob-allowlist.txt` lists it
- an unused entry in the root `[workspace.dependencies]`
- a toolchain pin in a workflow that differs from `mise.toml`
- a failing self-test of `ci_impact.py` or `scripts/fit_feedback_calibration.py` (`python3 -I -m unittest discover -s scripts/tests`)

`mise run hygiene` runs the dependency check and the self-tests of the hygiene script and `ci_impact.py`. To check the files of your last commit, run `bash .github/scripts/check_repo_hygiene.sh`.

These workflows do not gate pull requests:

| Workflow | Runs | Purpose |
|----------|------|---------|
| `ci-non-linux.yml` | manually | Clippy with `--features full` and tests on macOS and Windows; run it for platform-specific changes |
| `fuzz.yml` | weekly, manually | Fuzzes the parsers and protocol decoders, see [`fuzz/README.md`](fuzz/README.md) |
| `claude-model-drift.yml` | weekly, manually | Fails when the Anthropic API lists a model without a `ClaudeModel` entry or price |
| `stable-clippy.yml` | weekly, manually | Early warning for lints from a newer stable toolchain |
| `security.yml` | weekly | `cargo deny` for the workspace and `fuzz/` |
| `renovate.yml` | weekly, manually, on config changes | Dependency update PRs; a `0.x` minor bump is not automerged |
| `issue-dedup.yml` | on new issues | Comments with likely duplicates; never closes or labels |

### Pull request labels

| Label | Effect |
|-------|--------|
| `ci:full` | Runs the full feature-combination checks (MSRV, bundle check, feature matrix), which otherwise run only for manifest, workflow or `cfg` changes |
| `automerge` | Runs the full test suite and the feature-combination checks like `ci:full`, merges `main` into the branch when it is behind, and enables squash auto-merge, which completes once `CI Status` is green. A merge conflict fails the label job visibly. Removing the label disables auto-merge |
| `review:ai` | Requests an advisory AI review of the diff against `specs/`; same-repository PRs only, never blocking. Remove and re-add the label to review a newer push |

Applying `ci:full` or `automerge` re-runs the latest CI run for the PR; only collaborators with write access trigger the re-run.

The label workflows (`labeler` and `ci-label-rerun`) run on `pull_request`, so GitHub skips them in two cases. A PR with merge conflicts gets no automatic labels, and `ci:full` and `automerge` do nothing on it: resolve the conflict, then remove and re-apply the label. A PR from a fork gets no labels either, and its labels are never acted on.

#### Automerge setup and cost

- The `automerge` label needs the repository secret `AUTOMERGE_TOKEN`: a fine-grained personal access token limited to this repository with read and write access to Contents, Pull requests and Workflows. Without it the label job fails with a setup message; it never falls back to `GITHUB_TOKEN`, because merges made with that token do not start CI.
- Every push to `main` updates the branch of each open, non-draft PR that has `automerge` and auto-merge enabled (`automerge-sync` workflow). The label also forces the full suite, so N labelled PRs cost N full CI runs per merge to `main`. Apply the label only to PRs that are ready to merge.

#### Impact-scoped unit tests

On pull requests, the unit-test shards run only the tests of crates affected by the diff (a nextest filterset computed by `.github/scripts/ci_impact.py`). Pushes to `main`, the `ci:full` and `automerge` labels, manifest changes and changes to global paths run every test.

The number of unit-test shards scales with the impact set: `ci_impact.py` prints `impact-shards` (between 1 and 12, proportional to the share of selected tests), and full runs use all 12.

A test that reads files outside its own crate must be registered in `EXTRA_OWNERS` or `CROSS_READERS` in `ci_impact.py`; otherwise `python3 .github/scripts/ci_impact.py --self-test` fails.

#### Structural lint rules

`mise run ast-lint` runs the ast-grep rules in `.github/ast-grep`. The `trusted-history-reader` rule replaces the former `check_integrity_audit.sh` script: a new reader of persisted session history must be audited, then its file added to the rule's `ignores` with a one-line verdict comment. The `money-raw-f64` rule rejects raw `f64` fields for money amounts, and `env-var-secret` rejects reading secrets from environment variables, including through a local variable, raw string literals, `::std::env::var`, bare `var`/`var_os` imported from `std::env`, `env!`/`option_env!`, and literals nested in call arguments such as `String::from`. Edits under `.github/ast-grep/` or to `mise.toml` also run the `lint-ast` job.

### Coverage

```bash
cargo llvm-cov --all-features --workspace
```

## Workspace Structure

| Crate | Purpose |
|-------|---------|
| `zeph-core` | Agent loop, config, channel trait |
| `zeph-llm` | LlmProvider trait, Ollama + Claude backends |
| `zeph-skills` | SKILL.md parser, registry, prompt formatter |
| `zeph-memory` | SQLite conversation persistence, Qdrant vector search |
| `zeph-channels` | Telegram adapter |

## Contributor License Agreement (CLA)

All external contributors must sign the [CLA](.github/CLA.md) before their pull request can be merged. The CLA bot will automatically comment on your PR with instructions. Signatures are stored in the protected `cla-signatures` branch.

## Development Sub-Agents

The repository ships Rust development sub-agents in `.zeph/agents/` (architect, developer, testing, performance, security, reviewer, CI/CD, debugger, critic). They pass results to each other through handoff files, defined by the `rust-agent-handoff` skill (`.zeph/skills/rust-agent-handoff/SKILL.md`, protocol v2).

- Each agent writes one Markdown file, `.local/handoff/{TS}-{suffix}.md`, with flat YAML frontmatter, and starts its final message with the same frontmatter.
- Per-role `## Output` sections live in the agent's own definition under `.zeph/agents/`, not in the skill.
- Protocol v2 replaces the nested `.yaml` handoff files of v1.

## Pull Requests

1. Create a feature branch: `feat/<scope>/<description>` or `fix/<scope>/<description>`
2. Keep changes focused -- one logical change per PR
3. Add tests for new functionality
4. Ensure all checks pass: `cargo +nightly fmt`, `cargo clippy`, `cargo nextest run --lib --bins`
5. Write a clear PR description following the template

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
- Avoid unnecessary comments -- code should be self-explanatory
- Comments are only for cognitively complex blocks

## License

By contributing, you agree that your contributions will be licensed under the [MIT](LICENSE) OR [Apache-2.0](LICENSE-APACHE) license, and you accept the terms of the [CLA](.github/CLA.md).
