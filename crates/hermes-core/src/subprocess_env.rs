//! Credential-safe environment construction for spawned subprocesses.
//!
//! Terminal execution paths may opt specific keys through a configured
//! passthrough. Non-terminal helper processes should use this module so they do
//! not blindly inherit high-value operator credentials.

use std::collections::{BTreeMap, BTreeSet};

pub const SUBPROCESS_ENV_FORCE_PREFIX: &str = "_HERMES_FORCE_";
pub const SUBPROCESS_ENV_PASSTHROUGH_VAR: &str = "HERMES_SUBPROCESS_ENV_PASSTHROUGH";

/// Prefix of a kanban worker's binding variables, which no child may receive
/// through a passthrough list or a force override.
pub const KANBAN_BINDING_ENV_PREFIX: &str = "HERMES_KANBAN_";

fn env_key_eq(key: &str, expected: &str) -> bool {
    key == expected || (cfg!(windows) && key.eq_ignore_ascii_case(expected))
}

fn env_key_starts_with(key: &str, prefix: &str) -> bool {
    key.get(..prefix.len())
        .is_some_and(|head| head == prefix || (cfg!(windows) && head.eq_ignore_ascii_case(prefix)))
}

/// Whether `key` names a kanban binding; on Windows, in any ASCII case (the fold is ASCII only).
pub fn is_kanban_env_key(key: &str) -> bool {
    env_key_starts_with(key, KANBAN_BINDING_ENV_PREFIX)
}

pub fn normalize_env_passthrough_name(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty()
        || is_kanban_env_key(trimmed)
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        None
    } else {
        Some(trimmed.to_string())
    }
}

pub fn parse_subprocess_env_passthrough(value: &str) -> BTreeSet<String> {
    value
        .split(|ch: char| ch.is_whitespace() || matches!(ch, ',' | ':' | ';'))
        .filter_map(normalize_env_passthrough_name)
        .collect()
}

/// `hermes_subprocess_env(false)` plus the keys in `passthrough` (the
/// configured and session lists) and in `HERMES_SUBPROCESS_ENV_PASSTHROUGH`,
/// and the `_HERMES_FORCE_<KEY>` overrides, as the terminal tool applies them.
/// For model-facing processes outside the terminal tool, such as `execute_code`.
pub fn hermes_subprocess_env_with_passthrough(
    passthrough: &BTreeSet<String>,
) -> BTreeMap<String, String> {
    let mut env = hermes_subprocess_env(false);
    let mut keys = passthrough.clone();
    if let Ok(raw) = std::env::var(SUBPROCESS_ENV_PASSTHROUGH_VAR) {
        keys.extend(parse_subprocess_env_passthrough(&raw));
    }
    for key in keys {
        if is_kanban_env_key(&key) {
            continue;
        }
        if let Ok(value) = std::env::var(&key) {
            env.insert(key, value);
        }
    }
    for (key, value) in std::env::vars_os() {
        let (Some(key), Some(value)) = (key.to_str(), value.to_str()) else {
            continue;
        };
        if let Some(target) = key.strip_prefix(SUBPROCESS_ENV_FORCE_PREFIX) {
            if !target.is_empty()
                && !is_kanban_env_key(target)
                && should_strip_subprocess_env_key(target, false)
            {
                env.insert(target.to_string(), value.to_string());
            }
        }
    }
    env
}

/// Tier-1 secrets stripped from every managed subprocess, even when provider
/// credentials are intentionally inherited for a model-driving child.
pub const SUBPROCESS_ALWAYS_STRIP_KEYS: &[&str] = &[
    "DAYTONA_API_KEY",
    "DISCORD_BOT_TOKEN",
    "EMAIL_PASSWORD",
    "GATEWAY_ALLOW_ALL_USERS",
    "GATEWAY_ALLOWED_USERS",
    "GH_TOKEN",
    "GITHUB_APP_ID",
    "GITHUB_APP_INSTALLATION_ID",
    "GITHUB_APP_PRIVATE_KEY_PATH",
    "GITHUB_TOKEN",
    "HASS_TOKEN",
    "HERMES_DASHBOARD_SESSION_TOKEN",
    // A kanban worker's binding is its own process's alone: a terminal or
    // code child that inherited it could act as the worker.
    "HERMES_KANBAN_BOARD",
    "HERMES_KANBAN_RUN_ID",
    "HERMES_KANBAN_TASK",
    "HERMES_POLICY_ADMIN_TOKEN",
    "MODAL_TOKEN_ID",
    "MODAL_TOKEN_SECRET",
    "SLACK_APP_TOKEN",
    "SLACK_BOT_TOKEN",
    "SLACK_SIGNING_SECRET",
    "TELEGRAM_BOT_TOKEN",
];

