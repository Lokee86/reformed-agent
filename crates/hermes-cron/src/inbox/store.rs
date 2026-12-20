//! SQLite WAL transactional storage backend for the durable cron Inbox.

use std::path::Path;

use jiff::Timestamp;
use rusqlite::{
    params, Connection, OptionalExtension, Transaction, TransactionBehavior::Immediate,
};
use uuid::Uuid;

use super::{
    truncate_utf8_bytes, InboxDeliveryRequest, InboxError, InboxItem, InboxItemKind, InboxLimits,
    InboxOwnerScope, InboxPage, PublicationStatus,
};

const SQL_INIT: &str = "CREATE TABLE IF NOT EXISTS cron_inbox (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    id TEXT NOT NULL UNIQUE,
    profile_id TEXT NOT NULL,
    owner_key TEXT NOT NULL,
    job_id TEXT NOT NULL,
    job_name TEXT,
    run_id TEXT NOT NULL,
    session_id TEXT,
    kind TEXT NOT NULL,
    preview TEXT NOT NULL,
    output TEXT NOT NULL,
    payload_bytes INTEGER NOT NULL,
    status TEXT NOT NULL,
    unread INTEGER NOT NULL DEFAULT 1,
    delivered_at TEXT NOT NULL,
    read_at TEXT,
    UNIQUE(profile_id, owner_key, job_id, run_id)
);
CREATE INDEX IF NOT EXISTS idx_cron_inbox_owner_seq
    ON cron_inbox(profile_id, owner_key, seq DESC);";

const SQL_COMMIT_PUBLISHED: &str = "UPDATE cron_inbox SET status = 'published'
    WHERE profile_id = ?1 AND owner_key = ?2 AND job_id = ?3 AND run_id = ?4";

const SQL_COMMIT_PUBLISHED_BY_ID: &str = "UPDATE cron_inbox SET status = 'published'
    WHERE id = ?1 AND profile_id = ?2 AND owner_key = ?3";

const SQL_DELETE_PENDING_BY_ID: &str = "DELETE FROM cron_inbox
    WHERE id = ?1 AND profile_id = ?2 AND owner_key = ?3 AND status = 'pending'";

const SQL_OWNER_USAGE: &str = "SELECT COUNT(*), COALESCE(SUM(payload_bytes), 0)
    FROM cron_inbox WHERE profile_id = ?1 AND owner_key = ?2";

const SQL_DELETE_OLDEST_OWNER: &str = "DELETE FROM cron_inbox WHERE seq = (
    SELECT seq FROM cron_inbox
    WHERE profile_id = ?1 AND owner_key = ?2 AND status = 'published'
    ORDER BY seq ASC LIMIT 1)";

const SQL_PROFILE_USAGE: &str = "SELECT COUNT(*), COALESCE(SUM(payload_bytes), 0)
    FROM cron_inbox WHERE profile_id = ?1";

const SQL_PENDING_BY_OWNER: &str = "SELECT id, profile_id, owner_key, job_id, job_name, run_id,
    session_id, kind, preview, output, status, unread, delivered_at, read_at
    FROM cron_inbox WHERE profile_id = ?1 AND owner_key = ?2 AND status = 'pending'
    ORDER BY seq ASC";

const SQL_PENDING_OWNERS_BY_PROFILE: &str = "SELECT owner_key FROM cron_inbox
    WHERE profile_id = ?1 AND status = 'pending'
    GROUP BY owner_key
    ORDER BY MIN(seq) ASC";

const SQL_UNREAD_COUNT: &str = "SELECT COUNT(*) FROM cron_inbox
    WHERE profile_id = ?1 AND owner_key = ?2 AND status = 'published' AND unread = 1";

const SQL_MARK_READ_ID: &str = "UPDATE cron_inbox SET unread = 0, read_at = COALESCE(read_at, ?1)
    WHERE id = ?2 AND profile_id = ?3 AND owner_key = ?4 AND status = 'published'";

const SQL_MARK_READ_RUN: &str = "UPDATE cron_inbox SET unread = 0, read_at = COALESCE(read_at, ?1)
    WHERE profile_id = ?2 AND owner_key = ?3 AND job_id = ?4 AND run_id = ?5 AND status = 'published'";

const SQL_CURSOR_SEQ: &str = "SELECT seq FROM cron_inbox
    WHERE profile_id = ?1 AND owner_key = ?2 AND id = ?3 AND status = 'published'";

