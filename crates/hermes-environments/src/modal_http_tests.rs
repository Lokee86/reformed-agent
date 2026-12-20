use std::collections::BTreeMap;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

use super::{
    build_endpoint_url, build_request, request_timeout, validate_final_url, validate_root_url,
    ModalHttpClient, ModalRequestSpec, TIMEOUT_BUFFER_SECS,
};
use crate::modal::{GpuType, ModalBackend};
use hermes_core::{AgentError, TerminalBackend};
use reqwest::{Method, Url};

pub(crate) struct CapturedRequest {
    pub(crate) method: String,
    pub(crate) target: String,
    pub(crate) headers: BTreeMap<String, String>,
    pub(crate) body: Vec<u8>,
}

async fn read_request(stream: &mut BufReader<TcpStream>) -> CapturedRequest {
    let mut line = String::new();
    stream.read_line(&mut line).await.unwrap();
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap().to_owned();
    let target = parts.next().unwrap().to_owned();
    let mut headers = BTreeMap::new();
    loop {
        line.clear();
        assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        let (name, value) = line.split_once(':').unwrap();
        headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
    }
    let len = headers
        .get("content-length")
        .map_or(0, |raw| raw.parse().unwrap());
    let mut body = vec![0; len];
    stream.read_exact(&mut body).await.unwrap();
    CapturedRequest {
        method,
        target,
        headers,
        body,
    }
}

pub(crate) async fn serve_once(
    listener: &TcpListener,
    status: &str,
    extra_headers: &str,
    body: &str,
) -> CapturedRequest {
    timeout(Duration::from_secs(5), async {
        let (socket, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(socket);
        let req = read_request(&mut stream).await;
        let reply = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{extra_headers}Connection: close\r\n\r\n{body}",
            body.len()
        );
        stream.get_mut().write_all(reply.as_bytes()).await.unwrap();
        req
    })
    .await
    .expect("stub request deadline")
}

pub(crate) async fn serve_stalled(
    listener: &TcpListener,
    status_and_partial: Option<(&str, &str)>,
) -> CapturedRequest {
    timeout(Duration::from_secs(5), async {
        let (socket, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(socket);
        let req = read_request(&mut stream).await;
        if let Some((status, partial)) = status_and_partial {
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{partial}",
                partial.len() + 64
            );
            stream.get_mut().write_all(head.as_bytes()).await.unwrap();
            stream.get_mut().flush().await.unwrap();
        }
        let mut wait_close = [0u8; 1];
        let _ = timeout(Duration::from_secs(2), stream.read(&mut wait_close)).await;
        req
    })
    .await
    .expect("stalled stub deadline")
}

pub(crate) async fn serve_truncated_eof(
    listener: &TcpListener,
    status: &str,
    partial: &str,
) -> CapturedRequest {
    timeout(Duration::from_secs(5), async {
        let (socket, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(socket);
        let req = read_request(&mut stream).await;
        let head = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{partial}",
            partial.len() + 64
        );
        stream.get_mut().write_all(head.as_bytes()).await.unwrap();
        stream.get_mut().flush().await.unwrap();
        req
    })
    .await
    .expect("truncated stub deadline")
}

pub(crate) async fn assert_no_request(listener: &TcpListener) {
    assert!(
        timeout(Duration::from_millis(150), listener.accept())
            .await
            .is_err(),
        "unexpected HTTP request arrived at listener"
    );
}

pub(crate) fn url_with_userinfo(scheme: &str, user: &str, pass: &str, rest: &str) -> String {
    let mut out = format!("{scheme}://");
    out.push_str(user);
    if !pass.is_empty() {
        out.push(':');
        out.push_str(pass);
    }
    out.push('@');
    out.push_str(rest);
    out
}

fn bare_at_url(prefix: &str, suffix: &str) -> String {
    let mut out = prefix.to_string();
    out.push('@');
    out.push_str(suffix);
    out
}

