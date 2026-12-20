//! `session.list`: the stored sessions of the served home for a sidebar or picker, newest start
//! first, a page at a time. Each entry is `{id, title, preview, started_at, updated_at,
//! message_count, source}` and the reply is `{sessions, next_offset}`, where `next_offset` is
//! null on the last page. The terminal UI's `SessionListItem` (`ui-tui/src/gatewayTypes.ts`)
//! needs `id`, `message_count`, `preview`, `started_at` (seconds since the epoch) and `title`;
//! `title` is empty when a session has none, `source` is empty when its platform is unknown,
//! and `updated_at` and `next_offset` are extras. A stored title or source may come from an
//! import or another writer, so each leaves cleaned as a preview is (a title cut at 100
//! characters); the store keeps what was written.
//!
//! `preview` is message text: the start of the session's first user message (at most 120
//! characters; control characters and zero-width or direction-override ones dropped, as a
//! title's are; line and paragraph separators and white space collapsed to one space), the one
//! place a message leaves through this method.
//!
//! A compressed conversation is one entry, its live session: the rows that hold the turns a
//! compression replaced are not listed, as upstream lists a compression chain once.
//!
//! Who may list: every connection that passed the gateway's credential and `Origin` checks, the
//! same as for the other session methods, wherever its client is (this machine, a Webapp
//! browser or a remote one); there is no per-origin rule. A client can therefore list the id,
//! title, source and preview of every session in the served home whose id this gateway can
//! open (a messaging conversation's `platform:chat` key is not such an id), tool runs aside,
//! where before it needed a session's id to read anything of it.
//!
//! Differences from upstream at `ae2a81cc`, whose `limit` defaults to 20: a `limit` above 200
//! is clamped to 200 (the picker asks for 200) and a `limit` or `offset` that is not a count
//! is refused (4000); an `offset` pages, as this store keeps no cursor; sessions the tools ran
//! are left out.
//!
//! A restricted caller pages through allowed rows only. This can scan the catalogue in
//! bounded chunks, keeping at most one output page. An unrestricted caller uses one query
//! on `sessions.db`, which sorts the session rows and reads `offset + limit + 1`
//! of them; the preview is read for the rows of the page only, by an index lookup on the
//! session and a scan of that session's rows up to its first user message, so no call reads
//! every transcript. A home with thousands of sessions costs a sort of that many short rows,
//! and a deep page a little more than the first. A session whose row cannot be decoded, whose id
//! could not name a session or whose times are not times is left out of its page and still
//! counted in `next_offset`; a read that fails is refused (5000), never answered as a shorter
//! list. The order is the stored start text, so a start time written with another offset than
//! the store's own writers use (only an import does) can sit well away from its place by
//! instant, the newest of several even sorting last. Offsets drift: a session started between 2
//! page reads repeats the last entry of the earlier page, and one deleted skips an entry.

use std::path::Path;

use hermes_agent::{SessionListing, SessionPersistence};
use serde_json::{json, Map, Value};

use super::history::{visible_words, MAX_TITLE_CHARS};
use super::{valid_session_id, Handler, Request, RpcError, INVALID_PARAMS};

pub(super) const METHODS: &[(&str, Handler)] = &[
    ("session.list", |r| Box::pin(list(r))),
    ("session.most_recent", |r| Box::pin(most_recent(r))),
];

async fn read_sessions(
    method: &'static str,
    read: impl FnOnce() -> Result<Value, RpcError> + Send + 'static,
) -> Result<Value, RpcError> {
    tokio::task::spawn_blocking(read)
        .await
        .map_err(|_| (READ_FAILED, format!("{method} stopped unexpectedly")))?
}

async fn most_recent(req: Request) -> Result<Value, RpcError> {
    tokio::task::yield_now().await;
    let Request { chat, conn, .. } = req;
    read_sessions("session.most_recent", move || {
        let allowed = conn.auth_gate.caller().allowed_sessions.as_ref();
        let id = SessionPersistence::new(chat.home())
            .most_recent_interactive_session(|id| {
                valid_session_id(id) && allowed.is_none_or(|ids| ids.contains(id))
            })
            .map_err(|_| {
                (
                    READ_FAILED,
                    "the sessions database cannot be read".to_string(),
                )
            })?;
        Ok(json!({"session_id": id}))
    })
    .await
}

