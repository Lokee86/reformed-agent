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

fn add_provider(path: &Path, name: &str) -> Result<bool, AgentError> {
    update_auth_store(path, |store| {
        store
            .providers
            .insert(name.to_string(), json!({"name": name}));
        true
    })
}

// A save that read the store before another process's save would write over that save.
#[test]
fn a_store_update_waits_for_the_lock_and_keeps_the_holders_save() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("auth.json");
    add_provider(&path, "first").unwrap();
    let held = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(tmp.path().join("auth.json.lock"))
        .unwrap();
    held.lock().unwrap();

    let (done, finished) = std::sync::mpsc::channel();
    let waiting = {
        let path = path.clone();
        std::thread::spawn(move || {
            let saved = add_provider(&path, "second");
            done.send(()).unwrap();
            saved
        })
    };
    assert_eq!(
        finished.recv_timeout(Duration::from_millis(300)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout),
        "the update did not wait for the lock"
    );
    let mut store = load_auth_store(&path).unwrap();
    store.providers.insert("holder".to_string(), json!({}));
    save_auth_store(&path, &store).unwrap();
    drop(held);

    finished.recv_timeout(Duration::from_secs(10)).unwrap();
    assert!(waiting.join().unwrap().unwrap());
    let providers = load_auth_store(&path).unwrap().providers;
    for name in ["first", "holder", "second"] {
        assert!(providers.contains_key(name), "{name} was lost");
    }
}

#[test]
fn a_store_update_refuses_a_store_it_cannot_lock() {
    let tmp = tempfile::tempdir().unwrap();
    let blocker = tmp.path().join("not-a-directory");
    std::fs::write(&blocker, "").unwrap();

    let err = add_provider(&blocker.join("auth.json"), "first").unwrap_err();

    assert!(
        matches!(&err, AgentError::Io(message) if message.contains("cannot lock the auth store")),
        "{err:?}"
    );
}

#[test]
fn an_update_that_changes_nothing_does_not_save() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("auth.json");

    assert!(!update_auth_store(&path, |_| false).unwrap());

    assert!(!path.exists());
}

// Editors such as Notepad can save a byte order mark.
#[test]
fn a_store_saved_with_a_byte_order_mark_loads() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("auth.json");
    std::fs::write(&path, "\u{feff}{\"providers\": {\"nous\": {}}}").unwrap();

    let store = load_auth_store(&path).unwrap();

    assert!(store.providers.contains_key("nous"));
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

#[tokio::test]
async fn clear_provider_auth_state_missing_store_does_not_create_dir_or_lock() {
    let tmp = tempfile::tempdir().unwrap();
    let missing_dir = tmp.path().join("missing-profile");
    {
        let _auth = AuthFile::at(&missing_dir.join("auth.json")).await;
        assert!(!clear_provider_auth_state("nous").unwrap());
    }
    assert!(!missing_dir.exists());

    let blocker = tmp.path().join("not-a-directory");
    std::fs::write(&blocker, "").unwrap();
    let _auth = AuthFile::at(&blocker.join("auth.json")).await;
    assert!(!clear_provider_auth_state("nous").unwrap());
}

#[tokio::test]
async fn clear_provider_auth_state_waits_for_the_lock_and_keeps_the_holders_save() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("auth.json");
    let _auth = AuthFile::at(&path).await;
    save_provider_auth_state("nous", json!({"token": "old"})).unwrap();
    let held = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(tmp.path().join("auth.json.lock"))
        .unwrap();
    held.lock().unwrap();

    let (done, finished) = std::sync::mpsc::channel();
    let waiting = std::thread::spawn(move || {
        let removed = clear_provider_auth_state("nous");
        done.send(()).unwrap();
        removed
    });
    assert_eq!(
        finished.recv_timeout(Duration::from_millis(300)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout),
        "clear_provider_auth_state did not wait for the lock"
    );
    let mut store = load_auth_store(&path).unwrap();
    store
        .providers
        .insert("openai-codex".to_string(), json!({"token": "kept"}));
    save_auth_store(&path, &store).unwrap();
    drop(held);

    finished.recv_timeout(Duration::from_secs(10)).unwrap();
    assert!(waiting.join().unwrap().unwrap());
    let providers = load_auth_store(&path).unwrap().providers;
    assert!(!providers.contains_key("nous"));
    assert!(providers.contains_key("openai-codex"));
}

