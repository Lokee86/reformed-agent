//! Compatibility with Hermes' named server map, without connecting to a server.

use super::{assert_no_secret, run, tree, SECRET};
use crate::mcp_config::load_mcp_config;
use std::fs;

#[test]
fn named_servers_keep_their_launch_settings_and_other_yaml() {
    let root = tempfile::tempdir().unwrap();
    let from = root.path().join("hermes");
    let to = root.path().join("new");
    fs::create_dir(&from).unwrap();
    let config = format!(
        r#"custom: {{keep: [1, 2]}}
mcp_servers:
  notes:
    command: fixture-bin
    args: ["--folder", "two words"]
    env: {{MODE: offline}}
  docs:
    url: https://example.invalid/mcp
    headers: {{X-Test: "{SECRET}"}}
  paused:
    command: fixture-disabled
    enabled: false
"#
    );
    fs::write(from.join("config.yaml"), config).unwrap();
    fs::write(from.join("mcp_servers.json"), SECRET).unwrap();
    let before = tree(&from);

    for apply in [false, true] {
        let report = run(&from, &to, apply, false);
        assert!(!report.failed, "{:?}", report.lines);
        assert_no_secret(&report);
        let text = report.lines.join("\n");
        assert!(text.contains("launch settings in mcp_servers.json"));
        assert!(text.contains("separate source file skipped"));
        assert_eq!(to.exists(), apply);
        assert_eq!(tree(&from), before);
    }

    let yaml = to.join("config.yaml");
    let cfg = hermes_config::loader::load_from_yaml(&yaml).unwrap();
    let records = load_mcp_config(&to.join("mcp_servers.json")).unwrap();
    let launched =
        crate::runtime_tool_wiring::session_mcp_server_configs(&cfg.mcp_servers, Some(&records));
    assert_eq!(launched.len(), 2);
    let notes = &launched.iter().find(|(n, _)| n == "notes").unwrap().1;
    assert_eq!(notes.command.as_deref(), Some("fixture-bin"));
    assert_eq!(notes.args, ["--folder", "two words"]);
    assert_eq!(notes.env["MODE"], "offline");
    let docs = &launched.iter().find(|(n, _)| n == "docs").unwrap().1;
    assert_eq!(docs.headers["X-Test"], SECRET);
    assert!(!records.get("paused").unwrap().enabled);
    let value: serde_yaml::Value = serde_yaml::from_slice(&fs::read(yaml).unwrap()).unwrap();
    assert_eq!(value["custom"]["keep"][1], 2);
}

#[test]
fn invalid_or_incompatible_maps_stop_before_writing_anything() {
    let root = tempfile::tempdir().unwrap();
    let from = root.path().join("hermes");
    let to = root.path().join("new");
    fs::create_dir(&from).unwrap();
    fs::write(from.join("SOUL.md"), "fixture").unwrap();
    for value in [
        "[]",
        "{}",
        "{command: tool, url: 'https://example.invalid'}",
        "{command: tool, args: not-a-list}",
        "{command: tool, headers: {}}",
        "{url: 'https://example.invalid', args: []}",
        "{command: tool, enabled: wrong}",
        "{command: tool, enabled: null}",
        "{command: '${TOOL}', enabled: false}",
        "{url: 'https://example.invalid', headers: {X: []}}",
        "{command: tool, tools: {include: [read]}}",
        "{command: tool, name: other}",
        "{url: 'file:///invalid'}",
        "{command: [",
    ] {
        fs::write(
            from.join("config.yaml"),
            format!("mcp_servers:\n  {SECRET}: {value}\n"),
        )
        .unwrap();
        let before = tree(&from);
        for apply in [false, true] {
            let report = run(&from, &to, apply, false);
            assert!(report.failed, "{value}");
            assert_no_secret(&report);
            assert!(report.lines.join("\n").contains("config.yaml"));
            assert!(!to.exists());
            assert_eq!(tree(&from), before);
        }
    }
}

#[test]
fn malformed_server_names_and_shapes_do_not_leak_values() {
    let root = tempfile::tempdir().unwrap();
    let from = root.path().join("hermes");
    let to = root.path().join("new");
    fs::create_dir(&from).unwrap();
    let bad_name = "blank, padded or reserved name";
    for (servers, reason) in [
        ("false", "must be a map or a list"),
        ("{42: {command: tool}}", "names must be text"),
        ("{'': {command: tool}}", bad_name),
        ("{' foo': {command: tool}}", bad_name),
        ("{servers: {command: tool}}", bad_name),
    ] {
        let yaml = format!("private: {SECRET}\nmcp_servers: {servers}\n");
        fs::write(from.join("config.yaml"), yaml).unwrap();
        let report = run(&from, &to, true, false);
        assert!(report.failed);
        assert!(report.lines.join("\n").contains(reason), "{servers}");
        assert_no_secret(&report);
        assert!(!to.exists());
    }
}

#[test]
fn config_size_limit_includes_exactly_64_mib() {
    let root = tempfile::tempdir().unwrap();
    let file = fs::File::create(root.path().join("config.yaml")).unwrap();
    let to = tempfile::tempdir().unwrap();
    // At the limit the zero-filled document reaches the YAML parser.
    for (size, reason) in [
        (64 << 20, "invalid YAML"),
        ((64 << 20) + 1, "larger than 64 MiB"),
    ] {
        file.set_len(size).unwrap();
        let report = run(root.path(), &to.path().join("new"), false, false);
        assert!(report.failed);
        assert!(
            report.lines.join("\n").contains(reason),
            "{:?}",
            report.lines
        );
    }
}

#[test]
fn existing_launch_records_are_never_replaced_or_paired_with_new_settings() {
    let root = tempfile::tempdir().unwrap();
    let from = root.path().join("hermes");
    let to = root.path().join("existing");
    fs::create_dir(&from).unwrap();
    fs::create_dir(&to).unwrap();
    fs::write(
        from.join("config.yaml"),
        "mcp_servers: {a: {command: tool}}",
    )
    .unwrap();
    fs::write(to.join("mcp_servers.json"), "existing").unwrap();
    let before = tree(&to);
    for apply in [false, true] {
        let report = run(&from, &to, apply, true);
        assert!(report.failed);
        assert!(report.lines.join("\n").contains("mcp_servers.json"));
        assert_eq!(tree(&to), before);
    }
    fs::write(to.join("config.yaml"), "already here").unwrap();
    let before = tree(&to);
    assert!(!run(&from, &to, true, true).failed);
    assert_eq!(tree(&to), before);
}

#[test]
fn native_lists_stay_identical_and_empty_maps_need_no_launch_file() {
    let root = tempfile::tempdir().unwrap();
    let from = root.path().join("hermes");
    fs::create_dir(&from).unwrap();
    let yaml = "# preserve layout\nmcp_servers:\n  - name: hello\n    command: fixture\n";
    fs::write(from.join("config.yaml"), yaml).unwrap();
    let native = root.path().join("native");
    assert!(!run(&from, &native, true, false).failed);
    assert_eq!(
        fs::read_to_string(native.join("config.yaml")).unwrap(),
        yaml
    );
    assert!(!native.join("mcp_servers.json").exists());

    let empty = root.path().join("empty");
    fs::write(from.join("config.yaml"), "mcp_servers: {}\n").unwrap();
    assert!(!run(&from, &empty, true, false).failed);
    assert!(
        hermes_config::loader::load_from_yaml(&empty.join("config.yaml"))
            .unwrap()
            .mcp_servers
            .is_empty()
    );
    assert!(!empty.join("mcp_servers.json").exists());
}
