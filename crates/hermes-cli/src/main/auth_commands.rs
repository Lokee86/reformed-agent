fn credential_source(
    env_present: bool,
    store_present: bool,
    auth_state_present: bool,
) -> (bool, &'static str) {
    if env_present {
        (true, "env")
    } else if store_present {
        (true, "token_store")
    } else if auth_state_present {
        (true, "auth_json")
    } else {
        (false, "none")
    }
}

async fn print_auth_status_matrix(
    cli: &Cli,
    token_store: &FileTokenStore,
) -> Result<(), AgentError> {
    let cfg_path = hermes_state_root(cli).join("config.yaml");
    let disk = load_user_config_file(&cfg_path).map_err(|e| AgentError::Config(e.to_string()))?;

    println!("Auth status matrix:");
    println!("-------------------");

    let mut llm_providers = hermes_cli::providers::known_providers();
    llm_providers.sort_unstable();
    llm_providers.dedup();
    for provider in llm_providers {
        let env_present = provider_api_key_from_env(provider).is_some()
            || (provider == "copilot"
                && std::env::var("GITHUB_COPILOT_TOKEN")
                    .ok()
                    .map(|v| !v.trim().is_empty())
                    .unwrap_or(false));
        let store_present = token_store.get(provider).await.is_some();
        let auth_state_present = if provider_supports_oauth(provider) {
            read_provider_auth_state(provider)?.is_some()
        } else {
            false
        };
        let (present, source) = credential_source(env_present, store_present, auth_state_present);
        println!(
            "  - {:<16} present={} source={} oauth_state_present={}",
            provider, present, source, auth_state_present
        );
    }

    for provider in [
        "telegram",
        "weixin",
        "discord",
        "slack",
        "qqbot",
        "wecom_callback",
    ] {
        let (enabled, cfg_token) = disk
            .platforms
            .get(provider)
            .map(|p| (p.enabled, platform_token_or_extra(p).is_some()))
            .unwrap_or((false, false));
        let env_present = match provider {
            "telegram" => std::env::var("TELEGRAM_BOT_TOKEN")
                .ok()
                .map(|v| !v.trim().is_empty())
                .unwrap_or(false),
            "weixin" => std::env::var("WEIXIN_TOKEN")
                .ok()
                .map(|v| !v.trim().is_empty())
                .unwrap_or(false),
            "qqbot" => {
                std::env::var("QQ_APP_ID")
                    .ok()
                    .map(|v| !v.trim().is_empty())
                    .unwrap_or(false)
                    && std::env::var("QQ_CLIENT_SECRET")
                        .ok()
                        .map(|v| !v.trim().is_empty())
                        .unwrap_or(false)
            }
            _ => false,
        };
        let (present, source) = if env_present {
            (true, "env")
        } else if cfg_token {
            (true, "config")
        } else {
            (false, "none")
        };
        println!(
            "  - {:<16} present={} source={} enabled={}",
            provider, present, source, enabled
        );
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AuthVerifyOutcome {
    Valid,
    ValidRefreshed,
    Unverified,
    Missing,
    Expired,
    RefreshFailed,
}

impl AuthVerifyOutcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Valid => "valid",
            Self::ValidRefreshed => "valid_refreshed",
            Self::Unverified => "unverified",
            Self::Missing => "missing",
            Self::Expired => "expired",
            Self::RefreshFailed => "refresh_failed",
        }
    }

    fn is_success(self) -> bool {
        matches!(self, Self::Valid | Self::ValidRefreshed | Self::Unverified)
    }
}

#[derive(Debug, Clone)]
struct AuthVerifyResult {
    provider: String,
    outcome: AuthVerifyOutcome,
    source: String,
    credential_present: bool,
    oauth_state_present: bool,
    expires_at: Option<String>,
    detail: Option<String>,
}

fn auth_verify_source(env_present: bool, store_present: bool, auth_state_present: bool) -> String {
    credential_source(env_present, store_present, auth_state_present)
        .1
        .to_string()
}

fn nous_verify_outcome(source: &str) -> AuthVerifyOutcome {
    if source == "portal" {
        AuthVerifyOutcome::ValidRefreshed
    } else {
        AuthVerifyOutcome::Valid
    }
}

fn qwen_verify_outcome(expires_at_ms: Option<i64>) -> AuthVerifyOutcome {
    if expires_at_ms.is_some() {
        AuthVerifyOutcome::ValidRefreshed
    } else {
        AuthVerifyOutcome::Valid
    }
}

