use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use reqwest::StatusCode;
use serde_json::json;
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;

use super::credentials::{
    authorized_user_from_info, cloud_sdk_adc_path_for, has_local_adc, load_service_account_file,
    parse_access_token,
};
use super::hardening_tests::spawn_raw_http_once;
use super::http_client::{build_client, compute_deadline, VertexHttpPolicy};
use super::metadata::{
    await_gcloud_project_until, gcloud_config_project_cmd, gcloud_config_project_with,
    gcloud_program, metadata_project_id, metadata_timeout, resolved_metadata_probe,
    resolved_metadata_root, spawn_gcloud_child,
};
use super::validate::{
    check_metadata_mtls_mode, token_endpoint_error, validate_metadata_host_authority,
    validate_metadata_ip_authority, validate_oauth_endpoint_url, validate_project_id,
    validate_region,
};
use super::*;

#[test]
fn pre_trim_project_region_and_mtls_validation_enforce_boundaries() {
    for bad_region in [
        "",
        " us-central1",
        "us-central1 ",
        "-us",
        "us-",
        "US-CENTRAL1",
        &"a".repeat(53),
    ] {
        assert!(validate_region(bad_region).is_err());
    }
    assert!(validate_region("global").is_ok());
    assert!(validate_region("us-central1").is_ok());

    for bad_proj in [
        "", " proj", "proj ", ".", "..", "a..b", ".proj", "proj:", "a/b",
    ] {
        assert!(validate_project_id(bad_proj).is_err());
    }
    assert!(validate_project_id(&"a".repeat(129)).is_err());
    assert!(validate_project_id("example.com:my-proj-1").is_ok());

    for raw_mode in ["mtls_secret_canary", "evil\r\nInject: header"] {
        let mode_val = raw_mode.to_string();
        let mtls_env: EnvLookup =
            Arc::new(move |k| (k == "GCE_METADATA_MTLS_MODE").then(|| mode_val.clone()));
        let err = check_metadata_mtls_mode(&mtls_env).unwrap_err();
        assert!(err.contains("GCE_METADATA_MTLS_MODE requires mutual TLS"));
        assert!(!err.contains("mtls_secret_canary") && !err.contains("Inject"));
    }
}

#[test]
fn metadata_ip_authority_is_strictly_restricted() {
    let mut with_at = String::from("user");
    with_at.push('@');
    with_at.push_str("127.0.0.1");

    for ok_ip in ["169.254.169.254", "127.0.0.1:8080", "[::1]", "[::1]:8080"] {
        assert!(validate_metadata_ip_authority(ok_ip).is_ok());
    }
    for bad_ip in [
        "",
        " 127.0.0.1",
        "metadata.google.internal",
        "localhost",
        "10.0.0.1",
        "127.1",
        "[::ffff:127.0.0.1]",
        "%6cocalhost",
        &with_at,
        "127.0.0.1/path",
        "127.0.0.1:",
        "127.0.0.1:0",
        "127.0.0.1:080",
        "127.0.0.1:+80",
        "127.0.0.1:99999",
        "[::1",
        "[::1]extra",
    ] {
        assert!(validate_metadata_ip_authority(bad_ip).is_err());
    }
}

#[test]
fn metadata_host_authority_is_strictly_restricted() {
    let mut with_at = String::from("user");
    with_at.push('@');
    with_at.push_str("127.0.0.1");

    for ok_host in [
        "metadata.google.internal",
        "169.254.169.254",
        "127.0.0.1:9000",
        "[::1]:9000",
        "localhost:9000",
    ] {
        assert!(validate_metadata_host_authority(ok_host, "GCE_METADATA_HOST").is_ok());
    }
    for bad_host in [
        "evil.example",
        "metadata.google.internal.evil.com",
        "localhost.",
        "%6cocalhost",
        "10.0.0.1",
        &with_at,
        "localhost/escape",
    ] {
        assert!(validate_metadata_host_authority(bad_host, "GCE_METADATA_HOST").is_err());
    }
}

