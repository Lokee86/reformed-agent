//! Real session search backend using rusqlite with FTS5.

use async_trait::async_trait;
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use jiff::{Timestamp, Zoned};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::Mutex;
use std::time::Duration;
use tokio::task::JoinSet;

use crate::tools::session_search::SessionSearchBackend;
use hermes_core::ToolError;

const MAX_SESSION_CHARS: usize = 100_000;
const MAX_SUMMARY_TOKENS: usize = 10_000;
const HIDDEN_SESSION_SOURCES: &[&str] = &["tool", "internal"];

/// Real session search backend using SQLite FTS5.
pub struct SqliteSessionSearchBackend {
    conn: Mutex<Connection>,
    fts_enabled: bool,
}

#[derive(Clone)]
struct SessionSummaryClient {
    client: reqwest::Client,
    base_url: String,
    api_key: String,
    model: String,
}

#[derive(Clone)]
struct SummaryTask {
    session_id: String,
    source: String,
    when: Option<String>,
    model: Option<String>,
    conversation_text: String,
}

#[derive(Clone)]
struct SessionRowContext {
    id: String,
    created_at: Option<String>,
    parent_session_id: Option<String>,
    model_config: Option<String>,
    source: Option<String>,
    parent_end_reason: Option<String>,
    parent_ended_at: Option<String>,
    updated_at: Option<String>,
}

impl SqliteSessionSearchBackend {
    fn is_fts5_unavailable_error(error: &rusqlite::Error) -> bool {
        hermes_core::is_fts5_unavailable_message(&error.to_string())
    }

