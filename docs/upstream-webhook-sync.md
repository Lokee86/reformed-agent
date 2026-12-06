# Upstream Webhook Queue Sync

This runbook describes the webhook-driven sync path that complements cron-based
syncing.

## Why This Exists

Cron polling works, but webhook-triggered syncs reduce lag and wasted runs:

- Upstream push event arrives immediately
- Event is queued
- Worker processes event and runs `scripts/sync-upstream.sh`
- Risk gate blocks sensitive diffs for review/implementation

This allows fast sync for low-risk deltas while preserving safety for parity work
that needs manual coding.

## Components

- `hermes-upstream-sync listen`
  - Receives GitHub webhook `push` events
  - Verifies `X-Hub-Signature-256` with `GITHUB_WEBHOOK_SECRET`. Unsigned requests are allowed only in loopback mode.
  - Filters by expected upstream repo/ref
  - Publishes to queue backend
- `scripts/upstream_webhook_sync.py worker`
  - Consumes queue event
  - Runs `scripts/sync-upstream.sh` with strict risk gate
  - Runs adversarial red-team gate by default (disable with `--no-redteam-gate`)
  - Can run consolidated elite gate (`--elite-gate`, command override via `--elite-cmd`)
  - Passes PR labels (`--pr-labels`) through to sync script for auto-labeled parity PRs
  - Runs CLI command/action parity drift check (`HEAD` vs `upstream/main` or event SHA)
  - Runs full global parity audit chain (matrix/status/intent/adapter/divergence/queue/proof)
  - Emits machine-readable drift artifacts under `.sync-reports/cli-surface-drift-*.json`
  - Emits global parity artifacts under `.sync-reports/global-parity-drift-*.json`
  - Comments parent upkeep issue (`#13` by default) when drift is detected
  - Comments global parity epic issue (`#19` by default) when global parity gate drifts
  - Auto-opens tagged parity drift issues for new drift fingerprints
  - Auto-creates per-upstream-commit upkeep issues with SHA-level dedupe/state
    - default parent tracker issue: `#43`
    - default state file: `.sync-reports/upkeep-commit-queue-state.json`
  - Classifies result:
    - `done`: merged/cherry-picked and branch/PR flow completed
    - `risk_blocked`: strict gate matched high-risk paths
    - `conflict`: merge/cherry-pick conflict
    - `dead`: repeated transient failures exhausted retries

## Queue

The listener and worker use a durable local SQLite queue in
`.sync-queue/upstream-events.db`. Existing `--backend sqlite` and
`UPSTREAM_SYNC_BACKEND=sqlite` settings still work. SQS and Kafka settings
are rejected at startup. If an older configuration used SQS or Kafka, pause
new intake and use the previous release to finish or account for every pending
delivery before upgrading. Set the backend to SQLite before restarting either
service.

## End-to-End Flow

1. GitHub sends `push` webhook for `NousResearch/hermes-agent` `refs/heads/main`.
2. Listener validates signature and scope filters.
3. Event is enqueued.
4. Worker dequeues event and runs:
   - `scripts/sync-upstream.sh --strict-risk-gate ...`
5. If sync succeeds:
   - branch/PR path proceeds (or direct mode if configured)
6. If strict risk gate blocks or conflict occurs:
   - event is marked terminal (`risk_blocked` / `conflict`)
   - implementation work is required before parity is restored

## Where Coding Work Happens

Coding implementation occurs when the worker hits terminal non-green outcomes:

- `risk_blocked`
  - high-risk files changed upstream
  - expected path: implement/port changes safely in this fork
- `conflict`
  - rebase/cherry-pick/merge conflict resolution with behavior-preserving edits

Optional assist hook (`UPSTREAM_SYNC_ASSIST_CMD`) can run automatically on
`risk_blocked`, `conflict`, or terminal retry exhaustion to open/trigger your
Nous/Codex workflow.

## Nous/Codex Assist Integration

Set a command that the worker runs with event/report context:

```bash
export UPSTREAM_SYNC_ASSIST_CMD='echo "assist on $UPSTREAM_SYNC_OUTCOME $UPSTREAM_SYNC_REPORT_PATH"'
```

The worker exports:

- `UPSTREAM_SYNC_DELIVERY_ID`
- `UPSTREAM_SYNC_REPOSITORY`
- `UPSTREAM_SYNC_REF`
- `UPSTREAM_SYNC_AFTER_SHA`
- `UPSTREAM_SYNC_OUTCOME`
- `UPSTREAM_SYNC_REPORT_PATH`

You can replace the `echo` command with a Nous invocation script that opens a
task to port blocked upstream changes.

## Quick Start (SQLite)

