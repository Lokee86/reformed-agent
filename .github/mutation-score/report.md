# Mutation score (cron notifications)

Measured locally on 2026-12-13 UTC at [9048e9e980f095d865e7640248d759d127cbba74](https://github.com/yungSNAT/reformed-agent/commit/9048e9e980f095d865e7640248d759d127cbba74) · [crates/hermes-cron/src/silent.rs](https://github.com/yungSNAT/reformed-agent/blob/9048e9e980f095d865e7640248d759d127cbba74/crates/hermes-cron/src/silent.rs).

**100.0%** from 4 caught, 0 missed and 0 timed out. Excluded for compilation errors in the mutated source · 0.

Selected tests passed in both the clean run and the baseline · 2.

| Mutation | Outcome |
| --- | --- |
| `crates/hermes-cron/src/silent.rs:21:5: replace has_silent_control_marker -> bool with true` | CaughtMutant |
| `crates/hermes-cron/src/silent.rs:21:5: replace has_silent_control_marker -> bool with false` | CaughtMutant |
| `crates/hermes-cron/src/silent.rs:26:49: replace == with != in has_silent_control_marker` | CaughtMutant |
| `crates/hermes-cron/src/silent.rs:27:35: replace == with != in has_silent_control_marker` | CaughtMutant |

Rust mutation score v1 uses 100 × caught / (caught + missed + timed out), rounded down to one decimal place. No viable mutants gives N/A. Only the named production file is in scope. No extra exclusions.

## Reproduce the measurement

Use a disposable checkout of the measured commit on Linux x86-64 with Rust 1.99.1 and cargo-mutants 27.1.0. The run used default features and offline dependencies.

~~~sh
export CARGO_PROFILE_TEST_DEBUG=0 CARGO_TERM_COLOR=never RUST_TEST_THREADS=1
cargo test --locked -p hermes-cron --lib silent::tests::
cargo mutants --no-config --no-shuffle --package hermes-cron --file crates/hermes-cron/src/silent.rs --cargo-arg=--locked --cargo-arg=--lib --cargo-test-arg=silent::tests:: --jobs 1 --timeout 90
~~~

## Updates

This is the last verified result for the scope above. To refresh it, run the manual mutation workflow on the default branch, check the evidence and submit the report and badge together for review. A failed run leaves the last verified result in place.
