//! Plan validation and topological commit ordering for local V4A patches.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use hermes_core::ToolError;

use super::Planned;
use crate::credential_guard::detect_added_secret;
use crate::v4a_patch::{OperationType, PatchOperation};

fn check_ancestor_collisions(files: &BTreeMap<PathBuf, Planned>, errors: &mut Vec<String>) {
    for (key, planned) in files {
        if planned.content.is_none() {
            continue;
        }
        if let Some(ancestor) = key.ancestors().skip(1).find_map(|anc| {
            files
                .get(anc)
                .filter(|other| other.content.is_some() || other.read.is_some())
        }) {
            errors.push(format!(
                "{}: path collides with file '{}'",
                planned.path, ancestor.path
            ));
        }
    }
}

pub(super) fn validate_plan(
    operations: &[PatchOperation],
    files: &BTreeMap<PathBuf, Planned>,
    mut errors: Vec<String>,
) -> Result<(), ToolError> {
    check_ancestor_collisions(files, &mut errors);
    // As the replace mode does, judge whole files, so a secret completed
    // across a hunk's edge is caught; and each file apart, so a secret dropped
    // from one cannot hide one written into another.
    let found = files
        .values()
        .find_map(|file| detect_added_secret(&file.baseline, file.content.as_deref()?));
    if let Some(found) = found {
        errors.push(format!(
            "Write denied: content contains detected secret ({found})"
        ));
    }
    let changes = operations.iter().any(|op| {
        op.operation != OperationType::Update
            || op
                .hunks
                .iter()
                .flat_map(|h| &h.lines)
                .any(|l| l.prefix != ' ')
    });
    if errors.is_empty() && !changes {
        errors.push("Patch contains no changes (only context lines were provided)".into());
    }
    if errors.is_empty() {
        return Ok(());
    }
    let bullets: Vec<String> = errors.iter().map(|e| format!("  • {e}")).collect();
    Err(ToolError::ExecutionFailed(format!(
        "Patch validation failed (no files were modified):\n{}",
        bullets.join("\n")
    )))
}

fn commit_tier(file: &Planned) -> u8 {
    match (&file.content, &file.read) {
        (Some(_), None) => 0,
        (Some(_), Some(_)) => 1,
        (None, _) => 2,
    }
}

/// Topologically orders commits so any destination carrying content moved from
/// an original on-disk file commits before that source is overwritten or
/// removed. Rejects cyclic move dependencies before any mutation.
pub(super) fn order_commits(
    mut pending: BTreeMap<PathBuf, Planned>,
) -> Result<Vec<Planned>, String> {
    let mut in_degree: BTreeMap<PathBuf, usize> = pending.keys().map(|k| (k.clone(), 0)).collect();
    let mut dependents: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
    for (dst, file) in &pending {
        if let Some(src) = file.source_key.as_ref().filter(|src| *src != dst) {
            if let Some(deg) = in_degree.get_mut(src) {
                *deg += 1;
                dependents.entry(dst.clone()).or_default().push(src.clone());
            }
        }
    }
    let mut ready: BTreeSet<(u8, PathBuf)> = in_degree
        .iter()
        .filter(|(_, &deg)| deg == 0)
        .map(|(key, _)| (commit_tier(&pending[key]), key.clone()))
        .collect();
    let mut ordered = Vec::with_capacity(pending.len());
    while let Some((_, key)) = ready.pop_first() {
        if let Some(next_keys) = dependents.remove(&key) {
            for next in next_keys {
                let deg = in_degree.get_mut(&next).expect("tracked pending key");
                *deg -= 1;
                if *deg == 0 {
                    ready.insert((commit_tier(&pending[&next]), next));
                }
            }
        }
        ordered.push(pending.remove(&key).expect("pending key"));
    }
    if !pending.is_empty() {
        return Err("cyclic move dependency cannot be committed safely".into());
    }
    Ok(ordered)
}
