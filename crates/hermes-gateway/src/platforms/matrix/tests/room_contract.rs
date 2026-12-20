use super::*;
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use wiremock::matchers::{body_json, body_string, header, path_regex, query_param};

const ROOM: &str = "!room:fixture.invalid";
const TOKEN: &str = "fixture-matrix-room-key";
const MEMBERS: &str = "/_matrix/client/v3/rooms/!room:fixture.invalid/members";
const ROOM_NAME: &str = "/_matrix/client/v3/rooms/!room:fixture.invalid/state/m.room.name/";
const POWER_LEVELS: &str =
    "/_matrix/client/v3/rooms/!room:fixture.invalid/state/m.room.power_levels/";
const LEAVE: &str = "/_matrix/client/v3/rooms/!room:fixture.invalid/leave";
const UPLOAD: &str = "/_matrix/media/v3/upload";
const SEND: &str = r"^/_matrix/client/v3/rooms/!room:fixture\.invalid/send/m\.room\.message/[^/]+$";
const SYNC: &str = "/_matrix/client/v3/sync";
const DIRECT_ACCOUNT_DATA: &str =
    "/_matrix/client/v3/user/%40bot%3Afixture.invalid/account_data/m.direct";

fn room_adapter(server: &MockServer) -> MatrixAdapter {
    let mut adapter = MatrixAdapter::new(MatrixConfig {
        homeserver_url: server.uri(),
        user_id: "@bot:fixture.invalid".into(),
        access_token: TOKEN.into(),
        room_id: None,
        proxy: AdapterProxyConfig::default(),
    })
    .expect("loopback adapter");
    adapter.client = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .expect("loopback-only client");
    adapter
}

#[tokio::test]
async fn room_files_upload_original_bytes_and_send_the_matching_media_type() {
    let server = MockServer::start().await;
    let adapter = room_adapter(&server);
    let dir = tempfile::tempdir().unwrap();
    let authorization = format!("Bearer {TOKEN}");
    let cases = [
        (
            "a photo.png",
            "image/png",
            "m.image",
            Some("Fixture caption"),
        ),
        ("a clip.mp4", "video/mp4", "m.video", None),
        ("a note.ogg", "audio/ogg", "m.audio", None),
        ("a file.txt", "text/plain", "m.file", None),
    ];
    for (index, (name, mime, message_type, caption)) in cases.into_iter().enumerate() {
        let data = format!("fixture media bytes for {name}");
        let source = dir.path().join(name);
        std::fs::write(&source, &data).unwrap();
        let mxc = format!("mxc://fixture.invalid/file-{index}");
        Mock::given(method("POST"))
            .and(path(UPLOAD))
            .and(query_param("filename", name))
            .and(header("authorization", authorization.clone()))
            .and(header("content-type", mime))
            .and(body_string(&data))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"content_uri": mxc})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path_regex(SEND))
            .and(header("authorization", authorization.clone()))
            .and(body_json(json!({
                "msgtype": message_type, "body":caption.unwrap_or(name), "url":mxc,
                "info":{"mimetype":mime,"size":data.len()}
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"event_id": "$fixture"})))
            .expect(1)
            .mount(&server)
            .await;
        adapter
            .send_file(ROOM, source.to_str().unwrap(), caption)
            .await
            .unwrap();
    }
    assert_eq!(
        server.received_requests().await.unwrap().len(),
        cases.len() * 2
    );
}

#[tokio::test]
async fn rejected_uploads_and_bad_replies_never_send_a_room_event() {
    let server = MockServer::start().await;
    let adapter = room_adapter(&server);
    let dir = tempfile::tempdir().unwrap();
    for (name, status, body, expected) in [
        (
            "rejected.png",
            413,
            "fixture too large",
            "fixture too large",
        ),
        ("bad-json.png", 200, "{", "Matrix upload parse"),
        ("missing-uri.png", 200, "{}", "No content_uri"),
    ] {
        let source = dir.path().join(name);
        std::fs::write(&source, b"fixture").unwrap();
        Mock::given(method("POST"))
            .and(path(UPLOAD))
            .and(query_param("filename", name))
            .respond_with(ResponseTemplate::new(status).set_body_string(body))
            .expect(1)
            .mount(&server)
            .await;
        assert!(matches!(
            adapter.send_file(ROOM, source.to_str().unwrap(), None).await,
            Err(GatewayError::SendFailed(detail)) if detail.contains(expected)
        ));
    }
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests.iter().all(|request| request.url.path() == UPLOAD));
}

