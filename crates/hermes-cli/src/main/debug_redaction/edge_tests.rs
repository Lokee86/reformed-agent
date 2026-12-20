use super::redact_debug_report;
use super::tests::redacted_without;

#[test]
fn redacts_escaped_quotes_extra_keywords_cookies_and_free_bearer_edges() {
    let text = [
        r#"{"api_key": "abc\"canaryEscQzx"}"#,
        r#"{'api_key': 'abc\'canarySingleQzx'}"#,
        r#"{\"api_key\": \"abc\\\"canaryNestedQzx\"}"#,
        "--pat canaryPatQzx --cookie canaryCookieQzx --authorization canaryAuthQzx --signing-key canarySignKeyQzx",
        "passphrase: canaryPhraseQzx",
        "db_pass=canaryPassQzx github_pat=canaryGhPatQzx session_cookie=canarySessCookieQzx proxy_authorization=canaryProxyAuthQzx signing_key=canaryCfgKeyQzx account_key=canaryAcctKeyQzx",
        "bypass=keep compat=keep monkey=keep",
        "Cookie: a = canaryCookOneQzx; b = canaryCookTwoQzx",
        "Set-Cookie: sid=canarySetOneQzx; Expires=Wed, 21 Oct 2025 07:28:00 GMT; tok=canarySetTwoQzx",
        "Cookie:\nkeepAfterEmptyCookie",
        "Bearer canaryPart!canaryTailQzx",
        "Basic user:p@canaryBasicQzx",
        r#"Bearer "canaryQuotedTokQzx""#,
        r#"Bearer \"canaryEscQuotedTokQzx\""#,
        "Bearer\nkeepAfterNewlineWord",
        "Basic authentication.",
        r#"{"api_key": "truncatedSecretQzx"#,
        r#"api_key="openQuoteSecretQzx more"#,
        r#"{"api_key": \"truncatedEscSecretQzx"#,
        r#"curl --header Authorization "Bearer canaryHdrQuotedQzx""#,
        r#"curl --header Authorization "Bearer canaryHdrOpenQzx"#,
        "Proxy-Authorization: Basic\nkeepAfterSchemeNewline",
        "GET https://host.invalid/?cookie=canaryUrlCookQzx&page=2 HTTP/1.1",
        "GET https://host.invalid/?x-api-key=canaryUrlApiQzx&page=2 HTTP/1.1",
    ]
    .join("\n");
    let out = redacted_without(
        &text,
        &[
            "canaryEscQzx",
            "canarySingleQzx",
            "canaryNestedQzx",
            "canaryPatQzx",
            "canaryCookieQzx",
            "canaryAuthQzx",
            "canarySignKeyQzx",
            "canaryPhraseQzx",
            "canaryPassQzx",
            "canaryGhPatQzx",
            "canarySessCookieQzx",
            "canaryProxyAuthQzx",
            "canaryCfgKeyQzx",
            "canaryAcctKeyQzx",
            "canaryCookOneQzx",
            "canaryCookTwoQzx",
            "canarySetOneQzx",
            "canarySetTwoQzx",
            "canaryTailQzx",
            "canaryBasicQzx",
            "canaryQuotedTokQzx",
            "canaryEscQuotedTokQzx",
            "truncatedSecretQzx",
            "openQuoteSecretQzx",
            "truncatedEscSecretQzx",
            "canaryHdrQuotedQzx",
            "canaryHdrOpenQzx",
            "canaryUrlCookQzx",
            "canaryUrlApiQzx",
        ],
    );
    assert!(out.contains(r#"{"api_key": "[REDACTED]"}"#), "{out}");
    assert!(out.contains("{'api_key': '[REDACTED]'}"), "{out}");
    assert!(out.contains(r#"{\"api_key\": \"[REDACTED]\"}"#), "{out}");
    assert!(out.contains("bypass=keep compat=keep monkey=keep"), "{out}");
    assert!(out.contains("Cookie: [REDACTED]"), "{out}");
    assert!(out.contains("Set-Cookie: [REDACTED]"), "{out}");
    assert!(out.contains("keepAfterEmptyCookie"), "{out}");
    assert!(out.contains("Bearer [REDACTED]"), "{out}");
    assert!(out.contains("Basic [REDACTED]"), "{out}");
    assert!(out.contains(r#"Bearer "[REDACTED]""#), "{out}");
    assert!(out.contains(r#"Bearer \"[REDACTED]\""#), "{out}");
    assert!(out.contains("keepAfterNewlineWord"), "{out}");
    assert!(out.contains("Basic authentication."), "{out}");
    assert!(
        out.contains(r#"curl --header Authorization "[REDACTED]""#),
        "{out}"
    );
    assert!(out.contains("keepAfterSchemeNewline"), "{out}");
    assert!(
        out.contains("GET https://host.invalid/?cookie=***&page=2 HTTP/1.1"),
        "{out}"
    );
    assert!(
        out.contains("GET https://host.invalid/?x-api-key=***&page=2 HTTP/1.1"),
        "{out}"
    );
    // Redaction must be idempotent on already-masked Bearer/Basic placeholders.
    assert_eq!(redact_debug_report(&out), out);
    assert_eq!(
        redact_debug_report("Bearer [REDACTED] Basic [REDACTED] Bearer [REDACTED_TOKEN]"),
        "Bearer [REDACTED] Basic [REDACTED] Bearer [REDACTED_TOKEN]"
    );
    // Asymmetric escaped-quote runs must never panic on byte-slice boundaries.
    assert_eq!(
        redact_debug_report(r#"Bearer \\\"\\""#),
        r#"Bearer \\\"\\""#
    );
    assert_eq!(
        redact_debug_report(r#"Bearer \\\"é\\""#),
        r#"Bearer \\\"é\\""#
    );
    // Unclosed quoted Bearer values must fail closed even when starting with an auth-param.
    assert_eq!(
        redact_debug_report(r#"Bearer "realm=api; Bearer canaryTailQzx"#),
        "Bearer [REDACTED]"
    );
    let json_url = redacted_without(
        r#"{"api_key":"https://host.invalid/?ticket=abc\"canaryTailQzx"}"#,
        &["canaryTailQzx"],
    );
    assert_eq!(json_url, r#"{"api_key":"[REDACTED]"}"#);
    assert_eq!(
        redact_debug_report("phone %2525252525 card %2525252525252523"),
        "phone %[REDACTED_PHONE] card %[REDACTED_CC]"
    );
    let flag_out = redacted_without("`--token canaryFlagQzx`", &["canaryFlagQzx"]);
    assert!(flag_out.contains("--token [REDACTED]"), "{flag_out}");
    for url in [
        "https://host.invalid/?ticket=abc,--token=def&page=2",
        "https://host.invalid/?ticket=abc--token=def&page=2",
    ] {
        let out = redacted_without(url, &["abc", "def"]);
        assert_eq!(out, "https://host.invalid/?ticket=***&page=2");
    }
    for (input, secret) in [
        (
            r"https://host.invalid/?ticket=abc\canarySlashTailQzx",
            "canarySlashTailQzx",
        ),
        (
            r"can't reach https://host.invalid/?ticket=abc\newTailQzx",
            "newTailQzx",
        ),
        (
            r"café's request https://host.invalid/?ticket=abc\newTailQzx",
            "newTailQzx",
        ),
        (
            "cafe\u{0301}'s request https://host.invalid/?ticket=abc\\newTailQzx",
            "newTailQzx",
        ),
        (
            r"B's request https://host.invalid/?ticket=abc\newTailQzx",
            "newTailQzx",
        ),
        (
            r"br'https://host.invalid/?ticket=abc\newTailQzx'",
            "newTailQzx",
        ),
    ] {
        let out = redacted_without(input, &[secret]);
        assert!(out.contains("?ticket=***"), "{out}");
    }
    for (url, secrets, expected) in [
        (
            "https://host.invalid/?%74icket=alice@example.com/canaryTailQzx",
            ["alice@example.com", "canaryTailQzx"],
            "https://host.invalid/?%74icket=***",
        ),
        (
            "https://host.invalid/?%74icket%3Dalice@example.com/canaryTailQzx",
            ["alice@example.com", "canaryTailQzx"],
            "https://host.invalid/?%74icket%3D%2A%2A%2A",
        ),
        (
            "https://host.invalid/?4111111111111111%5Ftoken=canaryCardVal",
            ["4111111111111111", "canaryCardVal"],
            "https://host.invalid/?[REDACTED_CC]%5Ftoken=[REDACTED]",
        ),
        (
            "https://host.invalid/?%74icket-4111111111111111-token=canaryCardSuffix",
            ["4111111111111111", "canaryCardSuffix"],
            "https://host.invalid/?%74icket-[REDACTED_CC]-token=[REDACTED]",
        ),
        (
            "https://host.invalid/?%5F4111111111111111_token=canaryCardVal&page=2",
            ["4111111111111111", "canaryCardVal"],
            "https://host.invalid/?%5F[REDACTED_PHONE]111_token=***&page=2",
        ),
    ] {
        assert_eq!(redacted_without(url, &secrets), expected);
    }
    // Strictly increasing encoded `?` depths followed by a long key and `=2` must
    // stay linear (and fail closed once the candidate-key scan budget is exceeded).
    let mut nested_seps = "https://host.invalid/".to_string();
    for depth in 0..80 {
        nested_seps.push('%');
        nested_seps.push_str(&"25".repeat(depth));
        nested_seps.push_str("3F");
    }
    nested_seps.push_str(&"a".repeat(20_000));
    nested_seps.push_str("=2");
    assert!(redact_debug_report(&nested_seps).ends_with("=***"));
}

#[test]
fn redacts_descending_depth_encoded_equals_in_linear_time() {
    // Long secret key followed by descending-depth encoded `=` must stay linear in
    // `shield_url_slice` (no repeated prefix scan for `%`).
    let mut desc_eqs = format!("https://host.invalid/?key-{}", "a".repeat(20_000));
    for depth in (1..=40).rev() {
        desc_eqs.push('%');
        desc_eqs.push_str(&"25".repeat(depth));
        desc_eqs.push_str("3D");
    }
    desc_eqs.push_str("=canaryDescEqQzx");
    let redacted_desc = redact_debug_report(&desc_eqs);
    assert!(!redacted_desc.contains("canaryDescEqQzx"));
    assert!(redacted_desc.ends_with(&format!("%{}2A", "25".repeat(40)).repeat(3)));
}

#[tokio::test]
async fn share_debug_report_saves_only_the_redacted_report() {
    let dir = tempfile::tempdir().unwrap();
    let report = "## Recent Logs\nX-Hermes-Session-Token: shareCanaryQzx\n";
    crate::share_debug_report(
        dir.path(),
        report.to_string(),
        2,
        true,
        crate::debug_paste_upload_request,
    )
    .await
    .unwrap();
    let saved: String = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect();
    assert!(saved.contains("X-Hermes-Session-Token: [REDACTED]"));
    assert!(!saved.contains("shareCanaryQzx"));
}
