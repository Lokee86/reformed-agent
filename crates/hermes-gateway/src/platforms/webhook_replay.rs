//! Transactional SQLite-backed replay store scoped to `(profile, route, digest)`.
//!
//! Uses `WAL` journaling + `PRAGMA synchronous = FULL` + `BEGIN IMMEDIATE`
//! transactions so replay admission is atomic, crash-durable on Windows and
//! Unix, and coordinated across concurrent threads, independent store
//! instances, and separate OS processes sharing the same database path.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};

/// Minimum retention window for admitted authenticated request digests (seconds).
pub const REPLAY_TTL_SECS: i64 = 600;
/// Hard ceiling on retained entries to bound memory and disk usage (fail closed when full).
pub const MAX_REPLAY_ENTRIES: usize = 16_384;

/// Durable, fail-closed, cross-instance coordinated replay store.
pub struct WebhookReplayStore {
    path: PathBuf,
    max_entries: usize,
    conn: Mutex<Connection>,
}

impl WebhookReplayStore {
    /// Opens (or creates) a durable SQLite replay database at `path`.
    /// Refuses empty paths and directories.
    pub fn open(path: PathBuf) -> Result<Self, String> {
        Self::open_with_capacity(path, MAX_REPLAY_ENTRIES)
    }

    pub fn open_with_capacity(path: PathBuf, max_entries: usize) -> Result<Self, String> {
        let raw = path.to_string_lossy();
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.starts_with(':')
            || trimmed.to_ascii_lowercase().starts_with("file:")
        {
            return Err(
                "webhook replay store path must be a persistent filesystem file path".to_string(),
            );
        }
        if path.is_dir() {
            return Err("webhook replay store path must be a file, not a directory".to_string());
        }
        path.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(fs::create_dir_all)
            .transpose()
            .map_err(|e| format!("failed to create replay dir: {e}"))?;
        let conn = open_configured(&path)?;
        Ok(Self {
            path,
            max_entries: max_entries.max(1),
            conn: Mutex::new(conn),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Atomically prunes expired entries, rejects replays (`Ok(false)`), enforces
    /// capacity (fail closed `Err`), and durably commits `(profile, route, digest, now_secs)`.
    pub fn check_and_record(
        &self,
        profile: &str,
        route: &str,
        digest: &str,
        now_secs: i64,
    ) -> Result<bool, String> {
        let digest_owned = digest.to_string();
        self.admit_with_clock(
            profile,
            route,
            || Some(now_secs),
            |_| Ok::<Option<String>, std::convert::Infallible>(Some(digest_owned)),
        )
        .map(|opt| opt.unwrap_or(false))
    }

    /// Serialises clock sampling, caller authentication (`verify`) and durable replay
    /// admission inside a single `BEGIN IMMEDIATE` SQLite transaction so concurrent
    /// requests cannot observe out-of-order clock samples against the persisted
    /// high-water mark.
    ///
    /// Returns `Ok(Ok(true))` on admission, `Ok(Ok(false))` on auth failure or replay,
    /// `Ok(Err(e))` when `verify` rejects with a caller-specific error before admission,
    /// and `Err(msg)` on clock unavailability, clock regression or storage error.
    pub fn admit_with_clock<E, C, V>(
        &self,
        profile: &str,
        route: &str,
        clock: C,
        verify: V,
    ) -> Result<Result<bool, E>, String>
    where
        C: FnOnce() -> Option<i64>,
        V: FnOnce(i64) -> Result<Option<String>, E>,
    {
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| "webhook replay store lock poisoned".to_string())?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| format!("replay store begin transaction failed: {e}"))?;

        let now_secs = clock().ok_or_else(|| "webhook clock unavailable".to_string())?;
        let digest = match verify(now_secs) {
            Ok(Some(d)) => d,
            Ok(None) => return Ok(Ok(false)),
            Err(e) => return Ok(Err(e)),
        };

        let hwm: Option<i64> = tx
            .query_row(
                "SELECT max_seen_at FROM webhook_replay_meta WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| format!("replay store high-water mark lookup failed: {e}"))?;
        if let Some(prev) = hwm.filter(|&prev| now_secs < prev) {
            return Err(format!(
                "replay store clock regressed ({now_secs} < {prev})"
            ));
        }
        tx.execute(
            "INSERT INTO webhook_replay_meta (id, max_seen_at) VALUES (1, ?1)
             ON CONFLICT(id) DO UPDATE SET max_seen_at = MAX(max_seen_at, excluded.max_seen_at)",
            params![now_secs],
        )
        .map_err(|e| format!("replay store high-water mark update failed: {e}"))?;

        let cutoff = now_secs.saturating_sub(REPLAY_TTL_SECS);
        tx.execute(
            "DELETE FROM webhook_replays WHERE seen_at < ?1",
            params![cutoff],
        )
        .map_err(|e| format!("replay store prune failed: {e}"))?;

        let exists: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM webhook_replays WHERE profile = ?1 AND route = ?2 AND digest = ?3)",
                params![profile, route, digest],
                |row| row.get(0),
            )
            .map_err(|e| format!("replay store lookup failed: {e}"))?;
        if exists {
            tx.commit()
                .map_err(|e| format!("replay store commit failed: {e}"))?;
            return Ok(Ok(false));
        }

        let count: i64 = tx
            .query_row("SELECT COUNT(*) FROM webhook_replays", [], |row| row.get(0))
            .map_err(|e| format!("replay store count failed: {e}"))?;
        if usize::try_from(count).unwrap_or(usize::MAX) >= self.max_entries {
            return Err("webhook replay store capacity exhausted".to_string());
        }

        tx.execute(
            "INSERT INTO webhook_replays (profile, route, digest, seen_at) VALUES (?1, ?2, ?3, ?4)",
            params![profile, route, digest, now_secs],
        )
        .map_err(|e| format!("replay store insert failed: {e}"))?;

        tx.commit()
            .map_err(|e| format!("replay store commit failed: {e}"))?;
        Ok(Ok(true))
    }
}

