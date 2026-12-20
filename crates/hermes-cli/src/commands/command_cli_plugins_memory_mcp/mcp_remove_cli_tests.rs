use std::fmt::Write as _;
use std::fs;

use serde_json::{json, Value};

use super::super::mcp_auth::{
    remove_mcp_auth_entry, resolve_bound_mcp_auth_token, store_mcp_auth_token,
    with_mcp_auth_remove_lock_in, with_mcp_config_lock_in, McpAuthLookup, MAX_MCP_AUTH_BYTES,
    MCP_AUTH_FILENAME,
};
use super::super::{handle_mcp_add, remove_mcp_server};
use super::{add_url_args, dynamic_token, read_json};

#[tokio::test]
async fn mcp_remove_supports_servers_array_and_cleans_yaml_and_auth() {
    let dir = tempfile::tempdir().expect("tempdir");
    let servers_path = dir.path().join("mcp_servers.json");
    let yaml_path = dir.path().join("config.yaml");
    let auth_path = dir.path().join(MCP_AUTH_FILENAME);
    let url_a = "https://reports-a.example/mcp";
    let url_b = "https://reports-b.example/mcp";

    fs::write(
        &servers_path,
        json!({ "servers": [{ "name": " reports ", "url": url_a }, { "name": "other", "url": url_b }] })
            .to_string(),
    )
    .expect("write array config");
    fs::write(
        &yaml_path,
        format!("mcp_servers:\n  - name: reports\n    url: {url_a}\n  - name: other\n    url: {url_b}\n"),
    )
    .expect("write yaml");
    store_mcp_auth_token(&auth_path, "reports", &dynamic_token("r"), Some(url_a)).expect("tok r");
    store_mcp_auth_token(&auth_path, "other", &dynamic_token("o"), Some(url_b)).expect("tok o");

    let keep_msg = remove_mcp_server(dir.path(), Some("servers".into()))
        .await
        .expect("skip key");
    assert_eq!(keep_msg, "MCP server 'servers' not found.");
    let msg = remove_mcp_server(dir.path(), Some("reports".into()))
        .await
        .expect("remove array");
    assert_eq!(msg, "MCP server 'reports' removed.");

    assert_eq!(
        read_json(&servers_path),
        json!({ "servers": [{ "name": "other", "url": url_b }] })
    );
    let yaml = hermes_config::load_user_config_file(&yaml_path)
        .expect("yaml")
        .mcp_servers;
    assert_eq!(yaml.len(), 1);
    assert_eq!(yaml[0].name, "other");
    assert_eq!(
        resolve_bound_mcp_auth_token(&auth_path, "reports", url_a).expect("gone"),
        McpAuthLookup::Missing
    );
    assert!(matches!(
        resolve_bound_mcp_auth_token(&auth_path, "other", url_b).expect("kept"),
        McpAuthLookup::Bound { .. }
    ));
}

#[tokio::test]
async fn mcp_remove_matches_trimmed_object_keys_and_handles_non_object_and_dir_errors() {
    let dir = tempfile::tempdir().expect("tempdir");
    let servers_path = dir.path().join("mcp_servers.json");
    let url_a = "https://reports-a.example/mcp";
    let url_b = "https://reports-b.example/mcp";

    assert!(remove_mcp_server(dir.path(), None).await.is_err());
    let empty_msg = remove_mcp_server(dir.path(), Some("x".into()))
        .await
        .expect("empty");
    assert_eq!(empty_msg, "No MCP config to modify.");
    assert!(!dir.path().join("config.yaml").exists());
    assert!(!dir.path().join(MCP_AUTH_FILENAME).exists());
    assert!(!dir.path().join("mcp-tokens").exists());

    fs::write(
        &servers_path,
        json!({ " padded ": { "url": url_a }, "keep": { "url": url_b } }).to_string(),
    )
    .expect("write padded object");
    let msg = remove_mcp_server(dir.path(), Some("padded".into()))
        .await
        .expect("padded");
    assert_eq!(msg, "MCP server 'padded' removed.");
    assert_eq!(
        read_json(&servers_path),
        json!({ "keep": { "url": url_b } })
    );

    fs::write(&servers_path, "[]").expect("non-object");
    let non_obj = remove_mcp_server(dir.path(), Some("x".into()))
        .await
        .expect("array");
    assert_eq!(non_obj, "MCP server 'x' not found.");

    fs::remove_file(&servers_path).expect("rm");
    fs::create_dir(&servers_path).expect("dir json");
    assert!(matches!(
        remove_mcp_server(dir.path(), Some("x".into())).await,
        Err(hermes_core::AgentError::Io(_))
    ));
}

