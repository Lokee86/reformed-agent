include!("adapter_impl/core_native.rs");
include!("adapter_impl/messaging.rs");
include!("adapter_impl/rooms.rs");
include!("adapter_impl/media_sync.rs");
include!("adapter_impl/sync_parsing.rs");
include!("adapter_impl/event_parsing.rs");

// ---------------------------------------------------------------------------
// PlatformAdapter trait implementation
// ---------------------------------------------------------------------------

#[async_trait]
impl PlatformAdapter for MatrixAdapter {
    async fn start(&self) -> Result<(), GatewayError> {
        info!("Matrix adapter starting (user: {})", self.config.user_id);
        self.base.mark_running();
        Ok(())
    }

    async fn stop(&self) -> Result<(), GatewayError> {
        info!("Matrix adapter stopping");
        self.base.mark_stopped();
        self.stop_signal.notify_one();
        Ok(())
    }

    async fn send_message(
        &self,
        chat_id: &str,
        text: &str,
        parse_mode: Option<ParseMode>,
    ) -> Result<(), GatewayError> {
        self.send_text(chat_id, text, parse_mode).await?;
        Ok(())
    }

    async fn edit_message(
        &self,
        chat_id: &str,
        message_id: &str,
        text: &str,
    ) -> Result<(), GatewayError> {
        self.edit_text(chat_id, message_id, text).await
    }

    async fn send_file(
        &self,
        chat_id: &str,
        file_path: &str,
        caption: Option<&str>,
    ) -> Result<(), GatewayError> {
        let path = std::path::Path::new(file_path);
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        let mime = mime_from_extension(ext);
        let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
        let file_bytes = tokio::fs::read(file_path)
            .await
            .map_err(|e| GatewayError::SendFailed(format!("Failed to read file: {e}")))?;

        let size = file_bytes.len();
        let mxc_uri = self.upload_media(file_bytes, file_name, mime).await?;
        self.send_media_message(chat_id, &mxc_uri, file_name, mime, size, caption)
            .await?;
        Ok(())
    }

    async fn send_image_url(
        &self,
        chat_id: &str,
        image_url: &str,
        caption: Option<&str>,
    ) -> Result<(), GatewayError> {
        let downloaded = download_media_url(&self.base, image_url).await;

        let (file_bytes, content_type) = match downloaded {
            Ok(result) => result,
            Err(err) => {
                warn!(
                    image_url = %image_url,
                    error = %err,
                    "Matrix image-url download failed; falling back to text"
                );
                let fallback = image_fallback_text(image_url, caption);
                return self
                    .send_message(chat_id, &fallback, Some(ParseMode::Plain))
                    .await;
            }
        };

        let file_name = remote_image_file_name(image_url, content_type.as_deref());
        let ext = std::path::Path::new(&file_name)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("png");
        let mime = normalized_image_content_type(content_type.as_deref())
            .unwrap_or_else(|| mime_from_extension(ext).to_string());
        let size = file_bytes.len();
        let mxc_uri = self.upload_media(file_bytes, &file_name, &mime).await?;
        self.send_media_message(chat_id, &mxc_uri, &file_name, &mime, size, caption)
            .await?;
        Ok(())
    }

    fn is_running(&self) -> bool {
        self.base.is_running()
    }

