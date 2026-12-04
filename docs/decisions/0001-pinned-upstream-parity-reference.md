# 0001: Pinned upstream parity reference

## Decision

The parity gates compare the Rust port with one recorded upstream revision, not with whatever upstream `main` is today. The revision is the commit in [`docs/parity/upstream-reference.txt`](../parity/upstream-reference.txt). The README calls it the pinned revision.

## Why

The README lists it as a feature: a day's upstream commits cannot fail an unrelated change ([README](../../README.md), 'Pinned parity reference'). The compatibility policy states the same principle: both threshold profiles check what the Rust port does, never how far the upstream tree has moved ([`compatibility-policy.md`](../parity/compatibility-policy.md), 'Gates').

## How upstream is still tracked

- Drift is reported but never gated. The daily Parity Audit run reports the current gap against upstream `main` in its job summary ([README](../../README.md), 'Status').
- Moving the pin is deliberate work. Subsystems are refreshed one pull request at a time against the commit in the reference file, then the parity reports are regenerated against the same pin ([`docs/upstream-sync.md`](../upstream-sync.md)).
- A deliberate difference from upstream is declared in [`intentional-divergence.json`](../parity/intentional-divergence.json) ([compatibility policy](../parity/compatibility-policy.md)).
- The reports and how to regenerate them: [`docs/parity/README.md`](../parity/README.md).

## Consequences

Parity numbers are repeatable for a given commit. Upstream changes after the pin do not appear in the gated results until the pin is moved.
