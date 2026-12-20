//! Strict asymmetric JWT/JWK verification and allowlist checks for dashboard OIDC.

use jsonwebtoken::jwk::{
    AlgorithmParameters, EllipticCurve, Jwk, JwkSet, KeyAlgorithm, KeyOperations, PublicKeyUse,
};
use jsonwebtoken::{decode, decode_header, Algorithm, DecodingKey, Validation};
use subtle::ConstantTimeEq;

use super::{Audience, DashboardIdTokenClaims, DashboardOidcConfig};

pub(super) const CLOCK_SKEW_LEEWAY_SECONDS: u64 = 60;

fn expected_key_algorithm(alg: Algorithm) -> Option<KeyAlgorithm> {
    match alg {
        Algorithm::RS256 => Some(KeyAlgorithm::RS256),
        Algorithm::RS384 => Some(KeyAlgorithm::RS384),
        Algorithm::RS512 => Some(KeyAlgorithm::RS512),
        Algorithm::ES256 => Some(KeyAlgorithm::ES256),
        Algorithm::ES384 => Some(KeyAlgorithm::ES384),
        _ => None,
    }
}

fn validate_jwk_for_algorithm(
    jwk: &Jwk,
    alg: Algorithm,
    expected: KeyAlgorithm,
) -> Result<(), String> {
    let key_matches = match (&jwk.algorithm, alg) {
        (AlgorithmParameters::RSA(_), Algorithm::RS256 | Algorithm::RS384 | Algorithm::RS512) => {
            true
        }
        (AlgorithmParameters::EllipticCurve(ec), Algorithm::ES256) => {
            ec.curve == EllipticCurve::P256
        }
        (AlgorithmParameters::EllipticCurve(ec), Algorithm::ES384) => {
            ec.curve == EllipticCurve::P384
        }
        _ => false,
    };
    if !key_matches {
        return Err("OIDC signing key is incompatible with token algorithm".to_string());
    }
    if let Some(key_use) = jwk.common.public_key_use.as_ref() {
        if *key_use != PublicKeyUse::Signature {
            return Err("OIDC signing key use is not signature".to_string());
        }
    }
    if let Some(ops) = jwk.common.key_operations.as_ref() {
        if ops.as_slice() != [KeyOperations::Verify] {
            return Err("OIDC signing key does not permit verification".to_string());
        }
    }
    if let Some(key_alg) = jwk.common.key_algorithm {
        if key_alg != expected {
            return Err("OIDC signing key algorithm mismatch".to_string());
        }
    }
    Ok(())
}

pub(super) fn select_jwk<'a>(
    set: &'a JwkSet,
    kid: Option<&str>,
    alg: Algorithm,
) -> Result<&'a Jwk, String> {
    let expected = expected_key_algorithm(alg)
        .ok_or_else(|| "OIDC token uses an unsupported signing algorithm".to_string())?;
    let jwk = match kid {
        Some(kid) => {
            if kid.trim().is_empty() {
                return Err("OIDC token signing key identifier is invalid".to_string());
            }
            let matches: Vec<&Jwk> = set
                .keys
                .iter()
                .filter(|candidate| candidate.common.key_id.as_deref() == Some(kid))
                .collect();
            match matches.as_slice() {
                [] => return Err("OIDC signing key not found".to_string()),
                [only] => *only,
                _ => {
                    return Err("OIDC JWKS contains duplicate signing key identifier".to_string());
                }
            }
        }
        None => match set.keys.as_slice() {
            [] => return Err("OIDC JWKS contains no signing keys".to_string()),
            [only] if only.common.key_id.is_none() => only,
            [_] => return Err("OIDC token is missing required key identifier".to_string()),
            _ => return Err("OIDC token is missing key identifier for multi-key JWKS".to_string()),
        },
    };
    validate_jwk_for_algorithm(jwk, alg, expected)?;
    Ok(jwk)
}

pub(super) fn audience_matches_client(aud: &Audience, client_id: &str) -> bool {
    match aud {
        Audience::One(entry) => entry == client_id,
        Audience::Many(auds) => !auds.is_empty() && auds.iter().all(|entry| entry == client_id),
    }
}

