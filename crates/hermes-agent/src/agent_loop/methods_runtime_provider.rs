struct LockedOAuthStore {
    path: PathBuf,
    _file_lock: std::fs::File,
    _process_lock: tokio::sync::MutexGuard<'static, ()>,
}

/// What the OAuth store refreshes read from a loop, held apart from it so a
/// prompt-cache keep-alive, which outlives its loop, renews a credential
/// under the same locks and back-off.
#[derive(Clone)]
pub(crate) struct OAuthRefresher {
    pub(crate) tokens_path: PathBuf,
    pub(crate) runtime_providers: HashMap<String, RuntimeProviderConfig>,
    pub(crate) oauth_refresh_backoff: Arc<Mutex<HashMap<String, Instant>>>,
}

impl AgentLoop {
    fn extract_provider_and_model<'a>(&self, model: &'a str) -> (String, &'a str) {
        Self::provider_and_model(self.config.provider.as_deref(), model)
    }

    /// Splits `provider:model`. A model with no provider part belongs to
    /// `configured_provider`, or to `openai` when none is configured.
    pub(crate) fn provider_and_model<'a>(
        configured_provider: Option<&str>,
        model: &'a str,
    ) -> (String, &'a str) {
        if let Some((p, m)) = model.split_once(':') {
            let p = p.trim();
            let m = m.trim();
            if !p.is_empty() && !m.is_empty() {
                return (p.to_string(), m);
            }
        }
        let fallback_provider = configured_provider
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("openai")
            .to_string();
        (fallback_provider, model)
    }

    pub(crate) fn runtime_wire_model_for_provider(provider: &str, model: &str) -> String {
        let provider = provider.trim().to_ascii_lowercase();
        let canonical = hermes_core::providers::canonical_provider_id(provider.as_str());
        let is_openai_codex_provider = matches!(provider.as_str(), "openai" | "codex" | "openai-codex")
            || matches!(canonical.as_str(), "openai" | "codex" | "openai-codex");
        if is_openai_codex_provider && is_openai_dynamic_model_alias(model) {
            OPENAI_CODEX_DYNAMIC_WIRE_MODEL.to_string()
        } else {
            model.trim().to_string()
        }
    }

    fn runtime_provider_config(&self, provider: &str) -> Option<&RuntimeProviderConfig> {
        let provider = provider.trim();
        if provider.is_empty() {
            return None;
        }
        if let Some(cfg) = self.config.runtime_providers.get(provider) {
            return Some(cfg);
        }

        let lower = provider.to_ascii_lowercase();
        if let Some(cfg) = self.config.runtime_providers.get(lower.as_str()) {
            return Some(cfg);
        }

        let canonical = hermes_core::providers::canonical_provider_id(provider);
        if let Some(cfg) = self.config.runtime_providers.get(canonical.as_str()) {
            return Some(cfg);
        }

        let profile = crate::provider_profiles::canonical_provider_profile_id(provider);
        if let Some(profile) = profile {
            if let Some(cfg) = self.config.runtime_providers.get(profile) {
                return Some(cfg);
            }
        }

        if let Some((_, cfg)) = self
            .config
            .runtime_providers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(provider))
        {
            return Some(cfg);
        }

        if let Some(profile) = profile {
            if let Some((_, cfg)) = self.config.runtime_providers.iter().find(|(name, _)| {
                crate::provider_profiles::canonical_provider_profile_id(name) == Some(profile)
            }) {
                return Some(cfg);
            }
        }

        self.config
            .runtime_providers
            .iter()
            .find(|(name, _)| hermes_core::providers::canonical_provider_id(name) == canonical)
            .map(|(_, cfg)| cfg)
    }

    #[cfg(test)]
    fn resolve_runtime_api_key(
        &self,
        provider: &str,
        api_key_env_override: Option<&str>,
        explicit_api_key: Option<&str>,
    ) -> Option<String> {
        self.resolve_runtime_api_key_with_source(provider, api_key_env_override, explicit_api_key)
            .map(|(key, _)| key)
    }

    fn resolve_runtime_api_key_with_source(
        &self,
        provider: &str,
        api_key_env_override: Option<&str>,
        explicit_api_key: Option<&str>,
    ) -> Option<(String, bool)> {
        if provider == "copilot-acp" {
            return Some(("copilot-acp".to_string(), false));
        }
        if matches!(
            provider,
            "bedrock" | "aws" | "aws-bedrock" | "amazon-bedrock" | "amazon"
        ) {
            return Some((BEDROCK_AUTH_MARKER.to_string(), false));
        }
        // A key set on the route itself (a cheap model's `api_key_env`) comes
        // first; after that the route follows the primary builder's order.
        if let Some(key) = explicit_api_key.map(str::trim).filter(|s| !s.is_empty()) {
            return Some((key.to_string(), false));
        }
        if let Some(env_name) = api_key_env_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Ok(v) = std::env::var(env_name) {
                if !v.trim().is_empty() {
                    let hydrated =
                        crate::provider_profiles::is_hydrated_oauth_env_token(env_name, &v);
                    return Some((v, hydrated));
                }
            }
        }
        let cfg = self.runtime_provider_config(provider);
        let canonical = crate::provider_profiles::normalize_runtime_provider_name(provider);
        crate::provider_profiles::resolve_provider_api_key_with_env_source(
            &[provider, canonical.as_str()],
            cfg.and_then(|c| c.api_key.as_deref()),
            cfg.and_then(|c| c.api_key_env_source.as_deref()),
            cfg.and_then(|c| c.api_key_env.as_deref()),
            |name| self.resolve_oauth_store_api_key(name),
        )
    }

    fn resolve_runtime_base_url(
        &self,
        provider: &str,
        route_base_url: Option<&str>,
    ) -> Option<String> {
        if let Some(b) = route_base_url.map(str::trim).filter(|s| !s.is_empty()) {
            return Some(b.to_string());
        }
        self.runtime_provider_config(provider)
            .and_then(|c| c.base_url.as_ref())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| crate::provider_profiles::provider_base_url_from_env(provider))
            .or_else(|| {
                // Only routes the shared default table leaves out, and Kimi,
                // whose key picks the host in `resolve_kimi_runtime_base_url_for_key`.
                if provider == "copilot-acp" {
                    std::env::var("COPILOT_ACP_BASE_URL")
                        .ok()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .or_else(|| Some("acp://copilot".to_string()))
                } else if provider == "qwen-oauth" {
                    Some("https://dashscope.aliyuncs.com/compatible-mode/v1".to_string())
                } else if matches!(
                    provider,
                    "bedrock" | "aws" | "aws-bedrock" | "amazon-bedrock" | "amazon"
                ) {
                    Some(bedrock_runtime_base_url(&resolve_bedrock_region()))
                } else if matches!(provider, "kimi" | "moonshot" | "kimi-coding") {
                    Some(crate::provider_profiles::KIMI_LEGACY_BASE_URL.to_string())
                } else {
                    // The primary provider builder's lookup: alias, then canonical name.
                    let normalized =
                        crate::provider_profiles::normalize_runtime_provider_name(provider);
                    crate::provider_profiles::provider_default_base_url(provider)
                        .or_else(|| {
                            crate::provider_profiles::provider_default_base_url(&normalized)
                        })
                        .map(str::to_string)
                }
            })
    }

    fn has_explicit_runtime_base_url(&self, provider: &str, route_base_url: Option<&str>) -> bool {
        if route_base_url
            .map(str::trim)
            .is_some_and(|value| !value.is_empty())
        {
            return true;
        }
        if self
            .runtime_provider_config(provider)
            .and_then(|c| c.base_url.as_deref())
            .map(str::trim)
            .is_some_and(|value| !value.is_empty())
        {
            return true;
        }
        if matches!(provider, "kimi" | "moonshot" | "kimi-coding") {
            return std::env::var("KIMI_BASE_URL")
                .ok()
                .map(|value| value.trim().to_string())
                .is_some_and(|value| !value.is_empty());
        }
        false
    }

    fn resolve_kimi_runtime_base_url_for_key(
        &self,
        provider: &str,
        route_base_url: Option<&str>,
        api_key: &str,
        base_url: Option<String>,
    ) -> Option<String> {
        if !matches!(provider, "kimi" | "moonshot" | "kimi-coding") {
            return base_url;
        }
        if self.has_explicit_runtime_base_url(provider, route_base_url) {
            return base_url;
        }
        if api_key.trim().starts_with("sk-kimi-") {
            Some(crate::provider_profiles::KIMI_CODE_BASE_URL.to_string())
        } else {
            base_url.or_else(|| Some(crate::provider_profiles::KIMI_LEGACY_BASE_URL.to_string()))
        }
    }

    fn resolve_runtime_request_timeout_seconds(&self, provider: &str) -> Option<f64> {
        self.runtime_provider_config(provider)
            .and_then(|c| c.request_timeout_seconds)
            .or_else(|| {
                let alias = match provider {
                    "codex" => "openai-codex",
                    "openai-codex" => "codex",
                    "qwen" => "qwen-oauth",
                    "qwen-oauth" => "qwen",
                    "kimi" => "moonshot",
                    "moonshot" => "kimi",
                    _ => return None,
                };
                self.config
                    .runtime_providers
                    .get(alias)
                    .and_then(|c| c.request_timeout_seconds)
            })
    }

    /// The `tokens.json` entry that holds `provider`'s OAuth credential.
    fn oauth_store_provider_key(provider: &str) -> Option<&'static str> {
        Some(match provider {
            "openai" => "openai",
            "openai-codex" | "codex" => "openai-codex",
            "nous" => "nous",
            "qwen-oauth" => "qwen-oauth",
            "anthropic" | "claude" | "claude-code" => "anthropic",
            "google-gemini-cli" | "gemini-cli" | "gemini-oauth" => "google-gemini-cli",
            _ => return None,
        })
    }

    fn resolve_oauth_store_api_key(&self, provider: &str) -> Option<String> {
        let provider_key = Self::oauth_store_provider_key(provider)?;
        let path = std::fs::canonicalize(self.auth_tokens_path()).ok()?;
        let raw = hermes_config::managed_gateway::auth::read_store_text(&path).ok()?;
        let entries = Self::oauth_store_entries(&path, &raw)?;
        let cred = entries.get(provider_key)?;
        if cred.access_token.trim().is_empty() {
            return None;
        }
        if cred
            .expires_at
            .map(|exp| exp <= Timestamp::now())
            .unwrap_or(false)
        {
            return None;
        }
        Some(cred.access_token.clone())
    }

    fn oauth_refresher(&self) -> OAuthRefresher {
        OAuthRefresher {
            tokens_path: self.auth_tokens_path(),
            runtime_providers: self.config.runtime_providers.clone(),
            oauth_refresh_backoff: self.oauth_refresh_backoff.clone(),
        }
    }

    async fn refresh_oauth_store_tokens_if_needed(&self) {
        self.oauth_refresher()
            .refresh_oauth_store_tokens_if_needed()
            .await;
    }

    async fn refresh_oauth_store_after_unauthorized(
        &self,
        provider_name: &str,
        provider: &dyn LlmProvider,
        sent: Option<&str>,
    ) -> OAuthUnauthorizedAction {
        self.oauth_refresher()
            .refresh_oauth_store_after_unauthorized(provider_name, provider, sent)
            .await
    }
}

