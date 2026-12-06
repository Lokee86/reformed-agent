//! The global parity check the worker runs after a sync
//! (`maybe_check_global_parity_drift` in the script): the 9 parity tools run
//! through `cargo`, stopping at the first that fails, then the CI gate in
//! `docs/parity/global-parity-proof.json`. The result is written to
//! `global-parity-drift-<delivery>.json`, with a parent-issue comment and,
//! once per drift fingerprint, a new issue recorded in
//! `global-parity-drift-seen.json`. Both files are the script's bytes.
//!
//! Where the port differs from the script: a delivery id that is not a safe
//! file name, or that names the seen file (see `event::valid_delivery_id`),
//! is an error before any command or write, where the script joined it into
//! the artefact path; a tool that outlives its timeout or prints what is not
//! UTF-8 is an error, where the script raised and stopped the worker (see
//! `command.rs`); a `ci_gate` that is not an object counts as an empty one,
//! where the script raised on `.get`; the comment and the issue name the
//! artefact by file name and the proof by its place in the repository, where
//! the script gave both whole paths (the operator's folders, on a public
//! repository); each file is written whole or not at all.

use std::path::Path;

use hermes_py::{loads, Py};

use crate::command::{run, Tools, WorkerError};
use crate::drift::{load_seen, sha256_hex, truthy, write_json};
use crate::event::{valid_delivery_id, SyncEvent};
use crate::github::{gh_issue_comment, gh_issue_create};

pub(crate) const SEEN_FILE: &str = "global-parity-drift-seen.json";

/// The proof the tools write, where they write it.
const PROOF: &str = "docs/parity/global-parity-proof.json";

/// The artefact's file name for a delivery.
pub(crate) fn artifact_name(delivery_id: &str) -> String {
    format!("global-parity-drift-{delivery_id}.json")
}

/// The check's settings, as the worker's flags give them.
pub struct GlobalCheck<'a> {
    pub repo_root: &'a Path,
    pub report_dir: &'a str,
    pub event: &'a SyncEvent,
    pub parent_issue: i64,
    pub open_parity_issue: bool,
    pub parity_labels: &'a [String],
    pub enabled: bool,
    pub max_queue_commits: i64,
    /// `utc_now_iso()` for the artefact and the seen record.
    pub generated_at: &'a str,
}

/// What follows `cargo` in each of the 9 runs, in order.
fn runs(max_queue_commits: i64) -> Vec<Vec<String>> {
    let queue = max_queue_commits.max(0).to_string();
    let tails: [&[&str]; 9] = [
        &["generate-parity-matrix"],
        &["generate-workstream-status"],
        &["generate-test-intent-mapping"],
        &["generate-test-coverage-audit"],
        &["generate-test-coverage-audit", "--check"],
        &["generate-adapter-matrix"],
        &[
            "validate-intentional-divergence",
            "--check",
            "--allow-warnings",
        ],
        &["generate-upstream-patch-queue", "--max-commits", &queue],
        &["generate-global-parity-proof", "--check-ci"],
    ];
    let head = ["run", "--locked", "-q", "-p", "hermes-parity-tools", "--"];
    tails
        .iter()
        .map(|tail| {
            head.iter()
                .chain(*tail)
                .map(|arg| arg.to_string())
                .collect()
        })
        .collect()
}

/// The last 4,000 characters of `text`.
fn tail(text: &str) -> String {
    text.chars()
        .skip(text.chars().count().saturating_sub(4000))
        .collect()
}

