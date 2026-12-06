use super::xai_storage_tests::{
    expiry_refusal, is_storage_filename, retention_unset, storage_from, storage_refusal,
};
use super::*;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

fn storage_backend(server: &MockServer, home: &Path, yaml: &str) -> XaiImageGenBackend {
    let mut backend = XaiImageGenBackend::new(XaiImageGenConfig {
        api_key: Some("local-image-fixture".into()),
        base_url: format!("{}/v1", server.uri()),
        source: "env".into(),
        model: "fixture-image-model".into(),
        resolution: "1k".into(),
        output_dir: home.join("cache"),
        storage: storage_from(yaml),
    });
    backend.client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    backend
}

fn prompt_request(prompt: &str) -> ImageGenerateRequest {
    ImageGenerateRequest {
        prompt: prompt.into(),
        size: None,
        style: None,
        n: None,
        image_url: None,
        reference_image_urls: Vec::new(),
    }
}

fn storage_options(req: &Request) -> Value {
    let body: Value = serde_json::from_slice(&req.body).unwrap();
    body.get("storage_options").cloned().unwrap_or(Value::Null)
}

#[tokio::test]
async fn xai_generation_and_edit_request_storage_and_report_the_notice_each_time() {
    let server = MockServer::start().await;
    let home = tempfile::tempdir().unwrap();
    let backend = storage_backend(
        &server,
        home.path(),
        "xai: {storage: {enabled: true, expires_after: 172800}}",
    );
    let stored_url = format!("{}/public/image.png", server.uri());
    let has_storage = |req: &Request| {
        let options = storage_options(req);
        is_storage_filename(&options["filename"])
            && options["public_url"] == false
            && options["expires_after"] == 172800
            && options.as_object().unwrap().len() == 3
    };
    Mock::given(method("POST"))
        .and(path("/v1/images/generations"))
        .and(header("authorization", "Bearer local-image-fixture"))
        .and(has_storage)
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{"file_output": {
                "public_url": stored_url,
                "filename": "stored.png",
                "expires_at": "2026-12-08T00:00:00Z",
                "storage_error": "fixture warning"
            }}]
        })))
        .expect(2)
        .mount(&server)
        .await;
    for _ in 0..2 {
        let output: Value =
            serde_json::from_str(&backend.generate(prompt_request("Fixture")).await.unwrap())
                .unwrap();
        assert_eq!(output["image"], stored_url);
        assert_eq!(output["storage_enabled"], true);
        let notice = output["storage_notice"].as_str().unwrap();
        assert!(
            notice.contains("with no public link. Kept for about 2 days."),
            "{notice}"
        );
        assert_eq!(output["filename"], "stored.png");
        assert_eq!(output["expires_at"], "2026-12-08T00:00:00Z");
        assert_eq!(output["storage_error"], "fixture warning");
        assert!(output.get("public_url_error").is_none());
    }

    Mock::given(method("POST"))
        .and(path("/v1/images/edits"))
        .and(has_storage)
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{"file_output": {"public_url": stored_url}}]
        })))
        .expect(1)
        .mount(&server)
        .await;
    let mut edit = prompt_request("Edit the fixture");
    edit.image_url = Some("https://images.fixture.invalid/source.png".into());
    let edited: Value = serde_json::from_str(&backend.generate(edit).await.unwrap()).unwrap();
    assert_eq!(edited["image"], stored_url);
    server.verify().await;
}

/// With no storage settings, or storage switched off, the request carries no
/// `storage_options`, so xAI is not asked to keep the image or publish it.
#[tokio::test]
async fn xai_generation_without_storage_sends_no_storage_options() {
    for yaml in ["{}", "xai: {storage: {enabled: no, public_url: true}}"] {
        let server = MockServer::start().await;
        let home = tempfile::tempdir().unwrap();
        let backend = storage_backend(&server, home.path(), yaml);
        Mock::given(method("POST"))
            .and(path("/v1/images/generations"))
            .and(|req: &Request| storage_options(req).is_null())
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{"file_output": {"public_url": "https://images.fixture.invalid/a.png"}}]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let output: Value =
            serde_json::from_str(&backend.generate(prompt_request("Fixture")).await.unwrap())
                .unwrap();
        assert_eq!(output["storage_enabled"], false, "{yaml}");
        assert!(output.get("storage_notice").is_none(), "{yaml}");
        server.verify().await;
    }
}

