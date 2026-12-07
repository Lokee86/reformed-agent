use super::profile::{config_error, Profile, Scope};
use hermes_core::{AgentError, Message, MessageRole, NativeMemoryCapture};
use reliquary_memory::{
    HermesCopiedAuthor, HermesCopiedEcho, HermesCopiedEchoKind, HermesCopiedMessage,
    HermesCopiedRole, HermesCopiedSnapshot, HermesCopiedToolOutcome, HermesCopyScope,
    HermesCopySourceChange, MemoryRetentionBinding, NativeImportPlan, NativeImportState, OwnerId,
    ProcessOptions,
};
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};
use uuid::Uuid;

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
        let content = if content.contains(";base64,") {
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
    if text.contains(";base64,") {
        return "[inline data omitted]".into();
    }
    let bounded: String = text.chars().take(MAX_ECHO_CHARS).collect();
    hermes_intelligence::redact_sensitive_text(bounded)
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
             SET terminal = 1, complete = CASE WHEN started = 1 THEN complete ELSE 1 END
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

fn head(db: &Connection, source: &str) -> Result<Option<[u8; 32]>, AgentError> {
    let digest: Option<String> = db
        .query_row(
            "SELECT head FROM reliquary_capture_sources WHERE source = ?1",
            [source],
            |row| row.get(0),
        )
        .map_err(config_error)?;
    digest
        .map(|hex| {
            let mut digest = [0; 32];
            hex::decode_to_slice(hex, &mut digest).map_err(config_error)?;
            Ok(digest)
        })
        .transpose()
}

fn advance(db: &Connection, source: &str, digest: Option<[u8; 32]>) -> Result<(), AgentError> {
    db.execute(
        "UPDATE reliquary_capture_sources SET head = ?2 WHERE source = ?1",
        params![source, digest.map(hex::encode)],
    )
    .map_err(config_error)?;
    Ok(())
}

pub(super) fn can_retry(
    profile: &Profile,
    owner: OwnerId,
    import_id: &str,
) -> Result<bool, AgentError> {
    let db = connection(&profile.home)?;
    if fenced(&db, [owner])? {
        return Ok(false);
    }
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM reliquary_capture_events
         WHERE rel = ?1 AND import_id = ?2 AND terminal = 0 AND complete = 0)",
        params![owner.to_string(), import_id],
        |row| row.get(0),
    )
    .map_err(config_error)
}

struct PendingEvent {
    id: i64,
    event: String,
    owner: String,
    payload: Payload,
    import_id: Option<String>,
}

fn next_event(
    db: &Connection,
    enabled: bool,
    deferred: &BTreeSet<String>,
) -> Result<Option<PendingEvent>, AgentError> {
    let mut statement = db
        .prepare(
            "SELECT id, event, rel, payload, import_id FROM reliquary_capture_events
         WHERE complete = 0 AND (is_removal = 1 OR (?1 AND terminal = 0))
         ORDER BY is_removal DESC, id",
        )
        .map_err(config_error)?;
    let mut rows = statement.query([enabled]).map_err(config_error)?;
    while let Some(row) = rows.next().map_err(config_error)? {
        let owner: String = row.get(2).map_err(config_error)?;
        if deferred.contains(&owner) {
            continue;
        }
        let payload: String = row.get(3).map_err(config_error)?;
        return Ok(Some(PendingEvent {
            id: row.get(0).map_err(config_error)?,
            event: row.get(1).map_err(config_error)?,
            owner,
            payload: serde_json::from_str(&payload).map_err(config_error)?,
            import_id: row.get(4).map_err(config_error)?,
        }));
    }
    Ok(None)
}

pub(super) fn drain(profile: &Profile) -> Result<(), AgentError> {
    let _work = profile
        .writer
        .lock()
        .map_err(|_| config_error("capture worker unavailable"))?;
    let mut db = connection(&profile.home)?;
    let mut deferred = BTreeSet::new();
    let mut error = None;
    loop {
        profile.check_current()?;
        let tx = db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(config_error)?;
        let Some(pending) = next_event(&tx, profile.capture_enabled(), &deferred)? else {
            return error.map_or(Ok(()), Err);
        };
        let owner = pending.owner.clone();
        match apply_event(profile, tx, pending) {
            Ok(true) => {}
            Ok(false) => {
                deferred.insert(owner);
            }
            Err(failure) => {
                deferred.insert(owner);
                error.get_or_insert(failure);
            }
        }
    }
}

