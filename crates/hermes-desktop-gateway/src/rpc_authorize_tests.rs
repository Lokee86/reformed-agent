use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde_json::{json, Map, Value};

use super::*;
use crate::chat::{Chat, Conn};
use crate::rpc_scope::METHOD_POLICIES;

fn caller(scopes: &[RpcScope], sessions: Option<&[&str]>) -> RpcCallerPolicy {
    RpcCallerPolicy {
        scopes: scopes.iter().copied().collect(),
        allowed_sessions: sessions.map(|s| s.iter().map(|x| (*x).to_owned()).collect()),
        revocation_generation: 2,
        expires_at_ms: 1000,
    }
}

#[test]
fn gateway_registry_and_method_policies_match_bidirectionally_without_duplicates() {
    let mut policy_names = BTreeSet::new();
    for entry in METHOD_POLICIES {
        assert!(
            policy_names.insert(entry.method),
            "duplicate policy entry for {}",
            entry.method
        );
    }
    let registered_names: BTreeSet<&'static str> = crate::chat::registered_method_names(true)
        .into_iter()
        .collect();
    assert_eq!(
        policy_names, registered_names,
        "METHOD_POLICIES and the complete method registry must be bidirectionally identical"
    );
}

#[test]
fn authorize_rpc_enforces_scopes_canonical_sessions_expiry_and_exact_revocation() {
    let mut params = Map::new();
    params.insert("session_id".into(), json!("sess-1"));

    let full = caller(
        &[
            RpcScope::DiagnosticsRead,
            RpcScope::SessionRead,
            RpcScope::SessionWrite,
            RpcScope::ApprovalRespond,
        ],
        None,
    );
    assert_eq!(
        authorize_rpc("unknown.method", &params, &full, 500, 2),
        Err(RpcAuthError::UnknownMethod("unknown.method".into()))
    );

    // Exact revocation-generation equality: both older (<) and future (>) generations fail closed.
    assert_eq!(
        authorize_rpc("session.status", &params, &full, 500, 3),
        Err(RpcAuthError::Revoked {
            caller_gen: 2,
            active_gen: 3
        })
    );
    assert_eq!(
        authorize_rpc("session.status", &params, &full, 500, 1),
        Err(RpcAuthError::Revoked {
            caller_gen: 2,
            active_gen: 1
        })
    );
    assert_eq!(
        authorize_rpc("session.status", &params, &full, 1000, 2),
        Err(RpcAuthError::Expired)
    );

    let read_only = caller(&[RpcScope::SessionRead], Some(&["sess-1"]));
    assert_eq!(
        authorize_rpc("prompt.submit", &params, &read_only, 500, 2),
        Err(RpcAuthError::MissingScope {
            method: "prompt.submit".into(),
            required: RpcScope::SessionWrite,
        })
    );
    assert!(authorize_rpc("session.status", &params, &read_only, 500, 2).is_ok());

    let mut other = Map::new();
    other.insert("session_id".into(), json!("sess-2"));
    assert_eq!(
        authorize_rpc("session.status", &other, &read_only, 500, 2),
        Err(RpcAuthError::UnauthorizedSession {
            method: "session.status".into(),
            session_id: "sess-2".into(),
        })
    );

    assert_eq!(
        authorize_rpc("session.status", &Map::new(), &read_only, 500, 2),
        Err(RpcAuthError::MissingSessionId("session.status".into()))
    );
    for bad_val in [json!(null), json!(42), json!(""), json!(" sess-1 ")] {
        let mut m = Map::new();
        m.insert("session_id".into(), bad_val);
        assert!(matches!(
            authorize_rpc("session.status", &m, &read_only, 500, 2),
            Err(RpcAuthError::InvalidSessionId { .. })
        ));
    }

    let writer = caller(&[RpcScope::SessionWrite], Some(&["sess-1"]));
    assert!(authorize_rpc("slash.exec", &Map::new(), &writer, 500, 2).is_ok());
    assert!(authorize_rpc("slash.exec", &params, &writer, 500, 2).is_ok());
    assert!(matches!(
        authorize_rpc("slash.exec", &other, &writer, 500, 2),
        Err(RpcAuthError::UnauthorizedSession { .. })
    ));
    for bad_val in [
        json!(null),
        json!(123),
        json!(""),
        json!("   "),
        json!("sess-1 "),
    ] {
        let mut m = Map::new();
        m.insert("session_id".into(), bad_val);
        assert!(matches!(
            authorize_rpc("slash.exec", &m, &writer, 500, 2),
            Err(RpcAuthError::InvalidSessionId { .. })
        ));
    }

    let approver = caller(&[RpcScope::ApprovalRespond], Some(&["sess-1"]));
    assert_eq!(
        authorize_rpc("approval.respond", &Map::new(), &approver, 500, 2),
        Err(RpcAuthError::UnknownMethod("approval.respond".into()))
    );

    for e in [
        RpcAuthError::UnknownMethod("x".into()),
        RpcAuthError::Expired,
        RpcAuthError::Revoked {
            caller_gen: 1,
            active_gen: 2,
        },
        RpcAuthError::MissingScope {
            method: "x".into(),
            required: RpcScope::HostExec,
        },
        RpcAuthError::MissingSessionId("x".into()),
        RpcAuthError::InvalidSessionId {
            method: "x".into(),
            reason: "bad".into(),
        },
        RpcAuthError::UnauthorizedSession {
            method: "x".into(),
            session_id: "s".into(),
        },
    ] {
        assert!(!e.to_string().is_empty());
    }
}

