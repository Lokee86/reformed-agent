#[path = "support/isolated_hermes.rs"]
mod isolated_hermes;

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{ChildStdin, ChildStdout};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn select(
    menu: &mut Lines<BufReader<ChildStdout>>,
    input: &mut ChildStdin,
    label_prefix: &str,
) -> String {
    let mut observed = String::new();
    while let Some(line) = menu.next_line().await.expect("read setup menu") {
        observed.push_str(&line);
        observed.push('\n');
        let Some((marker, label)) = line.trim().split_once(". ") else {
            continue;
        };
        if !label.starts_with(label_prefix) {
            continue;
        }
        // Numbered checklist rows add a selection marker before the number.
        let Some(Ok(choice)) = marker
            .split_whitespace()
            .next_back()
            .map(str::parse::<usize>)
        else {
            continue;
        };
        input
            .write_all(format!("{choice}\n").as_bytes())
            .await
            .expect("choose setup option");
        return observed;
    }
    panic!("setup exited before offering {label_prefix}");
}

async fn run_setup(
    home: &Path,
    catalogue_url: &str,
    mode: &str,
    model_choice: &str,
    answers: &str,
    tool_to_enable: Option<&str>,
) -> String {
    tokio::time::timeout(Duration::from_secs(30), async {
        let mut child = isolated_hermes::isolated_hermes(home)
            .env("OLLAMA_BASE_URL", catalogue_url)
            .env("HTTP_PROXY", "http://127.0.0.1:1")
            .env("HTTPS_PROXY", "http://127.0.0.1:1")
            .env("NO_PROXY", "127.0.0.1")
            .arg("setup")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start setup CLI");
        let mut menu = BufReader::new(child.stdout.take().expect("setup stdout")).lines();
        let mut input = child.stdin.take().expect("setup stdin");

        select(&mut menu, &mut input, mode).await;
        select(&mut menu, &mut input, "Ollama Local").await;
        select(&mut menu, &mut input, model_choice).await;
        input
            .write_all(answers.as_bytes())
            .await
            .expect("finish setup");
        if let Some(tool) = tool_to_enable {
            select(&mut menu, &mut input, tool).await;
            input.write_all(b"\n").await.expect("confirm tools setup");
        }
        drop(input);

        let mut stdout = String::new();
        menu.into_inner()
            .read_to_string(&mut stdout)
            .await
            .expect("read setup result");
        assert!(
            child.wait().await.expect("wait for setup CLI").success(),
            "{stdout}"
        );
        assert!(stdout.contains("Setup complete!"), "{stdout}");
        stdout
    })
    .await
    .expect("setup CLI timed out")
}

