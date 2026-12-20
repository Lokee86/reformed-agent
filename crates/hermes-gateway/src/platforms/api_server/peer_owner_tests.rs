use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::net::{TcpListener, TcpStream};

use super::peer_owner::{
    check_loopback_addresses, check_peer_uid_policy, lookup_peer_uid_in_proc_table,
    parse_effective_uid_from_proc_status, read_server_uid, requires_loopback_peer_check,
    verify_loopback_peer_owner_from_paths, PeerOwnerError, PEER_FORBIDDEN_BODY,
};
use super::{
    api_error, handle_api_accept_result, is_network_accessible, serve_accepted_connection_with,
    ApiServerRuntime,
};

const PROC_TCP_HEADER: &str =
    "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode";
const V6_LO: &str = "00000000000000000000000001000000";
const V4_MAPPED_LO: &str = "0000000000000000FFFF00000100007F";
pub(super) const HEALTH_REQUEST: &[u8] = b"GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n";

pub(super) fn peer_test_runtime(dir: &Path, auth_token: Option<&str>) -> ApiServerRuntime {
    let scheduler = hermes_cron::cron_scheduler_for_data_dir(dir.to_path_buf());
    ApiServerRuntime {
        auth_token: auth_token.map(str::to_string),
        cron_scheduler: Arc::new(scheduler),
        inbound_tx: Arc::default(),
        mailbox: Arc::default(),
        response_store: Arc::default(),
        run_cancels: Arc::default(),
        run_store: Arc::default(),
    }
}

pub(super) fn addr(raw: &str) -> SocketAddr {
    raw.parse().expect("parse test socket address")
}

fn proc_row(slot: u32, local: &str, remote: &str, state: &str, uid: u32) -> String {
    format!(
        "{slot}: {local} {remote} {state} 00000000:00000000 00:00000000 00000000  {uid} 0 12345"
    )
}

fn single_row_table(local: &str, remote: &str, state: &str, uid: u32) -> String {
    format!(
        "{PROC_TCP_HEADER}\n{}",
        proc_row(0, local, remote, state, uid)
    )
}

async fn write_fixture(path: &Path, content: &str) {
    tokio::fs::write(path, content)
        .await
        .expect("write proc fixture file");
}

async fn send_http_and_read(target: SocketAddr, request: &[u8]) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let bytes = tokio::time::timeout(Duration::from_secs(5), async {
        let mut client = TcpStream::connect(target).await.expect("connect to server");
        client.write_all(request).await.expect("write HTTP request");
        let mut response = Vec::new();
        client
            .read_to_end(&mut response)
            .await
            .expect("read HTTP response");
        response
    })
    .await
    .expect("HTTP client roundtrip timed out");
    String::from_utf8_lossy(&bytes).into_owned()
}

pub(super) async fn roundtrip_with_verifier(
    runtime: ApiServerRuntime,
    request: &[u8],
    override_peer: Option<SocketAddr>,
    verify_result: Result<(), PeerOwnerError>,
) -> (String, bool) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let target = listener.local_addr().expect("listener addr");
    let called = Arc::new(AtomicBool::new(false));
    let called_flag = Arc::clone(&called);
    let server_task = tokio::spawn(async move {
        let (stream, accepted_peer) = listener.accept().await.expect("accept peer");
        let peer = override_peer.unwrap_or(accepted_peer);
        serve_accepted_connection_with(stream, peer, runtime, move |_, _| {
            called_flag.store(true, Ordering::SeqCst);
            async move { verify_result }
        })
        .await
        .expect("serve accepted connection");
    });

    let response = send_http_and_read(target, request).await;
    server_task.await.expect("join server task");
    (response, called.load(Ordering::SeqCst))
}