fn oauth_refresh_config_for_provider(provider: &str) -> Option<(String, String)> {
    let env_non_empty = |name: &str| {
        std::env::var(name)
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let (token_url, client_id) = match provider {
        "openai" => (
            env_non_empty("HERMES_OPENAI_OAUTH_TOKEN_URL")
                .or_else(|| env_non_empty("HERMES_OPENAI_CODEX_OAUTH_TOKEN_URL"))
                .unwrap_or_else(|| CODEX_OAUTH_TOKEN_URL.to_string()),
            env_non_empty("HERMES_OPENAI_OAUTH_CLIENT_ID")
                .or_else(|| env_non_empty("HERMES_OPENAI_CODEX_OAUTH_CLIENT_ID"))
                .unwrap_or_else(|| CODEX_OAUTH_CLIENT_ID.to_string()),
        ),
        "openai-codex" => (
            env_non_empty("HERMES_OPENAI_CODEX_OAUTH_TOKEN_URL")
                .unwrap_or_else(|| CODEX_OAUTH_TOKEN_URL.to_string()),
            env_non_empty("HERMES_OPENAI_CODEX_OAUTH_CLIENT_ID")
                .unwrap_or_else(|| CODEX_OAUTH_CLIENT_ID.to_string()),
        ),
        "anthropic" => (
            env_non_empty("HERMES_ANTHROPIC_OAUTH_TOKEN_URL")
                .unwrap_or_else(|| ANTHROPIC_OAUTH_TOKEN_URL.to_string()),
            env_non_empty("HERMES_ANTHROPIC_OAUTH_CLIENT_ID")
                .unwrap_or_else(|| ANTHROPIC_OAUTH_CLIENT_ID.to_string()),
        ),
        _ => return None,
    };
    Some((token_url, client_id))
}

/// Refreshes `current`, whose renewal is saved to the token store at `store_path`.
async fn refresh_oauth_store_credential(
    provider: &str,
    current: &OAuthCredential,
    store_path: &Path,
) -> Result<OAuthCredential, AgentError> {
    let refresh_token = current
        .refresh_token
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| {
            AgentError::AuthFailed(format!(
                "OAuth refresh token missing for provider '{}'",
                provider
            ))
        })?;
    let (token_url, client_id) = oauth_refresh_config_for_provider(provider).ok_or_else(|| {
        AgentError::AuthFailed(format!(
            "OAuth refresh not configured for provider '{}'",
            provider
        ))
    })?;
    // The provider spends the single-use refresh token on this request, so a
    // store that cannot take the replacement must stop it being sent.
    hermes_cli::auth::probe_auth_store_write(store_path)?;
    let endpoints = OAuth2Endpoints {
        authorize_url: "http://127.0.0.1/oauth/authorize-unused".to_string(),
        token_url,
        client_id,
        redirect_uri: "http://127.0.0.1/oauth/callback-unused".to_string(),
        scopes: Vec::new(),
        client_secret: None,
        client_auth_method: hermes_auth::OAuth2ClientAuthMethod::default(),
    };
    let mut refreshed = exchange_refresh_token(provider, &endpoints, refresh_token).await?;
    refreshed.provider = provider.to_string();
    Ok(refreshed)
}

async fn ensure_openai_oauth_credential(
    provider: &str,
    token_store: &FileTokenStore,
    manager: &AuthManager,
) -> Result<Option<OAuthCredential>, AgentError> {
    if let Some(existing) = token_store.get(provider).await {
        return Ok(Some(existing));
    }
    let imported = if provider == "openai" {
        discover_existing_openai_oauth()?
    } else {
        discover_existing_openai_codex_oauth()?
    };
    let Some(imported) = imported else {
        return Ok(None);
    };
    let expires_at = imported
        .state
        .tokens
        .expires_in
        .filter(|secs| *secs > 0)
        .map(hermes_core::time::now_plus_secs);
    let credential = OAuthCredential {
        provider: provider.to_string(),
        access_token: imported.state.tokens.access_token.clone(),
        refresh_token: imported.state.tokens.refresh_token.clone(),
        token_type: "bearer".to_string(),
        scope: None,
        expires_at,
    };
    manager.save_credential(credential.clone()).await?;
    Ok(Some(credential))
}

fn auth_verify_error_detail(error: &AgentError) -> &'static str {
    match error {
        AgentError::Config(_) => "Check the provider's OAuth configuration.",
        AgentError::Io(_) => "Could not access the provider's OAuth state or transport.",
        AgentError::Timeout(_) => "OAuth verification timed out.",
        AgentError::RateLimited { .. } => "OAuth verification was rate limited. Try again later.",
        _ => "Check the provider's OAuth sign-in and try again.",
    }
}

