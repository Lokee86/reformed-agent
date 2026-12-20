use std::ffi::OsString;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use jsonwebtoken::jwk::JwkSet;
use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use serde_json::{json, Value};

use super::config::{parse_allowlist_os, parse_session_ttl_os};
use super::jwt::{
    audience_matches_client, claim_allowed, select_jwk, verify_id_token_with_jwks_at,
};
use super::validate_tests::sample_config;
use super::*;

fn generate_p256_pair() -> (Vec<u8>, Value) {
    use aws_lc_rs::rand::SystemRandom;
    use aws_lc_rs::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};

    let pkcs8 =
        EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &SystemRandom::new())
            .expect("generate P-256 key");
    let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref())
        .expect("parse P-256 key");
    let point = pair.public_key().as_ref();
    let jwk = json!({
        "kty": "EC",
        "crv": "P-256",
        "x": URL_SAFE_NO_PAD.encode(&point[1..33]),
        "y": URL_SAFE_NO_PAD.encode(&point[33..65])
    });
    (pkcs8.as_ref().to_vec(), jwk)
}

fn generate_p384_pair() -> (Vec<u8>, Value) {
    use aws_lc_rs::rand::SystemRandom;
    use aws_lc_rs::signature::{EcdsaKeyPair, KeyPair, ECDSA_P384_SHA384_FIXED_SIGNING};

    let pkcs8 =
        EcdsaKeyPair::generate_pkcs8(&ECDSA_P384_SHA384_FIXED_SIGNING, &SystemRandom::new())
            .expect("generate P-384 key");
    let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P384_SHA384_FIXED_SIGNING, pkcs8.as_ref())
        .expect("parse P-384 key");
    let point = pair.public_key().as_ref();
    let jwk = json!({
        "kty": "EC",
        "crv": "P-384",
        "kid": "k384",
        "use": "sig",
        "key_ops": ["verify"],
        "alg": "ES384",
        "x": URL_SAFE_NO_PAD.encode(&point[1..49]),
        "y": URL_SAFE_NO_PAD.encode(&point[49..97])
    });
    (pkcs8.as_ref().to_vec(), jwk)
}

fn generate_rsa2048_pair(kid: &str) -> (EncodingKey, Value) {
    use aws_lc_rs::encoding::{AsDer, Pkcs8V1Der};
    use aws_lc_rs::rsa::{KeyPair as RsaKeyPair, KeySize};
    use aws_lc_rs::signature::KeyPair;

    let pair = RsaKeyPair::generate(KeySize::Rsa2048).expect("generate RSA-2048 key");
    let der: Pkcs8V1Der<'static> = pair.as_der().expect("export RSA PKCS#8 DER");
    let info = pkcs8::PrivateKeyInfoRef::try_from(der.as_ref()).expect("read generated RSA key");
    let pk = pair.public_key();
    let jwk = json!({
        "kty": "RSA",
        "kid": kid,
        "use": "sig",
        "key_ops": ["verify"],
        "alg": "RS256",
        "n": URL_SAFE_NO_PAD.encode(pk.modulus().big_endian_without_leading_zero()),
        "e": URL_SAFE_NO_PAD.encode(pk.exponent().big_endian_without_leading_zero()),
    });
    (EncodingKey::from_rsa_der(info.private_key.as_bytes()), jwk)
}

fn rsa_jwk(kid: &str, extra: Value) -> Value {
    let mut obj = json!({"kty": "RSA", "kid": kid, "n": "AQAB", "e": "AQAB"});
    for (k, v) in extra.as_object().unwrap() {
        obj[k] = v.clone();
    }
    obj
}

fn multi_alg_jwks() -> JwkSet {
    let (_, p256) = generate_p256_pair();
    let (_, p384) = generate_p384_pair();
    serde_json::from_value(json!({
        "keys": [
            rsa_jwk("r256", json!({"use": "sig", "key_ops": ["verify"], "alg": "RS256"})),
            rsa_jwk("r384", json!({"alg": "RS384"})),
            rsa_jwk("r512", json!({"alg": "RS512"})),
            rsa_jwk("enc", json!({"use": "enc"})),
            rsa_jwk("sign-only", json!({"key_ops": ["sign"]})),
            rsa_jwk("dup-ops", json!({"key_ops": ["verify", "verify"]})),
            rsa_jwk("mixed-ops", json!({"key_ops": ["verify", "encrypt"]})),
            rsa_jwk("dup", json!({})),
            rsa_jwk("dup", json!({})),
            p384,
            json!({"kty": "EC", "crv": "P-256", "kid": "k256", "x": p256["x"], "y": p256["y"]})
        ]
    }))
    .unwrap()
}

