//! Webhook V2 cryptographic, strict-framing, scheme-pinning, and SQLite durable replay tests.

#![cfg(feature = "webhook")]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Barrier};

use base64::Engine;
use hmac::{Hmac, Mac};
use sha2::Sha256;

use hermes_core::traits::PlatformAdapter;
use hermes_gateway::platforms::webhook::{
    WebhookAdapter, WebhookConfig, WebhookReplayStore, WebhookSignatureScheme, REPLAY_TTL_SECS,
    REPLAY_WINDOW_SECS,
};
use hermes_gateway::platforms::webhook_auth::{
    content_encoding_allowed, is_rejected_secret, parse_canonical_timestamp, system_clock,
    verify_pinned_auth, within_replay_window, ParsedHeaders,
};

const NOW: i64 = 1_760_000_000;

fn sign_raw(secret: &[u8], data: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).unwrap();
    mac.update(data);
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn sign_v2(secret: &str, ts: &str, body: &[u8]) -> String {
    let mut msg = Vec::with_capacity(ts.len() + 1 + body.len());
    msg.extend_from_slice(ts.as_bytes());
    msg.push(b'.');
    msg.extend_from_slice(body);
    sign_raw(secret.as_bytes(), &msg)
}

fn headers(lines: &[(&str, &str)]) -> ParsedHeaders {
    let mut raw = String::from("POST /webhook HTTP/1.1");
    for (k, v) in lines {
        raw.push_str(&format!("\r\n{k}: {v}"));
    }
    ParsedHeaders::parse_strict(raw.as_bytes()).unwrap().2
}

#[test]
fn canonical_timestamp_window_and_strict_http_framing_reject_ambiguity() {
    assert_eq!(parse_canonical_timestamp("0"), Some(0));
    assert_eq!(parse_canonical_timestamp("1760000000"), Some(NOW));
    for bad in [
        "",
        "+1760000000",
        "-1",
        "01",
        "00",
        " 1760000000",
        "1760000000 ",
        "12a3",
        "99999999999999999999999",
    ] {
        assert_eq!(parse_canonical_timestamp(bad), None, "{bad:?}");
    }
    assert!(within_replay_window(NOW, NOW));
    assert!(within_replay_window(NOW - REPLAY_WINDOW_SECS, NOW));
    assert!(within_replay_window(NOW + REPLAY_WINDOW_SECS, NOW));
    assert!(!within_replay_window(NOW - REPLAY_WINDOW_SECS - 1, NOW));
    assert!(!within_replay_window(NOW + REPLAY_WINDOW_SECS + 1, NOW));
    assert!(!within_replay_window(i64::MIN, NOW));
    assert!(system_clock()().is_some());

    // Strict HTTP head rejection cases (B5).
    for bad_head in [
        b"POST /webhook HTTP/1.1\r\nX-Bad: \xff\xfe".as_slice(),
        b"POST /webhook HTTP/1.1\r\n obs-fold: val".as_slice(),
        b"POST /webhook HTTP/1.1\r\nBad Name : val".as_slice(),
        b"POST /webhook HTTP/1.1\r\nNoColonLine".as_slice(),
        b"POST /webhook HTTP/1.1\r\nTransfer-Encoding: chunked".as_slice(),
        b"POST /webhook HTTP/1.1\r\nX-Ctl: a\x07b".as_slice(),
        b"POST /webhook HTTP/2.0\r\nHost: x".as_slice(),
        b"POST relative HTTP/1.1\r\nHost: x".as_slice(),
        b"POST /webhook HTTP/1.1\nX-Bare-LF: 1".as_slice(),
    ] {
        assert!(
            ParsedHeaders::parse_strict(bad_head).is_err(),
            "should reject {:?}",
            String::from_utf8_lossy(bad_head)
        );
    }

    // Duplicate or non-decimal Content-Length rejected.
    let dup_cl = headers(&[("Content-Length", "5"), ("Content-Length", "5")]);
    assert!(dup_cl.strict_content_length().is_err());
    let bad_cl = headers(&[("Content-Length", "+5")]);
    assert!(bad_cl.strict_content_length().is_err());
}

