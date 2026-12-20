use std::time::Duration;

use reqwest::Url;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

use super::http::{
    build_hub_endpoint, checked_next_body_len, https_client_builder, loopback_client_builder,
    percent_decode_utf8, validate_configured_url, validate_skill_id, verify_built_endpoint,
    HubHttpClients,
};
use super::*;

pub(super) const HUB_TEST_KEY: &str = "skills-hub-secret-api-key";

const MALFORMED_RAW_URLS: &[&str] = &[
    "",
    " https://agentskills.io/api/v1",
    "https://agentskills.io/api/v1 ",
    "https://agentskills.io/\t",
    "https://agentskills.io/\n",
    "https://agentskills.io/\0",
    "https://agentskills.io/\u{00a0}",
    "https://agentskills.io/a\\b",
    "https:\\\\agentskills.io",
    "https:agentskills.io",
    "//agentskills.io",
    "ftp://agentskills.io",
    "https://",
    "https:///api/v1",
    "https://agentskills%2eio",
    "http://%6cocalhost:8080",
    "http://[::1%25lo0]:8080",
    "http://[::1",
    "http://[]",
    "http://[[::1]]",
    "http://[::1]extra",
    "http://[::1]:",
    "http://[::1]:0",
    "http://[::1]:65536",
    "https://[::g]",
    "http://host]",
    "http://ho[st",
    "https://:443",
    "https://agentskills.io:",
    "https://agentskills.io:0",
    "https://agentskills.io:0443",
    "https://agentskills.io:65536",
    "https://agentskills.io:abc",
    "https://agentskills.io:443:80",
    "https://agentskills.io?a=1",
    "https://agentskills.io#frag",
];

const TRAVERSAL_AND_NON_LOOPBACK_URLS: &[&str] = &[
    "https://agentskills.io/a//b",
    "https://agentskills.io/.",
    "https://agentskills.io/..",
    "https://agentskills.io/a/../b",
    "https://agentskills.io/a/./b",
    "https://agentskills.io/%2e",
    "https://agentskills.io/%2E",
    "https://agentskills.io/%2e%2e",
    "https://agentskills.io/.%2e",
    "https://agentskills.io/%2e.",
    "https://agentskills.io/%2f",
    "https://agentskills.io/%5c",
    "https://agentskills.io/%3f",
    "https://agentskills.io/%23",
    "https://agentskills.io/%00",
    "https://agentskills.io/%252e%252e",
    "https://agentskills.io/%2",
    "https://agentskills.io/%zz",
    "http://agentskills.io/api/v1",
    "http://10.0.0.1:8080",
    "http://0.0.0.0:8080",
    "http://[::]:8080",
    "http://127..0.1:8080",
    "http://127.0.0.256:8080",
    "http://127.0.0.1.1:8080",
];

fn userinfo_url(scheme: &str, user: &str, pass: Option<&str>, host: &str) -> String {
    let mut url = String::from(scheme);
    url.push_str("://");
    if !user.is_empty() {
        url.push_str(user);
    }
    if let Some(secret) = pass {
        url.push(':');
        url.push_str(secret);
    }
    url.push('@');
    url.push_str(host);
    url
}

pub(super) fn sample_skill() -> Skill {
    Skill {
        name: "garden-plan".into(),
        content: "# Plan\n".into(),
        category: Some("planning".into()),
        description: None,
    }
}

pub(super) async fn read_request_and_auth(
    reader: &mut BufReader<tokio::net::TcpStream>,
) -> (String, Option<String>) {
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    let request_line = line.trim_end().to_string();
    let mut content_length = 0usize;
    let mut auth = None;
    loop {
        line.clear();
        let read = reader.read_line(&mut line).await.unwrap();
        if read == 0 || line == "\r\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse().unwrap();
            } else if k.eq_ignore_ascii_case("authorization") {
                auth = Some(v.trim().to_string());
            }
        }
    }
    if content_length > 0 {
        let mut body = vec![0u8; content_length];
        reader.read_exact(&mut body).await.unwrap();
    }
    (request_line, auth)
}

fn assert_all_invalid_urls(urls: &[String]) {
    for raw in urls {
        let err = validate_configured_url(raw).unwrap_err();
        assert!(matches!(err, SkillError::HubError(ref m) if m == "Invalid hub URL"));
    }
}

