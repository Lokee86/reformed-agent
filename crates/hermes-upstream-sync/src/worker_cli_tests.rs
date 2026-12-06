//! The `worker` flags against `tests/fixtures/worker-cli.json`: for each
//! case, what the script's argument parser made of the command line and
//! environment, rebuilt by `gen_worker_cli.py` (checked by
//! `tests/test_upstream_webhook_worker_parity.py`). A case's `port` gives
//! what the port does where it differs on purpose.

use std::ffi::OsString;
use std::path::Path;
use std::sync::LazyLock;

use hermes_py::{loads, path_str, str_of, Py};

use crate::worker_cli::{Strategy, WorkerArgs};
use crate::{parse, Cli, Command};

static FIXTURE: LazyLock<Py> =
    LazyLock::new(|| loads(include_str!("../tests/fixtures/worker-cli.json")).unwrap());

fn cases() -> &'static [Py] {
    match FIXTURE.get("cases") {
        Some(Py::List(cases)) => cases,
        _ => panic!("no cases"),
    }
}

/// The case's command line parsed with its environment.
fn parsed(case: &Py) -> Result<Cli, clap::Error> {
    let env = case.get("env").cloned().unwrap_or(Py::dict::<String>([]));
    let Some(Py::List(argv)) = case.get("argv") else {
        panic!("no argv")
    };
    let args = ["hermes-upstream-sync", "worker"]
        .into_iter()
        .map(OsString::from)
        .chain(argv.iter().map(|arg| OsString::from(str_of(arg))));
    parse(args, &|name| env.get(name).map(str_of))
}

/// The flags as argparse names them, the script's checkout as `<repo>`.
fn namespace(log_level: &str, args: &WorkerArgs) -> Py {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let root = path_str(&std::fs::canonicalize(root).unwrap());
    let text = |value: &str| Py::Str(value.to_string());
    let int = |value: i64| Py::Int(value.into());
    let repo_root = match path_str(&args.repo_root) {
        given if given == root => "<repo>".to_string(),
        given => given,
    };
    Py::dict([
        ("log_level", text(log_level)),
        ("repo_root", text(&repo_root)),
        ("backend", text("sqlite")),
        ("sqlite_path", text(&path_str(&args.sqlite_path))),
        ("poll_interval_sec", Py::Int(args.poll_interval_sec.into())),
        ("max_attempts", int(args.max_attempts)),
        ("sync_timeout_sec", int(args.sync_timeout_sec)),
        (
            "strategy",
            text(match args.strategy {
                Strategy::Merge => "merge",
                Strategy::CherryPick => "cherry-pick",
            }),
        ),
        ("strict_risk_gate", Py::Bool(true)),
        ("allow_risk_paths", Py::Bool(args.allow_risk_paths)),
        ("conflict_label", text(&args.conflict_label)),
        ("no_tests", Py::Bool(args.no_tests)),
        ("no_redteam_gate", Py::Bool(args.no_redteam_gate)),
        ("redteam_cmd", text(&args.redteam_cmd)),
        ("elite_gate", Py::Bool(args.elite_gate)),
        ("elite_cmd", text(&args.elite_cmd)),
        ("elite_rollback_cmd", text(&args.elite_rollback_cmd)),
        ("no_pr", Py::Bool(args.no_pr)),
        ("draft_pr", Py::Bool(args.draft_pr)),
        ("pr_labels", text(&args.pr_labels)),
        (
            "disable_parity_drift_check",
            Py::Bool(args.disable_parity_drift_check),
        ),
        ("parity_upstream_ref", text(&args.parity_upstream_ref)),
        ("parity_parent_issue", int(args.parity_parent_issue)),
        ("parity_labels", text(&args.parity_labels)),
        (
            "no_parity_open_issues",
            Py::Bool(args.no_parity_open_issues),
        ),
        (
            "disable_global_parity_check",
            Py::Bool(args.disable_global_parity_check),
        ),
        (
            "global_parity_parent_issue",
            int(args.global_parity_parent_issue),
        ),
        ("global_parity_labels", text(&args.global_parity_labels)),
        (
            "no_global_parity_open_issues",
            Py::Bool(args.no_global_parity_open_issues),
        ),
        (
            "global_parity_max_queue_commits",
            int(args.global_parity_max_queue_commits),
        ),
        (
            "allow_python_test_surfaces",
            Py::Bool(args.allow_python_test_surfaces),
        ),
        ("assist_cmd", text(&args.assist_cmd)),
        (
            "disable_summary_publish",
            Py::Bool(args.disable_summary_publish),
        ),
        ("summary_sink_order", text(&args.summary_sink_order)),
        (
            "summary_contextlattice_url",
            text(&args.summary_contextlattice_url),
        ),
        (
            "summary_context_project",
            text(&args.summary_context_project),
        ),
        (
            "summary_context_topic_path",
            text(&args.summary_context_topic_path),
        ),
        (
            "summary_context_file_name",
            text(&args.summary_context_file_name),
        ),
        (
            "summary_context_timeout_secs",
            Py::Float(args.summary_context_timeout_secs),
        ),
        (
            "summary_context_api_key",
            text(&args.summary_context_api_key),
        ),
        ("summary_github_issue", int(args.summary_github_issue)),
        ("summary_local_path", text(&args.summary_local_path)),
        (
            "disable_upkeep_commit_queue",
            Py::Bool(args.disable_upkeep_commit_queue),
        ),
        (
            "upkeep_commit_parent_issue",
            int(args.upkeep_commit_parent_issue),
        ),
        ("upkeep_commit_labels", text(&args.upkeep_commit_labels)),
        (
            "upkeep_commit_state_path",
            text(&args.upkeep_commit_state_path),
        ),
        (
            "upkeep_commit_max_per_event",
            int(args.upkeep_commit_max_per_event),
        ),
    ])
}

