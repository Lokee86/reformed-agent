use std::path::{Path, PathBuf};

use hermes_config::managed_policy::{ManagedPolicyError, PolicyFs, MAX_POLICY_BYTES};
use hermes_core::authority::PermissionMode;

use super::{
    evaluate_policy_cli, handle_cli_policy, render_policy_cli, validate_policy_file,
    PolicyCliOptions,
};

struct FakePolicyFs {
    result: Result<Option<Vec<u8>>, ManagedPolicyError>,
}

impl FakePolicyFs {
    fn absent() -> Self {
        Self { result: Ok(None) }
    }

    fn json(body: &str) -> Self {
        Self {
            result: Ok(Some(body.as_bytes().to_vec())),
        }
    }

    fn err(err: ManagedPolicyError) -> Self {
        Self { result: Err(err) }
    }
}

impl PolicyFs for FakePolicyFs {
    fn verify_and_read(
        &self,
        _path: &Path,
        _max_bytes: u64,
    ) -> Result<Option<Vec<u8>>, ManagedPolicyError> {
        self.result.clone()
    }
}

const RESTRICTIVE_POLICY: &str = r#"{
  "schema_version": 1,
  "organization": "Example Corp",
  "limits": {
    "max_permission_mode": "supervised",
    "allowed_providers": ["anthropic", "openai"],
    "allow_remote_access": false,
    "telemetry": false
  }
}"#;

#[test]
fn status_reports_absent_active_and_fails_closed_on_error() {
    let path = Path::new("/etc/reformed-agent/policy.json");

    let absent_text =
        render_policy_cli(&PolicyCliOptions::default(), path, &FakePolicyFs::absent())
            .expect("absent policy succeeds");
    assert!(absent_text.contains("Managed policy: absent"));

    let active_json = render_policy_cli(
        &PolicyCliOptions {
            action: Some("status".into()),
            json: true,
            ..Default::default()
        },
        path,
        &FakePolicyFs::json(RESTRICTIVE_POLICY),
    )
    .expect("active policy succeeds");
    let parsed: serde_json::Value = serde_json::from_str(&active_json).expect("valid json");
    assert_eq!(parsed["action"], "status");
    assert_eq!(parsed["active"], true);
    assert_eq!(parsed["schema_valid"], serde_json::Value::Null);
    assert_eq!(parsed["schema_version"], 1);
    assert_eq!(parsed["remote_access_allowed"], false);
    assert_eq!(parsed["telemetry_allowed"], false);

    let err = evaluate_policy_cli(
        &PolicyCliOptions::default(),
        path,
        &FakePolicyFs::err(ManagedPolicyError::UntrustedLocation(
            "world-writable".into(),
        )),
    )
    .expect_err("untrusted policy must fail closed");
    assert!(err.contains("untrusted"));
}

