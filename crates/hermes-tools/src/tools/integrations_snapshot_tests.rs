use std::sync::{Arc, OnceLock};

use hermes_core::{AgentError, CommandOutput, Skill, SkillMeta, SkillProvider, TerminalBackend};
use tempfile::tempdir;
use tokio::sync::Mutex;

use super::*;

async fn env_lock() -> tokio::sync::MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(())).lock().await
}

struct EnvGuard {
    key: &'static str,
    old: Option<String>,
}

impl EnvGuard {
    fn set(key: &'static str, value: &str) -> Self {
        let old = std::env::var(key).ok();
        unsafe {
            std::env::set_var(key, value);
        }
        Self { key, old }
    }

    fn remove(key: &'static str) -> Self {
        let old = std::env::var(key).ok();
        unsafe {
            std::env::remove_var(key);
        }
        Self { key, old }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        unsafe {
            if let Some(value) = &self.old {
                std::env::set_var(self.key, value);
            } else {
                std::env::remove_var(self.key);
            }
        }
    }
}

#[derive(Default)]
struct NoopTerminalBackend;

#[async_trait]
impl TerminalBackend for NoopTerminalBackend {
    async fn execute_command(
        &self,
        _command: &str,
        _timeout: Option<u64>,
        _workdir: Option<&str>,
        _background: bool,
        _pty: bool,
    ) -> Result<CommandOutput, AgentError> {
        Ok(CommandOutput {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
        })
    }

    async fn read_file(
        &self,
        _path: &str,
        _offset: Option<u64>,
        _limit: Option<u64>,
    ) -> Result<String, AgentError> {
        Ok(String::new())
    }

    async fn write_file(&self, _path: &str, _content: &str) -> Result<(), AgentError> {
        Ok(())
    }

    async fn file_exists(&self, _path: &str) -> Result<bool, AgentError> {
        Ok(false)
    }

    async fn list_processes(&self) -> Result<Value, AgentError> {
        Ok(json!([]))
    }
}

struct NoopSkillProvider;

#[async_trait]
impl hermes_core::SkillProvider for NoopSkillProvider {
    async fn create_skill(
        &self,
        name: &str,
        content: &str,
        category: Option<&str>,
    ) -> Result<Skill, AgentError> {
        Ok(Skill {
            name: name.into(),
            content: content.into(),
            category: category.map(String::from),
            description: None,
        })
    }

    async fn get_skill(&self, _name: &str) -> Result<Option<Skill>, AgentError> {
        Ok(None)
    }

    async fn list_skills(&self) -> Result<Vec<SkillMeta>, AgentError> {
        Ok(Vec::new())
    }

    async fn update_skill(&self, name: &str, content: &str) -> Result<Skill, AgentError> {
        Ok(Skill {
            name: name.into(),
            content: content.into(),
            category: None,
            description: None,
        })
    }

    async fn delete_skill(&self, _name: &str) -> Result<(), AgentError> {
        Ok(())
    }
}

fn registry_with_tool(home: &std::path::Path) -> ToolRegistry {
    use crate::backends::browser::browser_backend_from_env;
    use crate::tools::browser::SharedBrowser;

    let registry = ToolRegistry::new();
    crate::register_builtins::register_builtin_tools_with_data_dir(
        &registry,
        Arc::new(NoopTerminalBackend),
        Arc::new(NoopSkillProvider),
        home.to_owned(),
        SharedBrowser::lazy(browser_backend_from_env),
        true,
    );
    registry
}

fn passing_auth_override() -> Value {
    json!({
        "provider": "openrouter",
        "model_hint": Value::Null,
        "oauth_capable": false,
        "managed_tools_supported": false,
        "credential_present": true,
        "oauth_state_present": false,
        "status": "PASS",
        "credential": {
            "present": true,
            "env_keys": ["OPENROUTER_API_KEY"],
        },
        "auth_store": {
            "present": false,
        },
        "oauth_runtime_gate": Value::Null,
        "secret_values_emitted": false,
    })
}