#[test]
fn execute_batch_authorized_interleaves_live_checks_with_execution() {
    let c = caller(&[RpcScope::DiagnosticsRead], None);
    let empty = Map::new();
    let reqs = [
        ("setup.status", &empty),
        ("wake.status", &empty),
        ("profiles.list", &empty),
    ];
    let live_gen = AtomicU64::new(2);
    let mut ran = Vec::new();
    let results = execute_batch_authorized(
        &reqs,
        &c,
        || (500, live_gen.load(Ordering::Acquire)),
        |method, _, _| {
            ran.push(method.to_owned());
            if method == "setup.status" {
                // Mid-batch revocation triggered by item 1 blocks items 2 and 3 before running.
                live_gen.store(3, Ordering::Release);
            }
            method.to_owned()
        },
    );
    assert_eq!(ran, vec!["setup.status"]);
    assert_eq!(results[0], Ok("setup.status".to_owned()));
    assert!(matches!(results[1], Err(RpcAuthError::Revoked { .. })));
    assert!(matches!(results[2], Err(RpcAuthError::Revoked { .. })));
}

#[test]
fn gateway_dispatch_blocks_denied_requests_notifications_batches_and_filters_session_list() {
    let home = tempfile::tempdir().unwrap();
    let store = hermes_agent::SessionPersistence::new(home.path());
    store
        .persist_session("allowed-sess", &[], None, Some("cli"), None, None)
        .unwrap();
    store
        .persist_session("secret-sess-1", &[], None, Some("cli"), None, None)
        .unwrap();
    store
        .persist_session("also-allowed", &[], None, Some("cli"), None, None)
        .unwrap();
    store
        .persist_session(
            "secret-sess-2",
            &[hermes_core::Message::user("private")],
            None,
            Some("cli"),
            None,
            None,
        )
        .unwrap();

    let config = hermes_config::load_config(home.path().to_str()).unwrap();
    let chat = Arc::new(Chat::new(config));
    let (outbox, _events) = tokio::sync::mpsc::unbounded_channel();
    let rev_gen = Arc::new(AtomicU64::new(2));
    let gate = RpcAuthGate::new(
        caller(
            &[RpcScope::SessionRead, RpcScope::DiagnosticsRead],
            Some(&["allowed-sess", "also-allowed"]),
        ),
        Arc::clone(&rev_gen),
        Arc::new(|| 500),
    );
    let conn = Conn::with_gate(1, outbox.clone(), false, gate);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async {
        let recent = chat
            .call(&conn, "session.most_recent", json!({}))
            .await
            .unwrap();
        assert_eq!(recent, json!({"session_id": null}));
        // Count only permitted rows, including the lookahead for the last page.
        let listed = chat
            .call(&conn, "session.list", json!({"limit": 1, "offset": 0}))
            .await
            .expect("session.list authorized");
        let sessions = listed["sessions"].as_array().expect("sessions array");
        assert_eq!(sessions.len(), 1);
        assert_eq!(listed["next_offset"], 1);
        let second = chat
            .call(&conn, "session.list", json!({"limit": 1, "offset": 1}))
            .await
            .unwrap();
        assert_eq!(second["sessions"].as_array().unwrap().len(), 1);
        let ids = BTreeSet::from([
            sessions[0]["id"].as_str().unwrap(),
            second["sessions"][0]["id"].as_str().unwrap(),
        ]);
        assert_eq!(ids, BTreeSet::from(["allowed-sess", "also-allowed"]));
        assert_eq!(second["next_offset"], Value::Null);
        let end = chat
            .call(&conn, "session.list", json!({"offset": 2}))
            .await
            .unwrap();
        assert_eq!(end, json!({"sessions": [], "next_offset": null}));

        // Host methods keep the existing opaque refusal even when the gate denies them.
        let denied = chat
            .call(&conn, "shell.exec", json!({"command": "echo hi"}))
            .await
            .expect_err("shell.exec must be denied");
        assert_eq!(denied, (4030, "not available to this client".into()));

        let denied_sess = chat
            .call(
                &conn,
                "session.status",
                json!({"session_id": "secret-sess-1"}),
            )
            .await
            .expect_err("unauthorized session must be denied");
        assert_eq!(denied_sess.0, -32003);

        // A private launch can attach an image but still cannot complete arbitrary host paths.
        let gate = RpcAuthGate::for_gateway_connection(false, chat.revocation_generation());
        let mut prod_conn = Conn::with_gate(2, outbox, false, gate);
        prod_conn.origin = crate::chat::Origin::Local;
        prod_conn.host_read = true;
        let prod_denied = chat
            .call(&prod_conn, "shell.exec", json!({"command": "echo hi"}))
            .await
            .expect_err("non-host_input connection must deny HostExec");
        assert_eq!(prod_denied, (4030, "not available to this client".into()));
        let completion = chat
            .call(&prod_conn, "complete.path", json!({}))
            .await
            .unwrap_err();
        assert_eq!(completion, prod_denied);
        let image = chat
            .call(&prod_conn, "image.attach", json!({}))
            .await
            .unwrap_err();
        assert_eq!(image.1, "session_id must be a string");

        // Creation changes live memory before it reaches SQLite. Observe dispatch directly
        // and give the identical authorised request an id to prove it creates a session.
        let calls = AtomicU64::new(0);
        let dispatch = |method: &str, params: Value| {
            calls.fetch_add(1, Ordering::Relaxed);
            chat.call(&prod_conn, method, params)
        };
        let mut create = json!({"jsonrpc": "2.0", "method": "session.create", "params": {}});
        assert_eq!(crate::reply_to(&create.to_string(), &dispatch).await, None);
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        let notification = create.clone();
        create["id"] = json!(7);
        let mixed = json!([notification, create]);
        let reply = crate::reply_to(&mixed.to_string(), &dispatch)
            .await
            .unwrap();
        assert_eq!(reply.as_array().unwrap().len(), 1);
        assert_eq!(reply[0]["id"], 7);
        assert!(reply[0]["result"]["session_id"].is_string(), "{reply}");
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        let refused = chat
            .call(&conn, "session.create", json!({}))
            .await
            .unwrap_err();
        assert_eq!(refused.0, -32003);
        assert!(chat
            .call(&prod_conn, "wake.status", json!({}))
            .await
            .is_ok());
        assert_eq!(chat.bump_revocation_generation(), 1);
        let revoked = chat
            .call(&prod_conn, "wake.status", json!({}))
            .await
            .expect_err("bumped revocation generation must deny existing connection");
        assert_eq!(revoked.0, -32003);
    });
}

