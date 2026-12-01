# hermes-eval

`hermes-eval` runs benchmark datasets against Hermes Agent rollouts and writes reproducible JSON reports.

## Quick Start

Run the configured smoke benchmark with a deterministic smoke rollout:

```bash
cargo run -p hermes-eval --bin hermes-bench -- \
  --benchmark crates/hermes-eval/benchmarks/configured-smoke.toml \
  --rollout smoke \
  --print-json
```

`--rollout=noop` remains accepted as a compatibility alias for older scripts.

Run against a real `AgentLoop` rollout:

```bash
cargo run -p hermes-eval --bin hermes-bench -- \
  --benchmark crates/hermes-eval/benchmarks/configured-smoke.toml \
  --rollout agent \
  --model nous:Hermes-4-70B \
  --concurrency 2
```

By default, reports are written to `evals/<benchmark>-<timestamp>.json`. Override with `--output`.

Run the seven-surface behavioral harness without model spend:

```bash
cargo run -p hermes-eval --bin hermes-bench -- \
  --benchmark crates/hermes-eval/benchmarks/live-behavioral-sota.toml \
  --rollout smoke \
  --output /tmp/hermes-live-behavioral-smoke.json \
  --print-json
```

Use the same manifest with `--rollout agent` for live interactive behavior checks.

## Concurrent session memory

On Linux, `session_memory` starts N one-shot sessions at once against a local mock provider and prints one JSON line with the peak and median of their summed resident (RSS) and proportional (PSS) memory. Each session runs the command after `--` through `setsid(1)`, so it leads its own POSIX session and process group and no process outside that session can join the group, with only `PATH`, its own `HOME` and its own `HERMES_HOME` in its environment. Its `config.yaml` is the template with `{base_url}` replaced by that session's URL on the mock, so any agent that reads `config.yaml` from `HERMES_HOME` can be measured. The mock answers `POST .../chat/completions` after `--delay-ms` and anything else with 404. A template without `{base_url}` is refused, as are a session home already in `--work` and a command that does not exist, is not a file or has no execute bit (a bare name is looked up in the absolute entries of the runner's `PATH`), and so is a `/proc` whose `self/status` does not give the runner's pid as its only `NSpid` (one from another pid namespace, or a kernel that does not report `NSpid`). A minimal template:

```yaml
model:
  default: mock
  provider: custom
  base_url: "{base_url}"
  api_key: local-mock
```

```bash
cargo run --release -p hermes-eval --example session_memory -- --sessions 5 --delay-ms 2000 \
  --config config.yaml --work /tmp/session-memory -- target/release/hermes-agent-ultra -z 'Reply with ok.'
```

A session counts every process in its group whilst the session itself is not yet reaped (until then its pid, and so its group id, cannot be reused), every descendant of one, and every process counted in the previous sample that is still the same process (same pid and start time) with its descendants, so a helper that leaves the group and loses its parent stays counted. Each process counts for the session it was found for whilst that session was unreaped (the group it was in, or the session of the counted process it descends from), never for one whose old pid or group id it has. `/proc` is read before sessions that have exited are reaped, so a helper a session starts just before it exits is found in its group. A process's sizes are added only if its pid still has the start time read for it once they are read, so sizes read after the pid passed to another process are dropped. Sampling ends when every session is reaped and no counted process is left in its group, or at `--timeout-ms`. A sample that finds no session process, or whose processes all exit before their sizes are read, is skipped, never counted as zero. A run is marked `"valid": false`, with its reasons in `invalid`, and exits 1 when a session failed or made no chat request, no sample measured all N sessions whilst each had a chat request in flight (`peak_concurrent_sessions`; a session is measured at a sample that adds the sizes of a process counted for it, with its chat request in flight both before `/proc` is read and after the sizes are, so one that exits before a sample sees its request, or whose sizes are dropped, leaves the run invalid), no sample was taken, `/proc` could not be read or did not show a running session, PSS could not be read for a process, or the run timed out. Compare valid runs only.

