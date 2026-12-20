use super::profile::config_error;
use hermes_core::{AgentError, Message, MessageRole, NativeMemoryCapture};
use reliquary_memory::{
    HermesCopiedAuthor, HermesCopiedEcho, HermesCopiedEchoKind, HermesCopiedMessage,
    HermesCopiedRole, HermesCopiedToolOutcome, MemoryRetentionBinding, OwnerId,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::Path;
use uuid::Uuid;

mod outbox;

pub(crate) use outbox::wake;
pub(super) use outbox::{can_retry, drain};

const MAX_ECHO_CHARS: usize = 4_096;
const MAX_ECHO_EVENTS: usize = 512;

#[derive(Deserialize, Serialize)]
struct TurnCopy {
    profile: String,
    scope: String,
    source: String,
    rel: OwnerId,
    phy: OwnerId,
    revision: String,
    messages: Vec<HermesCopiedMessage>,
    echo: Vec<HermesCopiedEcho>,
    retention: Option<MemoryRetentionBinding>,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Payload {
    Turn(TurnCopy),
    Remove {
        profile: String,
        scope: String,
        source: String,
        rel: OwnerId,
        surviving_uid: Option<String>,
        delete: bool,
    },
}

pub(super) fn schema(db: &Connection) -> Result<(), AgentError> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS reliquary_capture_sources (
            source TEXT PRIMARY KEY,
            host_session TEXT NOT NULL,
            profile TEXT NOT NULL,
            scope TEXT NOT NULL,
            rel TEXT NOT NULL,
            head TEXT,
            closed INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS reliquary_capture_events (
            id INTEGER PRIMARY KEY,
            event TEXT NOT NULL UNIQUE,
            source TEXT NOT NULL,
            rel TEXT NOT NULL,
            payload TEXT NOT NULL,
            started INTEGER NOT NULL DEFAULT 0,
            complete INTEGER NOT NULL DEFAULT 0,
            is_removal INTEGER NOT NULL DEFAULT 0,
            terminal INTEGER NOT NULL DEFAULT 0,
            import_id TEXT,
            last_uid TEXT,
            retention_request TEXT
        );
        CREATE INDEX IF NOT EXISTS reliquary_events_pending
            ON reliquary_capture_events(complete, is_removal, id);
        CREATE TABLE IF NOT EXISTS reliquary_transcript_rows (
            message_id INTEGER PRIMARY KEY,
            event TEXT NOT NULL
        );",
    )
    .map_err(config_error)
}

pub(crate) fn has_schema(db: &Connection) -> Result<bool, AgentError> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = 'reliquary_capture_sources')",
        [],
        |row| row.get(0),
    )
    .map_err(config_error)
}

/// Keep gateway writes and withdrawals on their original session even if
/// capture is disabled or the registration has since been removed.
pub fn owns_gateway_session(home: &Path, session: &str) -> Result<bool, AgentError> {
    if home
        .join(super::profile::PROFILE_FILE)
        .try_exists()
        .map_err(config_error)?
    {
        return Ok(true);
    }
    let path = home.join(crate::SessionPersistence::DB_FILENAME);
    if !path.try_exists().map_err(config_error)? {
        return Ok(false);
    }
    let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(config_error)?;
    if !has_schema(&db)? {
        return Ok(false);
    }
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM reliquary_capture_sources
                       WHERE host_session = ?1 AND closed = 0)",
        [session],
        |row| row.get(0),
    )
    .map_err(config_error)
}

fn core_owner(bytes: [u8; 16]) -> OwnerId {
    OwnerId::from_bytes(bytes)
}

