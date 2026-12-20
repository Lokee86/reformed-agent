use super::guard::{
    extract_url_scheme, read_bounded_bytes, read_local_image_data_url,
    resolve_deepest_existing_ancestor, MAX_LOCAL_IMAGE_BYTES,
};
use super::*;
use crate::credential_guard::{CredentialGuard, ProtectedPaths};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const PNG_BYTES: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";

fn build_json_response_of_exact_len(total_bytes: usize) -> (Vec<u8>, usize) {
    let prefix = br#"{"choices":[{"message":{"content":""#;
    let suffix = br#""}}]}"#;
    let pad_len = total_bytes - prefix.len() - suffix.len();
    let mut body = Vec::with_capacity(total_bytes);
    body.extend_from_slice(prefix);
    body.resize(prefix.len() + pad_len, b'a');
    body.extend_from_slice(suffix);
    assert_eq!(body.len(), total_bytes);
    (body, pad_len)
}

async fn spawn_oneshot_json_server(
    bind_addr: &str,
    body: Vec<u8>,
) -> (u16, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind(bind_addr).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        let (mut sock, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .expect("accept timed out")
            .unwrap();
        let mut req_buf = [0u8; 4096];
        let _ = sock.read(&mut req_buf).await;
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = sock.write_all(header.as_bytes()).await;
        let _ = sock.write_all(&body).await;
        let _ = sock.shutdown().await;
    });
    (port, task)
}

async fn send_raw_http_chunks(parts: Vec<Vec<u8>>) -> reqwest::Response {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let _ = sock.set_nodelay(true);
        let mut buf = [0u8; 1024];
        let _ = sock.read(&mut buf).await;
        for part in parts {
            let _ = sock.write_all(&part).await;
            let _ = sock.flush().await;
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    });
    Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .get(format!("http://{addr}/"))
        .send()
        .await
        .unwrap()
}

#[test]
fn vision_size_constants_match_documented_limits() {
    assert_eq!(MAX_VISION_RESPONSE_BYTES, 2_097_152);
    assert_eq!(MAX_LOCAL_IMAGE_BYTES, 20_971_520);
}

#[tokio::test]
async fn vision_analyze_accepts_exact_max_response_and_rejects_max_plus_one() {
    let (exact_body, exact_pad_len) = build_json_response_of_exact_len(MAX_VISION_RESPONSE_BYTES);
    let (exact_port, exact_task) = spawn_oneshot_json_server("127.0.0.1:0", exact_body).await;
    let exact_backend = {
        let _gateway_lock = hermes_config::managed_gateway::test_lock::lock();
        let _lock = crate::test_env::lock_env();
        let _guard = tests::EnvGuard::clear(&["HERMES_CLOUD_ESCALATION"]);
        OpenAiVisionBackend::new(
            "fixture-key".into(),
            format!("http://127.0.0.1:{exact_port}/v1"),
            "m".into(),
        )
    };
    let ok = exact_backend
        .analyze("https://example.com/pic.png", "q")
        .await
        .expect("exact max response must succeed");
    assert_eq!(ok.len(), exact_pad_len);
    exact_task.await.unwrap();

    let (over_body, _) = build_json_response_of_exact_len(MAX_VISION_RESPONSE_BYTES + 1);
    let (over_port, over_task) = spawn_oneshot_json_server("127.0.0.1:0", over_body).await;
    let over_backend = {
        let _gateway_lock = hermes_config::managed_gateway::test_lock::lock();
        let _lock = crate::test_env::lock_env();
        let _guard = tests::EnvGuard::clear(&["HERMES_CLOUD_ESCALATION"]);
        OpenAiVisionBackend::new(
            "fixture-key".into(),
            format!("http://127.0.0.1:{over_port}/v1"),
            "m".into(),
        )
    };
    let err = over_backend
        .analyze("https://example.com/pic.png", "q")
        .await
        .expect_err("max + 1 response must fail");
    assert!(
        err.to_string().contains("exceeded 2097152-byte limit"),
        "{err}"
    );
    over_task.await.unwrap();
}

