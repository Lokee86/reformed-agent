//! What the worker reads from a sync report and from the paths an upstream
//! commit touches (`parse_report_status`, `commit_is_python_test_only` and
//! `classify_commit_workstream` in the script).

use std::fs;
use std::path::Path;

/// The outcome a `sync-upstream.sh` report records: `risk_blocked` when its
/// risk gate blocked, else its last `status:` value, else `unknown` (also
/// for an empty or missing path). An unreadable or non-UTF-8 report is an
/// error, where the script raised.
pub fn report_status(report_path: &str) -> Result<String, String> {
    if !Path::new(report_path).exists() {
        return Ok("unknown".to_string());
    }
    // Named by file name, so no local folder reaches the row's error.
    let name = Path::new(report_path)
        .file_name()
        .map_or("(no file name)".into(), |name| name.to_string_lossy());
    let bytes = fs::read(report_path).map_err(|e| format!("report {name}: {e}"))?;
    let text = String::from_utf8(bytes).map_err(|e| format!("report {name}: {e}"))?;
    let mut status = "unknown";
    let mut risk = "";
    // Python's text mode reads `\r\n` and a lone `\r` as `\n`; splitting on
    // both leaves an empty piece inside `\r\n`, which matches no key.
    for line in text.split(['\n', '\r']) {
        let line = hermes_py::strip(line);
        if let Some(value) = line.strip_prefix("status:") {
            status = hermes_py::strip(value);
        }
        if let Some(value) = line.strip_prefix("risk_gate_status:") {
            risk = hermes_py::strip(value);
        }
    }
    Ok(if risk == "blocked" {
        "risk_blocked"
    } else {
        status
    }
    .to_string())
}

/// True when every path is under `tests/` or `test/` once Python's
/// `strip().lstrip("./")` has run (which drops any leading `.` and `/`);
/// an empty list is false.
pub fn commit_is_python_test_only(paths: &[String]) -> bool {
    !paths.is_empty()
        && paths.iter().all(|path| {
            let path = hermes_py::strip(path).trim_start_matches(['.', '/']);
            path.starts_with("tests/") || path.starts_with("test/")
        })
}

/// The parity workstream of the first prefix in this order that any path
/// starts with.
pub fn classify_commit_workstream(paths: &[String]) -> &'static str {
    const CHECKS: [(&str, &str); 10] = [
        ("crates/hermes-agent/", "WS2 core runtime parity"),
        ("crates/hermes-gateway/", "WS3 tools/adapters parity"),
        ("crates/hermes-tools/", "WS3 tools/adapters parity"),
        ("crates/hermes-cron/", "WS3 tools/adapters parity"),
        ("crates/hermes-cli/src/tui.rs", "WS5 UX parity"),
        ("crates/hermes-cli/", "WS5 UX parity"),
        ("skills/", "WS4 skills parity"),
        ("optional-skills/", "WS4 skills parity"),
        (".github/workflows/", "WS6 tests/CI parity"),
        ("scripts/", "WS7 security/store/upkeep parity"),
    ];
    CHECKS
        .iter()
        .find(|(prefix, _)| paths.iter().any(|path| path.starts_with(prefix)))
        .map_or("WS8 compatibility/divergence policy", |(_, workstream)| {
            workstream
        })
}
