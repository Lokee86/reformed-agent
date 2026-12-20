use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use hermes_config::pinned_dir::PinnedDirOpen;
use serde_json::{json, Map, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::storage::{
    acquire_auth_lock, ignore_already_exists, open_anchored_parent, require_locked_file,
    require_opened_dir, stage_temp_prefix, validate_auth_file_meta, StagedTempGuard,
    MCP_AUTH_LOCK_FILENAME, MCP_AUTH_STAGE_DIR,
};
use super::*;

const PROXY_CHILD_ENV: &str = "HERMES_CLI_MCP_PROBE_PROXY_CHILD";
const GUARD_CHILD_ENV: &str = "HERMES_CLI_MCP_STAGE_GUARD_CHILD";
const MAX_TEST_HTTP_HEAD_BYTES: usize = 16 * 1024;
const TEST_HTTP_TIMEOUT: Duration = Duration::from_secs(5);

fn r2_token(tag: &str) -> String {
    format!("r2-mcp-{tag}-fixture")
}

#[cfg(unix)]
pub(crate) fn create_dir_link(target: &Path, link: &Path) {
    std::os::unix::fs::symlink(target, link).expect("unix dir symlink");
}

#[cfg(windows)]
pub(crate) fn create_dir_link(target: &Path, link: &Path) {
    let out = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()
        .expect("mklink /J");
    assert!(out.status.success(), "{out:?}");
}

async fn read_http_head(listener: &TcpListener) -> (tokio::net::TcpStream, String) {
    let deadline = tokio::time::Instant::now() + TEST_HTTP_TIMEOUT;
    let (mut stream, _) = tokio::time::timeout_at(deadline, listener.accept())
        .await
        .expect("accept timeout")
        .expect("accept");
    let mut data = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&data[..end + 4]).into_owned();
            return (stream, head);
        }
        assert!(
            data.len() < MAX_TEST_HTTP_HEAD_BYTES,
            "HTTP request head exceeded {MAX_TEST_HTTP_HEAD_BYTES} bytes"
        );
        let n = tokio::time::timeout_at(deadline, stream.read(&mut chunk))
            .await
            .expect("HTTP head read timeout")
            .expect("HTTP head read");
        assert!(n > 0, "EOF before complete HTTP request head");
        data.extend_from_slice(&chunk[..n]);
    }
}

fn spawn_ok_head_server(server: TcpListener) -> tokio::task::JoinHandle<String> {
    tokio::spawn(async move {
        let (mut s, h) = read_http_head(&server).await;
        s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
            .await
            .expect("reply");
        h
    })
}

#[test]
fn canonicalize_preserves_query_verbatim_and_strips_fragment_from_request_url() {
    let probed = validate_mcp_probe_url("HTTPS://Example.COM:443/mcp?tenant=a&mode=1#sec")
        .expect("query url");
    assert_eq!(probed.request_url.fragment(), None);
    assert_eq!(
        probed.canonical.url,
        "https://example.com/mcp?tenant=a&mode=1"
    );
    assert_eq!(probed.canonical.origin, "https://example.com");

    let empty_q = canonicalize_mcp_server_url("https://example.com/mcp?").expect("empty query");
    let no_q = canonicalize_mcp_server_url("https://example.com/mcp").expect("no query");
    assert_eq!(empty_q.url, "https://example.com/mcp?");
    assert_ne!(empty_q, no_q);

    let reordered =
        canonicalize_mcp_server_url("https://example.com/mcp?mode=1&tenant=a").expect("reordered");
    assert_ne!(probed.canonical, reordered);
}