#[test]
fn oauth_endpoint_url_rejects_malformed_and_non_canonical_loopback() {
    let mut with_at = String::from("https://user");
    with_at.push('@');
    with_at.push_str("oauth2.googleapis.com/token");
    let mut triple_slash_at = String::from("https:///");
    triple_slash_at.push('@');
    triple_slash_at.push_str("oauth2.googleapis.com:0443/token");

    for ok in [
        "https://oauth2.googleapis.com/token",
        "http://127.0.0.1/token",
        "http://127.0.0.1:8080/token",
        "http://[::1]:8080/token",
        "http://localhost:8080/token",
    ] {
        assert!(validate_oauth_endpoint_url(ok).is_ok());
    }
    for bad in [
        "",
        " https://oauth2.googleapis.com/token",
        "https://oauth2.googleapis.com\\token",
        "https:/oauth2.googleapis.com/token",
        &triple_slash_at,
        &with_at,
        "https://127.1/token",
        "https://[::0:1]/token",
        "https://[::ffff:127.0.0.1]/token",
        "http://[::ffff:127.0.0.1]/token",
        "https://[::127.0.0.1]/token",
        "https://localhost./token",
        "https://%6cocalhost/token",
        "http://[::g]:8080/token",
        "https://oauth2.googleapis.com/token?q=1",
        "https://oauth2.googleapis.com/token#f",
        "http://oauth2.googleapis.com/token",
        "ftp://127.0.0.1/token",
    ] {
        assert!(validate_oauth_endpoint_url(bad).is_err());
    }
}

#[test]
fn metadata_defaults_and_clamps_work() {
    let empty_env: EnvLookup = Arc::new(|_| None);
    assert_eq!(
        resolved_metadata_root(&empty_env).unwrap().url.host_str(),
        Some("metadata.google.internal")
    );
    let (probe, retries) = resolved_metadata_probe(&empty_env).unwrap();
    assert_eq!(probe.url.host_str(), Some("169.254.169.254"));
    assert_eq!(retries, 3);
    assert_eq!(metadata_timeout(&empty_env), Duration::from_secs(3));
    let clamped_env: EnvLookup = Arc::new(|k| match k {
        "GCE_METADATA_TIMEOUT" => Some("999".into()),
        "GCE_METADATA_DETECT_RETRIES" => Some("99".into()),
        _ => None,
    });
    assert_eq!(metadata_timeout(&clamped_env), Duration::from_secs(30));
    assert_eq!(resolved_metadata_probe(&clamped_env).unwrap().1, 5);
}

#[test]
fn token_error_sanitization_and_expiry_parsing_work() {
    assert!(authorized_user_from_info(&json!({})).is_err());
    assert_eq!(
        token_endpoint_error(StatusCode::BAD_REQUEST, &json!({"error": "invalid_grant"})),
        "token endpoint rejected the request (HTTP 400): invalid_grant"
    );
    let with_desc = token_endpoint_error(
        StatusCode::BAD_REQUEST,
        &json!({"error": "invalid_grant", "error_description": "secret-desc-canary"}),
    );
    assert_eq!(
        with_desc,
        "token endpoint rejected the request (HTTP 400): invalid_grant"
    );
    assert!(!with_desc.contains("secret-desc-canary"));
    let unknown_err = token_endpoint_error(
        StatusCode::BAD_REQUEST,
        &json!({"error": "secret-custom-code", "error_description": "secret-desc"}),
    );
    assert_eq!(unknown_err, "token endpoint returned HTTP 400");
    assert!(!unknown_err.contains("secret-custom-code"));
    assert_eq!(
        token_endpoint_error(StatusCode::BAD_GATEWAY, &json!({})),
        "token endpoint returned HTTP 502"
    );
    for no_cache in [
        json!({"access_token": "a"}),
        json!({"access_token": "a", "expires_in": -5}),
        json!({"access_token": "a", "expires_in": -1.5}),
        json!({"access_token": "a", "expires_in": 86400.5}),
        json!({"access_token": "a", "expires_in": "-10"}),
        json!({"access_token": "a", "expires_in": "99999999999999999999999999999"}),
    ] {
        assert!(parse_access_token(&no_cache).unwrap().expires_at.is_none());
    }
    assert!(parse_access_token(&json!({"access_token": "a", "expires_in": ""})).is_err());
    for cacheable in [
        json!({"access_token": "a", "expires_in": 3600.5}),
        json!({"access_token": "a", "expires_in": "+3600"}),
    ] {
        assert!(parse_access_token(&cacheable).unwrap().expires_at.is_some());
    }
}

