#[test]
fn composer_drafts_keep_unreadable_or_invalid_data() {
    let tmp = tempfile::tempdir().unwrap();
    let app = build_minimal_test_app_with_state_root(tmp.path().to_path_buf());
    let drafts = app.composer_drafts_path();

    let invalid_utf8 = [0xff];
    std::fs::write(&drafts, invalid_utf8).unwrap();
    assert!(matches!(
        app.load_current_composer_draft(),
        Err(AgentError::Io(message)) if message.contains("Failed to read composer drafts")
    ));
    assert!(app.persist_current_composer_draft("replacement").is_err());
    assert_eq!(std::fs::read(&drafts).unwrap(), invalid_utf8);

    let truncated_json = b"{";
    std::fs::write(&drafts, truncated_json).unwrap();
    assert!(matches!(
        app.load_current_composer_draft(),
        Err(AgentError::Config(message)) if message.contains("Failed to parse composer drafts")
    ));
    assert!(app.clear_current_composer_draft().is_err());
    assert_eq!(std::fs::read(&drafts).unwrap(), truncated_json.as_slice());
}

#[test]
fn composer_drafts_keep_unsent_text_before_session_creation() {
    let tmp = tempfile::tempdir().unwrap();
    let mut app = build_minimal_test_app_with_state_root(tmp.path().to_path_buf());
    app.session_id = " ".into();
    let drafts = app.composer_drafts_path();
    app.clear_current_composer_draft().unwrap();
    assert!(!drafts.exists());

    app.persist_current_composer_draft("unsent text").unwrap();
    app.session_id.clear();
    assert_eq!(
        app.load_current_composer_draft().unwrap().as_deref(),
        Some("unsent text")
    );
    app.clear_current_composer_draft().unwrap();
    assert!(!drafts.exists());
}

#[test]
fn composer_draft_writes_report_obstructions_and_preserve_existing_data() {
    let tmp = tempfile::tempdir().unwrap();
    let mut app = build_minimal_test_app_with_state_root(tmp.path().to_path_buf());
    let drafts = app.composer_drafts_path();
    std::fs::create_dir(&drafts).unwrap();
    let existing = drafts.join("existing.txt");
    std::fs::write(&existing, b"existing text").unwrap();
    let pending = ComposerDraftStore {
        version: 1,
        drafts: vec![ComposerDraftRecord {
            session_id: app.session_id.clone(),
            text: "unsent text".into(),
            updated_at: hermes_core::time::now_rfc3339(),
        }],
    };

    assert!(matches!(
        app.write_composer_draft_store(&pending),
        Err(AgentError::Io(message)) if message.contains("Failed to write composer drafts")
    ));
    assert!(matches!(
        app.write_composer_draft_store(&ComposerDraftStore::default()),
        Err(AgentError::Io(message)) if message.contains("Failed to remove composer drafts")
    ));
    app.state_root = existing.clone();
    assert!(matches!(
        app.write_composer_draft_store(&pending),
        Err(AgentError::Io(message)) if message.contains("Failed to create composer draft dir")
    ));
    assert_eq!(std::fs::read(existing).unwrap(), b"existing text");
}
