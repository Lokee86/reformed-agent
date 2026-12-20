use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::mount_guard::{
    cwd_bind_refusal, host_cwd_mount_refusal, parse_volume_spec, requested_volumes_map,
    resolve_path,
};

pub(super) struct SavedEnv(Vec<(&'static str, Option<std::ffi::OsString>)>);

impl SavedEnv {
    pub(super) fn set(pairs: &[(&'static str, Option<&Path>)]) -> Self {
        let mut saved = Vec::with_capacity(pairs.len());
        for &(key, val) in pairs {
            saved.push((key, std::env::var_os(key)));
            match val {
                Some(p) => std::env::set_var(key, p),
                None => std::env::remove_var(key),
            }
        }
        Self(saved)
    }
}

impl Drop for SavedEnv {
    fn drop(&mut self) {
        for (key, old) in self.0.drain(..) {
            match old {
                Some(val) => std::env::set_var(key, val),
                None => std::env::remove_var(key),
            }
        }
    }
}

pub(super) struct GuardLayout {
    _temp: tempfile::TempDir,
    pub(super) root: PathBuf,
    pub(super) home: PathBuf,
    pub(super) hermes_root: PathBuf,
    pub(super) profile: PathBuf,
    pub(super) project: PathBuf,
}

impl GuardLayout {
    pub(super) fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let home = root.join("home");
        let hermes_root = home.join(".hermes");
        let profile = hermes_root.join("profiles").join("work");
        let project = home.join("projects").join("app");
        for dir in [&profile, &project] {
            std::fs::create_dir_all(dir).unwrap();
        }
        Self {
            _temp: temp,
            root,
            home,
            hermes_root,
            profile,
            project,
        }
    }

    pub(super) fn bind_env(&self) -> SavedEnv {
        SavedEnv::set(&[
            ("HOME", Some(&self.home)),
            ("USERPROFILE", Some(&self.home)),
            ("HERMES_REAL_HOME", Some(&self.home)),
            ("HERMES_HOME", Some(&self.profile)),
            ("REFORMED_AGENT_HOME", None),
            ("HERMES_AGENT_ULTRA_HOME", None),
        ])
    }
}

#[test]
fn host_cwd_guard_refuses_home_ancestors_and_hermes_state() {
    let _lock = hermes_config::managed_gateway::test_lock::lock();
    let layout = GuardLayout::new();
    let _env = layout.bind_env();

    assert!(host_cwd_mount_refusal(&layout.home)
        .unwrap()
        .contains("the home directory"));
    assert!(host_cwd_mount_refusal(&layout.root)
        .unwrap()
        .contains("contains"));
    assert!(host_cwd_mount_refusal(&layout.profile)
        .unwrap()
        .contains("a Hermes home"));
    assert!(host_cwd_mount_refusal(&layout.hermes_root)
        .unwrap()
        .contains("a Hermes home"));
    assert!(host_cwd_mount_refusal(&layout.hermes_root.join("profiles"))
        .unwrap()
        .contains("contains a Hermes home"));
    assert!(host_cwd_mount_refusal(&layout.profile.join("sessions"))
        .unwrap()
        .contains("outside its work trees"));
    let _root_env = SavedEnv::set(&[("HERMES_HOME", Some(&layout.hermes_root))]);
    assert!(host_cwd_mount_refusal(&layout.hermes_root.join("profiles"))
        .unwrap()
        .contains("outside its work trees"));
}

#[test]
fn host_cwd_guard_allows_projects_and_work_trees() {
    let _lock = hermes_config::managed_gateway::test_lock::lock();
    let layout = GuardLayout::new();
    let _env = layout.bind_env();

    let allowed = [
        layout.project.clone(),
        layout.hermes_root.join("workspace"),
        layout.profile.join("hermes-agent"),
        layout.profile.join("kanban/workspaces/t1"),
        layout.profile.join("kanban/boards/b1/workspaces/t2"),
        layout.profile.join("sandboxes/docker/s1/workspace"),
    ];
    for path in allowed {
        assert_eq!(host_cwd_mount_refusal(&path), None);
    }
    let resolved_abs = resolve_path(Path::new("/nonexistent/a/./b/../c"));
    assert!(resolved_abs.ends_with(Path::new("a/c")));
    let resolved_rel = resolve_path(Path::new("nonexistent-rel/a/./b/../c"));
    assert_eq!(resolved_rel, PathBuf::from("nonexistent-rel/a/c"));
}

#[test]
fn parse_volume_spec_handles_unix_windows_modes_and_invalid_specs() {
    let (_, dest_rw, rw) = parse_volume_spec("/tmp/proj:/workspace/").unwrap();
    assert_eq!(dest_rw, "/workspace");
    assert!(rw);

    let (_, dest_ro, ro) = parse_volume_spec("C:/Users/me:/workspace:z,ro").unwrap();
    assert_eq!(dest_ro, "/workspace");
    assert!(!ro);

    assert!(parse_volume_spec(":/workspace").is_none());
    assert!(parse_volume_spec("/tmp/proj:/").is_none());
    assert!(parse_volume_spec("not-a-volume").is_none());
}

#[test]
fn cwd_bind_refusal_fails_closed_on_unreadable_or_unmappable_mounts() {
    let empty = HashMap::new();
    for bad in [
        None,
        Some(""),
        Some("not json"),
        Some(r#"{"Type":"bind"}"#),
        Some("[1]"),
    ] {
        assert_eq!(
            cwd_bind_refusal(bad, &empty).as_deref(),
            Some("its mounts could not be read")
        );
    }
    for unmappable in [
        "",
        "/mnt/wsl/docker-desktop-bind-mounts/Ubuntu/0123abcd",
        "/run/desktop/mnt/host/wsl/docker-desktop-bind-mounts/Ubuntu/0123abcd",
    ] {
        let json = serde_json::json!([
            {"Type": "bind", "Source": unmappable, "Destination": "/workspace", "RW": true}
        ])
        .to_string();
        assert!(cwd_bind_refusal(Some(&json), &empty)
            .unwrap()
            .contains("cannot be mapped"));
    }
}

#[test]
fn cwd_bind_refusal_enforces_explicit_volumes_and_desktop_prefixes() {
    let _lock = hermes_config::managed_gateway::test_lock::lock();
    let layout = GuardLayout::new();
    let _env = layout.bind_env();
    let home_str = layout.home.to_string_lossy().replace('\\', "/");
    let proj_str = layout.project.to_string_lossy().replace('\\', "/");

    let non_cwd_and_vol = serde_json::json!([
        {"Type": "volume", "Source": home_str, "Destination": "/workspace", "RW": true},
        {"Type": "bind", "Source": home_str, "Destination": "/cache", "RW": true},
        {"Type": "bind", "Source": home_str, "Destination": "/", "RW": true},
        {"Type": "bind", "Source": proj_str, "Destination": "/workspace", "RW": true}
    ])
    .to_string();
    assert_eq!(
        cwd_bind_refusal(Some(&non_cwd_and_vol), &HashMap::new()),
        None
    );

    let rw_home = serde_json::json!([
        {"Type": "bind", "Source": home_str, "Destination": "/workspace", "RW": true}
    ])
    .to_string();
    let ro_home = serde_json::json!([
        {"Type": "bind", "Source": home_str, "Destination": "/workspace", "RW": false}
    ])
    .to_string();
    let req_rw = requested_volumes_map(&[format!("{home_str}:/workspace")]);
    let req_ro = requested_volumes_map(&[format!("{home_str}:/workspace:ro")]);
    let req_other = requested_volumes_map(&[format!("{home_str}:/elsewhere")]);

    assert_eq!(cwd_bind_refusal(Some(&rw_home), &req_rw), None);
    assert_eq!(cwd_bind_refusal(Some(&ro_home), &req_ro), None);
    assert!(cwd_bind_refusal(Some(&rw_home), &req_ro).is_some());
    assert!(cwd_bind_refusal(Some(&rw_home), &req_other).is_some());
}

fn to_desktop_prefix(prefix: &str, path: &Path) -> String {
    let slash = path.to_string_lossy().replace('\\', "/");
    #[cfg(windows)]
    if let Some((drive, rest)) = slash.split_once(':') {
        return format!("{prefix}{}{rest}", drive.to_ascii_lowercase());
    }
    format!("{prefix}{}", slash.trim_start_matches('/'))
}

#[test]
fn cwd_bind_refusal_maps_docker_desktop_prefixes() {
    let _lock = hermes_config::managed_gateway::test_lock::lock();
    let layout = GuardLayout::new();
    let _env = layout.bind_env();

    let desktop_proj = to_desktop_prefix("/host_mnt/", &layout.project);
    let ok_json = serde_json::json!([
        {"Type": "bind", "Source": desktop_proj, "Destination": "/workspace", "RW": true}
    ])
    .to_string();
    assert_eq!(cwd_bind_refusal(Some(&ok_json), &HashMap::new()), None);

    for prefix in ["/host_mnt/", "/run/desktop/mnt/host/"] {
        let desktop_home = to_desktop_prefix(prefix, &layout.home);
        let bad_json = serde_json::json!([
            {"Type": "bind", "Source": desktop_home, "Destination": "/workspace", "RW": true}
        ])
        .to_string();
        assert!(
            cwd_bind_refusal(Some(&bad_json), &HashMap::new()).is_some(),
            "expected refusal for Desktop prefix {prefix} ({desktop_home})"
        );
    }
}

#[test]
fn append_cwd_mount_args_refuses_home_and_normalizes_leading_curdir() {
    let _lock = hermes_config::managed_gateway::test_lock::lock();
    let layout = GuardLayout::new();
    let _env = layout.bind_env();

    assert_eq!(
        resolve_path(Path::new("./nonexistent-docker-guard-dir/sub/..")),
        PathBuf::from("nonexistent-docker-guard-dir")
    );

    let docker = super::DockerBackend::new(
        None,
        Some("ubuntu:22.04".into()),
        true,
        false,
        None,
        None,
        None,
        false,
        None,
        Vec::new(),
        Vec::new(),
        30,
        4096,
    );
    let mut refused_args = Vec::new();
    docker.append_cwd_mount_args_for(&layout.home, &mut refused_args);
    assert!(refused_args.is_empty());

    let mut ok_args = Vec::new();
    docker.append_cwd_mount_args_for(&layout.project, &mut ok_args);
    assert_eq!(ok_args[0], "-v");
    assert_eq!(ok_args[2], "-w");
}
