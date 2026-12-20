use super::*;

#[test]
fn native_reliquary_does_not_treat_unreadable_profile_inputs_as_missing() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let profile_path = home.join("reliquary.json");
    std::fs::create_dir(&profile_path).unwrap();
    assert!(Profile::load(home, true).is_err());
    std::fs::remove_dir(&profile_path).unwrap();

    enroll(home, None, None).unwrap();
    assert!(super::super::archive(home, "fixture query")
        .unwrap_err()
        .to_string()
        .contains("configure the embedding route"));
    let switchboard_path = home.join("reliquary.cfg");
    std::fs::create_dir(&switchboard_path).unwrap();
    assert!(Profile::load(home, true).is_err());
}

#[test]
fn native_reliquary_blank_switchboard_loads_without_model_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    enroll(home, None, None).unwrap();
    reliquary_memory::ReliquaryConfig::new_blank(home.join("reliquary.cfg"))
        .save()
        .unwrap();
    let profile = Profile::load(home, true).unwrap().unwrap();
    assert!(profile.runtime.is_some());
    assert!(super::super::archive(home, "fixture").is_err());
}

#[test]
fn native_reliquary_operator_archive_search_respects_disabled_marker() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let rel = home.join("fixture.rel");
    let phy = home.join("fixture.phy");
    std::fs::write(&rel, include_bytes!("../fixtures/context.rel")).unwrap();
    std::fs::write(&phy, include_bytes!("../fixtures/context.phy")).unwrap();
    enroll(home, Some(rel), Some(phy)).unwrap();
    let endpoint = Arc::new(CoreScript::default());
    let runtime = scripted_runtime(endpoint.clone());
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
    let response = super::super::archive(home, "Quasar launch").unwrap();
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
    assert!(!super::super::archive_tree(home).unwrap()["items"]
        .as_array()
        .unwrap()
        .is_empty());
    assert!(super::super::archive(home, " ").is_err());
    assert!(super::super::control(home, "retry", None)
        .unwrap_err()
        .to_string()
        .contains("provide a retry target"));
    assert!(super::super::control(home, "retry", Some("invalid JSON")).is_err());

    *endpoint.disable_on_embed.lock().unwrap() = Some(home.join(".memory_disabled"));
    let revoked = super::super::archive(home, "Quasar packet flag").unwrap_err();
    assert!(
        revoked.to_string().contains("Archive authority changed"),
        "{revoked}"
    );
    assert!(super::super::archive(home, "Quasar launch")
        .unwrap_err()
        .to_string()
        .contains("Archive access is unavailable"));
    assert!(super::super::archive_tree(home)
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
