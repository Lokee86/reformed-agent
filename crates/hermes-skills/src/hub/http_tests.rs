use std::{sync::Arc, time::Duration};

use hermes_core::traits::SkillProvider;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use base64::Engine;
use ed25519_dalek::{Signer, SigningKey};

use super::tests::{run_with_trusted_keys, CHILD};
use super::{signed_skill_payload, Skill, SkillError, SkillMeta, SkillsHubClient};
use crate::{FileSkillStore, SkillManager, SkillStore};

async fn stub_skill_hub(
    request_line: &'static str,
    request_body: Option<Value>,
    status: &'static str,
    response_body: &'static str,
) -> (SkillsHubClient, JoinHandle<()>) {
    stub_skill_hub_batch(request_line, [request_body], [(status, response_body)]).await
}

async fn stub_skill_hub_batch<const N: usize>(
    request_line: &'static str,
    request_bodies: [Option<Value>; N],
    responses: [(&'static str, &'static str); N],
) -> (SkillsHubClient, JoinHandle<()>) {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let deadline = Duration::from_secs(5);
    let client = SkillsHubClient::with_base_url(
        format!("http://{}/api/v1", listener.local_addr().unwrap()),
        "local-fixture-key",
    );

    let server = tokio::spawn(async move {
        tokio::time::timeout(deadline, async move {
            let mut pending = Vec::from(request_bodies);
            for (status, response_body) in responses {
                let (stream, _) = listener.accept().await.unwrap();
                let mut request = BufReader::new(stream);
                let mut line = String::new();
                request.read_line(&mut line).await.unwrap();
                assert_eq!(line.trim_end(), request_line);

                let mut length = 0;
                loop {
                    line.clear();
                    request.read_line(&mut line).await.unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("content-length") {
                            length = value.trim().parse().unwrap();
                        }
                    }
                }
                let mut body = vec![0; length];
                request.read_exact(&mut body).await.unwrap();
                let actual = (!body.is_empty()).then(|| serde_json::from_slice::<Value>(&body).unwrap());
                let matched = pending
                    .iter()
                    .position(|expected| expected == &actual)
                    .expect("unexpected or repeated skill hub request body");
                pending.swap_remove(matched);

                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
                    response_body.len()
                );
                request.get_mut().write_all(response.as_bytes()).await.unwrap();
            }
        })
        .await
        .expect("loopback skill hub request completes");
    });
    (client, server)
}

#[tokio::test]
async fn search_sends_the_query_and_an_optional_category() {
    for (category, request) in [
        (None, json!({"query": "garden"})),
        (
            Some("planning"),
            json!({"query": "garden", "category": "planning"}),
        ),
    ] {
        let (client, server) = stub_skill_hub(
            "POST /api/v1/skills/search HTTP/1.1",
            Some(request),
            "200 OK",
            r#"{"skills":[{"name":"garden-plan","category":"planning","description":"Draft a seasonal plan."}]}"#,
        )
        .await;
        let skills = client.search_skills("garden", category).await.unwrap();
        server.await.unwrap();
        assert_eq!(
            skills,
            [SkillMeta {
                name: "garden-plan".into(),
                category: Some("planning".into()),
                description: Some("Draft a seasonal plan.".into()),
            }]
        );
    }
}

#[tokio::test]
async fn download_preserves_the_skill_fields() {
    let signing = SigningKey::from_bytes(&[7u8; 32]);
    let base64 = base64::engine::general_purpose::STANDARD;
    if std::env::var(CHILD).is_err() {
        let public = base64.encode(signing.verifying_key().as_bytes());
        return run_with_trusted_keys(
            "hub::http_tests::download_preserves_the_skill_fields",
            "signed",
            &public,
        )
        .await;
    }
    let expected = Skill {
        name: "garden-plan".into(),
        content: "# Seasonal plan\n- List planting dates.".into(),
        category: Some("planning".into()),
        description: Some("Draft a seasonal plan.".into()),
    };
    let signature = signing.sign(&signed_skill_payload(&expected).unwrap());
    let body = json!({
        "skill": &expected,
        "source_signature": format!("ed25519:{}", base64.encode(signature.to_bytes())),
    })
    .to_string();
    let (client, server) = stub_skill_hub(
        "GET /api/v1/skills/garden-plan HTTP/1.1",
        None,
        "200 OK",
        Box::leak(body.into_boxed_str()),
    )
    .await;
    let skill = client.download_skill("garden-plan").await.unwrap();
    server.await.unwrap();
    assert_eq!(skill, expected);
}

#[tokio::test]
async fn download_sends_unicode_skill_id_encoded_and_rejects_hostile_ids_without_network() {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let no_hit_client = SkillsHubClient::with_base_url(format!("http://{addr}/api/v1"), "");
    for hostile in ["../admin", "x?y=1", "%2e%2e%2Fadmin", r"a\b", "a#b", "100%"] {
        let result = no_hit_client.download_skill(hostile).await;
        assert!(matches!(result, Err(SkillError::HubError(ref m)) if m == "Invalid skill id"));
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(30), listener.accept())
            .await
            .is_err()
    );

    let (client, server) = stub_skill_hub(
        "GET /api/v1/skills/%C3%A9t%C3%A9 HTTP/1.1",
        None,
        "404 Not Found",
        "Skill not found",
    )
    .await;
    let result = client.download_skill("été").await;
    server.await.unwrap();
    let detail = result.unwrap_err().to_string();
    assert!(
        detail.contains("Download failed (404 Not Found)") && !detail.contains("Skill not found")
    );
}

