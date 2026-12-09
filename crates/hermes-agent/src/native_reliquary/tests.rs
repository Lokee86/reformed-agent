use super::{capture, enroll, profile::Profile, Caller};
use crate::{
    agent_loop::{AgentConfig, AgentLoop, ToolRegistry},
    session_persistence::SessionPersistence,
};
use futures::{
    stream::{self, BoxStream},
    StreamExt,
};
use hermes_core::{AgentError, LlmProvider, LlmResponse, Message, StreamChunk, ToolSchema};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct ScriptedChat {
    requests: Mutex<Vec<(Vec<Message>, Vec<ToolSchema>)>>,
    first_tool: Option<&'static str>,
}

#[async_trait::async_trait]
impl LlmProvider for ScriptedChat {
    async fn chat_completion(
        &self,
        messages: &[Message],
        tools: &[ToolSchema],
        _max_tokens: Option<u32>,
        _temperature: Option<f64>,
        _model: Option<&str>,
        _extra_body: Option<&Value>,
    ) -> Result<LlmResponse, AgentError> {
        let mut requests = self.requests.lock().unwrap();
        let (message, finish_reason) =
            if let Some(tool) = self.first_tool.filter(|_| requests.is_empty()) {
                (
                    Message::assistant_with_tool_calls(
                        None,
                        vec![hermes_core::ToolCall {
                            id: "fixture-context".into(),
                            function: hermes_core::FunctionCall {
                                name: tool.into(),
                                arguments: if tool == "create_memory" {
                                    json!({"scope": "phy"}).to_string()
                                } else {
                                    json!({"question": "Quasar packet flag"}).to_string()
                                },
                            },
                            extra_content: None,
                        }],
                    ),
                    "tool_calls",
                )
            } else {
                (Message::assistant("The fixture gate is open."), "stop")
            };
        requests.push((messages.to_vec(), tools.to_vec()));
        Ok(LlmResponse {
            message,
            usage: None,
            model: "fixture".into(),
            finish_reason: Some(finish_reason.into()),
        })
    }

    fn chat_completion_stream(
        &self,
        messages: &[Message],
        tools: &[ToolSchema],
        _max_tokens: Option<u32>,
        _temperature: Option<f64>,
        _model: Option<&str>,
        _extra_body: Option<&Value>,
    ) -> BoxStream<'static, Result<StreamChunk, AgentError>> {
        let mut requests = self.requests.lock().unwrap();
        let (delta, reason) = if let Some(name) = self.first_tool.filter(|_| requests.is_empty()) {
            (
                hermes_core::StreamDelta {
                    content: None,
                    tool_calls: Some(vec![hermes_core::ToolCallDelta {
                        index: 0,
                        id: Some("fixture-context".into()),
                        function: Some(hermes_core::FunctionCallDelta {
                            name: Some(name.into()),
                            arguments: Some(json!({"question": "Quasar packet flag"}).to_string()),
                        }),
                    }]),
                    extra: None,
                },
                "tool_calls",
            )
        } else {
            (
                hermes_core::StreamDelta {
                    content: Some("The fixture gate is open.".into()),
                    tool_calls: None,
                    extra: None,
                },
                "stop",
            )
        };
        requests.push((messages.to_vec(), tools.to_vec()));
        stream::iter([Ok(StreamChunk {
            delta: Some(delta),
            finish_reason: Some(reason.into()),
            usage: None,
        })])
        .boxed()
    }
}