#[test]
fn query_only_changes_mismatch_and_debug_omits_query_and_invalid_urls() {
    let dir = tempfile::tempdir().expect("tempdir");
    let auth_path = dir.path().join(MCP_AUTH_FILENAME);
    let tok = r2_token("query-secret");
    let url_a = "https://mcp.example/v1?tenant=alpha&session_id=sess999&token=qsecret111";

    store_mcp_auth_token(&auth_path, "srv", &tok, Some(url_a)).expect("store");
    let bound =
        resolve_bound_mcp_auth_token(&auth_path, "srv", &format!("{url_a}#frag")).expect("bound");
    assert!(matches!(bound, McpAuthLookup::Bound { .. }));
    let bound_dbg = format!("{bound:?}");
    assert!(bound_dbg.contains("https://mcp.example/v1"), "{bound_dbg}");
    for leaked in ["qsecret111", "sess999", "session_id", "tenant", "?", &tok] {
        assert!(!bound_dbg.contains(leaked), "{bound_dbg}");
    }

    let url_b = "https://mcp.example/v1?tenant=beta&session_id=sess888&token=qsecret222";
    let mismatch = resolve_bound_mcp_auth_token(&auth_path, "srv", url_b).expect("mismatch");
    assert!(matches!(mismatch, McpAuthLookup::UrlMismatch { .. }));
    let mismatch_dbg = format!("{mismatch:?}");
    for leaked in [
        "qsecret111",
        "qsecret222",
        "sess999",
        "sess888",
        "session_id",
        "tenant",
        "?",
    ] {
        assert!(!mismatch_dbg.contains(leaked), "{mismatch_dbg}");
    }

    for bad_stored in [
        "not a valid url?session_id=s1",
        "ftp://evil.example/mcp?session_id=s2",
    ] {
        let bad_dbg = format!(
            "{:?}",
            McpAuthLookup::UrlMismatch {
                stored_url: bad_stored.into(),
                expected_url: url_b.into(),
            }
        );
        assert!(bad_dbg.contains("[REDACTED_URL]"), "{bad_dbg}");
        assert!(
            !bad_dbg.contains("session_id") && !bad_dbg.contains("evil"),
            "{bad_dbg}"
        );
    }
}

#[test]
fn stage_dir_sweeps_stale_temps_and_preserves_other_files_and_dirs() {
    assert_eq!(stage_temp_prefix(MCP_AUTH_FILENAME), ".mcp_auth.json.tmp.");
    let dir = tempfile::tempdir().expect("tempdir");
    let auth_path = dir.path().join(MCP_AUTH_FILENAME);
    let stage_dir = dir.path().join(MCP_AUTH_STAGE_DIR);
    fs::create_dir(&stage_dir).expect("mkdir stage");

    let stale = stage_dir.join(".mcp_auth.json.tmp.99999.0");
    let keep_file = stage_dir.join("unrelated.json");
    let keep_dir = stage_dir.join(".mcp_auth.json.tmp.dir");
    fs::write(&stale, "stale-secret").expect("stale");
    fs::write(&keep_file, "keep").expect("keep");
    fs::create_dir(&keep_dir).expect("keep dir");

    store_mcp_auth_token(
        &auth_path,
        "srv",
        &r2_token("sweep"),
        Some("https://a.example/mcp"),
    )
    .expect("store");
    assert!(!stale.exists(), "stale temp must be swept");
    assert!(keep_file.exists(), "unrelated file must remain");
    assert!(keep_dir.is_dir(), "non-regular temp dir must remain");
}

#[test]
fn remove_skips_stage_creation_on_unrelated_files_and_removes_unpaired_auth() {
    let dir = tempfile::tempdir().expect("tempdir");
    let auth_path = dir.path().join(MCP_AUTH_FILENAME);
    fs::write(dir.path().join("unrelated.txt"), "x").expect("unrelated");
    assert!(!remove_mcp_auth_entry(&auth_path, "srv").expect("no auth"));
    assert!(!dir.path().join(MCP_AUTH_STAGE_DIR).exists());

    fs::write(
        &auth_path,
        json!({ "srv": { "token": r2_token("raw") } }).to_string(),
    )
    .expect("write raw auth without stage dir");
    assert!(remove_mcp_auth_entry(&auth_path, "srv").expect("remove unpaired"));
    assert_eq!(fs::read_to_string(&auth_path).expect("read").trim(), "{}");
}

