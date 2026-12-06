use super::*;

/// The storage for an `image_gen` section in config.yaml, read as tool
/// registration reads it: checked as YAML, then through the shared loader's
/// JSON, so a file the loader cannot read leaves storage off.
pub(super) fn storage_from(yaml: &str) -> XaiImagineStorage {
    let effective = serde_yaml::from_str::<Value>(yaml).ok();
    let layer = serde_yaml::from_str::<serde_yaml::Value>(yaml)
        .ok()
        .map(|section| {
            serde_yaml::Value::Mapping([("image_gen".into(), section)].into_iter().collect())
        });
    XaiImagineStorage::from_layers(
        effective.map(|section| json!({ "image_gen": section })),
        [layer, None],
    )
}

fn plan_from(yaml: &str) -> Result<Option<XaiStoragePlan>, String> {
    storage_from(yaml).plan
}

fn stored(public_url: bool, expires_after: Option<u64>) -> Result<Option<XaiStoragePlan>, String> {
    Ok(Some(XaiStoragePlan {
        public_url,
        expires_after,
    }))
}

/// Storage and public links are off unless asked for, and a malformed
/// section above the settings leaves them off.
#[test]
fn xai_storage_is_off_without_settings() {
    assert_eq!(
        XaiImagineStorage::from_image_gen_config(None).plan,
        Ok(None)
    );
    for yaml in [
        "{}",
        "xai: 3",
        "xai: {storage: ~}",
        "provider: xai",
        "xai: {storage: {enabled: ~, public_url: null}}",
        "xai: {storage: {enabled: false, public_url: true}}",
    ] {
        assert_eq!(plan_from(yaml), Ok(None), "{yaml}");
    }
    // A public link needs storage, so asking for one turns storage on;
    // `enabled: true` alone stores privately.
    assert_eq!(
        plan_from("xai: {storage: {public_url: true, expires_after: never}}"),
        stored(true, None)
    );
    assert_eq!(
        plan_from("xai: {storage: {enabled: true, expires_after: 3600}}"),
        stored(false, Some(3600))
    );
}

/// A `storage` that is present but not a mapping is unclear, so refused.
#[test]
fn xai_storage_that_is_not_a_mapping_is_refused() {
    for yaml in [
        "xai: {storage: true}",
        "xai: {storage: on}",
        "xai: {storage: [1]}",
        "xai: {storage: 3600}",
        "xai: {storage: ''}",
    ] {
        assert_eq!(plan_from(yaml), Err(storage_refusal()), "{yaml}");
    }
}

/// `enabled` and `public_url` take a YAML boolean or one of the words for
/// one; every other scalar, list or map is refused, never read as a default.
#[test]
fn xai_storage_flags_accept_only_clear_words() {
    for (flag, expected) in [
        ("true", true),
        ("True", true),
        ("FALSE", false),
        ("false", false),
        ("yes", true),
        ("'NO'", false),
        ("on", true),
        ("' Off '", false),
        ("Enabled", true),
        ("disabled", false),
    ] {
        let enabled = format!("xai: {{storage: {{enabled: {flag}, expires_after: 86400}}}}");
        let expected_enabled = if expected {
            stored(false, Some(86400))
        } else {
            Ok(None)
        };
        assert_eq!(plan_from(&enabled), expected_enabled, "enabled: {flag}");
        let public = format!("xai: {{storage: {{public_url: {flag}, expires_after: 86400}}}}");
        let expected_public = if expected {
            stored(true, Some(86400))
        } else {
            Ok(None)
        };
        assert_eq!(plan_from(&public), expected_public, "public_url: {flag}");
    }

    for flag in [
        "0",
        "1",
        "'0'",
        "'1'",
        "0.0",
        "1.5",
        "-1",
        ".nan",
        "disable",
        "flase",
        "y",
        "n",
        "''",
        "'  '",
        "[true]",
        "{on: 1}",
        "!custom true",
    ] {
        // An unclear `enabled` beside a public link is refused, not stored.
        let enabled = format!(
            "xai: {{storage: {{enabled: {flag}, public_url: true, expires_after: never}}}}"
        );
        assert_eq!(
            plan_from(&enabled),
            Err(flag_refusal("enabled")),
            "enabled: {flag}"
        );
        // An unclear `public_url` is refused even with storage off.
        let public = format!("xai: {{storage: {{enabled: false, public_url: {flag}}}}}");
        assert_eq!(
            plan_from(&public),
            Err(flag_refusal("public_url")),
            "public_url: {flag}"
        );
    }
}

