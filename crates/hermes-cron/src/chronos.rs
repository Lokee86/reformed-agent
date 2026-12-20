//! Chronos managed-cron provider.
//!
//! Chronos is the NAS-mediated cron provider used for hosted agents that can
//! scale to zero. The agent computes each job's next fire time, asks NAS to arm
//! one external one-shot, and verifies the NAS callback before running the job.

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use hermes_config::managed_gateway::peek_nous_access_token;
use hermes_config::read_nous_access_token;
use jiff::tz::Offset;
use jsonwebtoken::jwk::{AlgorithmParameters, Jwk, JwkSet};
use jsonwebtoken::{decode, decode_header, Algorithm, DecodingKey, Validation};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::time::Instant;

mod http;

use crate::job::{CronJob, JobStatus};
use crate::scheduler::{CronError, ManagedCronProvider};
use http::{
    build_portal_endpoint, compute_deadline, ensure_2xx, fetch_jwks, looks_like_http_url,
    read_bounded_body, require_clients, send_under_deadline, validate_configured_url,
    ChronosHttpClients, PORTAL_CONNECT_CAP, PORTAL_LIST_MAX_BYTES,
};

const DEFAULT_TIMEOUT_SECONDS: u64 = 15;
const DEFAULT_LEEWAY_SECONDS: u64 = 30;
const PROVISION_SEGMENTS: &[&str] = &["api", "agent-cron", "provision"];
const CANCEL_SEGMENTS: &[&str] = &["api", "agent-cron", "cancel"];
const LIST_SEGMENTS: &[&str] = &["api", "agent-cron", "list"];
const FIRE_PURPOSE: &str = "cron_fire";

#[derive(Clone, PartialEq, Eq)]
pub struct ChronosConfig {
    pub provider: String,
    pub portal_url: String,
    pub callback_url: String,
    pub expected_audience: String,
    pub nas_jwks_url: String,
    pub token_leeway_seconds: u64,
    pub request_timeout_seconds: u64,
}

impl fmt::Debug for ChronosConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChronosConfig")
            .field("provider", &self.provider)
            .field("portal_url_configured", &!self.portal_url.is_empty())
            .field("callback_url_configured", &!self.callback_url.is_empty())
            .field(
                "expected_audience_configured",
                &!self.expected_audience.is_empty(),
            )
            .field("nas_jwks_configured", &!self.nas_jwks_url.is_empty())
            .field("token_leeway_seconds", &self.token_leeway_seconds)
            .field("request_timeout_seconds", &self.request_timeout_seconds)
            .finish()
    }
}

impl Default for ChronosConfig {
    fn default() -> Self {
        Self {
            provider: String::new(),
            portal_url: String::new(),
            callback_url: String::new(),
            expected_audience: String::new(),
            nas_jwks_url: String::new(),
            token_leeway_seconds: DEFAULT_LEEWAY_SECONDS,
            request_timeout_seconds: DEFAULT_TIMEOUT_SECONDS,
        }
    }
}

impl ChronosConfig {
    pub fn load() -> Self {
        let yaml = load_config_yaml();
        let provider = env_or_yaml("HERMES_CRON_PROVIDER", &yaml, &["cron", "provider"]);
        let portal_url = env_or_yaml_raw(
            "HERMES_CHRONOS_PORTAL_URL",
            &yaml,
            &["cron", "chronos", "portal_url"],
        );
        let callback_url = env_or_yaml(
            "HERMES_CHRONOS_CALLBACK_URL",
            &yaml,
            &["cron", "chronos", "callback_url"],
        );
        let expected_audience = env_or_yaml(
            "HERMES_CHRONOS_EXPECTED_AUDIENCE",
            &yaml,
            &["cron", "chronos", "expected_audience"],
        );
        let nas_jwks_url = env_or_yaml_raw(
            "HERMES_CHRONOS_NAS_JWKS_URL",
            &yaml,
            &["cron", "chronos", "nas_jwks_url"],
        );

        Self {
            provider,
            portal_url,
            callback_url,
            expected_audience,
            nas_jwks_url,
            token_leeway_seconds: env_or_yaml_u64(
                "HERMES_CHRONOS_TOKEN_LEEWAY_SECONDS",
                &yaml,
                &["cron", "chronos", "token_leeway_seconds"],
                DEFAULT_LEEWAY_SECONDS,
            ),
            request_timeout_seconds: env_or_yaml_u64(
                "HERMES_CHRONOS_REQUEST_TIMEOUT_SECONDS",
                &yaml,
                &["cron", "chronos", "request_timeout_seconds"],
                DEFAULT_TIMEOUT_SECONDS,
            ),
        }
    }

