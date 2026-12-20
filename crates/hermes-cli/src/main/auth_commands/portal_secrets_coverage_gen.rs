use super::*;
use clap::Parser;
use std::path::Path;

fn opt(v: &str) -> Option<String> {
    Some(v.to_string())
}

/// Builds a `Cli` whose state root, secret vault and auth pool all live under `dir`.
/// Returns `None` if no supported flag redirects every path there; callers then
/// skip the test so the real home directory is never touched.
fn cli_in(dir: &Path) -> Option<Cli> {
    let d = dir.to_string_lossy().to_string();
    let cli = Cli::try_parse_from(["reformed", "--config-dir", d.as_str()]).expect("parse cli");
    assert!(
        secret_vault_path_for_cli(&cli).starts_with(dir)
            && auth_pool_path_for_cli(&cli).starts_with(dir)
            && hermes_state_root(&cli).starts_with(dir)
    );
    Some(cli)
}

fn config_msg(r: Result<(), AgentError>) -> String {
    let err = r.expect_err("expected a config error");
    assert!(
        matches!(err, AgentError::Config(_)),
        "expected Config error, got {err:?}"
    );
    err.to_string()
        .strip_prefix("Configuration error: ")
        .expect("AgentError::Config Display prefix")
        .to_string()
}

async fn vault_provider_count(dir: &Path) -> usize {
    let cli = cli_in(dir).expect("cli");
    let path = secret_vault_path_for_cli(&cli);
    let store = FileTokenStore::new(&path).await.expect("open vault");
    store.list_providers().await.len()
}

fn pool_entry_count(dir: &Path) -> usize {
    let cli = cli_in(dir).expect("cli");
    let pool = load_auth_pool_store(&auth_pool_path_for_cli(&cli)).expect("load pool");
    pool.providers.values().map(|v| v.len()).sum::<usize>()
}

#[tokio::test]
async fn secrets_lifecycle_set_get_list_remove() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path();
    let cli = cli_in(dir).expect("cli");

    // Empty vault listing works.
    assert!(run_secrets(cli, None, None, None, false).await.is_ok());
    assert_eq!(vault_provider_count(dir).await, 0);

    // Set a secret.
    let r = run_secrets(
        cli_in(dir).unwrap(),
        opt("set"),
        opt("openrouter"),
        opt("  sk-coverage-secret-value  "),
        false,
    )
    .await;
    assert!(r.is_ok());
    assert_eq!(vault_provider_count(dir).await, 1);

    // Non-empty listing via "status".
    assert!(
        run_secrets(cli_in(dir).unwrap(), opt("status"), None, None, false)
            .await
            .is_ok()
    );

    // Get (masked).
    assert!(run_secrets(
        cli_in(dir).unwrap(),
        opt("get"),
        opt("openrouter"),
        None,
        false
    )
    .await
    .is_ok());

    // Get missing provider.
    let msg = config_msg(
        run_secrets(
            cli_in(dir).unwrap(),
            opt("get"),
            opt("nonexistent-coverage-provider"),
            None,
            false,
        )
        .await,
    );
    assert!(msg.contains("No secret stored"));

    // Remove existing.
    assert!(run_secrets(
        cli_in(dir).unwrap(),
        opt("remove"),
        opt("openrouter"),
        None,
        false
    )
    .await
    .is_ok());
    assert_eq!(vault_provider_count(dir).await, 0);

    // Remove again: nothing found but still Ok.
    assert!(run_secrets(
        cli_in(dir).unwrap(),
        opt("rm"),
        opt("openrouter"),
        None,
        false
    )
    .await
    .is_ok());
    assert_eq!(vault_provider_count(dir).await, 0);
}

#[tokio::test]
async fn secrets_error_paths() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path();

    let msg = config_msg(
        run_secrets(
            cli_in(dir).unwrap(),
            opt("set"),
            opt("openrouter"),
            opt("    "),
            false,
        )
        .await,
    );
    assert!(msg.contains("Secret cannot be empty"));
    assert_eq!(vault_provider_count(dir).await, 0);

    let msg = config_msg(run_secrets(cli_in(dir).unwrap(), opt("set"), None, None, false).await);
    assert!(msg.contains("secrets set"));

    let msg = config_msg(run_secrets(cli_in(dir).unwrap(), opt("get"), None, None, false).await);
    assert!(msg.contains("secrets get"));

    let msg = config_msg(run_secrets(cli_in(dir).unwrap(), opt("delete"), None, None, false).await);
    assert!(msg.contains("secrets remove"));

    let msg =
        config_msg(run_secrets(cli_in(dir).unwrap(), opt("bogus-action"), None, None, false).await);
    assert!(msg.contains("Unknown secrets action: bogus-action"));
}

