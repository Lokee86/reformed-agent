//! The worker loop (`worker_loop`, `run_sync_for_event` and
//! `maybe_run_assist_hook` in the script): claim the oldest pending queue
//! row, run `scripts/sync-upstream.sh` for it, run the upkeep, CLI drift and
//! global parity checks, then record the outcome: `done`, `conflict` or
//! `risk_blocked`, else a failed attempt that goes back to `pending` until
//! the last attempt makes it `dead`. The assist hook runs after a
//! `conflict`, `risk_blocked` or `dead` outcome.
//!
//! Not here yet: summary publishing. The loop does what the script does
//! with `--disable-summary-publish`.
//!
//! Stopping (new; the script had no stop and a signal killed it with the
//! row left `processing` and its children running): once [`Tools::stop`]
//! is set, the running child's process group is killed, a row whose sync
//! did not finish goes back to `pending` with its attempt not counted, a
//! row whose sync finished keeps its own status, and the loop returns
//! without claiming another row.
//!
//! A stop after the sync wrote its report leaves the row `processing`, as
//! the sync may already have reached GitHub. Such a row, and one left by a
//! worker ended by `SIGKILL`, a crash or a failed outcome write, is settled
//! by [`recover`] (`worker --recover`, described in
//! `docs/upstream-webhook-sync.md`). Each outcome write changes a row only
//! while it is `processing`, so a row never gets a second outcome. There is
//! no lease: no worker reclaims a `processing` row by itself.
//!
//! Where the port differs from the script:
//!
//! - Where the script raised and stopped the worker with the row left
//!   `processing` for good, the port records an outcome. Whether the sync
//!   finished is fixed once its exit status is known: exit 0, or a
//!   `conflict` or `risk_blocked` report. A finished sync ends the row with
//!   its own status (`done` for exit 0) whatever fails after it (its output
//!   cannot be decoded or collected, its report cannot be read, a check
//!   fails, the hook fails), so the sync, which opens a branch and a PR or
//!   issue on each run, never runs twice for one delivery; a report or
//!   check error is added to the note as `check_error=<error>`. After exit
//!   0 the checks run even when the report cannot be read, with the outcome
//!   `unknown`. A sync that did not finish (not started, killed at its
//!   timeout, any other exit, or a report that cannot be read after a
//!   non-zero exit), or a check error after it, is a failed attempt,
//!   retried and then `dead`; the attempt's error is the row's
//!   `last_error`.
//! - The sync's output is decoded lossily (an invalid byte becomes
//!   U+FFFD), where the script raised. A failed sync's `last_error` is the
//!   last 1,000 characters of its own output (stdout, a newline, stderr)
//!   once control characters other than newline and tab are removed; the
//!   script kept them. That text is whatever the sync printed, paths
//!   included.
//! - A row whose delivery id is not a safe file name is `dead` before any
//!   command runs, and the hook does not run for it, where the script ran
//!   the sync and then joined the id into a report path.
//! - A queued payload that `hermes_py::loads` rejects is `dead` when claimed
//!   (see `SqliteQueue::claim_next`). That includes a lone surrogate escape
//!   such as `"\ud800"`, which Python's `json.loads` accepts, so a row the
//!   script would have run is `dead` here.
//! - The assist hook past its 120 s limit has its whole process group
//!   killed, where the script killed only `bash`.
//! - The sync runs with empty standard input and past its timeout has its
//!   whole process group killed, where the script's child inherited
//!   standard input and only it was killed. A report whose modification
//!   time cannot be read is passed over when the newest is sought, where
//!   the script raised. A row made `dead` when claimed runs no hook.
//!   `run_worker` can return at the first empty poll (for tests). The
//!   upkeep check's own differences are in `upkeep.rs`.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use hermes_py::{path_str, str_of, strip, Py};

