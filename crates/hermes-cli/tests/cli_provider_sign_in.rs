#[path = "support/isolated_hermes.rs"]
mod support;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
#[cfg(target_os = "linux")]
use wiremock::matchers::body_partial_json;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const FIXTURE: &str = "synthetic-sign-in-value-for-tests";

fn cli(home: &Path) -> Command {
    let mut command = support::isolated_hermes(home);
    command
        // Keep native credential helpers and the system key store out of the fixture.
        .env("PATH", home)
        .env("HERMES_TOKEN_STORE_KEY_B64", STANDARD.encode([0u8; 32]))
        .env("HERMES_NO_BROWSER", "1")
        .env("HERMES_AUTH_FILE", home.join("state.json"))
        .env("HTTP_PROXY", "http://127.0.0.1:1")
        .env("HTTPS_PROXY", "http://127.0.0.1:1")
        .env("NO_PROXY", "127.0.0.1,localhost");
    command
}

async fn invoke(command: &mut Command, input: &str, success: bool) -> (String, String) {
    let output = tokio::time::timeout(Duration::from_secs(30), async {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(input.as_bytes()).await.unwrap();
        drop(stdin);
        child.wait_with_output().await.unwrap()
    })
    .await
    .expect("sign-in command timed out");
    let stdout = std::str::from_utf8(&output.stdout).unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stdout.contains(FIXTURE) && !stderr.contains(FIXTURE));
    assert_eq!(output.status.success(), success, "{}", output.status);
    (stdout.to_owned(), stderr.into_owned())
}

async fn run(command: &mut Command, input: &str, success: bool) -> String {
    let (stdout, stderr) = invoke(command, input, success).await;
    if success {
        stdout
    } else {
        stderr
    }
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

#[tokio::test]
async fn incomplete_platform_prompts_leave_configuration_unchanged() {
    for (platform, input, expected) in [
        ("weixin", "  \n", "Weixin account_id cannot be empty"),
        ("weixin", "account\n \n", "Weixin token cannot be empty"),
        ("qqbot", "\n", "QQBot app_id cannot be empty"),
        ("qqbot", "app\n \n", "QQBot client_secret cannot be empty"),
    ] {
        let sandbox = tempfile::tempdir().unwrap();
        let home = sandbox.path();
        let config = home.join("hermes/config.yaml");
        fs::create_dir(config.parent().unwrap()).unwrap();
        let original = "platforms: {}\n";
        fs::write(&config, original).unwrap();
        let error = run(cli(home).args(["auth", "login", platform]), input, false).await;
        assert!(error.contains(expected), "expected {expected}");
        assert_eq!(fs::read_to_string(config).unwrap(), original);
        assert!(!home.join("hermes/weixin/accounts/account.json").exists());
    }
}

#[tokio::test]
async fn unavailable_qq_portal_falls_back_to_manual_credentials() {
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path();
    // An invalid port fails before any connection, even on a machine with network access.
    let report = run(
        cli(home)
            .args(["auth", "login", "qqbot", "--qr"])
            .env("QQ_PORTAL_HOST", "127.0.0.1:invalid")
            .env("QQ_ONBOARD_CREATE_PATH", "/fixture/create")
            .env("QQ_ONBOARD_POLL_PATH", "/fixture/poll"),
        &format!("manual-app\n{FIXTURE}\n"),
        true,
    )
    .await;
    assert!(report.contains("QQBot QR setup failed, falling back to manual credentials"));
    let config = hermes_config::load_user_config_file(&home.join("hermes/config.yaml")).unwrap();
    let qq = &config.platforms["qqbot"];
    assert!(qq.enabled);
    assert_eq!(qq.extra["app_id"], "manual-app");
    assert_eq!(qq.extra["client_secret"], FIXTURE);
    assert!(!qq.extra.contains_key("user_openid"));
}

#[tokio::test]
async fn weixin_retries_bad_polls_and_discards_an_incomplete_confirmation() {
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path();
    let server = MockServer::start().await;
    let display = format!("{}/display", server.uri());
    Mock::given(method("GET"))
        .and(path("/ilink/bot/get_bot_qrcode"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "qrcode": "fixture-code", "qrcode_img_content": display
        })))
        .expect(1)
        .mount(&server)
        .await;
    for (priority, response) in [
        ResponseTemplate::new(503),
        ResponseTemplate::new(200).set_body_string("{"),
        ResponseTemplate::new(200).set_body_json(json!({"status": "unknown"})),
        ResponseTemplate::new(200).set_body_json(json!({
            "status": "confirmed", "account_id": "incomplete"
        })),
    ]
    .into_iter()
    .enumerate()
    {
        Mock::given(method("GET"))
            .and(path("/ilink/bot/get_qrcode_status"))
            .and(query_param("qrcode", "fixture-code"))
            .respond_with(response)
            .with_priority(priority as u8 + 1)
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
    }

    let report = run(
        cli(home)
            .args(["auth", "login", "weixin", "--qr"])
            .env("WEIXIN_BASE_URL", server.uri()),
        &format!("manual-account\n{FIXTURE}\n"),
        true,
    )
    .await;
    assert!(report.contains(&display));
    assert!(report.contains("confirmed but payload missing ilink_bot_id/bot_token"));
    let accounts = home.join("hermes/weixin/accounts");
    assert_eq!(fs::read_dir(&accounts).unwrap().count(), 1);
    let account = read_json(&accounts.join("manual-account.json"));
    assert_eq!(account["token"], FIXTURE);
    assert_eq!(account["base_url"], server.uri());
}