The listener speaks plain HTTP and has no TLS of its own, and GitHub signs
only the body, so anyone who can read the traffic can resend a delivery. Keep
it on a loopback address, as below, and let GitHub reach it through a
TLS-terminating reverse proxy or tunnel on the same machine. Use
`--host 0.0.0.0` only when that proxy runs on another host and the network
between them is private.

Every request through such a front end reaches the listener from one
address, so they all share the listener's per-address limits. The front end
must therefore read each request body in full before it forwards the
request, and must time out slow clients itself. One that streams bodies
through lets a single client that sends its body slowly make deliveries
fail.

Start the listener with `GITHUB_WEBHOOK_SECRET` set. The launchd wrapper uses the same native listener.

```bash
cargo run --locked -q -p hermes-upstream-sync -- listen \
  --backend sqlite \
  --sqlite-path .sync-queue/upstream-events.db \
  --host 127.0.0.1 \
  --port 8099 \
  --path /github/upstream-sync \
  --expected-repo NousResearch/hermes-agent \
  --expected-ref refs/heads/main
```

For unsigned local testing, add `--allow-unsigned` and keep a loopback host. The launchd
wrapper and legacy Python `listen` command select that mode if the secret is unset.
The listener writes to the SQLite queue used by the worker below.

Start worker:

```bash
python3 scripts/upstream_webhook_sync.py worker \
  --backend sqlite \
  --sqlite-path .sync-queue/upstream-events.db \
  --repo-root /Users/sheawinkler/Documents/Projects/hermes-agent-ultra \
  --strategy merge \
  --strict-risk-gate \
  --draft-pr \
  --pr-labels upstream-sync,parity-sync \
  --redteam-cmd "cargo run --locked -q -p hermes-parity-tools -- run-redteam-gate" \
  --elite-gate \
  --elite-cmd "cargo run --locked -q -p hermes-parity-tools -- run-elite-sync-gate" \
  --elite-rollback-cmd "git reset --hard origin/main"
```

Optional parity drift flags:

```bash
python3 scripts/upstream_webhook_sync.py worker \
  --parity-upstream-ref upstream/main \
  --parity-parent-issue 13 \
  --parity-labels parity,parity-upkeep
```

Upkeep commit queue flags:

```bash
python3 scripts/upstream_webhook_sync.py worker \
  --upkeep-commit-parent-issue 43 \
  --upkeep-commit-labels parity,parity-upkeep,upstream-sync \
  --upkeep-commit-max-per-event 40
```

Disable drift checks or issue auto-open:

```bash
python3 scripts/upstream_webhook_sync.py worker \
  --disable-parity-drift-check \
  --no-parity-open-issues
```

Disable global parity checks or issue auto-open:

```bash
python3 scripts/upstream_webhook_sync.py worker \
  --disable-global-parity-check \
  --no-global-parity-open-issues
```

Disable upkeep commit queue issueing:

```bash
python3 scripts/upstream_webhook_sync.py worker \
  --disable-upkeep-commit-queue
```

Disable automatic per-event summary publishing:

```bash
python3 scripts/upstream_webhook_sync.py worker \
  --disable-summary-publish
```

## launchd Deployment (Recommended on macOS)

Install the pinned Rust toolchain before setup. For an existing installation, rerun setup after pulling this change. Setup records Cargo's absolute path and its toolchain directories in the listener's plist, which launchd starts with a restricted environment.

Single-command guided setup (recommended):

```bash
bash scripts/setup-upstream-webhook-launchd.sh
```

This command will:

- scaffold/update launchd plist files and env file
- show what is already configured (with secret masking)
- auto-generate `GITHUB_WEBHOOK_SECRET` if missing
- prompt for remaining missing critical values in interactive terminals
- load/start listener + worker and print final status/log tails
- enforce dev-only runtime guardrails (role + hostname)

After auto-generation, copy `GITHUB_WEBHOOK_SECRET` from the env file to the
GitHub webhook `Secret` field for signature verification.

Non-interactive examples:

```bash
bash scripts/setup-upstream-webhook-launchd.sh --show-only
bash scripts/setup-upstream-webhook-launchd.sh --no-auto-secret
```

### Dev/Runtime Separation Guard

Launch wrappers now require:

- `UPSTREAM_SYNC_RUNTIME_ROLE=dev`
- `UPSTREAM_SYNC_ALLOWED_HOSTNAME` matching the local host

These are auto-populated by the installer for your current machine. If the env
file is copied to a runtime/agent host, listener/worker startup will refuse to
run unless the guard is explicitly bypassed with:

- `UPSTREAM_SYNC_DISABLE_DEV_GUARD=1` (not recommended)