use crate::command::{
    leader_start, newlines, run_ended, run_with_env, stop_group, Tools, WorkerError,
};
use crate::drift::{maybe_check_cli_surface_drift, truthy, DriftCheck};
use crate::event::{valid_delivery_id, SyncEvent};
use crate::git::git_ref_exists;
use crate::global_drift::{maybe_check_global_parity_drift, GlobalCheck};
use crate::queue::{QueueError, QueueItem, SqliteQueue};
use crate::report::report_status;
use crate::upkeep::{maybe_create_upkeep_commit_issues, UpkeepCheck, STATE_FILE};
use crate::{log, Level};

/// How long the assist hook may run: the script's 120 s.
pub const HOOK_TIMEOUT: Duration = Duration::from_secs(120);

/// The `sync-upstream.sh` flags the worker passes on.
#[derive(Debug)]
pub struct SyncOptions {
    pub strategy: String,
    pub allow_risk_paths: bool,
    pub conflict_label: String,
    pub no_tests: bool,
    pub no_pr: bool,
    pub draft_pr: bool,
    pub pr_labels: String,
    pub run_redteam_gate: bool,
    pub redteam_cmd: String,
    pub run_elite_gate: bool,
    pub elite_cmd: String,
    pub elite_rollback_cmd: String,
    /// The whole run's limit, with the script's 60 s floor already applied.
    pub timeout: Duration,
}

/// The worker's settings, as the script's flags give them.
#[derive(Debug)]
pub struct WorkerConfig {
    pub repo_root: PathBuf,
    pub poll_interval: Duration,
    pub max_attempts: i64,
    pub sync: SyncOptions,
    /// Trimmed; `None` when empty.
    pub assist_cmd: Option<String>,
    /// How long the assist hook may run: [`HOOK_TIMEOUT`].
    pub hook_timeout: Duration,
    pub parity_drift_enabled: bool,
    pub parity_upstream_ref: String,
    pub parity_parent_issue: i64,
    pub parity_labels: Vec<String>,
    pub open_parity_issue: bool,
    pub global_parity_enabled: bool,
    pub global_parity_parent_issue: i64,
    pub global_parity_labels: Vec<String>,
    pub open_global_parity_issue: bool,
    pub global_parity_max_queue_commits: i64,
    pub upkeep_enabled: bool,
    pub upkeep_labels: Vec<String>,
    pub upkeep_parent_issue: i64,
    /// As given: relative to the repository, or empty for the default.
    pub upkeep_state_path: String,
    pub upkeep_max_per_event: i64,
    pub allow_python_test_surfaces: bool,
    /// `utc_now_iso()`.
    pub now: fn() -> String,
}

/// The characters Python's `str.splitlines` breaks at.
const LINE_BREAKS: [char; 10] = [
    '\n', '\r', '\x0b', '\x0c', '\x1c', '\x1d', '\x1e', '\u{85}', '\u{2028}', '\u{2029}',
];

/// A sync whose exit status is known.
struct SyncRun {
    code: i32,
    output: String,
    report_path: String,
    /// The report's outcome, or why it could not be read.
    outcome: Result<String, String>,
    /// The row's status when the sync finished: `done` after exit 0, else
    /// a `conflict` or `risk_blocked` report's. Set from the exit status
    /// and the report alone, before any later step, and never undone.
    finished: Option<String>,
}

