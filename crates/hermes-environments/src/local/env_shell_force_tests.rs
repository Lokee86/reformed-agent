use super::{
    is_forceable_subprocess_env, scrub_subprocess_env, should_strip_subprocess_env, LocalBackend,
    TokioCommand,
};
use hermes_core::TerminalBackend;
use hermes_core::subprocess_env::{
    parse_subprocess_env_passthrough, SUBPROCESS_ENV_FORCE_TARGETS_VAR,
    SUBPROCESS_ENV_PASSTHROUGH_VAR,
};

#[test]
fn forceable_guard_blocks_onepassword_tier1_and_control_vars_while_keeping_tier2() {
    for blocked in [
        "",
        "OP_SESSION",
        "OP_SESSION_my",
        "OP_CONNECT_TOKEN",
        "OP_CONNECT_HOST",
        "OP_SERVICE_ACCOUNT_TOKEN",
        "TELEGRAM_BOT_TOKEN",
        "HERMES_KANBAN_TASK",
        "_HERMES_FORCE_OP_CONNECT_TOKEN",
        SUBPROCESS_ENV_PASSTHROUGH_VAR,
        SUBPROCESS_ENV_FORCE_TARGETS_VAR,
        "OP_SESSIONX",
    ] {
        assert!(
            !is_forceable_subprocess_env(blocked),
            "{blocked} must not be forceable"
        );
    }
    assert!(should_strip_subprocess_env("OP_SESSION_my"));
    assert!(should_strip_subprocess_env("OP_CONNECT_TOKEN"));
    assert!(should_strip_subprocess_env(SUBPROCESS_ENV_FORCE_TARGETS_VAR));
    assert!(!should_strip_subprocess_env("OP_SESSIONX"));
    assert!(is_forceable_subprocess_env("OPENAI_API_KEY"));

    let passthrough = parse_subprocess_env_passthrough(
        "OP_SESSION_my,OP_CONNECT_TOKEN,_HERMES_FORCE_OP_CONNECT_TOKEN,OP_SESSIONX",
    );
    assert!(!passthrough.contains("OP_SESSION_my"));
    assert!(!passthrough.contains("OP_CONNECT_TOKEN"));
    assert!(!passthrough.contains("_HERMES_FORCE_OP_CONNECT_TOKEN"));
    assert!(passthrough.contains("OP_SESSIONX"));
}

fn assert_scrubbed_control_sentinels() {
    let mut cmd = TokioCommand::new("true");
    scrub_subprocess_env(
        &mut cmd,
        &[
            "_HERMES_FORCE_OP_CONNECT_TOKEN".to_string(),
            SUBPROCESS_ENV_PASSTHROUGH_VAR.to_string(),
            SUBPROCESS_ENV_FORCE_TARGETS_VAR.to_string(),
        ],
    );
    let entries: Vec<(String, Option<String>)> = cmd
        .as_std()
        .get_envs()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.map(|val| val.to_string_lossy().into_owned()),
            )
        })
        .collect();
    for removed in [
        "_HERMES_FORCE_OP_CONNECT_TOKEN",
        "_HERMES_FORCE__HERMES_FORCE_OP_CONNECT_TOKEN",
        SUBPROCESS_ENV_PASSTHROUGH_VAR,
        SUBPROCESS_ENV_FORCE_TARGETS_VAR,
    ] {
        assert!(
            entries.iter().any(|(k, v)| k == removed && v.is_none()),
            "{removed} must be removed: {entries:?}"
        );
    }
    assert!(entries.iter().all(|(_, v)| {
        !matches!(
            v.as_deref(),
            Some("sentinel-local-wrap" | "sentinel-local-doubled")
        )
    }));
}

fn run_child_test(qualified: &str, flag: &str, envs: &[(&str, &str)]) {
    let profile = std::env::var_os("LLVM_PROFILE_FILE");
    let (_, test_name) = qualified.split_once("::").expect("test name");
    let mut cmd = std::process::Command::new(std::env::current_exe().expect("test binary"));
    cmd.args(["--exact", test_name, "--test-threads=1"])
        .envs(profile.iter().map(|file| ("LLVM_PROFILE_FILE", file)))
        .env(flag, "1");
    for (key, value) in envs {
        cmd.env(key, value);
    }
    let child = cmd.output().expect("run child test");
    let stdout = String::from_utf8_lossy(&child.stdout);
    assert!(
        child.status.success() && stdout.contains("1 passed"),
        "{stdout}"
    );
}