#[test]
fn effective_covers_all_16_mode_intersections_providers_and_errors() {
    let path = Path::new("/etc/reformed-agent/policy.json");
    let modes = [
        ("supervised", PermissionMode::Supervised, 0u8),
        ("auto_accept_edits", PermissionMode::AutoAcceptEdits, 1u8),
        ("auto", PermissionMode::Auto, 2u8),
        ("full_access", PermissionMode::FullAccess, 3u8),
    ];

    for (cap_name, cap_mode, cap_rank) in modes {
        let policy_json = format!(
            r#"{{"schema_version":1,"organization":"Example Corp","limits":{{"max_permission_mode":"{cap_name}"}}}}"#
        );
        for (req_name, req_mode, req_rank) in modes {
            let expected = if cap_rank <= req_rank {
                cap_mode
            } else {
                req_mode
            };
            let report = evaluate_policy_cli(
                &PolicyCliOptions {
                    action: Some("effective".into()),
                    mode: Some(req_name.into()),
                    ..Default::default()
                },
                path,
                &FakePolicyFs::json(&policy_json),
            )
            .expect("intersection succeeds");
            assert_eq!(report.effective_permission_mode, Some(expected));
            assert!(report.provider_checked.is_none());
            assert!(report.provider_allowed.is_none());
        }
    }

    let rendered = render_policy_cli(
        &PolicyCliOptions {
            action: Some("effective".into()),
            mode: Some("full_access".into()),
            provider: Some("Anthropic".into()),
            ..Default::default()
        },
        path,
        &FakePolicyFs::json(RESTRICTIVE_POLICY),
    )
    .expect("effective text");
    assert!(rendered.contains("Max permission mode: Supervised"));
    assert!(rendered.contains("Effective permission mode: Supervised"));
    assert!(rendered.contains("Provider 'Anthropic': allowed"));
    assert!(rendered.contains("Remote access allowed: false"));
    assert!(rendered.contains("Telemetry allowed: false"));

    let empty_allowlist =
        r#"{"schema_version":1,"organization":"Example Corp","limits":{"allowed_providers":[]}}"#;
    let denied = evaluate_policy_cli(
        &PolicyCliOptions {
            action: Some("effective".into()),
            provider: Some("anthropic".into()),
            ..Default::default()
        },
        path,
        &FakePolicyFs::json(empty_allowlist),
    )
    .expect("empty allowlist evaluates");
    assert_eq!(denied.provider_allowed, Some(false));

    let absent = evaluate_policy_cli(
        &PolicyCliOptions {
            action: Some("effective".into()),
            provider: Some("openrouter".into()),
            ..Default::default()
        },
        path,
        &FakePolicyFs::absent(),
    )
    .expect("absent effective");
    assert_eq!(absent.active, Some(false));
    assert_eq!(
        absent.effective_permission_mode,
        Some(PermissionMode::FullAccess)
    );
    assert_eq!(absent.provider_allowed, Some(true));
    assert_eq!(absent.remote_access_allowed, Some(true));
    assert_eq!(absent.telemetry_allowed, Some(true));

    let load_err = evaluate_policy_cli(
        &PolicyCliOptions {
            action: Some("effective".into()),
            ..Default::default()
        },
        path,
        &FakePolicyFs::err(ManagedPolicyError::Unreadable("denied".into())),
    )
    .expect_err("effective propagates load error");
    assert!(load_err.contains("denied"));

    let bad_mode = evaluate_policy_cli(
        &PolicyCliOptions {
            action: Some("effective".into()),
            mode: Some("godmode".into()),
            ..Default::default()
        },
        path,
        &FakePolicyFs::absent(),
    )
    .expect_err("invalid mode rejected");
    assert!(bad_mode.contains("invalid permission mode"));
}

#[test]
fn rejects_blank_actions_blank_provider_and_inapplicable_flags() {
    let path = Path::new("/etc/reformed-agent/policy.json");
    let fs = FakePolicyFs::absent();

    for opts in [
        PolicyCliOptions {
            action: Some("   ".into()),
            ..Default::default()
        },
        PolicyCliOptions {
            action: Some("apply".into()),
            ..Default::default()
        },
        PolicyCliOptions {
            action: Some("status".into()),
            file: Some(PathBuf::from("a.json")),
            ..Default::default()
        },
        PolicyCliOptions {
            action: Some("status".into()),
            mode: Some("auto".into()),
            ..Default::default()
        },
        PolicyCliOptions {
            action: Some("status".into()),
            provider: Some("openai".into()),
            ..Default::default()
        },
        PolicyCliOptions {
            action: Some("effective".into()),
            file: Some(PathBuf::from("a.json")),
            ..Default::default()
        },
        PolicyCliOptions {
            action: Some("effective".into()),
            provider: Some("  ".into()),
            ..Default::default()
        },
        PolicyCliOptions {
            action: Some("validate".into()),
            file: Some(PathBuf::from("a.json")),
            mode: Some("auto".into()),
            ..Default::default()
        },
        PolicyCliOptions {
            action: Some("validate".into()),
            file: Some(PathBuf::from("a.json")),
            provider: Some("openai".into()),
            ..Default::default()
        },
        PolicyCliOptions {
            action: Some("validate".into()),
            ..Default::default()
        },
    ] {
        assert!(evaluate_policy_cli(&opts, path, &fs).is_err());
    }
}

