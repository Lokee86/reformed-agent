//! Versioned, cross-process-locked traceable memory metadata store and scope separation
//! (`personal` vs `project`) with runtime-generated provenance and optimistic revisions.

use std::path::{Path, PathBuf};

use hermes_core::ToolError;
use serde_json::json;

use super::memory::{ENTRY_DELIMITER, MEMORY_CHAR_LIMIT};
use super::memory_guard::scan_memory_content;
use super::memory_scope::{
    acquire_store_lock, ensure_private_project_memory_dir, read_regular_file_nofollow,
    ProvenanceKey, WorkspaceBinding, PROVENANCE_HMAC_VERSION,
};

#[path = "memory_sidecar.rs"]
mod sidecar;

use sidecar::{content_hash, persist_store, target_entries_snapshot, MetaSidecar};
pub(super) use sidecar::{
    load_sidecar, persist_sidecar, reconcile_sidecar, settle_pending_recovery_locked,
};

const USER_CHAR_LIMIT: usize = 1375;

pub use super::memory_types::{
    DeliveryOutcome, DeliveryRecord, MemoryContext, MemoryEntryMeta, MemoryFreshness,
    MemoryProvenance, MemoryScope, MemorySearchHit, MemorySelector, MemoryTrace,
};

pub(super) fn resolve_scope_dir(
    personal_dir: &Path,
    workspace: Option<&WorkspaceBinding>,
    scope: MemoryScope,
    target: &str,
) -> Result<PathBuf, ToolError> {
    match scope {
        MemoryScope::Personal => Ok(personal_dir.to_path_buf()),
        MemoryScope::Project => {
            if target == "user" {
                return Err(ToolError::InvalidParams(
                    "target='user' is not permitted with scope='project'".into(),
                ));
            }
            let binding = workspace.ok_or_else(|| {
                ToolError::ExecutionFailed(
                    "Project-scoped memory requires an active bound workspace".into(),
                )
            })?;
            ensure_private_project_memory_dir(binding)
        }
    }
}

pub(super) fn target_file(dir: &Path, target: &str) -> Result<PathBuf, ToolError> {
    match target {
        "memory" => Ok(dir.join("MEMORY.md")),
        "user" => Ok(dir.join("USER.md")),
        other => Err(ToolError::InvalidParams(format!(
            "Invalid target '{other}'. Use 'memory' or 'user'."
        ))),
    }
}

fn char_limit(target: &str) -> usize {
    if target == "user" {
        USER_CHAR_LIMIT
    } else {
        MEMORY_CHAR_LIMIT
    }
}

pub(super) fn read_entries(path: &Path) -> Result<Vec<String>, ToolError> {
    match read_regular_file_nofollow(path)? {
        Some(raw) => Ok(raw
            .split(ENTRY_DELIMITER)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()),
        None => Ok(Vec::new()),
    }
}

fn validate_entry_content(content: &str) -> Result<&str, ToolError> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return Err(ToolError::InvalidParams("Content cannot be empty.".into()));
    }
    scan_memory_content(trimmed)?;
    Ok(trimmed)
}

fn check_char_budget(
    entries: &[String],
    scope: MemoryScope,
    target: &str,
) -> Result<(), ToolError> {
    let total = entries.join(ENTRY_DELIMITER).chars().count();
    let limit = char_limit(target);
    if total > limit {
        return Err(ToolError::ExecutionFailed(format!(
            "Memory budget exceeded ({total}/{limit} chars) for scope '{}' target '{}'",
            scope.as_str(),
            target
        )));
    }
    Ok(())
}

fn check_expected_revision(
    meta: &MemoryEntryMeta,
    selector: &MemorySelector<'_>,
) -> Result<(), ToolError> {
    if let Some(expected) = selector.expected_revision {
        if meta.revision != expected {
            return Err(ToolError::ExecutionFailed(format!(
                "stale_revision: expected revision {expected}, current revision {}",
                meta.revision
            )));
        }
    }
    Ok(())
}

fn find_target_meta_mut<'a>(
    sidecar: &'a mut MetaSidecar,
    target: &str,
    idx: usize,
) -> Result<&'a mut MemoryEntryMeta, ToolError> {
    sidecar
        .entries
        .iter_mut()
        .find(|m| m.target == target && m.content_index == idx)
        .ok_or_else(|| ToolError::ExecutionFailed("Memory metadata missing for entry".into()))
}

