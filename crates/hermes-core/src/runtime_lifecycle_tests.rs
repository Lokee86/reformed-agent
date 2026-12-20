use super::*;
use crate::authority::{
    ApprovalPolicy, ExecutionAttendance, ExecutionOrigin, NetworkPolicy, PrincipalId,
    PrincipalKind, ProfileId,
};

fn cron_authority() -> ExecutionAuthority {
    ExecutionAuthority::try_new(
        ExecutionOrigin::Cron,
        PrincipalId::opaque(PrincipalKind::Cron, "job-1"),
        ProfileId::default_profile(),
        ExecutionAttendance::Unattended,
        ApprovalPolicy::Strict,
        NetworkPolicy::LocalOnly,
    )
    .expect("cron authority")
}

#[test]
fn trusted_osc_formatting_enforces_metadata_bounds_and_rejects_secrets_and_paths() {
    let st = TrustedOscEvent::status("Thinking 50%").expect("status");
    assert_eq!(
        format_trusted_osc_7501(&st),
        "\x1b]7501;status;Thinking 50%\x1b\\"
    );
    let pr = TrustedOscEvent::progress(42, "Compiling crate").expect("progress");
    assert_eq!(
        format_trusted_osc_7577(&pr),
        "\x1b]7577;progress;42;Compiling crate\x1b\\"
    );
    let title = TrustedOscEvent::session_title("Session Alpha").expect("title");
    assert!(format_trusted_osc_7501(&title).contains("title;Session Alpha"));
    // Ordinary colon labels must remain valid while standalone drive prefixes fail closed.
    assert!(TrustedOscEvent::status("Status: Ready").is_ok());
    assert!(TrustedOscEvent::status("Build: Complete").is_ok());

    assert_eq!(TrustedOscEvent::status("   "), Err(OscError::EmptyPayload));
    assert!(matches!(
        TrustedOscEvent::status(&"a".repeat(MAX_OSC_LABEL_BYTES + 1)),
        Err(OscError::PayloadTooLarge { .. })
    ));
    assert_eq!(
        TrustedOscEvent::progress(101, "x"),
        Err(OscError::InvalidPercent(101))
    );
    assert_eq!(
        TrustedOscEvent::status("bad\x1bctrl"),
        Err(OscError::ControlCharacter)
    );
    assert_eq!(
        TrustedOscEvent::status("bad;semi"),
        Err(OscError::InvalidMetadataFormat)
    );
    let url_with_cred = format!("https://ok.test then https://{}@{}/x", "u:p", "evil.test");
    let url_with_query = format!("https://ok.test/path?{}={}", "token", "123");
    let high_ent = ["a1b2c3d4", "e5f6g7h8", "i9j0k1l2", "m3n4o5p6"].concat();
    let sk_pref = format!("{}-LIVE-1234", "SK");
    let bearer_pref = format!("{} abc", "bearer");
    for secret in [
        sk_pref.as_str(),
        bearer_pref.as_str(),
        url_with_cred.as_str(),
        url_with_query.as_str(),
        high_ent.as_str(),
    ] {
        assert_eq!(
            TrustedOscEvent::status(secret),
            Err(OscError::SecretMaterial)
        );
    }
    for path in [
        "/etc/passwd",
        "(/etc/passwd)",
        "docs/private.txt",
        "D:/secret/file",
        r"C:\Users\me",
        "../rel",
        "./rel",
    ] {
        assert_eq!(
            TrustedOscEvent::status(path),
            Err(OscError::LocalPathMaterial)
        );
    }
}

