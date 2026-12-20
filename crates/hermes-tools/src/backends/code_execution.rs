//! Real code execution backend: run snippets via tokio::process::Command.

use async_trait::async_trait;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::process::Stdio;
use tokio::process::Command as TokioCommand;

use crate::ansi_strip::strip_ansi;
use crate::tools::code_execution::{
    apply_msix_git_path_in_env, resolve_windows_shell_or_default, CodeExecutionBackend,
};
use hermes_core::{subprocess::CommandNoWindowExt, ToolError};

/// Code execution backend using local non-Python interpreters.
pub struct LocalCodeExecutionBackend {
    default_timeout_secs: u64,
}

impl LocalCodeExecutionBackend {
    pub fn new(default_timeout_secs: u64) -> Self {
        Self {
            default_timeout_secs,
        }
    }

    async fn execute_in(
        &self,
        code: &str,
        language: Option<&str>,
        timeout: Option<u64>,
        temp_dir: &std::path::Path,
        interpreter_override: Option<&str>,
    ) -> Result<String, ToolError> {
        let spec = resolve_language_spec(language)?;
        let timeout_secs = timeout.unwrap_or(self.default_timeout_secs);
        let (interpreter, mut cmd) =
            prepare_code_command(spec, code, temp_dir, interpreter_override).await?;
        let lang = spec.0;

        let result = tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), async {
            let output = cmd.output().await.map_err(|e| {
                ToolError::ExecutionFailed(format!("Failed to spawn {}: {}", interpreter, e))
            })?;
            Ok::<_, ToolError>((
                output.status.code().unwrap_or(-1),
                output.stdout,
                output.stderr,
            ))
        })
        .await;

        match result {
            Ok(Ok((exit_code, stdout, stderr))) => {
                let stdout_str = strip_ansi(&String::from_utf8_lossy(&stdout)).into_owned();
                let stderr_str = strip_ansi(&String::from_utf8_lossy(&stderr)).into_owned();
                Ok(json!({
                    "exit_code": exit_code,
                    "stdout": stdout_str,
                    "stderr": stderr_str,
                    "language": lang,
                })
                .to_string())
            }
            Ok(Err(e)) => Err(e),
            Err(_) => Err(ToolError::Timeout(format!(
                "Code execution timed out after {}s",
                timeout_secs
            ))),
        }
    }
}

impl Default for LocalCodeExecutionBackend {
    fn default() -> Self {
        Self::new(30)
    }
}

fn resolve_language_spec(
    language: Option<&str>,
) -> Result<(&str, &'static str, &'static str), ToolError> {
    let Some(lang) = language else {
        return Err(ToolError::InvalidParams(
            "Missing language parameter; Reformed Agent does not default to Python in the Rust-only runtime".into(),
        ));
    };
    let (default_interpreter, flag) = match lang {
        "python" | "python3" => {
            return Err(ToolError::InvalidParams(
                "Python execution is disabled in Reformed Agent's Rust-only runtime".into(),
            ))
        }
        "javascript" | "js" | "node" => ("node", "-e"),
        "typescript" | "ts" => ("npx", ""),
        "bash" | "sh" => ("bash", "-c"),
        other => {
            return Err(ToolError::InvalidParams(format!(
                "Unsupported language: {}",
                other
            )))
        }
    };
    Ok((lang, default_interpreter, flag))
}

