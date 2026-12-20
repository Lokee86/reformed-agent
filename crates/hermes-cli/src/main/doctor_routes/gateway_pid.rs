fn append_gateway_check(cli: &Cli, checks: &mut Vec<serde_json::Value>) {
    let pid_path = gateway_pid_path_for_cli(cli);
    let (pid, live) = match gateway_pid_record(&pid_path) {
        Ok(Some((pid, _))) => (Some(pid), gateway_record_is_live(cli, pid)),
        Ok(None) => (None, Ok(false)),
        Err(err) => (None, Err(err)),
    };
    checks.push(gateway_pid_diagnostic(&pid_path, pid, live));
}

// A missing record is different from one we cannot safely inspect. Read the
// same regular file for diagnostics and for any later identity-checked repair.
fn gateway_pid_record(path: &Path) -> std::io::Result<Option<(u32, hermes_config::NoFollowRead)>> {
    match std::fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
        Ok(_) => {}
    }
    let read = hermes_config::read_regular_file_no_follow(path).map_err(std::io::Error::other)?;
    let pid = parse_gateway_pid(&read.content)
        .filter(|pid| *pid > 0 && (!cfg!(unix) || *pid <= i32::MAX as u32))
        .ok_or(std::io::ErrorKind::InvalidData)?;
    Ok(Some((pid, read)))
}

fn gateway_pid_diagnostic(
    pid_path: &Path,
    pid: Option<u32>,
    live: std::io::Result<bool>,
) -> serde_json::Value {
    println!(
        "  gateway pid... {}",
        match live {
            Ok(true) => "✓",
            Ok(false) => "(not running)",
            Err(_) => "(could not verify)",
        }
    );
    serde_json::json!({
        "name": "gateway_pid",
        "ok": matches!(live, Ok(true)),
        "verified": live.is_ok(),
        "pid": pid,
        "pid_path": pid_path.display().to_string()
    })
}

fn append_gateway_pid_debug(report: &mut String, cli: &Cli) {
    let pid_path = gateway_pid_path_for_cli(cli);
    match gateway_pid_record(&pid_path) {
        Ok(Some((pid, _))) => report.push_str(&format!(
            "- gateway_pid: {} (alive={})\n",
            pid,
            gateway_record_is_live(cli, pid)
                .map(|live| live.to_string())
                .unwrap_or_else(|_| "unknown".to_string())
        )),
        Ok(None) => report.push_str("- gateway_pid: none\n"),
        Err(_) => report.push_str("- gateway_pid: unreadable (alive=unknown)\n"),
    }
}

fn check_gateway_pid_file(cli: &Cli, actions: &mut Vec<serde_json::Value>) {
    let path = gateway_pid_path_for_cli(cli);
    match gateway_pid_record(&path) {
        Ok(None) => {}
        Ok(Some((pid, read))) => {
            repair_gateway_record(actions, &path, read, pid, gateway_record_is_live(cli, pid));
        }
        Err(_) => actions.push(serde_json::json!({
            "ok": true, "status": "noop",
            "detail": format!("pid file {} is unreadable; left unchanged", path.display()),
        })),
    }
}

fn repair_gateway_record(
    actions: &mut Vec<serde_json::Value>,
    path: &Path,
    read: hermes_config::NoFollowRead,
    pid: u32,
    live: std::io::Result<bool>,
) {
    match live {
        Ok(false) => push_self_heal_io_result(
            actions,
            // A new gateway can replace its record whilst we check the previous owner.
            hermes_config::remove_file_no_follow(path, read).map_err(std::io::Error::other),
            format!(
                "removed stale gateway pid file {} (pid {})",
                path.display(),
                pid
            ),
            &format!("remove stale pid {} failed", path.display()),
        ),
        Ok(true) => actions.push(serde_json::json!({
            "ok": true, "status": "noop",
            "detail": format!("gateway pid {} is active", pid),
        })),
        Err(_) => actions.push(serde_json::json!({
            "ok": false, "status": "warn",
            "detail": format!("could not verify gateway pid {pid}, left the record unchanged"),
        })),
    }
}

