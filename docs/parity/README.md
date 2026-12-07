# Parity Artifacts

This directory stores generated parity reports against the upstream target
(`upstream/main`).

## Regenerate

From repository root:

```bash
cargo run --locked -q -p hermes-parity-tools -- generate-parity-matrix
cargo run --locked -q -p hermes-parity-tools -- generate-workstream-status
cargo run --locked -q -p hermes-parity-tools -- generate-shared-diff-backlog
cargo run --locked -q -p hermes-parity-tools -- generate-test-intent-mapping
cargo run --locked -q -p hermes-parity-tools -- generate-test-coverage-audit
cargo run --locked -q -p hermes-parity-tools -- generate-test-coverage-audit --check
cargo run --locked -q -p hermes-parity-tools -- generate-adapter-matrix
cargo run --locked -q -p hermes-parity-tools -- validate-intentional-divergence --check --allow-warnings
cargo run --locked -q -p hermes-parity-tools -- generate-upstream-patch-queue --max-commits 0
cargo run --locked -q -p hermes-parity-tools -- generate-behavioral-similarity-diff --check
cargo run --locked -q -p hermes-parity-tools -- generate-deep-problem-solving-diff --check
cargo run --locked -q -p hermes-parity-tools -- generate-global-parity-proof --check-ci
cargo run --locked -q -p hermes-parity-tools -- generate-gpar-01-04-proof
cargo run --locked -q -p hermes-parity-tools -- generate-gpar-01-04-proof --check
cargo run --locked -q -p hermes-parity-tools -- generate-sota-harness-hardening --check
cargo run --locked -q -p hermes-parity-tools -- generate-parity-dashboard
cargo run --locked -q -p hermes-parity-tools -- run-upstream-surface-coverage-gate --upstream-ref upstream/main
```

By default this command fetches upstream directly from GitHub
(`git fetch upstream --prune`) before computing metrics.

The upstream patch queue lists the commits that are not ancestors of the one
named in `docs/parity/upstream-cursor.json` (`--cursor ""` disables it). An
upstream commit cited on its own line as `upstream <full sha>` in a local
commit message counts as `ported`. `--advance-cursor` moves the cursor over
the leading commits that need no review; a row's `needs_review` flag marks
those that do.

The coverage audit and GPAR proof write JSON and Markdown by default. Run either
with `--check` to evaluate its gate without writing reports.

## Outputs

- `parity-matrix.json`: machine-readable summary, commit mapping, workstream routing
- `parity-matrix.md`: human-readable report for planning/review
- `workstream-status.json`: WS2-WS8 completion status with auditable metrics
- `workstream-status.md`: human-readable WS2-WS8 status report
- `test-intent-mapping.json`: upstream test-intent domain coverage mapped to Rust evidence
- `test-intent-mapping.md`: human-readable intent mapping table
- `test-coverage-audit.json`: upstream behavior/test-intent coverage audit with Rust test-reference validation
- `test-coverage-audit.md`: human-readable coverage audit, advisory gaps, and next harness moves
- `sota-harness-matrix.json`: release-gated matrix for workflow replay, protocol differential contracts, and fault injection
- `sota-harness-matrix.md`: human-readable SOTA harness domain summary
- `behavioral-similarity-cases.json`: upstream-vs-Ultra outcome comparison case manifest
- `behavioral-similarity-diff.json`: release-gated behavioral similarity and superiority proof
- `behavioral-similarity-diff.md`: human-readable behavior diff summary
- `deep-problem-solving-cases.json`: upstream-vs-Ultra deep problem-solving behavior case manifest
- `deep-problem-solving-diff.json`: release-gated deep problem-solving parity and superiority proof
- `deep-problem-solving-diff.md`: human-readable deep problem-solving behavior summary
- `harness-trend-ledger.json` / `harness-trend-ledger.md`: coverage and SOTA harness trend ledger
- `contextlattice-replay-evidence-index.json` / `contextlattice-replay-evidence-index.md`: ContextLattice replay evidence index for SOTA harness proofs
- `harness-budget.json` / `harness-budget.md`: cross-version review budgets for queue, coverage, and harness growth
- `adapter-feature-matrix.json`: platform adapter + memory plugin matrix
- `adapter-feature-matrix.md`: human-readable adapter matrix
- `divergence-validation.json`: ownership/review freshness and coverage checks for intentional divergences
- `global-parity-thresholds.json`: machine-readable CI/release parity thresholds
  - `ci_thresholds`: CI profile, functional regressions only, checked by the daily Parity Audit
  - `release_thresholds`: release gate, every CI profile check at the same or a stricter limit plus every tracked row shown matching and GPAR-01 to GPAR-11 complete
  - `drift_alert_thresholds`: upstream tree drift, reported and never gated (see [compatibility-policy.md](compatibility-policy.md#gates))
- `global-parity-proof.json`: consolidated parity proof with gate results for tickets #19-#28
- `global-parity-proof.md`: human-readable parity proof summary
- `gpar-01-04-proof.json`: scoped proof for GPAR-01..04 queue closure parity release
- `gpar-01-04-proof.md`: human-readable scoped proof for GPAR-01..04
- `PARITY_DASHBOARD.md`: operator-facing dashboard synthesized from parity JSON artifacts
- `shared-different-classification.json`: functional-vs-policy classification for shared-different files
- `upstream-missing-queue.md` / `upstream-missing-queue.json`: auditable upstream missing commit queue
- `intentional-divergence.json`: tracked, approved ultra-only deltas used by the report
- `.sync-reports/upstream-surface-coverage-gate-*.json`: required-surface coverage proof for upstream files under `skills`, `optional-skills`, `plugins`, `tests`, `website`, `ui-tui`, `docs`; reports raw missing files, approved intentional-divergence coverage, and unclassified actionable misses

## What The Matrix Includes

- Tree-level path classification that works even when branch histories diverge:
  - files only in upstream
  - files only in local
  - shared files with different content
  - shared files with identical content
- Patch-equivalent commit mapping via `git cherry`:
  - upstream commits missing vs represented
  - local unique commits
- Workstream routing to parity tickets:
  - WS2-WS8 issue mapping, risk level, and effort size.