#[test]
fn validates_configured_roots_and_prefixes() {
    for valid in [
        "https://api.modal.com",
        "HTTPS://api.modal.com",
        "https://gw.example.com/proxy/modal/",
        "http://localhost:8080/prefix",
        "http://LOCALHOST:8080",
        "http://127.0.0.1:9000/gw",
        "http://[::1]:9000/gw",
    ] {
        assert!(validate_root_url(valid).is_ok(), "{valid}");
    }
    let invalid = [
        "".to_string(),
        "not-a-url".into(),
        "https://api.modal.com:notaport".into(),
        "https://api.modal.com/a\tb".into(),
        "https://api.modal.com\\other".into(),
        bare_at_url("https:///", "gateway.example"),
        bare_at_url("https:/", "api.modal.com/tenant/%2e%2e/foo://bar"),
        "https://gw.example.com/tenant/%2e%2e/other".into(),
        "https://gw.example.com/tenant/../other".into(),
        "https://gw.example.com/tenant/./other".into(),
        "https://gw.example.com/tenant/%2E/other".into(),
        "https://gw.example.com/tenant/.%2e/other".into(),
        "https://gw.example.com/tenant/%2e./other".into(),
        "http://api.modal.com".into(),
        "http://sub.localhost:8080".into(),
        "http://localhost.:8080".into(),
        "http://0.0.0.0:8080".into(),
        "http://169.254.169.254".into(),
        "http://[::ffff:127.0.0.1]:8080".into(),
        "ftp://127.0.0.1:8080".into(),
        url_with_userinfo("https", "", "", "api.modal.com"),
        url_with_userinfo("https", "user", "", "api.modal.com"),
        url_with_userinfo("https", "user", "pass", "api.modal.com"),
        url_with_userinfo("http", "", "pass", "127.0.0.1:8080"),
        "https://api.modal.com?q=1".into(),
        "https://api.modal.com#frag".into(),
    ];
    assert!(invalid
        .iter()
        .all(|u| matches!(validate_root_url(u), Err(AgentError::Config(_)))));
}

#[test]
fn rejects_invalid_segments_and_origin_changes() {
    let joined = build_endpoint_url(
        "https://gw.example.com/tenant/a/",
        &["v1", "workspaces"],
        &[],
    )
    .unwrap();
    assert_eq!(
        joined.as_str(),
        "https://gw.example.com/tenant/a/v1/workspaces"
    );
    for bad_seg in [
        "", ".", "..", ".\t.", "ws\n1", "%2e", "%2E%2e", ".%2e", "%2e.", "a/b", "a\\b", "a?b",
        "a#b",
    ] {
        let res = build_endpoint_url("https://api.modal.com", &["v1", bad_seg], &[]);
        assert!(matches!(res, Err(AgentError::Config(_))), "{bad_seg}");
    }
    let root = Url::parse("https://api.modal.com").unwrap();
    for changed in [
        "https://evil.example/v1/execute".to_string(),
        "https://api.modal.com:8443/v1/execute".into(),
        "http://127.0.0.1/v1/execute".into(),
        "ftp://api.modal.com/v1/execute".into(),
        url_with_userinfo("https", "user", "", "api.modal.com/v1/execute"),
        url_with_userinfo("https", "", "pass", "api.modal.com/v1/execute"),
    ] {
        let candidate = Url::parse(&changed).unwrap();
        assert!(matches!(
            validate_final_url(&root, &candidate),
            Err(AgentError::Config(_))
        ));
    }
}

#[test]
fn builds_https_request_and_saturates_timeout() {
    let built = build_request(
        &ModalHttpClient::new(),
        &ModalRequestSpec {
            method: Method::POST,
            root: "https://api.modal.com",
            segments: &["v1", "execute"],
            query: &[],
            bearer: Some("tok"),
            timeout: request_timeout(5),
        },
    )
    .unwrap()
    .build()
    .unwrap();
    assert_eq!(built.url().as_str(), "https://api.modal.com/v1/execute");
    assert_eq!(request_timeout(0), Duration::from_secs(TIMEOUT_BUFFER_SECS));
    assert_eq!(request_timeout(u64::MAX), Duration::from_secs(u64::MAX));
}