    fn fts_table_exists(conn: &Connection) -> Result<bool, ToolError> {
        conn.query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='messages_fts' LIMIT 1",
            [],
            |_| Ok(true),
        )
        .or_else(|err| match err {
            rusqlite::Error::QueryReturnedNoRows => Ok(false),
            other => Err(ToolError::ExecutionFailed(format!(
                "Failed to inspect messages_fts availability: {other}"
            ))),
        })
    }

    /// The triggers match hermes-agent's session store, which also replaces the older delete and
    /// update triggers that damaged the index; search only reads, so it leaves that repair there.
    /// Messages saved before the index existed, or whilst its insert trigger was missing, are not
    /// in it, so the transaction that adds either also rebuilds the index from `messages`.
    fn ensure_fts_schema(conn: &Connection, db_path: &str) -> Result<bool, ToolError> {
        // A store that cannot be inspected takes the rebuild, which reports its own failure.
        let index_incomplete = conn
            .query_row(
                "SELECT COUNT(*) < 2 FROM sqlite_master
                 WHERE (type = 'table' AND name = 'messages_fts')
                    OR (type = 'trigger' AND name = 'messages_ai')",
                [],
                |row| row.get::<_, bool>(0),
            )
            .unwrap_or(true);
        let schema = "CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
                content,
                session_id UNINDEXED,
                role UNINDEXED,
                content='messages',
                content_rowid='id'
            );
            CREATE TRIGGER IF NOT EXISTS messages_ai AFTER INSERT ON messages BEGIN
                INSERT INTO messages_fts(rowid, content, session_id, role)
                VALUES (new.id, new.content, new.session_id, new.role);
            END;
            CREATE TRIGGER IF NOT EXISTS messages_ad AFTER DELETE ON messages BEGIN
                INSERT INTO messages_fts(messages_fts, rowid, content, session_id, role)
                VALUES ('delete', old.id, old.content, old.session_id, old.role);
            END;
            CREATE TRIGGER IF NOT EXISTS messages_au AFTER UPDATE ON messages BEGIN
                INSERT INTO messages_fts(messages_fts, rowid, content, session_id, role)
                VALUES ('delete', old.id, old.content, old.session_id, old.role);
                INSERT INTO messages_fts(rowid, content, session_id, role)
                VALUES (new.id, new.content, new.session_id, new.role);
            END;";
        let created = if index_incomplete {
            rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
                .and_then(|tx| {
                    tx.execute_batch(schema)?;
                    tx.execute(
                        "INSERT INTO messages_fts(messages_fts) VALUES('rebuild')",
                        [],
                    )?;
                    tx.commit()
                })
        } else {
            conn.execute_batch(schema)
        };
        match created {
            Ok(()) => Ok(true),
            Err(err) if Self::is_fts5_unavailable_error(&err) => {
                tracing::warn!(
                    "SQLite FTS5 unavailable for {}; session_search will use recent/id lookup only: {}",
                    db_path,
                    err
                );
                Ok(false)
            }
            Err(err) => Err(ToolError::ExecutionFailed(format!(
                "Failed to ensure session FTS schema: {err}"
            ))),
        }
    }

    fn ensure_text_column(conn: &Connection, table: &str, column: &str) -> Result<(), ToolError> {
        match conn.execute(
            &format!("ALTER TABLE {table} ADD COLUMN {column} TEXT"),
            rusqlite::params![],
        ) {
            Ok(_) => Ok(()),
            Err(e) => {
                let msg = e.to_string();
                if msg.contains("duplicate column name") {
                    Ok(())
                } else {
                    Err(ToolError::ExecutionFailed(format!(
                        "Failed to ensure {table}.{column}: {e}"
                    )))
                }
            }
        }
    }

    fn ensure_integer_column(
        conn: &Connection,
        table: &str,
        column: &str,
        default_value: i64,
        not_null: bool,
    ) -> Result<(), ToolError> {
        let mut sql = format!("ALTER TABLE {table} ADD COLUMN {column} INTEGER");
        if not_null {
            sql.push_str(" NOT NULL");
        }
        sql.push_str(&format!(" DEFAULT {default_value}"));
        match conn.execute(&sql, []) {
            Ok(_) => Ok(()),
            Err(e) => {
                let msg = e.to_string();
                if msg.contains("duplicate column name") {
                    Ok(())
                } else {
                    Err(ToolError::ExecutionFailed(format!(
                        "Failed to ensure {table}.{column}: {e}"
                    )))
                }
            }
        }
    }

    fn ensure_session_compat_columns(conn: &Connection) -> Result<(), ToolError> {
        for column in [
            "parent_session_id",
            "model_config",
            "end_reason",
            "ended_at",
        ] {
            Self::ensure_text_column(conn, "sessions", column)?;
        }
        Self::ensure_integer_column(conn, "sessions", "rewind_count", 0, true)?;
        Self::ensure_integer_column(conn, "messages", "active", 1, true)?;
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_messages_session_active
                ON messages(session_id, active, id)",
            [],
        )
        .map_err(|e| {
            ToolError::ExecutionFailed(format!("Failed to ensure active message index: {e}"))
        })?;
        Ok(())
    }

    fn model_config_marker_is_non_null(model_config: Option<&str>, key: &str) -> bool {
        let Some(raw) = model_config
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            return false;
        };
        serde_json::from_str::<Value>(raw)
            .ok()
            .and_then(|v| v.get(key).cloned())
            .is_some_and(|marker| !marker.is_null())
    }

    fn branch_marker_from_model_config(model_config: Option<&str>) -> Option<String> {
        let raw = model_config?.trim();
        if raw.is_empty() {
            return None;
        }
        serde_json::from_str::<Value>(raw).ok().and_then(|v| {
            v.get("_branched_from")
                .and_then(|marker| marker.as_str())
                .map(str::trim)
                .filter(|marker| !marker.is_empty())
                .map(ToString::to_string)
        })
    }

    fn is_explicit_non_compression_child(model_config: Option<&str>, source: Option<&str>) -> bool {
        Self::model_config_marker_is_non_null(model_config, "_branched_from")
            || Self::model_config_marker_is_non_null(model_config, "_delegate_from")
            || source.map(str::trim) == Some("tool")
    }

    fn parse_timestamp_utc(raw: Option<&str>) -> Option<Timestamp> {
        let raw = raw.map(str::trim).filter(|s| !s.is_empty())?;
        if let Ok(seconds) = raw.parse::<f64>() {
            let sec = seconds.trunc() as i64;
            let nanos = ((seconds.fract().abs()) * 1_000_000_000_f64).round() as u32;
            if let Ok(dt) = Timestamp::new(sec, nanos as i32) {
                return Some(dt);
            }
        }
        if let Some(dt) = hermes_core::time::parse_rfc3339(raw) {
            return Some(dt);
        }
        if let Ok(naive) = DateTime::strptime("%Y-%m-%d %H:%M:%S", raw) {
            return naive.to_zoned(TimeZone::UTC).ok().map(|dt| dt.timestamp());
        }
        None
    }

    fn is_legacy_branch_child(
        created_at: Option<&str>,
        parent_end_reason: Option<&str>,
        parent_ended_at: Option<&str>,
    ) -> bool {
        if parent_end_reason.map(str::trim) != Some("branched") {
            return false;
        }
        match (
            Self::parse_timestamp_utc(created_at),
            Self::parse_timestamp_utc(parent_ended_at),
        ) {
            (Some(child_started), Some(parent_ended)) => child_started >= parent_ended,
            // If an old DB has the reason but not a parseable ended_at, keep the
            // branch visible rather than hiding potentially user-created work.
            _ => parent_ended_at
                .map(str::trim)
                .unwrap_or_default()
                .is_empty(),
        }
    }

    fn is_branch_child(
        parent_session_id: Option<&str>,
        model_config: Option<&str>,
        created_at: Option<&str>,
        parent_end_reason: Option<&str>,
        parent_ended_at: Option<&str>,
    ) -> bool {
        let has_parent = parent_session_id
            .map(str::trim)
            .filter(|parent| !parent.is_empty())
            .is_some();
        has_parent
            && (Self::branch_marker_from_model_config(model_config).is_some()
                || Self::is_legacy_branch_child(created_at, parent_end_reason, parent_ended_at))
    }

    fn is_compression_child(
        model_config: Option<&str>,
        source: Option<&str>,
        parent_end_reason: Option<&str>,
    ) -> bool {
        parent_end_reason.map(str::trim) == Some("compression")
            && !Self::is_explicit_non_compression_child(model_config, source)
    }

    fn session_row_context(conn: &Connection, session_id: &str) -> Option<SessionRowContext> {
        conn.query_row(
            "SELECT s.id, s.created_at, s.parent_session_id, s.model_config,
                    s.platform, p.end_reason, p.ended_at, s.updated_at
             FROM sessions s
             LEFT JOIN sessions p ON p.id = s.parent_session_id
             WHERE s.id = ?1",
            rusqlite::params![session_id],
            |row| {
                Ok(SessionRowContext {
                    id: row.get::<_, String>(0)?,
                    created_at: row.get::<_, Option<String>>(1)?,
                    parent_session_id: row.get::<_, Option<String>>(2)?,
                    model_config: row.get::<_, Option<String>>(3)?,
                    source: row.get::<_, Option<String>>(4)?,
                    parent_end_reason: row.get::<_, Option<String>>(5)?,
                    parent_ended_at: row.get::<_, Option<String>>(6)?,
                    updated_at: row.get::<_, Option<String>>(7)?,
                })
            },
        )
        .ok()
    }

    fn compression_root(conn: &Connection, session_id: &str) -> String {
        let mut visited = HashSet::new();
        let mut sid = session_id.to_string();
        loop {
            if sid.is_empty() || !visited.insert(sid.clone()) {
                break;
            }
            let Some(ctx) = Self::session_row_context(conn, &sid) else {
                break;
            };
            if !Self::is_compression_child(
                ctx.model_config.as_deref(),
                ctx.source.as_deref(),
                ctx.parent_end_reason.as_deref(),
            ) {
                break;
            }
            let Some(parent) = ctx
                .parent_session_id
                .as_deref()
                .map(str::trim)
                .filter(|p| !p.is_empty())
            else {
                break;
            };
            sid = parent.to_string();
        }
        sid
    }

    fn compression_tip(conn: &Connection, root_session_id: &str) -> String {
        let mut visited = HashSet::new();
        let mut sid = root_session_id.to_string();
        loop {
            if sid.is_empty() || !visited.insert(sid.clone()) {
                break;
            }
            let mut stmt = match conn.prepare(
                "SELECT c.id, c.model_config, c.platform
                     FROM sessions c
                     JOIN sessions p ON p.id = c.parent_session_id
                     WHERE c.parent_session_id = ?1
                       AND p.end_reason = 'compression'
                     ORDER BY
                       CASE
                         WHEN c.end_reason = 'compression' THEN 0
                         WHEN NULLIF(TRIM(c.ended_at), '') IS NULL THEN 1
                         ELSE 2
                       END,
                       COALESCE(
                         (SELECT MAX(m.created_at) FROM messages m WHERE m.session_id = c.id),
                         c.updated_at,
                         c.created_at
                       ) DESC,
                       c.created_at DESC,
                       c.id DESC",
            ) {
                Ok(stmt) => stmt,
                Err(_) => break,
            };
            let candidates = match stmt.query_map(rusqlite::params![sid.clone()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            }) {
                Ok(candidates) => candidates,
                Err(_) => break,
            };
            let mut child = None;
            for candidate in candidates.flatten() {
                let (id, model_config, source) = candidate;
                let id = id.trim().to_string();
                if id.is_empty()
                    || Self::is_explicit_non_compression_child(
                        model_config.as_deref(),
                        source.as_deref(),
                    )
                {
                    continue;
                }
                child = Some(id);
                break;
            }
            match child {
                Some(next) => sid = next,
                None => break,
            }
        }
        sid
    }

    fn logical_session_key_for_row(conn: &Connection, row: &SessionRowContext) -> String {
        if Self::is_branch_child(
            row.parent_session_id.as_deref(),
            row.model_config.as_deref(),
            row.created_at.as_deref(),
            row.parent_end_reason.as_deref(),
            row.parent_ended_at.as_deref(),
        ) {
            return row.id.to_string();
        }
        if Self::is_compression_child(
            row.model_config.as_deref(),
            row.source.as_deref(),
            row.parent_end_reason.as_deref(),
        ) {
            return Self::compression_root(conn, &row.id);
        }
        Self::resolve_to_parent(conn, &row.id)
    }

    fn visible_session_id_for_row(conn: &Connection, row: &SessionRowContext) -> String {
        if Self::is_branch_child(
            row.parent_session_id.as_deref(),
            row.model_config.as_deref(),
            row.created_at.as_deref(),
            row.parent_end_reason.as_deref(),
            row.parent_ended_at.as_deref(),
        ) {
            row.id.to_string()
        } else {
            let root = if Self::is_compression_child(
                row.model_config.as_deref(),
                row.source.as_deref(),
                row.parent_end_reason.as_deref(),
            ) {
                Self::compression_root(conn, &row.id)
            } else {
                Self::resolve_to_parent(conn, &row.id)
            };
            Self::compression_tip(conn, &root)
        }
    }

    fn logical_session_key_for_session_id(conn: &Connection, session_id: &str) -> String {
        Self::session_row_context(conn, session_id)
            .map(|ctx| Self::logical_session_key_for_row(conn, &ctx))
            .unwrap_or_else(|| Self::resolve_to_parent(conn, session_id))
    }

    fn escape_like(raw: &str) -> String {
        raw.replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_")
    }

    fn sanitize_fts5_query(raw: &str) -> Option<String> {
        let terms = raw
            .split_whitespace()
            .map(str::trim)
            .filter(|term| !term.is_empty())
            .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
            .collect::<Vec<_>>();
        (!terms.is_empty()).then(|| terms.join(" "))
    }

    fn id_match_score(needle: &str, values: &[&str]) -> u8 {
        if values
            .iter()
            .any(|value| value.eq_ignore_ascii_case(needle))
        {
            0
        } else if values
            .iter()
            .any(|value| value.to_lowercase().starts_with(needle))
        {
            1
        } else {
            2
        }
    }

    fn search_message_rows(
        conn: &Connection,
        query: &str,
        fts_query: &str,
        role_filter: Option<&str>,
    ) -> Result<(Vec<SessionRowContext>, bool), ToolError> {
        let hidden_placeholders = vec!["?"; HIDDEN_SESSION_SOURCES.len()].join(", ");
        let roles = role_filter
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|role| !role.is_empty())
            .collect::<Vec<_>>();
        let role_clause = if roles.is_empty() {
            String::new()
        } else {
            let placeholders = vec!["?"; roles.len()].join(", ");
            format!(" AND m.role IN ({placeholders})")
        };

        let read_rows = |source, predicate, order_by, needle: &str| {
            let sql = format!(
                "SELECT m.session_id, s.created_at, s.platform, s.parent_session_id,
                        s.model_config, p.end_reason, p.ended_at
                 FROM {source}
                 LEFT JOIN sessions s ON s.id = m.session_id
                 LEFT JOIN sessions p ON p.id = s.parent_session_id
                 WHERE {predicate}
                   AND m.content IS NOT NULL AND m.content != '' AND m.active = 1
                   AND COALESCE(s.platform, '') NOT IN ({hidden_placeholders}){role_clause}
                 ORDER BY {order_by} LIMIT 50"
            );
            let values = std::iter::once(needle)
                .chain(HIDDEN_SESSION_SOURCES.iter().copied())
                .chain(roles.iter().copied());
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(values), |row| {
                let source = row
                    .get::<_, Option<String>>(2)?
                    .unwrap_or_else(|| "cli".into());
                Ok(SessionRowContext {
                    id: row.get(0)?,
                    created_at: row.get(1)?,
                    source: Some(source),
                    parent_session_id: row.get(3)?,
                    model_config: row.get(4)?,
                    parent_end_reason: row.get(5)?,
                    parent_ended_at: row.get(6)?,
                    updated_at: None,
                })
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
        };

        // Explicit bm25 keeps SQLite's extended error code, unlike FTS5's hidden rank sorter.
        let ranked = read_rows(
            "messages_fts JOIN messages m ON m.id = messages_fts.rowid",
            "messages_fts MATCH ?1",
            "bm25(messages_fts)",
            fts_query,
        );
        match ranked {
            Ok(rows) => Ok((rows, false)),
            Err(rusqlite::Error::SqliteFailure(error, _))
                if error.extended_code == rusqlite::ffi::SQLITE_CORRUPT_VTAB =>
            {
                let pattern = format!("%{}%", Self::escape_like(query));
                read_rows(
                    "messages m",
                    "m.content LIKE ?1 ESCAPE '\\'",
                    "m.id DESC",
                    &pattern,
                )
                .map(|rows| (rows, true))
            }
            Err(error) => Err(error),
        }
        .map_err(|error| {
            ToolError::ExecutionFailed(format!("Session search query failed: {error}"))
        })
    }

    fn search_sessions_by_id(
        conn: &Connection,
        query: &str,
        limit: usize,
    ) -> Result<Vec<SessionRowContext>, ToolError> {
        let needle = query.trim().to_lowercase();
        if needle.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let hidden_placeholders = HIDDEN_SESSION_SOURCES
            .iter()
            .map(|_| "?".to_string())
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT s.id, s.created_at, s.parent_session_id, s.model_config,
                    s.platform, p.end_reason, p.ended_at, s.updated_at
             FROM sessions s
             LEFT JOIN sessions p ON p.id = s.parent_session_id
             WHERE LOWER(s.id) LIKE ? ESCAPE '\\'
               AND COALESCE(s.platform, '') NOT IN ({})
             ORDER BY s.updated_at DESC, s.created_at DESC, s.id DESC
             LIMIT ?",
            hidden_placeholders
        );
        let mut values: Vec<rusqlite::types::Value> = vec![rusqlite::types::Value::Text(format!(
            "%{}%",
            Self::escape_like(&needle)
        ))];
        values.extend(
            HIDDEN_SESSION_SOURCES
                .iter()
                .map(|s| rusqlite::types::Value::Text((*s).to_string())),
        );
        values.push(rusqlite::types::Value::Integer(
            (limit * 4).max(limit) as i64
        ));
        let params = rusqlite::params_from_iter(values.iter());
        let mut stmt = conn.prepare(&sql).map_err(|e| {
            ToolError::ExecutionFailed(format!("Failed to prepare session id search query: {e}"))
        })?;
        let rows = stmt
            .query_map(params, |row| {
                Ok(SessionRowContext {
                    id: row.get::<_, String>(0)?,
                    created_at: row.get::<_, Option<String>>(1)?,
                    parent_session_id: row.get::<_, Option<String>>(2)?,
                    model_config: row.get::<_, Option<String>>(3)?,
                    source: row.get::<_, Option<String>>(4)?,
                    parent_end_reason: row.get::<_, Option<String>>(5)?,
                    parent_ended_at: row.get::<_, Option<String>>(6)?,
                    updated_at: row.get::<_, Option<String>>(7)?,
                })
            })
            .map_err(|e| {
                ToolError::ExecutionFailed(format!("Session id search query failed: {e}"))
            })?;

        let mut ranked = Vec::new();
        for (idx, row) in rows.flatten().enumerate() {
            let logical_key = Self::logical_session_key_for_row(conn, &row);
            let score = Self::id_match_score(&needle, &[row.id.as_str(), logical_key.as_str()]);
            ranked.push((score, idx, row));
        }
        ranked.sort_by_key(|(score, idx, row)| (*score, *idx, row.updated_at.clone()));
        Ok(ranked
            .into_iter()
            .take(limit)
            .map(|(_, _, row)| row)
            .collect())
    }

    fn session_metadata(
        conn: &Connection,
        session_id: &str,
    ) -> (Option<String>, String, Option<String>) {
        conn.query_row(
            "SELECT created_at, COALESCE(platform, 'cli'), model FROM sessions WHERE id = ?1",
            rusqlite::params![session_id],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?
                        .unwrap_or_else(|| "cli".to_string()),
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .unwrap_or_else(|_| (None, "cli".to_string(), None))
    }

    fn load_summary_task(
        conn: &Connection,
        session_id: &str,
        query: &str,
        allow_empty_id_hit: bool,
    ) -> Result<Option<SummaryTask>, ToolError> {
        let (started_at, source, model) = Self::session_metadata(conn, session_id);
        let mut msg_stmt = conn
            .prepare(
                "SELECT role, COALESCE(content, ''), tool_calls
                 FROM messages
                 WHERE session_id = ?1 AND active = 1
                 ORDER BY id ASC",
            )
            .map_err(|e| {
                ToolError::ExecutionFailed(format!("Failed to prepare messages query: {e}"))
            })?;
        let msg_rows = msg_stmt
            .query_map(rusqlite::params![session_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            })
            .map_err(|e| {
                ToolError::ExecutionFailed(format!("Failed to load session messages: {e}"))
            })?;
        let messages: Vec<(String, String, Option<String>)> = msg_rows.flatten().collect();
        let conversation_text = if messages.is_empty() {
            if !allow_empty_id_hit {
                return Ok(None);
            }
            format!("Session ID: {session_id}")
        } else {
            let transcript = Self::format_conversation(&messages);
            Self::truncate_around_matches(&transcript, query, MAX_SESSION_CHARS)
        };
        Ok(Some(SummaryTask {
            session_id: session_id.to_string(),
            source,
            when: Some(Self::format_timestamp(started_at.as_deref())),
            model,
            conversation_text,
        }))
    }

    fn resolve_to_parent(conn: &Connection, session_id: &str) -> String {
        let mut visited = HashSet::new();
        let mut sid = session_id.to_string();
        loop {
            if sid.is_empty() || !visited.insert(sid.clone()) {
                break;
            }
            let parent = conn
                .query_row(
                    "SELECT parent_session_id FROM sessions WHERE id = ?1",
                    rusqlite::params![sid.clone()],
                    |r| r.get::<_, Option<String>>(0),
                )
                .ok()
                .flatten()
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty());
            match parent {
                Some(next) => sid = next,
                None => break,
            }
        }
        sid
    }

    fn format_conversation(messages: &[(String, String, Option<String>)]) -> String {
        let mut parts = Vec::new();
        for (role_raw, content_raw, tool_calls_raw) in messages {
            let role_upper = role_raw.to_uppercase();
            let mut content = content_raw.clone();

            if role_upper == "TOOL" {
                if content.chars().count() > 500 {
                    let head: String = content.chars().take(250).collect();
                    let tail: String = content
                        .chars()
                        .rev()
                        .take(250)
                        .collect::<String>()
                        .chars()
                        .rev()
                        .collect();
                    content = format!("{head}\n...[truncated]...\n{tail}");
                }
                parts.push(format!("[TOOL]: {content}"));
                continue;
            }

            if role_upper == "ASSISTANT" {
                if let Some(raw) = tool_calls_raw {
                    let mut names = Vec::new();
                    if let Ok(v) = serde_json::from_str::<Value>(raw) {
                        if let Some(arr) = v.as_array() {
                            for tc in arr {
                                let name = tc
                                    .get("name")
                                    .and_then(|x| x.as_str())
                                    .or_else(|| {
                                        tc.get("function")
                                            .and_then(|f| f.get("name"))
                                            .and_then(|x| x.as_str())
                                    })
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty());
                                if let Some(n) = name {
                                    names.push(n.to_string());
                                }
                            }
                        }
                    }
                    if !names.is_empty() {
                        parts.push(format!("[ASSISTANT]: [Called: {}]", names.join(", ")));
                    }
                }
                if !content.trim().is_empty() {
                    parts.push(format!("[ASSISTANT]: {content}"));
                }
                continue;
            }

            parts.push(format!("[{role_upper}]: {content}"));
        }
        parts.join("\n\n")
    }

    /// The transcript cut to `max_chars` characters around the first match of
    /// any query term, matched case-insensitively. Offsets are in characters of
    /// the original text, so a character whose lowercase form has another
    /// length (such as U+0130) cannot shift the window off the match.
    fn truncate_around_matches(full_text: &str, query: &str, max_chars: usize) -> String {
        let total = full_text.chars().count();
        if total <= max_chars {
            return full_text.to_string();
        }
        let lower = |text: &str| {
            text.chars()
                .flat_map(char::to_lowercase)
                .collect::<String>()
        };
        // For each byte of the lowercased text, the original character it came from.
        let mut text_lower = String::with_capacity(full_text.len());
        let mut source_char = Vec::with_capacity(full_text.len());
        for (index, c) in full_text.chars().enumerate() {
            for folded in c.to_lowercase() {
                text_lower.push(folded);
                source_char.extend(std::iter::repeat_n(index, folded.len_utf8()));
            }
        }
        let first_match = query
            .split_whitespace()
            .filter_map(|term| text_lower.find(&lower(term)))
            .min()
            .map_or(0, |pos| source_char[pos]);

        let half = max_chars / 2;
        let mut start = first_match.saturating_sub(half);
        let end = (start + max_chars).min(total);
        if end - start < max_chars {
            start = end.saturating_sub(max_chars);
        }
        let byte_at = |char_index: usize| {
            full_text
                .char_indices()
                .nth(char_index)
                .map_or(full_text.len(), |(byte, _)| byte)
        };
        let body = &full_text[byte_at(start)..byte_at(end)];
        let prefix = if start > 0 {
            "...[earlier conversation truncated]...\n\n"
        } else {
            ""
        };
        let suffix = if end < total {
            "\n\n...[later conversation truncated]..."
        } else {
            ""
        };
        format!("{prefix}{body}{suffix}")
    }

    fn format_timestamp(ts: Option<&str>) -> String {
        let Some(raw) = ts.map(str::trim).filter(|s| !s.is_empty()) else {
            return "unknown".to_string();
        };

        let format_human =
            |dt: Zoned| -> String { dt.strftime("%B %d, %Y at %I:%M %p").to_string() };

        if let Ok(seconds) = raw.parse::<f64>() {
            let sec = seconds.trunc() as i64;
            let nanos = ((seconds.fract().abs()) * 1_000_000_000_f64).round() as u32;
            if let Ok(dt_utc) = Timestamp::new(sec, nanos as i32) {
                return format_human(dt_utc.to_zoned(TimeZone::system()));
            }
        }

        if let Some(dt) = hermes_core::time::parse_rfc3339(raw) {
            return format_human(dt.to_zoned(TimeZone::system()));
        }

        if let Ok(naive) = DateTime::strptime("%Y-%m-%d %H:%M:%S", raw) {
            // A local time that a clock change skips or repeats has no
            // single instant, so it is shown as written.
            if let Ok(local) = TimeZone::system().to_ambiguous_zoned(naive).unambiguous() {
                return format_human(local);
            }
        }

        raw.to_string()
    }

    fn summary_client_from_env() -> Option<SessionSummaryClient> {
        let model = std::env::var("HERMES_SESSION_SEARCH_SUMMARY_MODEL")
            .ok()
            .or_else(|| std::env::var("HERMES_MODEL").ok())
            .unwrap_or_else(|| "gpt-4o-mini".to_string());
        let model = model
            .split(':')
            .next_back()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("gpt-4o-mini")
            .to_string();

        let base_url = std::env::var("HERMES_SESSION_SEARCH_SUMMARY_BASE_URL")
            .ok()
            .or_else(|| std::env::var("OPENAI_BASE_URL").ok())
            .unwrap_or_else(|| "https://api.openai.com/v1".to_string())
            .trim()
            .trim_end_matches('/')
            .to_string();

        let mut api_key = std::env::var("HERMES_SESSION_SEARCH_SUMMARY_API_KEY")
            .ok()
            .or_else(|| std::env::var("HERMES_OPENAI_API_KEY").ok())
            .or_else(|| std::env::var("OPENAI_API_KEY").ok())
            .unwrap_or_default();
        if api_key.trim().is_empty() && base_url.to_lowercase().contains("openrouter.ai") {
            api_key = std::env::var("OPENROUTER_API_KEY").unwrap_or_default();
        }
        if api_key.trim().is_empty() {
            return None;
        }

        Some(SessionSummaryClient {
            client: reqwest::Client::new(),
            base_url,
            api_key,
            model,
        })
    }

    async fn summarize_one(
        summary_client: &SessionSummaryClient,
        query: &str,
        task: &SummaryTask,
    ) -> Option<String> {
        let system_prompt = "You are reviewing a past conversation transcript to help recall what happened. Summarize the conversation with a focus on the search topic. Include: 1) user goal, 2) actions and outcomes, 3) key decisions/solutions, 4) specific commands/files/URLs/errors, 5) unresolved items. Be thorough but concise and factual in past tense.";
        let user_prompt = format!(
            "Search topic: {query}\nSession source: {}\nSession date: {}\n\nCONVERSATION TRANSCRIPT:\n{}\n\nSummarize this conversation with focus on: {query}",
            task.source,
            task.when.clone().unwrap_or_else(|| "unknown".to_string()),
            task.conversation_text,
        );

        let url = format!("{}/chat/completions", summary_client.base_url);
        for attempt in 0..3 {
            let request_body = json!({
                "model": summary_client.model,
                "messages": [
                    {"role": "system", "content": system_prompt},
                    {"role": "user", "content": user_prompt},
                ],
                "temperature": 0.1,
                "max_tokens": MAX_SUMMARY_TOKENS,
            });
            let mut req = summary_client
                .client
                .post(&url)
                .bearer_auth(summary_client.api_key.trim())
                .timeout(Duration::from_secs(60))
                .json(&request_body);
            if summary_client
                .base_url
                .to_lowercase()
                .contains("openrouter.ai")
            {
                req = req
                    .header("HTTP-Referer", "https://hermes-agent.nousresearch.com")
                    .header("X-OpenRouter-Title", "Hermes Agent");
            }
            let resp = req.send().await;
            if let Ok(ok_resp) = resp {
                if let Ok(v) = ok_resp.json::<Value>().await {
                    let text = v
                        .get("choices")
                        .and_then(|c| c.get(0))
                        .and_then(|x| x.get("message"))
                        .and_then(|m| m.get("content"))
                        .and_then(|c| c.as_str())
                        .map(str::trim)
                        .unwrap_or("")
                        .to_string();
                    if !text.is_empty() {
                        return Some(text);
                    }
                }
            }
            if attempt < 2 {
                tokio::time::sleep(Duration::from_secs((attempt + 1) as u64)).await;
            }
        }
        None
    }

    /// Open or create the sessions database at the given path.
    pub fn new(db_path: &str) -> Result<Self, ToolError> {
        if let Some(parent) = std::path::Path::new(db_path).parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                ToolError::ExecutionFailed(format!("Failed to create session db directory: {}", e))
            })?;
        }
        // Waits on another process's commit or index rebuild instead of failing at once.
        let conn = Connection::open(db_path)
            .and_then(|conn| conn.busy_timeout(Duration::from_secs(30)).map(|()| conn))
            .map_err(|e| {
                ToolError::ExecutionFailed(format!("Failed to open sessions DB: {}", e))
            })?;

        // Align with session persistence schema used by the agent loop.
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS sessions (
                id TEXT PRIMARY KEY,
                model TEXT,
                platform TEXT DEFAULT 'cli',
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                title TEXT,
                message_count INTEGER DEFAULT 0,
                parent_session_id TEXT,
                model_config TEXT,
                end_reason TEXT,
                ended_at TEXT,
                rewind_count INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL,
                role TEXT NOT NULL,
                content TEXT,
                tool_call_id TEXT,
                tool_calls TEXT,
                created_at TEXT NOT NULL,
                active INTEGER NOT NULL DEFAULT 1,
                FOREIGN KEY (session_id) REFERENCES sessions(id)
            );
            CREATE INDEX IF NOT EXISTS idx_messages_session ON messages(session_id);",
        )
        .map_err(|e| {
            ToolError::ExecutionFailed(format!("Failed to ensure session schema: {}", e))
        })?;

        Self::ensure_session_compat_columns(&conn)?;
        let fts_enabled = Self::ensure_fts_schema(&conn, db_path)?;

        Ok(Self {
            conn: Mutex::new(conn),
            fts_enabled,
        })
    }

    /// Open or create the default sessions database, `sessions.db` in the
    /// home directory.
    pub fn default_path() -> Result<Self, ToolError> {
        let hermes_dir = hermes_config::hermes_home();
        std::fs::create_dir_all(&hermes_dir).map_err(|e| {
            ToolError::ExecutionFailed(format!("Failed to create {}: {}", hermes_dir.display(), e))
        })?;
        let db_path = hermes_dir.join("sessions.db");
        Self::new(db_path.to_str().unwrap_or("sessions.db"))
    }

    /// Index a message into the FTS5 table.
    pub fn index_message(
        &self,
        session_id: &str,
        role: &str,
        content: &str,
        timestamp: &str,
    ) -> Result<(), ToolError> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
        conn.execute(
            "INSERT INTO messages (session_id, role, content, created_at) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![session_id, role, content, timestamp],
        )
        .map_err(|e| ToolError::ExecutionFailed(format!("Failed to index message: {}", e)))?;
        Ok(())
    }
}