/// The `sync-upstream.sh` command line, after `bash`.
fn sync_args(root: &Path, report_dir: &str, options: &SyncOptions) -> Vec<String> {
    let script = path_str(&root.join("scripts").join("sync-upstream.sh"));
    let mut args = vec![
        script,
        "--repo-root".to_string(),
        path_str(root),
        "--mode".to_string(),
        "branch-pr".to_string(),
        "--strategy".to_string(),
        options.strategy.clone(),
        "--report-dir".to_string(),
        report_dir.to_string(),
        "--conflict-label".to_string(),
        options.conflict_label.clone(),
        // The script's flag is `store_true` with a default of true, so it is
        // always passed.
        "--strict-risk-gate".to_string(),
    ];
    let mut flag = |on: bool, yes: &str, no: &str| {
        let chosen = if on { yes } else { no };
        if !chosen.is_empty() {
            args.push(chosen.to_string());
        }
    };
    flag(options.allow_risk_paths, "--allow-risk-paths", "");
    flag(options.no_tests, "--no-tests", "");
    flag(
        options.run_redteam_gate,
        "--redteam-gate",
        "--no-redteam-gate",
    );
    let valued = |args: &mut Vec<String>, name: &str, value: &str| {
        let value = strip(value);
        if !value.is_empty() {
            args.extend([name.to_string(), value.to_string()]);
        }
    };
    valued(&mut args, "--redteam-cmd", &options.redteam_cmd);
    args.push(
        if options.run_elite_gate {
            "--elite-gate"
        } else {
            "--no-elite-gate"
        }
        .to_string(),
    );
    valued(&mut args, "--elite-cmd", &options.elite_cmd);
    valued(
        &mut args,
        "--elite-rollback-cmd",
        &options.elite_rollback_cmd,
    );
    if options.no_pr {
        args.push("--no-pr".to_string());
    }
    if options.draft_pr {
        args.push("--draft-pr".to_string());
    }
    valued(&mut args, "--pr-labels", &options.pr_labels);
    args
}

/// The newest `upstream-sync-*.txt` in `report_dir`, or empty.
fn newest_report(report_dir: &str) -> String {
    let newest = fs::read_dir(report_dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.starts_with("upstream-sync-") && name.ends_with(".txt")
        })
        .filter_map(|entry| {
            Some((
                fs::metadata(entry.path()).ok()?.modified().ok()?,
                entry.path(),
            ))
        })
        .max_by_key(|(modified, _)| *modified);
    newest.map_or_else(String::new, |(_, path)| path_str(&path))
}

/// `run_sync_for_event`: the exit code, stdout and stderr decoded lossily
/// and joined by a newline (a stream that could not be read gives its
/// error instead), the report the run named (else the newest one), its
/// outcome and whether the sync finished. `Err` only when the exit status
/// is not known: not started, killed at its timeout, or not waited for.
/// `spawned` is given the sync's process id once it starts.
fn run_sync(
    tools: &Tools,
    root: &Path,
    report_dir: &str,
    event: &SyncEvent,
    options: &SyncOptions,
    spawned: &dyn Fn(u32),
) -> Result<SyncRun, String> {
    let args = sync_args(root, report_dir, options);
    let after: String = event.after_sha.chars().take(12).collect();
    log(
        Level::Info,
        &format!(
            "running sync for delivery={} repo={} ref={} after={after}",
            event.delivery_id, event.repository, event.git_ref
        ),
    );
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let lossy = |bytes: Vec<u8>| Some(newlines(&String::from_utf8_lossy(&bytes)));
    let out = run_ended(
        &tools.bash,
        &args,
        root,
        options.timeout,
        &[],
        &tools.stop,
        lossy,
        spawned,
    )
    .map_err(|e| e.to_string())?;
    let text = |stream: Result<String, WorkerError>| stream.unwrap_or_else(|e| e.to_string());
    let output = format!("{}\n{}", text(out.stdout), text(out.stderr));
    let named = output
        .split(LINE_BREAKS)
        .map(strip)
        .filter(|line| line.starts_with("[sync-upstream] Report: "))
        .filter_map(|line| line.split_once("Report:"))
        .map(|(_, path)| strip(path).to_string())
        .next_back();
    let report_path = named
        .filter(|path| !path.is_empty())
        .unwrap_or_else(|| newest_report(report_dir));
    let outcome = report_status(&report_path);
    let finished = match &outcome {
        _ if out.code == 0 => Some("done".to_string()),
        Ok(outcome) if outcome == "conflict" || outcome == "risk_blocked" => Some(outcome.clone()),
        _ => None,
    };
    Ok(SyncRun {
        code: out.code,
        output,
        report_path,
        outcome,
        finished,
    })
}

