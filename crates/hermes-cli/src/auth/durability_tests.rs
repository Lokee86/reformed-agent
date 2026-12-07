use super::*;
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const AUTH_FILE: &str = "HERMES_AUTH_FILE";

/// Points the auth store at a path for the life of the guard.
struct AuthFile {
    prev: Option<std::ffi::OsString>,
    _lock: tokio::sync::MutexGuard<'static, ()>,
}

impl AuthFile {
    async fn at(path: &Path) -> Self {
        let lock = crate::test_env_lock::lock_async().await;
        let prev = std::env::var_os(AUTH_FILE);
        std::env::set_var(AUTH_FILE, path);
        Self { prev, _lock: lock }
    }
}

impl Drop for AuthFile {
    fn drop(&mut self) {
        let prev = self.prev.take();
        prev.map_or_else(
            || std::env::remove_var(AUTH_FILE),
            |v| std::env::set_var(AUTH_FILE, v),
        );
    }
}

fn nous_state(portal_base_url: String) -> NousAuthState {
    NousAuthState {
        portal_base_url,
        inference_base_url: DEFAULT_NOUS_INFERENCE_URL.to_string(),
        client_id: DEFAULT_NOUS_CLIENT_ID.to_string(),
        scope: Some(DEFAULT_NOUS_SCOPE.to_string()),
        token_type: "Bearer".to_string(),
        access_token: "fixture-old-access".to_string(),
        refresh_token: Some("fixture-old-refresh".to_string()),
        obtained_at: hermes_core::time::now_rfc3339(),
        obtained_at_trusted: true,
        expires_at: None,
        expires_in: None,
        agent_key: None,
        agent_key_id: None,
        agent_key_expires_at: None,
        agent_key_expires_in: None,
        agent_key_reused: None,
        agent_key_obtained_at: None,
    }
}

async fn portal_answering(body: Value) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/oauth/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .expect(1)
        .mount(&server)
        .await;
    server
}

fn saved_refresh_token() -> Option<String> {
    read_provider_auth_state("nous")
        .unwrap()
        .and_then(|state| state["refresh_token"].as_str().map(str::to_string))
}

fn client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

#[test]
fn probe_auth_store_write_stages_beside_the_store_and_leaves_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("auth.json");
    std::fs::write(&store, "{}").unwrap();

    probe_auth_store_write(&store).unwrap();

    let left: Vec<_> = std::fs::read_dir(tmp.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(left, vec![store]);
}

#[test]
fn probe_auth_store_write_passes_a_directory_the_save_will_create() {
    let tmp = tempfile::tempdir().unwrap();
    let missing = tmp.path().join("profile");

    probe_auth_store_write(&missing.join("auth.json")).unwrap();

    assert!(!missing.exists());
}

#[test]
fn probe_auth_store_write_refuses_a_location_it_cannot_write() {
    let tmp = tempfile::tempdir().unwrap();
    let blocker = tmp.path().join("not-a-directory");
    std::fs::write(&blocker, "").unwrap();

    let err = probe_auth_store_write(&blocker.join("auth.json")).unwrap_err();

    assert!(
        matches!(&err, AgentError::Io(message) if message.contains("cannot stage a write")),
        "{err:?}"
    );
}

#[tokio::test]
async fn nous_refresh_keeps_its_token_when_the_store_cannot_be_written() {
    let tmp = tempfile::tempdir().unwrap();
    let blocker = tmp.path().join("not-a-directory");
    std::fs::write(&blocker, "").unwrap();
    let _auth = AuthFile::at(&blocker.join("auth.json")).await;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;
    let mut state = nous_state(server.uri());
    let before = serde_json::to_value(&state).unwrap();

    let result = refresh_nous_access_token(&mut state, &client()).await;

    assert!(matches!(result, Err(AgentError::Io(_))), "{result:?}");
    assert!(server.received_requests().await.unwrap().is_empty());
    assert_eq!(serde_json::to_value(&state).unwrap(), before);
}