#[test]
fn native_reliquary_gateway_scope_requires_live_exact_binding() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("profile");
    let other = dir.path().join("scoped-owners");
    enroll(&home, None, None).unwrap();
    enroll(&other, None, None).unwrap();
    let settings = home.join("reliquary.json");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&settings).unwrap()).unwrap();
    let other_settings: Value =
        serde_json::from_slice(&std::fs::read(other.join("reliquary.json")).unwrap()).unwrap();
    let workspace = format!("workspace:{}", other.canonicalize().unwrap().display());
    let gateway_key = format!("gateway:{}", json!(["fixture", "chat", "thread", "user"]));
    config["scopes"] = json!({
        (workspace): other_settings["local"].clone(),
        (gateway_key): other_settings["local"].clone()
    });
    std::fs::write(&settings, serde_json::to_vec(&config).unwrap()).unwrap();

    let current = Arc::new(AtomicBool::new(true));
    let gateway = |user: &str, logical_session: &str| {
        let current = current.clone();
        Caller::Gateway {
            platform: "fixture".into(),
            conversation: "chat".into(),
            thread: Some("thread".into()),
            user: user.into(),
            logical_session: logical_session.into(),
            is_current: Arc::new(move || current.load(Ordering::SeqCst)),
        }
    };
    let admitted = gateway("user", "durable-session");
    assert_eq!(admitted.source_session("routing-key"), "durable-session");
    assert_eq!(Caller::Local.source_session("routing-key"), "routing-key");
    let profile = Profile::load(&home, true).unwrap().unwrap();
    let local = profile.admit(&Caller::Local).unwrap();
    let scoped = profile.admit(&admitted).unwrap();
    assert_ne!(local.rel, scoped.rel);
    assert_ne!(local.phy, scoped.phy);
    assert_eq!(
        profile.admit(&Caller::workspace(&other)).unwrap().rel,
        scoped.rel
    );
    assert_eq!(
        profile
            .admit(&Caller::workspace(&dir.path().join("missing")))
            .unwrap()
            .rel,
        local.rel
    );
    assert!(profile
        .admit(&gateway("different", "durable-session"))
        .is_none());
    assert!(profile.admit(&gateway("user", " ")).is_none());
    assert!(profile.admit(&Caller::Ineligible).is_none());
    current.store(false, Ordering::SeqCst);
    assert!(profile.admit(&admitted).is_none());

    std::fs::write(home.join(".memory_disabled"), []).unwrap();
    assert!(!super::enabled_at(&home));
    assert!(Profile::load(&home, true).unwrap().is_none());
}

#[test]
fn native_reliquary_rejects_invalid_enrollment_and_revokes_changed_authority() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("profile");
    let owner = dir.path().join("same.owner");
    assert!(enroll(&home, Some(owner.clone()), Some(owner))
        .unwrap_err()
        .to_string()
        .contains("separate owner"));
    enroll(&home, None, None).unwrap();
    assert!(enroll(&home, None, None)
        .unwrap_err()
        .to_string()
        .contains("already enrolled"));
    assert!(super::selected_at(&home, &Caller::Local));
    assert!(!super::selected_at(&home, &Caller::Ineligible));

    let profile = Profile::load(&home, true).unwrap().unwrap();
    let settings = home.join("reliquary.json");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&settings).unwrap()).unwrap();
    config["ego_enabled"] = json!(true);
    std::fs::write(&settings, config.to_string()).unwrap();
    assert!(profile.check_current().is_err());
    let reload = Profile::load(&home, true);
    assert!(matches!(reload, Err(error) if error.to_string().contains("changed while mounted")));
    drop(profile);
    assert!(
        Profile::load(&home, true)
            .unwrap()
            .unwrap()
            .settings
            .ego_enabled
    );

    config["version"] = json!(0);
    std::fs::write(&settings, config.to_string()).unwrap();
    assert!(!super::enabled_at(&home));
    assert!(Profile::load(&home, true).is_err());
}

#[test]
fn native_reliquary_operator_controls_require_enrollment_and_review() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    assert!(super::status(home).unwrap().is_none());
    assert!(super::archive_tree(home)
        .unwrap_err()
        .to_string()
        .contains("enroll"));
    enroll(home, None, None).unwrap();
    assert_eq!(
        super::status(home).unwrap().unwrap()["provider"],
        "reliquary"
    );
    assert!(super::archive(home, "fixture")
        .unwrap_err()
        .to_string()
        .contains("configure the embedding route"));
    assert_eq!(super::archive_tree(home).unwrap()["items"], json!([]));
    assert!(super::control(home, "retry", None)
        .unwrap_err()
        .to_string()
        .contains("retry target"));
    assert!(super::control(home, "retry", Some("not json")).is_err());
    assert!(super::control(home, "unknown", None)
        .unwrap_err()
        .to_string()
        .contains("unknown"));
    super::control(home, "pause", None).unwrap();
    super::control(home, "resume", None).unwrap();

    assert!(super::identity(home, None, false)
        .unwrap_err()
        .to_string()
        .contains("enable Ego"));
    let settings = home.join("reliquary.json");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&settings).unwrap()).unwrap();
    config["ego_enabled"] = json!(true);
    std::fs::write(&settings, serde_json::to_vec(&config).unwrap()).unwrap();
    assert!(super::identity(home, None, false).unwrap()["identities"]
        .as_array()
        .unwrap()
        .is_empty());

    let draft = home.join("identity-draft.json");
    let write_draft = |value: Value| std::fs::write(&draft, value.to_string()).unwrap();
    write_draft(json!({"name": " ", "text": "Fixture"}));
    assert!(super::identity(home, Some(&draft), true)
        .unwrap_err()
        .to_string()
        .contains("name and text"));

    write_draft(json!({"name": "Fixture", "text": "A test identity.", "select": true}));
    assert_eq!(
        super::identity(home, Some(&draft), false).unwrap()["status"],
        "awaiting_approval"
    );
    let identity = super::identity(home, Some(&draft), true).unwrap();
    assert_eq!(identity["name"], "Fixture");
    write_draft(json!({"id": identity["id"], "name": "Revised", "text": "Updated fixture."}));
    assert!(super::identity(home, Some(&draft), true)
        .unwrap_err()
        .to_string()
        .contains("revision"));

    write_draft(json!({
        "id": identity["id"],
        "revision": identity["revision"],
        "name": "Revised",
        "text": "Updated fixture."
    }));
    let updated = super::identity(home, Some(&draft), true).unwrap();
    assert_eq!(updated["id"], identity["id"]);
    assert_eq!(updated["name"], "Revised");
}

