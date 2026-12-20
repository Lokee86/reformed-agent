//! Verifying that a child `reformed desktop-gateway --private` finished `Chat::claim_admissions`
//! and retained durable SQLite prompt-store ownership before publishing `EngineState::Running`.

use std::fs::OpenOptions;
use std::fs::TryLockError;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Write;
use std::net::Ipv4Addr;
use std::net::SocketAddr;
use std::net::TcpStream;
use std::path::Path;
use std::time::Duration;

use super::launch::ADMISSIONS_LOCK_FILE;

const ADMISSIONS_DB_FILE: &str = "desktop_admissions.db";
const MAX_STATUS_BYTES: u64 = 128;

pub(super) trait ReadWrite: Read + Write {}
impl<T: Read + Write> ReadWrite for T {}

/// Result of checking whether a ready child gateway completed durable store initialization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DurableStatus {
    /// `/api/health` answered HTTP 200 and the child holds `desktop_admissions.lock`.
    Ready,
    /// `/api/health` answered HTTP 200 without holding `desktop_admissions.lock`.
    Volatile,
    /// The HTTP server did not answer 200 before closing or hitting the deadline.
    Unready,
}

/// Connects to `127.0.0.1:<port>`, waits up to `timeout` for `GET /api/health` to return HTTP 200
/// (proving `Chat::claim_admissions` and database recovery finished), and checks that the child
/// still holds `<home>/desktop_admissions.lock` with a non-empty `desktop_admissions.db`.
#[must_use]
pub fn probe_durable_store(home: &Path, port: u16, timeout: Duration) -> DurableStatus {
    if timeout.is_zero() || !probe_health_ok(port, timeout) {
        return DurableStatus::Unready;
    }
    if has_durable_admissions_store(home) {
        DurableStatus::Ready
    } else {
        DurableStatus::Volatile
    }
}

fn probe_health_ok(port: u16, timeout: Duration) -> bool {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, timeout) else {
        return false;
    };
    let _ = stream.set_write_timeout(Some(timeout));
    let _ = stream.set_read_timeout(Some(timeout));
    exchange_health_http(&mut stream, port)
}

pub(super) fn exchange_health_http(io: &mut dyn ReadWrite, port: u16) -> bool {
    let req =
        format!("GET /api/health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    io.write_all(req.as_bytes()).is_ok() && read_http_200(io)
}

pub(super) fn read_http_200(reader: &mut dyn Read) -> bool {
    let mut line = String::new();
    if BufReader::new(reader.take(MAX_STATUS_BYTES))
        .read_line(&mut line)
        .is_err()
    {
        return false;
    }
    let mut parts = line.split_whitespace();
    matches!(parts.next(), Some("HTTP/1.1" | "HTTP/1.0")) && parts.next() == Some("200")
}

pub(super) fn has_durable_admissions_store(home: &Path) -> bool {
    let db_ready = home
        .join(ADMISSIONS_DB_FILE)
        .metadata()
        .is_ok_and(|meta| meta.is_file() && meta.len() > 0);
    db_ready && is_admissions_lock_held(&home.join(ADMISSIONS_LOCK_FILE))
}

pub(super) fn is_admissions_lock_held(lock_path: &Path) -> bool {
    let Ok(file) = OpenOptions::new().write(true).open(lock_path) else {
        return false;
    };
    let Err(err) = file.try_lock() else {
        let _ = file.unlock();
        return false;
    };
    matches!(err, TryLockError::WouldBlock)
}
