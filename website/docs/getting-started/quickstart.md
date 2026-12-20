---
sidebar_position: 1
title: "Quickstart"
description: "Your first conversation with Reformed Agent, from install to a working chat"
---

# Quickstart

Install Reformed Agent, choose a provider, check that a chat works and know what to run when something breaks.

Get one plain conversation working before you add the gateway, cron, skills or routing.

## 1. Install Reformed Agent

Follow [Installer scripts](./install-scripts.mdx) to download an installer and check its SHA-256 checksum before running it, or [Installation](./installation.md) for Homebrew, `.deb` and `.rpm` packages, the container image and source builds.

To build from source with Git and a Rust toolchain:

```bash
cargo install --git https://github.com/yungSNAT/reformed-agent hermes-cli --locked --bin reformed
```

If `reformed` is not found afterwards, open a new shell or add the install folder the installer printed to `PATH`.

## 2. Choose a provider

Run the setup wizard:

```bash
reformed setup
```

Or set the model directly as `<provider>:<model>`:

```bash
reformed model                  # show the current model
reformed model openai:gpt-4o    # set the default model
```

## 3. Where settings live

Reformed Agent keeps secrets apart from other settings. Both files live in its home, `~/.reformed-agent` by default (`HERMES_HOME` or `REFORMED_AGENT_HOME` selects another):

- **Secrets and tokens**: `~/.reformed-agent/.env`
- **Other settings**: `~/.reformed-agent/config.yaml`

`reformed config set` writes each value to the right file:

```bash
reformed config set terminal.backend docker
reformed config set OPENROUTER_API_KEY sk-or-...
```

`reformed config path` and `reformed config env-path` print where the 2 files are.

## 4. Run your first chat

```bash
reformed
```

Use a prompt that is specific and easy to check:

```
Summarise this repo in 5 bullets and tell me what the main entry point is.
```

For a single non-interactive question:

```bash
reformed chat --query "What is in this folder?"
```

## 5. Check that sessions resume

```bash
reformed resume           # resume the latest session
reformed sessions list    # list saved sessions
```

`reformed resume <session-id>` resumes a particular one. If your session is missing, check that you are using the same profile.

## 6. Add the next layer

Only after the base chat works:

- **Messaging bot**: `reformed gateway setup`, then `reformed gateway status`.
- **Tools**: `reformed tools` lists them; `reformed tools enable <name>` and `reformed tools disable <name>` change them.
- **Skills**: `reformed skills search <query>`, then `reformed skills install <name>`. Inside a chat, use `/skills`.
- **Sandboxed terminal**: `reformed config set terminal.backend docker` or `ssh`. This build has 4 terminal backends: local, Docker, SSH and Singularity.
- **MCP servers**: add them under `mcp_servers` in `config.yaml`, or use `reformed mcp`.
- **Editor integration**: `reformed acp` starts the ACP server.

Inside a chat, type `/help` to list slash commands, `/model` to switch models and `/tools` to list tools.

## When something breaks

Run these in order:

1. `reformed doctor`
2. `reformed model`
3. `reformed setup`
4. `reformed sessions list`
5. `reformed gateway status`

| Symptom | Likely cause | Fix |
|---|---|---|
| Empty or broken replies | Provider key or model is wrong | Run `reformed model` and `reformed doctor` |
| Custom endpoint returns errors | Wrong base URL or model name, or the endpoint is not OpenAI-compatible | Check the endpoint with another client first |
| Gateway starts but nobody can message it | Bot token, allowlist or platform setup is incomplete | Run `reformed gateway setup` again and check `reformed gateway status` |
| `reformed resume` cannot find a session | A different profile, or the session never saved | Run `reformed sessions list` in the right profile |

## Quick reference

| Command | Description |
|---------|-------------|
| `reformed` | Start chatting |
| `reformed setup` | Run the setup wizard |
| `reformed model [<provider>:<model>]` | Show or set the model |
| `reformed tools` | List, enable or disable tools |
| `reformed doctor` | Check dependencies and configuration |
| `reformed update` | Check for a newer release |
| `reformed resume` | Resume the latest session |

See the [CLI commands reference](../reference/cli-commands.md) for every command.
