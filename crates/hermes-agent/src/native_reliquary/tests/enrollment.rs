use super::*;

#[tokio::test]
async fn native_reliquary_ineligible_turn_respects_the_normal_tool_registry() {
    check_ineligible_recall(
        ToolRegistry::new(),
        false,
        "Tool 'memory_recall' does not exist.",
    )
    .await;
    let mut registry = ToolRegistry::new();
    registry.register(
        "memory_recall",
        ToolSchema::new(
            "memory_recall",
            "Local lookup",
            hermes_core::JsonSchema::new("object"),
        ),
        Arc::new(|args| Ok(format!("Local lookup: {}", args["question"]))),
    );
    check_ineligible_recall(registry, true, "Local lookup: \"Quasar packet flag\"").await;
}

async fn check_ineligible_recall(registry: ToolRegistry, advertised: bool, expected: &str) {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    enroll(home, None, None).unwrap();
    let provider = Arc::new(ScriptedChat {
        first_tool: Some("memory_recall"),
        ..Default::default()
    });
    let config = AgentConfig {
        hermes_home: Some(home.to_string_lossy().into_owned()),
        session_id: Some("ineligible".into()),
        model: "fixture".into(),
        skip_context_files: true,
        ..Default::default()
    };
    let agent = AgentLoop::new(config, Arc::new(registry), provider.clone())
        .with_native_reliquary_caller(Caller::Ineligible);
    let result = agent
        .run(vec![Message::user("Recall a flag")], None)
        .await
        .unwrap();
    assert!(result.native_memory.is_none());
    let requests = provider.requests.lock().unwrap();
    assert_eq!(
        requests[0]
            .1
            .iter()
            .any(|tool| tool.name == "memory_recall"),
        advertised
    );
    let response = requests[1]
        .0
        .iter()
        .find(|message| message.tool_call_id.as_deref() == Some("fixture-context"))
        .and_then(|message| message.content.as_deref())
        .expect("the provider must receive the tool outcome");
    assert!(response.contains(expected), "{response}");
}

#[test]
fn native_reliquary_remount_waits_for_the_last_owner_to_close() {
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().to_owned();
    enroll(&home, None, None).unwrap();
    let profile = Profile::load(&home, true).unwrap().unwrap();
    assert!(profile.admit(&Caller::Ineligible).is_none());
    // The last Arc can no longer be upgraded, but its fields still hold the leases.
    let closing = Arc::into_inner(profile).unwrap();
    let (send, recv) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        let opened = Profile::load(&home, true).map(|next| next.is_some());
        send.send(opened).unwrap();
    });
    let early = recv.recv_timeout(Duration::from_millis(200));
    drop(closing);
    assert!(matches!(early, Err(RecvTimeoutError::Timeout)), "{early:?}");
    assert!(recv.recv_timeout(Duration::from_secs(10)).unwrap().unwrap());
    reader.join().unwrap();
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
    assert!(!super::super::enabled_at(&home));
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
    assert!(super::super::selected_at(&home, &Caller::Local));
    assert!(!super::super::selected_at(&home, &Caller::Ineligible));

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

    let mut shared_owner = config.clone();
    shared_owner["local"]["phy"] = config["local"]["rel"].clone();
    std::fs::write(&settings, shared_owner.to_string()).unwrap();
    assert!(matches!(
        Profile::load(&home, true),
        Err(error) if error.to_string().contains("separate owner files")
    ));

    config["version"] = json!(0);
    std::fs::write(&settings, config.to_string()).unwrap();
    assert!(!super::super::enabled_at(&home));
    assert!(Profile::load(&home, true).is_err());
}

#[test]
fn native_reliquary_operator_controls_require_enrollment_and_review() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    assert!(super::super::status(home).unwrap().is_none());
    assert!(super::super::archive_tree(home)
        .unwrap_err()
        .to_string()
        .contains("enroll"));
    enroll(home, None, None).unwrap();
    assert_eq!(
        super::super::status(home).unwrap().unwrap()["provider"],
        "reliquary"
    );
    assert!(super::super::archive(home, "fixture")
        .unwrap_err()
        .to_string()
        .contains("configure the embedding route"));
    assert_eq!(
        super::super::archive_tree(home).unwrap()["items"],
        json!([])
    );
    assert!(super::super::control(home, "retry", None)
        .unwrap_err()
        .to_string()
        .contains("retry target"));
    assert!(super::super::control(home, "retry", Some("not json")).is_err());
    assert!(super::super::control(home, "unknown", None)
        .unwrap_err()
        .to_string()
        .contains("unknown"));
    super::super::control(home, "pause", None).unwrap();
    super::super::control(home, "resume", None).unwrap();

    assert!(super::super::identity(home, None, false)
        .unwrap_err()
        .to_string()
        .contains("enable Ego"));
    let settings = home.join("reliquary.json");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&settings).unwrap()).unwrap();
    config["ego_enabled"] = json!(true);
    std::fs::write(&settings, serde_json::to_vec(&config).unwrap()).unwrap();
    assert!(
        super::super::identity(home, None, false).unwrap()["identities"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    let draft = home.join("identity-draft.json");
    let write_draft = |value: Value| std::fs::write(&draft, value.to_string()).unwrap();
    write_draft(json!({"name": " ", "text": "Fixture"}));
    assert!(super::super::identity(home, Some(&draft), true)
        .unwrap_err()
        .to_string()
        .contains("name and text"));

    write_draft(json!({"name": "Fixture", "text": "A test identity.", "select": true}));
    assert_eq!(
        super::super::identity(home, Some(&draft), false).unwrap()["status"],
        "awaiting_approval"
    );
    let identity = super::super::identity(home, Some(&draft), true).unwrap();
    assert_eq!(identity["name"], "Fixture");
    write_draft(json!({"id": identity["id"], "name": "Revised", "text": "Updated fixture."}));
    assert!(super::super::identity(home, Some(&draft), true)
        .unwrap_err()
        .to_string()
        .contains("revision"));

    write_draft(json!({
        "id": identity["id"],
        "revision": identity["revision"],
        "name": "Revised",
        "text": "Updated fixture."
    }));
    let updated = super::super::identity(home, Some(&draft), true).unwrap();
    assert_eq!(updated["id"], identity["id"]);
    assert_eq!(updated["name"], "Revised");
}