#[tokio::test]
async fn native_reliquary_withdraws_unstarted_deleted_session_without_model_routes() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    enroll(home, None, None).unwrap();
    let profile = Profile::load(home, true).unwrap().unwrap();
    let provider = Arc::new(ScriptedChat::default());
    let config = AgentConfig {
        hermes_home: Some(home.to_string_lossy().into_owned()),
        session_id: Some("offline-session".into()),
        model: "fixture".into(),
        skip_context_files: true,
        ..Default::default()
    };
    let agent = AgentLoop::new(config, Arc::new(ToolRegistry::new()), provider)
        .with_native_reliquary_caller(Caller::Local);
    let output = agent
        .run(vec![Message::user("Queued only.")], None)
        .await
        .unwrap();
    let memory = output.native_memory.as_ref().unwrap();
    let sessions = SessionPersistence::new(home);
    sessions
        .persist_agent_result("offline-session", &output, Some("fixture"), Some("cli"))
        .unwrap();
    capture::drain(&profile).unwrap();
    let db = capture::connection(home).unwrap();
    let queued = || {
        db.query_row(
            "SELECT started, terminal, complete FROM reliquary_capture_events WHERE event = ?1",
            [&memory.turn],
            |row| {
                Ok((
                    row.get::<_, bool>(0)?,
                    row.get::<_, bool>(1)?,
                    row.get::<_, bool>(2)?,
                ))
            },
        )
        .unwrap()
    };
    assert_eq!(queued(), (false, false, false));

    let original: String = db
        .query_row(
            "SELECT payload FROM reliquary_capture_events WHERE event = ?1",
            [&memory.turn],
            |row| row.get(0),
        )
        .unwrap();
    let payload: Value = serde_json::from_str(&original).unwrap();
    for (field, wrong, diagnostic) in [
        ("profile", "different-profile", "different profile"),
        ("scope", "gateway:unbound", "original owners"),
    ] {
        let mut changed = payload.clone();
        changed[field] = json!(wrong);
        db.execute(
            "UPDATE reliquary_capture_events SET payload = ?1 WHERE event = ?2",
            rusqlite::params![changed.to_string(), &memory.turn],
        )
        .unwrap();
        let error = capture::drain(&profile).unwrap_err().to_string();
        assert!(error.contains(diagnostic), "{error}");
        assert_eq!(queued(), (false, false, false));
    }
    db.execute(
        "UPDATE reliquary_capture_events SET payload = ?1 WHERE event = ?2",
        rusqlite::params![original, &memory.turn],
    )
    .unwrap();

    {
        // Reproduce an interrupted outbox handoff without launching inference. The
        // lock stops its background consumer while the receipt state is inspected.
        let _writer = profile.writer.lock().unwrap();
        let owner = profile.admit(&Caller::Local).unwrap().rel;
        db.execute(
            "UPDATE reliquary_capture_events SET import_id = 'fixture-staged' WHERE event = ?1",
            [&memory.turn],
        )
        .unwrap();
        assert!(capture::can_retry(&profile, owner, "fixture-staged").unwrap());
        assert!(!capture::can_retry(&profile, owner, "foreign-receipt").unwrap());

        let tx = db.unchecked_transaction().unwrap();
        capture::note_removal(&tx, "offline-session", None).unwrap();
        assert!(capture::fenced(&tx, [owner]).unwrap());
        tx.rollback().unwrap();
        assert!(capture::can_retry(&profile, owner, "fixture-staged").unwrap());
        assert!(sessions.delete_session("offline-session").unwrap());
        assert!(capture::fenced(&db, [owner]).unwrap());
        assert!(super::archive_tree(home)
            .unwrap_err()
            .to_string()
            .contains("Archive access is unavailable"));
        assert!(!capture::can_retry(&profile, owner, "fixture-staged").unwrap());
        std::fs::write(home.join(".memory_disabled"), []).unwrap();
    }
    capture::drain(&profile).unwrap();
    assert_eq!(queued(), (false, true, true));
    let removal_done = db
        .query_row(
            "SELECT complete FROM reliquary_capture_events WHERE is_removal = 1",
            [],
            |row| row.get::<_, bool>(0),
        )
        .unwrap();
    assert!(removal_done);
    assert!(!sessions.delete_session("offline-session").unwrap());
}