#[tokio::test]
async fn setup_can_decline_oauth_and_keep_a_manual_key_in_the_vault() {
    let sandbox = tempfile::tempdir().unwrap();
    let proxy = MockServer::start().await;
    assert!(proxy.address().ip().is_loopback());
    let key = "fixture-setup-key";
    let answers = format!("n\n{key}\ny\n");
    let stdout = run_authenticated_setup(
        isolated_hermes::isolated_hermes(sandbox.path()),
        &proxy.uri(),
        "OpenAI (OAuth/API key)",
        &answers,
        Some("fixture-manual-model"),
    )
    .await;
    assert!(
        stdout.contains("Stored OpenAI key in encrypted vault"),
        "{stdout}"
    );
    assert!(!stdout.contains(key));

    let home = sandbox.path().join("hermes");
    let config_path = home.join("config.yaml");
    let config = hermes_config::load_user_config_file(&config_path).unwrap();
    assert_eq!(config.model.as_deref(), Some("openai:fixture-manual-model"));
    assert!(home.join("auth/tokens.json").is_file());
    assert!(!std::fs::read_to_string(config_path).unwrap().contains(key));

    let result = tokio::time::timeout(
        Duration::from_secs(15),
        isolated_hermes::isolated_hermes(sandbox.path())
            .env("HTTP_PROXY", proxy.uri())
            .env("HTTPS_PROXY", proxy.uri())
            .args(["secrets", "list"])
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(result.status.success(), "{result:?}");
    let listed = String::from_utf8_lossy(&result.stdout);
    assert!(
        listed.contains("openai (env: HERMES_OPENAI_API_KEY)"),
        "{listed}"
    );
    assert!(!listed.contains(key));
}

#[tokio::test]
async fn quick_setup_imports_the_selected_providers_local_oauth_session() {
    use hermes_cli::auth::{CODEX_OAUTH_CLIENT_ID, CODEX_OAUTH_TOKEN_URL, DEFAULT_CODEX_BASE_URL};

    let proxy = MockServer::start().await;
    assert!(proxy.address().ip().is_loopback());
    let token = "local-oauth-setup-fixture";
    for (provider, menu_label, display, answers, model_after_picker) in [
        (
            "openai",
            "OpenAI (OAuth/API key)",
            "OpenAI",
            "y\n",
            Some("fixture-import-model"),
        ),
        (
            "openai-codex",
            "OpenAI Codex",
            "OpenAI Codex",
            "y\nfixture-import-model\n",
            None,
        ),
    ] {
        let sandbox = tempfile::tempdir().unwrap();
        let fixture = sandbox.path().join("fixture-import.json");
        std::fs::write(
            &fixture,
            serde_json::json!({"tokens": {"access_token": token}}).to_string(),
        )
        .unwrap();
        let mut command = isolated_hermes::isolated_hermes(sandbox.path());
        command.env("HERMES_CODEX_AUTH_FILE", &fixture);
        let stdout = run_authenticated_setup(
            command,
            &proxy.uri(),
            menu_label,
            answers,
            model_after_picker,
        )
        .await;
        assert!(
            stdout.contains(&format!("Detected existing {display} OAuth session")),
            "{stdout}"
        );
        assert!(
            stdout.contains(&format!("Stored {display} key in encrypted vault")),
            "{stdout}"
        );
        assert!(!stdout.contains(token));

        let home = sandbox.path().join("hermes");
        let config_path = home.join("config.yaml");
        let config = hermes_config::load_user_config_file(&config_path).unwrap();
        assert_eq!(
            config.model,
            Some(format!("{provider}:fixture-import-model"))
        );
        let settings = &config.llm_providers[provider];
        assert_eq!(settings.base_url.as_deref(), Some(DEFAULT_CODEX_BASE_URL));
        assert_eq!(
            settings.oauth_token_url.as_deref(),
            Some(CODEX_OAUTH_TOKEN_URL)
        );
        assert_eq!(
            settings.oauth_client_id.as_deref(),
            Some(CODEX_OAUTH_CLIENT_ID)
        );
        assert!(settings.api_key.is_none());
        assert!(home.join("auth/tokens.json").is_file());
        assert!(!std::fs::read_to_string(config_path)
            .unwrap()
            .contains(token));
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn quick_setup_reuses_anthropic_and_qwen_oauth_without_refreshing() {
    use hermes_cli::auth::{
        ANTHROPIC_OAUTH_CLIENT_ID, ANTHROPIC_OAUTH_TOKEN_URL, QWEN_OAUTH_CLIENT_ID,
        QWEN_OAUTH_TOKEN_URL,
    };

    let proxy = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/fixture-token"))
        .respond_with(ResponseTemplate::new(503))
        .expect(0)
        .mount(&proxy)
        .await;
    let origin = proxy.uri();
    let access = "synthetic-setup-oauth-access";
    let expires = jiff::Timestamp::now().as_millisecond() + 3_600_000;
    for (provider, menu, source_var, fixture, receipt, token_url, client_id) in [
        (
            "anthropic",
            "Anthropic",
            "CLAUDE_CODE_CREDENTIALS_FILE",
            serde_json::json!({"claudeAiOauth": {
                "accessToken": access,
                "expiresAt": expires
            }}),
            "Detected existing Anthropic OAuth session",
            ANTHROPIC_OAUTH_TOKEN_URL,
            ANTHROPIC_OAUTH_CLIENT_ID,
        ),
        (
            "qwen-oauth",
            "Qwen OAuth",
            "HERMES_QWEN_CLI_AUTH_FILE",
            serde_json::json!({"access_token": access, "expiry_date": expires}),
            "Saved Qwen OAuth state",
            QWEN_OAUTH_TOKEN_URL,
            QWEN_OAUTH_CLIENT_ID,
        ),
    ] {
        let sandbox = tempfile::tempdir().unwrap();
        let source = sandbox.path().join("oauth-fixture.json");
        let contents = fixture.to_string();
        std::fs::write(&source, &contents).unwrap();
        let mut command = isolated_hermes::isolated_hermes(sandbox.path());
        command
            .env(source_var, &source)
            .env(
                "HERMES_ANTHROPIC_OAUTH_TOKEN_URL",
                format!("{origin}/fixture-token"),
            )
            .env(
                "HERMES_QWEN_OAUTH_TOKEN_URL",
                format!("{origin}/fixture-token"),
            );
        let stdout = run_authenticated_setup(command, &origin, menu, "y\n", None).await;
        assert!(stdout.contains(receipt), "{stdout}");
        assert!(
            stdout.contains(&format!("Stored {menu} key in encrypted vault")),
            "{stdout}"
        );
        assert!(!stdout.contains(access));
        assert_eq!(std::fs::read_to_string(&source).unwrap(), contents);

        let home = sandbox.path().join("hermes");
        let config_path = home.join("config.yaml");
        let config = hermes_config::load_user_config_file(&config_path).unwrap();
        assert!(config.model.unwrap().starts_with(&format!("{provider}:")));
        let settings = &config.llm_providers[provider];
        assert_eq!(settings.oauth_token_url.as_deref(), Some(token_url));
        assert_eq!(settings.oauth_client_id.as_deref(), Some(client_id));
        assert!(settings.api_key.is_none());
        assert!(home.join("auth").join("tokens.json").is_file());
        assert!(!std::fs::read_to_string(config_path)
            .unwrap()
            .contains(access));
    }
    proxy.verify().await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn quick_setup_saves_the_gemini_provider_and_keeps_the_key_out_of_config() {
    let sandbox = tempfile::tempdir().unwrap();
    let auth_file = sandbox.path().join("gemini-fixture.json");
    let server = MockServer::start().await;
    let origin = server.uri();
    let access = "synthetic-gemini-setup-access";
    let refresh = "synthetic-gemini-setup-refresh";
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": access,
            "refresh_token": refresh,
            "expires_in": 3600,
        })))
        .expect(1)
        .mount(&server)
        .await;

    let stdout = tokio::time::timeout(Duration::from_secs(30), async {
        let mut child = isolated_hermes::isolated_hermes(sandbox.path())
            // The fixture server rejects unmatched requests, including the user-info tunnel.
            .env("PATH", sandbox.path())
            .env("HTTP_PROXY", &origin)
            .env("HTTPS_PROXY", &origin)
            .env("NO_PROXY", "127.0.0.1")
            .env("HERMES_GEMINI_OAUTH_FILE", &auth_file)
            .env("HERMES_GEMINI_OAUTH_TOKEN_URL", format!("{origin}/token"))
            .env("HERMES_GEMINI_CLIENT_ID", "fixture-gemini-client")
            .env(
                "HERMES_GEMINI_CLIENT_SECRET",
                "fixture-gemini-client-secret",
            )
            .env("HERMES_GEMINI_PROJECT_ID", "fixture-project")
            .arg("setup")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start Gemini setup");
        let mut menu = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut input = child.stdin.take().unwrap();
        select(&mut menu, &mut input, "Quick setup").await;
        select(&mut menu, &mut input, "Google Gemini CLI").await;
        input.write_all(b"y\n").await.unwrap();
        drop(input);

        let authorization = loop {
            let line = menu
                .next_line()
                .await
                .unwrap()
                .expect("Gemini authorisation URL");
            if line.trim().starts_with("https://accounts.google.com/") {
                break reqwest::Url::parse(line.trim()).unwrap();
            }
        };
        let parameters: std::collections::HashMap<_, _> =
            authorization.query_pairs().into_owned().collect();
        let mut callback = reqwest::Url::parse(&parameters["redirect_uri"]).unwrap();
        assert_eq!(callback.scheme(), "http");
        assert_eq!(callback.host_str(), Some("127.0.0.1"));
        assert_eq!(callback.path(), "/oauth2callback");
        callback
            .query_pairs_mut()
            .append_pair("state", &parameters["state"])
            .append_pair("code", "fixture-authorization");
        let response = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap()
            .get(callback)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);

        let mut stdout = String::new();
        menu.into_inner().read_to_string(&mut stdout).await.unwrap();
        assert!(child.wait().await.unwrap().success(), "{stdout}");
        stdout
    })
    .await
    .expect("Gemini setup timed out");

    assert!(
        stdout.contains("Saved Google Gemini OAuth state"),
        "{stdout}"
    );
    assert!(stdout.contains("Setup complete!"), "{stdout}");
    assert!(!stdout.contains(access));
    let state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(auth_file).unwrap()).unwrap();
    assert_eq!(state["access"], access);
    assert_eq!(state["project_id"], "fixture-project");
    let home = sandbox.path().join("hermes");
    let store = hermes_auth::FileTokenStore::new(home.join("auth/tokens.json"))
        .await
        .unwrap();
    let credential = store.get("google-gemini-cli").await.unwrap();
    assert_eq!(credential.access_token, access);
    assert_eq!(credential.refresh_token.as_deref(), Some(refresh));
    let config_path = home.join("config.yaml");
    let config = hermes_config::load_user_config_file(&config_path).unwrap();
    assert!(config.model.unwrap().starts_with("google-gemini-cli:"));
    let settings = &config.llm_providers["google-gemini-cli"];
    assert_eq!(
        settings.base_url.as_deref(),
        Some(hermes_cli::auth::DEFAULT_GEMINI_CLOUDCODE_BASE_URL)
    );
    assert!(settings.api_key.is_none());
    assert!(!std::fs::read_to_string(config_path)
        .unwrap()
        .contains(access));
    server.verify().await;
}

