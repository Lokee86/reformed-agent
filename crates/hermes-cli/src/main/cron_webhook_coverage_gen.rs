// Keep the requested test filter working when cron_webhook.rs is included
// directly into main rather than compiled as a named module.
mod cron_webhook {
    mod coverage_gen {
        use super::super::super::*;
        use std::fs;

        const CHILD_STATE: &str = "HERMES_TEST_CRON_WEBHOOK_COVERAGE_STATE";

        #[tokio::test]
        async fn cron_webhook_worker_drains_the_remaining_event_after_receiver_lag() {
            use hermes_cli::webhook_delivery::{save_webhook_store, WebhookRecord, WebhookStore};
            use hermes_cron::CronJob;
            use wiremock::matchers::{method, path};
            use wiremock::{Mock, MockServer, ResponseTemplate};

            let Some(state) = isolated_state(&[("NO_PROXY", "127.0.0.1")], |_| {}) else {
                return;
            };
            let server = MockServer::start().await;
            let store_path = state.join("webhooks.json");
            save_webhook_store(
                &store_path,
                &WebhookStore {
                    webhooks: vec![WebhookRecord {
                        id: "fixture-worker".into(),
                        url: format!("{}/completed", server.uri()),
                        created_at: String::new(),
                    }],
                },
            )
            .unwrap();
            Mock::given(method("POST"))
                .and(path("/completed"))
                .respond_with(ResponseTemplate::new(204))
                .expect(1)
                .mount(&server)
                .await;

            let (sender, receiver) = broadcast::channel(1);
            let old_job = CronJob::new("0 * * * *", "Old fixture");
            let recent_job = CronJob::new("0 * * * *", "Recent fixture");
            let result = hermes_core::AgentResult {
                messages: vec![hermes_core::Message::assistant("Recent fixture completed")],
                finished_naturally: true,
                ..Default::default()
            };
            for job in [&old_job, &recent_job] {
                sender
                    .send(CronCompletionEvent::new(job, "schedule", Ok(&result)))
                    .unwrap();
            }
            drop(sender);
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                run_cron_webhook_delivery_loop(receiver, store_path),
            )
            .await
            .expect("worker drains its remaining event and exits");

            let requests = server.received_requests().await.unwrap();
            assert_eq!(requests.len(), 1);
            let body: serde_json::Value = requests[0].body_json().unwrap();
            assert_eq!(body["job_id"], recent_job.id);
            assert_eq!(body["assistant_snippet"], "Recent fixture completed");
        }

