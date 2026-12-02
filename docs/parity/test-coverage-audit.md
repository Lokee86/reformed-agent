# Test Coverage Audit

## Gate

- Audit gate: **PASS**
- Critical gaps: `0`
- Advisory gaps: `9`

## Summary

| Metric | Value |
| --- | ---: |
| `tracked_behavior_rows` | 505 |
| `covered_behavior_rows` | 33 |
| `tracked_behavior_coverage_ratio` | 0.0653 |
| `coverage_manifest_entries` | 495 |
| `coverage_manifest_entries_with_valid_rust_tests` | 23 |
| `coverage_manifest_deferred_entries` | 140 |
| `coverage_manifest_not_rechecked_entries` | 332 |
| `missing_rust_test_refs` | 0 |
| `queue_pending` | 0 |
| `queue_total` | 1 |
| `test_intents_total` | 10 |
| `test_intents_mapped` | 10 |

## Coverage Manifests

| Manifest | Entries | Valid Rust-test entries | Deferred, not covered | Not rechecked at the pin | Referenced Rust tests | Missing refs |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `docs/parity/python-test-suite-coverage.json` | 170 | 0 | 44 | 126 | 95 | 0 |
| `docs/parity/hermes-cli-test-coverage.json` | 146 | 1 | 35 | 110 | 98 | 0 |
| `docs/parity/ui-tui-source-coverage.json` | 179 | 22 | 61 | 96 | 68 | 0 |

## Test Intent Domains

| Intent | Classification |
| --- | --- |
| `gateway-platform-behavior` | `direct_rust_test` |
| `tool-runtime-behavior` | `direct_rust_test` |
| `cli-command-surface` | `direct_rust_test` |
| `agent-loop-and-runtime` | `direct_rust_test` |
| `acp-protocol-and-transport` | `direct_rust_test` |
| `skills-management-contract` | `direct_rust_test` |
| `cron-and-scheduler-runtime` | `direct_rust_test` |
| `memory-plugin-integration` | `direct_rust_test` |
| `environment-lifecycle-contract` | `direct_rust_test` |
| `tool-call-parser-contract` | `direct_rust_test` |

## Critical Gaps

- none

## Advisory Gaps

- `coverage_manifest_deferred`: docs/parity/python-test-suite-coverage.json has rows deferred without Rust test coverage
- `coverage_manifest_not_rechecked`: docs/parity/python-test-suite-coverage.json has rows whose upstream file changed after their Rust tests were cited, so they do not count as covered
- `coverage_manifest_deferred`: docs/parity/hermes-cli-test-coverage.json has rows deferred without Rust test coverage
- `coverage_manifest_not_rechecked`: docs/parity/hermes-cli-test-coverage.json has rows whose upstream file changed after their Rust tests were cited, so they do not count as covered
- `coverage_manifest_deferred`: docs/parity/ui-tui-source-coverage.json has rows deferred without Rust test coverage
- `coverage_manifest_not_rechecked`: docs/parity/ui-tui-source-coverage.json has rows whose upstream file changed after their Rust tests were cited, so they do not count as covered
- `nonzero_tree_drift`: max_commits_behind remains nonzero in parity matrix
- `nonzero_tree_drift`: max_upstream_patch_missing remains nonzero in parity matrix
- `nonzero_tree_drift`: max_files_only_upstream remains nonzero in parity matrix

## Completed Sigma Harness Moves

- **Coverage trend ledger**: `docs/parity/harness-trend-ledger.json`, `docs/parity/harness-trend-ledger.md`
- **ContextLattice replay evidence index**: `docs/parity/contextlattice-replay-evidence-index.json`, `docs/parity/contextlattice-replay-evidence-index.md`
- **Cross-version harness budget**: `docs/parity/harness-budget.json`, `docs/parity/harness-budget.md`

## Next Sigma Harness Moves

- none
