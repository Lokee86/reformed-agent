use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::Value;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_hermes-parity-tools")
}

#[test]
fn publish_automation_summary_writes_local_fallback_from_stdin() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let local_log = root.join(".sync-reports/custom.log");

    let mut child = Command::new(bin())
        .args([
            "publish-automation-summary",
            "--repo-root",
            root.to_str().expect("utf8 root"),
            "--sink-order",
            "contextlattice,github,local",
            "--contextlattice-url",
            "http://127.0.0.1:9",
            "--context-timeout-secs",
            "0.5",
            "--github-issue",
            "0",
            "--local-path",
            local_log.to_str().expect("utf8 log"),
            "--preformatted-markdown",
            "-",
            "--json",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn");

    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(b"## Test Heading\n\nBody line.\n")
        .expect("write");
    let out = child.wait_with_output().expect("wait");
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["primary_sink"], "local");
    let logged = fs::read_to_string(&local_log).expect("read log");
    assert!(logged.contains("## Test Heading"));
    assert!(logged.contains("Body line."));
}

#[test]
fn publish_automation_summary_rejects_invalid_stdin_before_writing_the_log() {
    let tmp = tempfile::tempdir().unwrap();
    let input = tmp.path().join("input.md");
    let local_log = tmp.path().join("summary.log");

    for (bytes, diagnostic) in [
        (vec![0xff], "invalid UTF-8 on preformatted markdown stdin"),
        (
            vec![b'x'; 4 * 1024 * 1024 + 1],
            "preformatted markdown from stdin exceeds 4194304 bytes",
        ),
    ] {
        fs::write(&input, bytes).unwrap();
        let mut command = Command::new(bin());
        command
            .args(["publish-automation-summary", "--repo-root"])
            .arg(tmp.path())
            .args(["--sink-order", "local", "--local-path"])
            .arg(&local_log)
            .args(["--preformatted-markdown", "-"])
            .stdin(Stdio::from(fs::File::open(&input).unwrap()))
            .env_clear();
        for key in ["LLVM_PROFILE_FILE", "SystemRoot"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        let output = command.output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{diagnostic}");
        assert!(stderr.contains(diagnostic), "{stderr}");
        assert!(!local_log.exists(), "{diagnostic}");
    }
}

#[test]
fn publish_automation_summary_keeps_empty_env_defaults_empty() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let out = Command::new(bin())
        .args([
            "publish-automation-summary",
            "--repo-root",
            root.to_str().expect("utf8 root"),
            "--json",
        ])
        .env("AUTOMATION_SUMMARY_SINK_ORDER", "")
        .env("AUTOMATION_SUMMARY_CONTEXT_TOPIC_PATH", "")
        .env("AUTOMATION_SUMMARY_KIND", "")
        .output()
        .expect("run");
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out.stdout).expect("json");
    // An empty sink order falls back to the local sink alone.
    assert_eq!(parsed["attempts"].as_array().map(Vec::len), Some(1));
    assert_eq!(parsed["primary_sink"], "local");
    assert_eq!(parsed["context"]["topic_path"], "");
    assert_eq!(parsed["metadata"]["summary_kind"], "");
}

