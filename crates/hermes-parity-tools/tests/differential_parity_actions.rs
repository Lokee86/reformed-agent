#![cfg(unix)]

use std::{
    env, fs,
    path::Path,
    process::{Command, Output},
};

use serde_json::{json, Value};

fn fixture_command(program: &str, root: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .current_dir(root)
        .env_clear()
        .env("PATH", env::var_os("PATH").unwrap())
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .envs(env::var_os("LLVM_PROFILE_FILE").map(|path| ("LLVM_PROFILE_FILE", path)));
    command
}

fn git(root: &Path, args: &[&str]) {
    let output = fixture_command("git", root)
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(args)
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.com")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.com")
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
}

fn parity_report(
    root: &Path,
    upstream: &str,
    report: &str,
    extra_args: &[&str],
) -> (Output, Value) {
    let output = fixture_command(env!("CARGO_BIN_EXE_hermes-parity-tools"), root)
        .args([
            "run-differential-parity-gate",
            "--local-ref",
            "local",
            "--upstream-ref",
            upstream,
            "--report-path",
            report,
            "--fallback-cmd",
            "printf invoked > .fallback-invoked; exit 7",
        ])
        .args(extra_args)
        .output()
        .unwrap();
    let saved = fs::read(root.join(report))
        .unwrap_or_else(|error| panic!("could not read {report}: {error}; {output:?}"));
    (output, serde_json::from_slice(&saved).unwrap())
}

#[test]
fn parity_reports_missing_gateway_actions_and_missing_refs() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    git(root, &["init", "-b", "upstream"]);

    let source = root.join("crates/hermes-cli/src");
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("cli.rs"), "enum Commands {\n    Gateway,\n}\n").unwrap();
    fs::write(
        source.join("commands.rs"),
        r#"pub const SLASH_COMMANDS: &[(&str, &str)] = &[("/help", "help")];"#,
    )
    .unwrap();
    let gateway = r#"fn run_gateway(action: Option<&str>) {
    match action.unwrap_or("status") {
        "status" | "show" => (),
        "restart" => (),
        _ => (),
    }
}
"#;
    let main = source.join("main.rs");
    fs::write(&main, gateway).unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "Add gateway actions"]);

    git(root, &["switch", "-c", "local"]);
    fs::write(&main, gateway.replace("        \"restart\" => (),\n", "")).unwrap();
    git(root, &["commit", "-am", "Drop the restart action"]);

    let (output, compared) = parity_report(root, "upstream", "actions.json", &[]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(compared["summary"]["missing_top_level"], 0);
    assert_eq!(compared["summary"]["missing_actions"], 1);
    assert_eq!(
        compared["drift"]["actions"]["gateway"]["missing_in_local"],
        json!(["restart"])
    );
    assert_eq!(
        compared["local_surface"]["actions"]["gateway"],
        json!(["show", "status"])
    );

    let (output, missing) = parity_report(root, "missing-upstream", "missing-ref.json", &[]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(missing["ok"], false);
    assert_eq!(missing["reason"], "missing_git_ref");
    assert_eq!(missing["local_ref_exists"], true);
    assert_eq!(missing["upstream_ref_exists"], false);
    assert!(missing.get("fallback").is_none());

    let (output, saved) = parity_report(
        root,
        "missing-upstream",
        "missing-ref-json.json",
        &["--json"],
    );
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(saved["reason"], "missing_git_ref");
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        saved
    );
    assert!(!root.join(".fallback-invoked").exists());
}

#[test]
fn parity_reports_fallback_for_empty_cli_surfaces() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    git(root, &["init", "-b", "upstream"]);

    let source = root.join("crates/hermes-cli/src");
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("cli.rs"), "").unwrap();
    fs::write(source.join("main.rs"), "fn main() {}").unwrap();
    fs::write(source.join("commands.rs"), "const COMMANDS: &[&str] = &[];").unwrap();
    let legacy_cli = root.join("cli.py");
    fs::write(&legacy_cli, "def main(): pass\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "Use the legacy CLI"]);

    git(root, &["switch", "-c", "local"]);
    fs::write(&legacy_cli, "").unwrap();
    git(root, &["commit", "-am", "Leave both CLI surfaces empty"]);

    let (output, saved) = parity_report(root, "upstream", "fallback.json", &["--json"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(saved["reason"], "cli_surface_unavailable_fallback");
    assert_eq!(saved["ok"], false);
    assert_eq!(saved["fallback"]["exit_code"], 7);
    assert_eq!(
        fs::read_to_string(root.join(".fallback-invoked")).unwrap(),
        "invoked"
    );

    let mut printed: Value = serde_json::from_slice(&output.stdout).unwrap();
    let report_path = printed
        .as_object_mut()
        .unwrap()
        .remove("report_path")
        .unwrap();
    assert_eq!(
        fs::canonicalize(report_path.as_str().unwrap()).unwrap(),
        root.join("fallback.json").canonicalize().unwrap()
    );
    assert_eq!(printed, saved);
}