#[test]
fn validate_accepts_valid_file_and_rejects_unsafe_or_invalid_inputs() {
    let dir = tempfile::tempdir().expect("tempdir");
    let default_path = Path::new("/etc/reformed-agent/policy.json");

    let valid_file = dir.path().join("policy.json");
    std::fs::write(&valid_file, RESTRICTIVE_POLICY).expect("write valid");
    let valid_text = render_policy_cli(
        &PolicyCliOptions {
            action: Some("validate".into()),
            file: Some(valid_file.clone()),
            ..Default::default()
        },
        default_path,
        &FakePolicyFs::absent(),
    )
    .expect("valid policy passes");
    assert!(valid_text.contains("Schema valid: true"));
    assert!(!valid_text.contains("Managed policy: active"));

    let valid_report = evaluate_policy_cli(
        &PolicyCliOptions {
            action: Some("validate".into()),
            file: Some(valid_file.clone()),
            ..Default::default()
        },
        default_path,
        &FakePolicyFs::absent(),
    )
    .expect("valid report");
    assert_eq!(valid_report.active, None);
    assert_eq!(valid_report.schema_valid, Some(true));
    assert_eq!(valid_report.schema_version, Some(1));

    let missing_file = dir.path().join("nope.json");
    assert!(matches!(
        validate_policy_file(&missing_file),
        Err(ManagedPolicyError::Unreadable(_))
    ));
    assert!(matches!(
        validate_policy_file(dir.path()),
        Err(ManagedPolicyError::UnsafeFileType(_))
    ));

    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::symlink;

        let link_path = dir.path().join("policy-link.json");
        symlink(&valid_file, &link_path).expect("create symlink");
        assert!(matches!(
            validate_policy_file(&link_path),
            Err(ManagedPolicyError::UnsafeFileType(_))
        ));

        let fifo_path = dir.path().join("policy.fifo");
        let c_fifo = CString::new(fifo_path.as_os_str().as_bytes()).expect("cstr");
        let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed");
        assert!(matches!(
            validate_policy_file(&fifo_path),
            Err(ManagedPolicyError::UnsafeFileType(_))
        ));
    }

    let oversized = dir.path().join("huge.json");
    std::fs::write(&oversized, vec![b' '; (MAX_POLICY_BYTES as usize) + 1]).expect("write big");
    assert!(matches!(
        validate_policy_file(&oversized),
        Err(ManagedPolicyError::TooLarge { .. })
    ));

    let non_utf8 = dir.path().join("bad-utf8.json");
    std::fs::write(&non_utf8, [0xff, 0xfe, 0x00]).expect("write bad utf8");
    assert!(matches!(
        validate_policy_file(&non_utf8),
        Err(ManagedPolicyError::InvalidJson(_))
    ));

    let bad_schema = dir.path().join("unknown-field.json");
    std::fs::write(
        &bad_schema,
        r#"{"schema_version": 1, "organization": "Example Corp", "extra": true}"#,
    )
    .expect("write bad");
    assert!(matches!(
        validate_policy_file(&bad_schema),
        Err(ManagedPolicyError::InvalidJson(_))
    ));
}

#[test]
fn handle_cli_policy_dispatches_validate_end_to_end() {
    let dir = tempfile::tempdir().expect("tempdir");
    let valid_file = dir.path().join("policy.json");
    std::fs::write(&valid_file, RESTRICTIVE_POLICY).expect("write valid");
    handle_cli_policy(PolicyCliOptions {
        action: Some("validate".into()),
        file: Some(valid_file),
        json: true,
        ..Default::default()
    })
    .expect("handle_cli_policy validate succeeds");
    // Exercise the default-path lookup branch without assuming host policy state.
    let _ = handle_cli_policy(PolicyCliOptions::default());
}
