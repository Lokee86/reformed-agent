//! Durable local SQLite queue for the webhook listener and worker.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rusqlite::config::DbConfig;
use rusqlite::{params, Connection, ErrorCode, OptionalExtension, TransactionBehavior};

use crate::event::SyncEvent;

/// Where the listener puts accepted deliveries.
pub trait Publisher: Send + Sync {
    /// Queues the event; `Ok(false)` when its delivery id, or a body with the
    /// same SHA-256, was already queued.
    fn enqueue(&self, event: &SyncEvent, body_sha256: &str) -> Result<bool, String>;
}

/// A row a worker left `processing`, as recovery reads it.
pub struct Stranded {
    pub id: i64,
    pub attempts: i64,
    /// `updated_at`: when the attempt was claimed.
    pub claimed: String,
    /// The process group and leader start time [`SqliteQueue::record_sync`]
    /// recorded, if any.
    pub sync: Option<(u32, String)>,
    /// Without its payload, which recovery does not need.
    pub event: SyncEvent,
}

#[derive(Debug, PartialEq)]
pub struct QueueItem {
    pub id: i64,
    pub attempts: i64,
    pub event: SyncEvent,
}

/// The script's `SqliteQueue`: same file, schema and statuses, so either
/// implementation reads what the other wrote. Each call opens its own
/// connection and closes it on return.
pub struct SqliteQueue {
    path: PathBuf,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS queue_events (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  delivery_id TEXT NOT NULL UNIQUE,
  event_name TEXT NOT NULL,
  repository TEXT NOT NULL,
  ref TEXT NOT NULL,
  before_sha TEXT NOT NULL,
  after_sha TEXT NOT NULL,
  compare_url TEXT NOT NULL,
  pushed_at TEXT NOT NULL,
  payload_json TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'pending',
  attempts INTEGER NOT NULL DEFAULT 0,
  last_error TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_queue_events_status_created ON queue_events(status, id);
";

/// Added beside the script's schema, which the script leaves NULL (it reads
/// rows by column name, so it still shares the file): the SHA-256 of the
/// body each delivery came with, unique where known; and the process group
/// of the sync started for the row's current attempt with its leader's
/// start time, so recovery can tell whether that sync still runs.
const ADDED_COLUMNS: [(&str, &str); 3] = [
    ("body_sha256", "TEXT"),
    ("sync_pgid", "INTEGER"),
    ("sync_started", "TEXT"),
];
const BODY_HASH_INDEX: &str = "CREATE UNIQUE INDEX IF NOT EXISTS idx_queue_events_body_sha256 ON queue_events(body_sha256) WHERE body_sha256 IS NOT NULL";

impl SqliteQueue {
    pub fn open(path: &Path) -> Result<SqliteQueue, String> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
        }
        let queue = SqliteQueue {
            path: path.to_path_buf(),
        };
        retry_busy(|timeout| {
            let mut conn = queue.connect(timeout)?;
            conn.execute_batch("PRAGMA journal_mode=WAL;")?;
            // A read first: `IF NOT EXISTS` and the column check write nothing when the
            // schema is current, so an open waits for no writer. Otherwise the first
            // write takes the lock; an opener whose read another opener's change made
            // stale gets SQLITE_BUSY and is retried, so no column is added twice.
            let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
            tx.execute_batch(SCHEMA)?;
            for (name, kind) in ADDED_COLUMNS {
                let has = tx
                    .prepare("SELECT 1 FROM pragma_table_info('queue_events') WHERE name = ?1")
                    .and_then(|mut s| s.exists([name]))?;
                if !has {
                    tx.execute_batch(&format!(
                        "ALTER TABLE queue_events ADD COLUMN {name} {kind}"
                    ))?;
                }
            }
            tx.execute_batch(BODY_HASH_INDEX)?;
            tx.commit()
        })
        .map(|()| queue)
        .map_err(String::from)
    }

