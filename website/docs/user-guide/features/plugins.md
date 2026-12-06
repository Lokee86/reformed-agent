---
sidebar_position: 11
sidebar_label: "Plugins"
title: "Plugins"
description: "Extend Hermes with custom tools, hooks, and integrations via the plugin system"
---

# Plugins

Hermes has a plugin system for adding custom tools, hooks, and integrations without modifying core code.

If you want to create a custom tool for yourself, your team, or one project,
this is usually the right path. The developer guide's
[Adding Tools](/docs/developer-guide/adding-tools) page is for built-in Hermes
core tools that live in `tools/` and `toolsets.py`.

**→ [Build a Hermes Plugin](/docs/guides/build-a-hermes-plugin)** — step-by-step guide with a complete working example.

## Quick overview

Drop a directory into `~/.hermes/plugins/` with a `plugin.yaml` and Python code:

```
~/.hermes/plugins/my-plugin/
├── plugin.yaml      # manifest
├── __init__.py      # register() — wires schemas to handlers
├── schemas.py       # tool schemas (what the LLM sees)
└── tools.py         # tool handlers (what runs when called)
```

Start Hermes — your tools appear alongside built-in tools. The model can call them immediately.

### Minimal working example

Here is a complete plugin that adds a `hello_world` tool and logs every tool call via a hook.

**`~/.hermes/plugins/hello-world/plugin.yaml`**

```yaml
name: hello-world
version: "1.0"
description: A minimal example plugin
```

**`~/.hermes/plugins/hello-world/__init__.py`**

```python
"""Minimal Hermes plugin — registers a tool and a hook."""

import json


def register(ctx):
    # --- Tool: hello_world ---
    schema = {
        "name": "hello_world",
        "description": "Returns a friendly greeting for the given name.",
        "parameters": {
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "Name to greet",
                }
            },
            "required": ["name"],
        },
    }

    def handle_hello(params, **kwargs):
        del kwargs
        name = params.get("name", "World")
        return json.dumps({"success": True, "greeting": f"Hello, {name}!"})

    ctx.register_tool(
        name="hello_world",
        toolset="hello_world",
        schema=schema,
        handler=handle_hello,
        description="Return a friendly greeting for the given name.",
    )

    # --- Hook: log every tool call ---
    def on_tool_call(tool_name, params, result):
        print(f"[hello-world] tool called: {tool_name}")

    ctx.register_hook("post_tool_call", on_tool_call)
```

Drop both files into `~/.hermes/plugins/hello-world/`, restart Hermes, and the model can immediately call `hello_world`. The hook prints a log line after every tool invocation.

Project-local plugins under `./.hermes/plugins/` are disabled by default. Enable them only for trusted repositories by setting `HERMES_ENABLE_PROJECT_PLUGINS=true` before starting Hermes.

## What plugins can do

Every `ctx.*` API below is available inside a plugin's `register(ctx)` function.