    pub fn provider_enabled(&self) -> bool {
        self.provider.trim().eq_ignore_ascii_case("chronos")
    }

    pub fn can_provision(&self) -> bool {
        self.can_provision_with(peek_nous_access_token)
    }

    pub(crate) fn can_provision_with<F>(&self, peek_token: F) -> bool
    where
        F: FnOnce() -> Option<String>,
    {
        self.provider_enabled()
            && validate_configured_url(&self.portal_url, "Chronos provision failed").is_ok()
            && !self.callback_url.trim().is_empty()
            && peek_token().is_some()
    }

    /// The portal URL is the fire token's required issuer, so verification
    /// needs it as much as the audience and the keys.
    pub fn can_verify_fire(&self) -> bool {
        self.provider_enabled()
            && !self.portal_url.trim().trim_end_matches('/').is_empty()
            && !self.expected_audience.trim().is_empty()
            && !self.nas_jwks_url.trim().is_empty()
    }
}

fn load_config_yaml() -> Option<Value> {
    hermes_config::load_effective_config_yaml_value(&hermes_config::config_path())
}

fn yaml_string(root: &Option<Value>, path: &[&str]) -> Option<String> {
    let mut cursor = root.as_ref()?;
    for key in path {
        cursor = cursor.get(*key)?;
    }
    match cursor {
        Value::String(value) => {
            let trimmed = value.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Value::Number(value) => Some(value.to_string()),
        Value::Bool(value) => Some(value.to_string()),
        _ => None,
    }
}

fn yaml_raw_string(root: &Option<Value>, path: &[&str]) -> Option<String> {
    let mut cursor = root.as_ref()?;
    for key in path {
        cursor = cursor.get(*key)?;
    }
    match cursor {
        Value::String(value) if !value.trim().is_empty() => Some(value.clone()),
        _ => None,
    }
}

fn env_or_yaml_raw(env: &str, yaml: &Option<Value>, path: &[&str]) -> String {
    std::env::var(env)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| yaml_raw_string(yaml, path))
        .unwrap_or_default()
}

fn env_or_yaml(env: &str, yaml: &Option<Value>, path: &[&str]) -> String {
    std::env::var(env)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .or_else(|| yaml_string(yaml, path))
        .unwrap_or_default()
}

fn env_or_yaml_u64(env: &str, yaml: &Option<Value>, path: &[&str], default: u64) -> u64 {
    env_or_yaml(env, yaml, path)
        .parse::<u64>()
        .ok()
        .filter(|value| *value > 0)
        .unwrap_or(default)
}

struct PortalOp {
    method: reqwest::Method,
    segments: &'static [&'static str],
    failed: &'static str,
    rejected: &'static str,
}

#[derive(Clone)]
pub struct ChronosNasCronProvider {
    config: ChronosConfig,
    clients: Result<ChronosHttpClients, &'static str>,
    #[cfg(test)]
    test_token: Option<String>,
    #[cfg(test)]
    test_timeout: Option<Duration>,
    #[cfg(test)]
    test_peek_count: Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>,
}

impl fmt::Debug for ChronosNasCronProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChronosNasCronProvider")
            .field("config", &self.config)
            .field("http_ready", &self.clients.is_ok())
            .finish()
    }
}

impl ChronosNasCronProvider {
    pub fn from_environment() -> Self {
        Self::new(ChronosConfig::load())
    }

