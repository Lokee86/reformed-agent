use super::*;
use std::io::{Read, Write};
use std::process::{Command, Output, Stdio};

const CHILD_TEST: &str = "HERMES_GEMINI_COVERAGE_CHILD";

fn in_child(test: &str) -> bool {
    std::env::var(CHILD_TEST).is_ok_and(|value| value == test)
}

// Set environment overrides on the child, not on the parallel test runner.
fn child_command(test: &str) -> Command {
    let (_, module) = module_path!().split_once("::").expect("test module path");
    let mut command = Command::new(std::env::current_exe().expect("test executable")); // nosemgrep: rust.lang.security.current-exe.current-exe
    command
        .args(["--exact", &format!("{module}::{test}"), "--nocapture"])
        .env(CHILD_TEST, test);
    command
}

fn assert_child_success(output: &Output) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("running 1 test"),
        "child status: {}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status
    );
}

fn assert_auth_failure<T>(result: Result<T, AgentError>, expected_prefix: &str) -> String {
    let err = result.err().expect("AuthFailed");
    assert!(
        matches!(err, AgentError::AuthFailed(_)),
        "expected AuthFailed, got {err:?}"
    );
    let message = err
        .to_string()
        .strip_prefix("Authentication failed: ")
        .expect("AuthFailed prefix")
        .to_string();
    assert!(
        message.starts_with(expected_prefix),
        "expected {expected_prefix:?}, got {message:?}"
    );
    message
}

#[test]
fn empty_packed_refresh_and_plain_token() {
    assert_eq!(parse_packed_gemini_refresh(None), (None, None, None));
    assert_eq!(
        parse_packed_gemini_refresh(Some(" \t\n ")),
        (None, None, None)
    );
    assert_eq!(
        pack_gemini_refresh(Some(" token "), Some(" "), None).as_deref(),
        Some("token")
    );
}

#[test]
fn default_client_configuration_and_timeout() {
    assert_eq!(
        default_gemini_client_id(),
        format!(
            "{DEFAULT_GEMINI_CLIENT_ID_PROJECT_NUM}-{DEFAULT_GEMINI_CLIENT_ID_HASH}.apps.googleusercontent.com"
        )
    );
    assert_eq!(
        default_gemini_client_secret(),
        format!("GOCSPX-{DEFAULT_GEMINI_CLIENT_SECRET_SUFFIX}")
    );
    assert_eq!(default_http_timeout_seconds(f64::NAN, 20.0), 20.0);
    assert_eq!(default_http_timeout_seconds(f64::INFINITY, 15.0), 15.0);
    assert_eq!(default_http_timeout_seconds(1.0, 20.0), 5.0);
    assert_eq!(default_http_timeout_seconds(150.0, 20.0), 120.0);
    assert_eq!(default_http_timeout_seconds(12.0, 20.0), 12.0);
}

#[test]
fn pkce_and_state_tokens_use_unpadded_base64url() {
    let (verifier, challenge) = build_oauth_pkce_pair();
    assert_eq!(verifier.len(), 43);
    assert_eq!(challenge.len(), 43);
    let verifier_bytes =
        base64::Engine::decode(&BASE64_URL_SAFE_NO_PAD, &verifier).expect("base64url verifier");
    let challenge_bytes =
        base64::Engine::decode(&BASE64_URL_SAFE_NO_PAD, &challenge).expect("base64url challenge");
    let digest = <Sha256 as sha2::Digest>::digest(verifier.as_bytes());
    assert_eq!(challenge_bytes.as_slice(), &digest[..]);
    assert_eq!(verifier_bytes.len(), 32);
    assert_ne!(verifier, build_oauth_pkce_pair().0);

    let state = build_oauth_state_token();
    assert_eq!(state.len(), 22);
    assert_eq!(
        base64::Engine::decode(&BASE64_URL_SAFE_NO_PAD, &state)
            .expect("base64url state")
            .len(),
        16
    );
    assert_ne!(state, build_oauth_state_token());
}

#[test]
fn manual_callback_input_accepts_codes_and_ignores_empty_parameters() {
    for (input, expected) in [
        ("  raw-code  ", Some("raw-code")),
        (" \t\n", None),
        (
            " https://localhost/callback?state=x&code=+++&code=%20a%2Bb%20 ",
            Some("a+b"),
        ),
        ("http://localhost/callback?state=x&code=++", None),
        ("http://[", None),
        ("?error=denied&code=+&code=%20next%20", Some("next")),
        ("?code=++&state=x", None),
    ] {
        assert_eq!(
            parse_code_from_manual_input(input).as_deref(),
            expected,
            "input: {input:?}"
        );
    }
}