fn print_auth_verify_result(result: &AuthVerifyResult) {
    println!(
        "Auth verify: provider='{}', status={}, source={}, credential_present={}, oauth_state_present={}{}{}",
        result.provider,
        result.outcome.as_str(),
        result.source,
        result.credential_present,
        result.oauth_state_present,
        result
            .expires_at
            .as_deref()
            .map(|v| format!(", expires_at={v}"))
            .unwrap_or_default(),
        result
            .detail
            .as_deref()
            .map(|v| format!(", detail={v}"))
            .unwrap_or_default()
    );
}

fn nous_auth_error_requires_fresh_login(err: &AgentError) -> bool {
    let text = err.to_string().to_ascii_lowercase();
    text.contains("invalid_grant")
        || text.contains("refresh token reuse")
        || text.contains("refresh session has been revoked")
        || text.contains("session has been revoked")
        || text.contains("stored nous auth state is invalid")
        || text.contains("missing refresh token")
        || text.contains("no refresh token")
}

async fn save_nous_runtime_credential(
    manager: &AuthManager,
    resolved: &NousRuntimeCredentials,
) -> Result<(), AgentError> {
    manager
        .save_credential(OAuthCredential {
            provider: "nous".to_string(),
            access_token: resolved.api_key.clone(),
            refresh_token: resolved.refresh_token.clone(),
            token_type: resolved.token_type.clone(),
            scope: resolved.scope.clone(),
            expires_at: parse_rfc3339_utc(resolved.expires_at.as_deref()),
        })
        .await
}

fn live_probe_transport_error(is_timeout: bool) -> String {
    if is_timeout {
        "live_probe_failed: request timed out".to_string()
    } else {
        "live_probe_failed: request could not reach the provider".to_string()
    }
}

async fn verify_nous_runtime_credentials_live(
    resolved: &NousRuntimeCredentials,
) -> Result<(), String> {
    let base_url = resolved.base_url.trim().trim_end_matches('/');
    if base_url.is_empty() {
        return Err("live_probe_failed: missing inference base URL".to_string());
    }
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|_| "live_probe_failed: could not build the HTTP client".to_string())?;
    let model = std::env::var("HERMES_MODEL")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "nous:openai/gpt-5.5".to_string());
    let model = model
        .strip_prefix("nous:")
        .unwrap_or(model.as_str())
        .to_string();
    let payload = serde_json::json!({
        "model": model,
        "messages": [{"role": "user", "content": "ping"}],
        "max_tokens": 1,
        "temperature": 0
    });
    let response = client
        .post(format!("{base_url}/chat/completions"))
        .bearer_auth(resolved.api_key.trim())
        .header(reqwest::header::ACCEPT, "application/json")
        .json(&payload)
        .send()
        .await
        .map_err(|err| live_probe_transport_error(err.is_timeout()))?;
    let status = response.status();
    if status.is_success() {
        Ok(())
    } else {
        Err(format!("live_probe_failed: HTTP {status}"))
    }
}

async fn fresh_nous_login_and_save(
    manager: &AuthManager,
) -> Result<(NousRuntimeCredentials, std::path::PathBuf, NousAuthState), AgentError> {
    let _ = clear_provider_auth_state_async("nous").await?;
    let state = login_nous_device_code(NousDeviceCodeOptions::default()).await?;
    let auth_path = save_nous_auth_state_async(&state).await?;
    let resolved = resolve_nous_runtime_credentials(
        false,
        true,
        NOUS_ACCESS_TOKEN_REFRESH_SKEW_SECONDS,
        DEFAULT_NOUS_AGENT_KEY_MIN_TTL_SECONDS,
    )
    .await?;
    save_nous_runtime_credential(manager, &resolved).await?;
    Ok((resolved, auth_path, state))
}

async fn resolve_or_fresh_login_nous(
    manager: &AuthManager,
    use_existing: bool,
) -> Result<
    (
        NousRuntimeCredentials,
        std::path::PathBuf,
        bool,
        NousAuthState,
    ),
    AgentError,
