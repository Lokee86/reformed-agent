async fn assert_fail_closed_login_and_callback(expected: &str) {
    let response = oidc_login(Query(OidcLoginParams { return_to: None })).await;
    assert!(!response.headers().contains_key(SET_COOKIE));
    let body = response_json(response, StatusCode::SERVICE_UNAVAILABLE).await;
    assert_eq!(body["error"], expected);
    assert_eq!(DashboardOidcConfig::from_env().unwrap_err(), expected);

    let login = LoginCookie {
        state: "state".into(),
        nonce: "nonce".into(),
        code_verifier: "verifier".into(),
        return_to: "/".into(),
        exp: jiff::Timestamp::now().as_second() + 600,
    };
    let signed = sign_json(&login, SECRET.as_bytes());
    let response = oidc_callback(
        callback_params(Some("code"), Some("state")),
        cookie_headers(LOGIN_COOKIE, &signed),
    )
    .await;
    assert_eq!(
        response_json(response, StatusCode::SERVICE_UNAVAILABLE).await["error"],
        expected
    );
}

#[tokio::test]
async fn malformed_provider_urls_fail_before_network_io() {
    let Some(case) = isolated_env_case(
        "malformed_provider_urls_fail_before_network_io",
        &[
            ("HERMES_DASHBOARD_OIDC_CLIENT_ID", "dashboard"),
            ("HERMES_DASHBOARD_SESSION_SECRET", SECRET),
        ],
        &[
            ("bad_issuer", &[("HERMES_DASHBOARD_OIDC_ISSUER", INVALID_URL)]),
            (
                "partial_override",
                &[
                    ("HERMES_DASHBOARD_OIDC_ISSUER", ISSUER_URL),
                    (
                        "HERMES_DASHBOARD_OIDC_AUTHORIZATION_ENDPOINT",
                        "https://issuer.example/authorize",
                    ),
                ],
            ),
            (
                "bad_override",
                &[
                    ("HERMES_DASHBOARD_OIDC_ISSUER", ISSUER_URL),
                    ("HERMES_DASHBOARD_OIDC_AUTHORIZATION_ENDPOINT", INVALID_URL),
                    ("HERMES_DASHBOARD_OIDC_TOKEN_ENDPOINT", INVALID_URL),
                    ("HERMES_DASHBOARD_OIDC_JWKS_URI", INVALID_URL),
                ],
            ),
        ],
    ) else {
        return;
    };
    let expected = match case.as_str() {
        "bad_issuer" => "OIDC issuer URL is invalid",
        "partial_override" => {
            "OIDC endpoint overrides must specify all of authorization_endpoint, token_endpoint, and jwks_uri"
        }
        _ => "OIDC authorization_endpoint URL is invalid",
    };
    assert_fail_closed_login_and_callback(expected).await;
}

#[tokio::test]
async fn callback_rejects_provider_errors_and_blank_parameters() {
    let mut provider_error = callback_params(None, None);
    provider_error.0.error = Some("access_denied".into());
    provider_error.0.error_description = Some("Consent declined canary-secret".into());
    let response = oidc_callback(provider_error, HeaderMap::new()).await;
    assert_eq!(
        response_json(response, StatusCode::UNAUTHORIZED).await,
        json!({"error": "OIDC provider rejected authorization"})
    );

    for (code, state, error) in [
        (None, Some("state"), "missing code"),
        (Some(" \t "), Some("state"), "missing code"),
        (Some(" code "), Some("state"), "invalid code"),
        (Some("code"), None, "missing state"),
        (Some("code"), Some(" \t "), "missing state"),
        (Some("code"), Some("state\n"), "invalid state"),
    ] {
        let response = oidc_callback(callback_params(code, state), HeaderMap::new()).await;
        assert_eq!(
            response_json(response, StatusCode::BAD_REQUEST).await,
            json!({"error": error})
        );
    }
}

