#[tokio::test]
async fn storage_lock_deadline_does_not_dispatch_or_prevent_a_retry() {
    let executor = Arc::new(BlockingTestExecutor::default());
    let (scheduler, _dir) = make_executor_scheduler(executor.clone());
    let id = scheduler.create_job(due_test_job("lock retry")).await.unwrap();
    let lock = store_lock(scheduler.persistence.as_ref(), "store.lock").await.unwrap();
    let pending = scheduler.current_jobs();
    tokio::pin!(pending);
    tokio::time::pause();
    tokio::select! {
        result = &mut pending => panic!("unexpected storage result: {:?}", result.err()),
        _ = tokio::time::sleep(StdDuration::from_secs(1)) => {}
    }
    tokio::time::advance(StdDuration::from_secs(11)).await;
    assert!(matches!(pending.await, Err(CronError::Persistence(message)) if message.contains("timed out")));
    assert_eq!(scheduler.tick_due_jobs().await, 0);
    assert_eq!(executor.started.load(Ordering::SeqCst), 0);
    tokio::time::resume();
    drop(lock);
    scheduler.load_persisted_jobs().await.unwrap();
    executor.release.add_permits(1);
    assert_eq!(scheduler.tick_due_jobs().await, 1);
    wait_for_idle(&scheduler, &id).await;
}