fn with_file_link(target: &Path, link: &Path, body: impl FnOnce()) {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).expect("make file symlink");
        body();
    }
    #[cfg(windows)]
    {
        let made = std::os::windows::fs::symlink_file(target, link);
        assert!(made.is_ok() || made.as_ref().is_err_and(|e| e.raw_os_error() == Some(1314)));
        let _ = made.is_ok().then(body);
    }
}

#[test]
fn a_linked_store_locks_beside_its_target() {
    let tmp = tempfile::tempdir().unwrap();
    let target_dir = tmp.path().join("target");
    let link_dir = tmp.path().join("link");
    std::fs::create_dir_all(&target_dir).unwrap();
    std::fs::create_dir_all(&link_dir).unwrap();
    let target = target_dir.join("auth.json");
    let link = link_dir.join("auth.json");
    with_file_link(&target, &link, || {
        add_provider(&link, "first").unwrap();
        let target_lock = target_dir.join("auth.json.lock");
        assert!(target_lock.exists());
        assert!(!link_dir.join("auth.json.lock").exists());

        let held = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&target_lock)
            .unwrap();
        held.lock().unwrap();
        let (done, finished) = std::sync::mpsc::channel();
        let waiting = {
            let link = link.clone();
            std::thread::spawn(move || {
                let saved = add_provider(&link, "second");
                done.send(()).unwrap();
                saved
            })
        };
        assert_eq!(
            finished.recv_timeout(Duration::from_millis(300)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout),
            "linked store update did not wait for target lock"
        );
        drop(held);

        finished.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(waiting.join().unwrap().unwrap());
        let providers = load_auth_store(&target).unwrap().providers;
        assert!(providers.contains_key("first"));
        assert!(providers.contains_key("second"));
    });
}

#[test]
fn a_store_update_refuses_a_link_whose_target_folder_is_missing() {
    let tmp = tempfile::tempdir().unwrap();
    let blocker = tmp.path().join("not-a-directory");
    std::fs::write(&blocker, "").unwrap();
    let store = tmp.path().join("auth.json");
    with_file_link(&blocker.join("auth.json"), &store, || {
        let err = add_provider(&store, "first").unwrap_err();
        assert!(
            matches!(&err, AgentError::Io(message) if message.contains("cannot lock the auth store")),
            "{err:?}"
        );
    });
}

struct NotifyThenRespond {
    arrived: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release: Option<std::sync::Mutex<std::sync::mpsc::Receiver<()>>>,
    response: ResponseTemplate,
}

impl wiremock::Respond for NotifyThenRespond {
    fn respond(&self, _request: &wiremock::Request) -> ResponseTemplate {
        if let Some(tx) = self.arrived.lock().unwrap().take() {
            let _ = tx.send(());
        }
        // Blocks only the stub server's own thread. A send or a dropped sender releases it; the
        // timeout only stops a hang.
        if let Some(release) = &self.release {
            let _ = release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(30));
        }
        self.response.clone()
    }
}

async fn delayed_nous_refresh_server(
    delay: Duration,
) -> (MockServer, tokio::sync::oneshot::Receiver<()>) {
    nous_refresh_server(delay, None).await
}

/// The Portal answers the refresh only once the returned sender sends or drops.
async fn held_nous_refresh_server() -> (
    MockServer,
    tokio::sync::oneshot::Receiver<()>,
    std::sync::mpsc::Sender<()>,
) {
    let (release, held) = std::sync::mpsc::channel();
    let (server, arrived) =
        nous_refresh_server(Duration::ZERO, Some(std::sync::Mutex::new(held))).await;
    (server, arrived, release)
}