#[test]
fn lookup_ipv4_little_endian_selects_client_socket_row() {
    let server = addr("127.0.0.1:8090");
    let client = addr("127.0.0.1:40000");
    let alt_client = addr("127.0.0.2:40000");
    let table = [
        PROC_TCP_HEADER.to_string(),
        proc_row(0, "0100007F:1F9A", "0100007F:9C40", "01", 0),
        proc_row(1, "0100007F:9C40", "0100007F:1F9A", "01", 1000),
        proc_row(2, "0200007f:9c40", "0100007f:1f9a", "01", 2001),
    ]
    .join("\n");

    assert_eq!(
        lookup_peer_uid_in_proc_table(&table, server, client),
        Some(1000)
    );
    assert_eq!(
        lookup_peer_uid_in_proc_table(&table, server, alt_client),
        Some(2001)
    );
}

#[test]
fn lookup_ipv6_loopback_and_ipv4_mapped_rows() {
    let srv6 = format!("{V6_LO}:1F9A");
    let cli6 = format!("{V6_LO}:9C40");
    let tcp6 = [
        PROC_TCP_HEADER.to_string(),
        proc_row(0, &srv6, &cli6, "01", 99),
        proc_row(1, &cli6, &srv6, "01", 1042),
        proc_row(
            2,
            &format!("{V4_MAPPED_LO}:9C40"),
            &format!("{V4_MAPPED_LO}:1F9A"),
            "01",
            1043,
        ),
    ]
    .join("\n");
    let tcp4 = single_row_table("0100007F:9C40", "0100007F:1F9A", "01", 1044);

    let v4_s = addr("127.0.0.1:8090");
    let v4_c = addr("127.0.0.1:40000");
    let mapped_s = addr("[::ffff:127.0.0.1]:8090");
    let mapped_c = addr("[::ffff:127.0.0.1]:40000");
    assert_eq!(
        lookup_peer_uid_in_proc_table(&tcp6, addr("[::1]:8090"), addr("[::1]:40000")),
        Some(1042)
    );
    assert_eq!(lookup_peer_uid_in_proc_table(&tcp6, v4_s, v4_c), Some(1043));
    assert_eq!(
        lookup_peer_uid_in_proc_table(&tcp6, mapped_s, mapped_c),
        Some(1043)
    );
    assert_eq!(
        lookup_peer_uid_in_proc_table(&tcp4, mapped_s, mapped_c),
        Some(1044)
    );
}

#[test]
fn lookup_filters_non_established_states_and_keeps_active_established() {
    let server = addr("127.0.0.1:8090");
    let client = addr("127.0.0.1:40000");
    for state in ["02", "03", "06", "07", "08", "09", "0A", "0B"] {
        let table = single_row_table("0100007F:9C40", "0100007F:1F9A", state, 0);
        assert_eq!(
            lookup_peer_uid_in_proc_table(&table, server, client),
            None,
            "state {state} must not match established-only peer lookup"
        );
    }
    for state in ["01", "04", "05"] {
        let active = single_row_table("0100007F:9C40", "0100007F:1F9A", state, 1007);
        assert_eq!(
            lookup_peer_uid_in_proc_table(&active, server, client),
            Some(1007),
            "client socket in state {state} keeps its owner UID"
        );
        // Time-wait and orphaned rows have no socket inode and report UID 0, not the owner.
        for inode in ["0", "00", "invalid"] {
            let orphan = active.replace(" 1007 0 12345", &format!(" 0 0 {inode}"));
            assert_eq!(lookup_peer_uid_in_proc_table(&orphan, server, client), None);
        }
    }
    let mixed = [
        PROC_TCP_HEADER.to_string(),
        proc_row(0, "0100007F:9C40", "0100007F:1F9A", "06", 0),
        proc_row(1, "0100007F:9C40", "0100007F:1F9A", "01", 1005),
    ]
    .join("\n");
    assert_eq!(
        lookup_peer_uid_in_proc_table(&mixed, server, client),
        Some(1005)
    );
}