    pub fn new(config: ChronosConfig) -> Self {
        let total_timeout = Duration::from_secs(config.request_timeout_seconds.max(1));
        let connect_timeout = PORTAL_CONNECT_CAP.min(total_timeout);
        Self {
            config,
            clients: ChronosHttpClients::new(connect_timeout),
            #[cfg(test)]
            test_token: None,
            #[cfg(test)]
            test_timeout: None,
            #[cfg(test)]
            test_peek_count: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_test_overrides(
        config: ChronosConfig,
        clients: Result<ChronosHttpClients, &'static str>,
        test_token: Option<String>,
        test_timeout: Option<Duration>,
    ) -> Self {
        Self {
            config,
            clients,
            test_token,
            test_timeout,
            test_peek_count: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_counted_peek(
        mut self,
        counter: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) -> Self {
        self.test_peek_count = Some(counter);
        self
    }

    fn peek_token(&self) -> Option<String> {
        #[cfg(test)]
        if let Some(counter) = &self.test_peek_count {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            return self.test_token.clone();
        }
        peek_nous_access_token()
    }

    pub fn config(&self) -> &ChronosConfig {
        &self.config
    }

    fn request_timeout(&self) -> Duration {
        #[cfg(test)]
        if let Some(timeout) = self.test_timeout {
            return timeout;
        }
        Duration::from_secs(self.config.request_timeout_seconds.max(1))
    }

    fn access_token(&self) -> Result<String, CronError> {
        #[cfg(test)]
        if let Some(token) = &self.test_token {
            return Ok(token.clone());
        }
        read_nous_access_token(None).ok_or_else(|| {
            CronError::Scheduler(
                "Chronos requires a Nous Portal access token; run `hermes auth add nous`"
                    .to_string(),
            )
        })
    }

    async fn send_portal_request(
        &self,
        op: PortalOp,
        body: Option<&Value>,
        deadline: Instant,
    ) -> Result<reqwest::Response, CronError> {
        let endpoint = build_portal_endpoint(&self.config.portal_url, op.segments, op.failed)?;
        let clients = require_clients(&self.clients, op.failed)?;
        let token = self.access_token()?;
        let mut request = clients
            .for_endpoint(&endpoint)
            .request(op.method, endpoint.url)
            .bearer_auth(token);
        if let Some(payload) = body {
            request = request.json(payload);
        }
        let response = send_under_deadline(request, deadline, op.failed).await?;
        ensure_2xx(response.status(), op.rejected)?;
        Ok(response)
    }

    async fn provision(
        &self,
        job_id: &str,
        fire_at: &str,
        dedup_key: &str,
    ) -> Result<(), CronError> {
        let deadline = compute_deadline(self.request_timeout(), "Chronos provision failed")?;
        let body = serde_json::json!({
            "job_id": job_id,
            "fire_at": fire_at,
            "agent_callback_url": self.config.callback_url,
            "dedup_key": dedup_key,
        });
        let op = PortalOp {
            method: reqwest::Method::POST,
            segments: PROVISION_SEGMENTS,
            failed: "Chronos provision failed",
            rejected: "Chronos provision rejected",
        };
        let response = self.send_portal_request(op, Some(&body), deadline).await?;
        drop(response);
        Ok(())
    }

    async fn cancel_one(&self, job_id: &str) -> Result<(), CronError> {
        let deadline = compute_deadline(self.request_timeout(), "Chronos cancel failed")?;
        let body = serde_json::json!({ "job_id": job_id });
        let op = PortalOp {
            method: reqwest::Method::POST,
            segments: CANCEL_SEGMENTS,
            failed: "Chronos cancel failed",
            rejected: "Chronos cancel rejected",
        };
        let response = self.send_portal_request(op, Some(&body), deadline).await?;
        drop(response);
        Ok(())
    }

    async fn list_armed(&self) -> Result<BTreeMap<String, String>, CronError> {
        let deadline = compute_deadline(self.request_timeout(), "Chronos list failed")?;
        let op = PortalOp {
            method: reqwest::Method::GET,
            segments: LIST_SEGMENTS,
            failed: "Chronos list failed",
            rejected: "Chronos list rejected",
        };
        let response = self.send_portal_request(op, None, deadline).await?;
        let body = read_bounded_body(
            response,
            PORTAL_LIST_MAX_BYTES,
            deadline,
            "Chronos list failed",
        )
        .await?;
        let parsed: ChronosListResponse = serde_json::from_slice(&body).map_err(|_| {
            CronError::Scheduler("Chronos list parse failed: invalid JSON".to_string())
        })?;
        Ok(parsed
            .armed
            .into_iter()
            .filter_map(|item| item.job_id.map(|id| (id, item.fire_at.unwrap_or_default())))
            .collect())
    }
}

#[async_trait]
impl ManagedCronProvider for ChronosNasCronProvider {
    fn name(&self) -> &'static str {
        "chronos"
    }

    fn is_available(&self) -> bool {
        self.config.can_provision_with(|| self.peek_token())
    }

    async fn reconcile(&self, jobs: Vec<CronJob>) -> Result<(), CronError> {
        if !self.is_available() {
            return Ok(());
        }

        let desired = jobs
            .into_iter()
            .filter(|job| job.status == JobStatus::Active)
            .filter_map(|job| {
                let fire_at = job
                    .next_run
                    .map(|at| format!("{:.0}", at.display_with_offset(Offset::UTC)))?;
                Some((job.id, fire_at))
            })
            .collect::<BTreeMap<_, _>>();

        let observed = match self.list_armed().await {
            Ok(observed) => observed,
            Err(err) => {
                tracing::debug!(
                    "Chronos list failed during reconcile; re-arming desired jobs: {err}"
                );
                BTreeMap::new()
            }
        };

        for (job_id, fire_at) in &desired {
            if observed.get(job_id) != Some(fire_at) {
                let dedup_key = format!("{job_id}:{fire_at}");
                self.provision(job_id, fire_at, &dedup_key).await?;
            }
        }

        for job_id in observed.keys() {
            if !desired.contains_key(job_id) {
                self.cancel_one(job_id).await?;
            }
        }

        Ok(())
    }

    async fn cancel(&self, job_id: &str) -> Result<(), CronError> {
        if !self.is_available() {
            return Ok(());
        }
        self.cancel_one(job_id).await
    }
}

#[derive(Deserialize)]
struct ChronosListResponse {
    #[serde(default)]
    armed: Vec<ChronosArmedJob>,
}

#[derive(Deserialize)]
struct ChronosArmedJob {
    #[serde(default)]
    job_id: Option<String>,
    #[serde(default)]
    fire_at: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct ChronosFireClaims {
    #[serde(default)]
    pub purpose: Option<String>,
    #[serde(default)]
    pub iss: Option<String>,
    #[serde(default)]
    pub aud: Option<Value>,
    #[serde(default)]
    pub exp: Option<u64>,
    #[serde(default)]
    pub nbf: Option<u64>,
}

impl fmt::Debug for ChronosFireClaims {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChronosFireClaims")
            .field("purpose", &self.purpose)
            .field("iss_present", &self.iss.is_some())
            .field("aud_present", &self.aud.is_some())
            .field("exp", &self.exp)
            .field("nbf", &self.nbf)
            .finish()
    }
}

pub async fn verify_nas_fire_token(
    token: &str,
    config: &ChronosConfig,
) -> Result<ChronosFireClaims, CronError> {
    if token.trim().is_empty() {
        return Err(CronError::Scheduler(
            "missing Chronos bearer token".to_string(),
        ));
    }
    if !config.can_verify_fire() {
        return Err(CronError::Scheduler(
            "Chronos fire verification is not configured".to_string(),
        ));
    }

    let header = decode_header(token)
        .map_err(|_| CronError::Scheduler("Chronos token header invalid".to_string()))?;
    if !matches!(
        header.alg,
        Algorithm::RS256
            | Algorithm::RS384
            | Algorithm::RS512
            | Algorithm::ES256
            | Algorithm::ES384
    ) {
        return Err(CronError::Scheduler(
            "Chronos token uses an unsupported signing algorithm".to_string(),
        ));
    }

    let key = decoding_key_for_token(&header.kid, &config.nas_jwks_url).await?;
    let mut validation = Validation::new(header.alg);
    validation.leeway = config.token_leeway_seconds;
    validation.validate_nbf = true;
    validation.set_audience(&[config.expected_audience.as_str()]);
    validation.required_spec_claims.insert("aud".to_string());
    validation.required_spec_claims.insert("exp".to_string());
    // `iss` is portal_url as written, which is what upstream compares, or the
    // portal URL with one trailing slash or none.
    let portal = config.portal_url.trim_end_matches('/');
    validation.set_issuer(&[
        config.portal_url.clone(),
        portal.to_string(),
        format!("{portal}/"),
    ]);
    validation.required_spec_claims.insert("iss".to_string());

    let data = decode::<ChronosFireClaims>(token, &key, &validation)
        .map_err(|_| CronError::Scheduler("Chronos token rejected".to_string()))?;
    if data.claims.purpose.as_deref() != Some(FIRE_PURPOSE) {
        return Err(CronError::Scheduler(
            "Chronos token missing cron_fire purpose".to_string(),
        ));
    }

    Ok(data.claims)
}

async fn decoding_key_for_token(
    kid: &Option<String>,
    jwks_or_key: &str,
) -> Result<DecodingKey, CronError> {
    if looks_like_http_url(jwks_or_key) {
        let set = fetch_jwks(jwks_or_key).await?;
        let jwk = select_jwk(&set, kid)?;
        return DecodingKey::from_jwk(jwk).map_err(|_| {
            CronError::Scheduler(
                "Chronos JWKS key invalid: unsupported or malformed key".to_string(),
            )
        });
    }

    let source = jwks_or_key.trim();
    if source.starts_with('{') {
        let value: Value = serde_json::from_str(source).map_err(|_| {
            CronError::Scheduler("Chronos inline JWKS invalid: invalid JSON".to_string())
        })?;
        if value.get("keys").is_some() {
            let set: JwkSet = serde_json::from_value(value).map_err(|_| {
                CronError::Scheduler("Chronos inline JWKS parse failed: invalid JWKS".to_string())
            })?;
            let jwk = select_jwk(&set, kid)?;
            return DecodingKey::from_jwk(jwk).map_err(|_| {
                CronError::Scheduler(
                    "Chronos JWKS key invalid: unsupported or malformed key".to_string(),
                )
            });
        }
        let jwk: Jwk = serde_json::from_value(value).map_err(|_| {
            CronError::Scheduler("Chronos inline JWK parse failed: invalid JWK".to_string())
        })?;
        reject_symmetric_jwk(&jwk)?;
        return DecodingKey::from_jwk(&jwk).map_err(|_| {
            CronError::Scheduler(
                "Chronos JWK key invalid: unsupported or malformed key".to_string(),
            )
        });
    }

    DecodingKey::from_rsa_pem(source.as_bytes())
        .or_else(|_| DecodingKey::from_ec_pem(source.as_bytes()))
        .map_err(|_| {
            CronError::Scheduler(
                "Chronos PEM key invalid: unsupported or malformed PEM".to_string(),
            )
        })
}

fn select_jwk<'a>(set: &'a JwkSet, kid: &Option<String>) -> Result<&'a Jwk, CronError> {
    let jwk = if let Some(kid) = kid {
        set.find(kid).ok_or_else(|| {
            CronError::Scheduler("Chronos JWKS did not contain matching kid".to_string())
        })?
    } else if set.keys.len() == 1 {
        &set.keys[0]
    } else {
        return Err(CronError::Scheduler(
            "Chronos token has no kid and JWKS has multiple keys".to_string(),
        ));
    };
    reject_symmetric_jwk(jwk)?;
    Ok(jwk)
}

fn reject_symmetric_jwk(jwk: &Jwk) -> Result<(), CronError> {
    if matches!(jwk.algorithm, AlgorithmParameters::OctetKey(_)) {
        return Err(CronError::Scheduler(
            "Chronos fire tokens must use asymmetric signing keys".to_string(),
        ));
    }
    Ok(())
}

#[cfg(all(test, unix))]
#[path = "chronos/tests/provision_contract.rs"]
mod provision_contract;

#[cfg(test)]
#[path = "chronos/tests/http_security.rs"]
mod http_security;

#[cfg(test)]
#[path = "chronos/tests/http_security_edge.rs"]
mod http_security_edge;

#[cfg(test)]
#[path = "chronos/tests/http_security_transport.rs"]
mod http_security_transport;

#[cfg(test)]
mod tests {
    use super::*;
    use jsonwebtoken::{encode, EncodingKey, Header};
    use serde_json::json;

