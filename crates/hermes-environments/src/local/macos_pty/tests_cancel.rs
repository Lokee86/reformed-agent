use super::tests::wait_until_last_byte;
use super::*;
use crate::local::tests::{
    assert_wait_exited, clean_test_backend, started_session_id, wait_for_process_log,
};
use crate::local::ProcessStdin;
use crate::LocalBackend;
use hermes_core::{AgentError, TerminalBackend};
use std::sync::atomic::{AtomicUsize, Ordering};

struct HookReleaseGuard(Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>);

impl HookReleaseGuard {
    fn release(&self) {
        let (lock, cv) = &*self.0;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
        cv.notify_all();
    }
}

impl Drop for HookReleaseGuard {
    fn drop(&mut self) {
        self.release();
    }
}

struct BlockingHook {
    calls: Arc<AtomicUsize>,
    entered: Arc<tokio::sync::Semaphore>,
    gate: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
}

impl BlockingHook {
    fn new() -> (Self, HookReleaseGuard) {
        let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let guard = HookReleaseGuard(Arc::clone(&gate));
        let hook = Self {
            calls: Arc::new(AtomicUsize::new(0)),
            entered: Arc::new(tokio::sync::Semaphore::new(0)),
            gate,
        };
        (hook, guard)
    }

    fn hook_fn(&self) -> Arc<dyn Fn() + Send + Sync> {
        let calls = Arc::clone(&self.calls);
        let entered = Arc::clone(&self.entered);
        let gate = Arc::clone(&self.gate);
        Arc::new(move || {
            calls.fetch_add(1, Ordering::SeqCst);
            entered.add_permits(1);
            let (lock, cv) = &*gate;
            let ready = lock.lock().unwrap_or_else(|e| e.into_inner());
            let _ = cv.wait_timeout_while(ready, std::time::Duration::from_secs(5), |r| !*r);
        })
    }
}

async fn start_ready_pty_session(backend: &LocalBackend, cmd: &str) -> String {
    let started = backend
        .execute_command(cmd, Some(10), None, true, true)
        .await
        .unwrap();
    let session_id = started_session_id(&started);
    wait_for_process_log(backend, &session_id, "ready", "pty ready").await;
    session_id
}

fn pty_stdin_mut(stdin: Option<&mut ProcessStdin>) -> Option<&mut MacosPtyStdin> {
    match stdin {
        Some(ProcessStdin::Pty(pty)) => Some(pty),
        _ => None,
    }
}

async fn install_pty_hook(
    backend: &LocalBackend,
    session_id: &str,
    write: bool,
    hook: Arc<dyn Fn() + Send + Sync>,
) {
    assert!(pty_stdin_mut(None).is_none());
    let session = backend.get_session(session_id).unwrap();
    let mut guard = session.stdin.lock().await;
    let pty = pty_stdin_mut(guard.as_mut()).expect("expected PTY stdin");
    if write {
        pty.write_hook = Some(hook);
    } else {
        pty.close_hook = Some(hook);
    }
}

async fn cancel_on_hook<F: std::future::Future>(fut: F, hook: &BlockingHook) {
    let mut pinned = Box::pin(fut);
    tokio::select! {
        _ = &mut pinned => panic!("operation finished before hook entered"),
        permit = tokio::time::timeout(std::time::Duration::from_secs(5), hook.entered.acquire()) => {
            permit.expect("hook did not enter in time").unwrap().forget();
        }
    }
    drop(pinned);
}

fn spawn_close_op(
    backend: &Arc<LocalBackend>,
    session_id: &str,
) -> tokio::task::JoinHandle<Result<serde_json::Value, AgentError>> {
    let (backend, id) = (Arc::clone(backend), session_id.to_string());
    tokio::spawn(async move { backend.close_process_stdin(&id).await })
}

