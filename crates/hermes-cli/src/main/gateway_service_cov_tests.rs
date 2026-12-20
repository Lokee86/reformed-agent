use super::*;

#[test]
fn env_file_pid_and_service_helpers_cover_edge_cases() {
    let dir = tempfile::tempdir().unwrap();
    assert!(parse_simple_env_file(&dir.path().join("missing.env")).is_empty());

    let env_path = dir.path().join("route.env");
    std::fs::write(
        &env_path,
        "# comment\nNO_EQUALS\n =empty_key\nexport FOO='bar'\n",
    )
    .unwrap();
    let parsed = parse_simple_env_file(&env_path);
    assert_eq!(parsed.get("FOO").map(String::as_str), Some("bar"));
    assert_eq!(parsed.len(), 1);

    let empty_pid = dir.path().join("empty.pid");
    std::fs::write(&empty_pid, "  \n").unwrap();
    assert_eq!(read_gateway_pid(&empty_pid), None);

    #[cfg(unix)]
    {
        let nonexistent_pid = i32::MAX as u32;
        assert_eq!(gateway_pid_commandline(nonexistent_pid), None);
        assert!(gateway_pid_terminate(nonexistent_pid).is_err());
    }

    #[cfg(not(target_os = "macos"))]
    {
        uninstall_gateway_service(true).unwrap();
        migrate_legacy_gateway_services(true, false).unwrap();
    }
}