#[tokio::test]
async fn bounded_response_reader_allows_exact_limit_and_rejects_plus_one() {
    let exact_cl = send_raw_http_chunks(vec![
        b"HTTP/1.1 200 OK\r\nContent-Length: 16\r\n\r\n0123456789abcdef".to_vec(),
    ])
    .await;
    assert_eq!(
        read_bounded_response(exact_cl, 16).await.unwrap(),
        "0123456789abcdef"
    );

    let over_cl = send_raw_http_chunks(vec![
        b"HTTP/1.1 200 OK\r\nContent-Length: 17\r\n\r\n0123456789abcdefg".to_vec(),
    ])
    .await;
    let err = read_bounded_response(over_cl, 16).await.unwrap_err();
    assert!(err.to_string().contains("exceeded 16-byte limit"), "{err}");

    let exact_chunked = send_raw_http_chunks(vec![
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n8\r\n01234567\r\n".to_vec(),
        b"8\r\n89abcdef\r\n0\r\n\r\n".to_vec(),
    ])
    .await;
    assert_eq!(
        read_bounded_response(exact_chunked, 16).await.unwrap(),
        "0123456789abcdef"
    );

    let over_chunked = send_raw_http_chunks(vec![
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n8\r\n01234567\r\n".to_vec(),
        b"9\r\n89abcdefg\r\n0\r\n\r\n".to_vec(),
    ])
    .await;
    let err = read_bounded_response(over_chunked, 16).await.unwrap_err();
    assert!(err.to_string().contains("exceeded 16-byte limit"), "{err}");
}

#[test]
fn resolve_home_dir_uses_env_and_supports_tilde_and_unicode_filenames() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home_primary");
    let profile = tmp.path().join("home_profile");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(home.join("pic.png"), PNG_BYTES).unwrap();
    std::fs::write(home.join("a€.png"), PNG_BYTES).unwrap();

    let _gateway_lock = hermes_config::managed_gateway::test_lock::lock();
    let _lock = crate::test_env::lock_env();
    let _guard = tests::EnvGuard::clear(&["HOME", "USERPROFILE", "HERMES_HOME"]);
    std::env::set_var("HOME", &home);

    let resolved_home = resolve_home_dir();
    assert_eq!(resolved_home.as_deref(), Some(home.as_path()));
    let tilde_val = read_local_image_data_url(
        "~/pic.png",
        resolved_home.as_deref(),
        cfg!(windows),
        MAX_LOCAL_IMAGE_BYTES,
    )
    .expect("tilde image read must succeed");
    assert!(tilde_val["image_url"]["url"]
        .as_str()
        .unwrap()
        .starts_with("data:image/png;base64,"));

    let unicode_val = read_local_image_data_url(
        home.join("a€.png").to_str().unwrap(),
        resolved_home.as_deref(),
        true,
        MAX_LOCAL_IMAGE_BYTES,
    )
    .expect("valid UTF-8 4-byte stem must not panic or fail");
    assert!(unicode_val["image_url"]["url"]
        .as_str()
        .unwrap()
        .starts_with("data:image/png;base64,"));

    std::env::remove_var("HOME");
    std::env::set_var("USERPROFILE", &profile);
    assert_eq!(resolve_home_dir().as_deref(), Some(profile.as_path()));
}

#[test]
fn extract_url_scheme_validates_length_leading_alpha_and_allowed_bytes() {
    for (input, expected) in [
        ("ab:rest", Some("ab")),
        ("http://example.com", Some("http")),
        ("HTTPS://example.com", Some("HTTPS")),
        ("coap+tcp-1.0://host", Some("coap+tcp-1.0")),
        ("no-colon", None),
        (":rest", None),
        ("a:rest", None),
        (r"C:\pic.png", None),
        ("1a:rest", None),
        ("+a:rest", None),
        ("-a:rest", None),
        (".a:rest", None),
        ("ab_c:rest", None),
        ("a/b:rest", None),
        ("a€:rest", None),
        ("ab c:rest", None),
    ] {
        assert_eq!(extract_url_scheme(input), expected, "input={input:?}");
    }
}