/// The result dict the script returns.
pub fn maybe_check_global_parity_drift(
    tools: &Tools,
    check: &GlobalCheck,
) -> Result<Py, WorkerError> {
    if !check.enabled {
        return Ok(Py::dict([
            ("enabled", Py::Bool(false)),
            ("checked", Py::Bool(false)),
        ]));
    }
    let (root, event) = (check.repo_root, check.event);
    if !valid_delivery_id(&event.delivery_id) {
        return Err(WorkerError::DeliveryId(event.delivery_id.clone()));
    }

    let mut script_runs = Vec::new();
    let mut final_code = 0;
    let mut failing = Py::List(vec![]);
    for args in runs(check.max_queue_commits) {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = run(&tools.cargo, &args, root, tools.cargo_timeout, &tools.stop)?;
        let output = match out.stderr.as_str() {
            "" => out.stdout,
            stderr => format!("{}\n{stderr}", out.stdout),
        };
        failing = Py::strs(std::iter::once("cargo").chain(args.iter().copied()));
        script_runs.push(Py::dict([
            ("argv", failing.clone()),
            ("rc", Py::Int(out.code.into())),
            ("output_tail", Py::Str(tail(&output))),
        ]));
        if out.code != 0 {
            final_code = out.code;
            break;
        }
    }

    let proof_path = hermes_py::path_str(&hermes_py::join(root, PROOF));
    let proof_exists = Path::new(&proof_path).exists();
    let proof = std::fs::read_to_string(&proof_path)
        .ok()
        .and_then(|text| loads(&text).ok());
    let ci_gate = match proof.as_ref().and_then(|proof| proof.get("ci_gate")) {
        Some(gate) if gate.is_dict() => gate.clone(),
        _ => Py::Dict(vec![]),
    };
    let passed = ci_gate.get("pass").is_some_and(truthy);
    let has_drift = final_code != 0 || !passed;

    let report_dir = Path::new(check.report_dir);
    let artifact_name = artifact_name(&event.delivery_id);
    let artifact_path = hermes_py::path_str(&report_dir.join(&artifact_name));
    let artifact = Py::dict([
        ("generated_at", Py::from(check.generated_at)),
        ("delivery_id", Py::from(event.delivery_id.as_str())),
        ("repository", Py::from(event.repository.as_str())),
        ("upstream_after_sha", Py::from(event.after_sha.as_str())),
        ("has_drift", Py::Bool(has_drift)),
        ("script_runs", Py::List(script_runs)),
        (
            "proof_path",
            Py::from(if proof_exists {
                proof_path.as_str()
            } else {
                ""
            }),
        ),
        ("proof_ci_gate", ci_gate.clone()),
    ]);
    write_json(report_dir, &artifact_path, &artifact)?;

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

    let fingerprint = sha256_hex(&Py::dict([
        (
            "ci_checks",
            ci_gate.get("checks").cloned().unwrap_or(Py::List(vec![])),
        ),
        ("upstream_after", Py::from(event.after_sha.as_str())),
        ("failing_script", failing),
    ]));
    let seen_path = hermes_py::path_str(&report_dir.join(SEEN_FILE));
    let mut seen = load_seen(&seen_path);

    let after = &event.after_sha;
    let comment = [
        "Global parity drift detected.".to_string(),
        format!("- delivery_id: `{}`", event.delivery_id),
        format!("- upstream_after: `{after}`"),
        format!("- proof_path: `{PROOF}`"),
        format!("- artifact: `{artifact_name}`"),
        format!(
            "- ci_gate_pass: `{}`",
            if passed { "True" } else { "False" }
        ),
    ]
    .join("\n");
    if check.parent_issue > 0 {
        let commented = gh_issue_comment(tools, root, check.parent_issue, &comment)?;
        result.set("commented_parent_issue", Py::Bool(commented));
    }

    let existing = seen.get("fingerprints").and_then(|f| f.get(&fingerprint));
    if check.open_parity_issue && !existing.is_some_and(truthy) {
        let short: String = after.chars().take(12).collect();
        let title = format!("[Parity Drift] Global parity gate drift ({short})");
        let body = [
            "Automated global parity audit detected CI-gate drift.",
            "",
            &format!("- delivery_id: `{}`", event.delivery_id),
            &format!("- upstream_after: `{after}`"),
            &format!("- proof_path: `{PROOF}`"),
            &format!("- artifact: `{artifact_name}`"),
            "",
            "Please process drift items and keep queue dispositions current.",
        ]
        .join("\n");
        if let Some(created) = gh_issue_create(tools, root, &title, &body, check.parity_labels)? {
            result.set("created_issue_url", Py::from(created.as_str()));
            let mut fingerprints = seen.get("fingerprints").cloned().unwrap_or(Py::Null);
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
