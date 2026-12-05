//! The CLI drift check the worker runs after a sync
//! (`maybe_check_cli_surface_drift` in the script): this fork's CLI
//! surface at `HEAD` against upstream's, written to
//! `cli-surface-drift-<delivery>.json`, with a parent-issue comment and,
//! once per drift fingerprint, a new issue recorded in
//! `cli-surface-drift-seen.json`. Both files are the script's bytes.
//!
//! Where the port differs from the script: a delivery id that is not a
//! safe file name, or that names the seen file (see
//! `event::valid_delivery_id`), is an error before any write, where the
//! script joined it into the artefact path; the comment
//! and the issue name the artefact by file name only, where the script
//! gave the whole path (the operator's folders, on a public repository);
//! each file is written whole or not at all (a sibling temporary file,
//! then a rename), where the script wrote in place; and see `command.rs`
//! and `github.rs`.

use std::fs;
use std::path::Path;

use hermes_py::{dumps, Py};
use sha2::{Digest, Sha256};

use crate::command::{Tools, WorkerError};
use crate::event::{valid_delivery_id, SyncEvent};
use crate::git::{collect_cli_surface, git_ref_exists};
use crate::github::{gh_issue_comment, gh_issue_create};
use crate::surface::compute_cli_surface_drift;

pub(crate) const SEEN_FILE: &str = "cli-surface-drift-seen.json";

/// The artefact's file name for a delivery.
pub(crate) fn artifact_name(delivery_id: &str) -> String {
    format!("cli-surface-drift-{delivery_id}.json")
}

/// The check's settings, as the worker's flags give them.
pub struct DriftCheck<'a> {
    pub repo_root: &'a Path,
    pub report_dir: &'a str,
    pub event: &'a SyncEvent,
    pub upstream_ref: &'a str,
    pub parent_issue: i64,
    pub open_parity_issue: bool,
    pub parity_labels: &'a [String],
    pub enabled: bool,
    /// `utc_now_iso()` for the artefact and the seen record.
    pub generated_at: &'a str,
}

/// The result dict the script returns.
pub fn maybe_check_cli_surface_drift(tools: &Tools, check: &DriftCheck) -> Result<Py, WorkerError> {
    if !check.enabled {
        return Ok(Py::dict([
            ("enabled", Py::Bool(false)),
            ("checked", Py::Bool(false)),
        ]));
    }
    let unchecked = |reason: String| {
        Ok(Py::dict([
            ("enabled", Py::Bool(true)),
            ("checked", Py::Bool(false)),
            ("reason", Py::Str(reason)),
        ]))
    };
    let (root, upstream_ref) = (check.repo_root, check.upstream_ref);
    let Some(local) = collect_cli_surface(tools, root, "HEAD")? else {
        return unchecked("local_cli_surface_missing".to_string());
    };
    if !git_ref_exists(tools, root, upstream_ref)? {
        return unchecked(format!("upstream_ref_missing:{upstream_ref}"));
    }
    let Some(upstream) = collect_cli_surface(tools, root, upstream_ref)? else {
        return unchecked(format!("upstream_cli_surface_missing:{upstream_ref}"));
    };

    let event = check.event;
    let drift = compute_cli_surface_drift(&local, &upstream);
    let artifact = Py::dict([
        ("generated_at", Py::from(check.generated_at)),
        ("delivery_id", Py::from(event.delivery_id.as_str())),
        ("repository", Py::from(event.repository.as_str())),
        ("upstream_ref", Py::from(upstream_ref)),
        ("local_ref", Py::from("HEAD")),
        ("upstream_after_sha", Py::from(event.after_sha.as_str())),
        ("drift", drift.clone()),
        ("local_surface", local.to_py("HEAD")),
        ("upstream_surface", upstream.to_py(upstream_ref)),
    ]);
    if !valid_delivery_id(&event.delivery_id) {
        return Err(WorkerError::DeliveryId(event.delivery_id.clone()));
    }
    let report_dir = Path::new(check.report_dir);
    let artifact_name = artifact_name(&event.delivery_id);
    let artifact_path = hermes_py::path_str(&report_dir.join(&artifact_name));
    write_json(report_dir, &artifact_path, &artifact)?;

    let has_drift = drift.get("has_drift") == Some(&Py::Bool(true));
    let mut result = Py::dict([
        ("enabled", Py::Bool(true)),
        ("checked", Py::Bool(true)),
        ("artifact_path", Py::from(artifact_path.as_str())),
        ("has_drift", Py::Bool(has_drift)),
        ("commented_parent_issue", Py::Bool(false)),
        ("created_issue_url", Py::Null),
    ]);
    if !has_drift {
        return Ok(result);
    }

    let missing_top = missing_top_level(&drift);
    let fingerprint = fingerprint(&drift);
    let seen_path = hermes_py::path_str(&report_dir.join(SEEN_FILE));
    let mut seen = load_seen(&seen_path);

    let missing_action_count = int(drift.get("missing_action_count"));
    let mut summary = vec![
        "CLI surface drift detected.".to_string(),
        format!("- delivery_id: `{}`", event.delivery_id),
        format!("- upstream_ref: `{upstream_ref}`"),
        format!("- upstream_after: `{}`", event.after_sha),
        format!("- missing_top_level: `{}`", missing_top.len()),
        format!("- missing_actions: `{missing_action_count}`"),
        format!("- artifact: `{artifact_name}`"),
    ];
    if !missing_top.is_empty() {
        let first: Vec<&str> = missing_top.iter().take(20).map(String::as_str).collect();
        summary.push(format!("- missing_top_level_names: {}", first.join(", ")));
    }
    if check.parent_issue > 0 {
        let commented = gh_issue_comment(tools, root, check.parent_issue, &summary.join("\n"))?;
        result.set("commented_parent_issue", Py::Bool(commented));
    }

    let existing = seen.get("fingerprints").and_then(|f| f.get(&fingerprint));
    if check.open_parity_issue && !existing.is_some_and(truthy) {
        let after: String = event.after_sha.chars().take(12).collect();
        let title = format!("[Parity Drift] CLI surface drift from {upstream_ref} ({after})");
        let body = [
            "Automated parity drift detector flagged missing upstream command/action surface.",
            "",
            &format!("- delivery_id: `{}`", event.delivery_id),
            &format!("- upstream_ref: `{upstream_ref}`"),
            &format!("- upstream_after: `{}`", event.after_sha),
            &format!("- artifact: `{artifact_name}`"),
            "",
            "Please port missing surface items and close this issue once parity is restored.",
        ]
        .join("\n");
        if let Some(created) = gh_issue_create(tools, root, &title, &body, check.parity_labels)? {
            result.set("created_issue_url", Py::from(created.as_str()));
            let mut fingerprints = seen
                .get("fingerprints")
                .cloned()
                .unwrap_or(Py::Dict(vec![]));
            fingerprints.set(
                &fingerprint,
                Py::dict([
                    ("created_at", Py::from(check.generated_at)),
                    ("issue", Py::Str(created)),
                    ("delivery_id", Py::from(event.delivery_id.as_str())),
                ]),
            );
            seen.set("fingerprints", fingerprints);
            write_json(report_dir, &seen_path, &seen)?;
        }
    }
    Ok(result)
}

