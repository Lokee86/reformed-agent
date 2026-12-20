use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::mcp_auth::{
    probe_mcp_http_server, probe_mcp_http_server_with_client, resolve_bound_mcp_auth_token,
    store_mcp_auth_token, McpAuthLookup, MAX_MCP_AUTH_BYTES, MCP_AUTH_FILENAME,
};
use super::{
    commit_mcp_login_token, handle_mcp_remove, handle_mcp_test, prepare_mcp_login,
    reliquary_yaml_status, resolve_login_server_url, McpCoreArgs,
};

#[path = "mcp_remove_cli_tests.rs"]
mod remove_tests;

#[path = "mcp_auth_r4_tests.rs"]
mod r4_tests;

pub(super) fn dynamic_token(label: &str) -> String {
    format!("cli-mcp-{label}-fixture")
}

pub(super) fn read_json(path: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(path).expect("read json")).expect("parse json")
}

pub(super) fn add_url_args(name: &str, url: &str) -> McpCoreArgs {
    McpCoreArgs {
        selected: None,
        name: Some(name.into()),
        server: None,
        url: Some(url.into()),
        command: None,
        parallel_tools: false,
    }
}

const MAX_CAPTURE_HEAD_BYTES: usize = 16 * 1024;
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(5);

async fn read_complete_http_head(stream: &mut tokio::net::TcpStream) -> String {
    let deadline = tokio::time::Instant::now() + CAPTURE_TIMEOUT;
    let mut data = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            return String::from_utf8_lossy(&data[..end + 4]).into_owned();
        }
        assert!(
            data.len() < MAX_CAPTURE_HEAD_BYTES,
            "HTTP request head exceeded {MAX_CAPTURE_HEAD_BYTES} bytes"
        );
        let n = tokio::time::timeout_at(deadline, stream.read(&mut chunk))
            .await
            .expect("HTTP head read timeout")
            .expect("HTTP head read");
        assert!(n > 0, "EOF before complete HTTP request head");
        data.extend_from_slice(&chunk[..n]);
    }
}

async fn spawn_auth_capture_server() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let captured = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&captured);
    tokio::spawn(async move {
        let (mut stream, _) = tokio::time::timeout(CAPTURE_TIMEOUT, listener.accept())
            .await
            .expect("accept timeout")
            .expect("accept");
        let req = read_complete_http_head(&mut stream).await;
        seen.lock().expect("lock").push(req);
        let _ = stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
            .await;
    });
    (format!("http://{addr}/mcp"), captured)
}

fn captured_lower(reqs: &Arc<Mutex<Vec<String>>>) -> String {
    let guard = reqs.lock().expect("lock");
    assert!(
        !guard.is_empty(),
        "capture server did not receive a complete HTTP head"
    );
    guard.join("\n").to_ascii_lowercase()
}

#[tokio::test]
async fn mcp_test_sends_token_only_to_matching_bound_url_and_refuses_url_b_and_legacy() {
    let dir = tempfile::tempdir().expect("tempdir");
    let servers_path = dir.path().join("mcp_servers.json");
    let auth_path = dir.path().join(MCP_AUTH_FILENAME);
    let token_a = dynamic_token("server-a");

    let (url_a, reqs_a) = spawn_auth_capture_server().await;
    fs::write(
        &servers_path,
        json!({ "reports": { "url": url_a } }).to_string(),
    )
    .expect("cfg a");
    store_mcp_auth_token(&auth_path, "reports", &token_a, Some(&url_a)).expect("bind a");
    handle_mcp_test(dir.path(), Some("reports".into()))
        .await
        .expect("test a");
    let expected = format!("authorization: bearer {}", token_a.to_ascii_lowercase());
    assert!(captured_lower(&reqs_a).contains(&expected));

    let (url_b, reqs_b) = spawn_auth_capture_server().await;
    fs::write(
        &servers_path,
        json!({ "reports": { "url": url_b } }).to_string(),
    )
    .expect("cfg b");
    handle_mcp_test(dir.path(), Some("reports".into()))
        .await
        .expect("test b");
    let seen_b = captured_lower(&reqs_b);
    assert!(!seen_b.contains("authorization:") && !seen_b.contains(&token_a));

    let (url_c, reqs_c) = spawn_auth_capture_server().await;
    fs::write(
        &servers_path,
        json!({ "reports": { "url": url_c } }).to_string(),
    )
    .expect("cfg c");
    let legacy = json!({ "reports": { "token": token_a, "updated_at": "2026-01-01T00:00:00Z" } });
    fs::write(&auth_path, legacy.to_string()).expect("write legacy");
    handle_mcp_test(dir.path(), Some("reports".into()))
        .await
        .expect("test legacy");
    let seen_c = captured_lower(&reqs_c);
    assert!(!seen_c.contains("authorization:") && !seen_c.contains(&token_a));
}

