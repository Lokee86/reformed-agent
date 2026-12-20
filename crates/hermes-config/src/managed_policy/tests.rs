use std::path::{Path, PathBuf};

use hermes_core::authority::{
    ApprovalPolicy, AuthorityConstraint, ExecutionAttendance, ExecutionAuthority, ExecutionOrigin,
    NetworkPolicy, PermissionEnvelope, PermissionMode, PrincipalId, PrincipalKind, ProfileId,
};

use super::*;

struct MockPolicyFs {
    result: Result<Option<Vec<u8>>, ManagedPolicyError>,
}

impl PolicyFs for MockPolicyFs {
    fn verify_and_read(
        &self,
        _path: &Path,
        _max_bytes: u64,
    ) -> Result<Option<Vec<u8>>, ManagedPolicyError> {
        self.result.clone()
    }
}

#[test]
fn parses_valid_v1_policy_and_normalizes_fields() {
    let raw = r#"{
        "schema_version": 1,
        "organization": "  Example Engineering  ",
        "support_url": " https://security.example.com/help ",
        "limits": {
            "max_permission_mode": "auto_accept_edits",
            "allowed_providers": ["Ollama", "anthropic", "ollama"],
            "allow_remote_access": false,
            "telemetry": false
        }
    }"#;
    let p = parse_managed_policy_json(raw).expect("valid policy");
    assert_eq!(p.schema_version, 1);
    assert_eq!(p.organization, "Example Engineering");
    assert_eq!(
        p.support_url.as_deref(),
        Some("https://security.example.com/help")
    );
    assert_eq!(
        p.limits.max_permission_mode,
        Some(PermissionMode::AutoAcceptEdits)
    );
    assert_eq!(
        p.limits.allowed_providers.as_deref(),
        Some(&["anthropic".to_owned(), "ollama".to_owned()][..])
    );
    assert_eq!(p.limits.allow_remote_access, Some(false));
    assert_eq!(p.limits.telemetry, Some(false));
}