#[cfg(unix)]
#[tokio::test]
async fn quick_setup_refreshes_imported_nous_credentials_and_saves_managed_tools_preference() {
    use base64::{engine::general_purpose, Engine as _};
    use serde_json::json;
    use wiremock::matchers::header;

    let server = MockServer::start().await;
    let portal = server.uri();
    let inference_url = format!("{portal}/inference/v1");
    let sealing_key = general_purpose::STANDARD.encode([0u8; 32]);
    let initial_refresh = "setup-original-renewal";
    let rotated_refresh = "setup-rotated-renewal";
    let fixture_token = |subject| {
        let payload = json!({
            "sub": subject,
            "exp": jiff::Timestamp::now().as_second() + 3600,
            "scope": "inference:invoke",
        });
        format!(
            "e30.{}.fixture",
            general_purpose::URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap())
        )
    };
    let original = fixture_token("original");
    let rotated = fixture_token("rotated");
    Mock::given(method("POST"))
        .and(path("/api/oauth/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": rotated,
            "refresh_token": rotated_refresh,
            "expires_in": 3600,
            "scope": "inference:invoke",
        })))
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/inference/v1/models"))
        .and(header("authorization", format!("Bearer {rotated}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{"id": "fixture-nous-model"}],
        })))
        .expect(2)
        .mount(&server)
        .await;

    for (index, (answer, setting)) in [("y\ny\n", "1"), ("y\nn\n", "0")].into_iter().enumerate() {
        let sandbox = tempfile::tempdir().unwrap();
        let source = sandbox.path().join("nous-import-fixture.json");
        let home = sandbox.path().join("hermes");
        std::fs::create_dir_all(home.join("auth")).unwrap();
        std::fs::write(
            &source,
            serde_json::to_vec(&json!({
                "portal_base_url": portal,
                "inference_base_url": inference_url,
                "client_id": "setup-fixture-client",
                "scope": "inference:invoke",
                "token_type": "Bearer",
                "access_token": original,
                "refresh_token": initial_refresh,
                "obtained_at": hermes_core::time::now_rfc3339(),
            }))
            .unwrap(),
        )
        .unwrap();

        let stderr_path = sandbox.path().join("setup.stderr");
        let mut command = isolated_hermes::isolated_hermes(sandbox.path());
        command
            .env("NO_PROXY", "127.0.0.1")
            .env("HERMES_NOUS_OAUTH_FILE", &source)
            .env("HERMES_PORTAL_BASE_URL", &portal)
            .env("NOUS_INFERENCE_BASE_URL", &inference_url)
            .env("HERMES_TOKEN_STORE_KEY_B64", &sealing_key)
            .stderr(Stdio::from(std::fs::File::create(&stderr_path).unwrap()));
        let stdout = run_authenticated_setup(
            command,
            &portal,
            "Nous",
            answer,
            Some("fixture-setup-model"),
        )
        .await;
        assert!(stdout.contains("Detected existing Nous OAuth session"));
        assert!(stdout.contains("Enable Nous managed tool-gateway integrations"));
        assert!(stdout.contains("Stored Nous key in encrypted vault"));
        assert!(stdout.contains("fixture-nous-model"));

        let requests = server.received_requests().await.unwrap();
        let exchanges: Vec<_> = requests
            .iter()
            .filter(|request| request.url.path() == "/api/oauth/token")
            .collect();
        assert_eq!(exchanges.len(), index + 1);
        let exchange = exchanges[index];
        let mut form_url = exchange.url.clone();
        form_url.set_query(Some(std::str::from_utf8(&exchange.body).unwrap()));
        let form: std::collections::HashMap<_, _> = form_url.query_pairs().into_owned().collect();
        assert_eq!(form.len(), 3);
        assert_eq!(form["grant_type"], "refresh_token");
        assert_eq!(form["client_id"], "setup-fixture-client");
        assert_eq!(form["refresh_token"], initial_refresh);
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.url.path() == "/inference/v1/models")
                .count(),
            index + 1
        );

        let config_path = home.join("config.yaml");
        let config = hermes_config::load_user_config_file(&config_path).unwrap();
        assert_eq!(config.model.as_deref(), Some("nous:fixture-setup-model"));
        let nous = &config.llm_providers["nous"];
        assert_eq!(nous.base_url.as_deref(), Some(inference_url.as_str()));
        assert_eq!(
            nous.oauth_token_url.as_deref(),
            Some(format!("{portal}/api/oauth/token").as_str())
        );
        assert_eq!(
            nous.oauth_client_id.as_deref(),
            Some("setup-fixture-client")
        );
        assert!(nous.api_key.is_none());
        assert!(home.join("auth/tokens.json").is_file());
        let generated_settings = std::fs::read_to_string(home.join(".env")).unwrap();
        assert!(generated_settings
            .lines()
            .filter_map(hermes_config::dotenv_assignment)
            .any(|(key, value)| key == "HERMES_ENABLE_NOUS_MANAGED_TOOLS" && value == setting));

        let stderr = std::fs::read_to_string(stderr_path).unwrap();
        let saved_config = std::fs::read_to_string(config_path).unwrap();
        for output in [&stdout, &stderr, &saved_config, &generated_settings] {
            for value in [
                original.as_str(),
                rotated.as_str(),
                initial_refresh,
                rotated_refresh,
            ] {
                assert!(
                    !output.contains(value),
                    "setup exposed a fixture credential"
                );
            }
        }

        let fresh = tokio::time::timeout(
            Duration::from_secs(15),
            isolated_hermes::isolated_hermes(sandbox.path())
                .env("HERMES_TOKEN_STORE_KEY_B64", &sealing_key)
                .env("HTTP_PROXY", &portal)
                .env("HTTPS_PROXY", &portal)
                .args(["secrets", "list"])
                .output(),
        )
        .await
        .expect("vault listing timed out")
        .unwrap();
        assert!(fresh.status.success(), "{fresh:?}");
        assert!(String::from_utf8_lossy(&fresh.stdout).contains("nous (env: NOUS_API_KEY)"));
    }
    server.verify().await;
}

