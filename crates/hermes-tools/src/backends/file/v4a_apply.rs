//! V4A patches for the `patch` tool: which shape a call carries, the write
//! guard every named path meets, and an all-or-nothing local apply.

use std::collections::{btree_map::Entry, BTreeMap};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use hermes_core::ToolError;
use serde_json::{json, Value};

mod plan;

use super::LocalPatchBackend;
use crate::credential_guard::{local_write_path, CredentialGuard};
use crate::tools::file::{file_edit_lock, PatchBackend};
use crate::v4a_patch::{
    hunk_to_search_replace, parse_v4a_patch, Hunk, OperationType, PatchOperation,
};
use plan::{order_commits, validate_plan};

pub(crate) const PATCH_SHAPE_ERROR: &str = "patch takes one of two shapes: path + old_string + \
     new_string (find-and-replace), or patch alone (a V4A '*** Begin Patch' ... '*** End Patch' \
     body). Send one and leave the other's fields out.";

fn text<'a>(params: &'a Value, key: &str) -> Option<&'a str> {
    params.get(key)?.as_str()
}

/// The V4A body a `patch` call carries, or None for find-and-replace. Models
/// that fill every field send unused ones empty, so only a non-empty value
/// signals a shape; `mode` only settles a call that carries both.
pub(crate) fn v4a_body(params: &Value) -> Result<Option<&str>, ToolError> {
    let body = text(params, "patch").filter(|body| !body.trim().is_empty());
    let replace = ["path", "old_string"]
        .iter()
        .any(|key| text(params, key).is_some_and(|value| !value.is_empty()));
    match (body, replace, text(params, "mode")) {
        (Some(body), false, _) | (Some(body), true, Some("patch")) => Ok(Some(body)),
        (Some(_), true, Some("replace")) | (None, _, _) => Ok(None),
        (Some(_), true, _) => Err(ToolError::InvalidParams(PATCH_SHAPE_ERROR.into())),
    }
}

/// Runs a V4A `patch` call. Every path the patch names meets the write guard
/// before the backend sees any of it, so one refused path refuses the patch.
pub(crate) async fn execute(
    backend: &dyn PatchBackend,
    params: &Value,
    body: &str,
) -> Result<String, ToolError> {
    let (mut operations, error) = parse_v4a_patch(body);
    if let Some(error) = error {
        return Err(ToolError::InvalidParams(error));
    }
    guard(&mut operations)?;

    let mut warnings = Vec::new();
    let mut tracked = Vec::new();
    // Collected first: a borrowing iterator held across an await makes the future not Send.
    let paths: Vec<String> = operations
        .iter()
        .flat_map(|op| std::iter::once(op.file_path.clone()).chain(op.new_path.clone()))
        .collect();
    for path in paths {
        if let Some(file) = crate::file_state::tracked_file(&path).await {
            warnings.extend(crate::file_state::patch_warning(params, &path, &file).await);
            tracked.push((path, file));
        }
    }
    let mut written = Vec::new();
    let reply = backend.apply_v4a(&operations, &mut written).await;
    // Also after a failure part-way: the files it changed are the session's own edits.
    for (path, file) in &tracked {
        if written.contains(path) {
            crate::file_state::note_patch(params, file).await;
        }
    }
    Ok(std::iter::once(reply?)
        .chain(warnings)
        .collect::<Vec<_>>()
        .join("\n\n"))
}

/// Puts every path the operations name through the write guard, as the
/// absolute path it judged.
fn guard(operations: &mut [PatchOperation]) -> Result<(), ToolError> {
    for op in operations {
        let added = added_text(op);
        op.file_path = guarded_path(&op.file_path, &added)?;
        if let Some(new_path) = &mut op.new_path {
            *new_path = guarded_path(new_path, &added)?;
        }
    }
    Ok(())
}

fn is_directory_like_path(path: &str) -> bool {
    path.ends_with('/')
        || path.ends_with('\\')
        || path.ends_with("/.")
        || path.ends_with("\\.")
        || Path::new(path).file_name().is_none()
}