/// Credential-like env vars stripped by default. Callers that legitimately
/// spawn a model-driving child can opt into retaining these while Tier-1 keys
/// remain stripped.
pub const SUBPROCESS_ENV_BLOCKLIST_EXACT: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_TOKEN",
    "AWS_BEARER_TOKEN_BEDROCK",
    "BROWSERBASE_PROJECT_ID",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "COHERE_API_KEY",
    "DAYTONA_API_KEY",
    "DEEPINFRA_API_KEY",
    "DEEPSEEK_API_KEY",
    "DISCORD_BOT_TOKEN",
    "DISCORD_FREE_RESPONSE_CHANNELS",
    "DISCORD_HOME_CHANNEL",
    "DISCORD_HOME_CHANNEL_NAME",
    "DISCORD_REQUIRE_MENTION",
    "EMAIL_ADDRESS",
    "EMAIL_HOME_ADDRESS",
    "EMAIL_HOME_ADDRESS_NAME",
    "EMAIL_IMAP_HOST",
    "EMAIL_PASSWORD",
    "EMAIL_SMTP_HOST",
    "ELEVENLABS_API_KEY",
    "FIRECRAWL_API_KEY",
    "FIREWORKS_API_KEY",
    "GATEWAY_ALLOW_ALL_USERS",
    "GATEWAY_ALLOWED_USERS",
    "GH_TOKEN",
    "GITHUB_APP_ID",
    "GITHUB_APP_INSTALLATION_ID",
    "GITHUB_APP_PRIVATE_KEY_PATH",
    "GITHUB_TOKEN",
    "GLM_API_KEY",
    "GOOGLE_API_KEY",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GROQ_API_KEY",
    "HASS_TOKEN",
    "HASS_URL",
    "HELICONE_API_KEY",
    "HERMES_DASHBOARD_SESSION_TOKEN",
    "HERMES_ENABLE_NOUS_MANAGED_TOOLS",
    "HERMES_OPENAI_API_KEY",
    "HERMES_POLICY_ADMIN_TOKEN",
    "KIMI_API_KEY",
    "LLM_MODEL",
    "MINIMAX_API_KEY",
    "MINIMAX_CN_API_KEY",
    "MISTRAL_API_KEY",
    "MODAL_TOKEN_ID",
    "MODAL_TOKEN_SECRET",
    "NVIDIA_API_KEY",
    "OPENAI_API_KEY",
    "OPENAI_BASE_URL",
    "OPENROUTER_API_KEY",
    "PERPLEXITY_API_KEY",
    "SIGNAL_ACCOUNT",
    "SIGNAL_ALLOWED_USERS",
    "SIGNAL_GROUP_ALLOWED_USERS",
    "SIGNAL_HOME_CHANNEL",
    "SIGNAL_HOME_CHANNEL_NAME",
    "SIGNAL_HTTP_URL",
    "SIGNAL_IGNORE_STORIES",
    "SLACK_ALLOWED_USERS",
    "SLACK_APP_TOKEN",
    "SLACK_BOT_TOKEN",
    "SLACK_HOME_CHANNEL",
    "SLACK_HOME_CHANNEL_NAME",
    "SLACK_SIGNING_SECRET",
    "TELEGRAM_BOT_TOKEN",
    "TELEGRAM_HOME_CHANNEL",
    "TELEGRAM_HOME_CHANNEL_NAME",
    "TOGETHER_API_KEY",
    "UPSTAGE_API_KEY",
    "VERTEX_CREDENTIALS_PATH",
    "WHATSAPP_ALLOWED_USERS",
    "WHATSAPP_ENABLED",
    "WHATSAPP_MODE",
    "XAI_API_KEY",
    "ZAI_API_KEY",
    "Z_AI_API_KEY",
];

pub const SUBPROCESS_ENV_BLOCKLIST_PREFIXES: &[&str] = &[
    "TOOL_GATEWAY_",
    "HERMES_MANAGED_TOOL_GATEWAY_",
    "HERMES_GATEWAY_",
    "HERMES_HTTP_",
];

#[cfg(unix)]
const SANE_PATH_ENTRIES: &[&str] = &[
    "/usr/local/bin",
    "/usr/bin",
    "/bin",
    "/usr/sbin",
    "/sbin",
    "/opt/homebrew/bin",
    "/opt/homebrew/sbin",
];

