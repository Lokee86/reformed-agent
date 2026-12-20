use std::fs;
use std::path::Path;

use serde_json::{json, Value};

use super::*;

fn synthetic_token(tag: &str) -> String {
    format!("test-mcp-{tag}-credential")
}

fn read_json(path: &Path) -> Value {
    let raw = fs::read_to_string(path).expect("read auth file");
    serde_json::from_str(&raw).expect("parse auth json")
}

fn sorted_dir_names(path: &Path) -> Vec<std::ffi::OsString> {
    let mut entries: Vec<_> = fs::read_dir(path)
        .expect("readdir")
        .map(|e| e.expect("entry").file_name())
        .collect();
    entries.sort();
    entries
}

#[test]
fn canonicalize_normalizes_equivalent_urls_and_preserves_trailing_slash() {
    let a = canonicalize_mcp_server_url("  HTTPS://Example.COM:443/a/../mcp#frag ")
        .expect("canonical https");
    let b = canonicalize_mcp_server_url("https://example.com/mcp").expect("canonical base");
    assert_eq!(a, b);
    assert_eq!(a.url, "https://example.com/mcp");
    assert_eq!(a.origin, "https://example.com");

    let slash = canonicalize_mcp_server_url("https://example.com/mcp/").expect("trailing slash");
    assert_eq!(slash.url, "https://example.com/mcp/");
    assert_ne!(a, slash);

    let root = canonicalize_mcp_server_url("http://127.0.0.1:80/").expect("default http port");
    let root_bare = canonicalize_mcp_server_url("http://127.0.0.1:80").expect("bare root");
    assert_eq!(root, root_bare);
    assert_eq!(root.url, "http://127.0.0.1/");
    assert_eq!(root.origin, "http://127.0.0.1");

    let local = canonicalize_mcp_server_url("http://LOCALHOST:8080/mcp").expect("localhost");
    assert_eq!(local.url, "http://localhost:8080/mcp");
    assert_eq!(local.origin, "http://localhost:8080");

    let v6 = canonicalize_mcp_server_url("http://[::1]:8080/mcp/").expect("ipv6 url");
    assert_eq!(v6.url, "http://[::1]:8080/mcp/");
    assert_eq!(v6.origin, "http://[::1]:8080");
}

#[test]
fn validate_and_canonicalize_enforce_https_or_loopback_http() {
    for allowed in [
        "https://example.com/mcp",
        "http://localhost/mcp",
        "http://127.0.0.1:8080/mcp",
        "http://[::1]:8080/mcp",
    ] {
        let probed = validate_mcp_probe_url(allowed).expect(allowed);
        assert!(probed.allows_bearer_auth, "{allowed}");
        assert_eq!(
            canonicalize_mcp_server_url(allowed).expect(allowed),
            probed.canonical
        );
    }
    for remote_http in [
        "http://example.com/mcp",
        "http://127.0.0.2/mcp",
        "http://0.0.0.0:8080/mcp",
        "http://[::ffff:127.0.0.1]/mcp",
        "http://localhost.evil.example/mcp",
        "http://localhost./mcp",
    ] {
        let probed = validate_mcp_probe_url(remote_http).expect(remote_http);
        assert!(!probed.allows_bearer_auth, "{remote_http}");
        let err = canonicalize_mcp_server_url(remote_http).expect_err(remote_http);
        assert!(matches!(err, AgentError::Config(_)), "{remote_http}: {err}");
    }
}

#[test]
fn canonicalize_allows_at_sign_outside_authority_and_rejects_bad_urls() {
    for ok_url in [
        "https://example.com/@org/mcp",
        "https://example.com/mcp?email=user@example.com",
        "https://example.com#part@1",
        "https://example.com",
    ] {
        assert!(canonicalize_mcp_server_url(ok_url).is_ok(), "{ok_url}");
    }
    for bad_url in [
        "",
        "   ",
        "https://example.com/mcp\n",
        r"https://example.com\mcp",
        "not a url",
        "ftp://example.com/mcp",
        "https://@example.com/mcp",
        "https:///@example.com/mcp",
        "https:@example.com/mcp",
        "https:/@example.com/mcp",
        "https:example.com/a://b",
        "https:///example.com/mcp",
        "https:/example.com/mcp",
        "https:example.com/mcp",
    ] {
        let err = canonicalize_mcp_server_url(bad_url).expect_err(bad_url);
        assert!(matches!(err, AgentError::Config(_)), "{bad_url}: {err}");
    }
}

