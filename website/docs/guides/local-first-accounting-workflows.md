---
title: 'Local-First Workflows for Australian Accounting Practices'
description: 'Deploy Reformed Agent locally on practice hardware with loopback inference, in-process PDF, XLSX and DOCX extraction, approval gates, credential redaction and state snapshots.'
displayed_sidebar: docs
keywords:
  - Australian accounting automation
  - local-first AI agent
  - BAS workpapers
  - financial year 2026-27
  - local LLM Ollama
  - PDF XLSX DOCX extraction
---

# Local-First Workflows for Australian Accounting Practices

Deploy Reformed Agent on practice workstations or an internal server so client financial records, Business Activity Statement (BAS) schedules and financial year `2026-27` workpapers remain on hardware your practice controls, with no Python or Node.js runtime and no third-party cloud inference required.

Commands on this page use the native `reformed` executable (`reformed.exe` on Windows). Profile state lives in `~/.reformed-agent` by default, or in an isolated directory selected with `--profile <name>`, `--config-dir <dir>` or `REFORMED_AGENT_HOME`.

## Prerequisites and deployment footprint

Separate required components from optional tooling when preparing managed practice machines:

- **Required:** a verified `reformed` binary (see [Installation](../getting-started/installation.md) and [Installer scripts](../getting-started/install-scripts.mdx)) and a local OpenAI-compatible model server (such as Ollama or `llama.cpp`) running a tool-capable open-weight model on loopback or your internal network.
- **Optional:** Git for Windows or MSYS2 providing a POSIX `sh` on `PATH` when running local shell commands or cron scripts on native Windows; Docker when isolating terminal commands inside containers; and `cosign` 3.1.3 or later when verifying release signatures on install or update.

The `reformed` CLI is a single executable, so practice workstations need no Python virtual environment or Node.js dependency tree. Every published archive carries a `SHA256SUMS` entry, a cosign signature bundle and a SLSA build provenance attestation so IT teams can verify it before rollout.

## 1. Isolate practice profiles and bind loopback inference

Use dedicated profiles so client-matter settings, session databases (`state.db`), cron schedules and memory entries do not mix across engagements or service lines:

```bash
reformed profile create fy2026-27
reformed --profile fy2026-27 config path
```

Reformed Agent ships with 13 built-in local and self-hosted OpenAI-compatible provider presets that need no cloud API key:

| Provider ID | Default loopback endpoint | Environment override |
|---|---|---|
| `ollama-local` | `http://127.0.0.1:11434/v1` | `OLLAMA_BASE_URL` |
| `llama-cpp` | `http://127.0.0.1:8080/v1` | `LLAMA_CPP_BASE_URL` |
| `vllm` | `http://127.0.0.1:8000/v1` | `VLLM_BASE_URL` |
| `mlx` | `http://127.0.0.1:8080/v1` | `MLX_BASE_URL` |
| `lmstudio` | `http://127.0.0.1:1234/v1` | `LMSTUDIO_BASE_URL` |

Eight additional local presets (`apple-ane`, `sglang`, `tgi`, `lmdeploy`, `localai`, `koboldcpp`, `text-generation-webui` and `tabbyapi`) follow the same pattern.

1. Start your local model server bound to `127.0.0.1` so prompts and extracted workpaper text stay on the host.
2. Select the local provider and a tool-capable model inside your target profile:

```bash
reformed --profile fy2026-27 setup
# Or set the provider and model directly:
reformed --profile fy2026-27 model ollama-local:<model-name>
```

3. Before using confidential files, block outbound traffic from the workstation, gateway, model server and each terminal environment except for required internal connections. Test those controls with synthetic data. Disable unused tools in the profile as an extra precaution. These commands cover only 4 tools.

```bash
reformed --profile fy2026-27 tools disable web_search
reformed --profile fy2026-27 tools disable web_extract
reformed --profile fy2026-27 tools disable web_crawl
reformed --profile fy2026-27 tools disable browser_navigate
```

4. Check endpoint reachability and profile health:

```bash
reformed --profile fy2026-27 doctor --deep
```

`reformed doctor` probes the `/models` endpoint of each local provider preset at its configured or default address, and `--deep` adds gateway, runtime and memory endpoint checks. Web and URL-capable tools block private RFC 1918 and loopback addresses by default (`security.allow_private_urls: false`), whilst configured local model providers communicate directly with their configured loopback endpoint.

## 2. Extract workpapers from PDF, XLSX and DOCX in-process

Reformed Agent's `read_file` tool extracts text from local documents in-process from raw bytes, without calling external document APIs or requiring Python libraries on the workstation.

Supported local document formats include:

