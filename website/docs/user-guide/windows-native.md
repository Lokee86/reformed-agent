---
title: "Windows Guide"
description: "Install Reformed Agent on Windows with PowerShell or WSL2."
sidebar_label: "Windows"
sidebar_position: 3
---

# Windows Guide

Use PowerShell for a native Windows installation or WSL2 for Linux tools.

## Native Windows

Run the release installer from a checkout:

```powershell
git clone https://github.com/yungSNAT/reformed-agent.git
Set-Location reformed-agent
.\scripts\install.ps1
reformed --version
```

For an upgrade, set `HERMES_HOME` to your existing profile before installation
and keep it set when running the CLI. A v0.22.0 archive retains its original
profile rules. Use `reformed setup` when creating a new profile.

## WSL2

From your Linux checkout run `bash scripts/install.sh`. The POSIX installer
uses a published binary where available. The native and WSL2 installations
have separate home directories. See the [WSL2 guide](./windows-wsl-quickstart.md).

## Coexistence with upstream Hermes

The default install exposes `reformed`. The optional `hermes` alias
requires `-LegacyAlias` in PowerShell or `INSTALL_LEGACY_ALIAS=true` on POSIX.

## Recommended WSL2 Layout

Keep active projects inside the WSL filesystem, not under `/mnt/c`, for better
file watching and filesystem performance:

```bash
mkdir -p ~/code
cd ~/code
git clone https://github.com/yungSNAT/reformed-agent.git
```

Use `/mnt/c/...` only when you explicitly need to operate on Windows-side files.

## Troubleshooting

| Symptom | Action |
|---|---|
| `reformed: command not found` | Reload your WSL shell or ensure `~/.local/bin` is on `PATH`. |
| Terminal tools behave differently from Linux/macOS | Reproduce inside WSL2 before treating it as an Ultra bug. |
| Need to use Windows Chrome from WSL2 | Prefer an MCP bridge such as `chrome-devtools-mcp` launched through Windows. |
| Native Windows build fails | Use WSL2 unless you are actively working on native Windows support. |
