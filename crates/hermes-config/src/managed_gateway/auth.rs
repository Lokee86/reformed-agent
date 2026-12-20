//! Nous OAuth subscriber-token reader, ported from
//! `tools/managed_tool_gateway.py::read_nous_access_token`.
//!
//! Lookup precedence (highest first):
//!
//! 1. `TOOL_GATEWAY_USER_TOKEN` — explicit override (most useful in CI /
//!    integration tests).
//! 2. `auth.json::providers.nous.access_token`, **only when not expiring**
//!    — i.e. `expires_at` is more than `_REFRESH_SKEW` seconds away.
//! 3. A user-supplied refresh hook ([`TokenReader`]). The Python reference
//!    refreshes the OAuth token via the Nous OAuth flow inside
//!    `hermes_cli.auth.resolve_nous_access_token`; in the Rust workspace we
//!    expose this as an injectable trait so the CLI can wire in a real
//!    refresh implementation without `hermes-config` taking a dependency on
//!    `hermes-cli`.
//! 4. The cached (potentially-expiring) token, as a last-resort fallback.
//!    Matches Python's behaviour when the refresh path raises.

use std::path::{Path, PathBuf};

use jiff::Timestamp;
use serde_json::Value;

/// Skew applied to `expires_at` checks. Tokens whose remaining lifetime is
/// at or below this many seconds are considered "expiring" and trigger a
/// refresh.
pub const NOUS_ACCESS_TOKEN_REFRESH_SKEW_SECONDS: i64 = 120;

/// Env var that lets operators bypass `auth.json` entirely.
const TOKEN_OVERRIDE_ENV: &str = "TOOL_GATEWAY_USER_TOKEN";

/// Parsed view of `auth.json::providers.nous`, returned by
/// [`read_nous_provider_state`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NousProviderState {
    pub access_token: Option<String>,
    pub expires_at: Option<String>,
}

/// Pluggable refresh hook. The CLI layer can register one that drives the
/// Nous OAuth refresh flow; absent a registration, we degrade gracefully.
pub trait TokenReader: Send + Sync {
    /// Refresh and return the current access token, if available.
    fn refresh(&self, skew_seconds: i64) -> Option<String>;
}

/// Resolve the Hermes auth-store path the CLI writes: `HERMES_AUTH_FILE` when set, else the
/// profile's `auth.json`.
fn auth_json_path() -> PathBuf {
    crate::paths::auth_json_override().unwrap_or_else(crate::paths::auth_json_path)
}

/// Reads a Hermes credential store such as `auth.json`, without the byte order mark some
/// editors save, which JSON parsers refuse. On Windows a reader that opens it while
/// another process's save swaps it in, or while a scanner holds it without read sharing, gets a
/// sharing violation (32) or access denied (5), though the file is intact a moment later; those
/// are retried for about 0.5 s, so a real ACL denial still fails, just later. Every other error,
/// and every error elsewhere, fails at once.
pub fn read_store_text(path: &Path) -> std::io::Result<String> {
    let mut text = read_retrying(path)?;
    if text.starts_with('\u{feff}') {
        text.replace_range(..'\u{feff}'.len_utf8(), "");
    }
    Ok(text)
}

fn read_retrying(path: &Path) -> std::io::Result<String> {
    #[cfg(windows)]
    for delay_ms in [20, 40, 80, 100, 100, 100] {
        match std::fs::read_to_string(path) {
            Err(e) if matches!(e.raw_os_error(), Some(5 | 32)) => {
                std::thread::sleep(jittered(delay_ms))
            }
            done => return done,
        }
    }
    std::fs::read_to_string(path)
}

/// `delay_ms` plus up to half again, so concurrent readers do not retry in step.
#[cfg(windows)]
fn jittered(delay_ms: u64) -> std::time::Duration {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| u64::from(since.subsec_nanos()));
    std::time::Duration::from_millis(delay_ms)
        + std::time::Duration::from_nanos(nanos % (delay_ms * 500_000))
}

/// Read `providers.nous` out of `auth.json`. Returns `Default` (all-`None`)
/// when the file is missing or malformed — never panics, never propagates
/// errors. Mirrors Python's `_read_nous_provider_state`.
pub fn read_nous_provider_state() -> NousProviderState {
    let path = auth_json_path();
    let raw = match read_store_text(&path) {
        Ok(raw) => raw,
        Err(_) => return NousProviderState::default(),
    };
    let value: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(_) => return NousProviderState::default(),
    };
    hermes_core::secret_values::register_credential_json("auth", &value);
    let providers = match value.get("providers") {
        Some(Value::Object(map)) => map,
        _ => return NousProviderState::default(),
    };
    let nous = match providers.get("nous") {
        Some(Value::Object(map)) => map,
        _ => return NousProviderState::default(),
    };
    NousProviderState {
        access_token: nous
            .get("access_token")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        expires_at: nous
            .get("expires_at")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
    }
}

