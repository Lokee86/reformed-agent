/// What the OAuth store refreshes read from a loop, held apart from it so a
/// prompt-cache keep-alive, which outlives its loop, renews a credential
/// under the same locks and back-off.
#[derive(Clone)]
pub(crate) struct OAuthRefresher {
    pub(crate) tokens_path: PathBuf,
    pub(crate) runtime_providers: HashMap<String, RuntimeProviderConfig>,
    pub(crate) oauth_refresh_backoff: Arc<Mutex<HashMap<String, Instant>>>,
}

impl OAuthRefresher {
    async fn refresh_oauth_store_tokens_if_needed(&self) {
        let Some(store) = self.lock_oauth_store().await else {
            return;
        };
        AgentLoop::store_unsaved_oauth_credentials(&store).await;
        // Keep this list explicit so behavior is deterministic and parity-scoped.
        self.refresh_single_oauth_store_token_if_needed(&store, "openai")
            .await;
        self.refresh_single_oauth_store_token_if_needed(&store, "openai-codex")
            .await;
        self.refresh_single_oauth_store_token_if_needed(&store, "nous")
            .await;
        self.refresh_single_oauth_store_token_if_needed(&store, "qwen-oauth")
            .await;
        self.refresh_single_oauth_store_token_if_needed(&store, "anthropic")
            .await;
    }

    async fn refresh_single_oauth_store_token_if_needed(
        &self,
        store: &LockedOAuthStore,
        provider_key: &str,
    ) {
        if !self.can_attempt_oauth_refresh(provider_key) {
            return;
        }
        let Some(entries) = AgentLoop::read_oauth_store(&store.path).await else {
            return;
        };
        let Some(current) = entries.get(provider_key) else {
            return;
        };
        let Some(expires_at) = current.expires_at else {
            return;
        };
        if expires_at > Timestamp::now() {
            return;
        }
        self.refresh_oauth_store_entry(store, provider_key, current)
            .await;
    }

    /// After a 401 to a request from `provider` that sent `sent`: when `sent`
    /// is the stored OAuth access token for `provider_name`, exchanges its
    /// refresh token once, stores the result and makes `provider` send the
    /// new token; when another caller has done so for `provider` since the
    /// request went out, only replays; when another process has stored a
    /// newer token in place of one this process read from the store, makes
    /// `provider` send that. Returns the recovery action taken.
    pub(crate) async fn refresh_oauth_store_after_unauthorized(
        &self,
        provider_name: &str,
        provider: &dyn LlmProvider,
        sent: Option<&str>,
    ) -> OAuthUnauthorizedAction {
        self.try_refresh_oauth_store_after_unauthorized(provider_name, provider, sent)
            .await
            .unwrap_or(OAuthUnauthorizedAction::None)
    }

    async fn load_unauthorized_oauth_context(
        &self,
        provider_name: &str,
        provider: &dyn LlmProvider,
    ) -> Option<(&'static str, LockedOAuthStore, OAuthStoreCredential)> {
        provider.credential_from_oauth_store().then_some(())?;
        let provider_key = AgentLoop::oauth_store_provider_key(provider_name)?;
        let store = self.lock_oauth_store().await?;
        let entries = AgentLoop::read_oauth_store(&store.path).await?;
        let current = entries
            .get(provider_key)
            .filter(|cred| !cred.access_token.trim().is_empty())?
            .clone();
        Some((provider_key, store, current))
    }

    async fn try_refresh_oauth_store_after_unauthorized(
        &self,
        provider_name: &str,
        provider: &dyn LlmProvider,
        sent: Option<&str>,
    ) -> Option<OAuthUnauthorizedAction> {
        let sent = sent.filter(|key| !key.trim().is_empty())?;
        let (provider_key, store, current) = self
            .load_unauthorized_oauth_context(provider_name, provider)
            .await?;
        if current.access_token != sent {
            if let Some(action) =
                Self::adopt_stored_oauth_token(&store.path, provider_key, provider, &current, sent)
            {
                return Some(action);
            }
        }
        self.can_attempt_oauth_refresh(provider_key).then_some(())?;
        let access_token = self
            .refresh_oauth_store_entry(&store, provider_key, &current)
            .await
            .filter(|token| !token.trim().is_empty() && token != sent)?;
        Some(Self::apply_unauthorized_credential(
            provider,
            &access_token,
            OAuthUnauthorizedAction::Refreshed,
        ))
    }

