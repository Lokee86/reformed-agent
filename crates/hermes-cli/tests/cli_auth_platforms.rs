//! Messaging platform logins, status and logout, and the auth status matrix.

#[path = "support/cli_output.rs"]
mod cli_output;
#[path = "support/isolated_hermes.rs"]
mod isolated;

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

use cli_output::output_within;
use isolated::isolated_hermes;
use serde_json::{json, Value};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn platform_auth(sandbox: &Path, action: &str, platform: &str) -> String {
    let output = output_within(
        isolated_hermes(sandbox).args(["auth", action, platform]),
        15,
        "platform auth",
    )
    .await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "auth {action} {platform}: {stderr}"
    );
    String::from_utf8(output.stdout).expect("platform auth stdout")
}

const WEIXIN_ACCOUNT: &str = "weixin-fixture";
const WEIXIN_TOKEN: &str = "hermes-weixin-cli-fixture";

fn weixin_login(sandbox: &Path, supply_account: bool) -> tokio::process::Command {
    let mut command = isolated_hermes(sandbox);
    command
        .args(["auth", "login", "weixin"])
        .stdin(std::process::Stdio::null());
    if supply_account {
        command
            .env("WEIXIN_ACCOUNT_ID", format!("  {WEIXIN_ACCOUNT}  "))
            .env("WEIXIN_TOKEN", format!("  {WEIXIN_TOKEN}  "));
    }
    command
}

#[tokio::test]
async fn weixin_login_restores_a_saved_account_after_local_logout() {
    let sandbox = tempfile::tempdir().unwrap();
    let account_path = sandbox
        .path()
        .join("hermes/weixin/accounts/weixin-fixture.json");
    let first = output_within(&mut weixin_login(sandbox.path(), true), 15, "Weixin login").await;
    assert!(first.status.success(), "{first:?}");
    assert!(!String::from_utf8_lossy(&first.stdout).contains(WEIXIN_TOKEN));
    let saved = tokio::fs::read(&account_path).await.unwrap();
    let account_state: Value = serde_json::from_slice(&saved).unwrap();
    assert_eq!(account_state["token"], WEIXIN_TOKEN);

    for (action, expected) in [
        (
            "status",
            "cfg_token_present=true saved_token_present=true enabled=true",
        ),
        ("logout", "token cleared and platform disabled"),
        (
            "status",
            "cfg_token_present=false saved_token_present=true enabled=false",
        ),
    ] {
        let stdout = platform_auth(sandbox.path(), action, "weixin").await;
        assert!(stdout.contains(expected), "{stdout}");
        assert!(!stdout.contains(WEIXIN_TOKEN));
    }
    assert_eq!(tokio::fs::read(account_path).await.unwrap(), saved);

    let mut login = weixin_login(sandbox.path(), false);
    let restored = output_within(&mut login, 15, "Weixin saved-account login").await;
    assert!(restored.status.success(), "{restored:?}");
    let config_path = sandbox.path().join("hermes/config.yaml");
    let config = hermes_config::load_user_config_file(&config_path).unwrap();
    let platform = &config.platforms["weixin"];
    assert!(platform.enabled);
    assert_eq!(platform.token.as_deref(), Some(WEIXIN_TOKEN));
    assert_eq!(platform.extra["account_id"], WEIXIN_ACCOUNT);
}

const WEIXIN_QR_TOKEN: &str = "hermes-weixin-qr-fixture";

/// The QR sign-in service: the first code expires, and the renewed one is scanned then confirmed.
async fn mount_weixin_qr(server: &MockServer, display_url: String) {
    let starts = AtomicUsize::new(0);
    Mock::given(method("GET"))
        .and(path("/start"))
        .and(query_param("bot_type", "3"))
        .respond_with(move |_: &wiremock::Request| {
            let reply = match starts.fetch_add(1, Ordering::Relaxed) {
                0 => json!({"qrcode": "expired-fixture"}),
                1 => json!({"qrcode": "renewed-fixture", "qrcode_img_content": display_url}),
                _ => return ResponseTemplate::new(500),
            };
            ResponseTemplate::new(200).set_body_json(reply)
        })
        .expect(2)
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/poll"))
        .and(query_param("qrcode", "expired-fixture"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "expired"})))
        .expect(1)
        .mount(server)
        .await;
    let polls = AtomicUsize::new(0);
    Mock::given(method("GET"))
        .and(path("/poll"))
        .and(query_param("qrcode", "renewed-fixture"))
        .respond_with(move |_: &wiremock::Request| {
            let reply = match polls.fetch_add(1, Ordering::Relaxed) {
                0 => json!({"status": "scaned"}),
                1 => json!({
                    "status": "confirmed",
                    "ilink_bot_id": "qr-account-fixture",
                    "bot_token": WEIXIN_QR_TOKEN,
                    "ilink_user_id": "qr-user-fixture"
                }),
                _ => return ResponseTemplate::new(500),
            };
            ResponseTemplate::new(200).set_body_json(reply)
        })
        .expect(2)
        .mount(server)
        .await;
}