#[tokio::test]
async fn quick_setup_keeps_provider_specific_authentication_prompts() {
    let proxy = MockServer::start().await;
    for (menu, provider, answer, guidance) in [
        (
            "Nous",
            "nous",
            "n\n\n",
            "Nous managed tool-gateway integrations require Nous OAuth login",
        ),
        (
            "AWS Bedrock",
            "bedrock",
            "",
            "AWS Bedrock uses AWS credential chain (env/profile/role). Skipping API key prompt.",
        ),
    ] {
        let sandbox = tempfile::tempdir().unwrap();
        let mut command = isolated_hermes::isolated_hermes(sandbox.path());
        command.env("AWS_REGION", "ap-southeast-2");
        let stdout =
            run_authenticated_setup(command, &proxy.uri(), menu, answer, Some("fixture-model"))
                .await;
        assert!(stdout.contains(guidance), "{stdout}");
        let home = sandbox.path().join("hermes");
        let config = hermes_config::load_user_config_file(&home.join("config.yaml")).unwrap();
        assert_eq!(
            config.model.as_deref(),
            Some(format!("{provider}:fixture-model").as_str())
        );
        assert!(config
            .llm_providers
            .get(provider)
            .is_none_or(|settings| settings.api_key.is_none()));
        assert!(!home.join("auth/tokens.json").exists());
    }
}