#[test]
fn platform_paths_and_file_read_errors_work() {
    let empty_env: EnvLookup = Arc::new(|_| None);
    let _ = has_local_adc(&empty_env);
    let appdata: EnvLookup =
        Arc::new(|k| (k == "APPDATA").then(|| "C:\\Users\\test\\AppData".into()));
    assert!(cloud_sdk_adc_path_for(&appdata, true)
        .unwrap()
        .ends_with("application_default_credentials.json"));
    let drive: EnvLookup = Arc::new(|k| (k == "SystemDrive").then(|| "D:".into()));
    assert_eq!(
        cloud_sdk_adc_path_for(&drive, true).unwrap(),
        PathBuf::from("D:\\")
            .join("gcloud")
            .join("application_default_credentials.json")
    );
    assert_eq!(
        cloud_sdk_adc_path_for(&empty_env, true).unwrap(),
        PathBuf::from("C:\\")
            .join("gcloud")
            .join("application_default_credentials.json")
    );
    assert_eq!(gcloud_program(true), "gcloud.cmd");
    assert_eq!(gcloud_program(false), "gcloud");

    let dir = tempfile::tempdir().unwrap();
    assert!(load_service_account_file(dir.path())
        .err()
        .unwrap()
        .contains("could not read the service account file"));
    let sa_path = dir.path().join("sa.json");
    std::fs::write(&sa_path, "{}").unwrap();
    let path_str = sa_path.to_string_lossy().into_owned();
    let auth = VertexAuth::with_env(Arc::new(move |k| {
        (k == "VERTEX_CREDENTIALS_PATH").then(|| path_str.clone())
    }));
    assert!(auth.has_credentials());
}

const GCLOUD_CHILD_MODE_ENV: &str = "HERMES_VERTEX_GCLOUD_CHILD_MODE";
const GCLOUD_CHILD_ADDR_ENV: &str = "HERMES_VERTEX_GCLOUD_CHILD_ADDR";
const GCLOUD_CHILD_WAIT_ENV: &str = "HERMES_VERTEX_GCLOUD_CHILD_WAIT_MS";

fn run_gcloud_child_mode(mode: &str) {
    let addr = std::env::var(GCLOUD_CHILD_ADDR_ENV).unwrap();
    let _hold = std::net::TcpStream::connect(addr).unwrap();
    let len = if mode == "overflow" { 5000 } else { 0 };
    let _ = std::io::stdout().write_all(&vec![b'a'; len]);
    let _ = std::io::stdout().flush();
    let wait_ms = std::env::var(GCLOUD_CHILD_WAIT_ENV)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(30_000);
    std::thread::sleep(Duration::from_millis(wait_ms));
}

fn gcloud_child_cmd(test_name: &str, mode: &str, addr: &str) -> tokio::process::Command {
    let exe = std::env::current_exe().unwrap(); // nosemgrep: rust.lang.security.current-exe.current-exe
    let mut cmd = tokio::process::Command::new(exe);
    cmd.args(["--exact", test_name, "--nocapture"])
        .env(GCLOUD_CHILD_MODE_ENV, mode)
        .env(GCLOUD_CHILD_ADDR_ENV, addr);
    cmd
}

async fn assert_peer_exited(sock: &mut tokio::net::TcpStream) {
    let mut buf = [0u8; 8];
    let res = tokio::time::timeout(Duration::from_secs(2), sock.read(&mut buf))
        .await
        .expect("child process did not exit promptly");
    assert!(matches!(res, Ok(0) | Err(_)));
}