#[tokio::test]
async fn uploaded_files_report_rejected_sends_and_invalid_receipts() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("field-notes.txt");
    std::fs::write(&source, b"notes").unwrap();

    for (status, body, expected) in [
        (
            429,
            "fixture rate limit",
            "Matrix media send error: fixture rate limit",
        ),
        (200, "{", "Matrix media parse:"),
    ] {
        let server = MockServer::start().await;
        let adapter = room_adapter(&server);
        let authorization = format!("Bearer {TOKEN}");
        let uri = "mxc://fixture.invalid/notes";
        Mock::given(method("POST"))
            .and(path(UPLOAD))
            .and(header("authorization", authorization.clone()))
            .and(query_param("filename", "field-notes.txt"))
            .and(body_string("notes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"content_uri": uri})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path_regex(SEND))
            .and(header("authorization", authorization))
            .and(body_json(json!({
                "msgtype": "m.file",
                "body": "field-notes.txt",
                "url": uri,
                "info": {"mimetype": "text/plain", "size": 5}
            })))
            .respond_with(ResponseTemplate::new(status).set_body_string(body))
            .expect(1)
            .mount(&server)
            .await;

        assert!(
            matches!(
                adapter.send_file(ROOM, source.to_str().unwrap(), None).await,
                Err(GatewayError::SendFailed(detail)) if detail.contains(expected)
            ),
            "response {status} should produce {expected}"
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }
}
#[tokio::test]
async fn rejected_image_downloads_send_plain_text_with_optional_captions() {
    let server = MockServer::start().await;
    let adapter = room_adapter(&server);
    let cases = [
        (
            Some("  **Fixture caption**  "),
            "**Fixture caption**\nrelative-image",
        ),
        (Some(" \t "), "relative-image"),
    ];

    for (caption, body) in cases {
        Mock::given(method("PUT"))
            .and(path_regex(SEND))
            .and(body_json(json!({"msgtype": "m.text", "body": body})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"event_id": "$fixture"})))
            .expect(1)
            .mount(&server)
            .await;
        adapter
            .send_image_url(ROOM, "relative-image", caption)
            .await
            .unwrap();
    }
    assert_eq!(server.received_requests().await.unwrap().len(), cases.len());
}

#[tokio::test]
async fn sync_retries_a_transient_failure_then_stops_when_the_continuation_is_rejected() {
    let server = MockServer::start().await;
    let mut adapter = room_adapter(&server);
    adapter.native_decrypt = None;
    adapter.decrypt_ffi = None;
    let authorization = format!("Bearer {TOKEN}");
    Mock::given(method("GET"))
        .and(path(SYNC))
        .and(header("authorization", authorization.clone()))
        .and(query_param("since", "fixture-malformed"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{"))
        .expect(1)
        .mount(&server)
        .await;
    assert!(matches!(
        adapter.sync_once(Some("fixture-malformed")).await,
        Err(GatewayError::ConnectionFailed(detail)) if detail.starts_with("Matrix sync parse failed:")
    ));

    Mock::given(method("GET"))
        .and(path(SYNC))
        .and(header("authorization", authorization.clone()))
        .and(query_param("since", "fixture-next"))
        .respond_with(ResponseTemplate::new(403).set_body_string("fixture sync access denied"))
        .expect(1)
        .mount(&server)
        .await;
    let attempts = AtomicUsize::new(0);
    let success = ResponseTemplate::new(200).set_body_json(json!({
        "next_batch":"fixture-next",
        "rooms":{"join":{(ROOM):{"timeline":{"events":[
            {"type":"m.room.message","event_id":"$sync-fixture","sender":"@alice:fixture.invalid",
             "content":{"msgtype":"m.text","body":"fixture message"}}
        ]}}}}
    }));
    Mock::given(method("GET"))
        .and(path(SYNC))
        .and(header("authorization", authorization))
        .and(|request: &wiremock::Request| {
            !request.url.query_pairs().any(|(key, _)| key == "since")
        })
        .respond_with(move |_: &wiremock::Request| {
            if attempts.fetch_add(1, Ordering::Relaxed) == 0 {
                ResponseTemplate::new(503).set_body_string("fixture temporarily unavailable")
            } else {
                success.clone()
            }
        })
        .expect(2)
        .mount(&server)
        .await;
    adapter.start().await.unwrap();
    let mut messages = Vec::new();
    let stopped = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        adapter.sync_loop(|batch| messages.extend(batch)),
    )
    .await
    .expect("Matrix sync fixture timed out");
    assert!(
        matches!(stopped, Err(GatewayError::Auth(detail)) if detail.contains("fixture sync access denied"))
    );
    assert!(!adapter.is_running());
    assert!(!adapter.is_sync_running());
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].body, "fixture message");
    assert_eq!(messages[0].event_id, "$sync-fixture");
    assert_eq!(server.received_requests().await.unwrap().len(), 4);
}

