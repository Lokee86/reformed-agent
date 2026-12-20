use async_trait::async_trait;
use indexmap::IndexMap;
use serde_json::{json, Value};

use hermes_config::{hermes_home, load_user_config_file, validate_config, PlatformConfig};
use hermes_core::{tool_schema, JsonSchema, ToolError, ToolHandler, ToolSchema};

fn normalize_host(input: Option<&Value>) -> String {
    let raw = input
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("127.0.0.1");
    raw.to_string()
}

fn normalize_port(input: Option<&Value>) -> Result<u16, ToolError> {
    let Some(v) = input else {
        return Ok(8080);
    };
    if let Some(p) = v.as_u64() {
        return u16::try_from(p).map_err(|_| ToolError::InvalidParams("port out of range".into()));
    }
    if let Some(s) = v.as_str() {
        let parsed = s
            .trim()
            .parse::<u16>()
            .map_err(|_| ToolError::InvalidParams("port must be a valid integer".into()))?;
        return Ok(parsed);
    }
    Err(ToolError::InvalidParams(
        "port must be an integer or numeric string".into(),
    ))
}

fn parse_bool(input: Option<&Value>, default: bool) -> bool {
    input.and_then(Value::as_bool).unwrap_or(default)
}

fn is_local_host(host: &str) -> bool {
    matches!(host.trim(), "127.0.0.1" | "localhost" | "::1")
}

fn dashboard_url(host: &str, port: u16) -> String {
    let display_host = if host.trim() == "0.0.0.0" {
        "127.0.0.1"
    } else {
        host.trim()
    };
    format!("http://{}:{}/", display_host, port)
}

fn read_dashboard_platform_from_home(
    home: &std::path::Path,
) -> Result<(std::path::PathBuf, PlatformConfig), ToolError> {
    let cfg_path = home.join("config.yaml");
    let cfg = load_user_config_file(&cfg_path)
        .map_err(|e| ToolError::ExecutionFailed(format!("load config: {e}")))?;
    let platform = cfg.platforms.get("api_server").cloned().unwrap_or_default();
    Ok((cfg_path, platform))
}

fn read_dashboard_platform() -> Result<(std::path::PathBuf, PlatformConfig), ToolError> {
    read_dashboard_platform_from_home(&hermes_home())
}

fn current_host_and_port(platform: &PlatformConfig) -> (String, u16) {
    let host = platform
        .extra
        .get("host")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("127.0.0.1")
        .to_string();
    let port = platform
        .extra
        .get("port")
        .and_then(Value::as_u64)
        .and_then(|v| u16::try_from(v).ok())
        .unwrap_or(8080);
    (host, port)
}

fn emit_status_payload(cfg_path: &std::path::Path, platform: &PlatformConfig) -> String {
    let (host, port) = current_host_and_port(platform);
    json!({
        "status": "ok",
        "enabled": platform.enabled,
        "host": host,
        "port": port,
        "url": dashboard_url(&host, port),
        "config_path": cfg_path.display().to_string(),
    })
    .to_string()
}

fn persist_dashboard_platform_in_home(
    home: &std::path::Path,
    enabled: bool,
    host: String,
    port: u16,
    insecure: bool,
) -> Result<String, ToolError> {
    if enabled && !insecure && !is_local_host(&host) {
        return Err(ToolError::InvalidParams(
            "refusing non-localhost bind without insecure=true".into(),
        ));
    }

    let cfg_path = home.join("config.yaml");
    let (mut cfg, edit) = hermes_config::UserConfigEdit::open(&cfg_path)
        .map_err(|e| ToolError::ExecutionFailed(format!("load config: {e}")))?;

    let platform = cfg
        .platforms
        .entry("api_server".to_string())
        .or_insert_with(PlatformConfig::default);
    platform.enabled = enabled;
    platform
        .extra
        .insert("host".to_string(), Value::String(host.clone()));
    platform.extra.insert("port".to_string(), json!(port));

    validate_config(&cfg)
        .map_err(|e| ToolError::ExecutionFailed(format!("validate config: {e}")))?;
    edit.save(&cfg)
        .map_err(|e| ToolError::ExecutionFailed(format!("save config: {e}")))?;

    Ok(json!({
        "status": "ok",
        "enabled": enabled,
        "host": host,
        "port": port,
        "url": dashboard_url(&host, port),
        "config_path": cfg_path.display().to_string(),
    })
    .to_string())
}

