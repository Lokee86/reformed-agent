use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hermes_intelligence::redact::redact_sensitive_text;
use tokio::process::Command;
use tokio::sync::{oneshot, watch};

use super::super::RpcError;
use super::redact::read_capped;
use super::supervise_wait::kill_run;
#[cfg(not(target_os = "linux"))]
use super::supervise_wait::wait_leader_polling;
#[cfg(target_os = "linux")]
use super::supervise_wait::{open_pidfd_for_wait_with, wait_leader_linux};
#[cfg(target_os = "linux")]
use super::sweep::open_pidfd;
use super::BUSY;

const PER_CONNECTION: usize = 2;
const PER_PROCESS: usize = 4;

/// Environment names a child keeps; every other name the gateway holds is dropped.
const KEPT_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "LANG",
    "TERM",
    "SHELL",
    "TMPDIR",
    "LC_ALL",
    "LC_CTYPE",
    "LC_COLLATE",
    "LC_MESSAGES",
    "LC_MONETARY",
    "LC_NUMERIC",
    "LC_TIME",
];

/// The kept names of `vars`, without any value that looks like a credential.
pub(super) fn kept_env(vars: impl Iterator<Item = (String, String)>) -> Vec<(String, String)> {
    vars.filter(|(name, value)| {
        KEPT_ENV.contains(&name.as_str()) && redact_sensitive_text(value) == *value
    })
    .collect()
}

/// Running children, per connection and in all.
pub(super) static RUNNING: Mutex<BTreeMap<u64, usize>> = Mutex::new(BTreeMap::new());
static DEFERRED_FAILURES: AtomicUsize = AtomicUsize::new(0);

/// One run's place in [`RUNNING`], given back when its last clone drops. The supervisor and each
/// output reader's blocking redaction hold one, so the place outlasts all of a run's work, even
/// work left running when its request is dropped. A place bounds the gateway's own concurrent
/// runs, not the processes a command starts: see [`supervise`].
#[derive(Clone)]
pub(super) struct Slot(
    #[allow(dead_code, reason = "held only so its drop gives the place back")] Arc<Place>,
);

struct Place(u64);

