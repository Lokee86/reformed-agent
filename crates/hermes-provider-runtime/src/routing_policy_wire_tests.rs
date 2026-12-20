use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::json;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::tests::{ollama_cand, openai_cand, openrouter_cand};
use super::*;

fn authorize_single(cand: RouteCandidate, zdr: ZdrPolicy) -> AuthorizedRoute {
    authorize_and_filter_candidates(
        &[cand],
        zdr,
        CloudEscalationPolicy::Allow,
        RequiredCapabilities::default(),
        &ProviderRoutingPolicy::default(),
    )
    .expect("route authorised")
    .remove(0)
}

fn retry_policy<'a>(
    zdr_policy: ZdrPolicy,
    cloud_policy: CloudEscalationPolicy,
    initial_effort: Option<&'a str>,
    wire_permitted_efforts: &'a [&'a str],
) -> DispatchRetryPolicy<'a> {
    DispatchRetryPolicy {
        zdr_policy,
        cloud_policy,
        initial_effort,
        wire_permitted_efforts,
        reasoning_optional: true,
    }
}

async fn post_json(addr: std::net::SocketAddr, path: &str, body: &str) -> (u16, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut resp = String::new();
    stream.read_to_string(&mut resp).await.unwrap();
    let (head, resp_body) = resp.split_once("\r\n\r\n").unwrap_or((&resp, ""));
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    (status, resp_body.to_owned())
}

async fn dispatch_to_mock(
    route: &AuthorizedRoute,
    budget: &mut ReasoningRejectionBudget,
    policy: DispatchRetryPolicy<'_>,
    addr: std::net::SocketAddr,
) -> (Result<String, AgentError>, usize) {
    let sends = Arc::new(AtomicUsize::new(0));
    let sends_ref = sends.clone();
    let res = dispatch_with_authorized_retry(route, budget, policy, |effort, locked_body| {
        let sc = sends_ref.clone();
        let payload = json!({"effort": effort, "extra_body": locked_body}).to_string();
        async move {
            sc.fetch_add(1, Ordering::SeqCst);
            let (status, body) = post_json(addr, "/v1/chat/completions", &payload).await;
            if (200..300).contains(&status) {
                Ok(body)
            } else {
                Err(AgentError::LlmApi(body))
            }
        }
    })
    .await;
    (res, sends.load(Ordering::SeqCst))
}

#[tokio::test]
async fn wire_dispatch_blocks_zdr_and_cloud_escalation_with_zero_sends() {
    let server = MockServer::start().await;
    let addr = *server.address();
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
        .expect(0)
        .mount(&server)
        .await;

    let mut budget = ReasoningRejectionBudget::new();
    let zdr_blocked = authorize_single(openai_cand(&server.uri()), ZdrPolicy::Allow);
    let zdr_policy = retry_policy(
        ZdrPolicy::Require,
        CloudEscalationPolicy::Allow,
        Some("xhigh"),
        &["low", "high"],
    );
    let (res_zdr, sends_zdr) = dispatch_to_mock(&zdr_blocked, &mut budget, zdr_policy, addr).await;
    assert!(res_zdr.is_err());
    assert_eq!(sends_zdr, 0);

    let cloud_blocked = authorize_single(openrouter_cand("google/gemini-4"), ZdrPolicy::Allow);
    let cloud_policy = retry_policy(
        ZdrPolicy::Allow,
        CloudEscalationPolicy::Never,
        Some("high"),
        &["low", "high"],
    );
    let (res_cloud, sends_cloud) =
        dispatch_to_mock(&cloud_blocked, &mut budget, cloud_policy, addr).await;
    assert!(res_cloud.is_err());
    assert_eq!(sends_cloud, 0);
    assert_eq!(budget.sends(), 0);
    server.verify().await;
}

#[tokio::test]
async fn wire_dispatch_enforces_zdr_body_and_returns_ok_on_success() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains(r#""zdr":true"#))
        .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
        .expect(1)
        .mount(&server)
        .await;

    let mut budget = ReasoningRejectionBudget::new();
    let zdr_route = authorize_single(openrouter_cand("google/gemini-4"), ZdrPolicy::Require);
    let policy = retry_policy(
        ZdrPolicy::Require,
        CloudEscalationPolicy::Allow,
        Some("high"),
        &["low", "high"],
    );
    let (res, sends) = dispatch_to_mock(&zdr_route, &mut budget, policy, *server.address()).await;
    assert_eq!(res.expect("200 ok"), "ok");
    assert_eq!(sends, 1);
    assert_eq!(budget.sends(), 1);
    server.verify().await;
}

#[tokio::test]
async fn wire_dispatch_malformed_error_does_not_retry() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(400).set_body_string("malformed error body"))
        .expect(1)
        .mount(&server)
        .await;

    let mut budget = ReasoningRejectionBudget::new();
    let local_route = authorize_single(ollama_cand(&server.uri()), ZdrPolicy::Allow);
    let policy = retry_policy(
        ZdrPolicy::Allow,
        CloudEscalationPolicy::Never,
        Some("xhigh"),
        &["low", "high"],
    );
    let (res, sends) = dispatch_to_mock(&local_route, &mut budget, policy, *server.address()).await;
    assert!(res.is_err());
    assert_eq!(sends, 1);
    server.verify().await;
}

