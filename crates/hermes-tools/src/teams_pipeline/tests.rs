use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Default)]
struct MockGraph {
    transcript: Mutex<Option<(MeetingArtifact, String)>>,
    recordings: Mutex<Vec<MeetingArtifact>>,
    recording_bytes: Mutex<Vec<u8>>,
    call_record: Mutex<Option<MeetingArtifact>>,
}

#[async_trait]
impl TeamsGraphBackend for MockGraph {
    async fn resolve_meeting_reference(
        &self,
        meeting_id: Option<&str>,
        _join_web_url: Option<&str>,
        tenant_id: Option<&str>,
    ) -> TeamsPipelineResult<TeamsMeetingRef> {
        let mut metadata = Map::new();
        metadata.insert("subject".into(), Value::String("Weekly Sync".into()));
        metadata.insert(
            "participants".into(),
            json!([{"displayName": "Ada"}, {"identity": {"user": {"displayName": "Grace"}}}]),
        );
        Ok(TeamsMeetingRef {
            meeting_id: meeting_id.unwrap_or("meeting-1").into(),
            organizer_user_id: None,
            join_web_url: None,
            calendar_event_id: None,
            thread_id: None,
            tenant_id: tenant_id.map(ToOwned::to_owned),
            metadata,
        })
    }

    async fn fetch_preferred_transcript_text(
        &self,
        _meeting_ref: &TeamsMeetingRef,
    ) -> TeamsPipelineResult<Option<(MeetingArtifact, String)>> {
        Ok(self.transcript.lock().unwrap().clone())
    }

    async fn list_recording_artifacts(
        &self,
        _meeting_ref: &TeamsMeetingRef,
    ) -> TeamsPipelineResult<Vec<MeetingArtifact>> {
        Ok(self.recordings.lock().unwrap().clone())
    }

    async fn download_recording_artifact(
        &self,
        _meeting_ref: &TeamsMeetingRef,
        _recording: &MeetingArtifact,
    ) -> TeamsPipelineResult<Vec<u8>> {
        Ok(self.recording_bytes.lock().unwrap().clone())
    }

    async fn enrich_meeting_with_call_record(
        &self,
        _meeting_ref: &TeamsMeetingRef,
        _call_record_id: Option<&str>,
    ) -> TeamsPipelineResult<Option<MeetingArtifact>> {
        Ok(self.call_record.lock().unwrap().clone())
    }
}

struct MockTranscriber;

#[async_trait]
impl TeamsTranscriber for MockTranscriber {
    async fn transcribe_recording(
        &self,
        _recording: &MeetingArtifact,
        _bytes: &[u8],
        _config: &TeamsPipelineConfig,
    ) -> TeamsPipelineResult<String> {
        Ok("Action: Follow up with Legal.\nRisk: Budget approval pending.".into())
    }
}

struct CountingSummarizer {
    count: AtomicUsize,
}

#[async_trait]
impl TeamsSummarizer for CountingSummarizer {
    async fn summarize(
        &self,
        resolved_meeting: &TeamsMeetingRef,
        transcript_text: &str,
        artifacts: &[MeetingArtifact],
        _config: &TeamsPipelineConfig,
    ) -> TeamsPipelineResult<TeamsMeetingSummaryPayload> {
        self.count.fetch_add(1, Ordering::SeqCst);
        Ok(TeamsMeetingSummaryPayload {
            meeting_ref: resolved_meeting.clone(),
            title: Some("Weekly Sync".into()),
            start_time: None,
            end_time: None,
            participants: collect_participants(resolved_meeting),
            transcript_text: Some(transcript_text.into()),
            summary: Some("Short summary".into()),
            key_decisions: vec!["Ship it.".into()],
            action_items: vec!["Send draft.".into()],
            risks: vec!["Timeline risk.".into()],
            call_metrics: collect_call_metrics(artifacts),
            source_artifacts: artifacts.to_vec(),
            confidence: Some("high".into()),
            confidence_notes: Some("Transcript available.".into()),
            notion_target: None,
            linear_target: None,
            teams_target: None,
        })
    }
}

struct MockSink;