#[test]
fn untrusted_osc_stripping_handles_seven_bit_c1_nested_and_unterminated() {
    let mixed = concat!(
        "A",
        "\x1b]7501;status;fake\x07",
        "B",
        "\x1b]7577;title;spoof\x1b\\",
        "C",
        "\u{009d}7501;status;c1-bel\x07",
        "D",
        "\u{009d}7577;title;c1-st\u{009c}",
        "E",
        "\x1b]7501;unterminated"
    );
    let cleaned = strip_untrusted_osc_sequences(mixed);
    assert_eq!(cleaned, "ABCDE");
    assert_eq!(strip_untrusted_osc_sequences(&cleaned), "ABCDE");

    // Nested/spliced sequence cannot reconstruct a prohibited OSC after outer removal.
    let spliced = "pre\x1b]\x1b]7501;inner\x077501;outer\x07post";
    let res = strip_untrusted_osc_sequences(spliced);
    assert_eq!(res, "prepost");
    assert_eq!(strip_untrusted_osc_sequences(&res), "prepost");

    // Deeply nested adversarial splices (7-bit and C1) hit bounded linear-time fail-closed fallback.
    let mut nested_splice = String::new();
    for _ in 0..16 {
        nested_splice.push_str("\x1b]");
    }
    nested_splice.push_str("\x1b]7501;a\x07");
    for _ in 0..16 {
        nested_splice.push_str("7501;b\x07");
    }
    let adv_res = strip_untrusted_osc_sequences(&nested_splice);
    assert!(!adv_res.contains("7501;"));
    assert!(!adv_res.contains('\x1b'));
    assert!(!adv_res.contains('\x07'));
    assert!(!adv_res
        .chars()
        .any(|c| ('\u{0080}'..='\u{009f}').contains(&c)));

    let mut nested_c1 = String::new();
    for _ in 0..16 {
        nested_c1.push('\u{009d}');
    }
    nested_c1.push_str("\u{009d}7577;a\u{009c}");
    for _ in 0..16 {
        nested_c1.push_str("7577;b\u{009c}");
    }
    let adv_c1 = strip_untrusted_osc_sequences(&nested_c1);
    assert!(!adv_c1.contains("7577;"));
    assert!(!adv_c1.contains('\x1b'));
    assert!(!adv_c1.contains('\x07'));
    assert!(!adv_c1
        .chars()
        .any(|c| ('\u{0080}'..='\u{009f}').contains(&c)));

    // Independent fallback regression 1: multiline payload cannot leak across newline.
    let multi = format!(
        "{}\x1b]7501;a\x07{}7501;first\nLEAK\x07",
        "\x1b]".repeat(9),
        "7501;b\x07".repeat(8)
    );
    let multi_res = strip_untrusted_osc_sequences(&multi);
    assert_eq!(multi_res, "]");
    assert!(!multi_res.contains("LEAK"));

    // Independent fallback regression 2: control removal cannot reconstruct prohibited markers.
    let recon = format!(
        "{}\x1b]7501;a\x07{}75\x0701;reconstructed\x07",
        "\x1b]".repeat(9),
        "7501;b\x07".repeat(8)
    );
    let recon_res = strip_untrusted_osc_sequences(&recon);
    assert_eq!(recon_res, "]");
    assert!(!recon_res.contains("7501;"));
    assert!(!recon_res.contains("reconstructed"));

    // Independent fallback regression 3: bare ESC inside payload cannot leave trailing payload text.
    let bare_esc = format!(
        "{}\x1b]7501;a\x07{}7501;esc\x1btrailing",
        "\x1b]".repeat(9),
        "7501;b\x07".repeat(8)
    );
    let esc_res = strip_untrusted_osc_sequences(&bare_esc);
    assert_eq!(esc_res, "]");
    assert!(!esc_res.contains("trailing"));
}

#[test]
fn the_last_osc_pass_keeps_text_when_no_marker_remains() {
    let depth = 1 + MAX_OSC_STRIP_PASSES;
    let nested = format!("{}{}", "\x1b]".repeat(depth), "7501;x\x07".repeat(depth));
    let input = format!("before{nested}\u{009c}after");
    assert_eq!(strip_untrusted_osc_sequences(&input), "beforeafter");
}

#[test]
fn cron_policy_isolates_fresh_runs_and_update_policy_keeps_unconditional_invariants() {
    let auth = cron_authority();
    let fresh = CronRunPolicy {
        no_wrap_response: true,
        fresh_thread_per_run: true,
    };
    let p1 = fresh.plan_run("daily", 1, &auth).expect("p1");
    let p2 = fresh.plan_run("daily", 1, &auth).expect("p2");
    assert!(p1.session_id.starts_with("cron-fresh:daily:"));
    assert_ne!(p1.session_id, p2.session_id);
    assert!(!p1.wrap_response);
    assert_eq!(p1.authority, auth);

    let reuse = CronRunPolicy::default();
    let p3 = reuse.plan_run("daily", 2, &auth).expect("p3");
    assert_eq!(p3.session_id, "daily");
    assert!(p3.wrap_response);
    assert!(reuse.plan_run("  ", 1, &auth).is_err());

    let cli_auth = ExecutionAuthority::try_new(
        ExecutionOrigin::Cli,
        PrincipalId::opaque(PrincipalKind::Cli, "op"),
        ProfileId::default_profile(),
        ExecutionAttendance::Interactive,
        ApprovalPolicy::Strict,
        NetworkPolicy::Full,
    )
    .expect("cli");
    assert!(fresh.plan_run("daily", 1, &cli_auth).is_err());

    let normal = UpdateDrainPolicy::from_force_flag(false);
    assert!(!normal.force_shutdown());
    assert!(normal.drain_active_sessions());
    assert_eq!(normal.grace_period_secs(), 30);

    let forced = UpdateDrainPolicy::from_force_flag(true);
    assert!(forced.force_shutdown());
    assert!(!forced.drain_active_sessions());
    assert_eq!(forced.grace_period_secs(), 0);
    for p in [normal, forced] {
        assert!(p.require_signature_verification());
        assert!(p.require_ownership_and_symlink_guards());
        assert!(p.preserve_state_database());
        assert!(p.require_rollback_snapshot());
    }
}