#[cfg(unix)]
#[test]
fn publish_automation_summary_only_falls_back_when_github_fails() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let fixture_bin = root.join("bin");
    let empty_bin = root.join("empty-bin");
    fs::create_dir(&fixture_bin).unwrap();
    fs::create_dir(&empty_bin).unwrap();
    let gh = fixture_bin.join("gh");
    fs::write(
        &gh,
        r#"#!/bin/sh
set -eu
[ "$#" = 5 ] && [ "$1 $2 $3 $4 $5" = 'issue comment 42 --body-file -' ] || exit 70
case "$FIXTURE_GH_MODE" in
    success) /bin/cat > comment.md ;;
    rejected) printf '%s\n' 'fixture comment rejected' >&2; exit 1 ;;
    silent) exit 17 ;;
    *) exit 71 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&gh, fs::Permissions::from_mode(0o700)).unwrap();
    let markdown = "## Sync result\n\nFixtures reconciled.\n";

    for (mode, expected) in [
        ("success", "commented"),
        ("rejected", "fixture comment rejected"),
        ("silent", "gh_exit_17"),
        ("missing", "gh_cli_missing"),
    ] {
        let repo = root.join(mode);
        fs::create_dir(&repo).unwrap();
        let bin_dir = if mode == "missing" {
            &empty_bin
        } else {
            &fixture_bin
        };
        let fallback = repo.join("fallback.md");
        let out = Command::new(bin())
            .env_clear()
            .env("PATH", bin_dir)
            .env("FIXTURE_GH_MODE", mode)
            .envs(Some("LLVM_PROFILE_FILE").zip(std::env::var_os("LLVM_PROFILE_FILE")))
            .args(["publish-automation-summary", "--repo-root"])
            .arg(&repo)
            .args(["--sink-order", "github,local", "--github-issue", "42"])
            .arg("--local-path")
            .arg(&fallback)
            .args(["--preformatted-markdown", markdown, "--json"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{mode}: {out:?}");
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["ok"], true, "{mode}");
        let attempts = report["attempts"].as_array().unwrap();
        assert_eq!(attempts[0]["sink"], "github", "{mode}");
        assert_eq!(attempts[0]["detail"], expected, "{mode}");
        if mode == "success" {
            assert_eq!(report["primary_sink"], "github");
            assert_eq!(attempts.len(), 1);
            assert_eq!(
                fs::read_to_string(repo.join("comment.md")).unwrap(),
                markdown
            );
            assert!(!fallback.exists());
        } else {
            assert_eq!(report["primary_sink"], "local", "{mode}");
            assert_eq!(attempts.len(), 2, "{mode}");
            assert!(fs::read_to_string(&fallback)
                .unwrap()
                .contains(markdown.trim_end()));
        }
    }
}

#[cfg(unix)]
#[test]
fn publish_automation_summary_follows_redirects_and_falls_back_on_transport_failures() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let fixture_bin = root.join("bin");
    fs::create_dir(&fixture_bin).unwrap();
    let curl = fixture_bin.join("curl");
    fs::write(
        &curl,
        r#"#!/bin/sh
set -eu
for url do :; done
case "$url" in
    https://fixture.invalid/memory/write)
        /bin/cat > upload.conf
        case "$FIXTURE_CURL_MODE" in
            accepted|unavailable) printf '302\nhttps://fixture.invalid/redirected\n' ;;
            silent) exit 17 ;;
            failed) printf '%s\n' 'fixture curl failed' >&2; exit 7 ;;
            bad-status) printf '%s\n' 'invalid status' ;;
            *) exit 71 ;;
        esac ;;
    https://fixture.invalid/redirected)
        printf '%s\n' "$@" > redirected.args
        /bin/cat > redirected.conf
        case "$FIXTURE_CURL_MODE" in
            accepted) printf '204\n' ;;
            unavailable) printf '503\n' ;;
            *) exit 72 ;;
        esac ;;
    *) exit 70 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&curl, fs::Permissions::from_mode(0o700)).unwrap();
    let markdown = "Fixture publication summary";

    for (mode, detail, primary) in [
        ("accepted", "http_status=204", "contextlattice"),
        ("unavailable", "http_status=503", "local"),
        ("silent", "error=RequestError:curl_exit_17", "local"),
        ("failed", "error=RequestError:fixture curl failed", "local"),
        ("bad-status", "error=CurlError:missing_http_status", "local"),
    ] {
        let repo = root.join(mode);
        fs::create_dir(&repo).unwrap();
        let fallback = repo.join("fallback.md");
        let out = Command::new(bin())
            .env_clear()
            .env("PATH", &fixture_bin)
            .env("FIXTURE_CURL_MODE", mode)
            .envs(Some("LLVM_PROFILE_FILE").zip(std::env::var_os("LLVM_PROFILE_FILE")))
            .current_dir(&repo)
            .args(["publish-automation-summary", "--repo-root"])
            .arg(&repo)
            .args([
                "--sink-order",
                "contextlattice,local",
                "--contextlattice-url",
                "https://fixture.invalid",
                "--context-api-key",
                "",
                "--preformatted-markdown",
                markdown,
                "--json",
            ])
            .arg("--local-path")
            .arg(&fallback)
            .output()
            .unwrap();
        assert!(out.status.success(), "{mode}: {out:?}");
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["ok"], true, "{mode}");
        assert_eq!(report["primary_sink"], primary, "{mode}");
        let attempts = report["attempts"].as_array().unwrap();
        assert_eq!(attempts[0]["sink"], "contextlattice", "{mode}");
        assert_eq!(attempts[0]["detail"], detail, "{mode}");

        let upload = fs::read_to_string(repo.join("upload.conf")).unwrap();
        assert!(upload
            .lines()
            .any(|line| { line.starts_with("data-binary = ") && line.contains(markdown) }));
        let redirected = repo.join("redirected.conf");
        if matches!(mode, "accepted" | "unavailable") {
            let args = fs::read_to_string(repo.join("redirected.args")).unwrap();
            assert!(
                !args.to_ascii_uppercase().contains("POST")
                    && !args.lines().any(|arg| {
                        ["-d", "--data", "--json", "-F", "--form"]
                            .into_iter()
                            .any(|option| arg.starts_with(option))
                    }),
                "{mode}: {args}"
            );
            assert_eq!(
                fs::read_to_string(&redirected).unwrap(),
                "header = \"Accept: application/json\"\n",
                "{mode}"
            );
        } else {
            assert!(!redirected.exists(), "{mode}");
        }

        if primary == "local" {
            assert_eq!(attempts.len(), 2, "{mode}");
            assert_eq!(attempts[0]["ok"], "false", "{mode}");
            assert_eq!(attempts[1]["sink"], "local", "{mode}");
            assert!(fs::read_to_string(&fallback).unwrap().contains(markdown));
        } else {
            assert_eq!(attempts.len(), 1, "{mode}");
            assert_eq!(attempts[0]["ok"], "true", "{mode}");
            assert!(!fallback.exists(), "{mode}");
        }
    }
}

