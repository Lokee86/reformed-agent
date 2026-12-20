//! Gateway-owned native PTY session manager with per-owner binding, monotonic attachment
//! generations, atomic write revocation fencing, bounded ring buffers and non-blocking registry
//! operations (PR M4).

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

pub(super) use super::pty_buffer::PtyBackendHandle;
pub use super::pty_buffer::PtyHandle;
use super::pty_buffer::{
    DisconnectedConns, PtyError, PtyMeta, PtyOwner, PtyReadChunk, PtyRingBuffer, PtySession,
    GATEWAY_PTY_MAX_TOTAL_BYTES, PTY_MAX_WRITE_BYTES, PTY_RING_MAX_BYTES,
};

fn lock_unpoison<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

struct PtyRegistry {
    entries: HashMap<String, Arc<PtySession>>,
    owner_index: HashMap<PtyOwner, String>,
    pending_opens: HashSet<PtyOwner>,
    reserved_bytes: usize,
}

struct ReservationGuard<'a> {
    registry: &'a Mutex<PtyRegistry>,
    owner: PtyOwner,
    bytes: usize,
    armed: bool,
}

impl Drop for ReservationGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let mut reg = lock_unpoison(self.registry);
            reg.pending_opens.remove(&self.owner);
            reg.reserved_bytes = reg.reserved_bytes.saturating_sub(self.bytes);
        }
    }
}

struct OpFenceGuard<'a> {
    disconnected: &'a Mutex<DisconnectedConns>,
    conn_id: u64,
    revoked: Arc<AtomicBool>,
}

impl OpFenceGuard<'_> {
    fn is_revoked(&self) -> bool {
        self.revoked.load(Ordering::Acquire)
    }
}

impl Drop for OpFenceGuard<'_> {
    fn drop(&mut self) {
        lock_unpoison(self.disconnected).end_op(self.conn_id);
    }
}

/// Thread-safe registry of gateway-owned PTYs bounded by a global byte budget.
pub struct PtyManager {
    registry: Mutex<PtyRegistry>,
    /// Strict leaf lock recording disconnected connection IDs so concurrent opens/reattaches
    /// never attach an already-disconnected connection.
    disconnected: Mutex<DisconnectedConns>,
    max_total_bytes: usize,
    per_pty_bytes: usize,
}

impl Default for PtyManager {
    fn default() -> Self {
        Self::new(GATEWAY_PTY_MAX_TOTAL_BYTES, PTY_RING_MAX_BYTES)
    }
}

impl PtyManager {
    #[must_use]
    pub fn new(max_total_bytes: usize, per_pty_bytes: usize) -> Self {
        Self {
            registry: Mutex::new(PtyRegistry {
                entries: HashMap::new(),
                owner_index: HashMap::new(),
                pending_opens: HashSet::new(),
                reserved_bytes: 0,
            }),
            disconnected: Mutex::new(DisconnectedConns::default()),
            max_total_bytes: max_total_bytes.max(1),
            per_pty_bytes: per_pty_bytes.max(1),
        }
    }

    fn is_disconnected(&self, conn_id: u64) -> bool {
        lock_unpoison(&self.disconnected).contains(conn_id)
    }

