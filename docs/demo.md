# Reformed Agent Demo And Readiness Path

The latest Reformed Agent release is
[v0.22.0](https://github.com/yungSNAT/reformed-agent/releases/tag/v0.22.0),
published on 24 November 2026. The source tree path below needs no release. The
release artefact smoke, inherited from Hermes Agent Ultra, installs a release's
archives. The v0.22.0 release run checked every archive before publishing, with
this script or a direct check, and ran the script again on Linux `x86_64` after
publishing; the results are linked below.

## Source Tree Confidence Path

Repo-local CI is the gold standard. Hosted GitHub Actions can mirror this, but
the repo-owned command is the artifact to trust when hosted CI is unavailable.
Run `run-repo-ci` on Linux; it is not supported on Windows.

```bash
CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-target} cargo run --locked -q -p hermes-parity-tools -- run-repo-ci
cargo run --locked -q -p hermes-parity-tools -- generate-release-readiness-summary --repo-root . --check
CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-target} cargo test -p hermes-cli --test e2e_sota_workflow_replay -- --nocapture
CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-target} cargo test -p hermes-cli harness_command_reports_issue_backed_cockpit_and_teach_skill -- --nocapture
CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-target} cargo test -p hermes-cli test_simulate_command_is_registered_and_completable -- --nocapture
CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-target} cargo test -p hermes-cli test_qos_and_eval_commands_are_registered -- --nocapture
CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-target} cargo test -p hermes-cli runtime_parity_ops -- --nocapture
CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-target} cargo test -p hermes-http dashboard_oidc -- --nocapture
```

## Release Artefact Smoke

```bash
bash scripts/smoke-release-artifact.sh --version <tag>
```

The script downloads the given tag from `yungSNAT/reformed-agent`; use
`--version v0.22.0` for the latest release. What it proves:

- downloads the published `install.sh` from that GitHub release
- installs the published platform artifact into a temporary `bin` directory
- fails if the installer falls back to building from source
- verifies `hermes-agent-ultra` and `hermes-ultra`
- verifies an existing upstream `hermes` command is not clobbered by default
- checks setup help, auth status, memory status, provider route health,
  systems release/status, and one-true-harness tool registry entries

### v0.22.0 Evidence

The [v0.22.0 release run](https://github.com/yungSNAT/reformed-agent/actions/runs/45376806146)
passed every smoke job:

- Linux and macOS: the script passed against the staged assets on
  [`ubuntu-latest`](https://github.com/yungSNAT/reformed-agent/actions/runs/45376806146/job/138401533912),
  [`ubuntu-24.04-arm`](https://github.com/yungSNAT/reformed-agent/actions/runs/45376806146/job/138401533959),
  [`macos-latest`](https://github.com/yungSNAT/reformed-agent/actions/runs/45376806146/job/138401534068) and
  [`macos-15-intel`](https://github.com/yungSNAT/reformed-agent/actions/runs/45376806146/job/138401534146),
  and again against the published release on Linux `x86_64` in
  [`release-smoke`](https://github.com/yungSNAT/reformed-agent/actions/runs/45376806146/job/138402381506).
- Windows: `install.sh` does not install on Windows, so
  [`smoke-direct (windows-latest)`](https://github.com/yungSNAT/reformed-agent/actions/runs/45376806146/job/138401533909)
  checked the staged `hermes-windows-x86_64.zip` against `SHA256SUMS`, unpacked it and ran
  `hermes.exe --version`, which printed `Reformed Agent 0.22.0`, and
  `hermes.exe tools list`. The musl Linux archive had the same direct check in
  [`smoke-direct (ubuntu-latest)`](https://github.com/yungSNAT/reformed-agent/actions/runs/45376806146/job/138401534051).

## Differentiator Proof Map

| Claim | Public surface | Deterministic proof |
| --- | --- | --- |
| Parity baseline at the pinned upstream revision is closed | release-readiness summary | `cargo run --locked -q -p hermes-parity-tools -- generate-release-readiness-summary --check` |
| Published artifacts install cleanly | release artifact smoke | `scripts/smoke-release-artifact.sh --version <tag>` (needs a published release) |
| Upstream `hermes` can coexist | installer smoke sentinel | `scripts/smoke-release-artifact.sh --version <tag>` (needs a published release) |
| One-true-harness cockpit exists | `/harness`, `harness_cockpit` | `cargo test -p hermes-cli harness_command_reports_issue_backed_cockpit_and_teach_skill` |
| Tool simulator exists | `/simulate`, `tool_policy_simulate` | `cargo test -p hermes-cli test_simulate_command_is_registered_and_completable` |
| Time-travel/session replay exists | `/timetravel`, replay fixture | `cargo test -p hermes-cli --test e2e_sota_workflow_replay` |
| Live session eval harness exists | `/ops eval run` | `cargo test -p hermes-cli native_session_eval_harness_writes_compatible_report` |
| Memory fusion/status is visible | `/memory`, ContextLattice policy, memory provider status | `cargo test -p hermes-cli test_memory_command_is_registered_completable_and_cataloged` |
| Provider QoS diagnostics exist | `/qos`, route health, ops snapshot | `cargo test -p hermes-cli test_qos_and_eval_commands_are_registered` |
| Dashboard OIDC is Rust-native | `hermes-http` dashboard OIDC | `cargo test -p hermes-http dashboard_oidc` |

## Drift Automation

The scheduled `Parity Audit` workflow regenerates governance artifacts, writes a
public release-readiness summary, uploads it with the parity artifacts, and uses
that summary for issue comments when drift breaks the audit. It compares against
upstream's live `main`, not the pinned revision, and runs only if scheduled
workflows are enabled for this fork.

Tag releases also run the release-artifact smoke after the sign/publish
job, so installers are checked against the actual uploaded assets rather than a
local build.