/// The absolute path a header names, once the write guard allows it. Header
/// paths come from patch content, so `..` is refused outright, in either
/// separator and after a Windows drive (`C:..\x`).
fn guarded_path(path: &str, content: &str) -> Result<String, ToolError> {
    let parts = PathBuf::from(path.replace('\\', "/"));
    if parts.components().any(|part| part == Component::ParentDir) {
        return Err(ToolError::InvalidParams(format!(
            "V4A patch header contains '..' traversal: '{path}'. Use a path without '..'."
        )));
    }
    if is_directory_like_path(path) {
        return Err(ToolError::InvalidParams(format!(
            "V4A patch header names a directory, not a file: '{path}'"
        )));
    }
    let absolute = local_write_path(Path::new(path)).unwrap_or_else(|| PathBuf::from(path));
    CredentialGuard::new().check_write_access(&absolute, content)?;
    absolute.to_str().map(str::to_owned).ok_or_else(|| {
        ToolError::InvalidParams(format!(
            "Invalid path '{}': it is not valid UTF-8",
            absolute.display()
        ))
    })
}

/// The text an operation writes: its added lines.
fn added_text(op: &PatchOperation) -> String {
    op.hunks
        .iter()
        .flat_map(|hunk| &hunk.lines)
        .filter(|line| line.prefix == '+')
        .map(|line| line.content.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Applies parsed operations to the local filesystem: every file is locked,
/// guarded and planned before any is written. Each path it changes is added
/// to `written`, also when a later one fails.
pub(crate) async fn apply_local(
    operations: &[PatchOperation],
    written: &mut Vec<String>,
) -> Result<String, ToolError> {
    apply_local_with(operations, written, commit).await
}

async fn apply_local_with(
    operations: &[PatchOperation],
    written: &mut Vec<String>,
    commit_file: impl FnMut(Planned) -> Result<(), String> + Send + 'static,
) -> Result<String, ToolError> {
    // Mapped once, so a relative path is locked, judged, read and written as
    // the one file under `TERMINAL_CWD`, whoever calls this.
    let mut operations = operations.to_vec();
    guard(&mut operations)?;
    let mut locks = Vec::new();
    for op in &operations {
        for path in std::iter::once(&op.file_path).chain(&op.new_path) {
            locks.push(file_edit_lock(Path::new(path)).await);
        }
    }
    // One global order (the lock's address) so overlapping patches cannot deadlock.
    locks.sort_by_key(|lock| Arc::as_ptr(lock) as usize);
    locks.dedup_by(|a, b| Arc::ptr_eq(a, b));
    let mut turns = Vec::with_capacity(locks.len());
    for lock in locks {
        turns.push(lock.lock_owned().await);
    }
    for op in &operations {
        let added = added_text(op);
        for path in std::iter::once(&op.file_path).chain(&op.new_path) {
            hermes_config::tool_guard::check_write(Path::new(path))
                .await
                .map_err(ToolError::ExecutionFailed)?;
            CredentialGuard::new().check_write_access(Path::new(path), &added)?;
        }
    }
    // Move owned guards into the blocking task so cancelling the async caller
    // cannot release file locks while filesystem mutations are still in flight.
    let (result, done) = tokio::task::spawn_blocking(move || {
        let _turns = turns;
        let mut done = Vec::new();
        (
            apply_planned_with_commit(&operations, &mut done, commit_file),
            done,
        )
    })
    .await
    .map_err(|e| ToolError::ExecutionFailed(format!("V4A patch failed: {e}")))?;
    written.extend(done);
    result
}

/// A file as the patch leaves it: the path that names it, the read it
/// started from, its planned text (None: absent), the text its secrets are
/// judged against (what it held, or what a Move brought it) and the original
/// on-disk key whose content currently sits here.
struct Planned {
    path: String,
    read: Option<hermes_config::NoFollowRead>,
    content: Option<String>,
    baseline: String,
    source_key: Option<PathBuf>,
}

#[cfg(test)]
fn apply_planned(
    operations: &[PatchOperation],
    written: &mut Vec<String>,
) -> Result<String, ToolError> {
    apply_planned_with_commit(operations, written, commit)
}

fn apply_planned_with_commit(
    operations: &[PatchOperation],
    written: &mut Vec<String>,
    mut commit_file: impl FnMut(Planned) -> Result<(), String>,
) -> Result<String, ToolError> {
    let mut files = BTreeMap::new();
    let errors: Vec<String> = operations
        .iter()
        .filter_map(|op| plan(op, &mut files).err())
        .collect();
    validate_plan(operations, &files, errors)?;

    let pending: BTreeMap<PathBuf, Planned> = files
        .into_iter()
        .filter(|(_, file)| file.read.as_ref().map(|read| &read.content) != file.content.as_ref())
        .collect();
    let ordered = order_commits(pending).map_err(|err| {
        ToolError::ExecutionFailed(format!(
            "Patch validation failed (no files were modified):\n  • {err}"
        ))
    })?;
    for file in ordered {
        let path = file.path.clone();
        if let Err(error) = commit_file(file) {
            return Err(ToolError::ExecutionFailed(format!(
                "Apply phase failed (state may be inconsistent; run `git diff` to assess): \
                 {path}: {error}. Already changed: {written:?}"
            )));
        }
        written.push(path);
    }

    let names = |kinds: &[OperationType]| -> Vec<String> {
        operations
            .iter()
            .filter(|op| kinds.contains(&op.operation))
            .map(|op| match &op.new_path {
                Some(to) => format!("{} -> {to}", op.file_path),
                None => op.file_path.clone(),
            })
            .collect()
    };
    Ok(json!({
        "status": "ok",
        "files_modified": names(&[OperationType::Update, OperationType::Move]),
        "files_created": names(&[OperationType::Add]),
        "files_deleted": names(&[OperationType::Delete]),
    })
    .to_string())
}

fn plan_move(
    files: &mut BTreeMap<PathBuf, Planned>,
    path: &str,
    new_path: &str,
) -> Result<(), String> {
    if load(files, new_path)?.content.is_some() {
        return Err(format!(
            "{new_path}: destination already exists; move would overwrite"
        ));
    }
    let source = load(files, path)?;
    let moved = source
        .content
        .take()
        .ok_or_else(|| format!("{path}: source file not found for move"))?;
    // The secrets go with the text, so they count as held only where it lands.
    let baseline = std::mem::take(&mut source.baseline);
    let source_key = source.source_key.take();
    let destination = load(files, new_path)?;
    destination.content = Some(moved);
    destination.baseline = baseline;
    destination.source_key = source_key;
    Ok(())
}

/// Plans one operation against the files as earlier operations left them.
fn plan(op: &PatchOperation, files: &mut BTreeMap<PathBuf, Planned>) -> Result<(), String> {
    let path = op.file_path.as_str();
    match op.operation {
        OperationType::Update => {
            let file = load(files, path)?;
            let current = file
                .content
                .as_deref()
                .ok_or_else(|| format!("{path}: file not found"))?;
            let updated = apply_hunks(path, current, &op.hunks)?;
            file.content = Some(updated);
        }
        OperationType::Add => {
            let file = load(files, path)?;
            if file.content.is_some() {
                return Err(format!(
                    "{path}: file already exists; use Update File, not Add File"
                ));
            }
            file.content = Some(added_text(op));
            file.source_key = None;
        }
        OperationType::Delete => {
            let file = load(files, path)?;
            if file.content.take().is_none() {
                return Err(format!("{path}: file not found for deletion"));
            }
            file.source_key = None;
        }
        OperationType::Move => {
            plan_move(files, path, op.new_path.as_deref().unwrap_or_default())?;
        }
    }
    Ok(())
}

/// Writes or removes one changed file. A rewrite or delete touches only the
/// file the plan read, and a new file never replaces one that appeared since,
/// as upstream re-checks before each write.
fn commit(file: Planned) -> Result<(), String> {
    let path = Path::new(&file.path);
    match (file.content, file.read) {
        // Only a confirmed absence is free: any other error refuses too.
        (Some(_), None) if !matches!(std::fs::symlink_metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound) => {
            Err("a file appeared there after the patch was checked; not overwriting it".into())
        }
        (Some(content), read) => {
            path.parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .map_err(|e| e.to_string())?;
            hermes_config::atomic_write_bytes_no_follow(path, content.as_bytes(), read)
                .map_err(|e| e.to_string())
        }
        (None, read) => read
            .map_or(Ok(()), |read| {
                hermes_config::remove_file_no_follow(path, read)
            })
            .map_err(|e| e.to_string()),
    }
}

/// The planned file `path` names. Two spellings of one file, which would be
/// planned apart and then fail half-applied, refuse the patch.
fn load<'a>(
    files: &'a mut BTreeMap<PathBuf, Planned>,
    path: &str,
) -> Result<&'a mut Planned, String> {
    if is_directory_like_path(path) {
        return Err(format!("{path}: path names a directory, not a file"));
    }
    let key = same_file_key(Path::new(path))?;
    match files.entry(key.clone()) {
        Entry::Occupied(entry) if entry.get().path != path => Err(format!(
            "{path} and {} name the same file; spell it one way",
            entry.get().path
        )),
        Entry::Occupied(entry) => Ok(entry.into_mut()),
        Entry::Vacant(entry) => Ok(entry.insert(read_planned(&key, path)?)),
    }
}