#[test]
fn staged_temp_guard_and_storage_helpers_cover_error_branches() {
    let dir = tempfile::tempdir().expect("tempdir");
    let drop_file = dir.path().join("drop_me.tmp");
    let keep_file = dir.path().join("keep_me.tmp");
    fs::write(&drop_file, b"x").expect("drop_file");
    fs::write(&keep_file, b"y").expect("keep_file");
    {
        let _armed = StagedTempGuard::new(drop_file.clone(), None);
        let mut disarmed = StagedTempGuard::new(keep_file.clone(), None);
        disarmed.disarm();
    }
    assert!(!drop_file.exists());
    assert!(keep_file.exists());
    let dir_target = dir.path().join("dir_as_auth");
    fs::create_dir(&dir_target).expect("mkdir dir_as_auth");
    assert!(write_mcp_auth_bytes(&dir_target, b"{}").is_err());

    assert!(require_opened_dir(PinnedDirOpen::Missing, dir.path()).is_err());
    assert!(require_opened_dir(PinnedDirOpen::Link, dir.path()).is_err());
    assert!(require_opened_dir(
        PinnedDirOpen::Other(std::io::Error::other("io")),
        dir.path()
    )
    .is_err());

    let f = fs::File::open(&keep_file).expect("open");
    assert!(ignore_already_exists(Ok(f)).is_ok());
    assert!(ignore_already_exists(Err(std::io::Error::from(ErrorKind::AlreadyExists))).is_ok());
    assert!(ignore_already_exists(Err(std::io::Error::from(ErrorKind::PermissionDenied))).is_err());
    assert!(require_locked_file(None, dir.path()).is_err());

    let mut huge = Map::new();
    huge.insert(
        "big".into(),
        Value::String("z".repeat(MAX_MCP_AUTH_BYTES as usize + 1)),
    );
    assert!(serialize_mcp_auth_map(&huge, true).is_err());

    let mut keys = Map::new();
    keys.insert("   ".into(), json!(1));
    keys.insert("other".into(), json!(2));
    assert!(!remove_matching_auth_keys(&mut keys, ""));
    assert!(remove_matching_auth_keys(&mut keys, "   "));
    assert!(keys.contains_key("other") && !keys.contains_key("   "));
}

#[test]
fn stage_dir_and_lock_file_refuse_non_regular_entries() {
    let dir = tempfile::tempdir().expect("tempdir");
    let auth_path = dir.path().join(MCP_AUTH_FILENAME);
    let stage_path = dir.path().join(MCP_AUTH_STAGE_DIR);
    let tok = r2_token("stage-bad");

    assert!(!has_existing_auth_or_stage_in(dir.path(), &auth_path).expect("empty"));
    assert_eq!(
        validate_auth_file_meta(&auth_path, false, true, MAX_MCP_AUTH_BYTES).expect("exact limit"),
        MAX_MCP_AUTH_BYTES
    );
    assert!(validate_auth_file_meta(&auth_path, true, true, 1).is_err());
    assert!(validate_auth_file_meta(&auth_path, false, false, 1).is_err());
    assert!(validate_auth_file_meta(&auth_path, false, true, MAX_MCP_AUTH_BYTES + 1).is_err());

    fs::write(&stage_path, b"not-a-dir").expect("file as stage dir");
    assert!(has_existing_auth_or_stage_in(dir.path(), &auth_path).expect("stage only"));
    assert!(store_mcp_auth_token(&auth_path, "s", &tok, None).is_err());
    assert!(remove_mcp_auth_entry(&auth_path, "s").is_err());

    fs::remove_file(&stage_path).expect("rm file");
    fs::create_dir(&stage_path).expect("mkdir stage");
    fs::create_dir(stage_path.join(MCP_AUTH_LOCK_FILENAME)).expect("dir as lock");
    assert!(store_mcp_auth_token(&auth_path, "s", &tok, None).is_err());
}

#[test]
fn anchored_paths_allow_real_subdirs_and_reject_escape_and_symlink_ancestors() {
    let dir = tempfile::tempdir().expect("tempdir");
    let real_nested = dir.path().join("nested").join("profile");
    fs::create_dir_all(&real_nested).expect("mkdir nested");
    let nested_auth = real_nested.join(MCP_AUTH_FILENAME);
    let tok = r2_token("anchor");
    let url = "https://nested.example/mcp";

    store_mcp_auth_token_in(dir.path(), &nested_auth, "srv", &tok, Some(url)).expect("nested ok");
    assert!(matches!(
        resolve_bound_mcp_auth_token_in(dir.path(), &nested_auth, "srv", url).expect("read"),
        McpAuthLookup::Bound { .. }
    ));
    assert!(remove_mcp_auth_entry_in(dir.path(), &nested_auth, "srv").expect("rm"));

    let outside = tempfile::tempdir().expect("outside");
    let outside_auth = outside.path().join(MCP_AUTH_FILENAME);
    assert!(store_mcp_auth_token_in(dir.path(), &outside_auth, "srv", &tok, None).is_err());
    let dotdot = dir.path().join("nested").join("..").join(MCP_AUTH_FILENAME);
    assert!(store_mcp_auth_token_in(dir.path(), &dotdot, "srv", &tok, None).is_err());

    let alias = dir.path().join("alias");
    create_dir_link(&dir.path().join("nested"), &alias);
    let aliased_auth = alias.join("profile").join(MCP_AUTH_FILENAME);
    assert!(store_mcp_auth_token_in(dir.path(), &aliased_auth, "srv", &tok, None).is_err());
    assert!(resolve_bound_mcp_auth_token_in(dir.path(), &aliased_auth, "srv", url).is_err());
    assert!(remove_mcp_auth_entry_in(dir.path(), &aliased_auth, "srv").is_err());
}