/// The confirmed account is enabled in the configuration and saved with its user and service.
async fn assert_weixin_qr_saved(sandbox: &Path, config_path: &Path, base_url: &str) {
    let config = hermes_config::load_user_config_file(config_path).unwrap();
    let platform = &config.platforms["weixin"];
    assert!(platform.enabled);
    assert_eq!(platform.extra["account_id"], "qr-account-fixture");
    assert_eq!(platform.token.as_deref(), Some(WEIXIN_QR_TOKEN));
    let saved = sandbox.join("hermes/weixin/accounts/qr-account-fixture.json");
    let saved: Value = serde_json::from_slice(&tokio::fs::read(saved).await.unwrap()).unwrap();
    assert_eq!(saved["token"], WEIXIN_QR_TOKEN);
    assert_eq!(saved["user_id"], "qr-user-fixture");
    assert_eq!(saved["base_url"], base_url);
}

async fn assert_weixin_qr_requests(server: &MockServer) {
    server.verify().await;
    let requests = server.received_requests().await.unwrap();
    let path_and_query: Vec<_> = requests
        .iter()
        .map(|request| (request.url.path(), request.url.query().unwrap_or_default()))
        .collect();
    assert_eq!(
        path_and_query,
        [
            ("/start", "bot_type=3"),
            ("/poll", "qrcode=expired-fixture"),
            ("/start", "bot_type=3"),
            ("/poll", "qrcode=renewed-fixture"),
            ("/poll", "qrcode=renewed-fixture"),
        ]
    );
}

#[tokio::test]
async fn weixin_qr_login_refreshes_an_expired_code_and_saves_the_confirmed_account() {
    let sandbox = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let base_url = server.uri();
    let config_path = sandbox.path().join("hermes/config.yaml");
    tokio::fs::create_dir(config_path.parent().unwrap())
        .await
        .unwrap();
    let config = format!(
        "platforms:\n  weixin:\n    enabled: false\n    base_url: {base_url}\n    qr_start_endpoint: /start\n    qr_poll_endpoint: /poll\n"
    );
    tokio::fs::write(&config_path, config).await.unwrap();
    mount_weixin_qr(&server, format!("{base_url}/fixture-display")).await;

    let output = output_within(
        isolated_hermes(sandbox.path())
            .env("WEIXIN_BASE_URL", &base_url)
            .args(["auth", "login", "weixin", "--qr"])
            .stdin(std::process::Stdio::null()),
        15,
        "fixture QR login",
    )
    .await;
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("account_id/token saved and platform enabled"));
    assert!(!stdout.contains(WEIXIN_QR_TOKEN));
    assert!(!String::from_utf8_lossy(&output.stderr).contains(WEIXIN_QR_TOKEN));
    assert_weixin_qr_saved(sandbox.path(), &config_path, &base_url).await;
    assert_weixin_qr_requests(&server).await;
}

#[tokio::test]
async fn qqbot_manual_login_uses_local_credentials_and_preserves_markdown_settings() {
    let sandbox = tempfile::tempdir().unwrap();
    let config_path = sandbox.path().join("hermes/config.yaml");
    tokio::fs::create_dir(config_path.parent().unwrap())
        .await
        .unwrap();
    tokio::fs::write(
        &config_path,
        "platforms:\n  qqbot:\n    enabled: false\n    markdown_support: false\n",
    )
    .await
    .unwrap();
    let app_id = "qqbot-app-fixture";
    let fixture_secret = "hermes-qqbot-cli-fixture";
    let output = output_within(
        isolated_hermes(sandbox.path())
            .args(["auth", "login", "qqbot"])
            .env("QQ_APP_ID", format!("  {app_id}  "))
            .env("QQ_CLIENT_SECRET", format!("  {fixture_secret}  "))
            .stdin(std::process::Stdio::null()),
        15,
        "QQBot login",
    )
    .await;
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("QQBot: app_id/client_secret saved and platform enabled"));
    assert!(!stdout.contains(fixture_secret));
    let config = hermes_config::load_user_config_file(&config_path).unwrap();
    let platform = &config.platforms["qqbot"];
    assert!(platform.enabled);
    assert_eq!(platform.extra["app_id"], app_id);
    assert_eq!(platform.extra["client_secret"], fixture_secret);
    assert_eq!(platform.extra["markdown_support"], false);
}