#[test]
fn canonicalize_rejects_embedded_credentials_including_slash_folded_forms() {
    let cred = format!("{}:{}", "demo-user", "demo-secret");
    let pass_only = format!(":{}", "demo-secret");
    let user_only = "demo-tok";
    let cases = [
        format!("https://{cred}@example.com/mcp"),
        format!("https://{pass_only}@example.com/mcp"),
        format!("https://{user_only}@example.com/mcp"),
        format!("https:///{cred}@example.com/mcp"),
        format!("https:{cred}@example.com/mcp"),
        format!("https:/{cred}@example.com/mcp"),
        format!("HTTP:///{user_only}@example.com/mcp"),
        format!("HTTP:{pass_only}@example.com/mcp"),
    ];
    for bad_url in cases {
        let err = canonicalize_mcp_server_url(&bad_url).expect_err(&bad_url);
        assert!(matches!(err, AgentError::Config(_)), "{bad_url}: {err}");
    }
}

#[test]
fn store_and_resolve_bind_tokens_and_reject_all_url_mismatches() {
    let dir = tempfile::tempdir().expect("tempdir");
    let auth_path = dir.path().join(MCP_AUTH_FILENAME);
    let token_a = synthetic_token("alpha");
    let url_a = "https://reports-a.example:8443/tenant-a/mcp/";

    let bound = store_mcp_auth_token(&auth_path, "reports", &token_a, Some(url_a))
        .expect("store bound token")
        .expect("http binding");
    assert_eq!(bound.url, "https://reports-a.example:8443/tenant-a/mcp/");
    assert_eq!(bound.origin, "https://reports-a.example:8443");

    let resolved = resolve_bound_mcp_auth_token(
        &auth_path,
        "reports",
        "HTTPS://REPORTS-A.EXAMPLE:8443/tenant-a/mcp/#section",
    )
    .expect("resolve matching url");
    assert_eq!(
        resolved,
        McpAuthLookup::Bound {
            token: token_a.clone(),
            server_url: bound.url.clone(),
        }
    );
    assert!(resolved.reauth_prompt("reports").is_none());
    let dbg = format!("{resolved:?}");
    assert!(dbg.contains("[REDACTED]") && !dbg.contains(&token_a));

    for wrong_url in [
        "https://reports-a.example:8443/tenant-a/mcp",
        "https://reports-a.example:8443/tenant-a/mcp/?foo=bar",
        "https://reports-b.example:8443/tenant-a/mcp/",
        "https://reports-a.example:9443/tenant-a/mcp/",
        "https://reports-a.example/tenant-a/mcp/",
        "https://reports-a.example:8443/tenant-b/mcp/",
        "https://reports-a.example:8443/TENANT-A/mcp/",
    ] {
        let lookup =
            resolve_bound_mcp_auth_token(&auth_path, "reports", wrong_url).expect("mismatch");
        assert!(matches!(lookup, McpAuthLookup::UrlMismatch { .. }));
        let prompt = lookup.reauth_prompt("reports").expect("reauth prompt");
        assert!(prompt.contains("hermes mcp login reports"));
        assert!(prompt.contains("different server URL"));
    }
}

