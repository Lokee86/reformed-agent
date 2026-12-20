//! Bounded per-PTY output ring buffer, ownership identity and typed errors for PR M4.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// Maximum buffered output retained per active PTY (256 KiB).
pub const PTY_RING_MAX_BYTES: usize = 256 * 1024;

/// Maximum combined ring-buffer allocation across all active PTYs in one gateway (8 MiB).
pub const GATEWAY_PTY_MAX_TOTAL_BYTES: usize = 8 * 1024 * 1024;

/// Maximum single write payload accepted from a client (64 KiB).
pub const PTY_MAX_WRITE_BYTES: usize = 64 * 1024;

/// Canonical ownership tuple binding a PTY to one profile, workspace and session.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PtyOwner {
    pub profile_id: String,
    pub workspace_id: String,
    pub session_id: String,
}

/// Output chunk returned by [`PtyRingBuffer::read_since`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtyReadChunk {
    pub bytes: Vec<u8>,
    pub next_seq: u64,
    pub truncated: bool,
}

/// Bounded byte ring buffer with monotonic sequence tracking and explicit truncation detection.
#[derive(Debug, Clone)]
pub struct PtyRingBuffer {
    buf: VecDeque<u8>,
    max_bytes: usize,
    base_seq: u64,
    next_seq: u64,
}

impl PtyRingBuffer {
    #[must_use]
    pub fn new(max_bytes: usize) -> Self {
        let cap = max_bytes.max(1);
        Self {
            buf: VecDeque::new(),
            max_bytes: cap,
            base_seq: 0,
            next_seq: 0,
        }
    }

    /// Appends `chunk`, evicting the oldest bytes if the ring exceeds `max_bytes`.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub fn push(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        if chunk.len() >= self.max_bytes {
            let skip = chunk.len() - self.max_bytes;
            self.buf.clear();
            self.buf.extend(&chunk[skip..]);
            self.next_seq = self.next_seq.saturating_add(chunk.len() as u64);
            self.base_seq = self.next_seq.saturating_sub(self.buf.len() as u64);
            return;
        }
        let overflow = self
            .buf
            .len()
            .saturating_add(chunk.len())
            .saturating_sub(self.max_bytes);
        if overflow > 0 {
            self.buf.drain(..overflow);
            self.base_seq = self.base_seq.saturating_add(overflow as u64);
        }
        self.buf.extend(chunk);
        self.next_seq = self.next_seq.saturating_add(chunk.len() as u64);
    }

    /// Reads all buffered bytes from `since_seq` onwards. Sets `truncated = true` if bytes at
    /// `since_seq` were already evicted by backpressure.
    #[must_use]
    pub fn read_since(&self, since_seq: u64) -> PtyReadChunk {
        if since_seq >= self.next_seq {
            return PtyReadChunk {
                bytes: Vec::new(),
                next_seq: self.next_seq,
                truncated: false,
            };
        }
        let truncated = since_seq < self.base_seq;
        let offset = if truncated {
            0
        } else {
            (since_seq - self.base_seq) as usize
        };
        let bytes: Vec<u8> = self.buf.iter().skip(offset).copied().collect();
        PtyReadChunk {
            bytes,
            next_seq: self.next_seq,
            truncated,
        }
    }

    #[cfg(test)]
    #[must_use]
    pub fn next_seq(&self) -> u64 {
        self.next_seq
    }

    #[cfg(test)]
    #[must_use]
    pub fn capacity_budget(&self) -> usize {
        self.max_bytes
    }
}

/// Typed fail-closed errors for gateway-owned PTY lifecycle operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PtyError {
    #[cfg_attr(unix, allow(dead_code))]
    Unsupported(String),
    NotFound(String),
    OwnerMismatch,
    StaleAttachment {
        expected: u64,
        actual: u64,
    },
    BudgetExceeded(String),
    InvalidParams(String),
    #[cfg_attr(not(unix), allow(dead_code))]
    Io(String),
}

impl fmt::Display for PtyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(msg) => write!(f, "pty_unsupported: {msg}"),
            Self::NotFound(id) => write!(f, "pty_not_found: {id}"),
            Self::OwnerMismatch => write!(f, "pty_owner_mismatch: caller does not own this PTY"),
            Self::StaleAttachment { expected, actual } => write!(
                f,
                "stale_attachment: expected generation {expected}, current generation {actual}"
            ),
            Self::BudgetExceeded(msg) => write!(f, "pty_budget_exceeded: {msg}"),
            Self::InvalidParams(msg) => write!(f, "pty_invalid_params: {msg}"),
            Self::Io(msg) => write!(f, "pty_io: {msg}"),
        }
    }
}

