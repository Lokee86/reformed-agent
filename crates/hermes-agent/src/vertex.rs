//! Google Vertex AI provider: Gemini through Vertex's OpenAI-compatible
//! endpoint.
//!
//! Vertex has no static API key: each request carries a short-lived OAuth2
//! access token minted from a service-account key or Application Default
//! Credentials (ADC) (see [`credentials`]). Tokens are cached per credential
//! source with per-source single-flight refresh, atomic rotation commit,
//! generation-scoped invalidation, and a single exact-401 retry before any
//! streamed output.

mod credentials;
mod http_client;
mod metadata;
mod single_flight;
mod validate;

#[cfg(test)]
mod concurrency_tests;
#[cfg(test)]
mod hardening_tests;
#[cfg(test)]
mod retry_reload_tests;
#[cfg(test)]
mod single_flight_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod validate_tests;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use futures::stream::BoxStream;
use futures::StreamExt;
use hermes_core::{AgentError, LlmProvider, LlmResponse, Message, StreamChunk, ToolSchema};
use serde_json::Value;

use crate::provider::GenericProvider;
use credentials::{GoogleCredentials, MintError, GOOGLE_OAUTH2_TOKEN_ENDPOINT};
use http_client::VertexHttpPolicy;
use single_flight::{
    await_in_flight, lock_unpoisoned, InFlightLeaderGuard, RefreshRole, SharedMintedToken,
    SourceSlot,
};
use validate::{
    build_base_url_for_origin, build_vertex_base_url, raw_env_value, validate_oauth_endpoint_url,
    ValidatedEndpoint,
};

/// Canonical provider id, as upstream registers it.
pub const VERTEX_PROVIDER_ID: &str = "vertex";
/// Upstream's runtime `source` label for Vertex credentials.
pub const VERTEX_AUTH_SOURCE: &str = "vertex-oauth";
pub const VERTEX_DEFAULT_REGION: &str = "global";

/// Upstream's `AuthError` text for unresolved Vertex credentials, without its
/// `pip install` hint (the Rust build needs no extra package).
pub const VERTEX_CREDENTIALS_UNRESOLVED: &str = "Vertex AI credentials could not be resolved. \
     Vertex uses OAuth2 (not a static API key): provide a service-account JSON via \
     GOOGLE_APPLICATION_CREDENTIALS (or VERTEX_CREDENTIALS_PATH) in ~/.hermes/.env, or run \
     'gcloud auth application-default login' for ADC. Set the GCP project/region under vertex: \
     in config.yaml if they aren't embedded in the credentials.";

/// Fast check, with no network, for whether Vertex credentials appear
/// configured: a resolvable service-account path or an explicit project ID
/// (which implies ADC is intended).
pub fn has_vertex_credentials() -> bool {
    VertexAuth::shared().has_credentials()
}

/// A fresh access token and the base URL it is valid for. Not `Debug`, so the
/// token cannot reach a log through formatting.
pub(crate) struct VertexAccess {
    token: String,
    base_url: String,
    source: CredentialSource,
    generation: u64,
}

/// Environment lookup, injectable so tests never touch the process
/// environment.
pub(crate) type EnvLookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

#[derive(Clone, Eq, Hash, PartialEq)]
enum CredentialSource {
    ServiceAccount(PathBuf),
    ApplicationDefault(Option<PathBuf>),
}

/// Resolves Vertex credentials and caches minted tokens per credential source
/// without holding a global lock across network or subprocess I/O.
pub(crate) struct VertexAuth {
    env: EnvLookup,
    http_policy: VertexHttpPolicy,
    google_token_endpoint: ValidatedEndpoint,
    api_origin_override: Option<String>,
    sources: std::sync::Mutex<HashMap<CredentialSource, Arc<SourceSlot>>>,
}

impl VertexAuth {
    fn with_env(env: EnvLookup) -> Self {
        Self {
            env,
            http_policy: VertexHttpPolicy::default(),
            google_token_endpoint: validate_oauth_endpoint_url(GOOGLE_OAUTH2_TOKEN_ENDPOINT)
                .expect("valid built-in Google OAuth2 token endpoint"),
            api_origin_override: None,
            sources: std::sync::Mutex::new(HashMap::new()),
        }
    }

    /// The process-wide instance, so every provider built for Vertex shares
    /// one token cache, as upstream's module-level cache does.
    pub fn shared() -> Arc<Self> {
        static SHARED: OnceLock<Arc<VertexAuth>> = OnceLock::new();
        SHARED
            .get_or_init(|| Arc::new(Self::with_env(Arc::new(|key| std::env::var(key).ok()))))
            .clone()
    }

    fn region(&self) -> String {
        raw_env_value(&self.env, "VERTEX_REGION")
            .unwrap_or_else(|| VERTEX_DEFAULT_REGION.to_string())
    }

    fn project_override(&self) -> Option<String> {
        raw_env_value(&self.env, "VERTEX_PROJECT_ID")
    }