fn build_provenance(
    personal_dir: &Path,
    ctx: Option<&MemoryContext>,
    workspace: Option<&WorkspaceBinding>,
) -> Result<Option<MemoryProvenance>, ToolError> {
    let Some(ctx) = ctx else {
        return Ok(None);
    };
    let key = ProvenanceKey::load_or_create(personal_dir)?;
    let excerpt_hmac = ctx
        .source_excerpt
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|s| key.hmac_sha256_hex(s.as_bytes()));
    Ok(Some(MemoryProvenance {
        session_id: ctx.session_id.clone(),
        turn_index: ctx.turn_index,
        recorded_at_unix_ms: ctx.recorded_at_unix_ms,
        workspace_id: ctx
            .workspace_id
            .clone()
            .or_else(|| workspace.map(|w| w.workspace_id().to_owned())),
        source_type: "agent_runtime".to_owned(),
        excerpt_hmac,
        hmac_version: PROVENANCE_HMAC_VERSION,
        key_id: key.key_id().to_owned(),
    }))
}

fn format_duplicate_add_response(
    scope: MemoryScope,
    target: &str,
    meta: Option<&MemoryEntryMeta>,
) -> String {
    json!({
        "success": true,
        "scope": scope.as_str(),
        "target": target,
        "entry_id": meta.map(|m| m.entry_id.as_str()),
        "revision": meta.map_or(1, |m| m.revision),
        "message": "Entry already exists (no duplicate added).",
    })
    .to_string()
}

fn format_mutation_response(
    scope: MemoryScope,
    target: &str,
    entry_id: &str,
    revision: u64,
    message: &str,
) -> String {
    json!({
        "success": true,
        "scope": scope.as_str(),
        "target": target,
        "entry_id": entry_id,
        "revision": revision,
        "message": message,
    })
    .to_string()
}

fn load_reconciled_target(
    dir: &Path,
    scope: MemoryScope,
    target: &str,
) -> Result<(Vec<String>, MetaSidecar, bool), ToolError> {
    let file_path = target_file(dir, target)?;
    let entries = read_entries(&file_path)?;
    let mut sidecar = load_sidecar(dir, scope)?;
    let reconciled = reconcile_sidecar(dir, &mut sidecar, &entries, scope, target);
    Ok((entries, sidecar, reconciled))
}

fn new_added_meta(
    scope: MemoryScope,
    target: &str,
    idx: usize,
    trimmed: &str,
    provenance: Option<MemoryProvenance>,
) -> MemoryEntryMeta {
    MemoryEntryMeta {
        entry_id: format!("mem_{}", uuid::Uuid::new_v4().simple()),
        revision: 1,
        scope,
        target: target.to_owned(),
        content_index: idx,
        content_sha256: Some(content_hash(trimmed)),
        provenance,
        freshness: MemoryFreshness::default(),
    }
}

/// Cross-process locked scoped `add` with runtime provenance and stable `entry_id`.
pub fn scoped_add(
    personal_dir: &Path,
    workspace: Option<&WorkspaceBinding>,
    scope: MemoryScope,
    target: &str,
    content: &str,
    ctx: Option<&MemoryContext>,
) -> Result<String, ToolError> {
    let trimmed = validate_entry_content(content)?;
    let dir = resolve_scope_dir(personal_dir, workspace, scope, target)?;
    let _lock = acquire_store_lock(&dir)?;
    let (mut entries, mut sidecar, reconciled) = load_reconciled_target(&dir, scope, target)?;

    if let Some(pos) = entries.iter().position(|e| e == trimmed) {
        if reconciled {
            persist_sidecar(&dir, &sidecar)?;
        }
        let meta = sidecar
            .entries
            .iter()
            .find(|m| m.target == target && m.content_index == pos);
        return Ok(format_duplicate_add_response(scope, target, meta));
    }

    let prior = target_entries_snapshot(&sidecar, target);
    let idx = entries.len();
    entries.push(trimmed.to_owned());
    check_char_budget(&entries, scope, target)?;

    let provenance = build_provenance(personal_dir, ctx, workspace)?;
    let meta = new_added_meta(scope, target, idx, trimmed, provenance);
    let entry_id = meta.entry_id.clone();
    sidecar.entries.push(meta);
    persist_store(&dir, target, &entries, &sidecar, &prior)?;
    Ok(format_mutation_response(
        scope,
        target,
        &entry_id,
        1,
        "Entry added.",
    ))
}

fn find_entry_index(
    entries: &[String],
    sidecar: &MetaSidecar,
    target: &str,
    selector: &MemorySelector<'_>,
) -> Result<usize, ToolError> {
    if let Some(id) = selector.memory_id.map(str::trim).filter(|s| !s.is_empty()) {
        return sidecar
            .entries
            .iter()
            .find(|m| m.target == target && m.entry_id == id)
            .map(|m| m.content_index)
            .ok_or_else(|| ToolError::ExecutionFailed(format!("Memory entry '{id}' not found.")));
    }
    let needle = selector
        .old_text
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ToolError::InvalidParams("Missing 'old_text' or 'memory_id' parameter".into())
        })?;
    let matches: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, e)| e.contains(needle))
        .map(|(i, _)| i)
        .collect();
    match matches.as_slice() {
        [] => Err(ToolError::ExecutionFailed(format!(
            "No entry matched '{needle}'."
        ))),
        [only] => Ok(*only),
        _ => Err(ToolError::ExecutionFailed(format!(
            "Multiple entries matched '{needle}'; supply memory_id or a more specific substring."
        ))),
    }
}