#[tokio::test]
async fn native_reliquary_saves_and_withdraws_copied_turns() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    enroll(home, None, None).unwrap();
    let profile = Profile::load_with_runtime(home, true, Some(runtime()))
        .expect("mount enrolled pair")
        .unwrap();
    let provider = Arc::new(ScriptedChat {
        first_tool: Some("create_memory"),
        ..Default::default()
    });
    let config = AgentConfig {
        hermes_home: Some(home.to_string_lossy().into_owned()),
        session_id: Some("disposable-session".into()),
        model: "fixture".into(),
        skip_context_files: true,
        ..Default::default()
    };
    let agent = AgentLoop::new(config, Arc::new(ToolRegistry::new()), provider.clone())
        .with_native_reliquary_caller(Caller::Local);
    let persistence = SessionPersistence::new(home);
    let prompt = Message::user("Remember that I prefer concise answers.");
    let first = agent.run(vec![prompt], None).await.unwrap();
    assert!(
        first.finished_naturally,
        "unfinished scripted turn {:?}",
        first.messages
    );
    let event = first.native_memory.as_ref().unwrap_or_else(|| {
        panic!(
            "foreground native binding missing: {:?}, first request tools: {:?}",
            first.messages,
            provider.requests.lock().unwrap()[0].1
        );
    });
    let owners = profile.admit(&Caller::Local).unwrap();
    assert_eq!(event.rel, owners.rel.as_bytes());
    assert_eq!(event.phy, owners.phy.as_bytes());
    {
        let requests = provider.requests.lock().unwrap();
        assert!(requests[0]
            .1
            .iter()
            .any(|tool| tool.name == "memory_context_retrieval"));
        assert!(!requests[0].1.iter().any(|tool| tool.name == "archive_read"));
    }
    super::control(home, "pause", None).unwrap();
    persistence
        .persist_agent_result("disposable-session", &first, Some("fixture"), Some("cli"))
        .unwrap();
    let db = capture::connection(home).unwrap();
    let staged_id = || {
        db.query_row(
            "SELECT import_id FROM reliquary_capture_events WHERE event = ?1",
            [&event.turn],
            |row| row.get::<_, Option<String>>(0),
        )
        .unwrap()
    };
    capture::drain(&profile).unwrap();
    let import = staged_id().expect("durable Core import id");
    let staged_during_pause = owners
        .instance
        .native_import_status(owners.rel, &import)
        .unwrap()
        .unwrap();
    assert_ne!(
        staged_during_pause.state,
        reliquary_memory::NativeImportState::Completed,
        "pausing must block processing, not lose the staged turn"
    );
    super::control(home, "resume", None).unwrap();
    let request = event
        .retention
        .as_ref()
        .expect("a pending PHY retention request");
    let read_receipt = |scope: &super::profile::Scope| {
        scope
            .instance
            .memory_retention_status(scope.rel, request.request, None)
            .unwrap()
    };
    let first_receipt = read_receipt(&owners);
    assert!(
        matches!(&first_receipt,
            Some(reliquary_memory::MemoryRetentionStatus::Saved { memory }) if memory.owner == event.phy
        ),
        "{first_receipt:?}"
    );
    persistence
        .persist_agent_result("disposable-session", &first, Some("fixture"), Some("cli"))
        .unwrap();
    capture::drain(&profile).unwrap();
    assert_eq!(read_receipt(&owners), first_receipt);

    assert_eq!(
        owners
            .instance
            .native_import_status(owners.rel, &import)
            .unwrap()
            .unwrap()
            .state,
        reliquary_memory::NativeImportState::Completed
    );
    drop(owners);
    drop(profile);
    let profile = Profile::load_with_runtime(home, true, Some(runtime()))
        .unwrap()
        .unwrap();
    capture::drain(&profile).unwrap();
    assert_eq!(staged_id().as_deref(), Some(import.as_str()));
    let owners = profile.admit(&Caller::Local).unwrap();
    assert_eq!(event.rel, owners.rel.as_bytes());
    assert_eq!(event.phy, owners.phy.as_bytes());

    let second = agent
        .run_stream(vec![Message::user("A second synthetic turn.")], None, None)
        .await
        .unwrap();
    assert!(second.native_memory.is_some());
    for (count, expected) in [
        (2, Some("Remember that I prefer concise answers.")),
        (1, Some("a different user turn")),
        (1, None),
    ] {
        assert!(persistence
            .rewind_active_user_turns_matching_gateway("disposable-session", count, expected, 1)
            .unwrap()
            .is_none());
    }
    let rewind = || {
        persistence.rewind_active_user_turns_matching_gateway(
            "disposable-session",
            1,
            Some("Remember that I prefer concise answers."),
            1,
        )
    };
    db.execute_batch(
        "CREATE TRIGGER deny_reliquary_removal
         BEFORE INSERT ON reliquary_capture_events WHEN NEW.is_removal = 1
         BEGIN SELECT RAISE(ABORT, 'test outbox failure'); END;",
    )
    .unwrap();
    assert!(rewind()
        .unwrap_err()
        .to_string()
        .contains("test outbox failure"));
    let capture_terminal: bool = db
        .query_row(
            "SELECT terminal FROM reliquary_capture_events WHERE event = ?1",
            [&event.turn],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        !capture_terminal,
        "a failed withdrawal must roll back the outbox edit"
    );
    db.execute_batch("DROP TRIGGER deny_reliquary_removal;")
        .unwrap();
    let undo = rewind().unwrap();
    assert!(undo.is_some());
    capture::drain(&profile).unwrap();
    let (removed, applied): (bool, bool) = db
        .query_row(
            "SELECT
            (SELECT terminal FROM reliquary_capture_events WHERE event = ?1),
            EXISTS(SELECT 1 FROM reliquary_capture_events WHERE is_removal = 1 AND complete = 1)",
            [&event.turn],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert!(removed && applied);
}

