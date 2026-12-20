use super::*;
use serde_json::json;

fn meta(key: &str, value: &str) -> Result<SessionMetaUpdate, String> {
    let mut params = Map::new();
    params.insert(key.to_string(), json!(value));
    session_meta_from_params(&params)
}

#[test]
fn accepts_valid_metadata_and_windows_home() {
    let params = json!({
        "model": "gpt-4o",
        "provider": "openrouter",
        "apiMode": "responses",
        "baseUrl": "https://router.example/v1",
        "profile": "team-1.v2",
        "home": "/profiles/work",
        "title": "Workspace",
        "reasoningEffort": "high",
        "serviceTier": "auto"
    });
    let update = session_meta_from_params(params.as_object().expect("object")).expect("valid");
    let fields = [
        (update.model.as_deref(), "gpt-4o"),
        (update.provider.as_deref(), "openrouter"),
        (update.api_mode.as_deref(), "responses"),
        (update.base_url.as_deref(), "https://router.example/v1"),
        (update.profile.as_deref(), "team-1.v2"),
        (update.home.as_deref(), "/profiles/work"),
        (update.title.as_deref(), "Workspace"),
        (
            update
                .config_options
                .get("reasoning_effort")
                .map(String::as_str),
            "high",
        ),
        (
            update
                .config_options
                .get("service_tier")
                .map(String::as_str),
            "auto",
        ),
    ];
    for (got, want) in fields {
        assert_eq!(got, Some(want));
    }
    for home in [r"C:\profiles\work", "/profiles/a..b"] {
        assert_eq!(meta("home", home).expect(home).home.as_deref(), Some(home));
    }
}

/// Pins how the `url` crate reads the user-info spellings that need no `//`.
#[test]
fn url_crate_reads_credentials_without_double_slash() {
    for scheme_sep in ["http:", r"http:\\", "http:/"] {
        let raw = format!("{scheme_sep}{}:{}@example.com/v1", "user", "pass");
        let parsed = Url::parse(&raw).expect("parses");
        assert_eq!(parsed.username(), "user", "{raw}");
        assert_eq!(parsed.password(), Some("pass"), "{raw}");
        assert_eq!(parsed.host_str(), Some("example.com"), "{raw}");
    }
}

#[test]
fn rejects_base_url_credentials_in_every_spelling() {
    let spellings = [
        format!("https://{}:{}@example.com/v1", "user", "pass"),
        format!("http:{}:{}@example.com/v1", "user", "pass"),
        format!(r"http:\\{}:{}@example.com/v1", "user", "pass"),
        format!("http:/{}@example.com/v1", "user"),
        format!("http::{}@example.com/v1", "pass"),
        "https://@example.com/v1".to_string(),
    ];
    for raw in &spellings {
        let err = meta("baseUrl", raw).expect_err(raw);
        assert!(err.contains("embedded credentials"), "{raw}: {err}");
    }
}

#[test]
fn rejects_invalid_base_url() {
    let overlong = format!("https://example.com/{}", "a".repeat(MAX_BASE_URL_LEN));
    for raw in [
        "file:///etc/passwd",
        "ftp://example.com/v1",
        "javascript:alert(1)",
        "https://example.com/bad path",
        "https://example.com/\u{7}bell",
        "not-a-url",
        overlong.as_str(),
    ] {
        assert!(meta("baseUrl", raw).is_err(), "expected reject for {raw:?}");
    }
}

#[test]
fn rejects_unc_traversal_and_control_homes() {
    for raw in [
        "//server/share",
        r"\\server\share",
        r"\/server/share",
        r"/\server\share",
        r"\\?\C:\profiles",
        "/profiles/../etc",
        r"C:\profiles\..\etc",
        r"C:..\etc",
        "..",
        "/profiles/bad\u{0}name",
    ] {
        assert!(meta("home", raw).is_err(), "expected reject for {raw:?}");
    }
}

#[test]
fn accepts_every_profile_name_the_cli_accepts() {
    let long = "p".repeat(300);
    for name in [
        "work",
        "team-1_v2.0",
        "_scratch",
        "-dash",
        ".hidden",
        "a..b",
        "...",
        long.as_str(),
    ] {
        assert_eq!(
            meta("profile", name).expect(name).profile.as_deref(),
            Some(name)
        );
    }
}

#[test]
fn rejects_profile_traversal_separators_and_absolute_paths() {
    for name in [
        ".",
        "..",
        "../bad",
        "work/sub",
        r"work\sub",
        "/abs",
        r"C:\abs",
        "C:abs",
        "spa ce",
        "bad\u{7}",
    ] {
        let err = meta("profile", name).expect_err(name);
        assert!(err.starts_with("invalid profile"), "{name:?}: {err}");
    }
}

#[test]
fn length_limits_accept_the_limit_and_reject_one_more() {
    let url_at = |len: usize| format!("https://example.com/{}", "a".repeat(len - 20));
    let cases: [(&str, String, String); 3] = [
        (
            "title",
            "t".repeat(MAX_FIELD_LEN),
            "t".repeat(MAX_FIELD_LEN + 1),
        ),
        (
            "home",
            "h".repeat(MAX_HOME_LEN),
            "h".repeat(MAX_HOME_LEN + 1),
        ),
        (
            "baseUrl",
            url_at(MAX_BASE_URL_LEN),
            url_at(MAX_BASE_URL_LEN + 1),
        ),
    ];
    for (key, at_limit, over) in &cases {
        assert!(meta(key, at_limit).is_ok(), "{key} at limit");
        let err = meta(key, over).expect_err(key);
        assert!(err.contains("exceeds maximum length"), "{key}: {err}");
    }
}

#[test]
fn rejects_control_and_overlong_text_fields() {
    let long = "x".repeat(MAX_FIELD_LEN + 1);
    for key in [
        "model",
        "provider",
        "apiMode",
        "title",
        "reasoningEffort",
        "serviceTier",
    ] {
        assert!(meta(key, "bad\u{7}val").is_err(), "{key} control");
        assert!(meta(key, &long).is_err(), "{key} long");
        assert!(meta(key, "ok").is_ok(), "{key} ok");
    }
}

#[test]
fn blank_values_are_absent() {
    let update = meta("baseUrl", "   ").expect("blank is absent");
    assert!(update.base_url.is_none());
}
