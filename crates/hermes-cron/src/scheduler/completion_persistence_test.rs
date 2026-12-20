struct GatedCompletionPersistence {
    file: FileJobPersistence,
    gate_all_saves: std::sync::atomic::AtomicBool,
    saving: Notify,
    release_save: Notify,
}

#[async_trait::async_trait]
impl JobPersistence for GatedCompletionPersistence {
    async fn save_jobs(
        &self,
        jobs: &[CronJob],
    ) -> Result<(), crate::persistence::CronPersistenceError> {
        self.file.save_jobs(jobs).await
    }

    async fn load_jobs(&self) -> Result<Vec<CronJob>, crate::persistence::CronPersistenceError> {
        self.file.load_jobs().await
    }

    async fn save_job(
        &self,
        job: &CronJob,
    ) -> Result<(), crate::persistence::CronPersistenceError> {
        if self.gate_all_saves.load(Ordering::SeqCst) || job.last_run.is_some() {
            self.saving.notify_one();
            self.release_save.notified().await;
        }
        self.file.save_job(job).await
    }

    async fn delete_job(&self, id: &str) -> Result<(), crate::persistence::CronPersistenceError> {
        self.file.delete_job(id).await
    }
}

#[tokio::test]
async fn manual_completion_finishes_saving_before_job_removal() {
    use std::future::Future;
    use std::task::{Context, Waker};

    let dir = tempdir().expect("tempdir");
    let persistence = Arc::new(GatedCompletionPersistence {
        file: FileJobPersistence::with_dir(dir.path().to_path_buf()),
        gate_all_saves: std::sync::atomic::AtomicBool::new(false),
        saving: Notify::new(),
        release_save: Notify::new(),
    });
    let executor = Arc::new(BlockingTestExecutor::default());
    executor.release.add_permits(1);
    let scheduler = Arc::new(CronScheduler::new_with_executor(
        persistence.clone(),
        executor,
    ));
    let id = scheduler
        .create_job(due_test_job("manual completion and removal"))
        .await
        .expect("create job");

    let completion = {
        let scheduler = scheduler.clone();
        let id = id.clone();
        tokio::spawn(async move { scheduler.run_job(&id).await })
    };
    tokio::time::timeout(StdDuration::from_secs(2), persistence.saving.notified())
        .await
        .expect("completion reached persistence");

    assert!(
        scheduler.jobs.try_lock().is_err(),
        "the job map must stay locked until the completion save finishes"
    );
    let mut remove = std::pin::pin!(scheduler.remove_job(&id));
    assert!(
        remove
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending(),
        "removal must wait for the completion save"
    );
    persistence.release_save.notify_one();
    join_with_timeout(completion, "join completion")
        .await
        .expect("complete job");
    tokio::time::timeout(StdDuration::from_secs(2), remove)
        .await
        .expect("timed out waiting for remove job")
        .expect("remove job");
    assert!(scheduler.get_job(&id).await.is_none());
    assert!(persistence.load_jobs().await.expect("read jobs").is_empty());
    persistence.save_jobs(&[]).await.expect("save empty jobs");
}

async fn join_with_timeout<T>(handle: tokio::task::JoinHandle<T>, label: &str) -> T {
    join_with_timeout_in(handle, StdDuration::from_secs(2), label).await
}

async fn join_with_timeout_in<T>(
    mut handle: tokio::task::JoinHandle<T>,
    timeout: StdDuration,
    label: &str,
) -> T {
    let Ok(joined) = tokio::time::timeout(timeout, &mut handle).await else {
        handle.abort();
        panic!("timed out waiting for {label}");
    };
    joined.expect(label)
}

#[tokio::test]
#[should_panic(expected = "timed out waiting for pending")]
async fn join_with_timeout_aborts_and_panics_on_deadline() {
    let pending = tokio::spawn(std::future::pending::<()>());
    join_with_timeout_in(pending, StdDuration::from_millis(10), "pending").await;
}

