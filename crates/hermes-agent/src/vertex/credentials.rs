//! Google OAuth2 credential loading and access-token minting for Vertex AI.
//!
//! Performs the documented Google OAuth2 protocols for service-account JWT
//! bearer grants, authorised-user refresh grants, and Compute Engine metadata
//! server tokens. Errors never include key material, refresh tokens, or access
//! tokens.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jsonwebtoken::{Algorithm, EncodingKey, Header};
use reqwest::StatusCode;
use serde_json::{json, Value};

use super::http_client::{
    build_client, compute_deadline, send_bounded_response, sleep_bounded_backoff, BoundedHttpError,
    VertexHttpPolicy,
};
use super::metadata::{
    gce_product_name, gcloud_config_project, metadata_get, metadata_project_id,
    metadata_server_available, metadata_timeout,
};
use super::validate::{
    format_token_endpoint_error, known_oauth_error_code, raw_env_value, ValidatedEndpoint,
};
pub(super) use super::validate::{parse_access_token, AccessToken};
use super::EnvLookup;

pub(super) const CLOUD_PLATFORM_SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";
/// The fixed assertion audience and exchange endpoint for Google OAuth2 credentials.
pub(super) const GOOGLE_OAUTH2_TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";

const JWT_BEARER_GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";
const JWT_LIFETIME_SECS: u64 = 3600;
const TOKEN_ENDPOINT_ATTEMPTS: u32 = 3;
const RETRYABLE_STATUS_CODES: [u16; 5] = [500, 503, 504, 408, 429];
const RETRYABLE_ERROR_CODES: [&str; 3] = [
    "internal_failure",
    "server_error",
    "temporarily_unavailable",
];

pub(super) struct MintError {
    pub(super) message: String,
    pub(super) permanent_rejection: bool,
}

impl MintError {
    pub(super) fn transient(message: String) -> Self {
        Self {
            message,
            permanent_rejection: false,
        }
    }
}

const ADC_FILENAME: &str = "application_default_credentials.json";
const ADC_NOT_FOUND: &str = "Your default credentials were not found. To set up Application \
     Default Credentials, see https://cloud.google.com/docs/authentication/external/set-up-adc \
     for more information.";

pub(super) struct MintedToken {
    pub(super) token: AccessToken,
    pub(super) updated_credentials: Option<GoogleCredentials>,
}

/// Credentials that can mint access tokens. Deliberately not `Debug`.
#[derive(Clone)]
pub(super) enum GoogleCredentials {
    ServiceAccount(ServiceAccountKey),
    AuthorizedUser(AuthorizedUser),
    ComputeMetadata {
        root: ValidatedEndpoint,
        timeout: Duration,
    },
}

#[derive(Clone)]
pub(super) struct ServiceAccountKey {
    client_email: String,
    private_key_id: Option<String>,
    signing_key: Arc<EncodingKey>,
}

#[derive(Clone)]
pub(super) struct AuthorizedUser {
    client_id: String,
    client_secret: String,
    refresh_token: String,
}

impl GoogleCredentials {
    /// Mint a fresh access token without mutating cached state mid-I/O.
    #[tracing::instrument(skip_all)]
    pub(super) async fn mint(
        &self,
        google_token_endpoint: &ValidatedEndpoint,
        policy: &VertexHttpPolicy,
    ) -> Result<MintedToken, MintError> {
        match self {
            Self::ServiceAccount(key) => {
                mint_service_account(key, google_token_endpoint, policy).await
            }
            Self::AuthorizedUser(user) => {
                mint_authorized_user(user, google_token_endpoint, policy).await
            }
            Self::ComputeMetadata { root, timeout } => {
                mint_compute_metadata(root, *timeout, policy).await
            }
        }
    }
}

async fn mint_service_account(
    key: &ServiceAccountKey,
    google_token_endpoint: &ValidatedEndpoint,
    policy: &VertexHttpPolicy,
) -> Result<MintedToken, MintError> {
    let assertion = key.signed_assertion().map_err(MintError::transient)?;
    let body = post_token_form(
        google_token_endpoint,
        &[
            ("grant_type", JWT_BEARER_GRANT_TYPE),
            ("assertion", assertion.as_str()),
        ],
        policy,
    )
    .await?;
    Ok(MintedToken {
        token: parse_access_token(&body).map_err(MintError::transient)?,
        updated_credentials: None,
    })
}