#[tokio::test]
async fn native_reliquary_captures_only_finished_authorized_replies() {
    use super::turn::{admitted_run, selected};
    use hermes_core::AgentResult;

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    enroll(home, None, None).unwrap();
    for (caller, session, natural, interrupted, has_reply, expect_admission, expect_capture) in [
        (Caller::Ineligible, Some("normal"), true, false, true, false, false),
        (Caller::Local, None, true, false, true, false, false),
        (Caller::Local, Some("normal"), false, false, true, true, false),
        (Caller::Local, Some("normal"), true, true, true, true, false),
        (Caller::Local, Some("normal"), true, false, false, true, false),
        (Caller::Local, Some("normal"), true, false, true, true, true),
    ] {
        let result = admitted_run(
            home,
            session,
            caller,
            Some("original prompt".into()),
            (0, false),
            async {
                assert_eq!(selected(), expect_admission);
                let mut messages = vec![Message::user("normalized prompt")];
                if has_reply {
                    messages.push(Message::assistant("completed reply"));
                }
                Ok(AgentResult {
                    messages,
                    finished_naturally: natural,
                    interrupted,
                    ..Default::default()
                })
            },
        )
        .await
        .unwrap();
        assert_eq!(result.native_memory.is_some(), expect_capture);
        if let Some(capture) = result.native_memory {
            assert_eq!(capture.user_index, 0, "use the last real user turn after normalization");
        }
    }

    let marker = home.join(".memory_disabled");
    let result = admitted_run(
        home,
        Some("normal"),
        Caller::Local,
        Some("prompt".into()),
        (0, false),
        async {
            assert!(selected());
            std::fs::write(&marker, []).unwrap();
            Ok(AgentResult {
                messages: vec![Message::user("prompt"), Message::assistant("reply")],
                finished_naturally: true,
                ..Default::default()
            })
        },
    )
    .await
    .unwrap();
    assert!(result.native_memory.is_none());

    std::fs::remove_file(marker).unwrap();
    std::fs::write(home.join("reliquary.json"), b"invalid profile JSON").unwrap();
    let result = admitted_run(
        home,
        Some("normal"),
        Caller::Local,
        Some("prompt".into()),
        (0, false),
        async {
            assert!(!selected());
            Ok(AgentResult::default())
        },
    )
    .await
    .unwrap();
    assert!(result.native_memory.is_none());
}