#[tokio::test]
async fn mcp_test_withholds_bearer_for_trailing_slash_mismatch() {
    let dir = tempfile::tempdir().expect("tempdir");
    let servers_path = dir.path().join("mcp_servers.json");
    let auth_path = dir.path().join(MCP_AUTH_FILENAME);
    let token = dynamic_token("slash");

    let (url_no_slash, reqs) = spawn_auth_capture_server().await;
    let url_with_slash = format!("{url_no_slash}/");
    fs::write(
        &servers_path,
        json!({ "reports": { "url": url_with_slash } }).to_string(),
    )
    .expect("cfg slash");
    store_mcp_auth_token(&auth_path, "reports", &token, Some(&url_no_slash)).expect("bind");
    handle_mcp_test(dir.path(), Some("reports".into()))
        .await
        .expect("probe slash");
    let seen = captured_lower(&reqs);
    assert!(seen.contains("get /mcp/ "), "{seen}");
    assert!(
        !seen.contains("authorization:") && !seen.contains(&token),
        "{seen}"
    );
}

#[tokio::test]
async fn mcp_test_withholds_bearer_for_remote_http_probe() {
    let dir = tempfile::tempdir().expect("tempdir");
    let auth_path = dir.path().join(MCP_AUTH_FILENAME);
    let token = dynamic_token("remote-http");
    let (local_url, reqs) = spawn_auth_capture_server().await;
    let addr: std::net::SocketAddr = local_url
        .trim_start_matches("http://")
        .trim_end_matches("/mcp")
        .parse()
        .expect("addr");
    let remote_url = format!("http://remote-mcp.invalid:{}/mcp", addr.port());
    let remote_origin = format!("http://remote-mcp.invalid:{}", addr.port());
    fs::write(
        &auth_path,
        json!({ "reports": { "token": token, "server_url": remote_url, "server_origin": remote_origin } })
            .to_string(),
    )
    .expect("plant remote http token");
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .resolve("remote-mcp.invalid", addr)
        .build()
        .expect("client");
    probe_mcp_http_server_with_client(&client, &auth_path, "reports", &remote_url)
        .await
        .expect("unauthenticated remote probe");
    let seen = captured_lower(&reqs);
    assert!(seen.contains("get /mcp "), "{seen}");
    assert!(
        !seen.contains("authorization:") && !seen.contains(&token),
        "{seen}"
    );
}