> {
    if use_existing {
        if let Some(imported) = discover_existing_nous_oauth()? {
            println!(
                "Detected existing Nous OAuth session at {}.",
                imported.source_path.display()
            );
            let imported_state = imported.state.clone();
            let auth_path = save_nous_auth_state_async(&imported.state).await?;
            match resolve_nous_runtime_credentials(
                true,
                true,
                NOUS_ACCESS_TOKEN_REFRESH_SKEW_SECONDS,
                DEFAULT_NOUS_AGENT_KEY_MIN_TTL_SECONDS,
            )
            .await
            {
                Ok(resolved) => {
                    save_nous_runtime_credential(manager, &resolved).await?;
                    return Ok((resolved, auth_path, true, imported_state));
                }
                Err(err) if nous_auth_error_requires_fresh_login(&err) => {
                    eprintln!(
                        "Existing Nous OAuth session is stale/revoked; starting a fresh login flow."
                    );
                }
                Err(err) => return Err(err),
            }
        }
    }
    let (resolved, auth_path, state) = fresh_nous_login_and_save(manager).await?;
    Ok((resolved, auth_path, false, state))
}

async fn verify_imported_nous_state(
    state: &NousAuthState,
    manager: &AuthManager,
    result: &mut AuthVerifyResult,
    resolution: impl std::future::Future<Output = Result<NousRuntimeCredentials, AgentError>>,
) -> Result<bool, AgentError> {
    save_nous_auth_state_async(state).await?;
    if let Ok(creds) = resolution.await {
        result.source = "vault_invoke_jwt".to_string();
        result.expires_at =
            parse_rfc3339_utc(creds.expires_at.as_deref()).map(hermes_core::time::rfc3339);
        result.credential_present = true;
        match verify_nous_runtime_credentials_live(&creds).await {
            Ok(()) => {
                save_nous_runtime_credential(manager, &creds).await?;
                result.outcome = AuthVerifyOutcome::ValidRefreshed;
                return Ok(true);
            }
            Err(detail) => result.detail = Some(detail),
        }
    }
    let _ = clear_provider_auth_state_async("nous").await;
    Ok(false)
}