    fn connect(&self, timeout: Duration) -> rusqlite::Result<Connection> {
        let conn = Connection::open(&self.path)?;
        // Each call closes its own connection. Closing the last one would take an exclusive
        // lock, checkpoint the whole WAL with its own syncs and delete it, whilst other
        // workers wait; on slow storage that outlasts their busy budget. Commits still sync
        // the WAL, so durability is unchanged.
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
        // A connection that opens alone rebuilds the WAL index, so SQLite's own checkpoints
        // never let the WAL restart. Past the limit it is checkpointed and emptied here; with
        // no busy handler yet this only tries, and a busy database leaves it to a later call.
        let mut wal = self.path.clone().into_os_string();
        wal.push("-wal");
        if std::fs::metadata(&wal).is_ok_and(|m| m.len() > WAL_LIMIT) {
            conn.busy_timeout(Duration::ZERO)?;
            conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        }
        conn.busy_timeout(timeout)?;
        Ok(conn)
    }

    /// Oldest pending event, marked `processing` with one more attempt.
    pub fn claim_next(&self) -> Result<Option<QueueItem>, QueueError> {
        use std::ops::ControlFlow::{Break, Continue};

        let claim = |timeout| {
            let mut conn = self.connect(timeout)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let row = tx
                .query_row(
                    "SELECT id, attempts, delivery_id, event_name, repository, ref, before_sha,
                            after_sha, compare_url, pushed_at, payload_json
                     FROM queue_events WHERE status = 'pending' ORDER BY id ASC LIMIT 1",
                    [],
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, i64>(1)?,
                            [2, 3, 4, 5, 6, 7, 8, 9, 10].map(|i| r.get::<_, String>(i)),
                        ))
                    },
                )
                .optional()?;
            let Some((id, attempts, columns)) = row else {
                tx.commit()?;
                return Ok(Break(None));
            };
            let [delivery_id, event_name, repository, git_ref, before_sha, after_sha, compare_url, pushed_at, payload_json] =
                columns.map(|c| c.map_err(db_error));
            let event = || -> Result<SyncEvent, String> {
                Ok(SyncEvent {
                    delivery_id: delivery_id?,
                    event_name: event_name?,
                    repository: repository?,
                    git_ref: git_ref?,
                    before_sha: before_sha?,
                    after_sha: after_sha?,
                    compare_url: compare_url?,
                    pushed_at: pushed_at?,
                    payload: hermes_py::loads(&payload_json?)
                        .map_err(|e| format!("queued payload {id} is not JSON: {e}"))?,
                })
            };
            let attempts = attempts + 1;
            let now = hermes_py::utc_isoformat();
            let event = match event() {
                Ok(event) => event,
                Err(error) => {
                    // A row that cannot be read is dead at once, where the
                    // script left it `processing` and stopped; the claim moves
                    // on to the next row.
                    crate::log(
                        crate::Level::Error,
                        &format!("queued row {id} is dead: {error}"),
                    );
                    tx.execute(
                        "UPDATE queue_events SET status='dead', attempts=?1, last_error=?2, updated_at=?3 WHERE id=?4",
                        params![attempts, error, now, id],
                    )?;
                    tx.commit()?;
                    return Ok(Continue(()));
                }
            };
            tx.execute(
                "UPDATE queue_events SET status='processing', attempts=?1, updated_at=?2,
                   sync_pgid=NULL, sync_started=NULL WHERE id=?3",
                params![attempts, now, id],
            )?;
            tx.commit()?;
            Ok(Break(Some(QueueItem {
                id,
                attempts,
                event,
            })))
        };
        loop {
            if let Break(item) = retry_busy(claim)? {
                return Ok(item);
            }
        }
    }

    /// Each outcome write changes a row only while it is `processing`, and
    /// says whether it did, so a row never gets a second outcome. It also
    /// clears the recorded sync, so a later claim by the script (which does
    /// not clear it) never inherits this attempt's process group.
    pub fn mark_done(&self, id: i64, status: &str, note: Option<&str>) -> Result<bool, QueueError> {
        self.set_status(id, status, note)
    }

    /// Back to `pending` with `attempts` and `note` as its error: an
    /// attempt the worker's own stop cut short is not counted.
    pub fn release(&self, id: i64, attempts: i64, note: &str) -> Result<bool, String> {
        self.write(
            "UPDATE queue_events SET status='pending', attempts=?1, last_error=?2, updated_at=?3,
               sync_pgid=NULL, sync_started=NULL WHERE id=?4 AND status='processing'",
            params![attempts, note, hermes_py::utc_isoformat(), id],
        )
        .map_err(String::from)
    }

    /// Records the sync started for the row's current attempt: its process
    /// group and the group leader's start time.
    pub fn record_sync(&self, id: i64, pgid: u32, started: &str) -> Result<bool, QueueError> {
        self.write(
            "UPDATE queue_events SET sync_pgid=?1, sync_started=?2 WHERE id=?3 AND status='processing'",
            params![pgid, started, id],
        )
    }

    /// The rows left `processing`, oldest first.
    pub fn processing(&self) -> Result<Vec<Stranded>, String> {
        const SQL: &str =
            "SELECT id, attempts, updated_at, sync_pgid, sync_started, delivery_id, event_name,
                        repository, ref, before_sha, after_sha, compare_url, pushed_at
                 FROM queue_events WHERE status = 'processing' ORDER BY id ASC";
        retry_busy(|timeout| {
            let conn = self.connect(timeout)?;
            let mut rows = conn.prepare(SQL)?;
            let rows = rows.query_map([], |r| {
                let [delivery_id, event_name, repository, git_ref, before_sha, after_sha, compare_url, pushed_at] =
                    [5, 6, 7, 8, 9, 10, 11, 12].map(|i| r.get::<_, String>(i));
                let pgid: Option<u32> = r.get(3)?;
                let started: Option<String> = r.get(4)?;
                Ok(Stranded {
                    id: r.get(0)?,
                    attempts: r.get(1)?,
                    claimed: r.get(2)?,
                    sync: pgid.zip(started),
                    event: SyncEvent {
                        delivery_id: delivery_id?,
                        event_name: event_name?,
                        repository: repository?,
                        git_ref: git_ref?,
                        before_sha: before_sha?,
                        after_sha: after_sha?,
                        compare_url: compare_url?,
                        pushed_at: pushed_at?,
                        payload: hermes_py::Py::Null,
                    },
                })
            })?;
            rows.collect()
        })
        .map_err(String::from)
    }

    /// Back to `pending`, or `dead` once `attempts` reaches `max_attempts`.
    pub fn mark_retry_or_dead(
        &self,
        id: i64,
        attempts: i64,
        max_attempts: i64,
        error: &str,
    ) -> Result<bool, QueueError> {
        let status = if attempts >= max_attempts {
            "dead"
        } else {
            "pending"
        };
        self.set_status(id, status, Some(error))
    }

    fn set_status(&self, id: i64, status: &str, note: Option<&str>) -> Result<bool, QueueError> {
        self.write(
            "UPDATE queue_events SET status=?1, last_error=?2, updated_at=?3,
               sync_pgid=NULL, sync_started=NULL WHERE id=?4 AND status='processing'",
            params![status, note, hermes_py::utc_isoformat(), id],
        )
    }

    /// Runs one UPDATE; whether it changed a row.
    fn write(&self, sql: &str, values: impl rusqlite::Params + Copy) -> Result<bool, QueueError> {
        retry_busy(|timeout| {
            self.connect(timeout)?
                .execute(sql, values)
                .map(|changed| changed > 0)
        })
    }
}

