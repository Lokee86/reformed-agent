//! Windows transport for the shared gateway's existing control protocol.
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::{fs::OpenOptionsExt, process::CommandExt};

use hermes_config::owner_only::local_pipe::{self, Listener, Reply};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::windows::named_pipe::NamedPipeServer;
use tokio::sync::{Mutex, Notify};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_READ, FILE_SHARE_WRITE,
};
use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW};

use super::*;

pub(super) struct Claim {
    listener: Mutex<Listener>,
    profile: File,
    stop: Notify,
}

impl Claim {
    pub(super) fn new(home: &Path) -> io::Result<Self> {
        // Keep the claimed directory open without delete sharing. Also check its
        // identity before dispatch in case an ancestor has since changed.
        let profile = OpenOptions::new()
            .access_mode(0)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(home)?;
        Ok(Self {
            listener: Mutex::new(local_pipe::bind(home)?),
            profile,
            stop: Notify::new(),
        })
    }

    fn serves(&self, home: &Path) -> bool {
        hermes_config::file_identity_from_file(&self.profile)
            .zip(hermes_config::file_identity(home))
            .is_some_and(|(claimed, current)| claimed.same_file(&current))
    }
}

impl LocalRuntime {
    /// The owner keeps the profile claimed until shutdown has completed.
    pub async fn stop_requested(&self) {
        self.pipe.stop.notified().await;
    }
}

/// Consecutive failed accepts, 100 ms apart, before the control channel counts
/// as lost.
const ACCEPT_RETRIES: u32 = 50;

/// Out of handles, say: pause and try again instead of spinning. `None` once
/// the control channel stays down.
async fn retried<T>(accepted: io::Result<T>, failures: &mut u32) -> Option<io::Result<T>> {
    if accepted.is_ok() {
        *failures = 0;
        return Some(accepted);
    }
    *failures += 1;
    tokio::time::sleep(Duration::from_millis(100)).await;
    (*failures < ACCEPT_RETRIES).then_some(accepted)
}

pub(super) async fn serve_control(claim: Arc<Claim>, control: Arc<Control>) {
    let mut listener = claim.listener.lock().await;
    let mut failures = 0;
    while let Some(accepted) = retried(listener.accept().await, &mut failures).await {
        let Ok(mut stream) = accepted else { continue };
        let result =
            tokio::time::timeout(CONTROL_TIMEOUT, answer(&mut stream, &claim, &control)).await;
        if let Ok(Ok(stop)) = result {
            // Disconnecting discards unread replies. Give the client time to
            // consume its line and close, without letting it hold the listener.
            let _ = tokio::time::timeout(CONTROL_TIMEOUT, stream.read_u8()).await;
            if stop {
                break;
            }
        }
    }
    // A gateway without a control channel cannot be discovered or stopped.
    claim.stop.notify_one();
}

async fn answer(
    stream: &mut NamedPipeServer,
    claim: &Claim,
    control: &Control,
) -> io::Result<bool> {
    let peer = local_pipe::verify_client(stream)?;
    let mut line = Vec::new();
    BufReader::new((&mut *stream).take(MAX_LINE as u64 + 1))
        .read_until(b'\n', &mut line)
        .await?;
    if !line.ends_with(b"\n")
        || line.len() > MAX_LINE
        || !peer.is_alive()
        || !claim.serves(&control.home)
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let reply = control.answer(&line, true);
    let mut bytes = reply.to_string();
    bytes.push('\n');
    if bytes.len() > MAX_LINE {
        return Err(io::ErrorKind::InvalidData.into());
    }
    stream.write_all(bytes.as_bytes()).await?;
    Ok(reply["result"]["stopping"] == true)
}

pub(super) fn spawn(home: &Path, command: &mut Command) -> io::Result<Started> {
    for key in DAEMON_STRIPPED_ENV {
        command.env_remove(key);
    }
    let child = command
        .current_dir(home)
        .env("HERMES_HOME", home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW)
        .spawn()?;
    Ok(Started { child })
}

fn identify(home: &Path, timeout: Duration) -> io::Result<Reply> {
    let reply = local_pipe::exchange(
        home,
        b"{\"protocol\":1,\"id\":1,\"verb\":\"identify\"}\n",
        timeout,
    )?;
    let parsed: Value = serde_json::from_slice(&reply.line)?;
    let result = &parsed["result"];
    if result["pid"] != reply.server.pid || result["hermes_home"] != home.to_string_lossy().as_ref()
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "gateway identity mismatch",
        ));
    }
    Ok(reply)
}

pub(super) fn discover(home: &Path, timeout: Duration) -> Discovery {
    match identify(home, timeout.min(CONTROL_TIMEOUT)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Discovery::Absent,
        reply => discovery_from_reply(reply.map(|reply| reply.line), home),
    }
}