pub(crate) fn commit(
    db: &Connection,
    session: &str,
    messages: &[Message],
    capture: &NativeMemoryCapture,
) -> Result<(), AgentError> {
    schema(db)?;
    let Some(window) = messages.get(capture.user_index..) else {
        return Err(config_error("committed memory source is missing"));
    };
    if window
        .first()
        .is_none_or(|row| row.role != MessageRole::User)
    {
        return Err(config_error(
            "committed memory source does not begin at its user message",
        ));
    }

    let rel = core_owner(capture.rel);
    let phy = core_owner(capture.phy);
    let (copied, echo) = copy_payload(window, capture);
    let last_uid = copied.last().map(|row| row.message_uid.clone());
    if copied.len() < 2 {
        return Ok(());
    }

    db.execute(
        "INSERT INTO reliquary_capture_sources(source, host_session, profile, scope, rel)
         VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT(source) DO NOTHING",
        params![
            capture.source_session,
            session,
            capture.profile,
            capture.scope,
            rel.to_string()
        ],
    )
    .map_err(config_error)?;
    let matches: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM reliquary_capture_sources
         WHERE source = ?1 AND host_session = ?2 AND profile = ?3 AND scope = ?4
           AND rel = ?5 AND closed = 0)",
            params![
                capture.source_session,
                session,
                capture.profile,
                capture.scope,
                rel.to_string()
            ],
            |row| row.get(0),
        )
        .map_err(config_error)?;
    if !matches {
        return Err(config_error(
            "the saved conversation's capture binding changed",
        ));
    }
    let retention = capture
        .retention
        .as_ref()
        .map(|value| MemoryRetentionBinding {
            request_id: value.request,
            owner: value.owner,
            history_generation: value.history_generation,
            phy: value.phy,
        });
    let request = retention
        .as_ref()
        .map(|value| hex::encode(value.request_id));
    let payload = serde_json::to_string(&Payload::Turn(TurnCopy {
        profile: capture.profile.clone(),
        scope: capture.scope.clone(),
        source: capture.source_session.clone(),
        rel,
        phy,
        revision: capture.turn.clone(),
        messages: copied,
        echo,
        retention,
    }))
    .map_err(config_error)?;
    db.execute(
        "INSERT INTO reliquary_capture_events(event, source, rel, payload, last_uid, retention_request)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT(event) DO NOTHING",
        params![capture.turn, capture.source_session, rel.to_string(), payload, last_uid, request],
    ).map_err(config_error)?;
    let same: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM reliquary_capture_events WHERE event = ?1 AND payload = ?2)",
        params![capture.turn, payload],
        |row| row.get(0),
    ).map_err(config_error)?;
    if !same {
        return Err(config_error("duplicate memory turn has a different source"));
    }

    db.execute(
        "INSERT OR REPLACE INTO reliquary_transcript_rows(message_id, event)
         SELECT id, ?2 FROM messages WHERE session_id = ?1 AND active = 1
         ORDER BY id LIMIT 1 OFFSET ?3",
        params![session, capture.turn, capture.user_index as i64],
    )
    .map_err(config_error)?;
    Ok(())
}

fn copy_payload(
    messages: &[Message],
    capture: &NativeMemoryCapture,
) -> (Vec<HermesCopiedMessage>, Vec<HermesCopiedEcho>) {
    let now = capture.captured_at_ns;
    let anchor = format!("{}-0", capture.turn);
    let mut rows = Vec::new();
    let mut echo = Vec::new();
    let mut round = 0u32;
    let mut calls = std::collections::BTreeMap::new();
    let mut event = |model_round, kind| {
        if echo.len() < MAX_ECHO_EVENTS {
            echo.push(HermesCopiedEcho {
                message_uid: anchor.clone(),
                sequence: echo.len() as u64 + 1,
                timestamp_ns: now,
                model_round,
                kind,
            });
        }
    };
    for (index, message) in messages.iter().enumerate() {
        let role = match message.role {
            MessageRole::User => HermesCopiedRole::User,
            MessageRole::Assistant => {
                round += 1;
                event(round, HermesCopiedEchoKind::ModelRoundStarted);
                for call in message
                    .tool_calls
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .take(32)
                {
                    let call_id = format!("r{round}-{}", calls.len());
                    calls.insert(call.id.clone(), (round, call_id.clone()));
                    event(
                        round,
                        HermesCopiedEchoKind::ToolCall {
                            call_id,
                            tool_name: clean_echo(&call.function.name),
                            redacted_arguments: clean_echo(&call.function.arguments),
                        },
                    );
                }
                event(round, HermesCopiedEchoKind::ModelRoundCompleted);
                if message
                    .tool_calls
                    .as_ref()
                    .is_some_and(|calls| !calls.is_empty())
                {
                    HermesCopiedRole::Commentary
                } else {
                    HermesCopiedRole::Assistant
                }
            }
            MessageRole::Tool => {
                if let Some((round, call_id)) = message
                    .tool_call_id
                    .as_ref()
                    .and_then(|id| calls.remove(id))
                {
                    event(
                        round,
                        HermesCopiedEchoKind::ToolResult {
                            call_id,
                            outcome: HermesCopiedToolOutcome::Succeeded,
                            redacted_result: clean_echo(message.content.as_deref().unwrap_or("")),
                        },
                    );
                }
                continue;
            }
            MessageRole::System => continue,
        };
        let Some(content) = message
            .content
            .as_deref()
            .filter(|text| !text.trim().is_empty())
        else {
            continue;
        };
        let content = if super::has_inline_data(content) {
            "[inline data omitted]".into()
        } else {
            hermes_intelligence::redact_sensitive_text(content)
        };
        rows.push(HermesCopiedMessage {
            message_uid: format!("{}-{index}", capture.turn),
            role,
            timestamp_ns: now,
            content,
            author: (index == 0).then_some(HermesCopiedAuthor {
                id: Some(super::profile::principal(&capture.profile, &capture.scope)),
                is_bot: Some(false),
            }),
        });
    }
    (rows, echo)
}

