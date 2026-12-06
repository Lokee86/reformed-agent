//! The `worker` subcommand: the script's `worker` flags, with the same
//! names, defaults and environment variables, and a stop on SIGTERM or
//! SIGINT.
//!
//! As in the script, an environment default is read when the flags are
//! parsed: `X` set but empty gives an empty value where the script used
//! `os.environ.get("X", default)`, and falls through where it used `or`.
//! Where the port differs: a negative `--poll-interval-sec` is refused when
//! the flags are parsed, where the script took it and crashed at its first
//! empty poll; numbers follow Rust's parsing, so `" 5"` and `1_0` are
//! refused where Python's `int` took them; a variable that is not Unicode
//! reads as unset; flags cannot be shortened; a default number from the
//! environment that does not parse fails the `worker` subcommand alone,
//! with exit code 2, where the script failed both subcommands with a
//! traceback. The default `--repo-root` is the checkout the binary was
//! built from, as the script's was the checkout it lay in.
//!
//! On Unix, SIGTERM and SIGINT set [`Tools::stop`] (see `worker.rs` for
//! what the loop then does) and the worker exits with 128 plus the signal's
//! number, or 1 when it fails, a row then left `processing` named in its
//! error. Workers share a lock on the file beside the queue (its name
//! with `.lock` added) and `--recover` takes it alone, so recovery never
//! runs beside a worker of this program. On Windows no signal is watched: Ctrl+C ends the worker as the
//! system ends any console program, and a running child is not stopped by
//! the worker.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::command::Tools;
use crate::queue::SqliteQueue;
use crate::worker::{recover, run_worker, SyncOptions, WorkerConfig, HOOK_TIMEOUT};
use crate::Backend;

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum Strategy {
    Merge,
    CherryPick,
}

/// The script's `worker` flags. Defaults that come from the environment are
/// set by [`env_defaults`].
#[derive(clap::Args)]
#[allow(dead_code)] // the summary flags are read by summary publishing, next
pub struct WorkerArgs {
    #[arg(long)]
    pub repo_root: PathBuf,
    #[arg(long = "backend", value_enum, default_value = "sqlite")]
    pub _backend: Backend,
    #[arg(long, default_value = ".sync-queue/upstream-events.db")]
    pub sqlite_path: PathBuf,
    #[arg(long, default_value_t = 10)]
    pub poll_interval_sec: u64,
    #[arg(long, default_value_t = 3)]
    pub max_attempts: i64,
    #[arg(long, default_value_t = 1800)]
    pub sync_timeout_sec: i64,
    #[arg(long, value_enum, default_value = "merge")]
    pub strategy: Strategy,
    /// Always on, as in the script; accepted and passed on.
    #[arg(long = "strict-risk-gate")]
    pub _strict_risk_gate: bool,
    #[arg(long)]
    pub allow_risk_paths: bool,
    #[arg(long, default_value = "upstream-sync-conflict")]
    pub conflict_label: String,
    #[arg(long)]
    pub no_tests: bool,
    #[arg(long)]
    pub no_redteam_gate: bool,
    #[arg(long)]
    pub redteam_cmd: String,
    #[arg(long)]
    pub elite_gate: bool,
    #[arg(long)]
    pub elite_cmd: String,
    #[arg(long)]
    pub elite_rollback_cmd: String,
    #[arg(long)]
    pub no_pr: bool,
    #[arg(long)]
    pub draft_pr: bool,
    #[arg(long)]
    pub pr_labels: String,
    #[arg(long)]
    pub disable_parity_drift_check: bool,
    #[arg(long, default_value = "upstream/main")]
    pub parity_upstream_ref: String,
    #[arg(long, default_value_t = 13)]
    pub parity_parent_issue: i64,
    #[arg(long, default_value = "parity,parity-upkeep")]
    pub parity_labels: String,
    #[arg(long)]
    pub no_parity_open_issues: bool,
    #[arg(long)]
    pub disable_global_parity_check: bool,
    #[arg(long, default_value_t = 19)]
    pub global_parity_parent_issue: i64,
    #[arg(long, default_value = "parity,parity-upkeep")]
    pub global_parity_labels: String,
    #[arg(long)]
    pub no_global_parity_open_issues: bool,
    #[arg(long, default_value_t = 0)]
    pub global_parity_max_queue_commits: i64,
    #[arg(long)]
    pub allow_python_test_surfaces: bool,
    #[arg(long, default_value = "")]
    pub assist_cmd: String,
    #[arg(long)]
    pub disable_summary_publish: bool,
    #[arg(long)]
    pub summary_sink_order: String,
    #[arg(long)]
    pub summary_contextlattice_url: String,
    #[arg(long)]
    pub summary_context_project: String,
    #[arg(long)]
    pub summary_context_topic_path: String,
    #[arg(long)]
    pub summary_context_file_name: String,
    #[arg(long)]
    pub summary_context_timeout_secs: f64,
    #[arg(long)]
    pub summary_context_api_key: String,
    #[arg(long)]
    pub summary_github_issue: i64,
    #[arg(long)]
    pub summary_local_path: String,
    #[arg(long)]
    pub disable_upkeep_commit_queue: bool,
    #[arg(long, default_value_t = 43)]
    pub upkeep_commit_parent_issue: i64,
    #[arg(long, default_value = "parity,parity-upkeep,upstream-sync")]
    pub upkeep_commit_labels: String,
    #[arg(long)]
    pub upkeep_commit_state_path: String,
    #[arg(long, default_value_t = 40)]
    pub upkeep_commit_max_per_event: i64,
    /// Settle the rows a stopped or killed worker left `processing`, then
    /// exit. Refused while a worker runs on the queue.
    #[arg(long)]
    pub recover: bool,
}