struct BlockingManagedProvider {
    gate_next_reconcile: std::sync::atomic::AtomicBool,
    reconcile_entered: Notify,
    release_reconcile: Notify,
    armed_jobs: StdMutex<HashMap<String, JobStatus>>,
}

#[async_trait::async_trait]
impl ManagedCronProvider for BlockingManagedProvider {
    fn name(&self) -> &'static str {
        "blocking"
    }

    fn is_available(&self) -> bool {
        true
    }

    async fn reconcile(&self, jobs: Vec<CronJob>) -> Result<(), CronError> {
        if self.gate_next_reconcile.swap(false, Ordering::SeqCst) {
            self.reconcile_entered.notify_one();
            self.release_reconcile.notified().await;
        }
        let mut armed = self.armed_jobs.lock().expect("armed jobs");
        armed.clear();
        for job in jobs {
            armed.insert(job.id, job.status);
        }
        Ok(())
    }

    async fn cancel(&self, job_id: &str) -> Result<(), CronError> {
        self.armed_jobs.lock().expect("armed jobs").remove(job_id);
        Ok(())
    }
}

#[tokio::test]
async fn pause_and_resume_serialize_persistence_against_removal_and_updates() {
    use std::future::Future;
    use std::task::{Context, Waker};

    let dir = tempdir().expect("tempdir");
    let persistence = Arc::new(GatedCompletionPersistence {
        file: FileJobPersistence::with_dir(dir.path().to_path_buf()),
        gate_all_saves: std::sync::atomic::AtomicBool::new(false),
        saving: Notify::new(),
        release_save: Notify::new(),
    });
    let executor = Arc::new(BlockingTestExecutor::default());
    let scheduler = Arc::new(CronScheduler::new_with_executor(
        persistence.clone(),
        executor,
    ));

    // 1. Pause vs concurrent remove: removal waits for pause save and is never resurrected.
    let id_pause = scheduler
        .create_job(due_test_job("pause then remove"))
        .await
        .expect("create pause job");
    persistence.gate_all_saves.store(true, Ordering::SeqCst);
    let pause_task = {
        let scheduler = scheduler.clone();
        let id = id_pause.clone();
        tokio::spawn(async move { scheduler.pause_job(&id).await })
    };
    tokio::time::timeout(StdDuration::from_secs(2), persistence.saving.notified())
        .await
        .expect("pause reached persistence");
    assert!(
        scheduler.jobs.try_lock().is_err(),
        "job map must stay locked while pause_job persists"
    );
    let mut remove_pause = std::pin::pin!(scheduler.remove_job(&id_pause));
    assert!(
        remove_pause
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending(),
        "remove_job must wait for pause_job persistence"
    );
    persistence.release_save.notify_one();
    join_with_timeout(pause_task, "join pause")
        .await
        .expect("pause job");
    tokio::time::timeout(StdDuration::from_secs(2), remove_pause)
        .await
        .expect("remove paused job timed out")
        .expect("remove paused job");
    assert!(scheduler.get_job(&id_pause).await.is_none());
    assert!(persistence.load_jobs().await.expect("load jobs").is_empty());
    assert!(matches!(
        scheduler.remove_job(&id_pause).await,
        Err(CronError::JobNotFound(_))
    ));

    // 2. Resume vs concurrent remove: removal waits for resume save and is never resurrected.
    persistence.gate_all_saves.store(false, Ordering::SeqCst);
    let id_resume = scheduler
        .create_job(due_test_job("resume then remove"))
        .await
        .expect("create resume job");
    scheduler
        .pause_job(&id_resume)
        .await
        .expect("pause before resume");
    persistence.gate_all_saves.store(true, Ordering::SeqCst);
    let resume_task = {
        let scheduler = scheduler.clone();
        let id = id_resume.clone();
        tokio::spawn(async move { scheduler.resume_job(&id).await })
    };
    tokio::time::timeout(StdDuration::from_secs(2), persistence.saving.notified())
        .await
        .expect("resume reached persistence");
    assert!(
        scheduler.jobs.try_lock().is_err(),
        "job map must stay locked while resume_job persists"
    );
    let mut remove_resume = std::pin::pin!(scheduler.remove_job(&id_resume));
    assert!(
        remove_resume
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending(),
        "remove_job must wait for resume_job persistence"
    );
    persistence.release_save.notify_one();
    join_with_timeout(resume_task, "join resume")
        .await
        .expect("resume job");
    tokio::time::timeout(StdDuration::from_secs(2), remove_resume)
        .await
        .expect("remove resumed job timed out")
        .expect("remove resumed job");
    assert!(scheduler.get_job(&id_resume).await.is_none());
    assert!(persistence.load_jobs().await.expect("load jobs").is_empty());

    // A stale edit waits for the pause and cannot silently reactivate the job.
    persistence.gate_all_saves.store(false, Ordering::SeqCst);
    let id_update = scheduler
        .create_job(due_test_job("original prompt"))
        .await
        .expect("create update job");
    let mut updated_job = scheduler.get_job(&id_update).await.expect("get update job");
    updated_job.prompt = "updated prompt".into();
    updated_job.status = JobStatus::Active;

    persistence.gate_all_saves.store(true, Ordering::SeqCst);
    let pause_for_update = {
        let scheduler = scheduler.clone();
        let id = id_update.clone();
        tokio::spawn(async move { scheduler.pause_job(&id).await })
    };
    tokio::time::timeout(StdDuration::from_secs(2), persistence.saving.notified())
        .await
        .expect("pause reached persistence before update");
    assert!(
        scheduler.jobs.try_lock().is_err(),
        "job map must stay locked while pause_job persists before update"
    );
    let mut update_fut = std::pin::pin!(scheduler.update_job(&id_update, updated_job));
    assert!(
        update_fut
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending(),
        "update_job must wait for pause_job persistence"
    );
    persistence.gate_all_saves.store(false, Ordering::SeqCst);
    persistence.release_save.notify_one();
    join_with_timeout(pause_for_update, "join pause before update")
        .await
        .expect("pause before update");
    tokio::time::timeout(StdDuration::from_secs(2), update_fut)
        .await
        .expect("update after pause timed out")
        .expect_err("a stale update must not undo a pause");

    let mem_job = scheduler
        .get_job(&id_update)
        .await
        .expect("updated job in memory");
    assert_eq!(mem_job.prompt, "original prompt");
    assert_eq!(mem_job.status, JobStatus::Paused);
    let disk_jobs = persistence.load_jobs().await.expect("load updated jobs");
    assert_eq!(disk_jobs, vec![mem_job]);
}