fn worker(cli: Cli) -> (String, Box<WorkerArgs>) {
    match cli.command {
        Command::Worker(args) => (cli.log_level, args),
        Command::Listen(_) => panic!("not the worker"),
    }
}

#[test]
fn the_flags_defaults_and_environment_are_the_scripts() {
    for case in cases() {
        let expected = case.get("port").or(case.get("expected")).unwrap();
        let got = match parsed(case) {
            Ok(cli) => {
                let (level, args) = worker(cli);
                let assist = case.get("expected").and_then(|e| e.get("assist")).unwrap();
                Py::dict([
                    ("args", namespace(&level, &args)),
                    ("assist", assist.clone()),
                ])
            }
            Err(error) if expected.get("exit").is_none() => panic!("{error}"),
            Err(error) => Py::dict([("exit", Py::Int(error.exit_code().into()))]),
        };
        assert_eq!(&got, expected, "{}", hermes_py::dumps(case, None, false));
    }
}

/// The loop's settings from the flags are what the loop tests build from
/// the script's own parsed flags, the assist hook from the environment
/// included.
#[cfg(unix)]
#[test]
fn the_flags_reach_the_loop_as_the_script_passes_them() {
    for case in cases() {
        let expected = case.get("expected").unwrap();
        let (Ok(cli), Some(names)) = (parsed(case), expected.get("args")) else {
            continue;
        };
        let (_, args) = worker(cli);
        let env = case.get("env").cloned().unwrap_or(Py::dict::<String>([]));
        let mut config =
            crate::worker_cli::config(&args, env.get("UPSTREAM_SYNC_ASSIST_CMD").map(str_of));
        let mut settings = names.clone();
        settings.set("assist_cmd", expected.get("assist").unwrap().clone());
        let want =
            crate::worker_loop_tests::config(&args.repo_root, &Py::dict([("settings", settings)]));
        config.now = want.now;
        let case = hermes_py::dumps(case, None, false);
        assert_eq!(format!("{config:?}"), format!("{want:?}"), "{case}");
    }
}

#[test]
fn the_api_key_from_the_environment_is_not_in_the_help() {
    let env = |name: &str| (name == "CONTEXTLATTICE_API_KEY").then(|| "key-in-env-5e1".to_string());
    let args = ["hermes-upstream-sync", "worker", "--help"].map(OsString::from);
    let help = parse(args, &env).err().unwrap().to_string();
    assert!(help.contains("--summary-context-api-key"), "{help}");
    assert!(!help.contains("key-in-env-5e1"), "{help}");
}