#[tokio::test]
async fn logout_expires_both_auth_cookies() {
    let response = auth_logout().await;
    let cookies: Vec<_> = response
        .headers()
        .get_all(SET_COOKIE)
        .iter()
        .map(|value| value.to_str().unwrap())
        .collect();
    assert_eq!(
        cookies,
        [
            "hermes_dashboard_session=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax",
            "hermes_dashboard_oidc_login=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax",
        ]
    );
    assert_eq!(
        response_json(response, StatusCode::OK).await,
        json!({"status": "ok", "logged_out": true})
    );
}

#[test]
fn cookie_helpers_preserve_attributes_and_reject_invalid_headers() {
    let payload = json!({"sub": "dashboard-user"});
    let cookie = sign_cookie(SESSION_COOKIE, &payload, SECRET.as_bytes(), 42, false);
    let (pair, attributes) = cookie.split_once(';').unwrap();
    assert_eq!(attributes, " Path=/; Max-Age=42; HttpOnly; SameSite=Lax");
    let (name, signed) = pair.split_once('=').unwrap();
    assert_eq!(name, SESSION_COOKIE);
    assert_eq!(
        verify_signed_json::<Value>(signed, SECRET.as_bytes()).unwrap(),
        payload
    );

    let mut response = redirect_with_cookie("/dashboard\r\n", "bad\ncookie");
    assert_eq!(response.status(), StatusCode::FOUND);
    assert!(!response.headers().contains_key(LOCATION));
    assert!(!response.headers().contains_key(SET_COOKIE));
    clear_cookie(&mut response, "invalid\nname");
    assert!(!response.headers().contains_key(SET_COOKIE));
}

fn claims_config() -> DashboardOidcConfig {
    DashboardOidcConfig {
        issuer: ISSUER_URL.into(),
        client_id: "dashboard".into(),
        client_secret: None,
        redirect_uri: "https://dashboard.example/auth/oidc/callback".into(),
        scopes: vec!["openid".into()],
        allowed_emails: HashSet::new(),
        allowed_domains: HashSet::new(),
        allowed_endpoint_origins: HashSet::new(),
        session_ttl_seconds: 900,
        authorization_endpoint: None,
        token_endpoint: None,
        jwks_uri: None,
        cookie_secure: true,
        session_secret: SECRET.as_bytes().to_vec(),
    }
}

#[test]
fn allowlist_only_requires_an_email_when_restricted() {
    let mut config = claims_config();
    let mut claims = DashboardIdTokenClaims {
        iss: config.issuer.clone(),
        sub: "dashboard-user".into(),
        aud: Audience::One(config.client_id.clone()),
        exp: 4_102_444_800,
        iat: None,
        nbf: None,
        azp: None,
        nonce: None,
        email: None,
        email_verified: None,
        name: None,
    };
    assert!(claim_allowed(&claims, &config));

    config.allowed_domains.insert("example.com".into());
    assert!(!claim_allowed(&claims, &config));
    claims.email = Some("missing-domain".into());
    assert!(!claim_allowed(&claims, &config));
    claims.email = Some("USER@EXAMPLE.COM".into());
    assert!(!claim_allowed(&claims, &config));
    claims.email_verified = Some(false);
    assert!(!claim_allowed(&claims, &config));
    claims.email_verified = Some(true);
    assert!(claim_allowed(&claims, &config));
    claims.email = Some("missing-domain".into());
    assert!(!claim_allowed(&claims, &config));
    claims.email = None;
    assert!(!claim_allowed(&claims, &config));
}