async fn verify_single_oauth_provider(
    provider: &str,
    token_store: &FileTokenStore,
    manager: &AuthManager,
    store_path: &Path,
) -> Result<AuthVerifyResult, AgentError> {
    let provider = normalize_auth_provider(provider);
    let env_present = provider_api_key_from_env(&provider).is_some();
    let auth_state_present = if provider == "nous" {
        read_nous_auth_state()?.is_some()
    } else {
        read_provider_auth_state(&provider)?.is_some()
    };
    let mut stored_credential = token_store.get(&provider).await;

    if matches!(provider.as_str(), "openai" | "openai-codex") && stored_credential.is_none() {
        stored_credential = ensure_openai_oauth_credential(&provider, token_store, manager).await?;
    }

    let stored_present = stored_credential
        .as_ref()
        .map(|c| !c.access_token.trim().is_empty())
        .unwrap_or(false);
    let mut result = AuthVerifyResult {
        provider: provider.clone(),
        outcome: AuthVerifyOutcome::Missing,
        source: auth_verify_source(env_present, stored_present, auth_state_present),
        credential_present: env_present || stored_present,
        oauth_state_present: auth_state_present,
        expires_at: stored_credential
            .as_ref()
            .and_then(|c| c.expires_at.map(hermes_core::time::rfc3339)),
        detail: None,
    };

    let resolve_nous = || {
        resolve_nous_runtime_credentials(
            false,
            true,
            NOUS_ACCESS_TOKEN_REFRESH_SKEW_SECONDS,
            DEFAULT_NOUS_AGENT_KEY_MIN_TTL_SECONDS,
        )
    };
    match provider.as_str() {
        "nous" => match resolve_nous().await {
            Ok(creds) => {
                let expires_at = parse_rfc3339_utc(creds.expires_at.as_deref());
                if let Err(detail) = verify_nous_runtime_credentials_live(&creds).await {
                    result.outcome = AuthVerifyOutcome::RefreshFailed;
                    result.source = creds.source;
                    result.expires_at = expires_at.map(hermes_core::time::rfc3339);
                    result.credential_present = true;
                    result.detail = Some(detail);
                    return Ok(result);
                }
                let source = creds.source.clone();
                manager
                    .save_credential(OAuthCredential {
                        provider: "nous".to_string(),
                        access_token: creds.api_key,
                        refresh_token: creds.refresh_token,
                        token_type: creds.token_type,
                        scope: creds.scope,
                        expires_at,
                    })
                    .await?;
                result.outcome = nous_verify_outcome(&source);
                result.source = source;
                result.expires_at = expires_at.map(hermes_core::time::rfc3339);
                result.credential_present = true;
                return Ok(result);
            }
            Err(err) => {
                if let Some(credential) = stored_credential.as_ref() {
                    let expires_at = credential.expires_at.map(hermes_core::time::rfc3339);
                    if let Ok(state) = nous_auth_state_from_runtime_token(
                        &credential.access_token,
                        credential.refresh_token.clone(),
                        Some(credential.token_type.as_str()),
                        credential.scope.clone(),
                        expires_at,
                    ) {
                        if verify_imported_nous_state(&state, manager, &mut result, resolve_nous())
                            .await?
                        {
                            return Ok(result);
                        }
                    }
                }
                result.outcome = if env_present || stored_present || auth_state_present {
                    AuthVerifyOutcome::RefreshFailed
                } else {
                    AuthVerifyOutcome::Missing
                };
                result
                    .detail
                    .get_or_insert_with(|| auth_verify_error_detail(&err).to_string());
                return Ok(result);
            }
        },
        "qwen-oauth" => match resolve_qwen_runtime_credentials(
            false,
            true,
            QWEN_ACCESS_TOKEN_REFRESH_SKEW_SECONDS,
        )
        .await
        {
            Ok(creds) => {
                manager
                    .save_credential(OAuthCredential {
                        provider: "qwen-oauth".to_string(),
                        access_token: creds.api_key.clone(),
                        refresh_token: creds.refresh_token,
                        token_type: creds.token_type,
                        scope: None,
                        expires_at: parse_unix_millis_utc(creds.expires_at_ms),
                    })
                    .await?;
                result.outcome = qwen_verify_outcome(creds.expires_at_ms);
                result.source = creds.source;
                result.expires_at = creds
                    .expires_at_ms
                    .and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok())
                    .map(hermes_core::time::rfc3339);
                result.credential_present = true;
                return Ok(result);
            }
            Err(err) => {
                result.outcome = if env_present || stored_present || auth_state_present {
                    AuthVerifyOutcome::RefreshFailed
                } else {
                    AuthVerifyOutcome::Missing
                };
                result.detail = Some(auth_verify_error_detail(&err).to_string());
                return Ok(result);
            }
        },
        "google-gemini-cli" => match resolve_gemini_oauth_runtime_credentials(false).await {
            Ok(creds) => {
                manager
                    .save_credential(OAuthCredential {
                        provider: "google-gemini-cli".to_string(),
                        access_token: creds.api_key,
                        refresh_token: creds.refresh_token,
                        token_type: "bearer".to_string(),
                        scope: None,
                        expires_at: parse_unix_millis_utc(creds.expires_at_ms),
                    })
                    .await?;
                result.outcome = AuthVerifyOutcome::Valid;
                result.source = creds.source;
                result.expires_at = creds
                    .expires_at_ms
                    .and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok())
                    .map(hermes_core::time::rfc3339);
                result.credential_present = true;
                return Ok(result);
            }
            Err(err) => {
                result.outcome = if env_present || stored_present || auth_state_present {
                    AuthVerifyOutcome::RefreshFailed
                } else {
                    AuthVerifyOutcome::Missing
                };
                result.detail = Some(auth_verify_error_detail(&err).to_string());
                return Ok(result);
            }
        },
        "anthropic" => {
            let oauth_state = read_provider_auth_state("anthropic")?;
            let refresh_token = oauth_state.as_ref().and_then(|state| {
                let object = state.as_object()?;
                object
                    .get("refresh_token")
                    .or_else(|| object.get("refreshToken"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            });
            let status = get_anthropic_oauth_status().await;
            if status.logged_in && status.api_key.is_some() {
                result.outcome = AuthVerifyOutcome::Valid;
                result.source = status
                    .source
                    .clone()
                    .unwrap_or_else(|| "anthropic_oauth".to_string());
                result.expires_at = status
                    .expires_at_ms
                    .and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok())
                    .map(hermes_core::time::rfc3339);
                result.credential_present = true;
                return Ok(result);
            }
            if let Some(refresh_token) = refresh_token {
                match refresh_oauth_store_credential(
                    "anthropic",
                    &OAuthCredential {
                        provider: "anthropic".to_string(),
                        access_token: status.api_key.unwrap_or_default(),
                        refresh_token: Some(refresh_token.clone()),
                        token_type: "bearer".to_string(),
                        scope: None,
                        expires_at: parse_unix_millis_utc(status.expires_at_ms),
                    },
                    store_path,
                )
                .await
                {
                    Ok(refreshed) => {
                        manager.save_credential(refreshed.clone()).await?;
                        let expires_at_ms = refreshed.expires_at.map(|dt| dt.as_millisecond());
                        let auth_state = serde_json::json!({
                            "access_token": refreshed.access_token,
                            "refresh_token": refreshed.refresh_token,
                            "expires_at_ms": expires_at_ms,
                            "source": "hermes_pkce_refresh",
                        });
                        let _ = save_provider_auth_state("anthropic", auth_state)?;
                        result.outcome = AuthVerifyOutcome::ValidRefreshed;
                        result.source = "hermes_pkce_refresh".to_string();
                        result.expires_at = refreshed.expires_at.map(hermes_core::time::rfc3339);
                        result.credential_present = true;
                        return Ok(result);
                    }
                    Err(err) => {
                        result.outcome = AuthVerifyOutcome::RefreshFailed;
                        result.detail = Some(auth_verify_error_detail(&err).to_string());
                        return Ok(result);
                    }
                }
            }
            if let Some(expires_ms) = status.expires_at_ms {
                let expired = jiff::Timestamp::now().as_millisecond() >= expires_ms;
                if expired {
                    result.outcome = AuthVerifyOutcome::Expired;
                    result.expires_at = jiff::Timestamp::from_millisecond(expires_ms)
                        .ok()
                        .map(hermes_core::time::rfc3339);
                } else {
                    result.outcome = AuthVerifyOutcome::Unverified;
                }
            } else {
                result.outcome = if env_present {
                    AuthVerifyOutcome::Unverified
                } else {
                    AuthVerifyOutcome::Missing
                };
            }
            if status.error.is_some() {
                result.detail = Some("Anthropic OAuth status could not be read.".to_string());
            }
            return Ok(result);
        }
        "openai" | "openai-codex" => {
            if let Some(credential) = stored_credential {
                if !credential.is_expired(60) && !credential.access_token.trim().is_empty() {
                    result.outcome = AuthVerifyOutcome::Valid;
                    result.expires_at = credential.expires_at.map(hermes_core::time::rfc3339);
                    result.credential_present = true;
                    return Ok(result);
                }
                if credential
                    .refresh_token
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|v| !v.is_empty())
                {
                    match refresh_oauth_store_credential(provider.as_str(), &credential, store_path)
                        .await
                    {
                        Ok(refreshed) => {
                            manager.save_credential(refreshed.clone()).await?;
                            result.outcome = AuthVerifyOutcome::ValidRefreshed;
                            result.source = "token_store_refresh".to_string();
                            result.expires_at =
                                refreshed.expires_at.map(hermes_core::time::rfc3339);
                            result.credential_present = true;
                            return Ok(result);
                        }
                        Err(err) => {
                            result.outcome = AuthVerifyOutcome::RefreshFailed;
                            result.detail = Some(auth_verify_error_detail(&err).to_string());
                            return Ok(result);
                        }
                    }
                }
                result.outcome = AuthVerifyOutcome::Expired;
                result.expires_at = credential.expires_at.map(hermes_core::time::rfc3339);
                return Ok(result);
            }
            if env_present {
                result.outcome = AuthVerifyOutcome::Unverified;
                result.detail = Some(
                    "Environment token is present but no OAuth credential state was available."
                        .to_string(),
                );
                return Ok(result);
            }
            result.outcome = AuthVerifyOutcome::Missing;
            return Ok(result);
        }
        _ => {}
    }

    if env_present {
        result.outcome = AuthVerifyOutcome::Unverified;
        result.detail = Some(
            "Provider uses env credential source; live OAuth verification is unavailable.".into(),
        );
    } else if let Some(cred) = stored_credential.filter(|c| !c.access_token.trim().is_empty()) {
        if cred.is_expired(60) {
            result.outcome = AuthVerifyOutcome::Expired;
            result.expires_at = cred.expires_at.map(hermes_core::time::rfc3339);
        } else {
            result.outcome = AuthVerifyOutcome::Valid;
        }
    } else {
        result.outcome = AuthVerifyOutcome::Missing;
    }
    Ok(result)
}