fn persist_dashboard_platform(
    enabled: bool,
    host: String,
    port: u16,
    insecure: bool,
) -> Result<String, ToolError> {
    persist_dashboard_platform_in_home(&hermes_home(), enabled, host, port, insecure)
}

#[derive(Default)]
pub struct DashboardControlHandler;

#[async_trait]
impl ToolHandler for DashboardControlHandler {
    async fn execute(&self, params: Value) -> Result<String, ToolError> {
        let action = params
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("status")
            .trim()
            .to_ascii_lowercase();

        match action.as_str() {
            "status" => {
                let (cfg_path, platform) = read_dashboard_platform()?;
                Ok(emit_status_payload(&cfg_path, &platform))
            }
            "enable" | "on" => {
                let host = normalize_host(params.get("host"));
                let port = normalize_port(params.get("port"))?;
                let insecure = parse_bool(params.get("insecure"), false);
                persist_dashboard_platform(true, host, port, insecure)
            }
            "disable" | "off" => {
                let (cfg_path, platform) = read_dashboard_platform()?;
                let (host, port) = current_host_and_port(&platform);
                persist_dashboard_platform(false, host, port, true).map(|raw| {
                    let parsed: Value = serde_json::from_str(&raw).unwrap_or_else(|_| json!({}));
                    json!({
                        "status": "ok",
                        "enabled": false,
                        "host": parsed.get("host").and_then(Value::as_str).unwrap_or("127.0.0.1"),
                        "port": parsed.get("port").and_then(Value::as_u64).unwrap_or(8080),
                        "url": parsed.get("url").and_then(Value::as_str).unwrap_or(""),
                        "config_path": cfg_path.display().to_string(),
                    })
                    .to_string()
                })
            }
            "url" => {
                let (cfg_path, platform) = read_dashboard_platform()?;
                let (host, port) = current_host_and_port(&platform);
                Ok(json!({
                    "status": "ok",
                    "enabled": platform.enabled,
                    "url": dashboard_url(&host, port),
                    "host": host,
                    "port": port,
                    "config_path": cfg_path.display().to_string(),
                })
                .to_string())
            }
            other => Err(ToolError::InvalidParams(format!(
                "unsupported action '{other}' (expected status|enable|disable|url)"
            ))),
        }
    }