impl Publisher for SqliteQueue {
    fn enqueue(&self, event: &SyncEvent, body_sha256: &str) -> Result<bool, String> {
        let now = hermes_py::utc_isoformat();
        let payload_json = hermes_py::dumps(&event.payload, None, false);
        retry_busy(|timeout| {
            let result = self.connect(timeout)?.execute(
                "INSERT INTO queue_events(
                   delivery_id, event_name, repository, ref, before_sha, after_sha,
                   compare_url, pushed_at, payload_json, status, attempts, created_at, updated_at,
                   body_sha256
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'pending', 0, ?10, ?10, ?11)",
                params![
                    event.delivery_id,
                    event.event_name,
                    event.repository,
                    event.git_ref,
                    event.before_sha,
                    event.after_sha,
                    event.compare_url,
                    event.pushed_at,
                    payload_json,
                    now,
                    body_sha256,
                ],
            );
            match result {
                Ok(_) => Ok(true),
                // A repeated GitHub delivery id or body is accepted without a
                // second row.
                Err(rusqlite::Error::SqliteFailure(e, _))
                    if e.code == ErrorCode::ConstraintViolation =>
                {
                    Ok(false)
                }
                Err(e) => Err(e),
            }
        })
        .map_err(String::from)
    }
}

const BUSY_BUDGET: Duration = Duration::from_secs(5);
/// The WAL size at which a call's connection checkpoints and empties it: just under SQLite's
/// default automatic checkpoint of 1,000 frames of 4 KiB pages, so this runs first.
const WAL_LIMIT: u64 = 1000 * 4096;