#[test]
fn lookup_ignores_malformed_proc_table_lines() {
    let non_ascii_32 = "\u{00e9}".repeat(16);
    let malformed = [
        String::new(),
        PROC_TCP_HEADER.to_string(),
        "0: missing_colon 0100007F:1F9A 01 0:0 0:0 0 1000 0 1".to_string(),
        "1: 0100007F:9C4 0100007F:1F9A 01 0:0 0:0 0 1000 0 1".to_string(),
        "2: 0100007F:+9C4 0100007F:1F9A 01 0:0 0:0 0 1000 0 1".to_string(),
        "3: 0100007G:9C40 0100007F:1F9A 01 0:0 0:0 0 1000 0 1".to_string(),
        "4: 0100007F0100007F:9C40 0100007F:1F9A 01 0:0 0:0 0 1000 0 1".to_string(),
        "5: 0100007F:9C40 0100007F:1F9A 1 0:0 0:0 0 1000 0 1".to_string(),
        "6: 0100007F:9C40 0100007F:1F9A ZZ 0:0 0:0 0 1000 0 1".to_string(),
        "7: 0100007F:9C40 0100007F:1F9A 01 0:0 0:0 0 notauid 0 1".to_string(),
        "8: 0100007F:9C40 0100007F:1F9A 01 truncated".to_string(),
        format!("9: {non_ascii_32}:9C40 0100007F:1F9A 01 0:0 0:0 0 1000 0 1"),
    ]
    .join("\n");

    assert_eq!(
        lookup_peer_uid_in_proc_table(&malformed, addr("127.0.0.1:8090"), addr("127.0.0.1:40000")),
        None
    );
}

#[test]
fn parse_effective_uid_reads_second_column_from_proc_status() {
    let status = "Name:\thermes\nUid:\t1000\t2000\t2000\t2000\nGid:\t1000\t1000\t1000\t1000\n";
    assert_eq!(parse_effective_uid_from_proc_status(status), Some(2000));
    assert_eq!(
        parse_effective_uid_from_proc_status("Uid:\t0\t0\t0\t0\n"),
        Some(0)
    );
    assert_eq!(
        parse_effective_uid_from_proc_status("Name:\thermes\n"),
        None
    );
    assert_eq!(parse_effective_uid_from_proc_status("Uid:\t1000\n"), None);
    assert_eq!(
        parse_effective_uid_from_proc_status("Uid:\t1000\tinvalid\t0\t0\n"),
        None
    );
}

#[test]
fn policy_and_loopback_address_checks_fail_closed_with_clear_messages() {
    assert_eq!(check_peer_uid_policy(1000, Some(1000)), Ok(()));
    let mismatch = check_peer_uid_policy(1000, Some(2000)).expect_err("UID mismatch must fail");
    assert_eq!(
        mismatch,
        PeerOwnerError::UidMismatch {
            expected: 1000,
            observed: 2000
        }
    );
    assert!(
        mismatch.to_string().contains("2000") && mismatch.to_string().contains("1000"),
        "mismatch message must cite observed and expected UIDs"
    );

    let unavailable = check_peer_uid_policy(1000, None).expect_err("missing UID must fail");
    assert_eq!(unavailable, PeerOwnerError::PeerUidUnavailable);
    assert!(
        unavailable.to_string().contains("/proc/net/tcp*"),
        "error should cite proc tables"
    );
    assert!(
        PeerOwnerError::ProcessUidUnavailable
            .to_string()
            .contains("effective UID"),
        "process UID error must explain missing effective UID"
    );

    let lo_v4 = addr("127.0.0.1:8090");
    let lan_ip = addr("10.0.0.5:8090");
    assert_eq!(check_loopback_addresses(lo_v4, addr("[::1]:40000")), Ok(()));
    let bad_local = check_loopback_addresses(lan_ip, lo_v4).expect_err("non-loopback must fail");
    assert_eq!(bad_local, PeerOwnerError::NonLoopbackAddress(lan_ip));
    assert!(
        bad_local.to_string().contains("10.0.0.5:8090"),
        "error should cite offending addr"
    );
    assert_eq!(
        check_loopback_addresses(lo_v4, lan_ip),
        Err(PeerOwnerError::NonLoopbackAddress(lan_ip))
    );
}