const SQL_PAGE_ROWS: &str = "SELECT id, profile_id, owner_key, job_id, job_name, run_id,
    session_id, kind, preview, output, status, unread, delivered_at, read_at
    FROM cron_inbox
    WHERE profile_id = ?1 AND owner_key = ?2 AND status != 'pending' AND (?3 IS NULL OR seq < ?3)
    ORDER BY seq DESC LIMIT ?4";

const SQL_INSERT_ROW: &str = "INSERT INTO cron_inbox (
    id, profile_id, owner_key, job_id, job_name, run_id, session_id,
    kind, preview, output, payload_bytes, status, unread, delivered_at, read_at
    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 1, ?13, NULL)";

const SQL_BY_DEDUPE_KEY: &str = "SELECT id, profile_id, owner_key, job_id, job_name, run_id,
    session_id, kind, preview, output, status, unread, delivered_at, read_at
    FROM cron_inbox
    WHERE profile_id = ?1 AND owner_key = ?2 AND job_id = ?3 AND run_id = ?4";

/// SQLite-backed transactional profile Inbox store.
pub struct CronInboxStore {
    conn: Connection,
    limits: InboxLimits,
}

pub(super) fn ensure_parent_dir(path: &Path) -> Result<(), InboxError> {
    if let Some(dir) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    Ok(())
}

fn is_sqlite_busy(err: &rusqlite::Error) -> bool {
    matches!(
        err.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
    )
}

pub(super) fn retry_sqlite_busy<T, F>(mut op: F) -> Result<T, InboxError>
where
    F: FnMut() -> rusqlite::Result<T>,
{
    let mut attempt = 0u64;
    loop {
        match op() {
            Ok(val) => return Ok(val),
            Err(err) if is_sqlite_busy(&err) && attempt < 15 => {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(5 * attempt));
            }
            Err(err) => return Err(InboxError::Sqlite(err)),
        }
    }
}

impl CronInboxStore {
    /// Open (or create) a durable Inbox SQLite database at `path`.
    pub fn open(path: &Path, limits: InboxLimits) -> Result<Self, InboxError> {
        ensure_parent_dir(path)?;
        Self::init(Connection::open(path)?, limits)
    }

    /// Open an in-memory SQLite Inbox database for tests.
    pub fn open_in_memory(limits: InboxLimits) -> Result<Self, InboxError> {
        Self::init(Connection::open_in_memory()?, limits)
    }

    fn init(mut conn: Connection, limits: InboxLimits) -> Result<Self, InboxError> {
        conn.pragma_update(None, "busy_timeout", 5_000_i64)?;
        retry_sqlite_busy(|| {
            conn.pragma_update(None, "journal_mode", "WAL")?;
            conn.pragma_update(None, "synchronous", "FULL")?;
            let tx = conn.transaction_with_behavior(Immediate)?;
            tx.execute_batch(SQL_INIT)?;
            tx.commit()
        })?;
        Ok(Self { conn, limits })
    }

    /// Begin a two-phase publication by durably inserting a `Pending` row
    /// inside an immediate transaction. Replaying the same `(scope, job_id, run_id)`
    /// returns the existing row without duplicating it.
    pub fn begin_pending_publication(
        &mut self,
        scope: &InboxOwnerScope,
        req: &InboxDeliveryRequest,
    ) -> Result<InboxItem, InboxError> {
        self.insert_with_status(scope, req, PublicationStatus::Pending)
    }

    /// Commit a previously created `Pending` publication to `Published` scoped
    /// strictly to `scope`. Returns `true` when the row transitioned or was
    /// already published for this owner.
    pub fn commit_published(
        &mut self,
        scope: &InboxOwnerScope,
        job_id: &str,
        run_id: &str,
    ) -> Result<bool, InboxError> {
        let tx = self.conn.transaction_with_behavior(Immediate)?;
        let args = params![scope.profile_id(), scope.owner_key(), job_id, run_id];
        let updated = tx.execute(SQL_COMMIT_PUBLISHED, args)?;
        tx.commit()?;
        Ok(updated > 0)
    }

    /// Commit a previously created `Pending` publication to `Published` strictly
    /// by scoped item ID. Returns `false` if the row no longer exists for `scope`.
    pub fn commit_published_by_id(
        &mut self,
        scope: &InboxOwnerScope,
        item_id: &str,
    ) -> Result<bool, InboxError> {
        let tx = self.conn.transaction_with_behavior(Immediate)?;
        let args = params![item_id, scope.profile_id(), scope.owner_key()];
        let updated = tx.execute(SQL_COMMIT_PUBLISHED_BY_ID, args)?;
        tx.commit()?;
        Ok(updated > 0)
    }