#[tokio::test]
async fn a_storage_error_never_dispatches_a_job_or_overwrites_a_lost_claim() {
    let exec = Arc::new(BlockingTestExecutor::default());
    let (scheduler, _dir) = make_executor_scheduler(exec.clone());
    let id = scheduler.create_job(due_test_job("lease")).await.unwrap();
    let locks = scheduler.persistence.coordination_dir().unwrap();
    let job_lock = locks.join(format!("job-{id}.lock"));
    std::fs::remove_file(&job_lock).unwrap();
    std::fs::create_dir(&job_lock).unwrap();
    assert_eq!(scheduler.tick_due_jobs().await, 0);
    std::fs::remove_dir(&job_lock).unwrap();
    assert_eq!(scheduler.tick_due_jobs().await, 1);
    wait_for_count(&exec.started, 1).await;

    let store_lock = locks.join("store.lock");
    std::fs::remove_file(&store_lock).unwrap();
    std::fs::create_dir(&store_lock).unwrap();
    assert_eq!(scheduler.tick_due_jobs().await, 0);
    exec.release.add_permits(1);
    wait_for_idle(&scheduler, &id).await;
    std::fs::remove_dir(&store_lock).unwrap();
    assert!(scheduler.get_job(&id).await.unwrap().scheduled_claim.is_some());
    assert_eq!(scheduler.tick_due_jobs().await, 0);
    assert_eq!(scheduler.get_job(&id).await.unwrap().status, JobStatus::Failed);
    assert_eq!(exec.started.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_post_commit_store_timeout_reports_the_saved_job_and_allows_reconciliation() {
    let provider = Arc::new(RecordingManagedProvider::default());
    let (scheduler, _dir) = make_executor_scheduler_with_provider(Arc::default(), provider.clone());
    let blocked = scheduler.provider_sync_lock.lock().await;
    let job = due_test_job("report sync failure");
    let id = job.id.clone();
    let writer = scheduler.clone();
    let create = tokio::spawn(async move { writer.create_job(job).await });
    tokio::time::timeout(StdDuration::from_secs(5), async {
        while !scheduler.jobs.lock().await.contains_key(&id) {
            tokio::task::yield_now().await;
        }
    }).await.expect("job committed before sync");
    let lock = store_lock(scheduler.persistence.as_ref(), "store.lock").await.unwrap();
    tokio::time::pause();
    drop(blocked);
    let error = create.await.unwrap().unwrap_err().to_string();
    tokio::time::resume();
    assert!(error.contains(&id) && error.contains("saved") && error.contains("timed out"), "{error}");
    assert_eq!(provider.reconcile_count(), 0);
    drop(lock);
    assert!(scheduler.get_job(&id).await.is_some());
    scheduler.reconcile_managed_provider().await;
    assert_eq!(*provider.reconciles.lock().unwrap(), vec![vec![id]]);
}

#[tokio::test]
async fn failed_scheduled_save_keeps_the_cached_claim_when_refresh_also_fails() {
    let dir = tempdir().unwrap();
    let persistence = Arc::new(ToggleFailSavePersistence {
        inner: FileJobPersistence::with_dir(dir.path().to_owned()),
        coordinated: true,
        fail_save: std::sync::atomic::AtomicBool::new(false),
    });
    let executor = Arc::new(BlockingTestExecutor::default());
    let scheduler = CronScheduler::new_with_executor(persistence.clone(), executor.clone());
    let id = scheduler.create_job(due_test_job("failed completion")).await.unwrap();
    assert_eq!(scheduler.tick_due_jobs().await, 1);
    wait_for_count(&executor.started, 1).await;
    let claimed = persistence.load_jobs().await.unwrap();
    assert!(claimed[0].scheduled_claim.is_some());
    persistence.fail_save.store(true, Ordering::SeqCst);
    executor.release.add_permits(1);
    wait_for_idle(&scheduler, &id).await;
    assert_eq!(persistence.load_jobs().await.unwrap(), claimed);

    let lock = persistence.coordination_dir().unwrap().join("store.lock");
    std::fs::remove_file(&lock).unwrap();
    std::fs::create_dir(&lock).unwrap();
    assert_eq!(scheduler.list_jobs().await, claimed);
    assert_eq!(scheduler.get_job(&id).await.as_ref(), claimed.first());
}

#[tokio::test]
async fn manual_completion_reports_a_failed_save_and_releases_the_lease() {
    let dir = tempdir().unwrap();
    let persistence = Arc::new(ToggleFailSavePersistence {
        inner: FileJobPersistence::with_dir(dir.path().to_owned()),
        coordinated: false,
        fail_save: std::sync::atomic::AtomicBool::new(false),
    });
    let executor = Arc::new(BlockingTestExecutor::default());
    let scheduler = CronScheduler::new_with_executor(persistence.clone(), executor.clone());
    let id = scheduler.create_job(due_test_job("save")).await.unwrap();
    let original = persistence.load_jobs().await.unwrap();
    persistence.fail_save.store(true, Ordering::SeqCst);
    executor.release.add_permits(1);
    assert!(matches!(scheduler.run_job(&id).await, Err(CronError::Persistence(_))));
    assert_eq!(executor.completed.load(Ordering::SeqCst), 1);
    assert_eq!(persistence.load_jobs().await.unwrap(), original);
    assert_eq!(scheduler.list_jobs().await, original);
    assert!(scheduler.running_job_ids.lock().unwrap().is_empty());
    persistence.fail_save.store(false, Ordering::SeqCst);
    scheduler.run_job(&id).await.unwrap();
}

#[tokio::test]
async fn retry_after_interruption_preserves_a_peers_replacement_occurrence() {
    for (sqlite, legacy) in [(false, false), (true, false), (false, true), (true, true)] {
        let dir = tempdir().unwrap();
        let executor = Arc::new(BlockingTestExecutor::default());
        let scheduler = || CronScheduler::new_with_executor(durable_store(&dir, sqlite), executor.clone());
        let a = scheduler();
        let b = scheduler();
        let mut job = due_test_job("interrupted before an edit");
        job.repeat = Some(1);
        if legacy {
            job.mark_failed();
        } else {
            job.scheduled_claim = job.next_run;
        }
        a.persistence.save_job(&job).await.unwrap();
        assert_eq!(a.tick_due_jobs().await, 0);
        let mut edit = b.get_job(&job.id).await.unwrap();
        assert_eq!(edit.status, JobStatus::Failed);
        assert_eq!(edit.scheduled_claim, job.scheduled_claim);
        let replacement = job.next_run.unwrap() - SignedDuration::from_secs(60);
        edit.next_run = Some(replacement);
        b.update_job(&job.id, edit).await.unwrap();

        executor.release.add_permits(2);
        a.run_job(&job.id).await.unwrap();
        let restarted = scheduler();
        let saved = restarted.get_job(&job.id).await.unwrap();
        assert_eq!(saved.status, JobStatus::Active);
        assert_eq!(saved.next_run, Some(replacement));
        assert!(saved.scheduled_claim.is_none());
        assert_eq!(restarted.tick_due_jobs().await, 1);
        wait_for_idle(&restarted, &job.id).await;
        assert_eq!(b.tick_due_jobs().await, 0);
        assert_eq!(executor.started.load(Ordering::SeqCst), 2);
    }
}

#[tokio::test]
async fn manual_delivery_failure_still_records_execution_across_restart() {
    let executor = Arc::new(BlockingTestExecutor {
        fail_delivery: true,
        ..Default::default()
    });
    let (scheduler, dir) = make_executor_scheduler(executor.clone());
    let mut source = due_test_job("deliver");
    source.last_output = Some("result from an earlier run".into());
    let id = scheduler.create_job(source).await.unwrap();
    let before = scheduler.persistence.load_jobs().await.unwrap();
    assert_eq!(before[0].last_output.as_deref(), Some("result from an earlier run"));
    executor.release.add_permits(1);
    assert!(matches!(scheduler.run_job(&id).await, Err(CronError::Delivery(_))));
    let restarted = CronScheduler::new_with_executor(
        Arc::new(FileJobPersistence::with_dir(dir.path().to_owned())),
        executor.clone(),
    );
    let saved = restarted.get_job(&id).await.unwrap();
    assert!(saved.last_run.is_some());
    assert!(saved.last_output.is_none());
    assert_eq!(saved.run_count, 0);
    let mut dependent = due_test_job("summarise");
    dependent.context_from = Some(vec![id]);
    let dependent_id = restarted.create_job(dependent).await.unwrap();
    assert!(matches!(restarted.run_job(&dependent_id).await, Err(CronError::Delivery(_))));
    assert_eq!(executor.recorded_prompts(), ["deliver", "summarise"]);
}