#[test]
fn generic_v2_and_pinned_schemes_enforce_authenticated_replay_identities() {
    let secret = "route-secret";
    let body = br#"{"event":"ping","n":1}"#;
    let ts = NOW.to_string();
    let sig = sign_v2(secret, &ts, body);

    let ok = headers(&[
        ("X-Webhook-Timestamp", &ts),
        ("X-Webhook-Signature-V2", &sig),
        ("Content-Encoding", "identity"),
    ]);
    assert!(verify_pinned_auth(WebhookSignatureScheme::Generic, &ok, body, secret, NOW).is_some());

    // Uppercase hex, wrong length, unsupported Content-Encoding, legacy V1, mixed, duplicate, expired all rejected.
    let bad_cases = [
        headers(&[
            ("X-Webhook-Timestamp", &ts),
            ("X-Webhook-Signature-V2", &sig.to_ascii_uppercase()),
        ]),
        headers(&[
            ("X-Webhook-Timestamp", &ts),
            ("X-Webhook-Signature-V2", "abcd"),
        ]),
        headers(&[
            ("X-Webhook-Timestamp", &ts),
            ("X-Webhook-Signature-V2", &sig),
            ("Content-Encoding", "gzip"),
        ]),
        headers(&[("X-Webhook-Signature", &sign_raw(secret.as_bytes(), body))]),
        headers(&[
            ("X-Webhook-Timestamp", &ts),
            ("X-Webhook-Signature-V2", &sig),
            ("X-Webhook-Signature", &sign_raw(secret.as_bytes(), body)),
        ]),
        headers(&[
            (
                "X-Webhook-Timestamp",
                &(NOW - REPLAY_WINDOW_SECS - 1).to_string(),
            ),
            (
                "X-Webhook-Signature-V2",
                &sign_v2(secret, &(NOW - REPLAY_WINDOW_SECS - 1).to_string(), body),
            ),
        ]),
    ];
    assert!(!content_encoding_allowed(&bad_cases[2]));
    for h in &bad_cases {
        assert!(
            verify_pinned_auth(WebhookSignatureScheme::Generic, h, body, secret, NOW).is_none()
        );
    }

    // B6: GitHub & GitLab replay digests depend ONLY on authenticated body (spoofing delivery header cannot bypass replay).
    let raw_hex = sign_raw(secret.as_bytes(), body);
    let gh1 = headers(&[
        ("X-Hub-Signature-256", &format!("sha256={raw_hex}")),
        ("X-GitHub-Delivery", "del-1"),
    ]);
    let gh2 = headers(&[
        ("X-Hub-Signature-256", &format!("sha256={raw_hex}")),
        ("X-GitHub-Delivery", "del-spoofed-2"),
    ]);
    let d_gh1 =
        verify_pinned_auth(WebhookSignatureScheme::Github, &gh1, body, secret, NOW).unwrap();
    let d_gh2 =
        verify_pinned_auth(WebhookSignatureScheme::Github, &gh2, body, secret, NOW).unwrap();
    assert_eq!(d_gh1, d_gh2);
    assert!(verify_pinned_auth(WebhookSignatureScheme::Generic, &gh1, body, secret, NOW).is_none());
    let gh_mixed = headers(&[
        ("X-Hub-Signature-256", &format!("sha256={raw_hex}")),
        ("X-Gitlab-Token", secret),
    ]);
    assert!(
        verify_pinned_auth(WebhookSignatureScheme::Github, &gh_mixed, body, secret, NOW).is_none()
    );

    let gl1 = headers(&[("X-Gitlab-Token", secret), ("X-Gitlab-Event-UUID", "u-1")]);
    let gl2 = headers(&[("X-Gitlab-Token", secret), ("X-Gitlab-Event-UUID", "u-2")]);
    let d_gl1 =
        verify_pinned_auth(WebhookSignatureScheme::Gitlab, &gl1, body, secret, NOW).unwrap();
    let d_gl2 =
        verify_pinned_auth(WebhookSignatureScheme::Gitlab, &gl2, body, secret, NOW).unwrap();
    assert_eq!(d_gl1, d_gl2);
    let gl_bad = headers(&[("X-Gitlab-Token", "wrong")]);
    assert!(
        verify_pinned_auth(WebhookSignatureScheme::Gitlab, &gl_bad, body, secret, NOW).is_none()
    );
    let gl_mixed = headers(&[("X-Gitlab-Token", secret), ("Linear-Signature", &raw_hex)]);
    assert!(
        verify_pinned_auth(WebhookSignatureScheme::Gitlab, &gl_mixed, body, secret, NOW).is_none()
    );

    // Linear & Svix.
    let linear = headers(&[("Linear-Signature", &raw_hex)]);
    assert!(
        verify_pinned_auth(WebhookSignatureScheme::Linear, &linear, body, secret, NOW).is_some()
    );
    assert!(
        verify_pinned_auth(WebhookSignatureScheme::Github, &linear, body, secret, NOW).is_none()
    );
    let linear_mixed = headers(&[("Linear-Signature", &raw_hex), ("X-Gitlab-Token", secret)]);
    assert!(verify_pinned_auth(
        WebhookSignatureScheme::Linear,
        &linear_mixed,
        body,
        secret,
        NOW
    )
    .is_none());

    let raw_key = b"svix-signing-key";
    let svix_secret = format!(
        "whsec_{}",
        base64::engine::general_purpose::STANDARD.encode(raw_key)
    );
    let mut mac = Hmac::<Sha256>::new_from_slice(raw_key).unwrap();
    mac.update(format!("msg_1.{ts}.").as_bytes());
    mac.update(body);
    let svix_b64 = base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes());
    let svix = headers(&[
        ("svix-id", "msg_1"),
        ("svix-timestamp", &ts),
        ("svix-signature", &format!("v1,{svix_b64}")),
    ]);
    assert!(
        verify_pinned_auth(WebhookSignatureScheme::Svix, &svix, body, &svix_secret, NOW).is_some()
    );
    let svix_bad = headers(&[
        ("svix-id", "msg_1"),
        ("svix-timestamp", &ts),
        ("svix-signature", "v1,AAAA"),
    ]);
    assert!(verify_pinned_auth(
        WebhookSignatureScheme::Svix,
        &svix_bad,
        body,
        &svix_secret,
        NOW
    )
    .is_none());
    let svix_old = headers(&[
        ("svix-id", "msg_1"),
        (
            "svix-timestamp",
            &(NOW - REPLAY_WINDOW_SECS - 5).to_string(),
        ),
        ("svix-signature", &format!("v1,{svix_b64}")),
    ]);
    assert!(verify_pinned_auth(
        WebhookSignatureScheme::Svix,
        &svix_old,
        body,
        &svix_secret,
        NOW
    )
    .is_none());
    let svix_mixed = headers(&[
        ("svix-id", "msg_1"),
        ("svix-timestamp", &ts),
        ("svix-signature", &format!("v1,{svix_b64}")),
        ("X-Gitlab-Token", secret),
    ]);
    assert!(verify_pinned_auth(
        WebhookSignatureScheme::Svix,
        &svix_mixed,
        body,
        &svix_secret,
        NOW
    )
    .is_none());
    assert!(is_rejected_secret("INSECURE_NO_AUTH"));
}

