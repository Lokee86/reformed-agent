use std::fs;

use hermes_core::AgentError;
use serde_json::json;

use crate::mcp_config::parse_mcp_config_json;

use super::super::mcp_auth::{
    create_dir_link, resolve_bound_mcp_auth_token, store_mcp_auth_token, with_mcp_config_lock_in,
    McpAuthLookup, MCP_AUTH_FILENAME, MCP_CONFIG_GEN_FILENAME,
};
use super::super::{
    commit_mcp_login_token, handle_mcp_add, handle_mcp_login, handle_mcp_reliquary_action,
    handle_mcp_remove, handle_mcp_sentrux_action, handle_mcp_unreal_action,
    has_ambiguous_login_env_key, mcp_login_env_key, prepare_mcp_login, resolve_login_env_token,
    McpCoreArgs, UNREAL_MCP_SERVER_NAME, UNREAL_MCP_URL,
};
use super::{add_url_args, dynamic_token, read_json};

const AMBIGUOUS_ENV_CHILD: &str = "HERMES_CLI_MCP_AMBIGUOUS_LOGIN_CHILD";

fn add_stdio_args(name: &str, command: &str) -> McpCoreArgs {
    McpCoreArgs {
        selected: None,
        name: Some(name.into()),
        server: None,
        url: None,
        command: Some(command.into()),
        parallel_tools: false,
    }
}

#[test]
fn mcp_login_env_key_collision_fails_closed_and_allows_explicit_prompt() {
    assert_eq!(mcp_login_env_key("foo-bar"), "MCP_FOO_BAR_TOKEN");
    assert_eq!(mcp_login_env_key("foo_bar"), "MCP_FOO_BAR_TOKEN");
    let cfg = parse_mcp_config_json(
        &json!({
            "foo-bar": { "url": "https://a.example/mcp" },
            "foo_bar": { "url": "https://b.example/mcp" },
            "api": { "url": "https://c.example/mcp" },
            "API": { "url": "https://d.example/mcp" },
            "solo": { "url": "https://e.example/mcp" }
        })
        .to_string(),
    )
    .expect("parse colliding config");
    for colliding in ["foo-bar", "foo_bar", "api", "API"] {
        assert!(has_ambiguous_login_env_key(&cfg, colliding), "{colliding}");
    }
    assert!(!has_ambiguous_login_env_key(&cfg, "solo"), "unique server");

    let err = resolve_login_env_token("foo-bar", true, |_| Some("  secret-a  ".into()))
        .expect_err("ambiguous non-empty env var must fail closed");
    assert!(matches!(err, AgentError::Config(_)), "{err}");
    assert!(err.to_string().contains("ambiguous"), "{err}");
    assert!(!err.to_string().contains("secret-a"), "{err}");
    assert_eq!(
        resolve_login_env_token("foo-bar", true, |_| Some("   ".into())).expect("blank"),
        None
    );
    assert_eq!(
        resolve_login_env_token("foo-bar", true, |_| None).expect("unset"),
        None
    );
    assert_eq!(
        resolve_login_env_token("solo", false, |_| Some("  tok-solo  ".into())).expect("unique"),
        Some("tok-solo".into())
    );
    assert_eq!(
        resolve_login_env_token("solo", false, |_| Some(" ".into())).expect("blank"),
        None
    );
    let cred = format!("{}:{}", "demo-user", "demo-secret");
    let url_name = format!("https://{cred}@host.invalid/mcp?token=qtok99");
    let redacted =
        resolve_login_env_token(&url_name, true, |_| Some("tok".into())).expect_err("url");
    assert!(
        !redacted.to_string().contains("demo-secret") && !redacted.to_string().contains("qtok99")
    );
}

