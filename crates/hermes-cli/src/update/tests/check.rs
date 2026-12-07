//! The check-only `update`.

use super::*;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use wiremock::matchers::header;

#[tokio::test]
async fn update_command_reports_when_the_proxy_refuses_github() {
    if !crate::isolated_test_profile::enter(
        "update::tests::check::update_command_reports_when_the_proxy_refuses_github",
    ) {
        return;
    }
    let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    std::env::set_var(
        "HTTPS_PROXY",
        format!("http://{}", proxy.local_addr().unwrap()),
    );

    let (result, request) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(check_for_updates(), async {
            let (socket, _) = proxy.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut request = String::new();
            socket.read_line(&mut request).await.unwrap();
            socket
                .get_mut()
                .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
            request
        })
    })
    .await
    .unwrap();
    assert!(
        request.starts_with("CONNECT api.github.com:443 "),
        "{request}"
    );
    assert!(matches!(
        result,
        Err(AgentError::Io(message)) if message.starts_with("Update check HTTP error for ")
    ));
}

#[tokio::test]
async fn release_check_names_the_repository_it_checked() {
    let server = MockServer::start().await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let repo = "fixture/releases";
    let current = env!("CARGO_PKG_VERSION");
    let release_url = "https://example.invalid/release";
    for (route, response, expected) in [
        (
            "/current",
            ResponseTemplate::new(200).set_body_json(json!({
                "tag_name": format!(" v{current} "),
                "html_url": release_url,
            })),
            format!("Reformed Agent v{current} is up to date with the latest release of {repo}"),
        ),
        (
            "/different",
            ResponseTemplate::new(200).set_body_json(json!({
                "tag_name": "v999.0.0",
                "name": "Preview",
                "html_url": release_url,
            })),
            format!("Latest release of {repo}: v999.0.0 (Preview), {release_url}"),
        ),
        (
            "/missing",
            ResponseTemplate::new(404),
            format!("No published GitHub release found for repository '{repo}'"),
        ),
        (
            "/unavailable",
            ResponseTemplate::new(503).set_body_string("please retry"),
            "503 Service Unavailable — please retry".to_string(),
        ),
    ] {
        Mock::given(method("GET"))
            .and(path(route))
            .and(header("Accept", "application/vnd.github+json"))
            .respond_with(response)
            .expect(1)
            .mount(&server)
            .await;
        let report = check_release(client.get(format!("{}{route}", server.uri())), repo)
            .await
            .unwrap();
        assert!(report.contains(&expected), "{route}: {report}");
    }

    Mock::given(method("GET"))
        .and(path("/invalid"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"tag_name": 1})))
        .expect(1)
        .mount(&server)
        .await;
    let invalid = client.get(format!("{}/invalid", server.uri()));
    for (request, context) in [
        (invalid, "Update check parse error:"),
        (
            client.get("not a URL"),
            "Update check HTTP error for fixture/releases:",
        ),
    ] {
        let error = check_release(request, repo).await.unwrap_err();
        assert!(matches!(error, AgentError::Io(message) if message.starts_with(context)));
    }
}