#[test]
fn publish_automation_summary_handles_stdout_json_hyphen_flags_and_py_metadata() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();

    let stdout_json = Command::new(bin())
        .env_remove("AUTOMATION_SUMMARY_CONTEXT_API_KEY")
        .env_remove("CONTEXTLATTICE_API_KEY")
        .env("CONTEXTLATTICE_ORCHESTRATOR_URL", "")
        .env("MEMMCP_ORCHESTRATOR_URL", "http://127.0.0.1:9")
        .args([
            "publish-automation-summary",
            "--repo-root",
            root.to_str().expect("utf8"),
            "--sink-order",
            "stdout",
            "--github-issue",
            "-1",
            "--title",
            "- Hyphen Heading",
            "--summary-body",
            "- Hyphen body line.",
            "--metadata-json",
            r#"{"status": true, "flag": true, "big": 18446744073709551615, "arr": [1, "a"]}"#,
            "--json",
        ])
        .output()
        .expect("stdout json");
    assert_eq!(
        stdout_json.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&stdout_json.stderr)
    );
    let parsed: Value = serde_json::from_slice(&stdout_json.stdout).expect("pure valid json");
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["primary_sink"], "stdout");
    assert_eq!(parsed["metadata"]["status"], true);
    assert_eq!(parsed["context"]["orchestrator_url"], "http://127.0.0.1:9");
    assert!(String::from_utf8_lossy(&stdout_json.stderr).contains("## - Hyphen Heading"));

    let log_file = root.join("rel-meta.log");
    let local_out = Command::new(bin())
        .current_dir(root)
        .args([
            "publish-automation-summary",
            "--repo-root",
            ".",
            "--sink-order",
            "local",
            "--local-path",
            "rel-meta.log",
            "--title",
            "- Hyphen Heading",
            "--summary-body",
            "- Body",
            "--metadata-json",
            r#"{"status": true, "flag": true, "big": 18446744073709551615, "arr": [1, "a"]}"#,
            "--json",
        ])
        .output()
        .expect("local meta");
    assert_eq!(local_out.status.code(), Some(0));
    let local_json: Value = serde_json::from_slice(&local_out.stdout).expect("json");
    assert_eq!(local_json["local_path"], "rel-meta.log");
    assert_eq!(
        local_json["context"]["project"],
        root.file_name()
            .and_then(|s| s.to_str())
            .expect("root name")
    );
    let text = fs::read_to_string(&log_file).expect("read");
    assert!(text.contains("- status: `True`"));
    assert!(text.contains(r#"- metadata: `{"agent_id": "reformed_agent_automation", "arr": [1, "a"], "big": 18446744073709551615, "flag": true}`"#));

    let help = Command::new(bin())
        .env("CONTEXTLATTICE_API_KEY", "super-secret-env-token-12345")
        .args(["publish-automation-summary", "--help"])
        .output()
        .expect("help");
    let help_text = String::from_utf8_lossy(&help.stdout);
    assert!(!help_text.contains("super-secret-env-token-12345"));
}

#[test]
fn publish_automation_summary_reports_local_sink_success_and_failure_in_text() {
    let fixture = tempfile::tempdir().expect("tempdir");
    let root = fixture.path();
    let run = |path: &Path| {
        Command::new(bin())
            .current_dir(root)
            .env_remove("AUTOMATION_SUMMARY_CONTEXT_API_KEY")
            .env_remove("CONTEXTLATTICE_API_KEY")
            .args([
                "publish-automation-summary",
                "--repo-root",
                ".",
                "--sink-order",
                "local",
                "--summary-body",
                "Fixture report.",
                "--local-path",
            ])
            .arg(path)
            .output()
            .expect("publish fixture")
    };

    let log = root.join("croft-manor.log");
    let written = run(&log);
    assert_eq!(written.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&written.stdout).trim(),
        "[publish-automation-summary] ok sink=local attempts=1"
    );
    assert!(fs::read_to_string(&log)
        .unwrap()
        .contains("Fixture report."));

    let blocked = run(&log.join("nested.log"));
    assert_eq!(blocked.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&blocked.stdout).trim(),
        "[publish-automation-summary] failed sink=<none> attempts=1"
    );
}

