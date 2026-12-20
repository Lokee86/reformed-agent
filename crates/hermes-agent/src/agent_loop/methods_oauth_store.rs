struct LockedOAuthStore {
    path: PathBuf,
    _file_lock: std::fs::File,
    _process_lock: tokio::sync::MutexGuard<'static, ()>,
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

impl AgentLoop {
    fn auth_tokens_path(&self) -> PathBuf {
        let hermes_home = crate::context::resolve_hermes_home(self.config.hermes_home.as_deref());
        hermes_home.join("auth").join("tokens.json")
    }

    /// The `tokens.json` entry that holds `provider`'s OAuth credential.
    fn oauth_store_provider_key(provider: &str) -> Option<&'static str> {
        crate::provider_profiles::canonical_store_provider_id(provider)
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
        let mut unsaved = UNSAVED_OAUTH_CREDENTIALS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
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

    /// Writes the unsaved credentials into `tokens.json`, read afresh so that
    /// another writer's entries survive, and forgets those it wrote.
    async fn store_unsaved_oauth_credentials(store: &LockedOAuthStore) {
        let path = store.path.as_path();
        let pending: Vec<String> = UNSAVED_OAUTH_CREDENTIALS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .filter(|(store, _)| store == path)
            .map(|(_, key)| key.clone())
            .collect();
        if pending.is_empty() {
            return;
        }
        let stored = match Self::read_oauth_store(path).await {
            Some(entries) => {
                let content = serde_json::to_vec_pretty(&entries)
                    .expect("OAuth store serialization is infallible");
                write_file_private(path, &content).await.map(|()| entries)
            }
            None => Err(AgentError::Io(format!("{} is unreadable", path.display()))),
        };
        match stored {
            Ok(entries) => Self::forget_written_unsaved_oauth_credentials(path, pending, &entries),
            Err(e) => tracing::error!(
                providers = ?pending,
                error = %e,
                "refreshed oauth tokens could not be stored; kept in memory and retried each turn"
            ),
        }
    }

    fn forget_written_unsaved_oauth_credentials(
        path: &Path,
        pending: Vec<String>,
        entries: &HashMap<String, OAuthStoreCredential>,
    ) {
        let mut unsaved = UNSAVED_OAUTH_CREDENTIALS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // Keep any exchanged since the read.
        for key in pending {
            let written = entries
                .get(&key)
                .map(|c| (&c.access_token, &c.refresh_token));
            let slot = (path.to_path_buf(), key);
            if unsaved
                .get(&slot)
                .map(|(_, c)| (&c.access_token, &c.refresh_token))
                == written
            {
                unsaved.remove(&slot);
            }
        }
    }
}