#[test]
fn native_reliquary_does_not_treat_unreadable_profile_inputs_as_missing() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let profile_path = home.join("reliquary.json");
    std::fs::create_dir(&profile_path).unwrap();
    assert!(Profile::load(home, true).is_err());
    std::fs::remove_dir(&profile_path).unwrap();

    enroll(home, None, None).unwrap();
    assert!(super::archive(home, "fixture query")
        .unwrap_err()
        .to_string()
        .contains("configure the embedding route"));
    let switchboard_path = home.join("reliquary.cfg");
    std::fs::create_dir(&switchboard_path).unwrap();
    assert!(Profile::load(home, true).is_err());
}

#[test]
fn native_reliquary_operator_archive_search_respects_disabled_marker() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let rel = home.join("fixture.rel");
    let phy = home.join("fixture.phy");
    std::fs::write(&rel, include_bytes!("fixtures/context.rel")).unwrap();
    std::fs::write(&phy, include_bytes!("fixtures/context.phy")).unwrap();
    enroll(home, Some(rel), Some(phy)).unwrap();
    let runtime = runtime();
    let profile = Profile::load_with_runtime(home, true, Some(runtime.clone()))
        .unwrap()
        .unwrap();
    let owner = profile.admit(&Caller::Local).unwrap();
    owner
        .instance
        .publish_archive_lexical_indexes(owner.rel)
        .unwrap();
    assert!(owner
        .instance
        .publish_archive_vectors(owner.rel, &runtime, None)
        .unwrap()
        .is_some());
    let response = super::archive(home, "Quasar launch").unwrap();
    assert!(
        response["hits"].as_array().unwrap().iter().any(|hit| {
            hit["conversation_id"] == "history"
                && hit["start_node_id"]
                    .as_str()
                    .is_some_and(|node| node.starts_with("source-"))
                && hit["fragment_id"]
                    .as_str()
                    .is_some_and(|digest| digest.len() == 64)
        }),
        "Archive search result: {response}"
    );
    assert!(!super::archive_tree(home).unwrap()["items"]
        .as_array()
        .unwrap()
        .is_empty());
    assert!(super::archive(home, " ").is_err());
    assert!(super::control(home, "retry", None)
        .unwrap_err()
        .to_string()
        .contains("provide a retry target"));
    assert!(super::control(home, "retry", Some("invalid JSON")).is_err());

    std::fs::write(home.join(".memory_disabled"), []).unwrap();
    assert!(super::archive(home, "Quasar launch")
        .unwrap_err()
        .to_string()
        .contains("Archive access is unavailable"));
    assert!(super::archive_tree(home)
        .unwrap_err()
        .to_string()
        .contains("Archive access is unavailable"));
}

#[test]
fn native_reliquary_related_rel_is_read_only_and_deduplicated() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("profile");
    let other = dir.path().join("related");
    enroll(&home, None, None).unwrap();
    enroll(&other, None, None).unwrap();
    let settings = home.join("reliquary.json");
    let parse = |path| serde_json::from_slice::<Value>(&std::fs::read(path).unwrap()).unwrap();
    let mut config = parse(settings.clone());
    let related = parse(other.join("reliquary.json"));
    config["local"]["related_rels"] = json!([
        related["local"]["rel"],
        related["local"]["rel"],
        config["local"]["rel"]
    ]);
    config
        .as_object_mut()
        .unwrap()
        .remove("memory_context_enabled");
    std::fs::write(&settings, config.to_string()).unwrap();
    std::fs::write(
        home.join("reliquary.cfg"),
        b"not a valid Switchboard profile",
    )
    .unwrap();
    {
        let profile = Profile::load(&home, true).unwrap().unwrap();
        assert!(profile.settings.memory_context_enabled);
        assert!(profile.runtime.is_none());
        let admitted = profile.admit(&Caller::Local).unwrap();
        assert_eq!(admitted.related.len(), 1);
        let related_id = admitted.related[0];
        assert_ne!(related_id, admitted.rel);
        assert!(admitted.rel_labels.contains_key(&related_id));
        assert!(admitted
            .instance
            .current_archive_vector_generations(related_id)
            .is_ok());
        assert_eq!(
            admitted
                .instance
                .publish_archive_lexical_indexes(related_id)
                .unwrap_err()
                .kind(),
            reliquary_memory::ProductErrorKind::Unauthorized
        );
    }
    config["local"]["related_rels"] = json!([config["local"]["phy"]]);
    std::fs::write(&settings, config.to_string()).unwrap();
    assert!(
        matches!(Profile::load(&home, true), Err(error) if error.to_string().contains("related owner must be a REL"))
    );
}