/// `maybe_run_assist_hook`: `bash -lc <hook>` with the event in its
/// environment. A hook that cannot start, runs past its limit or prints
/// output that is not UTF-8 is logged, as the script logged an exception;
/// its exit code is not checked, as the script's `check=False`.
fn run_assist_hook(
    tools: &Tools,
    config: &WorkerConfig,
    event: &SyncEvent,
    report: &str,
    outcome: &str,
) {
    let Some(hook) = &config.assist_cmd else {
        return;
    };
    let envs = [
        ("UPSTREAM_SYNC_DELIVERY_ID", event.delivery_id.as_str()),
        ("UPSTREAM_SYNC_REPOSITORY", event.repository.as_str()),
        ("UPSTREAM_SYNC_REF", event.git_ref.as_str()),
        ("UPSTREAM_SYNC_AFTER_SHA", event.after_sha.as_str()),
        ("UPSTREAM_SYNC_OUTCOME", outcome),
        ("UPSTREAM_SYNC_REPORT_PATH", report),
    ];
    let ran = run_with_env(
        &tools.bash,
        &["-lc", hook],
        &config.repo_root,
        config.hook_timeout,
        &envs,
        &tools.stop,
    );
    if let Err(error) = ran {
        log(Level::Warning, &format!("assist hook failed: {error}"));
    }
}

/// The last `n` characters of `text` once control characters other than
/// newline and tab are removed.
fn tail(text: &str, n: usize) -> String {
    let kept: Vec<char> = text
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect();
    kept[kept.len().saturating_sub(n)..].iter().collect()
}

/// `detected` when the check's result has drift, else `none`.
fn drift_word(result: &Py) -> &'static str {
    if result.get("has_drift").is_some_and(truthy) {
        "detected"
    } else {
        "none"
    }
}

/// The upkeep state file: relative to the repository, the report folder's
/// default when empty.
fn state_path(config: &WorkerConfig, report_dir: &str) -> String {
    match config.upkeep_state_path.as_str() {
        "" => path_str(&Path::new(report_dir).join(STATE_FILE)),
        given => path_str(&config.repo_root.join(given)),
    }
}

/// One attempt: `Ok((status, note))` when it ends the row, `Err(error)`
/// when it failed. `report` is set as soon as the sync names one. A sync
/// that finished ends the row with its own status whatever fails after
/// it: a report that cannot be read or a check that fails is added to the
/// note as `check_error=`, so the sync never runs twice for one delivery.
fn attempt(
    tools: &Tools,
    config: &WorkerConfig,
    event: &SyncEvent,
    report: &mut String,
    spawned: &dyn Fn(u32),
) -> Result<(String, String), String> {
    let root = config.repo_root.as_path();
    let report_dir = path_str(&root.join(".sync-reports"));
    let sync = run_sync(tools, root, &report_dir, event, &config.sync, spawned)?;
    report.clone_from(&sync.report_path);
    let checked = checks(tools, config, event, &sync, &report_dir);
    let Some(status) = sync.finished else {
        return checked;
    };
    let (note, check_error) = match checked {
        Ok((_, note)) => (note, None),
        Err(error) => {
            let outcome = sync.outcome.clone().unwrap_or_else(|_| "unknown".into());
            (outcome, Some(error))
        }
    };
    let errors: Vec<String> = sync.outcome.err().into_iter().chain(check_error).collect();
    if errors.is_empty() {
        return Ok((status, note));
    }
    let error = errors.join("; ");
    log(
        Level::Error,
        &format!(
            "failed after the sync finished for delivery={}: {error}",
            event.delivery_id
        ),
    );
    Ok((status, format!("{note}; check_error={error}")))
}