#[async_trait]
impl TeamsSinkWriter for MockSink {
    async fn write_summary(
        &self,
        sink: TeamsSinkKind,
        _payload: &TeamsMeetingSummaryPayload,
        _config: &Value,
        existing_record: Option<Value>,
    ) -> TeamsPipelineResult<Value> {
        let id_key = match sink {
            TeamsSinkKind::Notion => "page_id",
            TeamsSinkKind::Linear => "issue_id",
            TeamsSinkKind::Teams => "message_id",
        };
        Ok(json!({ id_key: existing_record
            .as_ref()
            .and_then(|v| v.get(id_key))
            .cloned()
            .unwrap_or_else(|| Value::String(format!("{}-1", sink.as_str()))) }))
    }
}

fn artifact(kind: &str, id: &str) -> MeetingArtifact {
    MeetingArtifact {
        artifact_type: kind.into(),
        artifact_id: id.into(),
        display_name: Some(format!("{id}.vtt")),
        content_type: None,
        source_url: None,
        download_url: Some(format!("https://example.com/{id}")),
        created_at: None,
        available_at: None,
        size_bytes: None,
        metadata: Map::new(),
    }
}

#[test]
fn safe_file_name_strips_path_components_and_rejects_dot_only_names() {
    assert_eq!(safe_file_name("../../secret.mp4"), "secret.mp4");
    assert_eq!(safe_file_name(r"..\secret.mp4"), "secret.mp4");
    assert_eq!(
        safe_file_name("Meeting Recording?.mp4"),
        "Meeting_Recording_.mp4"
    );
    assert_eq!(safe_file_name("."), "recording.mp4");
    assert_eq!(safe_file_name(".."), "recording.mp4");
    assert_eq!(safe_file_name(""), "recording.mp4");
    assert_eq!(safe_file_name(r"///\\"), "recording.mp4");
}

fn pipeline(
    graph: Arc<MockGraph>,
    store: Arc<TeamsPipelineStore>,
    summarizer: Arc<CountingSummarizer>,
    config: TeamsPipelineConfig,
) -> TeamsMeetingPipeline {
    TeamsMeetingPipeline::new(graph, store, config)
        .with_transcriber(Arc::new(MockTranscriber))
        .with_summarizer(summarizer)
}

#[test]
fn notification_receipt_hash_matches_canonical_shape() {
    let notification = json!({"b": 2, "a": 1});
    let key = TeamsPipelineStore::build_notification_receipt_key(&notification);
    let expected = Sha256::digest(br#"{"a":1,"b":2}"#);
    assert_eq!(key, format!("sha256:{}", hex::encode(expected)));
    assert_eq!(
        TeamsPipelineStore::build_notification_receipt_key(&json!({"id": "n1"})),
        "id:n1"
    );
}

#[cfg(unix)]
#[test]
fn store_writes_through_a_symlink_and_keeps_it() {
    let tmp = tempfile::tempdir().unwrap();
    let real = tmp
        .path()
        .join("dotfiles")
        .join("teams_pipeline_store.json");
    std::fs::create_dir_all(real.parent().unwrap()).unwrap();
    let link = tmp.path().join("teams_pipeline_store.json");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let store = TeamsPipelineStore::new(&link).unwrap();

    store
        .upsert_subscription("sub-1", json!({"client_state": "abc"}))
        .unwrap();

    assert!(link.is_symlink(), "the store link was replaced");
    let reloaded = TeamsPipelineStore::new(&real).unwrap();
    assert!(reloaded.get_subscription("sub-1").unwrap().is_some());
}

#[test]
fn store_persists_state() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("teams_pipeline_store.json");
    let store = TeamsPipelineStore::new(&path).unwrap();
    store
        .upsert_subscription(
            "sub-1",
            json!({"client_state": "abc", "resource": "communications/onlineMeetings"}),
        )
        .unwrap();
    store
        .record_event_timestamp("evt-1", Some("2026-05-03T19:30:00Z".into()))
        .unwrap();
    store
        .upsert_job("job-1", json!({"status": "received", "event_id": "evt-1"}))
        .unwrap();
    store
        .upsert_sink_record("notion:meeting-1", json!({"page_id": "page-1"}))
        .unwrap();

    let reloaded = TeamsPipelineStore::new(&path).unwrap();
    assert_eq!(
        reloaded
            .get_subscription("sub-1")
            .unwrap()
            .unwrap()
            .get("subscription_id")
            .unwrap(),
        "sub-1"
    );
    assert_eq!(
        reloaded.get_event_timestamp("evt-1").unwrap().as_deref(),
        Some("2026-05-03T19:30:00Z")
    );
    assert_eq!(
        reloaded
            .get_job("job-1")
            .unwrap()
            .unwrap()
            .get("status")
            .unwrap(),
        "received"
    );
    assert_eq!(
        reloaded
            .get_sink_record("notion:meeting-1")
            .unwrap()
            .unwrap()
            .get("page_id")
            .unwrap(),
        "page-1"
    );
}