/// Outcome of handling a 401 against the OAuth token store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OAuthUnauthorizedAction {
    /// No replacement credential was available; keep the 401.
    None,
    /// Adopted an already-stored newer credential without exchanging a refresh token.
    Adopted,
    /// Exchanged the refresh token for a freshly minted credential.
    Refreshed,
}

/// Bounds 401 recovery to at most one adoption of another process's token and
/// one refresh-token exchange, so a revoked adopted token still gets a refresh
/// without risking a retry loop.
#[derive(Default)]
pub(crate) struct OAuthUnauthorizedRetry {
    adopted: bool,
    refreshed: bool,
}

impl OAuthUnauthorizedRetry {
    pub(crate) fn can_attempt(&self) -> bool {
        !self.refreshed
    }

    pub(crate) fn record(&mut self, action: OAuthUnauthorizedAction) -> bool {
        match action {
            OAuthUnauthorizedAction::Refreshed => {
                self.refreshed = true;
                true
            }
            OAuthUnauthorizedAction::Adopted if !self.adopted => {
                self.adopted = true;
                true
            }
            OAuthUnauthorizedAction::Adopted | OAuthUnauthorizedAction::None => false,
        }
    }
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
        self.refresh_oauth_store_entry(store, provider_key, current).await;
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

    async fn try_refresh_oauth_store_after_unauthorized(
        &self,
        provider_name: &str,
        provider: &dyn LlmProvider,
        sent: Option<&str>,
    ) -> Option<OAuthUnauthorizedAction> {
        provider.credential_from_oauth_store().then_some(())?;
        let sent = sent.filter(|key| !key.trim().is_empty())?;
        let provider_key = AgentLoop::oauth_store_provider_key(provider_name)?;
        let store = self.lock_oauth_store().await?;
        let entries = AgentLoop::read_oauth_store(&store.path).await?;
        let current = entries
            .get(provider_key)
            .filter(|cred| !cred.access_token.trim().is_empty())?;
        if current.access_token != sent {
            if let Some(action) =
                Self::adopt_stored_oauth_token(&store.path, provider_key, provider, current, sent)
            {
                return Some(action);
            }
        }
        self.can_attempt_oauth_refresh(provider_key).then_some(())?;
        let access_token = self
            .refresh_oauth_store_entry(&store, provider_key, current)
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
}

impl AgentLoop {
    /// `tokens.json` as it is now, with any credential exchanged but not
    /// written in place of its entry.
    async fn read_oauth_store(path: &Path) -> Option<HashMap<String, OAuthStoreCredential>> {
        let read_path = path.to_path_buf();
        let raw = tokio::task::spawn_blocking(move || {
            hermes_config::managed_gateway::auth::read_store_text(&read_path)
        })
        .await
        .ok()?
        .ok()?;
        Self::oauth_store_entries(path, &raw)
    }