#[test]
fn asymmetric_key_selection_and_nonce_validation() {
    use aws_lc_rs::rand::SystemRandom;
    use aws_lc_rs::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};
    use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};

    let config = claims_config();
    let pkcs8 =
        EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &SystemRandom::new())
            .unwrap();
    let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref()).unwrap();
    let point = pair.public_key().as_ref();
    let jwks: JwkSet = serde_json::from_value(json!({
        "keys": [
            {
                "kty": "EC", "kid": "p256", "crv": "P-256",
                "x": URL_SAFE_NO_PAD.encode(&point[1..33]),
                "y": URL_SAFE_NO_PAD.encode(&point[33..65])
            },
            {
                "kty": "oct", "kid": "symmetric",
                "k": URL_SAFE_NO_PAD.encode(b"test-key")
            }
        ]
    }))
    .unwrap();

    assert_eq!(
        jwt::select_jwk(&jwks, None, Algorithm::ES256).unwrap_err(),
        "OIDC token is missing key identifier for multi-key JWKS"
    );
    assert_eq!(
        jwt::select_jwk(&jwks, Some("absent-canary"), Algorithm::ES256).unwrap_err(),
        "OIDC signing key not found"
    );
    assert_eq!(
        jwt::select_jwk(&jwks, Some("symmetric"), Algorithm::ES256).unwrap_err(),
        "OIDC signing key is incompatible with token algorithm"
    );

    let mut header = Header::new(Algorithm::ES256);
    header.kid = Some("p256".into());
    let token = encode(
        &header,
        &json!({
            "iss": config.issuer,
            "sub": "dashboard-user",
            "aud": [config.client_id],
            "azp": config.client_id,
            "iat": 1_700_000_000_u64,
            "exp": 4_102_444_800_u64,
            "nonce": "original-nonce"
        }),
        &EncodingKey::from_ec_der(pkcs8.as_ref()),
    )
    .unwrap();

    let claims = verify_id_token_with_jwks(&token, &jwks, &config, Some("original-nonce")).unwrap();
    assert_eq!(claims.sub, "dashboard-user");
    assert!(matches!(
        &claims.aud,
        Audience::Many(auds) if auds == &vec![config.client_id.clone()]
    ));
    assert_eq!(
        verify_id_token_with_jwks(&token, &jwks, &config, Some("different-nonce")).unwrap_err(),
        "OIDC token nonce mismatch"
    );
    let claims = verify_id_token_with_jwks(&token, &jwks, &config, None).unwrap();
    assert_eq!(claims.nonce.as_deref(), Some("original-nonce"));

    let extra_aud_token = encode(
        &header,
        &json!({
            "iss": config.issuer,
            "sub": "dashboard-user",
            "aud": ["another-client", config.client_id],
            "azp": config.client_id,
            "iat": 1_700_000_000_u64,
            "exp": 4_102_444_800_u64,
            "nonce": "original-nonce"
        }),
        &EncodingKey::from_ec_der(pkcs8.as_ref()),
    )
    .unwrap();
    assert_eq!(
        verify_id_token_with_jwks(&extra_aud_token, &jwks, &config, Some("original-nonce"))
            .unwrap_err(),
        "OIDC token contains untrusted audience"
    );

    let wrong_aud_token = encode(
        &header,
        &json!({
            "iss": config.issuer,
            "sub": "dashboard-user",
            "aud": "different-client",
            "exp": 4_102_444_800_u64,
            "nonce": "original-nonce"
        }),
        &EncodingKey::from_ec_der(pkcs8.as_ref()),
    )
    .unwrap();
    assert_eq!(
        verify_id_token_with_jwks(&wrong_aud_token, &jwks, &config, None).unwrap_err(),
        "OIDC token rejected"
    );
}

#[tokio::test]
async fn discover_oidc_metadata_rejects_issuer_mismatch() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let issuer = format!("http://{}", listener.local_addr().unwrap());
    let router = axum::Router::new().route(
        "/.well-known/openid-configuration",
        axum::routing::get(|| async {
            axum::Json(json!({
                "issuer": "https://other-issuer.example",
                "authorization_endpoint": "https://other-issuer.example/authorize",
                "token_endpoint": "https://other-issuer.example/token",
                "jwks_uri": "https://other-issuer.example/jwks",
            }))
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let err = discover_oidc_metadata(&issuer).await.unwrap_err();
    assert_eq!(err, "OIDC discovery issuer mismatch");
    server.abort();
    let _ = server.await;
}