/// Parse an ISO-8601 timestamp like Python's `datetime.fromisoformat`.
/// Accepts a trailing `Z` (UTC) and naive timestamps (interpreted as UTC).
fn parse_timestamp(value: &str) -> Option<Timestamp> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalised = if let Some(without_z) = trimmed.strip_suffix('Z') {
        format!("{without_z}+00:00")
    } else {
        trimmed.to_string()
    };
    if let Some(at) = hermes_core::time::parse_rfc3339(&normalised) {
        return Some(at);
    }
    jiff::civil::DateTime::strptime("%Y-%m-%dT%H:%M:%S", trimmed)
        .and_then(|naive| naive.to_zoned(jiff::tz::TimeZone::UTC))
        .map(|at| at.timestamp())
        .ok()
}

/// Returns true when the cached token expires within `skew_seconds` (or
/// has no parseable `expires_at`, matching Python).
fn access_token_is_expiring(expires_at: Option<&str>, skew_seconds: i64) -> bool {
    let raw = match expires_at {
        Some(s) => s,
        None => return true,
    };
    let parsed = match parse_timestamp(raw) {
        Some(dt) => dt,
        None => return true,
    };
    let remaining = parsed.duration_since(Timestamp::now()).as_secs();
    remaining <= skew_seconds.max(0)
}

/// Read a Nous OAuth subscriber access token.
///
/// Returns `None` when no token can be sourced from any layer. The
/// optional `reader` is invoked when the cached token is missing or close
/// to expiry; pass `None` to skip refresh (tests, server contexts without
/// the CLI loaded).
pub fn read_nous_access_token(reader: Option<&dyn TokenReader>) -> Option<String> {
    if let Ok(explicit) = std::env::var(TOKEN_OVERRIDE_ENV) {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }

    let state = read_nous_provider_state();
    let cached = state
        .access_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());

    if let Some(ref tok) = cached {
        if !access_token_is_expiring(
            state.expires_at.as_deref(),
            NOUS_ACCESS_TOKEN_REFRESH_SKEW_SECONDS,
        ) {
            return Some(tok.clone());
        }
    }

    if let Some(reader) = reader {
        if let Some(refreshed) = reader.refresh(NOUS_ACCESS_TOKEN_REFRESH_SKEW_SECONDS) {
            let trimmed = refreshed.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }

    cached
}

