#[tokio::test]
async fn runtime_and_gateway_cron_builders_isolate_inbox_to_selected_config_dir() {
    let _guard = env_lock_async().await;
    let default_home = tempfile::tempdir().expect("default home tempdir");
    let _home = CronEnvGuard::set_temp_home(default_home.path());
    let selected_root = tempfile::tempdir().expect("selected root tempdir");
    let selected_cron_dir = selected_root.path().join("cron");
    std::fs::create_dir_all(&selected_cron_dir).expect("create selected cron dir");

    let cli = cli_for_temp_state_root(selected_root.path());
    let config = GatewayConfig {
        model: None,
        ..Default::default()
    };
    let tools = ToolRegistry::new();
    let owner = hermes_cron::CronJobOwner::local_cli(vec!["read_file".into()]);

    let runtime_sched = hermes_cli::app::build_runtime_cron_scheduler(
        &config,
        "gpt-5.5",
        selected_cron_dir.clone(),
        &tools,
    );
    let (gw_cron_dir, gateway_sched) = build_gateway_cron_scheduler(&cli, &config, &tools);
    assert_eq!(gw_cron_dir, selected_cron_dir);

    for (label, sched) in [("runtime", runtime_sched), ("gateway", gateway_sched)] {
        let mut job = hermes_cron::CronJob::new("* * * * *", "unused").with_owner(owner.clone());
        job.no_agent = true;
        job.script = Some(format!("echo inbox-{label}-ok"));
        job.deliver = Some(hermes_cron::DeliverConfig {
            target: hermes_cron::DeliverTarget::Inbox,
            platform: None,
        });
        let job_id = sched.create_job(job).await.expect("create inbox job");
        sched.run_job(&job_id).await.expect("run inbox job");
    }

    let expected_cfg = hermes_cron::InboxDeliveryConfig::for_cron_dir(&selected_cron_dir);
    assert!(expected_cfg.db_path.exists());
    assert!(!default_home.path().join("cron").join("inbox.db").exists());

    let store = hermes_cron::CronInboxStore::open(&expected_cfg.db_path, expected_cfg.limits)
        .expect("open selected inbox db");
    let scope =
        hermes_cron::InboxOwnerScope::from_validated_owner(&expected_cfg.profile_id, &owner)
            .expect("owner scope");
    let items = store.list_for_owner(&scope, 10).expect("list items");
    assert_eq!(items.len(), 2);
    assert!(items.iter().any(|i| i.output == "inbox-runtime-ok"));
    assert!(items.iter().any(|i| i.output == "inbox-gateway-ok"));
}