async fn run_authenticated_setup(
    mut command: tokio::process::Command,
    proxy: &str,
    provider: &str,
    answers: &str,
    model_after_picker: Option<&str>,
) -> String {
    tokio::time::timeout(Duration::from_secs(30), async {
        let mut child = command
            .env("HTTP_PROXY", proxy)
            .env("HTTPS_PROXY", proxy)
            .env("ALL_PROXY", proxy)
            .arg("setup")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut menu = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut input = child.stdin.take().unwrap();
        select(&mut menu, &mut input, "Quick setup").await;
        select(&mut menu, &mut input, provider).await;
        input.write_all(answers.as_bytes()).await.unwrap();
        let mut stdout = String::new();
        if let Some(model) = model_after_picker {
            stdout = select(&mut menu, &mut input, "Custom model ID").await;
            input
                .write_all(format!("{model}\n").as_bytes())
                .await
                .unwrap();
        }
        drop(input);
        menu.into_inner().read_to_string(&mut stdout).await.unwrap();
        assert!(child.wait().await.unwrap().success(), "{stdout}");
        assert!(stdout.contains("Setup complete!"), "{stdout}");
        stdout
    })
    .await
    .expect("authenticated setup timed out")
}

#[tokio::test]
async fn setup_discovers_a_local_model_and_preserves_existing_configuration() {
    let service = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [
                {"id": "  fixture-catalog-model  "},
                {"id": "FIXTURE-CATALOG-MODEL"},
                {"id": ""},
                {"unknown": true}
            ]
        })))
        // The quick rerun reuses the persisted catalogue from full setup.
        .expect(1)
        .mount(&service)
        .await;
    let catalogue_url = format!("{}/v1", service.uri());
    let sandbox = tempfile::tempdir().expect("temporary CLI home");
    let home = sandbox.path().join("hermes");

    let full = run_setup(
        sandbox.path(),
        &catalogue_url,
        "Full setup",
        "ollama-local:fixture-catalog-model",
        "Fixture persona\nn\n",
        None,
    )
    .await;
    assert!(full.contains("Wrote config.yaml"), "{full}");
    assert!(full.contains("Created default profile"), "{full}");
    assert!(full.contains("Created SOUL.md"), "{full}");
    let config_path = home.join("config.yaml");
    let config =
        hermes_config::load_user_config_file(&config_path).expect("generated configuration");
    assert_eq!(
        config.model.as_deref(),
        Some("ollama-local:fixture-catalog-model")
    );
    assert_eq!(config.personality.as_deref(), Some("Fixture persona"));
    let profile_path = home.join("profiles/default.yaml");
    let profile = std::fs::read_to_string(&profile_path).expect("generated profile");
    assert!(profile.contains("model: ollama-local:fixture-catalog-model"));
    assert!(profile.contains("personality: Fixture persona"));

    let original = std::fs::read(&config_path).expect("original configuration");
    let soul_path = home.join("SOUL.md");
    std::fs::write(&soul_path, "# Fixture prompt\n").expect("personalised prompt");
    let quick = run_setup(
        sandbox.path(),
        &catalogue_url,
        "Quick setup",
        "ollama-local:fixture-catalog-model",
        "n\n",
        None,
    )
    .await;
    assert!(quick.contains("Keeping existing config.yaml"), "{quick}");
    assert_eq!(
        std::fs::read(&config_path).expect("preserved configuration"),
        original
    );
    assert_eq!(
        std::fs::read_to_string(profile_path).expect("preserved profile"),
        profile
    );
    assert_eq!(
        std::fs::read_to_string(soul_path).expect("preserved prompt"),
        "# Fixture prompt\n"
    );
}