#[tokio::test]
async fn transcript_first_path_persists_state() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(TeamsPipelineStore::new(tmp.path().join("store.json")).unwrap());
    let graph = Arc::new(MockGraph::default());
    *graph.transcript.lock().unwrap() = Some((
        artifact("transcript", "tx-1"),
        "Action: Send draft by Friday.\nDecision: Ship the transcript-first path.\nDetailed transcript content.".into(),
    ));
    *graph.call_record.lock().unwrap() = Some(MeetingArtifact {
        artifact_type: "call_record".into(),
        artifact_id: "call-1".into(),
        display_name: Some("call_record".into()),
        content_type: None,
        source_url: None,
        download_url: None,
        created_at: None,
        available_at: None,
        size_bytes: None,
        metadata: Map::from_iter([("metrics".into(), json!({"participant_count": 4}))]),
    });
    let summarizer = Arc::new(CountingSummarizer {
        count: AtomicUsize::new(0),
    });
    let pipeline = pipeline(
        graph,
        store.clone(),
        summarizer.clone(),
        TeamsPipelineConfig {
            transcript_min_chars: 20,
            ..TeamsPipelineConfig::default()
        },
    );

    let job = pipeline
        .run_notification(json!({
            "id": "notif-1",
            "changeType": "updated",
            "resource": "communications/onlineMeetings/meeting-123",
            "resourceData": {"id": "meeting-123"}
        }))
        .await
        .unwrap();

    assert_eq!(job.status, "completed");
    assert_eq!(
        job.selected_artifact_strategy.as_deref(),
        Some("transcript_first")
    );
    assert_eq!(
        job.summary_payload.unwrap().summary.as_deref(),
        Some("Short summary")
    );
    assert_eq!(
        store
            .get_job(&job.job_id)
            .unwrap()
            .unwrap()
            .get("status")
            .unwrap(),
        "completed"
    );
    assert_eq!(summarizer.count.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn recording_fallback_uses_transcriber_and_sinks() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(TeamsPipelineStore::new(tmp.path().join("store.json")).unwrap());
    let graph = Arc::new(MockGraph::default());
    *graph.recordings.lock().unwrap() = vec![artifact("recording", "rec-1")];
    *graph.recording_bytes.lock().unwrap() = b"recording bytes".to_vec();
    let summarizer = Arc::new(CountingSummarizer {
        count: AtomicUsize::new(0),
    });
    let pipeline = pipeline(
        graph,
        store.clone(),
        summarizer,
        TeamsPipelineConfig {
            notion: Some(json!({"enabled": true, "database_id": "db-1"})),
            teams_delivery: Some(json!({"enabled": true, "channel_id": "channel-1"})),
            ..TeamsPipelineConfig::default()
        },
    )
    .with_notion_writer(Arc::new(MockSink))
    .with_teams_sender(Arc::new(MockSink));

    let job = pipeline
        .run_notification(json!({
            "id": "notif-2",
            "changeType": "updated",
            "resource": "communications/onlineMeetings/meeting-456",
            "resourceData": {"id": "meeting-456"}
        }))
        .await
        .unwrap();

    assert_eq!(job.status, "completed");
    assert_eq!(
        job.selected_artifact_strategy.as_deref(),
        Some("recording_stt_fallback")
    );
    assert_eq!(
        store
            .get_sink_record("notion:meeting-456")
            .unwrap()
            .unwrap()
            .get("page_id")
            .unwrap(),
        "notion-1"
    );
    assert_eq!(
        store
            .get_sink_record("teams:meeting-456")
            .unwrap()
            .unwrap()
            .get("message_id")
            .unwrap(),
        "teams-1"
    );
}