/// Why a queue call failed: `Busy` when the database stayed locked past the call's
/// busy budget, `Failed` for anything else.
#[derive(Debug)]
pub enum QueueError {
    Busy(String),
    Failed(String),
}

impl From<QueueError> for String {
    fn from(error: QueueError) -> String {
        match error {
            QueueError::Busy(error) | QueueError::Failed(error) => error,
        }
    }
}

fn retry_busy<T>(op: impl FnMut(Duration) -> rusqlite::Result<T>) -> Result<T, QueueError> {
    retry_busy_within(BUSY_BUDGET, op)
}

fn retry_busy_within<T>(
    budget: Duration,
    mut op: impl FnMut(Duration) -> rusqlite::Result<T>,
) -> Result<T, QueueError> {
    let deadline = Instant::now() + budget;
    let mut attempt = 0u64;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match op(remaining) {
            Ok(value) => return Ok(value),
            Err(rusqlite::Error::SqliteFailure(e, msg)) if e.code == ErrorCode::DatabaseBusy => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(QueueError::Busy(db_error(rusqlite::Error::SqliteFailure(
                        e, msg,
                    ))));
                }
                attempt += 1;
                std::thread::sleep(Duration::from_millis(10 * attempt).min(left));
            }
            Err(e) => return Err(QueueError::Failed(db_error(e))),
        }
    }
}

