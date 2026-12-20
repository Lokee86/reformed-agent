use std::time::Duration;

use reqwest::Url;
use tokio::net::TcpListener;

use super::ManagedModalBackend;
use crate::modal::ModalBackend;
use crate::modal_http::tests::{
    assert_no_request, serve_once, serve_stalled, serve_truncated_eof, url_with_userinfo, EnvGuard,
};
use crate::modal_http::ModalHttpClient;
use hermes_config::managed_gateway::ManagedToolGatewayConfig;
use hermes_core::{AgentError, TerminalBackend};

fn managed_backend(origin: impl Into<String>, token: &str) -> ManagedModalBackend {
    ManagedModalBackend::from_managed(&ManagedToolGatewayConfig {
        vendor: "modal".into(),
        gateway_origin: origin.into(),
        nous_user_token: token.into(),
        managed_mode: true,
    })
}

async fn run_lifecycle_check(
    mut backend: ManagedModalBackend,
    listener: TcpListener,
    prefix: &str,
    bearer: &str,
) {
    let server = tokio::spawn(async move {
        let r1 = serve_once(&listener, "200 OK", "", r#"{"id":"ws-42"}"#).await;
        let exec = r#"{"exit_code":0,"stdout":"done","stderr":""}"#;
        let r2 = serve_once(&listener, "200 OK", "", exec).await;
        let r3 = serve_once(&listener, "204 No Content", "", "").await;
        assert_no_request(&listener).await;
        [r1, r2, r3]
    });

    assert_eq!(backend.ensure_workspace().await.unwrap(), "ws-42");
    assert_eq!(backend.ensure_workspace().await.unwrap(), "ws-42");
    let out = backend
        .execute_command("echo done", Some(5), Some("/work"), false, false)
        .await
        .unwrap();
    assert_eq!((out.exit_code, out.stdout.as_str()), (0, "done"));
    backend.destroy_workspace().await.unwrap();
    backend.destroy_workspace().await.unwrap();

    let expected = [
        ("POST", format!("{prefix}/v1/workspaces")),
        ("POST", format!("{prefix}/v1/execute")),
        ("DELETE", format!("{prefix}/v1/workspaces/ws-42")),
    ];
    for (req, (method, path)) in server.await.unwrap().iter().zip(expected) {
        assert_eq!(req.headers["authorization"], format!("Bearer {bearer}"));
        assert_eq!(
            (req.method.as_str(), req.target.as_str()),
            (method, path.as_str())
        );
    }
}

#[tokio::test]
async fn direct_and_managed_transports_run_lifecycle_with_prefix_and_bearer_separation() {
    let direct_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let direct_origin = format!("http://{}", direct_listener.local_addr().unwrap());
    let direct = ManagedModalBackend::new("direct-secret")
        .with_gpu("A10G")
        .with_direct_root_for_test(direct_origin);
    run_lifecycle_check(direct, direct_listener, "", "direct-secret").await;

    let managed_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let managed_origin = format!(
        "http://{}/proxy/modal/",
        managed_listener.local_addr().unwrap()
    );
    let managed = managed_backend(managed_origin, "nous-secret");
    run_lifecycle_check(managed, managed_listener, "/proxy/modal", "nous-secret").await;
}

#[tokio::test]
async fn managed_modal_blocks_redirects_and_preserves_delete_non_2xx_warning_contract() {
    let primary = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let foreign = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}/gw", primary.local_addr().unwrap());
    let foreign_loc = format!(
        "Location: http://{}/steal\r\n",
        foreign.local_addr().unwrap()
    );
    let mut backend = managed_backend(&origin, "nous-secret");

    let server = tokio::spawn(async move {
        serve_once(
            &primary,
            "307 Temporary Redirect",
            "Location: /gw/other\r\n",
            "",
        )
        .await;
        serve_once(&primary, "308 Permanent Redirect", &foreign_loc, "").await;
        serve_once(&primary, "500 Internal Server Error", "", "gone").await;
        serve_once(&primary, "307 Temporary Redirect", &foreign_loc, "").await;
        assert_no_request(&primary).await;
    });

    let e_create = backend.ensure_workspace().await.unwrap_err();
    assert!(e_create.to_string().contains("307"), "{e_create}");

    backend.workspace_id = Some("ws-1".into());
    let e_exec = backend
        .execute_command("ls", None, None, false, false)
        .await
        .unwrap_err();
    assert!(e_exec.to_string().contains("308"), "{e_exec}");

    backend.destroy_workspace().await.unwrap();
    assert!(backend.workspace_id().is_none());

    backend.workspace_id = Some("ws-2".into());
    backend.destroy_workspace().await.unwrap();
    assert!(backend.workspace_id().is_none());

    server.await.unwrap();
    assert_no_request(&foreign).await;
}