    /// Discard a previously created `Pending` publication strictly by scoped
    /// item ID. Returns `false` if no matching `Pending` row exists for `scope`.
    pub(crate) fn delete_pending_by_id(
        &mut self,
        scope: &InboxOwnerScope,
        item_id: &str,
    ) -> Result<bool, InboxError> {
        let tx = self.conn.transaction_with_behavior(Immediate)?;
        let args = params![item_id, scope.profile_id(), scope.owner_key()];
        let deleted = tx.execute(SQL_DELETE_PENDING_BY_ID, args)?;
        tx.commit()?;
        Ok(deleted > 0)
    }

    /// Atomically record a completed (`Published`) delivery with deduplication
    /// and bounded retention.
    pub fn record_delivery(
        &mut self,
        scope: &InboxOwnerScope,
        req: &InboxDeliveryRequest,
    ) -> Result<InboxItem, InboxError> {
        self.insert_with_status(scope, req, PublicationStatus::Published)
    }

    fn prepare_payload(
        &self,
        req: &InboxDeliveryRequest,
    ) -> Result<(String, String, usize), InboxError> {
        if req.job_id.trim().is_empty() || req.run_id.trim().is_empty() {
            return Err(InboxError::InvalidPayload(
                "job_id and run_id must be non-empty".to_string(),
            ));
        }
        let output = truncate_utf8_bytes(&req.output, self.limits.max_output_bytes);
        let preview = truncate_utf8_bytes(&output, self.limits.max_preview_bytes);
        let payload_bytes = output.len() + preview.len();
        if self.limits.max_rows_per_owner == 0
            || self.limits.max_rows_per_profile == 0
            || payload_bytes > self.limits.max_bytes_per_owner
            || payload_bytes > self.limits.max_bytes_per_profile
        {
            return Err(InboxError::ProfileQuotaExceeded);
        }
        Ok((preview, output, payload_bytes))
    }

    fn prune_owner_oldest(
        limits: InboxLimits,
        tx: &Transaction<'_>,
        scope: &InboxOwnerScope,
        payload_bytes: usize,
    ) -> Result<(), InboxError> {
        let owner_args = params![scope.profile_id(), scope.owner_key()];
        loop {
            let (owner_rows, owner_bytes) =
                tx.query_row(SQL_OWNER_USAGE, owner_args, read_usage)?;
            let fits_rows = (owner_rows as usize) < limits.max_rows_per_owner;
            let fits_bytes = (owner_bytes as usize) + payload_bytes <= limits.max_bytes_per_owner;
            if fits_rows && fits_bytes {
                return Ok(());
            }
            let deleted = tx.execute(SQL_DELETE_OLDEST_OWNER, owner_args)?;
            if deleted == 0 {
                return Err(InboxError::ProfileQuotaExceeded);
            }
        }
    }

    fn ensure_profile_quota(
        limits: InboxLimits,
        tx: &Transaction<'_>,
        scope: &InboxOwnerScope,
        payload_bytes: usize,
    ) -> Result<(), InboxError> {
        let args = params![scope.profile_id()];
        let (prof_rows, prof_bytes) = tx.query_row(SQL_PROFILE_USAGE, args, read_usage)?;
        if (prof_rows as usize) + 1 > limits.max_rows_per_profile
            || (prof_bytes as usize) + payload_bytes > limits.max_bytes_per_profile
        {
            return Err(InboxError::ProfileQuotaExceeded);
        }
        Ok(())
    }

    fn insert_with_status(
        &mut self,
        scope: &InboxOwnerScope,
        req: &InboxDeliveryRequest,
        status: PublicationStatus,
    ) -> Result<InboxItem, InboxError> {
        let (preview, output, payload_bytes) = self.prepare_payload(req)?;
        let limits = self.limits;
        let tx = self.conn.transaction_with_behavior(Immediate)?;
        if let Some(existing) = load_by_dedupe_key(&tx, scope, req)? {
            tx.commit()?;
            return Ok(existing);
        }
        Self::prune_owner_oldest(limits, &tx, scope, payload_bytes)?;
        Self::ensure_profile_quota(limits, &tx, scope, payload_bytes)?;
        let item = build_inbox_item(scope, req, preview, output, status);
        insert_row(&tx, &item, payload_bytes)?;
        tx.commit()?;
        Ok(item)
    }