fn apply_event(
    profile: &Profile,
    tx: Transaction<'_>,
    pending: PendingEvent,
) -> Result<bool, AgentError> {
    let PendingEvent {
        id,
        event,
        payload,
        import_id,
        ..
    } = pending;
    match payload {
        Payload::Remove {
            profile: owner_profile,
            scope,
            source,
            rel,
            surviving_uid,
            delete,
        } => {
            let bound = profile
                .scope(&scope)
                .filter(|s| s.rel == rel)
                .ok_or_else(|| config_error("source change awaits its original owner"))?;
            if owner_profile != profile.settings.profile_id.to_string() {
                return Err(config_error("source change belongs to a different profile"));
            }
            // An accepted epoch must close before Core can publish a copied-source change.
            let open = tx
                .query_row(
                    "SELECT id, import_id FROM reliquary_capture_events
                 WHERE rel = ?1 AND started = 1 AND complete = 0 AND import_id IS NOT NULL
                 ORDER BY id LIMIT 1",
                    [rel.to_string()],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
                )
                .optional()
                .map_err(config_error)?;
            if let Some((capture, import)) = open {
                tx.commit().map_err(config_error)?;
                if !finish_import(profile, &bound, &import, true)? {
                    return Ok(false);
                }
                connection(&profile.home)?
                    .execute(
                        "UPDATE reliquary_capture_events SET complete = 1 WHERE id = ?1",
                        [capture],
                    )
                    .map_err(config_error)?;
                return Ok(true);
            }
            if let Some(previous) = head(&tx, &source)? {
                let source_scope =
                    HermesCopyScope::new(owner_profile, source.clone()).map_err(config_error)?;
                let change = if delete {
                    HermesCopySourceChange::Delete
                } else {
                    HermesCopySourceChange::Rewind {
                        last_surviving_message_uid: surviving_uid,
                    }
                };
                let receipt = bound
                    .instance
                    .apply_hermes_copy_source_change(rel, &source_scope, previous, &event, change)
                    .map_err(config_error)?;
                advance(&tx, &source, receipt.resulting_head_sha256)?;
            }
            tx.execute(
                "UPDATE reliquary_capture_events SET complete = 1 WHERE id = ?1",
                [id],
            )
            .map_err(config_error)?;
        }
        Payload::Turn(copy) => {
            let bound = profile
                .scope(&copy.scope)
                .filter(|s| s.rel == copy.rel && s.phy == copy.phy)
                .ok_or_else(|| config_error("saved source awaits its original owners"))?;
            if copy.profile != profile.settings.profile_id.to_string() {
                return Err(config_error("saved source belongs to a different profile"));
            }
            if let Some(import) = import_id {
                // Keep host session transactions short while model work runs.
                tx.commit().map_err(config_error)?;
                if !finish_import(profile, &bound, &import, false)? {
                    return Ok(false);
                }
                let db = connection(&profile.home)?;
                if let Some(runtime) = &profile.runtime {
                    if !fenced(&db, [copy.rel])? {
                        bound
                            .instance
                            .publish_archive_vectors(copy.rel, runtime, None)
                            .map_err(config_error)?;
                    }
                }
                db.execute(
                    "UPDATE reliquary_capture_events SET complete = 1 WHERE id = ?1",
                    [id],
                )
                .map_err(config_error)?;
                return Ok(true);
            }
            if profile.runtime.is_none() {
                return Ok(false);
            }
            let author_uid = copy
                .messages
                .first()
                .ok_or_else(|| config_error("copied turn is empty"))?
                .message_uid
                .clone();
            let snapshot = HermesCopiedSnapshot {
                scope: HermesCopyScope::new(copy.profile, copy.source.clone())
                    .map_err(config_error)?,
                branch_id: None,
                source_revision: Some(copy.revision),
                messages: copy.messages,
            };
            let plan = match head(&tx, &copy.source)? {
                Some(previous) => NativeImportPlan::from_hermes_copy_extension_with_echo(
                    snapshot, previous, copy.echo,
                ),
                None => NativeImportPlan::from_hermes_copy_with_echo(snapshot, copy.echo),
            }
            .map_err(config_error)?
            .bind_hermes_live_source(copy.phy, Some(author_uid.clone()))
            .map_err(config_error)?;
            let plan = match copy.retention {
                Some(retention) => plan
                    .bind_memory_retention(retention, author_uid)
                    .map_err(config_error)?,
                None => plan,
            };
            let staged = bound
                .instance
                .stage_native_import(copy.rel, plan)
                .map_err(config_error)?;
            advance(&tx, &copy.source, Some(staged.source_sha256))?;
            tx.execute(
                "UPDATE reliquary_capture_events SET import_id = ?2, started = 1 WHERE id = ?1",
                params![id, staged.import_id],
            )
            .map_err(config_error)?;
        }
    }
    tx.commit().map_err(config_error)?;
    Ok(true)
}

