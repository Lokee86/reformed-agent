# AI agent CLI installed footprint benchmark

Reformed Agent v0.22.0 had the smallest installed payload of the 4 AI agent CLIs measured on
Linux x86-64. Its extracted executable was 43,504,416 bytes (41.49 MiB), 18.1% smaller than its
upstream Hermes Ultra v0.22.0, the next smallest payload. First measured on 28 November 2026 and
rechecked on 4 December 2026, when Hermes Agent and OpenClaw were remeasured at their newest
stable releases. The 2 standalone binaries are the newest releases of both tools, downloaded again
on 4 December with unchanged byte counts.

## All 4 installations

| Tool and version | Installed payload (bytes) | Scratch install home (bytes) |
| --- | ---: | ---: |
| [Reformed Agent v0.22.0](https://github.com/yungSNAT/reformed-agent/releases/tag/v0.22.0) | 43,504,416 | n/a |
| [Hermes Ultra v0.22.0](https://github.com/sheawinkler/hermes-agent-ultra/releases/tag/v0.22.0) | 53,130,632 | n/a |
| [Hermes Agent v0.23.6](https://github.com/NousResearch/hermes-agent/releases/tag/v0.23.6) | 956,133,554 | 3,103,032,091 |
| [OpenClaw v2026.12.1](https://github.com/openclaw/openclaw/releases/tag/v2026.12.1) | 577,057,690 | 319,657,194 |

## Method

- For Reformed Agent and Hermes Ultra, measure the extracted Linux x86-64 musl executable.
- For Hermes Agent, run the tagged Linux installer in a scratch home with the browser and
  computer-use components disabled. Measure the install directory.
- For OpenClaw, install the pinned npm package globally into a scratch prefix with
  `--allow-scripts=openclaw`. Measure the full prefix, including the installed dependencies.

Directory measurements sum logical file sizes in bytes, excluding symbolic links. Pre-existing
system runtimes or dependencies outside the measured paths are excluded. The scratch install home
shows a separate measurement for the 2 installer-based runs. For Hermes Agent it includes the
install directory, so the columns cannot be added. The 2 standalone binaries had no scratch
install home measurement.
