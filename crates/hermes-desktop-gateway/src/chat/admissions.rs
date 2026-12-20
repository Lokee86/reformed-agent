//! Prompts recorded before they are accepted. Each prompt's admission is a row in
//! `desktop_admissions.db` in the Hermes home, written before the client is told the prompt was
//! taken, moved to `started` before its turn calls the model and settled before its last event.
//! It is apart from the sessions database, so a long hold on that one (an index rebuild, another
//! process's transaction) neither refuses nor delays a prompt. A gateway that
//! starts again finds what the last one left (see `Chat::claim_admissions`): `queued` prompts
//! run again in order, on the model their session chose, and a `started` one becomes `unknown`,
//! never run twice.
//!
//! One gateway a home records: it holds `desktop_admissions.lock` for its life. Both files are
//! the owner's alone. A settled row keeps no prompt text, only a SHA-256 of it to refuse a
//! resend of its submission with other text, and is kept as a receipt for [`KEEP_SECONDS`], at
//! most [`KEEP_RECEIPTS`] of them. Removed and replaced text is overwritten in the file
//! (`secure_delete`), and the rollback journal, which holds a transaction's old pages, is deleted
//! as each commit ends.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use sha2::{Digest, Sha256};

use super::defaults::{DefaultsStoreError, FieldPatch, SessionDefaults, TurnModelConfig};
use super::session::Queued;
use crate::attach::StagedImage;

/// The store's file in the Hermes home.
const FILE: &str = "desktop_admissions.db";

/// Whether `name`, a file of the Hermes home, is the store's, its journal or its lock: a
/// restored backup does not bring them back, or a restore would run the prompts again.
pub fn is_store_file(name: &str) -> bool {
    [
        FILE,
        "desktop_admissions.db-journal",
        "desktop_admissions.lock",
    ]
    .contains(&name)
}

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS desktop_admissions (
        admission_id TEXT PRIMARY KEY, session_id TEXT NOT NULL, input_id TEXT,
        canonical INTEGER NOT NULL, sequence INTEGER NOT NULL, text TEXT NOT NULL,
        images TEXT NOT NULL, status TEXT NOT NULL, generation INTEGER,
        updated_at INTEGER NOT NULL, digest TEXT NOT NULL, model TEXT, error TEXT,
        reasoning_effort TEXT, settings_revision INTEGER NOT NULL DEFAULT 0);
    CREATE UNIQUE INDEX IF NOT EXISTS desktop_admissions_input
        ON desktop_admissions (session_id, input_id);
    CREATE TABLE IF NOT EXISTS desktop_session_policy (
        session_id TEXT PRIMARY KEY,
        allow_workspace_instructions INTEGER NOT NULL);
    CREATE TABLE IF NOT EXISTS desktop_session_defaults (
        session_id TEXT PRIMARY KEY,
        model TEXT,
        reasoning_effort TEXT,
        settings_revision INTEGER NOT NULL DEFAULT 0,
        updated_at INTEGER NOT NULL
    );";

const COLUMNS: &str = "SELECT admission_id, session_id, input_id, canonical, sequence, text, \
                       images, status, generation, digest, model, error, \
                       COALESCE((SELECT MAX(generation) FROM desktop_admissions AS turns \
                                 WHERE turns.session_id = desktop_admissions.session_id), 0), \
                       reasoning_effort, settings_revision \
                       FROM desktop_admissions";

/// How long a settled admission is kept as a receipt, and how many are kept at most. A prompt
/// left waiting longer is not run after a restart.
pub(super) const KEEP_SECONDS: i64 = 7 * 24 * 60 * 60;
pub(super) const KEEP_RECEIPTS: i64 = 1024;

/// A completed model call whose transcript did not commit. Never store the
/// storage error or the reply itself in the admission journal.
pub(super) const UNSAVED_REPLY: &str = "reply_not_saved";