#[tokio::test]
async fn auth_pool_add_list_reset_remove() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path();

    // Empty list.
    assert!(run_auth(
        cli_in(dir).unwrap(),
        opt("list"),
        opt("openrouter"),
        None,
        None,
        None,
        None,
        false
    )
    .await
    .is_ok());
    assert_eq!(pool_entry_count(dir), 0);

    // Empty credential is rejected.
    let msg = config_msg(
        run_auth(
            cli_in(dir).unwrap(),
            opt("add"),
            opt("openrouter"),
            None,
            opt("api_key"),
            None,
            opt("   "),
            false,
        )
        .await,
    );
    assert!(msg.contains("empty credential"));
    assert_eq!(pool_entry_count(dir), 0);

    // Add two credentials.
    assert!(run_auth(
        cli_in(dir).unwrap(),
        opt("add"),
        opt("openrouter"),
        None,
        opt("api_key"),
        opt("first"),
        opt("  sk-pool-one  "),
        false
    )
    .await
    .is_ok());
    assert_eq!(pool_entry_count(dir), 1);
    {
        let cli = cli_in(dir).unwrap();
        let pool = load_auth_pool_store(&auth_pool_path_for_cli(&cli)).expect("load pool");
        let entry = &pool.providers.values().next().expect("provider")[0];
        assert_eq!(entry.access_token, concat!("sk-", "pool-one"));
        assert_eq!(entry.label, "first");
        assert_eq!(entry.source, "manual");
    }

    assert!(run_auth(
        cli_in(dir).unwrap(),
        opt("add"),
        opt("openrouter"),
        None,
        opt("api_key"),
        None,
        opt(concat!("sk-", "pool-two")),
        false
    )
    .await
    .is_ok());
    assert_eq!(pool_entry_count(dir), 2);

    // Mark first entry exhausted so list/reset have work to do.
    {
        let cli = cli_in(dir).unwrap();
        let pool_path = auth_pool_path_for_cli(&cli);
        let mut pool = load_auth_pool_store(&pool_path).expect("load pool");
        if let Some(entries) = pool.providers.values_mut().next() {
            entries[0].last_status = Some("exhausted".to_string());
        }
        assert!(save_auth_pool_store(&pool_path, &pool).is_ok());
    }

    assert!(run_auth(
        cli_in(dir).unwrap(),
        opt("list"),
        opt("openrouter"),
        None,
        None,
        None,
        None,
        false
    )
    .await
    .is_ok());

    // List for a provider with no entries.
    assert!(run_auth(
        cli_in(dir).unwrap(),
        opt("list"),
        opt("coverage-unknown-provider"),
        None,
        None,
        None,
        None,
        false
    )
    .await
    .is_ok());

    assert!(run_auth(
        cli_in(dir).unwrap(),
        opt("reset"),
        opt("openrouter"),
        None,
        None,
        None,
        None,
        false
    )
    .await
    .is_ok());
    {
        let cli = cli_in(dir).unwrap();
        let pool = load_auth_pool_store(&auth_pool_path_for_cli(&cli)).expect("load pool");
        for entries in pool.providers.values() {
            for e in entries {
                assert!(e.last_status.is_none());
                assert!(e.last_status_at.is_none());
            }
        }
    }

    // Reset for a provider without entries.
    assert!(run_auth(
        cli_in(dir).unwrap(),
        opt("reset"),
        opt("coverage-unknown-provider"),
        None,
        None,
        None,
        None,
        false
    )
    .await
    .is_ok());

    // Remove error paths.
    let msg = config_msg(
        run_auth(
            cli_in(dir).unwrap(),
            opt("remove"),
            opt("openrouter"),
            None,
            None,
            None,
            None,
            false,
        )
        .await,
    );
    assert!(msg.contains("auth remove usage"));

    let msg = config_msg(
        run_auth(
            cli_in(dir).unwrap(),
            opt("remove"),
            opt("coverage-unknown-provider"),
            opt("1"),
            None,
            None,
            None,
            false,
        )
        .await,
    );
    assert!(msg.contains("No pooled credentials"));

    let msg = config_msg(
        run_auth(
            cli_in(dir).unwrap(),
            opt("remove"),
            opt("openrouter"),
            opt("zzz-no-such-target"),
            None,
            None,
            None,
            false,
        )
        .await,
    );
    assert!(msg.contains("Could not resolve auth remove target"));
    assert_eq!(pool_entry_count(dir), 2);

    // Remove one, then the last.
    assert!(run_auth(
        cli_in(dir).unwrap(),
        opt("remove"),
        opt("openrouter"),
        opt("1"),
        None,
        None,
        None,
        false
    )
    .await
    .is_ok());
    assert_eq!(pool_entry_count(dir), 1);

    assert!(run_auth(
        cli_in(dir).unwrap(),
        opt("remove"),
        opt("openrouter"),
        opt("1"),
        None,
        None,
        None,
        false
    )
    .await
    .is_ok());
    assert_eq!(pool_entry_count(dir), 0);
}