Install user agents:

```bash
bash scripts/install-upstream-webhook-launchd.sh
```

Inspect status and logs:

```bash
bash scripts/status-upstream-webhook-launchd.sh
```

Uninstall agents:

```bash
bash scripts/uninstall-upstream-webhook-launchd.sh
```

The installer creates:

- `~/Library/LaunchAgents/com.hermes_agent_ultra.upstream_webhook_listener.plist`
- `~/Library/LaunchAgents/com.hermes_agent_ultra.upstream_webhook_worker.plist`
- `~/.hermes-agent-ultra/upstream-webhook-sync.env` (runtime config + secrets)
- Logs under `~/.hermes-agent-ultra/logs/`

Relevant env keys in `~/.hermes-agent-ultra/upstream-webhook-sync.env`:

- `UPSTREAM_SYNC_DISABLE_PARITY_DRIFT_CHECK=0|1`
- `UPSTREAM_SYNC_ELITE_GATE=0|1`
- `UPSTREAM_SYNC_ELITE_CMD="cargo run --locked -q -p hermes-parity-tools -- run-elite-sync-gate"`
  - An env file installed when the gate was `python3 scripts/run-elite-sync-gate.py` (since removed) keeps that value, and with `UPSTREAM_SYNC_ELITE_GATE=1` every sync then fails at the gate: rerun the installer, which replaces only that exact value, or edit the key.
- `UPSTREAM_SYNC_ELITE_ROLLBACK_CMD=<optional rollback command>`
- `UPSTREAM_SYNC_PARITY_UPSTREAM_REF=upstream/main`
- `UPSTREAM_SYNC_PARITY_PARENT_ISSUE=13`
- `UPSTREAM_SYNC_PARITY_LABELS=parity,parity-upkeep`
- `UPSTREAM_SYNC_PARITY_OPEN_ISSUES=1|0`
- `UPSTREAM_SYNC_DISABLE_GLOBAL_PARITY_CHECK=0|1`
- `UPSTREAM_SYNC_GLOBAL_PARITY_PARENT_ISSUE=19`
- `UPSTREAM_SYNC_GLOBAL_PARITY_LABELS=parity,parity-upkeep`
- `UPSTREAM_SYNC_GLOBAL_PARITY_OPEN_ISSUES=1|0`
- `UPSTREAM_SYNC_GLOBAL_PARITY_MAX_QUEUE_COMMITS=0` (0 = full upstream missing range)
- `UPSTREAM_SYNC_UPKEEP_COMMIT_STATE_PATH=.sync-reports/upkeep-commit-queue-state.json`
- `UPSTREAM_SYNC_SUMMARY_SINK_ORDER=contextlattice,github,local`
- `UPSTREAM_SYNC_SUMMARY_CONTEXT_PROJECT=<repo-name>`
- `UPSTREAM_SYNC_SUMMARY_CONTEXT_TOPIC_PATH=ops/upstream-sync`
- `UPSTREAM_SYNC_SUMMARY_CONTEXT_FILE_NAME=ops/upstream-sync.md`
- `UPSTREAM_SYNC_SUMMARY_CONTEXT_TIMEOUT_SECS=8`
- `UPSTREAM_SYNC_SUMMARY_GITHUB_ISSUE=13`
- `UPSTREAM_SYNC_SUMMARY_LOCAL_PATH=<repo>/.sync-reports/upstream-sync-summary-fallback.log`

Summary publishing behavior:

- Default sink chain is ContextLattice-first.
- If ContextLattice is unavailable, worker falls back to GitHub issue comment (if configured).
- If GitHub fallback is unavailable, worker appends summary to local fallback log path.

## Recovering a Row Left `processing`

The worker marks a delivery `processing` while its sync runs. No worker
claims such a row again, and it stays `processing` when:

- the worker was killed with `SIGKILL`, crashed or lost power;
- the worker could not write the outcome (it exits 1 and names the row);
- the Rust worker was stopped (SIGTERM or SIGINT) after its sync wrote its
  report: by then the sync may have opened an issue, pushed a branch or
  opened a PR, so the row is not put back (it exits 1 and names the row).

Settle every such row with one command, given the worker's own flags (at
least `--repo-root`, `--sqlite-path` and the assist hook):

```bash
cargo run --locked -q -p hermes-upstream-sync -- worker --recover \
  --repo-root . \
  --sqlite-path .sync-queue/upstream-events.db
```