#[test]
fn jwk_selection_accepts_matching_asymmetric_keys_and_rejects_bad_kids() {
    let jwks = multi_alg_jwks();
    assert!(select_jwk(&jwks, Some("r256"), Algorithm::RS256).is_ok());
    assert!(select_jwk(&jwks, Some("r384"), Algorithm::RS384).is_ok());
    assert!(select_jwk(&jwks, Some("r512"), Algorithm::RS512).is_ok());
    assert!(select_jwk(&jwks, Some("k256"), Algorithm::ES256).is_ok());
    assert!(select_jwk(&jwks, Some("k384"), Algorithm::ES384).is_ok());
    assert_eq!(
        select_jwk(&jwks, Some("r256"), Algorithm::HS256).unwrap_err(),
        "OIDC token uses an unsupported signing algorithm"
    );
    assert_eq!(
        select_jwk(&jwks, Some("  "), Algorithm::RS256).unwrap_err(),
        "OIDC token signing key identifier is invalid"
    );
    assert_eq!(
        select_jwk(&jwks, Some("dup"), Algorithm::RS256).unwrap_err(),
        "OIDC JWKS contains duplicate signing key identifier"
    );
    let empty_jwks: JwkSet = serde_json::from_value(json!({"keys": []})).unwrap();
    assert_eq!(
        select_jwk(&empty_jwks, None, Algorithm::ES256).unwrap_err(),
        "OIDC JWKS contains no signing keys"
    );
    let (_, p384) = generate_p384_pair();
    let single_with_kid: JwkSet = serde_json::from_value(json!({"keys": [p384]})).unwrap();
    assert_eq!(
        select_jwk(&single_with_kid, None, Algorithm::ES384).unwrap_err(),
        "OIDC token is missing required key identifier"
    );
}

#[test]
fn jwk_selection_enforces_use_key_ops_alg_and_curve_compatibility() {
    let jwks = multi_alg_jwks();
    assert_eq!(
        select_jwk(&jwks, Some("enc"), Algorithm::RS256).unwrap_err(),
        "OIDC signing key use is not signature"
    );
    for bad_ops in ["sign-only", "dup-ops", "mixed-ops"] {
        assert_eq!(
            select_jwk(&jwks, Some(bad_ops), Algorithm::RS256).unwrap_err(),
            "OIDC signing key does not permit verification"
        );
    }
    assert_eq!(
        select_jwk(&jwks, Some("r384"), Algorithm::RS256).unwrap_err(),
        "OIDC signing key algorithm mismatch"
    );
    for (kid, alg) in [
        ("k384", Algorithm::ES256),
        ("k256", Algorithm::ES384),
        ("r256", Algorithm::ES256),
    ] {
        assert_eq!(
            select_jwk(&jwks, Some(kid), alg).unwrap_err(),
            "OIDC signing key is incompatible with token algorithm"
        );
    }
}

