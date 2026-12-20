use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use hermes_agent::agent_loop::ToolRegistry;
use hermes_core::{AgentResult, Message};
use jiff::{SignedDuration, Timestamp};
use tempfile::tempdir;
use tokio::sync::broadcast;
use tokio::time::Duration;

use super::*;
use crate::job::{CronJob, DeliverConfig, DeliverTarget};
use crate::owner::CronJobOwner;
use crate::persistence::FileJobPersistence;
use crate::runner::tests::{EnvGuard, MockLlmProvider};
use crate::runner::CronRunner;
use crate::scheduler::{CronError, CronScheduler};

pub(super) fn inbox_deliver() -> DeliverConfig {
    DeliverConfig {
        target: DeliverTarget::Inbox,
        platform: None,
    }
}

pub(super) fn tg_owner(chat: &str, user: &str) -> CronJobOwner {
    CronJobOwner {
        platform: "telegram".into(),
        chat_id: Some(chat.into()),
        user_id: Some(user.into()),
        tool_scope: vec!["read_file".into()],
    }
}

pub(super) fn inbox_config_in(
    dir: &Path,
    profile_id: &str,
    limits: InboxLimits,
) -> InboxDeliveryConfig {
    InboxDeliveryConfig {
        db_path: dir.join("inbox.db"),
        profile_id: profile_id.to_string(),
        limits,
    }
}

pub(super) fn ok_ack(item: &InboxItem) -> Result<(), CronError> {
    assert_eq!(item.status, PublicationStatus::Pending);
    Ok(())
}

#[test]
fn for_cron_dir_derives_profile_id_and_falls_back_on_invalid_parent() {
    let dir = tempdir().unwrap();
    let cfg = InboxDeliveryConfig::for_cron_dir(&dir.path().join("work-prof").join("cron"));
    assert_eq!(cfg.profile_id, "work-prof");
    assert_eq!(cfg.db_path, dir.path().join("work-prof/cron/inbox.db"));

    let fallback = InboxDeliveryConfig::for_cron_dir(Path::new("/"));
    assert_eq!(fallback.profile_id, "default");
}

#[test]
fn two_phase_publication_replays_after_ack_failure_without_duplication() {
    let dir = tempdir().unwrap();
    let cfg = inbox_config_in(dir.path(), "default", InboxLimits::default());
    let owner = tg_owner("chat-7", "user-7");
    let other = tg_owner("chat-8", "user-8");
    let job = CronJob::new("0 9 * * *", "daily digest").with_owner(owner.clone());
    let req = InboxDeliveryRequest::for_job(&job, "run-1", InboxItemKind::Result, "summary".into());

    let wrong_target = DeliverConfig {
        target: DeliverTarget::Local,
        platform: None,
    };
    assert!(matches!(
        publish_inbox_delivery(&cfg, Some(&owner), &wrong_target, &req),
        Err(CronError::InvalidJob(_))
    ));
    let bad_prof = inbox_config_in(dir.path(), "bad:profile", InboxLimits::default());
    assert!(matches!(
        publish_inbox_delivery(&bad_prof, Some(&owner), &inbox_deliver(), &req),
        Err(CronError::InvalidJob(_))
    ));

    let err = publish_inbox_delivery_with_ack(&cfg, Some(&owner), &inbox_deliver(), &req, |_| {
        Err(CronError::Scheduler("simulated ack crash".into()))
    })
    .unwrap_err();
    assert!(err.to_string().contains("simulated ack crash"));

    let other_replayed = replay_pending_inbox_publications(&cfg, Some(&other), ok_ack).unwrap();
    assert!(other_replayed.is_empty());
    assert!(replay_pending_inbox_publications(&cfg, None, ok_ack).is_err());

    let replayed = replay_pending_inbox_publications(&cfg, Some(&owner), ok_ack).unwrap();
    assert_eq!(replayed.len(), 1);
    assert_eq!(replayed[0].status, PublicationStatus::Published);

    let deduped = publish_inbox_delivery(&cfg, Some(&owner), &inbox_deliver(), &req)
        .unwrap()
        .expect("deduplicated published item");
    assert_eq!(deduped.id, replayed[0].id);
    let store = CronInboxStore::open(&cfg.db_path, cfg.limits).unwrap();
    let scope = InboxOwnerScope::from_validated_owner("default", &owner).unwrap();
    assert_eq!(store.list_for_owner(&scope, 10).unwrap().len(), 1);
}

