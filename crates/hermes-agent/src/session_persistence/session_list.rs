/// A stored session as a sidebar lists it: its own row's fields and the start of its first user
/// message, nothing else from its messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionListing {
    pub id: String,
    pub title: Option<String>,
    pub platform: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub message_count: u64,
    /// The start of the first user message's text, at most [`PREVIEW_CHARS`] characters; empty
    /// when the session has none.
    pub preview: String,
}

/// How much of a session's first user message a listing keeps.
pub const PREVIEW_CHARS: i64 = 120;

/// One page of [`SessionPersistence::list_session_page`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionPage {
    pub sessions: Vec<SessionListing>,
    /// Where the next page starts, or `None` when this one reached the last row.
    pub next_offset: Option<usize>,
}

impl SessionPersistence {
    /// Most recently active local conversation the caller can resume. Use
    /// update instants, unlike the sidebar's creation order. Scan only IDs
    /// and timestamps and never return an empty or superseded conversation.
    pub fn most_recent_interactive_session(
        &self,
        eligible: impl Fn(&str) -> bool,
    ) -> Result<Option<String>, AgentError> {
        if !self.db_path.try_exists().map_err(|e| AgentError::Io(e.to_string()))? {
            return Ok(None);
        }
        self.ensure_db()?;
        let failed = |e: rusqlite::Error| AgentError::Io(format!("Failed to find recent session: {e}"));
        let conn = Self::connect(&self.db_path).map_err(failed)?;
        let mut stmt = conn.prepare(
            "SELECT s.id, s.updated_at FROM sessions s
             WHERE s.platform IN ('cli', 'tui', 'desktop')
               AND COALESCE(s.end_reason, '') <> 'compression'
               AND EXISTS (SELECT 1 FROM messages m WHERE m.session_id = s.id
                           AND m.role = 'user' AND m.active = 1)"
        ).map_err(failed)?;
        let mut rows = stmt.query([]).map_err(failed)?;
        let mut latest = None;
        while let Some(row) = rows.next().map_err(failed)? {
            let (Ok(id), Ok(updated)) = (row.get::<_, String>(0), row.get::<_, String>(1)) else {
                continue;
            };
            if eligible(&id) {
                if let Some(at) = hermes_core::time::parse_rfc3339(&updated) {
                    latest = latest.max(Some((at, id)));
                }
            }
        }
        Ok(latest.map(|(_, id)| id))
    }

    /// Up to `limit` sessions after the first `offset`, newest start first. It reads the
    /// `sessions` table for the rows and, for the rows of the page only, the start of each
    /// session's first user message (an index lookup on `session_id`, then the rows of that one
    /// session up to its first user message, never every transcript), so a page costs a sort of
    /// the session rows and `offset + limit` of them read. Tool-run sessions are left out, as
    /// are the rows that hold the turns a compression replaced (`end_reason = 'compression'`),
    /// so a compressed conversation is listed once, as its live session. A row whose fields
    /// cannot be decoded is skipped but still counted in `next_offset`, so a page can hold fewer
    /// than `limit`; a first message that cannot be decoded loses only its preview. A read that
    /// fails is an error, not a shorter page. A store an older build made is brought up to date
    /// first, and a file without the tables gets them, as the other readers do; a store whose
    /// schema is malformed gets the one-off backup and repair they start. No database file is an
    /// empty page and none is created.
    pub fn list_session_page(
        &self,
        limit: usize,
        offset: usize,
    ) -> Result<SessionPage, AgentError> {
        let empty = SessionPage {
            sessions: Vec::new(),
            next_offset: None,
        };
        if !self.db_path.exists() {
            return Ok(empty);
        }
        // As the other readers do, bring a store an older build made up to date first: the query
        // reads columns that build did not have.
        self.ensure_db()?;
        let conn = Self::connect(&self.db_path)
            .map_err(|e| AgentError::Io(format!("Failed to open sessions db: {e}")))?;
        let failed = |e: rusqlite::Error| AgentError::Io(format!("Failed to list sessions: {e}"));
        let mut stmt = conn
            .prepare(
                "SELECT p.id, p.title, p.platform, p.created_at, p.updated_at, p.message_count,
                        (SELECT substr(ltrim(m.content, ' ' || char(9, 10, 13)), 1, ?3)
                         FROM messages m
                         WHERE m.session_id = p.id AND m.role = 'user' AND m.active = 1
                         ORDER BY m.id LIMIT 1)
                 FROM (SELECT * FROM sessions WHERE COALESCE(platform, '') <> 'tool'
                         AND COALESCE(end_reason, '') <> 'compression'
                       ORDER BY created_at DESC, id DESC LIMIT ?1 OFFSET ?2) p
                 ORDER BY p.created_at DESC, p.id DESC",
            )
            .map_err(failed)?;
        let count = |n: usize| i64::try_from(n).unwrap_or(i64::MAX);
        // A row that cannot be decoded is `None`; a read that fails whilst stepping is an error.
        let rows = stmt
            .query_map(
                rusqlite::params![count(limit.saturating_add(1)), count(offset), PREVIEW_CHARS],
                |row| Ok(listing(row).ok()),
            )
            .map_err(failed)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(failed)?;
        let more = rows.len() > limit;
        Ok(SessionPage {
            sessions: rows.into_iter().take(limit).flatten().collect(),
            next_offset: more.then(|| offset.saturating_add(limit)),
        })
    }
}

/// One row of the listing query. Only the preview is optional: a first message stored as bytes
/// loses its preview, not the session.
fn listing(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionListing> {
    Ok(SessionListing {
        id: row.get(0)?,
        title: row.get(1)?,
        platform: row.get(2)?,
        created_at: row.get(3)?,
        updated_at: row.get(4)?,
        message_count: u64::try_from(row.get::<_, Option<i64>>(5)?.unwrap_or(0)).unwrap_or(0),
        preview: row
            .get::<_, Option<String>>(6)
            .ok()
            .flatten()
            .unwrap_or_default(),
    })
}
