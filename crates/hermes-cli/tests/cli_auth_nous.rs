//! Nous Portal credentials across `portal`, `auth` and `secrets` commands against a loopback portal.

#[path = "support/cli_output.rs"]
mod cli_output;
#[path = "support/isolated_hermes.rs"]
mod isolated;

use std::path::{Path, PathBuf};

use cli_output::{output_within, utf8_output};
use isolated::isolated_hermes;
use serde_json::{json, Value};
use wiremock::matchers::{body_partial_json, body_string_contains, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const NOUS_ORIGINAL_REFRESH: &str = "fixture-nous-refresh-original";
const NOUS_ROTATED_REFRESH: &str = "fixture-nous-refresh-rotated";
const PORTAL_INFO: [&str; 2] = ["portal", "info"];
const VERIFY: [&str; 3] = ["auth", "verify", "nous"];

fn nous_fixture_token(valid_for_seconds: i64) -> String {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine as _;

    let claims = json!({
        "exp": jiff::Timestamp::now().as_second() + valid_for_seconds,
        "scope": "inference:invoke",
    });
    format!(
        "e30.{}.fixture",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap())
    )
}

fn write_nous_import(sandbox: &Path, origin: &str, access: &str) -> PathBuf {
    let legacy = sandbox.join("nous-import.json");
    let state = json!({
        "portal_base_url": origin,
        "inference_base_url": format!("{origin}/inference/v1"),
        "client_id": "fixture-client",
        "scope": "inference:invoke",
        "token_type": "Bearer",
        "access_token": access,
        "refresh_token": NOUS_ORIGINAL_REFRESH,
        "obtained_at": hermes_core::time::now_rfc3339(),
    });
    std::fs::write(&legacy, serde_json::to_vec(&state).unwrap()).expect("write Nous fixture");
    legacy
}

fn nous_cli(sandbox: &Path, origin: &str) -> tokio::process::Command {
    use base64::{engine::general_purpose::STANDARD, Engine as _};

    let home = sandbox.join("hermes");
    std::fs::create_dir_all(home.join("auth")).expect("create the fixture vault directory");
    let mut command = isolated_hermes(sandbox);
    command
        .env("HERMES_AUTH_FILE", home.join("auth.json"))
        .env("HERMES_PORTAL_BASE_URL", origin)
        .env("NOUS_PORTAL_BASE_URL", origin)
        .env("NOUS_INFERENCE_BASE_URL", format!("{origin}/inference/v1"))
        .env("HERMES_MODEL", "nous:fixture-model")
        .env("HERMES_TOKEN_STORE_KEY_B64", STANDARD.encode([0u8; 32]))
        .env("HTTP_PROXY", "http://127.0.0.1:1")
        .env("HTTPS_PROXY", "http://127.0.0.1:1")
        .env("NO_PROXY", "127.0.0.1")
        .stdin(std::process::Stdio::null());
    command
}

async fn assert_nous_cli(
    mut command: tokio::process::Command,
    args: &[&str],
    success: bool,
    expected: &[&str],
    hidden: &[&str],
) {
    let output = output_within(
        command.args(args),
        30,
        &format!("Nous fixture command {args:?}"),
    )
    .await;
    let (ok, stdout, stderr) = utf8_output(output);
    for value in hidden {
        let exposed = stdout.contains(value) || stderr.contains(value);
        assert!(!exposed, "{args:?} exposed a fixture credential");
    }
    assert_eq!(ok, success, "{args:?}: {stdout}\n{stderr}");
    for text in expected {
        let shown = stdout.contains(text) || stderr.contains(text);
        assert!(shown, "{args:?}: expected {text:?} in {stdout}\n{stderr}");
    }
}

/// One isolated CLI home against one loopback portal, with the credentials no output may show.
struct Nous<'a> {
    sandbox: &'a Path,
    origin: &'a str,
    hidden: &'a [&'a str],
}

impl Nous<'_> {
    fn cli(&self) -> tokio::process::Command {
        nous_cli(self.sandbox, self.origin)
    }

    async fn check(&self, args: &[&str], success: bool, expected: &[&str]) {
        assert_nous_cli(self.cli(), args, success, expected, self.hidden).await;
    }

    fn read_auth(&self) -> Value {
        let auth = self.sandbox.join("hermes").join("auth.json");
        serde_json::from_slice(&std::fs::read(auth).unwrap()).unwrap()
    }
}