#[tokio::test]
async fn an_enabled_sink_without_a_writer_fails_instead_of_skipping() {
    for (missing_sink, config, with_notion, with_linear, with_teams, unchecked_sink_key) in [
        (
            "teams",
            TeamsPipelineConfig {
                notion: Some(json!({"enabled": true, "database_id": "db-1"})),
                teams_delivery: Some(json!({"enabled": true, "channel_id": "channel-1"})),
                ..TeamsPipelineConfig::default()
            },
            true,
            false,
            false,
            "notion:meeting-789",
        ),
        (
            "notion",
            TeamsPipelineConfig {
                notion: Some(json!({"enabled": true, "database_id": "db-1"})),
                linear: Some(json!({"enabled": true, "team_id": "team-1"})),
                ..TeamsPipelineConfig::default()
            },
            false,
            true,
            false,
            "linear:meeting-789",
        ),
        (
            "linear",
            TeamsPipelineConfig {
                notion: Some(json!({"enabled": true, "database_id": "db-1"})),
                linear: Some(json!({"enabled": true, "team_id": "team-1"})),
                teams_delivery: Some(json!({"enabled": true, "channel_id": "channel-1"})),
                ..TeamsPipelineConfig::default()
            },
            true,
            false,
            true,
            "notion:meeting-789",
        ),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(TeamsPipelineStore::new(tmp.path().join("store.json")).unwrap());
        let graph = Arc::new(MockGraph::default());
        *graph.recordings.lock().unwrap() = vec![artifact("recording", "rec-1")];
        *graph.recording_bytes.lock().unwrap() = b"recording bytes".to_vec();
        let summarizer = Arc::new(CountingSummarizer {
            count: AtomicUsize::new(0),
        });
        let mut runner = pipeline(graph, Arc::clone(&store), summarizer, config);
        if with_notion {
            runner = runner.with_notion_writer(Arc::new(MockSink));
        }
        if with_linear {
            runner = runner.with_linear_writer(Arc::new(MockSink));
        }
        if with_teams {
            runner = runner.with_teams_sender(Arc::new(MockSink));
        }

        let job = runner
            .run_notification(json!({
                "id": format!("notif-no-{missing_sink}"),
                "changeType": "updated",
                "resource": "communications/onlineMeetings/meeting-789",
                "resourceData": {"id": "meeting-789"}
            }))
            .await
            .unwrap();

        assert_eq!(job.status, "failed");
        assert_eq!(
            job.error_info.get("message").and_then(Value::as_str),
            Some(
                format!(
                    "Teams pipeline sink error: {missing_sink} delivery is enabled but no {missing_sink} writer is available"
                )
                .as_str()
            )
        );
        assert!(
            store.get_sink_record(unchecked_sink_key).unwrap().is_none(),
            "no partial sink delivery should be recorded when {missing_sink} lacks a writer"
        );
    }
}

#[tokio::test]
async fn missing_transcript_and_recording_schedules_retry() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(TeamsPipelineStore::new(tmp.path().join("store.json")).unwrap());
    let graph = Arc::new(MockGraph::default());
    let summarizer = Arc::new(CountingSummarizer {
        count: AtomicUsize::new(0),
    });
    let pipeline = pipeline(graph, store, summarizer, TeamsPipelineConfig::default());

    let job = pipeline
        .run_notification(json!({
            "id": "notif-3",
            "changeType": "updated",
            "resource": "communications/onlineMeetings/meeting-789",
            "resourceData": {"id": "meeting-789"}
        }))
        .await
        .unwrap();

    assert_eq!(job.status, "retry_scheduled");
    assert_eq!(job.error_info.get("retryable"), Some(&Value::Bool(true)));
    assert!(job
        .error_info
        .get("message")
        .and_then(Value::as_str)
        .unwrap()
        .contains("Recording unavailable"));
}

#[tokio::test]
async fn duplicate_notification_reuses_completed_job() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(TeamsPipelineStore::new(tmp.path().join("store.json")).unwrap());
    let graph = Arc::new(MockGraph::default());
    *graph.transcript.lock().unwrap() = Some((
        artifact("transcript", "tx-dup"),
        "Decision: Keep duplicate notifications idempotent.\nAction: Verify cached job reuse."
            .into(),
    ));
    let summarizer = Arc::new(CountingSummarizer {
        count: AtomicUsize::new(0),
    });
    let pipeline = pipeline(
        graph,
        store.clone(),
        summarizer.clone(),
        TeamsPipelineConfig {
            transcript_min_chars: 20,
            ..TeamsPipelineConfig::default()
        },
    );
    let notification = json!({
        "id": "notif-dup",
        "changeType": "updated",
        "resource": "communications/onlineMeetings/meeting-dup",
        "resourceData": {"id": "meeting-dup"}
    });

    let first = pipeline
        .run_notification(notification.clone())
        .await
        .unwrap();
    let second = pipeline.run_notification(notification).await.unwrap();

    assert_eq!(first.status, "completed");
    assert_eq!(second.status, "completed");
    assert_eq!(first.job_id, second.job_id);
    assert_eq!(summarizer.count.load(Ordering::SeqCst), 1);
    assert_eq!(store.list_jobs().unwrap().len(), 1);
}