        // Give the child an isolated home and capture stdout without changing
        // the process environment shared by the other tests.
        fn isolated_state(
            env: &[(&str, &str)],
            check_stdout: impl FnOnce(&str),
        ) -> Option<PathBuf> {
            if let Some(path) = std::env::var_os(CHILD_STATE) {
                return Some(PathBuf::from(path));
            }

            let sandbox = tempfile::tempdir().unwrap();
            let home = sandbox.path().join("user");
            let state = sandbox.path().join("state");
            fs::create_dir(&home).unwrap();
            fs::create_dir(&state).unwrap();

            let thread = std::thread::current();
            let name = thread.name().expect("libtest test thread must be named");
            let mut child = std::process::Command::new(std::env::current_exe().unwrap()); // nosemgrep: rust.lang.security.current-exe.current-exe
            child
                .args(["--exact", name, "--nocapture"])
                .current_dir(sandbox.path())
                .env_clear()
                .env(CHILD_STATE, &state)
                .env("HOME", &home)
                .env("USERPROFILE", &home)
                .env("HERMES_HOME", &state)
                .env("XDG_CONFIG_HOME", home.join("config"))
                .env("XDG_DATA_HOME", home.join("data"))
                .env("XDG_STATE_HOME", home.join("state"))
                .env("TMPDIR", sandbox.path())
                .env("TEMP", sandbox.path())
                .env("TMP", sandbox.path())
                .env("HERMES_ALLOW_SECRET_STDOUT", "0")
                .envs(env.iter().copied());
            for key in ["LLVM_PROFILE_FILE", "SystemRoot"] {
                if let Some(value) = std::env::var_os(key) {
                    child.env(key, value);
                }
            }
            let output = child.output().unwrap();
            let stdout = String::from_utf8(output.stdout).unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success() && stdout.contains("running 1 test"),
                "isolated test {name} failed ({})\n{stdout}\n{stderr}",
                output.status
            );
            check_stdout(&stdout);
            None
        }

        fn cli_for_state(state: &Path) -> Cli {
            let mut cli = <Cli as clap::Parser>::try_parse_from(["reformed"]).unwrap();
            cli.config_dir = Some(state.to_str().unwrap().into());
            assert!(hermes_state_root(&cli).starts_with(state));
            cli
        }

        fn assert_config_error<T: std::fmt::Debug>(result: Result<T, AgentError>, expected: &str) {
            let err = result.unwrap_err();
            assert!(
                matches!(&err, AgentError::Config(message) if message.contains(expected)),
                "expected configuration error containing {expected:?}, got {err:?}"
            );
        }

        fn assert_io_error<T: std::fmt::Debug>(result: Result<T, AgentError>, expected: &str) {
            let err = result.unwrap_err();
            assert!(
                matches!(&err, AgentError::Io(message) if message.contains(expected)),
                "expected I/O error containing {expected:?}, got {err:?}"
            );
        }

        #[test]
        fn delivery_aliases_and_platform_names_agree() {
            use hermes_cron::DeliverTarget as Target;

            for (raw, target, platform) in [
                ("origin", Target::Origin, None),
                ("local", Target::Local, None),
                ("inbox", Target::Inbox, None),
                ("telegram", Target::Telegram, Some("telegram")),
                ("discord", Target::Discord, Some("discord")),
                ("slack", Target::Slack, Some("slack")),
                ("email", Target::Email, Some("email")),
                ("whatsapp", Target::WhatsApp, Some("whatsapp")),
                ("signal", Target::Signal, Some("signal")),
                ("matrix", Target::Matrix, Some("matrix")),
                ("mattermost", Target::Mattermost, Some("mattermost")),
                ("dingtalk", Target::DingTalk, Some("dingtalk")),
                ("feishu", Target::Feishu, Some("feishu")),
                ("wecom", Target::WeCom, Some("wecom")),
                ("weixin", Target::Weixin, Some("weixin")),
                ("wechat", Target::Weixin, Some("weixin")),
                ("wx", Target::Weixin, Some("weixin")),
                ("bluebubbles", Target::BlueBubbles, Some("bluebubbles")),
                ("imessage", Target::BlueBubbles, Some("bluebubbles")),
                ("sms", Target::Sms, Some("sms")),
                (
                    "homeassistant",
                    Target::HomeAssistant,
                    Some("homeassistant"),
                ),
                ("ha", Target::HomeAssistant, Some("homeassistant")),
                ("ntfy", Target::Ntfy, Some("ntfy")),
            ] {
                let spec = format!(" {} :  destination:42  ", raw.to_ascii_uppercase());
                let cfg = parse_deliver_config(&spec, None).unwrap();
                assert_eq!(
                    std::mem::discriminant(&cfg.target),
                    std::mem::discriminant(&target),
                    "wrong target for {raw}"
                );
                assert_eq!(cfg.platform.as_deref(), Some("destination:42"));
                assert_eq!(cron_deliver_target_platform_name(&cfg.target), platform);
            }

            let cfg = parse_deliver_config("email:inline", Some(" explicit ")).unwrap();
            assert_eq!(cfg.platform.as_deref(), Some("explicit"));
            let cfg = parse_deliver_config("email:inline", Some(" ")).unwrap();
            assert!(cfg.platform.is_none());
            assert!(parse_deliver_config("not-a-platform:room", None).is_none());
        }

        #[test]
        fn home_channel_keys_and_telegram_thread_fallback() {
            for (platform, key) in [
                ("telegram", "TELEGRAM_HOME_CHANNEL"),
                ("discord", "DISCORD_HOME_CHANNEL"),
                ("slack", "SLACK_HOME_CHANNEL"),
                ("email", "EMAIL_HOME_CHANNEL"),
                ("whatsapp", "WHATSAPP_HOME_CHANNEL"),
                ("signal", "SIGNAL_HOME_CHANNEL"),
                ("mattermost", "MATTERMOST_HOME_CHANNEL"),
                ("dingtalk", "DINGTALK_HOME_CHANNEL"),
                ("feishu", "FEISHU_HOME_CHANNEL"),
                ("wecom", "WECOM_HOME_CHANNEL"),
                ("weixin", "WEIXIN_HOME_CHANNEL"),
                ("bluebubbles", "BLUEBUBBLES_HOME_CHANNEL"),
                ("sms", "SMS_HOME_CHANNEL"),
                ("homeassistant", "HOMEASSISTANT_HOME_CHANNEL"),
                ("ntfy", "NTFY_HOME_CHANNEL"),
            ] {
                assert_eq!(cron_home_channel_env_vars(platform), &[key]);
            }
            assert_eq!(
                cron_home_channel_env_vars("matrix"),
                &["MATRIX_HOME_ROOM", "MATRIX_HOME_CHANNEL"]
            );
            assert!(cron_home_channel_env_vars("unknown").is_empty());

            if isolated_state(
                &[
                    ("TELEGRAM_CRON_THREAD_ID", "73"),
                    ("MATRIX_HOME_ROOM", "!preferred:example.invalid"),
                    ("MATRIX_HOME_CHANNEL", "!fallback:example.invalid"),
                ],
                |_| {},
            )
            .is_none()
            {
                return;
            }

            assert_eq!(
                cron_home_channel_for_platform("matrix").as_deref(),
                Some("!preferred:example.invalid")
            );
            assert_eq!(
                split_telegram_cron_target(" -100 : 42 "),
                ("-100".to_owned(), Some("42".to_owned()))
            );
            assert_eq!(
                split_telegram_cron_target("  room:invalid  "),
                ("room:invalid".to_owned(), Some("73".to_owned()))
            );
            assert_eq!(
                split_telegram_cron_target(" :42 "),
                (":42".to_owned(), Some("73".to_owned()))
            );
        }

        #[derive(Default)]
        struct CronArgs<'a> {
            action: Option<&'a str>,
            job_id: Option<&'a str>,
            id: Option<&'a str>,
            schedule: Option<&'a str>,
            prompt: Option<&'a str>,
            name: Option<&'a str>,
            deliver: Option<&'a str>,
            chat_id: Option<&'a str>,
            repeat: Option<u32>,
            skills: &'a [&'a str],
            add_skills: &'a [&'a str],
            remove_skills: &'a [&'a str],
            clear_skills: bool,
            script: Option<&'a str>,
            no_agent: bool,
            agent: bool,
            timeout: Option<u64>,
            shell: Option<&'a str>,
            workdir: Option<&'a str>,
        }

        impl CronArgs<'_> {
            async fn run(self, state: &Path) -> Result<(), AgentError> {
                let owned = |values: &[&str]| values.iter().copied().map(str::to_owned).collect();
                run_cron(
                    cli_for_state(state),
                    self.action.map(str::to_owned),
                    self.job_id.map(str::to_owned),
                    self.id.map(str::to_owned),
                    self.schedule.map(str::to_owned),
                    self.prompt.map(str::to_owned),
                    self.name.map(str::to_owned),
                    self.deliver.map(str::to_owned),
                    self.chat_id.map(str::to_owned),
                    self.repeat,
                    owned(self.skills),
                    owned(self.add_skills),
                    owned(self.remove_skills),
                    self.clear_skills,
                    self.script.map(str::to_owned),
                    self.no_agent,
                    self.agent,
                    self.timeout,
                    self.shell.map(str::to_owned),
                    self.workdir.map(str::to_owned),
                    false,
                )
                .await
            }
        }

        fn cron_data_dir(state: &Path) -> PathBuf {
            hermes_state_root(&cli_for_state(state)).join("cron")
        }

        async fn persisted_jobs(state: &Path) -> Vec<hermes_cron::CronJob> {
            let scheduler = cron_scheduler_for_data_dir(cron_data_dir(state));
            scheduler.load_persisted_jobs().await.unwrap();
            scheduler.list_jobs().await
        }

        async fn sole_job(state: &Path) -> hermes_cron::CronJob {
            let mut jobs = persisted_jobs(state).await;
            assert_eq!(jobs.len(), 1);
            jobs.pop().unwrap()
        }

        #[tokio::test]
        async fn close_remaining_cron_webhook_and_lumio_branches() {
            let Some(state) = isolated_state(&[], |_| {}) else {
                return;
            };
            let cli = cli_for_state(&state);

            // 1. cron list skips Completed jobs when all=false.
            let data_dir = cron_data_dir(&state);
            let sched = cron_scheduler_for_data_dir(data_dir.clone());
            let mut job = hermes_cron::CronJob::new("0 * * * *", "done job");
            job.status = hermes_cron::JobStatus::Completed;
            sched.create_job(job).await.unwrap();
            CronArgs {
                action: Some("list"),
                ..Default::default()
            }
            .run(&state)
            .await
            .unwrap();

            // 2. save_webhook_subscriptions with bare relative filename (parent == "").
            let subs = std::collections::BTreeMap::new();
            save_webhook_subscriptions(Path::new("bare-webhooks.json"), &subs).unwrap();
            assert!(Path::new("bare-webhooks.json").is_file());

            // 3. resolve_llm_login_token: vault hit, config llm_providers hit, and pasted prompt hit.
            let vault_path = secret_vault_path_for_cli(&cli);
            let store = FileTokenStore::new(&vault_path).await.unwrap();
            AuthManager::new(store)
                .save_credential(OAuthCredential {
                    provider: "deepseek".to_string(),
                    access_token: "sk-vault-deepseek".to_string(),
                    refresh_token: None,
                    token_type: "bearer".to_string(),
                    scope: None,
                    expires_at: None,
                })
                .await
                .unwrap();
            assert_eq!(
                resolve_llm_login_token(&cli, "deepseek").await.unwrap(),
                "sk-vault-deepseek"
            );

            let cfg_path = hermes_state_root(&cli).join("config.yaml");
            fs::create_dir_all(cfg_path.parent().unwrap()).unwrap();
            fs::write(
                &cfg_path,
                "llm_providers:\n  groq:\n    api_key: sk-cfg-groq\n",
            )
            .unwrap();
            assert_eq!(
                resolve_llm_login_token(&cli, "groq").await.unwrap(),
                "sk-cfg-groq"
            );

            assert_eq!(
                resolve_llm_login_token_with_prompt(&cli, "custom-prov", |_| async {
                    Ok("sk-pasted-prov".to_string())
                })
                .await
                .unwrap(),
                "sk-pasted-prov"
            );

            // 4. run_cron_webhook_delivery_loop: client build error + delivery error.
            let (tx, rx) = broadcast::channel(4);
            run_cron_webhook_delivery_loop_with_client(
                rx,
                state.join("bad-webhooks.json"),
                Err(AgentError::Io("fixture client error".into())),
            )
            .await;

            let bad_webhooks = state.join("bad-webhooks.json");
            fs::write(&bad_webhooks, "{not-valid-json").unwrap();
            let rx = tx.subscribe();
            let event = CronCompletionEvent {
                event: "cron_job_finished",
                trigger: "manual",
                job_id: "j1".to_string(),
                job_name: None,
                schedule: "0 * * * *".to_string(),
                prompt: "hi".to_string(),
                deliver: None,
                ok: true,
                error: None,
                total_turns: Some(1),
                assistant_output: None,
                assistant_snippet: None,
                finished_at: hermes_core::time::now_rfc3339(),
            };
            tx.send(event).unwrap();
            drop(tx);
            run_cron_webhook_delivery_loop(rx, bad_webhooks).await;

            // 5. run_dump with bare relative output filename (no parent dir creation).
            let sessions_dir = hermes_state_root(&cli).join("sessions");
            fs::create_dir_all(&sessions_dir).unwrap();
            fs::write(
                sessions_dir.join("session_dump1.json"),
                serde_json::json!({
                    "session_id": "dump1",
                    "messages": [{"role": "user", "content": "hi"}]
                })
                .to_string(),
            )
            .unwrap();
            run_dump(
                cli.clone(),
                Some("dump1".into()),
                Some("bare-dump.json".into()),
            )
            .unwrap();
            assert!(Path::new("bare-dump.json").is_file());

            // 6. run_lumio login hook + status with empty and non-empty username.
            run_lumio_with_setup(Some("login".into()), async { Ok(true) })
                .await
                .unwrap();
            hermes_cli::lumio::save_token("lumio-tok-1", "").unwrap();
            run_lumio(Some("status".into()), None).await.unwrap();
            hermes_cli::lumio::save_token("lumio-tok-2", "alice").unwrap();
            run_lumio(Some("status".into()), None).await.unwrap();
        }

        include!("cron_webhook_part2_coverage_gen.rs");
        include!("cron_webhook_part3_coverage_gen.rs");
    }
}