/// Whether `key` is stripped from subprocess environments; on Windows, matches ASCII case-insensitively.
pub fn should_strip_subprocess_env_key(key: &str, inherit_credentials: bool) -> bool {
    SUBPROCESS_ALWAYS_STRIP_KEYS
        .iter()
        .any(|blocked| env_key_eq(key, blocked))
        || SUBPROCESS_ENV_BLOCKLIST_PREFIXES
            .iter()
            .any(|prefix| env_key_starts_with(key, prefix))
        || (!inherit_credentials
            && SUBPROCESS_ENV_BLOCKLIST_EXACT
                .iter()
                .any(|blocked| env_key_eq(key, blocked)))
        || env_key_starts_with(key, SUBPROCESS_ENV_FORCE_PREFIX)
        || env_key_eq(key, SUBPROCESS_ENV_PASSTHROUGH_VAR)
}

#[cfg(unix)]
pub fn normalize_subprocess_path(path: Option<&str>) -> String {
    let Some(path) = path.filter(|value| !value.trim().is_empty()) else {
        return SANE_PATH_ENTRIES.join(":");
    };
    if std::env::split_paths(path).any(|entry| entry == std::path::Path::new("/usr/bin")) {
        return path.to_string();
    }

    let mut entries: Vec<String> = std::env::split_paths(path)
        .map(|entry| entry.to_string_lossy().to_string())
        .filter(|entry| !entry.is_empty())
        .collect();
    for sane in SANE_PATH_ENTRIES {
        if !entries.iter().any(|entry| entry == sane) {
            entries.push((*sane).to_string());
        }
    }
    entries.join(":")
}

pub fn hermes_subprocess_env(inherit_credentials: bool) -> BTreeMap<String, String> {
    hermes_subprocess_env_from(utf8_env_vars(), inherit_credentials)
}

/// The process environment's entries whose name and value are both UTF-8;
/// `std::env::vars` panics on any other, and a map of strings cannot hold it.
fn utf8_env_vars() -> impl Iterator<Item = (String, String)> {
    std::env::vars_os()
        .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
}