/// A deliberate public link, expiring or explicitly permanent, sends exactly
/// those options, and the notice says so.
#[tokio::test]
async fn xai_generation_with_public_url_requests_a_public_link() {
    for (ttl, expected, retention) in [
        ("86400", json!(86400), "Kept for about 1 day."),
        ("never", Value::Null, "Kept with no expiry"),
    ] {
        let server = MockServer::start().await;
        let home = tempfile::tempdir().unwrap();
        let backend = storage_backend(
            &server,
            home.path(),
            &format!("xai: {{storage: {{public_url: true, expires_after: {ttl}}}}}"),
        );
        Mock::given(method("POST"))
            .and(path("/v1/images/generations"))
            .and(move |req: &Request| {
                let options = storage_options(req);
                options["public_url"] == true
                    && options.get("expires_after").cloned().unwrap_or(Value::Null) == expected
                    && options.as_object().unwrap().len() == 2 + usize::from(!expected.is_null())
            })
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{"file_output": {"public_url": "https://images.fixture.invalid/a.png"}}]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let output: Value =
            serde_json::from_str(&backend.generate(prompt_request("Fixture")).await.unwrap())
                .unwrap();
        assert_eq!(output["public_url"], "https://images.fixture.invalid/a.png");
        let notice = output["storage_notice"].as_str().unwrap();
        assert!(
            notice.contains("a public link that anyone with the link can open")
                && notice.contains(retention),
            "{ttl}: {notice}"
        );
        server.verify().await;
    }
}

/// Storage on with no retention chosen is refused before anything is sent,
/// for a public link and for private storage, generation and edit alike.
#[tokio::test]
async fn xai_storage_without_a_chosen_retention_sends_nothing() {
    let server = MockServer::start().await;
    let home = tempfile::tempdir().unwrap();
    for yaml in [
        "xai: {storage: {public_url: true}}",
        "xai: {storage: {enabled: true}}",
        "xai: {storage: {enabled: true, public_url: true, expires_after: ~}}",
    ] {
        let backend = storage_backend(&server, home.path(), yaml);
        let mut edit = prompt_request("Edit the fixture");
        edit.image_url = Some("https://images.fixture.invalid/source.png".into());
        for request in [prompt_request("Fixture"), edit] {
            let message = backend.generate(request).await.unwrap_err().to_string();
            assert!(message.contains(&retention_unset()), "{yaml}: {message}");
        }
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

/// xAI's minimum expiry is 3600 seconds: 3599 fails the call before anything
/// is sent, and 3600 is forwarded unchanged.
#[tokio::test]
async fn xai_storage_expiry_minimum_is_enforced_locally() {
    let server = MockServer::start().await;
    let home = tempfile::tempdir().unwrap();
    let short = storage_backend(
        &server,
        home.path(),
        "xai: {storage: {public_url: true, expires_after: 3599}}",
    );
    let message = short
        .generate(prompt_request("Fixture"))
        .await
        .unwrap_err()
        .to_string();
    assert!(message.contains(&expiry_refusal()), "{message}");
    assert!(server.received_requests().await.unwrap().is_empty());

    Mock::given(method("POST"))
        .and(path("/v1/images/generations"))
        .and(|req: &Request| storage_options(req)["expires_after"] == 3600)
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{"file_output": {"public_url": "https://images.fixture.invalid/a.png"}}]
        })))
        .expect(1)
        .mount(&server)
        .await;
    let minimum = storage_backend(
        &server,
        home.path(),
        "xai: {storage: {public_url: true, expires_after: 3600}}",
    );
    minimum.generate(prompt_request("Fixture")).await.unwrap();
    server.verify().await;
}