#[async_trait]
impl SessionSearchBackend for SqliteSessionSearchBackend {
    async fn search(
        &self,
        query: Option<&str>,
        role_filter: Option<&str>,
        limit: usize,
        current_session_id: Option<&str>,
    ) -> Result<String, ToolError> {
        let query = query.map(str::trim).unwrap_or("");
        let limit = limit.clamp(1, 5);

        let (tasks, sessions_searched, recent_payload, search_degraded): (
            Vec<SummaryTask>,
            usize,
            Option<Value>,
            Option<&'static str>,
        ) = {
            let conn = self
                .conn
                .lock()
                .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;

            // Recent-mode parity: no query means list recent sessions metadata.
            if query.is_empty() {
                let placeholders = HIDDEN_SESSION_SOURCES
                    .iter()
                    .map(|_| "?")
                    .collect::<Vec<_>>()
                    .join(", ");
                let sql = format!(
                    "SELECT s.id, s.title, s.platform, s.created_at, s.updated_at,
                            s.message_count, s.parent_session_id, s.model_config,
                            p.end_reason, p.ended_at
                     FROM sessions s
                     LEFT JOIN sessions p ON p.id = s.parent_session_id
                     WHERE COALESCE(s.platform, '') NOT IN ({})
                     ORDER BY s.updated_at DESC
                     LIMIT ?",
                    placeholders
                );
                let mut stmt = conn.prepare(&sql).map_err(|e| {
                    ToolError::ExecutionFailed(format!(
                        "Failed to prepare recent sessions query: {}",
                        e
                    ))
                })?;
                let mut params_values: Vec<rusqlite::types::Value> = HIDDEN_SESSION_SOURCES
                    .iter()
                    .map(|s| rusqlite::types::Value::Text((*s).to_string()))
                    .collect();
                // A compressed conversation has a row per compression but is
                // listed once, so scan as many candidates as Hermes Agent's
                // browse. shortcut: a window, as there; more recent rows of
                // one conversation than this still crowd out older ones, until
                // the query skips compressed rows that have a continuation.
                let scan_limit = limit.saturating_mul(8).max(128);
                params_values.push(rusqlite::types::Value::Integer(scan_limit as i64));
                let params = rusqlite::params_from_iter(params_values.iter());
                let rows = stmt
                    .query_map(params, |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, Option<String>>(1)?,
                            row.get::<_, Option<String>>(2)?
                                .unwrap_or_else(|| "cli".to_string()),
                            row.get::<_, String>(3)?,
                            row.get::<_, String>(4)?,
                            row.get::<_, i64>(5).unwrap_or(0),
                            row.get::<_, Option<String>>(6)?,
                            row.get::<_, Option<String>>(7)?,
                            row.get::<_, Option<String>>(8)?,
                            row.get::<_, Option<String>>(9)?,
                        ))
                    })
                    .map_err(|e| {
                        ToolError::ExecutionFailed(format!("Recent sessions query failed: {}", e))
                    })?;