fn running(home: &Path) -> io::Result<Option<(Reply, Value)>> {
    let reply = match identify(home, CONTROL_TIMEOUT) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    let endpoint = endpoint_verdict(&reply.line, home)
        .endpoint
        .filter(|endpoint| endpoint["profile_id"] == home.to_string_lossy().as_ref())
        .ok_or_else(|| io::Error::other("the local gateway is not ready for this profile"))?;
    Ok(Some((reply, endpoint)))
}

fn existing_home(home: &Path) -> io::Result<Option<PathBuf>> {
    match resolve_home(home) {
        Ok(home) => Ok(Some(home)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Read status from the verified process, independent of stale PID files.
pub fn running_pid(home: &Path) -> io::Result<Option<u32>> {
    let Some(home) = existing_home(home)? else {
        return Ok(None);
    };
    Ok(running(&home)?.map(|(reply, _)| reply.server.pid))
}

/// Ask that exact gateway to shut down. Never signal a PID from disk.
pub async fn request_shutdown(home: &Path) -> io::Result<Option<u32>> {
    let Some(home) = existing_home(home)? else {
        return Ok(None);
    };
    let Some((identified, endpoint)) = running(&home)? else {
        return Ok(None);
    };
    let request = json!({"protocol": 1, "id": 1, "verb": "stop", "params": {
        "profile_id": endpoint["profile_id"], "instance_id": endpoint["instance_id"]
    }});
    let reply = local_pipe::exchange(&home, format!("{request}\n").as_bytes(), CONTROL_TIMEOUT)?;
    let ack: Value = serde_json::from_slice(&reply.line)?;
    if identified.server.pid != reply.server.pid
        || ack["protocol"] != 1
        || ack["id"] != 1
        || ack["ok"] != true
        || ack["result"]["stopping"] != true
    {
        return Err(io::Error::other("gateway did not acknowledge shutdown"));
    }
    tokio::time::timeout(Duration::from_secs(30), async {
        while identified.server.is_alive() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?;
    Ok(Some(identified.server.pid))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_failed_accept_is_retried_until_the_channel_stays_down() {
        let failed = || Err::<(), _>(io::Error::other("out of handles"));
        let mut failures = 0;
        for _ in 1..ACCEPT_RETRIES {
            assert!(retried(failed(), &mut failures).await.is_some());
        }
        // One served client clears the count.
        assert!(retried(Ok(()), &mut failures).await.is_some());
        assert_eq!(failures, 0);
        failures = ACCEPT_RETRIES - 1;
        assert!(retried(failed(), &mut failures).await.is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn control_binds_tickets_and_shutdown_to_the_current_profile_and_instance() {
        let home = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let cfg = hermes_config::load_config(home.path().to_str()).unwrap();
        let runtime = start(home.path(), Chat::new(cfg)).unwrap();
        let query = |verb: &str, params: Value| {
            let request = json!({"protocol": 1, "id": 1, "verb": verb, "params": params});
            let reply = local_pipe::exchange(
                home.path(),
                format!("{request}\n").as_bytes(),
                CONTROL_TIMEOUT,
            )
            .unwrap();
            serde_json::from_slice::<Value>(&reply.line).unwrap()
        };
        for (profile, instance) in [
            (other.path(), runtime.instance_id()),
            (runtime.home.as_path(), "stale"),
        ] {
            let mut params = json!({"profile_id": profile, "instance_id": instance});
            assert_eq!(query("stop", params.clone())["ok"], false);
            params["purpose"] = json!("interactive");
            assert_eq!(query("session-ticket", params)["ok"], false);
        }
        let identity = json!({"profile_id": runtime.home, "instance_id": runtime.instance_id()});
        let mut params = identity.clone();
        params["purpose"] = json!("interactive");
        let reply = query("session-ticket", params);
        let ticket = reply["result"]["ticket"].as_str().unwrap();
        assert!(runtime.tickets.consume(ticket, Purpose::Interactive));
        assert!(!runtime.tickets.consume(ticket, Purpose::Interactive));
        assert_eq!(query("stop", identity)["ok"], true);
        tokio::time::timeout(CONTROL_TIMEOUT, runtime.stop_requested())
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn oversized_replies_and_a_changed_profile_leave_the_listener_usable() {
        let home = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let runtime = claim(home.path()).unwrap().unwrap();
        let mut control = Control {
            home: runtime.home.clone(),
            instance_id: runtime.instance_id.clone(),
            api_origin: "http://127.0.0.1:9000".into(),
            tickets: Arc::clone(&runtime.tickets),
        };
        let mut listener = runtime.pipe.listener.lock().await;
        for (profile, id, accepted) in [
            (other.path(), "other".into(), false),
            (runtime.home.as_path(), "a".repeat(MAX_LINE - 96), false),
            (runtime.home.as_path(), "ready".into(), true),
        ] {
            control.home = profile.into();
            let root = runtime.home.clone();
            let request = json!({"protocol": 1, "id": id, "verb":"identify"});
            let line = format!("{request}\n");
            assert!(line.len() <= MAX_LINE);
            let query = tokio::task::spawn_blocking(move || {
                local_pipe::exchange(&root, line.as_bytes(), CONTROL_TIMEOUT)
            });
            let mut stream = tokio::time::timeout(CONTROL_TIMEOUT, listener.accept())
                .await
                .unwrap()
                .unwrap();
            let result = tokio::time::timeout(
                CONTROL_TIMEOUT,
                answer(&mut stream, &runtime.pipe, &control),
            )
            .await
            .unwrap();
            if accepted {
                assert!(!result.unwrap());
                let reply = query.await.unwrap().unwrap();
                let body: Value = serde_json::from_slice(&reply.line).unwrap();
                assert_eq!(body["id"], id);
                assert_eq!(body["result"]["instance_id"], runtime.instance_id);
            } else {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
                drop(stream);
                assert!(query.await.unwrap().is_err());
            }
        }
    }

    async fn answer_once(listener: &mut Listener, verb: &str, reply: Value) {
        let mut stream = tokio::time::timeout(CONTROL_TIMEOUT, listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut line = String::new();
        BufReader::new(&mut stream)
            .read_line(&mut line)
            .await
            .unwrap();
        let request: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(request["verb"], verb);
        stream
            .write_all(format!("{reply}\n").as_bytes())
            .await
            .unwrap();
        // Wait for the client to consume this response before dropping the pipe.
        let _ = tokio::time::timeout(CONTROL_TIMEOUT, stream.read_u8())
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rejects_mismatched_identity_and_unacknowledged_shutdown() {
        let root = tempfile::tempdir().unwrap();
        let home = resolve_home(root.path()).unwrap();
        let mut listener = local_pipe::bind(&home).unwrap();
        let pid = std::process::id();
        let ready = json!({
            "ok": true, "protocol": 1, "id": 1,
            "result": {
                "pid": pid, "hermes_home": home, "runtime_protocol": 1,
                "served_profiles": [{"home": home, "profile_id": home}],
                "state": "ready", "capabilities": [CAPABILITY], "authority_epoch": 1,
                "instance_id": "test", "api_origin": "http://127.0.0.1:9000", "supervisor": "none"
            }
        });
        for (key, value) in [("pid", json!(0)), ("hermes_home", json!("wrong"))] {
            let mut invalid = ready.clone();
            invalid["result"][key] = value;
            let location = home.clone();
            let status = tokio::task::spawn_blocking(move || running_pid(&location));
            answer_once(&mut listener, "identify", invalid).await;
            assert_eq!(
                status.await.unwrap().unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
        }

        let location = home.clone();
        let stop = tokio::spawn(async move { request_shutdown(&location).await });
        answer_once(&mut listener, "identify", ready).await;
        answer_once(
            &mut listener,
            "stop",
            json!({
                "protocol": 1, "id": 1, "ok": true, "result": {"stopping": false}
            }),
        )
        .await;
        let err = stop.await.unwrap().unwrap_err();
        assert_eq!(err.to_string(), "gateway did not acknowledge shutdown");
        let file = home.join("file");
        std::fs::write(&file, b"file").unwrap();
        assert!(running_pid(&file).is_err());
        assert!(request_shutdown(&file).await.is_err());
    }

    #[tokio::test]
    async fn a_missing_home_has_no_owner_to_stop() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("unused");
        assert_eq!(running_pid(&home).unwrap(), None);
        assert_eq!(request_shutdown(&home).await.unwrap(), None);
        assert!(!home.exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn discovery_respects_a_short_deadline_during_startup() {
        let home = tempfile::tempdir().unwrap();
        let mut runtime = claim(home.path()).unwrap().unwrap();
        let start = Instant::now();
        let verdict = ensure(
            home.path(),
            Duration::from_millis(40),
            Command::new("unused"),
        );
        assert_eq!(verdict.exit_code(), 5);
        assert!(start.elapsed() < Duration::from_secs(1));
        let cfg = hermes_config::load_config(home.path().to_str()).unwrap();
        runtime.serve(Chat::new(cfg)).unwrap();
        assert_eq!(running_pid(home.path()).unwrap(), Some(std::process::id()));
    }
}