#[tokio::test]
async fn handle_mcp_login_rejects_ambiguous_env_var_end_to_end() {
    if std::env::var_os(AMBIGUOUS_ENV_CHILD).is_some() {
        let dir = tempfile::tempdir().expect("tempdir");
        let servers_path = dir.path().join("mcp_servers.json");
        fs::write(
            &servers_path,
            json!({
                "foo-bar": { "url": "https://a.example/mcp" },
                "foo_bar": { "url": "https://b.example/mcp" }
            })
            .to_string(),
        )
        .expect("write servers");
        let err = handle_mcp_login(dir.path(), Some("foo-bar".into()))
            .await
            .expect_err("handle_mcp_login must fail closed on ambiguous env var");
        assert!(err.to_string().contains("ambiguous"), "{err}");
        assert!(!dir.path().join(MCP_AUTH_FILENAME).exists());
        return;
    }

    let module = module_path!().split_once("::").expect("mod").1;
    let filter = format!("{module}::handle_mcp_login_rejects_ambiguous_env_var_end_to_end");
    let out = tokio::process::Command::new(std::env::current_exe().expect("exe"))
        .args(["--exact", &filter, "--test-threads=1", "--nocapture"])
        .env(AMBIGUOUS_ENV_CHILD, "1")
        .env("MCP_FOO_BAR_TOKEN", dynamic_token("colliding"))
        .output()
        .await
        .expect("run child");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stdout}{stderr}");
}

#[tokio::test]
async fn mcp_login_prepare_rejects_missing_config_without_creating_lock() {
    let dir = tempfile::tempdir().expect("tempdir");
    let missing = prepare_mcp_login(dir.path(), "reports")
        .await
        .err()
        .expect("missing");
    assert!(missing.to_string().contains("No MCP config found"));
    assert!(!dir.path().join(".mcp_servers.lock").exists());
}

#[tokio::test]
async fn mcp_login_commit_rejects_remove_and_readd_with_identical_url() {
    let dir = tempfile::tempdir().expect("tempdir");
    let p = dir.path();
    let auth_path = p.join(MCP_AUTH_FILENAME);
    let url = "https://reports-a.example/mcp";
    let (tok_stale, tok_fresh) = (dynamic_token("stale-after-remove"), dynamic_token("fresh"));

    handle_mcp_add(p, add_url_args("reports", url))
        .await
        .expect("add");
    let prep = prepare_mcp_login(p, "reports").await.expect("prepare");
    assert!(!prep.ambiguous_env_key && prep.generation == 1);

    handle_mcp_remove(p, Some("reports".into()))
        .await
        .expect("remove");
    handle_mcp_add(p, add_url_args("reports", url))
        .await
        .expect("re-add");

    let stale = commit_mcp_login_token(p, "reports", tok_stale, prep.server_url, prep.generation)
        .await
        .expect_err("re-added server must invalidate in-flight login");
    assert!(
        stale.to_string().contains("changed during login"),
        "{stale}"
    );
    assert!(!auth_path.exists(), "stale login must not create auth file");

    let fresh = prepare_mcp_login(p, "reports").await.expect("fresh");
    assert_eq!(fresh.generation, 3);
    commit_mcp_login_token(
        p,
        "reports",
        tok_fresh.clone(),
        fresh.server_url,
        fresh.generation,
    )
    .await
    .expect("fresh login commits");
    let bound = resolve_bound_mcp_auth_token(&auth_path, "reports", url).expect("resolve");
    assert_eq!(
        bound,
        McpAuthLookup::Bound {
            token: tok_fresh,
            server_url: url.into()
        }
    );
}