#[test]
fn remote_http_token_binding_and_loopback_mismatches_fail_closed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let auth_path = dir.path().join(MCP_AUTH_FILENAME);
    let tok = synthetic_token("remote-http");
    let remote = "http://remote.example/mcp";
    let err = store_mcp_auth_token(&auth_path, "r", &tok, Some(remote)).expect_err("reject http");
    assert!(matches!(err, AgentError::Config(_)), "{err}");
    assert!(!auth_path.exists());

    fs::write(
        &auth_path,
        json!({ "r": { "token": tok, "server_url": remote, "server_origin": "http://remote.example" } })
            .to_string(),
    )
    .expect("write hand-crafted remote http auth");
    assert!(resolve_bound_mcp_auth_token(&auth_path, "r", remote).is_err());
    assert!(matches!(
        resolve_bound_mcp_auth_token(&auth_path, "r", "https://remote.example/mcp")
            .expect("mismatch"),
        McpAuthLookup::UrlMismatch { .. }
    ));

    store_mcp_auth_token(
        &auth_path,
        "local",
        &tok,
        Some("https://127.0.0.1:8443/mcp"),
    )
    .expect("store loopback https");
    for wrong_local in ["https://127.0.0.1:8443/mcp/", "http://127.0.0.1:8443/mcp"] {
        assert!(matches!(
            resolve_bound_mcp_auth_token(&auth_path, "local", wrong_local).expect(wrong_local),
            McpAuthLookup::UrlMismatch { .. }
        ));
    }
}

#[test]
fn legacy_unbound_and_stdio_entries_are_refused_fail_closed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let auth_path = dir.path().join(MCP_AUTH_FILENAME);
    let legacy_tok = synthetic_token("legacy");
    let stdio_tok = synthetic_token("stdio");

    fs::write(
        &auth_path,
        json!({
            "legacy_absent": { "token": legacy_tok, "updated_at": "2026-01-01T00:00:00Z" },
            "legacy_null": { "token": legacy_tok, "server_url": null }
        })
        .to_string(),
    )
    .expect("write legacy auth");
    let stdio_bound =
        store_mcp_auth_token(&auth_path, "stdio_srv", &stdio_tok, None).expect("store stdio token");
    assert!(stdio_bound.is_none());

    for name in ["legacy_absent", "legacy_null", "stdio_srv"] {
        let lookup = resolve_bound_mcp_auth_token(&auth_path, name, "https://reports.example/mcp")
            .expect("resolve unbound");
        assert_eq!(lookup, McpAuthLookup::UnboundLegacy);
        assert_eq!(format!("{lookup:?}"), "UnboundLegacy");
        let prompt = lookup
            .reauth_prompt("https://tok@legacy.invalid/mcp?token=abc")
            .expect("reauth prompt");
        assert!(prompt.contains("no bound server URL"), "{prompt}");
        assert!(!prompt.contains("token=abc"), "{prompt}");
    }
}

#[test]
fn tampered_origin_unparseable_stored_url_and_missing_entries_behave_safely() {
    let dir = tempfile::tempdir().expect("tempdir");
    let auth_path = dir.path().join(MCP_AUTH_FILENAME);
    let missing = resolve_bound_mcp_auth_token(&auth_path, "none", "https://a.example/mcp")
        .expect("missing file");
    assert_eq!(missing, McpAuthLookup::Missing);
    assert_eq!(format!("{missing:?}"), "Missing");
    assert!(missing.reauth_prompt("none").is_none());

    let tok = synthetic_token("origin-check");
    fs::write(
        &auth_path,
        json!({
            "no_origin": { "token": tok, "server_url": "https://a.example/mcp" },
            "null_origin": { "token": tok, "server_url": "https://a.example/mcp", "server_origin": null },
            "bad_origin": { "token": tok, "server_url": "https://a.example/mcp", "server_origin": "https://evil.example" },
            "int_origin": { "token": tok, "server_url": "https://a.example/mcp", "server_origin": 42 },
            "corrupt_url": { "token": tok, "server_url": "https://secret@bad host/mcp" }
        })
        .to_string(),
    )
    .expect("write fixtures");

    assert_eq!(
        resolve_bound_mcp_auth_token(&auth_path, "absent", "https://a.example/mcp")
            .expect("absent key"),
        McpAuthLookup::Missing
    );
    for ok_key in ["no_origin", "null_origin"] {
        assert!(matches!(
            resolve_bound_mcp_auth_token(&auth_path, ok_key, "https://a.example/mcp")
                .expect(ok_key),
            McpAuthLookup::Bound { .. }
        ));
    }
    for mismatch_key in ["bad_origin", "int_origin", "corrupt_url"] {
        let res = resolve_bound_mcp_auth_token(&auth_path, mismatch_key, "https://a.example/mcp")
            .expect(mismatch_key);
        assert!(matches!(res, McpAuthLookup::UrlMismatch { .. }), "{res:?}");
        let dbg = format!("{res:?}");
        assert!(dbg.contains("UrlMismatch"), "{dbg}");
        assert!(!dbg.contains("secret@"), "{dbg}");
    }
}