#[test]
fn manual_prompt_uses_piped_input_without_opening_browser() {
    const TEST: &str = "manual_prompt_uses_piped_input_without_opening_browser";
    const PROMPT: &str = "Coverage callback prompt: ";
    if in_child(TEST) {
        maybe_open_browser("about:blank", false);
        let line = prompt_line_blocking(PROMPT).expect("read piped input");
        assert_eq!(line, "?state=expected&code=example");
        assert_eq!(
            parse_code_from_manual_input(&line).as_deref(),
            Some("example")
        );
        return;
    }

    let mut child = child_command(TEST)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn prompt test");
    child
        .stdin
        .take()
        .expect("child stdin")
        .write_all(b"  ?state=expected&code=example \r\n")
        .expect("write callback input");
    let output = child.wait_with_output().expect("wait for prompt test");
    assert_child_success(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains(PROMPT));
    assert!(!stdout.contains("Opened browser"));
    assert!(!stdout.contains("Could not open browser"));
}

fn queue_callback(listener: &TcpListener, target: &str) -> std::net::TcpStream {
    let mut client = std::net::TcpStream::connect(listener.local_addr().expect("callback address"))
        .expect("connect to loopback callback listener");
    client
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("bound response read");
    let request = format!("GET {target} HTTP/1.1\r\nHost: localhost\r\n\r\n");
    client.write_all(request.as_bytes()).expect("send callback");
    client
        .shutdown(std::net::Shutdown::Write)
        .expect("finish callback request");
    client
}

fn assert_callback_response(mut client: std::net::TcpStream, status: &str, body: &str) {
    let mut response = String::new();
    client
        .read_to_string(&mut response)
        .expect("read callback response");
    let (headers, actual_body) = response.split_once("\r\n\r\n").expect("HTTP response");
    let mut lines = headers.lines();
    assert_eq!(lines.next(), Some(format!("HTTP/1.1 {status}").as_str()));
    assert!(headers.contains("\r\nContent-Type: text/html; charset=utf-8\r\n"));
    assert!(headers.contains(&format!("\r\nContent-Length: {}\r\n", body.len())));
    assert!(headers.ends_with("\r\nConnection: close"));
    assert_eq!(actual_body, body);
}

#[test]
fn callback_waits_for_a_request_after_the_connection_opens() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    // An abandoned request must not consume the callback.
    let mut abandoned = std::net::TcpStream::connect(addr).unwrap();
    write!(abandoned, "GET {GEMINI_CALLBACK_PATH}?state=fixture&code=partial").unwrap();
    abandoned.shutdown(std::net::Shutdown::Write).unwrap();
    let mut client = std::net::TcpStream::connect(addr).unwrap();
    let worker = std::thread::spawn(move || {
        wait_for_gemini_oauth_callback(&listener, "fixture", 5)
    });
    std::thread::sleep(Duration::from_millis(50));
    client.write_all(b"GET ").unwrap();
    std::thread::sleep(Duration::from_millis(1200));
    write!(client, "{GEMINI_CALLBACK_PATH}?state=fixture").unwrap();
    std::thread::sleep(Duration::from_millis(1200));
    write!(client, "&code=ready HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
    assert_eq!(worker.join().unwrap().unwrap().as_deref(), Some("ready"));
}

#[test]
fn callback_skips_an_idle_connection_before_the_overall_deadline() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let _idle = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let _ready = queue_callback(&listener, &format!("{GEMINI_CALLBACK_PATH}?state=fixture&code=ready"));
    assert_eq!(
        wait_for_gemini_oauth_callback(&listener, "fixture", 5).unwrap().as_deref(),
        Some("ready")
    );
}