    pub(super) struct EnvGuard {
        saved: Vec<(&'static str, Option<String>)>,
    }

    impl EnvGuard {
        pub(super) fn new(vars: &[&'static str]) -> Self {
            let saved = vars
                .iter()
                .map(|name| (*name, std::env::var(name).ok()))
                .collect();
            for name in vars {
                // SAFETY: tests serialize env mutation with crate::test_env_lock().
                unsafe { std::env::remove_var(name) };
            }
            Self { saved }
        }

        pub(super) fn set(&self, name: &str, value: impl AsRef<std::ffi::OsStr>) {
            // SAFETY: tests serialize env mutation with crate::test_env_lock().
            unsafe { std::env::set_var(name, value) };
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (name, value) in self.saved.drain(..).rev() {
                match value {
                    Some(value) => {
                        // SAFETY: tests serialize env mutation with crate::test_env_lock().
                        unsafe { std::env::set_var(name, value) };
                    }
                    None => {
                        // SAFETY: tests serialize env mutation with crate::test_env_lock().
                        unsafe { std::env::remove_var(name) };
                    }
                }
            }
        }
    }

    #[test]
    fn config_reads_upstream_chronos_yaml_shape() {
        let _lock = crate::test_env_lock();
        let root = Some(json!({
            "cron": {
                "provider": "chronos",
                "chronos": {
                    "portal_url": "https://portal.example",
                    "callback_url": "https://agent.example",
                    "expected_audience": "agent:abc",
                    "nas_jwks_url": "https://portal.example/.well-known/jwks.json",
                    "token_leeway_seconds": 42
                }
            }
        }));
        assert_eq!(
            yaml_string(&root, &["cron", "chronos", "portal_url"]).as_deref(),
            Some("https://portal.example")
        );
        assert_eq!(
            env_or_yaml_u64(
                "HERMES_TEST_CHRONOS_NONE",
                &root,
                &["cron", "chronos", "token_leeway_seconds"],
                30
            ),
            42
        );
    }

