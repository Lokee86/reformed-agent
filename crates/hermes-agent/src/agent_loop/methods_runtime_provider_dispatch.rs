struct RuntimeProviderBuildRequest<'a> {
    provider: &'a str,
    model_name: &'a str,
    route_base_url: Option<&'a str>,
    api_key_env_override: Option<&'a str>,
    explicit_api_key: Option<&'a str>,
    api_mode: Option<&'a ApiMode>,
    credential_pool: Option<&'a Arc<CredentialPool>>,
    credential_policy: delegation_origin::RuntimeCredentialPolicy,
}

struct RuntimeProviderDispatchInput<'a> {
    provider: &'a str,
    dispatch_provider: &'a str,
    model_name: &'a str,
    api_key: &'a str,
    from_oauth_store: bool,
    base_url: Option<String>,
    request_timeout_seconds: Option<f64>,
    mode: &'a ApiMode,
    use_openai_pro_backend: bool,
    credential_pool: Option<&'a Arc<CredentialPool>>,
    credential_policy: delegation_origin::RuntimeCredentialPolicy,
}

fn build_openai_runtime_provider(input: RuntimeProviderDispatchInput<'_>) -> Arc<dyn LlmProvider> {
    if matches!(input.mode, ApiMode::CodexResponses) {
        let mut p = if input.use_openai_pro_backend {
            CodexProvider::openai_pro(input.api_key, input.model_name)
        } else {
            CodexProvider::new(input.api_key).with_model(input.model_name)
        }
        .with_oauth_store_credential(input.from_oauth_store)
        .with_optional_request_timeout_seconds(input.request_timeout_seconds);
        if let Some(ref url) = input.base_url {
            p = p.with_base_url(url.clone());
        }
        if let Some(pool) = input.credential_pool {
            p = p.with_credential_pool(pool.clone());
        }
        return Arc::new(p);
    }
    let mut p = OpenAiProvider::new(input.api_key)
        .with_model(input.model_name)
        .with_optional_request_timeout_seconds(input.request_timeout_seconds);
    if let Some(url) = input.base_url {
        p = p.with_base_url(url);
    }
    if let Some(pool) = input.credential_pool {
        p = p.with_credential_pool(pool.clone());
    }
    Arc::new(p)
}

fn build_anthropic_runtime_provider(
    input: RuntimeProviderDispatchInput<'_>,
) -> Arc<dyn LlmProvider> {
    let mut p = AnthropicProvider::new(input.api_key)
        .with_oauth_store_credential(input.from_oauth_store)
        .with_model(input.model_name)
        .with_optional_request_timeout_seconds(input.request_timeout_seconds);
    if let Some(url) = input.base_url {
        p = p.with_base_url(url);
    }
    if let Some(pool) = input.credential_pool {
        p = p.with_credential_pool(pool.clone());
    }
    Arc::new(p)
}

fn openrouter_dispatch_base_url(
    base_url: Option<String>,
    credential_policy: delegation_origin::RuntimeCredentialPolicy,
) -> Option<String> {
    base_url.filter(|url| {
        delegation_origin::allow_openrouter_base_url_override(url, credential_policy)
    })
}

fn build_openrouter_provider(input: RuntimeProviderDispatchInput<'_>) -> OpenRouterProvider {
    let mut p = OpenRouterProvider::new(input.api_key)
        .with_model(input.model_name)
        .with_optional_request_timeout_seconds(input.request_timeout_seconds);
    if let Some(url) = openrouter_dispatch_base_url(input.base_url, input.credential_policy) {
        p = p.with_base_url(url);
    }
    if let Some(pool) = input.credential_pool {
        p = p.with_credential_pool(pool.clone());
    }
    p
}

fn build_openrouter_runtime_provider(
    input: RuntimeProviderDispatchInput<'_>,
) -> Arc<dyn LlmProvider> {
    Arc::new(build_openrouter_provider(input))
}

fn build_regional_compat_runtime_provider(
    input: &RuntimeProviderDispatchInput<'_>,
) -> Option<Arc<dyn LlmProvider>> {
    let timeout = input.request_timeout_seconds;
    let url = input.base_url.clone();
    match input.dispatch_provider {
        "qwen" | "qwen-oauth" => {
            let mut p = QwenProvider::new(input.api_key)
                .with_model(input.model_name)
                .with_optional_request_timeout_seconds(timeout);
            if let Some(url) = url {
                p = p.with_base_url(url);
            }
            Some(Arc::new(p))
        }
        "kimi" | "moonshot" | "kimi-coding" => {
            let mut p = KimiProvider::new(input.api_key)
                .with_model(input.model_name)
                .with_optional_request_timeout_seconds(timeout);
            if let Some(url) = url {
                p = p.with_base_url(url);
            }
            Some(Arc::new(p))
        }
        "minimax" => {
            let mut p = MiniMaxProvider::new(input.api_key)
                .with_model(input.model_name)
                .with_optional_request_timeout_seconds(timeout);
            if let Some(url) = url {
                p = p.with_base_url(url);
            }
            Some(Arc::new(p))
        }
        _ => None,
    }
}