async fn await_op_5s(
    handle: tokio::task::JoinHandle<Result<serde_json::Value, AgentError>>,
) -> serde_json::Value {
    tokio::time::timeout(std::time::Duration::from_secs(5), handle)
        .await
        .expect("serialized stdin op timed out")
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn close_process_stdin_cancellation_keeps_guard_until_close_finishes() {
    let backend = Arc::new(clean_test_backend());
    let session_id = start_ready_pty_session(&backend, "echo ready; cat").await;
    let write = backend
        .write_process_stdin(&session_id, "before-cancel\n")
        .await
        .unwrap();
    assert_eq!(write["status"], "ok", "{write}");

    let (hook, release_guard) = BlockingHook::new();
    install_pty_hook(&backend, &session_id, false, hook.hook_fn()).await;
    cancel_on_hook(backend.close_process_stdin(&session_id), &hook).await;

    let ms80 = std::time::Duration::from_millis(80);
    let mut second_close = spawn_close_op(&backend, &session_id);
    assert!(tokio::time::timeout(ms80, &mut second_close).await.is_err());
    let mut concurrent_write = tokio::spawn({
        let (backend, id) = (Arc::clone(&backend), session_id.clone());
        async move { backend.write_process_stdin(&id, "raced\n").await }
    });
    assert!(tokio::time::timeout(ms80, &mut concurrent_write)
        .await
        .is_err());

    release_guard.release();
    let second = await_op_5s(second_close).await;
    let raced = await_op_5s(concurrent_write).await;
    assert_eq!(second["closed"], true, "{second}");
    assert_eq!(raced["status"], "error", "{raced}");
    assert_eq!(
        hook.calls.load(Ordering::SeqCst),
        2,
        "expected cancelled + retried close"
    );

    let waited = assert_wait_exited(&backend, &session_id, 10).await;
    let out = waited["output"].as_str().unwrap_or_default();
    assert!(
        out.contains("before-cancel") && !out.contains("raced"),
        "{waited}"
    );
}

#[tokio::test]
async fn write_process_stdin_cancellation_keeps_guard_until_write_finishes() {
    let backend = Arc::new(clean_test_backend());
    let session_id = start_ready_pty_session(&backend, "echo ready; tr a-z A-Z").await;

    let (hook, release_guard) = BlockingHook::new();
    install_pty_hook(&backend, &session_id, true, hook.hook_fn()).await;
    cancel_on_hook(
        backend.write_process_stdin(&session_id, "after-cancel"),
        &hook,
    )
    .await;

    let mut serialized_close = spawn_close_op(&backend, &session_id);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(80), &mut serialized_close)
            .await
            .is_err(),
        "concurrent close bypassed active write transaction"
    );

    release_guard.release();
    let closed = await_op_5s(serialized_close).await;
    assert_eq!(closed["status"], "ok", "{closed}");
    assert_eq!(closed["closed"], true, "{closed}");
    assert_eq!(
        hook.calls.load(Ordering::SeqCst),
        1,
        "stdin write ran twice"
    );

    let waited = assert_wait_exited(&backend, &session_id, 10).await;
    assert!(
        !waited["output"]
            .as_str()
            .unwrap_or_default()
            .contains("AFTER-CANCEL"),
        "{waited}"
    );
}

#[test]
fn cancelled_saturated_background_pty_write_releases_mutex_and_blocking_worker() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let backend = clean_test_backend();
        let session_id = start_ready_pty_session(&backend, "echo ready; exec sleep 30").await;
        let last_byte = {
            let session = backend.get_session(&session_id).unwrap();
            let mut guard = session.stdin.lock().await;
            let pty = pty_stdin_mut(guard.as_mut()).expect("expected PTY stdin");
            Arc::clone(&pty.last_byte)
        };
        let payload = "\n".repeat(128 * 1024);
        let mut write_fut = Box::pin(backend.write_process_stdin(&session_id, &payload));
        tokio::select! {
            res = &mut write_fut => panic!("128 KiB PTY write finished without reader: {res:?}"),
            _ = wait_until_last_byte(&last_byte, b'\n') => {}
        }
        drop(write_fut);
        let s2 = std::time::Duration::from_secs(2);
        tokio::time::timeout(s2, tokio::task::spawn_blocking(|| {}))
            .await
            .expect("cancelled saturated PTY write leaked tokio blocking worker")
            .unwrap();
        let probe_write = tokio::time::timeout(s2, backend.write_process_stdin(&session_id, ""))
            .await
            .expect("cancelled saturated PTY write kept session.stdin locked")
            .unwrap();
        assert_eq!(probe_write["status"], "ok", "{probe_write}");
        let killed = backend.kill_process(&session_id).await.unwrap();
        assert_eq!(killed["status"], "killed", "{killed}");
    });
}
