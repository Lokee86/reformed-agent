struct PreparedMcpLogin {
    server_url: Option<String>,
    ambiguous_env_key: bool,
    generation: u64,
}

fn mcp_login_env_key(srv: &str) -> String {
    format!("MCP_{}_TOKEN", srv.to_uppercase().replace('-', "_"))
}

fn has_ambiguous_login_env_key(config: &crate::mcp_config::McpConfig, srv: &str) -> bool {
    let target_key = mcp_login_env_key(srv);
    config
        .servers
        .iter()
        .any(|entry| entry.name != srv && mcp_login_env_key(&entry.name) == target_key)
}

fn resolve_login_env_token(
    srv: &str,
    ambiguous_env_key: bool,
    lookup_env: impl FnOnce(&str) -> Option<String>,
) -> Result<Option<String>, hermes_core::AgentError> {
    let env_key = mcp_login_env_key(srv);
    let token = lookup_env(&env_key)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    if ambiguous_env_key && token.is_some() {
        return Err(hermes_core::AgentError::Config(format!(
            "environment variable '{}' is ambiguous across multiple configured MCP servers; \
             unset it to enter the token interactively for '{}'",
            crate::mcp_config::redact_display(&env_key),
            crate::mcp_config::redact_display(srv)
        )));
    }
    Ok(token)
}

fn read_mcp_login_token(
    srv: &str,
    ambiguous_env_key: bool,
) -> Result<String, hermes_core::AgentError> {
    if let Some(value) = resolve_login_env_token(srv, ambiguous_env_key, |key| {
        std::env::var(key).ok()
    })? {
        return Ok(value);
    }
    use std::io::{self, Write};
    print!("Token for '{}': ", crate::mcp_config::redact_display(srv));
    let _ = io::stdout().flush();
    let mut buf = String::new();
    io::stdin()
        .read_line(&mut buf)
        .map_err(|e| hermes_core::AgentError::Io(e.to_string()))?;
    Ok(buf.trim().to_string())
}

fn ensure_mcp_config_exists(mcp_config_path: &Path) -> Result<(), hermes_core::AgentError> {
    if !mcp_config_path.exists() {
        return Err(hermes_core::AgentError::Config(format!(
            "No MCP config found at {}",
            mcp_config_path.display()
        )));
    }
    Ok(())
}

fn resolve_login_server_info(
    mcp_config_path: &Path,
    srv: &str,
) -> Result<(Option<String>, bool), hermes_core::AgentError> {
    ensure_mcp_config_exists(mcp_config_path)?;
    let config = load_mcp_config(mcp_config_path)?;
    let Some(entry) = config.get(srv) else {
        return Err(hermes_core::AgentError::Config(format!(
            "MCP server '{}' is not configured",
            crate::mcp_config::redact_display(srv)
        )));
    };
    if let Some(ref url) = entry.url {
        mcp_auth::canonicalize_mcp_server_url(url)?;
    }
    let ambiguous_env_key = has_ambiguous_login_env_key(&config, srv);
    Ok((entry.url.clone(), ambiguous_env_key))
}

fn resolve_login_server_url(
    mcp_config_path: &Path,
    srv: &str,
) -> Result<Option<String>, hermes_core::AgentError> {
    resolve_login_server_info(mcp_config_path, srv).map(|(url, _)| url)
}

fn resolve_login_canonical_url(
    mcp_config_path: &Path,
    srv: &str,
) -> Result<Option<mcp_auth::CanonicalMcpServerUrl>, hermes_core::AgentError> {
    let raw = resolve_login_server_url(mcp_config_path, srv)?;
    raw.as_deref()
        .map(mcp_auth::canonicalize_mcp_server_url)
        .transpose()
}

fn verify_login_target_unchanged(
    mcp_config_path: &Path,
    server_name: &str,
    expected_canonical: Option<&mcp_auth::CanonicalMcpServerUrl>,
    current_generation: u64,
    expected_generation: u64,
) -> Result<(), hermes_core::AgentError> {
    let current = resolve_login_canonical_url(mcp_config_path, server_name)?;
    if current.as_ref() != expected_canonical || current_generation != expected_generation {
        return Err(hermes_core::AgentError::Config(format!(
            "MCP server '{}' configuration changed during login; re-run `hermes mcp login`",
            crate::mcp_config::redact_display(server_name)
        )));
    }
    Ok(())
}

async fn prepare_mcp_login(
    config_dir: &Path,
    srv: &str,
) -> Result<PreparedMcpLogin, hermes_core::AgentError> {
    let dir = config_dir.to_path_buf();
    let server_name = srv.to_string();
    tokio::task::spawn_blocking(move || {
        let mcp_config_path = dir.join("mcp_servers.json");
        ensure_mcp_config_exists(&mcp_config_path)?;
        mcp_auth::with_mcp_config_lock_in(&dir, |config_lock| {
            let (server_url, ambiguous_env_key) =
                resolve_login_server_info(&mcp_config_path, &server_name)?;
            let generation = config_lock.read_generation()?;
            Ok(PreparedMcpLogin {
                server_url,
                ambiguous_env_key,
                generation,
            })
        })
    })
    .await
    .expect("MCP auth login prepare task did not panic")
}

async fn commit_mcp_login_token(
    config_dir: &Path,
    srv: &str,
    token: String,
    expected_url: Option<String>,
    expected_generation: u64,
) -> Result<(), hermes_core::AgentError> {
    let dir = config_dir.to_path_buf();
    let mcp_config_path = dir.join("mcp_servers.json");
    let mcp_auth_path = dir.join(mcp_auth::MCP_AUTH_FILENAME);
    let expected_canonical = expected_url
        .as_deref()
        .map(mcp_auth::canonicalize_mcp_server_url)
        .transpose()?;
    let server_name = srv.to_string();
    let server_name_check = server_name.clone();
    tokio::task::spawn_blocking(move || {
        mcp_auth::with_mcp_config_lock_in(&dir, |config_lock| {
            let current_generation = config_lock.read_generation()?;
            mcp_auth::store_mcp_auth_token_verified_in(
                &dir,
                &mcp_auth_path,
                &server_name,
                &token,
                expected_url.as_deref(),
                || {
                    verify_login_target_unchanged(
                        &mcp_config_path,
                        &server_name_check,
                        expected_canonical.as_ref(),
                        current_generation,
                        expected_generation,
                    )
                },
            )?;
            Ok(())
        })
    })
    .await
    .expect("MCP auth login commit task did not panic")
}

async fn handle_mcp_login(
    config_dir: &Path,
    selected: Option<String>,
) -> Result<(), hermes_core::AgentError> {
    let mcp_auth_path = config_dir.join(mcp_auth::MCP_AUTH_FILENAME);
    let srv = selected.ok_or_else(|| {
        hermes_core::AgentError::Config(
            "Missing server name. Usage: hermes mcp login <name>".into(),
        )
    })?;
    let prepared = prepare_mcp_login(config_dir, &srv).await?;
    let token = read_mcp_login_token(&srv, prepared.ambiguous_env_key)?;
    commit_mcp_login_token(
        config_dir,
        &srv,
        token,
        prepared.server_url,
        prepared.generation,
    )
    .await?;
    println!(
        "Stored MCP auth token for '{}' in {}",
        crate::mcp_config::redact_display(&srv),
        mcp_auth_path.display()
    );
    Ok(())
}