#[tokio::test]
async fn mcp_remove_retries_incomplete_auth_cleanup_idempotently() {
    let dir = tempfile::tempdir().expect("tempdir");
    let p = dir.path();
    let (servers_path, yaml_path) = (p.join("mcp_servers.json"), p.join("config.yaml"));
    let (auth_path, backup_path) = (p.join(MCP_AUTH_FILENAME), p.join("mcp_auth.backup.json"));
    let (url_a, url_b) = (
        "https://reports-a.example/mcp",
        "https://reports-b.example/mcp",
    );

    let servers_json = json!({ "reports": { "url": url_a }, "other": { "url": url_b } });
    fs::write(&servers_path, servers_json.to_string()).expect("json");
    let yaml_text = format!(
        "mcp_servers:\n  - name: reports\n    url: {url_a}\n  - name: other\n    url: {url_b}\n"
    );
    fs::write(&yaml_path, yaml_text).expect("yaml");
    store_mcp_auth_token(&auth_path, "reports", &dynamic_token("r"), Some(url_a)).expect("tok r");
    store_mcp_auth_token(&auth_path, "other", &dynamic_token("o"), Some(url_b)).expect("tok o");

    fs::rename(&auth_path, &backup_path).expect("backup auth");
    fs::create_dir(&auth_path).expect("break auth path");
    let err = remove_mcp_server(p, Some("reports".into()))
        .await
        .expect_err("auth fails");
    assert!(matches!(err, hermes_core::AgentError::Io(_)), "{err}");
    assert!(read_json(&servers_path).get("reports").is_some());
    let yaml_before = hermes_config::load_user_config_file(&yaml_path).expect("yaml");
    assert!(yaml_before.mcp_servers.iter().any(|e| e.name == "reports"));

    fs::remove_dir(&auth_path).expect("clear dir");
    fs::rename(&backup_path, &auth_path).expect("restore auth");
    let msg = remove_mcp_server(p, Some("reports".into()))
        .await
        .expect("retry");
    assert_eq!(msg, "MCP server 'reports' removed.");
    let gone = resolve_bound_mcp_auth_token(&auth_path, "reports", url_a).expect("gone");
    assert_eq!(gone, McpAuthLookup::Missing);
    let kept = resolve_bound_mcp_auth_token(&auth_path, "other", url_b).expect("kept");
    assert!(matches!(kept, McpAuthLookup::Bound { .. }));
    let third = remove_mcp_server(p, Some("reports".into()))
        .await
        .expect("third");
    assert_eq!(third, "MCP server 'reports' not found.");
}

#[tokio::test]
async fn mcp_remove_retries_yaml_cleanup_and_handles_missing_json_orphans() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (servers_path, yaml_path) = (
        dir.path().join("mcp_servers.json"),
        dir.path().join("config.yaml"),
    );
    let auth_path = dir.path().join(MCP_AUTH_FILENAME);
    let url_a = "https://reports-a.example/mcp";

    let cfg = json!({ "reports": { "url": url_a } }).to_string();
    fs::write(&servers_path, cfg).expect("json");
    store_mcp_auth_token(&auth_path, "reports", &dynamic_token("y"), Some(url_a)).expect("tok");
    fs::create_dir(&yaml_path).expect("break yaml");
    assert!(remove_mcp_server(dir.path(), Some("reports".into()))
        .await
        .is_err());

    fs::remove_dir(&yaml_path).expect("clear yaml dir");
    let yaml_body = format!("mcp_servers:\n  - name: reports\n    url: {url_a}\n");
    fs::write(&yaml_path, yaml_body).expect("yaml");
    let retry = remove_mcp_server(dir.path(), Some("reports".into()))
        .await
        .expect("retry yaml");
    assert_eq!(retry, "MCP server 'reports' removed.");
    assert!(hermes_config::load_user_config_file(&yaml_path)
        .expect("yaml")
        .mcp_servers
        .is_empty());
    assert_eq!(
        resolve_bound_mcp_auth_token(&auth_path, "reports", url_a).expect("gone"),
        McpAuthLookup::Missing
    );

    fs::remove_file(&servers_path).expect("rm json");
    fs::write(
        &yaml_path,
        format!("mcp_servers:\n  - name: orphan_y\n    url: {url_a}\n"),
    )
    .expect("oy");
    let oy = remove_mcp_server(dir.path(), Some("orphan_y".into()))
        .await
        .expect("orphan y");
    assert_eq!(oy, "MCP server 'orphan_y' removed.");
    store_mcp_auth_token(&auth_path, "orphan_a", &dynamic_token("oa"), Some(url_a)).expect("oa");
    let oa = remove_mcp_server(dir.path(), Some("orphan_a".into()))
        .await
        .expect("orphan a");
    assert_eq!(oa, "MCP server 'orphan_a' removed.");
}

