//! One-shot prompts that recover from a rejected OAuth token. OAuth discovery uses the Unix home
//! directory, which the fixture sets via HOME.
#![cfg(unix)]

#[path = "support/cli_output.rs"]
mod cli_output;
#[path = "support/isolated_hermes.rs"]
mod isolated;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use cli_output::{output_within, utf8_output};
use isolated::isolated_hermes;
use serde_json::json;
use wiremock::matchers::{body_partial_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const PROMPT: &str = "Read the fixture";
const REPLY: &str = "Reply after the verified retry.";
const FIXTURE_KEY: &str = "fixture-oneshot-key";

fn rejection() -> ResponseTemplate {
    ResponseTemplate::new(401).set_body_json(json!({
        "error": {"message": "fixture OAuth token rejected", "type": "authentication_error"}
    }))
}

/// A provider that rejects the first chat request, and the retry too unless `retry_succeeds`.
async fn retrying_provider(retry_succeeds: bool) -> MockServer {
    let provider = MockServer::start().await;
    let attempts = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header("authorization", format!("Bearer {FIXTURE_KEY}")))
        .and(body_partial_json(json!({"model": "gpt-4o-mini"})))
        .respond_with(move |_: &wiremock::Request| {
            let attempt = attempts.fetch_add(1, Ordering::Relaxed);
            if attempt == 0 || !retry_succeeds {
                return rejection();
            }
            ResponseTemplate::new(200).set_body_json(json!({
                "id": "fixture-retry",
                "object": "chat.completion",
                "created": 0,
                "model": "gpt-4o-mini",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": REPLY},
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
            }))
        })
        .expect(2)
        .mount(&provider)
        .await;
    provider
}

/// Writes a CLI home whose `openai` provider points at `endpoint`, and returns the home.
async fn write_openai_home(sandbox: &Path, endpoint: &str) -> PathBuf {
    let home = sandbox.join("hermes");
    tokio::fs::create_dir(&home)
        .await
        .expect("create fixture home");
    let config = format!(
        "model: openai:gpt-4o-mini\nllm_providers:\n  openai:\n    base_url: {endpoint}\n    api_mode: chat_completions\n    discover_models: false\n    models:\n      gpt-4o-mini: {{}}\n"
    );
    tokio::fs::write(home.join("config.yaml"), config)
        .await
        .expect("write fixture provider");
    home
}

async fn run_oneshot(sandbox: &Path, endpoint: &str) -> (bool, String, String) {
    let output = output_within(
        isolated_hermes(sandbox)
            .env("OPENAI_BASE_URL", endpoint)
            .env("OPENAI_API_KEY", FIXTURE_KEY)
            .env("HTTP_PROXY", "http://127.0.0.1:1")
            .env("HTTPS_PROXY", "http://127.0.0.1:1")
            .env("NO_PROXY", "127.0.0.1")
            .env("HERMES_QUERY_DISABLE_TOOLS", "1")
            .args(["--provider", "openai", "--oneshot", PROMPT]),
        30,
        "one-shot retry",
    )
    .await;
    utf8_output(output)
}

fn assert_oneshot_outcome(retry_succeeds: bool, vault: Option<&Path>, stdout: &str, stderr: &str) {
    if let Some(vault) = vault {
        let reported = stderr.contains("automatic `auth verify openai` failed")
            && stderr.contains("automatic credential hydration after `auth verify openai` failed");
        assert!(reported, "{stderr}");
        assert!(!stdout.contains("Auth verify:"), "{stdout}");
        assert!(vault.is_dir());
    } else {
        let unverified = stdout.contains("Auth verify: provider='openai', status=unverified");
        assert!(unverified, "{stdout}\n{stderr}");
    }
    assert_eq!(stderr.matches("and retrying once").count(), 1, "{stderr}");
    assert!(!stdout.contains(FIXTURE_KEY) && !stderr.contains(FIXTURE_KEY));
    assert!(!stderr.contains("launching `reformed auth login"));
    if retry_succeeds {
        assert!(stdout.lines().any(|line| line == REPLY), "{stdout}");
    } else {
        let interactive = stderr.contains("not attached to an interactive terminal");
        assert!(interactive, "{stderr}");
        assert!(stderr.contains("fixture OAuth token rejected"), "{stderr}");
    }
}