    fn schema(&self) -> ToolSchema {
        let mut props = IndexMap::new();
        props.insert(
            "action".into(),
            json!({"type":"string","enum":["status","enable","on","disable","off","url"]}),
        );
        props.insert("host".into(), json!({"type":"string"}));
        props.insert(
            "port".into(),
            json!({"type":"integer","minimum":1,"maximum":65535}),
        );
        props.insert(
            "insecure".into(),
            json!({
                "type":"boolean",
                "description":"Allow non-localhost bind when enabling dashboard."
            }),
        );
        tool_schema(
            "dashboard_control",
            "Inspect and configure dashboard/api_server host/port enablement in Hermes config.",
            JsonSchema::object(props, vec![]),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn tool_actions_save_dashboard_settings_and_reject_invalid_ports() {
        const CHILD: &str = "REFORMED_DASHBOARD_TOOL_ACTIONS_TEST";
        let profile = tempfile::tempdir().expect("temporary dashboard profile");
        let home = profile.path();
        if std::env::var(CHILD).as_deref() != Ok("1") {
            let binary = std::env::current_exe().expect("test executable");
            let (_, module) = module_path!().split_once("::").unwrap();
            let test =
                format!("{module}::tool_actions_save_dashboard_settings_and_reject_invalid_ports");
            let mut command = std::process::Command::new(binary);
            command
                .env_clear()
                .env(CHILD, "1")
                .env("HOME", home)
                .env("USERPROFILE", home)
                .current_dir(home)
                .args(["--exact", &test, "--color", "never"]);
            if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
                command.env(
                    "LLVM_PROFILE_FILE",
                    std::path::absolute(profile).expect("resolve coverage output path"),
                );
            }
            #[cfg(windows)]
            if let Some(system_root) = std::env::var_os("SystemRoot") {
                command.env("SystemRoot", system_root);
            }
            let result = command.output().expect("run isolated dashboard fixture");
            let stdout = String::from_utf8_lossy(&result.stdout);
            let stderr = String::from_utf8_lossy(&result.stderr);
            assert!(
                result.status.success() && stdout.contains(&format!("test {test} ... ok")),
                "{stdout}\n{stderr}",
            );
            return;
        }

        std::env::set_var("HERMES_HOME", home);
        let config = home.join("config.yaml");
        let existing = "streaming:\n  enabled: true\n";
        std::fs::write(&config, existing).unwrap();
        let tool = DashboardControlHandler;
        for (params, enabled, port) in [
            (json!({}), false, 8080),
            (json!({"action":"  ON ","port":" 9191 "}), true, 9191),
            (json!({"action":"url"}), true, 9191),
        ] {
            let output = tool.execute(params).await.unwrap();
            let result: Value = serde_json::from_str(&output).unwrap();
            assert_eq!(
                result,
                json!({
                    "status": "ok", "enabled": enabled, "host": "127.0.0.1", "port": port,
                    "url": format!("http://127.0.0.1:{port}/"), "config_path": config.display().to_string(),
                })
            );
        }

        let before = std::fs::read(&config).unwrap();
        for (port, expected) in [
            (json!(65536), "port out of range"),
            (json!("-1"), "port must be a valid integer"),
            (json!(true), "port must be an integer or numeric string"),
        ] {
            let result = tool.execute(json!({"action":"enable","port":port})).await;
            assert!(
                matches!(result, Err(ToolError::InvalidParams(message)) if message == expected)
            );
        }
        assert_eq!(std::fs::read(&config).unwrap(), before);

        let output = tool.execute(json!({"action":"off"})).await.unwrap();
        let disabled: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(disabled["enabled"], false);
        assert_eq!(disabled["url"], "http://127.0.0.1:9191/");
        let saved = load_user_config_file(&config).unwrap();
        assert!(saved.streaming.enabled);
        assert!(!saved.platforms["api_server"].enabled);
        assert_eq!(saved.platforms["api_server"].extra["port"], 9191);
    }

    #[test]
    fn enable_status_disable_roundtrip() {
        let temp = tempfile::tempdir().expect("tempdir");

        let enabled = persist_dashboard_platform_in_home(
            temp.path(),
            true,
            "127.0.0.1".to_string(),
            9191,
            false,
        )
        .expect("enable");
        let enabled_json: Value = serde_json::from_str(&enabled).expect("json");
        assert_eq!(enabled_json["enabled"], true);
        assert_eq!(enabled_json["port"], 9191);

        let (cfg_path, platform) = read_dashboard_platform_from_home(temp.path()).expect("status");
        let status_json: Value =
            serde_json::from_str(&emit_status_payload(&cfg_path, &platform)).expect("json");
        assert_eq!(status_json["enabled"], true);
        assert_eq!(status_json["host"], "127.0.0.1");
        assert_eq!(status_json["port"], 9191);

        let disabled = persist_dashboard_platform_in_home(
            temp.path(),
            false,
            "127.0.0.1".to_string(),
            9191,
            true,
        )
        .expect("disable");
        let disabled_json: Value = serde_json::from_str(&disabled).expect("json");
        assert_eq!(disabled_json["enabled"], false);
    }

    #[test]
    fn rejects_non_local_without_insecure() {
        let temp = tempfile::tempdir().expect("tempdir");
        let err = persist_dashboard_platform_in_home(
            temp.path(),
            true,
            "0.0.0.0".to_string(),
            8080,
            false,
        )
        .expect_err("non-local should fail");
        assert!(matches!(
            err,
            ToolError::InvalidParams(ref msg) if msg.contains("non-localhost")
        ));
        assert_eq!(normalize_port(None).unwrap(), 8080);
        assert_eq!(dashboard_url("0.0.0.0", 8080), "http://127.0.0.1:8080/");
    }
}