- **Spreadsheets:** `.xlsx`, `.xlsm` and OpenDocument `.ods` (extracted as tab-separated sheet rows)
- **Word-processing and presentation files:** `.docx`, `.docm`, `.pptx`, `.odt` and `.odp`
- **Portable documents and notebooks:** text-layer `.pdf`, `.epub` and `.ipynb`

Built-in safety and resource bounds protect workstations against oversized or malformed client exports:

- Maximum file size: 50 MiB per document
- Spreadsheet limits: up to 5,000 rows per sheet and 256 columns
- Extracted text budget: up to 64 MiB per document (`read_file` returns up to 200,000 characters per unpaged read and caches the most recent extraction whilst paging)
- PDF extraction limits each decompressed stream to 32 MiB. The caller waits up to 30 seconds. A worker still loading a PDF can hold the parser lock after the caller times out.

:::note Scanned PDFs
`read_file` reports that a PDF has no extractable text layer only when every page is blank. A page with fewer than 20 characters of text counts as empty, but `read_file` warns about empty pages only when there are at least 2 of them and they are at least a fifth of the document's pages or number 10 or more. A single scanned receipt in a 10-page PDF is dropped without a warning. Run a local OCR tool on every scanned page before including the document in a review pass.
:::

### Practical BAS and `2026-27` document workflows

Place exported source files in a matter directory using non-sensitive filenames (for example `sample-trial-balance-2026-27.xlsx`, `sample-gst-summary.pdf` and `sample-engagement-notes.docx`), then run repeatable checks via a prompt file so matter details stay off the process command line:

```bash
reformed --profile fy2026-27 chat --query-file ./prompts/bas-precheck.txt --max-turns 20
```

`--query-file` reads a UTF-8 prompt of up to 4 MiB (or `-` for standard input). Exit code `0` marks completion, whilst exit code `3` indicates that `--max-turns` or `--max-cost` stopped the run and printed the reply so far.

Common local review tasks suited to this flow:

- **Quarterly BAS pre-review:** read exported GST detail spreadsheets (`.xlsx`) alongside supplier tax invoice PDFs (`.pdf`) to build a Markdown exception table listing missing ABN fields, GST-free coding mismatches and period cut-off items.
- **Financial year `2026-27` workpaper assembly:** read engagement letters and prior-year notes (`.docx`), fixed-asset registers (`.xlsx`) and text-layer statements (`.pdf`) to generate a standardised workpaper index and client query schedule.
- **Scheduled local housekeeping:** configure recurring local checks with `reformed --profile fy2026-27 cron create --schedule "0 22 * * 5" --prompt "<prompt>" --name "weekly-workpaper-check"` (cron schedules run in UTC; inspect runs with `reformed --profile fy2026-27 cron list` and `reformed --profile fy2026-27 cron history <job-id>`).

Reformed Agent drafts schedules and highlights discrepancies from files on disk. A registered tax agent or qualified accountant remains responsible for verifying all figures, applying current tax law and Australian Taxation Office (ATO) rulings, and lodging returns.

## 3. Enforce approval gates, tool policy and offline audit checks

Layer command approval, policy enforcement and offline ledger verification so file changes and shell actions remain reviewable:

1. **Keep dangerous command approval active.** In `<home>/config.yaml`, `approvals.mode` defaults to `manual` (in this build, `smart` is also enforced as `manual`), prompting before dangerous shell commands. An approval request sent through the messaging gateway that gets no answer within 300 seconds blocks the command. An always-on hardline blocklist stops catastrophic commands such as filesystem root wipes and fork bombs even if approval prompts are turned off.
2. **Add a fail-closed external tool guard (`security.tool_guard`) when required.** Point `security.tool_guard.command` in the profile's `config.yaml` at an internal policy hook binary speaking the `PreToolUse` event format. Each local `terminal` command, `write_file`, `patch` and cron script must receive a clean allow (exit `0` with no output) before running; timeouts, crashes or unreadable output deny the call. Once loaded on the first guarded call, the guard stays active until the process exits. Because `tool_guard` covers only local `terminal` commands, `write_file`, `patch` and cron scripts (not `execute_code` or remote backends), disable unused tools and protect `config.yaml` in the guard's own policy.
3. **Select a strict runtime tool policy.** Set `HERMES_TOOL_POLICY_PRESET=strict` and `HERMES_TOOL_POLICY_MODE=enforce` (default mode is `enforce` with the `relaxed` preset; the skill guard defaults to `strict`). Inspect machine-level managed policy with `reformed policy status` and `reformed policy effective`, or preview a command outcome inside interactive chat with `/simulate`.
4. **Isolate unattended terminal work in containers.** Set `terminal.backend: docker` (one of 4 compiled terminal backends: `local`, `docker`, `ssh` and `singularity`) and restrict network access for each terminal container. Attaching the gateway to an internal Docker network leaves other routes and separate containers unchanged. Check the routes and outbound access from inside each container.
5. **Preserve durable local traces and verify decision ledgers offline.** Session transcripts persist in `<home>/state.db`. Replay trace logs are off by default: turn them on in an interactive session with `/raw trace on`, after which each session writes a hash-chained log to `<home>/logs/replay/<session-id>.jsonl`. `/raw trace verify` checks that hash chain and `/raw trace export` writes recent events to JSON. Where your deployment writes canonical RFC 8785 NDJSON decision ledgers (allowlisted typed records with SHA-256 hash chains and no raw commands or secrets), verify tamper evidence completely offline:

