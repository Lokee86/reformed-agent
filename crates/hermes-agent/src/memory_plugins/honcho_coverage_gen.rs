use super::*;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

struct Recorded {
    request_line: String,
    body: String,
}

fn read_request(stream: &mut TcpStream) -> Recorded {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut header_end = None;
    let mut done = false;
    while !done {
        let n = stream.read(&mut chunk).unwrap_or(0);
        buf.extend_from_slice(&chunk[..n]);
        header_end = buf.windows(4).position(|w| w == b"\r\n\r\n");
        done = n == 0
            || header_end.is_some_and(|pos| {
                let head = String::from_utf8_lossy(&buf[..pos]).to_ascii_lowercase();
                let len = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                buf.len() >= pos + 4 + len
            });
    }
    let pos = header_end.unwrap_or(buf.len());
    let head = String::from_utf8_lossy(&buf[..pos]).to_string();
    let body = String::from_utf8_lossy(&buf[(pos + 4).min(buf.len())..]).to_string();
    let request_line = head.lines().next().unwrap_or("").to_string();
    Recorded { request_line, body }
}

fn spawn_server(responses: Vec<(u16, &'static str)>) -> (String, mpsc::Receiver<Recorded>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for (status, body) in responses {
            let (mut stream, _) = listener.accept().expect("accept");
            let req = read_request(&mut stream);
            let reason = if status == 200 { "OK" } else { "Error" };
            let resp = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
            let _ = tx.send(req);
        }
    });
    (format!("http://{addr}"), rx)
}

fn test_config(base_url: &str) -> HonchoConfig {
    HonchoConfig {
        api_key: String::new(),
        base_url: base_url.to_string(),
        enabled: true,
        recall_mode: "hybrid".to_string(),
        context_tokens: Some(800), // nosemgrep: codacy.yaml.security.hard-coded-tokens
        workspace_id: "ws".to_string(),
        peer_name: None,
        ai_peer: "hermes".to_string(),
        pin_user_peer: false,
        user_peer_aliases: HashMap::new(),
        runtime_peer_prefix: String::new(),
        timeout_secs: 10.0,
        endpoints: HashMap::new(),
        host_had_explicit_api_key: false,
        host: "hermes".to_string(),
        config_path: PathBuf::from("/nonexistent-honcho-dir/honcho.json"),
        oauth: None,
    }
}

fn plugin_with(config: HonchoConfig) -> HonchoMemoryPlugin {
    let plugin = HonchoMemoryPlugin::new();
    *plugin.config.lock().unwrap() = Some(config);
    *plugin.session_key.lock().unwrap() = "sess-1".to_string();
    plugin
}

fn cred(access: &str, expires_at: f64) -> HonchoOAuthCredential {
    HonchoOAuthCredential {
        access_token: access.to_string(), // nosemgrep: codacy.yaml.security.hard-coded-tokens
        refresh_token: "refresh-1".to_string(),
        expires_at,
        client_id: "client-1".to_string(),
        token_endpoint: "http://127.0.0.1:9/token".to_string(),
        scope: "write".to_string(),
        token_type: "Bearer".to_string(),
    }
}

fn parse(s: String) -> Value {
    serde_json::from_str(&s).expect("valid json output")
}

fn wait_for<F: Fn() -> bool>(f: F) -> bool {
    let mut ok = f();
    let mut tries = 0;
    while !ok && tries < 1000 {
        std::thread::sleep(Duration::from_millis(10));
        ok = f();
        tries += 1;
    }
    ok
}

const WAIT: Duration = Duration::from_secs(10);

// ---------------------------------------------------------------------------
// OAuth credential parsing
// ---------------------------------------------------------------------------

#[test]
fn from_host_block_rejects_non_oauth_token() {
    let block = json!({
        "apiKey": "plain-key",
        "oauth": {"refreshToken": "r", "tokenEndpoint": "e", "clientId": "c"}
    });
    assert!(HonchoOAuthCredential::from_host_block(&block).is_none());
}

#[test]
fn from_host_block_rejects_blank_fields() {
    let block = json!({
        "apiKey": "hch-at-abc",
        "oauth": {"refreshToken": "   ", "tokenEndpoint": "e", "clientId": "c"}
    });
    assert!(HonchoOAuthCredential::from_host_block(&block).is_none());
}