    fn oauth_token_digest(token: &str) -> [u8; 32] {
        crate::provider_profiles::oauth_token_fingerprint(token)
    }

    pub(crate) fn record_store_issued_oauth_token_for_provider(
        path: &Path,
        provider: &str,
        token: &str,
    ) {
        if let Some(provider_key) = Self::oauth_store_provider_key(provider) {
            Self::record_store_issued_oauth_token(path, provider_key, token);
        }
    }

    fn record_store_issued_oauth_token(path: &Path, key: &str, token: &str) {
        if token.trim().is_empty() {
            return;
        }
        let mut issued = STORE_ISSUED_OAUTH_TOKENS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        issued
            .entry((path.to_path_buf(), key.to_string()))
            .or_default()
            .insert(Self::oauth_token_digest(token));
    }

    /// `raw`, read from the store at `path`, parsed with each kept credential
    /// in place of its entry. Each access token's digest is remembered as one
    /// this store issued.
    fn oauth_store_entries(
        path: &Path,
        raw: &str,
    ) -> Option<HashMap<String, OAuthStoreCredential>> {
        let mut entries = Self::parse_oauth_store(raw)?;
        Self::overlay_unsaved_oauth_credentials(path, &mut entries);
        let mut issued = STORE_ISSUED_OAUTH_TOKENS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (key, credential) in &entries {
            if !credential.access_token.trim().is_empty() {
                issued
                    .entry((path.to_path_buf(), key.clone()))
                    .or_default()
                    .insert(Self::oauth_token_digest(&credential.access_token));
            }
        }
        Some(entries)
    }