#[tokio::test]
async fn mcp_test_rejects_credential_urls_before_sending_and_handles_unreachable() {
    let dir = tempfile::tempdir().expect("tempdir");
    let servers_path = dir.path().join("mcp_servers.json");
    let auth_path = dir.path().join(MCP_AUTH_FILENAME);

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let cred = format!("{}:{}", "demo-user", "demo-secret");
    let cred_url = format!("http://{cred}@{addr}/mcp");
    fs::write(
        &servers_path,
        json!({ "reports": { "url": cred_url } }).to_string(),
    )
    .expect("cfg");

    let err = handle_mcp_test(dir.path(), Some("reports".into()))
        .await
        .expect_err("credential-bearing URL must fail before client.get");
    assert!(matches!(err, hermes_core::AgentError::Config(_)), "{err}");
    assert!(!err.to_string().contains("demo-secret"), "{err}");
    assert!(
        tokio::time::timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err(),
        "probe must not open a connection for credential-bearing URL"
    );
    assert!(matches!(
        probe_mcp_http_server(&auth_path, "reports", "not a url").await,
        Err(hermes_core::AgentError::Config(_))
    ));

    let drop_task = tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            drop(stream);
        }
    });
    probe_mcp_http_server(&auth_path, "reports", &format!("http://{addr}/mcp"))
        .await
        .expect("unreachable probe returns Ok");
    drop_task.await.expect("drop task");
}

#[tokio::test]
async fn mcp_test_withholds_bearer_for_query_mismatch_and_sends_for_exact_query() {
    let dir = tempfile::tempdir().expect("tempdir");
    let servers_path = dir.path().join("mcp_servers.json");
    let auth_path = dir.path().join(MCP_AUTH_FILENAME);
    let token = dynamic_token("query");

    let (base_a, reqs_a) = spawn_auth_capture_server().await;
    let url_tenant_a = format!("{base_a}?tenant=a");
    store_mcp_auth_token(&auth_path, "reports", &token, Some(&url_tenant_a)).expect("bind q");

    let url_tenant_b = format!("{base_a}?tenant=b");
    fs::write(
        &servers_path,
        json!({ "reports": { "url": url_tenant_b } }).to_string(),
    )
    .expect("cfg b");
    handle_mcp_test(dir.path(), Some("reports".into()))
        .await
        .expect("probe query mismatch");
    let seen_b = captured_lower(&reqs_a);
    assert!(seen_b.contains("get /mcp?tenant=b "), "{seen_b}");
    assert!(
        !seen_b.contains("authorization:") && !seen_b.contains(&token),
        "{seen_b}"
    );

    let (base_ok, reqs_ok) = spawn_auth_capture_server().await;
    let bound_ok = format!("{base_ok}?tenant=a");
    store_mcp_auth_token(&auth_path, "reports", &token, Some(&bound_ok)).expect("bind ok");
    fs::write(
        &servers_path,
        json!({ "reports": { "url": format!("{bound_ok}#frag") } }).to_string(),
    )
    .expect("cfg ok");
    handle_mcp_test(dir.path(), Some("reports".into()))
        .await
        .expect("probe exact query");
    let seen_ok = captured_lower(&reqs_ok);
    let expected = format!("authorization: bearer {}", token.to_ascii_lowercase());
    assert!(seen_ok.contains("get /mcp?tenant=a "), "{seen_ok}");
    assert!(seen_ok.contains(&expected), "{seen_ok}");
}

#[tokio::test]
async fn mcp_test_handles_non_object_and_io_auth_errors_without_sending_token() {
    let dir = tempfile::tempdir().expect("tempdir");
    let servers_path = dir.path().join("mcp_servers.json");
    let auth_path = dir.path().join(MCP_AUTH_FILENAME);

    let (url, reqs) = spawn_auth_capture_server().await;
    fs::write(
        &servers_path,
        json!({ "reports": { "url": url } }).to_string(),
    )
    .expect("cfg");
    fs::write(&auth_path, "[]").expect("non-object auth");
    handle_mcp_test(dir.path(), Some("reports".into()))
        .await
        .expect("non-object");
    assert!(!captured_lower(&reqs).contains("authorization:"));

    for make_broken in [true, false] {
        let (target_url, seen_reqs) = spawn_auth_capture_server().await;
        fs::write(
            &servers_path,
            json!({ "reports": { "url": target_url } }).to_string(),
        )
        .expect("cfg");
        if make_broken {
            fs::write(&auth_path, vec![b' '; (MAX_MCP_AUTH_BYTES + 1) as usize]).expect("big");
        } else {
            fs::remove_file(&auth_path).expect("rm file");
            fs::create_dir(&auth_path).expect("dir as auth file");
        }
        assert!(matches!(
            resolve_bound_mcp_auth_token(&auth_path, "reports", &target_url),
            Err(hermes_core::AgentError::Io(_))
        ));
        handle_mcp_test(dir.path(), Some("reports".into()))
            .await
            .expect("io probes unauth");
        let seen = captured_lower(&seen_reqs);
        assert!(
            seen.contains("get /mcp ") && !seen.contains("authorization:"),
            "{seen}"
        );
    }
}