| Capability | How |
|-----------|-----|
| Add tools | `ctx.register_tool(name=..., toolset=..., schema=..., handler=...)` |
| Add hooks | `ctx.register_hook("post_tool_call", callback)` |
| Add slash commands | `ctx.register_command(name, handler, description)` — adds `/name` in CLI and gateway sessions |
| Dispatch tools from commands | `ctx.dispatch_tool(name, args)` — invokes a registered tool with parent-agent context auto-wired |
| Add CLI commands | `ctx.register_cli_command(name, help, setup_fn, handler_fn)` — adds `hermes <plugin> <subcommand>` |
| Inject messages | `ctx.inject_message(content, role="user")` — see [Injecting Messages](#injecting-messages) |
| Ship data files | `Path(__file__).parent / "data" / "file.yaml"` |
| Bundle skills | `ctx.register_skill(name, path)` — namespaced as `plugin:skill`, loaded via `skill_view("plugin:skill")` |
| Gate on env vars | `requires_env: [API_KEY]` in plugin.yaml — prompted during `hermes plugins install` |
| Distribute via pip | `[project.entry-points."hermes_agent.plugins"]` |
| Register a gateway platform (Discord, Telegram, IRC, …) | `ctx.register_platform(name, label, adapter_factory, check_fn, ...)` — see [Adding Platform Adapters](/docs/developer-guide/adding-platform-adapters) |
| Register an image-generation backend | `ctx.register_image_gen_provider(provider)` — see [Image Generation Provider Plugins](/docs/developer-guide/image-gen-provider-plugin) |
| Register a context-compression engine | `ctx.register_context_engine(engine)` — see [Context Engine Plugins](/docs/developer-guide/context-engine-plugin) |
| Register a memory backend | Subclass `MemoryProvider` in `plugins/memory/<name>/__init__.py` — see [Memory Provider Plugins](/docs/developer-guide/memory-provider-plugin) (uses a separate discovery system) |
| Register an inference backend (LLM provider) | `register_provider(ProviderProfile(...))` in `plugins/model-providers/<name>/__init__.py` — see [Model Provider Plugins](/docs/developer-guide/model-provider-plugin) (uses a separate discovery system) |

## Plugin discovery

| Source | Path | Use case |
|--------|------|----------|
| Bundled | `<repo>/plugins/` | Ships with Hermes — see [Built-in Plugins](/docs/user-guide/features/built-in-plugins) |
| User | `~/.hermes/plugins/` | Personal plugins |
| Project | `.hermes/plugins/` | Project-specific plugins (requires `HERMES_ENABLE_PROJECT_PLUGINS=true`) |
| pip | `hermes_agent.plugins` entry_points | Distributed packages |
| Nix | `services.hermes-agent.extraPlugins` / `extraPythonPackages` | NixOS declarative installs — see [Nix Setup](/docs/getting-started/nix-setup#plugins) |

Later sources override earlier ones on name collision, so a user plugin with the same name as a bundled plugin replaces it.

### Plugin sub-categories

Within each source, Hermes also recognizes sub-category directories that route plugins to specialized discovery systems:

| Sub-directory | What it holds | Discovery system |
|---|---|---|
| `plugins/` (root) | General plugins — tools, hooks, slash commands, CLI commands, bundled skills | `PluginManager` (kind: `standalone` or `backend`) |
| `plugins/platforms/<name>/` | Gateway channel adapters (`ctx.register_platform()`) | `PluginManager` (kind: `platform`, one level deeper) |
| `plugins/image_gen/<name>/` | Image-generation backends (`ctx.register_image_gen_provider()`) | `PluginManager` (kind: `backend`, one level deeper) |
| `plugins/memory/<name>/` | Memory providers (subclass `MemoryProvider`) | **Own loader** in `plugins/memory/__init__.py` (kind: `exclusive` — one active at a time) |
| `plugins/context_engine/<name>/` | Context-compression engines (`ctx.register_context_engine()`) | **Own loader** in `plugins/context_engine/__init__.py` (one active at a time) |
| `plugins/model-providers/<name>/` | LLM provider profiles (`register_provider(ProviderProfile(...))`) | **Own loader** in `providers/__init__.py` (lazily scanned on first `get_provider_profile()` call) |

User plugins at `~/.hermes/plugins/model-providers/<name>/` and `~/.hermes/plugins/memory/<name>/` override bundled plugins of the same name — last-writer-wins in `register_provider()` / `register_memory_provider()`. Drop a directory in, and it replaces the built-in without any repo edits.

## Plugins are opt-in (with a few exceptions)

**General plugins and user-installed backends are disabled by default** — discovery finds them (so they show up in `hermes plugins` and `/plugins`), but nothing with hooks or tools loads until you add the plugin's name to `plugins.enabled` in `~/.hermes/config.yaml`. This stops third-party code from running without your explicit consent.

```yaml
plugins:
  enabled:
    - my-tool-plugin
    - disk-cleanup
  disabled:       # optional deny-list — always wins if a name appears in both
    - noisy-plugin
```

Three ways to flip state:

```bash
hermes plugins                    # interactive toggle (space to check/uncheck)
hermes plugins enable <name>      # add to allow-list
hermes plugins disable <name>     # remove from allow-list + add to disabled
```

After `hermes plugins install owner/repo`, you're asked `Enable 'name' now? [y/N]` — defaults to no. Skip the prompt for scripted installs with `--enable` or `--no-enable`.

### What the allow-list does NOT gate

Several categories of plugin bypass `plugins.enabled` — they're part of Hermes' built-in surface and would break basic functionality if gated off by default:

| Plugin kind | How it's activated instead |
|---|---|
| **Bundled platform plugins** (IRC, Teams, etc. under `plugins/platforms/`) | Auto-loaded so every shipped gateway channel is available. The actual channel turns on via `gateway.platforms.<name>.enabled` in `config.yaml`. |
| **Bundled backends** (image-gen providers under `plugins/image_gen/`, etc.) | Auto-loaded so the default backend "just works". Selection happens via `<category>.provider` in `config.yaml` (e.g. `image_gen.provider: openai`). |
| **Memory providers** (`plugins/memory/`) | All discovered; exactly one is active, chosen by `memory.provider` in `config.yaml`. |
| **Context engines** (`plugins/context_engine/`) | All discovered; one is active, chosen by `context.engine` in `config.yaml`. |
| **Model providers** (`plugins/model-providers/`) | All bundled providers under `plugins/model-providers/` discover and register at the first `get_provider_profile()` call. The user picks one at a time via `--provider` or `config.yaml`. |
| **Pip-installed `backend` plugins** | Opt-in via `plugins.enabled` (same as general plugins). |
| **User-installed platforms** (under `~/.hermes/plugins/platforms/`) | Opt-in via `plugins.enabled` — third-party gateway adapters need explicit consent. |

In short: **bundled "always-works" infrastructure loads automatically; third-party general plugins are opt-in.** The `plugins.enabled` allow-list is the gate specifically for arbitrary code a user drops into `~/.hermes/plugins/`.

### Migration for existing users

When you upgrade to a version of Hermes that has opt-in plugins (config schema v21+), any user plugins already installed under `~/.hermes/plugins/` that weren't already in `plugins.disabled` are **automatically grandfathered** into `plugins.enabled`. Your existing setup keeps working. Bundled standalone plugins are NOT grandfathered — even existing users have to opt in explicitly. (Bundled platform/backend plugins never needed grandfathering because they were never gated.)

## Available hooks

Plugins can register callbacks for these lifecycle events. See the **[Event Hooks page](/docs/user-guide/features/hooks#plugin-hooks)** for full details, callback signatures, and examples.

| Hook | Fires when |
|------|-----------|
| [`pre_tool_call`](/docs/user-guide/features/hooks#pre_tool_call) | Before any tool executes |
| [`post_tool_call`](/docs/user-guide/features/hooks#post_tool_call) | After any tool returns |
| [`pre_llm_call`](/docs/user-guide/features/hooks#pre_llm_call) | Once per turn, before the LLM loop — can return `{"context": "..."}` to [inject context into the user message](/docs/user-guide/features/hooks#pre_llm_call) |
| [`post_llm_call`](/docs/user-guide/features/hooks#post_llm_call) | Once per turn, after the LLM loop (successful turns only) |
| [`on_session_start`](/docs/user-guide/features/hooks#on_session_start) | New session created (first turn only) |
| [`on_session_end`](/docs/user-guide/features/hooks#on_session_end) | End of every `run_conversation` call + CLI exit handler |
| [`on_session_finalize`](/docs/user-guide/features/hooks#on_session_finalize) | CLI/gateway tears down an active session (`/new`, GC, CLI quit) |
| [`on_session_reset`](/docs/user-guide/features/hooks#on_session_reset) | Gateway swaps in a new session key (`/new`, `/reset`, `/clear`, idle rotation) |
| [`subagent_stop`](/docs/user-guide/features/hooks#subagent_stop) | Once per child after `delegate_task` finishes |
| [`pre_gateway_dispatch`](/docs/user-guide/features/hooks#pre_gateway_dispatch) | Gateway received a user message, before auth + dispatch. Return `{"action": "skip" \| "rewrite" \| "allow", ...}` to influence flow. |

## Plugin types

Hermes has four kinds of plugins:

| Type | What it does | Selection | Location |
|------|-------------|-----------|----------|
| **General plugins** | Add tools, hooks, slash commands, CLI commands | Multi-select (enable/disable) | `~/.hermes/plugins/` |
| **Memory providers** | Replace or augment built-in memory | Single-select (one active) | `plugins/memory/` |
| **Context engines** | Replace the built-in context compressor | Single-select (one active) | `plugins/context_engine/` |
| **Model providers** | Declare an inference backend (OpenRouter, Anthropic, …) | Multi-register, picked by `--provider` / `config.yaml` | `plugins/model-providers/` |

Memory providers and context engines are **provider plugins** — only one of each type can be active at a time. Model providers are also plugins, but many load simultaneously; the user picks one at a time via `--provider` or `config.yaml`. General plugins can be enabled in any combination.

## Pluggable interfaces — where to go for each

The table above shows the four plugin categories, but within "General plugins" the `PluginContext` exposes several distinct extension points — and Hermes also accepts extensions outside the Python plugin system (config-driven backends, shell-hooked commands, external servers, etc.). Use this table to find the right doc for what you want to build:

| Want to add… | How | Authoring guide |
|---|---|---|
| A **tool** the LLM can call | Python plugin — `ctx.register_tool()` | [Build a Hermes Plugin](/docs/guides/build-a-hermes-plugin) · [Adding Tools](/docs/developer-guide/adding-tools) |
| A **lifecycle hook** (pre/post LLM, session start/end, tool filter) | Python plugin — `ctx.register_hook()` | [Hooks reference](/docs/user-guide/features/hooks) · [Build a Hermes Plugin](/docs/guides/build-a-hermes-plugin) |
| A **slash command** for the CLI / gateway | Python plugin — `ctx.register_command()` | [Build a Hermes Plugin](/docs/guides/build-a-hermes-plugin) · [Extending the CLI](/docs/developer-guide/extending-the-cli) |
| A **subcommand** for `hermes <thing>` | Python plugin — `ctx.register_cli_command()` | [Extending the CLI](/docs/developer-guide/extending-the-cli) |
| A bundled **skill** that your plugin ships | Python plugin — `ctx.register_skill()` | [Creating Skills](/docs/developer-guide/creating-skills) |
| An **inference backend** (LLM provider: OpenAI-compat, Codex, Anthropic-Messages, Bedrock) | Provider plugin — `register_provider(ProviderProfile(...))` in `plugins/model-providers/<name>/` | **[Model Provider Plugins](/docs/developer-guide/model-provider-plugin)** · [Adding Providers](/docs/developer-guide/adding-providers) |
| A **gateway channel** (Discord / Telegram / IRC / Teams / etc.) | Platform plugin — `ctx.register_platform()` in `plugins/platforms/<name>/` | [Adding Platform Adapters](/docs/developer-guide/adding-platform-adapters) |
| A **memory backend** (Honcho, Mem0, Supermemory, …) | Memory plugin — subclass `MemoryProvider` in `plugins/memory/<name>/` | [Memory Provider Plugins](/docs/developer-guide/memory-provider-plugin) |
| A **context-compression strategy** | Context-engine plugin — `ctx.register_context_engine()` | [Context Engine Plugins](/docs/developer-guide/context-engine-plugin) |
| An **image-generation backend** (DALL·E, SDXL, …) | Backend plugin — `ctx.register_image_gen_provider()` | [Image Generation Provider Plugins](/docs/developer-guide/image-gen-provider-plugin) |
| A **TTS backend** (any CLI — Piper, VoxCPM, Kokoro, xtts, voice-cloning scripts, …) | Config-driven — declare under `tts.providers.<name>` with `type: command` in `config.yaml` | [TTS setup](/docs/user-guide/features/tts#custom-command-providers) |
| An **STT backend** (custom whisper binary, local ASR CLI) | Config-driven — set `HERMES_LOCAL_STT_COMMAND` env var to a shell template | [Voice Message Transcription (STT)](/docs/user-guide/features/tts#voice-message-transcription-stt) |
| **External tools via MCP** (filesystem, GitHub, Linear, Notion, any MCP server) | Config-driven — declare `mcp_servers.<name>` with `command:` / `url:` in `config.yaml`. Hermes auto-discovers the server's tools and registers them alongside built-ins. | [MCP](/docs/user-guide/features/mcp) |
| **Additional skill sources** (custom GitHub repos, private skill indexes) | CLI — `hermes skills tap add <repo>` | [Skills Hub](/docs/user-guide/features/skills#skills-hub) · [Publishing a custom tap](/docs/user-guide/features/skills#publishing-a-custom-skill-tap) |
| **Gateway event hooks** (fire on `gateway:startup`, `session:start`, `agent:end`, `command:*`) | Drop `HOOK.yaml` + `handler.py` into `~/.hermes/hooks/<name>/` | [Event Hooks](/docs/user-guide/features/hooks#gateway-event-hooks) |
| **Shell hooks** (run a shell command on events — notifications, audit logs, desktop alerts) | Config-driven — declare under `hooks:` in `config.yaml` | [Shell Hooks](/docs/user-guide/features/hooks#shell-hooks) |

:::note
Not everything is a Python plugin. Some extension surfaces intentionally use **config-driven shell commands** (TTS, STT, shell hooks) so any CLI you already have becomes a plugin without writing Python. Others are **external servers** (MCP) the agent connects to and auto-registers tools from. And some are **drop-in directories** (gateway hooks) with their own manifest format. Pick the right surface for the integration style that fits your use case; the authoring guides in the table above each cover placeholders, discovery, and examples.
:::

## NixOS declarative plugins

On NixOS, plugins can be installed declaratively via the module options — no `hermes plugins install` needed. See the **[Nix Setup guide](/docs/getting-started/nix-setup#plugins)** for full details.

```nix
services.hermes-agent = {
  # Directory plugin (source tree with plugin.yaml)
  extraPlugins = [ (pkgs.fetchFromGitHub { ... }) ];
  # Entry-point plugin (pip package)
  extraPythonPackages = [ (pkgs.python312Packages.buildPythonPackage { ... }) ];
  # Enable in config
  settings.plugins.enabled = [ "my-plugin" ];
};
```

Declarative plugins are symlinked with a `nix-managed-` prefix — they coexist with manually installed plugins and are cleaned up automatically when removed from the Nix config.

## Managing plugins

```bash
hermes plugins                               # unified interactive UI
hermes plugins list                          # table: enabled / disabled / not enabled
hermes plugins install user/repo             # install from Git, then prompt Enable? [y/N]
hermes plugins install user/repo --enable    # install AND enable (no prompt)
hermes plugins install user/repo --no-enable # install but leave disabled (no prompt)
hermes plugins update my-plugin              # pull latest
hermes plugins remove my-plugin              # uninstall
hermes plugins enable my-plugin              # add to allow-list
hermes plugins disable my-plugin             # remove from allow-list + add to disabled
hermes plugins record my-plugin              # re-pin a plugin's files after reviewing them
hermes plugins verify                        # list, and fail if a recorded plugin changed or is missing
hermes plugins record my-plugin --local      # mark a plugin you develop in place
```

### Provenance

`hermes plugins install` records where each plugin came from in `~/.hermes/plugin-provenance.json`: the source (repository URL, or the folder path for a plugin recorded in place), the commit, the ref given with `--ref` (if any), the time and a SHA-256 fingerprint of the plugin's files. Only 2 acts create or re-pin an entry: an install, and `hermes plugins record <name>` after you review the files, which prints the folder, source, commit and fingerprint it pinned. `hermes plugins list` shows each plugin's state on a `provenance:` line, and `hermes plugins verify` prints the same list and exits non-zero when a recorded plugin is `changed` or `missing` or is not listed any more (its folder or `plugin.yaml` is gone, a link, unreadable or not valid, or the folder now has another spelling of its name), when a plugins folder or one of its entries cannot be read, or when the record cannot be read. `verify` accounts for every entry in the record, each exactly once: it is a listed plugin, which is fingerprinted; or `missing`, because nothing is at its recorded path (probed without following a final link), wherever it was recorded; or 'not listed', because something is at its recorded path but no plugins folder scanned listed it, and it is then fingerprinted by that path; or another project's (below). So a plugins folder that is removed, that is a link to a folder that is gone or not mounted, or that is replaced by a link to another folder, or a project whose whole `.hermes` folder is removed, fails `verify` and names each plugin recorded there; a plugins folder that is a link to a folder that is gone also fails as a folder that cannot be listed. Discovery warns about each `missing` plugin the same way.

Plugins scanned are those in `~/.hermes/plugins` and, with `HERMES_ENABLE_PROJECT_PLUGINS` on, in `.hermes/plugins` of the folder Hermes runs in, so one record can hold plugins of other projects. A recorded plugin that is still there, in a folder named `.hermes/plugins` that is neither scanned folder under any spelling (with each of its parent folders resolved through links, or not), is another project's: `verify` counts such plugins on one line as not checked, and does not fail on them; run `verify` in that project to check them. Any other plugin that is there but not listed fails, wherever it is. A recorded plugin that is gone always fails, whichever project it belongs to, since the folder that would show whose it was may be the one that is gone; `hermes plugins remove <name>` drops the entry of a gone plugin of that name wherever it was recorded. Only 'not found' counts as gone: an entry whose folder cannot be checked for another reason, such as a folder that cannot be searched, is kept and reported. A `remove` run that finds such an entry, gone or kept, removes no plugin folder, so a plugin of that name that is still installed is removed only by a later run that finds none. A kept entry blocks that removal until its folder can be checked; no command drops it, so if the folder will never be checkable (another user's project, a share you lost access to), the only way out is to edit the record by hand. A run whose record can be read but not changed (it cannot be locked or written) ends with that error and removes no plugin folder. A plugin with no record of its own that reads `changed` because the record of a missing plugin of that name beside it holds it (a recorded plugin altered and renamed) is not removed and no record is dropped: review it, then `hermes plugins record <name>`, which drops that record. If a removal succeeds but the record cannot then be written, the removed plugin's entry stays and `verify` reports it `missing`, with the command that drops it.

No part of Hermes runs plugin bundle code yet: Python dispatch is off and Rust plugins are compiled in. Today the record is checked by `list`, `verify`, `update` and `/plugins`; the discovery functions that a future bundle loader will use apply the 'Loaded by discovery?' column below. Nothing here protects a plugin while it runs, as none runs yet. Provenance is a recorded source, commit and local fingerprint: a `verified` plugin's files match what was recorded, which says nothing of who published them and is no proof that the publisher is authentic.

| State | Meaning | Loaded by discovery? | With `HERMES_REQUIRE_RECORDED_PLUGINS=1` |
|---|---|---|---|
| `verified` | Files match the record | Yes | Yes |
| `changed` | Files or checked-out commit differ from the record; or a recorded plugin was moved or renamed | No | No |
| `missing` | Recorded, but the folder is gone | No; listed and warned about | No |
| `local` | Marked with `record --local`; files match | Yes | Yes |
| `local-edited` | Marked with `record --local`; files edited since | Yes, with a warning | No |
| `unrecorded` | Installed before provenance existed, or placed by hand | Yes, with a warning naming the plugin | No |
| `record-unreadable` | The record file cannot be read or is invalid | Yes, with a warning; none verified | No |

`hermes plugins update` updates only a plugin whose state is `verified` and whose recorded source is a repository URL. It refuses a `changed` plugin and asks you to run `hermes plugins record <name>` after reviewing it, refuses an unrecorded one and asks you to reinstall it from its source (recording it would pin it with no commit, which update leaves alone), and leaves `local` and `local-edited` plugins alone: you develop those in place, so update them yourself and run `hermes plugins record <name> --local` again. It also leaves alone a plugin that `record` pinned (the record then holds no commit, and a fresh clone would replace the files you reviewed) and one installed with `--ref` (the record holds the ref, and a fresh clone would replace it with the default branch): reinstall the first from its source to take upstream's version, and the second with another ref to change it. Update never runs Git inside the plugin's folder, so nothing in that folder's `.git` can steer it. It clones the recorded source into a new empty folder beside the plugins folder (`git clone --depth 1 --no-recurse-submodules -- <source> <new folder>`), checks that the tree holds no link and has a `plugin.yaml` and scans the files as install does, reads the new commit, and when it differs from the recorded one moves the old folder aside, moves the new one into its place and records the new commit and fingerprint with the source unchanged; the old folder is then deleted. Files in the plugin folder that are not part of the repository are not kept, except the `.disabled` marker, so a disabled plugin stays disabled. If any step fails, the old folder and its record are left as they were; if the record cannot be written and the old folder cannot then be put back, the error says so and names the folder that holds the old copy, which Hermes keeps. If Hermes stops part-way: during the clone or checks, an unused `.plugin-fetch-*` folder is left in the Hermes home; between the 2 moves, the plugin folder is absent (`missing`) and the old copy is in that `.plugin-fetch-*` folder, to move back by hand; between the second move and the record write, the new files are in place but read `changed` until you review them and run `hermes plugins record <name>`.

Every Git run for plugins (install, update and reading a checkout's remote for `record`) turns hooks, the file system monitor, external protocol helpers and submodules off (`-c core.hooksPath=/dev/null -c core.fsmonitor=false -c protocol.ext.allow=never -c submodule.recurse=false`) and passes on no `GIT_*` environment variable, in any letter case. Git starts in a new folder Hermes has just made, never in the folder you ran Hermes from, where Git prefers a local file or folder named like the source. Your own Git configuration (global and system) is trusted and applies to plugin clones: a credential helper and SSH settings work, and so would a `url.<base>.insteadOf` rule (which can send a clone to another address than the one recorded) or `core.sshCommand` (which runs a program) set there. The agent's file tools are refused `~/.gitconfig` and `~/.config/git/config`, but not the system file or a `git/config` under another `XDG_CONFIG_HOME`, and its terminal is refused none of them, so keep them writable only by you. `GIT_SSH_COMMAND` and `GIT_ASKPASS` do not apply; other variables, such as `HOME` and the proxy settings, still reach Git. `install --ref <ref>` fetches the ref, resolves what arrived to a commit and checks out that commit by its id, detached, so a file named like the ref cannot stand in for it; a ref that names no commit stops the install and records nothing. A ref is a plain branch, tag or commit name: one with a space, a control character or any of `: ~ ^ ? * [ \`, with `..` or `@{`, or starting with `-` or `+`, is refused, so it cannot be read as an option, a revision expression or a refspec.

What the record detects, in 5 lines:

1. It detects any change to a recorded plugin's files or checked-out commit, and a recorded plugin that is renamed, moved or deleted.
2. It does not stop someone who can write to the Hermes home: they can rewrite or delete the record. The agent's own file tools are denied the record, but its terminal is not.
3. `HERMES_REQUIRE_RECORDED_PLUGINS=1`, set in the environment Hermes starts with, makes discovery refuse unrecorded and edited local plugins, and every plugin whilst the record is unreadable, so deleting or corrupting the record refuses plugins rather than letting them load. No `.env` file (in the Hermes home, the working folder or the managed folder) can set, change or clear it, under any letter case on Windows, whose variable names ignore case; a `.env` line naming it is ignored and logged as a warning, and `hermes config set` refuses to write it. Any value but empty, `0`, `false`, `no` or `off` turns it on, and so does a value that is not text; one that is neither `1`, `true`, `yes`, `on` nor an off word logs a warning that names the variable and never its value. Someone who can write the Hermes home can still re-pin a plugin, so keep it readable and writable only by you.
4. After `changed`, review the files: clone the source again into a new folder and compare the two (`git diff --no-index <new folder> <plugin folder>`), rather than running Git inside the plugin folder, whose `.git/config` and hooks are not checked and which Git would act on. Then run `hermes plugins record <name>`; after `missing`, reinstall the plugin or run `hermes plugins remove <name>` to drop its entry. Advice puts a plugin's name in a command only when the name is one plain word (letters, digits, `.`, `_` and `-`, not starting with `.` or `-`); any other name is described by its folder, in quotes, for you to run the command with, and control characters and bidirectional controls in names are shown as escapes.
5. For local development, run `hermes plugins record <name> --local` once: discovery keeps returning it after edits, shown as `local-edited`, unless the strict setting is on, in which case record again after each edit.

The fingerprint (version 1) is SHA-256 over the tag `reformed-agent plugin fingerprint v1` and a NUL byte, then every entry in the plugin folder sorted by its `/`-separated relative path. Each entry is a kind byte (`D` folder, `F` file, `O` other, `H` the checked-out commit), the path, then a file's content or the commit; paths, contents and commits are each preceded by their length as a big-endian 64-bit number. UTF-8 text without NUL bytes has CRLF line endings turned into LF first, so a checkout matches on every platform; other files are hashed as they are. File modes and times are not part of it, so a line-ending or mode change alone is not reported.

Of the plugin's own `.git` folder only the commit `HEAD` names is included, read without running Git: nothing in Hermes runs Git in a plugin folder, and Git's own files change on every fetch. A top-level `.git` that is a file is hashed like any other file, and a `.git` folder deeper in the plugin is ordinary content. A plugin with a link anywhere in its tree (a symbolic link, or on Windows any reparse point such as a junction), or whose folder is itself a link, is refused: it cannot be installed, updated, recorded or verified, and a recorded plugin that gains one reads `changed` (`local-edited` when it was recorded with `--local`). `hermes plugins` and plugin discovery never follow a link in a plugin folder (the agent's integrations summary still reads `plugin.yaml` and `__init__.py` through one to describe a plugin), and `hermes plugins` writes the `.disabled` marker as a new file, replacing a marker that is a link rather than writing through it. Deleting or editing a file of a plugin recorded with `--local` reads `local-edited` whatever the change, and such a plugin still loads (unless the strict setting is on), so `verify` does not fail on it: re-run `record --local` after a change you meant. A typed plugin name is the name in its manifest, or one folder name in the plugins folder; a path is never used. A `.disabled` marker that is a plain file is left as it is when you disable again. The top-level `.disabled` marker file and `.DS_Store`, `Thumbs.db` and `desktop.ini` files are left out.

The record is keyed by the folder path as spelt on disk, with the Hermes home resolved through links; on Windows and macOS keys are compared ignoring case, so a rename by case keeps the entry. It is written atomically, readable only by you, and locked whilst it changes, so 2 Hermes processes can record plugins at once. A source must take one of these forms: `https://<host>[:<port>]/<path>`, `ssh://[<user>@]<host>[:<port>]/<path>`, `[<user>@]<host>:<path>` (the host at least 2 characters, as Git on Windows reads one letter and a colon as a drive), or (for `record`) the absolute path of a folder. The host is letters, digits, dots and hyphens; the user is letters, digits, dots, underscores and hyphens; the path is letters, digits and `. _ - ~ /`, with no `..` segment, and neither may begin with a hyphen. Anything else is refused, including percent-encoding, an `@` or `[` in the path, `http://`, `git://`, `file://` and IP version 6 addresses. A password or token in a source, or any user name in an `https` URL, is refused rather than removed: leave it out and use a Git credential helper or an SSH key. The source is rebuilt from its parts (scheme and host lower-cased, a port written as a plain number), and the rebuilt string is both what Git is given and what is recorded.

### Interactive UI

Running `hermes plugins` with no arguments opens a composite interactive screen:

```
Plugins
  ↑↓ navigate  SPACE toggle  ENTER configure/confirm  ESC done

  General Plugins
 → [✓] my-tool-plugin — Custom search tool
   [ ] webhook-notifier — Event hooks
   [ ] disk-cleanup — Auto-cleanup of ephemeral files [bundled]

  Provider Plugins
     Memory Provider          ▸ honcho
     Context Engine           ▸ compressor
```

- **General Plugins section** — checkboxes, toggle with SPACE. Checked = in `plugins.enabled`, unchecked = in `plugins.disabled` (explicit off).
- **Provider Plugins section** — shows current selection. Press ENTER to drill into a radio picker where you choose one active provider.
- Bundled plugins appear in the same list with a `[bundled]` tag.

Provider plugin selections are saved to `config.yaml`:

```yaml
memory:
  provider: "honcho"      # empty string = built-in only

context:
  engine: "compressor"    # default built-in compressor
```

### Enabled vs. disabled vs. neither

Plugins occupy one of three states:

| State | Meaning | In `plugins.enabled`? | In `plugins.disabled`? |
|---|---|---|---|
| `enabled` | Loaded on next session | Yes | No |
| `disabled` | Explicitly off — won't load even if also in `enabled` | (irrelevant) | Yes |
| `not enabled` | Discovered but never opted in | No | No |

The default for a newly-installed or bundled plugin is `not enabled`. `hermes plugins list` shows all three distinct states so you can tell what's been explicitly turned off vs. what's just waiting to be enabled.

In a running session, `/plugins` shows which plugins are currently loaded.

## Injecting Messages

Plugins can inject messages into the active conversation using `ctx.inject_message()`:

```python
ctx.inject_message("New data arrived from the webhook", role="user")
```

**Signature:** `ctx.inject_message(content: str, role: str = "user") -> bool`

How it works:

- If the agent is **idle** (waiting for user input), the message is queued as the next input and starts a new turn.
- If the agent is **mid-turn** (actively running), the message interrupts the current operation — the same as a user typing a new message and pressing Enter.
- For non-`"user"` roles, the content is prefixed with `[role]` (e.g. `[system] ...`).
- Returns `True` if the message was queued successfully, `False` if no CLI reference is available (e.g. in gateway mode).

This enables plugins like remote control viewers, messaging bridges, or webhook receivers to feed messages into the conversation from external sources.

:::note
`inject_message` is only available in CLI mode. In gateway mode, there is no CLI reference and the method returns `False`.
:::

See the **[full guide](/docs/guides/build-a-hermes-plugin)** for handler contracts, schema format, hook behavior, error handling, and common mistakes.
