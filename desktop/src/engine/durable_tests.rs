//! Unit and subprocess tests for durable prompt-store readiness acknowledgement (`durable.rs`
//! and `Supervisor` gating `EngineState::Running` on database recovery + lock ownership).

use std::fs;
use std::io;
use std::io::Read;
use std::io::Write;
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::mpsc::channel;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use tempfile::TempDir;

use super::DurableStatus;
use super::EngineState;
use super::Event;
use super::Supervisor;
use super::durable::exchange_health_http;
use super::durable::has_durable_admissions_store;
use super::durable::is_admissions_lock_held;
use super::durable::probe_durable_store;
use super::durable::read_http_200;
use super::launch::ADMISSIONS_LOCK_FILE;
use super::launch_tests::FastClock;
use super::launch_tests::fake_engine_config;
use super::supervisor::Outcome;
use super::supervisor::await_ready;
use super::tests::FakeChild;
use super::tests::await_ready_noop;

struct FailingIo {
    fail_write: bool,
    fail_read: bool,
}

impl Write for FailingIo {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.fail_write {
            Err(io::Error::other("write failed"))
        } else {
            Ok(buf.len())
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Read for FailingIo {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        if self.fail_read {
            Err(io::Error::other("read failed"))
        } else {
            Ok(0)
        }
    }
}

fn serve_once(response: &'static [u8]) -> (u16, thread::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("local addr").port();
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept probe");
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let mut req = [0_u8; 256];
        let n = stream.read(&mut req).unwrap_or(0);
        if !response.is_empty() {
            let _ = stream.write_all(response);
            let _ = stream.flush();
        }
        String::from_utf8_lossy(&req[..n]).into_owned()
    });
    (port, handle)
}

#[test]
fn http_helpers_verify_status_lines_and_io_errors() {
    assert!(!exchange_health_http(
        &mut FailingIo {
            fail_write: true,
            fail_read: false,
        },
        9000
    ));
    assert!(!exchange_health_http(
        &mut FailingIo {
            fail_write: false,
            fail_read: true,
        },
        9000
    ));
    assert!(read_http_200(&mut io::Cursor::new(
        b"HTTP/1.1 200 OK\r\n\r\n"
    )));
    assert!(read_http_200(&mut io::Cursor::new(
        b"HTTP/1.0 200 OK\r\n\r\n"
    )));
    assert!(!read_http_200(&mut io::Cursor::new(
        b"HTTP/1.1 503 Busy\r\n\r\n"
    )));
    assert!(!read_http_200(&mut io::Cursor::new(
        b"FTP/1.1 200 OK\r\n\r\n"
    )));
    assert!(!read_http_200(&mut io::Cursor::new(b"")));
    let long_200 = format!("HTTP/1.1 200 {}", "X".repeat(200));
    assert!(read_http_200(&mut io::Cursor::new(long_200.as_bytes())));
}

#[test]
fn lock_helpers_verify_held_lock_and_non_empty_admissions_db() {
    let dir = TempDir::new().expect("tempdir");
    let lock_path = dir.path().join(ADMISSIONS_LOCK_FILE);
    let db_path = dir.path().join("desktop_admissions.db");
    assert!(!is_admissions_lock_held(&lock_path));
    assert!(!has_durable_admissions_store(dir.path()));

    fs::write(&lock_path, b"").expect("create lock file");
    fs::write(&db_path, b"").expect("empty db");
    assert!(!is_admissions_lock_held(&lock_path));

    let holder = fs::OpenOptions::new()
        .write(true)
        .open(&lock_path)
        .expect("open lock holder");
    holder.try_lock().expect("lock admissions");
    assert!(is_admissions_lock_held(&lock_path));
    assert!(!has_durable_admissions_store(dir.path()));

    fs::write(&db_path, b"SQLite format 3\0").expect("initialized db");
    assert!(has_durable_admissions_store(dir.path()));

    drop(holder);
    assert!(!has_durable_admissions_store(dir.path()));
}

