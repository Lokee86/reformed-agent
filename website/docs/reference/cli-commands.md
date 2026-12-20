---
sidebar_position: 1
title: "CLI Commands Reference"
description: "The terminal commands of the reformed binary and its global options"
---

# CLI Commands Reference

This page lists the commands you run from your shell. For in-chat slash commands, type `/help` in a chat. Every command prints its arguments and options with `--help`:

```bash
reformed --help
reformed <command> --help
```

Run `reformed` with no command to start an interactive session.

## Global options

These work before or after any command.

| Option | Effect |
|---|---|
| `-v`, `--verbose` | Verbose and debug logging |
| `-C`, `--config-dir <DIR>` | Use another configuration folder |
| `--profile <NAME>` | Use a profile: `default` is the home folder, any other name its `profiles/<name>` folder |
| `-m`, `--model <MODEL>` | Override the default model, such as `openai:gpt-4o` |
| `--provider <PROVIDER>` | Override the provider for this run |
| `-z`, `--oneshot <PROMPT>` | Run one prompt without an interactive session |
| `--allow-tools` | Enable tools in a one-shot or `chat --query` run (on by default; `HERMES_QUERY_DISABLE_TOOLS=1` turns them off) |
| `-p`, `--personality <NAME>` | Override the personality |
| `--ignore-user-config` | Ignore `config.yaml`, `cli-config.yaml` and `gateway.json` for this run |
| `--ignore-rules` | Do not inject local instruction files such as `AGENTS.md` and `SOUL.md` for this run |
| `--max-turns <N>` | Stop a query run after N model turns and exit 3; 0 lifts the limit |
| `--max-cost <USD>` | Stop a query run once its estimated spend reaches USD and exit 3; 0 lifts the cap. See `reformed --help` for what the estimate leaves out |
| `-h`, `--help` | Print help |
| `-V`, `--version` | Print the version |

## Commands

The descriptions are the binary's own `--help` text.

| Command | Description |
|---|---|
| `reformed hermes` | Start an interactive session (default when no subcommand is given) |
| `reformed model` | Show or set the current model |
| `reformed tools` | List or manage available tools |
| `reformed computer-use` | Manage the Computer Use cua-driver backend |
| `reformed config` | Configuration management |
| `reformed gateway` | Start or manage the gateway server |
| `reformed up` | Ensure the always-on Hermes service surface is installed/running when supported |
| `reformed setup` | Run the interactive setup wizard |
| `reformed portal` | Nous Portal OAuth setup and status |
| `reformed billing` | Nous Portal billing overview and explicit-confirmation billing actions |
| `reformed doctor` | Check dependencies and configuration health |
| `reformed update` | Check for updates, or install the newest verified release with `--apply` |
| `reformed elite-check` | Run consolidated elite diagnostics and release gates |
| `reformed systems` | Inspect implemented system surfaces: release, replay, MCP, ACP, handoff, providers, provenance |
| `reformed policy` | Inspect or validate machine-level managed policy (`status`, `effective`, `validate`) |
| `reformed verify-provenance` | Verify signed provenance sidecar for an artifact |
| `reformed rotate-provenance-key` | Rotate the local provenance signing key |
| `reformed route-learning` | Inspect or reset smart-routing learning state |
| `reformed route-health` | Inspect computed smart-router health tiers from learned route telemetry |
| `reformed route-autotune` | Compute and optionally apply smart-routing policy overrides from learned route health |
| `reformed incident-pack` | Build an incident support bundle with replay/provenance diagnostics |
| `reformed slo-rollback` | Run an SLO check command and the rollback command when it fails (exit 1 on violation) |
| `reformed session-eval` | Score recent sessions and write a session eval report |
| `reformed status` | Show running status (active sessions, model, uptime) |
| `reformed kanban` | Manage the local Kanban board without starting an interactive session |
| `reformed dashboard` | Start the dashboard-compatible local HTTP UI/API helper |
| `reformed serve` | Start the headless dashboard-compatible HTTP API helper |
| `reformed desktop-gateway` | Serve the desktop gateway as the private child of a desktop app |
| `reformed debug` | Debug diagnostics and support report helpers |
| `reformed logs` | Show recent logs |
| `reformed profile` | Profile management (list, switch, create) |
| `reformed auth` | Authentication management |
| `reformed secrets` | Encrypted secret vault management |
| `reformed cron` | Cron management commands |
| `reformed webhook` | Webhook management commands |
| `reformed cloudflare` | Cloudflare workflow helpers |
| `reformed teams-pipeline` | Microsoft Teams meeting summary pipeline |
| `reformed chat` | Start an interactive chat session |
| `reformed skills` | Skills management |
| `reformed plugins` | Plugin management |
| `reformed memory` | Memory provider management |
| `reformed mcp` | MCP server management |
| `reformed sessions` | Session management |
| `reformed resume` | Resume an interactive session from saved session state |
| `reformed insights` | Usage analytics and insights |
| `reformed login` | Login to a provider |
| `reformed logout` | Logout from a provider |
| `reformed whatsapp` | WhatsApp-specific configuration |
| `reformed pairing` | Device pairing management |
| `reformed claw` | OpenClaw migration utilities |
| `reformed acp` | ACP (Agent Client Protocol) server |
| `reformed backup` | Backup configuration and sessions |
| `reformed import` | Import configuration from backup |
| `reformed import-hermes-sessions` | Convert a Hermes JSONL session export into resumable snapshots in a new profile |
| `reformed audit` | Independent offline audit ledger inspection and verification |
| `reformed migrate` | Move a Hermes Agent home into this one: config, .env, sessions, memories, skills, SOUL.md, plugins, cron jobs and scripts. A dry run unless --apply |
| `reformed import-agent` | Import another coding agent's setup (Claude Code, Codex or Cursor): its instructions/rules as memory entries, its MCP servers and its skills. A plan unless --apply |
| `reformed bench` | Run a deterministic offline micro-benchmark of config load, skill-guard scanning, secret redaction and binary footprint |
| `reformed version` | Show version information |
| `reformed dump` | Export conversation/session dump |
| `reformed completion` | Generate shell completion scripts |
| `reformed uninstall` | Remove the selected profile. HERMES_HOME takes precedence over REFORMED_AGENT_HOME, then ~/.reformed-agent |
| `reformed lumio` | Lumio API Gateway login and setup |
