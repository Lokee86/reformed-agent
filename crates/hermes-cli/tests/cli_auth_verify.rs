//! OAuth status and verification against cached state and loopback token services.

#[path = "support/cli_output.rs"]
mod cli_output;
#[path = "support/isolated_hermes.rs"]
mod isolated;

use std::path::{Path, PathBuf};

use cli_output::{output_within, utf8_output};
use isolated::isolated_hermes;
use serde_json::json;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const STATUS_ACCESS: &str = "fixture-access-tail";
const FIXTURE_EXPIRY: i64 = 4_102_444_800_000;

struct StatusFiles {
    state: PathBuf,
    google: PathBuf,
    qwen: PathBuf,
}

async fn write_status_fixtures(files: &StatusFiles) {
    let state = json!({"version": 1, "providers": {
        "anthropic": {"access_token": STATUS_ACCESS, "source": "fixture-state", "expires_at_ms": FIXTURE_EXPIRY},
        "google-gemini-cli": {"access_token": STATUS_ACCESS},
        "qwen-oauth": {"access_token": STATUS_ACCESS}
    }});
    tokio::fs::write(&files.state, state.to_string())
        .await
        .unwrap();
    let google = json!({
        "access": STATUS_ACCESS,
        "expires": FIXTURE_EXPIRY,
        "email": "fixture@example.invalid",
        "project_id": "fixture-project"
    });
    tokio::fs::write(&files.google, google.to_string())
        .await
        .unwrap();
    let qwen = json!({"access_token": STATUS_ACCESS, "expiry_date": FIXTURE_EXPIRY});
    tokio::fs::write(&files.qwen, qwen.to_string())
        .await
        .unwrap();
}

/// Runs `auth status <provider>` offline and returns its stdout, which must hide the token.
async fn auth_status_stdout(sandbox: &Path, files: &StatusFiles, provider: &str) -> String {
    let output = output_within(
        isolated_hermes(sandbox)
            .env("HERMES_AUTH_FILE", &files.state)
            .env("HERMES_GEMINI_OAUTH_FILE", &files.google)
            .env("HERMES_QWEN_CLI_AUTH_FILE", &files.qwen)
            .env("HTTP_PROXY", "http://127.0.0.1:1")
            .env("HTTPS_PROXY", "http://127.0.0.1:1")
            .args(["auth", "status", provider]),
        10,
        "offline auth status",
    )
    .await;
    assert!(output.status.success(), "{provider}: {output:?}");
    let (_, stdout, stderr) = utf8_output(output);
    assert!(!stdout.contains(STATUS_ACCESS) && !stderr.contains(STATUS_ACCESS));
    stdout
}

fn assert_status_summary(stdout: &str, provider: &str, label: &str, oauth_source: &str) {
    let present = oauth_source != "none";
    let status = stdout
        .lines()
        .find(|line| line.starts_with(&format!("{label}: ")))
        .unwrap_or_else(|| panic!("{provider}: {stdout}"));
    let expires = if present {
        FIXTURE_EXPIRY.to_string()
    } else {
        "unknown".to_owned()
    };
    let reported = status.starts_with(&format!("{label}: logged_in={present} "))
        && status.ends_with(&format!(" source={oauth_source} expires_at_ms={expires}"));
    assert!(reported, "{provider}: {stdout}");
    let source = if present { "auth_json" } else { "none" };
    let presence = format!(
        "provider='{provider}', credential_present={present}, source={source}, oauth_state_present={present}"
    );
    assert!(stdout.contains(&presence), "{provider}: {stdout}");
}

fn assert_status_detail(stdout: &str, provider: &str, present: bool) {
    if !present {
        assert!(stdout.contains("OAuth detail:"), "{provider}: {stdout}");
        return;
    }
    let masked = stdout.contains("OAuth token: ********");
    assert!(masked, "{provider}: {stdout}");
    if provider == "google-gemini-cli" {
        assert!(stdout.contains("Google account: fixture@example.invalid"));
        assert!(stdout.contains("Google project_id: fixture-project"));
    }
}