#[test]
fn invalid_tokens_corrupt_store_and_malformed_entries_fail_closed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let auth_path = dir.path().join(MCP_AUTH_FILENAME);

    for bad_tok in ["", "   ", "bad\ntoken", "bad\rtoken"] {
        assert!(store_mcp_auth_token(&auth_path, "s", bad_tok, None).is_err());
    }

    fs::write(&auth_path, "{broken").expect("write broken");
    let err = store_mcp_auth_token(&auth_path, "s", &synthetic_token("t"), None)
        .expect_err("corrupt json");
    assert!(matches!(err, AgentError::Config(_)), "{err}");

    fs::write(&auth_path, "[]").expect("write array");
    assert!(store_mcp_auth_token(&auth_path, "s", &synthetic_token("t"), None).is_err());
    assert!(resolve_bound_mcp_auth_token(&auth_path, "s", "https://a.example/mcp").is_err());
    assert!(!remove_mcp_auth_entry(&auth_path, "s").expect("remove ignores array"));

    let tok = synthetic_token("valid");
    fs::write(
        &auth_path,
        json!({
            "not_obj": "bad",
            "empty_tok": { "token": "  ", "server_url": "https://a.example/mcp" },
            "ctrl_tok": { "token": "a\nb", "server_url": "https://a.example/mcp" },
            "bad_url_type": { "token": tok, "server_url": 123 }
        })
        .to_string(),
    )
    .expect("write malformed entries");
    for key in ["not_obj", "empty_tok", "ctrl_tok", "bad_url_type"] {
        let err =
            resolve_bound_mcp_auth_token(&auth_path, key, "https://a.example/mcp").expect_err(key);
        assert!(matches!(err, AgentError::Config(_)), "{key}: {err}");
    }
}

#[test]
fn path_validation_size_limit_and_invalid_utf8_fail_closed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let tok = synthetic_token("bounds");

    assert!(store_mcp_auth_token(Path::new("mcp_auth.json"), "s", &tok, None).is_err());
    assert!(store_mcp_auth_token(&dir.path().join(".."), "s", &tok, None).is_err());
    assert!(
        store_mcp_auth_token(&dir.path().join("missing/mcp_auth.json"), "s", &tok, None).is_err()
    );

    let file_parent = dir.path().join("not_a_dir");
    fs::write(&file_parent, b"x").expect("write file parent");
    assert!(store_mcp_auth_token(&file_parent.join("mcp_auth.json"), "s", &tok, None).is_err());

    let nul_path = dir.path().join("bad\0name");
    assert!(store_mcp_auth_token(&nul_path, "s", &tok, None).is_err());
    let nul_err = resolve_bound_mcp_auth_token(&nul_path, "s", "https://a.example/mcp")
        .expect_err("nul path must fail closed");
    assert!(nul_err.to_string().contains("cannot inspect"), "{nul_err}");

    let dir_target = dir.path().join("dir_target");
    fs::create_dir(&dir_target).expect("mkdir");
    assert!(store_mcp_auth_token(&dir_target, "s", &tok, None).is_err());

    let oversized = dir.path().join("oversized.json");
    fs::write(&oversized, vec![b' '; (MAX_MCP_AUTH_BYTES + 1) as usize]).expect("write big");
    assert!(resolve_bound_mcp_auth_token(&oversized, "s", "https://a.example/mcp").is_err());

    let at_limit = dir.path().join("at_limit.json");
    let mut padded = b"{}".to_vec();
    padded.resize(MAX_MCP_AUTH_BYTES as usize, b' ');
    fs::write(&at_limit, &padded).expect("write exact limit");
    assert_eq!(
        resolve_bound_mcp_auth_token(&at_limit, "s", "https://a.example/mcp")
            .expect("exact limit ok"),
        McpAuthLookup::Missing
    );

    let bad_utf8 = dir.path().join("bad_utf8.json");
    fs::write(&bad_utf8, [0xff, 0xfe]).expect("write bad utf8");
    assert!(resolve_bound_mcp_auth_token(&bad_utf8, "s", "https://a.example/mcp").is_err());
}