async fn prepare_code_command(
    (lang, default_interpreter, flag): (&str, &str, &str),
    code: &str,
    temp_dir: &std::path::Path,
    interpreter_override: Option<&str>,
) -> Result<(String, TokioCommand), ToolError> {
    // Model-written code gets the environment without provider keys and
    // other credentials, except those the user passed through, as the
    // terminal tool does. On Windows, inherited MSIX Git directories on
    // PATH are swapped for a verified non-WindowsApps Git copy in place.
    let passthrough = crate::tools::env_passthrough::get_all_passthrough();
    let env = prepare_code_subprocess_env(&passthrough);
    let interpreter = resolve_interpreter(lang, default_interpreter, interpreter_override, &env);
    let mut cmd = TokioCommand::new(&interpreter);
    if lang == "typescript" {
        let tmp = temp_dir.join(format!("hermes_exec_{}.ts", uuid::Uuid::new_v4()));
        tokio::fs::write(&tmp, code)
            .await
            .map_err(|e| ToolError::ExecutionFailed(format!("Failed to write temp file: {}", e)))?;
        cmd.arg("ts-node").arg(tmp.to_str().unwrap_or(""));
    } else {
        cmd.arg(flag).arg(code);
    }
    cmd.env_clear().envs(&env);
    apply_code_subprocess_home(&mut cmd);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd.suppress_windows_console();
    Ok((interpreter, cmd))
}

fn prepare_code_subprocess_env(passthrough: &BTreeSet<String>) -> BTreeMap<String, String> {
    let mut env = hermes_core::subprocess_env::hermes_subprocess_env_with_passthrough(passthrough);
    apply_msix_git_path_in_env(
        &mut env,
        cfg!(windows).then_some(';'),
        hermes_home_dir().as_deref(),
        std::path::Path::is_file,
        std::path::Path::is_dir,
    );
    env
}

fn resolve_interpreter(
    lang: &str,
    default_interpreter: &str,
    interpreter_override: Option<&str>,
    env: &BTreeMap<String, String>,
) -> String {
    if let Some(custom) = interpreter_override {
        return custom.to_string();
    }
    if matches!(lang, "bash" | "sh") {
        return resolve_windows_shell_or_default(
            lang,
            default_interpreter,
            env,
            cfg!(windows).then_some(';'),
            std::path::Path::is_file,
        );
    }
    default_interpreter.to_string()
}

fn hermes_home_dir() -> Option<std::path::PathBuf> {
    hermes_config::paths::explicit_home()
}

fn real_home_dir() -> Option<std::path::PathBuf> {
    std::env::var_os("HERMES_REAL_HOME")
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(std::path::PathBuf::from))
        .or_else(|| std::env::var_os("USERPROFILE").map(std::path::PathBuf::from))
}

fn code_subprocess_home() -> Option<std::path::PathBuf> {
    match std::env::var("TERMINAL_HOME_MODE")
        .ok()
        .map(|v| v.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("profile") | Some("isolated") => {
            let home = hermes_home_dir()?.join("home");
            if std::fs::create_dir_all(&home).is_ok() {
                Some(home)
            } else {
                real_home_dir()
            }
        }
        _ => real_home_dir(),
    }
}

fn apply_code_subprocess_home(cmd: &mut TokioCommand) {
    if let Some(real_home) = real_home_dir() {
        cmd.env("HERMES_REAL_HOME", real_home);
    }
    if let Some(home) = code_subprocess_home() {
        cmd.env("HOME", home);
    }
}