async fn run_auth_verify(
    provider: &str,
    token_store: &FileTokenStore,
    manager: &AuthManager,
    store_path: &Path,
) -> Result<(), AgentError> {
    let targets: Vec<String> = if provider == "all" || provider == "*" {
        hermes_cli::providers::OAUTH_CAPABLE_PROVIDERS
            .iter()
            .map(|p| p.to_string())
            .collect()
    } else {
        vec![normalize_auth_provider(provider)]
    };

    let mut failed: Vec<AuthVerifyResult> = Vec::new();
    for target in targets {
        if !provider_supports_oauth(&target) {
            let result = AuthVerifyResult {
                provider: target.clone(),
                outcome: AuthVerifyOutcome::Unverified,
                source: "unsupported".to_string(),
                credential_present: provider_api_key_from_env(&target).is_some(),
                oauth_state_present: false,
                expires_at: None,
                detail: Some("Provider is not OAuth-capable in Reformed Agent.".to_string()),
            };
            print_auth_verify_result(&result);
            continue;
        }
        let result =
            verify_single_oauth_provider(&target, token_store, manager, store_path).await?;
        print_auth_verify_result(&result);
        if !result.outcome.is_success() {
            failed.push(result);
        }
    }

    if failed.is_empty() {
        Ok(())
    } else {
        let failed_ids: Vec<String> = failed.iter().map(|r| r.provider.clone()).collect();
        Err(AgentError::AuthFailed(format!(
            "OAuth verification failed for provider(s): {}",
            failed_ids.join(", ")
        )))
    }
}