#[test]
fn jwt_verifier_enforces_time_claims_subject_and_exact_issuer() {
    let mut cfg = sample_config();
    let (pkcs8, jwk) = generate_p256_pair();
    let jwks: JwkSet = serde_json::from_value(json!({"keys": [jwk]})).unwrap();
    let key = EncodingKey::from_ec_der(&pkcs8);
    let sign = |claims: Value| encode(&Header::new(Algorithm::ES256), &claims, &key).unwrap();
    let now = 2_000_000_000_u64;

    let valid = sign(json!({
        "iss": cfg.issuer, "sub": "user-1", "aud": cfg.client_id, "azp": cfg.client_id,
        "exp": 4_102_444_800_u64, "nbf": 1_000_000_000_u64, "iat": now + 30, "nonce": "n1"
    }));
    assert!(verify_id_token_with_jwks_at(&valid, &jwks, &cfg, Some("n1"), now).is_ok());

    for missing_iat in [
        json!({"iss": cfg.issuer, "sub": "user-1", "aud": cfg.client_id, "exp": 4_102_444_800_u64}),
        json!({"iss": cfg.issuer, "sub": "user-1", "aud": cfg.client_id, "exp": 4_102_444_800_u64, "iat": null}),
    ] {
        assert_eq!(
            verify_id_token_with_jwks_at(&sign(missing_iat), &jwks, &cfg, None, now).unwrap_err(),
            "OIDC token is missing issued-at claim"
        );
    }
    let future_iat = sign(json!({
        "iss": cfg.issuer, "sub": "user-1", "aud": cfg.client_id,
        "exp": 4_102_444_800_u64, "iat": now + 120
    }));
    assert_eq!(
        verify_id_token_with_jwks_at(&future_iat, &jwks, &cfg, None, now).unwrap_err(),
        "OIDC token issued in the future"
    );
    let blank_sub = sign(json!({
        "iss": cfg.issuer, "sub": "   ", "aud": cfg.client_id,
        "exp": 4_102_444_800_u64, "iat": now
    }));
    assert_eq!(
        verify_id_token_with_jwks_at(&blank_sub, &jwks, &cfg, None, now).unwrap_err(),
        "OIDC token subject is empty"
    );
    cfg.issuer = "https://issuer.example/".to_string();
    assert_eq!(
        verify_id_token_with_jwks_at(&valid, &jwks, &cfg, Some("n1"), now).unwrap_err(),
        "OIDC token rejected"
    );
}

#[test]
fn jwt_verifier_rejects_mistyped_nbf_and_empty_audience() {
    let cfg = sample_config();
    let (pkcs8, jwk) = generate_p256_pair();
    let jwks: JwkSet = serde_json::from_value(json!({"keys": [jwk]})).unwrap();
    let key = EncodingKey::from_ec_der(&pkcs8);
    let sign = |claims: Value| encode(&Header::new(Algorithm::ES256), &claims, &key).unwrap();
    let now = 2_000_000_000_u64;

    let mistyped_nbf = sign(json!({
        "iss": cfg.issuer, "sub": "user-1", "aud": cfg.client_id,
        "iat": now, "exp": 4_102_444_800_u64, "nbf": "4102444800", "nonce": "n1"
    }));
    assert_eq!(
        verify_id_token_with_jwks_at(&mistyped_nbf, &jwks, &cfg, Some("n1"), now).unwrap_err(),
        "OIDC token rejected"
    );
    let empty_aud = sign(json!({
        "iss": cfg.issuer, "sub": "user-1", "aud": [],
        "iat": now, "exp": 4_102_444_800_u64
    }));
    assert_eq!(
        verify_id_token_with_jwks_at(&empty_aud, &jwks, &cfg, None, now).unwrap_err(),
        "OIDC token rejected"
    );
    assert!(!audience_matches_client(
        &Audience::Many(vec![]),
        &cfg.client_id
    ));
}

#[test]
fn jwt_verifier_enforces_aud_and_azp() {
    let cfg = sample_config();
    let (pkcs8, jwk) = generate_p256_pair();
    let jwks: JwkSet = serde_json::from_value(json!({"keys": [jwk]})).unwrap();
    let key = EncodingKey::from_ec_der(&pkcs8);
    let sign = |claims: Value| encode(&Header::new(Algorithm::ES256), &claims, &key).unwrap();
    let now = 2_000_000_000_u64;

    let single_many = sign(json!({
        "iss": cfg.issuer, "sub": "u1", "aud": [cfg.client_id], "iat": now, "exp": 4_102_444_800_u64
    }));
    assert!(verify_id_token_with_jwks_at(&single_many, &jwks, &cfg, None, now).is_ok());
    let extra_aud_with_azp = sign(json!({
        "iss": cfg.issuer, "sub": "u1", "aud": ["other", cfg.client_id],
        "azp": cfg.client_id, "iat": now, "exp": 4_102_444_800_u64
    }));
    assert_eq!(
        verify_id_token_with_jwks_at(&extra_aud_with_azp, &jwks, &cfg, None, now).unwrap_err(),
        "OIDC token contains untrusted audience"
    );
    let dup_aud_no_azp = sign(json!({
        "iss": cfg.issuer, "sub": "u1", "aud": [cfg.client_id, cfg.client_id],
        "iat": now, "exp": 4_102_444_800_u64
    }));
    assert_eq!(
        verify_id_token_with_jwks_at(&dup_aud_no_azp, &jwks, &cfg, None, now).unwrap_err(),
        "OIDC token authorized party required"
    );
    let bad_azp = sign(json!({
        "iss": cfg.issuer, "sub": "u1", "aud": cfg.client_id, "azp": "wrong",
        "iat": now, "exp": 4_102_444_800_u64
    }));
    assert_eq!(
        verify_id_token_with_jwks_at(&bad_azp, &jwks, &cfg, None, now).unwrap_err(),
        "OIDC token authorized party mismatch"
    );
}