/// A storage setting that is present but not one of its accepted forms
/// refuses the call before anything is sent: it never falls back to a
/// default that stores, publishes or keeps the image longer.
#[tokio::test]
async fn xai_storage_unclear_settings_send_nothing() {
    let server = MockServer::start().await;
    let home = tempfile::tempdir().unwrap();
    for (yaml, setting) in [
        (
            "xai: {storage: {enabled: 0, public_url: true, expires_after: never}}",
            "enabled",
        ),
        (
            "xai: {storage: {enabled: disable, public_url: true, expires_after: never}}",
            "enabled",
        ),
        (
            "xai: {storage: {enabled: flase, public_url: true, expires_after: 86400}}",
            "enabled",
        ),
        (
            "xai: {storage: {public_url: 1, expires_after: 86400}}",
            "public_url",
        ),
        (
            "xai: {storage: {enabled: true, public_url: maybe, expires_after: 86400}}",
            "public_url",
        ),
        (
            "xai: {storage: {public_url: true, expires_after: 1h}}",
            "expires_after",
        ),
        (
            "xai: {storage: {public_url: true, expires_after: '3600.0'}}",
            "expires_after",
        ),
        (
            "xai: {storage: {public_url: true, expires_after: 2592001}}",
            "expires_after",
        ),
        (
            "xai: {storage: {enabled: true, expires_after: [3600]}}",
            "expires_after",
        ),
        (
            "xai: {storage: {public_url: true, expires_after: ' Never '}}",
            "expires_after",
        ),
    ] {
        let backend = storage_backend(&server, home.path(), yaml);
        let message = backend
            .generate(prompt_request("Fixture"))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            message.contains(&format!("image_gen.xai.storage.{setting} must be"))
                && message.ends_with("Nothing was sent."),
            "{yaml}: {message}"
        );
    }
    let backend = storage_backend(&server, home.path(), "xai: {storage: true}");
    let message = backend
        .generate(prompt_request("Fixture"))
        .await
        .unwrap_err()
        .to_string();
    assert!(message.contains(&storage_refusal()), "{message}");
    assert!(server.received_requests().await.unwrap().is_empty());
}

/// The storage notice is logged before each request leaves, so the user is
/// told what xAI is asked to keep even when the call then fails. It runs
/// alone in a child process: a test sending beside it can leave the log
/// line's callsite disabled for this thread's subscriber.
#[tokio::test]
async fn xai_storage_notice_is_logged_before_the_request_is_sent() {
    if std::env::var_os(CHILD_FIXTURE_HOME).is_none() {
        return in_child(
            "xai_storage_notice_is_logged_before_the_request_is_sent",
            None,
            false,
        )
        .await;
    }
    let server = MockServer::start().await;
    let home = tempfile::tempdir().unwrap();
    let log_path = home.path().join("notice.log");
    let subscriber = tracing_subscriber::fmt()
        .with_writer(std::sync::Mutex::new(
            std::fs::File::create(&log_path).unwrap(),
        ))
        .with_ansi(false)
        .finish();
    let _logging = tracing::subscriber::set_default(subscriber);
    let logged_at_send = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = logged_at_send.clone();
    let log = log_path.clone();
    Mock::given(method("POST"))
        .respond_with(move |req: &Request| {
            seen.lock()
                .unwrap()
                .push(std::fs::read_to_string(&log).unwrap());
            if req.url.path().ends_with("/edits") {
                ResponseTemplate::new(500)
            } else {
                ResponseTemplate::new(200).set_body_json(json!({
                    "data": [{"file_output": {"public_url": "https://images.fixture.invalid/a.png"}}]
                }))
            }
        })
        .expect(2)
        .mount(&server)
        .await;
    let backend = storage_backend(
        &server,
        home.path(),
        "xai: {storage: {public_url: true, expires_after: 86400}}",
    );
    backend.generate(prompt_request("Fixture")).await.unwrap();
    let mut edit = prompt_request("Edit the fixture");
    edit.image_url = Some("https://images.fixture.invalid/source.png".into());
    backend.generate(edit).await.unwrap_err();

    let notice = "This request asks xAI to keep the image and give it a public link that \
                  anyone with the link can open. Kept for about 1 day.";
    let logged = logged_at_send.lock().unwrap().clone();
    assert_eq!(logged.len(), 2);
    for (sent_before, log) in logged.iter().enumerate() {
        assert_eq!(log.matches(notice).count(), sent_before + 1, "{log}");
    }
    server.verify().await;
}

const CHILD_FIXTURE_HOME: &str = "HERMES_XAI_STORAGE_CHILD_FIXTURE_HOME";