fn open_configured(path: &Path) -> Result<Connection, String> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_CREATE
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags)
        .map_err(|e| format!("failed to open replay store database: {e}"))?;
    conn.execute_batch(
        "PRAGMA busy_timeout = 5000;
         PRAGMA journal_mode = WAL;
         PRAGMA synchronous = FULL;
         CREATE TABLE IF NOT EXISTS webhook_replays (
             profile TEXT NOT NULL,
             route TEXT NOT NULL,
             digest TEXT NOT NULL,
             seen_at INTEGER NOT NULL,
             PRIMARY KEY (profile, route, digest)
         ) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS idx_webhook_replays_seen_at
             ON webhook_replays (seen_at);
         CREATE TABLE IF NOT EXISTS webhook_replay_meta (
             id INTEGER PRIMARY KEY CHECK (id = 1),
             max_seen_at INTEGER NOT NULL
         ) WITHOUT ROWID;",
    )
    .map_err(|e| format!("failed to initialise replay store schema: {e}"))?;

    let journal_mode: String = conn
        .query_row("PRAGMA journal_mode;", [], |row| row.get(0))
        .map_err(|e| format!("failed to verify replay store journal_mode: {e}"))?;
    let sync_mode: i64 = conn
        .query_row("PRAGMA synchronous;", [], |row| row.get(0))
        .map_err(|e| format!("failed to verify replay store synchronous mode: {e}"))?;
    let db_file: String = conn
        .query_row(
            "SELECT file FROM pragma_database_list WHERE name = 'main';",
            [],
            |row| row.get(0),
        )
        .map_err(|e| format!("failed to verify replay store backing file: {e}"))?;
    verify_connection_durability(&journal_mode, sync_mode, &db_file)?;
    let is_readonly = conn
        .is_readonly(rusqlite::MAIN_DB)
        .map_err(|e| format!("failed to verify replay store writability: {e}"))?;
    if is_readonly {
        return Err("replay store database opened read-only".to_string());
    }
    conn.execute_batch("BEGIN IMMEDIATE; ROLLBACK;")
        .map_err(|e| format!("replay store database is not writable: {e}"))?;
    Ok(conn)
}