#[test]
fn sqlite_replay_store_coordinates_independent_instances_survives_restart_and_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("state").join("replay.sqlite3");

    // Empty, directory, SQLite special/URI paths, and corrupt SQLite file all refused (R2-B1).
    assert!(WebhookReplayStore::open(PathBuf::new()).is_err());
    assert!(WebhookReplayStore::open(PathBuf::from(":memory:")).is_err());
    assert!(WebhookReplayStore::open(PathBuf::from("file::memory:?cache=shared")).is_err());
    assert!(WebhookReplayStore::open(dir.path().to_path_buf()).is_err());
    let corrupt_path = dir.path().join("corrupt.sqlite3");
    std::fs::write(&corrupt_path, b"not a valid sqlite database file").unwrap();
    assert!(WebhookReplayStore::open(corrupt_path).is_err());

    // Concurrent admission across 4 independent store instances sharing the same SQLite path (B3).
    let stores: Vec<_> = (0..4)
        .map(|_| WebhookReplayStore::open(db_path.clone()).unwrap())
        .collect();
    let barrier = Arc::new(Barrier::new(stores.len()));
    let handles: Vec<_> = stores
        .into_iter()
        .map(|store| {
            let b = Arc::clone(&barrier);
            std::thread::spawn(move || {
                b.wait();
                store
                    .check_and_record("prod", "deploy", "same-digest", NOW)
                    .unwrap()
            })
        })
        .collect();
    let admitted_count = handles
        .into_iter()
        .map(|h| h.join().unwrap())
        .filter(|&ok| ok)
        .count();
    assert_eq!(
        admitted_count, 1,
        "exactly one concurrent instance may admit"
    );

    // Restart survival + profile/route isolation + TTL expiry + clock-regression fail-closed.
    let reopened = WebhookReplayStore::open(db_path.clone()).unwrap();
    assert_eq!(reopened.path(), db_path.as_path());
    assert!(reopened
        .check_and_record("staging", "deploy", "same-digest", NOW + 10)
        .unwrap());
    assert!(reopened
        .check_and_record("prod", "alerts", "same-digest", NOW + 10)
        .unwrap());
    assert!(!reopened
        .check_and_record("prod", "deploy", "same-digest", NOW + REPLAY_TTL_SECS)
        .unwrap());
    assert!(reopened
        .check_and_record("prod", "deploy", "same-digest", NOW + REPLAY_TTL_SECS + 1)
        .unwrap());
    assert!(reopened
        .check_and_record("prod", "deploy", "regressed", NOW + 10)
        .is_err());

    // Capacity exhaustion fails closed AND preserves previously committed records.
    let cap_path = dir.path().join("cap.sqlite3");
    let tiny = WebhookReplayStore::open_with_capacity(cap_path.clone(), 1).unwrap();
    assert!(tiny.check_and_record("p", "r", "d1", NOW).unwrap());
    assert!(tiny.check_and_record("p", "r", "d2", NOW).is_err());
    let tiny_reopened = WebhookReplayStore::open_with_capacity(cap_path, 1).unwrap();
    assert!(!tiny_reopened
        .check_and_record("p", "r", "d1", NOW + 5)
        .unwrap());
}