/// One key for each spelling of a file: its nearest existing folder with
/// links resolved, then the rest as written, case folded where the file
/// system folds it.
fn same_file_key(path: &Path) -> Result<PathBuf, String> {
    let key = path
        .ancestors()
        .find_map(|dir| {
            let real = std::fs::canonicalize(dir).ok()?;
            Some(real.join(path.strip_prefix(dir).unwrap_or(path)))
        })
        .ok_or_else(|| format!("{}: could not resolve the path", path.display()))?;
    #[cfg(any(windows, target_os = "macos"))]
    let key = PathBuf::from(key.to_string_lossy().to_lowercase());
    Ok(key)
}

/// The file at `path` as found. Only a path reported absent counts as free:
/// a check that fails for another reason refuses the patch.
fn read_planned(key: &Path, path: &str) -> Result<Planned, String> {
    for ancestor in Path::new(path).ancestors().skip(1) {
        match std::fs::metadata(ancestor) {
            Ok(meta) if !meta.is_dir() => {
                return Err(format!(
                    "{path}: ancestor '{}' is not a directory",
                    ancestor.display()
                ));
            }
            Ok(_) => break,
            Err(_) => {}
        }
    }
    let absent = Planned {
        path: path.to_owned(),
        read: None,
        content: None,
        baseline: String::new(),
        source_key: None,
    };
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(absent),
        Err(e) => Err(format!("{path}: could not confirm the path is free: {e}")),
        Ok(_) => {
            let read = hermes_config::read_regular_file_no_follow(Path::new(path))
                .map_err(|e| format!("{path}: {e}"))?;
            Ok(Planned {
                content: Some(read.content.clone()),
                baseline: read.content.clone(),
                read: Some(read),
                source_key: Some(key.to_path_buf()),
                ..absent
            })
        }
    }
}