fn elite_sync_gate(root: &Path, report: &Path, redteam: &str, chaos: &str) -> Command {
    let mut command = Command::new(bin());
    command
        .env_clear()
        .env("HOME", root)
        .env("USERPROFILE", root)
        .current_dir(root)
        .args([
            "run-elite-sync-gate",
            "--repo-root",
            root.to_str().expect("utf8"),
            "--redteam-cmd",
            redteam,
            "--chaos-cmd",
            chaos,
            "--hotpath-cmd",
            "true",
            "--parity-diff-cmd",
            "true",
            "--surface-coverage-cmd",
            "true",
            "--eval-trend-cmd",
            "true",
            "--release-security-cmd",
            "true",
            "--performance-autopilot-cmd",
            "true",
            "--rollback-cmd",
            "true",
            "--report-path",
            report.to_str().expect("utf8"),
            "--json",
        ]);
    for key in ["PATH", "SystemRoot"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        let profile = std::path::PathBuf::from(profile);
        let profile = if profile.starts_with("%t") {
            profile
        } else {
            std::path::absolute(profile).expect("absolute coverage profile path")
        };
        command.env("LLVM_PROFILE_FILE", profile);
    }
    command
}

#[test]
fn elite_sync_gate_aggregates_pass_and_rollback_on_failure() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let report = root.join(".sync-reports/elite.json");

    let pass = elite_sync_gate(root, &report, "true", "true")
        .output()
        .expect("run");
    assert_eq!(
        pass.status.code(),
        Some(0),
        "{}{}",
        String::from_utf8_lossy(&pass.stdout),
        String::from_utf8_lossy(&pass.stderr)
    );
    let p_json: Value = serde_json::from_slice(&pass.stdout).expect("json");
    assert_eq!(p_json["ok"], true);
    assert_eq!(p_json["summary"]["passed_sections"], 8);

    let fail = elite_sync_gate(root, &report, "false", "true")
        .output()
        .expect("run");
    assert_eq!(fail.status.code(), Some(1));
    let f_json: Value = serde_json::from_slice(&fail.stdout).expect("json");
    assert_eq!(f_json["ok"], false);
    assert_eq!(f_json["summary"]["failed_sections"], 1);
    assert_eq!(f_json["rollback"]["ok"], true);
}