#[tokio::test]
async fn managed_modal_rejects_invalid_roots_and_traversal_ids_before_network() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let valid_origin = format!("http://{}", listener.local_addr().unwrap());

    for bad_root in [
        "http://modal.example.com".to_string(),
        url_with_userinfo("https", "user", "pass", "modal.example.com"),
        "http://0.0.0.0:8080".into(),
        "https://modal.example.com?leak=1".into(),
    ] {
        let mut backend = managed_backend(&bad_root, "secret");
        assert!(matches!(
            backend.ensure_workspace().await,
            Err(AgentError::Config(_))
        ));
        backend.workspace_id = Some("ws-1".into());
        assert!(matches!(
            backend
                .execute_command("ls", None, None, false, false)
                .await,
            Err(AgentError::Config(_))
        ));
        assert!(matches!(
            backend.destroy_workspace().await,
            Err(AgentError::Config(_))
        ));
        assert_eq!(backend.workspace_id(), Some("ws-1"));
    }

    let mut traversal = managed_backend(&valid_origin, "secret");
    for bad_id in ["../admin", ".\t.", "ws/escape", "%2e%2e", "."] {
        traversal.workspace_id = Some(bad_id.into());
        assert!(matches!(
            traversal.destroy_workspace().await,
            Err(AgentError::Config(_))
        ));
    }
    assert_no_request(&listener).await;
}