    #[test]
    fn config_load_honors_managed_scope_overlay() {
        let _lock = crate::test_env_lock();
        let env = EnvGuard::new(&[
            "HERMES_HOME",
            "HERMES_MANAGED_DIR",
            "HERMES_CRON_PROVIDER",
            "HERMES_CHRONOS_PORTAL_URL",
            "HERMES_CHRONOS_CALLBACK_URL",
            "HERMES_CHRONOS_EXPECTED_AUDIENCE",
            "HERMES_CHRONOS_NAS_JWKS_URL",
            "HERMES_CHRONOS_TOKEN_LEEWAY_SECONDS",
            "HERMES_CHRONOS_REQUEST_TIMEOUT_SECONDS",
        ]);
        let home = tempfile::tempdir().unwrap();
        let managed = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("config.yaml"),
            r#"
cron:
  provider: user
  chronos:
    portal_url: https://user.example
    callback_url: https://agent.example/callback
    request_timeout_seconds: 23
"#,
        )
        .unwrap();
        std::fs::write(
            managed.path().join("config.yaml"),
            r#"
cron:
  provider: chronos
  chronos:
    portal_url: https://managed.example
"#,
        )
        .unwrap();
        env.set("HERMES_HOME", home.path());
        env.set("HERMES_MANAGED_DIR", managed.path());

