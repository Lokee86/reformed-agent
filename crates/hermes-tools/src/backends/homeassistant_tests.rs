use std::sync::atomic::Ordering;
use std::time::Duration;

use wiremock::matchers::{body_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::super::delegation::tests::{
    run_proxy_subprocess, spawn_non_tls_once, spawn_proxy_trap_server, spawn_raw_http_once,
    spawn_stalled_server,
};
use super::*;

const HA_PROXY_CHILD_ENV: &str = "HERMES_HA_BACKEND_PROXY_CHILD";
const HA_PROXY_DONE_MARKER: &str = "HA_BACKEND_PROXY_CHILD_OK";

fn loopback_backend(server: &MockServer) -> HaRestBackend {
    HaRestBackend::new(format!("{}/", server.uri()), "ha-fixture".into())
}

async fn mount_discovery_mocks(server: &MockServer, temperature: &Value, sensor_services: &Value) {
    Mock::given(method("GET"))
        .and(path("/api/states"))
        .and(header("authorization", "Bearer ha-fixture"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            temperature.clone(),
            {"entity_id": "light.fixture", "state": "off"},
        ])))
        .expect(2)
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/states/sensor.temperature"))
        .and(header("authorization", "Bearer ha-fixture"))
        .respond_with(ResponseTemplate::new(200).set_body_json(temperature))
        .expect(1)
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/services"))
        .and(header("authorization", "Bearer ha-fixture"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            sensor_services.clone(),
            {"domain": "light", "services": {"inspect": {}}},
        ])))
        .expect(2)
        .mount(server)
        .await;
}

#[tokio::test]
async fn loopback_discovery_filters_states_and_services_without_changing_them() {
    let server = MockServer::start().await;
    let backend = loopback_backend(&server);
    let temperature = json!({
        "entity_id": "sensor.temperature",
        "state": "21",
        "attributes": {"friendly_name": "Temperature", "unit_of_measurement": "°C"},
    });
    let sensor_services = json!({"domain": "sensor", "services": {"refresh": {}}});
    mount_discovery_mocks(&server, &temperature, &sensor_services).await;

    let all: Value = serde_json::from_str(&backend.list_entities(None).await.unwrap()).unwrap();
    assert_eq!(all["total"], 2);
    assert_eq!(all["entities"][1]["friendly_name"], "");
    let sensors: Value =
        serde_json::from_str(&backend.list_entities(Some("sensor")).await.unwrap()).unwrap();
    assert_eq!(
        sensors,
        json!({
            "entities": [{"entity_id": "sensor.temperature", "state": "21", "friendly_name": "Temperature"}],
            "total": 1,
        })
    );
    let detail = backend.get_state("sensor.temperature").await.unwrap();
    assert_eq!(serde_json::from_str::<Value>(&detail).unwrap(), temperature);
    let filtered = backend.list_services(Some("sensor")).await.unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&filtered).unwrap(),
        json!({"services": [sensor_services], "total": 1})
    );
    let all_services: Value =
        serde_json::from_str(&backend.list_services(None).await.unwrap()).unwrap();
    assert_eq!(all_services["total"], 2);
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 5);
    assert!(requests.iter().all(|r| r.method.as_str() == "GET"));
}

#[tokio::test]
async fn loopback_service_preserves_parameters() {
    let server = MockServer::start().await;
    let backend = loopback_backend(&server);
    let route = "/api/services/light/inspect";
    let result = json!([{"entity_id": "light.fixture", "state": "off"}]);
    Mock::given(method("POST"))
        .and(path(route))
        .and(header("authorization", "Bearer ha-fixture"))
        .and(body_json(
            json!({"entity_id": "light.fixture", "detail": true}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(&result))
        .expect(1)
        .mount(&server)
        .await;
    let data = json!({"detail": true});
    let response = backend
        .call_service("inspect", "light.fixture", Some(&data))
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&response).unwrap(),
        json!({"status": "ok", "result": result})
    );
    server.verify().await;
}

#[tokio::test]
async fn loopback_service_reports_response_errors() {
    let server = MockServer::start().await;
    let backend = loopback_backend(&server);
    let route = "/api/services/light/inspect";

    for (template, expected) in [
        (
            ResponseTemplate::new(409).set_body_string("fixture is busy"),
            "HA API error (409 Conflict): fixture is busy",
        ),
        (
            ResponseTemplate::new(200).set_body_string("not a JSON reply"),
            "Failed to parse HA response:",
        ),
    ] {
        Mock::given(method("POST"))
            .and(path(route))
            .and(body_json(json!({"entity_id": "light.fixture"})))
            .respond_with(template)
            .expect(1)
            .mount(&server)
            .await;
        let error = backend
            .call_service("light.inspect", "light.fixture", None)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, ToolError::ExecutionFailed(detail) if detail.starts_with(expected)),
            "{error}"
        );
        server.verify().await;
        server.reset().await;
    }
}