#[async_trait]
impl CodeExecutionBackend for LocalCodeExecutionBackend {
    async fn execute(
        &self,
        code: &str,
        language: Option<&str>,
        timeout: Option<u64>,
    ) -> Result<String, ToolError> {
        self.execute_in(code, language, timeout, &std::env::temp_dir(), None)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hermes_config::managed_gateway::test_lock;

    #[tokio::test]
    async fn missing_language_does_not_default_to_python() {
        let backend = LocalCodeExecutionBackend::default();
        let err = backend
            .execute("print(1)", None, Some(1))
            .await
            .expect_err("missing language should fail");
        assert!(err
            .to_string()
            .contains("does not default to Python in the Rust-only runtime"));
    }

    #[tokio::test]
    async fn python_execution_is_disabled() {
        let backend = LocalCodeExecutionBackend::default();
        let err = backend
            .execute("print(1)", Some("python"), Some(1))
            .await
            .expect_err("python should fail");
        assert!(err.to_string().contains("Python execution is disabled"));
    }

    #[test]
    fn profile_home_mode_sets_home_for_shell_snippets() {
        let _global_env = test_lock::lock();
        let real = tempfile::tempdir().expect("real home");
        let hermes = tempfile::tempdir().expect("hermes home");
        let _home = EnvGuard::set("HOME", real.path().to_string_lossy().as_ref());
        let _real_home = EnvGuard::set("HERMES_REAL_HOME", real.path().to_string_lossy().as_ref());
        let _hermes_home = EnvGuard::set("HERMES_HOME", hermes.path().to_string_lossy().as_ref());
        let _mode = EnvGuard::set("TERMINAL_HOME_MODE", "profile");
        let backend = LocalCodeExecutionBackend::default();

        let runtime = test_runtime();
        // An MSYS bash on Windows prints HOME in its POSIX form, so prove
        // which directory HOME names by writing a file through it.
        let raw = runtime.block_on(async {
            backend
                .execute(
                    "printf home-probe > \"$HOME/home-probe\" && printf '%s' \"$HERMES_REAL_HOME\"",
                    Some("bash"),
                    Some(5),
                )
                .await
        });
        let raw = raw.expect("bash should run");
        let payload: serde_json::Value = serde_json::from_str(&raw).expect("json payload");
        assert_eq!(
            payload["stdout"].as_str().unwrap(),
            real.path().display().to_string()
        );
        assert_eq!(
            std::fs::read_to_string(hermes.path().join("home").join("home-probe"))
                .expect("probe written through HOME"),
            "home-probe"
        );
    }

    /// Sets `OPENAI_API_KEY` to `canary` with no passthrough in force (an
    /// empty `HERMES_HOME`, so no configured list), runs `setup`, then returns
    /// what model code sees for it. Callers hold `test_lock`.
    fn openai_key_seen_by_model_code(canary: &str, setup: impl FnOnce()) -> String {
        let home = tempfile::tempdir().expect("tempdir");
        let _home = EnvGuard::set("HERMES_HOME", home.path().to_str().unwrap());
        crate::tools::env_passthrough::reset_config_passthrough_cache_for_tests();
        let _key = EnvGuard::set("OPENAI_API_KEY", canary);
        let _force = EnvGuard::remove("_HERMES_FORCE_OPENAI_API_KEY");
        crate::tools::env_passthrough::clear_env_passthrough();
        let _pass = EnvGuard::remove("HERMES_SUBPROCESS_ENV_PASSTHROUGH");
        setup();
        let runtime = test_runtime();
        let raw = runtime
            .block_on(LocalCodeExecutionBackend::default().execute(
                "printf '%s' \"${OPENAI_API_KEY:-absent}\"",
                Some("bash"),
                Some(5),
            ))
            .expect("bash should run");
        crate::tools::env_passthrough::clear_env_passthrough();
        let payload: serde_json::Value = serde_json::from_str(&raw).expect("json payload");
        payload["stdout"].as_str().unwrap().to_string()
    }

    #[test]
    fn model_code_does_not_see_provider_credentials() {
        let _global_env = test_lock::lock();
        assert_eq!(openai_key_seen_by_model_code("sk-canary", || {}), "absent");
    }

    #[test]
    fn model_code_sees_credentials_the_user_passed_through() {
        let _global_env = test_lock::lock();
        let seen = openai_key_seen_by_model_code("sk-canary", || {
            std::env::set_var("HERMES_SUBPROCESS_ENV_PASSTHROUGH", "OPENAI_API_KEY");
        });
        assert_eq!(seen, "sk-canary");
    }

    #[test]
    fn model_code_sees_credentials_on_the_passthrough_list() {
        let _global_env = test_lock::lock();
        let seen = openai_key_seen_by_model_code("sk-canary", || {
            crate::tools::env_passthrough::register_env_passthrough(["OPENAI_API_KEY"]);
            // Only the list, not the variable it is mirrored to.
            std::env::remove_var("HERMES_SUBPROCESS_ENV_PASSTHROUGH");
        });
        assert_eq!(seen, "sk-canary");
    }

    fn sub(root: &std::path::Path, segs: &[&str]) -> std::path::PathBuf {
        segs.iter().fold(root.to_path_buf(), |p, s| p.join(s))
    }

    #[test]
    fn subprocess_env_preserves_msix_git_rewrite_without_leaking_secrets() {
        let _global_env = test_lock::lock();
        let tmp = tempfile::tempdir().expect("tempdir");
        let pkg_cmd = sub(tmp.path(), &["WindowsApps", "Pkg", "git", "cmd"]);
        let copy_cmd = sub(tmp.path(), &["hermes", "tools", "git", "cmd"]);
        for dir in [&pkg_cmd, &copy_cmd] {
            std::fs::create_dir_all(dir).expect("mkdir");
            std::fs::write(dir.join("git.exe"), b"stub").expect("git");
        }
        let _oai = EnvGuard::set("OPENAI_API_KEY", "canary-oai");
        let _ant = EnvGuard::set("ANTHROPIC_API_KEY", "canary-ant");
        let _or = EnvGuard::set("OPENROUTER_API_KEY", "canary-or");
        let _gh = EnvGuard::set("GH_TOKEN", "canary-gh");
        let hermes = tmp.path().join("hermes");
        let _home = EnvGuard::set("HERMES_HOME", hermes.to_str().unwrap());
        let mut env = prepare_code_subprocess_env(&BTreeSet::new());
        for key in [
            "OPENAI_API_KEY",
            "ANTHROPIC_API_KEY",
            "OPENROUTER_API_KEY",
            "GH_TOKEN",
        ] {
            assert!(!env.keys().any(|k| k.eq_ignore_ascii_case(key)), "{key}");
        }
        env.insert("PATH".into(), pkg_cmd.display().to_string());
        apply_msix_git_path_in_env(
            &mut env,
            Some(';'),
            Some(&hermes),
            std::path::Path::is_file,
            std::path::Path::is_dir,
        );
        assert_eq!(env["PATH"], copy_cmd.display().to_string());
        assert_eq!(resolve_interpreter("node", "node", None, &env), "node");
    }

    #[test]
    fn windows_shell_resolution_skips_system32_windowsapps_and_uses_git_siblings() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        let (sys32, apps, git) = (
            root.join("System32"),
            root.join("WindowsApps"),
            root.join("Git"),
        );
        for rel in [
            sys32.join("bash.exe"),
            apps.join("bash.exe"),
            sub(&git, &["cmd", "git.exe"]),
            sub(&git, &["usr", "bin", "bash.exe"]),
        ] {
            std::fs::create_dir_all(rel.parent().unwrap()).expect("mkdir");
            std::fs::write(rel, b"stub").expect("write");
        }
        let pick = |lang, env: &BTreeMap<String, String>, sep| {
            resolve_windows_shell_or_default(lang, "bash", env, sep, std::path::Path::is_file)
        };
        let mut env = BTreeMap::new();
        assert_eq!(pick("bash", &env, Some(';')), "bash");
        env.insert(
            "Path".into(),
            format!(
                ";rel;\\\\u\\s;{};{};\"{}\"",
                sys32.display(),
                apps.display(),
                git.join("cmd").display()
            ),
        );
        assert_eq!(pick("bash", &env, None), "bash");
        let usr_bash = sub(&git, &["usr", "bin", "bash.exe"]);
        assert_eq!(pick("bash", &env, Some(';')), usr_bash.to_string_lossy());
        assert_eq!(pick("sh", &env, Some(';')), usr_bash.to_string_lossy());
        let direct_sh = sub(&git, &["bin", "sh.exe"]);
        std::fs::create_dir_all(direct_sh.parent().unwrap()).expect("bin");
        std::fs::write(&direct_sh, b"stub").expect("sh");
        env.insert(
            "Path".into(),
            format!("{};{}", sys32.display(), git.join("bin").display()),
        );
        assert_eq!(pick("sh", &env, Some(';')), direct_sh.to_string_lossy());
        env.insert("Path".into(), root.join("empty").display().to_string());
        assert_eq!(pick("bash", &env, Some(';')), "bash");
    }