        let config = ChronosConfig::load();

        assert_eq!(config.provider, "chronos");
        assert_eq!(config.portal_url, "https://managed.example");
        assert_eq!(config.callback_url, "https://agent.example/callback");
        assert_eq!(config.request_timeout_seconds, 23);
    }

    #[tokio::test]
    async fn invalid_key_sources_keep_their_chronos_diagnostics() {
        let invalid_jwk = json!({"kty": "RSA", "kid": "fixture", "n": "!", "e": "AQAB"});
        let mut other_jwk = invalid_jwk.clone();
        other_jwk["kid"] = json!("other");
        let key_set = json!({"keys": [invalid_jwk.clone(), other_jwk]}).to_string();

        let cases = [
            (None, "http://[".into(), "Chronos JWKS fetch failed:"),
            (None, "{".into(), "Chronos inline JWKS invalid:"),
            (
                None,
                r#"{"keys":false}"#.into(),
                "Chronos inline JWKS parse failed:",
            ),
            (
                None,
                key_set.clone(),
                "Chronos token has no kid and JWKS has multiple keys",
            ),
            (
                Some("https://evil.example/kid\ninject"),
                key_set.clone(),
                "Chronos JWKS did not contain matching kid",
            ),
            (Some("fixture"), key_set, "Chronos JWKS key invalid:"),
            (
                None,
                r#"{"kid":42}"#.into(),
                "Chronos inline JWK parse failed:",
            ),
            (None, invalid_jwk.to_string(), "Chronos JWK key invalid:"),
            (None, "fixture PEM".into(), "Chronos PEM key invalid:"),
        ];
        for (kid, source, diagnostic) in cases {
            let Err(error) = decoding_key_for_token(&kid.map(str::to_string), &source).await else {
                panic!("unexpectedly accepted {source}");
            };
            assert!(
                matches!(&error, CronError::Scheduler(message) if message.starts_with(diagnostic)),
                "expected {diagnostic} for {source}, got {error}"
            );
        }
    }