const EFFORT_REFUSAL_BODY: &str =
    r#"{"error":{"message":"invalid reasoning_effort","supported":["low","high"]}}"#;

#[tokio::test]
async fn wire_dispatch_zdr_three_refusals_preserves_lock_and_caps_fallback_budget() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains(r#""zdr":true"#))
        .respond_with(ResponseTemplate::new(400).set_body_string(EFFORT_REFUSAL_BODY))
        .expect(3)
        .mount(&server)
        .await;

    let mut budget = ReasoningRejectionBudget::new();
    let primary = authorize_single(openrouter_cand("google/gemini-4"), ZdrPolicy::Require);
    let fallback = authorize_single(openrouter_cand("anthropic/claude-4"), ZdrPolicy::Require);
    let policy = retry_policy(
        ZdrPolicy::Require,
        CloudEscalationPolicy::Allow,
        Some("xhigh"),
        &["low", "medium", "high"],
    );

    let (res1, sends1) = dispatch_to_mock(&primary, &mut budget, policy, *server.address()).await;
    assert!(res1.is_err());
    assert_eq!(sends1, 3);
    assert_eq!(budget.sends(), 3);

    // Fallback route on the same turn budget cannot perform a 4th send.
    let (res2, sends2) = dispatch_to_mock(&fallback, &mut budget, policy, *server.address()).await;
    assert!(res2.unwrap_err().to_string().contains("budget exhausted"));
    assert_eq!(sends2, 0);
    assert_eq!(sends1 + sends2, 3);
    server.verify().await;
}

#[tokio::test]
async fn wire_dispatch_partial_budget_allows_one_primary_and_two_fallback_sends() {
    let primary_srv = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(400).set_body_string("malformed error body"))
        .expect(1)
        .mount(&primary_srv)
        .await;

    let fallback_srv = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(400).set_body_string(EFFORT_REFUSAL_BODY))
        .expect(2)
        .mount(&fallback_srv)
        .await;

    let mut budget = ReasoningRejectionBudget::new();
    let primary = authorize_single(ollama_cand(&primary_srv.uri()), ZdrPolicy::Allow);
    let fallback = authorize_single(ollama_cand(&fallback_srv.uri()), ZdrPolicy::Allow);
    let policy = retry_policy(
        ZdrPolicy::Allow,
        CloudEscalationPolicy::Never,
        Some("xhigh"),
        &["low", "medium", "high"],
    );

    let (res1, sends1) =
        dispatch_to_mock(&primary, &mut budget, policy, *primary_srv.address()).await;
    assert!(res1.is_err());
    assert_eq!(sends1, 1);

    let (res2, sends2) =
        dispatch_to_mock(&fallback, &mut budget, policy, *fallback_srv.address()).await;
    assert!(res2.is_err());
    assert_eq!(sends2, 2);
    assert_eq!(budget.sends(), 3);
    primary_srv.verify().await;
    fallback_srv.verify().await;
}