#[test]
fn requires_loopback_peer_check_matches_tokenless_config_rules() {
    assert!(
        !is_network_accessible("localhost"),
        "localhost must resolve exclusively to loopback addresses"
    );
    assert!(
        !is_network_accessible("[::1]"),
        "bracketed IPv6 loopback host must not be classified as network accessible"
    );
    assert!(
        is_network_accessible("[::]"),
        "bracketed IPv6 unspecified host must be classified as network accessible"
    );
    assert!(
        requires_loopback_peer_check(None),
        "unset token requires loopback peer check"
    );
    assert!(
        requires_loopback_peer_check(Some("")),
        "empty token requires loopback peer check"
    );
    assert!(
        requires_loopback_peer_check(Some("  \t ")),
        "blank token requires loopback peer check"
    );
    assert!(
        !requires_loopback_peer_check(Some("local-test-token")),
        "configured token bypasses loopback proc check"
    );
}

#[tokio::test]
async fn verify_from_paths_resolves_ipv4_and_ipv6_tables_with_fallback() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let tcp4 = dir.path().join("tcp");
    let tcp6 = dir.path().join("tcp6");
    let missing = dir.path().join("missing");

    write_fixture(
        &tcp4,
        &single_row_table("0100007F:9C40", "0100007F:1F9A", "01", 1000),
    )
    .await;
    let tcp6_text = single_row_table(
        &format!("{V6_LO}:9C40"),
        &format!("{V6_LO}:1F9A"),
        "01",
        1000,
    );
    write_fixture(&tcp6, &tcp6_text).await;

    let v4 = (addr("127.0.0.1:8090"), addr("127.0.0.1:40000"));
    let v6 = (addr("[::1]:8090"), addr("[::1]:40000"));
    assert_eq!(
        verify_loopback_peer_owner_from_paths(1000, &[&tcp4, &tcp6], v4.0, v4.1).await,
        Ok(())
    );
    assert_eq!(
        verify_loopback_peer_owner_from_paths(1000, &[&missing, &tcp6], v6.0, v6.1).await,
        Ok(())
    );
    assert_eq!(
        verify_loopback_peer_owner_from_paths(1000, &[&tcp4, &tcp6], v6.0, v6.1).await,
        Ok(())
    );
}

#[tokio::test]
async fn verify_from_paths_fails_closed_on_missing_files_or_uid_mismatch() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let tcp4 = dir.path().join("tcp");
    let missing = dir.path().join("missing");
    let server = addr("127.0.0.1:8090");
    let client = addr("127.0.0.1:40000");

    assert_eq!(
        verify_loopback_peer_owner_from_paths(2000, &[&missing], server, client).await,
        Err(PeerOwnerError::PeerUidUnavailable)
    );
    write_fixture(
        &tcp4,
        &single_row_table("0100007F:9C40", "0100007F:1F9A", "01", 1000),
    )
    .await;
    assert_eq!(
        verify_loopback_peer_owner_from_paths(2000, &[&tcp4], server, client).await,
        Err(PeerOwnerError::UidMismatch {
            expected: 2000,
            observed: 1000
        })
    );
}

#[tokio::test]
async fn read_server_uid_fails_closed_and_refuses_the_overflow_uid() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let status = dir.path().join("status");
    let overflow = dir.path().join("overflowuid");
    let missing = dir.path().join("missing");

    assert_eq!(
        read_server_uid(&missing, &overflow).await,
        Err(PeerOwnerError::ProcessUidUnavailable)
    );
    write_fixture(&status, "Name:\thermes\n").await;
    assert_eq!(
        read_server_uid(&status, &overflow).await,
        Err(PeerOwnerError::ProcessUidUnavailable)
    );
    write_fixture(&status, "Uid:\t1000\t2000\t2000\t2000\n").await;
    write_fixture(&overflow, "70000\n").await;
    assert_eq!(read_server_uid(&status, &overflow).await, Ok(2000));
    write_fixture(&status, "Uid:\t0\t70000\t70000\t70000\n").await;
    assert_eq!(
        read_server_uid(&status, &overflow).await,
        Err(PeerOwnerError::OverflowServerUid)
    );
    write_fixture(&status, "Uid:\t0\t65534\t65534\t65534\n").await;
    assert_eq!(read_server_uid(&status, &overflow).await, Ok(65534));
    assert_eq!(
        read_server_uid(&status, &missing).await,
        Err(PeerOwnerError::ProcessUidUnavailable)
    );
    write_fixture(&overflow, "invalid\n").await;
    assert_eq!(
        read_server_uid(&status, &overflow).await,
        Err(PeerOwnerError::ProcessUidUnavailable)
    );
    assert!(PeerOwnerError::OverflowServerUid
        .to_string()
        .contains("overflow UID"));
}