#[test]
fn scrub_subprocess_env_blocks_passthrough_and_doubled_force_control_sentinels() {
    const CHILD_FLAG: &str = "HERMES_LOCAL_ENV_CONTROL_GUARD_CHILD";
    if std::env::var_os(CHILD_FLAG).is_none() {
        run_child_test(
            concat!(
                module_path!(),
                "::scrub_subprocess_env_blocks_passthrough_and_doubled_force_control_sentinels"
            ),
            CHILD_FLAG,
            &[
                ("_HERMES_FORCE_OP_CONNECT_TOKEN", "sentinel-local-wrap"),
                (
                    "_HERMES_FORCE__HERMES_FORCE_OP_CONNECT_TOKEN",
                    "sentinel-local-doubled",
                ),
                (
                    "_HERMES_FORCE_HERMES_SUBPROCESS_ENV_PASSTHROUGH",
                    "OP_SESSION_work",
                ),
                (
                    "_HERMES_FORCE_HERMES_SUBPROCESS_FORCE_TARGETS",
                    "OP_SESSION_work",
                ),
                (
                    SUBPROCESS_ENV_PASSTHROUGH_VAR,
                    "_HERMES_FORCE_OP_CONNECT_TOKEN,HERMES_SUBPROCESS_FORCE_TARGETS",
                ),
            ],
        );
        return;
    }
    assert_scrubbed_control_sentinels();
}

#[cfg(unix)]
#[test]
fn unix_shell_cleanup_unsets_tier1_and_kanban_despite_exemptions_while_keeping_tier2_and_scope() {
    use super::shell_env_cleanup_snippet;
    use hermes_core::subprocess_env::SUBPROCESS_ALWAYS_STRIP_KEYS;

    let snippet = shell_env_cleanup_snippet(&[
        "OPENAI_API_KEY".to_string(),
        "OP_SESSION_work".to_string(),
        "OP_CONNECT_TOKEN".to_string(),
    ]);
    for key in SUBPROCESS_ALWAYS_STRIP_KEYS {
        assert!(
            snippet.contains(&format!(" {key}")),
            "missing unconditional unset for Tier-1 key {key}"
        );
    }
    for exempt_var in [SUBPROCESS_ENV_PASSTHROUGH_VAR, SUBPROCESS_ENV_FORCE_TARGETS_VAR] {
        let script = format!(
            "export OP_SESSION_work=s1 OP_CONNECT_TOKEN=s2 GH_TOKEN=s3 \
             HERMES_KANBAN_TASK=t1 HERMES_KANBAN_WORKER_SCOPE=main/K-1 \
             OPENAI_API_KEY=tier2-ok _HERMES_FORCE_OP_CONNECT_TOKEN=s4 \
             {exempt_var}='OP_SESSION_work OP_CONNECT_TOKEN GH_TOKEN HERMES_KANBAN_TASK OPENAI_API_KEY _HERMES_FORCE_OP_CONNECT_TOKEN'; \
             {snippet} \
             printf '%s|%s|%s|%s|%s|%s|%s|%s|%s' \
             \"${{OP_SESSION_work:-}}\" \"${{OP_CONNECT_TOKEN:-}}\" \"${{GH_TOKEN:-}}\" \
             \"${{HERMES_KANBAN_TASK:-}}\" \"${{_HERMES_FORCE_OP_CONNECT_TOKEN:-}}\" \
             \"${{HERMES_SUBPROCESS_FORCE_TARGETS:-}}\" \"${{HERMES_SUBPROCESS_ENV_PASSTHROUGH:-}}\" \
             \"${{OPENAI_API_KEY:-}}\" \"${{HERMES_KANBAN_WORKER_SCOPE:-}}\""
        );
        let out = std::process::Command::new("/bin/sh")
            .args(["-c", &script])
            .output()
            .expect("run shell cleanup");
        assert!(out.status.success(), "{:?}", out.stderr);
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "|||||||tier2-ok|main/K-1",
            "exempt_var={exempt_var}"
        );
    }
}

fn assert_valid_tier2_override_child_env_hides_control_vars() {
    let backend = LocalBackend::new_with_shell_init(
        10,
        1_048_576,
        Vec::new(),
        false,
        vec!["HERMES_GATEWAY_SECRET".to_string()],
    );
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let output = rt
        .block_on(backend.execute_command(
            "printf '%s|%s|%s|%s|%s' \"${OPENAI_API_KEY:-}\" \"${HERMES_GATEWAY_SECRET:-}\" \"${HERMES_SUBPROCESS_FORCE_TARGETS:-}\" \"${HERMES_SUBPROCESS_ENV_PASSTHROUGH:-}\" \"${_HERMES_FORCE_OPENAI_API_KEY:-}\"",
            Some(10),
            None,
            false,
            false,
        ))
        .expect("execute valid tier2 override check");
    assert_eq!(output.exit_code, 0, "stderr={}", output.stderr);
    assert_eq!(output.stdout, "tier2-forced-ok|tier2-pass-ok|||");
}

#[test]
fn valid_tier2_override_reaches_child_without_control_vars() {
    const CHILD_FLAG: &str = "HERMES_LOCAL_ENV_TIER2_CLEANUP_CHILD";
    if std::env::var_os(CHILD_FLAG).is_none() {
        run_child_test(
            concat!(
                module_path!(),
                "::valid_tier2_override_reaches_child_without_control_vars"
            ),
            CHILD_FLAG,
            &[
                ("_HERMES_FORCE_OPENAI_API_KEY", "tier2-forced-ok"),
                ("HERMES_GATEWAY_SECRET", "tier2-pass-ok"),
                (SUBPROCESS_ENV_PASSTHROUGH_VAR, "HERMES_GATEWAY_SECRET"),
            ],
        );
        return;
    }
    assert_valid_tier2_override_child_env_hides_control_vars();
}