#[tokio::test]
async fn mcp_login_commit_rejects_remove_with_existing_auth_and_readd_same_url() {
    let dir = tempfile::tempdir().expect("tempdir");
    let auth_path = dir.path().join(MCP_AUTH_FILENAME);
    let url = "https://reports-existing.example/mcp";

    handle_mcp_add(dir.path(), add_url_args("reports", url))
        .await
        .expect("add");
    store_mcp_auth_token(&auth_path, "reports", &dynamic_token("old"), Some(url))
        .expect("seed old token");
    let in_flight = prepare_mcp_login(dir.path(), "reports")
        .await
        .expect("prepare");

    handle_mcp_remove(dir.path(), Some("reports".into()))
        .await
        .expect("remove with auth");
    handle_mcp_add(dir.path(), add_url_args("reports", url))
        .await
        .expect("re-add same url");

    assert!(commit_mcp_login_token(
        dir.path(),
        "reports",
        dynamic_token("late"),
        in_flight.server_url,
        in_flight.generation,
    )
    .await
    .is_err());
    assert_eq!(
        resolve_bound_mcp_auth_token(&auth_path, "reports", url).expect("remains retired"),
        McpAuthLookup::Missing
    );
}

#[tokio::test]
async fn mcp_add_succeeds_with_non_dir_stage_path_and_symlinked_profile_root() {
    let dir = tempfile::tempdir().expect("tempdir");
    let p = dir.path();
    let stage_blocker = p.join("mcp-tokens");
    fs::write(&stage_blocker, b"not-a-dir").expect("plant non-dir stage path");

    handle_mcp_add(p, add_stdio_args("local-stdio", "echo"))
        .await
        .expect("stdio add must not depend on auth staging directory");
    assert_eq!(
        read_json(&p.join("mcp_servers.json"))["local-stdio"]["command"],
        "echo"
    );
    assert_eq!(fs::read(&stage_blocker).expect("untouched"), b"not-a-dir");
    let auth_a = p.join(MCP_AUTH_FILENAME);
    assert!(store_mcp_auth_token(&auth_a, "local-stdio", &dynamic_token("blocked"), None).is_err());

    let real_home = p.join("real-home");
    fs::create_dir(&real_home).expect("mkdir real home");
    let linked_home = p.join("linked-home");
    create_dir_link(&real_home, &linked_home);

    handle_mcp_add(&linked_home, add_stdio_args("sym-stdio", "echo"))
        .await
        .expect("config-only add must work with symlinked profile root");
    assert_eq!(
        read_json(&real_home.join("mcp_servers.json"))["sym-stdio"]["command"],
        "echo"
    );
    assert!(real_home.join(".mcp_servers.lock").is_file());
    let auth_b = linked_home.join(MCP_AUTH_FILENAME);
    assert!(
        store_mcp_auth_token(&auth_b, "sym-stdio", &dynamic_token("link-refused"), None).is_err()
    );
}

#[tokio::test]
async fn mcp_remove_stdio_server_without_auth_skips_stage_dir_and_bumps_generation() {
    let dir = tempfile::tempdir().expect("tempdir");
    handle_mcp_add(dir.path(), add_stdio_args("stdio-only", "echo"))
        .await
        .expect("add stdio");
    let gen_after_add = with_mcp_config_lock_in(dir.path(), |lock| lock.read_generation())
        .expect("read gen after add");
    assert_eq!(gen_after_add, 1);

    handle_mcp_remove(dir.path(), Some("stdio-only".into()))
        .await
        .expect("remove stdio");
    assert!(
        !dir.path().join("mcp-tokens").exists(),
        "removing config-only server must not create auth staging dir"
    );
    let gen_after_remove = with_mcp_config_lock_in(dir.path(), |lock| lock.read_generation())
        .expect("read gen after remove");
    assert_eq!(gen_after_remove, 2);
}