    fn apply_unauthorized_credential(
        provider: &dyn LlmProvider,
        token: &str,
        action: OAuthUnauthorizedAction,
    ) -> OAuthUnauthorizedAction {
        if provider.replace_credential(token) {
            action
        } else {
            OAuthUnauthorizedAction::None
        }
    }

    fn adopt_stored_oauth_token(
        store_path: &Path,
        provider_key: &str,
        provider: &dyn LlmProvider,
        current: &OAuthStoreCredential,
        sent: &str,
    ) -> Option<OAuthUnauthorizedAction> {
        if provider.active_credential().as_deref() == Some(current.access_token.as_str()) {
            return Some(OAuthUnauthorizedAction::Adopted);
        }
        // A key from elsewhere, such as the environment, keeps its 401.
        if !AgentLoop::store_issued_oauth_token(store_path, provider_key, sent) {
            return Some(OAuthUnauthorizedAction::None);
        }
        // One that has expired too is refreshed below, not sent.
        current
            .expires_at
            .is_none_or(|exp| exp > Timestamp::now())
            .then(|| {
                Self::apply_unauthorized_credential(
                    provider,
                    &current.access_token,
                    OAuthUnauthorizedAction::Adopted,
                )
            })
    }

    /// Takes this process's store lock, then an exclusive advisory lock on
    /// lock file beside the resolved store, so loops and agent processes
    /// sharing that file read, exchange and write it one at a time. Both
    /// are released when the result is dropped. None when there is no store,
    /// or when the lock file cannot be taken: then nothing is exchanged, as
    /// another process could be spending the same refresh token.
    async fn lock_oauth_store(&self) -> Option<LockedOAuthStore> {
        let process_lock = OAUTH_STORE_LOCK.lock().await;
        let path = tokio::fs::canonicalize(&self.tokens_path).await.ok()?;
        match lock_resolved_store(&path).await {
            Ok(file_lock) => Some(LockedOAuthStore {
                path,
                _file_lock: file_lock,
                _process_lock: process_lock,
            }),
            Err(e) => {
                tracing::warn!(error = %e, "oauth store lock file unavailable; not refreshing");
                None
            }
        }
    }

    /// Exchanges `current`'s refresh token, stores the new credential and
    /// returns its access token. A credential that cannot be written stays
    /// in memory, used in place of its entry, until a later write succeeds.
    async fn refresh_oauth_store_entry(
        &self,
        store: &LockedOAuthStore,
        provider_key: &str,
        current: &OAuthStoreCredential,
    ) -> Option<String> {
        let refresh_token = current.refresh_token.as_deref()?;
        let (token_url, client_id) = self.oauth_refresh_config(provider_key)?;
        // A single-use refresh token is spent only with room to store its
        // successor; a write that fails after this check keeps it in memory.
        let probe = store.path.clone();
        let exchanged = async {
            tokio::task::spawn_blocking(move || probe_auth_store_write(&probe))
                .await
                .map_err(|e| AgentError::Io(e.to_string()))??;
            self.exchange_oauth_refresh_token(
                provider_key,
                token_url.as_str(),
                client_id.as_str(),
                refresh_token,
            )
            .await
        };
        let refreshed = match exchanged.await {
            Ok(v) => v,
            Err(e) => {
                self.mark_oauth_refresh_failure(provider_key);
                tracing::warn!(
                    provider = provider_key,
                    error = %e,
                    "oauth token refresh failed for runtime provider"
                );
                return None;
            }
        };
        Some(
            self.record_and_persist_refreshed_oauth(store, provider_key, current, refreshed)
                .await,
        )
    }