#[test]
fn from_host_block_parses_string_expiry_and_defaults() {
    let block = json!({
        "apiKey": "hch-at-abc",
        "oauth": {"refreshToken": "r", "tokenEndpoint": "https://e/token", "clientId": "c", "expiresAt": "1234.5"}
    });
    let parsed = HonchoOAuthCredential::from_host_block(&block).expect("credential");
    assert_eq!(parsed.expires_at, 1234.5);
    assert_eq!(parsed.scope, "write");
    assert_eq!(parsed.token_type, "Bearer");
    assert_eq!(parsed.access_token, "hch-at-abc");
}

#[test]
fn json_number_or_string_variants() {
    assert_eq!(
        json_number_or_string_as_f64(Some(&json!("12.5"))),
        Some(12.5)
    );
    assert_eq!(json_number_or_string_as_f64(Some(&json!("nope"))), None);
    assert_eq!(json_number_or_string_as_f64(Some(&json!(true))), None);
    assert_eq!(json_number_or_string_as_f64(None), None);
}

// ---------------------------------------------------------------------------
// Config loading
// ---------------------------------------------------------------------------

#[test]
fn from_config_file_reads_top_level_oauth_and_settings() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("honcho.json");
    std::fs::write(
        &path,
        json!({
            "apiKey": "hch-at-top",
            "oauth": {"refreshToken": "r", "tokenEndpoint": "https://auth.example/token", "clientId": "c", "expiresAt": 999},
            "baseUrl": "https://example.test/v1",
            "recallMode": "auto",
            "contextTokens": 10,
            "workspace": "ws-x",
            "endpoints": {"search": "/custom/search", "blank": "  ", "num": 5},
            "enabled": true
        })
        .to_string(),
    )
    .unwrap();
    let config = HonchoConfig::from_config_file(dir.path().to_str().unwrap());
    let oauth = config.oauth.as_ref().expect("oauth credential");
    assert_eq!(oauth.access_token, "hch-at-top");
    assert_eq!(oauth.refresh_token, "r");
    assert_eq!(config.config_path, path);
    assert_eq!(config.base_url, "https://example.test");
    assert_eq!(config.api_key, "hch-at-top");
    assert_eq!(config.recall_mode, "hybrid");
    assert_eq!(config.context_tokens, Some(32));
    assert_eq!(config.workspace_id, "ws-x");
    assert_eq!(
        config.endpoints.get("search").map(String::as_str),
        Some("/custom/search")
    );
    assert!(!config.endpoints.contains_key("blank"));
    assert!(!config.endpoints.contains_key("num"));
    assert!(config.enabled);
}

#[test]
fn apply_config_value_handles_edge_values() {
    let mut config = test_config("");
    HonchoConfig::apply_config_value(
        &mut config,
        &json!({
            "recallMode": "weird",
            "contextTokens": 100000,
            "workspace": "w2",
            "userPeerAliases": {"good": " peer-a ", "  ": "x", "empty": "  ", "num": 3},
            "endpoints": {"flush": "/f", "bad": ""},
            "timeout": 0.1
        }),
    );
    assert_eq!(config.recall_mode, "hybrid");
    assert_eq!(config.context_tokens, Some(4000));
    assert_eq!(config.workspace_id, "w2");
    assert_eq!(config.user_peer_aliases.len(), 1);
    assert_eq!(
        config.user_peer_aliases.get("good").map(String::as_str),
        Some("peer-a")
    );
    assert_eq!(
        config.endpoints.get("flush").map(String::as_str),
        Some("/f")
    );
    assert!(!config.endpoints.contains_key("bad"));
    assert_eq!(config.timeout_secs, 1.0);
    assert!(!config.enabled);

    HonchoConfig::apply_config_value(&mut config, &json!({"recallMode": "tools"}));
    assert_eq!(config.recall_mode, "tools");
    HonchoConfig::apply_config_value(&mut config, &json!({"recallMode": "auto"}));
    assert_eq!(config.recall_mode, "hybrid");
}

// ---------------------------------------------------------------------------
// OAuth refresh
// ---------------------------------------------------------------------------