#[tokio::test]
async fn batch_rechecks_expiry_and_revocation_after_awaiting_the_previous_item() {
    let home = tempfile::tempdir().unwrap();
    let chat = Arc::new(Chat::new(
        hermes_config::load_config(home.path().to_str()).unwrap(),
    ));
    let batch = json!([
        {"jsonrpc": "2.0", "id": 1, "method": "wake.status", "params": {}},
        {"jsonrpc": "2.0", "id": 2, "method": "wake.status", "params": {}}
    ]);
    for expire in [false, true] {
        let generation = Arc::new(AtomicU64::new(2));
        let now = Arc::new(AtomicU64::new(999));
        let clock = Arc::clone(&now);
        let (outbox, _events) = tokio::sync::mpsc::unbounded_channel();
        let gate = RpcAuthGate::new(
            caller(&[RpcScope::DiagnosticsRead], None),
            Arc::clone(&generation),
            Arc::new(move || clock.load(Ordering::Acquire)),
        );
        let conn = Conn::with_gate(1, outbox, false, gate);
        let dispatch = |method: &str, params: Value| -> crate::chat::Reply {
            let pending = chat.call(&conn, method, params);
            let changed = Arc::clone(if expire { &now } else { &generation });
            Box::pin(async move {
                let result = pending.await?;
                tokio::task::yield_now().await;
                changed.fetch_add(1, Ordering::AcqRel);
                Ok(result)
            })
        };
        let reply = crate::reply_to(&batch.to_string(), &dispatch)
            .await
            .unwrap();
        assert_eq!(reply.as_array().unwrap().len(), 2);
        assert!(reply[0].get("result").is_some(), "{reply}");
        assert_eq!(reply[1]["error"]["code"], -32003);
        let reason = if expire { "expired" } else { "generation" };
        assert!(reply[1]["error"]["message"]
            .as_str()
            .unwrap()
            .contains(reason));
    }
}

