use std::ffi::OsStr;
use std::io::Write as _;
use std::path::PathBuf;
use std::time::Duration;

use super::{rerun_test_isolated, rerun_test_isolated_with_timeout};

const STAGE: &str = "HERMES_PARITY_W6R4_RERUN_STAGE";
const PROBE: &str = "GIT_W6R4_PROBE";
const TEST: &str = "rerun_test_isolated_removes_inherited_git_variables";

fn assert_child_passed(output: std::process::Output) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let ok = output.status.success() && stdout.contains("1 passed");
    assert!(ok, "stdout:\n{stdout}\nstderr:\n{stderr}");
}

#[test]
fn rerun_test_isolated_removes_inherited_git_variables() {
    match std::env::var_os(STAGE).as_deref().and_then(OsStr::to_str) {
        Some("inner") => assert_eq!(std::env::var_os(PROBE), None),
        Some("outer") => {
            assert_eq!(std::env::var_os(PROBE).as_deref(), Some(OsStr::new("1")));
            let home = PathBuf::from(std::env::var_os("HOME").unwrap());
            assert_child_passed(rerun_test_isolated(
                module_path!(),
                TEST,
                &home,
                &[(STAGE, OsStr::new("inner"))],
            ));
        }
        _ => {
            let home = tempfile::tempdir().unwrap();
            assert_child_passed(rerun_test_isolated(
                module_path!(),
                TEST,
                home.path(),
                &[(STAGE, OsStr::new("outer")), (PROBE, OsStr::new("1"))],
            ));
        }
    }
}

#[test]
fn rerun_test_isolated_times_out_with_diagnostics() {
    if std::env::var_os(STAGE).as_deref() == Some(OsStr::new("hang")) {
        #[cfg(unix)]
        let mut descendant = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .expect("spawn descendant holding pipes");
        println!("hanging-stdout");
        eprintln!("hanging-stderr");
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
        std::thread::sleep(Duration::from_secs(10));
        #[cfg(unix)]
        let _ = descendant.wait();
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let started = std::time::Instant::now();
    let err = std::panic::catch_unwind(|| {
        rerun_test_isolated_with_timeout(
            module_path!(),
            "rerun_test_isolated_times_out_with_diagnostics",
            home.path(),
            &[(STAGE, OsStr::new("hang"))],
            Duration::from_secs(1),
        );
    })
    .expect_err("hanging child must time out");
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(4),
        "timeout blocked on descendant holding pipes: {elapsed:?}"
    );
    let msg = err.downcast_ref::<String>().expect("timeout panic message");
    assert!(
        msg.contains("timed out")
            && msg.contains("hanging-stdout")
            && msg.contains("hanging-stderr"),
        "unexpected panic: {msg}"
    );
}
