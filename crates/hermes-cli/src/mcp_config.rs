use std::collections::BTreeMap;
use std::path::Path;

use hermes_core::mcp::McpStdioMode;
use hermes_core::AgentError;
use serde::{Deserialize, Serialize};
use serde_json::Value;

mod redact;

pub use redact::{is_secret_url_param, redact_display};
pub(crate) use redact::{redact_command_args, redact_words};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum McpTransportKind {
    Http,
    Stdio,
}

impl McpTransportKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Http => "HTTP",
            Self::Stdio => "stdio",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerEntry {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdio_mode: Option<McpStdioMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modern_http: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub supports_parallel_tool_calls: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keepalive_interval: Option<u64>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

impl McpServerEntry {
    pub fn transport_kind(&self) -> McpTransportKind {
        if self.url.is_some() {
            McpTransportKind::Http
        } else {
            McpTransportKind::Stdio
        }
    }

    /// A copy safe to print. Every environment value is hidden, since MCP
    /// servers take their keys from the environment.
    pub fn redacted(&self) -> Self {
        let command_words: Vec<&str> = self
            .command
            .as_deref()
            .unwrap_or_default()
            .split_whitespace()
            .collect();
        // One pass over command and arguments so `--token` ending the command
        // still masks the first argument, without leaking quote state into `args`.
        let (command, args) = redact_command_args(&command_words, &self.args);
        Self {
            name: redact_display(&self.name),
            command: self
                .command
                .as_deref()
                .map(|original| replace_words(original, &command)),
            args,
            env: self
                .env
                .keys()
                .map(|key| (key.clone(), "***".to_string()))
                .collect(),
            url: self.url.as_deref().map(redact_display),
            ..self.clone()
        }
    }

    pub fn transport_display(&self) -> String {
        let entry = self.redacted();
        if let Some(url) = entry.url {
            return url;
        }
        let mut parts = Vec::new();
        if let Some(command) = entry.command {
            parts.push(command);
        }
        parts.extend(entry.args.into_iter().take(2));
        if parts.is_empty() {
            "(unconfigured)".to_string()
        } else {
            parts.join(" ")
        }
    }
}

/// `original` with each whitespace-separated word replaced by the next of
/// `shown`, so the spacing around and inside quoted arguments stays.
fn replace_words(original: &str, shown: &[String]) -> String {
    let mut out = String::with_capacity(original.len());
    let mut rest = original;
    for word in shown {
        let start = rest
            .find(|c: char| !c.is_whitespace())
            .unwrap_or(rest.len());
        let len = rest[start..]
            .find(char::is_whitespace)
            .unwrap_or(rest.len() - start);
        out.push_str(&rest[..start]);
        out.push_str(word);
        rest = &rest[start + len..];
    }
    out.push_str(rest);
    out
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct McpConfig {
    pub servers: Vec<McpServerEntry>,
}

impl McpConfig {
    pub fn get(&self, name: &str) -> Option<&McpServerEntry> {
        self.servers.iter().find(|entry| entry.name == name)
    }

    pub fn warnings(&self) -> impl Iterator<Item = &str> {
        self.servers
            .iter()
            .flat_map(|entry| entry.warnings.iter().map(String::as_str))
    }
}

#[derive(Debug, Deserialize)]
struct RawMcpServerEntry {
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    stdio_mode: Option<McpStdioMode>,
    #[serde(default)]
    modern_http: Option<bool>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    supports_parallel_tool_calls: bool,
    #[serde(default)]
    keepalive_interval: Option<u64>,
}

fn default_enabled() -> bool {
    true
}

fn normalized_nonempty(value: Option<String>) -> Option<String> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn parse_entry(name: &str, raw: RawMcpServerEntry) -> Result<McpServerEntry, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("MCP server name must not be empty".to_string());
    }
    let command = normalized_nonempty(raw.command);
    let url = normalized_nonempty(raw.url);
    // A legacy `--server <url>` entry is named after its URL.
    let shown = redact_display(name);
    let mut warnings = Vec::new();
    if command.is_some() && url.is_some() {
        warnings.push(format!(
            "MCP server '{shown}' has both 'url' and 'command' in config. Using HTTP transport ('url'). Remove 'command' to silence this warning."
        ));
    }
    match (&command, &url) {
        (None, None) => {
            return Err(format!(
                "MCP server '{shown}' must configure either 'url' or 'command'"
            ));
        }
        (_, Some(url)) => {
            let parsed = reqwest::Url::parse(url).map_err(|err| {
                format!(
                    "MCP server '{shown}' has invalid url '{}': {err}",
                    redact_display(url)
                )
            })?;
            if !matches!(parsed.scheme(), "http" | "https") {
                return Err(format!(
                    "MCP server '{shown}' url must use http or https, got '{}'",
                    parsed.scheme()
                ));
            }
        }
        _ => {}
    }

    Ok(McpServerEntry {
        name: name.to_string(),
        command,
        args: raw.args,
        env: raw.env,
        stdio_mode: raw.stdio_mode,
        modern_http: raw.modern_http,
        url,
        enabled: raw.enabled.unwrap_or(true),
        supports_parallel_tool_calls: raw.supports_parallel_tool_calls,
        keepalive_interval: raw.keepalive_interval,
        warnings,
    })
}