#[test]
fn callback_ignores_unusable_requests_until_a_valid_code_arrives() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback callback");
    let invalid = queue_callback(&listener, ":not-a-port");
    let wrong_path = queue_callback(&listener, "/gemini-coverage-not-the-callback");
    let no_code = queue_callback(
        &listener,
        &format!("{GEMINI_CALLBACK_PATH}?state=expected&code=+++"),
    );
    let valid = queue_callback(
        &listener,
        &format!(
            "{GEMINI_CALLBACK_PATH}?ignored=x&code=+&code=%20test%2Bcode%20&state=%20expected%20&error=+"
        ),
    );
    assert_eq!(
        wait_for_gemini_oauth_callback(&listener, "expected", 1)
            .expect("valid callback")
            .as_deref(),
        Some("test+code")
    );
    assert_callback_response(
        invalid,
        "400 Bad Request",
        "<html><body><h1>Invalid callback</h1></body></html>",
    );
    assert_callback_response(
        wrong_path,
        "404 Not Found",
        "<html><body><h1>Not found</h1></body></html>",
    );
    assert_callback_response(
        no_code,
        "400 Bad Request",
        "<html><body><h1>Missing authorization code</h1></body></html>",
    );
    assert_callback_response(
        valid,
        "200 OK",
        "<html><body><h1>Signed in to Google</h1><p>You can close this tab and return to Hermes.</p></body></html>",
    );
}

#[test]
fn callback_rejects_provider_errors_and_incorrect_state() {
    for (query, error, body) in [
        (
            "code=unused&state=wrong&error=%20consent%20d%C3%A9clined%20",
            "Google OAuth authorization failed: consent déclined",
            "<html><body><h1>Google sign-in failed</h1><p>consent déclined</p></body></html>",
        ),
        (
            "code=unused&state=wrong",
            "Google OAuth callback state mismatch",
            "<html><body><h1>State mismatch</h1></body></html>",
        ),
    ] {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback callback");
        let client = queue_callback(&listener, &format!("{GEMINI_CALLBACK_PATH}?{query}"));
        assert_eq!(
            assert_auth_failure(
                wait_for_gemini_oauth_callback(&listener, "expected", 1),
                error
            ),
            error
        );
        assert_callback_response(client, "400 Bad Request", body);
    }
}

#[test]
fn callback_timeout_returns_no_code() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback callback");
    assert_eq!(
        wait_for_gemini_oauth_callback(&listener, "expected", 0).expect("callback timeout"),
        None
    );
}

#[test]
fn maybe_open_browser_short_circuits_when_hermes_no_browser_set() {
    crate::with_no_browser_env(Some("1"), || {
        maybe_open_browser("https://example.test", true);
    });
}

#[tokio::test]
async fn oauth_helpers_and_gemini_fallbacks_cover_remaining_branches() {
    // 1. check_device_auth_deadline returns Err when already expired.
    assert!(check_device_auth_deadline(Instant::now() - Duration::from_secs(1)).is_err());

    // 2. finalize_openai_device_state sets auth_mode, source, and default base_url.
    let state = CodexAuthState {
        tokens: CodexTokens {
            access_token: "a".to_string(),
            refresh_token: None,
            expires_in: None,
        },
        base_url: String::new(),
        last_refresh: String::new(),
        auth_mode: None,
        source: None,
    };
    let finalized = finalize_openai_device_state(state);
    assert_eq!(finalized.auth_mode.as_deref(), Some("chatgpt"));
    assert_eq!(finalized.source.as_deref(), Some("device_code"));

    // 3. resolve_gemini_oauth_code handles manual fallback (valid & empty).
    assert_eq!(
        resolve_gemini_oauth_code(None, |_| Ok("https://localhost/?code=abc123".to_string()))
            .unwrap(),
        "abc123"
    );
    assert!(resolve_gemini_oauth_code(None, |_| Ok("   ".to_string())).is_err());

    // 4. read_oauth_response_text maps truncated HTTP body read error to AuthFailed.
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = std::thread::spawn(move || {
        use std::io::{Read, Write};
        if let Ok((mut s, _)) = listener.accept() {
            let mut buf = [0u8; 512];
            let _ = s.read(&mut buf);
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nhi");
        }
    });
    let resp = reqwest::Client::new()
        .get(format!("http://{addr}/"))
        .send()
        .await
        .unwrap();
    assert!(read_oauth_response_text(resp, "test").await.is_err());
    let _ = srv.join();

    // 5. fetch_gemini_user_email_from covers non-2xx and 200 JSON email extraction.
    let mock = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/fail"))
        .respond_with(wiremock::ResponseTemplate::new(500))
        .mount(&mock)
        .await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/ok"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"email": "  user@example.com  "})),
        )
        .mount(&mock)
        .await;
    assert_eq!(
        fetch_gemini_user_email_from(&format!("{}/fail", mock.uri()), "tok", 5.0).await,
        None
    );
    assert_eq!(
        fetch_gemini_user_email_from(&format!("{}/ok", mock.uri()), "tok", 5.0)
            .await
            .as_deref(),
        Some("user@example.com")
    );
}