#[test]
fn rejects_non_object_json_duplicate_keys_unknown_fields_and_bad_values() {
    // Positional JSON arrays must be rejected at root and for `limits`.
    assert!(matches!(
        parse_managed_policy_json(r#"[1,"Acme",null,{}]"#),
        Err(ManagedPolicyError::InvalidJson(_))
    ));
    assert!(matches!(
        parse_managed_policy_json(
            r#"{"schema_version":1,"organization":"Acme","limits":["supervised",null,false,false]}"#
        ),
        Err(ManagedPolicyError::InvalidJson(_))
    ));
    assert!(matches!(
        parse_managed_policy_json(r#"{"schema_version":1,"organization":"Acme","limits":null}"#),
        Err(ManagedPolicyError::InvalidJson(_))
    ));

    // Top-level and nested duplicate keys must fail closed.
    let dup_top = r#"{"schema_version":1,"organization":"A","organization":"B"}"#;
    assert!(matches!(
        parse_managed_policy_json(dup_top),
        Err(ManagedPolicyError::InvalidJson(_))
    ));
    let dup_nested =
        r#"{"schema_version":1,"organization":"A","limits":{"telemetry":false,"telemetry":true}}"#;
    assert!(matches!(
        parse_managed_policy_json(dup_nested),
        Err(ManagedPolicyError::InvalidJson(_))
    ));
    // Reject duplicates even inside an array, before reporting the wrong element type.
    let nested = r#"{"schema_version":1,"organization":"A","limits":{"allowed_providers":[{"x":{},"x":1}]}}"#;
    assert!(matches!(
        parse_managed_policy_json(nested),
        Err(ManagedPolicyError::InvalidJson(message)) if message.contains("duplicate JSON key 'x'")
    ));

    // Unknown top-level and nested fields must fail closed.
    let unk_top = r#"{"schema_version":1,"organization":"A","extra":true}"#;
    assert!(matches!(
        parse_managed_policy_json(unk_top),
        Err(ManagedPolicyError::InvalidJson(_))
    ));
    let unk_nested = r#"{"schema_version":1,"organization":"A","limits":{"unknown_key":1}}"#;
    assert!(matches!(
        parse_managed_policy_json(unk_nested),
        Err(ManagedPolicyError::InvalidJson(_))
    ));

    // Unsupported schema version & extra JSON scalar types (null, negative, float).
    let bad_ver = r#"{"schema_version":2,"organization":"A","support_url":null}"#;
    assert_eq!(
        parse_managed_policy_json(bad_ver),
        Err(ManagedPolicyError::UnsupportedVersion(2))
    );
    assert!(matches!(
        parse_managed_policy_json(r#"{"schema_version":-1,"organization":"A"}"#),
        Err(ManagedPolicyError::InvalidJson(_))
    ));
    assert!(matches!(
        parse_managed_policy_json(r#"{"schema_version":1.5,"organization":"A"}"#),
        Err(ManagedPolicyError::InvalidJson(_))
    ));

    // Invalid organization, support_url scheme, and provider names.
    assert!(matches!(
        parse_managed_policy_json(r#"{"schema_version":1,"organization":"   "}"#),
        Err(ManagedPolicyError::InvalidValue(_))
    ));
    assert!(matches!(
        parse_managed_policy_json(
            r#"{"schema_version":1,"organization":"A","support_url":"javascript:alert(1)"}"#
        ),
        Err(ManagedPolicyError::InvalidValue(_))
    ));
    assert!(matches!(
        parse_managed_policy_json(
            r#"{"schema_version":1,"organization":"A","support_url":"not a url"}"#
        ),
        Err(ManagedPolicyError::InvalidValue(_))
    ));
    assert!(matches!(
        parse_managed_policy_json(
            r#"{"schema_version":1,"organization":"A","limits":{"allowed_providers":["bad provider!"]}}"#
        ),
        Err(ManagedPolicyError::InvalidValue(_))
    ));
}

#[test]
fn effective_policy_intersects_monotonically_and_never_widens() {
    let policy = parse_managed_policy_json(
        r#"{
            "schema_version": 1,
            "organization": "Acme",
            "limits": {
                "max_permission_mode": "auto_accept_edits",
                "allowed_providers": ["anthropic"],
                "allow_remote_access": false,
                "telemetry": false
            }
        }"#,
    )
    .expect("policy");

    let make_auth = |env: PermissionEnvelope| {
        ExecutionAuthority::try_new_with_permissions(
            ExecutionOrigin::Cli,
            PrincipalId::opaque(PrincipalKind::Cli, "op"),
            ProfileId::default_profile(),
            ExecutionAttendance::Interactive,
            ApprovalPolicy::Strict,
            NetworkPolicy::Full,
            env,
        )
        .expect("authority")
    };
    let full = make_auth(PermissionEnvelope::from_mode(PermissionMode::FullAccess));
    let narrowed = apply_managed_policy(&full, &policy);
    assert_eq!(
        narrowed.permission_envelope().effective_mode(),
        PermissionMode::AutoAcceptEdits
    );
    assert!(!narrowed
        .permission_envelope()
        .allow_git_hooks_without_prompt());

    // Supervised stays Supervised (policy NEVER widens authority).
    let supervised = make_auth(PermissionEnvelope::from_mode(PermissionMode::Supervised));
    let still_supervised = apply_managed_policy(&supervised, &policy);
    assert_eq!(
        still_supervised.permission_envelope().effective_mode(),
        PermissionMode::Supervised
    );

    // Independently narrowed envelope capabilities are preserved even under a permissive ceiling.
    let custom_env =
        PermissionEnvelope::from_mode(PermissionMode::FullAccess).narrow(&AuthorityConstraint {
            require_git_hook_approval: true,
            ..Default::default()
        });
    let custom_auth = make_auth(custom_env);
    let permissive = parse_managed_policy_json(
        r#"{
            "schema_version": 1,
            "organization": "Acme",
            "limits": {
                "max_permission_mode": "full_access",
                "allowed_providers": [],
                "allow_remote_access": true,
                "telemetry": true
            }
        }"#,
    )
    .expect("permissive");
    let preserved = apply_managed_policy(&custom_auth, &permissive);
    assert!(!preserved
        .permission_envelope()
        .allow_git_hooks_without_prompt());

    // Empty provider allowlist denies every provider; explicit true never overrides false request.
    assert!(!is_provider_allowed(Some(&permissive), "anthropic"));
    assert!(!remote_access_allowed(Some(&permissive), false));
    assert!(!telemetry_allowed(Some(&permissive), false));

    // Policy without max_permission_mode leaves authority unchanged.
    let no_cap =
        parse_managed_policy_json(r#"{"schema_version":1,"organization":"Acme"}"#).expect("no cap");
    assert_eq!(apply_managed_policy(&full, &no_cap), full);

    assert!(is_provider_allowed(Some(&policy), "ANTHROPIC"));
    assert!(!is_provider_allowed(Some(&policy), "openai"));
    assert!(is_provider_allowed(None, "openai"));
    assert!(!remote_access_allowed(Some(&policy), true));
    assert!(remote_access_allowed(None, true));
    assert!(!telemetry_allowed(Some(&policy), true));
    assert!(telemetry_allowed(None, true));
}

#[test]
fn loader_handles_absent_oversized_non_utf8_errors_and_system_fs() {
    let absent = MockPolicyFs { result: Ok(None) };
    assert_eq!(
        load_managed_policy_with(Path::new("/etc/reformed-agent/policy.json"), &absent),
        Ok(None)
    );

    let too_big = MockPolicyFs {
        result: Ok(Some(vec![b' '; (MAX_POLICY_BYTES + 1) as usize])),
    };
    assert!(matches!(
        load_managed_policy_with(Path::new("/etc/reformed-agent/policy.json"), &too_big),
        Err(ManagedPolicyError::TooLarge { .. })
    ));

    let bad_utf8 = MockPolicyFs {
        result: Ok(Some(vec![0xff, 0xfe])),
    };
    assert!(matches!(
        load_managed_policy_with(Path::new("/etc/reformed-agent/policy.json"), &bad_utf8),
        Err(ManagedPolicyError::InvalidJson(_))
    ));

    let untrusted = MockPolicyFs {
        result: Err(ManagedPolicyError::UntrustedLocation("bad owner".into())),
    };
    let err = load_managed_policy_with(Path::new("/etc/reformed-agent/policy.json"), &untrusted)
        .unwrap_err();
    assert!(err.to_string().contains("untrusted"));

    for e in [
        ManagedPolicyError::UnsafeFileType("sym".into()),
        ManagedPolicyError::Unreadable("io".into()),
        ManagedPolicyError::TooLarge { bytes: 2, limit: 1 },
        ManagedPolicyError::InvalidJson("bad".into()),
        ManagedPolicyError::UnsupportedVersion(9),
        ManagedPolicyError::InvalidValue("v".into()),
    ] {
        assert!(!e.to_string().is_empty());
    }

    let rel_err = SystemPolicyFs
        .verify_and_read(Path::new("relative/policy.json"), MAX_POLICY_BYTES)
        .unwrap_err();
    assert!(matches!(rel_err, ManagedPolicyError::UntrustedLocation(_)));
    assert!(default_managed_policy_path()
        .expect("default path")
        .is_absolute());
    let _ = load_managed_policy();

    let tmp = tempfile::tempdir().expect("tempdir");
    // Canonicalize so macOS `/var -> /private/var` does not short-circuit with UnsafeFileType.
    let tmp_real = tmp
        .path()
        .canonicalize()
        .unwrap_or_else(|_| tmp.path().to_path_buf());
    // Missing policy inside an untrusted user temp dir must fail closed, never Ok(None).
    let absent_untrusted = tmp_real.join("absent_policy.json");
    assert!(matches!(
        SystemPolicyFs.verify_and_read(&absent_untrusted, MAX_POLICY_BYTES),
        Err(ManagedPolicyError::UntrustedLocation(_))
    ));

    // User-owned file in temp dir must be rejected as untrusted on both Unix and Windows.
    let untrusted_file = tmp.path().join("policy.json");
    std::fs::write(
        &untrusted_file,
        r#"{"schema_version":1,"organization":"T"}"#,
    )
    .expect("write");
    assert!(SystemPolicyFs
        .verify_and_read(&untrusted_file, MAX_POLICY_BYTES)
        .is_err());

    let ok_fs = MockPolicyFs {
        result: Ok(Some(
            br#"{"schema_version":1,"organization":"Ok","limits":{"telemetry":false}}"#.to_vec(),
        )),
    };
    let loaded = load_managed_policy_with(&PathBuf::from("/p.json"), &ok_fs)
        .expect("ok")
        .expect("some");
    assert_eq!(loaded.organization, "Ok");
    assert!(!zero_data_retention_required(Some(&loaded), false));
    assert!(zero_data_retention_required(Some(&loaded), true));

    let zdr_policy = parse_managed_policy_json(
        r#"{"schema_version":1,"organization":"ZDR Org","limits":{"require_zero_data_retention":true}}"#,
    )
    .expect("zdr policy parses");
    assert!(zero_data_retention_required(Some(&zdr_policy), false));
    assert!(zero_data_retention_required(Some(&zdr_policy), true));
    assert!(!zero_data_retention_required(None, false));
}