/// Drops settled rows past [`KEEP_SECONDS`] (`?1`) at time `?3`, or beyond [`KEEP_RECEIPTS`]
/// (`?2`).
const PRUNE: &str = "DELETE FROM desktop_admissions
    WHERE status IN ('completed', 'failed', 'unknown')
    AND (updated_at < ?3 - ?1
        OR admission_id NOT IN (SELECT admission_id FROM desktop_admissions
            WHERE status IN ('completed', 'failed', 'unknown')
            ORDER BY updated_at DESC, rowid DESC LIMIT ?2))";

/// Moves admission `?1`, `queued` or `started`, to status `?2` at time `?4`, with generation
/// `?3` when given. A settled one (`?5`) keeps no text, images or model, and its reason `?6`.
const SET: &str = "UPDATE desktop_admissions SET status = ?2,
        generation = COALESCE(?3, generation), updated_at = ?4,
        text = CASE WHEN ?5 THEN '' ELSE text END,
        images = CASE WHEN ?5 THEN '[]' ELSE images END,
        model = CASE WHEN ?5 THEN NULL ELSE model END,
        reasoning_effort = CASE WHEN ?5 THEN NULL ELSE reasoning_effort END,
        error = ?6
    WHERE admission_id = ?1 AND status IN ('queued', 'started')";

/// A turn left `started` at time `?1` is `unknown`: it may have reached the model.
const UNKNOWN: &str = "UPDATE desktop_admissions SET status = 'unknown', updated_at = ?1
    WHERE status = 'started'";

/// The prompts left waiting at time `?1` for longer than `?2` seconds.
const STALE: &str = "SELECT admission_id FROM desktop_admissions
    WHERE status = 'queued' AND updated_at < ?1 - ?2";

/// How long a write waits for another connection's lock before the prompt is refused.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a gateway waits for the lock of one that is stopping as it starts.
const LOCK_WAIT: Duration = Duration::from_secs(2);

/// The image types a staged image can have (`attach::image_kind`).
const IMAGE_TYPES: [&str; 5] = [
    "image/png",
    "image/jpeg",
    "image/gif",
    "image/webp",
    "image/bmp",
];

/// The admissions of the home this gateway owns.
pub(super) struct Admissions {
    db: PathBuf,
    /// Held, so no other gateway records or recovers this home's prompts meanwhile.
    _lock: File,
    /// Seconds since the Unix epoch, for `updated_at` and the receipt window.
    pub(super) now: fn() -> i64,
}

/// An admission as recorded.
pub(super) struct Row {
    pub(super) admission_id: String,
    pub(super) session_id: String,
    pub(super) input_id: Option<String>,
    pub(super) canonical: bool,
    pub(super) sequence: u64,
    /// Empty once settled.
    pub(super) text: String,
    /// `None` when the recorded images cannot be read back.
    pub(super) images: Option<Vec<StagedImage>>,
    /// `queued`, `started`, `completed`, `failed` or `unknown`.
    pub(super) status: String,
    pub(super) generation: Option<u64>,
    /// The SHA-256 of the text, in hex.
    pub(super) digest: String,
    /// The model its session chose when it was admitted or since (none: the gateway's).
    pub(super) model: Option<String>,
    /// The reasoning effort captured at prompt admission, if any.
    pub(super) reasoning_effort: Option<String>,
    /// The session settings revision captured at prompt admission.
    pub(super) settings_revision: u64,
    /// A reason for a failed admission or a completed but unsaved reply.
    pub(super) error: Option<String>,
    /// The highest generation recorded for its session in any state, settled ones included.
    pub(super) highest: u64,
}

/// The SHA-256 of `text`, in hex, as a row keeps it.
pub(super) fn digest(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64)
}