#[test]
fn concurrent_store_blocks_on_lock_and_never_resurrects_removed_token() {
    let dir = tempfile::tempdir().expect("tempdir");
    let auth_path = dir.path().join(MCP_AUTH_FILENAME);
    let url_a = "https://a.example/mcp";
    let url_b = "https://b.example/mcp";

    store_mcp_auth_token(&auth_path, "a", &r2_token("a"), Some(url_a)).expect("seed a");
    let target = open_anchored_parent(dir.path(), &auth_path).expect("target");
    let lock = acquire_auth_lock(&target).expect("hold lock");

    let path_for_thread = auth_path.clone();
    let handle = std::thread::spawn(move || {
        store_mcp_auth_token(&path_for_thread, "b", &r2_token("b"), Some(url_b))
    });
    std::thread::sleep(Duration::from_millis(40));
    fs::write(&auth_path, "{}").expect("simulate removal before unlock");
    drop(lock);

    handle.join().expect("join").expect("store b");
    assert_eq!(
        resolve_bound_mcp_auth_token(&auth_path, "a", url_a).expect("a stays gone"),
        McpAuthLookup::Missing
    );
    assert!(matches!(
        resolve_bound_mcp_auth_token(&auth_path, "b", url_b).expect("b present"),
        McpAuthLookup::Bound { .. }
    ));
}

#[test]
fn stage_paths_under_mcp_tokens_are_denied_by_read_and_write_guards() {
    if std::env::var_os(GUARD_CHILD_ENV).is_some() {
        let home = hermes_config::hermes_home();
        let stage_tmp = home
            .join(MCP_AUTH_STAGE_DIR)
            .join(".mcp_auth.json.tmp.123.0");
        let lock_file = home.join(MCP_AUTH_STAGE_DIR).join(MCP_AUTH_LOCK_FILENAME);
        let guard = hermes_tools::credential_guard::CredentialGuard::path_only();
        for protected in [&stage_tmp, &lock_file] {
            let shown = protected.display();
            assert!(
                hermes_config::file_safety::read_block_error(protected).is_some(),
                "file_safety must deny {shown}"
            );
            assert!(
                guard.check_write_access(protected, "{}").is_err(),
                "credential_guard must deny write to {shown}"
            );
        }
        return;
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let module = module_path!().split_once("::").expect("mod").1;
    let filter =
        format!("{module}::stage_paths_under_mcp_tokens_are_denied_by_read_and_write_guards");
    let out = std::process::Command::new(std::env::current_exe().expect("exe"))
        .args(["--exact", &filter, "--test-threads=1", "--nocapture"])
        .env(GUARD_CHILD_ENV, "1")
        .env("HERMES_HOME", dir.path())
        .output()
        .expect("run child");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stdout}{stderr}");
}

#[tokio::test]
async fn loopback_probe_client_pins_localhost_without_calling_custom_dns_resolver() {
    struct RejectDns(Arc<AtomicUsize>);
    impl reqwest::dns::Resolve for RejectDns {
        fn resolve(&self, _name: reqwest::dns::Name) -> reqwest::dns::Resolving {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err(Box::new(std::io::Error::other("unexpected dns")) as _) })
        }
    }
    let https_t = validate_mcp_probe_url("https://example.com/mcp").expect("https");
    let remote_t = validate_mcp_probe_url("http://example.com/mcp").expect("remote");
    assert!(
        !is_loopback_http_bearer_target(&https_t) && !is_loopback_http_bearer_target(&remote_t)
    );

    let dir = tempfile::tempdir().expect("tempdir");
    let auth_path = dir.path().join(MCP_AUTH_FILENAME);
    let server = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = server.local_addr().expect("addr").port();
    let url = format!("http://localhost:{port}/mcp");
    let tok = r2_token("pin-localhost");
    store_mcp_auth_token(&auth_path, "local", &tok, Some(&url)).expect("store");
    let target = validate_mcp_probe_url(&url).expect("target");
    assert!(is_loopback_http_bearer_target(&target));
    let calls = Arc::new(AtomicUsize::new(0));
    let client = build_probe_client_builder(&target)
        .dns_resolver(Arc::new(RejectDns(Arc::clone(&calls))))
        .build()
        .expect("client");

    let server_task = spawn_ok_head_server(server);
    let probe = probe_mcp_http_server_with_client(&client, &auth_path, "local", &url);
    let res = tokio::time::timeout(TEST_HTTP_TIMEOUT, probe)
        .await
        .expect("probe timeout");
    if res.is_err() {
        server_task.abort();
    }
    res.expect("probe ok");
    let head = tokio::time::timeout(TEST_HTTP_TIMEOUT, server_task)
        .await
        .expect("server timeout")
        .expect("server task");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let expected = format!("authorization: bearer {}", tok.to_ascii_lowercase());
    assert!(head.to_ascii_lowercase().contains(&expected));
}