#[tokio::test]
async fn runner_delivers_results_and_suppresses_silent_for_inbox() {
    let dir = tempdir().unwrap();
    let cfg = inbox_config_in(dir.path(), "prof-a", InboxLimits::default());
    let runner = CronRunner::new(
        Arc::new(MockLlmProvider::Success),
        Arc::new(ToolRegistry::new()),
    )
    .with_inbox_config(cfg.clone());

    let owner = tg_owner("chat-1", "user-1");
    let mut job = CronJob::new("0 9 * * *", "check status").with_owner(owner.clone());
    job.name = Some("status-check".into());
    job.deliver = Some(inbox_deliver());
    runner.run_job(&job).await.unwrap();

    let silent = AgentResult {
        messages: vec![Message::assistant("[SILENT] nothing changed")],
        ..AgentResult::default()
    };
    runner
        .deliver_result(&job, "run-silent", &silent, &inbox_deliver(), Some(&owner))
        .await
        .unwrap();

    let store = CronInboxStore::open(&cfg.db_path, cfg.limits).unwrap();
    let scope = InboxOwnerScope::from_validated_owner("prof-a", &owner).unwrap();
    let items = store.list_for_owner(&scope, 10).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].kind, InboxItemKind::Result);
    assert_eq!(items[0].status, PublicationStatus::Published);
    assert_eq!(items[0].output, "done");
}

fn assistant_result(body: &str) -> AgentResult {
    AgentResult {
        messages: vec![Message::assistant(body)],
        ..AgentResult::default()
    }
}

fn counted_inbox_runner(cfg: &InboxDeliveryConfig) -> (CronRunner, Arc<AtomicUsize>) {
    let ack_calls = Arc::new(AtomicUsize::new(0));
    let ack_counter = Arc::clone(&ack_calls);
    let runner = CronRunner::new(
        Arc::new(MockLlmProvider::Success),
        Arc::new(ToolRegistry::new()),
    )
    .with_inbox_config(cfg.clone())
    .with_inbox_ack(move |_| {
        ack_counter.fetch_add(1, Ordering::SeqCst);
        Ok(())
    });
    (runner, ack_calls)
}

#[tokio::test]
async fn runner_inbox_silent_gate_validates_owner_before_suppression() {
    let dir = tempdir().unwrap();
    let cfg = inbox_config_in(dir.path(), "prof-a", InboxLimits::default());
    let (runner, ack_calls) = counted_inbox_runner(&cfg);
    let unowned_job = CronJob::new("0 9 * * *", "check status");
    let silent_crlf = assistant_result("Checked status.\r\n[SILENT]\r\n");
    let err = runner
        .deliver_result(
            &unowned_job,
            "run-unowned",
            &silent_crlf,
            &inbox_deliver(),
            None,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, CronError::InvalidJob(_)));
    assert_eq!(ack_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn runner_inbox_silent_gate_suppresses_markers_and_delivers_multiline_alert() {
    let dir = tempdir().unwrap();
    let cfg = inbox_config_in(dir.path(), "prof-a", InboxLimits::default());
    let (runner, ack_calls) = counted_inbox_runner(&cfg);
    let owner = tg_owner("chat-1", "user-1");
    let job = CronJob::new("0 9 * * *", "check status").with_owner(owner.clone());
    let deliver = inbox_deliver();

    for (run_id, body) in [
        ("run-crlf", "Checked status.\r\n  [SILENT]  \r\n"),
        ("run-tab", "[SILENT]\tnothing new"),
    ] {
        let res = assistant_result(body);
        runner
            .deliver_result(&job, run_id, &res, &deliver, Some(&owner))
            .await
            .unwrap();
    }
    assert_eq!(ack_calls.load(Ordering::SeqCst), 0);

    let alert = "[SILENT] marker note\nLatency alert: p99 > 2s";
    let alert_res = assistant_result(alert);
    runner
        .deliver_result(&job, "run-alert", &alert_res, &deliver, Some(&owner))
        .await
        .unwrap();
    assert_eq!(ack_calls.load(Ordering::SeqCst), 1);

    let store = CronInboxStore::open(&cfg.db_path, cfg.limits).unwrap();
    let scope = InboxOwnerScope::from_validated_owner("prof-a", &owner).unwrap();
    let items = store.list_for_owner(&scope, 10).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].output, alert);
}

#[test]
fn runner_no_agent_and_default_hermes_home_inbox_delivery_work() {
    let _lock = crate::test_env_lock();
    let home = tempdir().unwrap();
    let _home = EnvGuard::set("HERMES_HOME", home.path().to_str().unwrap());

    let runner = CronRunner::new(
        Arc::new(MockLlmProvider::Success),
        Arc::new(ToolRegistry::new()),
    );
    let owner = CronJobOwner::local_cli(vec!["read_file".into()]);
    let mut job = CronJob::new("* * * * *", "unused").with_owner(owner.clone());
    job.no_agent = true;
    job.script = Some("echo script-inbox-ok".into());
    job.deliver = Some(inbox_deliver());
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(runner.run_job(&job))
        .unwrap();

    let cfg = InboxDeliveryConfig::for_cron_dir(&home.path().join("cron"));
    let store = CronInboxStore::open(&cfg.db_path, cfg.limits).unwrap();
    let scope = InboxOwnerScope::from_validated_owner(&cfg.profile_id, &owner).unwrap();
    let items = store.list_for_owner(&scope, 10).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].output, "script-inbox-ok");
}