#[tokio::test]
async fn download_refuses_unusable_skill_ids_and_hub_urls() {
    for (base_url, skill_id, message) in [
        ("http://127.0.0.1:9/api/v1", "", "Invalid skill id"),
        ("http://127.0.0.1:9/api/v1", ".", "Invalid skill id"),
        ("http://127.0.0.1:9/api/v1", "..", "Invalid skill id"),
        ("http://127.0.0.1:9/api/v1", "..\n", "Invalid skill id"),
        ("http://127.0.0.1:9/api/v1", ".\t", "Invalid skill id"),
        ("http://127.0.0.1:9/api/v1", "\r", "Invalid skill id"),
        ("not a url", "garden-plan", "Invalid hub URL"),
        ("mailto:hub@example.com", "garden-plan", "Invalid hub URL"),
    ] {
        let result = SkillsHubClient::with_base_url(base_url, "")
            .download_skill(skill_id)
            .await;
        assert!(
            matches!(&result, Err(SkillError::HubError(detail)) if detail.starts_with(message)),
            "{base_url} {skill_id:?}: {result:?}"
        );
    }
}

#[tokio::test]
async fn download_distinguishes_status_errors_and_invalid_responses() {
    for (status, body, message) in [
        (
            "404 Not Found",
            "Skill not found",
            "Download failed (404 Not Found)",
        ),
        ("200 OK", "{}", "Failed to parse download response:"),
        (
            "200 OK",
            r##"{"skill":{"name":"garden-plan","content":"# Seasonal plan"}}"##,
            "Skills hub reply has no source_signature",
        ),
        (
            "200 OK",
            r##"{"skill":{"name":"garden-plan","content":"# Seasonal plan"},"source_signature":"ed25519:YQ=="}"##,
            "ed25519 signature must be 64 bytes",
        ),
    ] {
        let (client, server) = stub_skill_hub(
            "GET /api/v1/skills/garden-plan HTTP/1.1",
            None,
            status,
            body,
        )
        .await;
        let result = client.download_skill("garden-plan").await;
        server.await.unwrap();
        let detail = result.unwrap_err().to_string();
        assert!(detail.contains(message) && !detail.contains("Skill not found"));
    }
}

#[tokio::test]
async fn sync_counts_only_accepted_uploads() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(FileSkillStore::new(dir.path().to_path_buf()));
    let skills = ["garden-plan", "garden-layout", "garden-tools"].map(|name| Skill {
        name: name.into(),
        content: "# Seasonal plan".into(),
        category: Some("planning".into()),
        description: Some("List planting dates.".into()),
    });
    for skill in &skills {
        store.save(skill).await.unwrap();
    }
    let request_bodies = skills.each_ref().map(|skill| {
        Some(json!({
            "name": skill.name,
            "content": skill.content,
            "category": skill.category,
            "description": skill.description,
        }))
    });
    let (client, server) = stub_skill_hub_batch(
        "POST /api/v1/skills HTTP/1.1",
        request_bodies,
        [
            ("503 Service Unavailable", "Try again later"),
            ("201 Created", "{}"),
            ("201 Created", r#"{"id":"garden-skill-1"}"#),
        ],
    )
    .await;
    let manager = SkillManager::with_hub(store.clone(), client);
    let synced = manager.sync_with_hub().await.unwrap();
    server.await.unwrap();
    assert_eq!(synced, 1);
    for skill in skills {
        assert_eq!(store.load(&skill.name).await.unwrap(), Some(skill));
    }
}

#[tokio::test]
async fn create_and_update_keep_local_content_when_upload_fails() {
    for (status, response) in [
        ("201 Created", r#"{"id":"garden-plan-1"}"#),
        ("503 Service Unavailable", "Try again later"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(FileSkillStore::new(dir.path().to_path_buf()));
        let (client, server) = stub_skill_hub(
            "POST /api/v1/skills HTTP/1.1",
            Some(json!({
                "name": "garden-plan",
                "content": "# Seasonal plan",
                "category": "planning",
            })),
            status,
            response,
        )
        .await;
        let manager = SkillManager::with_hub(store.clone(), client);
        let created = manager
            .create_skill("garden-plan", "# Seasonal plan", Some("planning"))
            .await
            .unwrap();
        server.await.unwrap();
        assert_eq!(created.content, "# Seasonal plan");
        assert_eq!(store.load("garden-plan").await.unwrap(), Some(created));

        let (client, server) = stub_skill_hub(
            "POST /api/v1/skills HTTP/1.1",
            Some(json!({
                "name": "garden-plan",
                "content": "# Seasonal plan\nList planting dates.",
                "category": "planning",
            })),
            status,
            response,
        )
        .await;
        let manager = SkillManager::with_hub(store.clone(), client);
        let updated = manager
            .update_skill("garden-plan", "# Seasonal plan\nList planting dates.")
            .await
            .unwrap();
        server.await.unwrap();
        assert_eq!(updated.content, "# Seasonal plan\nList planting dates.");
        assert_eq!(store.load("garden-plan").await.unwrap(), Some(updated));
    }
}