#[test]
fn refresh_skips_when_api_key_is_not_oauth() {
    let mut config = test_config("https://x.test");
    config.api_key = "plain".to_string();
    config.oauth = Some(cred("hch-at-a", 0.0));
    assert_eq!(config.refresh_oauth_if_needed(), Ok(false));
    assert_eq!(config.api_key, "plain");
    assert_eq!(config.oauth, Some(cred("hch-at-a", 0.0)));
}

#[test]
fn refresh_uses_cached_unexpired_token() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("honcho.json");
    let host = "cache-host-coverage";
    seed_oauth_cache(
        &path,
        host,
        &cred("hch-at-cached", epoch_seconds() + 10_000.0),
    );
    let mut config = test_config("https://x.test");
    config.config_path = path;
    config.host = host.to_string();
    config.api_key = "hch-at-stale".to_string();
    config.oauth = Some(cred("hch-at-stale", 0.0));
    assert_eq!(config.refresh_oauth_if_needed(), Ok(false));
    assert_eq!(config.api_key, "hch-at-cached");
}

#[test]
fn persist_oauth_replaces_non_object_hosts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("honcho.json");
    std::fs::write(&path, r#"{"hosts": 5, "other": 1}"#).unwrap();
    let credential = cred("hch-at-new", 5000.0);
    persist_oauth_credential(&path, "hermes", &credential).expect("persist");
    assert_eq!(read_oauth_credential(&path, "hermes"), Some(credential));
    let raw: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(raw["other"], json!(1));
    assert_eq!(raw["hosts"]["hermes"]["apiKey"], json!("hch-at-new"));
}

#[test]
fn persist_oauth_replaces_non_object_host_block() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("honcho.json");
    std::fs::write(
        &path,
        r#"{"hosts": {"hermes": "str", "keep": {"apiKey": "k"}}}"#,
    )
    .unwrap();
    let credential = cred("hch-at-b", 7000.0);
    persist_oauth_credential(&path, "hermes", &credential).expect("persist");
    assert_eq!(read_oauth_credential(&path, "hermes"), Some(credential));
    let raw: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(raw["hosts"]["keep"]["apiKey"], json!("k"));
}

#[test]
fn honcho_json_tokens_are_registered_when_loaded_read_and_saved() {
    let masked = |token: &str| hermes_core::secret_values::find(token).is_some();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("honcho.json");
    let host_block = |access: &str, refresh: &str| {
        json!({"hosts": {"hermes": {"apiKey": access, "oauth": {
            "refreshToken": refresh, "tokenEndpoint": "https://auth.example/token",
            "clientId": "c", "expiresAt": 999}}}})
        .to_string()
    };
    std::fs::write(&path, host_block("hch-at-loaded-a7", "plain-loaded-r7")).unwrap();
    let _ = HonchoConfig::from_config_file(dir.path().to_str().unwrap());
    assert!(masked("hch-at-loaded-a7") && masked("plain-loaded-r7"));

    std::fs::write(&path, host_block("hch-at-read-a7", "plain-read-r7")).unwrap();
    read_oauth_credential(&path, "hermes").expect("stored credential");
    assert!(masked("hch-at-read-a7") && masked("plain-read-r7"));

    // A parent that is a file makes the write fail after registration.
    let unwritable = path.join("honcho.json");
    let mut rotated = cred("hch-at-saved-a7", 5000.0);
    rotated.refresh_token = "plain-saved-r7".to_string();
    assert!(persist_oauth_credential(&unwritable, "hermes", &rotated).is_err());
    assert!(masked("hch-at-saved-a7") && masked("plain-saved-r7"));
}