/// `command` with the `worker` defaults the script read from the
/// environment (`env` gives a variable's value) and the default
/// `--repo-root`.
pub fn env_defaults(command: clap::Command, env: &dyn Fn(&str) -> Option<String>) -> clap::Command {
    // `os.environ.get(name, default)`: set but empty stays empty.
    let get = |name: &str, default: &str| env(name).unwrap_or_else(|| default.to_string());
    // `os.environ.get(a) or os.environ.get(b) or default`.
    let first = |names: &[&str], default: &str| {
        names
            .iter()
            .filter_map(|name| env(name))
            .find(|value| !value.is_empty())
            .unwrap_or_else(|| default.to_string())
    };
    let root = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."));
    let root = std::fs::canonicalize(&root).unwrap_or(root);
    let defaults = [
        ("repo_root", hermes_py::path_str(&root)),
        (
            "redteam_cmd",
            get(
                "UPSTREAM_SYNC_REDTEAM_CMD",
                "cargo run --locked -q -p hermes-parity-tools -- run-redteam-gate",
            ),
        ),
        (
            "elite_cmd",
            get(
                "UPSTREAM_SYNC_ELITE_CMD",
                "cargo run --locked -q -p hermes-parity-tools -- run-elite-sync-gate",
            ),
        ),
        (
            "elite_rollback_cmd",
            get("UPSTREAM_SYNC_ELITE_ROLLBACK_CMD", ""),
        ),
        (
            "pr_labels",
            get("UPSTREAM_SYNC_PR_LABELS", "upstream-sync,parity-sync"),
        ),
        (
            "summary_sink_order",
            get(
                "UPSTREAM_SYNC_SUMMARY_SINK_ORDER",
                &get(
                    "AUTOMATION_SUMMARY_SINK_ORDER",
                    "contextlattice,github,local",
                ),
            ),
        ),
        (
            "summary_contextlattice_url",
            first(
                &["CONTEXTLATTICE_ORCHESTRATOR_URL", "MEMMCP_ORCHESTRATOR_URL"],
                "http://127.0.0.1:8075",
            ),
        ),
        (
            "summary_context_project",
            get("UPSTREAM_SYNC_SUMMARY_CONTEXT_PROJECT", ""),
        ),
        (
            "summary_context_topic_path",
            get(
                "UPSTREAM_SYNC_SUMMARY_CONTEXT_TOPIC_PATH",
                "ops/upstream-sync",
            ),
        ),
        (
            "summary_context_file_name",
            get(
                "UPSTREAM_SYNC_SUMMARY_CONTEXT_FILE_NAME",
                "ops/upstream-sync.md",
            ),
        ),
        (
            "summary_context_timeout_secs",
            get("UPSTREAM_SYNC_SUMMARY_CONTEXT_TIMEOUT_SECS", "8"),
        ),
        (
            "summary_context_api_key",
            first(
                &[
                    "UPSTREAM_SYNC_SUMMARY_CONTEXT_API_KEY",
                    "CONTEXTLATTICE_API_KEY",
                ],
                "",
            ),
        ),
        (
            "summary_github_issue",
            first(&["UPSTREAM_SYNC_SUMMARY_GITHUB_ISSUE"], "0"),
        ),
        (
            "summary_local_path",
            get("UPSTREAM_SYNC_SUMMARY_LOCAL_PATH", ""),
        ),
        (
            "upkeep_commit_state_path",
            get(
                "UPSTREAM_SYNC_UPKEEP_COMMIT_STATE_PATH",
                ".sync-reports/upkeep-commit-queue-state.json",
            ),
        ),
    ];
    command.mut_subcommand("worker", |mut worker| {
        for (id, value) in defaults {
            // Read once per run; clap keeps defaults as `&'static str`.
            let value: &'static str = value.leak();
            worker = worker.mut_arg(id, |arg| {
                arg.default_value(value)
                    .hide_default_value(true)
                    .required(false)
            });
        }
        worker
    })
}