#[cfg(unix)]
#[test]
fn elite_sync_gate_compares_chaos_baseline_and_current_reports() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().canonicalize().expect("canonical tempdir");
    let baseline = root.join("Croft Manor baseline.json");
    let current = root.join("current.json");
    let missing_baseline = root.join("missing.json");
    let report = root.join(".sync-reports/elite gate.json");
    let compare_report = root.join(".sync-reports/elite gate-chaos-compare.json");
    let chaos_cmd = "printf '%s\\n' 'report=current.json'";
    let compare_cmd = format!(
        "'{}' compare-adapter-chaos-reports",
        bin().replace('\'', "'\\''")
    );
    let scenario_report = |outcome: &str| {
        serde_json::json!({
            "passed": true,
            "scenario_runs": [{"scenario": "adapter", "actual": {"outcome": outcome}}],
        })
        .to_string()
    };
    fs::write(&baseline, scenario_report("success")).expect("write baseline");
    fs::write(&current, scenario_report("success")).expect("write current report");

    let run = |baseline: &Path, chaos: &str, exit_code| -> Value {
        let output = elite_sync_gate(&root, &report, "true", chaos)
            .args(["--chaos-baseline", baseline.to_str().expect("utf8")])
            .args(["--chaos-compare-cmd", &compare_cmd])
            .output()
            .expect("run gate");
        assert_eq!(
            output.status.code(),
            Some(exit_code),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report: Value = serde_json::from_slice(&output.stdout).expect("gate report");
        assert_eq!(report["summary"]["total_sections"], 9);
        assert_eq!(report["summary"]["failed_sections"], exit_code);
        report
    };

    for (baseline, chaos) in [(&baseline, "true"), (&missing_baseline, chaos_cmd)] {
        let gate = run(baseline, chaos, 1);
        let compare = &gate["sections"]["chaos_compare"];
        assert_eq!(compare["ok"], false);
        assert_eq!(
            compare["reason"],
            "baseline report missing or current chaos report unavailable"
        );
        assert!(!compare_report.exists());
    }

    for (outcome, exit_code, regression_types) in [
        ("success", 0, &[][..]),
        ("error", 1, &["outcome_regression"][..]),
    ] {
        fs::write(&current, scenario_report(outcome)).expect("write current report");
        let gate = run(&baseline, chaos_cmd, exit_code);
        let compare = &gate["sections"]["chaos_compare"];
        assert_eq!(gate["ok"], exit_code == 0);
        assert_eq!(compare["exit_code"], exit_code);
        assert_eq!(
            compare["report_path"],
            compare_report.to_str().expect("utf8")
        );

        let saved: Value =
            serde_json::from_slice(&fs::read(&compare_report).expect("read comparison"))
                .expect("comparison report");
        assert_eq!(saved["baseline"], baseline.to_str().expect("utf8"));
        assert_eq!(saved["current"], current.to_str().expect("utf8"));
        assert_eq!(saved["ok"], exit_code == 0);
        let types: Vec<_> = saved["regressions"]
            .as_array()
            .expect("regressions")
            .iter()
            .map(|regression| regression["type"].as_str().expect("regression type"))
            .collect();
        assert_eq!(types, regression_types);
    }
}