#[test]
fn probe_durable_store_distinguishes_ready_volatile_and_unready() {
    let dir = TempDir::new().expect("tempdir");
    assert_eq!(
        probe_durable_store(dir.path(), 9, Duration::ZERO),
        DurableStatus::Unready
    );
    let closed_listener = TcpListener::bind("127.0.0.1:0").expect("ephemeral");
    let closed_port = closed_listener.local_addr().expect("addr").port();
    drop(closed_listener);
    assert_eq!(
        probe_durable_store(dir.path(), closed_port, Duration::from_millis(150)),
        DurableStatus::Unready
    );

    let (vol_port, vol_srv) = serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}");
    assert_eq!(
        probe_durable_store(dir.path(), vol_port, Duration::from_secs(2)),
        DurableStatus::Volatile
    );
    let seen_req = vol_srv.join().expect("join health server");
    assert!(seen_req.starts_with("GET /api/health HTTP/1.1\r\n"));
    assert!(seen_req.contains(&format!("Host: 127.0.0.1:{vol_port}\r\n")));

    let (eof_port, eof_srv) = serve_once(b"");
    assert_eq!(
        probe_durable_store(dir.path(), eof_port, Duration::from_secs(2)),
        DurableStatus::Unready
    );
    let _ = eof_srv.join();

    let lock_path = dir.path().join(ADMISSIONS_LOCK_FILE);
    fs::write(&lock_path, b"").expect("lock file");
    fs::write(dir.path().join("desktop_admissions.db"), b"sqlite-ready").expect("db file");
    let holder = fs::OpenOptions::new()
        .write(true)
        .open(&lock_path)
        .expect("open lock");
    holder.try_lock().expect("hold lock");

    let (ok_port, ok_srv) = serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}");
    assert_eq!(
        probe_durable_store(dir.path(), ok_port, Duration::from_secs(2)),
        DurableStatus::Ready
    );
    let _ = ok_srv.join();
    drop(holder);
}

#[test]
fn await_ready_ignores_premature_or_duplicate_events_and_times_out_on_store_init() {
    let grace = Duration::from_millis(20);
    let (tx, rx) = channel();
    tx.send(Event::Durable(2, DurableStatus::Ready))
        .expect("premature durable before ready ignored");
    tx.send(Event::Ready(2, 5555)).expect("first ready");
    tx.send(Event::Ready(2, 9999))
        .expect("duplicate ready ignored");
    let mut child = FakeChild::new(10);
    let tx_probe = tx.clone();
    let mut probes = 0_usize;
    let mut on_port = |port: u16, _: Duration| {
        probes += 1;
        assert_eq!(port, 5555);
        tx_probe
            .send(Event::Durable(2, DurableStatus::Ready))
            .expect("durable ready");
    };
    let res = await_ready(
        &mut child,
        Duration::from_secs(1),
        grace,
        &rx,
        2,
        &mut on_port,
    );
    assert_eq!(res, Ok(5555));
    assert_eq!(probes, 1);

    tx.send(Event::Ready(6, 6666))
        .expect("ready without durable");
    let store_timed_out = await_ready_noop(&mut child, Duration::from_millis(10), grace, &rx, 6);
    assert!(matches!(
        store_timed_out,
        Err(Outcome::Exited(msg)) if msg.contains("initialize its prompt store")
    ));
}

#[test]
fn await_ready_rejects_volatile_and_unready_durable_status() {
    let grace = Duration::from_millis(20);

    let (tx0, rx0) = channel();
    tx0.send(Event::Ready(1, 7000)).expect("ready");
    tx0.send(Event::Durable(99, DurableStatus::Volatile))
        .expect("stale durable ignored");
    tx0.send(Event::Durable(1, DurableStatus::Ready))
        .expect("active durable ready");
    let mut c0 = FakeChild::new(10);
    assert_eq!(
        await_ready_noop(&mut c0, Duration::from_secs(1), grace, &rx0, 1),
        Ok(7000)
    );

    let (tx1, rx1) = channel();
    tx1.send(Event::Ready(1, 7001)).expect("ready");
    tx1.send(Event::Durable(1, DurableStatus::Volatile))
        .expect("volatile durable");
    let mut c1 = FakeChild::new(10);
    let r1 = await_ready_noop(&mut c1, Duration::from_secs(1), grace, &rx1, 1);
    assert!(matches!(r1, Err(Outcome::Fatal(ref m)) if m.contains("durable prompt storage")));
    assert!(c1.stopped);

    let (tx2, rx2) = channel();
    tx2.send(Event::Ready(2, 7002)).expect("ready");
    tx2.send(Event::Durable(2, DurableStatus::Unready))
        .expect("unready durable");
    let mut c2 = FakeChild::new(10);
    let r2 = await_ready_noop(&mut c2, Duration::from_secs(1), grace, &rx2, 2);
    assert!(matches!(r2, Err(Outcome::Exited(ref m)) if m.contains("stopped before it was ready")));
}