/// The checks that follow the sync, then the row's status and note. After
/// exit 0 they run even when the report cannot be read, with the outcome
/// `unknown`.
fn checks(
    tools: &Tools,
    config: &WorkerConfig,
    event: &SyncEvent,
    sync: &SyncRun,
    report_dir: &str,
) -> Result<(String, String), String> {
    let root = config.repo_root.as_path();
    let outcome = match &sync.outcome {
        Ok(outcome) => outcome.clone(),
        Err(_) if sync.code == 0 => "unknown".to_string(),
        Err(error) => return Err(error.clone()),
    };
    let text = |error: crate::command::WorkerError| error.to_string();
    let state = state_path(config, report_dir);
    let upkeep = UpkeepCheck {
        repo_root: root,
        report_dir,
        event,
        enabled: config.upkeep_enabled,
        labels: &config.upkeep_labels,
        parent_issue: config.upkeep_parent_issue,
        state_path: &state,
        max_commits_per_event: config.upkeep_max_per_event,
        allow_python_test_surfaces: config.allow_python_test_surfaces,
        now: config.now,
    };
    let upkeep = maybe_create_upkeep_commit_issues(tools, &upkeep).map_err(text)?;
    let created = upkeep.get("created").map_or("0".to_string(), str_of);
    if sync.code == 0 {
        let after = &event.after_sha;
        let known = !after.is_empty() && git_ref_exists(tools, root, after).map_err(text)?;
        let now = (config.now)();
        let drift = DriftCheck {
            repo_root: root,
            report_dir,
            event,
            upstream_ref: if known {
                after
            } else {
                &config.parity_upstream_ref
            },
            parent_issue: config.parity_parent_issue,
            open_parity_issue: config.open_parity_issue,
            parity_labels: &config.parity_labels,
            enabled: config.parity_drift_enabled,
            generated_at: &now,
        };
        let drift = maybe_check_cli_surface_drift(tools, &drift).map_err(text)?;
        let now = (config.now)();
        let global = GlobalCheck {
            repo_root: root,
            report_dir,
            event,
            parent_issue: config.global_parity_parent_issue,
            open_parity_issue: config.open_global_parity_issue,
            parity_labels: &config.global_parity_labels,
            enabled: config.global_parity_enabled,
            max_queue_commits: config.global_parity_max_queue_commits,
            generated_at: &now,
        };
        let global = maybe_check_global_parity_drift(tools, &global).map_err(text)?;
        let mut note = format!(
            "{outcome}; cli_drift={}; global_drift={}; upkeep_created={created}",
            drift_word(&drift),
            drift_word(&global)
        );
        for (result, name) in [(&drift, "issue"), (&global, "global_issue")] {
            if let Some(url) = result.get("created_issue_url").filter(|url| truthy(url)) {
                note.push_str(&format!("; {name}={}", str_of(url)));
            }
        }
        return Ok(("done".to_string(), note));
    }
    if outcome == "risk_blocked" || outcome == "conflict" {
        let note = format!("{outcome}; upkeep_created={created}");
        return Ok((outcome, note));
    }
    Err(tail(&sync.output, 1000))
}

/// Why the attempt claimed at `claimed` may have had an effect outside the
/// worker, or `None` when it had none: its sync wrote no report in
/// `report_dir`. The sync writes its report's header before any step that
/// reaches GitHub (an issue, a push or a PR), so a report since the claim
/// is the first sign of one. The 2 s margin covers file systems that keep
/// whole seconds.
pub(crate) fn effect(report_dir: &Path, claimed: &str) -> Option<String> {
    let Ok(claimed) = claimed.parse::<jiff::Timestamp>() else {
        return Some(format!("its claim time {claimed:?} cannot be read"));
    };
    let since = u64::try_from(claimed.as_second() - 2).unwrap_or(0);
    let since = SystemTime::UNIX_EPOCH + Duration::from_secs(since);
    match report_since(report_dir, since) {
        Ok(None) => None,
        Ok(Some(name)) => Some(format!(
            "its sync wrote the report {name}, so it may have opened an issue, pushed a branch or opened a PR"
        )),
        Err(error) => Some(format!("its reports cannot be read: {error}")),
    }
}

/// The name of an `upstream-sync-*.txt` in `report_dir` modified at or
/// after `since`. A folder that does not exist is an error: the worker
/// makes it before its first claim, so its absence means another folder
/// was named or this one was removed, and says nothing about the sync.
fn report_since(report_dir: &Path, since: SystemTime) -> io::Result<Option<String>> {
    for entry in fs::read_dir(report_dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let report = name.starts_with("upstream-sync-") && name.ends_with(".txt");
        if report && entry.metadata()?.modified()? >= since {
            return Ok(Some(name));
        }
    }
    Ok(None)
}