/// Before any import, only an environment key counts as a credential.
async fn assert_nous_starts_empty(nous: &Nous<'_>, env_key: &str) {
    let missing =
        "status=missing, source=none, credential_present=false, oauth_state_present=false";
    nous.check(
        &PORTAL_INFO,
        true,
        &["credential_present=false, source=none"],
    )
    .await;
    nous.check(&VERIFY, false, &[missing]).await;
    let mut env_status = nous.cli();
    env_status.env("NOUS_API_KEY", env_key);
    let expected = ["credential_present=true, source=env"];
    assert_nous_cli(env_status, &PORTAL_INFO, true, &expected, nous.hidden).await;
}

/// The portal renews each refresh token in turn and answers the inference probes in order.
async fn mount_nous_portal(portal: &MockServer, origin: &str, renewed: &str) {
    for (refresh, requests) in [(NOUS_ORIGINAL_REFRESH, 1), (NOUS_ROTATED_REFRESH, 2)] {
        Mock::given(method("POST"))
            .and(path("/api/oauth/token"))
            .and(body_string_contains("grant_type=refresh_token"))
            .and(body_string_contains(format!("refresh_token={refresh}")))
            .and(body_string_contains("client_id=fixture-client"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": renewed,
                "refresh_token": NOUS_ROTATED_REFRESH,
                "scope": "inference:invoke",
                "expires_in": 900,
                "inference_base_url": format!("{origin}/inference/v1"),
            })))
            .expect(requests)
            .mount(portal)
            .await;
    }
    for (priority, status) in [(1, 200), (2, 401), (3, 401), (4, 200)] {
        Mock::given(method("POST"))
            .and(path("/inference/v1/chat/completions"))
            .and(header("authorization", format!("Bearer {renewed}")))
            .and(body_partial_json(
                json!({"model": "fixture-model", "max_tokens": 1}),
            ))
            .respond_with(ResponseTemplate::new(status))
            .with_priority(priority)
            .up_to_n_times(1)
            .expect(1)
            .mount(portal)
            .await;
    }
}

/// `portal setup` saves the import, and two OAuth pool entries join it.
async fn assert_nous_setup_and_pool(nous: &Nous<'_>, legacy: &Path) {
    let mut setup = nous.cli();
    setup.env("HERMES_NOUS_OAUTH_FILE", legacy);
    let saved = ["Nous OAuth credential saved as provider 'nous'"];
    assert_nous_cli(setup, &["portal", "setup"], true, &saved, nous.hidden).await;
    let stored = ["Stored providers (1):", "- nous (env: NOUS_API_KEY)"];
    nous.check(&["secrets", "list"], true, &stored).await;

    let add = ["auth", "add", "nous", "--type", "oauth"];
    nous.check(&add, true, &["Added Nous OAuth credential (label='nous-1'"])
        .await;
    let labelled = [
        "auth",
        "add",
        "nous",
        "--type",
        "oauth",
        "--label",
        "wattle-notes",
    ];
    let added = ["Added Nous OAuth credential (label='wattle-notes'"];
    nous.check(&labelled, true, &added).await;
    let listed = ["nous (2 credentials):", "nous-1", "wattle-notes"];
    nous.check(&["auth", "list", "nous"], true, &listed).await;
}