impl Slot {
    pub(super) fn take(conn: u64) -> Result<Self, RpcError> {
        let mut running = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
        let mine = running.get(&conn).copied().unwrap_or(0);
        if mine >= PER_CONNECTION || running.values().sum::<usize>() >= PER_PROCESS {
            return Err((BUSY, "busy".into()));
        }
        running.insert(conn, mine + 1);
        Ok(Self(Arc::new(Place(conn))))
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut running = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
        match running.get_mut(&self.0) {
            Some(count) if *count > 1 => *count -= 1,
            _ => {
                running.remove(&self.0);
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Ended {
    Exited {
        stdout: String,
        stderr: String,
        code: Option<i32>,
    },
    TimedOut,
    NotStarted(std::io::ErrorKind),
    CleanupIncomplete(String),
    WaitFailed(String),
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum WaitResult {
    Exited,
    TimedOut,
    Failed(String),
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ReapOutcome {
    Reaped,
    Deferred,
}

pub(super) type StreamHandles = (
    tokio::task::JoinHandle<String>,
    tokio::task::JoinHandle<String>,
    watch::Sender<()>,
);

pub(super) type WaitHandle = Option<tokio::task::JoinHandle<Result<bool, String>>>;

#[cfg(test)]
pub(super) fn deferred_failure_count() -> usize {
    DEFERRED_FAILURES.load(Ordering::Relaxed)
}

fn record_deferred_failure(stage: &str, err: &str) {
    DEFERRED_FAILURES.fetch_add(1, Ordering::Relaxed);
    tracing::error!(stage, error = %err, "deferred child cleanup failed");
}

/// How long output is still read after the child exits: a descendant that escaped the kill
/// can hold the pipes open, and the answer does not wait for it.
const DRAIN: Duration = Duration::from_secs(2);
const CLEANUP_GRACE: Duration = Duration::from_secs(2);

/// Applies the filtered environment, working folder, pipes and session setup to `command`.
fn prepare_command(command: &mut Command, folder: PathBuf) {
    let env =
        kept_env(std::env::vars_os().filter_map(|(name, value)| {
            Some((name.into_string().ok()?, value.into_string().ok()?))
        }));
    // Clearing drops the names the caller set as well, so they are put back after.
    let set: Vec<_> = command
        .as_std()
        .get_envs()
        .filter_map(|(name, value)| Some((name.to_owned(), value?.to_owned())))
        .collect();
    command
        .env_clear()
        .envs(env)
        .envs(set)
        .current_dir(folder)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // SAFETY: `new_session` calls only setsid, which is async-signal-safe.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    unsafe {
        command.pre_exec(new_session);
    }
}

/// Starts `command` as the leader of its own session and process group, with stdin closed,
/// an environment of the kept names plus those `command` sets (which skip [`kept_env`]'s
/// filter, so a caller sets none that carries a credential), and `folder` as its working
/// folder, under a supervisor task that owns it. The supervisor bounds cleanup and reap by
/// [`CLEANUP_GRACE`] so RPC deadlines do not stall indefinitely, whilst [`Slot`] stays taken
/// until cleanup, waiting, reaping and both readers' redaction end.
///
/// Cleanup kills the child's process group and, on Linux, every process left in its session. A
/// descendant that calls `setsid` is in neither, so it survives the run, whose slot is then
/// given back; on macOS, which has no session sweep, so does one that only leaves the group. The
/// slots bound the gateway's own concurrent runs, not the processes a command starts: one
/// command can already start any number, so they are not a containment boundary.
pub(super) async fn supervise(
    mut command: Command,
    folder: PathBuf,
    limit: Duration,
    slot: Slot,
) -> Ended {
    // A request past the connection's waiting frames is polled once and, if pending,
    // dropped and answered 'send again'. Waiting here first means that poll starts nothing,
    // so a command that ran is never answered that way.
    tokio::task::yield_now().await;
    prepare_command(&mut command, folder);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => return Ended::NotStarted(err.kind()),
    };
    // A child not yet waited on has its id, and a pid fits in `pid_t`.
    let leader = child
        .id()
        .and_then(|pid| i32::try_from(pid).ok())
        .expect("a child just started has a pid");
    #[cfg(target_os = "linux")]
    let pidfd = open_pidfd_for_wait_with(leader, open_pidfd);
    let (stop, stopped) = watch::channel(());
    let stdout = tokio::spawn(read_capped(
        child.stdout.take(),
        stopped.clone(),
        slot.clone(),
    ));
    let stderr = tokio::spawn(read_capped(child.stderr.take(), stopped, slot.clone()));
    let (mut answer, answered) = oneshot::channel();
    tokio::spawn(async move {
        #[cfg(target_os = "linux")]
        let wait_res = wait_leader_linux(&mut answer, leader, limit, pidfd).await;
        #[cfg(not(target_os = "linux"))]
        let wait_res = wait_leader_polling(&mut answer, leader, limit).await;
        let ended = finish_run_with(
            wait_res,
            slot,
            (stdout, stderr, stop),
            CLEANUP_GRACE,
            async move {
                tokio::task::spawn_blocking(move || kill_run(leader))
                    .await
                    .expect("cleanup task panicked")
            },
            async move { child.wait().await },
        )
        .await;
        let _ = answer.send(ended);
    });
    answered
        .await
        .unwrap_or(Ended::NotStarted(std::io::ErrorKind::Other))
}

pub(super) async fn finish_run_with<K, W>(
    (wait_res, waiter): (WaitResult, WaitHandle),
    slot: Slot,
    streams: StreamHandles,
    grace: Duration,
    kill_fut: K,
    wait_child: W,
) -> Ended
where
    K: Future<Output = Result<(), String>> + Send + 'static,
    W: Future<Output = std::io::Result<ExitStatus>> + Send + 'static,
{
    if matches!(wait_res, WaitResult::Exited) {
        return finish_run_exited(slot, streams, grace, kill_fut, wait_child).await;
    }
    finish_run_aborted(wait_res, waiter, slot, streams, grace, kill_fut, wait_child).await
}

fn abort_streams(
    stdout: tokio::task::JoinHandle<String>,
    stderr: tokio::task::JoinHandle<String>,
    stop: watch::Sender<()>,
) {
    stdout.abort();
    stderr.abort();
    drop(stop);
}

/// Failures not yet delivered to the caller, as (stage, error).
type Pending = Vec<(&'static str, String)>;

fn flush_deferred(pending: &mut Pending) {
    for (stage, err) in pending.drain(..) {
        record_deferred_failure(stage, &err);
    }
}

/// The cleanup task's result, or `None` once `grace` passes. Closing before the last read means a
/// result sent at the boundary is either read here or refused, so the task reports it instead.
async fn recv_within<T>(grace: Duration, mut rx: oneshot::Receiver<T>) -> Option<T> {
    match tokio::time::timeout(grace, &mut rx).await {
        Ok(res) => res.ok(),
        Err(_) => {
            rx.close();
            rx.try_recv().ok()
        }
    }
}

async fn await_or_report_deferred<T, F>(
    tx: &mut oneshot::Sender<T>,
    fut: F,
    pending: &mut Pending,
) -> F::Output
where
    F: Future,
{
    tokio::pin!(fut);
    if tx.is_closed() {
        flush_deferred(pending);
        return fut.await;
    }
    tokio::select! {
        biased;
        out = &mut fut => out,
        () = tx.closed() => {
            flush_deferred(pending);
            fut.await
        }
    }
}

fn record_waiter_failure(out: Result<Result<bool, String>, tokio::task::JoinError>) {
    match out {
        Ok(Ok(_)) => {}
        Ok(Err(err)) => record_deferred_failure("waiter", &err),
        Err(err) => {
            if !err.is_cancelled() {
                record_deferred_failure("waiter", &err.to_string());
            }
        }
    }
}

async fn finish_run_exited<K, W>(
    slot: Slot,
    streams: StreamHandles,
    grace: Duration,
    kill_fut: K,
    wait_child: W,
) -> Ended
where
    K: Future<Output = Result<(), String>> + Send + 'static,
    W: Future<Output = std::io::Result<ExitStatus>> + Send + 'static,
{
    let (mut tx, rx) = oneshot::channel::<(Result<(), String>, std::io::Result<ExitStatus>)>();
    tokio::spawn(async move {
        let kill_res = kill_fut.await;
        let mut pending: Pending = Vec::new();
        pending.extend(kill_res.as_ref().err().map(|e| ("kill", e.clone())));
        let status_res = await_or_report_deferred(&mut tx, wait_child, &mut pending).await;
        drop(slot);
        if let Err((_, status_res)) = tx.send((kill_res, status_res)) {
            flush_deferred(&mut pending);
            if let Err(err) = status_res {
                record_deferred_failure("reap", &err.to_string());
            }
        }
    });
    let (stdout, stderr, stop) = streams;
    match recv_within(grace, rx).await {
        Some((Ok(()), Ok(status))) => collect_exited(stdout, stderr, status, stop).await,
        Some((kill_res, status_res)) => {
            abort_streams(stdout, stderr, stop);
            let reap_res = status_res
                .map(|_| ReapOutcome::Reaped)
                .map_err(|err| format!("wait child: {err}"));
            resolve_cleanup_outcome(kill_res, WaitResult::Exited, reap_res)
        }
        None => {
            abort_streams(stdout, stderr, stop);
            Ended::CleanupIncomplete("cleanup timed out".into())
        }
    }
}

async fn finish_run_aborted<K, W>(
    wait_res: WaitResult,
    waiter: WaitHandle,
    slot: Slot,
    streams: StreamHandles,
    grace: Duration,
    kill_fut: K,
    wait_child: W,
) -> Ended
where
    K: Future<Output = Result<(), String>> + Send + 'static,
    W: Future<Output = std::io::Result<ExitStatus>> + Send + 'static,
{
    let (stdout, stderr, stop) = streams;
    abort_streams(stdout, stderr, stop);
    let (mut tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let kill_res = kill_fut.await;
        let mut pending: Pending = Vec::new();
        pending.extend(kill_res.as_ref().err().map(|e| ("kill", e.clone())));
        let wait_out = await_or_report_deferred(&mut tx, wait_child, &mut pending).await;
        let reap_res = wait_out
            .map(|_| ReapOutcome::Reaped)
            .map_err(|err| format!("wait child: {err}"));
        // Queue the reap failure so a caller that stops waiting during a stalled waiter still
        // hears of it.
        pending.extend(reap_res.as_ref().err().map(|e| ("reap", e.clone())));
        if let Some(waiter) = waiter {
            let waiter_out = await_or_report_deferred(&mut tx, waiter, &mut pending).await;
            record_waiter_failure(waiter_out);
        }
        drop(slot);
        if tx.send((kill_res, reap_res)).is_err() {
            flush_deferred(&mut pending);
        }
    });
    let (kill_res, reap_res) = recv_within(grace, rx)
        .await
        .unwrap_or((Ok(()), Ok(ReapOutcome::Deferred)));
    resolve_cleanup_outcome(kill_res, wait_res, reap_res)
}

#[cfg(test)]
pub(super) async fn finish_exited_run(
    status: std::io::Result<ExitStatus>,
    stdout: tokio::task::JoinHandle<String>,
    stderr: tokio::task::JoinHandle<String>,
    stop: watch::Sender<()>,
    slot: Slot,
) -> Ended {
    match status {
        Ok(status) => {
            let ended = collect_exited(stdout, stderr, status, stop).await;
            drop(slot);
            ended
        }
        Err(err) => {
            abort_streams(stdout, stderr, stop);
            drop(slot);
            Ended::WaitFailed(format!("wait child: {err}"))
        }
    }
}

pub(super) fn resolve_cleanup_outcome(
    kill_res: Result<(), String>,
    wait_res: WaitResult,
    reap_res: Result<ReapOutcome, String>,
) -> Ended {
    if let Err(err) = kill_res {
        Ended::CleanupIncomplete(err)
    } else if let WaitResult::Failed(err) = wait_res {
        Ended::WaitFailed(err)
    } else if let Err(err) = reap_res {
        Ended::WaitFailed(err)
    } else {
        Ended::TimedOut
    }
}

#[cfg(test)]
pub(super) async fn reap_with_grace<F>(
    wait_fut: F,
    slot: Slot,
    grace: Duration,
) -> Result<ReapOutcome, String>
where
    F: Future<Output = std::io::Result<ExitStatus>> + Send + 'static,
{
    let mut wait = Box::pin(wait_fut);
    match tokio::time::timeout(grace, &mut wait).await {
        Ok(res) => {
            drop(slot);
            res.map(|_| ReapOutcome::Reaped)
                .map_err(|err| format!("wait child: {err}"))
        }
        Err(_) => {
            tokio::spawn(async move {
                if let Err(err) = wait.await {
                    record_deferred_failure("reap", &err.to_string());
                }
                drop(slot);
            });
            Ok(ReapOutcome::Deferred)
        }
    }
}

async fn collect_exited(
    stdout: tokio::task::JoinHandle<String>,
    stderr: tokio::task::JoinHandle<String>,
    status: ExitStatus,
    stop: watch::Sender<()>,
) -> Ended {
    let stopper = tokio::spawn(async move {
        tokio::time::sleep(DRAIN).await;
        drop(stop);
    });
    let ended = Ended::Exited {
        stdout: stdout.await.unwrap_or_default(),
        stderr: stderr.await.unwrap_or_default(),
        code: status.code(),
    };
    stopper.abort();
    ended
}

/// Makes the calling process the leader of a new session and process group. Runs in the
/// forked child before exec, so it calls only setsid.
pub(super) fn new_session() -> std::io::Result<()> {
    // SAFETY: setsid takes no arguments and touches no memory of ours.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    if unsafe { libc::setsid() } == -1 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[tokio::test]
async fn caller_disconnect_reports_pending_errors_without_cancelling_cleanup() {
    let (mut reply, caller) = oneshot::channel::<()>();
    let (finish, cleanup) = oneshot::channel();
    let mut pending = vec![("reap", "fixture failure".to_string())];
    {
        let mut waiting =
            std::pin::pin!(await_or_report_deferred(&mut reply, cleanup, &mut pending));
        assert!(futures::poll!(&mut waiting).is_pending());

        let before = deferred_failure_count();
        drop(caller);
        assert!(futures::poll!(&mut waiting).is_pending());
        assert!(deferred_failure_count() > before);
        finish.send("reaped").unwrap();
        assert_eq!(waiting.await.unwrap(), "reaped");
    }
    assert!(pending.is_empty());
}