#[test]
fn rejects_malformed_and_ambiguous_raw_hub_urls() {
    let mut invalid: Vec<String> = MALFORMED_RAW_URLS.iter().map(|s| (*s).into()).collect();
    invalid.push(userinfo_url("https", "", None, "agentskills.io"));
    invalid.push(userinfo_url("https", "acct", None, "agentskills.io"));
    invalid.push(userinfo_url(
        "https",
        "acct",
        Some("secret"),
        "agentskills.io",
    ));
    assert_all_invalid_urls(&invalid);
}

#[test]
fn rejects_non_canonical_loopback_and_traversal_hub_urls() {
    let mut invalid: Vec<String> = TRAVERSAL_AND_NON_LOOPBACK_URLS
        .iter()
        .map(|s| (*s).into())
        .collect();
    for scheme in ["http", "https"] {
        for host in [
            "127.1",
            "0177.0.0.1",
            "127.00.0.1",
            "2130706433",
            "0x7f000001",
            "[0:0:0:0:0:0:0:1]",
            "[::ffff:127.0.0.1]",
            "[::127.0.0.1]",
            "sub.localhost",
            "localhost.",
            "\u{ff4c}ocalhost",
        ] {
            invalid.push(format!("{scheme}://{host}:8443/api/v1"));
        }
    }
    assert_all_invalid_urls(&invalid);
}

#[test]
fn accepts_valid_hub_urls_and_validates_skill_ids() {
    for (raw, expect_loopback) in [
        (DEFAULT_HUB_URL, false),
        ("https://agentskills.io/api/v1/", false),
        ("https://agentskills.io/.well-known/v1", false),
        ("https://agentskills.io/tenant%20a/v1", false),
        ("https://1.1.1.1:8443/api/v1", false),
        ("https://[2606:4700:4700::1111]:8443/api/v1", false),
        ("http://127.0.0.1:8080/api/v1", true),
        ("http://127.255.0.1:8080", true),
        ("https://127.0.0.1:8443/api/v1", true),
        ("http://[::1]:8080/api/v1", true),
        ("https://[::1]:8443/api/v1", true),
        ("http://localhost:8080/api/v1", true),
        ("http://LOCALHOST:8080", true),
        ("https://localhost:8443/api/v1", true),
    ] {
        let ep = validate_configured_url(raw).unwrap();
        assert_eq!(ep.is_loopback, expect_loopback);
    }

    let built = build_hub_endpoint("https://agentskills.io/api/v1/", &["skills", "été"]).unwrap();
    assert_eq!(built.url.path(), "/api/v1/skills/%C3%A9t%C3%A9");

    for bad_id in [
        "",
        ".",
        "..",
        "a/b",
        r"a\b",
        "a?b",
        "a#b",
        "100%",
        "%2e",
        "a\nb",
        "a\u{0085}b",
    ] {
        assert!(validate_skill_id(bad_id).is_err());
    }
    for ok_id in ["garden-plan", "été", "技能-1", "v1.2.3", ".hidden"] {
        assert!(validate_skill_id(ok_id).is_ok());
    }
}

#[test]
fn verify_built_endpoint_percent_decode_and_checked_len_enforce_invariants() {
    let base = Url::parse("https://agentskills.io/api/v1").unwrap();
    let with_user = Url::parse(&userinfo_url(
        "https",
        "acct",
        None,
        "agentskills.io/api/v1/skills",
    ))
    .unwrap();
    for bad in [
        Url::parse("https://other.example/api/v1/skills").unwrap(),
        Url::parse("https://agentskills.io/other/skills").unwrap(),
        Url::parse("https://agentskills.io/api/v1/skills/extra").unwrap(),
        Url::parse("https://agentskills.io/api/v1/wrong").unwrap(),
        Url::parse("https://agentskills.io/api/v1/skills?x=1").unwrap(),
        Url::parse("https://agentskills.io/api/v1/skills#f").unwrap(),
        with_user,
    ] {
        assert!(verify_built_endpoint(&base, &bad, &["skills"]).is_err());
    }
    assert_eq!(percent_decode_utf8("%C3%A9t%C3%A9").as_deref(), Some("été"));
    assert_eq!(percent_decode_utf8("%2"), None);
    assert_eq!(percent_decode_utf8("%zz"), None);
    assert_eq!(percent_decode_utf8("%ff"), None);
    assert_eq!(checked_next_body_len(usize::MAX, 1, usize::MAX), None);
    assert_eq!(checked_next_body_len(100, 0, 100), Some(100));
    assert_eq!(checked_next_body_len(100, 1, 100), None);
}

