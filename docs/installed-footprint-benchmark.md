# AI agent CLI installed footprint benchmark

Reformed Agent v0.22.0 had the smallest installed payload of the 4 AI agent CLIs measured on
Linux x86-64 on 28 November 2026. Its extracted executable was 43,504,416 bytes (41.49 MiB),
18.1% smaller than its upstream Hermes Ultra v0.22.0, the next smallest payload.

## All 4 installations

| Tool and version | Installed payload (bytes) | Scratch install home (bytes) |
| --- | ---: | ---: |
| [Reformed Agent v0.22.0](https://github.com/yungSNAT/reformed-agent/releases/tag/v0.22.0) | 43,504,416 | n/a |
| [Hermes Ultra v0.22.0](https://github.com/sheawinkler/hermes-agent-ultra/releases/tag/v0.22.0) | 53,130,632 | n/a |
| [Hermes Agent v0.23.4](https://github.com/NousResearch/hermes-agent/releases/tag/v0.23.4) | 946,291,146 | 3,091,132,690 |
| [OpenClaw v2026.11.10](https://github.com/openclaw/openclaw/releases/tag/v2026.11.10) | 575,152,304 | 314,412,253 |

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