#[tokio::test]
async fn auth_status_and_platform_paths() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path();

    // Generic provider status.
    assert!(run_auth(
        cli_in(dir).unwrap(),
        opt("status"),
        opt("openrouter"),
        None,
        None,
        None,
        None,
        false
    )
    .await
    .is_ok());

    // Telegram status (read-only).
    assert!(run_auth(
        cli_in(dir).unwrap(),
        None,
        opt("telegram"),
        None,
        None,
        None,
        None,
        false
    )
    .await
    .is_ok());

    // Gateway platform status (read-only).
    assert!(run_auth(
        cli_in(dir).unwrap(),
        opt("status"),
        opt("discord"),
        None,
        None,
        None,
        None,
        false
    )
    .await
    .is_ok());

    // Telegram logout writes the config file under the temp root.
    let cfg_path = hermes_state_root(&cli_in(dir).unwrap()).join("config.yaml");
    assert!(run_auth(
        cli_in(dir).unwrap(),
        opt("logout"),
        opt("telegram"),
        None,
        None,
        None,
        None,
        false
    )
    .await
    .is_ok());
    assert!(cfg_path.exists());
}

#[cfg(unix)]
fn fixture_codex_state() -> hermes_cli::auth::CodexAuthState {
    hermes_cli::auth::CodexAuthState {
        tokens: hermes_cli::auth::CodexTokens {
            access_token: "fixture-codex-tok".to_string(),
            refresh_token: Some("fixture-codex-ref".to_string()),
            expires_in: Some(3600),
        },
        base_url: "https://api.openai.com/v1".to_string(),
        last_refresh: hermes_core::time::now_rfc3339(),
        auth_mode: Some("chatgpt".to_string()),
        source: Some("device_code".to_string()),
    }
}

async fn fixture_qqbot_qr(
    _: String,
    _: String,
    _: String,
) -> Result<(String, String, String), AgentError> {
    Ok((
        "qq-app-1".to_string(),
        "qq-secret-1".to_string(),
        "openid-123".to_string(),
    ))
}

#[tokio::test]
async fn billing_help_cron_error_and_injected_oauth_hooks() {
    run_billing(vec!["help".to_string()]).await.unwrap();
    let cerr = cron_cli_error(CronError::JobNotFound("missing-job".to_string()));
    assert!(matches!(cerr, AgentError::Config(ref m) if m.contains("missing-job")));

    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    // Copilot login hook
    run_auth_with_hooks(
        cli_in(dir).unwrap(),
        AuthRunContext {
            action: opt("login"),
            provider: opt("copilot"),
            target: None,
            auth_type: None,
            label: None,
            api_key: None,
            qr: false,
            gemini_login: std::future::pending(),
            copilot_login: async { Ok("gho_fixture_copilot".to_string()) },
            codex_device_login: std::future::pending(),
            openai_device_login: std::future::pending(),
            qqbot_qr_login: fixture_qqbot_qr,
        },
    )
    .await
    .unwrap();

    // QQBot QR login hook with non-empty user_openid
    run_auth_with_hooks(
        cli_in(dir).unwrap(),
        AuthRunContext {
            action: opt("login"),
            provider: opt("qqbot"),
            target: None,
            auth_type: None,
            label: None,
            api_key: None,
            qr: true,
            gemini_login: std::future::pending(),
            copilot_login: std::future::pending(),
            codex_device_login: std::future::pending(),
            openai_device_login: std::future::pending(),
            qqbot_qr_login: fixture_qqbot_qr,
        },
    )
    .await
    .unwrap();
    let cfg_path = hermes_state_root(&cli_in(dir).unwrap()).join("config.yaml");
    let cfg_text = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(cfg_text.contains("openid-123"));
}

#[cfg(unix)]
#[tokio::test]
async fn openai_and_codex_device_code_add_hooks() {
    if !crate::isolated_test_profile::enter(
        "coverage_gen_main_auth_commands_portal_secrets::openai_and_codex_device_code_add_hooks",
    ) {
        return;
    }
    let home = PathBuf::from(std::env::var_os("HERMES_HOME").unwrap());
    for provider in ["openai-codex", "openai"] {
        run_auth_with_hooks(
            cli_in(&home).unwrap(),
            AuthRunContext {
                action: opt("add"),
                provider: opt(provider),
                target: None,
                auth_type: opt("oauth"),
                label: opt("fixture"),
                api_key: None,
                qr: false,
                gemini_login: std::future::pending(),
                copilot_login: std::future::pending(),
                codex_device_login: async { Ok(fixture_codex_state()) },
                openai_device_login: async { Ok(fixture_codex_state()) },
                qqbot_qr_login: fixture_qqbot_qr,
            },
        )
        .await
        .unwrap();
    }
}

include!("portal_secrets_part2_coverage_gen.rs");
include!("portal_secrets_part3_coverage_gen.rs");