/// Runs one claimed row and records its outcome. The sync's process group
/// is recorded in the row when it starts, for [`recover`]. A row whose
/// attempt failed once the worker was stopped goes back to `pending` with
/// the claim's attempt taken back, unless its sync wrote a report: that row
/// stays `processing` for [`recover`] and the worker fails. As in the
/// script, the row stays `processing` if the worker is killed (`SIGKILL`)
/// before the outcome is written, and a kill after it loses the hook. An
/// outcome write the queue's lock holds past its busy budget is tried again
/// until the worker is stopped; a failed one is an error naming the row.
pub fn process(
    tools: &Tools,
    config: &WorkerConfig,
    queue: &SqliteQueue,
    item: &QueueItem,
) -> Result<(), String> {
    let event = &item.event;
    let row = format!("row {} (delivery={})", item.id, event.delivery_id);
    let unwritten =
        |error: String| format!("{row} is still processing: its outcome was not written: {error}");
    if !valid_delivery_id(&event.delivery_id) {
        let error = format!(
            "delivery id {:?} is not a safe file name",
            event.delivery_id
        );
        log(Level::Error, &error);
        return until_written(tools, || queue.mark_done(item.id, "dead", Some(&error)))
            .map(drop)
            .map_err(unwritten);
    }
    let claimed = hermes_py::utc_isoformat();
    // A record that fails leaves the row with no group, which recovery reads
    // as an outcome it cannot know. The sync's timeout starts once it is written.
    let record = |pid| {
        let _ = leader_start(pid)
            .and_then(|start| until_written(tools, || queue.record_sync(item.id, pid, &start)));
    };
    let mut report = String::new();
    match attempt(tools, config, event, &mut report, &record) {
        Ok((status, note)) => {
            let written = until_written(tools, || queue.mark_done(item.id, &status, Some(&note)));
            if written.map_err(unwritten)? && status != "done" {
                run_assist_hook(tools, config, event, &report, &status);
            }
        }
        Err(error) if tools.stop.load(Ordering::SeqCst) => {
            if let Some(reason) = effect(&config.repo_root.join(".sync-reports"), &claimed) {
                return Err(format!(
                    "{row} is still processing: the worker stopped its sync, and {reason}; run `worker --recover` once no worker runs"
                ));
            }
            let note = format!("not counted: the worker stopped during the attempt: {error}");
            if queue
                .release(item.id, item.attempts - 1, &note)
                .map_err(unwritten)?
            {
                log(
                    Level::Warning,
                    &format!("{row} is pending again, its attempt not counted"),
                );
            }
        }
        Err(error) => {
            log(
                Level::Warning,
                &format!(
                    "attempt {} for delivery={} failed",
                    item.attempts, event.delivery_id
                ),
            );
            let written = until_written(tools, || {
                queue.mark_retry_or_dead(item.id, item.attempts, config.max_attempts, &error)
            });
            if written.map_err(unwritten)? && item.attempts >= config.max_attempts {
                run_assist_hook(tools, config, event, &report, "dead");
            }
        }
    }
    Ok(())
}

/// Maximum consecutive busy-timeout retries for a single outcome or sync-record
/// write before giving up and returning the busy error. Each attempt already
/// waits SQLite's `busy_timeout` (5 s), bounding total wait to ~5 minutes.
pub(crate) const MAX_BUSY_WRITE_ATTEMPTS: usize = 60;

/// Writes an outcome, or the sync's record, again while the queue stays locked past each
/// call's busy budget, up to [`MAX_BUSY_WRITE_ATTEMPTS`] or until the worker is stopped:
/// the write changes the row only while it is `processing`, and no other worker takes a
/// `processing` row, so a second try cannot give it a second outcome. A stop is seen
/// between calls, within one busy budget.
pub(crate) fn until_written(
    tools: &Tools,
    mut write: impl FnMut() -> Result<bool, QueueError>,
) -> Result<bool, String> {
    let mut last = write();
    for _ in 1..MAX_BUSY_WRITE_ATTEMPTS {
        let Err(QueueError::Busy(error)) = last else {
            return last.map_err(String::from);
        };
        if tools.stop.load(Ordering::SeqCst) {
            return Err(String::from(QueueError::Busy(error)));
        }
        log(Level::Warning, &format!("{error}; writing it again"));
        last = write();
    }
    last.map_err(String::from)
}