fn invalid_server(name: &str, err: serde_json::Error) -> String {
    format!(
        "invalid MCP server '{}': {}",
        redact_display(name),
        redact::serde_error_without_values(&err)
    )
}

pub fn parse_mcp_config_json(raw: &str) -> Result<McpConfig, String> {
    let value: Value =
        serde_json::from_str(raw).map_err(|err| format!("invalid MCP JSON: {err}"))?;
    if value.is_null() {
        return Ok(McpConfig::default());
    }

    if let Some(servers_value) = value.get("servers") {
        let array = servers_value
            .as_array()
            .ok_or_else(|| "MCP config 'servers' must be an array".to_string())?;
        let mut servers = Vec::new();
        for item in array {
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| "MCP server array entries require a string 'name'".to_string())?;
            let raw_entry: RawMcpServerEntry =
                serde_json::from_value(item.clone()).map_err(|err| invalid_server(name, err))?;
            servers.push(parse_entry(name, raw_entry)?);
        }
        servers.sort_by(|a, b| a.name.cmp(&b.name));
        return Ok(McpConfig { servers });
    }

    let object = value
        .as_object()
        .ok_or_else(|| "MCP config must be a JSON object".to_string())?;
    let mut servers = Vec::new();
    for (name, entry_value) in object {
        let raw_entry: RawMcpServerEntry =
            serde_json::from_value(entry_value.clone()).map_err(|err| invalid_server(name, err))?;
        servers.push(parse_entry(name, raw_entry)?);
    }
    servers.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(McpConfig { servers })
}

pub fn load_mcp_config(path: &Path) -> Result<McpConfig, AgentError> {
    let raw = std::fs::read_to_string(path)
        .map_err(|err| AgentError::Io(format!("failed to read {}: {err}", path.display())))?;
    parse_mcp_config_json(&raw)
        .map_err(|err| AgentError::Config(format!("invalid MCP config {}: {err}", path.display())))
}

pub fn load_mcp_config_if_exists(path: &Path) -> Result<Option<McpConfig>, AgentError> {
    if !path.exists() {
        return Ok(None);
    }
    load_mcp_config(path).map(Some)
}

#[cfg(test)]
mod tests {
    use super::{load_mcp_config, parse_mcp_config_json, redact, McpServerEntry, McpTransportKind};