    /// Whether `token` was read from or minted for the store at `path` as `key`'s.
    fn store_issued_oauth_token(path: &Path, key: &str, token: &str) -> bool {
        let entry = (path.to_path_buf(), key.to_string());
        let digest = Self::oauth_token_digest(token);
        let issued = STORE_ISSUED_OAUTH_TOKENS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        issued
            .get(&entry)
            .is_some_and(|digests| digests.contains(&digest))
    }

    /// `tokens.json` parsed, with every token in it registered for
    /// exact-value masking, so a token shows up masked in tool output.
    fn parse_oauth_store(raw: &str) -> Option<HashMap<String, OAuthStoreCredential>> {
        let value: serde_json::Value = serde_json::from_str(raw).ok()?;
        hermes_core::secret_values::register_credential_json("auth.tokens", &value);
        serde_json::from_value(value).ok()
    }

    /// Puts each kept credential for the store at `path` in place of its
    /// entry, unless another writer changed or removed that entry since the
    /// exchange: then the kept one is dropped.
    fn overlay_unsaved_oauth_credentials(
        path: &Path,
        entries: &mut HashMap<String, OAuthStoreCredential>,
    ) {
        let same = |a: &OAuthStoreCredential, b: &OAuthStoreCredential| {
            a.access_token == b.access_token && a.refresh_token == b.refresh_token
        };
        if let Ok(mut unsaved) = UNSAVED_OAUTH_CREDENTIALS.lock() {
            unsaved.retain(|(store, key), (replaced, kept)| {
                store != path
                    || entries
                        .get(key)
                        .is_some_and(|stored| same(stored, replaced) || same(stored, kept))
            });
            entries.extend(
                unsaved
                    .iter()
                    .filter(|((store, _), _)| store == path)
                    .map(|((_, key), (_, kept))| (key.clone(), kept.clone())),
            );
        }
    }