#[test]
fn profile_wide_caller_still_enforces_required_and_optional_session_id_canonicality() {
    let wide = caller(
        &[
            RpcScope::SessionRead,
            RpcScope::SessionWrite,
            RpcScope::ConfigManage,
        ],
        None,
    );
    assert_eq!(
        authorize_rpc("session.status", &Map::new(), &wide, 500, 2),
        Err(RpcAuthError::MissingSessionId("session.status".into()))
    );
    for bad in [
        json!(null),
        json!(42),
        json!(""),
        json!("   "),
        json!(" s1 "),
    ] {
        let mut m = Map::new();
        m.insert("session_id".into(), bad.clone());
        assert!(matches!(
            authorize_rpc("session.status", &m, &wide, 500, 2),
            Err(RpcAuthError::InvalidSessionId { .. })
        ));
        assert!(matches!(
            authorize_rpc("slash.exec", &m, &wide, 500, 2),
            Err(RpcAuthError::InvalidSessionId { .. })
        ));
    }
    let mut valid = Map::new();
    valid.insert("session_id".into(), json!("any-valid-session"));
    assert!(authorize_rpc("session.status", &valid, &wide, 500, 2).is_ok());
    assert!(authorize_rpc("slash.exec", &Map::new(), &wide, 500, 2).is_ok());
    assert!(authorize_rpc("slash.exec", &valid, &wide, 500, 2).is_ok());
}