/// Runs `test` again, alone, in a child process whose config.yaml asks for a
/// public link with no expiry, under the managed config `managed` (no managed
/// scope when `None`) and, when `ignore_user` is set, `--ignore-user-config`.
async fn in_child(test: &str, managed: Option<&str>, ignore_user: bool) {
    let fixture = tempfile::tempdir().unwrap();
    let home = tokio::fs::canonicalize(fixture.path()).await.unwrap();
    tokio::fs::write(
        home.join("config.yaml"),
        "image_gen:\n  xai:\n    storage: {enabled: true, public_url: true, expires_after: never}\n",
    )
    .await
    .unwrap();
    let managed_dir = home.join("managed");
    if let Some(managed) = managed {
        tokio::fs::create_dir(&managed_dir).await.unwrap();
        tokio::fs::write(managed_dir.join("config.yaml"), managed)
            .await
            .unwrap();
    }
    let (_, module) = module_path!().split_once("::").unwrap();
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
    child
        .args(["--exact", &format!("{module}::{test}")])
        .kill_on_drop(true)
        .env_clear()
        .current_dir(&home)
        .env(CHILD_FIXTURE_HOME, &home)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("HERMES_HOME", &home);
    if managed.is_some() {
        child.env("HERMES_MANAGED_DIR", managed_dir);
    }
    if ignore_user {
        child.env("HERMES_IGNORE_USER_CONFIG", "1");
    }
    // Joining leaves an absolute path as it is and anchors a relative
    // coverage profile path to this process's working folder.
    for key in ["SystemRoot", "LLVM_PROFILE_FILE"] {
        if let Some(value) = std::env::var_os(key) {
            child.env(key, std::env::current_dir().unwrap().join(value));
        }
    }
    let output = tokio::time::timeout(Duration::from_secs(15), child.output())
        .await
        .expect("storage fixture exits")
        .expect("launch storage fixture");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed;"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// In the child: the backend as tool registration builds it, sending to
/// `server`.
fn layered_backend(server: &MockServer) -> XaiImageGenBackend {
    let mut config = XaiImageGenConfig::new(Some("local-image-fixture".into()), "env");
    config.base_url = format!("{}/v1", server.uri());
    let mut backend = XaiImageGenBackend::new(config);
    backend.client = Client::builder().no_proxy().build().unwrap();
    backend
}

/// In the child: the `storage_options` of one image request.
async fn storage_options_sent() -> Value {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{"file_output": {"public_url": "https://images.fixture.invalid/a.png"}}]
        })))
        .expect(1)
        .mount(&server)
        .await;
    layered_backend(&server)
        .generate(prompt_request("Fixture"))
        .await
        .unwrap();
    storage_options(&server.received_requests().await.unwrap()[0])
}

/// `--ignore-user-config` keeps the ignored file's storage settings out of
/// the request.
#[tokio::test]
async fn xai_storage_ignored_user_config_sends_no_storage_options() {
    if std::env::var_os(CHILD_FIXTURE_HOME).is_some() {
        assert_eq!(storage_options_sent().await, Value::Null);
        return;
    }
    in_child(
        "xai_storage_ignored_user_config_sends_no_storage_options",
        None,
        true,
    )
    .await;
}

/// A managed `enabled: false` wins over the user's `enabled: true`.
#[tokio::test]
async fn xai_storage_managed_off_wins_over_the_user_config() {
    if std::env::var_os(CHILD_FIXTURE_HOME).is_some() {
        assert_eq!(storage_options_sent().await, Value::Null);
        return;
    }
    in_child(
        "xai_storage_managed_off_wins_over_the_user_config",
        Some("image_gen:\n  xai:\n    storage:\n      enabled: false\n"),
        false,
    )
    .await;
}

/// A managed `public_url: false` wins: the image is stored with no public link.
#[tokio::test]
async fn xai_storage_managed_no_public_link_wins_over_the_user_config() {
    if std::env::var_os(CHILD_FIXTURE_HOME).is_some() {
        let options = storage_options_sent().await;
        assert_eq!(options["public_url"], false, "{options}");
        assert!(is_storage_filename(&options["filename"]), "{options}");
        return;
    }
    in_child(
        "xai_storage_managed_no_public_link_wins_over_the_user_config",
        Some("image_gen:\n  xai:\n    storage:\n      public_url: false\n"),
        false,
    )
    .await;
}

/// A managed config that cannot be read may hold an 'off', so the user's
/// storage settings do not stand alone: every call is refused unsent.
#[tokio::test]
async fn xai_storage_unreadable_managed_config_sends_nothing() {
    if std::env::var_os(CHILD_FIXTURE_HOME).is_some() {
        let server = MockServer::start().await;
        let message = layered_backend(&server)
            .generate(prompt_request("Fixture"))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            message.contains("image_gen.xai.storage cannot be read: Invalid YAML in ")
                && message.ends_with("Nothing was sent."),
            "{message}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
        return;
    }
    in_child(
        "xai_storage_unreadable_managed_config_sends_nothing",
        Some("image_gen: [\n"),
        false,
    )
    .await;
}