/// Comma-separated labels, each stripped, empty ones dropped.
fn labels(text: &str) -> Vec<String> {
    text.split(',')
        .map(hermes_py::strip)
        .filter(|label| !label.is_empty())
        .map(str::to_string)
        .collect()
}

/// The loop's settings from the flags; `assist_env` is
/// `UPSTREAM_SYNC_ASSIST_CMD`, used when `--assist-cmd` is empty.
pub fn config(args: &WorkerArgs, assist_env: Option<String>) -> WorkerConfig {
    let assist = match args.assist_cmd.as_str() {
        "" => assist_env.unwrap_or_default(),
        given => given.to_string(),
    };
    let assist = hermes_py::strip(&assist).to_string();
    WorkerConfig {
        repo_root: args.repo_root.clone(),
        poll_interval: Duration::from_secs(args.poll_interval_sec),
        max_attempts: args.max_attempts,
        sync: SyncOptions {
            strategy: match args.strategy {
                Strategy::Merge => "merge",
                Strategy::CherryPick => "cherry-pick",
            }
            .to_string(),
            allow_risk_paths: args.allow_risk_paths,
            conflict_label: args.conflict_label.clone(),
            no_tests: args.no_tests,
            no_pr: args.no_pr,
            draft_pr: args.draft_pr,
            pr_labels: args.pr_labels.clone(),
            run_redteam_gate: !args.no_redteam_gate,
            redteam_cmd: args.redteam_cmd.clone(),
            run_elite_gate: args.elite_gate,
            elite_cmd: args.elite_cmd.clone(),
            elite_rollback_cmd: args.elite_rollback_cmd.clone(),
            timeout: Duration::from_secs(args.sync_timeout_sec.max(60).unsigned_abs()),
        },
        assist_cmd: Some(assist).filter(|hook| !hook.is_empty()),
        hook_timeout: HOOK_TIMEOUT,
        parity_drift_enabled: !args.disable_parity_drift_check,
        parity_upstream_ref: args.parity_upstream_ref.clone(),
        parity_parent_issue: args.parity_parent_issue,
        parity_labels: labels(&args.parity_labels),
        open_parity_issue: !args.no_parity_open_issues,
        global_parity_enabled: !args.disable_global_parity_check,
        global_parity_parent_issue: args.global_parity_parent_issue,
        global_parity_labels: labels(&args.global_parity_labels),
        open_global_parity_issue: !args.no_global_parity_open_issues,
        global_parity_max_queue_commits: args.global_parity_max_queue_commits,
        upkeep_enabled: !args.disable_upkeep_commit_queue,
        upkeep_labels: labels(&args.upkeep_commit_labels),
        upkeep_parent_issue: args.upkeep_commit_parent_issue,
        upkeep_state_path: args.upkeep_commit_state_path.clone(),
        upkeep_max_per_event: args.upkeep_commit_max_per_event,
        allow_python_test_surfaces: args.allow_python_test_surfaces,
        now: hermes_py::utc_isoformat,
    }
}