#[cfg(test)]
mod coverage_close_auth_commands {
    use super::*;

    #[cfg(unix)]
    fn fixture_nous_jwt() -> String {
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(br#"{"alg":"HS256","typ":"JWT"}"#);
        let payload = serde_json::json!({
            "exp": jiff::Timestamp::now().as_second() + 900,
            "scope": ["inference:invoke"],
        });
        let claims =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload.to_string().as_bytes());
        format!("{header}.{claims}.sig")
    }

    #[test]
    fn credential_source_error_detail_and_probe_helpers() {
        assert_eq!(credential_source(true, false, false), (true, "env"));
        assert_eq!(credential_source(false, true, false), (true, "token_store"));
        assert_eq!(credential_source(false, false, true), (true, "auth_json"));
        assert_eq!(credential_source(false, false, false), (false, "none"));

        assert!(auth_verify_error_detail(&AgentError::Timeout("t".into())).contains("timed out"));
        assert!(auth_verify_error_detail(&AgentError::RateLimited {
            retry_after_secs: None
        })
        .contains("rate limited"));

        assert!(live_probe_transport_error(true).contains("timed out"));
        assert!(live_probe_transport_error(false).contains("could not reach"));

        assert_eq!(
            nous_verify_outcome("portal"),
            AuthVerifyOutcome::ValidRefreshed
        );
        assert_eq!(nous_verify_outcome("invoke_jwt"), AuthVerifyOutcome::Valid);

        assert_eq!(
            qwen_verify_outcome(Some(1_700_000_000_000)),
            AuthVerifyOutcome::ValidRefreshed
        );
        assert_eq!(qwen_verify_outcome(None), AuthVerifyOutcome::Valid);
    }