#[tokio::test]
async fn oauth_status_reports_offline_provider_metadata_and_masks_fixture_tokens() {
    let sandbox = tempfile::tempdir().unwrap();
    let files = StatusFiles {
        state: sandbox.path().join("hermes-oauth-fixture.json"),
        google: sandbox.path().join("google-oauth-fixture.json"),
        qwen: sandbox.path().join("qwen-oauth-fixture.json"),
    };
    for present in [false, true] {
        if present {
            write_status_fixtures(&files).await;
        }
        for (provider, label, fixture_source) in [
            ("anthropic", "Anthropic OAuth", "fixture-state"),
            ("google-gemini-cli", "Google Gemini OAuth", "google-oauth"),
            ("qwen-oauth", "Qwen OAuth", "qwen-cli"),
        ] {
            let stdout = auth_status_stdout(sandbox.path(), &files, provider).await;
            let oauth_source = if present { fixture_source } else { "none" };
            assert_status_summary(&stdout, provider, label, oauth_source);
            assert_status_detail(&stdout, provider, present);
        }
    }
}

const ANTHROPIC_ACCESS: &str = "synthetic-anthropic-cached";
const ANTHROPIC_REFRESH: &str = "synthetic-anthropic-renewal";
const ANTHROPIC_RENEWED_ACCESS: &str = "synthetic-anthropic-renewed";
const ANTHROPIC_RENEWED_REFRESH: &str = "synthetic-anthropic-next";

/// A token service that renews the fixture refresh token at `/renew` and rejects it at `/reject`.
async fn anthropic_token_service() -> MockServer {
    let service = MockServer::start().await;
    let renewed = json!({
        "access_token": ANTHROPIC_RENEWED_ACCESS,
        "refresh_token": ANTHROPIC_RENEWED_REFRESH,
        "token_type": "Bearer",
        "expires_in": 3600
    });
    for (route, reply) in [
        ("/renew", ResponseTemplate::new(200).set_body_json(renewed)),
        (
            "/reject",
            ResponseTemplate::new(400).set_body_json(json!({"error": "invalid_grant"})),
        ),
    ] {
        Mock::given(method("POST"))
            .and(path(route))
            .and(body_string_contains("grant_type=refresh_token"))
            .and(body_string_contains(format!(
                "refresh_token={ANTHROPIC_REFRESH}"
            )))
            .respond_with(reply)
            .expect(1)
            .mount(&service)
            .await;
    }
    service
}

async fn verify_anthropic(sandbox: &Path, state: &Path, token_url: &str) -> (bool, String, String) {
    let output = output_within(
        isolated_hermes(sandbox)
            .env("HERMES_AUTH_FILE", state)
            .env("HERMES_ANTHROPIC_OAUTH_TOKEN_URL", token_url)
            .env("HERMES_ANTHROPIC_OAUTH_CLIENT_ID", "fixture-client")
            .args(["auth", "verify", "anthropic"]),
        20,
        "Anthropic verification",
    )
    .await;
    utf8_output(output)
}

/// Only a renewal rewrites the state file, with the renewed tokens and a later expiry.
async fn assert_anthropic_state(state: &Path, route: &str, original: &str, expires: i64) {
    let saved = tokio::fs::read_to_string(state).await.unwrap();
    if route != "/renew" {
        assert_eq!(saved, original);
        return;
    }
    let saved: serde_json::Value = serde_json::from_str(&saved).unwrap();
    let updated = &saved["providers"]["anthropic"];
    assert_eq!(updated["source"], "hermes_pkce_refresh");
    assert_eq!(updated["access_token"], ANTHROPIC_RENEWED_ACCESS);
    assert_eq!(updated["refresh_token"], ANTHROPIC_RENEWED_REFRESH);
    assert!(updated["expires_at_ms"].as_i64().unwrap() > expires);
}

#[tokio::test]
async fn anthropic_verify_reuses_cached_state_and_persists_a_successful_refresh() {
    let service = anthropic_token_service().await;
    for (route, expires, success, expected) in [
        (
            "/cached",
            FIXTURE_EXPIRY,
            true,
            "status=valid, source=fixture-state",
        ),
        (
            "/renew",
            1,
            true,
            "status=valid_refreshed, source=hermes_pkce_refresh",
        ),
        ("/reject", 1, false, "status=refresh_failed"),
    ] {
        let sandbox = tempfile::tempdir().unwrap();
        let state = sandbox.path().join("fixture-auth.json");
        let original = json!({
            "version": 1,
            "providers": {"anthropic": {
                "access_token": ANTHROPIC_ACCESS,
                "refreshToken": ANTHROPIC_REFRESH,
                "source": "fixture-state",
                "expires_at_ms": expires
            }}
        })
        .to_string();
        tokio::fs::write(&state, &original).await.unwrap();
        let token_url = format!("{}{route}", service.uri());
        let (ok, stdout, stderr) = verify_anthropic(sandbox.path(), &state, &token_url).await;
        assert_eq!(ok, success, "{stdout}\n{stderr}");
        assert!(stdout.contains(expected), "{stdout}");
        for value in [
            ANTHROPIC_ACCESS,
            ANTHROPIC_REFRESH,
            ANTHROPIC_RENEWED_ACCESS,
            ANTHROPIC_RENEWED_REFRESH,
        ] {
            assert!(!stdout.contains(value) && !stderr.contains(value));
        }
        assert_anthropic_state(&state, route, &original, expires).await;
    }
    let requests = service.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
}