async fn nous_refresh_server(
    delay: Duration,
    release: Option<std::sync::Mutex<std::sync::mpsc::Receiver<()>>>,
) -> (MockServer, tokio::sync::oneshot::Receiver<()>) {
    let server = MockServer::start().await;
    let (tx, rx) = tokio::sync::oneshot::channel();
    let responder = NotifyThenRespond {
        arrived: std::sync::Mutex::new(Some(tx)),
        release,
        response: ResponseTemplate::new(200)
            .set_body_json(json!({
                "access_token": super::tests::nous_test_jwt(
                    900,
                    json!(NOUS_INFERENCE_INVOKE_SCOPE),
                ),
                "refresh_token": "fixture-rotated-refresh",
            }))
            .set_delay(delay),
    };
    Mock::given(method("POST"))
        .and(path("/api/oauth/token"))
        .respond_with(responder)
        .expect(1)
        .mount(&server)
        .await;
    (server, rx)
}

#[tokio::test]
async fn unrelated_provider_save_does_not_wait_for_a_nous_http_refresh() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("auth.json");
    let _auth = AuthFile::at(&path).await;
    let (server, arrived, release) = held_nous_refresh_server().await;
    save_nous_auth_state(&nous_state(server.uri())).unwrap();

    let refresh = tokio::spawn(resolve_nous_runtime_credentials(false, true, 0, 0));
    tokio::time::timeout(Duration::from_secs(10), arrived)
        .await
        .expect("Nous refresh did not reach the Portal stub")
        .expect("Portal stub dropped the arrival signal");
    // The Portal holds its answer until `release`, so a save that waits on the refresh never
    // finishes; the timeout only turns that deadlock into a failure.
    let save = tokio::task::spawn_blocking(|| {
        save_provider_auth_state("openai-codex", json!({"token": "codex-kept"})).unwrap();
    });
    tokio::time::timeout(Duration::from_secs(10), save)
        .await
        .expect("unrelated save blocked on Nous HTTP refresh")
        .unwrap();
    assert!(!refresh.is_finished(), "the Nous refresh was not held");
    release.send(()).unwrap();

    refresh.await.unwrap().unwrap();
    let providers = load_auth_store(&path).unwrap().providers;
    assert_eq!(
        providers["openai-codex"]["token"].as_str(),
        Some("codex-kept")
    );
    assert_eq!(
        providers["nous"]["refresh_token"].as_str(),
        Some("fixture-rotated-refresh")
    );
    assert!(clear_provider_auth_state("openai-codex").unwrap());
}

#[tokio::test(flavor = "current_thread")]
async fn clear_nous_waits_for_an_in_flight_nous_http_refresh_and_is_not_resurrected() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("auth.json");
    let _auth = AuthFile::at(&path).await;
    let (server, arrived) = delayed_nous_refresh_server(Duration::from_millis(400)).await;
    save_nous_auth_state(&nous_state(server.uri())).unwrap();

    let refresh = tokio::spawn(resolve_nous_runtime_credentials(false, true, 0, 0));
    arrived.await.unwrap();
    let cleared = clear_provider_auth_state_async("nous").await.unwrap();
    refresh.await.unwrap().unwrap();

    assert!(cleared);
    assert!(!load_auth_store(&path)
        .unwrap()
        .providers
        .contains_key("nous"));
}

#[tokio::test(flavor = "current_thread")]
async fn save_nous_waits_for_an_in_flight_nous_http_refresh_and_wins() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("auth.json");
    let _auth = AuthFile::at(&path).await;
    let (server, arrived) = delayed_nous_refresh_server(Duration::from_millis(400)).await;
    save_nous_auth_state(&nous_state(server.uri())).unwrap();

    let refresh = tokio::spawn(resolve_nous_runtime_credentials(false, true, 0, 0));
    arrived.await.unwrap();
    let mut newer = nous_state(server.uri());
    newer.refresh_token = Some("fixture-newer-login-refresh".to_string());
    save_nous_auth_state_async(&newer).await.unwrap();
    refresh.await.unwrap().unwrap();

    assert_eq!(
        saved_refresh_token().as_deref(),
        Some("fixture-newer-login-refresh")
    );
}

