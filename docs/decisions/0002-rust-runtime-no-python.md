# 0002: Rust runtime, no Python at run time

## Decision

The agent runtime is Rust. It installs as Rust binaries and needs no Python or Node.js runtime ([README](../../README.md)). Behaviour is implemented in Rust crates; the compatibility policy's default rule is 'implement required behavior in Rust', and Python or TypeScript runtime file imports are not the parity mechanism ([`compatibility-policy.md`](../parity/compatibility-policy.md)).

Upstream's Python session stack is deliberately not vendored. The equivalent behaviour is Rust runtime behaviour, guarded by source-parity contracts and tests ([`docs/session-lifecycle.md`](../session-lifecycle.md), 'Divergence From Upstream Python Docs').

## What Python remains in the repository

Python files sit outside the installed runtime:

- `scripts/`: [`upstream_webhook_sync.py`](../../scripts/upstream_webhook_sync.py), the webhook listener and worker for upstream sync ([`docs/upstream-sync.md`](../upstream-sync.md)), and `publish_automation_summary.py`.
- `tests/`, `skills/`, `optional-skills/` and `plugins/`: Python carried from upstream. Upstream test-only surfaces are 'superseded' by default under the Rust-only guard ([compatibility policy](../parity/compatibility-policy.md)).
- Parity governance tests: they run under pytest, and `PARITY_PYTHON` names the interpreter ([README](../../README.md), 'Development').

Tools that call another program, such as FFmpeg or `npx`, still need it ([README](../../README.md)).

## Limits of this record

The repository records no reason for keeping each remaining Python file and no date for this decision. Where a Rust replacement is blocked, the compatibility policy allows a temporary bridge only with a stated reason and a follow-up migration issue.