/// `expires_after` takes whole seconds from 3600 to 2592000 or exactly
/// `never`; everything else is refused, not defaulted or clamped, and
/// leaving it out with storage on is refused too.
#[test]
fn xai_storage_expiry_accepts_only_seconds_in_range_or_never() {
    for (ttl, expected) in [
        ("3600", Some(3600)),
        ("86400", Some(86400)),
        ("2592000", Some(2_592_000)),
        ("'7200'", Some(7200)),
        ("+3600", Some(3600)),
        ("0xE10", Some(3600)),
        ("never", None),
    ] {
        let yaml = format!("xai: {{storage: {{enabled: true, expires_after: {ttl}}}}}");
        assert_eq!(plan_from(&yaml), stored(false, expected), "{ttl}");
    }

    for ttl in [
        "1h",
        "90m",
        "'3600.0'",
        "3600.0",
        "3.6e3",
        "'1.5'",
        "true",
        "false",
        "[3600]",
        "{seconds: 3600}",
        "-3600",
        "0",
        "'0'",
        "1",
        "3599",
        "2592001",
        // Unquoted, one more than this fails to parse config.yaml at all,
        // which leaves storage off.
        "18446744073709551615",
        "'99999999999999999999999999'",
        "' 3600 '",
        "'+3600'",
        "'03600'",
        "03600",
        "3_600",
        "Never",
        "NEVER",
        "' never '",
        "permanent",
        "forever",
        "none",
        "''",
        ".nan",
        ".inf",
        "!custom 3600",
    ] {
        let yaml = format!("xai: {{storage: {{enabled: true, expires_after: {ttl}}}}}");
        assert_eq!(plan_from(&yaml), Err(expiry_refusal()), "{ttl}");
        // Refused with storage off too: a present setting is never ignored.
        let off = format!("xai: {{storage: {{enabled: false, expires_after: {ttl}}}}}");
        assert_eq!(plan_from(&off), Err(expiry_refusal()), "off: {ttl}");
    }
    assert!(serde_yaml::from_str::<serde_yaml::Value>(
        "xai: {storage: {public_url: true, expires_after: 18446744073709551616}}"
    )
    .is_err());

    for yaml in [
        "xai: {storage: {public_url: true}}",
        "xai: {storage: {enabled: true}}",
        "xai: {storage: {enabled: true, expires_after: ~}}",
    ] {
        assert_eq!(plan_from(yaml), Err(retention_unset()), "{yaml}");
    }
}

#[test]
fn xai_storage_plan_errors_reach_the_call_as_tool_errors() {
    let storage = storage_from("xai: {storage: {enabled: on}}");
    assert_eq!(
        storage.plan().unwrap_err().to_string(),
        ToolError::ExecutionFailed(retention_unset()).to_string()
    );
    let off = storage_from("{}");
    assert_eq!(off.plan().unwrap(), None);
}

#[test]
fn xai_storage_request_options_follow_the_plan() {
    let public = stored(true, None).unwrap().unwrap().request_options();
    assert_eq!(public["public_url"], true);
    assert!(public.get("expires_after").is_none());
    assert!(is_storage_filename(&public["filename"]), "{public}");
    assert_eq!(public.as_object().unwrap().len(), 2);

    let expiring = stored(false, Some(86400))
        .unwrap()
        .unwrap()
        .request_options();
    assert_eq!(expiring["public_url"], false);
    assert_eq!(expiring["expires_after"], 86400);
    assert_eq!(expiring.as_object().unwrap().len(), 3);
}

/// The refusal when storage is on and `expires_after` is left out.
pub(super) fn retention_unset() -> String {
    "image_gen.xai.storage.expires_after must be set when storage is on: a number of seconds \
     from 3600 (1 hour) to 2592000 (30 days), or `never` to keep images with no expiry. \
     Nothing was sent."
        .to_string()
}

pub(super) fn storage_refusal() -> String {
    "image_gen.xai.storage must be a mapping of enabled, public_url and expires_after, or left \
     out. Nothing was sent."
        .to_string()
}

pub(super) fn expiry_refusal() -> String {
    "image_gen.xai.storage.expires_after must be a whole number of seconds from 3600 (1 hour) \
     to 2592000 (30 days), with no sign, spaces or decimal point, or exactly `never` to keep \
     images with no expiry. Nothing was sent."
        .to_string()
}

fn flag_refusal(key: &str) -> String {
    format!(
        "image_gen.xai.storage.{key} must be true or false (yes/no, on/off and enabled/disabled \
         also work), or left out. Nothing was sent."
    )
}

pub(super) fn is_storage_filename(name: &Value) -> bool {
    let pattern = regex::Regex::new(r"^hermes-xai-image-\d{8}-\d{6}-[0-9a-f]{8}\.png$").unwrap();
    name.as_str().is_some_and(|name| pattern.is_match(name))
}

/// The notice describes the plan: a public link only when one is asked for,
/// and the expiry or its absence.
#[test]
fn xai_storage_notice_matches_the_plan() {
    let public = stored(true, None).unwrap().unwrap().notice_text();
    for part in [
        "This request asks xAI to keep the image and give it a public link that anyone with the \
         link can open.",
        "Kept with no expiry, as `image_gen.xai.storage.expires_after: never` asks.",
        "`image_gen.xai.storage.public_url: false`",
        "`image_gen.xai.storage.enabled: false` and restart",
    ] {
        assert!(public.contains(part), "{part}: {public}");
    }

    let private = stored(false, Some(86400)).unwrap().unwrap().notice_text();
    assert!(
        private.contains(
            "This request asks xAI to keep the image in your xAI file storage, with no public \
             link."
        ),
        "{private}"
    );
    assert!(!private.contains("anyone"), "{private}");
    assert!(!private.contains("public_url"), "{private}");

    for (seconds, retention) in [
        (86400, "Kept for about 1 day."),
        (172800, "Kept for about 2 days."),
        (43200, "Kept for about 0.5 days."),
        (129600, "Kept for about 1.5 days."),
        (2592000, "Kept for about 30 days."),
        (3600, "Kept for about 0.0416667 days."),
    ] {
        let notice = stored(false, Some(seconds)).unwrap().unwrap().notice_text();
        assert!(notice.contains(retention), "{seconds}: {notice}");
    }
}