#[tokio::test]
async fn clear_provider_auth_state_waits_for_in_flight_first_save_when_lock_exists() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("auth.json");
    let _auth = AuthFile::at(&path).await;
    let held = lock_auth_store(&path).unwrap();

    let (done, finished) = std::sync::mpsc::channel();
    let waiting = std::thread::spawn(move || {
        let removed = clear_provider_auth_state("openai-codex");
        done.send(()).unwrap();
        removed
    });
    assert_eq!(
        finished.recv_timeout(Duration::from_millis(300)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout),
        "clear returned early while first-save lock was held"
    );
    let mut store = AuthStore::default();
    store
        .providers
        .insert("openai-codex".to_string(), json!({"token": "first"}));
    save_auth_store(&path, &store).unwrap();
    drop(held);

    finished.recv_timeout(Duration::from_secs(10)).unwrap();
    assert!(waiting.join().unwrap().unwrap());
    assert!(!load_auth_store(&path)
        .unwrap()
        .providers
        .contains_key("openai-codex"));
}

#[test]
fn async_nous_save_does_not_starve_a_single_blocking_thread_during_refresh() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    rt.block_on(async {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("auth.json");
        let _auth = AuthFile::at(&path).await;
        let (server, arrived) = delayed_nous_refresh_server(Duration::from_millis(300)).await;
        save_nous_auth_state(&nous_state(server.uri())).unwrap();

        let refresh = tokio::spawn(resolve_nous_runtime_credentials(false, true, 0, 0));
        arrived.await.unwrap();
        let mut newer = nous_state(server.uri());
        newer.refresh_token = Some("fixture-single-pool-refresh".to_string());
        let saved =
            tokio::time::timeout(Duration::from_secs(5), save_nous_auth_state_async(&newer))
                .await
                .expect("single blocking thread starved");
        saved.unwrap();
        refresh.await.unwrap().unwrap();
        assert_eq!(
            saved_refresh_token().as_deref(),
            Some("fixture-single-pool-refresh")
        );
    });
}

#[tokio::test(flavor = "current_thread")]
async fn aborting_nous_refresh_during_save_keeps_refresh_lock_until_save_finishes() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("auth.json");
    let _auth = AuthFile::at(&path).await;
    let (server, _arrived) = delayed_nous_refresh_server(Duration::ZERO).await;
    save_nous_auth_state(&nous_state(server.uri())).unwrap();
    let held = lock_auth_store(&path).unwrap();

    struct ClearEntered;
    impl Drop for ClearEntered {
        fn drop(&mut self) {
            let guard = BLOCKING_SAVE_ENTERED.lock();
            *guard.unwrap_or_else(|e| e.into_inner()) = None;
        }
    }

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    *BLOCKING_SAVE_ENTERED.lock().unwrap() = Some(entered_tx);
    let _clear_entered = ClearEntered;
    let refresh = tokio::spawn(resolve_nous_runtime_credentials(false, true, 0, 0));
    let entered = tokio::time::timeout(Duration::from_secs(5), entered_rx).await;
    let entered = entered.is_ok_and(|r| r.is_ok());
    assert!(entered, "blocking save did not enter");
    refresh.abort();
    let _ = refresh.await;

    let probe = open_auth_store_lock_file(&path, ".nous-refresh.lock").unwrap();
    assert!(matches!(
        probe.try_lock(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    drop(probe);

    let clear = tokio::spawn(clear_provider_auth_state_async("nous"));
    tokio::task::yield_now().await;
    assert!(
        !clear.is_finished(),
        "clear ran before aborted refresh finished its blocking save"
    );
    drop(held);

    assert!(clear.await.unwrap().unwrap());
    assert!(!load_auth_store(&path)
        .unwrap()
        .providers
        .contains_key("nous"));
}

#[tokio::test(flavor = "current_thread")]
async fn clear_nous_waits_for_in_flight_first_save_when_only_refresh_lock_exists() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("auth.json");
    let _auth = AuthFile::at(&path).await;
    let held = lock_nous_refresh(&path).unwrap();
    assert!(!path.exists());
    assert!(!tmp.path().join("auth.json.lock").exists());

    let clear = tokio::spawn(clear_provider_auth_state_async("nous"));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !clear.is_finished(),
        "clear returned early while only .nous-refresh.lock was held"
    );
    save_provider_auth_state_at(&path, "nous", json!({"token": "first"})).unwrap();
    drop(held);

    assert!(clear.await.unwrap().unwrap());
    assert!(!load_auth_store(&path)
        .unwrap()
        .providers
        .contains_key("nous"));
}