#[test]
fn debug_redacts_hub_urls_and_api_key_and_builder_errors_propagate() {
    let client = SkillsHubClient::with_base_url("https://secret-hub.example/api/v1", HUB_TEST_KEY);
    let dbg_client = format!("{client:?}");
    let dbg_pool = format!("{:?}", HubHttpClients::new(Duration::from_secs(1)).unwrap());
    let dbg_ep = format!(
        "{:?}",
        validate_configured_url("https://secret-hub.example/api/v1").unwrap()
    );
    for needle in ["secret-hub.example", HUB_TEST_KEY] {
        assert!(!dbg_client.contains(needle));
        assert!(!dbg_ep.contains(needle));
    }
    assert!(dbg_pool.contains("HubHttpClients"));
    assert!(dbg_ep.contains("ValidatedEndpoint"));

    let bad_https = HubHttpClients::from_builders(
        reqwest::Client::builder().user_agent("\r\n"),
        loopback_client_builder(Duration::from_secs(1)),
    );
    assert_eq!(bad_https.unwrap_err(), "HTTP client unavailable");
    let bad_loopback = HubHttpClients::from_builders(
        https_client_builder(Duration::from_secs(1)),
        reqwest::Client::builder().user_agent("\r\n"),
    );
    assert_eq!(bad_loopback.unwrap_err(), "HTTP client unavailable");
}

#[tokio::test]
async fn stored_client_failures_fail_closed_and_upload_validates_before_jwt() {
    let broken = SkillsHubClient::with_test_overrides(
        "https://agentskills.io/api/v1",
        HUB_TEST_KEY,
        Err("HTTP client unavailable"),
        Some(Duration::from_secs(1)),
    );
    assert!(broken
        .search_skills("q", None)
        .await
        .unwrap_err()
        .to_string()
        .contains("Search request failed: HTTP client unavailable"));
    assert!(broken
        .download_skill("s1")
        .await
        .unwrap_err()
        .to_string()
        .contains("Download request failed: HTTP client unavailable"));
    assert!(broken
        .upload_skill(&sample_skill())
        .await
        .unwrap_err()
        .to_string()
        .contains("Upload request failed: HTTP client unavailable"));

    // Untrusted URL + empty key must fail URL check BEFORE JWT generation.
    let untrusted = SkillsHubClient::with_base_url("http://untrusted.example/api/v1", "");
    let err = untrusted
        .upload_skill(&sample_skill())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("Invalid hub URL"));
    assert!(!err.contains("JWT") && !err.contains("untrusted.example"));
}

fn spawn_auth_and_prefix_server(
    listener: TcpListener,
) -> tokio::task::JoinHandle<Vec<(String, Option<String>)>> {
    tokio::spawn(async move {
        let mut seen = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), async {
            for reply in [
                "HTTP/1.1 200 OK\r\nContent-Length: 13\r\nConnection: close\r\n\r\n{\"skills\":[]}",
                "HTTP/1.1 404 Not Found\r\nContent-Length: 16\r\nConnection: close\r\n\r\nsecret-body-leak",
                "HTTP/1.1 201 Created\r\nContent-Length: 13\r\nConnection: close\r\n\r\n{\"id\":\"ok-1\"}",
            ] {
                let (socket, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(socket);
                seen.push(read_request_and_auth(&mut reader).await);
                reader.get_mut().write_all(reply.as_bytes()).await.unwrap();
            }
        })
        .await
        .unwrap();
        seen
    })
}

