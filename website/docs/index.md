---
slug: /
sidebar_position: 0
title: "Reformed Agent Documentation"
description: "Reformed Agent is a local-first Rust autonomous agent runtime with no Python or Node.js dependency, built-in PDF, XLSX and DOCX extraction, loopback inference, approval gates and offline audit verification."
hide_table_of_contents: true
displayed_sidebar: docs
---

import Link from '@docusaurus/Link';

# Reformed Agent

Reformed Agent is an autonomous agent runtime, ported to Rust from [Hermes Agent](https://github.com/NousResearch/hermes-agent), that you run from the command line or through chat platforms. It installs as Rust binaries and needs no Python or Node.js runtime. Its command is `reformed`.

<div style={{display: 'flex', gap: '1rem', marginBottom: '2rem', flexWrap: 'wrap'}}>
  <Link to="/getting-started/installation" style={{display: 'inline-block', padding: '0.6rem 1.2rem', backgroundColor: '#FFD700', color: '#07070d', borderRadius: '8px', fontWeight: 600, textDecoration: 'none'}}>Get Started →</Link>
  <a href="https://github.com/yungSNAT/reformed-agent" style={{display: 'inline-block', padding: '0.6rem 1.2rem', border: '1px solid rgba(255,215,0,0.2)', borderRadius: '8px', textDecoration: 'none'}}>View on GitHub</a>
</div>

:::note
Much of the inherited Hermes Agent documentation is still being revised for Reformed Agent. Pages not yet checked against this port, and pages for upstream features it lacks, are left out until they are. Where a page disagrees with the [README](https://github.com/yungSNAT/reformed-agent#readme), the README describes this port.
:::

## Install

For Linux and macOS (`x86_64`, `aarch64`) or Windows (`x86_64`), download an installer and check its checksum as shown in [Installer scripts](/getting-started/install-scripts), then run it.

From source, with Git and a Rust toolchain:

```bash
cargo install --git https://github.com/yungSNAT/reformed-agent hermes-cli --locked --bin reformed
```

The [installation guide](/getting-started/installation) covers Homebrew, the `.deb` and `.rpm` packages, the container image and signature checks.

## What it does

- **One binary.** No Python or Node.js at run time. Tools that call another program, such as FFmpeg or `npx` for some MCP servers, still need that program.
- **Terminal and chat.** An interactive terminal UI, one-shot queries (`reformed -z "<prompt>"`) and a messaging gateway with 17 built-in platforms: BlueBubbles, DingTalk, Discord, Email, Feishu, Home Assistant, Matrix, Mattermost, ntfy, QQ Bot, Signal, Slack, SMS, Telegram, WeCom, Weixin and WhatsApp. An OpenAI-compatible API server and webhooks are also built in.
- **Terminal backends.** Local, Docker, SSH and Singularity. Modal and Daytona are left out of the build; configuring one stops commands with an error rather than running them locally.
- **Memory, skills and automation.** Persistent memory, skills, cron jobs, subagents, MCP and ACP.
- **Local-first workflows and governance.** 13 built-in local OpenAI-compatible model presets (including Ollama and `llama.cpp`), in-process PDF, XLSX and DOCX extraction via `read_file`, dangerous command approval gates, automatic credential redaction, AES-256-GCM sealed local token storage and offline audit ledger verification. See [Local-First Workflows for Australian Accounting Practices](./guides/local-first-accounting-workflows.md).
- **Moving from Hermes Agent.** `reformed migrate` copies a Hermes home; it is a dry run unless you pass `--apply`.

## Quick links

| | |
|---|---|
| 🚀 **[Installation](/getting-started/installation)** | Installers, packages, source builds and signature checks |
| 📖 **[Quickstart](/getting-started/quickstart)** | Your first conversation and what to run when something breaks |
| 🔒 **[Local-First Accounting Workflows](./guides/local-first-accounting-workflows.md)** | On-premises setup, loopback inference, workpaper extraction and audit controls for Australian accounting practices |
| ✅ **[Installer scripts](/getting-started/install-scripts)** | Download the installers and check their checksums |
| 🔄 **[Updating & Uninstalling](/getting-started/updating)** | Update in place or remove a profile |
| ⌨️ **[CLI Commands](/reference/cli-commands)** | Every `reformed` command and global option |
