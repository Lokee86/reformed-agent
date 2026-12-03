use std::collections::BTreeMap;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
#[cfg(test)]
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use rustix::fs::{openat, statat, AtFlags, Dir, FileType, Mode, OFlags, CWD};
use serde_json::{json, Value};
use tokio::sync::{Semaphore, SemaphorePermit};

use super::super::{text, RpcError};
use super::redact::redact_text;
use super::{BUSY, NO_FOLDER};
use crate::chat::Request;

const MAX_COMPLETIONS_PROCESS: usize = 8;
const MAX_COMPLETIONS_CONN: usize = 2;

pub(super) struct Gate {
    process: Semaphore,
    per_conn: Mutex<BTreeMap<u64, usize>>,
    conn_limit: usize,
}

impl Gate {
    pub(super) const fn new(process_limit: usize, conn_limit: usize) -> Self {
        Self {
            process: Semaphore::const_new(process_limit),
            per_conn: Mutex::new(BTreeMap::new()),
            conn_limit,
        }
    }

    pub(super) fn try_acquire(&self, conn: u64) -> Result<Permit<'_>, RpcError> {
        let semaphore = self
            .process
            .try_acquire()
            .map_err(|_| (BUSY, "busy".into()))?;
        let mut counts = self.per_conn.lock().unwrap_or_else(|e| e.into_inner());
        let mine = counts.get(&conn).copied().unwrap_or(0);
        if mine >= self.conn_limit {
            return Err((BUSY, "busy".into()));
        }
        counts.insert(conn, mine + 1);
        Ok(Permit {
            _semaphore: semaphore,
            gate: self,
            conn,
        })
    }
}

pub(super) struct Permit<'a> {
    _semaphore: SemaphorePermit<'a>,
    gate: &'a Gate,
    conn: u64,
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        let mut counts = self.gate.per_conn.lock().unwrap_or_else(|e| e.into_inner());
        match counts.get_mut(&self.conn) {
            Some(count) if *count > 1 => *count -= 1,
            _ => {
                counts.remove(&self.conn);
            }
        }
    }
}

pub(super) static COMPLETE_GATE: Gate = Gate::new(MAX_COMPLETIONS_PROCESS, MAX_COMPLETIONS_CONN);

struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Opens the gateway's working directory directly as a descriptor so pathname swaps cannot
/// redirect completion outside the working directory.
fn open_cwd() -> Result<OwnedFd, RpcError> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    openat(CWD, ".", flags, Mode::empty())
        .ok()
        .ok_or((NO_FOLDER, "working folder unavailable".into()))
}

/// Opens `root` as a directory descriptor without following a final symlink.
#[cfg(test)]
pub(super) fn open_root(root: &Path) -> Option<OwnedFd> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    openat(CWD, root, flags, Mode::empty()).ok()
}

/// `complete.path {word, session_id?, cwd?}`: completions under the session's folder. The
/// client's `cwd` is not used: the folder is the session's.
pub(in crate::chat::host) async fn complete_path(req: Request) -> Result<Value, RpcError> {
    let word = text(&req.params, "word", 1024)?.to_string();
    if word.is_empty() {
        return Ok(json!({"items": []}));
    }
    tokio::task::yield_now().await;
    let permit = COMPLETE_GATE.try_acquire(req.conn.id)?;
    let cancel = Arc::new(AtomicBool::new(false));
    let _guard = CancelOnDrop(Arc::clone(&cancel));
    let items = tokio::task::spawn_blocking(move || -> Result<Vec<Value>, RpcError> {
        let _permit = permit;
        let root = open_cwd()?;
        Ok(items_in_cancellable(root.as_fd(), &word, &cancel))
    })
    .await
    .unwrap_or(Ok(Vec::new()))?;
    Ok(json!({"items": items}))
}

const AT_HINTS: &[(&str, &str)] = &[
    ("@diff", "git diff"),
    ("@staged", "staged diff"),
    ("@file:", "attach file"),
    ("@folder:", "attach folder"),
    ("@url:", "fetch url"),
    ("@git:", "git log"),
];
const SKIPPED_IN_CONTEXT: &[&str] = &[".git", "node_modules", "target", "__pycache__", ".venv"];
const MAX_ITEMS: usize = 30;
const MAX_ENTRIES: usize = 5000;

fn item(text: String, meta: &str, display: String) -> Value {
    json!({"text": text, "display": display, "meta": meta})
}

/// Splits `query` into `(tag, path)` for `@` context queries, refusing unknown tags.
fn split_tag(context: bool, query: &str) -> Option<(&str, &str)> {
    if !context {
        return Some(("", query));
    }
    let (tag, path) = match query.split_once(':') {
        Some((tag @ ("file" | "folder"), path)) => (tag, path),
        Some(_) => return None,
        None if matches!(query, "file" | "folder") => (query, ""),
        None => ("", query),
    };
    // `@/foo` means foo from here, as upstream reads it when no such absolute path exists.
    Some((tag, path.trim_start_matches('/')))
}

