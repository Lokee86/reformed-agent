//! The upkeep issues the worker opens after a sync
//! (`maybe_create_upkeep_commit_issues` in the script): one issue per commit
//! of the push that has none yet, recorded in a state file so that a commit
//! gets one issue however often it is seen, then a report and a comment on
//! the parent issue. The state file and the report are the script's bytes.
//!
//! Where the port differs from the script: a delivery id that is not a safe
//! file name, or that names the state file (see `event::valid_delivery_id`),
//! is an error before any command or write, where the script joined it into
//! the report path; the comment names the report by file name only, where
//! the script gave the whole path (the operator's folders, on a public
//! repository); each file is written whole or not at all, where the script
//! wrote in place; a state path without a folder part is written in the
//! working directory, where the script raised; after a later command fails,
//! the worker still saves earlier issue records for the next run and writes
//! the report and the parent comment for the issues it opened before
//! returning the error, where the script lost them all; and see
//! `command.rs` and `github.rs`.

use std::fs;
use std::path::Path;

use hermes_py::{loads, Py};

use crate::command::{Tools, WorkerError};
use crate::drift::write_json;
use crate::event::{valid_delivery_id, SyncEvent};
use crate::git::{commit_fields, commit_paths, discover_event_commits};
use crate::github::{gh_issue_comment, gh_issue_create};
use crate::report::{classify_commit_workstream, commit_is_python_test_only};

/// The state file's default name, in the report folder.
pub(crate) const STATE_FILE: &str = "upkeep-commit-queue-state.json";

/// The report's file name for a delivery.
pub(crate) fn artifact_name(delivery_id: &str) -> String {
    format!("upkeep-commit-queue-{delivery_id}.json")
}

/// The check's settings, as the worker's flags give them.
pub struct UpkeepCheck<'a> {
    pub repo_root: &'a Path,
    pub report_dir: &'a str,
    pub event: &'a SyncEvent,
    pub enabled: bool,
    pub labels: &'a [String],
    pub parent_issue: i64,
    pub state_path: &'a str,
    pub max_commits_per_event: i64,
    pub allow_python_test_surfaces: bool,
    /// `utc_now_iso()`, read each time the script read it.
    pub now: fn() -> String,
}

/// The state file when it holds a dict whose `seen_commits` is a dict, else
/// no commit seen (missing, unreadable or not JSON).
fn load_state(path: &str, now: &str) -> Py {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| loads(&text).ok())
        .filter(|state| state.get("seen_commits").is_some_and(Py::is_dict))
        .unwrap_or_else(|| {
            Py::dict([
                ("seen_commits", Py::Dict(vec![])),
                ("updated_at", Py::from(now)),
            ])
        })
}

/// The issue body for one commit.
fn issue_body(
    event: &SyncEvent,
    fields: &[String; 4],
    workstream: &str,
    paths: &[String],
) -> String {
    let [sha, author, authored_at, subject] = fields;
    let compare = Some(event.compare_url.as_str()).filter(|url| !url.is_empty());
    let mut lines = vec![
        "Automated upstream commit parity task.".to_string(),
        String::new(),
        format!("- upstream_sha: `{sha}`"),
        format!("- subject: {subject}"),
        format!("- author: `{author}`"),
        format!("- authored_at: `{authored_at}`"),
        format!("- repository: `{}`", event.repository),
        format!("- ref: `{}`", event.git_ref),
        format!("- compare_url: {}", compare.unwrap_or("<none>")),
        format!("- suggested_workstream: `{workstream}`"),
        String::new(),
        "Touched paths (first 40):".to_string(),
    ];
    lines.extend(paths.iter().take(40).map(|path| format!("- `{path}`")));
    lines.extend(
        [
            "",
            "Implementation checklist:",
            "- [ ] assess if this is `ported` or `superseded` for Rust-first parity",
            "- [ ] update `docs/parity/upstream-missing-queue.json` with explicit evidence note",
            "- [ ] link resulting PR/commit",
        ]
        .map(str::to_string),
    );
    lines.join("\n")
}