#[tokio::test]
async fn managed_provider_sync_lock_serializes_concurrent_finish_pause_and_resume() {
    let dir = tempdir().expect("tempdir");
    let persistence = Arc::new(FileJobPersistence::with_dir(dir.path().to_path_buf()));
    let executor = Arc::new(BlockingTestExecutor::default());
    let provider = Arc::new(BlockingManagedProvider {
        gate_next_reconcile: std::sync::atomic::AtomicBool::new(false),
        reconcile_entered: Notify::new(),
        release_reconcile: Notify::new(),
        armed_jobs: StdMutex::new(HashMap::new()),
    });
    assert_eq!(provider.name(), "blocking");
    let scheduler = Arc::new(CronScheduler::new_with_executor_and_managed_provider(
        persistence.clone(),
        executor.clone(),
        Some(provider.clone()),
    ));

    let id = scheduler
        .create_job(due_test_job("provider sync ordering"))
        .await
        .expect("create job");

    // 1. Concurrent finish_scheduled_job reconcile vs pause_job cancel:
    //    pause_job waits for provider_sync_lock so stale reconcile cannot re-arm a paused job.
    provider.gate_next_reconcile.store(true, Ordering::SeqCst);
    assert!(scheduler
        .fire_managed_job(&id, None)
        .await
        .expect("fire managed job"));
    executor.release.add_permits(1);
    tokio::time::timeout(
        StdDuration::from_secs(2),
        provider.reconcile_entered.notified(),
    )
    .await
    .expect("finish_scheduled_job entered provider.reconcile");
    assert!(
        scheduler.provider_sync_lock.try_lock().is_err(),
        "provider_sync_lock must stay locked while finish_scheduled_job reconciles"
    );

    let pause_task = {
        let scheduler = CronScheduler::new_with_executor_and_managed_provider(
            persistence.clone(), executor.clone(), Some(provider.clone()),
        );
        let id = id.clone();
        tokio::spawn(async move { scheduler.pause_job(&id).await })
    };
    async fn wait_for<F, Fut>(label: &str, mut cond: F)
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        tokio::time::timeout(StdDuration::from_secs(2), async {
            while !cond().await {
                sleep(StdDuration::from_millis(5)).await;
            }
        })
        .await
        .expect(label);
    }
    wait_for("pause_job persisted paused status", || async {
        scheduler.get_job(&id).await.map(|j| j.status) == Some(JobStatus::Paused)
    })
    .await;
    assert!(
        !pause_task.is_finished(),
        "pause_job must wait for provider_sync_lock before cancelling"
    );

    let mut cleared = std::pin::pin!(wait_for("managed run cleared", || async {
        !scheduler.running_job_ids.lock().unwrap().contains(&id)
    }));
    assert!(
        futures::poll!(cleared.as_mut()).is_pending(),
        "the run must stay reserved until reconciliation finishes"
    );
    provider.release_reconcile.notify_one();
    join_with_timeout(pause_task, "join pause during finish")
        .await
        .expect("pause job");
    cleared.await;

    assert!(
        !provider.armed_jobs.lock().expect("armed").contains_key(&id),
        "final provider state must stay cancelled after concurrent finish and pause"
    );
    let persisted = persistence.load_jobs().await.expect("load persisted jobs");
    assert_eq!(persisted.len(), 1);
    assert_eq!(persisted[0].status, JobStatus::Paused);

    // 2. Concurrent pause_job vs resume_job:
    //    if pause_job reaches cancel after resume_job marks the job Active, cancel is skipped.
    scheduler.resume_job(&id).await.expect("resume before race");
    let hold_sync = scheduler.provider_sync_lock.lock().await;
    let stale_pause = {
        let scheduler = scheduler.clone();
        let id = id.clone();
        tokio::spawn(async move { scheduler.pause_job(&id).await })
    };
    wait_for("stale pause persisted paused status", || async {
        scheduler.get_job(&id).await.map(|j| j.status) == Some(JobStatus::Paused)
    })
    .await;

    let resume_after_pause = {
        let scheduler = scheduler.clone();
        let id = id.clone();
        tokio::spawn(async move { scheduler.resume_job(&id).await })
    };
    wait_for("resume persisted active status", || async {
        scheduler.get_job(&id).await.map(|j| j.status) == Some(JobStatus::Active)
    })
    .await;

    drop(hold_sync);
    join_with_timeout(stale_pause, "join stale pause")
        .await
        .expect("stale pause");
    join_with_timeout(resume_after_pause, "join resume after pause")
        .await
        .expect("resume after pause");

    assert_eq!(
        provider.armed_jobs.lock().expect("armed").get(&id),
        Some(&JobStatus::Active),
        "final provider state must stay Active after pause followed by resume"
    );
    let persisted = persistence.load_jobs().await.expect("load resumed jobs");
    assert_eq!(persisted.len(), 1);
    assert_eq!(persisted[0].status, JobStatus::Active);
}