#[test]
fn summary_helpers_match_python_shape() {
    let parsed = parse_summary_json(
        r#"prefix {"summary":"ok","key_decisions":["Decision: yes"],"action_items":["Action: go"],"risks":["Risk: x"],"confidence":"high","confidence_notes":"clean"} suffix"#,
    )
    .unwrap();
    assert_eq!(parsed.summary, "ok");
    assert_eq!(parsed.key_decisions, vec!["Decision: yes"]);
    assert_eq!(parsed.confidence, "high");

    let meeting = TeamsMeetingRef {
        meeting_id: "m1".into(),
        organizer_user_id: None,
        join_web_url: None,
        calendar_event_id: None,
        thread_id: None,
        tenant_id: None,
        metadata: Map::from_iter([("subject".into(), Value::String("Demo".into()))]),
    };
    let prompt = build_summary_prompt(&meeting, "hello", &[artifact("transcript", "tx")]);
    assert!(prompt.contains("Meeting ID: m1"));
    assert!(prompt.contains("Title: Demo"));
}

#[test]
fn resource_meeting_id_extraction_and_change_type_defaults() {
    assert_eq!(
        extract_meeting_id_from_resource("communications/onlineMeetings/meeting-1/transcripts")
            .as_deref(),
        Some("meeting-1")
    );
    assert_eq!(
        default_change_type_for_resource("communications/onlineMeetings/getAllTranscripts"),
        "created"
    );
    assert_eq!(
        default_change_type_for_resource("communications/onlineMeetings/meeting-1"),
        "updated"
    );
}

#[tokio::test]
async fn graph_token_refuses_an_expiry_past_year_9999() {
    // About 9,500 years, then the largest integer: neither may be cached as
    // a token that never expires.
    for expires_in in [300_000_000_000_i64, i64::MAX] {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/tenant-1/oauth2/v2.0/token"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "graph-forever",
                "expires_in": expires_in
            })))
            .expect(1)
            .mount(&server)
            .await;
        let provider = MicrosoftGraphTokenProvider {
            client: Client::new(),
            config: MicrosoftGraphAuthConfig {
                direct_access_token: None,
                tenant_id: Some("tenant-1".into()),
                client_id: Some("client-1".into()),
                client_secret: Some("secret-1".into()),
                scope: "https://graph.microsoft.com/.default".into(),
                authority_url: server.uri(),
            },
            cache: Arc::default(),
        };

        let token = provider.get_access_token(false).await;

        assert!(token.is_err(), "{expires_in}: {token:?}");
        assert!(provider.cache.lock().await.is_none(), "{expires_in}");
    }
}

#[tokio::test]
async fn renewal_skips_a_subscription_whose_new_expiry_is_out_of_range() {
    let tmp = tempfile::tempdir().unwrap();
    let store = TeamsPipelineStore::new(tmp.path().join("store.json")).unwrap();
    let server = wiremock::MockServer::start().await;
    let expiration = format!("{:.0}", Timestamp::now() + SignedDuration::from_hours(1));
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/subscriptions"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
            "value": [{
                "id": "sub-1",
                "resource": "communications/onlineMeetings/getAllTranscripts",
                "changeType": "created",
                "notificationUrl": "https://hooks.example/teams",
                "clientState": "state-1",
                "expirationDateTime": expiration
            }]
        })))
        .mount(&server)
        .await;
    wiremock::Mock::given(wiremock::matchers::method("PATCH"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({})))
        .expect(0)
        .mount(&server)
        .await;
    let provider = MicrosoftGraphTokenProvider {
        client: Client::new(),
        config: MicrosoftGraphAuthConfig {
            direct_access_token: Some("token-1".into()),
            tenant_id: None,
            client_id: None,
            client_secret: None,
            scope: String::new(),
            authority_url: String::new(),
        },
        cache: Arc::default(),
    };
    let client = MicrosoftGraphClient::new(provider, server.uri());

    // u32::MAX hours is about 490,000 years.
    let result =
        maintain_graph_subscriptions(&client, &store, 24, u32::MAX, false, Some("state-1"))
            .await
            .unwrap();

    assert_eq!(result["renewed_count"], 0);
    assert_eq!(
        result["skipped"],
        json!([{"subscription_id": "sub-1", "reason": "expiration_out_of_range"}])
    );
}