/// Creates `path` empty and owner-only (mode 0600 on Unix, `owner_only` on Windows) when
/// nothing has the name; leaves an entry that does as it is.
fn create_owner_only(path: &Path) -> std::io::Result<()> {
    if std::fs::symlink_metadata(path).is_ok() {
        return Ok(());
    }
    #[cfg(windows)]
    let created = crate::attach::owner_only::create_new(path);
    #[cfg(not(windows))]
    let created = {
        let mut options = File::options();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options.open(path)
    };
    created.map(drop)
}

/// The store at `db`, each commit synced, its journal's removal included, and removed content
/// overwritten.
fn open(db: &Path, flags: OpenFlags) -> rusqlite::Result<Connection> {
    let db = Connection::open_with_flags(db, flags)?;
    db.busy_timeout(BUSY_TIMEOUT)?;
    db.pragma_update(None, "synchronous", "EXTRA")?;
    db.pragma_update(None, "secure_delete", "ON")?;
    Ok(db)
}

/// Removes session `session_id`'s admissions from the store in `home`, when it has one
/// (`hermes sessions delete`).
pub fn forget(home: &Path, session_id: &str) -> Result<(), String> {
    let db = home.join(FILE);
    if !db.exists() {
        return Ok(());
    }
    open(&db, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .and_then(|db| {
            let _ = db.execute(
                "DELETE FROM desktop_session_policy WHERE session_id = ?1",
                [session_id],
            );
            db.execute(
                "DELETE FROM desktop_admissions WHERE session_id = ?1",
                [session_id],
            )?;
            if let Err(err) = db.execute(
                "DELETE FROM desktop_session_defaults WHERE session_id = ?1",
                [session_id],
            ) {
                if !err.to_string().starts_with("no such table") {
                    return Err(err);
                }
            }
            Ok(())
        })
        .or_else(|e| match e.to_string() {
            // A file whose gateway stopped before its first statement holds nothing.
            text if text.starts_with("no such table") => Ok(()),
            text => Err(format!(
                "the session's desktop prompts were not removed: {text}"
            )),
        })
}

impl Admissions {
    /// Takes `<home>/desktop_admissions.lock`, waiting up to [`LOCK_WAIT`] for a gateway that
    /// is stopping; refused whilst another gateway holds it.
    pub(super) fn claim(home: &Path) -> Result<Self, String> {
        let path = home.join("desktop_admissions.lock");
        let db = home.join(FILE);
        for file in [&path, &db] {
            create_owner_only(file)
                .map_err(|e| format!("cannot create {}: {e}", file.display()))?;
        }
        let lock = File::options()
            .write(true)
            .open(&path)
            .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
        let deadline = Instant::now() + LOCK_WAIT;
        while let Err(error) = lock.try_lock() {
            if Instant::now() >= deadline {
                return Err(format!("cannot lock {}: {error}", path.display()));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(Self {
            db,
            _lock: lock,
            now: unix_now,
        })
    }

    pub(super) fn with<T>(
        &self,
        work: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> Result<T, String> {
        open(&self.db, OpenFlags::default())
            .and_then(|db| {
                db.execute_batch(SCHEMA)?;
                // Upgrade pre-M1 databases idempotently; ignore only duplicate-column errors.
                for ddl in [
                    "ALTER TABLE desktop_admissions ADD COLUMN reasoning_effort TEXT",
                    "ALTER TABLE desktop_admissions ADD COLUMN settings_revision INTEGER NOT NULL DEFAULT 0",
                ] {
                    if let Err(err) = db.execute(ddl, []) {
                        if !err.to_string().contains("duplicate column name") {
                            return Err(err);
                        }
                    }
                }
                Ok(db)
            })
            .and_then(|db| work(&db))
            .map_err(|e| e.to_string())
    }

    /// Persists the creator's workspace-instruction capability for `session_id` so restarts never
    /// escalate a restricted session.
    pub(super) fn set_workspace_policy(&self, session_id: &str, allow: bool) {
        let _ = self.with(|db| {
            db.execute(
                "INSERT OR REPLACE INTO desktop_session_policy (session_id, allow_workspace_instructions)
                 VALUES (?1, ?2)",
                params![session_id, i64::from(allow)],
            )
        });
    }

    /// Reads the persisted workspace-instruction capability for `session_id`, failing closed
    /// (`false`) for unknown or unreadable sessions.
    pub(super) fn workspace_policy(&self, session_id: &str) -> bool {
        self.with(|db| {
            db.query_row(
                "SELECT allow_workspace_instructions FROM desktop_session_policy WHERE session_id = ?1",
                [session_id],
                |row| row.get::<_, i64>(0),
            )
            .optional()
        })
        .ok()
        .flatten()
        .is_some_and(|v| v != 0)
    }

    /// Loads durable defaults for `session_id`, if any have been persisted.
    pub(super) fn load_session_defaults(
        &self,
        session_id: &str,
    ) -> Result<Option<SessionDefaults>, String> {
        self.with(|db| {
            db.query_row(
                "SELECT model, reasoning_effort, settings_revision
                 FROM desktop_session_defaults WHERE session_id = ?1",
                [session_id],
                |r| {
                    Ok(SessionDefaults {
                        model: r.get(0)?,
                        reasoning_effort: r.get(1)?,
                        settings_revision: r.get::<_, i64>(2)? as u64,
                    })
                },
            )
            .optional()
        })
    }

    /// Atomically updates `desktop_session_defaults` for `session_id` in one `BEGIN IMMEDIATE`
    /// transaction, checking `expected_revision` when supplied and incrementing
    /// `settings_revision`.
    pub(super) fn update_session_defaults(
        &self,
        session_id: &str,
        expected_revision: Option<u64>,
        model_patch: &FieldPatch,
        effort_patch: &FieldPatch,
    ) -> Result<SessionDefaults, DefaultsStoreError> {
        let now = (self.now)();
        let mut db = open(&self.db, OpenFlags::default())
            .and_then(|db| {
                db.execute_batch(SCHEMA)?;
                Ok(db)
            })
            .map_err(|e| DefaultsStoreError::Storage(e.to_string()))?;
        let tx = db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| DefaultsStoreError::Storage(e.to_string()))?;
        let current = tx
            .query_row(
                "SELECT model, reasoning_effort, settings_revision
                 FROM desktop_session_defaults WHERE session_id = ?1",
                [session_id],
                |r| {
                    Ok(SessionDefaults {
                        model: r.get(0)?,
                        reasoning_effort: r.get(1)?,
                        settings_revision: r.get::<_, i64>(2)? as u64,
                    })
                },
            )
            .optional()
            .map_err(|e| DefaultsStoreError::Storage(e.to_string()))?
            .unwrap_or_default();
        if let Some(expected) = expected_revision {
            if current.settings_revision != expected {
                return Err(DefaultsStoreError::RevisionConflict {
                    current_revision: current.settings_revision,
                });
            }
        }
        let next = SessionDefaults {
            model: model_patch.apply(current.model.as_deref()),
            reasoning_effort: effort_patch.apply(current.reasoning_effort.as_deref()),
            settings_revision: current.settings_revision.saturating_add(1),
        };
        tx.execute(
            "INSERT INTO desktop_session_defaults
                (session_id, model, reasoning_effort, settings_revision, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(session_id) DO UPDATE SET
                model = excluded.model,
                reasoning_effort = excluded.reasoning_effort,
                settings_revision = excluded.settings_revision,
                updated_at = excluded.updated_at",
            params![
                session_id,
                next.model,
                next.reasoning_effort,
                next.settings_revision as i64,
                now,
            ],
        )
        .map_err(|e| DefaultsStoreError::Storage(e.to_string()))?;
        tx.commit()
            .map_err(|e| DefaultsStoreError::Storage(e.to_string()))?;
        Ok(next)
    }

    /// Records `prompt`, admitted to session `session_id` as its `sequence`th to run with its
    /// captured `turn_config`: `started` as turn `generation` when given, else `queued`.
    pub(super) fn insert(
        &self,
        session_id: &str,
        prompt: &Queued,
        sequence: u64,
        generation: Option<u64>,
        turn_config: &TurnModelConfig,
    ) -> Result<(), String> {
        let admission = prompt.admission.as_deref();
        let images: Vec<_> = prompt
            .images
            .iter()
            .map(|image| (&image.path, image.mime, image.bytes))
            .collect();
        let images = serde_json::to_string(&images).map_err(|e| e.to_string())?;
        let status = if generation.is_some() {
            "started"
        } else {
            "queued"
        };
        self.with(|db| {
            db.execute(
                "INSERT INTO desktop_admissions (admission_id, session_id, input_id, canonical,
                    sequence, text, images, status, generation, updated_at, digest, model,
                    reasoning_effort, settings_revision)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                params![
                    prompt.receipt,
                    session_id,
                    admission.and_then(|a| a.input_id.as_deref()),
                    admission.is_some(),
                    sequence as i64,
                    prompt.text,
                    images,
                    status,
                    generation.map(|g| g as i64),
                    (self.now)(),
                    digest(&prompt.text),
                    turn_config.model.as_deref(),
                    turn_config.reasoning_effort.as_deref(),
                    turn_config.settings_revision as i64,
                ],
            )
        })
        .map(drop)
    }

    /// Moves a `queued` or `started` admission to `status`, with its turn's `generation` when
    /// given. A settled one (`completed` or `failed`) keeps no text, images or model. Fails
    /// when no such admission is recorded, as when its session was deleted.
    pub(super) fn set(
        &self,
        receipt: &str,
        status: &str,
        generation: Option<u64>,
        reason: Option<&str>,
    ) -> Result<(), String> {
        let settled = status != "started";
        let changed = self.with(|db| {
            db.execute(
                SET,
                params![
                    receipt,
                    status,
                    generation.map(|g| g as i64),
                    (self.now)(),
                    settled,
                    reason
                ],
            )
        })?;
        match changed {
            1 => Ok(()),
            _ => Err("its admission is no longer recorded".into()),
        }
    }

    /// Session `session_id`'s waiting prompts run on `model` (none: the gateway's) and clear
    /// any prior reasoning-effort override so queued turns never pair a new model with an
    /// incompatible effort level.
    pub(super) fn choose(
        &self,
        session_id: &str,
        model: Option<&str>,
    ) -> Result<Option<u64>, String> {
        self.with(|db| {
            let tx = db.unchecked_transaction()?;
            tx.execute(
                "UPDATE desktop_session_defaults
                 SET model = ?2, reasoning_effort = NULL, settings_revision = settings_revision + 1
                 WHERE session_id = ?1",
                params![session_id, model],
            )?;
            let new_rev: Option<u64> = tx
                .query_row(
                    "SELECT settings_revision FROM desktop_session_defaults WHERE session_id = ?1",
                    params![session_id],
                    |r| r.get::<_, i64>(0),
                )
                .optional()?
                .map(|v| v.max(0) as u64);
            if let Some(rev) = new_rev {
                tx.execute(
                    "UPDATE desktop_admissions
                     SET model = ?2, reasoning_effort = NULL, settings_revision = ?3
                     WHERE session_id = ?1 AND status = 'queued'",
                    params![session_id, model, rev as i64],
                )?;
            } else {
                tx.execute(
                    "UPDATE desktop_admissions SET model = ?2, reasoning_effort = NULL
                     WHERE session_id = ?1 AND status = 'queued'",
                    params![session_id, model],
                )?;
            }
            tx.commit()?;
            Ok(new_rev)
        })
    }

    /// Drops settled admissions past the receipt window or beyond the newest
    /// [`KEEP_RECEIPTS`].
    pub(super) fn prune(&self) -> Result<(), String> {
        self.with(|db| db.execute(PRUNE, params![KEEP_SECONDS, KEEP_RECEIPTS, (self.now)()]))
            .map(drop)
    }

    /// The admission session `session_id` recorded for submission `input_id`.
    pub(super) fn find(&self, session_id: &str, input_id: &str) -> Result<Option<Row>, String> {
        self.with(|db| {
            db.query_row(
                &format!("{COLUMNS} WHERE session_id = ?1 AND input_id = ?2"),
                params![session_id, input_id],
                row,
            )
            .optional()
        })
    }

    /// What a gateway that stopped left: each `started` admission becomes `unknown`; a
    /// `queued` one left past the receipt window, or whose images cannot be read back, is
    /// settled as failed with its reason, not run; the other `queued` and the `unknown` ones
    /// come back in each session's order.
    pub(super) fn recover(&self) -> Result<Vec<Row>, String> {
        let now = (self.now)();
        self.with(|db| {
            db.execute(UNKNOWN, [now])?;
            let not_run = |db: &Connection, id: &str, error: &str| {
                db.execute(SET, params![id, "failed", None::<i64>, now, true, error])
            };
            let mut stale = db.prepare(STALE)?;
            let stale = stale
                .query_map([now, KEEP_SECONDS], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            for id in stale {
                not_run(
                    db,
                    &id,
                    "it waited more than 7 days for a gateway to run it",
                )?;
            }
            let mut rows = db.prepare(&format!(
                "{COLUMNS} WHERE status IN ('queued', 'unknown') ORDER BY session_id, sequence"
            ))?;
            let rows = rows.query_map([], row)?.collect::<Result<Vec<_>, _>>()?;
            let mut recovered = Vec::new();
            for row in rows {
                if row.status == "queued" && row.images.is_none() {
                    let error = "its images could not be read back after a restart";
                    not_run(db, &row.admission_id, error)?;
                } else {
                    recovered.push(row);
                }
            }
            Ok(recovered)
        })
    }
}

fn row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    let images: String = row.get(6)?;
    let images = serde_json::from_str::<Vec<(PathBuf, String, usize)>>(&images)
        .ok()
        .and_then(|images| {
            images
                .into_iter()
                .map(|(path, mime, bytes)| {
                    let mime = IMAGE_TYPES.into_iter().find(|t| *t == mime)?;
                    Some(StagedImage { path, mime, bytes })
                })
                .collect()
        });
    Ok(Row {
        admission_id: row.get(0)?,
        session_id: row.get(1)?,
        input_id: row.get(2)?,
        canonical: row.get(3)?,
        sequence: row.get::<_, i64>(4)? as u64,
        text: row.get(5)?,
        images,
        status: row.get(7)?,
        generation: row.get::<_, Option<i64>>(8)?.map(|g| g as u64),
        digest: row.get(9)?,
        model: row.get(10)?,
        error: row.get(11)?,
        highest: row.get::<_, i64>(12)? as u64,
        reasoning_effort: row.get(13)?,
        settings_revision: row.get::<_, Option<i64>>(14)?.unwrap_or(0) as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alter_table_non_duplicate_error_propagates() {
        let home = tempfile::tempdir().unwrap();
        let store = Admissions::claim(home.path()).unwrap();
        let noop = |_: &Connection| Ok(());
        store.with(noop).unwrap();
        let conn = Connection::open(&store.db).unwrap();
        conn.execute("DROP TABLE desktop_admissions", []).unwrap();
        let extra_cols: String = (0..1998).map(|i| format!(", c{i} INTEGER")).collect();
        conn.execute(
            &format!(
                "CREATE TABLE desktop_admissions (session_id TEXT, input_id TEXT{extra_cols})"
            ),
            [],
        )
        .unwrap();
        drop(conn);
        let err = store.with(noop).unwrap_err();
        assert!(err.contains("too many columns"), "{err}");
    }
}