/// Upstream's code for a read that stopped unexpectedly or a store that cannot be read.
const READ_FAILED: i64 = 5000;
const DEFAULT_LIMIT: usize = 20;
const MAX_LIMIT: usize = 200;

async fn list(req: Request) -> Result<Value, RpcError> {
    // A request answered busy is dropped after this first poll, and a task spawned before it
    // would outlive it (`Handler`): start nothing until the handler has yielded.
    tokio::task::yield_now().await;
    let Request {
        chat, conn, params, ..
    } = req;
    let gate = conn.auth_gate;
    let limit = count(&params, "limit", DEFAULT_LIMIT, 1, "a positive integer")?.min(MAX_LIMIT);
    let offset = count(&params, "offset", 0, 0, "a non-negative integer")?;
    read_sessions("session.list", move || {
        page(
            chat.home(),
            limit,
            offset,
            gate.caller().allowed_sessions.as_ref(),
        )
    })
    .await
}

/// A count parameter: absent or null is `default`; anything else must be an integer of at
/// least `least`.
fn count(
    params: &Map<String, Value>,
    key: &str,
    default: usize,
    least: u64,
    what: &str,
) -> Result<usize, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => value
            .as_u64()
            .filter(|n| *n >= least)
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| (INVALID_PARAMS, format!("{key} must be {what}"))),
    }
}

fn page(
    home: &Path,
    limit: usize,
    offset: usize,
    allowed_sessions: Option<&std::collections::BTreeSet<String>>,
) -> Result<Value, RpcError> {
    let store = SessionPersistence::new(home);
    let Some(allowed) = allowed_sessions else {
        let page = store.list_session_page(limit, offset).map_err(|error| {
            tracing::warn!("the sessions database was not listed: {error}");
            (READ_FAILED, "the sessions database cannot be read".into())
        })?;
        let sessions: Vec<Value> = page.sessions.into_iter().filter_map(entry).collect();
        return Ok(json!({"sessions": sessions, "next_offset": page.next_offset}));
    };

    // Session-scoped callers paginate strictly over authorized rows so unauthorized
    // sessions cannot leak through `next_offset` or create misleading empty pages.
    let mut sessions = Vec::new();
    if offset >= allowed.len() {
        return Ok(json!({"sessions": [], "next_offset": null}));
    }
    let mut skip = offset;
    let mut db_offset = 0usize;
    loop {
        let chunk = store
            .list_session_page(MAX_LIMIT, db_offset)
            .map_err(|error| {
                tracing::warn!("the sessions database was not listed: {error}");
                (READ_FAILED, "the sessions database cannot be read".into())
            })?;
        for item in chunk
            .sessions
            .into_iter()
            .filter(|s| allowed.contains(&s.id))
            .filter_map(entry)
        {
            if skip > 0 {
                skip -= 1;
            } else if sessions.len() == limit {
                return Ok(json!({"sessions": sessions, "next_offset": offset + limit}));
            } else {
                sessions.push(item);
            }
        }
        match chunk.next_offset {
            Some(next) if next > db_offset => db_offset = next,
            _ => break,
        }
    }
    Ok(json!({"sessions": sessions, "next_offset": null}))
}

/// One session's entry; `None` for a row that is not one a client can open.
fn entry(session: SessionListing) -> Option<Value> {
    let seconds = |text: &str| hermes_core::time::parse_rfc3339(text).map(|t| t.as_second());
    let (started, updated) = (seconds(&session.created_at)?, seconds(&session.updated_at)?);
    if !valid_session_id(&session.id) {
        return None;
    }
    Some(json!({
        "id": session.id,
        "title": visible_words(&session.title.unwrap_or_default())
            .chars()
            .take(MAX_TITLE_CHARS)
            .collect::<String>(),
        // A title drops these as upstream's does; in a message they break a line.
        "preview": visible_words(&session.preview.replace(['\u{2028}', '\u{2029}'], " ")),
        "started_at": started,
        "updated_at": updated,
        "message_count": session.message_count,
        "source": visible_words(&session.platform.unwrap_or_default()),
    }))
}

#[cfg(test)]
#[path = "session_list_tests.rs"]
mod tests;