    fn test_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime")
    }

    #[test]
    fn resolve_language_spec_maps_supported_and_rejects_unsupported() {
        for (input, expected) in [
            ("javascript", ("javascript", "node", "-e")),
            ("js", ("js", "node", "-e")),
            ("node", ("node", "node", "-e")),
            ("typescript", ("typescript", "npx", "")),
            ("ts", ("ts", "npx", "")),
            ("bash", ("bash", "bash", "-c")),
            ("sh", ("sh", "bash", "-c")),
        ] {
            assert_eq!(resolve_language_spec(Some(input)).unwrap(), expected);
        }
        assert!(resolve_language_spec(Some("python3")).is_err());
    }

    #[test]
    fn profile_home_fallback_and_temp_write_errors() {
        let _global_env = test_lock::lock();
        let real = tempfile::tempdir().expect("real home");
        let hermes = tempfile::tempdir().expect("hermes home");
        let blocking_file = hermes.path().join("home");
        std::fs::write(&blocking_file, b"not a dir").expect("blocking file");
        let _real_home = EnvGuard::set("HERMES_REAL_HOME", real.path().to_string_lossy().as_ref());
        let _hermes_home = EnvGuard::set("HERMES_HOME", hermes.path().to_string_lossy().as_ref());
        let _mode = EnvGuard::set("TERMINAL_HOME_MODE", "profile");
        assert_eq!(code_subprocess_home(), Some(real.path().to_path_buf()));

        let runtime = test_runtime();
        let backend = LocalCodeExecutionBackend::default();
        let bad_tmp = blocking_file.join("nested");
        let err = runtime
            .block_on(backend.execute_in(
                "console.log(1)",
                Some("typescript"),
                Some(1),
                &bad_tmp,
                None,
            ))
            .expect_err("unwritable temp dir should fail");
        assert!(err.to_string().contains("Failed to write temp file"));
    }

    #[test]
    fn spawn_unsupported_language_and_timeout_errors() {
        let _global_env = test_lock::lock();
        let real = tempfile::tempdir().expect("real home");
        let runtime = test_runtime();
        let backend = LocalCodeExecutionBackend::default();
        let missing = Some("/nonexistent/hermes-missing-interpreter");

        let err = runtime
            .block_on(backend.execute_in(
                "console.log(1)",
                Some("typescript"),
                Some(1),
                real.path(),
                missing,
            ))
            .expect_err("missing typescript interpreter should fail to spawn");
        assert!(err.to_string().contains("Failed to spawn"));

        let err = runtime
            .block_on(backend.execute_in("echo hi", Some("bash"), Some(1), real.path(), missing))
            .expect_err("missing interpreter should fail to spawn");
        assert!(err.to_string().contains("Failed to spawn"));

        let err = runtime
            .block_on(backend.execute_in("x", Some("cobol"), Some(1), real.path(), None))
            .expect_err("unsupported language should fail");
        assert!(err.to_string().contains("Unsupported language: cobol"));

        #[cfg(unix)]
        {
            let err = runtime
                .block_on(backend.execute_in("sleep 2", Some("sh"), Some(0), real.path(), None))
                .expect_err("zero-second timeout should expire");
            assert!(err.to_string().contains("timed out"));
        }
    }

    struct EnvGuard {
        key: &'static str,
        original: Option<String>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let original = std::env::var(key).ok();
            std::env::set_var(key, value);
            Self { key, original }
        }

        fn remove(key: &'static str) -> Self {
            let original = std::env::var(key).ok();
            std::env::remove_var(key);
            Self { key, original }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.original {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }
}
