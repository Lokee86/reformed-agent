# Reformed Agent Quickstart

This guide is the fastest path from install to a working interactive session.

## 1) Install

These commands install v0.22.0, the published release, by its tag; its command
is `hermes-ultra` and its home is `~/.hermes-agent-ultra`, and this guide uses
those names. From the next release they become `reformed` and `~/.reformed-agent`
(see the [README](./README.md)).

Prebuilt binaries (Linux and macOS, `x86_64` / `aarch64`):

```bash
curl -fsSL https://github.com/yungSNAT/reformed-agent/releases/download/v0.22.0/install.sh -o install.sh
bash install.sh v0.22.0
```

Windows (`x86_64`, PowerShell):

```powershell
irm https://raw.githubusercontent.com/yungSNAT/reformed-agent/main/scripts/install.ps1 -OutFile install.ps1
.\install.ps1 -Version v0.22.0
```

This installs the v0.22.0 binary as `reformed.exe`: on Windows, type `reformed`
wherever this guide says `hermes-ultra`.

Homebrew (macOS and Linux):

```bash
test -d "$(brew --repository local/reformed)/Formula" || brew tap-new --no-git local/reformed
curl -fsSL https://github.com/yungSNAT/reformed-agent/releases/download/v0.22.0/hermes-agent-ultra.rb -o "$(brew --repository local/reformed)/Formula/hermes-agent-ultra.rb"
brew install local/reformed/hermes-agent-ultra
```

From source:

```bash
cargo install --git https://github.com/yungSNAT/reformed-agent --tag v0.22.0 hermes-cli --locked --bin hermes-agent-ultra --bin hermes-ultra
hash -r
```

Add `--bin hermes` only if you also want the `hermes` command; it replaces one
installed by upstream Hermes.

### Check the install without an API key

`--version` needs no provider key, profile or gateway. These commands pin
[v0.22.0](https://github.com/yungSNAT/reformed-agent/releases/tag/v0.22.0), the
latest release; the version command prints `Reformed Agent 0.22.0`.

Linux and macOS: the installer verifies the archive against `SHA256SUMS`, copies
its `hermes` binary to `hermes-agent-ultra` and links `hermes-ultra` to it.
`--skip-setup` skips its setup prompt. It also creates
`~/.hermes-agent-ultra/SOUL.md`, a default personality file:

```bash
curl -fsSL https://github.com/yungSNAT/reformed-agent/releases/download/v0.22.0/install.sh -o install.sh
bash install.sh v0.22.0 --skip-setup
hermes-ultra --version
```

Windows: `hermes-windows-x86_64.zip` holds a single `hermes.exe`. Run it under
that name: `hermes-ultra` is the alias the Unix installer adds, not a file in any
archive. Check the archive against the release's `SHA256SUMS`, then run it from
the unpacked folder:

```powershell
$base = 'https://github.com/yungSNAT/reformed-agent/releases/download/v0.22.0'
curl.exe -fsSL -O "$base/hermes-windows-x86_64.zip" -O "$base/SHA256SUMS"
$hash = (Get-FileHash hermes-windows-x86_64.zip).Hash
if ($LASTEXITCODE -eq 0 -and (Select-String SHA256SUMS -Pattern "^$hash  hermes-windows-x86_64\.zip$" -Quiet)) {
  Expand-Archive hermes-windows-x86_64.zip -DestinationPath reformed-agent-v0.22.0
  .\reformed-agent-v0.22.0\hermes.exe --version
} else { throw 'Download or SHA256 check failed' }
```

The release workflow ran these version checks on every archive before
publishing v0.22.0, and the installer check again afterwards on Linux `x86_64`;
see the [release smoke proof](./docs/demo.md#release-artefact-smoke).

## 2) Run Setup Wizard

```bash
hermes-ultra setup
```

Recommended wizard flow:

1. Choose `Quick setup` (or `Full setup` if you want platform/tool tuning immediately).
2. Select provider first.
3. Complete OAuth/API-key auth for that provider.
4. Pick model from the provider model list.
5. Save config when prompted.

Setup writes config under:

- `~/.hermes-agent-ultra/config.yaml`
- `~/.hermes-agent-ultra/auth/`

## 3) Start Interactive Session

```bash
hermes-ultra
```

Useful in-session commands:

- `/help` — command catalog
- `/model` — interactive provider/model switcher
- `/personality list` — built-in personalities with usage guidance
- `/tools` — tool registry view
- `/about` — build + parity + upstream sync snapshot

## 4) Verify Runtime Health

```bash
hermes-ultra doctor --deep --snapshot
```

Optional support bundle:

```bash
hermes-ultra doctor --deep --snapshot --bundle
```

## 5) Gateway Mode (Optional)

Run the gateway in the foreground. Without chat platforms it serves only cron
jobs and HTTP webhooks; `hermes-ultra gateway setup` enables platforms.

```bash
hermes-ultra gateway run
```

## 6) Coming from Hermes Agent

Preview what `hermes-ultra migrate` would move from `~/.hermes`, then apply it:

```bash
hermes-ultra migrate
hermes-ultra migrate --apply
```

See [Migrating from Hermes](./README.md#migrating-from-hermes) for what moves
and what does not.