impl std::error::Error for PtyError {}

/// Handle returned by [`super::pty_manager::PtyManager::open_or_attach`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtyHandle {
    pub pty_id: String,
    pub attachment_generation: u64,
    pub cols: u16,
    pub rows: u16,
    pub reused: bool,
}

const MAX_TRACKED_DISCONNECTED_CONNS: usize = 4096;

#[derive(Default)]
pub(super) struct DisconnectedConns {
    set: HashSet<u64>,
    order: VecDeque<u64>,
    active: HashMap<u64, (usize, Arc<AtomicBool>)>,
}

impl DisconnectedConns {
    pub(super) fn contains(&self, conn_id: u64) -> bool {
        self.set.contains(&conn_id)
    }

    pub(super) fn begin_op(&mut self, conn_id: u64) -> Option<Arc<AtomicBool>> {
        if self.set.contains(&conn_id) {
            return None;
        }
        let entry = self
            .active
            .entry(conn_id)
            .or_insert_with(|| (0, Arc::new(AtomicBool::new(false))));
        entry.0 += 1;
        Some(Arc::clone(&entry.1))
    }

    pub(super) fn end_op(&mut self, conn_id: u64) {
        if let Some((count, _)) = self.active.get_mut(&conn_id) {
            *count -= 1;
            if *count == 0 {
                self.active.remove(&conn_id);
            }
        }
    }

    pub(super) fn record(&mut self, conn_id: u64) {
        if let Some((_, flag)) = self.active.get(&conn_id) {
            flag.store(true, Ordering::Release);
        }
        if self.set.insert(conn_id) {
            self.order.push_back(conn_id);
            while self.order.len() > MAX_TRACKED_DISCONNECTED_CONNS {
                if let Some(old) = self.order.pop_front() {
                    self.set.remove(&old);
                }
            }
        }
    }
}

pub(super) trait PtyBackendHandle: Send + Sync {
    /// Polls for writability without holding any session or registry lock.
    fn wait_writable(&self, timeout_ms: u32) -> Result<bool, PtyError>;
    /// Executes one non-blocking write syscall while the caller holds `session.meta`.
    fn try_write_nonblock(&self, data: &[u8]) -> Result<usize, PtyError>;
    fn resize(&self, cols: u16, rows: u16) -> Result<(), PtyError>;
    fn terminate(&self);
}

pub(super) struct PtyMeta {
    pub(super) owner: PtyOwner,
    pub(super) attachment_generation: u64,
    pub(super) attached_conn: Option<u64>,
    pub(super) cols: u16,
    pub(super) rows: u16,
    pub(super) closed: bool,
}

pub(super) struct PtySession {
    pub(super) meta: Mutex<PtyMeta>,
    pub(super) write_gate: Mutex<()>,
    pub(super) ring: Arc<Mutex<PtyRingBuffer>>,
    pub(super) backend: Arc<dyn PtyBackendHandle>,
}

impl Drop for PtySession {
    fn drop(&mut self) {
        self.backend.terminate();
    }
}

impl PtySession {
    pub(super) fn validate(
        meta: &PtyMeta,
        owner: &PtyOwner,
        conn_id: u64,
        generation: u64,
    ) -> Result<(), PtyError> {
        if !meta.closed && &meta.owner != owner {
            return Err(PtyError::OwnerMismatch);
        }
        if meta.closed
            || meta.attachment_generation != generation
            || meta.attached_conn != Some(conn_id)
        {
            return Err(PtyError::StaleAttachment {
                expected: meta.attachment_generation,
                actual: generation,
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disconnected_conns_ignores_duplicates_and_evicts_oldest() {
        let mut conns = DisconnectedConns::default();
        conns.record(1);
        conns.record(1);
        assert!(conns.contains(1));
        for id in 2..=(MAX_TRACKED_DISCONNECTED_CONNS as u64 + 2) {
            conns.record(id);
        }
        assert!(!conns.contains(1));
        assert!(conns.contains(MAX_TRACKED_DISCONNECTED_CONNS as u64 + 2));
    }
}