/// The saved state and both pool entries hold the renewed token and the rotated refresh token.
fn assert_nous_renewed_state(nous: &Nous<'_>, renewed: &str) {
    let auth = nous.read_auth();
    assert_eq!(auth["providers"]["nous"]["access_token"], renewed);
    let rotated = &auth["providers"]["nous"]["refresh_token"];
    assert_eq!(rotated, NOUS_ROTATED_REFRESH);
    let pool = nous.sandbox.join("hermes").join("auth/pool.json");
    let pool: Value = serde_json::from_slice(&std::fs::read(pool).unwrap()).unwrap();
    let entries = pool["providers"]["nous"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    assert_ne!(entries[0]["id"], entries[1]["id"]);
    for entry in entries {
        assert_eq!(entry["auth_type"], "oauth");
        assert_eq!(entry["access_token"], renewed);
    }
}

/// With only the vault credential left, a rejected probe clears the saved state and a later
/// successful one restores it.
async fn assert_nous_vault_recovery(nous: &Nous<'_>, renewed: &str) {
    let home = nous.sandbox.join("hermes");
    tokio::fs::rename(
        home.join("auth.json"),
        home.join("auth.before-vault-recovery.json"),
    )
    .await
    .unwrap();
    let rejected = [
        "status=refresh_failed, source=vault_invoke_jwt, credential_present=true, oauth_state_present=false",
        "detail=live_probe_failed: HTTP 401",
    ];
    nous.check(&VERIFY, false, &rejected).await;
    assert!(nous.read_auth()["providers"]["nous"].is_null());
    let refreshed = [
        "status=valid_refreshed, source=vault_invoke_jwt, credential_present=true, oauth_state_present=false",
    ];
    nous.check(&VERIFY, true, &refreshed).await;
    let recovered = nous.read_auth();
    assert_eq!(recovered["providers"]["nous"]["access_token"], renewed);
    let rotated = &recovered["providers"]["nous"]["refresh_token"];
    assert_eq!(rotated, NOUS_ROTATED_REFRESH);
}

#[tokio::test]
async fn nous_portal_imports_and_verifies_credentials_across_cli_commands() {
    let sandbox = tempfile::tempdir().unwrap();
    let portal = MockServer::start().await;
    let origin = portal.uri();
    let before = nous_fixture_token(300);
    let renewed = nous_fixture_token(900);
    let env_key = "fixture-nous-environment";
    let hidden = [
        before.as_str(),
        renewed.as_str(),
        NOUS_ORIGINAL_REFRESH,
        NOUS_ROTATED_REFRESH,
        env_key,
    ];
    let nous = Nous {
        sandbox: sandbox.path(),
        origin: &origin,
        hidden: &hidden,
    };
    assert_nous_starts_empty(&nous, env_key).await;

    let legacy = write_nous_import(sandbox.path(), &origin, &before);
    let original_import = tokio::fs::read(&legacy).await.unwrap();
    let mut imported_status = nous.cli();
    imported_status.env("HERMES_NOUS_OAUTH_FILE", &legacy);
    let imported = ["credential_present=true, source=auth_json"];
    assert_nous_cli(imported_status, &PORTAL_INFO, true, &imported, &hidden).await;

    mount_nous_portal(&portal, &origin, &renewed).await;
    assert_nous_setup_and_pool(&nous, &legacy).await;
    let valid =
        "status=valid, source=invoke_jwt, credential_present=true, oauth_state_present=true";
    nous.check(&VERIFY, true, &[valid]).await;
    let failed = [
        "status=refresh_failed, source=invoke_jwt, credential_present=true, oauth_state_present=true",
        "detail=live_probe_failed: HTTP 401",
    ];
    nous.check(&VERIFY, false, &failed).await;
    assert_eq!(tokio::fs::read(&legacy).await.unwrap(), original_import);
    assert_nous_renewed_state(&nous, &renewed);
    assert_nous_vault_recovery(&nous, &renewed).await;
}

/// The portal answers the refresh with `status` and `payload`, and fails any device login.
async fn mount_failed_refresh(portal: &MockServer, status: u16, payload: Value, device: bool) {
    Mock::given(method("POST"))
        .and(path("/api/oauth/token"))
        .and(body_string_contains("grant_type=refresh_token"))
        .and(body_string_contains(format!(
            "refresh_token={NOUS_ORIGINAL_REFRESH}"
        )))
        .respond_with(ResponseTemplate::new(status).set_body_json(payload))
        .expect(1)
        .mount(portal)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/oauth/device/code"))
        .respond_with(ResponseTemplate::new(503).set_body_json(json!({
            "error": "fixture device endpoint unavailable"
        })))
        .expect(u64::from(device))
        .mount(portal)
        .await;
}

#[tokio::test]
async fn nous_portal_reports_refresh_failures_without_saving_a_vault_credential() {
    for (status, payload, starts_device_login, detail) in [
        (
            503,
            json!({"error": "fixture unavailable"}),
            false,
            "fixture unavailable",
        ),
        (
            200,
            json!({"refresh_token": NOUS_ROTATED_REFRESH}),
            false,
            "missing access_token",
        ),
        (
            400,
            json!({"error": "invalid_grant"}),
            true,
            "fixture device endpoint unavailable",
        ),
    ] {
        let sandbox = tempfile::tempdir().unwrap();
        let portal = MockServer::start().await;
        let origin = portal.uri();
        let access = nous_fixture_token(300);
        let legacy = write_nous_import(sandbox.path(), &origin, &access);
        let hidden = [access.as_str(), NOUS_ORIGINAL_REFRESH, NOUS_ROTATED_REFRESH];
        mount_failed_refresh(&portal, status, payload, starts_device_login).await;

        let mut command = nous_cli(sandbox.path(), &origin);
        command.env("HERMES_NOUS_OAUTH_FILE", &legacy);
        assert_nous_cli(command, &["portal", "setup"], false, &[detail], &hidden).await;
        let expected = if starts_device_login {
            "credential_present=false, source=none"
        } else {
            "credential_present=true, source=auth_json"
        };
        let info = nous_cli(sandbox.path(), &origin);
        assert_nous_cli(info, &PORTAL_INFO, true, &[expected], &hidden).await;
    }
}