/// Read the currently cached Nous OAuth subscriber access token without
/// expiry checks or refresh callbacks.
///
/// Availability probes use this lighter path so slow/interactive refresh
/// mechanisms never run while merely deciding whether a managed gateway is
/// present. Actual request paths should continue to call
/// [`read_nous_access_token`] so they can use fresh credentials when a
/// caller wires in a refresh-capable [`TokenReader`].
pub fn peek_nous_access_token() -> Option<String> {
    if let Ok(explicit) = std::env::var(TOKEN_OVERRIDE_ENV) {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }

    read_nous_provider_state()
        .access_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::managed_gateway::test_lock;
    use serde_json::json;

    const AUTH_FILE_ENV: &str = "HERMES_AUTH_FILE";

    /// Sets `HERMES_HOME` to a tempdir and writes an optional `auth.json`.
    /// Restored when the guard drops.
    struct AuthGuard {
        _tmp: tempfile::TempDir,
        original_home: Option<String>,
        original_token: Option<String>,
        original_auth_file: Option<String>,
        _g: std::sync::MutexGuard<'static, ()>,
    }

    impl AuthGuard {
        fn new(auth_json: Option<&Value>) -> Self {
            let g = test_lock::lock();
            let tmp = tempfile::tempdir().unwrap();
            let original_home = std::env::var("HERMES_HOME").ok();
            let original_token = std::env::var(TOKEN_OVERRIDE_ENV).ok();
            let original_auth_file = std::env::var(AUTH_FILE_ENV).ok();

            std::env::set_var("HERMES_HOME", tmp.path());
            std::env::remove_var(TOKEN_OVERRIDE_ENV);
            std::env::remove_var(AUTH_FILE_ENV);

            if let Some(payload) = auth_json {
                let path = tmp.path().join("auth.json");
                std::fs::write(&path, serde_json::to_vec_pretty(payload).unwrap()).unwrap();
            }

            Self {
                _tmp: tmp,
                original_home,
                original_token,
                original_auth_file,
                _g: g,
            }
        }
    }

    impl Drop for AuthGuard {
        fn drop(&mut self) {
            restore_var("HERMES_HOME", self.original_home.take());
            restore_var(TOKEN_OVERRIDE_ENV, self.original_token.take());
            restore_var(AUTH_FILE_ENV, self.original_auth_file.take());
        }
    }

    fn restore_var(key: &str, value: Option<String>) {
        value.map_or_else(|| std::env::remove_var(key), |v| std::env::set_var(key, v));
    }

    fn iso_seconds_from_now(secs: i64) -> String {
        format!("{:.0}", hermes_core::time::now_plus_secs(secs))
    }

    #[test]
    fn parse_timestamp_accepts_z_and_offset() {
        let dt1 = parse_timestamp("2024-01-01T12:00:00Z").unwrap();
        let dt2 = parse_timestamp("2024-01-01T12:00:00+00:00").unwrap();
        assert_eq!(dt1, dt2);
        assert!(parse_timestamp("not a date").is_none());
        assert!(parse_timestamp("").is_none());
    }

    #[test]
    fn parse_timestamp_naive_assumed_utc() {
        let dt = parse_timestamp("2024-01-01T12:00:00").unwrap();
        assert_eq!(hermes_core::time::rfc3339(dt), "2024-01-01T12:00:00+00:00");
    }

    #[test]
    fn expiring_when_no_timestamp() {
        assert!(access_token_is_expiring(None, 60));
        assert!(access_token_is_expiring(Some(""), 60));
        assert!(access_token_is_expiring(Some("garbage"), 60));
    }

    #[test]
    fn expiring_when_within_skew() {
        let near = iso_seconds_from_now(30);
        assert!(access_token_is_expiring(Some(&near), 60));

        let far = iso_seconds_from_now(3600);
        assert!(!access_token_is_expiring(Some(&far), 60));
    }

    #[test]
    fn read_state_returns_default_when_missing() {
        let _g = AuthGuard::new(None);
        assert_eq!(read_nous_provider_state(), NousProviderState::default());
    }

    #[test]
    fn read_state_returns_default_when_malformed() {
        // Each AuthGuard holds the global env lock — drop the first before
        // creating the second to avoid a self-deadlock.
        {
            let _g = AuthGuard::new(Some(&json!({"providers": "garbage"})));
            assert_eq!(read_nous_provider_state(), NousProviderState::default());
        }
        {
            let _g = AuthGuard::new(Some(&json!({"providers": {"nous": "still bad"}})));
            assert_eq!(read_nous_provider_state(), NousProviderState::default());
        }
    }

    #[test]
    fn read_state_returns_provider_block() {
        let payload = json!({
            "providers": {
                "nous": {
                    "access_token": "tok-1",
                    "expires_at": "2099-01-01T00:00:00Z",
                    "extra": "ignored"
                }
            }
        });
        let _g = AuthGuard::new(Some(&payload));
        let state = read_nous_provider_state();
        assert_eq!(state.access_token.as_deref(), Some("tok-1"));
        assert_eq!(state.expires_at.as_deref(), Some("2099-01-01T00:00:00Z"));
    }

    #[test]
    fn read_state_follows_the_auth_file_override() {
        let home = json!({"providers": {"nous": {"access_token": "home-tok"}}});
        let _g = AuthGuard::new(Some(&home));
        let other = tempfile::tempdir().unwrap();
        let path = other.path().join("override.json");
        let payload = json!({"providers": {"nous": {"access_token": "override-tok"}}});
        std::fs::write(&path, serde_json::to_vec(&payload).unwrap()).unwrap();
        std::env::set_var(AUTH_FILE_ENV, &path);

        assert_eq!(
            read_nous_provider_state().access_token.as_deref(),
            Some("override-tok")
        );
    }

    #[test]
    fn peek_returns_cached_token_without_expiry_validation() {
        let payload = json!({
            "providers": {
                "nous": {
                    "access_token": "stale-tok",
                    "expires_at": iso_seconds_from_now(-3600),
                }
            }
        });
        let _g = AuthGuard::new(Some(&payload));
        assert_eq!(peek_nous_access_token(), Some("stale-tok".to_string()));
    }

    #[test]
    fn explicit_env_override_wins() {
        let payload = json!({
            "providers": {"nous": {"access_token": "from-disk"}}
        });
        let _g = AuthGuard::new(Some(&payload));
        std::env::set_var(TOKEN_OVERRIDE_ENV, "  override-token  ");
        assert_eq!(
            read_nous_access_token(None),
            Some("override-token".to_string())
        );
    }

    #[test]
    fn peek_env_override_wins_over_disk() {
        let payload = json!({
            "providers": {"nous": {"access_token": "from-disk"}}
        });
        let _g = AuthGuard::new(Some(&payload));
        std::env::set_var(TOKEN_OVERRIDE_ENV, "  override-token  ");
        assert_eq!(peek_nous_access_token(), Some("override-token".to_string()));
    }

    #[test]
    fn returns_cached_token_when_far_from_expiry() {
        let payload = json!({
            "providers": {
                "nous": {
                    "access_token": "fresh-tok",
                    "expires_at": iso_seconds_from_now(3600),
                }
            }
        });
        let _g = AuthGuard::new(Some(&payload));
        assert_eq!(read_nous_access_token(None), Some("fresh-tok".to_string()));
    }

    #[test]
    fn calls_refresh_when_token_expiring() {
        struct StubReader;
        impl TokenReader for StubReader {
            fn refresh(&self, _: i64) -> Option<String> {
                Some("refreshed-tok".into())
            }
        }
        let payload = json!({
            "providers": {
                "nous": {
                    "access_token": "old-tok",
                    "expires_at": iso_seconds_from_now(10),
                }
            }
        });
        let _g = AuthGuard::new(Some(&payload));
        assert_eq!(
            read_nous_access_token(Some(&StubReader)),
            Some("refreshed-tok".to_string())
        );
    }

    #[test]
    fn falls_back_to_cached_token_when_refresh_returns_none() {
        struct StubReader;
        impl TokenReader for StubReader {
            fn refresh(&self, _: i64) -> Option<String> {
                None
            }
        }
        let payload = json!({
            "providers": {
                "nous": {
                    "access_token": "stale-tok",
                    "expires_at": iso_seconds_from_now(10),
                }
            }
        });
        let _g = AuthGuard::new(Some(&payload));
        assert_eq!(
            read_nous_access_token(Some(&StubReader)),
            Some("stale-tok".to_string())
        );
    }

    #[test]
    fn returns_none_when_nothing_configured() {
        let _g = AuthGuard::new(None);
        assert_eq!(read_nous_access_token(None), None);
    }

    #[test]
    fn no_refresh_when_reader_absent_and_token_expiring() {
        let payload = json!({
            "providers": {
                "nous": {
                    "access_token": "stale-tok",
                    "expires_at": iso_seconds_from_now(10),
                }
            }
        });
        let _g = AuthGuard::new(Some(&payload));
        assert_eq!(read_nous_access_token(None), Some("stale-tok".to_string()));
    }

    // Fixture tokens are built at run time, so no source line looks like a
    // credential to a secret scanner.
    #[test]
    fn read_state_registers_the_tokens_for_masking() {
        let access = format!("gateway-nous-access-{}", "1".repeat(12));
        let refresh = format!("gateway-nous-refresh-{}", "2".repeat(12));
        let payload = json!({"providers": {"nous": {
            "access_token": access,
            "refresh_token": refresh
        }}});
        let _g = AuthGuard::new(Some(&payload));

        read_nous_provider_state();

        for token in [&access, &refresh] {
            assert!(
                hermes_core::secret_values::find(token).is_some(),
                "{token} is not masked"
            );
        }
    }

    // Under the first retry delay, so a retried read would show.
    #[test]
    fn read_store_text_fails_at_once_on_a_missing_file() {
        let tmp = tempfile::tempdir().unwrap();
        let started = std::time::Instant::now();
        let err = read_store_text(&tmp.path().join("auth.json")).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        assert!(started.elapsed() < std::time::Duration::from_millis(20));
    }

    #[test]
    fn read_store_text_drops_a_byte_order_mark() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("auth.json");
        std::fs::write(&path, "\u{feff}{\"providers\": {}}").unwrap();
        assert_eq!(read_store_text(&path).unwrap(), "{\"providers\": {}}");
    }

    #[test]
    fn malformed_json_and_blank_tokens_return_default_or_cached() {
        struct BlankReader;
        impl TokenReader for BlankReader {
            fn refresh(&self, _: i64) -> Option<String> {
                Some("   ".into())
            }
        }

        let _g = AuthGuard::new(None);
        let auth_path = auth_json_path();
        std::fs::write(&auth_path, "{not json").unwrap();
        assert_eq!(read_nous_provider_state(), NousProviderState::default());

        std::env::set_var(TOKEN_OVERRIDE_ENV, "   ");
        assert_eq!(peek_nous_access_token(), None);
        assert_eq!(read_nous_access_token(Some(&BlankReader)), None);
    }

    #[cfg(windows)]
    #[test]
    fn read_store_text_waits_out_a_windows_sharing_hold() {
        use std::os::windows::fs::OpenOptionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("auth.json");
        std::fs::write(&path, "{\"providers\": {}}").unwrap();
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap_err().raw_os_error(),
            Some(32)
        );
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            drop(held);
        });
        assert_eq!(read_store_text(&path).unwrap(), "{\"providers\": {}}");
        release.join().unwrap();
    }

    // Reading a directory is access denied (5) on Windows: retried, then the last error returns.
    #[cfg(windows)]
    #[test]
    fn read_store_text_returns_a_lasting_denial_after_its_retries() {
        let tmp = tempfile::tempdir().unwrap();
        let started = std::time::Instant::now();
        let err = read_store_text(tmp.path()).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(5));
        assert!(started.elapsed() >= std::time::Duration::from_millis(440));
    }
}