It exits 0 once every row is settled, else 1 with the reason; run it again
once the cause is fixed. Exit 0 does not mean no sync runs: a group left
running (step 3) still ends its row `dead` with exit 0. Run it in the
worker's PID namespace on the worker's host (`docker exec` into the
worker's container, not a new container): from another namespace or host
it cannot see the sync's group, takes the sync as ended and can put its
row back to `pending` whilst that sync still runs, so both can publish.
It:

1. Refuses to start while a `hermes-upstream-sync worker` runs on the
   queue: workers share a lock on the file named by `--sqlite-path` with
   `.lock` added, and recovery takes it alone. The Python worker takes no
   lock, so stop it first.
2. Refuses, changing no row and signalling no process, when a row has a
   sync recorded and `<repo-root>/.sync-reports` cannot be opened or does
   not exist (a folder that opens but fails part-way through being read
   ends the row as in step 5). The worker makes that folder before its
   first claim, so its absence means `--repo-root` names another folder or the folder was
   removed. Give the checkout the worker ran in. If the folder was removed,
   recreating it empty makes every recorded sync count as having written
   no report: do that only after checking each row's delivery as in step 5.
3. Ends the sync each attempt started, if it still runs. The worker
   records the sync's process group and its leader's start time when the
   sync starts. Only a group whose leader still runs with that start time
   is taken as the sync's: recovery sends it SIGTERM, then SIGKILL after
   5 s, and fails if it still runs. A group led by a process with another
   start time (a later process that took the id, or the sync seen through
   a clock stepped since), or a group whose leader has exited whilst
   members run on, is not signalled: the row ends as in step 5.
4. Puts a row back to `pending` only when its sync had no effect: it wrote
   no `upstream-sync-*.txt` in `.sync-reports` modified since 2 s before
   the claim (the margin covers file systems that keep whole seconds, so a
   report another run finished in those 2 s also counts, ending the row as
   in step 5). The sync writes its report's header before any step that
   reaches GitHub. The attempt stays counted, but the row runs once more
   even if that passes `--max-attempts`.
5. Otherwise ends the row `dead`, with `outcome unknown, not run again:`
   and the reason as its error, and runs the assist hook for it with the
   outcome `dead` and `UPSTREAM_SYNC_REPORT_PATH` empty. The hook runs at
   most once: a crash between the write and the hook loses it. That covers
   a report since the claim, a claim time or report it cannot read, a
   group it cannot tell is the sync's, and a row with no sync recorded
   (left by the Python worker, or by a worker killed before it recorded the
   sync or that failed to record it). Check the `chore/upstream-sync-*`
   branches, PRs and issues before queueing that delivery again. A row
   with no sync recorded may still have a sync running: find it with
   `pgrep -af sync-upstream`. A row with a group left running may still
   have that group's processes running: list them with
   `pgrep -g <group>` for the group named in the error (Linux and macOS;
   `ps -o pid,lstart,args -p <pid>` shows one in detail). End them before
   a worker starts.

Each outcome write changes a row only while it is `processing`, so running
the command again never gives a row a second outcome. A SIGTERM or SIGINT
sent to recovery's process alone does not stop it: it settles the remaining
rows, cuts each of their hooks short and exits 143 or 130. Ctrl+C at a
terminal also reaches the `ps` and `kill` processes recovery runs, which
share its process group: if the signal ends a `ps` that is reading the process
list, recovery exits 1 and leaves the remaining rows `processing` for the
next run.

Limits: a process the sync started that left its process group (`setsid`)
is not tracked. The checks after the sync (CLI and global parity drift,
upkeep issues) are not tracked either, but a row whose sync got that far
wrote a report and is never run again. The leader's start time is checked
once, to the second. Every later read asks only whether a group of that id
has members, so until the SIGKILL (up to about 5 s later) recovery takes
any group holding the id as the sync's: if the sync's group ends and a new
group gets the id between any 2 of those reads or between a read and a
signal (between 2 reads, a 50 ms wait and one process listing; between
a read and a signal, a log line and the launch of `kill`; none has a hard
bound under load), that group is signalled. A new leader that took the
id within the recorded second also passes the check, as does one started
as long after that second as the clock has since been stepped back. Each
case needs the system's process ids to come round to the same number in
that time.
Recovery sees only the processes of its own PID namespace and host (see
above). A `--repo-root` naming another checkout that has its own
`.sync-reports` is not detected. The worker
itself, outside recovery, still retries a sync it killed at its timeout
or could not wait for, even after that sync wrote its report, so such a
row can open a second branch and PR. Recovery is run by hand: there is no
lease, so unattended use needs a person or supervisor to run it after a
worker dies.

## Reliability Notes

- Keep strict risk gate enabled for unattended runs.
- Do not auto-bypass risk gates in production.
- Keep retry count modest (`--max-attempts`) to avoid repeated unsafe retries.