fn verify_connection_durability(
    journal_mode: &str,
    sync_mode: i64,
    db_file: &str,
) -> Result<(), String> {
    if !journal_mode.eq_ignore_ascii_case("wal") {
        return Err(format!(
            "replay store requires durable WAL journal_mode, got '{journal_mode}'"
        ));
    }
    if sync_mode != 2 {
        return Err(format!(
            "replay store requires synchronous=FULL (2), got {sync_mode}"
        ));
    }
    if db_file.trim().is_empty() {
        return Err("replay store database is not backed by a persistent file".to_string());
    }
    Ok(())
}

#[cfg(test)]
mod durability_tests {
    use super::*;

    #[test]
    fn verify_connection_durability_rejects_non_wal_non_full_and_memory() {
        assert!(verify_connection_durability("wal", 2, "/tmp/replay.db").is_ok());
        assert!(verify_connection_durability("memory", 2, "/tmp/replay.db")
            .unwrap_err()
            .contains("WAL"));
        assert!(verify_connection_durability("wal", 1, "/tmp/replay.db")
            .unwrap_err()
            .contains("synchronous=FULL"));
        assert!(verify_connection_durability("wal", 2, "   ")
            .unwrap_err()
            .contains("persistent file"));
        assert!(WebhookReplayStore::open(PathBuf::from(":memory:")).is_err());
    }

    #[test]
    fn clock_regression_fails_closed_across_pruning_and_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("replay-hwm.db");
        let store = WebhookReplayStore::open(db.clone()).unwrap();
        assert!(store.check_and_record("p", "r", "d1", 1000).unwrap());
        assert!(store.check_and_record("p", "r", "d2", 1700).unwrap());
        let err = store.check_and_record("p", "r", "d1", 1000).unwrap_err();
        assert!(err.contains("clock regressed"), "{err}");
        drop(store);

        let reopened = WebhookReplayStore::open(db).unwrap();
        let err = reopened.check_and_record("p", "r", "d3", 1699).unwrap_err();
        assert!(err.contains("clock regressed"), "{err}");
        assert!(reopened.check_and_record("p", "r", "d3", 1700).unwrap());
    }

    #[test]
    fn concurrent_admit_with_clock_serialises_advancing_samples_without_false_regression() {
        use std::sync::atomic::{AtomicI64, Ordering};
        use std::sync::{Arc, Barrier};

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(WebhookReplayStore::open(dir.path().join("conc.db")).unwrap());
        let tick = Arc::new(AtomicI64::new(2000));
        let barrier = Arc::new(Barrier::new(8));

        let handles: Vec<_> = (0..8)
            .map(|i| {
                let s = Arc::clone(&store);
                let t = Arc::clone(&tick);
                let b = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    b.wait();
                    s.admit_with_clock(
                        "p",
                        "r",
                        || Some(t.fetch_add(1, Ordering::SeqCst)),
                        |now| Ok::<Option<String>, ()>(Some(format!("d-{i}-{now}"))),
                    )
                    .unwrap()
                    .unwrap()
                })
            })
            .collect();

        for h in handles {
            assert!(h.join().unwrap());
        }
    }

    #[test]
    fn open_fails_closed_when_parent_path_is_a_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("not_a_dir");
        std::fs::write(&file, b"x").unwrap();
        let err = WebhookReplayStore::open(file.join("replay.db"))
            .err()
            .unwrap();
        assert!(err.contains("failed to create replay dir"));
    }
}