#[tokio::test]
async fn serve_accepted_connection_refuses_mismatched_uid_and_non_loopback_peer() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let runtime = peer_test_runtime(dir.path(), None);
    let expected_json: serde_json::Value =
        serde_json::from_str(PEER_FORBIDDEN_BODY).expect("parse forbidden body");
    let message = expected_json["error"]["message"]
        .as_str()
        .unwrap_or_default();
    assert_eq!(expected_json, api_error(message, "auth_error", 403));

    let mismatch = Err(PeerOwnerError::UidMismatch {
        expected: 1000,
        observed: 2000,
    });
    for (override_peer, expected_called) in
        [(None, true), (Some(addr("198.51.100.9:44444")), false)]
    {
        let (response, called) =
            roundtrip_with_verifier(runtime.clone(), HEALTH_REQUEST, override_peer, mismatch).await;
        assert!(
            response.starts_with("HTTP/1.1 403 Forbidden\r\n"),
            "got: {response}"
        );
        assert!(
            response.contains(PEER_FORBIDDEN_BODY),
            "missing JSON error body: {response}"
        );
        assert!(
            response.contains("X-Content-Type-Options: nosniff\r\n"),
            "forbidden response must preserve security headers"
        );
        assert_eq!(called, expected_called);
    }
}

#[tokio::test]
async fn serve_accepted_connection_bypasses_proc_check_when_token_configured() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let runtime = peer_test_runtime(dir.path(), Some("local-test-token"));
    let authed_req =
        b"GET /health HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer local-test-token\r\n\r\n";

    for (request, expected_status) in [
        (HEALTH_REQUEST, "HTTP/1.1 401 Unauthorized"),
        (authed_req.as_slice(), "HTTP/1.1 200 OK"),
    ] {
        let (response, called) = roundtrip_with_verifier(
            runtime.clone(),
            request,
            None,
            Err(PeerOwnerError::PeerUidUnavailable),
        )
        .await;
        assert!(response.starts_with(expected_status), "got: {response}");
        assert!(
            !called,
            "configured auth_token must not invoke loopback proc lookup"
        );
    }
}

#[tokio::test]
async fn live_loopback_accept_allows_same_owner_process() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let runtime = peer_test_runtime(dir.path(), None);

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind IPv4 loopback");
    let target = listener.local_addr().expect("IPv4 listener addr");
    let rt = runtime.clone();
    let accept_task = tokio::spawn(async move {
        handle_api_accept_result(listener.accept().await, &rt);
    });
    let response = send_http_and_read(target, HEALTH_REQUEST).await;
    accept_task.await.expect("join IPv4 accept task");
    assert!(
        response.starts_with("HTTP/1.1 200 OK\r\n"),
        "IPv4 loopback failed: {response}"
    );

    if let Ok(v6_listener) = TcpListener::bind("[::1]:0").await {
        let v6_target = v6_listener.local_addr().expect("IPv6 listener addr");
        let accept_v6 = tokio::spawn(async move {
            handle_api_accept_result(v6_listener.accept().await, &runtime);
        });
        let v6_resp = send_http_and_read(v6_target, HEALTH_REQUEST).await;
        accept_v6.await.expect("join IPv6 accept task");
        assert!(
            v6_resp.starts_with("HTTP/1.1 200 OK\r\n"),
            "IPv6 loopback failed: {v6_resp}"
        );
    }
}