/// Splits `query` into `(tag, folder parts, typed prefix)`, refusing paths outside `root`.
fn parse_word(context: bool, query: &str) -> Option<(&str, Vec<&str>, &str)> {
    let (tag, path) = split_tag(context, query)?;
    if path.starts_with(['/', '~', '\\'])
        || path.as_bytes().get(1) == Some(&b':')
        || path.contains('\\')
    {
        return None;
    }
    let (folder, typed) = path.rsplit_once('/').unwrap_or(("", path));
    let mut parts = Vec::new();
    for part in folder.split('/') {
        match part {
            "" | "." => {}
            ".." => return None,
            part => parts.push(part),
        }
    }
    Some((tag, parts, typed))
}

/// Upstream's listing (`_dir_listing_items`) confined to the pinned `root` descriptor: a word
/// naming an absolute path, `~`, a drive or a `..` component lists nothing, and each folder on
/// the way is opened from its parent's handle without following a link.
#[cfg(test)]
pub(super) fn items_in(root: BorrowedFd<'_>, word: &str) -> Vec<Value> {
    items_in_cancellable(root, word, &AtomicBool::new(false))
}

fn include_entry(
    name: &str,
    is_dir: bool,
    typed: &str,
    typed_lower: &str,
    context: bool,
    tag: &str,
) -> bool {
    name.to_lowercase().starts_with(typed_lower)
        && (!name.starts_with('.') || typed.starts_with('.'))
        && !(context && SKIPPED_IN_CONTEXT.contains(&name))
        && (tag.is_empty() || (tag == "folder") == is_dir)
}

pub(super) fn items_in_cancellable(
    root: BorrowedFd<'_>,
    word: &str,
    cancel: &AtomicBool,
) -> Vec<Value> {
    let context = word.starts_with('@');
    let query = if context { &word[1..] } else { word };
    if context && query.is_empty() {
        return AT_HINTS
            .iter()
            .map(|(text, meta)| item((*text).into(), meta, (*text).into()))
            .collect();
    }
    let Some((tag, parts, typed)) = parse_word(context, query) else {
        return Vec::new();
    };
    let Some(entries) = list(root, &parts, cancel) else {
        return Vec::new();
    };
    let typed_lower = typed.to_lowercase();
    let mut items = Vec::new();
    for (name, is_dir) in entries {
        if !include_entry(&name, is_dir, typed, &typed_lower, context, tag) {
            continue;
        }
        let Some(entry) = entry_item(word, context, tag, &parts, &name, is_dir) else {
            continue;
        };
        items.push(entry);
        if items.len() >= MAX_ITEMS {
            break;
        }
    }
    items
}

/// True when command output would show `shown` changed: a name holding what looks like a
/// credential.
fn redacts(shown: &str) -> bool {
    redact_text(shown.as_bytes()) != shown
}

/// The item for `name`, or `None` when its text or display would be redacted in command output:
/// a masked path would not complete, so the item is withheld.
fn entry_item(
    word: &str,
    context: bool,
    tag: &str,
    parts: &[&str],
    name: &str,
    is_dir: bool,
) -> Option<Value> {
    let suffix = if is_dir { "/" } else { "" };
    let rel = parts
        .iter()
        .copied()
        .chain([name])
        .collect::<Vec<_>>()
        .join("/");
    let text = if context {
        let tag = match (tag, is_dir) {
            ("", true) => "folder",
            ("", false) => "file",
            (tag, _) => tag,
        };
        format!("@{tag}:{rel}{suffix}")
    } else {
        let dot = if word.starts_with("./") { "./" } else { "" };
        format!("{dot}{rel}{suffix}")
    };
    let display = format!("{name}{suffix}");
    if redacts(&text) || redacts(&display) {
        return None;
    }
    Some(item(text, if is_dir { "dir" } else { "" }, display))
}

/// The sorted `(name, is_dir)` entries of `root/parts…`, starting from the already-pinned
/// `root` descriptor and opening each part with `O_NOFOLLOW`, so a link anywhere on the way
/// lists nothing. A link inside the folder is listed as a plain entry and not followed.
fn list(root: BorrowedFd<'_>, parts: &[&str], cancel: &AtomicBool) -> Option<Vec<(String, bool)>> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let mut dir = openat(root, ".", flags, Mode::empty()).ok()?;
    for part in parts {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        dir = openat(&dir, *part, flags | OFlags::NOFOLLOW, Mode::empty()).ok()?;
    }
    read_dir_entries(&dir, cancel, &mut || {})
}

pub(super) fn read_dir_entries(
    dir: &OwnedFd,
    cancel: &AtomicBool,
    on_entry: &mut impl FnMut(),
) -> Option<Vec<(String, bool)>> {
    let mut entries = Vec::new();
    let reader = Dir::read_from(dir).ok()?;
    for entry in reader.take(MAX_ENTRIES) {
        on_entry();
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let Ok(entry) = entry else { break };
        let Ok(name) = entry.file_name().to_str() else {
            continue;
        };
        if name == "." || name == ".." {
            continue;
        }
        #[allow(clippy::unnecessary_cast, reason = "st_mode is u16 on macOS")]
        let is_dir = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW).is_ok_and(|stat| {
            FileType::from_raw_mode(stat.st_mode as rustix::fs::RawMode) == FileType::Directory
        });
        entries.push((name.to_string(), is_dir));
    }
    entries.sort();
    Some(entries)
}
