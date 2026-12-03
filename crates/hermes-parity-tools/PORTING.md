# Golden parity harness

The former `scripts/run-golden-parity-harness.py` entry point delegated to
this crate. Run the same harness from the repository root.

```sh
cargo run --locked -q -p hermes-parity-tools -- run-golden-parity-harness
```

From another directory, point Cargo and the harness at the checkout.

```sh
cargo run --locked -q --manifest-path /path/to/reformed-agent/Cargo.toml \
  -p hermes-parity-tools -- run-golden-parity-harness \
  --repo-root /path/to/reformed-agent --upstream-root /path/to/hermes-agent
```

The harness reads the upstream command definitions from source. The scheduled
audit uses the same report path and exit codes. The self-evolution report
records the native command it ran.
