//! Drain committed capture events into Reliquary outside the host save path.
use super::{connection, fenced, Payload};
use crate::native_reliquary::{
    commands,
    profile::{config_error, Profile, Scope},
};
use hermes_core::AgentError;
use reliquary_memory::{
    HermesCopiedSnapshot, HermesCopyScope, HermesCopySourceChange, NativeImportPlan,
    NativeImportState, OwnerId, ProcessOptions,
};
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{Mutex, OnceLock},
};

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

pub(in crate::native_reliquary) fn can_retry(
    profile: &Profile,
    owner: OwnerId,
    import_id: &str,
) -> Result<bool, AgentError> {
    // Core validates the exact held episode and revision. A withdrawal fences
    // reads, but cannot be published until the already accepted import closes.
    connection(&profile.home)?
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM reliquary_capture_events
         WHERE rel = ?1 AND import_id = ?2 AND started = 1 AND complete = 0 AND is_removal = 0)",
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

pub(in crate::native_reliquary) fn drain(profile: &Profile) -> Result<(), AgentError> {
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
    let gate = commands::controls(profile, scope);
    if !gate
        .permits_dispatch(&scope.instance, scope.rel, |target| {
            commands::check_retry_source(profile, scope, target)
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

#[cfg(test)]
#[test]
fn native_reliquary_wakes_coalesce_for_the_same_mounted_home() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    wake(home.join("missing"));
    wake(home.clone());
    let workers = WORKERS.get_or_init(|| Mutex::new(BTreeMap::new()));
    assert!(!workers.lock().unwrap().contains_key(&home));
    crate::native_reliquary::enroll(&home, None, None).unwrap();
    workers.lock().unwrap().insert(home.clone(), false);
    wake(home.clone());
    wake(home.join("."));
    let queued = workers.lock().unwrap().remove(&home);
    assert_eq!(queued, Some(true));
}
