# AI agent CLI installed footprint benchmark

Reformed Agent v0.22.0 had the smallest installed payload of the 4 AI agent CLIs measured on
Linux x86-64. Its extracted executable was 43,504,416 bytes (41.49 MiB), 18.1% smaller than its
pre-fork build v0.22.0, the next smallest payload. First measured on 28 November 2026 and
rechecked on 4 December 2026, when Hermes Agent and OpenClaw were remeasured at their newest
stable releases. The 2 standalone binaries are the newest releases of both tools, downloaded again
on 4 December with unchanged byte counts.

## All 4 installations

| Tool and version | Installed payload (bytes) | Scratch install home (bytes) |
| --- | ---: | ---: |
| [Reformed Agent v0.22.0](https://github.com/yungSNAT/reformed-agent/releases/tag/v0.22.0) | 43,504,416 | n/a |
| [Pre-fork build v0.22.0](https://github.com/yungSNAT/reformed-agent/blob/1b1d4677e3bd705673d368c82fd9e96385798dfd/docs/installed-footprint-benchmark.md#all-4-installations) | 53,130,632 | n/a |
| [Hermes Agent v0.23.6](https://github.com/NousResearch/hermes-agent/releases/tag/v0.23.6) | 956,133,554 | 3,103,032,091 |
| [OpenClaw v2026.12.1](https://github.com/openclaw/openclaw/releases/tag/v2026.12.1) | 577,057,690 | 319,657,194 |

## Method

- For Reformed Agent and its pre-fork build, measure the extracted Linux x86-64 musl executable.
- For Hermes Agent, run the tagged Linux installer in a scratch home with the browser and
  computer-use components disabled. Measure the install directory.
- For OpenClaw, install the pinned npm package globally into a scratch prefix with
  `--allow-scripts=openclaw`. Measure the full prefix, including the installed dependencies.

Directory measurements sum logical file sizes in bytes, excluding symbolic links. Pre-existing
system runtimes or dependencies outside the measured paths are excluded. The scratch install home
shows a separate measurement for the 2 installer-based runs. For Hermes Agent it includes the
install directory, so the columns cannot be added. The 2 standalone binaries had no scratch
install home measurement.

## Release download, install and gateway start against a comparable Rust rewrite

Measured on 4 December 2026 on 1 machine: Reformed Agent v0.22.0 against
[itsflownium/mercury-hermes-rust-rewrite v0.2.0-main.477](https://github.com/itsflownium/mercury-hermes-rust-rewrite/releases/tag/v0.2.0-main.477),
its newest release that day, a prerelease published at 04:03 UTC. The runs began at 07:04 UTC. Reformed Agent was ahead
on every row below except processes, where both ran 1.

| Item | Archive | Bytes | SHA-256 |
| --- | --- | ---: | --- |
| Reformed Agent v0.22.0 | `hermes-linux-x86_64.tar.gz` | 19,111,557 | `76b1fc251a1314fc30ca9a6b78708071d214a3709fa8a563378126d70b781afc` |
| mercury-hermes-rust-rewrite v0.2.0-main.477 | `Hermes-linux-x86_64.tar.gz` | 110,172,279 | `b7bb023d779698c45d0a9f88a9ff92970a1358c0699d616c6769bb818fa9554a` |
| mercury-hermes-rust-rewrite v0.2.0-main.477 | `Hermes-linux-amd64.deb` | 87,161,462 | `36f2e1f501f4ef42d35c718978949d4985ad0cd37414dd720de9c193f0b7f481` |

The Reformed Agent hash equals the one in the release's `SHA256SUMS`. For the other tool, the hash computed on the
machine equals the one the release page reports. The `.deb` is listed only for its size.

| Row | Reformed Agent v0.22.0 | mercury-hermes-rust-rewrite v0.2.0-main.477 | Ratio (other / Reformed) | Ahead |
| --- | ---: | ---: | ---: | --- |
| Download, `.tar.gz` bytes | 19,111,557 | 110,172,279 | 5.8 | Reformed Agent |
| Installed bytes, extracted `.tar.gz` | 43,238,136 | 266,899,713 | 6.2 | Reformed Agent |
| Files installed | 1 | 3,004 | 3,004 | Reformed Agent |
| Extra system libraries needed | none beyond libc, libm and libgcc_s | 158 packages, 119 MB download, 542,087,168 bytes installed | n/a | Reformed Agent |
| Gateway start to first health response, cold, median (range), s | 0.4247 (0.2874 to 0.4597) | 0.6901 (0.6778 to 0.8706) | 1.6 | Reformed Agent |
| Gateway start to first health response, warm, median (range), s | 0.0617 (0.0452 to 0.0654) | 0.1863 (0.1844 to 0.1882) | 3.0 | Reformed Agent |
| Gateway RSS, whole process tree, 15 s after ready, median of 3 (range), KiB | 23,268 (23,204 to 23,444) | 41,876 (41,384 to 42,212) | 1.8 | Reformed Agent |
| Gateway PSS, same moment, median of 3, KiB | 21,357 | 39,441 | 1.8 | Reformed Agent |
| Processes in the tree | 1 | 1 | 1.0 | Level |
| Idle CPU over the next 10 s, % of 1 core (3 runs) | 0.0, 0.0, 0.0 | 0.2, 0.1, 0.2 | n/a | Reformed Agent |

Ratios are the other tool's figure divided by Reformed Agent's, rounded to 1 decimal place. The `--version` rows are
left out because they are not like for like: the other tool's binary cannot print a version without a display (with
none set it exits 101 with `Create event loop: ... neither WAYLAND_DISPLAY nor WAYLAND_SOCKET nor DISPLAY is set`), so
timing it measures that failure.

Raw runs, in seconds. Reformed Agent gateway, cold: 0.425, 0.287, 0.460, 0.447, 0.368; warm: 0.062, 0.060, 0.062,
0.063, 0.045, 0.061, 0.065, 0.063, 0.062, 0.061. Other tool's gateway, cold: 0.690, 0.687, 0.678, 0.871, 0.745; warm:
0.188, 0.187, 0.186, 0.185, 0.188, 0.184, 0.185, 0.188, 0.188, 0.185.

### What each archive holds

Of the other tool's 266,899,713 installed bytes in 3,004 files, 157,492,272 are its single executable (which includes
an embedded terminal core), 52,606,159 in 1,041 files a bundled CPython 3.13 runtime, 836,576 a Python host
executable, 54,922,475 in 1,946 files a WhatsApp bridge (Node modules; Node itself is not bundled), and 1,042,231 in
15 files licences, an icon and a desktop file. Its `--version` ran into its window-system start-up (`iced_winit`), so
its desktop window is part of what it ships. The Reformed Agent archive holds 1 executable. The comparison is between what each
ships, not between equal feature sets.

### How the gateway comparison was measured

- Machine: a GitHub codespace with 4 cores and 16 GiB, running Ubuntu 24.04.5, Linux 6.8.0-1070-azure, on an AMD
  EPYC 9V74, as an unprivileged user. Superuser access was used only to install libraries and to drop the page cache.
- Both archives were downloaded from their release pages and extracted into a scratch folder. Sizes sum logical file
  sizes in bytes (`find -type f -printf %s`), excluding symbolic links.
- Libraries for the other tool: its binary would not load without them (`libgtk-3.so.0` and `libasound.so.2` were
  missing), so the packages in its `.deb` dependency list were installed with
  `apt-get install -y libwebkit2gtk-4.1-0 libgtk-3-0t64 libasound2t64 libxdo3 libdbus-1-3 libxkbcommon-x11-0`.
  The row counts the packages, download and installed bytes that added to the machine (dpkg delta 529,382 KiB).
- Each start used a fresh, empty home folder and an environment of only `PATH`, `HOME` and `LANG`, with no display,
  provider, key or profile. Reformed Agent ran `hermes gateway run` and was polled on `GET /api/health` at the port it
  opened, found from its listening sockets. The other tool ran
  `hermes gateway run --port 18765 --data-dir <home>/d` and was polled on `GET /health`.
- Start to first health response is the time from process start to the first HTTP 200, polled every 5 ms. Cold runs
  dropped the page cache before each of 5 runs. Warm runs discarded 1 run, then took 10.
- Memory used 3 runs per tool, separate from the timing runs. It sums `VmRSS` and `Pss` over the whole process tree
  15 s after the first health response. Idle CPU is user plus system ticks over the next 10 s. Each tree was a
  single process in both cases.

### Caveats

- The health endpoints and ports differ (`/api/health` against `/health`, a port found by scanning against a fixed
  one). Reformed Agent's scan adds at most a few milliseconds of polling to its time. Neither gateway had a provider
  configured. The other tool's README describes its gateway as a documented subset; Reformed Agent's also serves cron
  and webhooks.
- The other tool's release is a prerelease whose tag changes several times a day. An earlier run in another
  codespace (AMD EPYC 7763) gave the same pattern for it (cold median 0.744 s, warm 0.183 s, RSS 41 to 42 MiB).
  Only the second run is tabled, so both tools share 1 machine and session.
- The other tool's system libraries are a cost of running it, not part of its archive. They are counted in their own
  row and not in the installed bytes.
- Reformed Agent v0.22.0 needed its home folder to exist before the gateway would start: with an empty home it exited
  because the desktop runtime could not resolve the profile directory used by that release.
  The runs created that folder empty first. This is fixed on `main` since and not yet released. The other tool needed
  no such step.
- The other tool's gateway was given a data folder with `--data-dir`; Reformed Agent used its default home under the
  scratch home.
- The network was idle, not off. Downloads and package installs had finished before timing; network use by either
  gateway was not monitored.
- 1 machine, 1 session. Not measured: memory during a turn (no local model server was built), and the other tool's
  desktop window start-up (it needs a display).

These are footprint and start-up figures from 1 machine, not a general speed comparison.