    #[tokio::test]
    async fn live_probe_and_existing_openai_store_paths() {
        let mut creds = NousRuntimeCredentials {
            provider: "nous".to_string(),
            base_url: "   ".to_string(),
            api_key: "tok".to_string(),
            key_id: None,
            expires_at: None,
            expires_in: None,
            source: "invoke_jwt".to_string(),
            refresh_token: None,
            token_type: "bearer".to_string(),
            scope: None,
        };
        assert!(verify_nous_runtime_credentials_live(&creds)
            .await
            .unwrap_err()
            .contains("missing inference base URL"));

        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = closed.local_addr().unwrap().port();
        drop(closed);
        creds.base_url = format!("http://127.0.0.1:{port}");
        assert!(verify_nous_runtime_credentials_live(&creds)
            .await
            .unwrap_err()
            .contains("could not reach"));

        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("vault.json");
        let store = FileTokenStore::new(&store_path).await.unwrap();
        let manager = AuthManager::new(store.clone());
        manager
            .save_credential(OAuthCredential {
                provider: "openai".to_string(),
                access_token: "existing-openai".to_string(),
                refresh_token: None,
                token_type: "bearer".to_string(),
                scope: None,
                expires_at: None,
            })
            .await
            .unwrap();
        let existing = ensure_openai_oauth_credential("openai", &store, &manager)
            .await
            .unwrap()
            .expect("existing credential");
        assert_eq!(existing.access_token, "existing-openai");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fresh_nous_login_and_verify_fallbacks() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        if !crate::isolated_test_profile::enter(
            "coverage_close_auth_commands::fresh_nous_login_and_verify_fallbacks",
        ) {
            return;
        }
        let home = PathBuf::from(std::env::var_os("HERMES_HOME").unwrap());
        let store_path = home.join("vault.json");
        let store = FileTokenStore::new(&store_path).await.unwrap();
        let manager = AuthManager::new(store.clone());

        let server = MockServer::start().await;
        let jwt = fixture_nous_jwt();
        Mock::given(method("POST"))
            .and(path("/api/oauth/device/code"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "device_code": "dev-1",
                "user_code": "CODE-1",
                "verification_uri": format!("{}/verify", server.uri()),
                "interval": 1
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": jwt,
                "refresh_token": "ref-1",
                "expires_in": 900,
                "token_type": "Bearer"
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;

        std::env::set_var("HERMES_NO_BROWSER", "1");
        std::env::set_var("HERMES_PORTAL_BASE_URL", server.uri());
        std::env::set_var("NOUS_INFERENCE_BASE_URL", format!("{}/v1", server.uri()));

        let (resolved, _auth_path, imported, _state) =
            resolve_or_fresh_login_nous(&manager, true).await.unwrap();
        assert!(!imported);
        assert_eq!(resolved.api_key, jwt);

        let (resolved_fresh, _, imported_fresh, fresh_state) =
            resolve_or_fresh_login_nous(&manager, false).await.unwrap();
        assert!(!imported_fresh);
        assert_eq!(resolved_fresh.api_key, jwt);

        // Clear auth.json so verify_single_oauth_provider exercises the vault_invoke_jwt fallback
        // and hits the live_probe_failed branch when /v1/chat/completions returns 503.
        let _ = clear_provider_auth_state_async("nous").await.unwrap();
        let nous_verify = verify_single_oauth_provider("nous", &store, &manager, &store_path)
            .await
            .unwrap();
        assert_eq!(nous_verify.outcome, AuthVerifyOutcome::RefreshFailed);
        assert_eq!(nous_verify.source, "vault_invoke_jwt");

        assert!(read_nous_auth_state().unwrap().is_none());
        let saved = store.get("nous").await.unwrap();
        let expires_at = saved.expires_at.map(hermes_core::time::rfc3339);
        let mut result = AuthVerifyResult {
            provider: "nous".into(),
            outcome: AuthVerifyOutcome::Missing,
            source: "token_store".into(),
            credential_present: true,
            oauth_state_present: false,
            expires_at: expires_at.clone(),
            detail: None,
        };
        let resolution = async {
            let persisted =
                read_nous_auth_state()?.expect("vault state imported before resolution");
            assert_eq!(persisted.access_token, saved.access_token);
            Err(AgentError::Io("fixture resolution failed".into()))
        };
        assert!(
            !verify_imported_nous_state(&fresh_state, &manager, &mut result, resolution)
                .await
                .unwrap()
        );
        assert_eq!(result.source, "token_store");
        assert_eq!(result.expires_at, expires_at);
        assert!(result.detail.is_none());
        assert!(read_nous_auth_state().unwrap().is_none());
        assert_eq!(
            store.get("nous").await.unwrap().access_token,
            saved.access_token
        );

        // Cover qwen-oauth verify with a valid non-expiring CLI token.
        let qwen_path = home.join("qwen_oauth.json");
        let future_expiry_ms = jiff::Timestamp::now().as_millisecond() + 3_600_000;
        std::fs::write(
            &qwen_path,
            serde_json::json!({
                "access_token": "qwen-tok-valid",
                "token_type": "Bearer",
                "expiry_date": future_expiry_ms
            })
            .to_string(),
        )
        .unwrap();
        std::env::set_var("HERMES_QWEN_CLI_AUTH_FILE", &qwen_path);
        let qwen_verify = verify_single_oauth_provider("qwen-oauth", &store, &manager, &store_path)
            .await
            .unwrap();
        assert_eq!(qwen_verify.outcome, AuthVerifyOutcome::ValidRefreshed);

        // Cover print_auth_status_matrix with a stored credential.
        let cli = <Cli as clap::Parser>::try_parse_from([
            "reformed",
            "--config-dir",
            home.to_str().unwrap(),
        ])
        .unwrap();
        print_auth_status_matrix(&cli, &store).await.unwrap();
    }
}

include!("auth_commands/portal_secrets.rs");

#[cfg(all(test, any(coverage, feature = "coverage-gen")))]
#[path = "auth_commands_coverage_gen.rs"]
mod coverage_gen_main_auth_commands;