#[tokio::test]
async fn adapter_refuses_missing_replay_store_invalid_scheme_and_insecure_no_auth() {
    let dir = tempfile::tempdir().unwrap();
    let base_cfg = || WebhookConfig {
        host: "127.0.0.1".into(),
        port: 0,
        path: "/webhook".into(),
        secret: "valid-secret".into(),
        signature_scheme: WebhookSignatureScheme::Generic,
        profile: "default".into(),
        replay_store_path: Some(dir.path().join("ok.sqlite3")),
        invalid_config_error: None,
        rate_limit: 30,
        max_body_bytes: 1_048_576,
        routes: BTreeMap::new(),
    };

    let mut no_store = base_cfg();
    no_store.replay_store_path = None;
    assert!(WebhookAdapter::new(no_store).start().await.is_err());

    let mut bad_scheme = base_cfg();
    bad_scheme.invalid_config_error = Some("invalid webhook signature_scheme".into());
    assert!(WebhookAdapter::new(bad_scheme).start().await.is_err());

    let mut insecure = base_cfg();
    insecure.secret = "INSECURE_NO_AUTH".into();
    assert!(WebhookAdapter::new(insecure).start().await.is_err());

    // Read-only existing SQLite replay database must be rejected at startup.
    let ro_path = dir.path().join("readonly.sqlite3");
    {
        let store = WebhookReplayStore::open(ro_path.clone()).unwrap();
        assert!(store.check_and_record("p", "r", "seed", NOW).unwrap());
    }
    let orig_perms = std::fs::metadata(&ro_path).unwrap().permissions();
    let mut perms = orig_perms.clone();
    perms.set_readonly(true);
    std::fs::set_permissions(&ro_path, perms).unwrap();
    let ro_result = WebhookReplayStore::open(ro_path.clone());
    std::fs::set_permissions(&ro_path, orig_perms).unwrap();
    assert!(
        ro_result.is_err(),
        "read-only SQLite replay database must fail closed at startup"
    );

    // Duplicate Host, auth, or metadata headers fail strict header parsing (HTTP 400 before auth/replay).
    for raw in [
        b"POST /webhook HTTP/1.1\r\nHost: a\r\nHost: b\r\nContent-Length: 2".as_slice(),
        b"POST /webhook HTTP/1.1\r\nHost: a\r\nX-Hermes-Signature: sha256=1\r\nX-Hermes-Signature: sha256=2\r\nContent-Length: 2".as_slice(),
        b"POST /webhook HTTP/1.1\r\nHost: a\r\nX-Webhook-Signature-V2: sha256=1\r\nX-Webhook-Signature-V2: sha256=2\r\nContent-Length: 2".as_slice(),
        b"POST /webhook HTTP/1.1\r\nHost: a\r\nX-Webhook-Signature: sha256=1\r\nX-Webhook-Signature: sha256=2\r\nContent-Length: 2".as_slice(),
        b"POST /webhook HTTP/1.1\r\nHost: a\r\nX-Signature: sha256=1\r\nX-Signature: sha256=2\r\nContent-Length: 2".as_slice(),
        b"POST /webhook HTTP/1.1\r\nHost: a\r\nX-Webhook-Timestamp: 1\r\nX-Webhook-Timestamp: 2\r\nContent-Length: 2".as_slice(),
        b"POST /webhook HTTP/1.1\r\nHost: a\r\nLinear-Signature: a\r\nLinear-Signature: b\r\nContent-Length: 2".as_slice(),
        b"POST /webhook HTTP/1.1\r\nHost: a\r\nX-GitHub-Event: push\r\nX-Webhook-Event: a\r\nX-Webhook-Event: b\r\nContent-Length: 2".as_slice(),
    ] {
        assert!(
            ParsedHeaders::parse_strict(raw).is_err(),
            "expected duplicate singleton header to be rejected"
        );
    }
}