use reliquary_memory::{
    ConfiguredRuntime, EmbeddingEndpoint, EmbeddingEndpointError, EmbeddingNormalization,
    GeneralEndpoint, GeneralEndpointError, HostedEmbeddingInputSemantics, HostedInferenceIdentity,
    SwitchboardEmbeddingMode,
};

#[derive(Default)]
struct CoreScript {
    retained_node: Mutex<Option<String>>,
}

impl GeneralEndpoint for CoreScript {
    fn model(&self) -> &str {
        "scripted-core"
    }

    fn complete_json(
        &self,
        _: &str,
        text: &str,
        stage: &str,
        schema: &Value,
    ) -> Result<Value, GeneralEndpointError> {
        let input: Value = serde_json::from_str(text).unwrap();
        let response = match stage {
            "insomnia_authority_disposition_ledger" => {
                let source = input["explicit_retention"]["source_node_id"]
                    .as_str()
                    .map(str::to_owned);
                if let Some(node) = &source {
                    *self.retained_node.lock().unwrap() = Some(node.clone());
                }
                let turns = schema["properties"]["turns"]["required"]
                    .as_array()
                    .unwrap();
                let entries: serde_json::Map<_, _> = turns
                    .iter()
                    .map(|id| {
                        let id = id.as_str().unwrap();
                        let row = if Some(id) == source.as_deref() {
                            json!([{
                                "disposition": "retain", "authority_kind": "retention",
                                "category": "preference", "type": "communication",
                                "lifecycle": "current", "proposition": "I prefer concise answers.",
                                "authority_source_node_id": "", "grounding_source_node_id": "",
                                "reason": "explicit user request"
                            }])
                        } else {
                            json!([{
                                "disposition": "omit", "authority_kind": "none", "category": "none",
                                "type": "none", "lifecycle": "none", "proposition": "",
                                "authority_source_node_id": "", "grounding_source_node_id": "",
                                "reason": "ordinary synthetic exchange"
                            }])
                        };
                        (id.to_owned(), row)
                    })
                    .collect();
                json!({"turns": entries, "evidence_requests": []})
            }
            "insomnia_memory_ownership" => json!({"ownership": {"g000":"user"}}),
            "insomnia_memory_wording" => json!({"candidates": [{
                "authority_kind": "retention", "category": "preference", "memory_type": "communication",
                "temporal_status": "current", "ownership": "user", "title": "Concise answers",
                "content": "The user prefers concise answers.",
                "source_node_id": self.retained_node.lock().unwrap().clone().unwrap(),
                "source_quote": "Remember that I prefer concise answers.",
                "authority_source": null, "grounding_source": null, "routing_mentions": [],
            }]}),
            "insomnia_memory_entity_mentions" => {
                let rows: serde_json::Map<_, _> = schema["properties"]["memories"]["required"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|key| {
                        (
                            key.as_str().unwrap().to_owned(),
                            json!({"entity_mentions":[]}),
                        )
                    })
                    .collect();
                json!({"memories":rows})
            }
            "decision_response" => {
                let choices = input["state"]["candidates"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                json!({"version": 1, "approved": choices.iter().map(|c| &c["memory"]).collect::<Vec<_>>()})
            }
            "memory_context_step" | "memory_context_response" => {
                let rows = input["lookups"].as_array().unwrap();
                if rows.is_empty() {
                    json!({"action": "look_up", "lookups": [
                        {"tool": "search_memories", "value": "Quasar packet flag", "time_basis": null}
                    ], "memories": [], "gaps": [], "check_current": false})
                } else {
                    let ids: Vec<_> = rows
                        .iter()
                        .filter_map(|row| row["evidence"].as_array())
                        .flatten()
                        .filter(|row| row["kind"] == "memory")
                        .map(|row| row["reference"].clone())
                        .collect();
                    assert!(!ids.is_empty(), "scripted Context received no Memories");
                    if stage == "memory_context_response" {
                        json!({
                            "claims": [{"text": "Quasar sets the outbound packet flag.", "references": ids}],
                            "gaps": [], "follow_up": []
                        })
                    } else {
                        json!({"action": "declare", "lookups": [], "memories": ids,
                            "gaps": [], "check_current": false})
                    }
                }
            }
            _ => {
                return Err(GeneralEndpointError::InvalidResponse(
                    "unexpected scripted phase",
                ))
            }
        };
        Ok(response)
    }
}

impl EmbeddingEndpoint for CoreScript {
    fn model(&self) -> Option<&str> {
        Some("scripted-embedding")
    }
    fn dimensions(&self) -> u32 {
        2
    }
    fn normalization(&self) -> EmbeddingNormalization {
        EmbeddingNormalization::L2
    }
    fn supports_bounded_embedding(&self) -> bool {
        true
    }