#[test]
fn resolve_deepest_existing_ancestor_resolves_symlinked_and_protected_ancestors() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let ssh = home.join(".ssh");
    let hermes_home = home.join(".reformed-agent");
    let work = tmp.path().join("work");
    std::fs::create_dir_all(&ssh).unwrap();
    std::fs::create_dir_all(&hermes_home).unwrap();
    std::fs::create_dir_all(&work).unwrap();

    let alias = work.join("ssh_alias");
    local_security_tests::create_dir_link(&ssh, &alias);

    let missing_via_link = alias.join("nested").join("secret.png");
    let resolved = resolve_deepest_existing_ancestor(&missing_via_link)
        .expect("existing symlinked ancestor must resolve");
    let expected = std::fs::canonicalize(&ssh)
        .unwrap()
        .join("nested")
        .join("secret.png");
    assert_eq!(resolved, expected);
    assert!(ProtectedPaths::with_roots(Some(&home), Some(&hermes_home)).contains(&resolved));
    assert!(CredentialGuard::new().check_read_access(&resolved).is_err());

    let missing_plain = work.join("missing_sub").join("pic.png");
    let plain_resolved = resolve_deepest_existing_ancestor(&missing_plain)
        .expect("existing plain ancestor must resolve");
    assert_eq!(
        plain_resolved,
        std::fs::canonicalize(&work)
            .unwrap()
            .join("missing_sub")
            .join("pic.png")
    );
}

#[test]
fn local_image_readers_allow_exact_byte_limit_and_reject_plus_one() {
    let limit = PNG_BYTES.len() as u64;
    let mut plus_one = PNG_BYTES.to_vec();
    plus_one.push(0);

    assert_eq!(
        read_bounded_bytes(std::io::Cursor::new(PNG_BYTES), limit, "exact.png").unwrap(),
        PNG_BYTES
    );
    let err = read_bounded_bytes(std::io::Cursor::new(&plus_one), limit, "over.png").unwrap_err();
    assert!(
        err.to_string()
            .contains(&format!("exceeds {limit}-byte limit")),
        "{err}"
    );

    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let exact_file = tmp.path().join("exact.png");
    let over_file = tmp.path().join("over.png");
    std::fs::write(&exact_file, PNG_BYTES).unwrap();
    std::fs::write(&over_file, &plus_one).unwrap();

    let ok_val = read_local_image_data_url(
        exact_file.to_str().unwrap(),
        Some(&home),
        cfg!(windows),
        limit,
    )
    .expect("exact-limit local image must succeed");
    assert!(ok_val["image_url"]["url"]
        .as_str()
        .unwrap()
        .starts_with("data:image/png;base64,"));

    let over_err = read_local_image_data_url(
        over_file.to_str().unwrap(),
        Some(&home),
        cfg!(windows),
        limit,
    )
    .expect_err("limit + 1 local image must fail");
    assert!(
        over_err
            .to_string()
            .contains(&format!("exceeds {limit}-byte limit")),
        "{over_err}"
    );
}

#[tokio::test]
async fn localhost_vision_client_connects_to_ipv4_and_ipv6_loopback_servers() {
    let v4_body = br#"{"choices":[{"message":{"content":"v4 ok"}}]}"#.to_vec();
    let (v4_port, v4_task) = spawn_oneshot_json_server("127.0.0.1:0", v4_body).await;
    let v4_backend = {
        let _gateway_lock = hermes_config::managed_gateway::test_lock::lock();
        let _lock = crate::test_env::lock_env();
        let _guard = tests::EnvGuard::clear(&["HERMES_CLOUD_ESCALATION"]);
        OpenAiVisionBackend::new(
            "fixture-key".into(),
            format!("http://localhost:{v4_port}/v1"),
            "m".into(),
        )
    };
    assert_eq!(
        v4_backend
            .analyze("https://example.com/pic.png", "q")
            .await
            .unwrap(),
        "v4 ok"
    );
    v4_task.await.unwrap();

    let v6_body = br#"{"choices":[{"message":{"content":"v6 ok"}}]}"#.to_vec();
    let (v6_port, v6_task) = spawn_oneshot_json_server("[::1]:0", v6_body).await;
    let v6_backend = {
        let _gateway_lock = hermes_config::managed_gateway::test_lock::lock();
        let _lock = crate::test_env::lock_env();
        let _guard = tests::EnvGuard::clear(&["HERMES_CLOUD_ESCALATION"]);
        OpenAiVisionBackend::new(
            "fixture-key".into(),
            format!("http://localhost:{v6_port}/v1"),
            "m".into(),
        )
    };
    assert_eq!(
        v6_backend
            .analyze("https://example.com/pic.png", "q")
            .await
            .unwrap(),
        "v6 ok"
    );
    v6_task.await.unwrap();
}