#[tokio::test]
async fn room_key_claims_stop_at_the_failed_homeserver_step() {
    let peer = "@alice:fixture.invalid";
    let stages = [
        (
            "GET",
            MEMBERS,
            None,
            json!({"chunk": [{"state_key": peer, "content": {"membership": "join"}}]}),
            "Matrix room members",
        ),
        (
            "POST",
            "/_matrix/client/v3/keys/query",
            Some(json!({"device_keys": {(peer): []}})),
            json!({"device_keys": {(peer): {"PEER": {}}}}),
            "Matrix keys/query",
        ),
        (
            "POST",
            "/_matrix/client/v3/keys/claim",
            Some(json!({
                "timeout": 10_000,
                "one_time_keys": {(peer): {"PEER": "signed_curve25519"}}
            })),
            json!({}),
            "Matrix keys/claim",
        ),
    ];
    for (failed, (_, _, _, _, prefix)) in stages.iter().enumerate() {
        for (status, body, failure) in [
            (503, "fixture homeserver unavailable", "error"),
            (200, "{", "parse"),
        ] {
            let server = MockServer::start().await;
            let adapter = room_adapter(&server);
            let e2ee = MatrixE2ee::new(
                adapter.client.clone(),
                server.uri(),
                TOKEN.into(),
                adapter.config.user_id.clone(),
            );
            for (step, (verb, route, payload, reply, _)) in
                stages.iter().enumerate().take(failed + 1)
            {
                let mut mock = Mock::given(method(*verb))
                    .and(path(*route))
                    .and(header("authorization", format!("Bearer {TOKEN}")));
                if let Some(payload) = payload {
                    mock = mock.and(body_json(payload.clone()));
                }
                let response = if step == failed {
                    ResponseTemplate::new(status).set_body_string(body)
                } else {
                    ResponseTemplate::new(200).set_body_json(reply)
                };
                mock.respond_with(response).expect(1).mount(&server).await;
            }

            let result = e2ee.share_room_keys(ROOM).await;
            let Err(GatewayError::ConnectionFailed(detail)) = result else {
                panic!("{prefix} should report {failure}: {result:?}");
            };
            assert!(
                detail.starts_with(&format!("{prefix} {failure}")),
                "{detail}"
            );
            if status == 503 {
                assert!(detail.contains(body), "{detail}");
            }
            assert!(!e2ee.is_room_marked_encrypted(ROOM));
            assert_eq!(server.received_requests().await.unwrap().len(), failed + 1);
        }
    }
}