    #[tokio::test]
    async fn fire_verifier_rejects_symmetric_jwks() {
        let token = encode(
            &Header::new(Algorithm::HS256),
            &json!({
                "aud": "agent:abc",
                "iss": "https://portal.example",
                "exp": 4_102_444_800_u64,
                "purpose": FIRE_PURPOSE
            }),
            &EncodingKey::from_secret(b"secret").expect("HMAC key"),
        )
        .expect("encode test token");
        let key = base64_url("secret");
        let config = ChronosConfig {
            provider: "chronos".to_string(),
            portal_url: "https://portal.example".to_string(),
            expected_audience: "agent:abc".to_string(),
            nas_jwks_url: json!({
                "keys": [{
                    "kty": "oct",
                    "alg": "HS256",
                    "kid": "test",
                    "k": key
                }]
            })
            .to_string(),
            ..ChronosConfig::default()
        };
        let err = verify_nas_fire_token(&token, &config).await.unwrap_err();
        assert!(err.to_string().contains("unsupported signing algorithm"));
    }

    /// A fresh P-256 key: the inline JWKS that verifies it and a signer for
    /// fire tokens with the given claims.
    fn es256_fixture() -> (String, impl Fn(Value) -> String) {
        use aws_lc_rs::rand::SystemRandom;
        use aws_lc_rs::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};

