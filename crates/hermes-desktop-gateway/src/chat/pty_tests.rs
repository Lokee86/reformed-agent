use std::sync::Arc;

use hermes_config::GatewayConfig;
use serde_json::{json, Map, Value};
use tokio::sync::mpsc;

use super::pty_buffer::{
    DisconnectedConns, PtyError, PtyOwner, PtyRingBuffer, GATEWAY_PTY_MAX_TOTAL_BYTES,
    PTY_MAX_WRITE_BYTES, PTY_RING_MAX_BYTES,
};
use super::pty_manager::PtyManager;
use super::{Chat, Conn, Origin, Request};
use crate::rpc_scope::{policy_for_method, RpcScope, SessionBinding};

fn test_owner(session_id: &str) -> PtyOwner {
    PtyOwner {
        profile_id: "profile-a".into(),
        workspace_id: "ws-a".into(),
        session_id: session_id.into(),
    }
}

fn test_chat(dir: &std::path::Path) -> Arc<Chat> {
    let cfg = GatewayConfig {
        home_dir: Some(dir.to_string_lossy().into_owned()),
        ..Default::default()
    };
    Arc::new(Chat::new(cfg))
}

fn make_conn(origin: Origin, host_input: bool) -> Conn {
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut conn = Conn::new(1, tx, true);
    conn.origin = origin;
    conn.host_input = host_input;
    conn
}

#[test]
fn ring_buffer_tracks_sequence_eviction_and_truncation() {
    let mut ring = PtyRingBuffer::new(8);
    assert_eq!(ring.capacity_budget(), 8);
    assert_eq!(ring.next_seq(), 0);

    ring.push(b"");
    assert_eq!(ring.next_seq(), 0);

    ring.push(b"abcd");
    let c1 = ring.read_since(0);
    assert_eq!(c1.bytes, b"abcd");
    assert_eq!(c1.next_seq, 4);
    assert!(!c1.truncated);

    let empty = ring.read_since(4);
    assert!(empty.bytes.is_empty());
    assert_eq!(empty.next_seq, 4);
    assert!(!empty.truncated);

    // Partial overflow evicts oldest 2 bytes ("ab")
    ring.push(b"efghij");
    assert_eq!(ring.next_seq(), 10);
    let c2 = ring.read_since(0);
    assert_eq!(c2.bytes, b"cdefghij");
    assert_eq!(c2.next_seq, 10);
    assert!(c2.truncated);

    let c3 = ring.read_since(4);
    assert_eq!(c3.bytes, b"efghij");
    assert_eq!(c3.next_seq, 10);
    assert!(!c3.truncated);

    // Oversized single push replaces entire buffer
    ring.push(b"0123456789ABCDEF");
    assert_eq!(ring.next_seq(), 26);
    let c4 = ring.read_since(10);
    assert_eq!(c4.bytes, b"89ABCDEF");
    assert_eq!(c4.next_seq, 26);
    assert!(c4.truncated);

    // Minimum capacity floor of 1
    let mut tiny = PtyRingBuffer::new(0);
    assert_eq!(tiny.capacity_budget(), 1);
    tiny.push(b"xy");
    assert_eq!(tiny.read_since(0).bytes, b"y");
}

#[test]
fn pty_error_display_and_constants() {
    assert_eq!(PTY_RING_MAX_BYTES, 256 * 1024);
    assert_eq!(GATEWAY_PTY_MAX_TOTAL_BYTES, 8 * 1024 * 1024);
    assert_eq!(PTY_MAX_WRITE_BYTES, 64 * 1024);

    assert!(PtyError::Unsupported("win".into())
        .to_string()
        .contains("win"));
    assert!(PtyError::NotFound("p1".into()).to_string().contains("p1"));
    assert!(PtyError::OwnerMismatch.to_string().contains("owner"));
    assert!(PtyError::StaleAttachment {
        expected: 2,
        actual: 1
    }
    .to_string()
    .contains("expected generation 2"));
    assert!(PtyError::BudgetExceeded("full".into())
        .to_string()
        .contains("full"));
    assert!(PtyError::InvalidParams("bad".into())
        .to_string()
        .contains("bad"));
    assert!(PtyError::Io("eof".into()).to_string().contains("eof"));
}