fn clean_echo(text: &str) -> String {
    let bounded: String = text.chars().take(MAX_ECHO_CHARS).collect();
    if super::has_inline_data(text) || (bounded.contains('\\') && unsafe_json_string(&bounded)) {
        return "[inline data omitted]".into();
    }
    hermes_intelligence::redact_sensitive_text(bounded)
}

// Check each quoted string before retaining the original spelling. Parsing an
// object into a map would hide earlier values when a key occurs twice.
fn unsafe_json_string(mut text: &str) -> bool {
    while let Some(start) = text.find('"') {
        let quoted = &text[start..];
        let mut strings = serde_json::Deserializer::from_str(quoted).into_iter::<String>();
        let Some(Ok(value)) = strings.next() else {
            // An invalid or truncated escape cannot be checked.
            return true;
        };
        if super::has_inline_data(&value) {
            return true;
        }
        text = &quoted[strings.byte_offset()..];
    }
    false
}

pub(crate) type SavedKeys = Vec<(Option<String>, Option<String>)>;

pub(crate) fn saved_keys(db: &Connection, session: &str) -> Result<SavedKeys, AgentError> {
    if !has_schema(db)? {
        return Ok(Vec::new());
    }
    let mut stmt = db
        .prepare(
            "SELECT m.content, r.event FROM messages m
         LEFT JOIN reliquary_transcript_rows r ON r.message_id = m.id
         WHERE m.session_id = ?1 AND m.active = 1 AND m.role = 'user' ORDER BY m.id",
        )
        .map_err(config_error)?;
    let rows = stmt
        .query_map([session], |row| Ok((row.get(0)?, row.get(1)?)))
        .map_err(config_error)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(config_error)
}

pub(crate) fn relink_keys(
    db: &Connection,
    session: &str,
    previous: SavedKeys,
) -> Result<(), AgentError> {
    if previous.iter().all(|(_, event)| event.is_none()) {
        return Ok(());
    }
    let mut stmt = db
        .prepare(
            "SELECT id, content FROM messages
         WHERE session_id = ?1 AND active = 1 AND role = 'user' ORDER BY id",
        )
        .map_err(config_error)?;
    let rows = stmt
        .query_map([session], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?))
        })
        .map_err(config_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(config_error)?;
    let count = (1..=previous.len().min(rows.len()))
        .rev()
        .find(|count| {
            previous[previous.len() - count..]
                .iter()
                .zip(&rows)
                .all(|((old, _), (_, new))| old == new)
        })
        .unwrap_or(0);
    for ((_, event), (row_id, _)) in previous[previous.len() - count..].iter().zip(&rows) {
        if let Some(event) = event {
            db.execute(
                "INSERT OR REPLACE INTO reliquary_transcript_rows(message_id, event) VALUES (?1, ?2)",
                params![row_id, event],
            ).map_err(config_error)?;
        }
    }
    db.execute(
        "DELETE FROM reliquary_transcript_rows WHERE message_id NOT IN (SELECT id FROM messages)",
        [],
    )
    .map_err(config_error)?;
    Ok(())
}