#[test]
fn jwt_verifier_rejects_malformed_headers_keys_and_accepts_es384() {
    let cfg = sample_config();
    let (p384_der, p384_jwk) = generate_p384_pair();
    let jwks384: JwkSet = serde_json::from_value(json!({"keys": [p384_jwk]})).unwrap();
    assert_eq!(
        verify_id_token_with_jwks("not-a-jwt", &jwks384, &cfg, None).unwrap_err(),
        "OIDC token header invalid"
    );
    let bad_jwk_set: JwkSet =
        serde_json::from_value(json!({"keys": [{"kty": "RSA", "n": "***", "e": "***"}]})).unwrap();
    let fake_rs256 = format!(
        "{}.{}.sig",
        URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256"}"#),
        URL_SAFE_NO_PAD.encode(b"{}")
    );
    assert_eq!(
        verify_id_token_with_jwks(&fake_rs256, &bad_jwk_set, &cfg, None).unwrap_err(),
        "OIDC signing key is invalid"
    );
    let mut h384 = Header::new(Algorithm::ES384);
    h384.kid = Some("k384".into());
    let now = 2_000_000_000_u64;
    let tok384 = encode(
        &h384,
        &json!({
            "iss": cfg.issuer, "sub": "u384", "aud": cfg.client_id,
            "iat": now, "exp": 4_102_444_800_u64
        }),
        &EncodingKey::from_ec_der(&p384_der),
    )
    .unwrap();
    assert_eq!(
        verify_id_token_with_jwks_at(&tok384, &jwks384, &cfg, None, now)
            .unwrap()
            .sub,
        "u384"
    );
}

#[test]
fn jwt_verifier_verifies_real_rs256_and_rejects_wrong_key_expired_and_nbf() {
    let cfg = sample_config();
    let (rsa_key, rsa_jwk) = generate_rsa2048_pair("rsa-1");
    let (wrong_key, _) = generate_rsa2048_pair("rsa-1");
    let jwks: JwkSet = serde_json::from_value(json!({"keys": [rsa_jwk]})).unwrap();
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some("rsa-1".into());
    let now = 2_000_000_000_u64;
    let sign = |key: &EncodingKey, claims: Value| encode(&header, &claims, key).unwrap();

    let ok_tok = sign(
        &rsa_key,
        json!({"iss": cfg.issuer, "sub": "rsa-user", "aud": cfg.client_id, "iat": now, "exp": 4_102_444_800_u64}),
    );
    assert_eq!(
        verify_id_token_with_jwks_at(&ok_tok, &jwks, &cfg, None, now)
            .unwrap()
            .sub,
        "rsa-user"
    );
    for (key, claims) in [
        (
            &wrong_key,
            json!({"iss": cfg.issuer, "sub": "u", "aud": cfg.client_id, "iat": now, "exp": 4_102_444_800_u64}),
        ),
        (
            &rsa_key,
            json!({"iss": cfg.issuer, "sub": "u", "aud": cfg.client_id, "iat": 1_000_000_000_u64, "exp": 1_000_000_100_u64}),
        ),
        (
            &rsa_key,
            json!({"iss": cfg.issuer, "sub": "u", "aud": cfg.client_id, "iat": now, "nbf": 4_102_444_700_u64, "exp": 4_102_444_800_u64}),
        ),
        (
            &rsa_key,
            json!({"iss": cfg.issuer, "sub": "u", "aud": cfg.client_id, "iat": "123", "exp": 4_102_444_800_u64}),
        ),
    ] {
        assert_eq!(
            verify_id_token_with_jwks_at(&sign(key, claims), &jwks, &cfg, None, now).unwrap_err(),
            "OIDC token rejected"
        );
    }
}