#[test]
fn golden_parity_harness_scans_tui_dir_aliases_and_negative_allow_missing() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let local = tmp.path().join("local");
    let upstream = tmp.path().join("upstream");
    fs::create_dir_all(local.join("crates/hermes-cli/src/commands")).expect("mkdir");
    fs::create_dir_all(local.join("crates/hermes-cli/src/tui")).expect("mkdir tui");
    fs::create_dir_all(upstream.join("hermes_cli")).expect("mkdir");

    fs::write(
        upstream.join("hermes_cli/commands.py"),
        r#"
"""
Docstring escape check: \é
CommandDef("ignored_docstring_cmd", "not real")
"/ignored-dict": "ignored"
"""
# CommandDef("ignored_comment_cmd", "commented out")
# '/ignored-comment-key': "commented out"
COMMAND_REGISTRY: list[CommandDef] = [
    CommandDef('model', "Switch model (provider)", "Configuration",
               aliases=('m', 'mod')),
    CommandDef("raw", "Raw output", "Info"),
    CommandDef("policy", "Policy rules", "Info", cli_only=True),
    CommandDef("sethome", "Set the home channel", "Session",
               gateway_only=True, aliases=("set-home",)),
]
SUBCOMMANDS = {"/raw": ["trace"]}
"#,
    )
    .expect("write upstream");
    fs::write(
        local.join("crates/hermes-cli/src/commands/mod.rs"),
        r#"
pub const SLASH_COMMANDS: &[(&str, &str)] = &[
    ("/model", "Model capability explain why-not"),
    ("/m", "Alias m"),
    ("/mod", "Alias mod"),
    ("/raw", "Raw trace deterministic verify export"),
    ("/policy", "Policy profile strict"),
    ("/objective", "Objective contract profile ledger"),
];
"#,
    )
    .expect("write local cmds");
    fs::write(
        local.join("crates/hermes-cli/src/tui.rs"),
        r#"
fn test_completion_popup_hidden_when_slash_deleted() {}
fn test_completion_popup_hidden_when_modal_or_processing_active() {}
fn test_transcript_hides_system_messages() {}
fn test_transcript_wrap_width_caps_at_80() {}
"#,
    )
    .expect("write tui.rs");
    fs::write(
        local.join("crates/hermes-cli/src/tui/extra.rs"),
        r#"
fn test_find_anchor_line_index_prefers_near_expected_window() {}
fn test_submit_shortcuts_are_detected() {}
fn test_stream_handle() {}
fn test_is_ctrl_c_detection() {}
"#,
    )
    .expect("write tui/extra.rs");

    let report = local.join(".sync-reports/golden.json");
    let out = Command::new(bin())
        .args([
            "run-golden-parity-harness",
            "--repo-root",
            local.to_str().expect("utf8"),
            "--upstream-root",
            upstream.to_str().expect("utf8"),
            "--report",
            report.to_str().expect("utf8"),
            "--allow-missing",
            "-1",
        ])
        .output()
        .expect("run golden");
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rpt: Value = serde_json::from_slice(&fs::read(&report).expect("read")).expect("json");
    assert_eq!(rpt["ok"], true);
    assert_eq!(rpt["missing_commands"], serde_json::json!([]));
    // Gateway-only upstream commands are outside the runtime COMMANDS table.
    assert_eq!(rpt["extra_commands"], serde_json::json!(["/objective"]));
    assert_eq!(rpt["missing_tui_tests"], serde_json::json!([]));
}