pub(crate) fn note_removal(
    db: &Connection,
    session: &str,
    rewind_from: Option<i64>,
) -> Result<(), AgentError> {
    if !has_schema(db)? {
        return Ok(());
    }
    let mut stmt = db
        .prepare(
            "SELECT source, profile, scope, rel FROM reliquary_capture_sources
         WHERE host_session = ?1 AND closed = 0",
        )
        .map_err(config_error)?;
    let sources = stmt
        .query_map([session], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })
        .map_err(config_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(config_error)?;
    for (source, profile, scope, rel) in sources {
        let first: Option<i64> = if let Some(from) = rewind_from {
            db.query_row(
                "SELECT MIN(e.id) FROM messages m
                 JOIN reliquary_transcript_rows r ON r.message_id = m.id
                 JOIN reliquary_capture_events e ON e.event = r.event
                 WHERE m.session_id = ?1 AND m.active = 1 AND m.id >= ?2 AND e.source = ?3",
                params![session, from, source],
                |row| row.get(0),
            )
            .map_err(config_error)?
        } else {
            Some(0)
        };
        let Some(first) = first else { continue };
        let surviving_uid = db
            .query_row(
                "SELECT last_uid FROM reliquary_capture_events
             WHERE source = ?1 AND id < ?2 AND terminal = 0 AND started = 1 AND last_uid IS NOT NULL
             ORDER BY id DESC LIMIT 1",
                params![source, first],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(config_error)?;
        let outcome = Payload::Remove {
            profile,
            scope,
            source: source.clone(),
            rel: rel.parse().map_err(config_error)?,
            surviving_uid,
            delete: rewind_from.is_none(),
        };
        let payload = serde_json::to_string(&outcome).map_err(config_error)?;
        db.execute(
            "UPDATE reliquary_capture_events
             SET terminal = 1, payload = '', complete = CASE WHEN started = 1 THEN complete ELSE 1 END
             WHERE source = ?1 AND id >= ?2 AND is_removal = 0",
            params![source, first],
        )
        .map_err(config_error)?;
        db.execute(
            "INSERT INTO reliquary_capture_events(event, source, rel, payload, is_removal)
             VALUES (?1, ?2, ?3, ?4, 1)",
            params![Uuid::new_v4().to_string(), source, rel, payload],
        )
        .map_err(config_error)?;
        if rewind_from.is_none() {
            db.execute(
                "UPDATE reliquary_capture_sources SET closed = 1 WHERE source = ?1",
                [source],
            )
            .map_err(config_error)?;
        }
    }
    Ok(())
}

pub(super) fn fenced(
    db: &Connection,
    owners: impl IntoIterator<Item = OwnerId>,
) -> Result<bool, AgentError> {
    if !has_schema(db)? {
        return Ok(false);
    }
    let mut query = db
        .prepare(
            "SELECT EXISTS(SELECT 1 FROM reliquary_capture_events
         WHERE rel = ?1 AND complete = 0 AND is_removal = 1)",
        )
        .map_err(config_error)?;
    for owner in owners {
        let pending = query
            .query_row([owner.to_string()], |row| row.get::<_, bool>(0))
            .map_err(config_error)?;
        if pending {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn connection(home: &Path) -> Result<Connection, AgentError> {
    let db = Connection::open(home.join(crate::SessionPersistence::DB_FILENAME))
        .map_err(config_error)?;
    db.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(config_error)?;
    schema(&db)?;
    Ok(db)
}

#[cfg(test)]
#[test]
fn native_reliquary_tool_echo_excludes_escaped_inline_data() {
    for input in [
        r#"{"data":["data:image/png;\u0020BaSe64,QUJD"]}"#,
        r#"{"data":"data:image/png\u003b\u0042ase64,QUJD","data":""}"#,
        r#"["data:image/png;\tbase64\u002cQUJD"]"#,
        r#""data:image/png;\u0062ase64,QUJD""#,
    ] {
        assert_eq!(clean_echo(input), "[inline data omitted]");
    }
    let ordinary = r#"{"path":"C:\\tmp\\file","text":"\u03bb"}"#;
    assert_eq!(clean_echo(ordinary), ordinary);
    let truncated = format!(r#"{{"text":"\u03bb{}"}}"#, "x".repeat(MAX_ECHO_CHARS));
    assert_eq!(clean_echo(&truncated), "[inline data omitted]");
    assert_eq!(clean_echo(r"C:\tmp\log"), r"C:\tmp\log");
}