fn finish_import(
    profile: &Profile,
    scope: &Scope,
    import: &str,
    before_removal: bool,
) -> Result<bool, AgentError> {
    let status = || {
        scope
            .instance
            .native_import_status(scope.rel, import)
            .map_err(config_error)?
            .map(|status| status.state)
            .ok_or_else(|| config_error("capture receipt is missing"))
    };
    if status()? == NativeImportState::Completed {
        return Ok(true);
    }
    let Some(runtime) = &profile.runtime else {
        return Ok(false);
    };
    if !profile.capture_enabled() {
        return Ok(false);
    }
    let gate = super::commands::controls(profile, scope);
    if !before_removal
        && !gate
            .permits_dispatch(&scope.instance, scope.rel, |target| {
                super::commands::check_retry_source(profile, scope, target)
            })
            .map_err(config_error)?
    {
        return Ok(false);
    }
    let destination = scope
        .instance
        .copied_import_destination(scope.rel, import)
        .map_err(config_error)?;
    let job = scope
        .instance
        .start_processing(
            scope.rel,
            runtime,
            ProcessOptions {
                import_id: Some(import.to_owned()),
                destination,
                ..ProcessOptions::default()
            },
        )
        .map_err(config_error)?;
    let db = connection(&profile.home)?;
    while !job.is_finished() {
        if !profile.capture_enabled()
            || profile.check_current().is_err()
            || (!before_removal && fenced(&db, [scope.rel]).unwrap_or(true))
        {
            job.request_stop();
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    job.join().map_err(config_error)?;
    Ok(status()? == NativeImportState::Completed)
}

static WORKERS: OnceLock<Mutex<BTreeMap<PathBuf, bool>>> = OnceLock::new();

/// The worker resumes from the committed queue after a process exit.
pub(crate) fn wake(home: PathBuf) {
    let Ok(home) = home.canonicalize() else {
        return;
    };
    if !home.join("reliquary.json").is_file() {
        return;
    }
    let workers = WORKERS.get_or_init(|| Mutex::new(BTreeMap::new()));
    {
        let Ok(mut state) = workers.lock() else {
            return;
        };
        if let Some(queued) = state.get_mut(&home) {
            *queued = true;
            return;
        }
        state.insert(home.clone(), false);
    }
    let worker_home = home.clone();
    let started = std::thread::Builder::new()
        .name("reliquary-capture".into())
        .spawn(move || loop {
            if let Err(error) = Profile::load(&worker_home, false)
                .and_then(|profile| profile.map(|profile| drain(&profile)).transpose())
            {
                tracing::debug!(error = %error, "Reliquary capture processing deferred");
            }
            let Ok(mut state) = workers.lock() else {
                return;
            };
            if state.insert(worker_home.clone(), false) != Some(true) {
                state.remove(&worker_home);
                return;
            }
        });
    if started.is_err() {
        if let Ok(mut state) = workers.lock() {
            state.remove(&home);
        }
        tracing::warn!("Reliquary capture worker could not start");
    }
}