                let current_lineage_root = current_session_id
                    .map(|sid| Self::logical_session_key_for_session_id(&conn, sid.trim()));
                let mut results = Vec::new();
                let mut listed = HashSet::new();
                for row in rows.flatten() {
                    let (
                        row_id,
                        _,
                        row_source,
                        row_started_at,
                        _,
                        _,
                        parent_session_id,
                        model_config,
                        parent_end_reason,
                        parent_ended_at,
                    ) = row;
                    let has_parent = parent_session_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|parent| !parent.is_empty())
                        .is_some();
                    // As in Hermes Agent's browse, a compressed conversation is
                    // listed once, at its latest row, under its live tip.
                    let root = if Self::is_compression_child(
                        model_config.as_deref(),
                        Some(&row_source),
                        parent_end_reason.as_deref(),
                    ) {
                        Self::compression_root(&conn, &row_id)
                    } else if has_parent
                        && !Self::is_branch_child(
                            parent_session_id.as_deref(),
                            model_config.as_deref(),
                            Some(&row_started_at),
                            parent_end_reason.as_deref(),
                            parent_ended_at.as_deref(),
                        )
                    {
                        continue;
                    } else {
                        row_id
                    };
                    if current_lineage_root.as_ref() == Some(&root) || !listed.insert(root.clone())
                    {
                        continue;
                    }
                    let session_id = Self::compression_tip(&conn, &root);
                    let Ok((started_at, title, source, last_active, message_count)) = conn
                        .query_row(
                            "SELECT r.created_at, COALESCE(t.title, r.title),
                                    COALESCE(t.platform, 'cli'), t.updated_at,
                                    COALESCE(t.message_count, 0)
                             FROM sessions r, sessions t
                             WHERE r.id = ?1 AND t.id = ?2",
                            rusqlite::params![root, session_id],
                            |r| {
                                Ok((
                                    r.get::<_, String>(0)?,
                                    r.get::<_, Option<String>>(1)?,
                                    r.get::<_, String>(2)?,
                                    r.get::<_, String>(3)?,
                                    r.get::<_, i64>(4)?,
                                ))
                            },
                        )
                    else {
                        continue;
                    };
                    let preview: String = conn
                        .query_row(
                            "SELECT COALESCE(content, '') FROM messages
                             WHERE session_id = ?1 AND content IS NOT NULL
                               AND active = 1
                             ORDER BY id DESC LIMIT 1",
                            rusqlite::params![session_id.clone()],
                            |r| r.get::<_, String>(0),
                        )
                        .unwrap_or_default();
                    let preview = if preview.chars().count() > 200 {
                        format!("{}…", preview.chars().take(200).collect::<String>())
                    } else {
                        preview
                    };
                    results.push(json!({
                        "session_id": session_id,
                        "title": title,
                        "source": source,
                        "started_at": started_at,
                        "last_active": last_active,
                        "message_count": message_count,
                        "preview": preview,
                    }));
                    if results.len() >= limit {
                        break;
                    }
                }
                let payload = json!({
                    "success": true,
                    "mode": "recent",
                    "results": results,
                    "count": results.len(),
                    "message": format!(
                        "Showing {} most recent sessions. Use a keyword query to search specific topics.",
                        results.len()
                    ),
                });
                (Vec::new(), 0, Some(payload), None)
            } else {
                let mut seen = HashSet::new();
                let current_lineage_root = current_session_id
                    .map(|sid| Self::logical_session_key_for_session_id(&conn, sid.trim()));
                let mut tasks = Vec::new();

                for row in Self::search_sessions_by_id(&conn, query, limit)? {
                    let visible_session_id = Self::visible_session_id_for_row(&conn, &row);
                    let logical_key = Self::logical_session_key_for_row(&conn, &row);
                    if current_lineage_root.as_ref() == Some(&logical_key) {
                        continue;
                    }
                    if !seen.insert(logical_key) {
                        continue;
                    }
                    if let Some(task) =
                        Self::load_summary_task(&conn, &visible_session_id, query, true)?
                    {
                        tasks.push(task);
                    }
                    if tasks.len() >= limit {
                        break;
                    }
                }

                let fts_available = self.fts_enabled && Self::fts_table_exists(&conn)?;
                let mut search_degraded = None;
                let fts_query = Self::sanitize_fts5_query(query);
                if tasks.len() < limit && fts_available {
                    if let Some(fts_query) = fts_query {
                        let (rows, degraded) =
                            Self::search_message_rows(&conn, query, &fts_query, role_filter)?;
                        search_degraded = degraded.then_some("fts5_corrupt");

                        for row_context in rows {
                            if tasks.len() >= limit {
                                break;
                            }
                            let resolved_session_id =
                                Self::visible_session_id_for_row(&conn, &row_context);
                            let logical_key =
                                Self::logical_session_key_for_row(&conn, &row_context);
                            if let Some(ref current_root) = current_lineage_root {
                                if &logical_key == current_root {
                                    continue;
                                }
                            }
                            if !seen.insert(logical_key) {
                                continue;
                            }
                            // Show the matched row's turns, under the session that
                            // holds them now: a compressed row's turns are no longer
                            // in its session's own transcript.
                            if let Some(mut task) =
                                Self::load_summary_task(&conn, &row_context.id, query, false)?
                            {
                                task.session_id = resolved_session_id;
                                tasks.push(task);
                            }
                        }
                    }
                } else if !fts_available {
                    search_degraded = Some("fts5_unavailable");
                }

                let searched = seen.len();
                (tasks, searched, None, search_degraded)
            }
        };

        if let Some(payload) = recent_payload {
            return Ok(payload.to_string());
        }

        let summary_client = Self::summary_client_from_env();
        let mut summaries = Vec::new();
        if let Some(summary_client) = summary_client {
            let mut join_set = JoinSet::new();
            for (idx, task) in tasks.iter().cloned().enumerate() {
                let summary_client = summary_client.clone();
                let q = query.to_string();
                join_set.spawn(async move {
                    let summary = Self::summarize_one(&summary_client, &q, &task).await;
                    (idx, task, summary)
                });
            }
            let mut ordered: Vec<Option<(SummaryTask, Option<String>)>> = vec![None; tasks.len()];
            while let Some(joined) = join_set.join_next().await {
                if let Ok((idx, task, summary)) = joined {
                    if idx < ordered.len() {
                        ordered[idx] = Some((task, summary));
                    }
                }
            }
            for item in ordered.into_iter().flatten() {
                let (task, maybe_summary) = item;
                let summary = maybe_summary.unwrap_or_else(|| {
                    let preview = if task.conversation_text.chars().count() > 500 {
                        format!(
                            "{}\n…[truncated]",
                            task.conversation_text.chars().take(500).collect::<String>()
                        )
                    } else if task.conversation_text.trim().is_empty() {
                        "No preview available.".to_string()
                    } else {
                        task.conversation_text.clone()
                    };
                    format!("[Raw preview — summarization unavailable]\n{preview}")
                });
                summaries.push(json!({
                    "session_id": task.session_id,
                    "when": task.when,
                    "source": task.source,
                    "model": task.model,
                    "summary": summary,
                }));
            }
        } else {
            for task in tasks {
                let preview = if task.conversation_text.chars().count() > 500 {
                    format!(
                        "{}\n…[truncated]",
                        task.conversation_text.chars().take(500).collect::<String>()
                    )
                } else if task.conversation_text.trim().is_empty() {
                    "No preview available.".to_string()
                } else {
                    task.conversation_text.clone()
                };
                summaries.push(json!({
                    "session_id": task.session_id,
                    "when": task.when,
                    "source": task.source,
                    "model": task.model,
                    "summary": format!("[Raw preview — summarization unavailable]\n{}", preview),
                }));
            }
        }

        let mut payload = json!({
            "success": true,
            "query": query,
            "results": summaries,
            "count": summaries.len(),
            "sessions_searched": sessions_searched,
        });
        if let Some(reason) = search_degraded {
            payload["search_degraded"] = json!(reason);
        }
        Ok(payload.to_string())
    }
}

include!("session_search/tests.rs");

#[cfg(test)]
#[path = "session_search_coverage_gen.rs"]
mod coverage_gen;