    fn platform_name(&self) -> &str {
        "matrix"
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod matrix_plat_b_tests {
    use super::*;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::time::timeout;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const IO_TIMEOUT: Duration = Duration::from_secs(5);

    fn test_config(homeserver_url: String) -> MatrixConfig {
        MatrixConfig {
            homeserver_url,
            user_id: "@bot:example.org".into(),
            access_token: "matrix-tok".into(),
            room_id: None,
            proxy: AdapterProxyConfig::default(),
        }
    }

    fn http_json_response(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    struct AbortOnDrop(tokio::task::JoinHandle<()>);
    impl AbortOnDrop {
        async fn finish(mut self) {
            timeout(IO_TIMEOUT, &mut self.0)
                .await
                .expect("server timeout")
                .expect("mock server task panicked");
        }
    }
    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }

    async fn mount_all(server: &MockServer, routes: &[(&str, &str, u16, &str)]) {
        for &(m, p, status, body) in routes {
            Mock::given(method(m))
                .and(path(p))
                .respond_with(ResponseTemplate::new(status).set_body_raw(body, "application/json"))
                .mount(server)
                .await;
        }
    }

    async fn serve_raw_sequence(responses: Vec<Option<String>>) -> (String, AbortOnDrop) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = AbortOnDrop(tokio::spawn(async move {
            for response in responses {
                let (mut sock, _) = timeout(IO_TIMEOUT, listener.accept())
                    .await
                    .expect("accept timeout")
                    .unwrap();
                let mut buf = [0u8; 2048];
                let _ = timeout(IO_TIMEOUT, sock.read(&mut buf)).await;
                if let Some(raw) = response {
                    let _ = sock.write_all(raw.as_bytes()).await;
                    let _ = sock.shutdown().await;
                }
            }
        }));
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn matrix_config_env_and_event_parsing_edge_cases() {
        assert_eq!(
            MatrixDecryptFfiConfig::parse_args("[not-json"),
            vec!["[not-json"]
        );
        assert!(MatrixNativeDecryptConfig::from_lookup(|_| None).is_none());
        let cfg = MatrixNativeDecryptConfig::from_lookup(|k| {
            [
                (NATIVE_DECRYPT_ENABLED_ENV, "true"),
                (NATIVE_DEVICE_ID_ENV, " DEV1 "),
            ]
            .into_iter()
            .find_map(|(key, val)| (key == k).then(|| val.into()))
        })
        .unwrap();
        assert_eq!(cfg.device_id_override.as_deref(), Some("DEV1"));

        let adapter = MatrixAdapter::new_with_decrypt(
            test_config("https://matrix.test".into()),
            Some(MatrixDecryptFfiConfig {
                command: "echo".into(),
                args: vec!["hi".into()],
                timeout: Duration::from_millis(50),
            }),
            Some(cfg),
        )
        .unwrap();
        assert_eq!(adapter.platform_name(), "matrix");
        assert!(MatrixAdapter::native_err("ctx", "boom")
            .to_string()
            .contains("ctx"));

        assert_eq!(
            MatrixAdapter::render_encrypted_event_body(&json!({"content": {"body": "plain"}})),
            "plain"
        );
        assert_eq!(
            MatrixAdapter::render_encrypted_event_body(&json!({"content": {}})),
            "[encrypted event]"
        );

        let fallback_invite = json!({
            "invite_state": {
                "events": [
                    {"type": "m.room.name", "sender": "@alice:example.org"},
                    {"type": "m.room.member", "state_key": "@other:example.org", "content": {"membership": "join"}}
                ]
            }
        });
        assert_eq!(
            adapter.invite_sender(&fallback_invite),
            Some("@alice:example.org")
        );
        assert_eq!(
            parse_matrix_invite_allowed_users(" @a:ex , , @b:ex "),
            vec!["@a:ex", "@b:ex"]
        );
        assert!(parse_matrix_invite_allow_all("yes"));
        assert!(!parse_matrix_invite_allow_all("no"));
        assert!(matrix_invite_sender_allowed(
            Some("@bob:ex"),
            &["*".into()],
            false
        ));
    }

    #[tokio::test]
    async fn matrix_e2ee_and_rooms_network_error_paths() {
        // Only send_file fails locally. Drop each of the 8 HTTP requests without a response.
        let (url, errors) = serve_raw_sequence(vec![None; 8]).await;
        let closed = MatrixAdapter::new(test_config(url)).unwrap();
        closed.stop().await.unwrap();
        assert!(closed.edit_message("!r:ex", "$e1", "hi").await.is_err());
        assert!(closed
            .send_file("!r:ex", "/nonexistent/m.txt", None)
            .await
            .is_err());
        assert!(closed.e2ee.is_encrypted_room("!r:ex").await.is_err());
        assert!(closed.e2ee.verify_device_keys("@u:ex").await.is_err());
        assert!(closed.e2ee.share_room_keys("!r:ex").await.is_err());
        assert!(closed.leave_room("!r:ex").await.is_err());
        assert!(closed.get_room_members("!r:ex").await.is_err());
        assert!(closed.get_room_power_levels("!r:ex").await.is_err());
        assert!(MatrixAdapter::record_dm_room_with_client(
            &closed.client,
            &closed.config,
            "!r:ex",
            "@a:ex"
        )
        .await
        .is_err());
        errors.finish().await;

        // share_room_keys: /members ok, /keys/query drops connection.
        let members_ok = http_json_response(
            r#"{"chunk":[{"state_key":"@bob:ex","content":{"membership":"join"}}]}"#,
        );
        let (url1, h1) = serve_raw_sequence(vec![Some(members_ok.clone()), None]).await;
        let a1 = MatrixAdapter::new(test_config(url1)).unwrap();
        assert!(a1.e2ee.share_room_keys("!r:ex").await.is_err());
        h1.finish().await;

        // share_room_keys: /members ok, /keys/query ok, /keys/claim drops connection.
        let keys_ok = http_json_response(r#"{"device_keys":{"@bob:ex":{"DEV1":{}}}}"#);
        let (url2, h2) = serve_raw_sequence(vec![Some(members_ok), Some(keys_ok), None]).await;
        let a2 = MatrixAdapter::new(test_config(url2)).unwrap();
        assert!(a2.e2ee.share_room_keys("!r:ex").await.is_err());
        h2.finish().await;

        // record_dm_room_with_client: GET 404, PUT drops connection.
        let not_found =
            "HTTP/1.1 404 Not Found\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
        let (url3, h3) = serve_raw_sequence(vec![Some(not_found.into()), None]).await;
        let a3 = MatrixAdapter::new(test_config(url3)).unwrap();
        assert!(MatrixAdapter::record_dm_room_with_client(
            &a3.client, &a3.config, "!r:ex", "@a:ex"
        )
        .await
        .is_err());
        h3.finish().await;

        // Mock server: verify_device_keys 500, share_room_keys empty device_keys, join_room bad json, get_room_members {}.
        let server = MockServer::start().await;
        mount_all(
            &server,
            &[
                ("POST", "/_matrix/client/v3/keys/query", 500, "err"),
                ("POST", "/_matrix/client/v3/join/!bad:ex", 200, "not-json"),
                (
                    "GET",
                    "/_matrix/client/v3/rooms/!empty:ex/members",
                    200,
                    "{}",
                ),
            ],
        )
        .await;
        let m = MatrixAdapter::new(test_config(server.uri())).unwrap();
        assert!(m.e2ee.verify_device_keys("@bob:ex").await.is_err());
        assert!(m.join_room("!bad:ex").await.is_err());
        assert!(m.get_room_members("!empty:ex").await.unwrap().is_empty());

        let server2 = MockServer::start().await;
        let joined = r#"{"chunk":[{"state_key":"@bob:ex","content":{"membership":"join"}}]}"#;
        mount_all(
            &server2,
            &[
                ("GET", "/_matrix/client/v3/rooms/!r:ex/members", 200, joined),
                ("POST", "/_matrix/client/v3/keys/query", 200, "{}"),
            ],
        )
        .await;
        let m2 = MatrixAdapter::new(test_config(server2.uri())).unwrap();
        assert_eq!(m2.e2ee.share_room_keys("!r:ex").await.unwrap(), 0);
    }

    #[tokio::test]
    async fn matrix_send_image_url_fallback_mime_and_invite_join_paths() {
        // send_image_url with non-image content-type hits mime_from_extension fallback (lines 93, 96).
        let (proxy_url, proxy_task) = serve_raw_sequence(vec![Some(
            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 4\r\nConnection: close\r\n\r\nPNG!".into(),
        )])
        .await;
        let (upload_url, upload_task) = serve_raw_sequence(vec![None]).await;
        let mut cfg = test_config(upload_url);
        cfg.proxy = AdapterProxyConfig {
            http_proxy: Some(proxy_url),
            socks_proxy: None,
        };
        let mut adapter = MatrixAdapter::new(cfg).unwrap();
        adapter.client = Client::builder().no_proxy().build().unwrap();
        let err = adapter
            .send_image_url("!r:ex", "http://93.184.216.34/pic.png", None)
            .await
            .unwrap_err();
        assert!(
            matches!(err, GatewayError::SendFailed(ref msg) if msg.contains("Matrix upload failed")),
            "expected Matrix upload failure after mime fallback, got: {err:?}"
        );
        proxy_task.finish().await;
        upload_task.finish().await;

        // schedule_invite_join: empty room_id, direct invite m.direct error, join error, and timeout.
        let server = MockServer::start().await;
        let dm_path = "/_matrix/client/v3/user/%40bot%3Aexample.org/account_data/m.direct";
        mount_all(
            &server,
            &[
                (
                    "POST",
                    "/_matrix/client/v3/join/!dm:ex",
                    200,
                    r#"{"room_id":"!dm:ex"}"#,
                ),
                ("GET", dm_path, 500, "fail"),
                ("POST", "/_matrix/client/v3/join/!err:ex", 500, "denied"),
            ],
        )
        .await;

        let inv_adapter = MatrixAdapter::new(test_config(server.uri())).unwrap();
        for (room_id, is_direct, inviter) in [
            ("   ", false, None),
            ("!dm:ex", true, Some("@alice:ex")),
            ("!err:ex", false, None),
        ] {
            inv_adapter.schedule_invite_join(MatrixInviteJoinRequest {
                room_id: room_id.into(),
                is_direct,
                inviter: inviter.map(str::to_string),
            });
        }

        let slow_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let slow_addr = slow_listener.local_addr().unwrap();
        let slow_task = AbortOnDrop(tokio::spawn(async move {
            let (_s, _) = timeout(IO_TIMEOUT, slow_listener.accept())
                .await
                .expect("accept timeout")
                .unwrap();
            tokio::time::sleep(Duration::from_millis(120)).await;
        }));
        let slow_adapter = MatrixAdapter::new(test_config(format!("http://{slow_addr}"))).unwrap();
        slow_adapter.schedule_invite_join_with_timeout(
            MatrixInviteJoinRequest {
                room_id: "!slow:ex".into(),
                is_direct: false,
                inviter: None,
            },
            Duration::from_millis(20),
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        while (inv_adapter.pending_invite_join_count() > 0
            || slow_adapter.pending_invite_join_count() > 0)
            && Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(inv_adapter.pending_invite_join_count(), 0);
        assert_eq!(slow_adapter.pending_invite_join_count(), 0);
        slow_task.finish().await;
    }

    #[tokio::test]
    async fn matrix_native_sync_loop_and_parse_sync_paths() {
        let server = MockServer::start().await;
        let sync_body = r#"{"next_batch":"b2","to_device":{"events":"bad"},"rooms":{"join":{"!r:ex":{"timeline":{"events":[{"type":"m.room.message","event_id":"$e1","sender":"@u:ex","content":{"body":"hello"}}]}}}}} "#;
        mount_all(
            &server,
            &[
                (
                    "GET",
                    "/_matrix/client/v3/account/whoami",
                    200,
                    r#"{"device_id":"DEV1"}"#,
                ),
                ("POST", "/_matrix/client/v3/keys/upload", 500, "upload fail"),
                (
                    "PUT",
                    "/_matrix/client/v3/sendToDevice/m.dummy/txn-b",
                    200,
                    "{}",
                ),
                ("GET", "/_matrix/client/v3/sync", 200, sync_body),
            ],
        )
        .await;

        let adapter = MatrixAdapter::new_with_decrypt(
            test_config(server.uri()),
            None,
            Some(MatrixNativeDecryptConfig {
                device_id_override: None,
            }),
        )
        .unwrap();

        // fetch_whoami_device_id without user_id (line 210) + ensure_native_runtime + process_native_sync_changes Ok + ToDeviceRequest arm.
        let runtime = adapter.ensure_native_runtime().await.unwrap().unwrap();
        adapter
            .process_native_sync_changes(&runtime, &json!({}))
            .await
            .unwrap();
        let td: ToDeviceRequest = serde_json::from_value(json!({
            "event_type": "m.dummy",
            "txn_id": "txn-b",
            "messages": {"@u:ex": {"DEV1": {}}}
        }))
        .unwrap();
        let txn_id = td.txn_id.clone();
        let any_td = AnyOutgoingRequest::from(td);
        adapter
            .send_native_outgoing_request(&runtime, &txn_id, &any_td)
            .await
            .unwrap();

        // sync_once triggers pre/post outgoing warn (123, 171) + sync_changes warn (168).
        let (msgs, next) = adapter.sync_once(None).await.unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(next.as_deref(), Some("b2"));

        // Healthy homeserver: pre-sync outgoing, sync_changes, and post-sync outgoing all return Ok(()).
        let ok_server = MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/_matrix/client/v3/account/whoami",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(json!({"device_id": "DEV_OK"})),
            )
            .expect(1)
            .mount(&ok_server)
            .await;
        let uploaded_device = Arc::new(std::sync::Mutex::new(None));
        let device_for_upload = Arc::clone(&uploaded_device);
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/_matrix/client/v3/keys/upload"))
            .respond_with(move |request: &wiremock::Request| {
                let payload: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let mut saved = device_for_upload.lock().unwrap();
                if let Some(device) = payload.get("device_keys") {
                    assert_eq!(device["user_id"], "@bot:example.org");
                    assert_eq!(device["device_id"], "DEV_OK");
                    *saved = Some(device.clone());
                }
                let count = payload["one_time_keys"].as_object().map_or(0, |keys| keys.len());
                wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "one_time_key_counts": {"signed_curve25519": count},
                }))
            })
            .expect(1..=2)
            .mount(&ok_server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/_matrix/client/v3/keys/query"))
            .respond_with(move |_: &wiremock::Request| {
                let device = uploaded_device.lock().unwrap().clone().unwrap();
                wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "device_keys": {"@bot:example.org": {"DEV_OK": device}},
                }))
            })
            .expect(1)
            .mount(&ok_server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/_matrix/client/v3/sync"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                "next_batch": "b_ok",
                "to_device": {"events": []},
                "rooms": {"join": {}},
            })))
            .expect(1)
            .mount(&ok_server)
            .await;
        let ok_adapter = MatrixAdapter::new_with_decrypt(
            test_config(ok_server.uri()),
            None,
            Some(MatrixNativeDecryptConfig {
                device_id_override: None,
            }),
        )
        .unwrap();
        let (ok_msgs, ok_next) =
            tokio::time::timeout(Duration::from_secs(10), ok_adapter.sync_once(None))
                .await
                .expect("healthy sync_once must finish")
                .unwrap();
        assert!(ok_msgs.is_empty());
        assert_eq!(ok_next.as_deref(), Some("b_ok"));
        let runtime = ok_adapter.ensure_native_runtime().await.unwrap().unwrap();
        assert!(runtime.machine.outgoing_requests().await.unwrap().is_empty());
        ok_server.verify().await;

        // sync_loop: stopped immediately, deliver + stop, and backoff interrupted by stop_signal.
        adapter.sync_loop(|_| panic!("stopped")).await.unwrap();
        adapter.start().await.unwrap();
        let mut received = 0usize;
        adapter
            .sync_loop(|batch| {
                received += batch.len();
                adapter.base.mark_stopped();
            })
            .await
            .unwrap();
        assert_eq!(received, 1);

        let (sync_url, sync_task) = serve_raw_sequence(vec![None]).await;
        let fail_adapter =
            MatrixAdapter::new_with_decrypt(test_config(sync_url), None, None).unwrap();
        fail_adapter.start().await.unwrap();
        fail_adapter.stop_signal.notify_one();
        fail_adapter.sync_loop(|_| {}).await.unwrap();
        sync_task.finish().await;

        // parse_sync_events edge cases + parse_encrypted_event native error fallback.
        assert!(adapter
            .parse_sync_events(&json!({"rooms": {"join": "bad"}}))
            .await
            .is_empty());
        assert!(adapter
            .parse_sync_events(&json!({
                "rooms": {
                    "join": {
                        "!no_timeline:ex": {},
                        "!enc:ex": {
                            "timeline": {
                                "events": [
                                    {"type": "m.room.encryption"},
                                    {"type": "m.room.topic"}
                                ]
                            }
                        }
                    }
                }
            }))
            .await
            .is_empty());
        assert!(adapter.e2ee.is_room_marked_encrypted("!enc:ex"));

        let fallback = adapter
            .parse_encrypted_event("invalid-room-id", "$e2".into(), "@u:ex".into(), &json!({}))
            .await;
        assert_eq!(fallback.event_type, "m.room.encrypted");

        #[cfg(unix)]
        {
            let err = adapter
                .run_decrypt_ffi(
                    "!r:ex",
                    "$e1",
                    "@u:ex",
                    &json!({}),
                    &MatrixDecryptFfiConfig {
                        command: "sh".into(),
                        args: vec!["-c".into(), "echo stderr_msg >&2; sleep 5".into()],
                        timeout: Duration::from_millis(50),
                    },
                )
                .unwrap_err();
            assert!(err.contains("stderr_msg"), "unexpected err: {err}");

            let drain_started = Instant::now();
            let drain_err = adapter
                .run_decrypt_ffi(
                    "!r:ex",
                    "$e2",
                    "@u:ex",
                    &json!({}),
                    &MatrixDecryptFfiConfig {
                        command: "sh".into(),
                        args: vec!["-c".into(), "cat >/dev/null; sleep 5 &".into()],
                        timeout: Duration::from_millis(500),
                    },
                )
                .unwrap_err();
            assert!(
                drain_err.contains("did not finish"),
                "unexpected drain err: {drain_err}"
            );
            assert!(
                drain_started.elapsed() < Duration::from_secs(3),
                "drain cleanup took too long: {:?}",
                drain_started.elapsed()
            );

            use std::os::unix::process::CommandExt;
            let mut live = std::process::Command::new("sleep");
            live.arg("30").process_group(0);
            let mut live_child = live.spawn().expect("spawn live group");
            assert!(MatrixAdapter::kill_process_tree(&mut live_child));
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_reaps_a_running_bridge_child() {
        // Keep the child's input open so it waits until the bridge stops it.
        let mut child = Command::new("cmd.exe")
            .args(["/D", "/Q"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .suppress_windows_console()
            .spawn()
            .unwrap();
        assert!(MatrixAdapter::kill_process_tree(&mut child));
        assert!(child.try_wait().unwrap().is_some());
    }

    #[test]
    fn join_worker_bounded_joins_fast_and_detaches_blocked() {
        let (fast_tx, fast_rx) = std::sync::mpsc::channel();
        let fast_handle = thread::spawn(move || {
            let _ = fast_tx.send(());
        });
        assert!(MatrixAdapter::join_worker_bounded(
            &fast_rx,
            fast_handle,
            Duration::from_secs(1),
        ));

        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (slow_tx, slow_rx) = std::sync::mpsc::channel();
        let slow_handle = thread::spawn(move || {
            let _ = release_rx.recv();
            let _ = slow_tx.send(());
        });
        assert!(!MatrixAdapter::join_worker_bounded(
            &slow_rx,
            slow_handle,
            Duration::from_millis(20),
        ));
        let _ = release_tx.send(());
    }
}
