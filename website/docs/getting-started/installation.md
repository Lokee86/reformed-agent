---
sidebar_position: 2
title: "Installation"
description: "Install Reformed Agent on Linux, macOS, WSL2, or Android via Termux"
---

# Installation

The installers use a verified release archive for supported platforms. A source build needs Git and the pinned Rust toolchain.

## Quick Install

### Linux / macOS / WSL2 / Android (Termux)

Run the installer from a checkout:

```bash
git clone https://github.com/yungSNAT/reformed-agent.git
cd reformed-agent
bash scripts/install.sh
```

The installer exposes one command, `reformed`. Set
`INSTALL_LEGACY_ALIAS=true` to install the optional `hermes` alias.

Run the first setup flow explicitly when you want it:

```bash
reformed setup
```

Or opt into setup during install:

```bash
HERMES_HOME=/absolute/path/to/your/profile bash scripts/install.sh --setup
```

:::tip Windows users
From a checkout in PowerShell, run `.\scripts\install.ps1`. The native
installer verifies the Windows release archive. WSL2 uses the POSIX installer.
:::

### What the Installer Does

The installer looks for a published GitHub Release binary for your platform
first. With no release asset available, it builds from source with Cargo, which
works only when run from a checkout with `cargo` on your PATH. It then:

- installs the canonical `reformed` binary
- uses the profile selected for setup
- runs post-install probes when setup is requested

#### Install Layout

| POSIX install | Binary |
|---|---|
| Per-user | `~/.local/bin/reformed` |
| Root | `/usr/local/bin/reformed` |
| Termux | `$PREFIX/bin/reformed` |

The renamed release uses `~/.reformed-agent` for its default profile.
Before an upgrade, set `HERMES_HOME` to the existing profile directory in
the shell that runs the installer and the CLI. This also works with the
v0.22.0 archive, which retains its original profile rules. The renamed release
accepts `REFORMED_AGENT_HOME` when `HERMES_HOME` is unset.

Set `HERMES_INSTALL_DIR` or pass `--dir` to choose a different binary directory.

### After Installation

Use the same selected profile when launching a v0.22.0 binary. For a fresh renamed release, run setup once before starting chat:

```bash
source ~/.bashrc   # or: source ~/.zshrc
reformed setup
reformed
```

To reconfigure individual settings later, use the dedicated commands:

```bash
reformed model          # Choose your LLM provider and model
reformed tools          # Configure which tools are enabled
reformed gateway setup  # Set up messaging platforms
reformed config set     # Set individual config values
reformed setup          # Or run the full setup wizard to configure everything at once
```

---

## Prerequisites

For a source build, install Git and the Rust toolchain. In a checkout, rustup uses the toolchain pinned in
`rust-toolchain.toml`.

On Windows with the MSVC toolchain (`x86_64-pc-windows-msvc`), the `aws-lc-sys`
crypto dependency assembles with [NASM](https://www.nasm.us/), and a build
without NASM on `PATH` stops with a panic in its build script. Install NASM, or set
`AWS_LC_SYS_PREBUILT_NASM=1` before building to use the prebuilt objects that crate
ships:

```powershell
$env:AWS_LC_SYS_PREBUILT_NASM = "1"
cargo install --git https://github.com/yungSNAT/reformed-agent hermes-cli --locked --bin reformed
```

:::info
Reformed Agent is Rust-first. Do not install the app from PyPI; use the
installer from a checkout or the Cargo source install.
:::

:::tip Nix users
If you use Nix (on NixOS, macOS, or Linux), there's a dedicated setup path with a Nix flake, declarative NixOS module, and optional container mode. See the **[Nix & NixOS Setup](./nix-setup.md)** guide.
:::

---

## Manual / Developer Installation

If you want to clone the repo and install from source — for contributing,
running from a specific branch, or auditing the full build — use Cargo:

```bash
cargo install --git https://github.com/yungSNAT/reformed-agent hermes-cli --locked --bin reformed
```

For contributor workflows, see the [Development Setup](../developer-guide/contributing.md#development-setup) section in the Contributing guide.

---

## Troubleshooting

| Problem | Solution |
|---------|----------|
| `reformed: command not found` | Reload your shell (`source ~/.bashrc`) or check PATH |
| `API key not set` | Run `reformed model` to configure your provider, or `reformed config set OPENROUTER_API_KEY your_key` |
| Windows MSVC build panics in `aws-lc-sys` | Install NASM, or set `AWS_LC_SYS_PREBUILT_NASM=1` and build again (see [Prerequisites](#prerequisites)) |
| Missing config after update | Run `reformed config check` then `reformed config migrate` |

For more diagnostics, run `reformed doctor` — it will tell you exactly what's missing and how to fix it.