pub fn hermes_subprocess_env_from<I, K, V>(
    vars: I,
    inherit_credentials: bool,
) -> BTreeMap<String, String>
where
    I: IntoIterator<Item = (K, V)>,
    K: Into<String>,
    V: Into<String>,
{
    let mut env = BTreeMap::new();
    for (key, value) in vars {
        let key = key.into();
        if should_strip_subprocess_env_key(&key, inherit_credentials) {
            continue;
        }
        env.insert(key, value.into());
    }
    // Windows keeps the inherited PATH. The sane entries are POSIX
    // directories (`/usr/bin` would search `C:\usr\bin`), and a `:`-joined
    // list hides every Windows directory from the child.
    #[cfg(unix)]
    {
        let path = normalize_subprocess_path(env.get("PATH").map(String::as_str));
        env.insert("PATH".to_string(), path);
    }
    env
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build(vars: &[(&str, &str)], inherit_credentials: bool) -> BTreeMap<String, String> {
        hermes_subprocess_env_from(
            vars.iter()
                .map(|(key, value)| ((*key).to_string(), (*value).to_string())),
            inherit_credentials,
        )
    }

    /// A value no UTF-8 string can hold: a lone 0xFF byte on Unix, a lone
    /// surrogate on Windows.
    fn not_utf8(prefix: &str) -> std::ffi::OsString {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let mut bytes = prefix.as_bytes().to_vec();
            bytes.push(0xff);
            std::ffi::OsString::from_vec(bytes)
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStringExt;
            let mut wide: Vec<u16> = prefix.encode_utf16().collect();
            wide.push(0xD800);
            std::ffi::OsString::from_wide(&wide)
        }
    }

    /// Runs `test` (its full path) in a child copy of this test binary with
    /// `envs` added, so a variable that is not UTF-8 never enters this process,
    /// whose other tests read the environment. True when the child ran it and it
    /// passed.
    fn passes_in_child(test: &str, envs: &[(std::ffi::OsString, std::ffi::OsString)]) -> bool {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--test-threads=1"])
            .env("REFORMED_TEST_CHILD", "1")
            .envs(envs.iter().map(|(k, v)| (k, v)))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        output.status.success() && stdout.contains("1 passed")
    }

    #[test]
    fn a_variable_that_is_not_utf8_is_skipped_not_fatal() {
        if std::env::var_os("REFORMED_TEST_CHILD").is_some() {
            let env = hermes_subprocess_env(false);
            assert_eq!(
                env.get("REFORMED_TEST_GOOD").map(String::as_str),
                Some("kept")
            );
            assert!(!env.keys().any(|key| key.starts_with("REFORMED_TEST_BAD")));
            return;
        }
        assert!(passes_in_child(
            "subprocess_env::tests::a_variable_that_is_not_utf8_is_skipped_not_fatal",
            &[
                ("REFORMED_TEST_GOOD".into(), "kept".into()),
                ("REFORMED_TEST_BAD_VALUE".into(), not_utf8("x")),
                (not_utf8("REFORMED_TEST_BAD_NAME"), "x".into()),
            ],
        ));
    }

    #[test]
    fn model_facing_force_overrides_cannot_restore_a_kanban_binding() {
        if std::env::var_os("REFORMED_TEST_CHILD").is_some() {
            let env = hermes_subprocess_env_with_passthrough(&BTreeSet::new());
            assert!(!env.contains_key("HERMES_KANBAN_TASK"));
            assert_eq!(
                env.get("OPENAI_API_KEY").map(String::as_str),
                Some("fixture")
            );
            return;
        }
        assert!(passes_in_child(
            "subprocess_env::tests::model_facing_force_overrides_cannot_restore_a_kanban_binding",
            &[
                ("_HERMES_FORCE_HERMES_KANBAN_TASK".into(), "fixture".into()),
                ("_HERMES_FORCE_OPENAI_API_KEY".into(), "fixture".into()),
            ],
        ));
    }

    #[test]
    fn provider_keys_are_stripped_by_default() {
        let env = build(
            &[
                ("PATH", "/custom/bin"),
                ("HOME", "/home/user"),
                ("OPENAI_API_KEY", "sk-test"),
                ("HERMES_OPENAI_API_KEY", "sk-hermes"),
                ("ANTHROPIC_API_KEY", "ant-test"),
                ("SAFE_VAR", "keep"),
            ],
            false,
        );
        assert_eq!(env.get("SAFE_VAR").map(String::as_str), Some("keep"));
        assert!(!env.contains_key("OPENAI_API_KEY"));
        assert!(!env.contains_key("HERMES_OPENAI_API_KEY"));
        assert!(!env.contains_key("ANTHROPIC_API_KEY"));
    }

    #[test]
    fn a_kanban_worker_binding_never_reaches_a_child() {
        let env = build(
            &[
                ("HERMES_KANBAN_BOARD", "main"),
                ("HERMES_KANBAN_TASK", "K-0001"),
                ("HERMES_KANBAN_RUN_ID", "run-a"),
                ("HERMES_KANBAN_WORKER_SCOPE", "main/K-0001"),
                ("GITHUB_TOKEN", "placeholder"),
                ("SAFE_VAR", "keep"),
            ],
            true,
        );
        assert_eq!(env.get("SAFE_VAR").map(String::as_str), Some("keep"));
        // The worker-tree marker is a board and task id, not a credential: it stays so
        // the CLI can hold a worker's terminal children to the worker's task.
        assert_eq!(
            env.get("HERMES_KANBAN_WORKER_SCOPE").map(String::as_str),
            Some("main/K-0001")
        );
        assert!(!env.contains_key("GITHUB_TOKEN"));
        for key in [
            "HERMES_KANBAN_BOARD",
            "HERMES_KANBAN_TASK",
            "HERMES_KANBAN_RUN_ID",
        ] {
            assert!(!env.contains_key(key), "{key} reached the child");
        }
    }

    #[test]
    fn a_passthrough_list_cannot_name_a_kanban_binding_variable() {
        assert_eq!(normalize_env_passthrough_name("HERMES_KANBAN_TASK"), None);
        let names = parse_subprocess_env_passthrough("SAFE_VAR,HERMES_KANBAN_RUN_ID");
        assert_eq!(names.into_iter().collect::<Vec<_>>(), vec!["SAFE_VAR"]);
    }

    #[cfg(windows)]
    #[test]
    fn windows_kanban_keys_follow_environment_name_casing() {
        let task = "Hermes_Kanban_Task";
        let scope = "Hermes_Kanban_Worker_Scope";
        let env = build(&[(task, "K-0001"), (scope, "main/K-0001")], true);
        assert!(!env.contains_key(task));
        // The worker tree still receives its scope, but a caller cannot replace it.
        assert_eq!(env.get(scope).map(String::as_str), Some("main/K-0001"));
        assert_eq!(normalize_env_passthrough_name(task), None);
        assert_eq!(normalize_env_passthrough_name(scope), None);
    }

    #[cfg(windows)]
    #[test]
    fn windows_mixed_case_secret_keys_and_prefixes_are_stripped() {
        let vars = [
            ("Openai_Api_Key", "sk-mixed"),
            ("Anthropic_Token", "ant-mixed"),
            ("hermes_openai_api_key", "sk-hermes-mixed"),
            ("gh_token", "ghp-lower"),
            ("Github_Token", "ghp-mixed"),
            ("Hermes_Policy_Admin_Token", "admin-mixed"),
            ("Tool_Gateway_Url", "https://gw.local"),
            ("hermes_gateway_token", "gw-lower"),
            ("Hermes_Http_Port", "8080"),
            ("hermes_managed_tool_gateway_key", "mtg-lower"),
            ("_hermes_force_OPENAI_API_KEY", "sk-force-lower"),
            ("hermes_subprocess_env_passthrough", "OPENAI_API_KEY"),
            ("HERMES_HOME", r"C:\Users\hermes\.hermes"),
            ("Hermes_Home", r"C:\Users\hermes\.hermes"),
            ("NOUS_INFERENCE_BASE_URL", "https://inference.invalid"),
            ("Nous_Inference_Base_Url", "https://inference.invalid"),
            ("Path", r"C:\Windows\System32"),
            ("Hermes_Kanban_Worker_Scope", "main/K-0001"),
            ("ééééééé", "keep-utf8"),
        ];

        let default_env = build(&vars, false);
        for stripped in [
            "Openai_Api_Key",
            "Anthropic_Token",
            "hermes_openai_api_key",
            "gh_token",
            "Github_Token",
            "Hermes_Policy_Admin_Token",
            "Tool_Gateway_Url",
            "hermes_gateway_token",
            "Hermes_Http_Port",
            "hermes_managed_tool_gateway_key",
            "_hermes_force_OPENAI_API_KEY",
            "hermes_subprocess_env_passthrough",
        ] {
            assert!(
                !default_env.contains_key(stripped),
                "{stripped} leaked with inherit_credentials=false"
            );
        }
        for kept in [
            "HERMES_HOME",
            "Hermes_Home",
            "NOUS_INFERENCE_BASE_URL",
            "Nous_Inference_Base_Url",
            "Path",
            "Hermes_Kanban_Worker_Scope",
            "ééééééé",
        ] {
            assert!(default_env.contains_key(kept), "{kept} must be kept");
        }

        // Model-driving children keep Tier-2 credentials whilst Tier-1, prefixes and control vars stay stripped.
        let inherited = build(&vars, true);
        assert_eq!(
            inherited.get("Openai_Api_Key").map(String::as_str),
            Some("sk-mixed")
        );
        assert_eq!(
            inherited.get("Anthropic_Token").map(String::as_str),
            Some("ant-mixed")
        );
        for always_stripped in [
            "gh_token",
            "Github_Token",
            "Hermes_Policy_Admin_Token",
            "Tool_Gateway_Url",
            "hermes_gateway_token",
            "Hermes_Http_Port",
            "hermes_managed_tool_gateway_key",
            "_hermes_force_OPENAI_API_KEY",
            "hermes_subprocess_env_passthrough",
        ] {
            assert!(
                !inherited.contains_key(always_stripped),
                "{always_stripped} leaked with inherit_credentials=true"
            );
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn posix_secret_keys_stay_case_sensitive() {
        let env = build(
            &[
                ("Openai_Api_Key", "keep-mixed"),
                ("gh_token", "keep-lower"),
                ("Tool_Gateway_Url", "keep-prefix"),
                ("_hermes_force_X", "keep-force"),
                ("hermes_subprocess_env_passthrough", "keep-pass"),
                ("OPENAI_API_KEY", "strip-upper"),
                ("GH_TOKEN", "strip-tier1"),
                ("TOOL_GATEWAY_URL", "strip-prefix"),
                ("_HERMES_FORCE_X", "strip-force"),
                ("HERMES_SUBPROCESS_ENV_PASSTHROUGH", "strip-pass"),
                ("HERMES_HOME", "/home/user/.hermes"),
                ("NOUS_INFERENCE_BASE_URL", "https://inference.invalid"),
                ("ééééééé", "keep-utf8"),
            ],
            false,
        );
        for kept in [
            "Openai_Api_Key",
            "gh_token",
            "Tool_Gateway_Url",
            "_hermes_force_X",
            "hermes_subprocess_env_passthrough",
            "HERMES_HOME",
            "NOUS_INFERENCE_BASE_URL",
            "ééééééé",
        ] {
            assert!(env.contains_key(kept), "{kept} should stay on POSIX");
        }
        for stripped in [
            "OPENAI_API_KEY",
            "GH_TOKEN",
            "TOOL_GATEWAY_URL",
            "_HERMES_FORCE_X",
            "HERMES_SUBPROCESS_ENV_PASSTHROUGH",
        ] {
            assert!(!env.contains_key(stripped), "{stripped} should be stripped");
        }
    }

    #[test]
    fn direct_provider_keys_are_stripped_by_default() {
        let env = build(
            &[
                ("DEEPINFRA_API_KEY", "di-test"),
                ("FIREWORKS_API_KEY", "fw-test"),
                ("UPSTAGE_API_KEY", "up-test"),
            ],
            false,
        );
        assert!(!env.contains_key("DEEPINFRA_API_KEY"));
        assert!(!env.contains_key("FIREWORKS_API_KEY"));
        assert!(!env.contains_key("UPSTAGE_API_KEY"));
    }

    #[test]
    fn vertex_credential_paths_are_stripped_by_default() {
        let env = build(
            &[
                ("VERTEX_CREDENTIALS_PATH", "/secrets/sa.json"),
                ("GOOGLE_APPLICATION_CREDENTIALS", "/secrets/sa.json"),
                ("VERTEX_REGION", "global"),
            ],
            false,
        );
        assert!(!env.contains_key("VERTEX_CREDENTIALS_PATH"));
        assert!(!env.contains_key("GOOGLE_APPLICATION_CREDENTIALS"));
        assert_eq!(env.get("VERTEX_REGION").map(String::as_str), Some("global"));
    }

    #[test]
    fn provider_keys_can_be_inherited_but_tier1_stays_stripped() {
        let env = build(
            &[
                ("OPENAI_API_KEY", "sk-test"),
                ("ANTHROPIC_API_KEY", "ant-test"),
                ("GH_TOKEN", "ghp-secret"),
                ("TELEGRAM_BOT_TOKEN", "bot-secret"),
                ("HERMES_GATEWAY_TOKEN", "gateway-secret"),
            ],
            true,
        );
        assert_eq!(
            env.get("OPENAI_API_KEY").map(String::as_str),
            Some("sk-test")
        );
        assert_eq!(
            env.get("ANTHROPIC_API_KEY").map(String::as_str),
            Some("ant-test")
        );
        assert!(!env.contains_key("GH_TOKEN"));
        assert!(!env.contains_key("TELEGRAM_BOT_TOKEN"));
        assert!(!env.contains_key("HERMES_GATEWAY_TOKEN"));
    }

    #[test]
    fn force_and_passthrough_control_vars_never_leak() {
        let env = build(
            &[
                ("_HERMES_FORCE_OPENAI_API_KEY", "sk-force"),
                ("HERMES_SUBPROCESS_ENV_PASSTHROUGH", "OPENAI_API_KEY"),
            ],
            true,
        );
        assert!(!env.contains_key("_HERMES_FORCE_OPENAI_API_KEY"));
        assert!(!env.contains_key("HERMES_SUBPROCESS_ENV_PASSTHROUGH"));
    }

    #[cfg(unix)]
    #[test]
    fn path_keeps_its_entries_and_gains_the_sane_ones() {
        let env = build(&[("PATH", "/custom/bin")], false);
        let path = env.get("PATH").expect("PATH is always set");
        assert!(path.starts_with("/custom/bin:"), "{path}");
        assert!(path.split(':').any(|entry| entry == "/usr/bin"), "{path}");

        let env = build(&[("HOME", "/home/user")], false);
        assert_eq!(
            env.get("PATH").map(String::as_str),
            Some(SANE_PATH_ENTRIES.join(":").as_str())
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_path_is_inherited_unchanged_under_either_spelling() {
        let inherited = r"C:\Windows\System32;C:\Program Files\Git\cmd";
        for name in ["PATH", "Path"] {
            let env = build(&[(name, inherited)], false);
            let paths: Vec<(&str, &str)> = env
                .iter()
                .filter(|(key, _)| key.eq_ignore_ascii_case("PATH"))
                .map(|(key, value)| (key.as_str(), value.as_str()))
                .collect();
            assert_eq!(paths, [(name, inherited)]);
        }
    }
}