#[cfg(test)]
mod gateway_pid_repair_tests {
    use super::*;

    #[test]
    fn doctor_distinguishes_missing_invalid_and_stale_pid_records() {
        use clap::Parser;

        let dir = tempfile::tempdir().unwrap();
        let cli = Cli::parse_from([
            "reformed",
            "--config-dir",
            dir.path().to_str().unwrap(),
            "doctor",
        ]);
        let path = gateway_pid_path_for_cli(&cli);
        let invalid = dir.path().join("invalid\0name");
        assert!(gateway_pid_record(&invalid).is_err());
        let inspect = || {
            let mut checks = Vec::new();
            let mut report = String::new();
            append_gateway_check(&cli, &mut checks);
            append_gateway_pid_debug(&mut report, &cli);
            (checks.remove(0), report)
        };
        let mut actions = Vec::new();
        check_gateway_pid_file(&cli, &mut actions);
        assert!(actions.is_empty());
        let (missing, report) = inspect();
        assert_eq!(missing["verified"], true);
        assert_eq!(report, "- gateway_pid: none\n");
        for raw in ["not a pid", "0", "{\"pid\":0}"] {
            std::fs::write(&path, raw).unwrap();
            let (diagnostic, report) = inspect();
            assert_eq!(diagnostic["verified"], false);
            assert_eq!(diagnostic["ok"], false);
            assert!(report.contains("alive=unknown"));
            check_gateway_pid_file(&cli, &mut actions);
            assert_eq!(actions.pop().unwrap()["status"], "noop");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
        }
        write_gateway_pid(&path, 2_000_000_000).unwrap();
        let (stale, report) = inspect();
        assert_eq!(stale["verified"], true);
        assert_eq!(stale["ok"], false);
        assert!(report.contains("alive=false"));
        check_gateway_pid_file(&cli, &mut actions);
        assert_eq!(actions[0]["status"], "fixed");
        assert!(!path.exists());
    }

    #[test]
    fn a_verified_live_owner_keeps_its_pid_record() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("gateway.pid");
        write_gateway_pid(&path, 41).unwrap();
        let read = hermes_config::read_regular_file_no_follow(&path).unwrap();
        let mut actions = Vec::new();
        repair_gateway_record(&mut actions, &path, read, 41, Ok(true));
        assert_eq!(actions[0]["status"], "noop");
        assert_eq!(read_gateway_pid(&path), Some(41));
    }

    #[test]
    fn leaves_an_unverified_or_replaced_gateway_record_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gateway.pid");
        write_gateway_pid(&path, 41).unwrap();
        let denied = || Err(std::io::ErrorKind::PermissionDenied.into());
        let unknown = gateway_pid_diagnostic(&path, Some(41), denied());
        assert_eq!(unknown["verified"], false);
        assert_eq!(unknown["ok"], false);
        let stale = gateway_pid_diagnostic(&path, Some(41), Ok(false));
        assert_eq!(stale["verified"], true);
        assert_eq!(stale["ok"], false);
        assert_eq!(
            gateway_pid_diagnostic(&path, Some(41), Ok(true))["ok"],
            true
        );
        let mut actions = Vec::new();
        let read = || hermes_config::read_regular_file_no_follow(&path).unwrap();
        repair_gateway_record(&mut actions, &path, read(), 41, denied());
        assert_eq!(actions[0]["status"], "warn");
        assert_eq!(read_gateway_pid(&path), Some(41));
        let old = read();
        write_gateway_pid(&path, 42).unwrap();
        repair_gateway_record(&mut actions, &path, old, 41, Ok(false));
        assert_eq!(actions[1]["ok"], false);
        assert_eq!(read_gateway_pid(&path), Some(42));
        repair_gateway_record(&mut actions, &path, read(), 42, Ok(false));
        assert_eq!(actions[2]["status"], "fixed");
        assert!(!path.exists());
    }
}
