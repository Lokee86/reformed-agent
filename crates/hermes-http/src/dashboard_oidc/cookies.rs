//! Signed cookie helpers and HTTP response helpers for dashboard OIDC.

use axum::http::header::{CACHE_CONTROL, COOKIE, LOCATION, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hmac::{Hmac, Mac};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;
use sha2::Sha256;

use super::{DashboardOidcConfig, DashboardSessionClaims, SESSION_COOKIE};

type HmacSha256 = Hmac<Sha256>;

pub fn verify_session_from_headers(
    headers: &HeaderMap,
    config: &DashboardOidcConfig,
) -> Result<DashboardSessionClaims, String> {
    let raw = cookie_value(headers, SESSION_COOKIE)
        .ok_or_else(|| "session cookie missing".to_string())?;
    let session: DashboardSessionClaims = verify_signed_json(raw, config.session_secret())?;
    if session.exp <= jiff::Timestamp::now().as_second() {
        return Err("session expired".to_string());
    }
    if session.iss != config.issuer {
        return Err("session issuer mismatch".to_string());
    }
    Ok(session)
}

pub(super) fn sign_cookie<T: Serialize>(
    name: &str,
    payload: &T,
    secret: &[u8],
    max_age_seconds: i64,
    secure: bool,
) -> String {
    let value = sign_json(payload, secret);
    let secure_attr = if secure { "; Secure" } else { "" };
    format!(
        "{name}={value}; Path=/; Max-Age={max_age_seconds}; HttpOnly; SameSite=Lax{secure_attr}"
    )
}

pub(crate) fn sign_json<T: Serialize>(payload: &T, secret: &[u8]) -> String {
    let body = serde_json::to_vec(payload).expect("OIDC cookie payload is serializable");
    let body_b64 = URL_SAFE_NO_PAD.encode(body);
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC-SHA256 accepts any key length");
    mac.update(body_b64.as_bytes());
    let sig = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
    format!("{body_b64}.{sig}")
}

pub(super) fn verify_signed_json<T: DeserializeOwned>(
    value: &str,
    secret: &[u8],
) -> Result<T, String> {
    let (body_b64, sig_b64) = value
        .split_once('.')
        .ok_or_else(|| "signed cookie is malformed".to_string())?;
    let expected = URL_SAFE_NO_PAD
        .decode(sig_b64.as_bytes())
        .map_err(|_| "signed cookie signature is malformed".to_string())?;
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC-SHA256 accepts any key length");
    mac.update(body_b64.as_bytes());
    mac.verify_slice(&expected)
        .map_err(|_| "signed cookie signature mismatch".to_string())?;
    let body = URL_SAFE_NO_PAD
        .decode(body_b64.as_bytes())
        .map_err(|_| "signed cookie body is malformed".to_string())?;
    serde_json::from_slice::<T>(&body).map_err(|_| "signed cookie payload invalid".to_string())
}

fn cookie_in_header<'a>(raw: &'a str, name: &str) -> Option<&'a str> {
    raw.split(';')
        .filter_map(|part| part.trim().split_once('='))
        .find_map(|(key, value)| (key == name).then_some(value))
}

pub(super) fn cookie_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|header| header.to_str().ok())
        .find_map(|raw| cookie_in_header(raw, name))
}

pub(super) fn clear_cookie_with_security(response: &mut Response, name: &str, secure: bool) {
    let secure_attr = if secure { "; Secure" } else { "" };
    let cookie = format!("{name}=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax{secure_attr}");
    if let Ok(mut value) = HeaderValue::from_str(&cookie) {
        value.set_sensitive(true);
        response.headers_mut().append(SET_COOKIE, value);
    }
}

#[cfg(test)]
pub(super) fn clear_cookie(response: &mut Response, name: &str) {
    clear_cookie_with_security(response, name, false);
}

pub(super) fn redirect_with_cookie(location: &str, cookie: &str) -> Response {
    let mut response = (StatusCode::FOUND, "").into_response();
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Ok(mut value) = HeaderValue::from_str(location) {
        value.set_sensitive(true);
        response.headers_mut().insert(LOCATION, value);
    }
    if let Ok(mut value) = HeaderValue::from_str(cookie) {
        value.set_sensitive(true);
        response.headers_mut().append(SET_COOKIE, value);
    }
    response
}

pub(super) fn json_response(status: StatusCode, payload: Value) -> Response {
    let mut response = (status, axum::Json(payload)).into_response();
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}