fn assert_matrix_rows(stdout: &str) {
    for (provider, fields) in [
        ("openai", "present=true source=env"),
        ("telegram", "present=true source=env enabled=false"),
        ("slack", "present=true source=config enabled=true"),
        ("discord", "present=false source=none enabled=false"),
    ] {
        let row = stdout
            .lines()
            .filter_map(|line| line.trim_start().strip_prefix("- "))
            .find(|line| line.split_whitespace().next() == Some(provider))
            .unwrap_or_else(|| panic!("matrix is missing {provider}"));
        assert!(row.contains(fields), "unexpected {provider} matrix row");
    }
}

#[tokio::test]
async fn auth_matrix_reports_presence_and_source_without_exposing_values() {
    let sandbox = tempfile::tempdir().expect("temporary CLI home");
    let home = sandbox.path().join("hermes");
    tokio::fs::create_dir(&home)
        .await
        .expect("fixture CLI home");
    let fixture = "plain-local-matrix-fixture";
    let config = format!(
        "platforms:\n  slack:\n    enabled: true\n    token: {fixture}\n  telegram:\n    enabled: false\n"
    );
    tokio::fs::write(home.join("config.yaml"), config)
        .await
        .expect("write fixture configuration");
    let output = output_within(
        isolated_hermes(sandbox.path())
            .env("OPENAI_API_KEY", fixture)
            .env("TELEGRAM_BOT_TOKEN", fixture)
            .env("HTTP_PROXY", "http://127.0.0.1:1")
            .env("HTTPS_PROXY", "http://127.0.0.1:1")
            .args(["auth", "status", "all"]),
        15,
        "auth matrix",
    )
    .await;
    let status = output.status;
    assert!(status.success(), "auth matrix exited with {status}");
    let stdout = String::from_utf8(output.stdout).expect("auth matrix output");
    assert!(stdout.contains("Auth status matrix:"));
    assert!(
        !stdout.contains(fixture),
        "matrix displayed the fixture value"
    );
    let diagnostics = String::from_utf8_lossy(&output.stderr);
    let shown = diagnostics.contains(fixture);
    assert!(!shown, "matrix diagnostics displayed the fixture value");
    assert_matrix_rows(&stdout);
}

const PLATFORMS: [(&str, &str); 3] = [
    ("telegram", "token_present"),
    ("weixin", "cfg_token_present"),
    ("discord", "credential_present"),
];

/// `auth status` reports both the credential and the platform as `on` (`true` or `false`).
async fn assert_platform_state(sandbox: &Path, platform: &str, presence: &str, on: bool) {
    let stdout = platform_auth(sandbox, "status", platform).await;
    let present = stdout.contains(&format!("{presence}={on}"));
    assert!(present, "{stdout}");
    assert!(stdout.contains(&format!("enabled={on}")), "{stdout}");
}

fn platform_yaml(fixture: &str) -> String {
    use std::fmt::Write as _;

    let mut yaml = String::from("platforms:\n");
    for (platform, _) in PLATFORMS {
        writeln!(
            yaml,
            "  {platform}:\n    enabled: true\n    token: {fixture}"
        )
        .expect("fixture configuration");
    }
    yaml
}

#[tokio::test]
async fn platform_auth_status_and_logout_update_the_isolated_profile() {
    let sandbox = tempfile::tempdir().expect("temporary CLI home");
    let home = sandbox.path().join("hermes");
    tokio::fs::create_dir(&home)
        .await
        .expect("fixture CLI home");
    let config = home.join("config.yaml");
    for (platform, presence) in PLATFORMS {
        assert_platform_state(sandbox.path(), platform, presence, false).await;
    }

    let fixture = "plain-local-test-value";
    tokio::fs::write(&config, platform_yaml(fixture))
        .await
        .expect("write fixture configuration");
    for (platform, presence) in PLATFORMS {
        let stdout = platform_auth(sandbox.path(), "status", platform).await;
        assert!(stdout.contains(&format!("{presence}=true")), "{stdout}");
        assert!(stdout.contains("enabled=true"), "{stdout}");
        assert!(
            !stdout.contains(fixture),
            "status displayed the fixture value"
        );

        let stdout = platform_auth(sandbox.path(), "logout", platform).await;
        assert!(stdout.contains("cleared"), "{stdout}");
        assert!(
            !stdout.contains(fixture),
            "logout displayed the fixture value"
        );

        assert_platform_state(sandbox.path(), platform, presence, false).await;
    }
    let config = hermes_config::load_user_config_file(&config).expect("saved configuration");
    for (platform, _) in PLATFORMS {
        let row = &config.platforms[platform];
        assert!(!row.enabled, "{platform}");
        assert!(row.token.is_none(), "{platform}");
    }
}