#[test]
fn mcp_auth_write_rejects_oversized_serialized_payload_for_store_and_remove() {
    let dir = tempfile::tempdir().expect("tempdir");
    let auth_path = dir.path().join(MCP_AUTH_FILENAME);
    let url = "https://a.example/mcp";

    let near_limit_tok = "x".repeat((MAX_MCP_AUTH_BYTES - 1024) as usize);
    store_mcp_auth_token(&auth_path, "s", &near_limit_tok, Some(url)).expect("near limit ok");
    assert!(matches!(
        resolve_bound_mcp_auth_token(&auth_path, "s", url).expect("readable near limit"),
        McpAuthLookup::Bound { .. }
    ));

    let preserved = fs::read(&auth_path).expect("read near limit");
    let huge_tok = "x".repeat(MAX_MCP_AUTH_BYTES as usize);
    let err = store_mcp_auth_token(&auth_path, "s", &huge_tok, Some(url))
        .expect_err("oversized single token");
    assert!(matches!(err, hermes_core::AgentError::Config(_)), "{err}");
    let extra_tok = "y".repeat(2048);
    let err2 = store_mcp_auth_token(&auth_path, "other", &extra_tok, Some(url))
        .expect_err("second token pushes store past limit");
    assert!(matches!(err2, hermes_core::AgentError::Config(_)), "{err2}");
    assert_eq!(fs::read(&auth_path).expect("preserved"), preserved);

    let remove_path = dir.path().join("compact_auth.json");
    let mut compact = String::from("{\"drop\":{\"token\":\"t\"}");
    for idx in 0..45_000 {
        let _ = write!(compact, ",\"k{idx}\":{{\"t\":1}}");
    }
    compact.push('}');
    assert!(compact.len() as u64 <= MAX_MCP_AUTH_BYTES);
    fs::write(&remove_path, &compact).expect("write compact store");
    assert!(remove_mcp_auth_entry(&remove_path, "drop")
        .expect("compact fallback allows removing from near-limit store"));
    let updated_raw = fs::read_to_string(&remove_path).expect("read updated compact");
    assert!(updated_raw.len() as u64 <= MAX_MCP_AUTH_BYTES);
    let updated_json: Value = serde_json::from_str(&updated_raw).expect("valid json");
    assert!(updated_json.get("drop").is_none());
    assert_eq!(updated_json["k0"]["t"], 1);
    assert_eq!(updated_json["k44999"]["t"], 1);
}

#[tokio::test]
async fn mcp_remove_matches_padded_yaml_and_auth_server_names() {
    let dir = tempfile::tempdir().expect("tempdir");
    let servers_path = dir.path().join("mcp_servers.json");
    let yaml_path = dir.path().join("config.yaml");
    let auth_path = dir.path().join(MCP_AUTH_FILENAME);
    let url_a = "https://reports-a.example/mcp";
    let url_b = "https://reports-b.example/mcp";

    fs::write(
        &servers_path,
        json!({ " reports ": { "url": url_a }, "other": { "url": url_b } }).to_string(),
    )
    .expect("json");
    fs::write(
        &yaml_path,
        format!("mcp_servers:\n  - name: \" reports \"\n    url: {url_a}\n  - name: other\n    url: {url_b}\n"),
    )
    .expect("yaml");
    store_mcp_auth_token(&auth_path, " reports ", &dynamic_token("pad"), Some(url_a))
        .expect("auth padded");
    store_mcp_auth_token(&auth_path, "other", &dynamic_token("keep"), Some(url_b))
        .expect("auth other");

    let msg = remove_mcp_server(dir.path(), Some("reports".into()))
        .await
        .expect("remove padded");
    assert_eq!(msg, "MCP server 'reports' removed.");
    assert_eq!(
        read_json(&servers_path),
        json!({ "other": { "url": url_b } })
    );
    let yaml = hermes_config::load_user_config_file(&yaml_path)
        .expect("yaml")
        .mcp_servers;
    assert_eq!(yaml.len(), 1);
    assert_eq!(yaml[0].name, "other");
    assert!(read_json(&auth_path).get(" reports ").is_none());
    assert!(read_json(&auth_path).get("other").is_some());
}