#[test]
fn gemini_env_whitespace_and_browser_open_success() {
    const CHILD: &str = "HERMES_TEST_GEMINI_BROWSER_CHILD";
    if std::env::var_os(CHILD).is_some() {
        // Whitespace GOOGLE_CLOUD_PROJECT falls through to None (gemini.rs:603).
        assert_eq!(resolve_gemini_project_id_from_env(), None);
        // With stub xdg-open on PATH on unix, maybe_open_browser hits Ok(_) (gemini.rs:220).
        maybe_open_browser("https://example.test", true);
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let stub = dir.path().join("xdg-open");
        std::fs::write(&stub, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let (_, module) = module_path!().split_once("::").unwrap();
    let test = format!("{module}::gemini_env_whitespace_and_browser_open_success");
    let out = std::process::Command::new(std::env::current_exe().unwrap()) // nosemgrep: rust.lang.security.current-exe.current-exe
        .args(["--exact", &test])
        .env(CHILD, "1")
        .env("PATH", dir.path())
        .env("GOOGLE_CLOUD_PROJECT", "   ")
        .env_remove("GOOGLE_CLOUD_PROJECT_ID")
        .env_remove("HERMES_NO_BROWSER")
        .env_remove("NO_BROWSER")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && stdout.contains("1 passed; 0 failed"),
        "isolated test {test} failed ({}):\n{stdout}\n{stderr}",
        out.status
    );
}

include!("gemini_part2_coverage_gen.rs");
include!("gemini_part3_coverage_gen.rs");

#[test]
fn handle_google_oauth_accept_error_distinguishes_would_block_from_io_failure() {
    let would_block = std::io::Error::from(std::io::ErrorKind::WouldBlock);
    assert!(handle_google_oauth_accept_error(would_block).is_ok());

    let fatal = std::io::Error::other("simulated socket failure");
    let err = handle_google_oauth_accept_error(fatal).unwrap_err();
    assert!(
        matches!(&err, AgentError::Io(msg) if msg.contains("listen for Google OAuth callback failed: simulated socket failure")),
        "{err:?}"
    );
}

#[tokio::test]
async fn refresh_gemini_cli_state_fetches_email_when_state_email_is_missing() {
    let _lock = crate::test_env_lock::lock_async().await;
    let _env = crate::test_env_lock::EnvGuard::capture(&[
        "NO_PROXY",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "HERMES_GEMINI_OAUTH_TOKEN_URL",
        "HERMES_GEMINI_CLIENT_ID",
        "HERMES_GEMINI_CLIENT_SECRET",
    ]);
    for key in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
        std::env::remove_var(key);
    }
    std::env::set_var("NO_PROXY", "127.0.0.1,localhost");

    let mock = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/token"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "fresh-access-token",
                "refresh_token": "fresh-refresh-token",
                "expires_in": 3600
            })),
        )
        .expect(1)
        .mount(&mock)
        .await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/userinfo"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "email": "hydrated@example.test"
            })),
        )
        .expect(1)
        .mount(&mock)
        .await;

    std::env::set_var(
        "HERMES_GEMINI_OAUTH_TOKEN_URL",
        format!("{}/token", mock.uri()),
    );
    std::env::set_var("HERMES_GEMINI_CLIENT_ID", "fixture-client-id");
    std::env::set_var("HERMES_GEMINI_CLIENT_SECRET", "fixture-client-secret");

    let state = GeminiOAuthFileState {
        refresh: Some("old-refresh|proj-1|managed-1".to_string()),
        access: Some("old-access".to_string()),
        expires: Some(0),
        email: None,
        project_id: Some("proj-1".to_string()),
        managed_project_id: Some("managed-1".to_string()),
    };
    let refreshed = tokio::time::timeout(
        Duration::from_secs(10),
        refresh_gemini_cli_state_with_userinfo(&state, 5.0, &format!("{}/userinfo", mock.uri())),
    )
    .await
    .expect("refresh timed out")
    .expect("refresh should succeed");
    assert_eq!(refreshed.access.as_deref(), Some("fresh-access-token"));
    assert_eq!(refreshed.email.as_deref(), Some("hydrated@example.test"));
    assert_eq!(mock.received_requests().await.unwrap().len(), 2);
}
