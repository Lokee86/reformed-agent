use super::*;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[path = "tests/native_runtime_contract.rs"]
mod native_runtime_contract;
#[path = "tests/room_contract.rs"]
mod room_contract;

#[test]
fn test_markdown_to_html_bold() {
    let html = markdown_to_html("hello **world**");
    assert!(html.contains("<strong>world</strong>"));
}

#[test]
fn test_markdown_to_html_italic() {
    let html = markdown_to_html("hello *world*");
    assert!(html.contains("<em>world</em>"));
}

#[test]
fn test_markdown_to_html_inline_code() {
    let html = markdown_to_html("use `foo()` here");
    assert!(html.contains("<code>foo()</code>"));
}

#[test]
fn markdown_fences_keep_the_language_and_escape_the_code() {
    let html = markdown_to_html("```rust\n<'a'>\n```\n```\n<& text>\n```");

    assert_eq!(
        html,
        concat!(
            r#"<pre><code class="language-rust">&lt;&#39;a&#39;&gt;<br/></code></pre><br/>"#,
            "<pre><code>&lt;&amp; text&gt;<br/></code></pre>"
        )
    );
}

#[test]
fn test_markdown_to_html_link() {
    let html = markdown_to_html("[click](https://example.com)");
    assert!(html.contains(r#"<a href="https://example.com">click</a>"#));
}

#[test]
fn test_markdown_to_html_escapes_raw_html() {
    let html = markdown_to_html(r#"hi <img src=x onerror=alert(1)> <script>x</script>"#);

    assert!(!html.contains("<img"));
    assert!(!html.contains("<script"));
    assert!(html.contains("&lt;img src=x onerror=alert(1)&gt;"));
    assert!(html.contains("&lt;script&gt;x&lt;/script&gt;"));
}

#[test]
fn test_markdown_to_html_rejects_unsafe_link_scheme() {
    let html = markdown_to_html("[click](javascript:alert(1)) [mail](mailto:a@example.com)");

    assert!(!html.contains("javascript:"));
    assert!(!html.contains("<a href=\"javascript:"));
    assert!(html.contains("click)"));
    assert!(html.contains(r#"<a href="mailto:a@example.com">mail</a>"#));
}

#[test]
fn test_markdown_to_html_escapes_link_label_and_href() {
    let html = markdown_to_html(r#"[<b>x</b>](https://example.com/?q="bad"&ok=1)"#);

    assert!(html.contains("&lt;b&gt;x&lt;/b&gt;"));
    assert!(html.contains(r#"href="https://example.com/?q=&quot;bad&quot;&amp;ok=1""#));
}

#[test]
fn test_mxc_to_http() {
    let url = mxc_to_http("https://matrix.org", "mxc://matrix.org/abc123");
    assert_eq!(
        url,
        Some("https://matrix.org/_matrix/media/v3/download/matrix.org/abc123".to_string())
    );
}

#[test]
fn test_mxc_to_http_invalid() {
    assert_eq!(mxc_to_http("https://matrix.org", "not-mxc"), None);
}

#[test]
fn test_mxc_to_http_trailing_slash() {
    let url = mxc_to_http("https://matrix.org/", "mxc://matrix.org/xyz");
    assert_eq!(
        url,
        Some("https://matrix.org/_matrix/media/v3/download/matrix.org/xyz".to_string())
    );
}

#[test]
fn remote_image_file_name_keeps_existing_extension() {
    let file_name = remote_image_file_name(
        "https://cdn.example.com/path/diagram.jpeg?token=abc",
        Some("image/jpeg"),
    );
    assert_eq!(file_name, "diagram.jpeg");
}

#[test]
fn remote_image_file_name_uses_content_type_extension_hint() {
    let file_name =
        remote_image_file_name("https://cdn.example.com/path/diagram", Some("image/webp"));
    assert_eq!(file_name, "diagram.webp");
}

#[test]
fn remote_image_file_name_recognises_additional_media_types() {
    for (content_type, expected) in [
        ("IMAGE/BMP", "diagram.bmp"),
        ("image/tiff; charset=binary", "diagram.tiff"),
        ("image/svg+xml", "diagram.svg"),
        ("image/heic", "diagram.heic"),
        ("image/heif", "diagram.heif"),
        ("image/avif", "diagram.avif"),
    ] {
        assert_eq!(
            remote_image_file_name(
                "https://fixture.invalid/diagram?download=1#preview",
                Some(content_type)
            ),
            expected
        );
    }
    assert_eq!(
        remote_image_file_name("", Some("image/unknown")),
        "image.png"
    );
}

#[test]
fn normalized_image_content_type_strips_params() {
    assert_eq!(
        normalized_image_content_type(Some("image/png; charset=binary")).as_deref(),
        Some("image/png")
    );
    assert_eq!(normalized_image_content_type(Some("text/plain")), None);
}

#[test]
fn matrix_room_identity_uses_member_count_for_named_dm() {
    let identity = MatrixAdapter::classify_room_identity(
        "!dm:example.org",
        Some("Alice & Hermes".into()),
        None,
        Some(2),
        true,
    );

    assert_eq!(identity.chat_type, "dm");
    assert!(!identity.direct_conflict);
    assert_eq!(identity.display_name, "Alice & Hermes");
    assert_eq!(identity.server_name.as_deref(), Some("example.org"));
}

#[test]
fn matrix_room_identity_marks_stale_direct_room_conflict() {
    let identity = MatrixAdapter::classify_room_identity(
        "!room:example.org",
        Some("Project Room".into()),
        Some("#project:example.org".into()),
        Some(3),
        true,
    );

    assert_eq!(identity.chat_type, "room");
    assert!(identity.direct_conflict);
    assert_eq!(identity.joined_member_count, Some(3));
}

#[test]
fn matrix_room_identity_falls_back_to_direct_name_heuristic_without_count() {
    let unnamed_direct =
        MatrixAdapter::classify_room_identity("!legacy:example.org", None, None, None, true);
    assert_eq!(unnamed_direct.chat_type, "dm");

    let named_direct = MatrixAdapter::classify_room_identity(
        "!legacy-room:example.org",
        Some("Explicit Room".into()),
        None,
        None,
        true,
    );
    assert_eq!(named_direct.chat_type, "room");
    assert!(named_direct.direct_conflict);
}

#[tokio::test]
async fn test_parse_sync_events_messages() {
    let config = MatrixConfig {
        homeserver_url: "https://matrix.test".into(),
        user_id: "@bot:test".into(),
        access_token: "tok".into(),
        room_id: None,
        proxy: AdapterProxyConfig::default(),
    };
    let adapter = MatrixAdapter::new(config).unwrap();

    let sync = serde_json::json!({
        "rooms": {
            "join": {
                "!room:test": {
                    "timeline": {
                        "events": [
                            {
                                "type": "m.room.message",
                                "event_id": "$evt1",
                                "sender": "@user:test",
                                "content": {
                                    "msgtype": "m.text",
                                    "body": "hello"
                                }
                            },
                            {
                                "type": "m.reaction",
                                "event_id": "$evt2",
                                "sender": "@user:test",
                                "content": {
                                    "m.relates_to": {
                                        "rel_type": "m.annotation",
                                        "event_id": "$evt1",
                                        "key": "👍"
                                    }
                                }
                            }
                        ]
                    }
                }
            }
        }
    });

    let msgs = adapter.parse_sync_events(&sync).await;
    assert_eq!(msgs.len(), 2);
    assert_eq!(msgs[0].body, "hello");
    assert_eq!(msgs[0].event_type, "m.room.message");
    assert_eq!(msgs[1].body, "👍");
    assert_eq!(msgs[1].event_type, "m.reaction");
}

#[tokio::test]
async fn test_parse_sync_events_edit() {
    let config = MatrixConfig {
        homeserver_url: "https://matrix.test".into(),
        user_id: "@bot:test".into(),
        access_token: "tok".into(),
        room_id: None,
        proxy: AdapterProxyConfig::default(),
    };
    let adapter = MatrixAdapter::new(config).unwrap();

    let sync = serde_json::json!({
        "rooms": {
            "join": {
                "!room:test": {
                    "timeline": {
                        "events": [{
                            "type": "m.room.message",
                            "event_id": "$edit1",
                            "sender": "@user:test",
                            "content": {
                                "msgtype": "m.text",
                                "body": "* edited",
                                "m.new_content": {
                                    "msgtype": "m.text",
                                    "body": "edited"
                                },
                                "m.relates_to": {
                                    "rel_type": "m.replace",
                                    "event_id": "$orig1"
                                }
                            }
                        }]
                    }
                }
            }
        }
    });

    let msgs = adapter.parse_sync_events(&sync).await;
    assert_eq!(msgs.len(), 1);
    assert!(msgs[0].is_edit);
    assert_eq!(msgs[0].body, "edited");
}

#[test]
fn test_parse_invites() {
    let config = MatrixConfig {
        homeserver_url: "https://matrix.test".into(),
        user_id: "@bot:test".into(),
        access_token: "tok".into(),
        room_id: None,
        proxy: AdapterProxyConfig::default(),
    };
    let adapter = MatrixAdapter::new(config).unwrap();

    let sync = serde_json::json!({
        "rooms": {
            "invite": {
                "!room_a:test": {},
                "!room_b:test": {}
            }
        }
    });

    let invites = adapter.parse_invites(&sync);
    assert_eq!(invites.len(), 2);
}

#[test]
fn parse_invites_filters_inviter_when_allowlist_is_configured() {
    let config = MatrixConfig {
        homeserver_url: "https://matrix.test".into(),
        user_id: "@bot:test".into(),
        access_token: "tok".into(),
        room_id: None,
        proxy: AdapterProxyConfig::default(),
    };
    let adapter = MatrixAdapter::new(config).unwrap();

    let sync = serde_json::json!({
        "rooms": {
            "invite": {
                "!trusted:test": {
                    "invite_state": {
                        "events": [{
                            "type": "m.room.member",
                            "state_key": "@bot:test",
                            "sender": "@trusted:test",
                            "content": {"membership": "invite"}
                        }]
                    }
                },
                "!attacker:test": {
                    "invite_state": {
                        "events": [{
                            "type": "m.room.member",
                            "state_key": "@bot:test",
                            "sender": "@attacker:test",
                            "content": {"membership": "invite"}
                        }]
                    }
                },
                "!unknown:test": {}
            }
        }
    });

    let mut invites = adapter.parse_invites_with_auth(&sync, &["@trusted:test".to_string()], false);
    invites.sort();
    assert_eq!(invites, vec!["!trusted:test".to_string()]);

    let mut allow_all =
        adapter.parse_invites_with_auth(&sync, &["@trusted:test".to_string()], true);
    allow_all.sort();
    assert_eq!(
        allow_all,
        vec![
            "!attacker:test".to_string(),
            "!trusted:test".to_string(),
            "!unknown:test".to_string(),
        ]
    );
}

#[tokio::test]
async fn sync_once_schedules_direct_invite_join_without_blocking() {
    let server = MockServer::start().await;
    let sync_body = serde_json::json!({
        "next_batch": "s1",
        "rooms": {
            "invite": {
                "!dm:test": {
                    "invite_state": {
                        "events": [{
                            "type": "m.room.member",
                            "state_key": "@bot:test",
                            "sender": "@alice:test",
                            "content": {
                                "membership": "invite",
                                "is_direct": true
                            }
                        }]
                    }
                }
            }
        }
    });
    Mock::given(method("GET"))
        .and(path("/_matrix/client/v3/sync"))
        .respond_with(ResponseTemplate::new(200).set_body_json(sync_body))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/_matrix/client/v3/join/!dm:test"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(std::time::Duration::from_millis(250))
                .set_body_json(serde_json::json!({"room_id": "!dm:test"})),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(
            "/_matrix/client/v3/user/%40bot%3Atest/account_data/m.direct",
        ))
        .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
            "errcode": "M_NOT_FOUND"
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path(
            "/_matrix/client/v3/user/%40bot%3Atest/account_data/m.direct",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .expect(1)
        .mount(&server)
        .await;

    let adapter = MatrixAdapter::new(MatrixConfig {
        homeserver_url: server.uri(),
        user_id: "@bot:test".into(),
        access_token: "tok".into(),
        room_id: None,
        proxy: AdapterProxyConfig::default(),
    })
    .expect("matrix adapter");

    let (messages, next_batch) = tokio::time::timeout(
        std::time::Duration::from_millis(100),
        adapter.sync_once(None),
    )
    .await
    .expect("sync_once should not wait for delayed invite join")
    .expect("sync_once");

    assert!(messages.is_empty());
    assert_eq!(next_batch.as_deref(), Some("s1"));
    assert_eq!(adapter.pending_invite_join_count(), 1);

    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while adapter.pending_invite_join_count() != 0 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("invite join task should drain");
}

#[tokio::test]
async fn schedule_invite_join_dedupes_room_until_task_finishes() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/_matrix/client/v3/join/!dupe:test"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(std::time::Duration::from_millis(100))
                .set_body_json(serde_json::json!({"room_id": "!dupe:test"})),
        )
        .expect(1)
        .mount(&server)
        .await;

    let adapter = MatrixAdapter::new(MatrixConfig {
        homeserver_url: server.uri(),
        user_id: "@bot:test".into(),
        access_token: "tok".into(),
        room_id: None,
        proxy: AdapterProxyConfig::default(),
    })
    .expect("matrix adapter");

    let invite = MatrixInviteJoinRequest {
        room_id: "!dupe:test".into(),
        is_direct: false,
        inviter: None,
    };
    adapter.schedule_invite_join(invite.clone());
    adapter.schedule_invite_join(invite);

    assert_eq!(adapter.pending_invite_join_count(), 1);
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while adapter.pending_invite_join_count() != 0 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("invite join task should drain");
}

#[tokio::test]
async fn record_dm_room_appends_invite_to_existing_m_direct() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(
            "/_matrix/client/v3/user/%40bot%3Atest/account_data/m.direct",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "@alice:test": ["!old:test"],
            "@bob:test": "!bad-shape:test"
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path(
            "/_matrix/client/v3/user/%40bot%3Atest/account_data/m.direct",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .expect(1)
        .mount(&server)
        .await;

    let config = MatrixConfig {
        homeserver_url: server.uri(),
        user_id: "@bot:test".into(),
        access_token: "tok".into(),
        room_id: None,
        proxy: AdapterProxyConfig::default(),
    };
    let client = reqwest::Client::new();

    MatrixAdapter::record_dm_room_with_client(&client, &config, "!new:test", "@alice:test")
        .await
        .expect("record m.direct");
}

#[tokio::test]
async fn test_parse_sync_encrypted_event_metadata() {
    let config = MatrixConfig {
        homeserver_url: "https://matrix.test".into(),
        user_id: "@bot:test".into(),
        access_token: "tok".into(),
        room_id: None,
        proxy: AdapterProxyConfig::default(),
    };
    let adapter = MatrixAdapter::new(config).unwrap();

    let sync = serde_json::json!({
        "rooms": {
            "join": {
                "!room:test": {
                    "timeline": {
                        "events": [{
                            "type": "m.room.encrypted",
                            "event_id": "$enc1",
                            "sender": "@user:test",
                            "content": {
                                "algorithm": "m.megolm.v1.aes-sha2"
                            }
                        }]
                    }
                }
            }
        }
    });

    let msgs = adapter.parse_sync_events(&sync).await;
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].event_type, "m.room.encrypted");
    assert!(msgs[0].body.contains("m.megolm.v1.aes-sha2"));
    assert!(adapter.e2ee.is_room_marked_encrypted("!room:test"));
}

#[test]
fn test_parse_decrypt_ffi_output_accepts_matrix_message_shape() {
    let out = MatrixAdapter::parse_decrypt_ffi_output(
        r#"{"type":"m.room.message","content":{"body":"hello from decrypt"}}"#,
    )
    .unwrap();
    assert_eq!(out.body, "hello from decrypt");
    assert_eq!(out.event_type, "m.room.message");
    assert!(!out.is_edit);
    assert!(out.relates_to.is_none());
}

#[test]
fn decrypt_bridge_preserves_edits_and_relation_metadata() {
    for (reply, body, event_type, is_edit, relation) in [
        (
            r#"{
                "relates_to":{"rel_type":"m.replace","event_id":"$first"},
                "m.new_content":{"body":" revised "},
                "body":"original"
            }"#,
            "revised",
            "m.room.message",
            true,
            Some(("m.replace", "$first", None)),
        ),
        (
            r#"{
                "body":"original",
                "content":{
                    "m.relates_to":{"rel_type":"m.replace","event_id":"$second"},
                    "m.new_content":{"body":"nested revision"}
                }
            }"#,
            "nested revision",
            "m.room.message",
            true,
            Some(("m.replace", "$second", None)),
        ),
        (
            r#"{"is_edit":true,"body":"legacy edit"}"#,
            "legacy edit",
            "m.room.message",
            true,
            None,
        ),
        (
            r#"{"is_edit":true,"content":{"body":"legacy wrapped edit"}}"#,
            "legacy wrapped edit",
            "m.room.message",
            true,
            None,
        ),
        (
            r#"{
                "event_type":"m.reaction",
                "body":"acknowledged",
                "m.relates_to":{"rel_type":"m.annotation","event_id":"$first","key":"✔"}
            }"#,
            "acknowledged",
            "m.reaction",
            false,
            Some(("m.annotation", "$first", Some("✔"))),
        ),
        (
            r#"{
                "content":{
                    "m.relates_to":{"rel_type":"m.replace"},
                    "m.new_content":{"body":"fallback"}
                }
            }"#,
            "fallback",
            "m.room.message",
            false,
            None,
        ),
        (
            "plain bridge reply",
            "plain bridge reply",
            "m.room.message",
            false,
            None,
        ),
    ] {
        let out = MatrixAdapter::parse_decrypt_ffi_output(reply).unwrap();
        assert_eq!(out.body, body, "{reply}");
        assert_eq!(out.event_type, event_type, "{reply}");
        assert_eq!(out.is_edit, is_edit, "{reply}");
        assert_eq!(
            out.relates_to.as_ref().map(|r| (
                r.rel_type.as_str(),
                r.event_id.as_str(),
                r.key.as_deref()
            )),
            relation,
            "{reply}"
        );
    }

    for (reply, error) in [
        ("", "empty stdout from decrypt FFI"),
        (
            r#"{"error":"message unavailable","body":"ignored"}"#,
            "decrypt FFI error: message unavailable",
        ),
        (
            r#"{"content":{"body":" "}}"#,
            "decrypt FFI JSON missing non-empty body",
        ),
    ] {
        assert_eq!(
            MatrixAdapter::parse_decrypt_ffi_output(reply).unwrap_err(),
            error,
            "{reply}"
        );
    }
}

#[tokio::test]
async fn decrypt_ffi_config_loads_environment_options() {
    const CHILD_CASE: &str = "HERMES_TEST_MATRIX_DECRYPT_FFI_CASE";
    let cases = [
        (None, None, None, None),
        (Some(" "), None, None, None),
        (Some("fixture-bridge"), None, None, Some((&[][..], 1_500))),
        (
            Some(" fixture-bridge "),
            Some(r#"["--room","Croft Manor"," "]"#),
            Some("250"),
            Some((&["--room", "Croft Manor"][..], 250)),
        ),
        (
            Some("fixture-bridge"),
            Some("[invalid   --legacy"),
            Some("0"),
            Some((&["[invalid", "--legacy"][..], 1_500)),
        ),
        (
            Some("fixture-bridge"),
            Some(" "),
            Some("invalid"),
            Some((&[][..], 1_500)),
        ),
    ];
    if let Ok(case) = std::env::var(CHILD_CASE) {
        let (_, _, _, expected) = cases[case.parse::<usize>().expect("case index")];
        let actual = MatrixDecryptFfiConfig::from_env();
        if let Some((args, timeout)) = expected {
            let config = actual.expect("nonblank bridge command");
            assert_eq!(config.command, "fixture-bridge");
            assert_eq!(config.args, args);
            assert_eq!(config.timeout, Duration::from_millis(timeout));
        } else {
            assert!(actual.is_none());
        }
        return;
    }

    let executable = std::env::current_exe().expect("test executable"); // nosemgrep: rust.lang.security.current-exe.current-exe
    for (index, (command, args, timeout, _)) in cases.into_iter().enumerate() {
        let mut child = tokio::process::Command::new(&executable);
        child
            .env_clear()
            .env(CHILD_CASE, index.to_string())
            .envs(Some(DECRYPT_FFI_COMMAND_ENV).zip(command))
            .envs(Some(DECRYPT_FFI_ARGS_ENV).zip(args))
            .envs(Some(DECRYPT_FFI_TIMEOUT_ENV).zip(timeout))
            .envs(Some("SystemRoot").zip(std::env::var_os("SystemRoot")))
            .envs(Some("LLVM_PROFILE_FILE").zip(std::env::var_os("LLVM_PROFILE_FILE")))
            .kill_on_drop(true)
            .args([
                "--exact",
                "platforms::matrix::tests::decrypt_ffi_config_loads_environment_options",
            ]);
        let output = tokio::time::timeout(Duration::from_secs(10), child.output())
            .await
            .expect("isolated Matrix test timeout")
            .expect("isolated Matrix test");
        assert!(
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"),
            "case {index}: {output:?}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn test_parse_sync_encrypted_event_uses_ffi_bridge() {
    let config = MatrixConfig {
        homeserver_url: "https://matrix.test".into(),
        user_id: "@bot:test".into(),
        access_token: "tok".into(),
        room_id: None,
        proxy: AdapterProxyConfig::default(),
    };
    let mut adapter = MatrixAdapter::new(config).unwrap();
    adapter.decrypt_ffi = Some(MatrixDecryptFfiConfig {
        command: "sh".to_string(),
        args: vec![
            "-lc".to_string(),
            "cat >/dev/null; printf '%s' '{\"body\":\"decrypted hello\",\"event_type\":\"m.room.message\"}'"
                .to_string(),
        ],
        timeout: Duration::from_millis(500),
    });

    let sync = serde_json::json!({
        "rooms": {
            "join": {
                "!room:test": {
                    "timeline": {
                        "events": [{
                            "type": "m.room.encrypted",
                            "event_id": "$enc2",
                            "sender": "@user:test",
                            "content": {
                                "algorithm": "m.megolm.v1.aes-sha2",
                                "ciphertext": "xyz"
                            }
                        }]
                    }
                }
            }
        }
    });

    let msgs = adapter.parse_sync_events(&sync).await;
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].event_type, "m.room.message");
    assert_eq!(msgs[0].body, "decrypted hello");
    assert!(adapter.e2ee.is_room_marked_encrypted("!room:test"));
}

#[tokio::test]
async fn test_parse_sync_encrypted_event_fallback_when_ffi_fails() {
    let config = MatrixConfig {
        homeserver_url: "https://matrix.test".into(),
        user_id: "@bot:test".into(),
        access_token: "tok".into(),
        room_id: None,
        proxy: AdapterProxyConfig::default(),
    };
    let mut adapter = MatrixAdapter::new(config).unwrap();
    adapter.decrypt_ffi = Some(MatrixDecryptFfiConfig {
        command: "/definitely-not-a-real-binary-hermes".to_string(),
        args: Vec::new(),
        timeout: Duration::from_millis(100),
    });

    let sync = serde_json::json!({
        "rooms": {
            "join": {
                "!room:test": {
                    "timeline": {
                        "events": [{
                            "type": "m.room.encrypted",
                            "event_id": "$enc3",
                            "sender": "@user:test",
                            "content": {
                                "algorithm": "m.megolm.v1.aes-sha2",
                                "session_id": "abc123"
                            }
                        }]
                    }
                }
            }
        }
    });

    let msgs = adapter.parse_sync_events(&sync).await;
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].event_type, "m.room.encrypted");
    assert!(msgs[0].body.contains("session_id=abc123"));
    assert!(adapter.e2ee.is_room_marked_encrypted("!room:test"));
}