/// Cross-process locked scoped `replace` with optimistic `expected_revision` fencing.
pub fn scoped_replace(
    personal_dir: &Path,
    workspace: Option<&WorkspaceBinding>,
    scope: MemoryScope,
    target: &str,
    selector: &MemorySelector<'_>,
    new_content: &str,
    ctx: Option<&MemoryContext>,
) -> Result<String, ToolError> {
    let trimmed = validate_entry_content(new_content)?;
    let dir = resolve_scope_dir(personal_dir, workspace, scope, target)?;
    let _lock = acquire_store_lock(&dir)?;
    let (mut entries, mut sidecar, _) = load_reconciled_target(&dir, scope, target)?;

    let idx = find_entry_index(&entries, &sidecar, target, selector)?;
    let prior = target_entries_snapshot(&sidecar, target);
    let meta = find_target_meta_mut(&mut sidecar, target, idx)?;
    check_expected_revision(meta, selector)?;

    entries[idx] = trimmed.to_owned();
    check_char_budget(&entries, scope, target)?;
    meta.revision = meta.revision.saturating_add(1);
    meta.content_sha256 = Some(content_hash(trimmed));
    if let Some(prov) = build_provenance(personal_dir, ctx, workspace)? {
        meta.provenance = Some(prov);
    }
    let (entry_id, revision) = (meta.entry_id.clone(), meta.revision);
    persist_store(&dir, target, &entries, &sidecar, &prior)?;
    Ok(format_mutation_response(
        scope,
        target,
        &entry_id,
        revision,
        "Entry replaced.",
    ))
}

/// Cross-process locked scoped `remove` with optimistic `expected_revision` fencing.
pub fn scoped_remove(
    personal_dir: &Path,
    workspace: Option<&WorkspaceBinding>,
    scope: MemoryScope,
    target: &str,
    selector: &MemorySelector<'_>,
) -> Result<String, ToolError> {
    let dir = resolve_scope_dir(personal_dir, workspace, scope, target)?;
    let _lock = acquire_store_lock(&dir)?;
    let (mut entries, mut sidecar, _) = load_reconciled_target(&dir, scope, target)?;

    let idx = find_entry_index(&entries, &sidecar, target, selector)?;
    let prior = target_entries_snapshot(&sidecar, target);
    let meta = find_target_meta_mut(&mut sidecar, target, idx)?;
    check_expected_revision(meta, selector)?;

    let removed_id = meta.entry_id.clone();
    entries.remove(idx);
    sidecar
        .entries
        .retain(|m| !(m.target == target && m.content_index == idx));
    if !sidecar.retired_entry_ids.iter().any(|id| id == &removed_id) {
        sidecar.retired_entry_ids.push(removed_id.clone());
    }
    for m in &mut sidecar.entries {
        if m.target == target && m.content_index > idx {
            m.content_index -= 1;
        }
    }
    persist_store(&dir, target, &entries, &sidecar, &prior)?;
    Ok(json!({
        "success": true,
        "scope": scope.as_str(),
        "target": target,
        "entry_id": removed_id,
        "message": "Entry removed.",
    })
    .to_string())
}

/// Inspects safe provenance metadata for `memory_id` in `scope` without returning raw content
/// or conversation excerpts.
pub fn scoped_trace(
    personal_dir: &Path,
    workspace: Option<&WorkspaceBinding>,
    scope: MemoryScope,
    target: &str,
    memory_id: &str,
) -> Result<String, ToolError> {
    let id = memory_id.trim();
    if id.is_empty() {
        return Err(ToolError::InvalidParams(
            "Missing 'memory_id' parameter for trace action".into(),
        ));
    }
    let dir = resolve_scope_dir(personal_dir, workspace, scope, target)?;
    let _lock = acquire_store_lock(&dir)?;
    let (_, sidecar, _) = load_reconciled_target(&dir, scope, target)?;

    let meta = sidecar
        .entries
        .iter()
        .find(|m| m.target == target && m.entry_id == id)
        .ok_or_else(|| ToolError::ExecutionFailed(format!("Memory entry '{id}' not found.")))?;

    let trace = MemoryTrace {
        entry_id: meta.entry_id.clone(),
        revision: meta.revision,
        scope: meta.scope,
        target: meta.target.clone(),
        provenance: meta.provenance.clone(),
        freshness: meta.freshness,
    };
    serde_json::to_string(&trace)
        .map_err(|e| ToolError::ExecutionFailed(format!("Failed to serialise trace: {e}")))
}