#[test]
fn rpc_scope_registers_all_terminal_methods() {
    for method in [
        "terminal.open",
        "terminal.write",
        "terminal.resize",
        "terminal.read_since",
        "terminal.detach",
        "terminal.close",
    ] {
        let policy = policy_for_method(method).expect("terminal method must have policy");
        assert_eq!(policy.scope, RpcScope::HostExec);
        assert_eq!(
            policy.session_binding,
            SessionBinding::RequiredParam("session_id")
        );
    }
}

#[test]
fn manager_validates_dimensions_and_missing_ids() {
    let mgr = PtyManager::default();
    let owner = test_owner("s1");
    let tmp = tempfile::tempdir().unwrap();

    assert!(matches!(
        mgr.open_or_attach(owner.clone(), tmp.path(), 0, 24, 1),
        Err(PtyError::InvalidParams(_))
    ));
    assert!(matches!(
        mgr.open_or_attach(owner.clone(), tmp.path(), 80, 0, 1),
        Err(PtyError::InvalidParams(_))
    ));
    assert!(matches!(
        mgr.open_or_attach(owner.clone(), tmp.path(), 501, 24, 1),
        Err(PtyError::InvalidParams(_))
    ));
    assert!(matches!(
        mgr.write("missing", &owner, 1, 1, b"hi"),
        Err(PtyError::NotFound(_))
    ));
    assert!(matches!(
        mgr.write(
            "missing",
            &owner,
            1,
            1,
            &vec![b'a'; PTY_MAX_WRITE_BYTES + 1]
        ),
        Err(PtyError::BudgetExceeded(_))
    ));
    assert!(matches!(
        mgr.resize("missing", &owner, 1, 1, 80, 24),
        Err(PtyError::NotFound(_))
    ));
    assert!(matches!(
        mgr.resize("missing", &owner, 1, 1, 0, 24),
        Err(PtyError::InvalidParams(_))
    ));
    assert!(matches!(
        mgr.read_since("missing", &owner, 1, 1, 0),
        Err(PtyError::NotFound(_))
    ));
    assert!(matches!(
        mgr.detach("missing", &owner, 1, 1),
        Err(PtyError::NotFound(_))
    ));
    assert!(matches!(
        mgr.close("missing", &owner, 1, 1),
        Err(PtyError::NotFound(_))
    ));
}

#[cfg(not(unix))]
#[test]
fn manager_returns_explicit_unsupported_on_windows() {
    let mgr = PtyManager::default();
    let tmp = tempfile::tempdir().unwrap();
    let err = mgr
        .open_or_attach(test_owner("s-win"), tmp.path(), 80, 24, 1)
        .unwrap_err();
    assert!(matches!(err, PtyError::Unsupported(_)));
}