#[tokio::test]
async fn test_e2ee_is_encrypted_room() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(
            "/_matrix/client/v3/rooms/room123/state/m.room.encryption/",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "algorithm": "m.megolm.v1.aes-sha2"
        })))
        .mount(&server)
        .await;

    let adapter = MatrixAdapter::new(MatrixConfig {
        homeserver_url: server.uri(),
        user_id: "@bot:test".into(),
        access_token: "tok".into(),
        room_id: None,
        proxy: AdapterProxyConfig::default(),
    })
    .unwrap();

    let encrypted = adapter.e2ee.is_encrypted_room("room123").await.unwrap();
    assert!(encrypted);
    assert!(adapter.e2ee.is_room_marked_encrypted("room123"));
}

#[tokio::test]
async fn test_e2ee_verify_device_keys() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/_matrix/client/v3/keys/query"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "device_keys": {
                "@alice:test": {
                    "ALDEVICE1": {
                        "keys": {"curve25519:ALDEVICE1": "abc"},
                        "algorithms": ["m.olm.v1.curve25519-aes-sha2"]
                    }
                }
            }
        })))
        .mount(&server)
        .await;

    let adapter = MatrixAdapter::new(MatrixConfig {
        homeserver_url: server.uri(),
        user_id: "@bot:test".into(),
        access_token: "tok".into(),
        room_id: None,
        proxy: AdapterProxyConfig::default(),
    })
    .unwrap();

    let device_count = adapter
        .e2ee
        .verify_device_keys("@alice:test")
        .await
        .unwrap();
    assert_eq!(device_count, 1);
}