#[tokio::test]
async fn mcp_unreal_preset_remove_retires_auth_and_invalidates_pending_login() {
    let dir = tempfile::tempdir().expect("tempdir");
    let auth_path = dir.path().join(MCP_AUTH_FILENAME);
    let name = UNREAL_MCP_SERVER_NAME;

    handle_mcp_unreal_action("unreal-engine", dir.path()).expect("install");
    let p1 = prepare_mcp_login(dir.path(), name).await.expect("prep1");
    assert_eq!(p1.generation, 1);

    handle_mcp_unreal_action("unreal-engine-remove", dir.path()).expect("rm no-auth");
    assert!(!dir.path().join("mcp-tokens").exists());
    handle_mcp_unreal_action("unreal-engine", dir.path()).expect("reinstall1");
    let stale1 = commit_mcp_login_token(
        dir.path(),
        name,
        dynamic_token("stale-no-auth"),
        p1.server_url,
        p1.generation,
    );
    assert!(stale1.await.is_err());

    store_mcp_auth_token(
        &auth_path,
        name,
        &dynamic_token("saved"),
        Some(UNREAL_MCP_URL),
    )
    .expect("seed token");
    let p2 = prepare_mcp_login(dir.path(), name).await.expect("prep2");
    assert_eq!(p2.generation, 3);

    handle_mcp_unreal_action("unreal-engine-remove", dir.path()).expect("rm with-auth");
    let lookup = resolve_bound_mcp_auth_token(&auth_path, name, UNREAL_MCP_URL).expect("retired");
    assert_eq!(lookup, McpAuthLookup::Missing);

    handle_mcp_unreal_action("unreal-engine", dir.path()).expect("reinstall2");
    let stale2 = commit_mcp_login_token(
        dir.path(),
        name,
        dynamic_token("stale-auth"),
        p2.server_url,
        p2.generation,
    );
    assert!(stale2.await.is_err());
    let gen = with_mcp_config_lock_in(dir.path(), |lock| lock.read_generation()).expect("gen");
    assert_eq!(gen, 5);
}

#[test]
fn mcp_stdio_presets_bump_generation_on_upsert_and_remove() {
    let dir = tempfile::tempdir().expect("tempdir");
    handle_mcp_sentrux_action("sentrux", dir.path()).expect("sentrux upsert");
    assert_eq!(
        with_mcp_config_lock_in(dir.path(), |lock| lock.read_generation()).expect("g1"),
        1
    );
    handle_mcp_sentrux_action("sentrux-remove", dir.path()).expect("sentrux remove");
    handle_mcp_reliquary_action("reliquary", dir.path()).expect("reliquary upsert");
    handle_mcp_reliquary_action("reliquary-remove", dir.path()).expect("reliquary remove");
    assert_eq!(
        with_mcp_config_lock_in(dir.path(), |lock| lock.read_generation()).expect("g4"),
        4
    );

    let broken_auth = dir.path().join(MCP_AUTH_FILENAME);
    fs::create_dir(&broken_auth).expect("dir as auth");
    assert!(handle_mcp_unreal_action("unreal-engine-remove", dir.path()).is_err());
    assert!(handle_mcp_sentrux_action("sentrux-remove", dir.path()).is_err());
}

#[tokio::test]
async fn mcp_add_preserves_json_and_yaml_when_generation_bump_fails() {
    let dir = tempfile::tempdir().expect("tempdir");
    let url_a = "https://reports-a.example/mcp";
    let url_b = "https://reports-b.example/mcp";
    handle_mcp_add(dir.path(), add_url_args("reports", url_a))
        .await
        .expect("initial add");
    fs::write(dir.path().join(MCP_CONFIG_GEN_FILENAME), "corrupt").expect("corrupt gen");

    let err = handle_mcp_add(dir.path(), add_url_args("reports", url_b))
        .await
        .expect_err("corrupt gen must fail before json write");
    assert!(matches!(err, AgentError::Io(_)), "{err}");
    assert_eq!(
        read_json(&dir.path().join("mcp_servers.json"))["reports"]["url"],
        url_a
    );
    let yaml = hermes_config::load_user_config_file(&dir.path().join("config.yaml"))
        .expect("yaml")
        .mcp_servers;
    assert_eq!(yaml.len(), 1);
    assert_eq!(yaml[0].url.as_deref(), Some(url_a));
}