#[tokio::test]
async fn dispatch_stops_on_unrelated_config_and_temperature_errors_after_clamp() {
    let route = authorize_single(openrouter_cand("google/gemini-4"), ZdrPolicy::Allow);
    let policy = retry_policy(
        ZdrPolicy::Allow,
        CloudEscalationPolicy::Allow,
        Some("xhigh"),
        &["low", "high"],
    );

    for (is_config, msg) in [
        (true, "proxy config error"),
        (
            false,
            "invalid temperature=2.5 (request echoed reasoning_effort=high)",
        ),
    ] {
        let mut budget = ReasoningRejectionBudget::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = calls.clone();
        let res: Result<String, AgentError> =
            dispatch_with_authorized_retry(&route, &mut budget, policy, |_effort, _| {
                let n = calls_ref.fetch_add(1, Ordering::SeqCst);
                let tail_err = if is_config {
                    AgentError::Config(msg.into())
                } else {
                    AgentError::LlmApi(msg.into())
                };
                async move {
                    if n == 0 {
                        Err(AgentError::LlmApi(EFFORT_REFUSAL_BODY.into()))
                    } else {
                        Err(tail_err)
                    }
                }
            })
            .await;
        let err = res.unwrap_err();
        assert!(matches!(
            (is_config, &err),
            (true, AgentError::Config(d)) | (false, AgentError::LlmApi(d)) if d == msg
        ));
        assert!(err.to_string().contains(msg));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
}

#[tokio::test]
async fn dispatch_omits_rejected_disable_and_ignores_unrelated_supported_lists() {
    let route = authorize_single(openrouter_cand("google/gemini-4"), ZdrPolicy::Allow);
    let policy = retry_policy(
        ZdrPolicy::Allow,
        CloudEscalationPolicy::Allow,
        Some("none"),
        &["low", "high"],
    );

    // Unrelated parameter errors must preserve original error with one send and no omission.
    for unrelated_err in [
        r#"{"error":{"message":"invalid verbosity","supported":["low","high"]}}"#,
        "invalid reasoning_effort_limit",
    ] {
        let mut unrelated_budget = ReasoningRejectionBudget::new();
        let res_unrel: Result<String, AgentError> = dispatch_with_authorized_retry(
            &route,
            &mut unrelated_budget,
            policy,
            |_, _| async move { Err(AgentError::LlmApi(unrelated_err.into())) },
        )
        .await;
        let err = res_unrel.unwrap_err();
        assert!(matches!(err, AgentError::LlmApi(ref detail) if detail == unrelated_err));
        assert_eq!(unrelated_budget.sends(), 1);
    }

    // Genuine reasoning_effort disable rejection omits disable (None), never clamping to "low".
    let mut budget = ReasoningRejectionBudget::new();
    let seen = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let seen_ref = seen.clone();
    let res: Result<String, AgentError> =
        dispatch_with_authorized_retry(&route, &mut budget, policy, |effort, _| {
            let list = seen_ref.clone();
            let eff = effort.map(str::to_owned);
            async move {
                list.lock().unwrap().push(eff.clone());
                if eff.is_some() {
                    Err(AgentError::LlmApi(EFFORT_REFUSAL_BODY.into()))
                } else {
                    Ok("recovered".into())
                }
            }
        })
        .await;
    assert_eq!(res.unwrap(), "recovered");
    assert_eq!(*seen.lock().unwrap(), vec![Some("none".into()), None]);
}

#[tokio::test]
async fn dispatch_recovers_assignment_and_newline_effort_rejections_with_clamped_retry() {
    let route = authorize_single(openrouter_cand("google/gemini-4"), ZdrPolicy::Allow);
    let policy = retry_policy(
        ZdrPolicy::Allow,
        CloudEscalationPolicy::Allow,
        Some("medium"),
        &["low", "medium", "high"],
    );
    for rejection in [
        "reasoning_effort=medium is not supported; supported levels: low, high",
        "reasoning_effort\nis not supported; supported levels: low, high",
        "reasoning_effort=medium\nis not supported; supported levels: low, high",
        "reasoning_effort unsupported at this endpoint; supported levels: low, high",
        "reasoning_effort unsupported because model fixed; supported levels: low, high",
        "reasoning_effort unsupported\nUse one of the supported levels: low, high",
        "reasoning_effort\ndoes not support medium; supported levels: low, high",
    ] {
        let mut budget = ReasoningRejectionBudget::new();
        let seen = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
        let seen_ref = seen.clone();
        let res: Result<String, AgentError> =
            dispatch_with_authorized_retry(&route, &mut budget, policy, |effort, _| {
                let list = seen_ref.clone();
                let eff = effort.map(str::to_owned);
                async move {
                    list.lock().unwrap().push(eff.clone());
                    if eff.as_deref() == Some("medium") {
                        Err(AgentError::LlmApi(rejection.into()))
                    } else {
                        Ok("recovered".into())
                    }
                }
            })
            .await;
        assert_eq!(res.unwrap(), "recovered");
        assert_eq!(
            *seen.lock().unwrap(),
            vec![Some("medium".into()), Some("low".into())]
        );
        assert_eq!(budget.sends(), 2);
    }
}

#[tokio::test]
async fn dispatch_does_not_clamp_on_cross_line_unrelated_field_rejections() {
    let route = authorize_single(openrouter_cand("google/gemini-4"), ZdrPolicy::Allow);
    let policy = retry_policy(
        ZdrPolicy::Allow,
        CloudEscalationPolicy::Allow,
        Some("medium"),
        &["low", "medium", "high"],
    );
    for msg in [
        "request fields: reasoning_effort\nverbosity is not supported; supported levels: low, high",
        "request fields: reasoning_effort verbosity is not supported; supported levels: low, high",
        "request fields: reasoning_effort\nunsupported verbosity; supported levels: low, high",
        "request fields: reasoning_effort\nunsupported\nverbosity; supported levels: low, high",
        "request fields: reasoning_effort=medium\nnot supported: verbosity; supported levels: low, high",
        "request fields: reasoning_effort=medium unsupported verbosity=verbose; supported levels: low, high",
        "request fields: reasoning_effort=medium\ndoes not support verbosity; supported levels: low, high",
        "request fields: reasoning_effort=medium\ndoes not support reasoning.budget; supported levels: low, high",
    ] {
        let mut budget = ReasoningRejectionBudget::new();
        let res: Result<String, AgentError> =
            dispatch_with_authorized_retry(&route, &mut budget, policy, |_, _| async move {
                Err(AgentError::LlmApi(msg.into()))
            })
            .await;
        let err = res.unwrap_err();
        assert!(matches!(err, AgentError::LlmApi(ref detail) if detail == msg));
        assert_eq!(budget.sends(), 1);
    }
}