#[test]
fn await_ready_drains_queued_volatile_stop_and_close_after_durable_ack() {
    let grace = Duration::from_millis(20);

    let (tx_stale, rx_stale) = channel();
    tx_stale.send(Event::Ready(3, 7000)).expect("ready");
    tx_stale
        .send(Event::Durable(3, DurableStatus::Ready))
        .expect("durable ready");
    tx_stale.send(Event::Volatile(99)).expect("stale volatile");
    tx_stale.send(Event::Closed(99)).expect("stale close");
    let mut c_stale = FakeChild::new(10);
    assert_eq!(
        await_ready_noop(&mut c_stale, Duration::from_secs(1), grace, &rx_stale, 3),
        Ok(7000)
    );

    let (tx3, rx3) = channel();
    tx3.send(Event::Ready(3, 7003)).expect("ready");
    tx3.send(Event::Durable(3, DurableStatus::Ready))
        .expect("durable ready");
    tx3.send(Event::Volatile(3))
        .expect("queued volatile on same run");
    let mut c3 = FakeChild::new(10);
    let r3 = await_ready_noop(&mut c3, Duration::from_secs(1), grace, &rx3, 3);
    assert!(matches!(r3, Err(Outcome::Fatal(ref m)) if m.contains("durable prompt storage")));
    assert!(c3.stopped);

    let (tx4, rx4) = channel();
    tx4.send(Event::Ready(4, 7004)).expect("ready");
    tx4.send(Event::Durable(4, DurableStatus::Ready))
        .expect("durable ready");
    tx4.send(Event::Stop).expect("queued stop");
    let mut c4 = FakeChild::new(10);
    assert_eq!(
        await_ready_noop(&mut c4, Duration::from_secs(1), grace, &rx4, 4),
        Err(Outcome::Stop)
    );

    let (tx5, rx5) = channel();
    tx5.send(Event::Ready(5, 7005)).expect("ready");
    tx5.send(Event::Durable(5, DurableStatus::Ready))
        .expect("durable ready");
    tx5.send(Event::Closed(5)).expect("queued close");
    let mut c5 = FakeChild::new(10);
    let r5 = await_ready_noop(&mut c5, Duration::from_secs(1), grace, &rx5, 5);
    assert!(matches!(r5, Err(Outcome::Exited(ref m)) if m.contains("exit code 9")));
}

#[test]
fn supervisor_never_publishes_running_when_durable_store_probe_reports_volatile() {
    let dir = TempDir::new().expect("tempdir");
    let mut cfg = fake_engine_config(
        dir.path(),
        "ready",
        43240,
        env!("CARGO_PKG_VERSION"),
        &[],
        Arc::new(Mutex::new(Vec::new())),
    );
    cfg.durable_probe = Arc::new(|_, _, _| DurableStatus::Volatile);

    let (tx, rx) = channel();
    let _sup = Supervisor::start_with_clock(
        cfg,
        Arc::new(FastClock::default()),
        Arc::new(move |s: &EngineState| {
            let _ = tx.send(s.clone());
        }),
    );

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut seen = Vec::new();
    let reason = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let st = rx.recv_timeout(left).expect("state before timeout");
        seen.push(st.clone());
        if let EngineState::Stopped { reason } = st {
            break reason;
        }
    };
    assert!(reason.contains("durable prompt storage"));
    assert!(!seen.iter().any(|s| matches!(s, EngineState::Running(_))));
}