async fn mint_authorized_user(
    user: &AuthorizedUser,
    google_token_endpoint: &ValidatedEndpoint,
    policy: &VertexHttpPolicy,
) -> Result<MintedToken, MintError> {
    let body = post_token_form(
        google_token_endpoint,
        &[
            ("grant_type", "refresh_token"),
            ("client_id", user.client_id.as_str()),
            ("client_secret", user.client_secret.as_str()),
            ("refresh_token", user.refresh_token.as_str()),
        ],
        policy,
    )
    .await?;
    let token = parse_access_token(&body).map_err(MintError::transient)?;
    let updated_credentials = body
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(|rotated| {
            GoogleCredentials::AuthorizedUser(AuthorizedUser {
                client_id: user.client_id.clone(),
                client_secret: user.client_secret.clone(),
                refresh_token: rotated.to_string(),
            })
        });
    Ok(MintedToken {
        token,
        updated_credentials,
    })
}

async fn mint_compute_metadata(
    root: &ValidatedEndpoint,
    timeout: Duration,
    policy: &VertexHttpPolicy,
) -> Result<MintedToken, MintError> {
    let mut endpoint = root.clone();
    endpoint
        .url
        .set_path("/computeMetadata/v1/instance/service-accounts/default/token");
    endpoint
        .url
        .set_query(Some(&format!("scopes={CLOUD_PLATFORM_SCOPE}")));
    let (status, text) = metadata_get(&endpoint, timeout, policy)
        .await
        .map_err(MintError::transient)?;
    if status != StatusCode::OK {
        return Err(MintError::transient(format!(
            "the Compute Engine metadata server returned HTTP {} for the access token",
            status.as_u16()
        )));
    }
    let body: Value = serde_json::from_str(&text).map_err(|_| {
        MintError::transient(
            "the Compute Engine metadata server returned invalid JSON for the access token"
                .to_string(),
        )
    })?;
    Ok(MintedToken {
        token: parse_access_token(&body).map_err(MintError::transient)?,
        updated_credentials: None,
    })
}

impl ServiceAccountKey {
    fn signed_assertion(&self) -> Result<String, String> {
        let iat = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| "system clock is before the Unix epoch".to_string())?
            .as_secs();
        let claims = json!({
            "iat": iat,
            "exp": iat + JWT_LIFETIME_SECS,
            "iss": self.client_email,
            "aud": GOOGLE_OAUTH2_TOKEN_ENDPOINT,
            "scope": CLOUD_PLATFORM_SCOPE,
        });
        let mut header = Header::new(Algorithm::RS256);
        header.kid = self.private_key_id.clone();
        jsonwebtoken::encode(&header, &claims, &self.signing_key)
            .map_err(|_| "could not sign the service account assertion".to_string())
    }
}

pub(super) fn load_service_account_file(
    path: &Path,
) -> Result<(GoogleCredentials, Option<String>), String> {
    let info = read_json_file(path, "service account")?;
    let key = service_account_from_info(&info)?;
    Ok((
        GoogleCredentials::ServiceAccount(key),
        string_field(&info, "project_id"),
    ))
}

fn service_account_from_info(info: &Value) -> Result<ServiceAccountKey, String> {
    require_fields(
        info,
        &["client_email", "private_key", "token_uri"],
        "Service account",
    )?;
    let key = string_field(info, "private_key").unwrap_or_default();
    let signing_key = EncodingKey::from_rsa_pem(key.as_bytes()).map_err(|_| {
        "Service account private_key is not a valid PEM-encoded RSA key.".to_string()
    })?;
    Ok(ServiceAccountKey {
        client_email: string_field(info, "client_email").unwrap_or_default(),
        private_key_id: string_field(info, "private_key_id"),
        signing_key: Arc::new(signing_key),
    })
}