#[test]
fn config_refresh_lock_acquires_and_fails_gracefully() {
    let dir = tempfile::tempdir().unwrap();
    let ok_path = dir.path().join("honcho.json");
    {
        let lock = ConfigRefreshLock::acquire(&ok_path);
        assert!(lock.file.is_some());
    }
    assert!(dir.path().join("honcho.json.lock").exists());

    let blocker = dir.path().join("blocker");
    std::fs::write(&blocker, "x").unwrap();
    let bad_path = blocker.join("honcho.json");
    let lock = ConfigRefreshLock::acquire(&bad_path);
    assert!(lock.file.is_none());
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

#[test]
fn host_key_helpers() {
    assert_eq!(profile_host_key(Some("!!!")), "hermes_profile");
    assert_eq!(legacy_profile_host_key("hermes_  "), None);
    assert_eq!(
        legacy_profile_host_key("hermes_work"),
        Some("hermes.work".to_string())
    );
}

#[test]
fn base_url_helpers() {
    assert_eq!(normalize_honcho_base_url("ftp://host"), "");
    assert_eq!(strip_honcho_base_url_version("nohost"), "nohost");
    assert_eq!(
        strip_honcho_base_url_version("https://x.test/vbeta"),
        "https://x.test/vbeta"
    );
    assert_eq!(
        strip_honcho_base_url_version("https://x.test/v"),
        "https://x.test/v"
    );
}

#[test]
fn resolve_user_peer_id_paths() {
    let mut config = test_config("");
    config.pin_user_peer = true;
    config.peer_name = Some("   ".to_string());
    assert_eq!(
        HonchoMemoryPlugin::resolve_user_peer_id(&config, "telegram:42", &[]),
        "user-telegram-42"
    );

    let mut config = test_config("");
    config.peer_name = Some(" Bob Smith ".to_string());
    assert_eq!(
        HonchoMemoryPlugin::resolve_user_peer_id(&config, "x:y", &[]),
        "Bob-Smith"
    );

    let mut config = test_config("");
    config
        .user_peer_aliases
        .insert("rt1".to_string(), "  ".to_string());
    assert_eq!(
        HonchoMemoryPlugin::resolve_user_peer_id(&config, "", &["rt1".to_string()]),
        "rt1"
    );
    assert_eq!(
        HonchoMemoryPlugin::resolve_user_peer_id(&config, "", &["a b".to_string()]),
        "a-b"
    );
}

#[test]
fn explicit_user_peer_ids_collects_peer_and_aliases() {
    let mut config = test_config("");
    config.peer_name = Some(" Bob ".to_string());
    config
        .user_peer_aliases
        .insert("x".to_string(), "carol".to_string());
    config
        .user_peer_aliases
        .insert("y".to_string(), "  ".to_string());
    assert_eq!(
        explicit_user_peer_ids(&config),
        vec!["Bob".to_string(), "carol".to_string()]
    );
}

#[test]
fn honcho_covers_overrides_host_flock_oauth_cache_and_background_errors() {
    let mut endpoints = HashMap::new();
    HonchoConfig::apply_endpoint_overrides(&mut endpoints, |k| {
        (k == "HONCHO_ENDPOINT_FLUSH").then(|| "/custom/flush".to_string())
    });
    assert_eq!(
        endpoints.get("flush").map(String::as_str),
        Some("/custom/flush")
    );
    assert_eq!(
        active_host_with(|k| (k == "HERMES_HONCHO_HOST").then(|| " custom-host ".to_string())),
        "custom-host"
    );
    let _ = active_host_with(|k| (k == "HERMES_HONCHO_HOST").then(|| "   ".to_string()));
    let _ = ConfigRefreshLock::acquire(std::path::Path::new("/"));

    #[cfg(unix)]
    assert!(flock_result(-1).is_err());

    // Invalid honcho.json (line 274).
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("honcho.json"), "not-json").unwrap();
    let _ = HonchoConfig::from_config_file(dir.path().to_str().unwrap());

    // Expired cached OAuth + valid on-disk OAuth credential (lines 315, 337-340).
    let cfg_path = dir.path().join("honcho_oauth.json");
    let now = epoch_seconds();
    let fresh_tok = format!("{OAUTH_ACCESS_TOKEN_PREFIX}fresh");
    let expired_tok = format!("{OAUTH_ACCESS_TOKEN_PREFIX}expired");
    let fresh_cred = HonchoOAuthCredential {
        access_token: fresh_tok.clone(),
        refresh_token: "ref-tok".into(),
        expires_at: now + 3600.0,
        token_endpoint: "https://example.invalid/token".into(),
        client_id: "cid".into(),
        scope: "read".into(),
        token_type: "Bearer".into(),
    };
    let write_oauth = |path: &std::path::Path, host: &str, cred: &HonchoOAuthCredential| {
        let body = json!({"hosts": {host: {"apiKey": cred.access_token, "oauth": {
            "refreshToken": cred.refresh_token, "expiresAt": cred.expires_at,
            "tokenEndpoint": cred.token_endpoint, "clientId": cred.client_id,
        }}}});
        std::fs::write(path, body.to_string()).unwrap();
    };
    let host = "cov-host-oauth";
    write_oauth(&cfg_path, host, &fresh_cred);
    let mut cfg = test_config("https://example.invalid");
    cfg.config_path = cfg_path.clone();
    cfg.host = host.to_string();
    cfg.api_key = expired_tok.clone();
    let expired_cred = HonchoOAuthCredential {
        access_token: expired_tok,
        expires_at: now - 10.0,
        ..fresh_cred.clone()
    };
    seed_oauth_cache(&cfg_path, host, &expired_cred);
    cfg.oauth = Some(expired_cred);
    assert!(!cfg.refresh_oauth_if_needed().unwrap());
    assert_eq!(cfg.api_key, fresh_tok);

    // Double-checked OAuth refresh under lock (line 349).
    let dc_path = dir.path().join("honcho_oauth_dc.json");
    let dc_host = "cov-host-oauth-dc";
    let dc_expired = HonchoOAuthCredential {
        access_token: format!("{OAUTH_ACCESS_TOKEN_PREFIX}dc_exp"),
        expires_at: now - 10.0,
        ..fresh_cred.clone()
    };
    write_oauth(&dc_path, dc_host, &dc_expired);
    let mut dc_cfg = test_config("https://example.invalid");
    dc_cfg.config_path = dc_path.clone();
    dc_cfg.host = dc_host.to_string();
    dc_cfg.api_key = dc_expired.access_token.clone();
    dc_cfg.oauth = Some(dc_expired);
    let lock_guard = honcho_oauth_refresh_lock().lock().unwrap();
    let handle = std::thread::spawn(move || {
        assert!(!dc_cfg.refresh_oauth_if_needed().unwrap());
        dc_cfg.api_key
    });
    std::thread::sleep(Duration::from_millis(30));
    write_oauth(&dc_path, dc_host, &fresh_cred);
    drop(lock_guard);
    assert_eq!(handle.join().unwrap(), fresh_tok);

    // Empty peer_name (line 873).
    let mut peer_cfg = test_config("");
    peer_cfg.peer_name = Some("  ".into());
    assert_eq!(
        HonchoMemoryPlugin::resolve_user_peer_id(&peer_cfg, "", &[]),
        "user-default-"
    );

    // sync_turn when config_snapshot returns Err (lines 1194-1196).
    HonchoMemoryPlugin::new().sync_turn("hello user message", "assistant reply", "s1");

    // Dead server background failures (lines 1166, 1199, 1202, 1434) and empty prefetch / ok session end (1164, 1383).
    let dead_addr = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    };
    let dead_plugin = HonchoMemoryPlugin::new();
    *dead_plugin.config.lock().unwrap() = Some(test_config(&format!("http://{dead_addr}")));
    dead_plugin.queue_prefetch("hi", "s1");
    dead_plugin.sync_turn("hello user message", "assistant reply", "s1");
    dead_plugin.on_memory_write("add", "user", "remember this");

    // The server replies in arrival order. Finish each query before the next request.
    let (ok_url, rx) = spawn_server(vec![
        (200, r#"{"context":""}"#),
        (200, r#"{"results":[]}"#),
        (200, r#"{"ok":true}"#),
    ]);
    let ok_plugin = plugin_with(test_config(&ok_url));
    *ok_plugin.prefetch_result.lock().unwrap() = "previous".into();
    for prompt in ["empty context", "no results"] {
        ok_plugin.queue_prefetch(prompt, "sess-1");
        let query = rx.recv_timeout(WAIT).expect("prefetch request");
        assert!(query.request_line.starts_with("POST /v1/context/query "));
        assert!(wait_for(
            || Arc::strong_count(&ok_plugin.prefetch_result) == 1
        ));
        assert_eq!(*ok_plugin.prefetch_result.lock().unwrap(), "previous");
    }
    ok_plugin.on_session_end(&[json!({"role": "user", "content": "hi"})]);
    let flush = rx.recv_timeout(WAIT).expect("session flush");
    assert!(flush
        .request_line
        .starts_with("POST /v1/sessions/sess-1/flush "));
    // Allow the unrelated dead-server workers above to finish logging.
    std::thread::sleep(Duration::from_millis(120));
}

include!("honcho_part2_coverage_gen.rs");
