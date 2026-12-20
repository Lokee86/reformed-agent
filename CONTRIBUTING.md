# Contributing to Reformed Agent

Reformed Agent continues Shea Winkler’s Rust port of `NousResearch/hermes-agent`. Port upstream behaviour intentionally, document fork-specific extensions and avoid placeholder runtime paths.

Questions and ideas belong in [Discussions](https://github.com/yungSNAT/reformed-agent/discussions); use issues for bugs and concrete feature requests.

## Getting Started

```bash
git clone https://github.com/yungSNAT/reformed-agent.git
cd reformed-agent
cargo build --workspace
cargo test --workspace
```

Install the local CLI while testing end-to-end behavior:

```bash
cargo install --path crates/hermes-cli --force
reformed --version
reformed doctor --deep --snapshot
```

A debug build (`cargo build`, `cargo run`, `cargo test`) keeps the OAuth token store's sealing key in `tokens.key` beside the store unless `HERMES_TOKEN_STORE_CREDENTIAL_STORE=on`, so tests never write to your credential store. A release build (the `cargo install` above) follows the platform default and keeps the key in Credential Manager on Windows. Using both on one Windows home moves the key between the two places each time you switch builds, and the store keeps opening; set the setting to `on` for the debug build to share the credential store instead.

## Development Workflow

- Branch from `main` and open a pull request for repository changes.
- Keep PRs scoped to one feature, fix, parity port, or release-prep concern.
- Follow existing Rust formatting and module layout before introducing new crates or top-level dependencies.
- Use `tracing::{debug, info, warn, error}` for runtime logs; reserve direct stdout for user-facing CLI output.
- Never commit secrets, provider keys, private prompts, or live operator traces.

## Completeness Standard

Do not submit stubs or partially implemented runtime behavior. If a feature cannot be completed in the PR, leave it out or guard it behind a documented, tested error path. Before requesting review, run:

```bash
bash scripts/check-runtime-placeholders.sh
rg -n -i "not yet implemented|TODO: implement|unimplemented!\(|todo!\(|stub-only|placeholder" crates scripts
```

Legitimate future-work notes belong in docs or issues, not in callable runtime branches that pretend to work.

## Required Checks

Run the narrowest relevant tests while developing, then these release-grade checks before merge when the change affects runtime behavior:

```bash
cargo fmt --all --check
bash scripts/clippy-warning-gate.sh --check
bash scripts/check-runtime-placeholders.sh
cargo test --workspace
git remote get-url upstream >/dev/null 2>&1 || git remote add upstream https://github.com/NousResearch/hermes-agent.git
git fetch --no-tags --depth=1 upstream "+$(tr -d '[:space:]' < docs/parity/upstream-reference.txt):refs/remotes/upstream/parity-reference"
cargo run --locked -q -p hermes-parity-tools -- run-upstream-slash-parity-gate --upstream-ref upstream/parity-reference
cargo run --locked -q -p hermes-parity-tools -- run-upstream-surface-coverage-gate --repo-root . --upstream-ref upstream/parity-reference --local-ref HEAD
```

`cargo run --locked -q -p hermes-parity-tools -- run-repo-ci` runs all of these and the governance checks in one pass on Linux (written for macOS too, but no CI job runs it there); on Windows it exits with an error before any step. The compiler is the version pinned in `rust-toolchain.toml`.

The parity gates compare against the upstream revision recorded in `docs/parity/upstream-reference.txt`, not against upstream `main`, so upstream's daily commits cannot fail an unrelated change. To move the pin, change that file in its own PR together with the ports and regenerated `docs/parity/` artifacts the new revision needs.

If your change touches parity governance artifacts, regenerate and commit the affected files under `docs/parity/`.

## Mutation testing

Every pull request gets a `mutants` check once it is ready for review (drafts skip until then). For Rust changed under `crates/`, it runs `cargo mutants --in-diff` over the changed lines only, in one shard per 12 mutants (at most 32), and lists every missed mutant (a code change no test noticed) and every timeout in the job summary. It fails on any missed mutant or timeout, if the baseline tests fail, if the tool errors or if a shard stops at its 340-minute limit before testing every mutant (reported as incomplete, not missed). A change with more than 2048 mutants fails at once, before any shard runs; split it or add exclusions in `.cargo/mutants.toml`. Mutants that do not build (unviable) pass. Fix a missed mutant by adding a test that fails when that code changes. If no test can tell a mutant from the original, exclude it by name with `exclude_re` in `.cargo/mutants.toml` and say why in the pull request. To run the same check locally, with `cargo-mutants` 27.1.0 installed (exit code 0 passes):

```bash
git diff origin/main...HEAD -- 'crates/*.rs' > /tmp/pr.diff
cargo mutants --in-diff /tmp/pr.diff
```

## Parity Contributions

For upstream parity ports, inspect the upstream source first, then implement the Rust equivalent in the relevant crate. Add or update tests and fixtures when behavior is comparable. Keep intentional divergence documented through the parity queue and surface-coverage allowlists rather than hiding it in code comments.

## Rust-only policy

The `Rust-only gate` step of the `test` job scans every file tracked at the head of a pull request, on pushes to `main` and on manual runs, and fails when the tree holds another language's source. It protects pull requests into branches that already hold `.github/rust-only-allow`; the change that introduced the list was judged by its own copy. It fails for each file that is a manifest or lockfile of another ecosystem (such as `package.json`, `pyproject.toml`, `requirements*.txt`, `go.mod` or `.gitmodules`), has a source extension of another language (`py`, `ts`, `sh` and so on, matched in any case, including a wrapped name such as `tool.py.in`), or starts with a `#!` line, whatever the interpreter. A `#![` attribute at the top of a Rust file does not count. Because it scans the tree, an edit, a rename or a file the change never touched fails like a new one. Any error (no `git`, an unreadable file, a path that is not UTF-8, a malformed allow list) also fails the gate, as does a submodule (a gitlink).

To resolve a failure, port the file to Rust. If it cannot be ported yet, list it in `.github/rust-only-allow`: one entry per line, either an exact repository path or a directory prefix ending in `/`. There are no wildcards, and a `#` starts a comment only at the start of a line. The gate reads that file from the default branch, so an entry added in a pull request does not cover the file it was added for. To allow a new file, add the entry in one pull request and land it, then add the file in the next. An entry that covers no file yet is reported as a note and does not fail the gate. An entry fails only when the change removes the last file it covered, so remove the entry in the pull request that ports or deletes that file. Removing or narrowing an entry takes effect in the same pull request, and each added entry is reported as a notice.

The gate does not look inside files for other languages, and it does not treat HTML, CSS, SQL or data files as source. The extension, name and manifest lists are fixed tables in `crates/hermes-parity-tools/src/rust_only_gate.rs`. It cannot stop a pull request that changes the workflow or the tool itself. Run it locally (it reads the index and the working files) with `cargo run -q -p hermes-parity-tools -- check-rust-only`, adding `--allow-from origin/main` to read the allow list from `main` as a pull request run does.

## Release Contributions

Release PRs should update release notes under `docs/releases/`, keep `Cargo.toml` workspace version accurate, pass the checks above, and tag only from a clean `main` after CI passes.

## Crate layers

`.github/crate-layers` lists the workspace crates in layers, from the foundation (`hermes-core`) up to the programs, and the `Crate layers` step of the `test` job fails when a crate depends on one in the same or a higher layer (normal and build dependencies; dev-dependencies are only noted). The layers keep low-level crates free of the agent, gateway and CLI code, and keep the direction of dependencies a decision: Cargo refuses a cycle, but not a crate reaching sideways or up. The step also fails on a normal or build dependency on a directly declared path crate that is not a workspace member, since its own dependencies are not checked. The check reads declarations from `cargo metadata --no-deps`. It cannot see local substitutions applied through `[patch.crates-io]` during resolution. Review those overrides separately.

To add a crate, list it in the lowest layer above all its dependencies; the step also fails on a workspace crate the file does not list and on a listed crate that no longer exists. If a dependency really must point up or sideways, prefer moving a crate. Otherwise add `allow <crate> -> <dependency> # reason` to the file, which needs the owner's review; an exception that matches no dependency fails, so remove it when the dependency goes. Run it locally with `cargo run -q -p hermes-parity-tools -- check-crate-layers`.