    async fn record_and_persist_refreshed_oauth(
        &self,
        store: &LockedOAuthStore,
        provider_key: &str,
        current: &OAuthStoreCredential,
        refreshed: OAuthStoreCredential,
    ) -> String {
        // Before first use and before the write, which can fail and leave
        // the token in memory only.
        let register = |field: &str, token: &str| {
            let label = format!("auth.tokens.{provider_key}.{field}");
            hermes_core::secret_values::register_credential(&label, token);
        };
        register("access_token", &refreshed.access_token);
        if let Some(refresh) = refreshed.refresh_token.as_deref() {
            register("refresh_token", refresh);
        }
        let access_token = refreshed.access_token.clone();
        {
            let mut unsaved = UNSAVED_OAUTH_CREDENTIALS
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            // After an earlier exchange that was not written either, the
            // replaced entry is still the one the store holds.
            match unsaved.entry((store.path.clone(), provider_key.to_string())) {
                BTreeEntry::Occupied(mut slot) => slot.get_mut().1 = refreshed,
                BTreeEntry::Vacant(slot) => {
                    slot.insert((current.clone(), refreshed));
                }
            }
        }
        self.mark_oauth_refresh_success(provider_key);
        AgentLoop::record_store_issued_oauth_token(&store.path, provider_key, &access_token);
        AgentLoop::store_unsaved_oauth_credentials(store).await;
        access_token
    }

    fn oauth_refresh_provider_config(&self, provider_key: &str) -> Option<&RuntimeProviderConfig> {
        if let Some(cfg) = self.runtime_providers.get(provider_key) {
            return Some(cfg);
        }
        let mut matched: Option<&RuntimeProviderConfig> = None;
        for (name, cfg) in &self.runtime_providers {
            if crate::provider_profiles::canonical_store_provider_id(name) == Some(provider_key) {
                if matched.is_some() {
                    return None;
                }
                matched = Some(cfg);
            }
        }
        matched
    }