    /// Writes the unsaved credentials into `tokens.json`, read afresh so that
    /// another writer's entries survive, and forgets those it wrote.
    async fn store_unsaved_oauth_credentials(store: &LockedOAuthStore) {
        let path = store.path.as_path();
        let pending: Vec<String> = match UNSAVED_OAUTH_CREDENTIALS.lock() {
            Ok(unsaved) => unsaved
                .keys()
                .filter(|(store, _)| store == path)
                .map(|(_, key)| key.clone())
                .collect(),
            Err(_) => return,
        };
        if pending.is_empty() {
            return;
        }
        let stored = match Self::read_oauth_store(path).await {
            Some(entries) => match serde_json::to_vec_pretty(&entries) {
                Ok(content) => write_file_private(path, &content).await.map(|()| entries),
                Err(e) => Err(AgentError::Config(e.to_string())),
            },
            None => Err(AgentError::Io(format!("{} is unreadable", path.display()))),
        };
        match stored {
            Ok(entries) => {
                if let Ok(mut unsaved) = UNSAVED_OAUTH_CREDENTIALS.lock() {
                    // Keep any exchanged since the read.
                    for key in pending {
                        let written = entries.get(&key).map(|c| (&c.access_token, &c.refresh_token));
                        let slot = (path.to_path_buf(), key);
                        if unsaved.get(&slot).map(|(_, c)| (&c.access_token, &c.refresh_token))
                            == written
                        {
                            unsaved.remove(&slot);
                        }
                    }
                }
            }
            Err(e) => tracing::error!(
                providers = ?pending,
                error = %e,
                "refreshed oauth tokens could not be stored; kept in memory and retried each turn"
            ),
        }
    }
}

impl OAuthRefresher {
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
        if let Ok(mut unsaved) = UNSAVED_OAUTH_CREDENTIALS.lock() {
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
        Some(access_token)
    }