// Each lifetime arrives after the Portal has spent the old refresh token.
#[tokio::test]
async fn nous_refresh_saves_the_rotated_token_whatever_its_lifetime_field_holds() {
    let tmp = tempfile::tempdir().unwrap();
    let _auth = AuthFile::at(&tmp.path().join("auth.json")).await;
    let unusable = [
        json!(300_000_000_000_i64),
        json!(i64::MAX),
        json!(-5),
        json!("3600"),
        json!(1e300),
        json!(true),
        json!(null),
    ];
    for (case, expires_in) in unusable.into_iter().enumerate() {
        let rotated = format!("fixture-rotated-refresh-{case}");
        let server = portal_answering(json!({
            "access_token": format!("fixture-new-access-{case}"),
            "refresh_token": rotated,
            "expires_in": expires_in,
        }))
        .await;
        let mut state = nous_state(server.uri());

        refresh_nous_access_token(&mut state, &client())
            .await
            .unwrap_or_else(|e| panic!("case {case}: {e}"));

        assert_eq!(state.refresh_token.as_deref(), Some(rotated.as_str()));
        assert_eq!(state.access_token, format!("fixture-new-access-{case}"));
        assert_eq!(
            (state.expires_in, state.expires_at.as_deref()),
            (None, None),
            "case {case}"
        );
        assert_eq!(saved_refresh_token(), Some(rotated));
    }

    let server = portal_answering(json!({
        "access_token": "fixture-new-access",
        "refresh_token": "fixture-rotated-refresh",
        "expires_in": 3600,
    }))
    .await;
    let mut state = nous_state(server.uri());
    refresh_nous_access_token(&mut state, &client())
        .await
        .unwrap();
    assert_eq!(state.expires_in, Some(3600));
    assert!(state.expires_at.is_some());
}

#[tokio::test]
async fn nous_refresh_saves_the_rotated_token_before_a_bad_response_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let _auth = AuthFile::at(&tmp.path().join("auth.json")).await;
    let server = portal_answering(json!({
        "refresh_token": "fixture-rotated-refresh",
        "expires_in": 3600,
    }))
    .await;
    let mut state = nous_state(server.uri());

    let result = refresh_nous_access_token(&mut state, &client()).await;

    assert!(
        matches!(&result, Err(AgentError::AuthFailed(m)) if m.contains("missing access_token")),
        "{result:?}"
    );
    assert_eq!(
        saved_refresh_token().as_deref(),
        Some("fixture-rotated-refresh")
    );
}

// The save writes beside a linked store's target, so the probe must look there too.
#[cfg(unix)]
#[test]
fn probe_auth_store_write_refuses_a_link_whose_target_folder_is_missing() {
    let tmp = tempfile::tempdir().unwrap();
    let blocker = tmp.path().join("not-a-directory");
    std::fs::write(&blocker, "").unwrap();
    let store = tmp.path().join("auth.json");
    std::os::unix::fs::symlink(blocker.join("auth.json"), &store).unwrap();

    let err = probe_auth_store_write(&store).unwrap_err();

    assert!(
        matches!(&err, AgentError::Io(message) if message.contains("cannot stage a write")),
        "{err:?}"
    );
}

#[tokio::test]
async fn nous_refresh_saves_the_rotated_token_before_a_mistyped_field_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let _auth = AuthFile::at(&tmp.path().join("auth.json")).await;
    let server = portal_answering(json!({
        "refresh_token": "fixture-rotated-refresh",
        "access_token": 5,
    }))
    .await;
    let mut state = nous_state(server.uri());

    let result = refresh_nous_access_token(&mut state, &client()).await;

    assert!(
        matches!(&result, Err(AgentError::AuthFailed(m)) if m.contains("invalid Nous refresh response")),
        "{result:?}"
    );
    assert_eq!(
        saved_refresh_token().as_deref(),
        Some("fixture-rotated-refresh")
    );
}

#[tokio::test]
async fn nous_refresh_without_a_rotated_token_keeps_the_old_one_and_saves_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let _auth = AuthFile::at(&tmp.path().join("auth.json")).await;
    let server = portal_answering(json!({ "access_token": "fixture-new-access" })).await;
    let mut state = nous_state(server.uri());

    refresh_nous_access_token(&mut state, &client())
        .await
        .unwrap();

    assert_eq!(state.access_token, "fixture-new-access");
    assert_eq!(state.refresh_token.as_deref(), Some("fixture-old-refresh"));
    assert!(!tmp.path().join("auth.json").exists());
}

// Without the store lock both callers read the same refresh token and both send it.
#[tokio::test]
async fn concurrent_nous_resolves_spend_one_refresh_token_once() {
    let tmp = tempfile::tempdir().unwrap();
    let _auth = AuthFile::at(&tmp.path().join("auth.json")).await;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/oauth/token"))
        .and(wiremock::matchers::body_string_contains(
            "refresh_token=fixture-old-refresh",
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({
                    "access_token": super::tests::nous_test_jwt(
                        900,
                        json!(NOUS_INFERENCE_INVOKE_SCOPE),
                    ),
                    "refresh_token": "fixture-rotated-refresh",
                }))
                .set_delay(Duration::from_millis(300)),
        )
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    save_nous_auth_state(&nous_state(server.uri())).unwrap();

    let resolve = || resolve_nous_runtime_credentials(false, true, 0, 0);
    let (first, second) = tokio::join!(resolve(), resolve());

    first.unwrap();
    second.unwrap();
    assert_eq!(
        saved_refresh_token().as_deref(),
        Some("fixture-rotated-refresh")
    );
}