#[tokio::test]
async fn sync_delivers_plain_messages_when_the_crypto_requests_fail() {
    let server = MockServer::start().await;
    let mut adapter = room_adapter(&server);
    adapter.native_decrypt = Some(MatrixNativeDecryptConfig {
        device_id_override: Some("FIXTUREDEVICE".into()),
    });
    adapter.decrypt_ffi = None;
    let authorization = format!("Bearer {TOKEN}");
    Mock::given(method("POST"))
        .and(path("/_matrix/client/v3/keys/upload"))
        .and(header("authorization", authorization.clone()))
        .respond_with(ResponseTemplate::new(503).set_body_string("fixture key upload unavailable"))
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(SYNC))
        .and(header("authorization", authorization))
        .and(query_param("since", "fixture-cursor"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "next_batch": "fixture-next",
            "device_one_time_keys_count": {"signed_curve25519": "invalid count"},
            "rooms": {"join": {(ROOM): {"timeline": {"events": [{
                "type": "m.room.message",
                "event_id": "$fixture-plain",
                "sender": "@alice:fixture.invalid",
                "content": {"msgtype": "m.text", "body": "The meeting moved."}
            }]}}}}
        })))
        .expect(1)
        .mount(&server)
        .await;

    let (messages, cursor) = adapter.sync_once(Some("fixture-cursor")).await.unwrap();
    assert_eq!(cursor.as_deref(), Some("fixture-next"));
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].body, "The meeting moved.");
    assert_eq!(messages[0].event_id, "$fixture-plain");
    assert_eq!(server.received_requests().await.unwrap().len(), 3);
    server.verify().await;
}

#[cfg(unix)]
#[tokio::test]
async fn decrypt_bridge_reports_process_output_and_timeout_errors() {
    let server = MockServer::start().await;
    let adapter = room_adapter(&server);
    let fixture = tempfile::tempdir().unwrap();
    let pid_file = fixture.path().join("bridge.pid");
    for (script, expected) in [
        (
            "printf '%s' 'fixture decoder error' >&2; exit 7",
            "fixture decoder error",
        ),
        ("exit 8", "process exited with"),
        (r"printf '\377'", "stdout is not valid UTF-8"),
        (
            r#"printf '%s' "$$" > "$1"; exec sleep 5"#,
            "process timed out",
        ),
    ] {
        let config = MatrixDecryptFfiConfig {
            command: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                format!("cat >/dev/null; {script}"),
                "matrix-bridge".into(),
                pid_file.to_str().unwrap().into(),
            ],
            timeout: std::time::Duration::from_secs(2),
        };
        let result = adapter.run_decrypt_ffi(
            ROOM,
            "$fixture-encrypted",
            "@alice:fixture.invalid",
            &json!({"type": "m.room.encrypted"}),
            &config,
        );
        let detail = result.expect_err(script);
        assert!(detail.contains(expected), "{script}: {detail}");
    }
    let pid: u32 = std::fs::read_to_string(pid_file).unwrap().parse().unwrap();
    assert!(pid > 1);
    let still_present = tokio::process::Command::new("/bin/sh")
        .args(["-c", "kill -0 \"$1\"", "matrix-bridge", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .await
        .unwrap()
        .success();
    assert!(
        !still_present,
        "timed-out bridge process {pid} still exists"
    );
}

#[test]
fn decrypt_bridge_pipe_helpers_propagate_io_errors_and_timeouts() {
    struct ScriptedReader(std::collections::VecDeque<std::io::Result<Vec<u8>>>);
    impl std::io::Read for ScriptedReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            match self.0.pop_front() {
                Some(Ok(bytes)) => {
                    let n = bytes.len().min(buf.len());
                    buf[..n].copy_from_slice(&bytes[..n]);
                    Ok(n)
                }
                Some(Err(err)) => Err(err),
                None => Ok(0),
            }
        }
    }

    struct ScriptedWriter {
        written: Arc<Mutex<Vec<u8>>>,
        fail_write: bool,
        fail_flush: bool,
    }
    impl std::io::Write for ScriptedWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.fail_write {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "write boom",
                ));
            }
            self.written.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            if self.fail_flush {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "flush boom",
                ));
            }
            Ok(())
        }
    }

    let timeout = Duration::from_secs(1);

    let (buf, done, handle) =
        MatrixAdapter::spawn_pipe_reader(ScriptedReader(std::collections::VecDeque::from([
            Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "retry",
            )),
            Ok(b"hello ".to_vec()),
            Ok(b"world".to_vec()),
        ])));
    MatrixAdapter::recv_io_result(&done, "read stdout", timeout).unwrap();
    handle.join().unwrap();
    assert_eq!(*buf.lock().unwrap(), b"hello world");

    let (_, err_done, err_handle) = MatrixAdapter::spawn_pipe_reader(ScriptedReader(
        std::collections::VecDeque::from([Err(std::io::Error::other("pipe broken"))]),
    ));
    let read_err = MatrixAdapter::recv_io_result(&err_done, "read stderr", timeout).unwrap_err();
    err_handle.join().unwrap();
    assert!(read_err.contains("read stderr: pipe broken"), "{read_err}");

    let written = Arc::new(Mutex::new(Vec::new()));
    let (ok_stdin, ok_handle) = MatrixAdapter::spawn_stdin_writer(
        ScriptedWriter {
            written: Arc::clone(&written),
            fail_write: false,
            fail_flush: false,
        },
        b"payload".to_vec(),
    );
    MatrixAdapter::recv_io_result(&ok_stdin, "stdin", timeout).unwrap();
    ok_handle.join().unwrap();
    assert_eq!(*written.lock().unwrap(), b"payload");

    let (write_err_rx, write_err_handle) = MatrixAdapter::spawn_stdin_writer(
        ScriptedWriter {
            written: Arc::new(Mutex::new(Vec::new())),
            fail_write: true,
            fail_flush: false,
        },
        b"payload".to_vec(),
    );
    let write_err = MatrixAdapter::recv_io_result(&write_err_rx, "stdin", timeout).unwrap_err();
    write_err_handle.join().unwrap();
    assert!(
        write_err.contains("write stdin failed: write boom"),
        "{write_err}"
    );

    let (flush_err_rx, flush_err_handle) = MatrixAdapter::spawn_stdin_writer(
        ScriptedWriter {
            written: Arc::new(Mutex::new(Vec::new())),
            fail_write: false,
            fail_flush: true,
        },
        b"payload".to_vec(),
    );
    let flush_err = MatrixAdapter::recv_io_result(&flush_err_rx, "stdin", timeout).unwrap_err();
    flush_err_handle.join().unwrap();
    assert!(
        flush_err.contains("flush stdin failed: flush boom"),
        "{flush_err}"
    );

    let (_tx, rx) = std::sync::mpsc::channel::<Result<(), String>>();
    let timeout_err =
        MatrixAdapter::recv_io_result(&rx, "stdin", Duration::from_millis(1)).unwrap_err();
    assert!(
        timeout_err.contains("stdin did not finish:"),
        "{timeout_err}"
    );
}