async fn verify_clean_child_exit(test: &str, listener: &TcpListener, addr: &str) {
    for mode in ["overflow", "sleep"] {
        let mut cmd = gcloud_child_cmd(test, mode, addr);
        let task = tokio::spawn(async move { cmd.env(GCLOUD_CHILD_WAIT_ENV, "0").output().await });
        let (mut sock, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .unwrap()
            .unwrap();
        assert!(task.await.unwrap().unwrap().status.success());
        assert_peer_exited(&mut sock).await;
    }
}

#[tokio::test]
async fn gcloud_subprocess_handles_success_missing_and_padding() {
    assert!(
        gcloud_config_project_with("missing-gcloud-bin", &[], Duration::MAX)
            .await
            .is_none()
    );
    assert!(gcloud_config_project_with(
        "missing-gcloud-bin-vertex-test",
        &[],
        Duration::from_secs(1)
    )
    .await
    .is_none());
    let (prog, ok_args, pad_args): (&str, &[&str], &[&str]) = if cfg!(windows) {
        (
            "cmd",
            &["/D", "/C", "echo wattle-proj"],
            &["/D", "/C", "echo  wattle-proj"],
        )
    } else {
        (
            "sh",
            &["-c", "printf 'wattle-proj\\r\\n'"],
            &["-c", "printf ' wattle-proj \\n'"],
        )
    };
    assert_eq!(
        gcloud_config_project_with(prog, ok_args, Duration::from_secs(3))
            .await
            .as_deref(),
        Some("wattle-proj")
    );
    assert!(
        gcloud_config_project_with(prog, pad_args, Duration::from_secs(3))
            .await
            .is_none()
    );
}

#[tokio::test]
async fn gcloud_subprocess_enforces_timeout_and_cancellation() {
    if let Ok(mode) = std::env::var(GCLOUD_CHILD_MODE_ENV) {
        run_gcloud_child_mode(&mode);
        return;
    }
    let test = "vertex::validate_tests::gcloud_subprocess_enforces_timeout_and_cancellation";
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    verify_clean_child_exit(test, &listener, &addr).await;

    let mut cmd = gcloud_child_cmd(test, "sleep", &addr);
    let (child, stdout) = spawn_gcloud_child(&mut cmd).unwrap();
    let (mut sock, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let started = std::time::Instant::now();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(250);
    assert!(await_gcloud_project_until(child, stdout, deadline)
        .await
        .is_none());
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_peer_exited(&mut sock).await;

    let cmd = gcloud_child_cmd(test, "sleep", &addr);
    let cancel =
        tokio::spawn(async move { gcloud_config_project_cmd(cmd, Duration::from_secs(10)).await });
    let (mut sock, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
        .await
        .unwrap()
        .unwrap();
    cancel.abort();
    assert!(cancel.await.is_err());
    assert_peer_exited(&mut sock).await;
}

#[tokio::test]
async fn gcloud_subprocess_enforces_stdout_cap_and_metadata_project_padding() {
    if let Ok(mode) = std::env::var(GCLOUD_CHILD_MODE_ENV) {
        run_gcloud_child_mode(&mode);
        return;
    }
    let test =
        "vertex::validate_tests::gcloud_subprocess_enforces_stdout_cap_and_metadata_project_padding";
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let started = std::time::Instant::now();
    let cmd = gcloud_child_cmd(test, "overflow", &addr);
    let over_task =
        tokio::spawn(async move { gcloud_config_project_cmd(cmd, Duration::from_secs(10)).await });
    let (mut sock, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
        .await
        .unwrap()
        .unwrap();
    assert!(over_task.await.unwrap().is_none());
    assert!(started.elapsed() < Duration::from_secs(4));
    assert_peer_exited(&mut sock).await;

    for (body, expected) in [
        ("valid-proj\n", Some("valid-proj")),
        (" padded-proj\n", None),
        ("padded-proj \r\n", None),
    ] {
        let resp = format!(
            "HTTP/1.1 200 OK\r\nMetadata-Flavor: Google\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let (m_addr, srv) = spawn_raw_http_once(resp.into_bytes()).await;
        let root = validate_metadata_host_authority(&m_addr, "GCE_METADATA_HOST").unwrap();
        let got =
            metadata_project_id(&root, Duration::from_secs(2), &VertexHttpPolicy::default()).await;
        assert_eq!(got.as_deref(), expected);
        let _ = srv.await;
    }
}

#[test]
fn localhost_oauth_client_pins_loopback_addrs() {
    let ep = validate_oauth_endpoint_url("https://localhost:8443/token").unwrap();
    assert!(ep.is_localhost_domain);
    let deadline = compute_deadline(Duration::from_secs(1)).unwrap();
    assert!(build_client(&ep, false, &VertexHttpPolicy::default(), deadline).is_ok());
}