#[tokio::test]
async fn mcp_add_shares_config_lock_and_writes_atomically() {
    let dir = tempfile::tempdir().expect("tempdir");
    let servers_path = dir.path().join("mcp_servers.json");

    let (tx_locked, rx_locked) = std::sync::mpsc::channel();
    let (tx_release, rx_release) = std::sync::mpsc::channel();
    let hold_dir = dir.path().to_path_buf();
    let holder = std::thread::spawn(move || {
        with_mcp_config_lock_in(&hold_dir, |_| {
            tx_locked.send(()).expect("signal locked");
            rx_release.recv().expect("wait release");
            Ok(())
        })
        .expect("hold lock");
    });
    rx_locked.recv().expect("lock held");

    let add_dir = dir.path().to_path_buf();
    let add_task = tokio::spawn(async move {
        handle_mcp_add(
            &add_dir,
            add_url_args("reports", "https://reports-b.example/mcp"),
        )
        .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
    assert!(!servers_path.exists(), "add must wait for config lock");
    tx_release.send(()).expect("release lock");
    holder.join().expect("holder join");
    add_task.await.expect("add join").expect("add ok");
    assert_eq!(
        read_json(&servers_path)["reports"]["url"],
        "https://reports-b.example/mcp"
    );
    let leftovers = fs::read_dir(dir.path())
        .expect("readdir")
        .filter_map(Result::ok)
        .any(|e| e.file_name().to_string_lossy().contains(".tmp."));
    assert!(!leftovers);
}

#[tokio::test]
async fn mcp_add_propagates_io_error_when_config_path_is_directory() {
    let dir = tempfile::tempdir().expect("tempdir");
    fs::create_dir(dir.path().join("mcp_servers.json")).expect("dir as json");
    let dir_err = handle_mcp_add(
        dir.path(),
        add_url_args("reports", "https://reports-b.example/mcp"),
    )
    .await
    .expect_err("dir json must fail");
    assert!(
        matches!(dir_err, hermes_core::AgentError::Io(_)),
        "{dir_err}"
    );
}

#[test]
fn remove_lock_wrapper_always_acquires_lock_on_empty_profile() {
    let dir = tempfile::tempdir().expect("tempdir");
    let auth_path = dir.path().join(MCP_AUTH_FILENAME);
    let (removed, ran) = with_mcp_auth_remove_lock_in(dir.path(), &auth_path, "reports", || {
        assert!(
            dir.path()
                .join("mcp-tokens")
                .join(".mcp_auth.lock")
                .is_file(),
            "callback must run under acquired auth lock"
        );
        Ok(true)
    })
    .expect("locked remove");
    assert!(!removed && ran);
}

#[cfg(windows)]
#[test]
fn windows_case_insensitive_auth_filename_is_read_preserved_and_removed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let upper_path = dir.path().join("MCP_AUTH.JSON");
    let auth_path = dir.path().join(MCP_AUTH_FILENAME);
    let tok_a = dynamic_token("upper-a");
    let tok_b = dynamic_token("upper-b");
    let url_a = "https://upper-a.example/mcp";
    let url_b = "https://upper-b.example/mcp";

    fs::write(
        &upper_path,
        json!({ "a": { "token": tok_a, "server_url": url_a, "server_origin": "https://upper-a.example" } })
            .to_string(),
    )
    .expect("seed uppercase store");
    assert!(matches!(
        resolve_bound_mcp_auth_token(&auth_path, "a", url_a).expect("read upper"),
        McpAuthLookup::Bound { .. }
    ));

    store_mcp_auth_token(&auth_path, "b", &tok_b, Some(url_b)).expect("preserve a and add b");
    assert!(matches!(
        resolve_bound_mcp_auth_token(&auth_path, "a", url_a).expect("a preserved"),
        McpAuthLookup::Bound { .. }
    ));
    assert!(matches!(
        resolve_bound_mcp_auth_token(&auth_path, "b", url_b).expect("b present"),
        McpAuthLookup::Bound { .. }
    ));
    assert!(remove_mcp_auth_entry(&auth_path, "a").expect("remove a"));
    assert_eq!(
        resolve_bound_mcp_auth_token(&auth_path, "a", url_a).expect("a removed"),
        McpAuthLookup::Missing
    );
}