/// `worker --recover`: settles each row a worker left `processing`. The
/// caller holds the queue's lock, so no worker runs. When a row has a sync
/// recorded and the report folder cannot be opened, it changes nothing and
/// fails, as it could not tell a sync that reached GitHub from one that did
/// not. The sync's recorded process group, if still running, is ended
/// first. A row whose sync wrote no report since the claim goes back to
/// `pending` with its attempt counted; any other (a report, no group
/// recorded, or a group it cannot tell is the sync's) is `dead` with its
/// outcome unknown, and the hook runs once for it.
pub fn recover(tools: &Tools, config: &WorkerConfig, queue: &SqliteQueue) -> Result<(), String> {
    let report_dir = config.repo_root.join(".sync-reports");
    let stranded = queue.processing()?;
    if stranded.iter().any(|row| row.sync.is_some()) {
        fs::read_dir(&report_dir).map_err(|e| {
            format!(
                "no row was changed: the sync reports folder {} cannot be read ({e}), so whether a sync reached GitHub cannot be told; give --repo-root the checkout the worker ran in",
                report_dir.display()
            )
        })?;
    }
    for stranded in stranded {
        let event = &stranded.event;
        let row = format!("row {} (delivery={})", stranded.id, event.delivery_id);
        let unknown = match &stranded.sync {
            Some((pgid, started)) => stop_group(*pgid, started)
                .map_err(|e| format!("{row}: {e}"))?
                .or_else(|| effect(&report_dir, &stranded.claimed)),
            None => Some("no sync was recorded for the attempt, so one may still run".into()),
        };
        let Some(reason) = unknown else {
            let note = "recovered: its sync wrote no report, so it had no effect; run again";
            queue.release(stranded.id, stranded.attempts, note)?;
            log(Level::Warning, &format!("{row} is pending again: {note}"));
            continue;
        };
        let note = format!(
            "outcome unknown, not run again: {reason}; check the upstream sync branches, PRs and issues before queueing it again"
        );
        if queue.mark_done(stranded.id, "dead", Some(&note))? {
            log(Level::Warning, &format!("{row} is dead: {note}"));
            run_assist_hook(tools, config, event, "", "dead");
        }
    }
    Ok(())
}

/// `worker_loop`: claims and runs rows until [`Tools::stop`] is set,
/// sleeping between empty polls; with `stop_when_empty` it returns at the
/// first empty poll. A claim that finds the queue still locked after its
/// busy budget is logged and tried again after the poll interval.
pub fn run_worker(
    tools: &Tools,
    config: &WorkerConfig,
    queue: &SqliteQueue,
    stop_when_empty: bool,
) -> Result<(), String> {
    let report_dir = config.repo_root.join(".sync-reports");
    fs::create_dir_all(&report_dir)
        .map_err(|e| format!("could not create {}: {e}", report_dir.display()))?;
    let stopped = || tools.stop.load(Ordering::SeqCst);
    while !stopped() {
        match queue.claim_next() {
            Ok(Some(item)) => process(tools, config, queue, &item)?,
            Err(QueueError::Failed(error)) => return Err(error),
            claim => {
                if let Err(QueueError::Busy(error)) = claim {
                    log(
                        Level::Warning,
                        &format!("{error}; claiming again after the poll interval"),
                    );
                } else if stop_when_empty {
                    return Ok(());
                }
                let until = Instant::now() + config.poll_interval;
                while !stopped() && Instant::now() < until {
                    thread::sleep(Duration::from_millis(50).min(config.poll_interval));
                }
            }
        }
    }
    Ok(())
}