/// Sets `stop` and records the signal's number on the first SIGTERM or
/// SIGINT. Tokio keeps its handlers installed for the life of the process,
/// so a later signal is ignored; the stop is already bounded.
#[cfg(unix)]
fn watch_signals(
    stop: Arc<std::sync::atomic::AtomicBool>,
    caught: Arc<AtomicI32>,
) -> Result<(), String> {
    use crate::{log, Level};
    use tokio::signal::unix::{signal, SignalKind};
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("could not watch for signals: {e}"))?;
    let (mut term, mut int) = runtime
        .block_on(async {
            Ok((
                signal(SignalKind::terminate())?,
                signal(SignalKind::interrupt())?,
            ))
        })
        .map_err(|e: std::io::Error| format!("could not watch for signals: {e}"))?;
    std::thread::spawn(move || {
        runtime.block_on(async move {
            let (number, name) = tokio::select! {
                _ = term.recv() => (15, "SIGTERM"),
                _ = int.recv() => (2, "SIGINT"),
            };
            caught.store(number, Ordering::SeqCst);
            stop.store(true, Ordering::SeqCst);
            log(Level::Warning, &format!("{name} received: stopping"));
        });
    });
    Ok(())
}

/// The queue's lock file, held shared by a worker and alone by recovery;
/// it is let go when the process ends, however it ends.
fn lock(sqlite_path: &Path, alone: bool) -> Result<File, String> {
    let mut path = sqlite_path.as_os_str().to_owned();
    path.push(".lock");
    let file = File::options().create(true).append(true).open(&path);
    let file = file.map_err(|e| format!("the queue's lock file cannot be opened: {e}"))?;
    let held = if alone {
        file.try_lock()
    } else {
        file.try_lock_shared()
    };
    held.map_err(|e| {
        format!("the queue's lock is held: a recovery runs only when no worker does ({e})")
    })?;
    Ok(file)
}

/// Runs the worker until it is stopped or fails, or with `--recover`
/// settles the rows left `processing`. A failure outranks a signal.
pub fn run(args: &WorkerArgs) -> Result<(), (u8, String)> {
    let tools = Tools::from_env();
    let caught = Arc::new(AtomicI32::new(0));
    #[cfg(unix)]
    watch_signals(Arc::clone(&tools.stop), Arc::clone(&caught)).map_err(|e| (1, e))?;
    let config = config(args, std::env::var("UPSTREAM_SYNC_ASSIST_CMD").ok());
    let queue = SqliteQueue::open(&args.sqlite_path).map_err(|e| (1, e))?;
    let _lock = lock(&args.sqlite_path, args.recover).map_err(|e| (1, e))?;
    let result = if args.recover {
        recover(&tools, &config, &queue)
    } else {
        run_worker(&tools, &config, &queue, false)
    };
    match (result, caught.load(Ordering::SeqCst)) {
        (Err(error), _) => Err((1, error)),
        (Ok(()), 0) => Ok(()),
        (Ok(()), number) => Err((
            128 + u8::try_from(number).unwrap_or(0),
            format!("stopped by signal {number}"),
        )),
    }
}
