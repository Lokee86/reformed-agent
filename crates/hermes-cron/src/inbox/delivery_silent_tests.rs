use super::*;

fn direct_req(
    job_id: &str,
    run_id: &str,
    kind: InboxItemKind,
    output: &str,
) -> InboxDeliveryRequest {
    InboxDeliveryRequest {
        job_id: job_id.into(),
        job_name: Some("monitor".into()),
        run_id: run_id.into(),
        session_id: None,
        kind,
        output: output.into(),
    }
}

fn seed_pending(
    store: &mut CronInboxStore,
    scope: &InboxOwnerScope,
    run_id: &str,
    kind: InboxItemKind,
    output: &str,
) -> InboxItem {
    store
        .begin_pending_publication(scope, &direct_req("job-s", run_id, kind, output))
        .unwrap()
}

fn publish_counted(
    cfg: &InboxDeliveryConfig,
    owner: Option<&CronJobOwner>,
    deliver: &DeliverConfig,
    req: &InboxDeliveryRequest,
    acks: &AtomicUsize,
) -> Result<Option<InboxItem>, CronError> {
    publish_inbox_delivery_with_ack(cfg, owner, deliver, req, |_| {
        acks.fetch_add(1, Ordering::SeqCst);
        Ok(())
    })
}

#[test]
fn publish_inbox_delivery_validates_inputs_before_silent_suppression() {
    let dir = tempdir().unwrap();
    let cfg = inbox_config_in(dir.path(), "prof-val", InboxLimits::default());
    let bad_prof = inbox_config_in(dir.path(), "bad:prof", InboxLimits::default());
    let owner = tg_owner("chat-v", "user-v");
    let acks = AtomicUsize::new(0);
    let silent = direct_req("job-1", "run-1", InboxItemKind::Result, "[SILENT]");
    let local = DeliverConfig {
        target: DeliverTarget::Local,
        platform: None,
    };
    let overridden = DeliverConfig {
        target: DeliverTarget::Inbox,
        platform: Some("victim".into()),
    };
    let cases = [
        (&cfg, Some(&owner), &local, silent.clone()),
        (&cfg, None, &inbox_deliver(), silent.clone()),
        (&cfg, Some(&owner), &overridden, silent.clone()),
        (&bad_prof, Some(&owner), &inbox_deliver(), silent),
        (
            &cfg,
            Some(&owner),
            &inbox_deliver(),
            direct_req("  ", "run-1", InboxItemKind::Result, "[SILENT]"),
        ),
        (
            &cfg,
            Some(&owner),
            &inbox_deliver(),
            direct_req("job-1", "\t ", InboxItemKind::Result, ""),
        ),
    ];
    for (c, o, d, r) in cases {
        let err = publish_counted(c, o, d, &r, &acks).unwrap_err();
        assert!(matches!(err, CronError::InvalidJob(_)));
    }
    assert_eq!(acks.load(Ordering::SeqCst), 0);
    assert!(!cfg.db_path.exists());
}

#[test]
fn publish_inbox_delivery_suppresses_silent_and_empty_results_without_storage() {
    let dir = tempdir().unwrap();
    let limits = InboxLimits {
        max_output_bytes: 32,
        ..InboxLimits::default()
    };
    let cfg = inbox_config_in(dir.path(), "prof-sup", limits);
    let zero_limits = InboxLimits {
        max_rows_per_owner: 0,
        ..InboxLimits::default()
    };
    let zero_cfg = inbox_config_in(dir.path(), "prof-zero", zero_limits);
    let owner = tg_owner("chat-s", "user-s");
    let acks = AtomicUsize::new(0);
    let oversized = format!("{}\n[SILENT]", "x".repeat(64));
    let samples = [
        "[SILENT]",
        "[SILENT] no-op",
        " [SILENT]\tquiet\r\n\r\n",
        "Checked inbox.\n[SILENT]",
        "Checked inbox.\r\n  [SILENT]  \r\n",
        "",
        "   \t\r\n ",
        oversized.as_str(),
    ];
    for (idx, body) in samples.iter().enumerate() {
        let req = direct_req("job-s", &format!("run-{idx}"), InboxItemKind::Result, body);
        let res = publish_counted(&cfg, Some(&owner), &inbox_deliver(), &req, &acks).unwrap();
        assert!(res.is_none(), "expected suppression for {body:?}");
    }
    let zero_req = direct_req("job-z", "run-z", InboxItemKind::Result, "[SILENT] no-op");
    let zero_res = publish_inbox_delivery(&zero_cfg, Some(&owner), &inbox_deliver(), &zero_req);
    assert!(zero_res.unwrap().is_none());
    assert_eq!(acks.load(Ordering::SeqCst), 0);
    assert!(!cfg.db_path.exists());
}