    #[test]
    fn parses_object_config_and_warns_when_url_and_command_conflict() {
        let cfg = parse_mcp_config_json(
            r#"{
              "remote": {
                "url": "https://example.com/mcp",
                "command": "npx",
                "args": ["-y", "server"],
                "supports_parallel_tool_calls": true,
                "keepalive_interval": 10
              }
            }"#,
        )
        .expect("valid config");
        let entry = cfg.get("remote").expect("remote entry");
        assert_eq!(entry.transport_kind(), McpTransportKind::Http);
        assert_eq!(entry.transport_display(), "https://example.com/mcp");
        assert!(entry.supports_parallel_tool_calls);
        assert_eq!(entry.keepalive_interval, Some(10));
        assert_eq!(cfg.warnings().count(), 1);
        assert!(cfg
            .warnings()
            .next()
            .expect("warning")
            .contains("Using HTTP transport"));
    }

    #[test]
    fn rejects_missing_transport() {
        let err = parse_mcp_config_json(r#"{"broken": {"enabled": true}}"#)
            .expect_err("missing transport should fail");
        assert!(err.contains("either 'url' or 'command'"));
    }

    #[test]
    fn rejects_non_http_urls() {
        let err = parse_mcp_config_json(r#"{"bad": {"url": "ftp://example.com/mcp"}}"#)
            .expect_err("unsupported scheme should fail");
        assert!(err.contains("http or https"));
    }

    #[test]
    fn parses_servers_array_compat_shape() {
        let cfg = parse_mcp_config_json(
            r#"{"servers": [{"name": "local", "command": "hermes", "args": ["mcp", "serve"]}]}"#,
        )
        .expect("array config");
        let entry = cfg.get("local").expect("local entry");
        assert_eq!(entry.transport_kind(), McpTransportKind::Stdio);
        assert_eq!(entry.transport_display(), "hermes mcp serve");
        assert!(entry.enabled);
    }

    #[test]
    fn load_mcp_config_reports_path_for_invalid_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("mcp_servers.json");
        std::fs::write(&path, r#"{"bad": {"url": "not a url"}}"#).expect("write");
        let err = load_mcp_config(&path).expect_err("invalid url");
        let msg = err.to_string();
        assert!(msg.contains("mcp_servers.json"));
        assert!(msg.contains("invalid url"));
    }

    #[test]
    fn transport_display_redacts_upstream_list_secrets() {
        let cfg = parse_mcp_config_json(
            r#"{
              "secret_srv": {"url": "https://mcp.example.com/mcp?token=sk-live-supersecret999"},
              "local_srv": {"url": "http://127.0.0.1:8080/mcp?token=sk-live-localsecret111"},
              "secret_cmd": {
                "command": "env MCP_TOKEN=sk-live-cmdsecret888 ./server",
                "args": ["https://api.example.com/mcp?token=argsecret777"]
              }
            }"#,
        )
        .expect("valid config");
        let url = cfg
            .get("secret_srv")
            .expect("url entry")
            .transport_display();
        assert_eq!(url, "https://mcp.example.com/mcp?token=***");
        // The address and port tell local servers apart, so they stay.
        assert_eq!(
            cfg.get("local_srv")
                .expect("local entry")
                .transport_display(),
            "http://127.0.0.1:8080/mcp?token=***"
        );
        let cmd = cfg
            .get("secret_cmd")
            .expect("cmd entry")
            .transport_display();
        assert_eq!(
            cmd,
            "env MCP_TOKEN=*** ./server https://api.example.com/mcp?token=***"
        );
    }

    #[test]
    fn redacted_keeps_the_spacing_of_the_command() {
        let cfg = parse_mcp_config_json(
            r#"{
              "plain": {"command": "python -c 'print(\"two  words\")'"},
              "secret": {"command": "env   MCP_TOKEN=canary  ./server"}
            }"#,
        )
        .expect("valid config");
        let command = |name: &str| cfg.get(name).expect("entry").redacted().command;
        assert_eq!(
            command("plain").as_deref(),
            Some(r#"python -c 'print("two  words")'"#)
        );
        assert_eq!(
            command("secret").as_deref(),
            Some("env   MCP_TOKEN=***  ./server")
        );
    }

    #[test]
    fn redacted_masks_flag_values_and_environment() {
        let cfg = parse_mcp_config_json(
            r#"{"local": {
              "command": "npx server --token",
              "args": ["abc123", "--api-key=def456", "--api-key-file", "/run/key", "-y"],
              "env": {"LINEAR_API_KEY": "lin-secret", "DEBUG": "1"}
            }}"#,
        )
        .expect("valid config");
        let entry = cfg.get("local").expect("local entry");
        let redacted = entry.redacted();
        assert_eq!(redacted.command.as_deref(), Some("npx server --token"));
        assert_eq!(
            redacted.args,
            ["***", "--api-key=***", "--api-key-file", "/run/key", "-y"]
        );
        assert!(redacted.env.values().all(|value| value == "***"));
        assert_eq!(
            entry.transport_display(),
            "npx server --token *** --api-key=***"
        );
        assert_eq!(entry.env["LINEAR_API_KEY"], "lin-secret");
    }

    #[test]
    fn invalid_url_error_redacts_credentials() {
        let err = parse_mcp_config_json(r#"{"bad": {"url": "https://tok123@ bad host/"}}"#)
            .expect_err("invalid url");
        assert!(err.contains("invalid url"));
        assert!(!err.contains("tok123"));
    }

    #[test]
    fn messages_redact_a_server_named_after_its_url() {
        // The legacy `add --server <url>` form names the entry after its URL.
        let name = "https://tok@legacy.invalid/mcp?token=abc";
        let parse = |value: serde_json::Value| parse_mcp_config_json(&value.to_string());
        let warned = parse(serde_json::json!({
            name: {"url": "http://127.0.0.1:1/mcp", "command": "./server"}
        }))
        .expect("valid config");
        let mut messages: Vec<String> = warned.warnings().map(str::to_string).collect();
        for entry in [
            serde_json::json!({"enabled": true}),
            serde_json::json!({"url": "not a url"}),
            serde_json::json!({"url": "ftp://legacy.invalid/mcp"}),
            serde_json::json!({"url": 5}),
        ] {
            messages.push(parse(serde_json::json!({ name: entry })).expect_err("invalid entry"));
        }
        let array = serde_json::json!({"servers": [{"name": name, "url": 5}]});
        messages.push(parse(array).expect_err("invalid entry"));
        assert_eq!(messages.len(), 6);
        for message in messages {
            assert!(
                message.contains("'https://***@legacy.invalid/mcp?token=***'"),
                "{message}"
            );
            assert!(!message.contains("tok@"), "{message}");
            assert!(!message.contains("token=abc"), "{message}");
        }
    }

    #[test]
    fn type_errors_name_the_expected_type_but_not_the_value() {
        for (raw, expected) in [
            (
                r#"{"s": {"command": "x", "args": "--token abc123"}}"#,
                "expected a sequence",
            ),
            (
                r#"{"s": {"command": "x", "env": {"API_KEY": 12345678}}}"#,
                "expected a string",
            ),
            // serde prints an unknown variant raw, so a backtick inside it cannot end the value.
            (
                r#"{"s": {"command": "x", "stdio_mode": "x`ghp_secretvalue"}}"#,
                "expected one of",
            ),
        ] {
            let err = parse_mcp_config_json(raw).expect_err("wrong type");
            assert!(err.contains(expected), "{err}");
            for secret in ["abc123", "12345678", "ghp_secretvalue"] {
                assert!(!err.contains(secret), "{err}");
            }
        }
    }

    #[test]
    fn named_values_outside_a_url_and_escaped_json_keys_mask_to_the_end() {
        for (raw, secret) in [
            ("x;Authorization=Bearer abc123def", "abc123def"),
            ("A=1&MY_TOKEN=two words", "words"),
            (r#"{\"notionToken\":\"ntn_abc123\"}"#, "ntn_abc123"),
        ] {
            let shown = redact::redact_display(raw);
            assert!(!shown.contains(secret), "{raw} -> {shown}");
        }
        // Inside a URL query a value still ends at the next pair.
        let shown = redact::redact_display("https://h.invalid/mcp?token=abc&page=2");
        assert!(
            shown.contains("page=2") && !shown.contains("abc"),
            "{shown}"
        );
    }

    #[test]
    fn redacted_masks_header_and_flag_arguments_to_their_end() {
        let cfg = parse_mcp_config_json(
            r#"{"remote": {"command": "npx", "args": [
              "mcp-remote",
              "--header", "Authorization: Basic dXNlcjpwYXNz",
              "--header", "Authorization : Bearer abc",
              "--header", "Cookie: sid=a; csrf=b",
              "--password=p#ss&x"
            ]}}"#,
        )
        .expect("valid config");
        assert_eq!(
            cfg.get("remote").expect("remote entry").redacted().args,
            [
                "mcp-remote",
                "--header",
                "Authorization: ***",
                "--header",
                "Authorization : ***",
                "--header",
                "Cookie: ***",
                "--password=***"
            ]
        );
    }

    #[test]
    fn unconfigured_entry_defaults_enabled_and_blank_name_is_rejected() {
        let entry: McpServerEntry =
            serde_json::from_str(r#"{"name":"empty"}"#).expect("deserialize default entry");
        assert!(entry.enabled);
        assert_eq!(entry.transport_display(), "(unconfigured)");
        let err = parse_mcp_config_json(r#"{"   ": {"command": "echo"}}"#)
            .expect_err("blank server name must fail");
        assert_eq!(err, "MCP server name must not be empty");
    }
}