#[derive(Default)]
struct RecoveringTestExecutor {
    attempts: AtomicUsize,
    deliveries: StdMutex<Vec<(String, crate::job::DeliverConfig)>>,
}

#[async_trait::async_trait]
impl CronJobExecutor for RecoveringTestExecutor {
    async fn run_job(&self, _job: &CronJob, _run_id: &str) -> Result<AgentResult, CronError> {
        let attempt = self.attempts.fetch_add(1, Ordering::SeqCst);
        if attempt < 2 {
            return Err(CronError::Scheduler("fixture execution failed".into()));
        }
        Ok(AgentResult {
            messages: vec![
                Message::assistant("Earlier answer"),
                Message::assistant("é".repeat(32_001)),
                Message::user("Fixture note"),
            ],
            finished_naturally: true,
            total_turns: 2,
            ..AgentResult::default()
        })
    }

    async fn deliver_error(
        &self,
        _job: &CronJob,
        _run_id: &str,
        error: &str,
        target: &crate::job::DeliverConfig,
        _owner: &crate::owner::CronJobOwner,
    ) -> Result<(), CronError> {
        self.deliveries
            .lock()
            .unwrap()
            .push((error.to_owned(), target.clone()));
        Err(CronError::Scheduler("fixture delivery failed".into()))
    }
}