/// The result dict the script returns.
pub fn maybe_create_upkeep_commit_issues(
    tools: &Tools,
    check: &UpkeepCheck,
) -> Result<Py, WorkerError> {
    let counts = |enabled: bool| {
        Py::dict([
            ("enabled", Py::Bool(enabled)),
            ("created", Py::from(0_usize)),
            ("skipped_seen", Py::from(0_usize)),
            ("total_candidates", Py::from(0_usize)),
        ])
    };
    if !check.enabled {
        return Ok(counts(false));
    }
    if tools.gh.is_none() {
        let mut result = counts(true);
        result.set("reason", Py::from("gh_cli_missing"));
        return Ok(result);
    }
    let (root, event) = (check.repo_root, check.event);
    if !valid_delivery_id(&event.delivery_id) {
        return Err(WorkerError::DeliveryId(event.delivery_id.clone()));
    }

    let commits = discover_event_commits(tools, root, event, check.max_commits_per_event)?;
    let mut state = load_state(check.state_path, &(check.now)());
    let mut seen = state.get("seen_commits").cloned().unwrap_or(Py::Null);
    let (mut created, mut links) = (Vec::new(), Vec::new());
    let (mut skipped_seen, mut skipped_rust_only) = (0_usize, 0_usize);

    let result = commits
        .iter()
        .try_for_each(|sha| -> Result<(), WorkerError> {
            if seen.get(sha).is_some() {
                skipped_seen += 1;
                return Ok(());
            }
            let Some(fields) = commit_fields(tools, root, sha)? else {
                return Ok(());
            };
            let paths = commit_paths(tools, root, &fields[0])?;
            let subject = &fields[3];
            if commit_is_python_test_only(&paths) && !check.allow_python_test_surfaces {
                let record = [
                    ("issue_url", Py::from("")),
                    ("created_at", Py::Str((check.now)())),
                    ("subject", Py::from(subject.as_str())),
                    ("workstream", Py::from("superseded-rust-only-python-tests")),
                    ("disposition", Py::from("superseded")),
                    ("reason", Py::from("rust_only_parity_guard_python_tests")),
                ];
                seen.set(&fields[0], Py::dict(record));
                skipped_rust_only += 1;
                return Ok(());
            }
            let workstream = classify_commit_workstream(&paths);
            let short: String = fields[0].chars().take(12).collect();
            let title = format!("[UPKEEP][{short}] parity task: {subject}");
            let mut title = hermes_py::strip(&title).to_string();
            if title.chars().count() > 255 {
                title = title.chars().take(252).chain("...".chars()).collect();
            }
            let body = issue_body(event, &fields, workstream, &paths);
            let Some(url) = gh_issue_create(tools, root, &title, &body, check.labels)? else {
                return Ok(());
            };
            let record = [
                ("issue_url", Py::from(url.as_str())),
                ("created_at", Py::Str((check.now)())),
                ("subject", Py::from(subject.as_str())),
                ("workstream", Py::from(workstream)),
            ];
            seen.set(&fields[0], Py::dict(record));
            links.push(format!("- `{short}` → {url}"));
            created.push(Py::dict([
                ("sha", Py::from(fields[0].as_str())),
                ("issue_url", Py::Str(url)),
                ("subject", Py::from(subject.as_str())),
                ("workstream", Py::from(workstream)),
            ]));
            Ok(())
        });

    // A retry can skip confirmed issue records even if a later command failed.
    if result.is_ok() || !created.is_empty() || skipped_rust_only > 0 {
        state.set("seen_commits", seen);
        state.set("updated_at", Py::Str((check.now)()));
        let state_dir = Path::new(check.state_path)
            .parent()
            .unwrap_or(Path::new(""));
        write_json(state_dir, check.state_path, &state)?;
    }
    // Issues opened before the error still get their report and parent
    // comment, as a retry skips them; the error is returned after.
    let failed = match result {
        Err(error) if created.is_empty() => return Err(error),
        other => other,
    };

    let report_dir = Path::new(check.report_dir);
    let artifact_name = artifact_name(&event.delivery_id);
    let artifact_path = hermes_py::path_str(&report_dir.join(&artifact_name));
    let report = Py::dict([
        ("generated_at", Py::Str((check.now)())),
        ("delivery_id", Py::from(event.delivery_id.as_str())),
        ("repository", Py::from(event.repository.as_str())),
        ("ref", Py::from(event.git_ref.as_str())),
        ("before_sha", Py::from(event.before_sha.as_str())),
        ("after_sha", Py::from(event.after_sha.as_str())),
        ("created", Py::List(created.clone())),
        ("created_count", Py::from(created.len())),
        ("skipped_seen_count", Py::from(skipped_seen)),
        (
            "skipped_rust_only_python_tests_count",
            Py::from(skipped_rust_only),
        ),
        ("total_candidates", Py::from(commits.len())),
        ("state_path", Py::from(check.state_path)),
    ]);
    write_json(report_dir, &artifact_path, &report)?;

    if check.parent_issue > 0 && !created.is_empty() {
        let mut summary = vec![
            "Automated upstream upkeep commit queue update:".to_string(),
            format!("- delivery_id: `{}`", event.delivery_id),
            format!("- created: `{}`", created.len()),
            format!("- skipped_seen: `{skipped_seen}`"),
            format!("- skipped_rust_only_python_tests: `{skipped_rust_only}`"),
            format!("- artifact: `{artifact_name}`"),
        ];
        summary.extend(links.into_iter().take(20));
        gh_issue_comment(tools, root, check.parent_issue, &summary.join("\n"))?;
    }
    failed?;

    Ok(Py::dict([
        ("enabled", Py::Bool(true)),
        ("created", Py::from(created.len())),
        ("skipped_seen", Py::from(skipped_seen)),
        (
            "skipped_rust_only_python_tests",
            Py::from(skipped_rust_only),
        ),
        ("total_candidates", Py::from(commits.len())),
        ("artifact_path", Py::Str(artifact_path)),
    ]))
}

#[cfg(test)]
mod tests {
    use hermes_py::str_of;

    use super::*;

    #[test]
    fn a_state_that_is_not_a_dict_of_seen_commits_is_a_fresh_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json").display().to_string();
        let fresh = |text: Option<&str>| {
            if let Some(text) = text {
                fs::write(&path, text).unwrap();
            }
            let state = load_state(&path, "t");
            (
                state.get("seen_commits").cloned(),
                state.get("updated_at").map(str_of),
            )
        };
        let empty = Some(Py::Dict(vec![]));
        assert_eq!(fresh(None), (empty.clone(), Some("t".to_string())));
        assert_eq!(fresh(Some("{\"seen_commits\": []}")).0, empty);
        assert_eq!(fresh(Some("not json")).0, empty);
        let kept = fresh(Some("{\"seen_commits\": {\"a\": 1}}")).0;
        assert_eq!(kept, Some(Py::dict([("a", Py::Int(1))])));
    }
}