#[tokio::test]
async fn modal_backend_executes_with_prefix_bearer_and_truncation() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = format!("http://{}/gw/modal/", listener.local_addr().unwrap());
    let backend = ModalBackend::new(Some("demo".into()), Some("modal-tok".into()), 20, 10)
        .with_gpu(GpuType::T4)
        .with_api_root_for_test(root);
    let server = tokio::spawn(async move {
        let body = r#"{"exit_code":0,"stdout":"0123456789extra","stderr":"err"}"#;
        serve_once(&listener, "200 OK", "", body).await
    });

    let out = backend
        .execute_command("echo hi", Some(5), Some("/work"), false, false)
        .await
        .unwrap();
    assert_eq!(
        (out.exit_code, out.stdout.as_str(), out.stderr.as_str()),
        (0, "0123456789", "err")
    );
    let req = server.await.unwrap();
    assert_eq!(req.headers["authorization"], "Bearer modal-tok");
    assert_eq!(
        (req.method.as_str(), req.target.as_str()),
        ("POST", "/gw/modal/v1/execute")
    );
    let exec_body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
    assert_eq!(
        (exec_body["command"].as_str(), exec_body["timeout"].as_u64()),
        (Some("echo hi"), Some(5))
    );
}

#[tokio::test]
async fn modal_backend_handles_file_operations_and_prefix() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = format!("http://{}/gw/modal/", listener.local_addr().unwrap());
    let backend = ModalBackend::new(Some("demo".into()), Some("modal-tok".into()), 20, 64)
        .with_api_root_for_test(root);
    let server = tokio::spawn(async move {
        let mut reqs = Vec::new();
        for (status, body) in [
            ("200 OK", r#"{"content":"hello world"}"#),
            ("200 OK", "{}"),
            ("200 OK", r#"{"exists":true}"#),
            ("404 Not Found", "{}"),
        ] {
            reqs.push(serve_once(&listener, status, "", body).await);
        }
        reqs
    });

    assert_eq!(
        backend
            .read_file("/a b&c.txt", Some(1), Some(4))
            .await
            .unwrap(),
        "hello world"
    );
    backend.write_file("/a.txt", "payload").await.unwrap();
    assert!(backend.file_exists("/a.txt").await.unwrap());
    assert!(!backend.file_exists("/missing.txt").await.unwrap());

    let reqs = server.await.unwrap();
    assert!(reqs
        .iter()
        .all(|r| r.headers["authorization"] == "Bearer modal-tok"
            && r.target.starts_with("/gw/modal/v1/")));
    assert!(reqs[0].method == "GET" && reqs[0].target.contains("path=%2Fa+b%26c.txt"));
    assert_eq!(
        (reqs[1].method.as_str(), reqs[2].method.as_str()),
        ("PUT", "GET")
    );
}

pub(crate) struct EnvGuard {
    key: &'static str,
    previous: Option<std::ffi::OsString>,
}

impl EnvGuard {
    pub(crate) fn set(key: &'static str, value: Option<&str>) -> Self {
        let previous = std::env::var_os(key);
        match value {
            Some(v) => std::env::set_var(key, v),
            None => std::env::remove_var(key),
        }
        Self { key, previous }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match &self.previous {
            Some(v) => std::env::set_var(self.key, v),
            None => std::env::remove_var(self.key),
        }
    }
}

fn backend_without_token(root: String) -> ModalBackend {
    let _env_lock = hermes_config::managed_gateway::test_lock::lock();
    let _outer = EnvGuard::set("MODAL_API_TOKEN", Some("env-tok"));
    let _inner = EnvGuard::set("MODAL_API_TOKEN", None);
    ModalBackend::new(Some("demo".into()), None, 20, 64).with_api_root_for_test(root)
}

#[tokio::test]
async fn modal_backend_reports_errors_invalid_json_and_omits_absent_bearer() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend = backend_without_token(format!("http://{}", listener.local_addr().unwrap()));
    let server = tokio::spawn(async move {
        let mut reqs = Vec::new();
        for (status, body) in [
            ("500 Internal Server Error", "exec-fail"),
            ("200 OK", "not-json"),
            ("500 Internal Server Error", "read-fail"),
            ("200 OK", "not-json"),
            ("500 Internal Server Error", "write-fail"),
            ("500 Internal Server Error", "exists-fail"),
            ("200 OK", "not-json"),
        ] {
            reqs.push(serve_once(&listener, status, "", body).await);
        }
        reqs
    });

    for res in [
        backend
            .execute_command("x", None, None, false, false)
            .await
            .map(|_| ()),
        backend
            .execute_command("x", None, None, false, false)
            .await
            .map(|_| ()),
        backend.read_file("/f", None, None).await.map(|_| ()),
        backend.read_file("/f", None, None).await.map(|_| ()),
        backend.write_file("/f", "v").await,
        backend.file_exists("/f").await.map(|_| ()),
        backend.file_exists("/f").await.map(|_| ()),
    ] {
        assert!(matches!(res, Err(AgentError::Io(_))));
    }
    let reqs = server.await.unwrap();
    assert!(reqs
        .iter()
        .all(|req| !req.headers.contains_key("authorization")));
}