#[cfg(target_os = "linux")]
fn anthropic(home: &Path, server: &MockServer) -> Command {
    // Discovery can read the system keychain on macOS.
    let mut command = cli(home);
    command
        .env(
            "HERMES_ANTHROPIC_OAUTH_AUTHORIZE_URL",
            format!("{}/authorize", server.uri()),
        )
        .env(
            "HERMES_ANTHROPIC_OAUTH_TOKEN_URL",
            format!("{}/exchange", server.uri()),
        )
        .env("HERMES_ANTHROPIC_OAUTH_CLIENT_ID", "fixture-client");
    command
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn rejected_authorisations_do_not_create_oauth_or_pool_entries() {
    let server = MockServer::start().await;
    for (input, response, expected) in [
        (" \n", None, "No authorization code entered"),
        ("#state\n", None, "authorization code is empty"),
        (
            "denied#state\n",
            Some(ResponseTemplate::new(400).set_body_json(json!({"error": "fixture denied"}))),
            "400 Bad Request): fixture denied",
        ),
        (
            "malformed#state\n",
            Some(ResponseTemplate::new(200).set_body_string("{")),
            "invalid Anthropic OAuth response",
        ),
        (
            "array#state\n",
            Some(ResponseTemplate::new(200).set_body_json(json!([]))),
            "response is not a JSON object",
        ),
        (
            "blank#state\n",
            Some(ResponseTemplate::new(200).set_body_json(json!({"access_token": "  "}))),
            "response missing access_token",
        ),
    ] {
        let sandbox = tempfile::tempdir().unwrap();
        let home = sandbox.path();
        if let Some(response) = response {
            let code = input.split_once('#').unwrap().0;
            Mock::given(method("POST"))
                .and(path("/exchange"))
                .and(body_partial_json(json!({"code": code, "state": "state"})))
                .respond_with(response)
                .expect(1)
                .mount(&server)
                .await;
        }
        let error = run(
            anthropic(home, &server).args(["auth", "add", "anthropic", "--type", "oauth"]),
            input,
            false,
        )
        .await;
        assert!(error.contains(expected), "expected {expected}");
        assert!(!home.join("state.json").exists());
        assert!(!home.join("hermes/auth/pool.json").exists());
        assert!(!home.join("hermes/auth/tokens.json").exists());
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 4);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn fresh_authorisation_persists_the_exchange_and_only_pools_an_explicit_add() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/exchange"))
        .and(body_partial_json(json!({
            "grant_type": "authorization_code", "client_id": "fixture-client",
            "code": "fixture-code", "state": "fixture-state"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": format!(" {FIXTURE} "), "expires_in": 3600
        })))
        .expect(2)
        .mount(&server)
        .await;
    for action in ["login", "add"] {
        let sandbox = tempfile::tempdir().unwrap();
        let home = sandbox.path();
        let mut command = anthropic(home, &server);
        command.args(["auth", action, "anthropic"]);
        if action == "add" {
            command.args(["--type", "oauth"]);
        }
        run(&mut command, " fixture-code#fixture-state \n", true).await;
        let state = read_json(&home.join("state.json"));
        let saved = &state["providers"]["anthropic"];
        assert_eq!(saved["access_token"], FIXTURE);
        assert_eq!(saved["source"], "hermes_pkce");
        let pool = home.join("hermes/auth/pool.json");
        if action == "add" {
            let pool = read_json(&pool);
            let entries = pool["providers"]["anthropic"].as_array().unwrap();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0]["access_token"], FIXTURE);
            assert_eq!(entries[0]["source"], "hermes_pkce");
        } else {
            assert!(!pool.exists());
        }
        let listed = run(cli(home).args(["secrets", "list"]), "", true).await;
        assert!(listed.contains(" - anthropic"));
    }
}