    fn credential_source(&self) -> CredentialSource {
        let service_account = raw_env_value(&self.env, "VERTEX_CREDENTIALS_PATH")
            .map(PathBuf::from)
            .filter(|path| path.is_file());
        match service_account {
            Some(path) => CredentialSource::ServiceAccount(path),
            None => CredentialSource::ApplicationDefault(
                raw_env_value(&self.env, "GOOGLE_APPLICATION_CREDENTIALS").map(PathBuf::from),
            ),
        }
    }

    fn has_credentials(&self) -> bool {
        self.project_override().is_some()
            || match self.credential_source() {
                CredentialSource::ServiceAccount(_) => true,
                CredentialSource::ApplicationDefault(Some(path)) => path.is_file(),
                CredentialSource::ApplicationDefault(None) => credentials::has_local_adc(&self.env),
            }
    }

    fn base_url(&self, project_id: &str, region: &str) -> Result<String, String> {
        match &self.api_origin_override {
            Some(origin) => build_base_url_for_origin(origin, project_id, region),
            None => build_vertex_base_url(project_id, region),
        }
    }

    fn source_slot(&self, source: &CredentialSource) -> Arc<SourceSlot> {
        let mut map = lock_unpoisoned(&self.sources);
        Arc::clone(
            map.entry(source.clone())
                .or_insert_with(|| Arc::new(SourceSlot::default())),
        )
    }

    fn build_access(
        &self,
        source: &CredentialSource,
        shared: SharedMintedToken,
    ) -> Result<VertexAccess, String> {
        let project_id = self.resolve_project_id(shared.embedded_project.as_deref())?;
        let base_url = self.base_url(&project_id, &self.region())?;
        Ok(VertexAccess {
            token: shared.token,
            base_url,
            source: source.clone(),
            generation: shared.generation,
        })
    }

    fn resolve_project_id(&self, embedded: Option<&str>) -> Result<String, String> {
        self.project_override()
            .or_else(|| embedded.map(str::to_string))
            .ok_or_else(|| {
                "no GCP project ID was found; set vertex.project_id in config.yaml or VERTEX_PROJECT_ID."
                    .to_string()
            })
    }

    /// Return a token that is not within 5 minutes of expiry, and the base URL
    /// for the resolved project and region.
    #[tracing::instrument(skip_all)]
    pub(crate) async fn access(&self) -> Result<VertexAccess, AgentError> {
        let source = self.credential_source();
        let slot = self.source_slot(&source);
        match self.fresh_access(&slot, &source).await {
            Ok(access) => Ok(access),
            Err(detail) => {
                tracing::error!("Failed to resolve Vertex AI credentials: {detail}");
                Err(AgentError::AuthFailed(format!(
                    "{VERTEX_CREDENTIALS_UNRESOLVED} Cause: {detail}"
                )))
            }
        }
    }

    async fn load_source_credentials(
        &self,
        source: &CredentialSource,
    ) -> Result<(GoogleCredentials, Option<String>), String> {
        match source {
            CredentialSource::ServiceAccount(path) => credentials::load_service_account_file(path),
            CredentialSource::ApplicationDefault(path) => {
                credentials::application_default(
                    &self.env,
                    &self.http_policy,
                    self.project_override().is_some(),
                    path.as_deref(),
                )
                .await
            }
        }
    }

    async fn mint_with_guard(
        &self,
        slot: &SourceSlot,
        source: &CredentialSource,
        guard: InFlightLeaderGuard<'_>,
    ) -> Result<SharedMintedToken, String> {
        let (creds, embedded_project) = match slot.cached_credentials() {
            Some(pair) => pair,
            None => match self.load_source_credentials(source).await {
                Ok(pair) => pair,
                Err(msg) => return Err(guard.fail_and_finish(MintError::transient(msg))),
            },
        };
        let project_id = self.resolve_project_id(embedded_project.as_deref())?;
        let _ = self.base_url(&project_id, &self.region())?;
        match creds
            .mint(&self.google_token_endpoint, &self.http_policy)
            .await
        {
            Ok(minted) => {
                tracing::debug!("minted a Vertex AI access token");
                let final_creds = minted.updated_credentials.unwrap_or(creds);
                Ok(guard.commit_and_finish(final_creds, embedded_project, minted.token))
            }
            Err(err) => Err(guard.fail_and_finish(err)),
        }
    }

    async fn fresh_access(
        &self,
        slot: &SourceSlot,
        source: &CredentialSource,
    ) -> Result<VertexAccess, String> {
        loop {
            match slot.acquire_role(&self.http_policy) {
                RefreshRole::Cached(shared) => return self.build_access(source, shared),
                RefreshRole::Leader(flight) => {
                    let guard = InFlightLeaderGuard::new(slot, flight);
                    let shared = self.mint_with_guard(slot, source, guard).await?;
                    return self.build_access(source, shared);
                }
                RefreshRole::Waiter(flight) => {
                    if let Some(res) = await_in_flight(&flight).await {
                        return self.build_access(source, res?);
                    }
                }
            }
        }
    }

    /// Invalidate only the exact rejected token generation for `source`.
    fn invalidate_token(&self, source: &CredentialSource, generation: u64) {
        let Some(slot) = lock_unpoisoned(&self.sources).get(source).cloned() else {
            return;
        };
        slot.invalidate_generation(generation);
    }
}

