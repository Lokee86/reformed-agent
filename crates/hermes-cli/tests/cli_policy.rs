//! Binary-level integration tests for `reformed policy`.

use assert_cmd::Command;

#[test]
fn cli_policy_validate_succeeds_and_rejects_invalid_and_oneshot() {
    let dir = tempfile::tempdir().expect("tempdir");
    let valid_file = dir.path().join("policy.json");
    std::fs::write(
        &valid_file,
        r#"{"schema_version":1,"organization":"Example Corp","limits":{"max_permission_mode":"supervised"}}"#,
    )
    .expect("write valid policy");

    let mut ok_cmd = Command::cargo_bin("reformed").expect("reformed binary");
    ok_cmd.env("HERMES_HOME", dir.path());
    ok_cmd.args([
        "policy",
        "validate",
        "--file",
        valid_file.to_str().expect("utf8 path"),
        "--json",
    ]);
    let out = ok_cmd.assert().success().get_output().stdout.clone();
    let parsed: serde_json::Value = serde_json::from_slice(&out).expect("valid json");
    assert_eq!(parsed["action"], "validate");
    assert_eq!(parsed["active"], serde_json::Value::Null);
    assert_eq!(parsed["schema_valid"], true);

    let invalid_file = dir.path().join("bad.json");
    std::fs::write(&invalid_file, r#"{"schema_version":99,"organization":"X"}"#)
        .expect("write bad");
    let mut bad_cmd = Command::cargo_bin("reformed").expect("reformed binary");
    bad_cmd.env("HERMES_HOME", dir.path());
    bad_cmd.args([
        "policy",
        "validate",
        "--file",
        invalid_file.to_str().expect("utf8 path"),
    ]);
    bad_cmd.assert().failure();

    let mut oneshot_cmd = Command::cargo_bin("reformed").expect("reformed binary");
    oneshot_cmd.env("HERMES_HOME", dir.path());
    oneshot_cmd.args(["-z", "hello", "policy", "status"]);
    oneshot_cmd.assert().failure();
}