#[test]
fn publish_inbox_delivery_preserves_non_silent_result_variants() {
    let dir = tempdir().unwrap();
    let cfg = inbox_config_in(dir.path(), "prof-aud", InboxLimits::default());
    let owner = tg_owner("chat-a", "user-a");
    let acks = AtomicUsize::new(0);
    let bodies = [
        "[SILENT] token note\nReal alert",
        "[SILENT]\nActual alert body",
        "Line 1\n[SILENT]\nLine 3",
        "[silent]",
        "[Silent] no-op",
        "[SILENT].",
        "\"[SILENT]\"",
        "`[SILENT]`",
        "Status: [SILENT]",
        "Checked.\n[SILENT] extra",
    ];
    for (idx, body) in bodies.iter().enumerate() {
        let req = direct_req("job-a", &format!("run-{idx}"), InboxItemKind::Result, body);
        let item = publish_counted(&cfg, Some(&owner), &inbox_deliver(), &req, &acks)
            .unwrap()
            .expect("audible result must publish");
        assert_eq!(item.status, PublicationStatus::Published);
    }
    assert_eq!(acks.load(Ordering::SeqCst), bodies.len());
    let store = CronInboxStore::open(&cfg.db_path, cfg.limits).unwrap();
    let scope = InboxOwnerScope::from_validated_owner("prof-aud", &owner).unwrap();
    assert_eq!(store.unread_count_for_owner(&scope).unwrap(), bodies.len());
}

#[tokio::test]
async fn publish_inbox_delivery_and_runner_never_suppress_errors() {
    let dir = tempdir().unwrap();
    let cfg = inbox_config_in(dir.path(), "prof-err", InboxLimits::default());
    let owner = tg_owner("chat-e", "user-e");
    let acks = AtomicUsize::new(0);
    let bodies = ["[SILENT]", "Cron job failed:\n[SILENT]", "   "];
    for (idx, body) in bodies.iter().enumerate() {
        let req = direct_req("job-e", &format!("err-{idx}"), InboxItemKind::Error, body);
        let item = publish_counted(&cfg, Some(&owner), &inbox_deliver(), &req, &acks)
            .unwrap()
            .expect("error payload must never be suppressed");
        assert_eq!(item.kind, InboxItemKind::Error);
    }
    let (runner, runner_acks) = counted_inbox_runner(&cfg);
    let job = CronJob::new("0 9 * * *", "check").with_owner(owner.clone());
    runner
        .deliver_error(
            &job,
            "err-runner",
            "[SILENT]",
            &inbox_deliver(),
            Some(&owner),
        )
        .await
        .unwrap();
    assert_eq!(acks.load(Ordering::SeqCst), bodies.len());
    assert_eq!(runner_acks.load(Ordering::SeqCst), 1);
    let store = CronInboxStore::open(&cfg.db_path, cfg.limits).unwrap();
    let scope = InboxOwnerScope::from_validated_owner("prof-err", &owner).unwrap();
    assert_eq!(
        store.unread_count_for_owner(&scope).unwrap(),
        bodies.len() + 1
    );
}

#[test]
fn replay_for_owner_discards_silent_pending_rows_and_reclaims_quota() {
    let dir = tempdir().unwrap();
    let limits = InboxLimits {
        max_rows_per_owner: 1,
        max_rows_per_profile: 3,
        ..InboxLimits::default()
    };
    let cfg = inbox_config_in(dir.path(), "prof-rep", limits);
    let (alice, bob) = (tg_owner("c-a", "alice"), tg_owner("c-b", "bob"));
    let a_scope = InboxOwnerScope::from_validated_owner("prof-rep", &alice).unwrap();
    let b_scope = InboxOwnerScope::from_validated_owner("prof-rep", &bob).unwrap();
    {
        let mut store = CronInboxStore::open(&cfg.db_path, limits).unwrap();
        let res = InboxItemKind::Result;
        seed_pending(&mut store, &a_scope, "r-a", res, "Checked.\r\n[SILENT]\r\n");
        seed_pending(&mut store, &b_scope, "r-b", res, "[SILENT] no-op");
    }
    let acks = AtomicUsize::new(0);
    let replayed = replay_pending_inbox_publications(&cfg, Some(&alice), |_| {
        acks.fetch_add(1, Ordering::SeqCst);
        Ok(())
    })
    .unwrap();
    assert!(replayed.is_empty() && acks.load(Ordering::SeqCst) == 0);

    let real = direct_req("j-a", "r-real", InboxItemKind::Result, "real alert");
    let item = publish_inbox_delivery(&cfg, Some(&alice), &inbox_deliver(), &real)
        .unwrap()
        .expect("reclaimed quota allows new delivery");
    assert_eq!(item.output, "real alert");

    let store = CronInboxStore::open(&cfg.db_path, limits).unwrap();
    let a_pending = store.pending_publications_for_owner(&a_scope).unwrap();
    let b_pending = store.pending_publications_for_owner(&b_scope).unwrap();
    assert!(a_pending.is_empty() && b_pending.len() == 1);
    assert_eq!(store.unread_count_for_owner(&a_scope).unwrap(), 1);
}