    fn begin_op(&self, conn_id: u64, expected: u64) -> Result<OpFenceGuard<'_>, PtyError> {
        let Some(revoked) = lock_unpoison(&self.disconnected).begin_op(conn_id) else {
            return Err(PtyError::StaleAttachment {
                expected,
                actual: 1,
            });
        };
        Ok(OpFenceGuard {
            disconnected: &self.disconnected,
            conn_id,
            revoked,
        })
    }

    fn ensure_not_revoked(
        &self,
        fence: &OpFenceGuard<'_>,
        conn_id: u64,
        expected: u64,
    ) -> Result<(), PtyError> {
        if fence.is_revoked() || self.is_disconnected(conn_id) {
            return Err(PtyError::StaleAttachment {
                expected,
                actual: 1,
            });
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn is_disconnected_for_test(&self, conn_id: u64) -> bool {
        self.is_disconnected(conn_id)
    }

    #[cfg(test)]
    pub(super) fn entry_count(&self) -> usize {
        lock_unpoison(&self.registry).entries.len()
    }

    #[cfg(test)]
    pub(super) fn mark_pending_for_test(&self, owner: PtyOwner) {
        lock_unpoison(&self.registry).pending_opens.insert(owner);
    }

    #[cfg(test)]
    pub(super) fn mark_closed_for_test(&self, pty_id: &str) {
        if let Some(session) = lock_unpoison(&self.registry).entries.get(pty_id).cloned() {
            lock_unpoison(&session.meta).closed = true;
        }
    }

    #[cfg(test)]
    pub(super) fn insert_for_test(
        &self,
        pty_id: String,
        owner: PtyOwner,
        conn_id: u64,
        cols: u16,
        rows: u16,
        backend: Arc<dyn PtyBackendHandle>,
    ) {
        let ring = Arc::new(Mutex::new(PtyRingBuffer::new(self.per_pty_bytes)));
        let session = Arc::new(PtySession {
            meta: Mutex::new(PtyMeta {
                owner: owner.clone(),
                attachment_generation: 1,
                attached_conn: Some(conn_id),
                cols,
                rows,
                closed: false,
            }),
            write_gate: Mutex::new(()),
            ring,
            backend,
        });
        let mut reg = lock_unpoison(&self.registry);
        reg.owner_index.insert(owner, pty_id.clone());
        reg.entries.insert(pty_id, session);
    }

    fn validate_dimensions(cols: u16, rows: u16) -> Result<(), PtyError> {
        if !(1..=500).contains(&cols) || !(1..=200).contains(&rows) {
            return Err(PtyError::InvalidParams(format!(
                "terminal dimensions {cols}x{rows} outside 1..=500 x 1..=200"
            )));
        }
        Ok(())
    }

    fn lookup(&self, pty_id: &str) -> Result<Arc<PtySession>, PtyError> {
        lock_unpoison(&self.registry)
            .entries
            .get(pty_id)
            .cloned()
            .ok_or_else(|| PtyError::NotFound(pty_id.to_owned()))
    }

    /// Idempotently opens a native PTY for `owner` or reattaches to an existing one, incrementing
    /// `attachment_generation` to fence any superseded controller. Never holds the global
    /// registry mutex across per-session locks, resize, or PTY spawn syscalls.
    pub fn open_or_attach(
        &self,
        owner: PtyOwner,
        workspace_root: &Path,
        cols: u16,
        rows: u16,
        conn_id: u64,
    ) -> Result<PtyHandle, PtyError> {
        self.open_or_attach_with_spawner(owner, cols, rows, conn_id, |ring| {
            spawn_native_pty(workspace_root, cols, rows, ring, None)
        })
    }

    #[cfg(all(test, unix))]
    pub(super) fn open_or_attach_with_shell(
        &self,
        owner: PtyOwner,
        workspace_root: &Path,
        cols: u16,
        rows: u16,
        conn_id: u64,
        shell_override: Option<&str>,
    ) -> Result<PtyHandle, PtyError> {
        self.open_or_attach_with_spawner(owner, cols, rows, conn_id, |ring| {
            spawn_native_pty(workspace_root, cols, rows, ring, shell_override)
        })
    }

    pub(super) fn open_or_attach_with_spawner(
        &self,
        owner: PtyOwner,
        cols: u16,
        rows: u16,
        conn_id: u64,
        spawner: impl FnOnce(Arc<Mutex<PtyRingBuffer>>) -> Result<Arc<dyn PtyBackendHandle>, PtyError>,
    ) -> Result<PtyHandle, PtyError> {
        Self::validate_dimensions(cols, rows)?;
        let fence = self.begin_op(conn_id, 0)?;
        let existing = {
            let mut reg = lock_unpoison(&self.registry);
            if let Some((pty_id, session)) = reg
                .owner_index
                .get(&owner)
                .and_then(|id| reg.entries.get(id).map(|s| (id.clone(), Arc::clone(s))))
            {
                Some((pty_id, session))
            } else {
                if reg.pending_opens.contains(&owner) {
                    return Err(PtyError::InvalidParams(
                        "PTY open already in progress for this session".into(),
                    ));
                }
                let used_bytes = reg.entries.len().saturating_mul(self.per_pty_bytes);
                let projected = used_bytes
                    .saturating_add(reg.reserved_bytes)
                    .saturating_add(self.per_pty_bytes);
                if projected > self.max_total_bytes {
                    return Err(PtyError::BudgetExceeded(format!(
                        "gateway PTY buffer budget exhausted ({used_bytes}/{} bytes)",
                        self.max_total_bytes
                    )));
                }
                reg.pending_opens.insert(owner.clone());
                reg.reserved_bytes = reg.reserved_bytes.saturating_add(self.per_pty_bytes);
                None
            }
        };

        if let Some((pty_id, session)) = existing {
            let mut meta = lock_unpoison(&session.meta);
            if meta.closed {
                return Err(PtyError::NotFound(pty_id));
            }
            self.ensure_not_revoked(&fence, conn_id, meta.attachment_generation)?;
            session.backend.resize(cols, rows)?;
            self.ensure_not_revoked(&fence, conn_id, meta.attachment_generation)?;
            meta.attachment_generation = meta.attachment_generation.saturating_add(1);
            meta.attached_conn = Some(conn_id);
            meta.cols = cols;
            meta.rows = rows;
            return Ok(PtyHandle {
                pty_id,
                attachment_generation: meta.attachment_generation,
                cols,
                rows,
                reused: true,
            });
        }

        let mut reservation = ReservationGuard {
            registry: &self.registry,
            owner: owner.clone(),
            bytes: self.per_pty_bytes,
            armed: true,
        };
        let ring = Arc::new(Mutex::new(PtyRingBuffer::new(self.per_pty_bytes)));
        let backend = spawner(Arc::clone(&ring))?;
        let pty_id = format!("pty_{}", uuid::Uuid::new_v4().simple());

        let disconnected = {
            let mut reg = lock_unpoison(&self.registry);
            reg.pending_opens.remove(&owner);
            reg.reserved_bytes = reg.reserved_bytes.saturating_sub(self.per_pty_bytes);
            reservation.armed = false;
            let was_disconnected = fence.is_revoked() || self.is_disconnected(conn_id);
            if !was_disconnected {
                let session = Arc::new(PtySession {
                    meta: Mutex::new(PtyMeta {
                        owner: owner.clone(),
                        attachment_generation: 1,
                        attached_conn: Some(conn_id),
                        cols,
                        rows,
                        closed: false,
                    }),
                    write_gate: Mutex::new(()),
                    ring,
                    backend: Arc::clone(&backend),
                });
                reg.owner_index.insert(owner, pty_id.clone());
                reg.entries.insert(pty_id.clone(), session);
            }
            was_disconnected
        };
        if disconnected {
            backend.terminate();
            return Err(PtyError::StaleAttachment {
                expected: 0,
                actual: 1,
            });
        }
        Ok(PtyHandle {
            pty_id,
            attachment_generation: 1,
            cols,
            rows,
            reused: false,
        })
    }

    pub fn write(
        &self,
        pty_id: &str,
        owner: &PtyOwner,
        conn_id: u64,
        generation: u64,
        data: &[u8],
    ) -> Result<(), PtyError> {
        if data.len() > PTY_MAX_WRITE_BYTES {
            return Err(PtyError::BudgetExceeded(format!(
                "write payload {} bytes exceeds {} byte limit",
                data.len(),
                PTY_MAX_WRITE_BYTES
            )));
        }
        let session = self.lookup(pty_id)?;
        // Validate before acquiring write_gate (also covers empty writes).
        PtySession::validate(&lock_unpoison(&session.meta), owner, conn_id, generation)?;
        if data.is_empty() {
            return Ok(());
        }
        let _write_guard = lock_unpoison(&session.write_gate);
        let mut off = 0;
        while off < data.len() {
            PtySession::validate(&lock_unpoison(&session.meta), owner, conn_id, generation)?;
            if !session.backend.wait_writable(25)? {
                continue;
            }
            let n = {
                let meta = lock_unpoison(&session.meta);
                PtySession::validate(&meta, owner, conn_id, generation)?;
                session.backend.try_write_nonblock(&data[off..])?
            };
            off += n;
        }
        Ok(())
    }

    pub fn resize(
        &self,
        pty_id: &str,
        owner: &PtyOwner,
        conn_id: u64,
        generation: u64,
        cols: u16,
        rows: u16,
    ) -> Result<(), PtyError> {
        Self::validate_dimensions(cols, rows)?;
        let session = self.lookup(pty_id)?;
        let mut meta = lock_unpoison(&session.meta);
        PtySession::validate(&meta, owner, conn_id, generation)?;
        session.backend.resize(cols, rows)?;
        meta.cols = cols;
        meta.rows = rows;
        Ok(())
    }

    pub fn read_since(
        &self,
        pty_id: &str,
        owner: &PtyOwner,
        conn_id: u64,
        generation: u64,
        since_seq: u64,
    ) -> Result<PtyReadChunk, PtyError> {
        let session = self.lookup(pty_id)?;
        let meta = lock_unpoison(&session.meta);
        PtySession::validate(&meta, owner, conn_id, generation)?;
        let chunk = lock_unpoison(&session.ring).read_since(since_seq);
        Ok(chunk)
    }

    pub fn detach(
        &self,
        pty_id: &str,
        owner: &PtyOwner,
        conn_id: u64,
        generation: u64,
    ) -> Result<(), PtyError> {
        let session = self.lookup(pty_id)?;
        let mut meta = lock_unpoison(&session.meta);
        PtySession::validate(&meta, owner, conn_id, generation)?;
        meta.attached_conn = None;
        Ok(())
    }

    /// Marks `conn_id` disconnected and detaches all PTYs currently attached to it.
    pub fn detach_conn(&self, conn_id: u64) {
        lock_unpoison(&self.disconnected).record(conn_id);
        let sessions: Vec<Arc<PtySession>> = lock_unpoison(&self.registry)
            .entries
            .values()
            .cloned()
            .collect();
        for session in sessions {
            let mut meta = lock_unpoison(&session.meta);
            if meta.attached_conn == Some(conn_id) {
                meta.attached_conn = None;
            }
        }
    }

    pub fn close(
        &self,
        pty_id: &str,
        owner: &PtyOwner,
        conn_id: u64,
        generation: u64,
    ) -> Result<(), PtyError> {
        let session = self.lookup(pty_id)?;
        {
            let mut meta = lock_unpoison(&session.meta);
            PtySession::validate(&meta, owner, conn_id, generation)?;
            meta.closed = true;
            meta.attached_conn = None;
        }
        let removed = {
            let mut reg = lock_unpoison(&self.registry);
            if reg.owner_index.get(owner).map(String::as_str) == Some(pty_id) {
                reg.owner_index.remove(owner);
            }
            reg.entries.remove(pty_id)
        };
        if let Some(s) = removed {
            s.backend.terminate();
            drop(s);
        }
        Ok(())
    }
}

#[cfg(unix)]
use super::pty_unix::spawn_native_pty;

#[cfg(not(unix))]
fn spawn_native_pty(
    _workspace_root: &Path,
    _cols: u16,
    _rows: u16,
    _ring: Arc<Mutex<PtyRingBuffer>>,
    _shell_override: Option<&str>,
) -> Result<Arc<dyn PtyBackendHandle>, PtyError> {
    Err(PtyError::Unsupported(
        "native PTY terminal requires Unix (explicitly unsupported on Windows)".into(),
    ))
}