async fn verify_gemini(sandbox: &Path, source: &Path, token_url: &str) -> (bool, String, String) {
    let output = output_within(
        isolated_hermes(sandbox)
            .env("HERMES_GEMINI_OAUTH_FILE", source)
            .env("HERMES_GEMINI_OAUTH_TOKEN_URL", token_url)
            .env("HERMES_AUTH_FILE", sandbox.join("hermes-oauth.json"))
            .args(["auth", "verify", "google-gemini-cli"]),
        20,
        "offline Gemini verification",
    )
    .await;
    utf8_output(output)
}

/// A token endpoint that fails the test if the CLI contacts it.
async fn unused_token_endpoint() -> MockServer {
    let endpoint = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(503))
        .expect(0)
        .mount(&endpoint)
        .await;
    endpoint
}

#[tokio::test]
async fn gemini_verify_persists_the_cached_credential_without_contacting_the_provider() {
    let sandbox = tempfile::tempdir().unwrap();
    let source = sandbox.path().join("gemini-oauth.json");
    let endpoint = unused_token_endpoint().await;
    let endpoint_url = format!("{}/token", endpoint.uri());

    let access = "synthetic-gemini-access";
    let cached = json!({
        "access": access,
        "expires": FIXTURE_EXPIRY,
        "project_id": "fixture-project"
    })
    .to_string();

    for (fixture, success, expected) in [
        (
            None,
            false,
            "status=missing, source=none, credential_present=false",
        ),
        (
            Some(cached.as_str()),
            true,
            "status=valid, source=google-oauth, credential_present=true",
        ),
        (
            Some("[]"),
            false,
            "status=refresh_failed, source=env, credential_present=true",
        ),
    ] {
        if let Some(fixture) = fixture {
            tokio::fs::write(&source, fixture).await.unwrap();
        }
        let (ok, stdout, stderr) = verify_gemini(sandbox.path(), &source, &endpoint_url).await;
        assert_eq!(ok, success, "{stdout}\n{stderr}");
        assert!(stdout.contains(expected), "{stdout}");
        assert!(!stdout.contains(access) && !stderr.contains(access));
        if success {
            assert!(stdout.contains("expires_at=2100-01-01T00:00:00+00:00"));
            assert_eq!(tokio::fs::read_to_string(&source).await.unwrap(), cached);
        }
    }
    assert!(endpoint.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn qwen_verification_omits_untrusted_refresh_error_details() {
    const FIXTURE_MARKER: &str = "loopback-provider-diagnostic-marker";
    let endpoint = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": "invalid_grant",
            "error_description": FIXTURE_MARKER,
        })))
        .expect(1)
        .mount(&endpoint)
        .await;

    let sandbox = tempfile::tempdir().expect("temporary CLI home");
    let fixture = sandbox.path().join("fixture.json");
    tokio::fs::write(
        &fixture,
        r#"{"access_token":"expired-fixture","refresh_token":"refresh-fixture","expiry_date":1}"#,
    )
    .await
    .expect("write synthetic Qwen state");

    let output = output_within(
        isolated_hermes(sandbox.path())
            .env("HERMES_QWEN_CLI_AUTH_FILE", &fixture)
            .env(
                "HERMES_QWEN_OAUTH_TOKEN_URL",
                format!("{}/token", endpoint.uri()),
            )
            .env("HERMES_QWEN_OAUTH_CLIENT_ID", "loopback-fixture")
            .args(["auth", "verify", "qwen-oauth"]),
        25,
        "CLI",
    )
    .await;
    let (success, stdout, stderr) = utf8_output(output);
    assert!(!success, "the CLI accepted a rejected refresh");
    assert!(stdout.contains("Auth verify: provider='qwen-oauth', status=missing"));
    let leaked = stdout.contains(FIXTURE_MARKER) || stderr.contains(FIXTURE_MARKER);
    assert!(
        !leaked,
        "the CLI displayed the response's free-form description"
    );
    assert!(stdout.contains("Check the provider's OAuth sign-in and try again."));
}