async fn run_probe_proxy_bypass_child() {
    let dir = tempfile::tempdir().expect("tempdir");
    let auth_path = dir.path().join(MCP_AUTH_FILENAME);
    let server = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = server.local_addr().expect("addr").port();
    let ip_url = format!("http://127.0.0.1:{port}/mcp");
    let host_url = format!("http://localhost:{port}/mcp");
    let tok_ip = r2_token("proxy-ip");
    let tok_host = r2_token("proxy-host");
    store_mcp_auth_token(&auth_path, "ip_srv", &tok_ip, Some(&ip_url)).expect("bind ip");
    store_mcp_auth_token(&auth_path, "host_srv", &tok_host, Some(&host_url)).expect("bind host");

    let (res, heads) = tokio::join!(
        async {
            probe_mcp_http_server(&auth_path, "ip_srv", &ip_url)
                .await
                .expect("ip probe");
            probe_mcp_http_server(&auth_path, "host_srv", &host_url)
                .await
                .expect("host probe");
        },
        async {
            let mut seen = Vec::new();
            for _ in 0..2 {
                let (mut s, h) = read_http_head(&server).await;
                s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                    .await
                    .expect("reply");
                seen.push(h.to_ascii_lowercase());
            }
            seen
        }
    );
    let () = res;
    assert!(heads[0].contains(&format!("authorization: bearer {tok_ip}")));
    assert!(heads[1].contains(&format!("authorization: bearer {tok_host}")));
    probe_mcp_http_server(&auth_path, "https_srv", "https://mcp.invalid/mcp")
        .await
        .expect("https probe reaches proxy");
}

#[tokio::test]
async fn loopback_probe_bypasses_inherited_http_proxy_and_proxies_https() {
    if std::env::var_os(PROXY_CHILD_ENV).is_some() {
        run_probe_proxy_bypass_child().await;
        return;
    }

    let proxy = TcpListener::bind("127.0.0.1:0").await.expect("bind proxy");
    let proxy_url = format!("http://{}", proxy.local_addr().expect("addr"));
    let module = module_path!().split_once("::").expect("mod").1;
    let filter =
        format!("{module}::loopback_probe_bypasses_inherited_http_proxy_and_proxies_https");
    let mut cmd = tokio::process::Command::new(std::env::current_exe().expect("exe"));
    cmd.args(["--exact", &filter, "--test-threads=1", "--nocapture"])
        .kill_on_drop(true)
        .envs([
            (PROXY_CHILD_ENV, "1"),
            ("HTTP_PROXY", proxy_url.as_str()),
            ("http_proxy", proxy_url.as_str()),
            ("HTTPS_PROXY", proxy_url.as_str()),
            ("https_proxy", proxy_url.as_str()),
            ("NO_PROXY", ""),
            ("no_proxy", ""),
        ]);

    let (out, proxy_head) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(10), cmd.output()),
        async {
            let (mut s, h) = tokio::time::timeout(Duration::from_secs(10), read_http_head(&proxy))
                .await
                .expect("proxy did not receive HTTPS CONNECT");
            s.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
                .await
                .expect("502");
            h
        }
    );
    let out = out.expect("child timeout").expect("child io");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stdout}{stderr}");
    assert!(
        proxy_head.starts_with("CONNECT mcp.invalid:443"),
        "{proxy_head}"
    );
    assert!(!proxy_head.to_ascii_lowercase().contains("authorization:"));
}
