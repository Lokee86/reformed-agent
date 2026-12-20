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
        let is_openai_codex_provider =
            matches!(provider.as_str(), "openai" | "codex" | "openai-codex")
                || matches!(canonical.as_str(), "openai" | "codex" | "openai-codex");
        if is_openai_codex_provider && is_openai_dynamic_model_alias(model) {
            OPENAI_CODEX_DYNAMIC_WIRE_MODEL.to_string()
        } else {
            model.trim().to_string()
        }
    }

    fn runtime_provider_config_direct(
        &self,
        provider: &str,
        canonical: &str,
        profile: Option<&str>,
    ) -> Option<&RuntimeProviderConfig> {
        let lower = provider.to_ascii_lowercase();
        self.config
            .runtime_providers
            .get(provider)
            .or_else(|| self.config.runtime_providers.get(lower.as_str()))
            .or_else(|| self.config.runtime_providers.get(canonical))
            .or_else(|| profile.and_then(|id| self.config.runtime_providers.get(id)))
    }

    fn runtime_provider_config_scan(
        &self,
        provider: &str,
        canonical: &str,
        profile: Option<&str>,
    ) -> Option<&RuntimeProviderConfig> {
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

    fn runtime_provider_config(&self, provider: &str) -> Option<&RuntimeProviderConfig> {
        let provider = provider.trim();
        if provider.is_empty() {
            return None;
        }
        let canonical = hermes_core::providers::canonical_provider_id(provider);
        let profile = crate::provider_profiles::canonical_provider_profile_id(provider);
        self.runtime_provider_config_direct(provider, canonical.as_str(), profile)
            .or_else(|| self.runtime_provider_config_scan(provider, canonical.as_str(), profile))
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

    fn resolve_runtime_api_key_for_policy(
        &self,
        provider: &str,
        api_key_env_override: Option<&str>,
        explicit_api_key: Option<&str>,
        credential_policy: delegation_origin::RuntimeCredentialPolicy,
    ) -> Option<(String, bool)> {
        match credential_policy {
            delegation_origin::RuntimeCredentialPolicy::AllowProviderFallback => self
                .resolve_runtime_api_key_with_source(
                    provider,
                    api_key_env_override,
                    explicit_api_key,
                ),
            delegation_origin::RuntimeCredentialPolicy::ExplicitOnly => explicit_api_key
                .map(str::trim)
                .filter(|key| !key.is_empty())
                .map(|key| (key.to_string(), false)),
        }
    }

    fn resolve_runtime_default_base_url(provider: &str) -> Option<String> {
        // Only routes the shared default table leaves out, and Kimi,
        // whose key picks the host in `resolve_kimi_runtime_base_url_for_key`.
        if provider == "copilot-acp" {
            return std::env::var("COPILOT_ACP_BASE_URL")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .or_else(|| Some("acp://copilot".to_string()));
        }
        if crate::provider_profiles::canonical_store_provider_id(provider) == Some("qwen-oauth") {
            return Some("https://dashscope.aliyuncs.com/compatible-mode/v1".to_string());
        }
        if matches!(
            provider,
            "bedrock" | "aws" | "aws-bedrock" | "amazon-bedrock" | "amazon"
        ) {
            return Some(bedrock_runtime_base_url(&resolve_bedrock_region()));
        }
        if delegation_origin::is_kimi_provider(provider) {
            return Some(crate::provider_profiles::KIMI_LEGACY_BASE_URL.to_string());
        }
        // The primary provider builder's lookup: alias, then canonical name.
        let normalized = crate::provider_profiles::normalize_runtime_provider_name(provider);
        crate::provider_profiles::provider_default_base_url(provider)
            .or_else(|| crate::provider_profiles::provider_default_base_url(&normalized))
            .map(str::to_string)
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
            .or_else(|| Self::resolve_runtime_default_base_url(provider))
    }

    fn resolve_provider_baseline_url(&self, provider: &str) -> Option<String> {
        if Self::runtime_provider_dispatch_target(provider) == "openrouter" {
            return Some(delegation_origin::OPENROUTER_DEFAULT_BASE_URL.to_string());
        }
        if let Some(configured) = self
            .runtime_provider_config(provider)
            .and_then(|cfg| cfg.base_url.as_deref())
            .map(str::trim)
            .filter(|url| !url.is_empty())
        {
            return Some(configured.to_string());
        }
        if let Some(env_url) = crate::provider_profiles::provider_base_url_from_env(provider) {
            return Some(env_url);
        }
        let inherited_key = self
            .resolve_runtime_api_key_with_source(provider, None, None)
            .map(|(key, _)| key);
        delegation_origin::provider_effective_default_http_base_url(
            provider,
            inherited_key.as_deref(),
        )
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
        if delegation_origin::is_kimi_provider(provider) {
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
        if !delegation_origin::is_kimi_provider(provider) {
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

    fn runtime_provider_dispatch_target(provider: &str) -> &str {
        crate::provider_profiles::canonical_store_provider_id(provider).unwrap_or(provider)
    }

    fn runtime_provider_allows_no_api_key_for_policy(
        provider: &str,
        base_url: Option<&str>,
        credential_policy: delegation_origin::RuntimeCredentialPolicy,
    ) -> bool {
        match credential_policy {
            delegation_origin::RuntimeCredentialPolicy::AllowProviderFallback => {
                runtime_provider_allows_no_api_key(provider, base_url)
            }
            delegation_origin::RuntimeCredentialPolicy::ExplicitOnly => base_url
                .and_then(|url| delegation_origin::parse_http_origin(url).ok())
                .is_some_and(|origin| origin.is_local_or_private()),
        }
    }

    fn resolve_runtime_provider_key_pair(
        &self,
        provider: &str,
        base_url: Option<&str>,
        api_key_env_override: Option<&str>,
        explicit_api_key: Option<&str>,
        credential_policy: delegation_origin::RuntimeCredentialPolicy,
    ) -> Result<(String, bool), AgentError> {
        match self.resolve_runtime_api_key_for_policy(
            provider,
            api_key_env_override,
            explicit_api_key,
            credential_policy,
        ) {
            Some(pair) => Ok(pair),
            None if Self::runtime_provider_allows_no_api_key_for_policy(
                provider,
                base_url,
                credential_policy,
            ) =>
            {
                Ok(("local-no-key".to_string(), false))
            }
            None => Err(delegation_origin::missing_runtime_api_key_error(
                provider,
                credential_policy,
            )),
        }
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
        self.build_runtime_provider_with_policy(RuntimeProviderBuildRequest {
            provider,
            model_name,
            route_base_url,
            api_key_env_override,
            explicit_api_key,
            api_mode,
            credential_pool,
            credential_policy: delegation_origin::RuntimeCredentialPolicy::AllowProviderFallback,
        })
    }

    fn build_vertex_runtime_provider(&self, provider: &str, model_name: &str) -> Arc<dyn LlmProvider> {
        // Vertex mints its own OAuth2 token and base URL per request; a
        // static key or routed base URL never applies.
        let model = crate::model_normalize::normalize_model_for_provider(model_name, provider);
        Arc::new(
            crate::vertex::VertexProvider::new(model).with_optional_request_timeout_seconds(
                self.resolve_runtime_request_timeout_seconds(provider),
            ),
        )
    }

    fn build_runtime_provider_with_policy(
        &self,
        req: RuntimeProviderBuildRequest<'_>,
    ) -> Result<Arc<dyn LlmProvider>, AgentError> {
        if delegation_origin::is_vertex_provider(req.provider) {
            return Ok(self.build_vertex_runtime_provider(req.provider, req.model_name));
        }
        let base_url = self.resolve_runtime_base_url(req.provider, req.route_base_url);
        let (api_key, from_oauth_store) = self.resolve_runtime_provider_key_pair(
            req.provider,
            base_url.as_deref(),
            req.api_key_env_override,
            req.explicit_api_key,
            req.credential_policy,
        )?;
        let base_url = self.resolve_kimi_runtime_base_url_for_key(
            req.provider,
            req.route_base_url,
            &api_key,
            base_url,
        );
        let dispatch_provider = Self::runtime_provider_dispatch_target(req.provider);
        let use_openai_pro_backend = dispatch_provider == "openai-codex"
            || (dispatch_provider == "openai" && is_codex_chatgpt_token(&api_key));
        let mode = if use_openai_pro_backend {
            &ApiMode::CodexResponses
        } else {
            req.api_mode.unwrap_or(&self.config.api_mode)
        };
        let normalized =
            crate::model_normalize::normalize_model_for_provider(req.model_name, req.provider);
        let wire_model = Self::runtime_wire_model_for_provider(req.provider, normalized.as_str());
        Ok(dispatch_runtime_provider(RuntimeProviderDispatchInput {
            provider: req.provider,
            dispatch_provider,
            model_name: wire_model.as_str(),
            api_key: api_key.as_str(),
            from_oauth_store,
            base_url,
            request_timeout_seconds: self.resolve_runtime_request_timeout_seconds(req.provider),
            mode,
            use_openai_pro_backend,
            credential_pool: req.credential_pool,
            credential_policy: req.credential_policy,
        }))
    }

    pub(crate) fn build_delegation_runtime_provider(
        &self,
        provider: &str,
        model_name: &str,
        route_base_url: Option<&str>,
        explicit_api_key: Option<&str>,
    ) -> Result<Arc<dyn LlmProvider>, AgentError> {
        let baseline_url = self.resolve_provider_baseline_url(provider);
        let decision = delegation_origin::evaluate_delegation_origin(
            provider,
            baseline_url.as_deref(),
            route_base_url,
        )?;
        let credential_policy = delegation_origin::credential_policy_for_decision(decision);
        let api_mode = self
            .runtime_provider_config(provider)
            .and_then(|cfg| cfg.api_mode.clone())
            .or_else(|| route_base_url.and_then(detect_api_mode_for_url));
        let credential_pool = delegation_origin::select_delegation_credential_pool(
            self.primary_credential_pool.as_ref(),
            decision,
            explicit_api_key,
        );
        self.build_runtime_provider_with_policy(RuntimeProviderBuildRequest {
            provider,
            model_name,
            route_base_url,
            api_key_env_override: None,
            explicit_api_key,
            api_mode: api_mode.as_ref(),
            credential_pool,
            credential_policy,
        })
    }
}
