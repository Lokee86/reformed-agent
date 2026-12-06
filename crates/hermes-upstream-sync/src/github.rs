//! The worker's issue comments and issues (`gh_issue_comment` and
//! `gh_issue_create` in the script): `gh` in the repository, skipped when
//! it was not found.
//!
//! Where the port differs from the script: a `gh` that runs past the
//! timeout counts as a `gh` that exited non-zero (a warning, then the
//! caller carries on), where the script had no timeout; so a hung `gh`
//! cannot stop the drift check part-way. A `gh` that cannot start or
//! prints what is not UTF-8 is still an error, as in the script.

use std::path::Path;
use std::time::Duration;

use crate::command::{run, Output, Tools, WorkerError};
use crate::surface;
use crate::{log, Level};

/// Runs `gh`; `None` after a warning when it timed out.
fn run_gh(
    tools: &Tools,
    gh: &Path,
    args: &[&str],
    repo_root: &Path,
    timeout: Duration,
    what: &str,
) -> Result<Option<Output>, WorkerError> {
    match run(gh, args, repo_root, timeout, &tools.stop) {
        Err(error @ WorkerError::TimedOut { .. }) => {
            log(Level::Warning, &format!("gh issue {what} failed: {error}"));
            Ok(None)
        }
        other => other.map(Some),
    }
}

/// `gh issue comment <issue> --body <body>`; whether it succeeded.
pub fn gh_issue_comment(
    tools: &Tools,
    repo_root: &Path,
    issue: i64,
    body: &str,
) -> Result<bool, WorkerError> {
    let Some(gh) = &tools.gh else {
        return Ok(false);
    };
    let issue = issue.to_string();
    let args = ["issue", "comment", &issue, "--body", body];
    let Some(out) = run_gh(tools, gh, &args, repo_root, tools.timeout, "comment")? else {
        return Ok(false);
    };
    if !out.success {
        let stderr = hermes_py::strip(&out.stderr);
        log(
            Level::Warning,
            &format!("gh issue comment failed: {stderr}"),
        );
    }
    Ok(out.success)
}

/// `gh issue create --title <title> --body <body>`, with `--label` for each
/// label that is not blank once stripped; the new issue's URL, the last
/// line `gh` prints.
pub fn gh_issue_create(
    tools: &Tools,
    repo_root: &Path,
    title: &str,
    body: &str,
    labels: &[String],
) -> Result<Option<String>, WorkerError> {
    let Some(gh) = &tools.gh else {
        return Ok(None);
    };
    let mut args = vec!["issue", "create", "--title", title, "--body", body];
    for label in labels.iter().map(|label| hermes_py::strip(label)) {
        if !label.is_empty() {
            args.extend(["--label", label]);
        }
    }
    let Some(out) = run_gh(tools, gh, &args, repo_root, tools.timeout, "create")? else {
        return Ok(None);
    };
    if !out.success {
        let stderr = hermes_py::strip(&out.stderr);
        log(Level::Warning, &format!("gh issue create failed: {stderr}"));
        return Ok(None);
    }
    let stdout = hermes_py::strip(&out.stdout);
    Ok(surface::splitlines(stdout)
        .next_back()
        .filter(|_| !stdout.is_empty())
        .map(|line| hermes_py::strip(line).to_string()))
}