#[tokio::test]
async fn setup_preserves_the_local_key_source_and_accepts_a_qualified_model() {
    let catalogue = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [{"id": "fixture-catalog-model"}]
        })))
        .expect(2)
        .mount(&catalogue)
        .await;
    let catalogue_url = format!("{}/v1", catalogue.uri());
    let model = "ollama-local:fixture-manual-model";

    for (answers, expected_key) in [
        ("\n", None),
        ("fixture-manual-value\nn\n", Some("fixture-manual-value")),
    ] {
        let sandbox = tempfile::tempdir().expect("temporary CLI home");
        let mut command = isolated_hermes::isolated_hermes(sandbox.path());
        command
            .env("OLLAMA_BASE_URL", &catalogue_url)
            .env("OLLAMA_API_KEY", "fixture-environment-value")
            .env("NO_PROXY", "127.0.0.1");

        let stdout = run_authenticated_setup(
            command,
            "http://127.0.0.1:1",
            "Ollama Local",
            answers,
            Some(model),
        )
        .await;
        assert!(
            stdout.contains("Ollama Local API key (optional"),
            "{stdout}"
        );
        let config =
            hermes_config::load_user_config_file(&sandbox.path().join("hermes/config.yaml"))
                .expect("generated configuration");
        assert_eq!(config.model.as_deref(), Some(model));
        assert_eq!(
            config.llm_providers["ollama-local"].api_key.as_deref(),
            expected_key
        );
    }
}

#[tokio::test]
async fn setup_saves_a_custom_model_when_the_local_catalogue_is_unavailable() {
    let catalogue = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&catalogue)
        .await;
    let sandbox = tempfile::tempdir().expect("temporary CLI home");

    let result = run_setup(
        sandbox.path(),
        &format!("{}/v1", catalogue.uri()),
        "Full setup",
        "Custom model ID",
        "  fixture-model  \nfixture-personality\nn\n",
        None,
    )
    .await;
    assert!(
        result.contains("personalities/fixture-personality.md"),
        "{result}"
    );
    let home = sandbox.path().join("hermes");
    let config = hermes_config::load_user_config_file(&home.join("config.yaml"))
        .expect("generated configuration");
    assert_eq!(config.model.as_deref(), Some("ollama-local:fixture-model"));
    assert_eq!(config.personality.as_deref(), Some("fixture-personality"));
    let profile =
        std::fs::read_to_string(home.join("profiles/default.yaml")).expect("generated profile");
    let profile: serde_yaml::Value = serde_yaml::from_str(&profile).expect("parse profile");
    assert_eq!(
        profile["model"].as_str(),
        Some("ollama-local:fixture-model")
    );
    assert_eq!(profile["personality"].as_str(), Some("fixture-personality"));
}