    fn embed(
        &self,
        _: SwitchboardEmbeddingMode,
        texts: &[String],
    ) -> Result<Vec<Vec<f32>>, EmbeddingEndpointError> {
        Ok(vec![vec![1.0, 0.0]; texts.len()])
    }

    fn embed_bounded(
        &self,
        mode: SwitchboardEmbeddingMode,
        texts: &[String],
        max_bytes: usize,
    ) -> Result<Vec<Vec<f32>>, EmbeddingEndpointError> {
        assert!(texts.len() <= max_bytes / (2 * std::mem::size_of::<f32>()));
        self.embed(mode, texts)
    }
}

pub(super) fn runtime() -> Arc<ConfiguredRuntime> {
    let endpoint = Arc::new(CoreScript::default());
    Arc::new(
        ConfiguredRuntime::hosted(
            endpoint.clone(),
            endpoint,
            HostedInferenceIdentity::new(
                "fixture",
                "scripted-core",
                "fixture",
                "scripted-embedding",
                2,
                HostedEmbeddingInputSemantics::Shared,
                EmbeddingNormalization::L2,
            )
            .unwrap(),
        )
        .unwrap(),
    )
}

#[tokio::test]
async fn native_reliquary_projects_only_current_turn_context_to_the_model() {
    check_delivery("memory_context_retrieval", true, false).await;
    check_delivery("memory_context_retrieval", true, true).await;
}

#[tokio::test]
async fn native_reliquary_direct_recall_confirms_the_scoped_result() {
    check_delivery("memory_recall", false, false).await;
}

async fn check_delivery(tool: &'static str, context: bool, streaming: bool) {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let rel = home.join("fixture.rel");
    let phy = home.join("fixture.phy");
    std::fs::write(&rel, include_bytes!("fixtures/context.rel")).unwrap();
    std::fs::write(&phy, include_bytes!("fixtures/context.phy")).unwrap();
    enroll(home, Some(rel), Some(phy)).unwrap();
    let registry = home.join("reliquary.json");
    let mut saved: Value = serde_json::from_slice(&std::fs::read(&registry).unwrap()).unwrap();
    saved["memory_context_enabled"] = json!(context);
    std::fs::write(registry, serde_json::to_vec(&saved).unwrap()).unwrap();
    let profile = Profile::load_with_runtime(home, true, Some(runtime()))
        .unwrap()
        .unwrap();
    let provider = Arc::new(ScriptedChat {
        first_tool: Some(tool),
        ..Default::default()
    });
    let agent = AgentLoop::new(
        AgentConfig {
            hermes_home: Some(home.to_string_lossy().into_owned()),
            session_id: Some("context-session".into()),
            model: "fixture".into(),
            skip_context_files: true,
            ..Default::default()
        },
        Arc::new(ToolRegistry::new()),
        provider.clone(),
    )
    .with_native_reliquary_caller(Caller::Local);
    let messages = vec![Message::user("Which bit does Quasar set?")];
    let result = if streaming {
        agent.run_stream(messages, None, None).await.unwrap()
    } else {
        agent.run(messages, None).await.unwrap()
    };
    assert!(result.finished_naturally);
    {
        let requests = provider.requests.lock().unwrap();
        assert!(!requests[0].1.iter().any(|tool| tool.name == "archive_read"));
        assert_eq!(
            requests[1].1.iter().any(|tool| tool.name == "archive_read"),
            context,
            "{:?}",
            requests[1]
                .0
                .iter()
                .filter(|message| message.role == hermes_core::MessageRole::Tool)
                .map(|message| &message.content)
                .collect::<Vec<_>>()
        );
        assert!(
            requests[1].0.iter().any(|message| {
                message.role == hermes_core::MessageRole::Tool
                    && message.content.as_deref().is_some_and(|text| {
                        text.contains("outbound packet flag") || text.contains("packet bit")
                    })
            }),
            "{:?}",
            requests[1]
                .0
                .iter()
                .filter(|message| message.role == hermes_core::MessageRole::Tool)
                .map(|message| &message.content)
                .collect::<Vec<_>>()
        );
    }
    let db = capture::connection(home).unwrap();
    assert_eq!(
        db.query_row(
            "SELECT COUNT(*) FROM reliquary_model_receipts WHERE received = 1 AND applied = 1",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap(),
        1
    );
    drop(profile);
}