#[tokio::test]
async fn mcp_login_commit_rejects_removed_or_changed_server_after_prompt() {
    let dir = tempfile::tempdir().expect("tempdir");
    let servers_path = dir.path().join("mcp_servers.json");
    let auth_path = dir.path().join(MCP_AUTH_FILENAME);
    let url_a = "https://reports-a.example/mcp";
    let url_b = "https://reports-b.example/mcp";
    let tok = dynamic_token("late-commit");

    fs::write(
        &servers_path,
        json!({ "reports": { "url": url_a } }).to_string(),
    )
    .expect("cfg a");
    let prepared = prepare_mcp_login(dir.path(), "reports")
        .await
        .expect("precheck");

    fs::write(
        &servers_path,
        json!({ "reports": { "url": url_b } }).to_string(),
    )
    .expect("mutate url");
    let changed_err = commit_mcp_login_token(
        dir.path(),
        "reports",
        tok.clone(),
        prepared.server_url.clone(),
        prepared.generation,
    )
    .await
    .expect_err("changed url must abort login commit");
    assert!(changed_err.to_string().contains("changed during login"));
    assert!(!auth_path.exists());

    handle_mcp_remove(dir.path(), Some("reports".into()))
        .await
        .expect("remove server");
    let removed_err = commit_mcp_login_token(
        dir.path(),
        "reports",
        tok,
        prepared.server_url,
        prepared.generation,
    )
    .await
    .expect_err("removed server must abort login commit");
    assert!(removed_err.to_string().contains("is not configured"));
    assert!(!auth_path.exists());
}

#[test]
fn mcp_login_url_validation_rejects_remote_http_and_embedded_credentials() {
    let dir = tempfile::tempdir().expect("tempdir");
    let servers_path = dir.path().join("mcp_servers.json");
    assert!(resolve_login_server_url(&servers_path, "reports").is_err());

    let cred = format!("{}:{}", "demo-user", "demo-secret");
    fs::write(
        &servers_path,
        json!({
            "remote_http": { "url": "http://remote.example/mcp" },
            "cred_url": { "url": format!("https://{cred}@remote.example/mcp") },
            "https_srv": { "url": "https://reports.example/mcp" },
            "local_srv": { "url": "http://127.0.0.1:8080/mcp" },
            "stdio_srv": { "command": "echo" }
        })
        .to_string(),
    )
    .expect("write servers");
    assert!(resolve_login_server_url(&servers_path, "missing").is_err());
    let http_err = resolve_login_server_url(&servers_path, "remote_http").expect_err("remote http");
    assert!(http_err.to_string().contains("https://"), "{http_err}");
    let cred_err = resolve_login_server_url(&servers_path, "cred_url").expect_err("cred url");
    assert!(
        cred_err.to_string().contains("embedded credentials"),
        "{cred_err}"
    );
    assert_eq!(
        resolve_login_server_url(&servers_path, "https_srv").expect("https"),
        Some("https://reports.example/mcp".to_string())
    );
    assert_eq!(
        resolve_login_server_url(&servers_path, "local_srv").expect("local"),
        Some("http://127.0.0.1:8080/mcp".to_string())
    );
    assert_eq!(
        resolve_login_server_url(&servers_path, "stdio_srv").expect("stdio"),
        None
    );

    fs::write(
        &servers_path,
        json!({ "servers": [{ "name": "arr_http", "url": "http://remote.example/mcp" }] })
            .to_string(),
    )
    .expect("write array servers");
    assert!(resolve_login_server_url(&servers_path, "arr_http").is_err());
}