#[test]
fn delete_pending_by_id_enforces_owner_profile_and_status_guards() {
    let dir = tempdir().unwrap();
    let cfg = inbox_config_in(dir.path(), "prof-a", InboxLimits::default());
    let (alice, bob) = (tg_owner("c-a", "alice"), tg_owner("c-b", "bob"));
    let scope_a = InboxOwnerScope::from_validated_owner("prof-a", &alice).unwrap();
    let scope_bob = InboxOwnerScope::from_validated_owner("prof-a", &bob).unwrap();
    let scope_b = InboxOwnerScope::from_validated_owner("prof-b", &alice).unwrap();
    let mut store = CronInboxStore::open(&cfg.db_path, cfg.limits).unwrap();
    let pub_req = direct_req("j", "r-pub", InboxItemKind::Result, "kept");
    let published = store.record_delivery(&scope_a, &pub_req).unwrap();
    let pending = seed_pending(
        &mut store,
        &scope_a,
        "r-sil",
        InboxItemKind::Result,
        "[SILENT]",
    );

    assert!(!store.delete_pending_by_id(&scope_bob, &pending.id).unwrap());
    assert!(!store.delete_pending_by_id(&scope_b, &pending.id).unwrap());
    assert!(!store.delete_pending_by_id(&scope_a, &published.id).unwrap());
    assert!(!store.delete_pending_by_id(&scope_a, "missing-id").unwrap());
    assert!(store.delete_pending_by_id(&scope_a, &pending.id).unwrap());
    assert!(!store.delete_pending_by_id(&scope_a, &pending.id).unwrap());
    assert_eq!(store.list_for_owner(&scope_a, 10).unwrap().len(), 1);
}

#[test]
fn replay_for_profile_discards_silent_pending_and_publishes_audible_and_errors() {
    let dir = tempdir().unwrap();
    let cfg_a = inbox_config_in(dir.path(), "prof-a", InboxLimits::default());
    let alice = tg_owner("c-a", "alice");
    let scope_a = InboxOwnerScope::from_validated_owner("prof-a", &alice).unwrap();
    let scope_b = InboxOwnerScope::from_validated_owner("prof-b", &alice).unwrap();
    {
        let mut store = CronInboxStore::open(&cfg_a.db_path, cfg_a.limits).unwrap();
        let res = InboxItemKind::Result;
        seed_pending(&mut store, &scope_a, "r-sil", res, "[SILENT]");
        seed_pending(&mut store, &scope_a, "r-emp", res, " \t\n");
        seed_pending(&mut store, &scope_a, "r-ok", res, "alert");
        seed_pending(
            &mut store,
            &scope_a,
            "r-err",
            InboxItemKind::Error,
            "Cron job failed:\n[SILENT]",
        );
        seed_pending(&mut store, &scope_b, "r-b", res, "[SILENT]");
    }
    let acks = AtomicUsize::new(0);
    let committed = replay_pending_inbox_publications_for_profile(&cfg_a, |item| {
        acks.fetch_add(1, Ordering::SeqCst);
        ok_ack(item)
    })
    .unwrap();
    assert_eq!((committed.len(), acks.load(Ordering::SeqCst)), (2, 2));
    let store = CronInboxStore::open(&cfg_a.db_path, cfg_a.limits).unwrap();
    assert!(store
        .pending_publications_for_owner(&scope_a)
        .unwrap()
        .is_empty());
    assert_eq!(store.list_for_owner(&scope_a, 10).unwrap().len(), 2);
    assert_eq!(store.unread_count_for_owner(&scope_a).unwrap(), 2);
    assert_eq!(
        store
            .pending_publications_for_owner(&scope_b)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn runner_startup_replay_discards_legacy_silent_pending_without_ack() {
    let dir = tempdir().unwrap();
    let cfg = inbox_config_in(dir.path(), "prof-boot", InboxLimits::default());
    let owner = tg_owner("c-boot", "u-boot");
    let scope = InboxOwnerScope::from_validated_owner("prof-boot", &owner).unwrap();
    {
        let mut store = CronInboxStore::open(&cfg.db_path, cfg.limits).unwrap();
        let res = InboxItemKind::Result;
        seed_pending(&mut store, &scope, "r-sil", res, "[SILENT] no-op");
        seed_pending(&mut store, &scope, "r-ok", res, "startup alert");
    }
    let (runner, acks) = counted_inbox_runner(&cfg);
    assert_eq!(runner.replay_pending_inbox().unwrap(), 1);
    assert_eq!(acks.load(Ordering::SeqCst), 1);
    let store = CronInboxStore::open(&cfg.db_path, cfg.limits).unwrap();
    assert!(store
        .pending_publications_for_owner(&scope)
        .unwrap()
        .is_empty());
    let items = store.list_for_owner(&scope, 10).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].output, "startup alert");
    assert_eq!(store.unread_count_for_owner(&scope).unwrap(), 1);
}