#[tokio::test]
async fn test_e2ee_share_room_keys_claims_one_time_keys() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/_matrix/client/v3/rooms/room123/members"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "chunk": [
                {
                    "state_key": "@bot:test",
                    "content": {"membership": "join"}
                },
                {
                    "state_key": "@alice:test",
                    "content": {"membership": "join"}
                }
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/_matrix/client/v3/keys/query"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "device_keys": {
                "@alice:test": {
                    "ALDEVICE1": {
                        "keys": {"curve25519:ALDEVICE1": "abc"}
                    }
                }
            }
        })))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/_matrix/client/v3/keys/claim"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "one_time_keys": {
                "@alice:test": {
                    "ALDEVICE1": {"key": "otk"}
                }
            }
        })))
        .mount(&server)
        .await;

    let adapter = MatrixAdapter::new(MatrixConfig {
        homeserver_url: server.uri(),
        user_id: "@bot:test".into(),
        access_token: "tok".into(),
        room_id: None,
        proxy: AdapterProxyConfig::default(),
    })
    .unwrap();

    let claimed = adapter.e2ee.share_room_keys("room123").await.unwrap();
    assert_eq!(claimed, 1);
    assert!(adapter.e2ee.is_room_marked_encrypted("room123"));
}

#[test]
fn decrypt_ffi_parse_args_fallback_and_blank_encrypted_body() {
    assert_eq!(
        MatrixDecryptFfiConfig::parse_args("[not-json --flag"),
        vec!["[not-json".to_string(), "--flag".to_string()]
    );
    assert_eq!(
        MatrixDecryptFfiConfig::parse_args("--flag value"),
        vec!["--flag".to_string(), "value".to_string()]
    );
    let rendered = MatrixAdapter::render_encrypted_event_body(&serde_json::json!({
        "content": {
            "body": "   ",
            "algorithm": "m.megolm.v1.aes-sha2"
        }
    }));
    assert!(rendered.contains("algorithm=m.megolm.v1.aes-sha2"));
}