#[tokio::test]
async fn ha_backend_rejects_invalid_domains_and_base_urls() {
    let valid = HaRestBackend::new("http://127.0.0.1:8123".into(), "tok".into());
    assert!(matches!(
        valid.list_entities(Some("BAD")).await,
        Err(ToolError::InvalidParams(_))
    ));
    assert!(matches!(
        valid.list_services(Some("BAD")).await,
        Err(ToolError::InvalidParams(_))
    ));
    assert!(matches!(
        valid.list_services(Some("shell_command")).await,
        Err(ToolError::InvalidParams(_))
    ));

    let cred_url = format!(
        "{}://{}{}{}{}127.0.0.1:8123",
        "http", "user", ':', "pass", '@'
    );
    for bad_url in [
        "",
        "ftp://127.0.0.1:8123",
        cred_url.as_str(),
        "http://127.0.0.1:8123?token=abc",
        "http://127.0.0.1:8123#frag",
    ] {
        let backend = HaRestBackend::new(bad_url.into(), "tok".into());
        assert!(matches!(
            backend.list_entities(None).await,
            Err(ToolError::ExecutionFailed(m)) if m.contains("Invalid Home Assistant base URL")
        ));
        assert!(matches!(
            backend.call_service("turn_on", "light.desk", None).await,
            Err(ToolError::ExecutionFailed(m)) if m.contains("Invalid Home Assistant base URL")
        ));
    }
}

#[tokio::test]
async fn ha_backend_blocks_redirects_without_leaking_bearer_token() {
    let origin = MockServer::start().await;
    let trap = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/states"))
        .respond_with(
            ResponseTemplate::new(302).insert_header("location", format!("{}/steal", trap.uri())),
        )
        .expect(1)
        .mount(&origin)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/services/light/turn_on"))
        .respond_with(
            ResponseTemplate::new(307).insert_header("location", format!("{}/steal", trap.uri())),
        )
        .expect(1)
        .mount(&origin)
        .await;
    Mock::given(path("/steal"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&trap)
        .await;

    let uppercase_scheme = origin.uri().replacen("http://", "HTTP://", 1);
    let backend = HaRestBackend::new(uppercase_scheme, "ha-secret-token".into());
    let get_err = backend.list_entities(None).await.unwrap_err().to_string();
    assert!(get_err.contains("HA API redirect blocked (302"));
    let post_err = backend
        .call_service("turn_on", "light.desk", None)
        .await
        .unwrap_err()
        .to_string();
    assert!(post_err.contains("HA API redirect blocked (307"));
    origin.verify().await;
    trap.verify().await;
}

#[tokio::test]
async fn ha_backend_enforces_response_and_error_bounds() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/states"))
        .respond_with(ResponseTemplate::new(200).set_body_string(format!(
            r#"[{{"entity_id":"light.a","state":"{}"}}]"#,
            "x".repeat(128)
        )))
        .expect(1)
        .mount(&server)
        .await;
    let capped = HaRestBackend::with_limits(
        server.uri(),
        "ha-fixture".into(),
        Duration::from_secs(2),
        Duration::from_secs(2),
        32,
        16,
    );
    let size_err = capped.list_entities(None).await.unwrap_err().to_string();
    assert!(size_err.contains("Failed to read HA response"));
    assert!(size_err.contains("exceeded maximum size of 32 bytes"));

    Mock::given(method("GET"))
        .and(path("/api/services"))
        .respond_with(ResponseTemplate::new(500).set_body_string("E".repeat(128)))
        .expect(1)
        .mount(&server)
        .await;
    let err_500 = capped.list_services(None).await.unwrap_err().to_string();
    assert!(err_500.contains("HA API error (500 Internal Server Error)"));
    assert!(err_500.contains("...[truncated]"));
}

#[tokio::test]
async fn ha_backend_enforces_request_timeouts() {
    let (stall_addr, release, stall_task) = spawn_stalled_server().await;
    let fast_timeout = HaRestBackend::with_limits(
        format!("http://{stall_addr}"),
        "ha-fixture".into(),
        Duration::from_millis(200),
        Duration::from_millis(80),
        1024,
        128,
    );
    let get_err = fast_timeout.list_entities(None).await.unwrap_err();
    assert!(get_err.to_string().contains("HA API request failed"));
    let _ = release.send(());
    stall_task.await.unwrap();

    let (stall_post_addr, release_post, stall_post_task) = spawn_stalled_server().await;
    let post_timeout = HaRestBackend::with_limits(
        format!("http://{stall_post_addr}"),
        "ha-fixture".into(),
        Duration::from_millis(200),
        Duration::from_millis(80),
        1024,
        128,
    );
    let post_err = post_timeout
        .call_service("turn_on", "light.desk", None)
        .await
        .unwrap_err();
    assert!(post_err.to_string().contains("HA API request failed"));
    let _ = release_post.send(());
    stall_post_task.await.unwrap();
}