#[tokio::test]
async fn vertex_setup_saves_custom_models_and_uses_or_replaces_project_defaults() {
    let sandbox = tempfile::tempdir().expect("temporary CLI home");
    let home = sandbox.path().join("hermes");
    std::fs::create_dir(&home).unwrap();
    let config_path = home.join("config.yaml");
    std::fs::write(
        &config_path,
        "vertex:\n  project_id: fixture-existing-project\n  region: us-central1\nmax_turns: 12\n",
    )
    .unwrap();
    for (project, entered_region, region, custom_model, credential_path) in [
        ("", "", "us-central1", "fixture-gemini-standard", None),
        (
            "fixture-new-project",
            "europe-west4",
            "europe-west4",
            "vertex:fixture-gemini-advanced",
            Some(sandbox.path().join("nonexistent-fixture-credentials.json")),
        ),
    ] {
        let expected_project = if project.is_empty() {
            "fixture-existing-project"
        } else {
            project
        };
        let expected_model = if custom_model.contains(':') {
            custom_model.to_string()
        } else {
            format!("vertex:{custom_model}")
        };
        tokio::time::timeout(Duration::from_secs(30), async {
            let mut command = isolated_hermes::isolated_hermes(sandbox.path());
            command
                .env("HTTP_PROXY", "http://127.0.0.1:1")
                .env("HTTPS_PROXY", "http://127.0.0.1:1")
                .arg("setup")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped());
            if let Some(path) = credential_path {
                command.env("VERTEX_CREDENTIALS_PATH", path);
            }
            let mut child = command.spawn().expect("start Vertex setup");
            let mut menu = BufReader::new(child.stdout.take().unwrap()).lines();
            let mut input = child.stdin.take().unwrap();
            select(&mut menu, &mut input, "Quick setup").await;
            select(&mut menu, &mut input, "Google Vertex AI").await;
            input
                .write_all(format!("{project}\n{entered_region}\n").as_bytes())
                .await
                .unwrap();
            select(&mut menu, &mut input, "Custom model ID").await;
            input
                .write_all(format!("{custom_model}\ny\n").as_bytes())
                .await
                .unwrap();
            drop(input);
            let mut stdout = String::new();
            menu.into_inner().read_to_string(&mut stdout).await.unwrap();
            assert!(child.wait().await.unwrap().success(), "{stdout}");
            assert!(stdout.contains("Wrote config.yaml"), "{stdout}");
            assert!(stdout.contains("Setup complete!"), "{stdout}");
        })
        .await
        .expect("Vertex setup timed out");
        let config = hermes_config::load_user_config_file(&config_path).unwrap();
        assert_eq!(config.vertex.project_id.as_deref(), Some(expected_project));
        assert_eq!(config.vertex.region.as_deref(), Some(region));
        assert_eq!(config.model.as_deref(), Some(expected_model.as_str()));
        assert_eq!(config.personality.as_deref(), Some("default"));
        assert_eq!(config.max_turns, 250);
    }
}

#[tokio::test]
async fn full_setup_can_skip_all_preselected_optional_sections() {
    let catalogue = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [{"id": "fixture-catalog-model"}]
        })))
        .expect(1)
        .mount(&catalogue)
        .await;

    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path().join("hermes");
    let memories = home.join("memories");
    std::fs::create_dir_all(&memories).unwrap();
    std::fs::write(memories.join("MEMORY.md"), "Keep my working notes.\n").unwrap();
    std::fs::write(memories.join("USER.md"), "Keep my preferences.\n").unwrap();
    let config_path = home.join("config.yaml");
    let original = "\
platforms:
  telegram:
    enabled: true
tools_config:
  disabled: [todo]
mcp_servers:
  - name: Sentrux
    url: http://127.0.0.1:1
