---
sidebar_position: 3
title: "Updating & Uninstalling"
description: "How to update Reformed Agent to a newer release or uninstall it"
---

# Updating & Uninstalling

## Check for a newer release

```bash
reformed update
```

This only reports whether a newer release exists and names the repository it checked. It changes nothing.

## Update in place (Linux and macOS)

```bash
reformed update --apply
```

`--apply` downloads the newest release for your platform, verifies it against the release's cosign-signed `SHA256SUMS` and replaces the binary, keeping the old one as `reformed.previous`. It needs `cosign` on `PATH`. It installs only releases of `yungSNAT/reformed-agent`, and refuses prereleases, downgrades, Homebrew, Nix, Cargo and system-package installs, and Windows. The [README](https://github.com/yungSNAT/reformed-agent#install) lists every check and refusal.

Where `--apply` refuses, update the way you installed: run the installer again (see [Installer scripts](./install-scripts.mdx)), repeat the Homebrew steps in [Installation](./installation.md#homebrew), install the newer release's `.deb` or `.rpm`, or run the same `cargo install` command again.

Then check the version and the profile:

```bash
reformed --version
reformed doctor
```

## Uninstalling

```bash
reformed uninstall          # reports what would be removed
reformed uninstall --yes    # removes it
```

This removes the selected profile: `HERMES_HOME` if set, else `REFORMED_AGENT_HOME`, else `~/.reformed-agent`. Named profiles, skills, sessions, state databases and credentials are kept unless you add `--purge-data`. Without `--yes` it only reports what it would remove.

Then remove the binary the way you installed it: delete `reformed` from the folder the installer used (`~/.local/bin`, `/usr/local/bin`, or `$PREFIX/bin` on Termux), or use `brew uninstall`, your package manager or `cargo uninstall hermes-cli`.