#[test]
fn allowlist_requires_verified_email_for_email_and_domain_rules() {
    let mut cfg = sample_config();
    cfg.allowed_domains.insert("example.com".to_string());
    let mut claims = DashboardIdTokenClaims {
        iss: cfg.issuer.clone(),
        sub: "user-1".to_string(),
        aud: Audience::One(cfg.client_id.clone()),
        exp: 4_102_444_800,
        iat: Some(1_700_000_000),
        nbf: None,
        azp: None,
        nonce: Some("nonce".to_string()),
        email: Some("user@example.com".to_string()),
        email_verified: None,
        name: None,
    };
    assert!(!claim_allowed(&claims, &cfg));
    claims.email_verified = Some(false);
    assert!(!claim_allowed(&claims, &cfg));
    claims.email_verified = Some(true);
    assert!(claim_allowed(&claims, &cfg));
    cfg.allowed_domains.clear();
    cfg.allowed_domains.insert("other.example".to_string());
    assert!(!claim_allowed(&claims, &cfg));
    cfg.allowed_domains.clear();
    cfg.allowed_emails.insert("user@example.com".to_string());
    assert!(claim_allowed(&claims, &cfg));
    claims.email_verified = Some(false);
    assert!(!claim_allowed(&claims, &cfg));
}

pub(super) fn invalid_utf8_os() -> OsString {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        OsString::from_wide(&[0xD800])
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        OsString::from_vec(vec![0xff])
    }
}

#[test]
fn allowlist_env_parser_validates_email_and_domain_syntax() {
    assert!(parse_allowlist_os("K", None, true).unwrap().is_empty());
    assert!(parse_allowlist_os(
        "K",
        Some(OsString::from("A@EX.COM, user.name+tag_1@ex.com")),
        true
    )
    .unwrap()
    .contains("user.name+tag_1@ex.com"));
    assert!(
        parse_allowlist_os("K", Some(OsString::from("Sub-1.Example.Net")), false)
            .unwrap()
            .contains("sub-1.example.net")
    );
    for bad_empty in ["", "   ", " , , "] {
        assert_eq!(
            parse_allowlist_os("K", Some(OsString::from(bad_empty)), true).unwrap_err(),
            "K must contain at least one entry when set"
        );
    }
    for bad_domain in [
        "@ex.com", ".ex.com", "ex.com.", "a..b", "-bad.com", "bad_.com",
    ] {
        assert_eq!(
            parse_allowlist_os("K", Some(OsString::from(bad_domain)), false).unwrap_err(),
            "K contains an invalid entry"
        );
    }
    assert_eq!(
        parse_allowlist_os("K", Some(invalid_utf8_os()), true).unwrap_err(),
        "K must be valid UTF-8"
    );
}

#[test]
fn allowlist_env_parser_rejects_malformed_emails() {
    let long_local = format!("{}@example.com", "a".repeat(65));
    let long_email = format!(
        "{}@{}.{}.{}.com",
        "a".repeat(64),
        "b".repeat(63),
        "c".repeat(63),
        "d".repeat(60)
    );
    for bad_email in [
        "not-an-email",
        "@example.com",
        ".user@example.com",
        "user.@example.com",
        "a..b@example.com",
        "a:b@example.com",
        "a@b@example.com",
        "a\nb@example.com",
        "a@.example.com",
        "a@example..com",
        long_local.as_str(),
        long_email.as_str(),
    ] {
        assert_eq!(
            parse_allowlist_os("K", Some(OsString::from(bad_email)), true).unwrap_err(),
            "K contains an invalid entry"
        );
    }
}

#[test]
fn session_ttl_env_parser_validates_bounds_and_utf8() {
    assert_eq!(
        parse_session_ttl_os(None).unwrap(),
        DEFAULT_SESSION_TTL_SECONDS
    );
    assert_eq!(
        parse_session_ttl_os(Some(OsString::from(" 900 "))).unwrap(),
        900
    );
    assert!(parse_session_ttl_os(Some(invalid_utf8_os())).is_err());
    for bad_ttl in ["not-a-number", "0", "-1", "9223372036854775807"] {
        assert!(parse_session_ttl_os(Some(OsString::from(bad_ttl))).is_err());
    }
}