fn missing_top_level(drift: &Py) -> Vec<String> {
    names(
        drift
            .get("top_level")
            .and_then(|t| t.get("missing_in_local")),
    )
}

/// SHA-256 of the sorted JSON of what is missing: the top-level names and,
/// per command with any, its actions.
fn fingerprint(drift: &Py) -> String {
    let actions = match drift.get("actions") {
        Some(Py::Dict(actions)) => actions.as_slice(),
        _ => &[],
    };
    let action_missing = actions.iter().filter_map(|(command, details)| {
        let missing = names(details.get("missing_in_local"));
        (!missing.is_empty()).then(|| (command.as_str(), Py::strs(missing)))
    });
    let payload = Py::dict([
        ("top_level_missing", Py::strs(missing_top_level(drift))),
        ("action_missing", Py::dict(action_missing)),
    ]);
    sha256_hex(&payload)
}

/// SHA-256 of `json.dumps(payload, sort_keys=True)`.
pub(crate) fn sha256_hex(payload: &Py) -> String {
    format!(
        "{:x}",
        Sha256::digest(dumps(payload, None, true).as_bytes())
    )
}

/// The strings of a list in the drift dict.
fn names(value: Option<&Py>) -> Vec<String> {
    match value {
        Some(Py::List(items)) => items.iter().map(hermes_py::str_of).collect(),
        _ => Vec::new(),
    }
}

/// An int in the drift dict, 0 when absent.
fn int(value: Option<&Py>) -> i128 {
    match value {
        Some(Py::Int(i)) => *i,
        _ => 0,
    }
}

/// Python's truth value of a JSON value.
pub(crate) fn truthy(value: &Py) -> bool {
    match value {
        Py::Null => false,
        Py::Bool(b) => *b,
        Py::Int(i) => *i != 0,
        Py::Float(f) => *f != 0.0,
        Py::Str(s) => !s.is_empty(),
        Py::List(items) => !items.is_empty(),
        Py::Dict(pairs) => !pairs.is_empty(),
    }
}

/// The seen file when it holds a dict whose `fingerprints` is a dict,
/// else `{"fingerprints": {}}` (missing, unreadable or not JSON).
pub(crate) fn load_seen(path: &str) -> Py {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| hermes_py::loads(&text).ok())
        .filter(|seen| seen.get("fingerprints").is_some_and(Py::is_dict))
        .unwrap_or_else(|| Py::dict([("fingerprints", Py::Dict(vec![]))]))
}

/// `os.makedirs(dir, exist_ok=True)`, then
/// `json.dump(value, fh, indent=2, sort_keys=True)` to `path` in it, by way
/// of a sibling file so that a crash leaves no half-written `path`.
pub(crate) fn write_json(dir: &Path, path: &str, value: &Py) -> Result<(), WorkerError> {
    let error = |error| WorkerError::Write {
        path: path.to_string(),
        error,
    };
    fs::create_dir_all(dir).map_err(error)?;
    let partial = format!("{path}.partial");
    fs::write(&partial, dumps(value, Some(2), true)).map_err(error)?;
    fs::rename(&partial, path).map_err(error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_read_as_python_reads_them() {
        assert!(names(None).is_empty());
        // `json.dumps({"top_level_missing": [], "action_missing": {}}, sort_keys=True)`
        let empty = "b2524ef07138f76b4629bac63079c80dea24a0428fef605fb93eaa987a2fe871";
        assert_eq!(fingerprint(&Py::Null), empty);
        assert_eq!(int(None), 0);
        let falsy = [
            Py::Null,
            Py::Bool(false),
            Py::Int(0),
            Py::Float(0.0),
            Py::Float(-0.0),
            Py::from(""),
            Py::List(vec![]),
            Py::Dict(vec![]),
        ];
        assert!(!falsy.iter().any(truthy));
        let truthy_values = [
            Py::Bool(true),
            Py::Int(-1),
            Py::Float(f64::NAN),
            Py::from("0"),
            Py::List(vec![Py::Null]),
            Py::dict([("", Py::Null)]),
        ];
        assert!(truthy_values.iter().all(truthy));
    }
}