#[tokio::test]
async fn room_management_preserves_membership_and_names_across_loopback_requests() {
    let server = MockServer::start().await;
    let adapter = room_adapter(&server);
    let authorization = format!("Bearer {TOKEN}");
    let requested = "!requested:fixture.invalid";
    for (endpoint, body) in [
        (
            "/_matrix/client/v3/join/!requested:fixture.invalid",
            json!({"room_id": ROOM}),
        ),
        ("/_matrix/client/v3/join/!room:fixture.invalid", json!({})),
        (LEAVE, json!({})),
    ] {
        Mock::given(method("POST"))
            .and(path(endpoint))
            .and(header("authorization", authorization.clone()))
            .and(body_json(json!({})))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .mount(&server)
            .await;
    }
    let powers = json!({"users": {"@alice:fixture.invalid": 100}, "users_default": 0});
    for (endpoint, body, calls) in [
        (ROOM_NAME, json!({"name": " Fixture room "}), 1),
        (POWER_LEVELS, powers.clone(), 1),
        (
            MEMBERS,
            json!({"chunk": [
                {"state_key": "@alice:fixture.invalid", "content": {"membership": "join", "displayname": "Alice"}},
                {"state_key": "@bob:fixture.invalid", "content": {"membership": "join"}},
                {"state_key": "@bot:fixture.invalid", "content": {"membership": "join"}},
                {"state_key": "@left:fixture.invalid", "content": {}}
            ]}),
            2,
        ),
    ] {
        Mock::given(method("GET"))
            .and(path(endpoint))
            .and(header("authorization", authorization.clone()))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(calls)
            .mount(&server)
            .await;
    }
    assert_eq!(adapter.join_room(requested).await.unwrap(), ROOM);
    assert_eq!(adapter.join_room(ROOM).await.unwrap(), ROOM);
    let members = adapter.get_room_members(ROOM).await.unwrap();
    let members: Vec<_> = members
        .iter()
        .map(|member| {
            (
                member.user_id.as_str(),
                member.membership.as_str(),
                member.display_name.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        members,
        [
            ("@alice:fixture.invalid", "join", Some("Alice")),
            ("@bob:fixture.invalid", "join", None),
            ("@bot:fixture.invalid", "join", None),
            ("@left:fixture.invalid", "leave", None),
        ]
    );
    let identity = adapter.resolve_room_identity(ROOM, true).await;
    assert_eq!(identity.room_id, ROOM);
    assert_eq!(identity.room_name.as_deref(), Some(" Fixture room "));
    assert_eq!(identity.display_name, "Fixture room");
    assert_eq!(identity.server_name.as_deref(), Some("fixture.invalid"));
    assert_eq!(identity.joined_member_count, Some(3));
    assert_eq!(identity.chat_type, "room");
    assert!(identity.is_direct_account_data && identity.direct_conflict);
    assert_eq!(adapter.get_room_power_levels(ROOM).await.unwrap(), powers);
    adapter.leave_room(ROOM).await.unwrap();
}

#[tokio::test]
async fn room_management_reports_failed_requests_and_uses_available_metadata() {
    let server = MockServer::start().await;
    let adapter = room_adapter(&server);
    for (verb, endpoint, status, body, calls) in [
        (
            "POST",
            "/_matrix/client/v3/join/!room:fixture.invalid",
            403,
            "fixture join denied",
            1,
        ),
        ("POST", LEAVE, 503, "fixture leave unavailable", 1),
        ("GET", ROOM_NAME, 503, "fixture name unavailable", 2),
        ("GET", MEMBERS, 200, "invalid fixture members", 1),
        ("GET", POWER_LEVELS, 200, "invalid fixture power levels", 1),
        (
            "GET",
            "/_matrix/client/v3/rooms/!nameless:fixture.invalid/state/m.room.name/",
            404,
            "",
            1,
        ),
        (
            "GET",
            "/_matrix/client/v3/rooms/!partial:fixture.invalid/state/m.room.name/",
            200,
            r#"{"name":"Known room"}"#,
            1,
        ),
        (
            "GET",
            "/_matrix/client/v3/rooms/!partial:fixture.invalid/members",
            503,
            "fixture members unavailable",
            1,
        ),
        (
            "GET",
            "/_matrix/client/v3/rooms/!partial:fixture.invalid/state/m.room.power_levels/",
            503,
            "fixture power levels unavailable",
            1,
        ),
    ] {
        Mock::given(method(verb))
            .and(path(endpoint))
            .and(header("authorization", format!("Bearer {TOKEN}")))
            .respond_with(ResponseTemplate::new(status).set_body_string(body))
            .expect(calls)
            .mount(&server)
            .await;
    }
    let join = adapter.join_room(ROOM).await.unwrap_err().to_string();
    assert!(
        join.contains("Matrix join room error: fixture join denied"),
        "{join}"
    );
    let leave = adapter.leave_room(ROOM).await.unwrap_err().to_string();
    assert!(
        leave.contains("Matrix leave room error: fixture leave unavailable"),
        "{leave}"
    );
    let name = adapter.get_room_name(ROOM).await.unwrap_err().to_string();
    assert!(
        name.contains("Matrix room name error: fixture name unavailable"),
        "{name}"
    );
    let identity = adapter.resolve_room_identity(ROOM, true).await;
    assert_eq!(identity.display_name, ROOM);
    assert_eq!(identity.room_name, None);
    assert_eq!(identity.joined_member_count, None);
    assert_eq!(identity.chat_type, "dm");
    assert!(!identity.direct_conflict);

    let partial = adapter
        .resolve_room_identity("!partial:fixture.invalid", true)
        .await;
    assert_eq!(partial.room_name.as_deref(), Some("Known room"));
    assert_eq!(partial.display_name, "Known room");
    assert_eq!(partial.joined_member_count, None);
    assert_eq!(partial.chat_type, "room");
    assert!(partial.direct_conflict);

    let power = adapter
        .get_room_power_levels(ROOM)
        .await
        .unwrap_err()
        .to_string();
    assert!(power.contains("Matrix power levels parse"), "{power}");
    let unavailable_power = adapter
        .get_room_power_levels("!partial:fixture.invalid")
        .await
        .unwrap_err();
    assert!(matches!(
        unavailable_power,
        GatewayError::ConnectionFailed(reason)
            if reason == "Matrix power levels error: fixture power levels unavailable"
    ));
    assert_eq!(
        adapter
            .get_room_name("!nameless:fixture.invalid")
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn direct_room_recording_preserves_other_rooms_and_avoids_duplicates() {
    let inviter = "@alice:fixture.invalid";
    let other_user = "@bob:fixture.invalid";
    let other_room = "!other:fixture.invalid";
    for (read, expected) in [
        (ResponseTemplate::new(404), json!({inviter: [ROOM]})),
        (
            ResponseTemplate::new(200)
                .set_body_json(json!({inviter: "invalid room list", other_user: [other_room]})),
            json!({inviter: [ROOM], other_user: [other_room]}),
        ),
        (
            ResponseTemplate::new(200)
                .set_body_json(json!({inviter: [other_room], other_user: [other_room]})),
            json!({inviter: [other_room, ROOM], other_user: [other_room]}),
        ),
        (
            ResponseTemplate::new(200)
                .set_body_json(json!({inviter: [other_room, ROOM], other_user: [other_room]})),
            json!({inviter: [other_room, ROOM], other_user: [other_room]}),
        ),
    ] {
        let server = MockServer::start().await;
        let adapter = room_adapter(&server);
        Mock::given(method("GET"))
            .and(path(DIRECT_ACCOUNT_DATA))
            .and(header("authorization", format!("Bearer {TOKEN}")))
            .respond_with(read)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path(DIRECT_ACCOUNT_DATA))
            .and(header("authorization", format!("Bearer {TOKEN}")))
            .and(body_json(expected))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;

        MatrixAdapter::record_dm_room_with_client(&adapter.client, &adapter.config, ROOM, inviter)
            .await
            .expect("record direct room");
    }
}

#[tokio::test]
async fn direct_room_recording_reports_http_failures_and_stops_after_a_failed_read() {
    let unavailable =
        ResponseTemplate::new(503).set_body_string("fixture account data unavailable");
    for (read, operation, writes) in [
        (unavailable.clone(), "read", 0),
        (
            ResponseTemplate::new(200).set_body_json(json!({})),
            "write",
            1,
        ),
    ] {
        let server = MockServer::start().await;
        let adapter = room_adapter(&server);
        Mock::given(method("GET"))
            .and(path(DIRECT_ACCOUNT_DATA))
            .and(header("authorization", format!("Bearer {TOKEN}")))
            .respond_with(read)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path(DIRECT_ACCOUNT_DATA))
            .and(header("authorization", format!("Bearer {TOKEN}")))
            .respond_with(unavailable.clone())
            .expect(writes as u64)
            .mount(&server)
            .await;

        let error = MatrixAdapter::record_dm_room_with_client(
            &adapter.client,
            &adapter.config,
            ROOM,
            "@alice:fixture.invalid",
        )
        .await
        .unwrap_err();
        let GatewayError::ConnectionFailed(reason) = error else {
            panic!("unexpected account data error: {error}");
        };
        assert_eq!(
            reason,
            format!("Matrix m.direct {operation} error (503 Service Unavailable): fixture account data unavailable")
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 1 + writes);
    }
}