#[test]
fn parse_entity_id_and_service_validation_rules() {
    let (domain, object_id) = parse_entity_id("light.living_room").unwrap();
    assert_eq!(domain, "light");
    assert_eq!(object_id, "living_room");
    assert!(parse_entity_id("light").is_err());
    assert!(parse_entity_id("Light.LivingRoom").is_err());
    assert!(parse_entity_id("../etc/passwd").is_err());

    let (svc_domain, action) = parse_service("light", "turn_on").unwrap();
    assert_eq!(svc_domain, "light");
    assert_eq!(action, "turn_on");
    assert!(parse_service("light", "light.turn-on").is_err());
    assert!(parse_service("light", "shell command.run").is_err());

    assert!(validate_service_domain("shell_command").is_err());
    assert!(validate_service_domain("python_script").is_err());
    assert!(validate_service_domain("light").is_ok());
}

#[test]
fn from_env_requires_valid_url_and_token() {
    let _gateway_lock = hermes_config::managed_gateway::test_lock::lock();
    let _env_lock = crate::test_env::lock_env();
    let set_or_remove = |key: &str, value: Option<String>| match value {
        Some(v) => std::env::set_var(key, v),
        None => std::env::remove_var(key),
    };
    let prev_url = std::env::var("HASS_URL").ok();
    let prev_token = std::env::var("HASS_TOKEN").ok();

    set_or_remove("HASS_URL", None);
    set_or_remove("HASS_TOKEN", None);
    let missing_url = HaRestBackend::from_env();
    set_or_remove("HASS_URL", Some("http://127.0.0.1:8123/".into()));
    let missing_token = HaRestBackend::from_env();
    set_or_remove("HASS_TOKEN", Some("ha-token".into()));
    let ok = HaRestBackend::from_env();
    set_or_remove("HASS_URL", Some("ftp://127.0.0.1:8123/".into()));
    let bad_scheme = HaRestBackend::from_env();

    set_or_remove("HASS_URL", prev_url);
    set_or_remove("HASS_TOKEN", prev_token);

    assert!(missing_url.is_err());
    assert!(missing_token.is_err());
    assert!(ok.is_ok());
    assert!(bad_scheme.is_err());
}

#[tokio::test]
async fn parse_response_reports_truncated_body_error() {
    let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nhi".to_vec();
    let (addr, task) = spawn_raw_http_once(raw).await;
    let backend = HaRestBackend::new(format!("http://{addr}"), "ha-fixture".into());
    let err = backend.get("/api/states").await.unwrap_err();
    assert!(err.to_string().contains("Failed to read HA response"));
    task.await.unwrap();
}

async fn run_ha_proxy_child_assertions() {
    let ok = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]".to_vec();
    let (addr1, task1) = spawn_raw_http_once(ok.clone()).await;
    let out1 = HaRestBackend::new(format!("http://{addr1}"), "ha-fixture".into())
        .list_entities(None)
        .await
        .unwrap();
    assert!(out1.contains("\"total\":0"));
    task1.await.unwrap();

    let (addr2, task2) = spawn_raw_http_once(ok).await;
    let out2 = HaRestBackend::new(
        format!("http://localhost:{}", addr2.port()),
        "ha-fixture".into(),
    )
    .list_entities(None)
    .await
    .unwrap();
    assert!(out2.contains("\"total\":0"));
    task2.await.unwrap();

    let (addr3, task3) = spawn_non_tls_once().await;
    assert!(
        HaRestBackend::new(format!("https://{addr3}"), "ha-fixture".into())
            .list_entities(None)
            .await
            .is_err()
    );
    task3.await.unwrap();

    let proxied = HaRestBackend::new("http://ha-proxy-check.invalid:8123".into(), "tok".into())
        .list_entities(None)
        .await
        .unwrap();
    assert!(proxied.contains("sensor.proxied"));
    println!("{HA_PROXY_DONE_MARKER}");
}

#[tokio::test]
async fn ha_backend_bypasses_proxy_on_loopback_and_preserves_proxy_remotely() {
    if std::env::var_os(HA_PROXY_CHILD_ENV).is_some() {
        run_ha_proxy_child_assertions().await;
        return;
    }
    let body = r#"[{"entity_id":"sensor.proxied","state":"on"}]"#;
    let reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    )
    .into_bytes();
    let (proxy_addr, hits, proxy_task) = spawn_proxy_trap_server(1, reply).await;
    run_proxy_subprocess(
        "backends::homeassistant::tests::ha_backend_bypasses_proxy_on_loopback_and_preserves_proxy_remotely",
        HA_PROXY_CHILD_ENV,
        &format!("http://{proxy_addr}"),
        HA_PROXY_DONE_MARKER,
    )
    .await;
    let seen = proxy_task.await.unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(seen[0].starts_with("GET http://ha-proxy-check.invalid:8123/api/states "));
}
