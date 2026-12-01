use std::future::Future;
use std::process::Command;

use jsonwebtoken::AlgorithmFamily;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

use super::*;

const CHILD: &str = "HERMES_CHRONOS_PROVISION_TEST_CHILD";
const FIXTURE_TOKEN: &str = "chronos-loopback-test";
const CALLBACK: &str = "https://example.invalid/cron/fire";
const FIRE_AT: &str = "2030-01-02T03:04:05+00:00";

#[test]
fn reconciles_managed_jobs_over_loopback_and_reports_rejections() {
    run_isolated(
        "reconciles_managed_jobs_over_loopback_and_reports_rejections",
        verify_reconciliation(),
    );
}

#[test]
fn loads_public_verification_keys_and_reports_source_errors() {
    run_isolated(
        "loads_public_verification_keys_and_reports_source_errors",
        verify_public_key_sources(),
    );
}

fn run_isolated(test_name: &str, test: impl Future<Output = ()>) {
    if std::env::var_os(CHILD).is_none() {
        let profile = tempfile::tempdir().unwrap();
        let managed = profile.path().join("managed");
        std::fs::create_dir(&managed).unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        let exact_test = format!("chronos::provision_contract::{test_name}");
        command
            .env_clear()
            .env("HOME", profile.path())
            .env("HERMES_HOME", profile.path())
            .env("HERMES_MANAGED_DIR", managed)
            .env(CHILD, "1")
            .current_dir(profile.path())
            .args(["--exact", &exact_test, "--color", "never"]);
        if let Some(path) = std::env::var_os("LLVM_PROFILE_FILE") {
            command.env("LLVM_PROFILE_FILE", path);
        }
        let output = command.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed; 0 failed"),
            "isolated Chronos fixture exited {}\n{stdout}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(16), test)
                .await
                .expect("Chronos fixture timed out");
        });
}

fn job(id: &str, status: JobStatus, time: Option<&str>) -> CronJob {
    let mut job = CronJob::new("0 4 * * *", "Synthetic job");
    job.id = id.into();
    job.status = status;
    job.next_run = time.map(|value| value.parse().unwrap());
    job
}

fn provision_body(id: &str) -> Value {
    json!({
        "job_id": id,
        "fire_at": FIRE_AT,
        "agent_callback_url": CALLBACK,
        "dedup_key": format!("{id}:{FIRE_AT}"),
    })
}

async fn verify_reconciliation() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let provider = ChronosNasCronProvider::new(ChronosConfig {
        provider: "chronos".into(),
        portal_url: format!("http://{}/", listener.local_addr().unwrap()),
        callback_url: CALLBACK.into(),
        request_timeout_seconds: 2,
        ..ChronosConfig::default()
    });
    assert_eq!(provider.name(), "chronos");
    assert!(!provider.is_available());
    provider.reconcile(Vec::new()).await.unwrap();
    provider.cancel("unused").await.unwrap();

    let auth_path = hermes_config::paths::auth_json_path();
    assert_eq!(
        auth_path,
        std::env::current_dir().unwrap().join("auth.json")
    );
    std::fs::write(
        auth_path,
        json!({"providers":{"nous":{"access_token":FIXTURE_TOKEN}}}).to_string(),
    )
    .unwrap();
    assert!(provider.is_available());
    let observed = json!({"armed":[
        {"job_id":"same","fire_at":FIRE_AT},
        {"job_id":"reschedule","fire_at":"2030-01-01T00:00:00+00:00"},
        {"job_id":"paused","fire_at":FIRE_AT},
        {"job_id":"stale"},
        {"fire_at":FIRE_AT}
    ]});
    let server = tokio::spawn(async move {
        let authorization = format!("Bearer {FIXTURE_TOKEN}");
        serve_responses(
            listener,
            Some(&authorization),
            &[
                (
                    "GET /api/agent-cron/list HTTP/1.1",
                    Value::Null,
                    "200 OK",
                    observed.to_string(),
                ),
                (
                    "POST /api/agent-cron/provision HTTP/1.1",
                    provision_body("new"),
                    "200 OK",
                    "{}".into(),
                ),
                (
                    "POST /api/agent-cron/provision HTTP/1.1",
                    provision_body("reschedule"),
                    "200 OK",
                    "{}".into(),
                ),
                (
                    "POST /api/agent-cron/cancel HTTP/1.1",
                    json!({"job_id":"paused"}),
                    "200 OK",
                    "{}".into(),
                ),
                (
                    "POST /api/agent-cron/cancel HTTP/1.1",
                    json!({"job_id":"stale"}),
                    "200 OK",
                    "{}".into(),
                ),
                (
                    "GET /api/agent-cron/list HTTP/1.1",
                    Value::Null,
                    "200 OK",
                    "invalid JSON".into(),
                ),
                (
                    "POST /api/agent-cron/provision HTTP/1.1",
                    provision_body("fallback"),
                    "200 OK",
                    "{}".into(),
                ),
                (
                    "POST /api/agent-cron/cancel HTTP/1.1",
                    json!({"job_id":"rejected"}),
                    "409 Conflict",
                    "{}".into(),
                ),
            ],
        )
        .await;
    });
    provider
        .reconcile(vec![
            job("same", JobStatus::Active, Some(FIRE_AT)),
            job("new", JobStatus::Active, Some(FIRE_AT)),
            job("reschedule", JobStatus::Active, Some(FIRE_AT)),
            job("paused", JobStatus::Paused, Some(FIRE_AT)),
            job("unscheduled", JobStatus::Active, None),
        ])
        .await
        .unwrap();
    provider
        .reconcile(vec![job("fallback", JobStatus::Active, Some(FIRE_AT))])
        .await
        .unwrap();
    let error = provider.cancel("rejected").await.unwrap_err();
    assert!(matches!(
        error,
        CronError::Scheduler(message) if message.contains("Chronos cancel rejected:") && message.contains("409")
    ));
    server.await.unwrap();
}