fn validate_authorized_party(
    claims: &DashboardIdTokenClaims,
    client_id: &str,
) -> Result<(), String> {
    match claims.azp.as_deref() {
        Some(azp) if azp != client_id => Err("OIDC token authorized party mismatch".to_string()),
        None if matches!(&claims.aud, Audience::Many(auds) if auds.len() > 1) => {
            Err("OIDC token authorized party required".to_string())
        }
        _ => Ok(()),
    }
}

fn validate_nonce(actual: Option<&str>, expected_nonce: Option<&str>) -> Result<(), String> {
    let Some(expected) = expected_nonce else {
        return Ok(());
    };
    let matches = actual.is_some_and(|got| bool::from(got.as_bytes().ct_eq(expected.as_bytes())));
    if !matches {
        return Err("OIDC token nonce mismatch".to_string());
    }
    Ok(())
}

fn validate_claims(
    claims: &DashboardIdTokenClaims,
    config: &DashboardOidcConfig,
    expected_nonce: Option<&str>,
    now_secs: u64,
) -> Result<(), String> {
    if claims.sub.trim().is_empty() {
        return Err("OIDC token subject is empty".to_string());
    }
    if !audience_matches_client(&claims.aud, &config.client_id) {
        return Err("OIDC token contains untrusted audience".to_string());
    }
    validate_authorized_party(claims, &config.client_id)?;
    let Some(iat) = claims.iat else {
        return Err("OIDC token is missing issued-at claim".to_string());
    };
    if iat > now_secs.saturating_add(CLOCK_SKEW_LEEWAY_SECONDS) {
        return Err("OIDC token issued in the future".to_string());
    }
    validate_nonce(claims.nonce.as_deref(), expected_nonce)
}

pub fn verify_id_token_with_jwks(
    token: &str,
    jwks: &JwkSet,
    config: &DashboardOidcConfig,
    expected_nonce: Option<&str>,
) -> Result<DashboardIdTokenClaims, String> {
    let now_secs = u64::try_from(jiff::Timestamp::now().as_second()).unwrap_or(0);
    verify_id_token_with_jwks_at(token, jwks, config, expected_nonce, now_secs)
}

pub(super) fn verify_id_token_with_jwks_at(
    token: &str,
    jwks: &JwkSet,
    config: &DashboardOidcConfig,
    expected_nonce: Option<&str>,
    now_secs: u64,
) -> Result<DashboardIdTokenClaims, String> {
    let header = decode_header(token).map_err(|_| "OIDC token header invalid".to_string())?;
    let jwk = select_jwk(jwks, header.kid.as_deref(), header.alg)?;
    let key = DecodingKey::from_jwk(jwk).map_err(|_| "OIDC signing key is invalid".to_string())?;
    let mut validation = Validation::new(header.alg);
    validation.validate_exp = true;
    validation.validate_nbf = true;
    validation.leeway = CLOCK_SKEW_LEEWAY_SECONDS;
    validation.set_audience(&[config.client_id.as_str()]);
    validation.set_issuer(&[config.issuer.as_str()]);
    validation.required_spec_claims.insert("aud".to_string());
    validation.required_spec_claims.insert("exp".to_string());
    validation.required_spec_claims.insert("iss".to_string());
    validation.required_spec_claims.insert("sub".to_string());
    let claims = decode::<DashboardIdTokenClaims>(token, &key, &validation)
        .map_err(|_| "OIDC token rejected".to_string())?
        .claims;
    validate_claims(&claims, config, expected_nonce, now_secs)?;
    Ok(claims)
}

pub(super) fn claim_allowed(claims: &DashboardIdTokenClaims, config: &DashboardOidcConfig) -> bool {
    if config.allowed_emails.is_empty() && config.allowed_domains.is_empty() {
        return true;
    }
    if claims.email_verified != Some(true) {
        return false;
    }
    let Some(email) = claims.email.as_deref().map(str::to_ascii_lowercase) else {
        return false;
    };
    if config.allowed_emails.contains(&email) {
        return true;
    }
    let Some((_, domain)) = email.rsplit_once('@') else {
        return false;
    };
    config.allowed_domains.contains(domain)
}
