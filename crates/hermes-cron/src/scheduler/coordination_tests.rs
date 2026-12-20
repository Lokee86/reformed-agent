async fn wait_for_idle(scheduler: &CronScheduler, id: &str) {
    tokio::time::timeout(StdDuration::from_secs(5), async {
        while scheduler.running_job_ids.lock().unwrap().contains(id) {
            sleep(StdDuration::from_millis(5)).await;
        }
    })
    .await
    .expect("job completion");
}

fn durable_store(dir: &tempfile::TempDir, sqlite: bool) -> Arc<dyn JobPersistence> {
    if sqlite {
        Arc::new(crate::persistence::SqliteJobPersistence::with_path(
            dir.path().join("scheduled.db"),
        ))
    } else {
        Arc::new(FileJobPersistence::with_dir(dir.path().to_owned()))
    }
}

#[tokio::test]
async fn manual_recovery_consumes_the_interrupted_time_even_when_paused() {
    for sqlite in [false, true] {
        let dir = tempdir().unwrap();
        let executor = Arc::new(BlockingTestExecutor::default());
        let scheduler = || CronScheduler::new_with_executor(durable_store(&dir, sqlite), executor.clone());
        let a = scheduler();
        let b = scheduler();
        let mut job = due_test_job("paused during recovery");
        job.schedule = "0 0 1 1 *".into();
        job.scheduled_claim = job.next_run;
        a.persistence.save_job(&job).await.unwrap();
        let id = job.id.clone();
        let run = tokio::spawn(async move { a.run_job(&id).await });
        wait_for_count(&executor.started, 1).await;
        b.pause_job(&job.id).await.unwrap();
        executor.release.add_permits(1);
        join_with_timeout(run, "manual recovery").await.unwrap();

        let restarted = scheduler();
        let mut saved = restarted.get_job(&job.id).await.unwrap();
        assert_eq!(saved.status, JobStatus::Paused);
        assert!(saved.scheduled_claim.is_none());
        assert!(saved.next_run > job.next_run);
        saved.status = JobStatus::Active;
        restarted.update_job(&job.id, saved).await.unwrap();
        assert_eq!(b.tick_due_jobs().await, 0);
        assert_eq!(executor.started.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn two_schedulers_observe_pauses_removals_edits_and_one_shot_completion() {
    for sqlite in [false, true] {
        let dir = tempdir().unwrap();
        let store = || durable_store(&dir, sqlite);
        let executor = Arc::new(BlockingTestExecutor::default());
        let a = CronScheduler::new_with_executor(store(), executor.clone());
        let b = CronScheduler::new_with_executor(store(), executor.clone());
        let mut one = due_test_job("the long road to Zihuatanejo");
        one.repeat = Some(1);
        let id = one.id.clone();
        let (first, second) = tokio::join!(a.create_job(one.clone()), b.create_job(one.clone()));
        assert!(matches!(
            (&first, &second),
            (Ok(_), Err(CronError::JobAlreadyExists(_)))
                | (Err(CronError::JobAlreadyExists(_)), Ok(_))
        ));
        a.load_persisted_jobs().await.unwrap();
        let mut stale = a.get_job(&id).await.unwrap();
        b.pause_job(&id).await.unwrap();
        stale.prompt = "stale edit".into();
        assert!(matches!(
            a.update_job(&id, stale.clone()).await,
            Err(CronError::InvalidJob(_))
        ));
        assert_eq!(a.tick_due_jobs().await, 0);
        b.remove_job(&id).await.unwrap();
        assert_eq!(a.tick_due_jobs().await, 0);
        assert!(a.get_job(&id).await.is_none());
        one.prompt = "replacement".into();
        b.create_job(one).await.unwrap();
        assert!(matches!(
            a.update_job(&id, stale).await,
            Err(CronError::InvalidJob(_))
        ));
        assert_eq!(b.get_job(&id).await.unwrap().prompt, "replacement");
        let (x, y) = tokio::join!(a.tick_due_jobs(), b.tick_due_jobs());
        assert_eq!(x + y, 1);
        wait_for_count(&executor.started, 1).await;
        assert!(b.run_job(&id).await.is_err());
        assert_eq!(b.tick_due_jobs().await, 0);
        b.pause_job(&id).await.unwrap();
        executor.release.add_permits(1);
        wait_for_idle(&a, &id).await;
        wait_for_idle(&b, &id).await;
        assert_eq!(a.get_job(&id).await.unwrap().status, JobStatus::Completed);
        assert!(matches!(
            b.run_job(&id).await,
            Err(CronError::JobCompleted(_))
        ));
        assert_eq!(b.tick_due_jobs().await, 0);
        assert_eq!(executor.started.load(Ordering::SeqCst), 1);

        // The executor returns its permit on completion. Block each new run independently.
        executor.release.try_acquire().unwrap().forget();
        let id = a.create_job(due_test_job("will be removed")).await.unwrap();
        assert_eq!(a.tick_due_jobs().await, 1);
        wait_for_count(&executor.started, 2).await;
        assert_eq!(executor.completed.load(Ordering::SeqCst), 1);
        b.remove_job(&id).await.unwrap();
        executor.release.add_permits(1);
        wait_for_idle(&a, &id).await;
        assert!(b.get_job(&id).await.is_none());

        executor.release.try_acquire().unwrap().forget();
        let id = a.create_job(due_test_job("before")).await.unwrap();
        assert_eq!(a.tick_due_jobs().await, 1);
        wait_for_count(&executor.started, 3).await;
        assert_eq!(executor.completed.load(Ordering::SeqCst), 2);
        let mut edited = b.get_job(&id).await.unwrap();
        let old = edited.next_run;
        edited.schedule = "30 * * * *".into();
        edited.prompt = "after".into();
        b.update_job(&id, edited).await.unwrap();
        let next = b.get_job(&id).await.unwrap().next_run;
        assert_ne!(old, next);
        b.pause_job(&id).await.unwrap();
        executor.release.add_permits(1);
        wait_for_idle(&a, &id).await;
        let saved = b.get_job(&id).await.unwrap();
        assert_eq!(
            (saved.status, saved.next_run, saved.run_count),
            (JobStatus::Paused, next, 1)
        );
        assert_eq!(saved.prompt, "after");
        assert!(saved.scheduled_claim.is_none());
    }
}

#[tokio::test]
async fn cancelled_manual_run_releases_lease_and_recovery_advances_only_a_failed_job() {
    let executor = Arc::new(BlockingTestExecutor::default());
    let (sched, dir) = make_executor_scheduler(executor.clone());
    let peer = CronScheduler::new_with_executor(
        Arc::new(FileJobPersistence::with_dir(dir.path().to_owned())),
        executor.clone(),
    );
    let mut failed = due_test_job("recover");
    failed.schedule = "0 0 1 1 *".into();
    failed.mark_failed();
    let id = sched.create_job(failed).await.unwrap();
    {
        let pending = sched.run_job(&id);
        tokio::pin!(pending);
        tokio::select! {
            r=&mut pending=>panic!("run unexpectedly returned {r:?}"),
            s=executor.started_signal.acquire()=>s.unwrap().forget(),
        }
    }
    assert!(matches!(
        sched.run_job(&id).await,
        Err(CronError::Scheduler(_))
    ));
    let mut edited = peer.get_job(&id).await.unwrap();
    edited.status = JobStatus::Active;
    peer.update_job(&id, edited).await.unwrap();
    assert_eq!(peer.tick_due_jobs().await, 0);
    assert!(peer.run_job(&id).await.is_err());
    assert_eq!(executor.started.load(Ordering::SeqCst), 1);
    let mut retry = peer.get_job(&id).await.unwrap();
    retry.mark_failed();
    peer.update_job(&id, retry).await.unwrap();
    executor.release.add_permits(1);
    wait_for_idle(&sched, &id).await;
    let future = sched.get_job(&id).await.unwrap().next_run;
    executor.release.add_permits(1);
    sched.run_job(&id).await.unwrap();
    let active = sched.get_job(&id).await.unwrap();
    assert_eq!(active.next_run, future);
    assert_eq!(active.status, JobStatus::Active);
    assert!(active.next_run.unwrap() > Timestamp::now());
    assert_eq!(sched.tick_due_jobs().await, 0);
    assert_eq!(active.run_count, 0);
}

#[tokio::test]
async fn cancelling_a_manual_waiter_during_persistence_keeps_the_run_reserved() {
    let dir = tempdir().unwrap();
    let persistence = Arc::new(GatedCompletionPersistence {
        file: FileJobPersistence::with_dir(dir.path().to_path_buf()),
        gate_all_saves: std::sync::atomic::AtomicBool::new(false),
        saving: Notify::new(),
        release_save: Notify::new(),
    });
    let executor = Arc::new(BlockingTestExecutor::default());
    executor.release.add_permits(1);
    let scheduler = CronScheduler::new_with_executor(persistence.clone(), executor);
    let id = scheduler
        .create_job(due_test_job("finish saving"))
        .await
        .unwrap();
    {
        tokio::select! {
            result = scheduler.run_job(&id) => panic!("unexpected {result:?}"),
            _ = persistence.saving.notified() => (),
        }
    }
    assert!(scheduler.running_job_ids.lock().unwrap().contains(&id));
    persistence.release_save.notify_one();
    wait_for_idle(&scheduler, &id).await;
    assert!(scheduler.get_job(&id).await.unwrap().last_run.is_some());
    assert!(persistence.load_jobs().await.unwrap()[0].last_run.is_some());
}

#[tokio::test]
async fn lease_rejects_invalid_or_already_running_jobs_and_releases_on_error() {
    let (scheduler, _dir) = make_executor_scheduler(Arc::default());
    let store = scheduler.persistence.as_ref();
    let running = &scheduler.running_job_ids;
    scheduler.load_persisted_jobs().await.unwrap();
    assert!(matches!(
        RunLease::claim(running, store, "../outside").await,
        Err(CronError::InvalidJob(_))
    ));
    let mut job = due_test_job("missing date");
    running.lock().unwrap().insert(job.id.clone());
    assert!(RunLease::claim(running, store, &job.id).await.unwrap().is_none());
    running.lock().unwrap().clear();
    job.next_run = None;
    assert!(matches!(
        RunLease::scheduled(running, store, &mut job).await,
        Err(CronError::InvalidJob(_))
    ));
    assert!(running.lock().unwrap().is_empty());
    assert!(RunLease::claim(running, store, &job.id).await.unwrap().is_some());
}

#[tokio::test]
async fn changing_a_schedule_during_execution_keeps_the_new_occurrence() {
    for fail in [false, true] {
        let executor = Arc::new(BlockingTestExecutor::default());
        let (mut a, dir) = make_executor_scheduler(executor.clone());
        let b = CronScheduler::new_with_executor(
            Arc::new(FileJobPersistence::with_dir(dir.path().to_owned())),
            executor.clone(),
        );
        let (sender, mut events) = broadcast::channel(1);
        a.set_completion_broadcast(sender);
        let id = a.create_job(due_test_job("before")).await.unwrap();
        assert_eq!(a.tick_due_jobs().await, 1);
        wait_for_count(&executor.started, 1).await;
        if !fail {
            b.pause_job(&id).await.unwrap();
        }
        let mut edit = b.get_job(&id).await.unwrap();
        edit.schedule = "0 4 * * *".into();
        b.update_job(&id, edit).await.unwrap();
        let mut next = b.get_job(&id).await.unwrap();
        if fail {
            executor.release.close();
        } else {
            next.status = JobStatus::Active;
            b.update_job(&id, next.clone()).await.unwrap();
            executor.release.add_permits(1);
        }
        wait_for_idle(&a, &id).await;
        let stored = b.get_job(&id).await.unwrap();
        let event = events.try_recv().unwrap();
        assert_eq!(event.ok, !fail);
        if fail {
            let cause = executor.release.acquire().await.unwrap_err();
            assert_eq!(event.error, Some(format!("Scheduler error: test semaphore closed: {cause}")));
        }
        assert_eq!(stored.status, JobStatus::Active);
        assert_eq!(stored.next_run, next.next_run);
        assert!(stored.scheduled_claim.is_none());
        assert_eq!(b.tick_due_jobs().await, 0);
    }
}

#[tokio::test]
async fn a_slow_provider_cannot_drop_another_schedulers_edit() {
    let dir = tempdir().unwrap();
    let provider = Arc::new(BlockingManagedProvider {
        gate_next_reconcile: std::sync::atomic::AtomicBool::new(true),
        reconcile_entered: Notify::new(),
        release_reconcile: Notify::new(),
        armed_jobs: StdMutex::new(HashMap::new()),
    });
    let scheduler = || CronScheduler::new_with_executor_and_managed_provider(
        Arc::new(FileJobPersistence::with_dir(dir.path().to_owned())),
        Arc::new(BlockingTestExecutor::default()),
        Some(provider.clone()),
    );
    let a = scheduler();
    let b = scheduler();
    let first = tokio::spawn(async move { a.reconcile_managed_provider().await });
    provider.reconcile_entered.notified().await;
    let job = due_test_job("created whilst reconciling");
    let id = job.id.clone();
    let observer = scheduler();
    let second = tokio::spawn(async move { b.create_job(job).await });
    tokio::time::timeout(StdDuration::from_secs(5), async {
        while observer.get_job(&id).await.is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("job saved whilst reconciling");
    tokio::time::pause();
    tokio::time::advance(StdDuration::from_secs(11)).await;
    tokio::time::resume();
    provider.release_reconcile.notify_one();
    join_with_timeout(first, "initial reconcile").await;
    join_with_timeout(second, "new job").await.unwrap();
    assert_eq!(provider.armed_jobs.lock().unwrap().get(&id), Some(&JobStatus::Active));
}

#[tokio::test]
async fn completion_respects_a_new_schedule_or_replacement() {
    let exec = Arc::new(BlockingTestExecutor::default());
    let (scheduler, _dir) = make_executor_scheduler(exec.clone());
    let id = scheduler.create_job(due_test_job("before")).await.unwrap();
    assert_eq!(scheduler.tick_due_jobs().await, 1);
    wait_for_count(&exec.started, 1).await;
    let mut edited = scheduler.get_job(&id).await.unwrap();
    edited.schedule = "0 4 * * *".into();
    scheduler.update_job(&id, edited).await.unwrap();
    let edited = scheduler.get_job(&id).await.unwrap();
    exec.release.add_permits(1);
    wait_for_idle(&scheduler, &id).await;
    let saved = scheduler.get_job(&id).await.unwrap();
    assert_eq!(saved.next_run, edited.next_run);
    assert_eq!(saved.run_count, 1);

    exec.release.try_acquire().unwrap().forget();
    let id = scheduler.create_job(due_test_job("old")).await.unwrap();
    assert_eq!(scheduler.tick_due_jobs().await, 1);
    wait_for_count(&exec.started, 2).await;
    let mut replacement = due_test_job("replacement");
    replacement.id = id.clone();
    scheduler.persistence.save_job(&replacement).await.unwrap();
    exec.release.add_permits(1);
    wait_for_idle(&scheduler, &id).await;
    let saved = scheduler.get_job(&id).await.unwrap();
    assert_eq!(saved.prompt, "replacement");
    assert_eq!(saved.run_count, 0);
}

#[tokio::test]
async fn a_successful_manual_retry_completes_a_schedule_with_no_future_occurrences() {
    let exec = Arc::new(BlockingTestExecutor::default());
    let (scheduler, _dir) = make_executor_scheduler(exec.clone());
    let mut job = due_test_job("expired");
    job.schedule = "0 0 0 1 1 * 2001".into();
    job.mark_failed();
    scheduler.persistence.save_job(&job).await.unwrap();
    exec.release.add_permits(1);
    scheduler.run_job(&job.id).await.unwrap();
    let saved = scheduler.get_job(&job.id).await.unwrap();
    assert_eq!(saved.status, JobStatus::Completed);
    assert_eq!(saved.next_run, None);
}

#[tokio::test]
async fn manual_recovery_never_reactivates_a_job_completed_during_the_run() {
    let executor = Arc::new(BlockingTestExecutor::default());
    let (scheduler, dir) = make_executor_scheduler(executor.clone());
    let mut job = due_test_job("finish during recovery");
    job.schedule = "0 0 1 1 *".into();
    job.scheduled_claim = job.next_run;
    scheduler.persistence.save_job(&job).await.unwrap();
    let worker = scheduler.clone();
    let id = job.id.clone();
    let run = tokio::spawn(async move { worker.run_job(&id).await });
    wait_for_count(&executor.started, 1).await;
    let mut edit = scheduler.get_job(&job.id).await.unwrap();
    edit.status = JobStatus::Completed;
    scheduler.update_job(&job.id, edit).await.unwrap();
    executor.release.add_permits(1);
    join_with_timeout(run, "completed during retry").await.unwrap();
    let restarted = CronScheduler::new_with_executor(durable_store(&dir, false), executor.clone());
    let mut saved = restarted.get_job(&job.id).await.unwrap();
    assert_eq!(saved.status, JobStatus::Completed);
    assert!(saved.next_run.is_none());
    assert!(saved.scheduled_claim.is_none());
    assert_eq!(scheduler.tick_due_jobs().await, 0);
    saved.status = JobStatus::Active;
    restarted.update_job(&job.id, saved).await.unwrap();
    assert_eq!(scheduler.tick_due_jobs().await, 0);
    assert_eq!(executor.started.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn interrupted_scheduled_claim_never_replays_automatically() {
    let executor = Arc::new(BlockingTestExecutor::default());
    let (scheduler, _dir) = make_executor_scheduler(executor.clone());
    let mut job = due_test_job("crash before completion");
    job.schedule = "0 0 1 1 *".into();
    job.scheduled_claim = job.next_run;
    scheduler.persistence.save_job(&job).await.unwrap();
    assert_eq!(scheduler.tick_due_jobs().await, 0);
    assert_eq!(
        scheduler.get_job(&job.id).await.unwrap().status,
        JobStatus::Failed
    );
    assert_eq!(executor.started.load(Ordering::SeqCst), 0);
    executor.release.add_permits(1);
    scheduler.run_job(&job.id).await.unwrap();
    let recovered = scheduler.get_job(&job.id).await.unwrap();
    assert_eq!(recovered.status, JobStatus::Active);
    assert!(recovered.next_run > job.next_run);
    assert!(recovered.scheduled_claim.is_none());
    for status in [JobStatus::Active, JobStatus::Failed] {
        let mut rescheduled = due_test_job("separate occurrence");
        rescheduled.status = status;
        rescheduled.repeat = Some(1);
        rescheduled.scheduled_claim =
            Some(rescheduled.next_run.unwrap() - SignedDuration::from_secs(60));
        scheduler.persistence.save_job(&rescheduled).await.unwrap();
        executor.release.add_permits(1);
        scheduler.run_job(&rescheduled.id).await.unwrap();
        let recovered = scheduler.get_job(&rescheduled.id).await.unwrap();
        assert_eq!(recovered.status, JobStatus::Active);
        assert!(recovered.scheduled_claim.is_none());
        assert_eq!(recovered.next_run, rescheduled.next_run);
        assert_eq!(scheduler.tick_due_jobs().await, 1);
        wait_for_idle(&scheduler, &rescheduled.id).await;
        assert_eq!(
            scheduler.get_job(&rescheduled.id).await.unwrap().run_count,
            1
        );
    }
}

#[tokio::test]
async fn catalogue_never_hides_jobs_or_gets_pruned() {
    for legacy in [false, true] {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let store = FileJobPersistence::with_dir(root.clone());
        let catalog = if legacy {
            crate::SuggestionStore::with_path(root.join("suggestions.json"))
        } else {
            crate::SuggestionStore::for_cron_dir(root.clone())
        };
        let records = catalog.seed_catalog_suggestions().unwrap();
        assert!(!records.is_empty());
        let job = due_test_job("saved");
        store.save_job(&job).await.unwrap();
        assert_eq!(store.load_jobs().await.unwrap(), [job]);
        store.save_jobs(&[]).await.unwrap();
        assert_eq!(
            crate::SuggestionStore::for_cron_dir(root.clone())
                .load_suggestions()
                .unwrap()
                .len(),
            records.len()
        );
        assert!(store.delete_job("suggestions").await.is_err());
        std::fs::write(root.join("malformed.json"), b"{").unwrap();
        assert!(store.load_jobs().await.is_err());
    }
}