#[tokio::test]
async fn sync_loop_empty_batch_and_direct_invite_without_inviter() {
    use wiremock::{Request, Respond};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/_matrix/client/v3/join/!direct:test"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "room_id": "!direct:test"
        })))
        .expect(1)
        .mount(&server)
        .await;

    let adapter = Arc::new(
        MatrixAdapter::new(MatrixConfig {
            homeserver_url: server.uri(),
            user_id: "@bot:test".into(),
            access_token: "tok".into(),
            room_id: None,
            proxy: AdapterProxyConfig::default(),
        })
        .unwrap(),
    );

    struct StopOnSync(Arc<MatrixAdapter>);
    impl Respond for StopOnSync {
        fn respond(&self, _request: &Request) -> ResponseTemplate {
            self.0.base.mark_stopped();
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "next_batch": "s1",
                "rooms": {}
            }))
        }
    }
    Mock::given(method("GET"))
        .and(path("/_matrix/client/v3/sync"))
        .respond_with(StopOnSync(adapter.clone()))
        .mount(&server)
        .await;

    adapter.base.mark_running();
    adapter.sync_loop(drop).await.unwrap();

    adapter.schedule_invite_join(MatrixInviteJoinRequest {
        room_id: "!direct:test".into(),
        is_direct: true,
        inviter: None,
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while !adapter
            .pending_invite_joins
            .lock()
            .expect("pending lock")
            .is_empty()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("scheduled invite join timed out");
    server.verify().await;
}