struct AuthorizedProvider {
    provider: GenericProvider,
    source: CredentialSource,
    generation: u64,
}

/// Gemini on Vertex AI. Each request mints or reuses a cached OAuth2 token,
/// then sends an OpenAI-compatible chat completion to the project's Vertex
/// endpoint. A single exact 401 re-mints the rejected generation and retries once.
#[derive(Clone)]
pub struct VertexProvider {
    auth: Arc<VertexAuth>,
    template: GenericProvider,
}

impl VertexProvider {
    pub fn new(model: impl Into<String>) -> Self {
        Self::with_auth(VertexAuth::shared(), model)
    }

    fn with_auth(auth: Arc<VertexAuth>, model: impl Into<String>) -> Self {
        Self {
            auth,
            template: GenericProvider::new(String::new(), String::new(), model),
        }
    }

    pub fn with_optional_request_timeout_seconds(mut self, seconds: Option<f64>) -> Self {
        self.template = self.template.with_optional_request_timeout_seconds(seconds);
        self
    }

    async fn authorised(&self) -> Result<AuthorizedProvider, AgentError> {
        let access = self.auth.access().await?;
        let mut provider = self.template.clone();
        provider.base_url = access.base_url;
        provider.api_key = access.token;
        Ok(AuthorizedProvider {
            provider,
            source: access.source,
            generation: access.generation,
        })
    }
}

/// Match exact HTTP 401 failures (`API error 401` not followed by another digit).
fn is_unauthorized(err: &AgentError) -> bool {
    matches!(
        err,
        AgentError::LlmApi(message)
            if message
                .strip_prefix("API error 401")
                .is_some_and(|rest| rest.is_empty() || !rest.as_bytes()[0].is_ascii_digit())
    )
}

struct StreamParams {
    messages: Vec<Message>,
    tools: Vec<ToolSchema>,
    max_tokens: Option<u32>,
    temperature: Option<f64>,
    model: Option<String>,
    extra_body: Option<Value>,
}

impl StreamParams {
    fn open(
        &self,
        provider: GenericProvider,
    ) -> BoxStream<'static, Result<StreamChunk, AgentError>> {
        provider.chat_completion_stream(
            &self.messages,
            &self.tools,
            self.max_tokens,
            self.temperature,
            self.model.as_deref(),
            self.extra_body.as_ref(),
        )
    }
}

#[async_trait]
impl LlmProvider for VertexProvider {
    async fn chat_completion(
        &self,
        messages: &[Message],
        tools: &[ToolSchema],
        max_tokens: Option<u32>,
        temperature: Option<f64>,
        model: Option<&str>,
        extra_body: Option<&Value>,
    ) -> Result<LlmResponse, AgentError> {
        let first = self.authorised().await?;
        let result = first
            .provider
            .chat_completion(messages, tools, max_tokens, temperature, model, extra_body)
            .await;
        match result {
            Err(err) if is_unauthorized(&err) => {
                tracing::info!("Vertex AI returned 401; re-minting the OAuth2 token and retrying");
                self.auth.invalidate_token(&first.source, first.generation);
                let retry = self.authorised().await?;
                let retry_res = retry
                    .provider
                    .chat_completion(messages, tools, max_tokens, temperature, model, extra_body)
                    .await;
                if retry_res.as_ref().is_err_and(is_unauthorized) {
                    self.auth.invalidate_token(&retry.source, retry.generation);
                }
                retry_res
            }
            other => other,
        }
    }

    fn chat_completion_stream(
        &self,
        messages: &[Message],
        tools: &[ToolSchema],
        max_tokens: Option<u32>,
        temperature: Option<f64>,
        model: Option<&str>,
        extra_body: Option<&Value>,
    ) -> BoxStream<'static, Result<StreamChunk, AgentError>> {
        let this = self.clone();
        let params = StreamParams {
            messages: messages.to_vec(),
            tools: tools.to_vec(),
            max_tokens,
            temperature,
            model: model.map(str::to_string),
            extra_body: extra_body.cloned(),
        };
        async_stream::stream! {
            let first_auth = match this.authorised().await {
                Ok(auth) => auth,
                Err(err) => { yield Err(err); return; }
            };
            let mut inner = params.open(first_auth.provider);
            let mut first = inner.next().await;
            if matches!(&first, Some(Err(err)) if is_unauthorized(err)) {
                tracing::info!("Vertex AI returned 401; re-minting the OAuth2 token and retrying");
                this.auth.invalidate_token(&first_auth.source, first_auth.generation);
                let retry_auth = match this.authorised().await {
                    Ok(auth) => auth,
                    Err(err) => { yield Err(err); return; }
                };
                inner = params.open(retry_auth.provider);
                first = inner.next().await;
                if matches!(&first, Some(Err(err)) if is_unauthorized(err)) {
                    this.auth.invalidate_token(&retry_auth.source, retry_auth.generation);
                }
            }
            if let Some(item) = first { yield item; }
            while let Some(item) = inner.next().await { yield item; }
        }
        .boxed()
    }
}