    fn non_empty_env_var(name: &str) -> Option<String> {
        std::env::var(name)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    fn oauth_refresh_env_names(provider_key: &str) -> Option<(&'static str, &'static str)> {
        match provider_key {
            "openai" => Some((
                "HERMES_OPENAI_OAUTH_TOKEN_URL",
                "HERMES_OPENAI_OAUTH_CLIENT_ID",
            )),
            "openai-codex" => Some((
                "HERMES_OPENAI_CODEX_OAUTH_TOKEN_URL",
                "HERMES_OPENAI_CODEX_OAUTH_CLIENT_ID",
            )),
            "nous" => Some(("HERMES_NOUS_OAUTH_TOKEN_URL", "HERMES_NOUS_OAUTH_CLIENT_ID")),
            "qwen-oauth" => Some(("HERMES_QWEN_OAUTH_TOKEN_URL", "HERMES_QWEN_OAUTH_CLIENT_ID")),
            "anthropic" => Some((
                "HERMES_ANTHROPIC_OAUTH_TOKEN_URL",
                "HERMES_ANTHROPIC_OAUTH_CLIENT_ID",
            )),
            _ => None,
        }
    }

    fn oauth_refresh_default_token_url(provider_key: &str) -> Option<String> {
        match provider_key {
            "openai" => Self::non_empty_env_var("HERMES_OPENAI_CODEX_OAUTH_TOKEN_URL")
                .or_else(|| Some("https://auth.openai.com/oauth/token".to_string())),
            "nous" => std::env::var("NOUS_PORTAL_BASE_URL")
                .ok()
                .map(|s| s.trim().trim_end_matches('/').to_string())
                .filter(|s| !s.is_empty())
                .map(|base| format!("{base}/api/oauth/token"))
                .or_else(|| Some("https://portal.nousresearch.com/api/oauth/token".to_string())),
            "anthropic" => Some("https://console.anthropic.com/v1/oauth/token".to_string()),
            _ => None,
        }
    }

    fn oauth_refresh_default_client_id(provider_key: &str) -> Option<String> {
        match provider_key {
            "openai" => Self::non_empty_env_var("HERMES_OPENAI_CODEX_OAUTH_CLIENT_ID")
                .or_else(|| Some("app_EMoamEEZ73f0CkXaXp7hrann".to_string())),
            "nous" => Self::non_empty_env_var("NOUS_CLIENT_ID")
                .or_else(|| Some("hermes-cli".to_string())),
            "anthropic" => Some("9d1c250a-e61b-44d9-88ed-5944d1962f5e".to_string()),
            _ => None,
        }
    }

    fn oauth_refresh_config(&self, provider_key: &str) -> Option<(String, String)> {
        // Preferred source: unified provider config centre (runtime_providers).
        let cfg = self.oauth_refresh_provider_config(provider_key);
        let cfg_token_url = cfg
            .and_then(|c| c.oauth_token_url.as_deref())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let cfg_client_id = cfg
            .and_then(|c| c.oauth_client_id.as_deref())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        // Env fallback: keeps previous behavior working when config centre is empty.
        let Some((token_url_env, client_id_env)) = Self::oauth_refresh_env_names(provider_key)
        else {
            return cfg_token_url.zip(cfg_client_id);
        };
        let token_url = cfg_token_url
            .or_else(|| Self::non_empty_env_var(token_url_env))
            .or_else(|| Self::oauth_refresh_default_token_url(provider_key))?;
        let client_id = cfg_client_id
            .or_else(|| Self::non_empty_env_var(client_id_env))
            .or_else(|| Self::oauth_refresh_default_client_id(provider_key))?;
        Some((token_url, client_id))
    }

    async fn exchange_oauth_refresh_token(
        &self,
        provider_key: &str,
        token_url: &str,
        client_id: &str,
        refresh_token: &str,
    ) -> Result<OAuthStoreCredential, AgentError> {
        let endpoints = OAuth2Endpoints {
            authorize_url: "http://127.0.0.1/oauth/authorize-unused".to_string(),
            token_url: token_url.to_string(),
            client_id: client_id.to_string(),
            redirect_uri: "http://127.0.0.1/unused".to_string(),
            scopes: vec![],
            client_secret: None,
            client_auth_method: hermes_auth::OAuth2ClientAuthMethod::default(),
        };
        // The store locks are held across the exchange, so a token endpoint
        // that never answers must not hold every loop on this home.
        let cred = tokio::time::timeout(
            Duration::from_secs(OAUTH_REFRESH_TIMEOUT_SECS),
            exchange_refresh_token(provider_key, &endpoints, refresh_token),
        )
        .await
        .map_err(|_| {
            AgentError::AuthFailed(format!(
                "token endpoint did not answer within {OAUTH_REFRESH_TIMEOUT_SECS}s"
            ))
        })?
        .map_err(|e| AgentError::AuthFailed(e.to_string()))?;
        Ok(OAuthStoreCredential {
            provider: Some(provider_key.to_string()),
            access_token: cred.access_token,
            refresh_token: cred
                .refresh_token
                .or_else(|| Some(refresh_token.to_string())),
            token_type: Some(cred.token_type),
            scope: cred.scope,
            expires_at: cred.expires_at,
        })
    }

    fn can_attempt_oauth_refresh(&self, provider_key: &str) -> bool {
        let Ok(guard) = self.oauth_refresh_backoff.lock() else {
            return true;
        };
        let Some(last_fail) = guard.get(provider_key) else {
            return true;
        };
        last_fail.elapsed().as_secs() >= OAUTH_REFRESH_BACKOFF_SECS
    }

    fn mark_oauth_refresh_failure(&self, provider_key: &str) {
        if let Ok(mut guard) = self.oauth_refresh_backoff.lock() {
            guard.insert(provider_key.to_string(), Instant::now());
        }
    }

    fn mark_oauth_refresh_success(&self, provider_key: &str) {
        if let Ok(mut guard) = self.oauth_refresh_backoff.lock() {
            guard.remove(provider_key);
        }
    }
}