/// Applies each hunk in order, so later hunks see earlier hunks' result.
fn apply_hunks(path: &str, current: &str, hunks: &[Hunk]) -> Result<String, String> {
    let mut text = current.to_string();
    for (index, hunk) in hunks.iter().enumerate() {
        let label = hunk
            .context_hint
            .as_deref()
            .map_or("(no hint)".to_string(), |hint| format!("'{hint}'"));
        let fail = |why: &str| format!("{path}: hunk {} {label} {why}", index + 1);
        let (search, replace) = hunk_to_search_replace(hunk);
        if !hunk.lines.is_empty() && hunk.lines.iter().all(|line| line.prefix == '+') {
            text = insert_addition(&text, hunk.context_hint.as_deref(), &replace)
                .map_err(|why| fail(&why))?;
            continue;
        }
        // Context-only anchors and identical -/+ lines change nothing.
        if search == replace {
            continue;
        }
        let exact = text.matches(search.as_str()).count();
        if exact > 1 {
            return Err(fail(&format!(
                "matches {exact} places; add context lines to make it unique"
            )));
        }
        match LocalPatchBackend::fuzzy_find(&text, &search) {
            Some(found) => text.replace_range(found.start..found.end, &replace),
            None if !already_applied(&text, &search, &replace) => return Err(fail("not found")),
            None => {}
        }
    }
    Ok(text)
}

/// Whether a re-sent hunk is already in place: its non-trivial result is there
/// and what it replaces is gone.
fn already_applied(text: &str, search: &str, replace: &str) -> bool {
    replace.trim().chars().count() >= 8 && text.contains(replace) && !text.contains(search)
}

/// Places an addition-only hunk after the line holding its context hint, or
/// at the end of the file when it has none.
fn insert_addition(text: &str, hint: Option<&str>, insert: &str) -> Result<String, String> {
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let insert = if eol == "\r\n" {
        insert.replace('\n', "\r\n")
    } else {
        insert.to_string()
    };
    let Some(hint) = hint else {
        return Ok(if text.is_empty() {
            format!("{insert}\n")
        } else {
            let mut trimmed = text;
            while let Some(rest) = trimmed
                .strip_suffix("\r\n")
                .or_else(|| trimmed.strip_suffix('\n'))
            {
                trimmed = rest;
            }
            format!("{trimmed}{eol}{insert}{eol}")
        });
    };
    let found: Vec<usize> = text
        .char_indices()
        .map(|(at, _)| at)
        .filter(|&at| text[at..].starts_with(hint))
        .collect();
    match found[..] {
        [] => Err("not found".into()),
        [at] => Ok(match text[at..].find('\n') {
            Some(pos) => {
                let split = at + pos + 1;
                format!("{}{insert}{eol}{}", &text[..split], &text[split..])
            }
            None => format!("{text}{eol}{insert}"),
        }),
        _ => Err(format!("is ambiguous ({} occurrences)", found.len())),
    }
}

#[cfg(test)]
mod tests;
