use super::*;

use std::ffi::OsString;

struct EnvRestore(Vec<(&'static str, Option<OsString>)>);

impl EnvRestore {
    fn capture(keys: &[&'static str]) -> Self {
        EnvRestore(
            keys.iter()
                .map(|key| (*key, std::env::var_os(key)))
                .collect(),
        )
    }
}

impl Drop for EnvRestore {
    fn drop(&mut self) {
        for (key, value) in &self.0 {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

fn config_with_provider_model(provider: &str, model: &str) -> GatewayConfig {
    let mut config = GatewayConfig::default();
    config
        .llm_providers
        .entry(provider.to_string())
        .or_default()
        .model = Some(model.to_string());
    config
}

#[test]
fn resolve_startup_model_empty_defaults_to_gpt() {
    if run_isolated("resolve_startup_model_empty_defaults_to_gpt") {
        return;
    }

    let config = GatewayConfig::default();
    assert_eq!(resolve_startup_model(&config, ""), "gpt-5.5");
    assert_eq!(resolve_startup_model(&config, "   "), "gpt-5.5");
}

#[test]
fn resolve_startup_model_uses_qualified_provider_runtime_model() {
    if run_isolated("resolve_startup_model_uses_qualified_provider_runtime_model") {
        return;
    }

    let config = config_with_provider_model("nous", "custom:model-x");
    assert_eq!(resolve_startup_model(&config, "nous"), "custom:model-x");
    assert_eq!(resolve_startup_model(&config, "NOUS"), "custom:model-x");
}

#[test]
fn resolve_startup_model_prefixes_bare_provider_runtime_model() {
    if run_isolated("resolve_startup_model_prefixes_bare_provider_runtime_model") {
        return;
    }

    let config = config_with_provider_model("nous", "hermes-4");
    assert_eq!(resolve_startup_model(&config, "nous"), "nous:hermes-4");
}

#[test]
fn resolve_startup_model_ignores_runtime_model_equal_to_provider() {
    if run_isolated("resolve_startup_model_ignores_runtime_model_equal_to_provider") {
        return;
    }

    let config = config_with_provider_model("nous", "NOUS");
    assert_eq!(resolve_startup_model(&config, "nous"), "nous");
    let empty = config_with_provider_model("nous", "   ");
    assert_eq!(resolve_startup_model(&empty, "nous"), "nous");
}

#[test]
fn sync_runtime_model_env_blank_model_is_noop() {
    if run_isolated("sync_runtime_model_env_blank_model_is_noop") {
        return;
    }

    let before_model = std::env::var_os("HERMES_MODEL");
    let before_provider = std::env::var_os("HERMES_INFERENCE_PROVIDER");
    let config = GatewayConfig::default();
    sync_runtime_model_env(&config, "   ");
    assert_eq!(std::env::var_os("HERMES_MODEL"), before_model);
    assert_eq!(
        std::env::var_os("HERMES_INFERENCE_PROVIDER"),
        before_provider
    );
}

#[test]
fn parse_bool_env_recognises_values() {
    if run_isolated("parse_bool_env_recognises_values") {
        return;
    }

    for value in ["1", "true", "YES", " on "] {
        assert_eq!(parse_bool_env(value), Some(true), "value {value:?}");
    }
    for value in ["0", "False", "no", " OFF "] {
        assert_eq!(parse_bool_env(value), Some(false), "value {value:?}");
    }
    assert_eq!(parse_bool_env("maybe"), None);
    assert_eq!(parse_bool_env(""), None);
}

#[test]
fn default_pet_settings_reads_environment() {
    if run_isolated("default_pet_settings_reads_environment") {
        return;
    }

    let _restore = EnvRestore::capture(&[
        "HERMES_PET",
        "HERMES_PET_SPECIES",
        "HERMES_PET_MOOD",
        "HERMES_PET_DOCK",
        "HERMES_PET_TICK_MS",
    ]);

    std::env::set_var("HERMES_PET", "yes");
    std::env::set_var("HERMES_PET_SPECIES", "cat");
    std::env::set_var("HERMES_PET_MOOD", "happy");
    std::env::set_var("HERMES_PET_DOCK", " LEFT ");
    std::env::set_var("HERMES_PET_TICK_MS", " 250 ");

    let settings = default_pet_settings();
    let expected = PetSettings {
        enabled: true,
        species: "cat".to_string(),
        mood: "happy".to_string(),
        dock: PetDock::Left,
        tick_ms: 250,
    }
    .normalized();
    assert_eq!(settings.enabled, expected.enabled);
    assert_eq!(settings.species, expected.species);
    assert_eq!(settings.mood, expected.mood);
    assert_eq!(settings.tick_ms, expected.tick_ms);
    assert!(matches!(settings.dock, PetDock::Left));

    std::env::set_var("HERMES_PET", "maybe");
    std::env::remove_var("HERMES_PET_SPECIES");
    std::env::remove_var("HERMES_PET_MOOD");
    std::env::set_var("HERMES_PET_DOCK", "right");
    std::env::set_var("HERMES_PET_TICK_MS", "abc");

    let settings = default_pet_settings();
    let expected = PetSettings {
        dock: PetDock::Right,
        ..PetSettings::default()
    }
    .normalized();
    assert_eq!(settings.enabled, expected.enabled);
    assert_eq!(settings.species, expected.species);
    assert_eq!(settings.mood, expected.mood);
    assert_eq!(settings.tick_ms, expected.tick_ms);
    assert!(matches!(settings.dock, PetDock::Right));
}

#[test]
fn persist_pet_settings_reports_io_failures() {
    if run_isolated("persist_pet_settings_reports_io_failures") {
        return;
    }

    let _restore = EnvRestore::capture(&["HERMES_HOME"]);

    // Directory creation failure: home lives beneath a regular file.
    let file = tempfile::NamedTempFile::new().expect("temp file");
    let bad_home = file.path().join("sub");
    std::env::set_var("HERMES_HOME", &bad_home);
    assert_eq!(pet_settings_path(), bad_home.join("pet.json"));
    let err = persist_pet_settings(&PetSettings::default()).expect_err("must fail");
    assert!(matches!(
        err,
        AgentError::Io(ref msg) if msg.contains("Failed to create pet settings directory")
    ));

    // Write failure: pet.json is a directory.
    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::create_dir_all(dir.path().join("pet.json")).expect("create pet.json dir");
    std::env::set_var("HERMES_HOME", dir.path());
    assert_eq!(pet_settings_path(), dir.path().join("pet.json"));
    let err = persist_pet_settings(&PetSettings::default()).expect_err("must fail");
    assert!(matches!(
        err,
        AgentError::Io(ref msg) if msg.contains("Failed to persist pet settings")
    ));

    // Success path + EnvRestore::drop(Some(...)) + provider_oauth_token_from_auth_state.
    std::fs::remove_dir(dir.path().join("pet.json")).unwrap();
    persist_pet_settings(&PetSettings::default()).unwrap();
    {
        let _nested = EnvRestore::capture(&["HERMES_HOME"]);
        std::env::set_var("HERMES_HOME", dir.path());
    }
    std::fs::write(
        dir.path().join("auth.json"),
        serde_json::json!({
            "providers": {
                "openai": { "tokens": { "access_token": "tok-openai" } }
            }
        })
        .to_string(),
    )
    .unwrap();
    assert_eq!(
        provider_oauth_token_from_auth_state("openai").as_deref(),
        Some("tok-openai")
    );
    assert_eq!(provider_oauth_token_from_auth_state("unknown"), None);
}

#[test]
fn cli_runtime_overrides_and_cron_bridge_cover_remaining_branches() {
    let mut cfg = GatewayConfig::default();
    let cli = <Cli as clap::Parser>::try_parse_from(["reformed", "--personality", "concise"])
        .expect("parse cli");
    apply_cli_runtime_overrides(&mut cfg, &cli);
    assert_eq!(cfg.personality.as_deref(), Some("concise"));

    // bridge_tool_registry_for_cron with empty registry (no MCP gateway registered).
    let tools = ToolRegistry::new();
    assert!(hermes_tools::mcp_gateway::scoped_mcp_gateway_handler(
        &tools,
        cron_mcp_gateway_scope(&cfg),
    )
    .is_none());
    let _ = bridge_tool_registry_for_cron(&cfg, &tools, hermes_tools::ToolOverrides::new());
    let browser =
        hermes_tools::SharedBrowser::lazy(hermes_tools::isolated_browser_backend_from_env);
    let dummy_handler = hermes_tools::browser_overrides(&browser)
        .into_values()
        .next()
        .expect("browser override handler");
    let mut preset_overrides = hermes_tools::ToolOverrides::new();
    preset_overrides.insert(
        hermes_tools::mcp_gateway::MCP_GATEWAY_TOOL.to_string(),
        dummy_handler,
    );
    let _ = bridge_tool_registry_for_cron(&cfg, &tools, preset_overrides);

    // Weak ToolRegistry dropped before cron run falls back to schemas_for_run.
    let provider = build_provider(&cfg, "openai:gpt-5.5");
    let runner = {
        let ephemeral = ToolRegistry::new();
        build_cron_runner_for_registry(&cfg, provider, &ephemeral)
    };
    drop(runner);
}

#[tokio::test]
async fn dropped_tool_registry_falls_back_to_cron_schemas_during_run() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let _guard = crate::test_env_lock::lock_async().await;
    let _env = crate::test_env_lock::EnvGuard::capture(&["HERMES_HOME"]);
    let home = tempfile::tempdir().unwrap();
    std::env::set_var("HERMES_HOME", home.path());

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "cmpl-cron-fallback",
            "object": "chat.completion",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "ok"},
                "finish_reason": "stop"
            }]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let mut cfg = GatewayConfig::default();
    cfg.llm_providers
        .entry("ollama-local".to_string())
        .or_default()
        .base_url = Some(format!("{}/v1", server.uri()));
    let provider = build_provider(&cfg, "ollama-local:fixture");
    let runner = {
        let ephemeral = ToolRegistry::new();
        let browser =
            hermes_tools::SharedBrowser::lazy(hermes_tools::isolated_browser_backend_from_env);
        let dummy = hermes_tools::browser_overrides(&browser)
            .into_values()
            .next()
            .expect("browser override handler");
        ephemeral.register(
            "read_file",
            "file",
            hermes_core::ToolSchema::new(
                "read_file",
                "read file",
                hermes_core::JsonSchema::new("object"),
            ),
            dummy,
            Arc::new(|| true),
            Vec::new(),
            true,
            "read file",
            "F",
            None,
        );
        build_cron_runner_for_registry(&cfg, provider, &ephemeral)
    };
    let owner = hermes_cron::CronJobOwner::local_cli(hermes_cron::configured_cron_tool_scope(&cfg));
    let job = hermes_cron::CronJob::new("0 * * * *", "ping").with_owner(owner);
    let out = runner.run_job(&job).await.expect("cron run succeeds");
    assert!(out.finished_naturally);
    let reqs = server.received_requests().await.unwrap();
    let body = String::from_utf8_lossy(&reqs[0].body);
    assert!(body.contains("read_file"), "{body}");
}

/// Re-runs one test of this module alone in a child test process with the isolation marker set,
/// because these tests change process-wide state. Returns true in the parent (which then returns)
/// once the child passed, and false inside the child, which runs the test body.
fn run_isolated(test: &str) -> bool {
    if std::env::var_os("HERMES_COVERAGE_GEN_ISOLATED").is_some() {
        return false;
    }
    let path = format!("{}::{test}", module_path!());
    let name = path
        .split_once("::")
        .map_or(path.as_str(), |(_, rest)| rest);
    let out = std::process::Command::new(std::env::current_exe().expect("test binary")) // nosemgrep: rust.lang.security.current-exe.current-exe
        .args([name, "--exact", "--test-threads=1", "--nocapture"])
        .env("HERMES_COVERAGE_GEN_ISOLATED", "1")
        .output()
        .expect("run the isolated test");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "isolated test {name} failed:\n{stdout}\n{stderr}"
    );
    true
}