#[tokio::test]
async fn status_prefers_environment_over_saved_state_without_printing_values() {
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path();
    let providers = [
        ("openai", "OPENAI_API_KEY"),
        ("anthropic", "ANTHROPIC_API_KEY"),
        ("qwen-oauth", "HERMES_QWEN_OAUTH_API_KEY"),
        ("google-gemini-cli", "HERMES_GEMINI_OAUTH_API_KEY"),
    ];
    let state = home.join("state.json");
    let original = json!({"version": 1, "providers": {
        "openai": {"access_token": FIXTURE},
        "anthropic": {"access_token": FIXTURE},
        "qwen-oauth": {"access_token": FIXTURE},
        "google-gemini-cli": {"access_token": FIXTURE}
    }})
    .to_string();
    fs::write(&state, &original).unwrap();
    for (provider, key) in providers {
        for source in ["auth_json", "env"] {
            let mut command = cli(home);
            if source == "env" {
                command.env(key, format!("env-{FIXTURE}"));
            }
            let report = run(command.args(["auth", "status", provider]), "", true).await;
            let expected = format!(
                "provider='{provider}', credential_present=true, source={source}, oauth_state_present=true"
            );
            assert!(report.contains(&expected), "expected {expected}");
        }
    }
    let report = run(
        cli(home)
            .args(["auth", "status", "all"])
            .env("QQ_APP_ID", "fixture-app")
            .env("QQ_CLIENT_SECRET", FIXTURE),
        "",
        true,
    )
    .await;
    for (provider, expected) in [
        (
            "openai",
            "present=true source=auth_json oauth_state_present=true",
        ),
        ("qqbot", "present=true source=env enabled=false"),
    ] {
        let row = report
            .lines()
            .find(|line| line.split_whitespace().nth(1) == Some(provider))
            .unwrap();
        assert!(row.contains(expected), "expected {expected} for {provider}");
    }
    assert_eq!(fs::read_to_string(state).unwrap(), original);
}

#[tokio::test]
async fn telegram_login_saves_a_trimmed_environment_token_without_prompting() {
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path();
    run(
        cli(home)
            .args(["auth", "login", "telegram"])
            .env("TELEGRAM_BOT_TOKEN", format!(" {FIXTURE} ")),
        "",
        true,
    )
    .await;
    let config = hermes_config::load_user_config_file(&home.join("hermes/config.yaml")).unwrap();
    let telegram = &config.platforms["telegram"];
    assert!(telegram.enabled);
    assert_eq!(telegram.token.as_deref(), Some(FIXTURE));
}

