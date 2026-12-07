# Current Roadmap Status

Last reviewed: 2026-07-03

This file is the human roadmap index. The machine-readable source of truth
remains the generated parity artifacts under `docs/parity/`.

## Current Baseline

| Signal | Current state | Evidence |
| --- | ---: | --- |
| Latest release baseline | `v0.21.3` | `docs/releases/v0.21.3.md` at the pre-fork revision `c002f8c4` |
| Upstream missing queue pending | `0` | `docs/parity/upstream-missing-queue.json` |
| Shared diff pending classification/review | `0 / 0` | `docs/parity/shared-diff-backlog.json` |
| Coverage critical gaps | `0` | `docs/parity/test-coverage-audit.json` |
| SOTA harness critical gaps | `0` | `docs/parity/sota-harness-matrix.json` |
| Released artifact smoke | scripted | `scripts/smoke-release-artifact.sh` |
| Public readiness summary | scripted | `cargo run --locked -q -p hermes-parity-tools -- generate-release-readiness-summary` |

The tracked parity backlog is closed at this baseline. That means the current
local governance artifacts have no pending tracked rows; it does not mean
future upstream commits cannot create new drift.

## Closed Workstreams

| Area | Status | Evidence |
| --- | --- | --- |
| WS2-WS8 parity workstreams | Closed | `docs/parity/workstream-status.json` |
| GPAR-01..04 scoped release proof | Closed | `docs/parity/gpar-01-04-proof.json` |
| Global parity governance tickets #19-#28 | Release-gated by local artifacts | `docs/parity/global-parity-proof.json` |
| ELITE-07..28 closure | Closed | `docs/parity/ELITE_07_20_CLOSURE_PROOF.md`, `docs/parity/ELITE_21_28_CLOSURE_PROOF.md` |
| ALPHA-001..061 | Closed by GitHub issue state and the pre-fork alpha plans | [Archived alpha plans](https://github.com/yungSNAT/reformed-agent/tree/c002f8c4efe475c89c9f14d3995d44e6a5df5b27/docs/alpha) |
| One-true-harness issue #702 | Closed and runtime-backed | `/harness`, `harness_cockpit`, dashboard OIDC, SOTA harness fixtures |

## Active Governance

| Area | Required state | Local gate |
| --- | --- | --- |
| Release readiness summary | PASS | `cargo run --locked -q -p hermes-parity-tools -- generate-release-readiness-summary --repo-root . --check` |
| Released binary smoke | PASS for current tag | `bash scripts/smoke-release-artifact.sh --version v0.21.3` |
| Upstream missing queue | `pending = 0` before release | `cargo run --locked -q -p hermes-parity-tools -- generate-upstream-patch-queue --max-commits 0` |
| Global parity proof | Pass release gate locally | `cargo run --locked -q -p hermes-parity-tools -- generate-global-parity-proof --check-release` |
| SOTA harness coverage | All domains covered | `cargo run --locked -q -p hermes-parity-tools -- generate-sota-harness-hardening --check` |
| Behavioral similarity diff | Outcome similarity `1.0`, no regressions or unverified cases | `cargo run --locked -q -p hermes-parity-tools -- generate-behavioral-similarity-diff --check` |
| Deep problem-solving diff | Ratio `1.0`, no regressions, gaps, or unverified cases | `cargo run --locked -q -p hermes-parity-tools -- generate-deep-problem-solving-diff --check` |
| Runtime placeholder discipline | Clean | `scripts/check-runtime-placeholders.sh` |
| Rust workspace health | Build/test locally | `cargo build --workspace`, `cargo test --workspace` |
| Cargo build surface | Track compile invalidation roots before crate splits | `cargo run --locked -q -p hermes-parity-tools -- audit-cargo-build-surface` |

## Current Implementation Direction

- Preserve Rust-only runtime surfaces. Upstream Python, Electron, and desktop
  rows are either ported into Rust behavior or explicitly superseded with
  evidence in `docs/parity/queue-overrides.json`.
- Prefer ContextLattice as the memory backbone for handoff evidence. The replay
  evidence index lives at `docs/parity/contextlattice-replay-evidence-index.json`.
- Keep harness growth bounded and reviewable with `docs/parity/harness-budget.json`.
- Use released-artifact smoke evidence, not local-source assumptions, before
  claiming installer or distribution behavior.
- Keep public issue/status truth synchronized with release artifacts. Issue
  #585 is resolved by the `v0.21.3` zero-backlog baseline and should be closed
  after this post-release confidence PR lands.
- Treat stale roadmap prose as non-authoritative when it conflicts with
  generated parity artifacts, release workflow evidence, or closed GitHub issue
  state.

## Next Work

The next implementation item should be created only when one of these becomes
nonzero or failing:

- release-readiness summary failure
- released-artifact smoke failure
- upstream queue pending row
- shared-diff pending classification/review row
- failed SOTA harness budget or missing Rust test ref
- failed Rust workspace check