#[test]
fn write_mcp_auth_bytes_enforces_exact_max_byte_boundary() {
    let dir = tempfile::tempdir().expect("tempdir");
    let auth_path = dir.path().join(MCP_AUTH_FILENAME);
    let mut exact = b"{}".to_vec();
    exact.resize(MAX_MCP_AUTH_BYTES as usize, b' ');
    write_mcp_auth_bytes(&auth_path, &exact).expect("exact limit succeeds");
    assert_eq!(fs::read(&auth_path).expect("read"), exact);

    for extra in [1usize, 2] {
        let mut too_big = exact.clone();
        too_big.resize(MAX_MCP_AUTH_BYTES as usize + extra, b' ');
        let err = write_mcp_auth_bytes(&auth_path, &too_big).expect_err("over limit rejected");
        assert!(matches!(err, AgentError::Config(_)), "{err}");
    }
    assert_eq!(fs::read(&auth_path).expect("preserved"), exact);
}

#[tokio::test]
async fn async_wrappers_store_resolve_and_remove_without_leaking_temp_files() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join(MCP_AUTH_FILENAME);
    let (tok_a, tok_b) = (synthetic_token("async-a"), synthetic_token("async-b"));
    let (url_a, url_b) = ("https://a.example/mcp", "https://b.example/mcp");

    assert!(!remove_mcp_auth_entry_async(path.clone(), "a".into())
        .await
        .expect("remove absent file"));
    assert!(!dir.path().join(storage::MCP_AUTH_STAGE_DIR).exists());
    let bound =
        store_mcp_auth_token_async(path.clone(), "a".into(), tok_a.clone(), Some(url_a.into()))
            .await
            .expect("store a")
            .expect("bound a");
    assert_eq!(bound.url, url_a);
    store_mcp_auth_token_async(path.clone(), "b".into(), tok_b.clone(), Some(url_b.into()))
        .await
        .expect("store b");

    let got = resolve_bound_mcp_auth_token_async(path.clone(), "a".into(), url_a.into())
        .await
        .expect("resolve a");
    assert_eq!(
        got,
        McpAuthLookup::Bound {
            token: tok_a,
            server_url: url_a.into(),
        }
    );
    assert!(!remove_mcp_auth_entry_async(path.clone(), "missing".into())
        .await
        .expect("remove missing key"));
    assert!(remove_mcp_auth_entry_async(path.clone(), "a".into())
        .await
        .expect("remove a"));
    let stored = read_json(&path);
    assert!(stored.get("a").is_none() && stored["b"]["token"] == tok_b);
    assert_eq!(
        sorted_dir_names(dir.path()),
        vec![storage::MCP_AUTH_STAGE_DIR, MCP_AUTH_FILENAME]
    );
    assert_eq!(
        sorted_dir_names(&dir.path().join(storage::MCP_AUTH_STAGE_DIR)),
        vec![storage::MCP_AUTH_LOCK_FILENAME]
    );
}

#[cfg(unix)]
fn file_mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::symlink_metadata(path)
        .expect("meta")
        .permissions()
        .mode()
        & 0o777
}