#[tokio::test]
async fn modal_backend_blocks_same_and_cross_origin_redirects() {
    let primary = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let foreign = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = format!("http://{}", primary.local_addr().unwrap());
    let foreign_loc = format!(
        "Location: http://{}/steal\r\n",
        foreign.local_addr().unwrap()
    );
    let backend = ModalBackend::new(Some("demo".into()), Some("secret-tok".into()), 20, 64)
        .with_api_root_for_test(root);
    let server = tokio::spawn(async move {
        serve_once(
            &primary,
            "307 Temporary Redirect",
            "Location: /v1/other\r\n",
            "",
        )
        .await;
        serve_once(&primary, "308 Permanent Redirect", &foreign_loc, "").await;
        serve_once(&primary, "302 Found", &foreign_loc, "").await;
        serve_once(&primary, "307 Temporary Redirect", &foreign_loc, "").await;
        assert_no_request(&primary).await;
    });

    let e1 = backend
        .execute_command("ls", None, None, false, false)
        .await
        .unwrap_err();
    let e2 = backend.read_file("/a", None, None).await.unwrap_err();
    let e3 = backend.write_file("/a", "x").await.unwrap_err();
    let e4 = backend.file_exists("/a").await.unwrap_err();
    for (err, code) in [(e1, "307"), (e2, "308"), (e3, "302"), (e4, "307")] {
        assert!(err.to_string().contains(code), "{err}");
    }
    server.await.unwrap();
    assert_no_request(&foreign).await;
}

#[tokio::test]
async fn modal_backend_rejects_invalid_root_and_handles_timeout_overflow() {
    let bad = ModalBackend::new(Some("demo".into()), Some("tok".into()), 20, 64)
        .with_api_root_for_test("http://api.modal.com");
    for res in [
        bad.execute_command("ls", None, None, false, false)
            .await
            .map(|_| ()),
        bad.read_file("/a", None, None).await.map(|_| ()),
        bad.write_file("/a", "x").await,
        bad.file_exists("/a").await.map(|_| ()),
    ] {
        assert!(matches!(res, Err(AgentError::Config(_))));
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend = ModalBackend::new(Some("demo".into()), Some("tok".into()), u64::MAX, 64)
        .with_api_root_for_test(format!("http://{}", listener.local_addr().unwrap()));
    let server = tokio::spawn(async move {
        serve_once(
            &listener,
            "200 OK",
            "",
            r#"{"exit_code":0,"stdout":"ok","stderr":""}"#,
        )
        .await
    });
    let ok = backend
        .execute_command("echo ok", Some(u64::MAX), None, false, false)
        .await
        .unwrap();
    assert_eq!(ok.stdout, "ok");
    server.await.unwrap();
}

#[tokio::test]
async fn modal_backend_classifies_stalled_headers_and_bodies_as_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend = ModalBackend::new(Some("demo".into()), Some("tok".into()), 20, 64)
        .with_api_root_for_test(format!("http://{}", listener.local_addr().unwrap()))
        .with_request_timeout_for_test(Duration::from_millis(120));
    let server = tokio::spawn(async move {
        serve_stalled(&listener, Some(("200 OK", r#"{"exit_code":0,"#))).await;
        serve_stalled(&listener, Some(("500 Internal Server Error", "partial"))).await;
        serve_stalled(&listener, None).await;
        serve_stalled(&listener, Some(("200 OK", r#"{"exists":"#))).await;
    });

    for res in [
        backend
            .execute_command("x", None, None, false, false)
            .await
            .map(|_| ()),
        backend.read_file("/a", None, None).await.map(|_| ()),
        backend.write_file("/a", "x").await,
        backend.file_exists("/a").await.map(|_| ()),
    ] {
        assert!(matches!(res, Err(AgentError::Timeout(_))));
    }
    server.await.unwrap();
}