fn db_error(e: rusqlite::Error) -> String {
    format!("queue database error: {e}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_event(delivery_id: &str) -> SyncEvent {
        SyncEvent {
            delivery_id: delivery_id.to_string(),
            event_name: "push".to_string(),
            repository: "example/upstream".to_string(),
            git_ref: "refs/heads/main".to_string(),
            before_sha: "a".repeat(40),
            after_sha: "b".repeat(40),
            compare_url: "https://example.test/compare".to_string(),
            pushed_at: "2026-11-20T00:00:00Z".to_string(),
            payload: hermes_py::loads(r#"{"commits": [{"message": "test delivery"}]}"#).unwrap(),
        }
    }

    /// Each outcome write changes a row only while it is `processing`, so a
    /// row ended once keeps that outcome; a claim clears the sync that an
    /// earlier attempt recorded.
    #[test]
    fn outcome_writes_change_only_a_processing_row() {
        let scratch = tempfile::tempdir().unwrap();
        let queue = SqliteQueue::open(&scratch.path().join("q.db")).unwrap();
        queue.enqueue(&push_event("d"), "h").unwrap();
        let item = queue.claim_next().unwrap().unwrap();
        assert!(queue.record_sync(item.id, 42, "start").unwrap());
        let stranded = queue.processing().unwrap();
        assert_eq!(stranded.len(), 1);
        assert_eq!(stranded[0].sync, Some((42, "start".to_string())));
        assert_eq!(stranded[0].event.delivery_id, "d");
        assert!(queue.release(item.id, 1, "again").unwrap());
        assert!(!queue.release(item.id, 1, "again").unwrap());
        assert!(!queue.mark_done(item.id, "done", None).unwrap());
        assert!(!queue.record_sync(item.id, 43, "later").unwrap());
        let item = queue.claim_next().unwrap().unwrap();
        assert_eq!(queue.processing().unwrap()[0].sync, None);
        assert!(queue.mark_retry_or_dead(item.id, 2, 2, "x").unwrap());
        assert!(!queue.mark_done(item.id, "done", None).unwrap());
        assert!(queue.processing().unwrap().is_empty());
    }

    /// A row this worker released or settled, then claimed by the script
    /// (which leaves the sync columns as they are), has no sync recorded.
    #[test]
    fn a_script_claim_after_an_outcome_inherits_no_sync() {
        let scratch = tempfile::tempdir().unwrap();
        let queue = SqliteQueue::open(&scratch.path().join("q.db")).unwrap();
        queue.enqueue(&push_event("d"), "h").unwrap();
        let script_claim = || {
            queue
                .write("UPDATE queue_events SET status='processing'", [])
                .unwrap()
        };
        let settle: [&dyn Fn(i64) -> bool; 2] =
            [&|id| queue.release(id, 1, "again").unwrap(), &|id| {
                queue.mark_retry_or_dead(id, 1, 2, "x").unwrap()
            }];
        for settle in settle {
            let item = queue.claim_next().unwrap().unwrap();
            assert!(queue.record_sync(item.id, 42, "start").unwrap());
            assert!(settle(item.id));
            assert!(script_claim());
            assert_eq!(queue.processing().unwrap()[0].sync, None);
            assert!(queue.release(item.id, 0, "reset").unwrap());
        }
    }

    // tests/test_upstream_webhook_queues.py::test_sqlite_persists_delivery_and_stops_after_retry_limit
    #[test]
    fn sqlite_persists_delivery_and_stops_after_retry_limit() {
        let scratch = tempfile::tempdir().unwrap();
        let db = scratch.path().join("queue.sqlite");
        let (first, second) = (push_event("first"), push_event("second"));
        let listener = SqliteQueue::open(&db).unwrap();
        assert!(listener.enqueue(&first, "h1").unwrap());
        assert!(!listener.enqueue(&first, "h1").unwrap());
        assert!(listener.enqueue(&second, "h2").unwrap());

        let worker = SqliteQueue::open(&db).unwrap();
        let item = worker.claim_next().unwrap().unwrap();
        assert_eq!((&item.event, item.attempts), (&first, 1));
        worker
            .mark_retry_or_dead(item.id, item.attempts, 2, "first failure")
            .unwrap();
        let retry = SqliteQueue::open(&db)
            .unwrap()
            .claim_next()
            .unwrap()
            .unwrap();
        assert_eq!(
            (retry.id, &retry.event, retry.attempts),
            (item.id, &first, 2)
        );
        worker
            .mark_retry_or_dead(retry.id, retry.attempts, 2, "final failure")
            .unwrap();

        let next = worker.claim_next().unwrap().unwrap();
        assert_eq!((&next.event, next.attempts), (&second, 1));
        assert!(SqliteQueue::open(&db)
            .unwrap()
            .claim_next()
            .unwrap()
            .is_none());
        worker.mark_done(next.id, "done", None).unwrap();

        let reopened = SqliteQueue::open(&db).unwrap();
        assert!(reopened.claim_next().unwrap().is_none());
        assert!(!reopened.enqueue(&second, "h2").unwrap());
        let statuses: Vec<(String, Option<String>)> = Connection::open(&db)
            .unwrap()
            .prepare("SELECT status, last_error FROM queue_events ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            statuses,
            [
                ("dead".to_string(), Some("final failure".to_string())),
                ("done".to_string(), None)
            ]
        );
    }

    // tests/test_upstream_webhook_queues.py::test_sqlite_releases_connections_after_commit_and_duplicate_rollback:
    // no connection outlives a call, so the file can be removed straight
    // after. Only Windows refuses to delete a file a connection still holds,
    // so only there can this fail; elsewhere it holds by construction
    // (`SqliteQueue` keeps a path, not a connection).
    #[test]
    fn sqlite_releases_connections_after_commit_and_duplicate() {
        let scratch = tempfile::tempdir().unwrap();
        let db = scratch.path().join("queue.sqlite");
        let queue = SqliteQueue::open(&db).unwrap();
        let event = push_event("closed");
        assert!(queue.enqueue(&event, "h").unwrap());
        assert!(!queue.enqueue(&event, "h").unwrap());
        std::fs::remove_file(&db).unwrap();
    }

    /// Closing a call's connection leaves the WAL in place, and a later connection reads
    /// the rows it holds.
    #[test]
    fn closing_the_last_connection_leaves_the_wal_for_later() {
        let scratch = tempfile::tempdir().unwrap();
        let db = scratch.path().join("queue.sqlite");
        let queue = SqliteQueue::open(&db).unwrap();
        assert!(queue.enqueue(&push_event("d-1"), "d-1").unwrap());
        let wal = scratch.path().join("queue.sqlite-wal");
        assert!(std::fs::metadata(&wal).unwrap().len() > 0);
        let reopened = SqliteQueue::open(&db).unwrap();
        assert_eq!(reopened.claim_next().unwrap().unwrap().id, 1);
    }

    /// Calls that each open alone still keep the WAL near its limit, and lose no row.
    #[test]
    fn the_wal_stays_bounded_when_every_call_opens_alone() {
        let scratch = tempfile::tempdir().unwrap();
        let db = scratch.path().join("queue.sqlite");
        let queue = SqliteQueue::open(&db).unwrap();
        let wal = scratch.path().join("queue.sqlite-wal");
        let mut peak = 0;
        for n in 0..100 {
            let event = SyncEvent {
                compare_url: "x".repeat(64_000),
                ..push_event(&format!("d-{n}"))
            };
            assert!(queue.enqueue(&event, &n.to_string()).unwrap());
            peak = peak.max(std::fs::metadata(&wal).map_or(0, |m| m.len()));
        }
        assert!(peak > WAL_LIMIT, "the test never reached the limit: {peak}");
        assert!(peak < WAL_LIMIT + (1 << 20), "{peak}");
        let mut claimed = 0;
        while queue.claim_next().unwrap().is_some() {
            claimed += 1;
        }
        assert_eq!(claimed, 100);
    }

    /// A call checkpoints and empties the WAL only once it is over the limit.
    #[test]
    fn a_call_empties_the_wal_only_past_the_limit() {
        for (size, emptied) in [(WAL_LIMIT, false), (WAL_LIMIT + 1, true)] {
            let scratch = tempfile::tempdir().unwrap();
            let db = scratch.path().join("queue.sqlite");
            let queue = SqliteQueue::open(&db).unwrap();
            Connection::open(&db)
                .unwrap()
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
                .unwrap();
            // A WAL of zeros has no valid header, so SQLite reads it as empty.
            let wal = scratch.path().join("queue.sqlite-wal");
            std::fs::write(&wal, vec![0; usize::try_from(size).unwrap()]).unwrap();
            assert!(queue.enqueue(&push_event("d-1"), "d-1").unwrap());
            let len = std::fs::metadata(&wal).unwrap().len();
            assert_eq!(len < WAL_LIMIT, emptied, "{size}: {len}");
        }
    }

    #[test]
    fn payload_is_stored_as_python_json_dumps_wrote_it() {
        let scratch = tempfile::tempdir().unwrap();
        let db = scratch.path().join("q.db");
        let queue = SqliteQueue::open(&db).unwrap();
        let mut event = push_event("unicode");
        event.payload = hermes_py::loads(r#"{"b":1,"a":"é"}"#).unwrap();
        queue.enqueue(&event, "h").unwrap();
        let stored: String = Connection::open(&db)
            .unwrap()
            .query_row("SELECT payload_json FROM queue_events", [], |r| r.get(0))
            .unwrap();
        let backslash = char::from(92u8);
        assert_eq!(stored, format!(r#"{{"b": 1, "a": "{backslash}u00e9"}}"#));
    }

    /// The script's own table and index statements, read from its source, so a change to its
    /// schema reaches this test.
    fn script_schema() -> String {
        let source = include_str!("../../../scripts/upstream_webhook_sync.py");
        let from = |start: &str, end: &str| {
            let tail = &source[source.find(start).expect(start)..];
            tail[..tail.find(end).unwrap()].to_string()
        };
        let table = from("CREATE TABLE IF NOT EXISTS queue_events", "\"\"\"");
        let index = from(
            "CREATE INDEX IF NOT EXISTS idx_queue_events_status_created",
            "\"",
        );
        format!("{table};\n{index};")
    }

    #[test]
    fn a_file_the_script_made_gains_the_body_column_and_keeps_its_rows() {
        let scratch = tempfile::tempdir().unwrap();
        let db = scratch.path().join("script.db");
        let script = Connection::open(&db).unwrap();
        script.execute_batch(&script_schema()).unwrap();
        // The script's INSERT, which names no body column.
        let insert = "INSERT INTO queue_events(delivery_id, event_name, repository, ref,
              before_sha, after_sha, compare_url, pushed_at, payload_json, status, attempts,
              created_at, updated_at)
            VALUES (?1, 'push', 'r', 'refs/heads/main', 'a', 'b', 'c', 'p', '{}', 'pending', 0, 't', 't')";
        script.execute(insert, ["by-script"]).unwrap();
        drop(script);
        let queue = SqliteQueue::open(&db).unwrap();
        SqliteQueue::open(&db).unwrap(); // a second open adds nothing twice
        assert!(queue.enqueue(&push_event("one"), "same-body").unwrap());
        assert!(!queue.enqueue(&push_event("two"), "same-body").unwrap());
        assert!(queue.enqueue(&push_event("three"), "other-body").unwrap());
        // The script keeps writing rows with no body hash after the change.
        let script = Connection::open(&db).unwrap();
        script.execute(insert, ["by-script-2"]).unwrap();
        let ids: Vec<String> = script
            .prepare("SELECT delivery_id FROM queue_events ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(ids, ["by-script", "one", "three", "by-script-2"]);
        assert_eq!(
            queue.claim_next().unwrap().unwrap().event.delivery_id,
            "by-script"
        );
    }

    /// Opening a file whose schema is current takes no write lock, so it does
    /// not wait out a writer; openers racing on a file the script made each
    /// add nothing twice.
    #[test]
    fn open_writes_only_a_missing_schema() {
        let scratch = tempfile::tempdir().unwrap();
        let db = scratch.path().join("q.db");
        SqliteQueue::open(&db).unwrap();
        let writer = Connection::open(&db).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        SqliteQueue::open(&db).unwrap();
        writer.execute_batch("COMMIT").unwrap();
        let script = scratch.path().join("script.db");
        Connection::open(&script)
            .unwrap()
            .execute_batch(&script_schema())
            .unwrap();
        std::thread::scope(|scope| {
            let openers: Vec<_> = (0..4)
                .map(|_| scope.spawn(|| SqliteQueue::open(&script).map(drop)))
                .collect();
            for opener in openers {
                opener.join().unwrap().unwrap();
            }
        });
    }

    /// A run of unreadable rows must not exhaust the stack before the next valid row.
    #[test]
    fn a_row_that_cannot_be_read_is_dead_and_the_claim_moves_on() {
        let scratch = tempfile::tempdir().unwrap();
        let db = scratch.path().join("queue.sqlite");
        let queue = SqliteQueue::open(&db).unwrap();
        let conn = Connection::open(&db).unwrap();
        let bad_rows = 512;
        for n in 0..bad_rows {
            let id = n.to_string();
            assert!(queue.enqueue(&push_event(&id), &id).unwrap());
        }
        conn.execute("UPDATE queue_events SET payload_json='not json'", [])
            .unwrap();
        assert!(queue.enqueue(&push_event("good"), "good").unwrap());
        let item = queue.claim_next().unwrap().unwrap();
        assert_eq!(item.event.delivery_id, "good");
        let dead: i64 = conn
            .query_row(
                "SELECT count(*) FROM queue_events WHERE status='dead' AND attempts=1
                 AND instr(last_error, 'queued payload ' || id || ' is not JSON') = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(dead, bad_rows);
        assert!(queue.claim_next().unwrap().is_none());
    }

    /// Workers sharing one queue file never claim the same row: each claim
    /// reads and marks its row in one write transaction.
    #[test]
    fn two_workers_never_claim_one_row() {
        let scratch = tempfile::tempdir().unwrap();
        let db = scratch.path().join("queue.sqlite");
        let queue = SqliteQueue::open(&db).unwrap();
        for n in 0..40 {
            assert!(queue
                .enqueue(&push_event(&format!("d-{n}")), &n.to_string())
                .unwrap());
        }
        let queues: Vec<_> = (0..4).map(|_| SqliteQueue::open(&db).unwrap()).collect();
        let workers: Vec<_> = queues
            .into_iter()
            .map(|queue| {
                std::thread::spawn(move || {
                    std::iter::repeat_with(|| queue.claim_next())
                        // As `run_worker` does, a claim locked past its budget is tried again.
                        .filter(|claim| !matches!(claim, Err(QueueError::Busy(_))))
                        .map_while(|claim| claim.unwrap())
                        .map(|item| item.id)
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let mut ids: Vec<i64> = workers
            .into_iter()
            .flat_map(|w| w.join().unwrap())
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, (1..=40).collect::<Vec<i64>>());
    }

    /// A released row is `pending` again with the attempts and note given.
    #[test]
    fn a_released_row_is_pending_with_its_attempts_restored() {
        let scratch = tempfile::tempdir().unwrap();
        let queue = SqliteQueue::open(&scratch.path().join("q.sqlite")).unwrap();
        assert!(queue.enqueue(&push_event("d-1"), "d-1").unwrap());
        let item = queue.claim_next().unwrap().unwrap();
        queue
            .release(item.id, item.attempts - 1, "stopped")
            .unwrap();
        let again = queue.claim_next().unwrap().unwrap();
        assert_eq!((again.id, again.attempts), (item.id, 1));
    }

    #[test]
    fn open_and_enqueue_report_filesystem_and_database_errors() {
        let scratch = tempfile::tempdir().unwrap();
        let blocker = scratch.path().join("not-a-dir");
        std::fs::write(&blocker, b"x").unwrap();
        let err = SqliteQueue::open(&blocker.join("q.db")).err().unwrap();
        assert!(err.starts_with("could not create "));

        let mem = SqliteQueue::open(Path::new(":memory:")).unwrap();
        let err = mem.enqueue(&push_event("d"), "h").unwrap_err();
        assert!(err.starts_with("queue database error:"));
    }

    #[test]
    fn retry_busy_retries_database_busy_within_budget_and_surfaces_errors() {
        let mut tries = 0;
        let busy = || {
            rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                None,
            )
        };
        let value = retry_busy(|timeout| {
            assert!(!timeout.is_zero());
            tries += 1;
            if tries < 2 {
                Err(busy())
            } else {
                Ok(7)
            }
        })
        .unwrap();
        assert_eq!((value, tries), (7, 2));

        let err = retry_busy::<()>(|_| Err(rusqlite::Error::QueryReturnedNoRows)).unwrap_err();
        assert!(matches!(&err, QueueError::Failed(e) if e.starts_with("queue database error:")));

        let mut exhausted_tries = 0;
        let err = retry_busy_within::<()>(Duration::from_millis(25), |_| {
            exhausted_tries += 1;
            Err(busy())
        })
        .unwrap_err();
        assert!(exhausted_tries >= 1);
        assert!(matches!(&err, QueueError::Busy(e) if e.starts_with("queue database error:")));
    }
}
