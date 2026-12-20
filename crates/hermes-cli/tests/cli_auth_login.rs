//! Logins and pooled credentials that import a session from the selected home or a local file.

#[path = "support/cli_output.rs"]
mod cli_output;
#[path = "support/isolated_hermes.rs"]
mod isolated;

use std::path::{Path, PathBuf};

use cli_output::{output_within, utf8_output};
use isolated::isolated_hermes;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

/// With no saved session, an OpenAI Codex login asks the sign-in service for a device code;
/// when that service cannot be reached, the command fails and saves no credential.
#[tokio::test]
async fn codex_login_fails_without_saving_when_the_sign_in_service_is_unreachable() {
    let sandbox = tempfile::tempdir().expect("temporary CLI home");
    tokio::fs::create_dir(sandbox.path().join("hermes"))
        .await
        .expect("create fixture home");
    let output = output_within(
        isolated_hermes(sandbox.path())
            .env("HTTPS_PROXY", "http://127.0.0.1:1")
            .args(["auth", "login", "openai-codex"]),
        30,
        "Codex login",
    )
    .await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    let refused = stderr.contains("failed to request codex device code");
    assert!(refused, "{stderr}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let added = stdout.contains("Added OpenAI Codex OAuth credential");
    assert!(!added, "{stdout}");
    assert!(!stdout.contains("Saved OAuth state"), "{stdout}");
}

/// A Codex session whose fabricated ID token claims expiry in 2100.
fn codex_session() -> String {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine as _;

    let claims = URL_SAFE_NO_PAD.encode(br#"{"exp":4102444800}"#);
    serde_json::json!({"auth_mode": "chatgpt", "tokens": {
        "access_token": "fixture-access",
        "refresh_token": "fixture-refresh",
        "id_token": format!("header.{claims}.sig"),
    }})
    .to_string()
}

/// Writes `session` to `<sandbox>/<folder>/<file>` beside an empty CLI home; returns its path.
async fn write_session(sandbox: &Path, folder: &str, file: &str, session: &str) -> PathBuf {
    tokio::fs::create_dir(sandbox.join("hermes"))
        .await
        .expect("create fixture home");
    let folder = sandbox.join(folder);
    tokio::fs::create_dir(&folder)
        .await
        .expect("create fixture account folder");
    let path = folder.join(file);
    tokio::fs::write(&path, session)
        .await
        .expect("write fixture session");
    path
}

/// Account file discovery follows HOME and USERPROFILE, so a login imports the session
/// from the selected profile on every platform, never from the Windows profile folder.
#[tokio::test]
async fn login_imports_the_session_from_the_selected_home() {
    let codex = (
        "openai-codex",
        [".codex", "auth.json"],
        codex_session(),
        "OpenAI Codex",
    );
    let mut cases = vec![codex];
    // macOS reads the Claude Code keychain entry before the file.
    if !cfg!(target_os = "macos") {
        cases.push((
            "anthropic",
            [".claude", ".credentials.json"],
            r#"{"claudeAiOauth":{"accessToken":"fixture-access","refreshToken":"fixture-refresh","expiresAt":4102444800000}}"#.to_owned(),
            "Anthropic",
        ));
    }
    for (provider, [folder, file], session, label) in cases {
        let sandbox = tempfile::tempdir().expect("temporary CLI home");
        let path = write_session(sandbox.path(), folder, file, &session).await;
        let output = output_within(
            isolated_hermes(sandbox.path())
                .env("HTTPS_PROXY", "http://127.0.0.1:1")
                .args(["auth", "login", provider]),
            30,
            "login",
        )
        .await;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{provider}: {stdout}{stderr}");
        let detected = format!(
            "Detected existing {label} OAuth session at {}.",
            path.display()
        );
        assert!(stdout.contains(&detected), "{provider}: {stdout}");
    }
}

#[cfg(target_os = "linux")]
const POOL_ACCESS: &str = "fixture-local-oauth-access";
#[cfg(target_os = "linux")]
const POOL_REFRESH: &str = "fixture-local-oauth-refresh";
#[cfg(target_os = "linux")]
const POOL_STEPS: [(&[&str], &str); 4] = [
    (
        &[
            "auth",
            "add",
            "anthropic",
            "--type",
            "oauth",
            "--label",
            "fixture-entry",
        ],
        "Added Anthropic OAuth credential (label='fixture-entry'",
    ),
    (&["auth", "list", "anthropic"], "anthropic (1 credentials):"),
    (
        &["auth", "remove", "anthropic", "fixture-entry"],
        "Removed pooled credential for provider 'anthropic' (label='fixture-entry'",
    ),
    (
        &["auth", "list", "anthropic"],
        "No pooled credentials configured.",
    ),
];

#[cfg(target_os = "linux")]
async fn assert_pool_state(state_path: &Path, action: &str) {
    let saved: serde_json::Value =
        serde_json::from_slice(&tokio::fs::read(state_path).await.unwrap()).unwrap();
    if action == "add" {
        assert_eq!(saved["providers"]["anthropic"]["access_token"], POOL_ACCESS);
        assert_eq!(
            saved["providers"]["anthropic"]["refresh_token"],
            POOL_REFRESH
        );
    } else if action == "remove" {
        assert!(saved["providers"].get("anthropic").is_none());
        assert!(saved.get("active_provider").is_none());
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn auth_pool_imports_local_oauth_state_and_clears_it_when_removed() {
    let sandbox = tempfile::tempdir().unwrap();
    let source = sandbox.path().join("import-fixture.json");
    let state_path = sandbox.path().join("fixture-state.json");
    let source_state = serde_json::json!({
        "claudeAiOauth": {
            "accessToken": POOL_ACCESS,
            "refreshToken": POOL_REFRESH,
            "expiresAt": jiff::Timestamp::now().as_millisecond() + 3_600_000
        }
    })
    .to_string();
    tokio::fs::write(&source, &source_state).await.unwrap();

    for (args, expected) in POOL_STEPS {
        let output = output_within(
            isolated_hermes(sandbox.path())
                .env("HERMES_ANTHROPIC_OAUTH_FILE", &source)
                .env("HERMES_AUTH_FILE", &state_path)
                // Reject browser setup before it can launch if discovery regresses.
                .env(
                    "HERMES_ANTHROPIC_OAUTH_AUTHORIZE_URL",
                    "invalid-fixture-url",
                )
                .env("HERMES_ANTHROPIC_OAUTH_TOKEN_URL", "http://127.0.0.1:1")
                .args(args),
            15,
            "offline OAuth command",
        )
        .await;
        assert!(output.status.success(), "{args:?}: {output:?}");
        let (_, stdout, stderr) = utf8_output(output);
        assert!(stdout.contains(expected), "{args:?}: {stdout}");
        assert!(!stdout.contains(POOL_ACCESS) && !stdout.contains(POOL_REFRESH));
        assert!(!stderr.contains(POOL_ACCESS) && !stderr.contains(POOL_REFRESH));
        assert_pool_state(&state_path, args[1]).await;
    }
    let unchanged = tokio::fs::read_to_string(source).await.unwrap();
    assert_eq!(unchanged, source_state);
}

const QWEN_ACCESS: &str = "synthetic-qwen-access";
const QWEN_REFRESH: &str = "synthetic-qwen-refresh";
const QWEN_STEPS: [(&[&str], &str); 5] = [
    (
        &["auth", "login", "qwen-oauth"],
        "stored as provider 'qwen-oauth'",
    ),
    (
        &[
            "auth",
            "add",
            "qwen-oauth",
            "--type",
            "oauth",
            "--label",
            "field-notes",
        ],
        "Added Qwen OAuth credential (label='field-notes'",
    ),
    (
        &["auth", "list", "qwen-oauth"],
        "qwen-oauth (1 credentials):",
    ),
    (
        &["auth", "verify", "qwen-oauth"],
        "source=qwen-cli, credential_present=true, oauth_state_present=true",
    ),
    (&["secrets", "list"], "qwen-oauth"),
];

/// A loopback Qwen endpoint that fails the test if the CLI posts to it.
async fn silent_qwen_endpoint() -> MockServer {
    let endpoint = MockServer::start().await;
    assert!(endpoint.address().ip().is_loopback());
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&endpoint)
        .await;
    endpoint
}

/// Runs one Qwen command against the fixture state; returns its stdout and stderr.
async fn run_qwen(
    sandbox: &Path,
    files: [&Path; 2],
    endpoint: &MockServer,
    args: &[&str],
) -> (String, String) {
    let [source, state_path] = files;
    let output = output_within(
        isolated_hermes(sandbox)
            .env("HERMES_QWEN_CLI_AUTH_FILE", source)
            .env("HERMES_AUTH_FILE", state_path)
            .env(
                "HERMES_QWEN_OAUTH_TOKEN_URL",
                format!("{}/token", endpoint.uri()),
            )
            .env("HERMES_QWEN_BASE_URL", endpoint.uri())
            .stdin(std::process::Stdio::null())
            .args(args),
        20,
        "offline Qwen CLI",
    )
    .await;
    let (success, stdout, stderr) = utf8_output(output);
    assert!(success, "{args:?}: {stdout}\n{stderr}");
    (stdout, stderr)
}

#[tokio::test]
async fn qwen_login_and_pool_import_use_the_isolated_cli_state() {
    let sandbox = tempfile::tempdir().unwrap();
    let source = sandbox.path().join("qwen-fixture.json");
    let state_path = sandbox.path().join("hermes-auth-fixture.json");
    let expires = jiff::Timestamp::now().as_millisecond() + 3_600_000;
    let source_contents = serde_json::json!({
        "access_token": QWEN_ACCESS,
        "refresh_token": QWEN_REFRESH,
        "expiry_date": expires,
    })
    .to_string();
    tokio::fs::write(&source, &source_contents).await.unwrap();
    let endpoint = silent_qwen_endpoint().await;

    for (args, expected) in QWEN_STEPS {
        let files = [source.as_path(), state_path.as_path()];
        let (stdout, stderr) = run_qwen(sandbox.path(), files, &endpoint, args).await;
        assert!(stdout.contains(expected), "{args:?}: {stdout}");
        assert!(!stdout.contains(QWEN_ACCESS) && !stdout.contains(QWEN_REFRESH));
        assert!(!stderr.contains(QWEN_ACCESS) && !stderr.contains(QWEN_REFRESH));

        let saved: serde_json::Value =
            serde_json::from_slice(&tokio::fs::read(&state_path).await.unwrap()).unwrap();
        let state = &saved["providers"]["qwen-oauth"];
        assert_eq!(state["access_token"], QWEN_ACCESS);
        assert_eq!(state["refresh_token"], QWEN_REFRESH);
        assert_eq!(state["expiry_date"], expires);
    }
    let unchanged = tokio::fs::read_to_string(&source).await.unwrap();
    assert_eq!(unchanged, source_contents);

    let vault = sandbox
        .path()
        .join("hermes")
        .join("auth")
        .join("tokens.json");
    let stored = tokio::fs::read_to_string(vault).await.unwrap();
    assert!(!stored.is_empty());
    assert!(!stored.contains(QWEN_ACCESS) && !stored.contains(QWEN_REFRESH));
}