#[cfg(unix)]
#[test]
fn golden_parity_drift_reports_use_existing_issue_or_retry_without_label() {
    use std::os::unix::fs::PermissionsExt;

    let sandbox = tempfile::tempdir().unwrap();
    let root = sandbox.path();
    let local = root.join("local");
    let cli = local.join("crates/hermes-cli/src");
    let upstream = root.join("upstream/hermes_cli");
    let mock_bin = root.join("bin");
    for directory in [cli.join("commands"), upstream.clone(), mock_bin.clone()] {
        fs::create_dir_all(directory).unwrap();
    }
    fs::write(
        cli.join("commands/mod.rs"),
        r#"pub const COMMANDS: &[(&str, &str)] = &[("/model", "Select a model")];"#,
    )
    .unwrap();
    fs::write(cli.join("tui.rs"), "").unwrap();
    fs::write(
        upstream.join("commands.py"),
        r#"COMMAND_REGISTRY = [CommandDef("missing", "Absent here", "Info")]"#,
    )
    .unwrap();
    let baseline = root.join("baseline.json");
    fs::write(&baseline, r#"{"max_missing_commands": 2}"#).unwrap();

    let gh = mock_bin.join("gh");
    fs::write(
        &gh,
        r#"#!/bin/sh
set -eu
case "$1 ${2:-}" in
    '--version ')
        printf '%s\n' version >> "$FIXTURE_CALLS"
        [ "$FIXTURE_MODE" != unavailable ];;
    'issue list')
        [ "$#" = 10 ] && [ "$3" = --state ] && [ "$4" = open ] &&
            [ "$5" = --search ] && [ "$6" = '[Parity] Golden Harness Drift in:title' ] &&
            [ "$7" = --json ] && [ "$8" = number,title ] &&
            [ "$9" = --limit ] && [ "${10}" = 1 ] || exit 9
        printf '%s\n' list >> "$FIXTURE_CALLS"
        case "$FIXTURE_MODE" in
            existing) printf '%s\n' '[{"number":42}]';;
            fresh) printf '%s\n' '[]';;
            retry) printf '%s\n' '{}';;
            list-failed) exit 1;;
        esac;;
    'issue comment')
        [ "$3" = 42 ] && [ "$4" = --body ] || exit 9
        printf '%s\n' 'comment 42' >> "$FIXTURE_CALLS"
        printf '%s\n' "$5" > "$FIXTURE_BODY";;
    'issue create')
        [ "$3" = --title ] && [ "$5" = --body ] || exit 9
        case "$4" in
            '[Parity] Golden Harness Drift ('????-??-??')') ;;
            *) exit 9;;
        esac
        printf '%s\n' "$6" > "$FIXTURE_BODY"
        if [ "$#" = 8 ]; then
            [ "$7" = --label ] && [ "$8" = parity ] || exit 9
            printf '%s\n' 'create labelled' >> "$FIXTURE_CALLS"
            [ "$FIXTURE_MODE" != retry ]
        else
            [ "$#" = 6 ] || exit 9
            printf '%s\n' 'create unlabelled' >> "$FIXTURE_CALLS"
        fi;;
    *) exit 9;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).unwrap();

    for (mode, expected_calls) in [
        ("existing", "version\nlist\ncomment 42\n"),
        ("fresh", "version\nlist\ncreate labelled\n"),
        ("list-failed", "version\nlist\ncreate labelled\n"),
        (
            "retry",
            "version\nlist\ncreate labelled\ncreate unlabelled\n",
        ),
        ("unavailable", "version\n"),
    ] {
        let calls = root.join(format!("{mode}.calls"));
        let body = root.join(format!("{mode}.md"));
        let mut command = Command::new(bin());
        command
            .args(["run-golden-parity-harness", "--repo-root"])
            .arg(&local)
            .args(["--upstream-root", "../upstream", "--baseline"])
            .arg(&baseline)
            .arg("--auto-issue")
            .env_clear()
            .env("PATH", &mock_bin)
            .env("HOME", root)
            .env("FIXTURE_MODE", mode)
            .env("FIXTURE_CALLS", &calls)
            .env("FIXTURE_BODY", &body)
            .current_dir(root);
        if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            command.env(
                "LLVM_PROFILE_FILE",
                std::env::current_dir().unwrap().join(profile),
            );
        }
        let output = command.output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(1),
            "{mode}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(fs::read_to_string(calls).unwrap(), expected_calls, "{mode}");
        if mode == "unavailable" {
            assert!(!body.exists());
        } else {
            let body = fs::read_to_string(body).unwrap();
            assert!(body.contains("Missing commands:\n- `/missing`"));
            assert!(body.contains(
                "Missing TUI tests:\n- `test_completion_popup_hidden_when_slash_deleted`"
            ));
            assert!(body.contains(
                "Command contract failures:\n- /model: description missing required terms"
            ));
        }
    }
    let reports = local.join(".sync-reports");
    let report_path = fs::read_dir(reports)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert!(report_path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with("golden-parity-harness-"));
    let report: Value = serde_json::from_slice(&fs::read(report_path).unwrap()).unwrap();
    assert_eq!(report["ok"], false);
    assert_eq!(report["allow_missing_commands"], 2);
    assert_eq!(report["missing_commands"], serde_json::json!(["/missing"]));
}