#[cfg(unix)]
#[test]
fn unix_enforces_0600_tightens_loose_files_and_refuses_hardlinks() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().expect("tempdir");
    let auth_path = dir.path().join(MCP_AUTH_FILENAME);
    let tok = synthetic_token("unix-perm");
    let stage = dir.path().join(storage::MCP_AUTH_STAGE_DIR);

    store_mcp_auth_token(&auth_path, "a", &tok, Some("https://a.example/mcp")).expect("store");
    assert_eq!((file_mode(&auth_path), file_mode(&stage)), (0o600, 0o700));

    fs::set_permissions(&stage, fs::Permissions::from_mode(0o755)).expect("loosen stage");
    fs::set_permissions(&auth_path, fs::Permissions::from_mode(0o644)).expect("loosen");
    store_mcp_auth_token(&auth_path, "b", &tok, Some("https://b.example/mcp")).expect("rewrite");
    assert_eq!((file_mode(&auth_path), file_mode(&stage)), (0o600, 0o700));

    fs::set_permissions(&auth_path, fs::Permissions::from_mode(0o644)).expect("loosen again");
    assert!(remove_mcp_auth_entry(&auth_path, "a").expect("remove"));
    assert_eq!(file_mode(&auth_path), 0o600, "removed file must be 0600");

    let hardlink_alias = dir.path().join("alias.json");
    fs::set_permissions(&auth_path, fs::Permissions::from_mode(0o644)).expect("loosen");
    fs::hard_link(&auth_path, &hardlink_alias).expect("hard link");
    assert!(store_mcp_auth_token(&auth_path, "c", &tok, None).is_err());
    fs::remove_file(&hardlink_alias).expect("unlink alias");
}

#[cfg(unix)]
#[test]
fn unix_refuses_live_dangling_and_parent_symlinks() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().expect("tempdir");
    let tok = synthetic_token("unix-link");

    let outside = dir.path().join("outside.txt");
    fs::write(&outside, "untouched").expect("write outside");
    let live_link = dir.path().join("live_link.json");
    symlink(&outside, &live_link).expect("live symlink");
    assert!(store_mcp_auth_token(&live_link, "a", &tok, None).is_err());
    assert!(resolve_bound_mcp_auth_token(&live_link, "a", "https://a.example/mcp").is_err());
    assert!(remove_mcp_auth_entry(&live_link, "a").is_err());
    assert_eq!(fs::read_to_string(&outside).expect("outside"), "untouched");

    let dangling_target = dir.path().join("never_created.txt");
    let dangling_link = dir.path().join("dangling.json");
    symlink(&dangling_target, &dangling_link).expect("dangling symlink");
    assert!(store_mcp_auth_token(&dangling_link, "a", &tok, None).is_err());
    assert!(!dangling_target.exists());

    let real_sub = dir.path().join("real_sub");
    fs::create_dir(&real_sub).expect("mkdir");
    let linked_dir = dir.path().join("linked_dir");
    symlink(&real_sub, &linked_dir).expect("dir symlink");
    assert!(store_mcp_auth_token(&linked_dir.join(MCP_AUTH_FILENAME), "a", &tok, None).is_err());
    assert!(!real_sub.join(MCP_AUTH_FILENAME).exists());
}

#[cfg(windows)]
#[test]
fn windows_enforces_owner_only_dacl_and_refuses_junction_parent() {
    let dir = tempfile::tempdir().expect("tempdir");
    let auth_path = dir.path().join(MCP_AUTH_FILENAME);
    let tok = synthetic_token("win-acl");

    store_mcp_auth_token(&auth_path, "a", &tok, Some("https://a.example/mcp")).expect("store");
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command"])
        .arg("$acl = Get-Acl -LiteralPath $env:HERMES_ACL_PATH; $acl.AreAccessRulesProtected")
        .env("HERMES_ACL_PATH", &auth_path)
        .env_remove("PSModulePath")
        .output()
        .expect("Get-Acl");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "True");

    let real_sub = dir.path().join("real_sub");
    fs::create_dir(&real_sub).expect("mkdir");
    let junction = dir.path().join("junction_dir");
    let mk = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&junction)
        .arg(&real_sub)
        .output()
        .expect("mklink /J");
    assert!(mk.status.success(), "{mk:?}");
    assert!(store_mcp_auth_token(&junction.join(MCP_AUTH_FILENAME), "a", &tok, None).is_err());
    assert!(!real_sub.join(MCP_AUTH_FILENAME).exists());
}