#[tokio::test]
async fn ensure_workspace_rejects_invalid_returned_ids_without_poisoning_state() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let mut backend = managed_backend(&origin, "tok");
    let server = tokio::spawn(async move {
        serve_once(&listener, "200 OK", "", r#"{"id":".\t."}"#).await;
        serve_once(&listener, "200 OK", "", r#"{"id":"a/b"}"#).await;
        serve_once(&listener, "200 OK", "", r#"{"id":"ws-clean"}"#).await;
    });

    assert!(matches!(
        backend.ensure_workspace().await,
        Err(AgentError::Config(_))
    ));
    assert!(backend.workspace_id().is_none());
    assert!(matches!(
        backend.ensure_workspace().await,
        Err(AgentError::Config(_))
    ));
    assert!(backend.workspace_id().is_none());
    assert_eq!(backend.ensure_workspace().await.unwrap(), "ws-clean");
    server.await.unwrap();
}

#[tokio::test]
async fn truncated_error_body_eof_preserves_http_status_and_delete_warning_contract() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let mut managed = managed_backend(&origin, "tok");
    managed.workspace_id = Some("ws-eof".into());
    let direct_modal = ModalBackend::new(Some("demo".into()), Some("tok".into()), 20, 64)
        .with_api_root_for_test(&origin);
    let server = tokio::spawn(async move {
        serve_truncated_eof(&listener, "500 Internal Server Error", "partial").await;
        serve_truncated_eof(&listener, "500 Internal Server Error", "partial").await;
        serve_truncated_eof(&listener, "500 Internal Server Error", "partial").await;
    });

    let err = managed
        .execute_command("ls", None, None, false, false)
        .await
        .unwrap_err();
    assert!(
        matches!(err, AgentError::Io(_)) && err.to_string().contains("500"),
        "{err}"
    );
    managed.destroy_workspace().await.unwrap();
    assert!(managed.workspace_id().is_none());

    let modal_err = direct_modal
        .execute_command("ls", None, None, false, false)
        .await
        .unwrap_err();
    assert!(
        matches!(modal_err, AgentError::Io(_)) && modal_err.to_string().contains("500"),
        "{modal_err}"
    );
    server.await.unwrap();
}

fn build_clients_under_proxy(
    proxy_url: &str,
    target_url: &str,
) -> (ModalBackend, ManagedModalBackend, ModalHttpClient) {
    let _lock = hermes_config::managed_gateway::test_lock::lock();
    let _g1 = EnvGuard::set("HTTP_PROXY", Some(proxy_url));
    let _g2 = EnvGuard::set("http_proxy", Some(proxy_url));
    let _g3 = EnvGuard::set("HTTPS_PROXY", Some(proxy_url));
    let _g4 = EnvGuard::set("https_proxy", Some(proxy_url));
    let _g5 = EnvGuard::set("NO_PROXY", Some(""));
    let _g6 = EnvGuard::set("no_proxy", Some(""));
    let modal = ModalBackend::new(Some("demo".into()), Some("m-tok".into()), 20, 64)
        .with_api_root_for_test(target_url);
    let managed = managed_backend(target_url, "n-tok");
    (modal, managed, ModalHttpClient::new())
}

#[tokio::test]
async fn loopback_http_bypasses_http_proxy_while_https_retains_proxy_support() {
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
    let target_url = format!("http://{}", target.local_addr().unwrap());
    let (modal, mut managed, raw_client) = build_clients_under_proxy(&proxy_url, &target_url);

    let target_task = tokio::spawn(async move {
        let exec = r#"{"exit_code":0,"stdout":"ok","stderr":""}"#;
        serve_once(&target, "200 OK", "", exec).await;
        serve_once(&target, "200 OK", "", r#"{"id":"ws-direct"}"#).await;
    });
    let out = modal
        .execute_command("echo ok", None, None, false, false)
        .await
        .unwrap();
    assert_eq!(out.stdout, "ok");
    assert_eq!(managed.ensure_workspace().await.unwrap(), "ws-direct");
    target_task.await.unwrap();
    assert_no_request(&proxy).await;

    let proxy_task =
        tokio::spawn(async move { serve_once(&proxy, "502 Bad Gateway", "", "").await });
    let https_url = Url::parse("https://modal.invalid/v1/workspaces").unwrap();
    assert!(raw_client
        .for_url(&https_url)
        .get(https_url)
        .send()
        .await
        .is_err());
    let connect = proxy_task.await.unwrap();
    assert_eq!(
        (connect.method.as_str(), connect.target.as_str()),
        ("CONNECT", "modal.invalid:443")
    );
}

#[tokio::test]
async fn managed_modal_handles_timeout_overflow() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let mut overflow = managed_backend(&origin, "tok").with_timeout(u64::MAX);
    let server = tokio::spawn(async move {
        serve_once(&listener, "200 OK", "", r#"{"id":"ws-max"}"#).await;
        let exec = r#"{"exit_code":0,"stdout":"max","stderr":""}"#;
        serve_once(&listener, "200 OK", "", exec).await;
        serve_once(&listener, "200 OK", "", "{}").await;
    });

    assert_eq!(overflow.ensure_workspace().await.unwrap(), "ws-max");
    let out = overflow
        .execute_command("echo max", Some(u64::MAX), None, false, false)
        .await
        .unwrap();
    assert_eq!(out.stdout, "max");
    overflow.destroy_workspace().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn managed_modal_reports_http_and_parse_errors() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let mut failing = managed_backend(&origin, "tok");
    let server = tokio::spawn(async move {
        for (status, body) in [
            ("500 Internal Server Error", "create-err"),
            ("200 OK", "bad-json"),
            ("500 Internal Server Error", "exec-err"),
            ("200 OK", "bad-json"),
        ] {
            serve_once(&listener, status, "", body).await;
        }
    });

    assert!(matches!(
        failing.ensure_workspace().await,
        Err(AgentError::Io(_))
    ));
    assert!(matches!(
        failing.ensure_workspace().await,
        Err(AgentError::Io(_))
    ));
    failing.workspace_id = Some("ws-1".into());
    for _ in 0..2 {
        let res = failing
            .execute_command("ls", None, None, false, false)
            .await;
        assert!(matches!(res, Err(AgentError::Io(_))));
    }
    server.await.unwrap();
}

#[tokio::test]
async fn managed_modal_classifies_stalled_headers_and_bodies_as_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let mut stalled =
        managed_backend(&origin, "tok").with_request_timeout_for_test(Duration::from_millis(120));

    let server = tokio::spawn(async move {
        serve_stalled(&listener, None).await;
        serve_stalled(&listener, Some(("200 OK", r#"{"exit_code":0,"#))).await;
        serve_stalled(&listener, Some(("500 Internal Server Error", "partial"))).await;
    });

    assert!(matches!(
        stalled.ensure_workspace().await,
        Err(AgentError::Timeout(_))
    ));
    stalled.workspace_id = Some("ws-1".into());
    assert!(matches!(
        stalled
            .execute_command("ls", None, None, false, false)
            .await,
        Err(AgentError::Timeout(_))
    ));
    assert!(matches!(
        stalled.destroy_workspace().await,
        Err(AgentError::Timeout(_))
    ));
    server.await.unwrap();
}
