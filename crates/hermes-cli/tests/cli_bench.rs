use std::process::Command;

#[test]
fn cli_bench_subcommand_runs_offline_and_rejects_invalid_iterations() {
    let bin = env!("CARGO_BIN_EXE_reformed");

    let ok = Command::new(bin)
        .args(["bench", "--iterations", "2", "--json"])
        .output()
        .expect("run reformed bench");
    assert!(
        ok.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let parsed: serde_json::Value =
        serde_json::from_slice(&ok.stdout).expect("valid bench JSON output");
    assert_eq!(parsed["iterations"], 2);
    assert_eq!(parsed["skill_guard_mode"], "strict");

    let bad = Command::new(bin)
        .args(["bench", "--iterations", "0"])
        .output()
        .expect("run reformed bench with invalid iterations");
    assert_eq!(bad.status.code(), Some(2));
}