";
    std::fs::write(&config_path, original).unwrap();

    let result = run_setup(
        sandbox.path(),
        &format!("{}/v1", catalogue.uri()),
        "Full setup",
        "ollama-local:fixture-catalog-model",
        "\nn\n\n1\n2\n3\n4\n\n",
        None,
    )
    .await;

    for label in [
        "Messaging platforms",
        "Tools (interactive",
        "Memory backend setup",
        "Sentrux MCP setup",
    ] {
        let first_row = result.lines().find(|line| line.contains(label)).unwrap();
        assert!(first_row.contains("[✓]"), "{first_row}");
    }
    assert!(result.contains("none selected"), "{result}");
    assert!(!result.contains("Opening "), "{result}");
    assert_eq!(std::fs::read_to_string(config_path).unwrap(), original);
    assert_eq!(
        std::fs::read_to_string(memories.join("MEMORY.md")).unwrap(),
        "Keep my working notes.\n"
    );
    assert_eq!(
        std::fs::read_to_string(memories.join("USER.md")).unwrap(),
        "Keep my preferences.\n"
    );
}

#[tokio::test]
async fn full_setup_keeps_disabled_tools_and_initialises_selected_backends() {
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path().join("hermes");
    let memories = home.join("memories");
    std::fs::create_dir_all(&memories).unwrap();
    std::fs::write(memories.join("MEMORY.md"), "Keep these notes.\n").unwrap();
    std::fs::write(home.join(".memory_disabled"), "").unwrap();
    let config_path = home.join("config.yaml");
    std::fs::write(
        &config_path,
        "tools_config:\n  disabled: [fixture_custom_disabled, todo]\n",
    )
    .unwrap();

    let output = run_setup(
        sandbox.path(),
        "fixture-invalid-url",
        "Full setup",
        "Custom model ID",
        "ollama-local:fixture-model\n\nn\n\n3\n4\n\n\n",
        None,
    )
    .await;
    for message in [
        "Updated tools setup:",
        "Initialized file memory backend.",
        "Configured MCP server 'sentrux'",
    ] {
        assert!(output.contains(message), "{output}");
    }
    let config = hermes_config::load_user_config_file(&config_path).unwrap();
    assert!(config
        .tools_config
        .enabled
        .iter()
        .any(|name| name == "terminal"));
    assert!(!config
        .tools_config
        .enabled
        .iter()
        .any(|name| name == "todo"));
    for name in ["fixture_custom_disabled", "todo"] {
        assert!(config
            .tools_config
            .disabled
            .iter()
            .any(|disabled| disabled == name));
    }
    assert_eq!(
        std::fs::read_to_string(memories.join("MEMORY.md")).unwrap(),
        "Keep these notes.\n"
    );
    assert!(std::fs::read_to_string(memories.join("USER.md"))
        .unwrap()
        .starts_with("# Hermes USER\n"));
    assert!(!home.join(".memory_disabled").exists());

    let sentrux = config
        .mcp_servers
        .iter()
        .find(|entry| entry.name == "sentrux")
        .unwrap();
    assert_eq!(sentrux.command.as_deref(), Some("sentrux --mcp"));
    assert!(sentrux.supports_parallel_tool_calls);
    let servers: serde_json::Value =
        serde_json::from_slice(&std::fs::read(home.join("mcp_servers.json")).unwrap()).unwrap();
    assert_eq!(servers["sentrux"]["command"], "sentrux");
    assert_eq!(servers["sentrux"]["args"], serde_json::json!(["--mcp"]));
    assert_eq!(servers["sentrux"]["enabled"], true);
    assert_eq!(servers["sentrux"]["supports_parallel_tool_calls"], true);
}

#[tokio::test]
async fn full_setup_changes_known_tools_and_preserves_custom_keys() {
    let catalogue = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [{"id": "fixture-catalog-model"}]
        })))
        .expect(1)
        .mount(&catalogue)
        .await;
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path().join("hermes");
    std::fs::create_dir(&home).unwrap();
    let config_path = home.join("config.yaml");
    std::fs::write(
        &config_path,
        "tools_config:\n  enabled: [fixture_custom_enabled]\n  disabled: [fixture_custom_disabled, todo]\n",
    )
    .unwrap();

    let result = run_setup(
        sandbox.path(),
        &format!("{}/v1", catalogue.uri()),
        "Full setup",
        "ollama-local:fixture-catalog-model",
        "\nn\n\n\n",
        Some("todo disabled "),
    )
    .await;
    assert!(
        result.contains("Updated tools setup: 1 enabled,"),
        "{result}"
    );
    let config = hermes_config::load_user_config_file(&config_path).unwrap();
    assert_eq!(
        config.tools_config.enabled,
        ["fixture_custom_enabled", "todo"]
    );
    assert!(config
        .tools_config
        .disabled
        .iter()
        .any(|tool| tool == "fixture_custom_disabled"));
    assert!(config
        .tools_config
        .disabled
        .iter()
        .any(|tool| tool == "terminal"));
    assert!(config
        .tools_config
        .disabled
        .iter()
        .all(|tool| tool != "todo"));
}