At the end, every process cleanup finds is stopped with SIGSTOP, so it cannot start another fork: those counted in the last sample that are still the same process, their descendants, and every process in the group of a session not yet reaped (one that timed out, say). `/proc` is read again until a read finds nothing new, at most 5 times, and each stopped process is then sent SIGKILL; the processes cleanup misses are listed under Limits. `left_running` counts the processes signalled, not those that died: whether each signal was delivered is not read, so a process the runner may not signal is still counted. Before each signal the runner takes a pidfd on the pid, then checks the pid's start time again; a pid that now names another process is skipped and counted in `reused_ids_skipped`, and the signal goes through the pidfd, so it cannot reach a process given the pid after the check. The pidfd is closed before the next pid, so cleanup needs one free descriptor however many processes it signals.

When `/proc` cannot be read at cleanup, the sessions not yet reaped (and the `--version` command, if it timed out) are stopped and killed through pidfds, with no start-time check, as a child not yet reaped keeps its pid, and `invalid` says so. Of their other processes, those an earlier cleanup read stopped are killed if their `stat` can still be read, and otherwise stay stopped; the rest keep running. When the runner itself fails after the sessions start (it cannot start a session, check whether one has exited, or open a pidfd), it prints no report and exits 1: each session not yet reaped, and the `--version` command if not yet reaped, is killed by pid as the runner exits, and every other process the sessions started keeps running, or stays stopped if a cleanup read stopped it.

Limits:

- The figures are totals over all N sessions. The peak is the largest sum at one sample, not a sum of per-process peaks.
- Samples are taken every `--interval-ms` at best, so a process or allocation shorter than that is missed and the peak is a lower bound. Reading `/proc` takes longer as processes grow in number and size, so the effective interval is `elapsed_ms` divided by `samples`.
- RSS counts a shared page once per process. PSS divides it amongst them, and falls when unrelated processes on the host map the same files.
- Swap and kernel memory are not counted.
- A process the session did not start, such as a helper an outside daemon starts for it, is not counted; nor is one that leaves its group and loses its parent before any sample sees it. Once a session is reaped, a process of its group counts only if it was counted in the previous sample or descends from one that was, so one whose parent exits between 2 samples before any sample sees it is missed, even in the group.
- A child between `vfork` (or `posix_spawn`) and `exec` shares its parent's memory but has its own `/proc` entry, so a sample in that window counts that memory twice.
- The median runs from the first spawn until the last group empties, so a lingering helper pulls it down.
- Signals go through pidfds, which need Linux 5.3 or later; the runner opens one on itself before any session starts and exits 1 if it cannot. Start times are in clock ticks, so a process that starts in the same tick as a counted one, after that one has exited and been reaped and its pid has come round again, passes every start-time check: it can be counted for that one's session, its sizes added, and it can be stopped and killed (SIGSTOP and SIGKILL), which a runner run as root can do to any user's process. A process is taken as a descendant from the parent pid in its `stat`, and `/proc` is read one process at a time, so if a pid passes from one process to another during one read (a counted process's pid to an unrelated one, or the other way round), an unrelated process can be taken as a counted one's child, counted, stopped and killed. A process forked after the last cleanup read is not killed, nor is a process not counted in the last sample whose parent exited before the first cleanup read (a double fork after the last sample).
- A session counts as measured when its chat request is in flight before `/proc` is read and again after the sizes are, so a request that ends and a next one that starts in between count as one request in flight throughout.
- A process whose main thread has exited whilst its other threads run shows as a zombie in `/proc/<pid>/stat`, so it is not counted, stopped or killed, and its group can look empty and end sampling early.
- Interrupting the runner (Ctrl-C, say) leaves the sessions running: each leads its own POSIX session, so the terminal's signal reaches the runner alone, and nothing is cleaned up.
- One run gives one figure with no spread; repeat runs to see it.

## Dataset Format

Datasets are `.toml` or `.json` files with:

- `benchmark`: metadata (`id`, `name`, `source`, `version`)
- `tasks[]`: each task includes:
  - `task_id`, `instruction`
  - optional `category`, `context`, `timeout_secs`
  - optional heuristic checks: `expected_contains`, `expected_regex`, `expected_any`, `min_length`
  - optional `judge_prompt` for LLM-as-judge (enabled via `HERMES_EVAL_LLM_JUDGE=1`)

LLM judge settings:

- `HERMES_EVAL_JUDGE_API_KEY` (or `OPENAI_API_KEY`)
- `HERMES_EVAL_JUDGE_BASE_URL` (default `https://api.openai.com/v1`)
- `HERMES_EVAL_JUDGE_MODEL` (default `gpt-4o-mini`)