pub(super) fn authorized_user_from_info(info: &Value) -> Result<AuthorizedUser, String> {
    require_fields(
        info,
        &["client_id", "client_secret", "refresh_token"],
        "Authorized user",
    )?;
    Ok(AuthorizedUser {
        client_id: string_field(info, "client_id").unwrap_or_default(),
        client_secret: string_field(info, "client_secret").unwrap_or_default(),
        refresh_token: string_field(info, "refresh_token").unwrap_or_default(),
    })
}

fn load_adc_file(path: &Path, origin: &str) -> Result<(GoogleCredentials, Option<String>), String> {
    if !path.exists() {
        return Err(format!(
            "The credentials file named by {origin} was not found."
        ));
    }
    let info = read_json_file(path, "credentials")?;
    match info.get("type").and_then(Value::as_str) {
        Some("authorized_user") => Ok((
            GoogleCredentials::AuthorizedUser(authorized_user_from_info(&info)?),
            None,
        )),
        Some("service_account") => Ok((
            GoogleCredentials::ServiceAccount(service_account_from_info(&info)?),
            string_field(&info, "project_id"),
        )),
        Some(
            kind @ ("external_account"
            | "external_account_authorized_user"
            | "impersonated_service_account"
            | "gdch_service_account"),
        ) => Err(format!(
            "The {origin} credentials have type '{kind}', which this Rust port does not \
             support. Use a service account key (VERTEX_CREDENTIALS_PATH) or \
             'gcloud auth application-default login'."
        )),
        _ => Err(format!(
            "The {origin} credentials file does not have a valid type. Expected one of \
             authorized_user, service_account."
        )),
    }
}

pub(super) async fn application_default(
    env: &EnvLookup,
    policy: &VertexHttpPolicy,
    project_known: bool,
    explicit_file: Option<&Path>,
) -> Result<(GoogleCredentials, Option<String>), String> {
    let explicit_project =
        raw_env_value(env, "GOOGLE_CLOUD_PROJECT").or_else(|| raw_env_value(env, "GCLOUD_PROJECT"));
    let skip_gcloud = project_known || explicit_project.is_some();
    let sdk_path = cloud_sdk_adc_path(env);

    let (credentials, project) = match explicit_file {
        Some(file) if sdk_path.as_deref() != Some(file) => {
            load_adc_file(file, "GOOGLE_APPLICATION_CREDENTIALS")?
        }
        _ => match sdk_path.and_then(existing_file) {
            Some(path) => {
                tracing::debug!("Vertex ADC: using the Cloud SDK credentials file");
                let (credentials, project) = load_adc_file(&path, "Cloud SDK")?;
                let project = match project {
                    Some(project) => Some(project),
                    None if skip_gcloud => None,
                    None => gcloud_config_project(policy.gcloud_timeout).await,
                };
                (credentials, project)
            }
            None => load_metadata_adc(env, policy).await?,
        },
    };
    Ok((credentials, explicit_project.or(project)))
}

fn existing_file(path: PathBuf) -> Option<PathBuf> {
    path.is_file().then_some(path)
}

async fn load_metadata_adc(
    env: &EnvLookup,
    policy: &VertexHttpPolicy,
) -> Result<(GoogleCredentials, Option<String>), String> {
    let Some(root) = metadata_server_available(env, policy).await? else {
        return Err(ADC_NOT_FOUND.to_string());
    };
    tracing::debug!("Vertex ADC: using the Compute Engine metadata server");
    let timeout = metadata_timeout(env);
    let project = metadata_project_id(&root, timeout, policy).await;
    Ok((
        GoogleCredentials::ComputeMetadata { root, timeout },
        project,
    ))
}

pub(super) fn has_local_adc(env: &EnvLookup) -> bool {
    cloud_sdk_adc_path(env).and_then(existing_file).is_some()
        || (env("NO_GCE_CHECK").as_deref() != Some("true")
            && (["GCE_METADATA_HOST", "GCE_METADATA_ROOT", "GCE_METADATA_IP"]
                .into_iter()
                .any(|key| raw_env_value(env, key).is_some())
                || gce_product_name()))
}

