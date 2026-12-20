//! Edges of the guard: data-sink masking, Python job scripts, the depth limit, mentions before
//! runs, budget boundaries, read boundaries and cloud paths. Every file is synthetic and lives in a
//! temporary directory.

use std::fs;
use std::path::Path;

use super::walk::{on_cloud_path, read_script, Budget, Limits, ScriptRead, DEFAULT_LIMITS};
use super::walk_tests::{no_home, oversized, refused, scan, scan_in, script};
use super::{check_gateway_lifecycle, scan_gateway_lifecycle, BLOCKED_MESSAGE};

#[test]
fn masking_reads_and_replaces_only_a_data_sinks_arguments() {
    // The executable is not an argument: a substitution in its path does not end masking.
    assert_eq!(
        scan("/opt/`x`/grep 'hermes gateway restart' notes.txt"),
        (false, None)
    );
    // Nor is it masked: a path that names the command keeps it.
    assert_eq!(scan("\"reformed gateway restart/grep\" x"), (true, None));
}

#[test]
fn a_shell_job_script_is_walked_and_a_python_one_is_not() {
    let home = tempfile::tempdir().unwrap();
    let scripts = home.path().join("scripts");
    fs::create_dir(&scripts).unwrap();
    fs::write(scripts.join("restart.sh"), "hermes gateway restart\n").unwrap();
    fs::write(scripts.join("hop.sh"), "bash ./restart.sh\n").unwrap();
    fs::write(scripts.join("hop.py"), "bash ./restart.sh\n").unwrap();
    let check =
        |script| check_gateway_lifecycle("", Some(script), None, home.path(), DEFAULT_LIMITS);
    assert_eq!(check("hop.sh"), Err(BLOCKED_MESSAGE.into()));
    assert_eq!(check("hop.py"), Ok(()));
}

#[test]
fn string_runner_payloads_spend_the_depth_limit() {
    assert_eq!(
        scan(&format!("{}echo hi", "eval ".repeat(7))),
        (false, None)
    );
    assert_eq!(scan(&format!("{}echo hi", "eval ".repeat(8))), (true, None));
}

#[test]
fn a_substitution_body_is_one_level_deeper_than_its_command() {
    let dir = tempfile::tempdir().unwrap();
    for level in 1..8 {
        let next = format!("bash ./s{}.sh\n", level + 1);
        fs::write(dir.path().join(format!("s{level}.sh")), next).unwrap();
    }
    fs::write(dir.path().join("s8.sh"), "reformed gateway restart\n").unwrap();
    assert_eq!(scan_in("bash ./s1.sh", dir.path()), (true, None));
    // Past the limit a body's chain is left unread, and a body never fails closed.
    assert_eq!(
        scan_in("echo \"$(bash ./s1.sh)\"", dir.path()),
        (false, None)
    );
}

#[test]
fn a_mentioned_shell_text_is_not_run_until_a_shell_runs_it() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    oversized(cwd.join("big.sh"));
    fs::write(cwd.join("notes.txt"), "./big.sh\n").unwrap();
    assert_eq!(scan_in("./notes.txt holds notes", cwd), (false, None));
    assert!(refused(scan_in(
        "./notes.txt holds notes; bash ./notes.txt",
        cwd
    )));
}

#[test]
fn an_empty_script_costs_no_budget() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("e.sh"), "").unwrap();
    let one_line = Limits {
        lines: 1,
        ..DEFAULT_LIMITS
    };
    let result = scan_gateway_lifecycle("bash e.sh", Some(dir.path()), no_home(), one_line);
    assert_eq!(result, (false, None));
}

#[test]
fn the_default_line_limit_is_64_kib_of_characters() {
    let limit = 64 * 1024;
    assert_eq!(scan(&"x".repeat(limit)), (false, None));
    assert!(refused(scan(&"x".repeat(limit + 1))));
}

#[test]
fn the_line_budget_spans_texts() {
    let mut budget = Budget::new(Limits {
        lines: 3,
        ..DEFAULT_LIMITS
    });
    assert!(budget.charge_text("a\nb", false));
    assert!(!budget.charge_text("c\nd", false));
    assert!(budget.charge_text("e", false));
}

#[test]
fn a_script_of_exactly_the_read_limit_is_read() {
    let dir = tempfile::tempdir().unwrap();
    let path = script(dir.path().join("x.sh"), &"x".repeat(16), None);
    assert!(
        matches!(read_script(&path, 16, no_home()), ScriptRead::Text(text) if text.len() == 16)
    );
    assert!(matches!(
        read_script(&path, 15, no_home()),
        ScriptRead::Unsafe(_)
    ));
}

#[test]
fn cloud_paths_need_a_provider_folder_directly_under_library() {
    assert!(on_cloud_path(Path::new(
        "/Users/me/Library/CloudStorage/x.sh"
    )));
    assert!(on_cloud_path(Path::new(
        "/Users/me/Library/Mobile Documents/x.sh"
    )));
    assert!(!on_cloud_path(Path::new("/Users/me/Library/Caches/x.sh")));
    assert!(!on_cloud_path(Path::new("/srv/Mobile Documents/x.sh")));
}

#[cfg(unix)]
#[test]
fn a_link_into_a_cloud_folder_is_a_cloud_path() {
    let dir = tempfile::tempdir().unwrap();
    let cloud = dir.path().join("Library").join("CloudStorage");
    fs::create_dir_all(&cloud).unwrap();
    fs::write(cloud.join("x.sh"), "echo hi\n").unwrap();
    let link = dir.path().join("run.sh");
    std::os::unix::fs::symlink(cloud.join("x.sh"), &link).unwrap();
    assert!(on_cloud_path(&link));
}