#[tokio::test]
async fn search_and_download_stay_anonymous_while_upload_uses_hs256_and_preserves_prefix() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = spawn_auth_and_prefix_server(listener);

    let client =
        SkillsHubClient::with_base_url(format!("http://{addr}/custom/api/v1/"), HUB_TEST_KEY);
    assert!(client.search_skills("q", None).await.unwrap().is_empty());
    let dl_err = client.download_skill("s1").await.unwrap_err().to_string();
    assert!(
        dl_err.contains("Download failed (404 Not Found)") && !dl_err.contains("secret-body-leak")
    );
    assert_eq!(client.upload_skill(&sample_skill()).await.unwrap(), "ok-1");

    let seen = server.await.unwrap();
    assert_eq!(seen[0].0, "POST /custom/api/v1/skills/search HTTP/1.1");
    assert_eq!(seen[0].1, None);
    assert_eq!(seen[1].0, "GET /custom/api/v1/skills/s1 HTTP/1.1");
    assert_eq!(seen[1].1, None);
    assert_eq!(seen[2].0, "POST /custom/api/v1/skills HTTP/1.1");
    let bearer = seen[2]
        .1
        .as_deref()
        .unwrap()
        .strip_prefix("Bearer ")
        .unwrap();
    assert_ne!(bearer, HUB_TEST_KEY);
    let key = jsonwebtoken::DecodingKey::from_secret(HUB_TEST_KEY.as_bytes()).unwrap();
    let val = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::HS256);
    let decoded = jsonwebtoken::decode::<HubClaims>(bearer, &key, &val).unwrap();
    assert_eq!(decoded.claims.sub, "hermes-agent");
}

fn spawn_redirect_server(
    listener: TcpListener,
    foreign_addr: std::net::SocketAddr,
) -> tokio::task::JoinHandle<()> {
    let loc = format!("http://{foreign_addr}/steal?leak=loc-secret");
    let redir = format!(
        "HTTP/1.1 302 Found\r\nLocation: {loc}\r\nContent-Length: 16\r\nConnection: close\r\n\r\nsecret-body-leak"
    );
    let replies = [
        redir.clone(),
        "HTTP/1.1 307 Temporary Redirect\r\nLocation: /same-origin-secret\r\nContent-Length: 16\r\nConnection: close\r\n\r\nsecret-body-leak".to_string(),
        redir,
        "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 16\r\nConnection: close\r\n\r\nsecret-body-leak".to_string(),
    ];
    tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(5), async {
            for reply in replies {
                let (socket, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(socket);
                let _ = read_request_and_auth(&mut reader).await;
                reader.get_mut().write_all(reply.as_bytes()).await.unwrap();
            }
        })
        .await
        .unwrap();
    })
}

async fn collect_redirect_and_status_errors(
    client: &SkillsHubClient,
) -> [(String, &'static str); 4] {
    let s1 = client
        .search_skills("q", None)
        .await
        .unwrap_err()
        .to_string();
    let d1 = client.download_skill("s1").await.unwrap_err().to_string();
    let u1 = client
        .upload_skill(&sample_skill())
        .await
        .unwrap_err()
        .to_string();
    let s2 = client
        .search_skills("q", None)
        .await
        .unwrap_err()
        .to_string();
    [
        (s1, "Search failed (302 Found): unexpected redirect"),
        (
            d1,
            "Download failed (307 Temporary Redirect): unexpected redirect",
        ),
        (u1, "Upload failed (302 Found): unexpected redirect"),
        (s2, "Search failed (500 Internal Server Error)"),
    ]
}

#[tokio::test]
async fn redirects_and_errors_never_follow_and_redact_sensitive_details() {
    let foreign = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let foreign_addr = foreign.local_addr().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = spawn_redirect_server(listener, foreign_addr);

    let client = SkillsHubClient::with_base_url(format!("http://{addr}/api/v1"), HUB_TEST_KEY);
    let addr_s = addr.to_string();
    let foreign_s = foreign_addr.to_string();
    let secrets = [
        "loc-secret",
        "same-origin-secret",
        "secret-body-leak",
        HUB_TEST_KEY,
        addr_s.as_str(),
        foreign_s.as_str(),
    ];
    for (actual, expected) in collect_redirect_and_status_errors(&client).await {
        assert!(actual.contains(expected));
        for secret in secrets {
            assert!(!actual.contains(secret));
        }
    }
    server.await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(30), foreign.accept())
            .await
            .is_err()
    );
}