fn cloud_sdk_adc_path(env: &EnvLookup) -> Option<PathBuf> {
    cloud_sdk_adc_path_for(env, cfg!(windows))
}

pub(super) fn cloud_sdk_adc_path_for(env: &EnvLookup, is_windows: bool) -> Option<PathBuf> {
    let config_dir = match env("CLOUDSDK_CONFIG") {
        Some(dir) => PathBuf::from(dir),
        None if is_windows => match env("APPDATA") {
            Some(appdata) => PathBuf::from(appdata).join("gcloud"),
            None => {
                let drive = env("SystemDrive").unwrap_or_else(|| "C:".to_string());
                PathBuf::from(format!("{drive}\\")).join("gcloud")
            }
        },
        None => env("HOME")
            .map(PathBuf::from)
            .or_else(dirs::home_dir)?
            .join(".config")
            .join("gcloud"),
    };
    Some(config_dir.join(ADC_FILENAME))
}

#[tracing::instrument(skip_all)]
pub(super) async fn post_token_form(
    endpoint: &ValidatedEndpoint,
    form: &[(&str, &str)],
    policy: &VertexHttpPolicy,
) -> Result<Value, MintError> {
    let deadline = compute_deadline(policy.token_total_timeout).map_err(MintError::transient)?;
    let client = build_client(endpoint, false, policy, deadline).map_err(MintError::transient)?;
    let mut attempt = 1;
    loop {
        let req = client.post(endpoint.url.clone()).form(form);
        let resp = send_bounded_response(req, policy.max_token_bytes, policy, deadline)
            .await
            .map_err(|err| MintError::transient(token_transport_error(err)))?;
        let body = serde_json::from_slice::<Value>(&resp.body).unwrap_or(Value::Null);
        if resp.status == StatusCode::OK {
            return Ok(body);
        }
        let retryable = RETRYABLE_STATUS_CODES.contains(&resp.status.as_u16())
            || ["error", "error_description"].iter().any(|field| {
                body.get(field)
                    .and_then(Value::as_str)
                    .is_some_and(|code| RETRYABLE_ERROR_CODES.contains(&code))
            });
        if !retryable
            || attempt >= TOKEN_ENDPOINT_ATTEMPTS
            || !sleep_bounded_backoff(attempt, policy, deadline).await
        {
            let code = known_oauth_error_code(&body);
            let permanent_rejection = !retryable
                && resp.status.is_client_error()
                && matches!(code, Some("invalid_grant" | "invalid_client"));
            return Err(MintError {
                message: format_token_endpoint_error(resp.status, code),
                permanent_rejection,
            });
        }
        tracing::warn!(
            "Google token endpoint returned HTTP {} (attempt {attempt} of {TOKEN_ENDPOINT_ATTEMPTS}); retrying",
            resp.status.as_u16()
        );
        attempt += 1;
    }
}

fn token_transport_error(err: BoundedHttpError) -> String {
    match err {
        BoundedHttpError::TimedOut => "token request timed out".to_string(),
        BoundedHttpError::BodyTooLarge => "token response exceeded size limit".to_string(),
        BoundedHttpError::Transport | BoundedHttpError::BodyRead => {
            "token request failed".to_string()
        }
    }
}

fn read_json_file(path: &Path, kind: &str) -> Result<Value, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|err| format!("could not read the {kind} file: {}", err.kind()))?;
    match serde_json::from_str::<Value>(&raw) {
        Ok(value @ Value::Object(_)) => Ok(value),
        _ => Err(format!("The {kind} file is not a valid JSON object.")),
    }
}

fn require_fields(info: &Value, fields: &[&str], kind: &str) -> Result<(), String> {
    let missing: Vec<&str> = fields
        .iter()
        .copied()
        .filter(|field| string_field(info, field).is_none())
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "{kind} info was not in the expected format, missing fields {}.",
            missing.join(", ")
        ))
    }
}

fn string_field(info: &Value, field: &str) -> Option<String> {
    info.get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}