    /// List newest inbox items strictly for `scope`.
    pub fn list_for_owner(
        &self,
        scope: &InboxOwnerScope,
        limit: usize,
    ) -> Result<Vec<InboxItem>, InboxError> {
        self.query_page_rows(scope, None, limit as i64)
    }

    /// List unacknowledged (`Pending`) publications strictly for `scope`.
    pub fn pending_publications_for_owner(
        &self,
        scope: &InboxOwnerScope,
    ) -> Result<Vec<InboxItem>, InboxError> {
        let mut stmt = self.conn.prepare(SQL_PENDING_BY_OWNER)?;
        let args = params![scope.profile_id(), scope.owner_key()];
        let rows = stmt.query_map(args, row_to_item)?;
        collect_items(rows)
    }

    /// List distinct owner keys with unacknowledged (`Pending`) publications strictly within
    /// `profile_id`, preserving per-row decoding errors (non-TEXT or malformed UTF-8) so corrupt
    /// keys never abort recovery for unrelated owners.
    pub fn pending_owner_keys_for_profile(
        &self,
        profile_id: &str,
    ) -> Result<Vec<Result<String, InboxError>>, InboxError> {
        let profile = super::validate_segment("profile_id", profile_id)?;
        let mut stmt = self.conn.prepare(SQL_PENDING_OWNERS_BY_PROFILE)?;
        let mut rows = stmt.query(params![profile])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let entry = match row.get_ref(0)? {
                rusqlite::types::ValueRef::Text(bytes) => {
                    std::str::from_utf8(bytes).map(str::to_owned).map_err(|_| {
                        InboxError::Corrupted("invalid utf-8 stored inbox owner_key".into())
                    })
                }
                other => Err(InboxError::Corrupted(format!(
                    "non-text stored inbox owner_key: {}",
                    other.data_type()
                ))),
            };
            out.push(entry);
        }
        Ok(out)
    }

    /// Count unread items strictly for `scope`.
    pub fn unread_count_for_owner(&self, scope: &InboxOwnerScope) -> Result<usize, InboxError> {
        let args = params![scope.profile_id(), scope.owner_key()];
        let count: i64 = self.conn.query_row(SQL_UNREAD_COUNT, args, |r| r.get(0))?;
        Ok(count as usize)
    }

    /// Mark an item read strictly when it belongs to `scope`. Returns `false`
    /// if the ID does not exist or belongs to another owner/profile.
    pub fn mark_read_for_owner(
        &mut self,
        scope: &InboxOwnerScope,
        item_id: &str,
    ) -> Result<bool, InboxError> {
        let now = Timestamp::now().to_string();
        let tx = self.conn.transaction_with_behavior(Immediate)?;
        let args = params![now, item_id, scope.profile_id(), scope.owner_key()];
        let changed = tx.execute(SQL_MARK_READ_ID, args)?;
        tx.commit()?;
        Ok(changed > 0)
    }

    /// Mark a specific `(job_id, run_id)` read strictly when it belongs to `scope`.
    /// Preserves the row and all older rows even at owner/profile capacity.
    pub fn mark_run_read_for_owner(
        &mut self,
        scope: &InboxOwnerScope,
        job_id: &str,
        run_id: &str,
    ) -> Result<bool, InboxError> {
        let now = Timestamp::now().to_string();
        let tx = self.conn.transaction_with_behavior(Immediate)?;
        let args = params![now, scope.profile_id(), scope.owner_key(), job_id, run_id];
        let changed = tx.execute(SQL_MARK_READ_RUN, args)?;
        tx.commit()?;
        Ok(changed > 0)
    }

    /// List one cursor-paginated page of newest inbox items strictly for `scope`.
    ///
    /// When `before_item_id` is `Some`, only items strictly older than that item (within `scope`)
    /// are returned. An unknown or cross-owner cursor returns an empty page (fail-closed).
    pub fn list_page_for_owner(
        &self,
        scope: &InboxOwnerScope,
        before_item_id: Option<&str>,
        limit: usize,
    ) -> Result<InboxPage, InboxError> {
        if limit == 0 {
            return Ok(InboxPage {
                items: Vec::new(),
                next_cursor: None,
            });
        }
        let before_seq = match before_item_id {
            Some(cursor_id) => match self.resolve_cursor_seq(scope, cursor_id)? {
                Some(seq) => Some(seq),
                None => {
                    return Ok(InboxPage {
                        items: Vec::new(),
                        next_cursor: None,
                    });
                }
            },
            None => None,
        };
        let mut items = self.query_page_rows(scope, before_seq, limit.saturating_add(1) as i64)?;
        let has_more = items.len() > limit;
        if has_more {
            items.truncate(limit);
        }
        let next_cursor = has_more
            .then(|| items.last().map(|i| i.id.clone()))
            .flatten();
        Ok(InboxPage { items, next_cursor })
    }

    fn resolve_cursor_seq(
        &self,
        scope: &InboxOwnerScope,
        cursor_id: &str,
    ) -> Result<Option<i64>, InboxError> {
        let args = params![scope.profile_id(), scope.owner_key(), cursor_id];
        let seq = self.conn.query_row(SQL_CURSOR_SEQ, args, |r| r.get(0));
        Ok(seq.optional()?)
    }

    fn query_page_rows(
        &self,
        scope: &InboxOwnerScope,
        before_seq: Option<i64>,
        fetch_limit: i64,
    ) -> Result<Vec<InboxItem>, InboxError> {
        let mut stmt = self.conn.prepare(SQL_PAGE_ROWS)?;
        let args = params![
            scope.profile_id(),
            scope.owner_key(),
            before_seq,
            fetch_limit
        ];
        let rows = stmt.query_map(args, row_to_item)?;
        collect_items(rows)
    }
}