#[tokio::test]
async fn cron_completion_reports_failures_and_persists_manual_recovery() {
    let dir = tempdir().unwrap();
    let persistence = Arc::new(FileJobPersistence::with_dir(dir.path().to_path_buf()));
    let executor = Arc::new(RecoveringTestExecutor::default());
    let mut scheduler = CronScheduler::new_with_executor(persistence.clone(), executor.clone());
    let (sender, mut events) = broadcast::channel(3);
    scheduler.set_completion_broadcast(sender);
    let mut job = due_test_job("Read the fixture").with_owner(
        crate::owner::CronJobOwner::local_cli(vec!["read_file".into()]),
    );
    let prior_runs = 2;
    job.run_count = prior_runs;
    let delivery = crate::job::DeliverConfig {
        target: crate::job::DeliverTarget::Local,
        platform: None,
    };
    job.deliver = Some(delivery.clone());
    let id = scheduler.create_job(job).await.unwrap();

    let error = scheduler.run_job(&id).await.unwrap_err();
    let execution_error = "Scheduler error: fixture execution failed";
    assert_eq!(error.to_string(), execution_error);
    let manual_error = events.try_recv().unwrap();
    assert_eq!(manual_error.trigger, "manual");
    assert_eq!(manual_error.job_id, id);
    assert!(!manual_error.ok);
    assert_eq!(manual_error.error.as_deref(), Some(execution_error));
    assert_eq!(
        scheduler.get_job(&id).await.unwrap().status,
        JobStatus::Active
    );

    assert_eq!(scheduler.tick_due_jobs().await, 1);
    let scheduled_error = tokio::time::timeout(StdDuration::from_secs(5), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(scheduled_error.trigger, "schedule");
    assert_eq!(scheduled_error.job_id, id);
    assert!(!scheduled_error.ok);
    assert_eq!(scheduled_error.error.as_deref(), Some(execution_error));
    wait_for_idle(&scheduler, &id).await;
    assert_eq!(
        scheduler.get_job(&id).await.unwrap().status,
        JobStatus::Failed
    );
    assert_eq!(
        persistence.load_jobs().await.unwrap()[0].status,
        JobStatus::Failed
    );

    let result = scheduler.run_job(&id).await.unwrap();
    assert_eq!(result.total_turns, 2);
    let recovered = events.try_recv().unwrap();
    assert_eq!(recovered.trigger, "manual");
    assert_eq!(recovered.job_id, id);
    assert!(recovered.ok);
    assert_eq!(recovered.total_turns, Some(2));
    assert_eq!(
        recovered.assistant_snippet.unwrap(),
        "é".repeat(2_000) + "…"
    );
    let job = scheduler.get_job(&id).await.unwrap();
    assert_eq!(job.status, JobStatus::Active);
    assert_eq!(job.run_count, prior_runs);
    assert!(job.last_run.is_some());
    assert_eq!(
        job.last_output.as_deref(),
        Some(("é".repeat(32_000) + "…").as_str())
    );
    assert_eq!(persistence.load_jobs().await.unwrap(), [job]);
    assert_eq!(
        *executor.deliveries.lock().unwrap(),
        vec![(execution_error.to_owned(), delivery); 2]
    );
}