#[tokio::test]
async fn mcp_remove_uses_hardened_auth_cleanup_and_re_enables_original_url_before_removal() {
    let dir = tempfile::tempdir().expect("tempdir");
    let servers_path = dir.path().join("mcp_servers.json");
    let auth_path = dir.path().join(MCP_AUTH_FILENAME);
    let token = dynamic_token("revert");
    let url_a = "https://reports-a.example/mcp";
    let url_b = "https://reports-b.example/mcp";

    fs::write(
        &servers_path,
        json!({ "reports": { "url": url_a }, "other": { "url": url_b } }).to_string(),
    )
    .expect("write servers");
    store_mcp_auth_token(&auth_path, "reports", &token, Some(url_a)).expect("store reports");
    store_mcp_auth_token(&auth_path, "other", &dynamic_token("other"), Some(url_b))
        .expect("store other");
    assert!(matches!(
        resolve_bound_mcp_auth_token(&auth_path, "reports", url_b).expect("mismatch"),
        McpAuthLookup::UrlMismatch { .. }
    ));
    assert!(matches!(
        resolve_bound_mcp_auth_token(&auth_path, "reports", url_a).expect("reverted"),
        McpAuthLookup::Bound { .. }
    ));

    handle_mcp_remove(dir.path(), Some("reports".into()))
        .await
        .expect("remove reports");
    assert_eq!(
        resolve_bound_mcp_auth_token(&auth_path, "reports", url_a).expect("removed"),
        McpAuthLookup::Missing
    );
    assert!(matches!(
        resolve_bound_mcp_auth_token(&auth_path, "other", url_b).expect("other kept"),
        McpAuthLookup::Bound { .. }
    ));
}

#[tokio::test]
async fn mcp_test_withholds_bearer_for_disabled_server() {
    let dir = tempfile::tempdir().expect("tempdir");
    let servers_path = dir.path().join("mcp_servers.json");
    let auth_path = dir.path().join(MCP_AUTH_FILENAME);
    let token = dynamic_token("disabled");

    let (url, reqs) = spawn_auth_capture_server().await;
    fs::write(
        &servers_path,
        json!({ "reports": { "url": url, "enabled": false } }).to_string(),
    )
    .expect("cfg disabled");
    store_mcp_auth_token(&auth_path, "reports", &token, Some(&url)).expect("bind");
    handle_mcp_test(dir.path(), Some("reports".into()))
        .await
        .expect("probe disabled");
    let seen = captured_lower(&reqs);
    assert!(seen.contains("get /mcp "), "{seen}");
    assert!(
        !seen.contains("authorization:") && !seen.contains(&token),
        "{seen}"
    );
}

#[test]
fn reliquary_yaml_status_reports_missing_error_absent_and_present() {
    let dir = tempfile::tempdir().expect("tempdir");
    let yaml_path = dir.path().join("config.yaml");
    assert_eq!(reliquary_yaml_status(&yaml_path), "no");

    fs::create_dir(&yaml_path).expect("dir as yaml");
    assert_eq!(reliquary_yaml_status(&yaml_path), "error");
    fs::remove_dir(&yaml_path).expect("rmdir");

    fs::write(&yaml_path, "mcp_servers: [unclosed").expect("corrupt yaml");
    assert_eq!(reliquary_yaml_status(&yaml_path), "error");

    fs::write(&yaml_path, "mcp_servers: []\n").expect("empty servers");
    assert_eq!(reliquary_yaml_status(&yaml_path), "no");

    fs::write(
        &yaml_path,
        "mcp_servers:\n  - name: reliquary\n    command: reliquary mcp\n",
    )
    .expect("present reliquary");
    assert_eq!(reliquary_yaml_status(&yaml_path), "yes");
}