#[tokio::test]
async fn status_snapshot_is_read_only_and_reports_core_panels() {
    let _lock = env_lock().await;
    let home = tempdir().expect("home");
    let config_path = home.path().join("config.yaml");
    tokio::fs::write(
        &config_path,
        "platforms:\n  telegram:\n    enabled: true\nmcp_servers:\n  - name: lattice\n    command: contextlattice\n",
    )
    .await
    .expect("write config");

    let registry = registry_with_tool(home.path());
    let payload = integration_snapshot_from_request(IntegrationSnapshotRequest {
        registry: &registry,
        provider: Some("openrouter"),
        model: None,
        memory_url: DEFAULT_CONTEXTLATTICE_URL,
        timeout_ms: 100,
        probe_memory: false,
        include_plugins: false,
        config_path_override: Some(&config_path),
        auth_override: Some(passing_auth_override()),
    })
    .await;
    let raw = payload.to_string();

    assert_eq!(payload["status"], "ok");
    assert_eq!(payload["auth"]["provider"], "openrouter");
    assert_eq!(payload["auth"]["status"], "PASS");
    assert_eq!(payload["gateway"]["platform_adapters"], 1);
    assert_eq!(payload["gateway"]["enabled_platform_adapters"], 1);
    assert_eq!(payload["gateway"]["mcp_servers"], 1);
    assert_eq!(payload["memory"]["status"], "skipped");
    assert_eq!(payload["mutable"], false);
    assert_eq!(payload["secret_values_emitted"], false);
    assert!(!raw.contains("sk-"));
}

#[test]
fn repair_plan_flags_missing_auth_without_writing_snapshot_file() {
    let _global_env = hermes_config::managed_gateway::test_lock::lock();
    let home = tempdir().expect("home");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let raw = runtime.block_on(async {
        let _lock = env_lock().await;
        let _home = EnvGuard::set("HERMES_HOME", home.path().to_string_lossy().as_ref());
        let _provider = EnvGuard::set("HERMES_AUTH_DEFAULT_PROVIDER", "openrouter");
        let _key = EnvGuard::remove("OPENROUTER_API_KEY");
        let _legacy_key = EnvGuard::remove("HERMES_OPENAI_API_KEY");

        let registry = ToolRegistry::new();
        let handler = IntegrationsSnapshotHandler::new(&registry);
        handler
            .execute(json!({
                "action": "repair",
                "probe_memory": false,
                "include_plugins": false
            }))
            .await
    });
    let raw = raw.expect("execute");
    let payload: Value = serde_json::from_str(&raw).expect("json");

    assert_eq!(payload["status"], "ok");
    assert_eq!(payload["repair"]["overall"], "ACTION_REQUIRED");
    assert_eq!(payload["mutable"], false);
    assert!(!home.path().join("logs").exists());
}

#[tokio::test]
async fn noop_fixtures_env_guard_and_project_plugin_toggle() {
    let term = NoopTerminalBackend;
    assert_eq!(
        term.execute_command("echo", None, None, false, false)
            .await
            .expect("exec")
            .exit_code,
        0
    );
    assert!(term
        .read_file("a", None, None)
        .await
        .expect("read")
        .is_empty());
    term.write_file("a", "b").await.expect("write");
    assert!(!term.file_exists("a").await.expect("exists"));
    assert_eq!(term.list_processes().await.expect("procs"), json!([]));

    let skills = NoopSkillProvider;
    assert_eq!(
        skills
            .create_skill("s", "c", None)
            .await
            .expect("create")
            .name,
        "s"
    );
    assert!(skills.get_skill("s").await.expect("get").is_none());
    assert!(skills.list_skills().await.expect("list").is_empty());
    assert_eq!(
        skills
            .update_skill("s", "c2")
            .await
            .expect("update")
            .content,
        "c2"
    );
    skills.delete_skill("s").await.expect("delete");

    let _lock = env_lock().await;
    let _flag = EnvGuard::remove("HERMES_ENABLE_PROJECT_PLUGINS");
    let _ = discover_plugin_surface();
    let _outer = EnvGuard::set("HERMES_INTEGRATIONS_TEST_KEY", "a");
    drop(EnvGuard::set("HERMES_INTEGRATIONS_TEST_KEY", "b"));
}

#[tokio::test]
async fn memory_panel_reports_client_build_failure() {
    let panel = memory_panel_with_builder(
        "http://127.0.0.1:9",
        true,
        reqwest::Client::builder().user_agent("\n"),
    )
    .await;
    assert_eq!(panel["probe"], "WARN");
    assert_eq!(panel["status"], "warn");
    assert!(panel["error"]
        .as_str()
        .is_some_and(|e| e.starts_with("client build failed:")));
}