#[tokio::test]
async fn renewal_previews_changes_and_persists_only_the_due_remote_patch() {
    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let temp = tempfile::tempdir().unwrap();
    let store = TeamsPipelineStore::new(temp.path().join("store.json")).unwrap();
    store
        .upsert_subscription("deleted", json!({"status": "active"}))
        .unwrap();
    let server = MockServer::start().await;
    let now = Timestamp::from_second(Timestamp::now().as_second()).unwrap();
    let date = |hours| format!("{:.0}", now + SignedDuration::from_hours(hours));
    let subscription = |id: &str, expiry: &str| {
        json!({
            "id": id,
            "resource": "communications/onlineMeetings/getAllTranscripts",
            "changeType": "created",
            "notificationUrl": "https://fixture.invalid/notifications",
            "clientState": "fixture-client-state",
            "expirationDateTime": expiry,
        })
    };
    let mut imported = subscription("imported", &date(1));
    let expiry = imported
        .as_object_mut()
        .unwrap()
        .remove("expirationDateTime")
        .unwrap();
    imported["expiration_datetime"] = expiry;
    let mut foreign = subscription("foreign", &date(1));
    foreign["clientState"] = json!("another-client");

    Mock::given(method("GET"))
        .and(path("/subscriptions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"value": [
            subscription("due", &date(1)), subscription("expired", &date(-2)),
            subscription("far", &date(72)), subscription("invalid", "not a timestamp"),
            imported, foreign, {},
        ]})))
        .expect(2)
        .mount(&server)
        .await;
    let extended = json!({"expirationDateTime": date(49)});
    Mock::given(method("PATCH"))
        .and(path("/subscriptions/due"))
        .and(body_json(extended.clone()))
        .respond_with(ResponseTemplate::new(200).set_body_json(extended))
        .expect(1)
        .mount(&server)
        .await;

    let http = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .unwrap();
    let client = MicrosoftGraphClient {
        client: http.clone(),
        token_provider: MicrosoftGraphTokenProvider {
            client: http,
            config: MicrosoftGraphAuthConfig {
                direct_access_token: Some("fixture-bearer-value".into()),
                tenant_id: None,
                client_id: None,
                client_secret: None,
                scope: String::new(),
                authority_url: String::new(),
            },
            cache: Arc::default(),
        },
        base_url: server.uri(),
    };

    let preview =
        maintain_graph_subscriptions(&client, &store, 24, 48, true, Some("fixture-client-state"))
            .await
            .unwrap();
    assert_eq!(preview["synced_subscription_count"], 5);
    assert_eq!(preview["candidate_count"], 1);
    assert_eq!(preview["renewed_count"], 0);
    assert_eq!(preview["candidates"][0]["new_expiration"], date(49));
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    let skipped = preview["skipped"].as_array().unwrap();
    for (id, reason) in [
        ("expired", "already_expired"),
        ("far", "not_due"),
        ("invalid", "invalid_expiration"),
        ("imported", "missing_expiration"),
        ("foreign", "not_managed_by_teams_pipeline"),
    ] {
        assert!(
            skipped
                .iter()
                .any(|entry| entry["subscription_id"] == id && entry["reason"] == reason),
            "{id}: {skipped:?}"
        );
    }

    let applied =
        maintain_graph_subscriptions(&client, &store, 24, 48, false, Some("fixture-client-state"))
            .await
            .unwrap();
    assert_eq!(applied["renewed_count"], 1);
    assert_eq!(applied["renewed"][0]["candidate"]["subscription_id"], "due");
    let records = store.list_subscriptions().unwrap();
    assert_eq!(records["due"]["status"], "active");
    assert_eq!(records["due"]["expiration_datetime"], date(49));
    assert!(records["due"]["latest_renewal_at"].is_string());
    assert_eq!(records["expired"]["status"], "expired");
    assert_eq!(records["deleted"]["status"], "missing_remote");
    assert!(!records.contains_key("foreign"));
}