fn build_stepfun_or_nous_runtime_provider(
    input: &RuntimeProviderDispatchInput<'_>,
) -> Option<Arc<dyn LlmProvider>> {
    let timeout = input.request_timeout_seconds;
    let url = input.base_url.clone();
    match input.dispatch_provider {
        "stepfun" => {
            let url = url.unwrap_or_else(|| "https://api.stepfun.ai/step_plan/v1".to_string());
            Some(Arc::new(
                GenericProvider::new(url, input.api_key, input.model_name)
                    .with_optional_request_timeout_seconds(timeout)
                    .with_provider_profile(input.provider),
            ))
        }
        "nous" | "nous-api" | "nous_api" | "nousapi" | "nous-portal-api" => {
            let mut p = NousProvider::new(input.api_key)
                .with_model(input.model_name)
                .with_optional_request_timeout_seconds(timeout);
            if let Some(url) = url {
                p = p.with_base_url(url);
            }
            Some(Arc::new(p))
        }
        _ => None,
    }
}

fn build_platform_runtime_provider(
    input: &RuntimeProviderDispatchInput<'_>,
) -> Option<Arc<dyn LlmProvider>> {
    match input.dispatch_provider {
        "bedrock" | "aws" | "aws-bedrock" | "amazon-bedrock" | "amazon" => {
            let mut p = BedrockProvider::new()
                .with_region(resolve_bedrock_region())
                .with_model(input.model_name);
            if let Some(url) = input.base_url.clone() {
                p = p.with_base_url(url);
            }
            Some(Arc::new(p))
        }
        "copilot" | "copilot-acp" => {
            let url = input
                .base_url
                .clone()
                .unwrap_or_else(|| "https://api.githubcopilot.com".to_string());
            let p = CopilotProvider::new(url, input.api_key)
                .with_model(input.model_name)
                .with_optional_request_timeout_seconds(input.request_timeout_seconds);
            Some(Arc::new(if input.provider == "copilot" {
                p.with_model_catalog()
            } else {
                p
            }))
        }
        _ => None,
    }
}

fn build_generic_runtime_provider(input: RuntimeProviderDispatchInput<'_>) -> Arc<dyn LlmProvider> {
    let url = input
        .base_url
        .unwrap_or_else(|| "https://api.openai.com/v1".to_string());
    let mut g = GenericProvider::new(url, input.api_key, input.model_name)
        .with_optional_request_timeout_seconds(input.request_timeout_seconds)
        .with_provider_profile(input.provider);
    if let Some(pool) = input.credential_pool {
        g = g.with_credential_pool(pool.clone());
    }
    Arc::new(g)
}

fn dispatch_runtime_provider(input: RuntimeProviderDispatchInput<'_>) -> Arc<dyn LlmProvider> {
    match input.dispatch_provider {
        "openai" | "openai-codex" => build_openai_runtime_provider(input),
        "anthropic" => build_anthropic_runtime_provider(input),
        "openrouter" => build_openrouter_runtime_provider(input),
        _ => build_regional_compat_runtime_provider(&input)
            .or_else(|| build_stepfun_or_nous_runtime_provider(&input))
            .or_else(|| build_platform_runtime_provider(&input))
            .unwrap_or_else(|| build_generic_runtime_provider(input)),
    }
}

impl AgentLoop {
    fn apply_copilot_acp_command_defaults(command: &mut Option<String>, args: &mut Vec<String>) {
        if command.is_none() {
            *command = std::env::var("HERMES_COPILOT_ACP_COMMAND")
                .ok()
                .or_else(|| std::env::var("COPILOT_CLI_PATH").ok())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .or_else(|| Some("copilot".to_string()));
        }
        if args.is_empty() {
            *args = std::env::var("HERMES_COPILOT_ACP_ARGS")
                .ok()
                .and_then(|raw| shlex::split(raw.trim()))
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| vec!["--acp".to_string(), "--stdio".to_string()]);
        }
        if let Some(resolved) = command.as_deref().and_then(|cmd| which::which(cmd).ok()) {
            *command = Some(resolved.to_string_lossy().to_string());
        }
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
                Self::apply_copilot_acp_command_defaults(&mut command, &mut args);
            }
        }
        (command, args)
    }
}