/// Both chat requests carried the prompt.
async fn assert_two_prompted_requests(provider: &MockServer, context: &str) {
    let attempts: Vec<_> = provider
        .received_requests()
        .await
        .expect("recorded fixture requests")
        .into_iter()
        .filter(|request| request.url.path() == "/v1/chat/completions")
        .collect();
    assert_eq!(attempts.len(), 2, "{context}");
    for request in attempts {
        let body: serde_json::Value = serde_json::from_slice(&request.body).expect("chat body");
        assert!(body["messages"]
            .as_array()
            .expect("chat messages")
            .iter()
            .any(|message| message["role"] == "user" && message["content"] == PROMPT));
    }
}

#[tokio::test]
async fn oneshot_retries_oauth_rejection_once_without_opening_login() {
    for (retry_succeeds, vault_unreadable) in [(true, false), (false, false), (true, true)] {
        let provider = retrying_provider(retry_succeeds).await;
        let sandbox = tempfile::tempdir().expect("temporary CLI home");
        let endpoint = format!("{}/v1", provider.uri());
        let home = write_openai_home(sandbox.path(), &endpoint).await;
        let vault = home.join("auth/tokens.json");
        if vault_unreadable {
            tokio::fs::create_dir_all(&vault)
                .await
                .expect("put a directory at the vault path");
        }
        let (success, stdout, stderr) = run_oneshot(sandbox.path(), &endpoint).await;
        let context = format!("{stdout}\n{stderr}");
        assert_eq!(success, retry_succeeds, "{context}");
        let unreadable_vault = vault_unreadable.then_some(vault.as_path());
        assert_oneshot_outcome(retry_succeeds, unreadable_vault, &stdout, &stderr);
        assert_two_prompted_requests(&provider, &context).await;
    }
}

/// `script` gives the CLI a terminal, so it may prompt for the login.
#[cfg(target_os = "linux")]
fn terminal_oneshot(sandbox: &Path) -> tokio::process::Command {
    let isolated = isolated_hermes(sandbox);
    let mut command = tokio::process::Command::new("/usr/bin/script");
    command.env_clear().current_dir(sandbox).kill_on_drop(true);
    for (key, value) in isolated.as_std().get_envs() {
        if let Some(value) = value {
            command.env(key, value);
        }
    }
    let line = format!(
        "exec '{}' --provider openai --oneshot 'Read the fixture'",
        env!("CARGO_BIN_EXE_reformed")
    );
    command.args(["-qec", &line, "/dev/null"]);
    command
}

/// In a terminal, a one-shot whose retry is still refused launches the login once; when that
/// login cannot reach the sign-in service, it says how to log in by hand and fails.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn oneshot_login_repair_that_fails_asks_for_a_manual_login() {
    let provider = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(rejection())
        .expect(2)
        .mount(&provider)
        .await;
    let sandbox = tempfile::tempdir().expect("temporary CLI home");
    let endpoint = format!("{}/v1", provider.uri());
    write_openai_home(sandbox.path(), &endpoint).await;
    let output = output_within(
        terminal_oneshot(sandbox.path())
            .env("OPENAI_BASE_URL", &endpoint)
            .env("OPENAI_API_KEY", FIXTURE_KEY)
            .env("HTTPS_PROXY", "http://127.0.0.1:1")
            .env("NO_PROXY", "127.0.0.1")
            .env("HERMES_QUERY_DISABLE_TOOLS", "1"),
        60,
        "one-shot login repair",
    )
    .await;
    let terminal = String::from_utf8_lossy(&output.stdout);
    assert!(!output.status.success(), "{terminal}");
    let launched = terminal.contains("launching `reformed auth login openai`");
    assert!(launched, "{terminal}");
    let manual =
        terminal.contains("Action required: run `reformed auth login openai` in a real terminal");
    assert!(manual, "{terminal}");
}