#[cfg(unix)]
#[test]
fn manager_unix_lifecycle_reattach_isolation_and_close() {
    let mgr = PtyManager::default();
    let tmp = tempfile::tempdir().unwrap();
    let owner = test_owner("s-unix");
    let other_owner = test_owner("s-other");

    // Interactive shells can send terminal queries that the test never answers.
    let first = mgr
        .open_or_attach_with_shell(owner.clone(), tmp.path(), 80, 24, 10, Some("/bin/sh"))
        .expect("unix pty open");
    assert!(!first.reused);
    assert_eq!(first.attachment_generation, 1);

    // Idempotent reattach increments generation and invalidates old generation
    let second = mgr
        .open_or_attach(owner.clone(), tmp.path(), 100, 30, 11)
        .expect("unix pty reattach");
    assert!(second.reused);
    assert_eq!(second.pty_id, first.pty_id);
    assert_eq!(second.attachment_generation, 2);

    // Stale generation is rejected
    assert!(matches!(
        mgr.write(&first.pty_id, &owner, 10, 1, b"echo stale\n"),
        Err(PtyError::StaleAttachment {
            expected: 2,
            actual: 1
        })
    ));

    // Owner mismatch is rejected
    assert!(matches!(
        mgr.write(&first.pty_id, &other_owner, 11, 2, b"echo bad\n"),
        Err(PtyError::OwnerMismatch)
    ));

    // Write, resize, read_since (poll for actual printf output, not input echo), detach, reattach, close
    mgr.resize(&second.pty_id, &owner, 11, 2, 90, 25).unwrap();
    mgr.write(
        &second.pty_id,
        &owner,
        11,
        2,
        b"printf '%s%s\\n' PTY_ OK_MARKER\n",
    )
    .unwrap();
    let mut collected = String::new();
    let mut seq = 0u64;
    for _ in 0..40 {
        let chunk = mgr.read_since(&second.pty_id, &owner, 11, 2, seq).unwrap();
        seq = chunk.next_seq;
        collected.push_str(&String::from_utf8_lossy(&chunk.bytes));
        if collected.contains("PTY_OK_MARKER") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(
        collected.contains("PTY_OK_MARKER"),
        "expected PTY_OK_MARKER in PTY output, got: {collected:?}"
    );

    // Detach revokes access for the detached controller until reattach
    mgr.detach(&second.pty_id, &owner, 11, 2).unwrap();
    assert!(matches!(
        mgr.write(&second.pty_id, &owner, 11, 2, b"echo after_detach\n"),
        Err(PtyError::StaleAttachment { .. })
    ));
    assert!(matches!(
        mgr.read_since(&second.pty_id, &owner, 11, 2, seq),
        Err(PtyError::StaleAttachment { .. })
    ));
    assert!(matches!(
        mgr.close(&second.pty_id, &owner, 11, 2),
        Err(PtyError::StaleAttachment { .. })
    ));

    // Reattach restores access with a new generation, then close succeeds
    let third = mgr
        .open_or_attach(owner.clone(), tmp.path(), 90, 25, 12)
        .expect("unix pty reattach after detach");
    assert_eq!(third.attachment_generation, 3);
    mgr.close(&third.pty_id, &owner, 12, 3).unwrap();
    assert!(matches!(
        mgr.read_since(&third.pty_id, &owner, 12, 3, 0),
        Err(PtyError::NotFound(_))
    ));
}

#[tokio::test]
async fn pty_rpc_rejects_webapp_and_invalid_params() {
    let tmp = tempfile::tempdir().unwrap();
    let chat = test_chat(tmp.path());

    // Webapp / remote connections are always denied
    let webapp = make_conn(Origin::Webapp, false);
    let mut params = Map::new();
    params.insert("session_id".into(), Value::String("s1".into()));
    let open_handler = super::pty_rpc::METHODS
        .iter()
        .find(|(name, _)| *name == "terminal.open")
        .unwrap()
        .1;
    let err = open_handler(Request {
        chat: Arc::clone(&chat),
        conn: webapp,
        params: params.clone(),
    })
    .await
    .unwrap_err();
    assert_eq!(err.0, super::host::NOT_AVAILABLE);

    // Local native connection with missing session_id fails closed with INVALID_PARAMS
    let local = make_conn(Origin::Local, true);
    let err = open_handler(Request {
        chat: Arc::clone(&chat),
        conn: local.clone(),
        params: Map::new(),
    })
    .await
    .unwrap_err();
    assert_eq!(err.0, super::INVALID_PARAMS);

    // Local native connection with bad cols type fails closed
    let mut bad_cols = Map::new();
    bad_cols.insert("session_id".into(), json!("s1"));
    bad_cols.insert("cols".into(), json!("wide"));
    let err = open_handler(Request {
        chat: Arc::clone(&chat),
        conn: local.clone(),
        params: bad_cols,
    })
    .await
    .unwrap_err();
    assert_eq!(err.0, super::INVALID_PARAMS);

    // Local native terminal.write / resize / read_since / detach / close on missing PTY
    for (method, extra) in [
        (
            "terminal.write",
            json!({"session_id": "s1", "pty_id": "p1", "attachment_generation": 1, "data": "ls\n"}),
        ),
        (
            "terminal.resize",
            json!({"session_id": "s1", "pty_id": "p1", "attachment_generation": 1, "cols": 80, "rows": 24}),
        ),
        (
            "terminal.read_since",
            json!({"session_id": "s1", "pty_id": "p1", "attachment_generation": 1, "since_seq": 0}),
        ),
        (
            "terminal.detach",
            json!({"session_id": "s1", "pty_id": "p1", "attachment_generation": 1}),
        ),
        (
            "terminal.close",
            json!({"session_id": "s1", "pty_id": "p1", "attachment_generation": 1}),
        ),
    ] {
        let handler = super::pty_rpc::METHODS
            .iter()
            .find(|(name, _)| *name == method)
            .unwrap()
            .1;
        let map = extra.as_object().unwrap().clone();
        let err = handler(Request {
            chat: Arc::clone(&chat),
            conn: local.clone(),
            params: map,
        })
        .await
        .unwrap_err();
        assert_eq!(err.0, 4004, "{method} should return NOT_FOUND");
    }

    // Invalid attachment_generation (non-u64) triggers req_u64 error path.
    let write_handler = super::pty_rpc::METHODS
        .iter()
        .find(|(name, _)| *name == "terminal.write")
        .unwrap()
        .1;
    let bad_gen =
        json!({"session_id": "s1", "pty_id": "p1", "attachment_generation": "bad", "data": "x"})
            .as_object()
            .unwrap()
            .clone();
    let err = write_handler(Request {
        chat: Arc::clone(&chat),
        conn: local.clone(),
        params: bad_gen,
    })
    .await
    .unwrap_err();
    assert_eq!(err.0, super::INVALID_PARAMS);

    // Exercise every map_pty_error variant.
    assert_eq!(
        super::pty_rpc::map_pty_error(PtyError::Unsupported("u".into())).0,
        5010
    );
    assert_eq!(
        super::pty_rpc::map_pty_error(PtyError::NotFound("n".into())).0,
        4004
    );
    assert_eq!(
        super::pty_rpc::map_pty_error(PtyError::OwnerMismatch).0,
        -32003
    );
    assert_eq!(
        super::pty_rpc::map_pty_error(PtyError::StaleAttachment {
            expected: 2,
            actual: 1
        })
        .0,
        4090
    );
    assert_eq!(
        super::pty_rpc::map_pty_error(PtyError::BudgetExceeded("b".into())).0,
        4029
    );
    assert_eq!(
        super::pty_rpc::map_pty_error(PtyError::InvalidParams("i".into())).0,
        super::INVALID_PARAMS
    );
    assert_eq!(
        super::pty_rpc::map_pty_error(PtyError::Io("io".into())).0,
        5001
    );
}

#[test]
fn disconnected_conns_evicts_oldest_entries_above_capacity() {
    let mut tracked = DisconnectedConns::default();
    for id in 0..4100u64 {
        tracked.record(id);
    }
    assert!(!tracked.contains(0));
    assert!(tracked.contains(4099));
}

#[test]
fn decode_utf8_holding_incomplete_tail_preserves_split_multibyte_and_advances_invalid() {
    use super::pty_rpc::decode_utf8_holding_incomplete_tail;

    // Split 3-byte euro sign (0xE2 0x82 0xAC) across two incremental reads.
    let mut ring = PtyRingBuffer::new(64);
    ring.push(&[b'h', b'i', 0xE2, 0x82]);
    let c1 = ring.read_since(0);
    let (out1, seq1) = decode_utf8_holding_incomplete_tail(&c1.bytes, c1.next_seq);
    assert_eq!(out1, "hi");
    assert_eq!(seq1, 2);

    ring.push(&[0xAC, b'!']);
    let c2 = ring.read_since(seq1);
    let (out2, seq2) = decode_utf8_holding_incomplete_tail(&c2.bytes, c2.next_seq);
    assert_eq!(out2, "€!");
    assert_eq!(seq2, 6);

    // Genuinely invalid byte 0xFF decodes lossily without stalling next_seq.
    let (bad_out, bad_seq) = decode_utf8_holding_incomplete_tail(&[b'a', 0xFF], 2);
    assert_eq!(bad_out, "a\u{FFFD}");
    assert_eq!(bad_seq, 2);

    // Empty slice returns empty without underflow.
    assert_eq!(
        decode_utf8_holding_incomplete_tail(b"", 0),
        (String::new(), 0)
    );
}