        let pkcs8 =
            EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &SystemRandom::new())
                .expect("generate P-256 key");
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref())
            .expect("parse P-256 key");
        // An uncompressed point: 0x04, then x and y.
        let point = pair.public_key().as_ref();
        let jwks = json!({
            "keys": [{
                "kty": "EC",
                "crv": "P-256",
                "x": base64_url_bytes(&point[1..33]),
                "y": base64_url_bytes(&point[33..65])
            }]
        })
        .to_string();
        let key = EncodingKey::from_ec_der(pkcs8.as_ref());
        let sign = move |claims: Value| {
            encode(&Header::new(Algorithm::ES256), &claims, &key).expect("encode test token")
        };
        (jwks, sign)
    }

    fn fire_config(portal_url: &str, jwks: String) -> ChronosConfig {
        ChronosConfig {
            provider: "chronos".to_string(),
            portal_url: portal_url.to_string(),
            expected_audience: "agent:abc".to_string(),
            nas_jwks_url: jwks,
            ..ChronosConfig::default()
        }
    }

    fn fire_claims(iss: Option<&str>) -> Value {
        let mut claims = json!({
            "aud": "agent:abc",
            "exp": 4_102_444_800_u64,
            "purpose": FIRE_PURPOSE
        });
        if let Some(iss) = iss {
            claims["iss"] = json!(iss);
        }
        claims
    }

    /// `iss` must name the configured portal URL. Upstream compares it as
    /// written, so `iss` may be the URL exactly as configured, or the URL with
    /// one trailing slash or none.
    #[tokio::test]
    async fn fire_verifier_checks_the_issuer_against_the_portal_url() {
        for portal_url in [
            "https://portal.example/",
            "https://nas.example",
            "https://nas.example//",
        ] {
            let (jwks, sign) = es256_fixture();
            let config = fire_config(portal_url, jwks);
            let base = portal_url.trim_end_matches('/');

            for iss in [base.to_string(), format!("{base}/"), portal_url.to_string()] {
                let claims = verify_nas_fire_token(&sign(fire_claims(Some(&iss))), &config)
                    .await
                    .unwrap_or_else(|err| panic!("{iss} for {portal_url}: {err}"));
                assert_eq!(claims.iss.as_deref(), Some(iss.as_str()));
            }

            for iss in [
                Some("https://other.example"),
                Some(&*format!("{base}/x")),
                Some(&*format!("{base}.other.example")),
                None,
            ] {
                let err = verify_nas_fire_token(&sign(fire_claims(iss)), &config)
                    .await
                    .expect_err("a token without the portal's issuer is refused");
                assert!(err.to_string().contains("Chronos token rejected"), "{err}");
            }
        }
    }

    /// The contract (`iss == cron.chronos.portal_url`) has no issuer-free mode:
    /// without a portal URL there is nothing to check `iss` against, so no fire
    /// token is accepted, whatever its issuer.
    #[tokio::test]
    async fn fire_verifier_refuses_every_token_without_a_portal_url() {
        for portal_url in ["", "  ", "/"] {
            let (jwks, sign) = es256_fixture();
            let config = fire_config(portal_url, jwks);
            assert!(!config.can_verify_fire());

            for iss in [
                Some("https://portal.example"),
                Some("https://any.example"),
                Some(""),
                None,
            ] {
                let err = verify_nas_fire_token(&sign(fire_claims(iss)), &config)
                    .await
                    .expect_err("no issuer to check against");
                assert!(err.to_string().contains("not configured"), "{err}");
            }
        }
    }

    /// GHSA-h395-gr6q-cpjc: before jsonwebtoken 10.3, an `nbf` claim of the
    /// wrong JSON type was treated as absent, so a token not yet valid passed.
    /// The 2 tokens differ only in `nbf`, so the refusal is the claim's.
    #[tokio::test]
    async fn fire_verifier_rejects_a_mistyped_not_before_claim() {
        let (jwks, sign) = es256_fixture();
        let config = fire_config("https://portal.example", jwks);
        let token_with_nbf = |nbf: Value| {
            let mut claims = fire_claims(Some("https://portal.example"));
            claims["nbf"] = nbf;
            sign(claims)
        };

        verify_nas_fire_token(&token_with_nbf(json!(1_000_000_000_u64)), &config)
            .await
            .expect("a token already valid is accepted");
        let err = verify_nas_fire_token(&token_with_nbf(json!("4102444800")), &config)
            .await
            .expect_err("a string nbf must not be skipped");
        assert!(err.to_string().contains("Chronos token rejected"), "{err}");
    }

    fn base64_url(raw: &str) -> String {
        base64_url_bytes(raw.as_bytes())
    }

    fn base64_url_bytes(raw: &[u8]) -> String {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine;
        URL_SAFE_NO_PAD.encode(raw)
    }

    #[test]
    fn yaml_string_renders_bools_and_rejects_blank_or_nested_values() {
        let root = Some(json!({
            "chronos": {
                "enabled": true,
                "blank": "  ",
                "nested": {"url": "x"},
                "list": ["a"]
            }
        }));
        assert_eq!(
            yaml_string(&root, &["chronos", "enabled"]).as_deref(),
            Some("true")
        );
        assert_eq!(yaml_string(&root, &["chronos", "blank"]), None);
        assert_eq!(yaml_string(&root, &["chronos", "nested"]), None);
        assert_eq!(yaml_string(&root, &["chronos", "list"]), None);
        assert_eq!(yaml_string(&None, &["chronos"]), None);
    }

    #[test]
    fn access_token_errors_when_missing_and_env_guard_restores_previous_values() {
        let _lock = crate::test_env_lock();
        let env = EnvGuard::new(&[
            "HERMES_HOME",
            "HOME",
            "HERMES_MANAGED_DIR",
            "TOOL_GATEWAY_USER_TOKEN",
            "HERMES_CHRONOS_TEST_RESTORE",
        ]);
        let home = tempfile::tempdir().unwrap();
        env.set("HERMES_HOME", home.path());
        env.set("HOME", home.path());

        let provider = ChronosNasCronProvider::new(ChronosConfig::default());
        let err = provider.access_token().expect_err("missing access token");
        assert!(
            err.to_string().contains("Nous Portal access token"),
            "{err}"
        );

        env.set("HERMES_CHRONOS_TEST_RESTORE", "original");
        {
            let inner = EnvGuard::new(&["HERMES_CHRONOS_TEST_RESTORE"]);
            inner.set("HERMES_CHRONOS_TEST_RESTORE", "overridden");
        }
        assert_eq!(
            std::env::var("HERMES_CHRONOS_TEST_RESTORE").as_deref(),
            Ok("original")
        );
    }

    #[tokio::test]
    async fn fire_verifier_rejects_blank_token_wrong_purpose_and_symmetric_jwk() {
        let (jwks, sign) = es256_fixture();
        let config = fire_config("https://portal.example", jwks);

        let err = verify_nas_fire_token("   ", &config)
            .await
            .expect_err("blank token");
        assert!(
            err.to_string().contains("missing Chronos bearer token"),
            "{err}"
        );

        let mut wrong_purpose = fire_claims(Some("https://portal.example"));
        wrong_purpose["purpose"] = json!("other");
        let err = verify_nas_fire_token(&sign(wrong_purpose), &config)
            .await
            .expect_err("wrong purpose");
        assert!(
            err.to_string()
                .contains("Chronos token missing cron_fire purpose"),
            "{err}"
        );

        let oct_jwks = json!({
            "keys": [{
                "kty": "oct",
                "alg": "HS256",
                "kid": "sym",
                "k": base64_url("secret")
            }]
        })
        .to_string();
        let err = decoding_key_for_token(&Some("sym".to_string()), &oct_jwks)
            .await
            .expect_err("symmetric jwk");
        assert!(err.to_string().contains("asymmetric signing keys"), "{err}");
    }
}
