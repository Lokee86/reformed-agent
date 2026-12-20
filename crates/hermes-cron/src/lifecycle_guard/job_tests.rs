//! The job entry point: a job's prompt and script, scanned together.

use std::fs;
use std::path::Path;

use super::tests::posix;
use super::walk::{Limits, DEFAULT_LIMITS};
use super::*;

fn check(
    prompt: &str,
    script: Option<&str>,
    workdir: Option<&Path>,
    home: &Path,
) -> Result<(), String> {
    let workdir = workdir.map(|dir| dir.to_string_lossy().into_owned());
    check_gateway_lifecycle(prompt, script, workdir.as_deref(), home, DEFAULT_LIMITS)
}

#[test]
fn check_job_refuses_a_lifecycle_prompt_with_the_upstream_message() {
    let job = CronJob::new("0 * * * *", "Run `hermes gateway restart` now");
    match check_job(&job) {
        Err(CronError::InvalidJob(message)) => assert_eq!(message, BLOCKED_MESSAGE),
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert!(check_job(&CronJob::new("0 * * * *", "Summarise the inbox")).is_ok());
}

#[test]
fn job_scripts_are_read_from_the_scripts_directory_or_scanned_inline() {
    let home = tempfile::tempdir().unwrap();
    let scripts = home.path().join("scripts");
    fs::create_dir(&scripts).unwrap();
    fs::write(
        scripts.join("bounce.sh"),
        "systemctl --user restart hermes-gateway\n",
    )
    .unwrap();
    fs::write(scripts.join("ok.sh"), "echo fine\n").unwrap();
    fs::write(scripts.join("empty.sh"), "").unwrap();
    fs::write(scripts.join("tool"), b"\x7fELF\x02hermes gateway restart").unwrap();
    fs::write(scripts.join("restart.sh"), "hermes gateway restart\n").unwrap();
    let home = home.path();

    assert_eq!(
        check("", Some("bounce.sh"), None, home),
        Err(BLOCKED_MESSAGE.into())
    );
    assert_eq!(
        check("", Some(&posix(&scripts.join("bounce.sh"))), None, home),
        Err(BLOCKED_MESSAGE.into())
    );
    assert_eq!(check("Report", Some("ok.sh"), None, home), Ok(()));
    assert_eq!(check("Report", Some("empty.sh"), None, home), Ok(()));
    assert_eq!(check("Report", Some("tool"), None, home), Ok(()));
    assert_eq!(check("Report", Some("  "), None, home), Ok(()));
    // Inline script text runs in the job's working directory.
    assert_eq!(
        check("", Some("reformed gateway stop"), None, home),
        Err(BLOCKED_MESSAGE.into())
    );
    assert_eq!(
        check("", Some("bash ./restart.sh"), Some(&scripts), home),
        Err(BLOCKED_MESSAGE.into())
    );
    // The prompt and the script are scanned together.
    assert_eq!(
        check("hermes gateway", Some("echo restart"), None, home),
        Ok(())
    );
    assert_eq!(
        check("launchctl kickstart", Some("ai.hermes.gateway"), None, home),
        Err(BLOCKED_MESSAGE.into())
    );
}

#[test]
fn python_job_scripts_get_the_direct_scan_under_the_budget() {
    let home = tempfile::tempdir().unwrap();
    let scripts = home.path().join("scripts");
    fs::create_dir(&scripts).unwrap();
    // A data path the shell walk would take for a command is not read for a Python script.
    fs::write(
        scripts.join("big.sh"),
        "x".repeat(super::walk::MAX_REFERENCED_SCRIPT_BYTES + 1),
    )
    .unwrap();
    fs::write(
        scripts.join("report.py"),
        "import os\nos.path.exists('./big.sh')\n",
    )
    .unwrap();
    fs::write(
        scripts.join("bounce.py"),
        "import os\nos.system('hermes gateway restart')\n",
    )
    .unwrap();
    fs::write(scripts.join("small.py"), "x = 1\n").unwrap();
    fs::write(
        scripts.join("long.py"),
        format!("x = 1\n{}\n", "y".repeat(40)),
    )
    .unwrap();
    let home = home.path();

    assert_eq!(check("Report", Some("report.py"), None, home), Ok(()));
    assert_eq!(
        check("", Some("bounce.py"), None, home),
        Err(BLOCKED_MESSAGE.into())
    );
    let limits = Limits {
        line_bytes: 16,
        ..DEFAULT_LIMITS
    };
    assert_eq!(
        check_gateway_lifecycle("Report", Some("small.py"), None, home, limits),
        Ok(())
    );
    let refused =
        check_gateway_lifecycle("Report", Some("long.py"), None, home, limits).unwrap_err();
    assert!(
        refused.contains("the scan budget was exhausted (text at depth 0)"),
        "{refused}"
    );
}

#[test]
fn unscannable_job_scripts_are_refused_with_the_reason() {
    let home = tempfile::tempdir().unwrap();
    let scripts = home.path().join("scripts");
    fs::create_dir(&scripts).unwrap();
    fs::write(
        scripts.join("big.sh"),
        "x".repeat(super::walk::MAX_REFERENCED_SCRIPT_BYTES + 1),
    )
    .unwrap();
    let cloud = home.path().join("Library").join("CloudStorage");
    fs::create_dir_all(&cloud).unwrap();
    fs::write(cloud.join("job.sh"), "echo hi\n").unwrap();
    fs::write(scripts.join("cron_jobs.db"), "SQLite format 3\0").unwrap();
    let home = home.path();

    #[cfg(unix)]
    {
        let db = check("", Some("cron_jobs.db"), None, home).unwrap_err();
        assert!(db.contains(super::walk::REASON_SQLITE), "{db}");
    }
    // A device path is refused before anything probes it.
    let pipe = check("", Some("//./pipe/reformed-test"), None, home).unwrap_err();
    assert!(pipe.contains(super::walk::REASON_SPECIAL), "{pipe}");
    let refused = check("", Some("big.sh"), None, home).unwrap_err();
    assert!(
        refused.starts_with("Blocked: the lifecycle guard could not scan this cron job"),
        "{refused}"
    );
    assert!(refused.contains(super::walk::REASON_SIZE), "{refused}");
    assert_eq!(
        check("", Some(&posix(&cloud.join("job.sh"))), None, home),
        Err(CLOUD_SCRIPT_MESSAGE.into())
    );
    let limits = Limits {
        bytes: 8,
        ..DEFAULT_LIMITS
    };
    let refused = check_gateway_lifecycle("echo 123456789", None, None, home, limits).unwrap_err();
    assert!(
        refused.contains("the scan budget was exhausted (text at depth 0)"),
        "{refused}"
    );
}

#[test]
fn database_paths_named_in_prose_are_allowed() {
    let home = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let state = home.path().join("state.db");
    fs::write(&state, "SQLite format 3\0").unwrap();
    let data = elsewhere.path().join("data.db");
    fs::write(&data, "SQLite format 3\0").unwrap();
    let home = home.path();
    for prompt in [
        "Summarise the table (/tmp/missing.db) each morning".to_string(),
        "/x/data.db is the database".to_string(),
        "DBS=(/x/a.db)".to_string(),
        "cat > x.py <<'EOF'\nconn = sqlite3.connect('/x/a.db')\nEOF\npython3 x.py".to_string(),
        format!("{} is the database", posix(&data)),
        format!("Summarise {}", posix(&state)),
        format!("{} is the database", posix(&state)),
        format!(
            "Back up the sessions database ({}) each night",
            posix(&state)
        ),
    ] {
        assert_eq!(check(&prompt, None, None, home), Ok(()), "{prompt}");
    }
    // Running a database in the home would open it.
    #[cfg(unix)]
    {
        let refused = check(&format!("bash {}", posix(&state)), None, None, home);
        assert!(
            refused
                .as_ref()
                .is_err_and(|r| r.contains(super::walk::REASON_SQLITE)),
            "{refused:?}"
        );
    }
}
