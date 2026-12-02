# Parity Dashboard

_Generated from source artifacts: `2026-12-01T20:57:39.247310+00:00`_

## Snapshot

- Upstream target: `upstream/parity-reference` @ `a428f5344f777ccafe389c79d5b09384abef1437`
- Workstream snapshot generated: `2026-12-02T06:06:00+11:00`
- Parity matrix generated: `2026-12-01T20:57:15.591490+00:00`
- Queue snapshot generated: `2026-12-01T20:57:38.752547+00:00`
- Proof snapshot generated: `2026-12-01T20:57:39.247310+00:00`

## Gate Status

- Release gate: **FAIL**
- CI functional gate: **PASS**
- Test coverage audit: **PASS**
- SOTA harness matrix: **PASS**
- Behavioral similarity diff: **PASS**
- Deep problem-solving diff: **PASS**
- Release gate failures: min_test_coverage_tracked_behavior_ratio (actual=0.0653, limit=1.0); max_shared_diff_deferred_rows (actual=22.0, limit=0); max_test_coverage_not_rechecked_rows (actual=332.0, limit=0)
- CI gate failures: none
- CI gate warnings: none

## Test Coverage Audit

| Metric | Value |
| --- | ---: |
| Tracked behavior rows | 505 |
| Covered behavior rows | 33 |
| Tracked behavior coverage ratio | 0.0653 |
| Missing Rust test refs | 0 |
| Critical gaps | 0 |

## SOTA Harness Matrix

| Metric | Value |
| --- | ---: |
| Domains total | 3 |
| Domains passing | 3 |
| Domain coverage ratio | 1.0000 |
| Direct Rust tests | 12 |
| Critical gaps | 0 |
| Missing Rust test refs | 0 |

## Behavioral Similarity Diff

| Metric | Value |
| --- | ---: |
| Total cases | 13 |
| Equal or better cases | 13 |
| Superior cases | 8 |
| Similarity ratio | 1.0000 |
| Regressions | 0 |
| Gaps | 0 |
| Unverified cases | 0 |
| Missing Rust test refs | 0 |

## Deep Problem-Solving Diff

| Metric | Value |
| --- | ---: |
| Total cases | 10 |
| Equal or better cases | 10 |
| Superior cases | 10 |
| Deep problem-solving ratio | 1.0000 |
| Regressions | 0 |
| Gaps | 0 |
| Unverified cases | 0 |
| Missing Rust test refs | 0 |

## Queue Summary

| Metric | Value |
| --- | ---: |
| Total commits in queue | 1 |
| Pending | 0 |
| Ported | 0 |
| Superseded | 1 |

## Tree/Patch Drift

| Metric | Value |
| --- | ---: |
| commits_behind | 1 |
| commits_ahead | 2174 |
| upstream_patch_missing | 1 |
| upstream_patch_represented | 0 |
| local_patch_unique | 1905 |
| files_only_upstream | 26165 |
| files_only_local | 2358 |
| files_shared_identical | 547 |
| files_shared_different | 1154 |

## Workstream States

| State | Count |
| --- | ---: |
| complete | 2 |
| in_progress | 5 |

## Workstream Detail

| WS | Title | State |
| --- | --- | --- |
| WS2 | Core runtime parity | in_progress |
| WS3 | Tools/adapters parity | in_progress |
| WS4 | Skills parity | in_progress |
| WS5 | UX parity | in_progress |
| WS6 | Tests and CI parity | in_progress |
| WS7 | Security/secrets/store/webhook parity | complete |
| WS8 | Compatibility and divergence policy | complete |

## Source Artifacts

- `docs/parity/parity-matrix.json`
- `docs/parity/workstream-status.json`
- `docs/parity/upstream-missing-queue.json`
- `docs/parity/global-parity-proof.json`
- `docs/parity/test-coverage-audit.json`
- `docs/parity/sota-harness-matrix.json`
- `docs/parity/behavioral-similarity-diff.json`
- `docs/parity/deep-problem-solving-diff.json`

