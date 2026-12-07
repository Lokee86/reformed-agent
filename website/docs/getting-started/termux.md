---
sidebar_position: 3
title: "Android / Termux"
description: "Run Reformed Agent directly on an Android phone with Termux"
---

# Reformed Agent on Android with Termux

Reformed Agent can run as a phone-native Rust CLI through
[Termux](https://termux.dev/). The supported path is the same POSIX installer
used on Linux and macOS; on Termux it installs binaries into `$PREFIX/bin`.

## Installer

This fork has published no release yet, so the installer builds from source
and must run from a checkout with Rust installed. Install the packages listed
under [Manual Source Build](#manual-source-build) first, then run:

```bash
git clone https://github.com/yungSNAT/reformed-agent.git
cd reformed-agent
bash scripts/install.sh
```

The installer detects Termux and:

- installs `reformed` into `$PREFIX/bin`
- leaves any existing `hermes` command untouched unless `INSTALL_LEGACY_ALIAS=true` is set
- uses the profile selected for setup. The renamed release defaults to `~/.reformed-agent`; set `HERMES_HOME` to keep using an existing profile.

For an upgrade, export `HERMES_HOME` with the absolute path to your existing profile before running the installer or CLI. For a fresh profile:

```bash
reformed setup
reformed doctor
reformed
```

## Manual Source Build

Use this when you want to test a branch or debug release-asset issues.

```bash
pkg update
pkg install -y git rust clang make pkg-config openssl ripgrep ffmpeg

git clone https://github.com/yungSNAT/reformed-agent.git
cd reformed-agent
cargo install --path crates/hermes-cli --locked --bin reformed
```

Make sure Cargo's bin directory is on your PATH:

```bash
echo 'export PATH="$HOME/.cargo/bin:$PATH"' >> ~/.profile
source ~/.profile
```

## Recommended Follow-up Setup

Configure a model:

```bash
reformed model
```

Re-run the full setup wizard later:

```bash
reformed setup
```

Set keys directly when you already know the provider values:

```bash
reformed config set OPENROUTER_API_KEY sk-or-...
```

## Optional Packages

Some tools are more useful when Termux packages are present:

```bash
pkg install ripgrep ffmpeg nodejs-lts
```

Node/browser automation on Android is experimental. Docker-based isolation is
not available inside Termux, and Android may suspend long-running background
jobs.

## Troubleshooting

| Symptom | Action |
|---|---|
| `reformed: command not found` | Confirm `$PREFIX/bin` or `$HOME/.cargo/bin` is on `PATH`. |
| Source build cannot find OpenSSL | Run `pkg install openssl pkg-config` and retry. |
| `reformed doctor` reports missing `rg` or `ffmpeg` | Run `pkg install ripgrep ffmpeg`. |
| Gateway stops when the phone sleeps | Disable battery optimization for Termux; Android background persistence is best-effort. |

If you hit a new Android-specific issue, include:

- Android version
- `termux-info`
- `rustc --version`
- `reformed doctor`
- exact install command and full error output