    fn oauth_refresh_config(&self, provider_key: &str) -> Option<(String, String)> {
        // Preferred source: unified provider config centre (runtime_providers).
        let cfg_token_url = self
            .runtime_providers
            .get(provider_key)
            .and_then(|c| c.oauth_token_url.as_deref())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let cfg_client_id = self
            .runtime_providers
            .get(provider_key)
            .and_then(|c| c.oauth_client_id.as_deref())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        // Env fallback — keeps previous behavior working when config centre is empty.
        let (token_url_env, client_id_env) = match provider_key {
            "openai" => (
                "HERMES_OPENAI_OAUTH_TOKEN_URL",
                "HERMES_OPENAI_OAUTH_CLIENT_ID",
            ),
            "openai-codex" => (
                "HERMES_OPENAI_CODEX_OAUTH_TOKEN_URL",
                "HERMES_OPENAI_CODEX_OAUTH_CLIENT_ID",
            ),
            "nous" => ("HERMES_NOUS_OAUTH_TOKEN_URL", "HERMES_NOUS_OAUTH_CLIENT_ID"),
            "qwen-oauth" => ("HERMES_QWEN_OAUTH_TOKEN_URL", "HERMES_QWEN_OAUTH_CLIENT_ID"),
            "anthropic" => (
                "HERMES_ANTHROPIC_OAUTH_TOKEN_URL",
                "HERMES_ANTHROPIC_OAUTH_CLIENT_ID",
            ),
            _ => return cfg_token_url.zip(cfg_client_id),
        };
        let token_url = cfg_token_url
            .or_else(|| {
                std::env::var(token_url_env)
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| match provider_key {
                "openai" => std::env::var("HERMES_OPENAI_CODEX_OAUTH_TOKEN_URL")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .or_else(|| Some("https://auth.openai.com/oauth/token".to_string())),
                "nous" => std::env::var("NOUS_PORTAL_BASE_URL")
                    .ok()
                    .map(|s| s.trim().trim_end_matches('/').to_string())
                    .filter(|s| !s.is_empty())
                    .map(|base| format!("{base}/api/oauth/token"))
                    .or_else(|| {
                        Some("https://portal.nousresearch.com/api/oauth/token".to_string())
                    }),
                "anthropic" => Some("https://console.anthropic.com/v1/oauth/token".to_string()),
                _ => None,
            })?;
        let client_id = cfg_client_id
            .or_else(|| {
                std::env::var(client_id_env)
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| match provider_key {
                "openai" => std::env::var("HERMES_OPENAI_CODEX_OAUTH_CLIENT_ID")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .or_else(|| Some("app_EMoamEEZ73f0CkXaXp7hrann".to_string())),
                "nous" => std::env::var("NOUS_CLIENT_ID")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .or_else(|| Some("hermes-cli".to_string())),
                "anthropic" => Some("9d1c250a-e61b-44d9-88ed-5944d1962f5e".to_string()),
                _ => None,
            })?;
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

impl AgentLoop {
    fn auth_tokens_path(&self) -> PathBuf {
        let hermes_home = crate::context::resolve_hermes_home(self.config.hermes_home.as_deref());
        hermes_home.join("auth").join("tokens.json")
    }

    fn objective_runtime_ledger_path(&self) -> PathBuf {
        let hermes_home = crate::context::resolve_hermes_home(self.config.hermes_home.as_deref());
        hermes_home
            .join("alpha")
            .join("objective_runtime_ledger.jsonl")
    }

    fn objective_eval_trend_path(&self) -> PathBuf {
        let hermes_home = crate::context::resolve_hermes_home(self.config.hermes_home.as_deref());
        hermes_home.join("alpha").join("objective_eval_trend.json")
    }

    fn append_objective_eval_sample(
        &self,
        objective_id: &str,
        objective_state: &str,
        note: &str,
    ) -> Result<(), AgentError> {
        let path = self.objective_eval_trend_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                AgentError::Io(format!("create {} failed: {}", parent.display(), e))
            })?;
        }
        let mut root: serde_json::Value = if path.exists() {
            std::fs::read_to_string(&path)
                .ok()
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
                .unwrap_or_else(
                    || serde_json::json!({"updated_at": hermes_core::time::now_rfc3339(), "samples": []}),
                )
        } else {
            serde_json::json!({"updated_at": hermes_core::time::now_rfc3339(), "samples": []})
        };
        let Some(samples) = root.get_mut("samples").and_then(|v| v.as_array_mut()) else {
            root = serde_json::json!({"updated_at": hermes_core::time::now_rfc3339(), "samples": []});
            let samples = root
                .get_mut("samples")
                .and_then(|v| v.as_array_mut())
                .ok_or_else(|| {
                    AgentError::Config("objective_eval_trend samples field missing".to_string())
                })?;
            samples.push(serde_json::json!({
                "recorded_at": hermes_core::time::now_rfc3339(),
                "objective_id": objective_id,
                "objective_state": objective_state,
                "score": objective_eval_score(objective_state),
                "note": note,
            }));
            root["updated_at"] = serde_json::json!(hermes_core::time::now_rfc3339());
            let payload = serde_json::to_string_pretty(&root).unwrap_or_else(|_| "{}".to_string());
            std::fs::write(&path, payload)
                .map_err(|e| AgentError::Io(format!("write {} failed: {}", path.display(), e)))?;
            return Ok(());
        };
        samples.push(serde_json::json!({
            "recorded_at": hermes_core::time::now_rfc3339(),
            "objective_id": objective_id,
            "objective_state": objective_state,
            "score": objective_eval_score(objective_state),
            "note": note,
        }));
        if samples.len() > 512 {
            let drain = samples.len().saturating_sub(512);
            samples.drain(0..drain);
        }
        root["updated_at"] = serde_json::json!(hermes_core::time::now_rfc3339());
        let payload = serde_json::to_string_pretty(&root).unwrap_or_else(|_| "{}".to_string());
        std::fs::write(&path, payload)
            .map_err(|e| AgentError::Io(format!("write {} failed: {}", path.display(), e)))?;
        Ok(())
    }

    fn append_objective_runtime_ledger(
        &self,
        messages: &[Message],
        assistant_text: &str,
        total_turns: u32,
    ) -> Result<(), AgentError> {
        let Some(objective) = extract_session_objective(messages) else {
            return Ok(());
        };
        if objective.trim().is_empty() {
            return Ok(());
        }
        let objective_id = short_sha256_hex(&format!("objective:{}", objective))
            .chars()
            .take(12)
            .collect::<String>();
        let objective_state = extract_objective_state_marker(assistant_text);
        let evidence_files = extract_marker_values(assistant_text, "path=", 12);
        let evidence_commands = extract_marker_values(assistant_text, "cmd=", 12);
        let decision = if objective_state == "advancing" {
            "promote"
        } else if objective_state == "regressing" {
            "investigate"
        } else if objective_state == "unproven" {
            "collect-more-evidence"
        } else {
            "monitor"
        };
        let entry = serde_json::json!({
            "recorded_at": hermes_core::time::now_rfc3339(),
            "objective_id": format!("obj-{}", objective_id),
            "objective_state": objective_state,
            "decision": decision,
            "turns": total_turns,
            "evidence_files": evidence_files,
            "evidence_commands": evidence_commands,
        });
        let path = self.objective_runtime_ledger_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                AgentError::Io(format!("create {} failed: {}", parent.display(), e))
            })?;
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| AgentError::Io(format!("open {} failed: {}", path.display(), e)))?;
        writeln!(file, "{}", entry)
            .map_err(|e| AgentError::Io(format!("append {} failed: {}", path.display(), e)))?;
        self.append_objective_eval_sample(
            &format!("obj-{}", objective_id),
            &objective_state,
            &format!("decision={decision} turns={total_turns}"),
        )?;
        Ok(())
    }

    fn resolve_runtime_command_args(
        &self,
        provider: Option<&str>,
    ) -> (Option<String>, Vec<String>) {
        let mut command = self
            .config
            .acp_command
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let mut args: Vec<String> = self
            .config
            .acp_args
            .iter()
            .map(|a| a.trim().to_string())
            .filter(|a| !a.is_empty())
            .collect();

        if let Some(provider) = provider {
            if let Some(cfg) = self.runtime_provider_config(provider) {
                if let Some(cmd) = cfg
                    .command
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    command = Some(cmd.to_string());
                }
                if !cfg.args.is_empty() {
                    args = cfg
                        .args
                        .iter()
                        .map(|a| a.trim().to_string())
                        .filter(|a| !a.is_empty())
                        .collect();
                }
            }
            if provider == "copilot-acp" {
                if command.is_none() {
                    command = std::env::var("HERMES_COPILOT_ACP_COMMAND")
                        .ok()
                        .or_else(|| std::env::var("COPILOT_CLI_PATH").ok())
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .or_else(|| Some("copilot".to_string()));
                }
                if args.is_empty() {
                    args = std::env::var("HERMES_COPILOT_ACP_ARGS")
                        .ok()
                        .and_then(|raw| shlex::split(raw.trim()))
                        .filter(|v| !v.is_empty())
                        .unwrap_or_else(|| vec!["--acp".to_string(), "--stdio".to_string()]);
                }
                if let Some(cmd) = command.as_deref() {
                    if let Ok(resolved) = which::which(cmd) {
                        command = Some(resolved.to_string_lossy().to_string());
                    }
                }
            }
        }
        (command, args)
    }

    #[allow(clippy::too_many_arguments)] // Keep endpoint, auth precedence and route overrides explicit.
    pub(crate) fn build_runtime_provider(
        &self,
        provider: &str,
        model_name: &str,
        route_base_url: Option<&str>,
        api_key_env_override: Option<&str>,
        explicit_api_key: Option<&str>,
        api_mode: Option<&ApiMode>,
        credential_pool: Option<&Arc<CredentialPool>>,
    ) -> Result<Arc<dyn LlmProvider>, AgentError> {
        if hermes_core::providers::canonical_provider_id(provider)
            == crate::vertex::VERTEX_PROVIDER_ID
        {
            // Vertex mints its own OAuth2 token and base URL per request; a
            // static key or routed base URL never applies.
            let model = crate::model_normalize::normalize_model_for_provider(model_name, provider);
            return Ok(Arc::new(
                crate::vertex::VertexProvider::new(model).with_optional_request_timeout_seconds(
                    self.resolve_runtime_request_timeout_seconds(provider),
                ),
            ));
        }
        let base_url = self.resolve_runtime_base_url(provider, route_base_url);
        let (api_key, from_oauth_store) = match self.resolve_runtime_api_key_with_source(
            provider,
            api_key_env_override,
            explicit_api_key,
        ) {
                Some(pair) => pair,
                None if runtime_provider_allows_no_api_key(provider, base_url.as_deref()) => {
                    ("local-no-key".to_string(), false)
                }
                None => {
                    return Err(AgentError::Config(format!(
                        "No API key configured for runtime-routed provider '{}'",
                        provider
                    )))
                }
            };
        let base_url = self.resolve_kimi_runtime_base_url_for_key(
            provider,
            route_base_url,
            &api_key,
            base_url,
        );
        let request_timeout_seconds = self.resolve_runtime_request_timeout_seconds(provider);
        let use_openai_pro_backend = matches!(provider, "openai-codex" | "codex")
            || (provider == "openai" && is_codex_chatgpt_token(&api_key));
        let mode = if use_openai_pro_backend {
            &ApiMode::CodexResponses
        } else {
            api_mode.unwrap_or(&self.config.api_mode)
        };
        let normalized_model_name =
            crate::model_normalize::normalize_model_for_provider(model_name, provider);
        let wire_model_name =
            Self::runtime_wire_model_for_provider(provider, normalized_model_name.as_str());
        let model_name = wire_model_name.as_str();

        let provider_obj: Arc<dyn LlmProvider> = match provider {
            "openai" | "codex" | "openai-codex" => {
                if matches!(mode, ApiMode::CodexResponses) {
                    let mut p = if use_openai_pro_backend {
                        CodexProvider::openai_pro(&api_key, model_name)
                    } else {
                        CodexProvider::new(&api_key).with_model(model_name)
                    }
                    .with_oauth_store_credential(from_oauth_store)
                    .with_optional_request_timeout_seconds(request_timeout_seconds);
                    if let Some(ref url) = base_url {
                        p = p.with_base_url(url.clone());
                    }
                    if let Some(pool) = credential_pool {
                        p = p.with_credential_pool(pool.clone());
                    }
                    Arc::new(p)
                } else {
                    let mut p = OpenAiProvider::new(&api_key)
                        .with_model(model_name)
                        .with_optional_request_timeout_seconds(request_timeout_seconds);
                    if let Some(url) = base_url {
                        p = p.with_base_url(url);
                    }
                    if let Some(pool) = credential_pool {
                        p = p.with_credential_pool(pool.clone());
                    }
                    Arc::new(p)
                }
            }
            "anthropic" => {
                let mut p = AnthropicProvider::new(&api_key)
                    .with_oauth_store_credential(from_oauth_store)
                    .with_model(model_name)
                    .with_optional_request_timeout_seconds(request_timeout_seconds);
                if let Some(url) = base_url {
                    p = p.with_base_url(url);
                }
                if let Some(pool) = credential_pool {
                    p = p.with_credential_pool(pool.clone());
                }
                Arc::new(p)
            }
            "openrouter" => {
                let mut p = OpenRouterProvider::new(&api_key)
                    .with_model(model_name)
                    .with_optional_request_timeout_seconds(request_timeout_seconds);
                if let Some(pool) = credential_pool {
                    p = p.with_credential_pool(pool.clone());
                }
                Arc::new(p)
            }
            "qwen" | "qwen-oauth" => {
                let mut p = QwenProvider::new(&api_key)
                    .with_model(model_name)
                    .with_optional_request_timeout_seconds(request_timeout_seconds);
                if let Some(url) = base_url {
                    p = p.with_base_url(url);
                }
                Arc::new(p)
            }
            "kimi" | "moonshot" | "kimi-coding" => {
                let mut p = KimiProvider::new(&api_key)
                    .with_model(model_name)
                    .with_optional_request_timeout_seconds(request_timeout_seconds);
                if let Some(url) = base_url {
                    p = p.with_base_url(url);
                }
                Arc::new(p)
            }
            "minimax" => {
                let mut p = MiniMaxProvider::new(&api_key)
                    .with_model(model_name)
                    .with_optional_request_timeout_seconds(request_timeout_seconds);
                if let Some(url) = base_url {
                    p = p.with_base_url(url);
                }
                Arc::new(p)
            }
            "stepfun" => {
                let url =
                    base_url.unwrap_or_else(|| "https://api.stepfun.ai/step_plan/v1".to_string());
                Arc::new(
                    GenericProvider::new(url, &api_key, model_name)
                        .with_optional_request_timeout_seconds(request_timeout_seconds)
                        .with_provider_profile(provider),
                )
            }
            "nous" | "nous-api" | "nous_api" | "nousapi" | "nous-portal-api" => {
                let mut p = NousProvider::new(&api_key)
                    .with_model(model_name)
                    .with_optional_request_timeout_seconds(request_timeout_seconds);
                if let Some(url) = base_url {
                    p = p.with_base_url(url);
                }
                Arc::new(p)
            }
            "bedrock" | "aws" | "aws-bedrock" | "amazon-bedrock" | "amazon" => {
                let mut p = BedrockProvider::new()
                    .with_region(resolve_bedrock_region())
                    .with_model(model_name);
                if let Some(url) = base_url {
                    p = p.with_base_url(url);
                }
                Arc::new(p)
            }
            "copilot" | "copilot-acp" => {
                let p = CopilotProvider::new(
                    base_url.unwrap_or_else(|| "https://api.githubcopilot.com".to_string()),
                    &api_key,
                )
                .with_model(model_name)
                .with_optional_request_timeout_seconds(request_timeout_seconds);
                Arc::new(if provider == "copilot" { p.with_model_catalog() } else { p })
            }
            _ => {
                let url = base_url.unwrap_or_else(|| "https://api.openai.com/v1".to_string());
                let mut g = GenericProvider::new(url, &api_key, model_name)
                    .with_optional_request_timeout_seconds(request_timeout_seconds)
                    .with_provider_profile(provider);
                if let Some(pool) = credential_pool {
                    g = g.with_credential_pool(pool.clone());
                }
                Arc::new(g)
            }
        };
        Ok(provider_obj)
    }

    pub(crate) fn build_delegation_runtime_provider(
        &self,
        provider: &str,
        model_name: &str,
        route_base_url: Option<&str>,
        explicit_api_key: Option<&str>,
    ) -> Result<Arc<dyn LlmProvider>, AgentError> {
        let api_mode = self
            .runtime_provider_config(provider)
            .and_then(|cfg| cfg.api_mode.clone())
            .or_else(|| route_base_url.and_then(detect_api_mode_for_url));
        self.build_runtime_provider(
            provider,
            model_name,
            route_base_url,
            None,
            explicit_api_key,
            api_mode.as_ref(),
            self.primary_credential_pool
                .as_ref()
                .filter(|_| !Self::is_runtime_override(route_base_url, explicit_api_key)),
        )
    }

}