#[tokio::test]
async fn prompted_secret_can_supply_a_pool_entry_without_echoing_the_value() {
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path();
    run(
        cli(home).args(["secrets", "set", "openrouter"]),
        &format!("  {FIXTURE}  \n"),
        true,
    )
    .await;
    run(
        cli(home).args(["auth", "add", "openrouter", "--type", "api_key"]),
        "",
        true,
    )
    .await;
    let pool = read_json(&home.join("hermes/auth/pool.json"));
    let entry = &pool["providers"]["openrouter"][0];
    assert_eq!(entry["auth_type"], "api_key");
    assert_eq!(entry["access_token"], FIXTURE);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn verify_all_reports_each_missing_provider_before_returning_failure() {
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path();
    let (report, errors) = invoke(cli(home).args(["auth", "verify", "all"]), "", false).await;
    let failed = errors
        .split_once("OAuth verification failed for provider(s): ")
        .expect("failed provider list")
        .1
        .lines()
        .next()
        .unwrap()
        .split(", ")
        .collect::<Vec<_>>();
    for provider in hermes_cli::providers::OAUTH_CAPABLE_PROVIDERS {
        assert!(
            report.contains(&format!("provider='{provider}', status=missing")),
            "missing status for {provider}"
        );
        assert!(failed.contains(provider), "missing failure for {provider}");
    }
    assert!(!home.join("state.json").exists());
}

#[tokio::test]
async fn expired_weixin_codes_stop_retrying_and_allow_manual_recovery() {
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/ilink/bot/get_bot_qrcode"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"qrcode": "expired"})))
        .expect(4)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/ilink/bot/get_qrcode_status"))
        .and(query_param("qrcode", "expired"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "expired"})))
        .expect(4)
        .mount(&server)
        .await;
    let report = run(
        cli(home)
            .args(["auth", "login", "weixin", "--qr"])
            .env("WEIXIN_BASE_URL", server.uri())
            .env("WEIXIN_ACCOUNT_ID", "fallback")
            .env("WEIXIN_TOKEN", FIXTURE),
        "",
        true,
    )
    .await;
    assert!(report.contains("weixin qr expired too many times"));
    let account = read_json(&home.join("hermes/weixin/accounts/fallback.json"));
    assert_eq!(account["token"], FIXTURE);
}

#[tokio::test]
async fn verification_distinguishes_unreadable_saved_credentials_from_missing_credentials() {
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path();
    let state = home.join("state.json");
    let original =
        json!({"version": 1, "providers": {"qwen-oauth": {"access_token": FIXTURE}}}).to_string();
    fs::write(&state, &original).unwrap();
    let unreadable = home.join("directory-instead-of-credentials");
    fs::create_dir(&unreadable).unwrap();
    let (report, errors) = invoke(
        cli(home)
            .args(["auth", "verify", "qwen-oauth"])
            .env("HERMES_QWEN_CLI_AUTH_FILE", &unreadable),
        "",
        false,
    )
    .await;
    assert!(report.contains("status=refresh_failed"));
    assert!(report.contains("Could not access the provider's OAuth state or transport"));
    assert!(!report.contains("directory-instead-of-credentials"));
    assert!(errors.contains("OAuth verification failed for provider(s): qwen-oauth"));
    assert_eq!(fs::read_to_string(state).unwrap(), original);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn failed_exchange_transport_preserves_other_providers() {
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path();
    let server = MockServer::start().await;
    let original =
        json!({"version": 1, "providers": {"qwen-oauth": {"access_token": FIXTURE}}}).to_string();
    let state = home.join("state.json");
    fs::write(&state, &original).unwrap();
    let error = run(
        anthropic(home, &server)
            .args(["auth", "login", "anthropic"])
            .env(
                "HERMES_ANTHROPIC_OAUTH_TOKEN_URL",
                "http://127.0.0.1:invalid/exchange",
            ),
        "fixture-code#fixture-state\n",
        false,
    )
    .await;
    assert!(error.contains("Anthropic OAuth token exchange failed"));
    assert_eq!(fs::read_to_string(state).unwrap(), original);
    assert!(!home.join("hermes/auth/tokens.json").exists());
}

#[tokio::test]
async fn legacy_alias_survives_encryption_and_remains_masked_after_reopening() {
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path();
    let store = home.join("hermes/auth/tokens.json");
    fs::create_dir_all(store.parent().unwrap()).unwrap();
    fs::write(
        &store,
        json!({
            "claude": {"provider": "claude", "access_token": FIXTURE, "token_type": "bearer"}
        })
        .to_string(),
    )
    .unwrap();

    for _ in 0..2 {
        let report = run(cli(home).args(["secrets", "get", "anthropic"]), "", true).await;
        assert!(report.contains("resolved via provider alias 'claude'"));
        assert!(report.contains("synt***ests"));
        let sealed = read_json(&store);
        assert!(sealed["ciphertext_b64"].is_string());
        assert!(!sealed.to_string().contains(FIXTURE));
    }
}