#[tokio::test]
async fn runner_rejects_ownerless_overrides_and_overflow_on_inbox_delivery() {
    let dir = tempdir().unwrap();
    let tight = InboxLimits {
        max_rows_per_owner: 1,
        max_rows_per_profile: 1,
        ..InboxLimits::default()
    };
    let cfg = inbox_config_in(dir.path(), "prof-b", tight);
    let runner = CronRunner::new(
        Arc::new(MockLlmProvider::Success),
        Arc::new(ToolRegistry::new()),
    )
    .with_inbox_config(cfg.clone());

    let alice = tg_owner("c1", "alice");
    let bob = tg_owner("c2", "bob");
    let job = CronJob::new("0 9 * * *", "ping").with_owner(alice.clone());
    let ok_result = AgentResult {
        messages: vec![Message::assistant("ok")],
        ..AgentResult::default()
    };

    let override_deliver = DeliverConfig {
        target: DeliverTarget::Inbox,
        platform: Some("victim-chat".into()),
    };
    assert!(runner
        .deliver_result(&job, "r1", &ok_result, &inbox_deliver(), None)
        .await
        .is_err());
    assert!(runner
        .deliver_error(&job, "r1", "boom", &override_deliver, Some(&alice))
        .await
        .is_err());

    let bob_job = CronJob::new("0 9 * * *", "bob ping").with_owner(bob.clone());
    runner
        .deliver_result(&job, "r1", &ok_result, &inbox_deliver(), Some(&alice))
        .await
        .unwrap();
    let err = runner
        .deliver_error(&bob_job, "r2", "bob boom", &inbox_deliver(), Some(&bob))
        .await
        .unwrap_err();
    assert!(matches!(err, CronError::Persistence(_)));
}

#[tokio::test]
async fn scheduler_persists_owned_inbox_errors_and_skips_ownerless_errors() {
    let dir = tempdir().unwrap();
    let cfg = inbox_config_in(dir.path(), "prof-s", InboxLimits::default());
    let runner = Arc::new(
        CronRunner::new(
            Arc::new(MockLlmProvider::Error),
            Arc::new(ToolRegistry::new()),
        )
        .with_inbox_config(cfg.clone()),
    );
    let persistence = Arc::new(FileJobPersistence::with_dir(dir.path().to_path_buf()));
    let mut scheduler = CronScheduler::new(persistence, runner);
    let (tx, mut rx) = broadcast::channel(8);
    scheduler.set_completion_broadcast(tx);

    let owner = tg_owner("chat-s", "user-s");
    let mut owned = CronJob::new("*/5 * * * * *", "fail owned").with_owner(owner.clone());
    owned.next_run = Some(Timestamp::now() - SignedDuration::from_secs(5));
    owned.deliver = Some(inbox_deliver());
    let owned_id = scheduler.create_job(owned).await.unwrap();

    assert!(scheduler.run_job(&owned_id).await.is_err());
    let manual_ev = tokio::time::timeout(Duration::from_secs(1), rx.recv())
        .await
        .expect("manual run completion event")
        .unwrap();
    assert!(!manual_ev.ok);

    assert_eq!(scheduler.tick_due_jobs().await, 1);
    let sched_ev = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(!sched_ev.ok);

    let store = CronInboxStore::open(&cfg.db_path, cfg.limits).unwrap();
    let scope = InboxOwnerScope::from_validated_owner("prof-s", &owner).unwrap();
    let items = store.list_for_owner(&scope, 10).unwrap();
    assert_eq!(items.len(), 2);
    assert!(items.iter().all(|i| i.kind == InboxItemKind::Error));

    let mut ownerless = CronJob::new("0 9 * * *", "legacy");
    ownerless.deliver = Some(DeliverConfig {
        target: DeliverTarget::Local,
        platform: None,
    });
    let legacy_id = scheduler.create_job(ownerless).await.unwrap();
    assert!(scheduler.run_job(&legacy_id).await.is_err());
}

#[tokio::test]
async fn scheduler_handles_inbox_error_delivery_quota_failure_gracefully() {
    let dir = tempdir().unwrap();
    let zero_quota = InboxLimits {
        max_rows_per_owner: 0,
        ..InboxLimits::default()
    };
    let cfg = inbox_config_in(dir.path(), "prof-q", zero_quota);
    let runner = Arc::new(
        CronRunner::new(
            Arc::new(MockLlmProvider::Error),
            Arc::new(ToolRegistry::new()),
        )
        .with_inbox_config(cfg.clone()),
    );
    let persistence = Arc::new(FileJobPersistence::with_dir(dir.path().to_path_buf()));
    let scheduler = CronScheduler::new(persistence, runner);

    let owner = tg_owner("chat-q", "user-q");
    let mut job = CronJob::new("0 9 * * *", "fail quota").with_owner(owner.clone());
    job.deliver = Some(inbox_deliver());
    let job_id = scheduler.create_job(job).await.unwrap();
    assert!(scheduler.run_job(&job_id).await.is_err());

    let store = CronInboxStore::open(&cfg.db_path, cfg.limits).unwrap();
    let scope = InboxOwnerScope::from_validated_owner("prof-q", &owner).unwrap();
    assert!(store.list_for_owner(&scope, 10).unwrap().is_empty());
}

#[path = "delivery_silent_tests.rs"]
mod silent_tests;