```bash
reformed audit verify-ledger ./audit/decision-ledger.ndjson \
  --expected-checkpoint ./audit/checkpoint.json \
  --json
```

`reformed audit verify-ledger` performs no network, provider, credential or agent-loop initialisation. It exits `0` when the hash chain and optional external checkpoint match, `1` when verification fails and `2` when the checkpoint file cannot be read or parsed.

## 4. Protect credentials, local storage and backup snapshots

### Automatic credential redaction

Loaded secrets from credential-named environment variables (`*_API_KEY`, `*_TOKEN`, `*_SECRET`, `*PASSWORD`, `*_PASS`, `*_AUTH`, `Authorization` and similar) or credential-named keys in `config.yaml` are replaced with `***` in tool outputs and redacted text. Any tool call whose arguments include a loaded secret value is refused, naming the variable or key without printing its value.

Exact secret redaction does not match values shorter than 8 characters, values made only of letters that are shorter than 16 characters, file paths or encoded and split copies of a secret. Keep client tax file numbers (TFNs), banking credentials and portal logins out of agent prompts, `.env` files and working directories altogether.

### Encrypted local token storage

Provider tokens and saved keys live in `<home>/auth/tokens.json`, sealed with AES-256-GCM, and are managed with `reformed secrets`:

```bash
reformed --profile fy2026-27 secrets list
reformed --profile fy2026-27 secrets set <provider>
```

`reformed --profile fy2026-27 secrets get <provider>` masks values by default; `--show` prints a value in full only when `HERMES_ALLOW_SECRET_STDOUT=1` is set. On Windows release builds, the sealing key lives in Windows Credential Manager tied to the store's exact local path so it does not roam with a domain profile. On Linux and macOS, the default is an owner-only `tokens.key` file (`0600`) beside the store. Restrict `<home>/.env` to the owner (`chmod 600` on POSIX) and exclude it from version control.

### State snapshots and archive backups

Before upgrading binaries or changing profile configuration, start an interactive session with the selected profile and take a local snapshot. Keep a separate backup and test recovery on an isolated copy before relying on it.

```text
/backup snapshot create pre-bas-2026-27
/backup snapshot list
```

State snapshots copy `config.yaml`, `.env`, `auth.json`, `auth/tokens.json`, `state.db`, `cron/` and related stores into `<home>/state-snapshots/<id>/`, copying databases through SQLite's backup API, with owner-only permissions on Unix (`0700` folders, `0600` files) and symlink refusal. Restoring with `/backup snapshot restore <id>` refuses whilst a gateway owns the home, verifies path confinement and runs SQLite's quick check on every database, then stages every file and moves them in only once all are staged, attempting to roll back earlier moves if a later move fails. If rollback fails, use the retained copies at the path reported by the command to recover the affected files. The SQLite check cannot confirm that a database contains the expected records. Compare restored records with the original before resuming work. `/backup snapshot prune 20` keeps 20 snapshots and removes older ones, and `create` prunes to 20 automatically unless a file failed to copy.

For off-host encrypted archival managed by your practice backup system, create a compressed archive and check disk footprint from the command line:

```bash
reformed --profile fy2026-27 storage --json
reformed --profile fy2026-27 backup ./reformed-fy2026-27-backup.tar.gz
```

If you relocate a Windows profile whose token sealing key sits in Credential Manager, close active sessions and open the profile once at its original path with `HERMES_TOKEN_STORE_CREDENTIAL_STORE=off` so the key moves into `tokens.key` before moving the folder.

## Next steps

- [Quickstart](../getting-started/quickstart.md): verify a first conversation and check configuration paths.
- [Installation](../getting-started/installation.md): prebuilt archives, packages, container images and Windows desktop installers.
- [Windows Guide](../user-guide/windows-native.md): native PowerShell and WSL2 setup notes.
- [CLI Commands Reference](../reference/cli-commands.md): complete list of `reformed` subcommands and global options.