fn read_usage(row: &rusqlite::Row<'_>) -> rusqlite::Result<(i64, i64)> {
    Ok((row.get(0)?, row.get(1)?))
}

fn build_inbox_item(
    scope: &InboxOwnerScope,
    req: &InboxDeliveryRequest,
    preview: String,
    output: String,
    status: PublicationStatus,
) -> InboxItem {
    InboxItem {
        id: Uuid::new_v4().to_string(),
        profile_id: scope.profile_id().to_string(),
        owner_key: scope.owner_key().to_string(),
        job_id: req.job_id.clone(),
        job_name: req.job_name.clone(),
        run_id: req.run_id.clone(),
        session_id: req.session_id.clone(),
        kind: req.kind,
        preview,
        output,
        status,
        unread: true,
        delivered_at: Timestamp::now().to_string(),
        read_at: None,
    }
}

fn insert_row(
    tx: &Transaction<'_>,
    item: &InboxItem,
    payload_bytes: usize,
) -> Result<(), InboxError> {
    let args = params![
        item.id,
        item.profile_id,
        item.owner_key,
        item.job_id,
        item.job_name,
        item.run_id,
        item.session_id,
        item.kind.as_str(),
        item.preview,
        item.output,
        payload_bytes as i64,
        item.status.as_str(),
        item.delivered_at,
    ];
    tx.execute(SQL_INSERT_ROW, args)?;
    Ok(())
}

fn collect_items<I>(rows: I) -> Result<Vec<InboxItem>, InboxError>
where
    I: IntoIterator<Item = rusqlite::Result<Result<InboxItem, InboxError>>>,
{
    let mut out = Vec::new();
    for row in rows {
        out.push(row??);
    }
    Ok(out)
}

fn load_by_dedupe_key(
    conn: &Connection,
    scope: &InboxOwnerScope,
    req: &InboxDeliveryRequest,
) -> Result<Option<InboxItem>, InboxError> {
    let args = params![
        scope.profile_id(),
        scope.owner_key(),
        req.job_id,
        req.run_id
    ];
    let row = conn.query_row(SQL_BY_DEDUPE_KEY, args, row_to_item);
    row.optional()?.transpose()
}

fn row_to_item(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<InboxItem, InboxError>> {
    let kind_raw: String = row.get(7)?;
    let status_raw: String = row.get(10)?;
    let unread_int: i64 = row.get(11)?;
    let kind = match InboxItemKind::parse(&kind_raw) {
        Ok(k) => k,
        Err(e) => return Ok(Err(e)),
    };
    let status = match PublicationStatus::parse(&status_raw) {
        Ok(s) => s,
        Err(e) => return Ok(Err(e)),
    };
    Ok(Ok(InboxItem {
        id: row.get(0)?,
        profile_id: row.get(1)?,
        owner_key: row.get(2)?,
        job_id: row.get(3)?,
        job_name: row.get(4)?,
        run_id: row.get(5)?,
        session_id: row.get(6)?,
        kind,
        preview: row.get(8)?,
        output: row.get(9)?,
        status,
        unread: unread_int != 0,
        delivered_at: row.get(12)?,
        read_at: row.get(13)?,
    }))
}