async fn serve_responses(
    listener: TcpListener,
    expected_authorization: Option<&str>,
    responses: &[(&str, Value, &str, String)],
) {
    tokio::time::timeout(Duration::from_secs(8), async {
        for (request, body, status, response) in responses {
                let (socket, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(socket);
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                assert_eq!(line.trim_end(), *request);
                let mut authorization = None;
                let mut length = 0;
                loop {
                    line.clear();
                    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    let (key, value) = line.split_once(':').unwrap();
                assert!(
                    !key.eq_ignore_ascii_case("transfer-encoding"),
                    "unexpected transfer encoding for {request}"
                );
                    if key.eq_ignore_ascii_case("authorization") {
                        authorization = Some(value.trim().to_owned());
                    } else if key.eq_ignore_ascii_case("content-length") {
                        length = value.trim().parse().unwrap();
                    }
                }
                assert_eq!(authorization.as_deref(), expected_authorization);
                assert!(length <= 1024, "unexpected request body length");
            assert_eq!(length == 0, body.is_null(), "body presence for {request}");
                let mut data = vec![0; length];
                reader.read_exact(&mut data).await.unwrap();
                let received = if data.is_empty() {
                    Value::Null
                } else {
                    serde_json::from_slice(&data).unwrap()
                };
                assert_eq!(&received, body);
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                    response.len()
                );
                reader.get_mut().write_all(reply.as_bytes()).await.unwrap();
        }
    })
    .await
    .expect("fixture server timed out");
}

async fn verify_public_key_sources() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let kid = Some("chronos-public".to_string());
    let key = json!({
        "kty": "OKP",
        "crv": "Ed25519",
        "kid": kid,
        // Public verification key from RFC 8032, section 7.1, test 1.
        "x": "11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo",
    });
    let mut invalid_key = key.clone();
    invalid_key["x"] = json!("!");
    let jwks = json!({"keys": [key]}).to_string();
    let invalid_jwks = json!({"keys": [invalid_key]}).to_string();
    let server = tokio::spawn(async move {
        serve_responses(
            listener,
            None,
            &[
                ("GET /jwks HTTP/1.1", Value::Null, "200 OK", jwks),
                (
                    "GET /unavailable HTTP/1.1",
                    Value::Null,
                    "503 Service Unavailable",
                    "{}".into(),
                ),
                (
                    "GET /invalid HTTP/1.1",
                    Value::Null,
                    "200 OK",
                    "invalid JSON".into(),
                ),
                (
                    "GET /invalid-key HTTP/1.1",
                    Value::Null,
                    "200 OK",
                    invalid_jwks,
                ),
            ],
        )
        .await;
    });
    for source in [format!("{base_url}/jwks"), key.to_string()] {
        let decoded = decoding_key_for_token(&kid, &source).await.unwrap();
        assert_eq!(decoded.family(), AlgorithmFamily::Ed);
    }
    for (source, expected) in [
        (format!("{base_url}/unavailable"), "Chronos JWKS rejected:"),
        (format!("{base_url}/invalid"), "Chronos JWKS parse failed:"),
        (
            format!("{base_url}/invalid-key"),
            "Chronos JWKS key invalid:",
        ),
        (
            "http://127.0.0.1:65536/jwks".into(),
            "Chronos JWKS fetch failed:",
        ),
        ("{".into(), "Chronos inline JWKS invalid:"),
        (
            r#"{"keys":false}"#.into(),
            "Chronos inline JWKS parse failed:",
        ),
        (r#"{"kid":0}"#.into(), "Chronos inline JWK parse failed:"),
        (invalid_key.to_string(), "Chronos JWK key invalid:"),
        ("invalid PEM".into(), "Chronos PEM key invalid:"),
    ] {
        let error = decoding_key_for_token(&kid, &source).await.unwrap_err();
        assert!(
            matches!(&error, CronError::Scheduler(message) if message.starts_with(expected)),
            "expected {expected} for {source}: {error}"
        );
    }
    server.await.unwrap();
}
